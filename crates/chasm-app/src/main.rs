// A console program started from the Start menu gets a console window, and
// closing that window ends the app. Debug builds keep theirs for the log.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod afterimage;
mod app_window;
#[cfg(target_os = "linux")]
mod background;
mod bindings;
mod branch_picker;
#[cfg(target_os = "linux")]
mod browser_engine;
mod chooser;
mod cleanup;
mod close_project;
#[cfg(all(target_os = "macos", any(debug_assertions, feature = "dev-control")))]
mod demo_clipboard;
mod dev_control;
mod file_picker;
mod file_search_window;
mod history;
mod history_hit;
mod instance;
mod kept;
#[cfg(feature = "demo-capture")]
mod launch_demo;
mod launch_env;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod markdown_demo;
mod menu_bar;
mod notifications;
mod open_folder;
mod open_links;
mod opened_files;
mod palette;
mod prompt;
mod rebase_busy;
mod reconnect;
mod relaunch;
mod remove_worktree;
mod resources;
mod root_sheet;
mod search;
mod servers;
mod settings;
mod shell;
mod sidebar;
mod status_bar;
mod status_fade;
mod switcher;
mod tabs;
mod text_search;
mod text_size;
mod theme_picker;
mod themes;
mod toast;
mod transfer;
#[cfg(target_os = "linux")]
mod tray;
mod updates;
mod usage;
mod visits;
mod window_state;

use std::path::PathBuf;

use anyhow::{Result, bail};
#[cfg(test)]
use chasm_app_base::svg_draw;
use chasm_app_base::{
    control, desktop, display_blob, fmt, folder_dialog, icons, image_clipboard, link_policy, links,
    paths, prefix, sheet, side_line, times, titlebar, tooltip, ui, window,
};
use chasm_app_changes::{changes, review_failure};
#[cfg(test)]
use chasm_app_chat::commit_menu;
use chasm_app_chat::{automation_acts, branches, chat, file_menu, pickers};
#[cfg(test)]
use chasm_app_state::fixtures;
use chasm_app_state::{
    actions, closing, file_actions, file_search, files, harness, hosts, last_place, open_in,
    remote_files, remote_launch, remote_ports, server_files, subagents, sync, workspace,
};
use chasm_core::channel::ChannelPaths;
use gpui::{App, SharedString, WindowBounds, WindowOptions, prelude::*};

mod keymap {
    pub use crate::bindings::apply;
    pub use chasm_app_base::keymap::*;
}

mod style {
    pub use crate::chat::prose::{chat_markup, prompt_markup};
    pub use chasm_app_base::style::*;
}

/// Environment variables a coding agent's tools set, as
/// scripts/agent-visible-guard lists them.
const AGENT_ENV: [&str; 5] = [
    "CLAUDECODE",
    "AI_AGENT",
    "CODEX_THREAD_ID",
    "CODEX_CI",
    "PI_CODING_AGENT",
];

/// Whether a coding agent, which the user hasn't opted in with
/// CHASM_DEMO_VISIBLE=1, would show a window on the user's screen.
fn agent_window_refused(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    var("CHASM_DEMO_VISIBLE").is_none_or(|v| v != "1")
        && AGENT_ENV
            .iter()
            .any(|name| var(name).is_some_and(|v| !v.is_empty()))
}

fn main() -> Result<()> {
    sync::stages::begin();
    // SAFETY: no other thread has started yet.
    unsafe { launch_env::settle() };
    chasm_core::startup("chasm-app", chasm_build::BUILD_ID);
    #[cfg(all(target_os = "macos", any(debug_assertions, feature = "dev-control")))]
    demo_clipboard::init(std::env::var_os(chasm_core::clock::ENV).as_deref());
    // Windowless, for installing the page helper and checking it works.
    #[cfg(target_os = "linux")]
    {
        let only = |flag: &str| std::env::args_os().skip(1).eq([flag]);
        if only("--print-webkit-helper") {
            println!("{}", browser_engine::built_helper()?.display());
            return Ok(());
        }
        if only("--print-webkit-helper-sha256") {
            println!("{}", browser_engine::built_helper_sha256()?);
            return Ok(());
        }
        if only("--check-browser") {
            return browser_engine::check();
        }
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let links = links_of(&args);
    // Only the shell supports hidden dev control. The markdown viewer
    // always opens a desktop window.
    let controlled = dev_control::enabled() && (args.is_empty() || links.is_some());
    if !controlled && agent_window_refused(|name| std::env::var_os(name)) {
        bail!(
            "refusing to show a window on the user's screen from a coding agent; \
             drive an offscreen app with `scripts/demo-app up --control`, and the user \
             opts in to a visible one with CHASM_DEMO_VISIBLE=1"
        );
    }
    if let Some(links) = links {
        return run_shell(links);
    }
    let mut args = args.into_iter();
    match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(path), None) if flag == "--markdown-demo" => {
            markdown_demo::run(&PathBuf::from(path))
        }
        _ => bail!("usage: chasm-app [--markdown-demo <file> | <chasm link>...]"),
    }
}

/// The links the app was started with, each an argument with a scheme,
/// as a desktop entry's `%U` passes them; no arguments are none. `None`
/// if any argument is something else.
fn links_of(args: &[std::ffi::OsString]) -> Option<Vec<String>> {
    args.iter()
        .map(|arg| {
            arg.to_str()
                .filter(|a| a.contains("://"))
                .map(str::to_owned)
        })
        .collect()
}

/// Keeps native window appearance (title bars, native controls, sheets) aligned
/// with the active theme's light/dark polarity across all open windows.
fn init_window_appearance(cx: &mut App) {
    observe_window_appearance(cx, |appearance, cx| {
        cx.set_window_appearance(Some(appearance));
    });
}

fn observe_window_appearance(
    cx: &mut App,
    mut apply: impl FnMut(gpui::WindowAppearance, &mut App) + 'static,
) {
    let appearance = |dark| {
        if dark {
            gpui::WindowAppearance::Dark
        } else {
            gpui::WindowAppearance::Light
        }
    };
    let mut dark = chasm_ui::theme::is_dark(cx);
    apply(appearance(dark), cx);
    cx.observe_global::<chasm_ui::theme::Theme>(move |cx| {
        let next = chasm_ui::theme::is_dark(cx);
        if next != dark {
            dark = next;
            apply(appearance(next), cx);
        }
    })
    .detach();
}

fn run_shell(links: Vec<String>) -> Result<()> {
    chasm_core::fds::raise_limit_logged("chasm-app");
    let paths = ChannelPaths::current()?;
    paths.ensure_runtime_dir()?;
    chasm_model::link::set_scheme(chasm_model::link::scheme_for_channel(
        paths.channel.as_str(),
    ));
    let first = match links.len() {
        0 => chasm_core::app_instance::Request::Show,
        n if n <= chasm_core::app_instance::MAX_BATCH => {
            chasm_core::app_instance::Request::Open(links)
        }
        _ => bail!(
            "at most {} links open at once",
            chasm_core::app_instance::MAX_BATCH
        ),
    };
    // The channel's app is already running: it shows its window, or opens
    // the links, instead.
    let Some(show_requests) = instance::launch(&paths, first)? else {
        return Ok(());
    };
    // The window menu and Mission Control show the title; any channel but
    // stable is named there too.
    let title: SharedString = if paths.channel.as_str() != "stable" {
        format!("Chasm ({})", paths.channel).into()
    } else {
        "Chasm".into()
    };

    let controlled = dev_control::enabled();
    chasm_ui::tokens::font::prewarm();
    // On Linux a stale display fails before starting any shell services; on
    // other platforms overlap chasmd startup with GPUI platform setup.
    #[cfg(not(target_os = "linux"))]
    let prestarted = Some(sync::SyncHub::prestart_local(paths.clone()));
    #[cfg(target_os = "linux")]
    let prestarted: Option<sync::PrestartedLocal> = None;
    let launch = relaunch::take_launch(&paths.data_dir);
    let background = launch.is_some_and(|l| !l.front);
    let windowed = controlled
        || launch.is_none_or(|l| l.window)
        || !app_window::may_start_windowless(&paths.channel);
    let open_shell = move |cx: &mut App| -> gpui::Task<Result<_>> {
        // First, so a banner click that launched the app reaches it. Under dev
        // control, use the stand-in so macOS never prompts on the user's screen.
        if controlled {
            chasm_ui::notify::init_stand_in(cx, chasm_ui::notify::Status::Unavailable);
        } else {
            chasm_ui::notify::init(cx);
        }
        // Start connecting to chasmd early so daemon startup overlaps theme,
        // keybindings and window creation.
        let registry = hosts::HostRegistry::init_with_local(paths.clone(), prestarted, cx);
        #[cfg(feature = "demo-capture")]
        launch_demo::hold_still();
        chasm_ui::theme::init(cx);
        init_window_appearance(cx);
        cx.set_global(chasm_ui::spin::WindowShown(crate::dev_control::shown));
        cx.set_global(chasm_ui::inline_text::UrlOpener(dev_control::open_url));
        // Prompts drawn in the window where no native sheet shows; dev
        // control answers them as any view.
        prompt::install(controlled, cx);
        chasm_markup_view::init(cx);
        // Build the native menu bar once after the window opens instead of
        // synchronously during shell and notifier setup.
        menu_bar::defer_sync(cx);
        // Every key binding: the editor's first, so the app's win in its
        // context.
        shell::init(cx);
        #[cfg(target_os = "linux")]
        shell::init_desktop(cx);
        menu_bar::init(cx);
        chat::attachments::init(paths.clone(), cx);
        remote_launch::RemoteLaunchCoordinator::init(registry, cx);
        server_files::init(cx);
        kept::init(&paths.data_dir, cx);
        updates::Updates::init(&paths.data_dir, cx);
        relaunch::Relaunch::init(relaunch::Setup::for_process(&paths.data_dir), cx);
        notifications::Notifier::init(&paths, cx);
        #[cfg(target_os = "linux")]
        background::init(&paths, (!controlled).then(|| title.to_string()), cx);
        window_state::init(&paths.data_dir, cx);
        last_place::init(&paths.data_dir, cx);
        actions::commit::init(&paths.data_dir, cx);
        instance::listen(show_requests.clone(), cx);
        #[cfg(target_os = "macos")]
        if let Some(opened) = NATIVE_OPENS.with(|n| n.borrow_mut().take()) {
            cx.spawn(async move |cx| {
                while let Ok(urls) = opened.recv().await {
                    cx.update(|cx| instance::open_native(urls, cx));
                }
            })
            .detach();
        }
        let open = {
            let paths = paths.clone();
            move |front, cx: &mut App| open_window(&paths, &title, controlled, front, cx)
        };
        app_window::init(open, cx);
        // An app started in place of another opens as that one was; a
        // window the user opens later comes to the front.
        let window = windowed.then(|| app_window::open(!background, cx));
        cx.spawn(async move |cx| {
            let window = match window {
                Some(opening) => Some(gpui::AnyWindowHandle::from(opening.await?)),
                None => None,
            };
            if window.is_none() {
                cx.update(|cx| {
                    menu_bar::flush(cx);
                    #[cfg(target_os = "linux")]
                    browser_engine::warm();
                });
            }
            Ok((paths, window))
        })
    };

    #[cfg(all(target_os = "linux", feature = "demo-capture"))]
    if controlled {
        return dev_control::run_headless(move |cx| {
            let opening = open_shell(cx);
            cx.spawn(async move |cx| {
                let (paths, window) = opening.await?;
                let window = anyhow::Context::context(window, "no window")?;
                cx.update(|cx| dev_control::start(&paths, window, cx))
            })
        });
    }

    #[cfg(target_os = "linux")]
    if !controlled {
        return linux::run(icons::Assets, move |cx| {
            let opening = open_shell(cx);
            cx.spawn(async move |_| opening.await.map(|_| ()))
        });
    }

    let mut app = gpui_platform::application().with_assets(icons::Assets);
    if controlled {
        // An agent's app: no Dock icon, no menu bar, never the active app.
        app = app.with_windowing(gpui::WindowingRequest::Headless);
    }
    // Links and folders the system asks the app to open, the first of them
    // perhaps before the app has finished launching: they wait in the
    // queue until the window can open them.
    #[cfg(target_os = "macos")]
    {
        let (native, opened) = async_channel::unbounded::<Vec<String>>();
        app.on_open_urls(move |urls| {
            let _ = native.send_blocking(urls);
        });
        NATIVE_OPENS.with(|n| *n.borrow_mut() = Some(opened));
    }
    // Clicking the Dock icon with no window open.
    app.on_reopen(|cx| {
        app_window::show(cx, |_, cx| cx.activate(true));
    });
    app.run(move |cx| {
        let opening = open_shell(cx);
        cx.spawn(async move |cx| {
            let (paths, window) = opening.await.expect("open window");
            cx.update(|cx| {
                let Some(window) = window.filter(|_| controlled) else {
                    if !background {
                        cx.activate(true);
                    }
                    return;
                };
                if let Err(err) = dev_control::start(&paths, window, cx) {
                    // Hidden, it would be out of reach.
                    eprintln!("chasm-app: no dev control: {err:#}");
                    cx.quit();
                }
            })
        })
        .detach();
    });
    Ok(())
}

#[cfg(target_os = "macos")]
thread_local! {
    /// What the system asked the app to open, until the app listens.
    static NATIVE_OPENS: std::cell::RefCell<Option<async_channel::Receiver<Vec<String>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes `window` full screen when the user first turns to it.
fn full_screen_once_active(window: &mut gpui::Window, cx: &mut gpui::Context<shell::Root>) {
    let mut waiting = true;
    cx.observe_window_activation(window, move |_, window, _| {
        if window.is_window_active() && std::mem::take(&mut waiting) {
            window.toggle_fullscreen();
        }
    })
    .detach();
}

/// Opens a shell window and gives it to the notifier: `front` if it takes
/// the keyboard.
fn open_window(
    paths: &ChannelPaths,
    title: &SharedString,
    controlled: bool,
    front: bool,
    cx: &mut App,
) -> gpui::Task<Result<gpui::WindowHandle<shell::Root>>> {
    let mut place = window_state::placement(cx);
    // Going full screen would switch the user to its space.
    let full_screen_later =
        !controlled && !front && matches!(place.bounds, WindowBounds::Fullscreen(_));
    if controlled || full_screen_later {
        // A hidden window never goes full screen or fills a display.
        place.bounds = WindowBounds::Windowed(place.bounds.get_bounds());
    }
    // macOS draws its traffic lights over the top row; Windows hides its
    // title bar for the top row's caption buttons, unless the user chose it.
    #[cfg(target_os = "windows")]
    let appears_transparent = titlebar::hide_native_title_bar(paths.channel.as_str());
    #[cfg(not(target_os = "windows"))]
    let appears_transparent = cfg!(target_os = "macos");
    let options = WindowOptions {
        window_bounds: Some(place.bounds),
        display_id: place.display,
        window_min_size: Some(window_state::MIN_SIZE),
        #[cfg(target_os = "linux")]
        app_id: Some(paths.channel.desktop_id()),
        #[cfg(target_os = "linux")]
        icon: (cx.compositor_name() == "X11")
            .then(linux::window_icon)
            .flatten(),
        #[cfg(target_os = "linux")]
        window_decorations: Some(linux::window_decorations(paths.channel.as_str())),
        titlebar: Some(gpui::TitlebarOptions {
            title: Some(title.clone()),
            appears_transparent,
            #[cfg(target_os = "macos")]
            traffic_light_position: Some(titlebar::traffic_light_position()),
            #[cfg(not(target_os = "macos"))]
            traffic_light_position: None,
        }),
        #[cfg(target_os = "macos")]
        app_owns_titlebar_drag: true,
        // Under control, the window never shows on the user's
        // screen and never takes the keyboard; dev control draws
        // it and takes its pictures (`dev_control`).
        focus: !controlled && front,
        show: !controlled,
        // A controlled window never has the keyboard; with
        // `dev_control::UNTHROTTLED` it draws as often as an
        // active one, for measuring.
        inactive_frame_interval: if dev_control::unthrottled() {
            None
        } else {
            WindowOptions::default().inactive_frame_interval
        },
        ..Default::default()
    };
    let paths = paths.clone();
    let opening = cx.open_window(options, move |window, cx| {
        sync::SyncHub::global(cx).update(cx, |hub, cx| hub.drain_pending(cx));
        #[cfg(target_os = "macos")]
        macos::trim_occluded_drawables(window, cx);
        // Drafts are saved before the window goes.
        window.on_window_should_close(cx, actions::Actions::window_should_close);
        window_state::track(window, cx);
        let root = cx.new(|cx| {
            if full_screen_later {
                full_screen_once_active(window, cx);
            }
            shell::Root::new(paths, window, cx)
        });
        window.on_next_frame(|_, cx| {
            cx.defer(|cx| {
                menu_bar::flush(cx);
                #[cfg(target_os = "linux")]
                browser_engine::warm();
            });
        });
        root
    });
    cx.spawn(async move |cx| {
        let window = opening.await?;
        cx.update(|cx| {
            notifications::Notifier::attach(window, cx);
            #[cfg(feature = "demo-capture")]
            launch_demo::record(window.into(), cx);
        });
        Ok(window)
    })
}

#[cfg(test)]
mod tests {
    use super::agent_window_refused;
    use std::ffi::OsString;

    fn refused(env: &[(&str, &str)]) -> bool {
        agent_window_refused(|name| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        })
    }

    #[test]
    fn an_agent_needs_the_users_opt_in_for_a_window() {
        assert!(!refused(&[]));
        assert!(refused(&[("CLAUDECODE", "1")]));
        assert!(refused(&[("PI_CODING_AGENT", "true")]));
        assert!(refused(&[
            ("CODEX_THREAD_ID", "t"),
            ("CHASM_DEMO_VISIBLE", "0")
        ]));
        assert!(!refused(&[
            ("CLAUDECODE", "1"),
            ("CHASM_DEMO_VISIBLE", "1")
        ]));
    }
}
