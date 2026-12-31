//! The config file against a real chasmd: what the app is published as it
//! is saved, by rename or in place, broken and fixed.

use crate::support;

use std::fs;

use chasm_client::View;
use chasm_config::Severity;
use chasm_protocol::{AppConfig, FetchBody, FetchReq, Topic};
use support::app::App;
use support::live::Live;

/// The config the app holds, once it has a `Workspace` snapshot.
fn config(app: &App, handle: chasm_client::TopicHandle) -> Option<AppConfig> {
    match &app.store.get(handle)?.view {
        View::Workspace(view) => view.config.clone(),
        _ => None,
    }
}

fn wait_for(
    app: &mut App,
    handle: chasm_client::TopicHandle,
    what: &str,
    cond: impl Fn(&AppConfig) -> bool,
) -> AppConfig {
    app.wait(what, |app| config(app, handle).is_some_and(|c| cond(&c)));
    config(app, handle).unwrap()
}

/// An editor needs a file to open: a missing one is made, empty and the
/// user's alone, and one that is there is left as it is.
#[test]
fn the_config_file_is_there_once_asked_for() {
    use std::os::unix::fs::PermissionsExt as _;
    let live = Live::with_config(&[], &[], "editor: zed\n");
    let mut app = App::new(&live);
    let path = live.env.config_path();
    let told = Ok(FetchBody::ConfigFile {
        path: path.display().to_string(),
    });
    assert_eq!(app.fetch(FetchReq::ConfigFile {}), told);
    assert_eq!(fs::read_to_string(&path).unwrap(), "editor: zed\n");
    fs::remove_file(&path).unwrap();
    assert_eq!(app.fetch(FetchReq::ConfigFile {}), told);
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn saves_are_published_and_a_broken_one_keeps_the_last_good_config() {
    let live = Live::with_config(
        &[],
        &[],
        "editor: zed\nui: { text_size: 16, project_icons: false, project_icon_size: 22, keep_running: true, detailed_steps: true }\nterminal: { cursor_blink: true }\n\
         sidebar: { outside_processes: all, hide_project_chevrons: true, compact_worktrees: true }\n\
         notifications: { sound: { needs_you: glass.wav, finished: ping.wav, shell: pop.wav } }\n",
    );
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Workspace {});
    let first = wait_for(&mut app, handle, "the config", |c| {
        c.editor.command.as_deref() == Some("zed")
    });
    assert!(first.diagnostics.is_empty(), "{first:?}");
    assert_eq!(first.path, live.env.config_path().display().to_string());
    assert_eq!(first.text_size, 16);
    assert!(first.cursor_blink);
    assert!(!first.hide_older_codex_models);
    assert!(!first.hide_older_claude_models);
    assert_eq!(first.outside_processes, chasm_config::OutsideProcesses::All);
    assert!(first.hide_project_chevrons);
    assert!(first.compact_worktrees);
    assert!(first.keep_running);
    assert!(first.detailed_steps);
    assert!(!first.project_icons);
    assert_eq!(first.project_icon_size, 22);
    assert_eq!(
        first.notification_sounds,
        chasm_config::NotificationSounds {
            needs_you: Some("glass.wav".parse().unwrap()),
            finished: Some("ping.wav".parse().unwrap()),
            shell: Some("pop.wav".parse().unwrap()),
        }
    );

    // A save by rename with a bad value: the rest applies.
    live.env.write_config(
        "editor: code\nretention: { keep: soon }\nagents: { hide_older_models: { codex: true, claude: true } }\n",
    );
    let bad = wait_for(&mut app, handle, "the bad value", |c| {
        c.editor.command.as_deref() == Some("code")
    });
    assert_eq!(bad.diagnostics.len(), 1, "{bad:?}");
    assert!(bad.hide_older_codex_models);
    assert!(bad.hide_older_claude_models);
    assert_eq!(bad.notification_sounds, Default::default());
    assert_eq!(bad.diagnostics[0].key.as_deref(), Some("retention.keep"));
    assert_eq!(bad.diagnostics[0].line, Some(2));

    // A save in place that isn't YAML: the last config stays in force.
    fs::write(live.env.config_path(), "editor: [vim\n").unwrap();
    let broken = wait_for(&mut app, handle, "the syntax error", |c| {
        c.diagnostics.iter().any(|d| d.key.is_none())
    });
    assert_eq!(broken.editor.command.as_deref(), Some("code"));
    assert_eq!(broken.diagnostics[0].severity, Severity::Error);

    // Fixed, with a typo: a warning.
    live.env.write_config("editr: vim\n");
    let fixed = wait_for(&mut app, handle, "the fixed file", |c| {
        c.editor.command.is_none()
    });
    assert_eq!(fixed.diagnostics.len(), 1, "{fixed:?}");
    assert!(!fixed.hide_older_codex_models);
    assert!(!fixed.hide_older_claude_models);
    assert!(!fixed.hide_project_chevrons);
    assert!(!fixed.compact_worktrees);
    assert!(!fixed.keep_running);
    assert!(!fixed.detailed_steps);
    assert!(fixed.project_icons);
    assert_eq!(fixed.project_icon_size, 18);
    assert_eq!(fixed.diagnostics[0].severity, Severity::Warning);

    // Removed: every default, no problems.
    fs::remove_file(live.env.config_path()).unwrap();
    let removed = wait_for(&mut app, handle, "the removed file", |c| {
        c.diagnostics.is_empty()
    });
    assert_eq!(removed.text_size, chasm_config::Ui::DEFAULT_TEXT_SIZE);
}

#[test]
fn a_broken_file_at_startup_leaves_the_defaults() {
    let live = Live::with_config(&[], &[], "editor: 'unterminated\n");
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Workspace {});
    let config = wait_for(&mut app, handle, "the config", |c| {
        !c.diagnostics.is_empty()
    });
    assert_eq!(config.editor, chasm_config::Editor::default());
    assert_eq!(config.diagnostics[0].severity, Severity::Error);
}

/// Making a mode the default writes it into the file, the rest kept as it
/// was; the app is published it, and the next new session starts in it,
/// the agent reporting it before its first turn.
#[test]
fn a_default_mode_is_written_and_new_sessions_start_in_it() {
    use chasm_model::{AgentMode, Harness};
    use chasm_protocol::{ActResult, Action, Rejection};
    let live = Live::with_config(&["### respond"], &[], "# mine\neditor: zed  # the editor\n");
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Workspace {});
    wait_for(&mut app, handle, "the config", |c| {
        c.editor.command.is_some()
    });
    let set = |mode| Action::SetDefaultMode {
        harness: Harness::Claude,
        mode,
    };
    assert!(matches!(
        app.act(set(AgentMode::Bypass)),
        ActResult::Done { .. }
    ));
    assert_eq!(
        fs::read_to_string(live.env.config_path()).unwrap(),
        "# mine\neditor: zed  # the editor\nagents:\n  default_mode:\n    claude: bypassPermissions\n"
    );
    wait_for(&mut app, handle, "the default mode", |c| {
        c.default_modes.get(&Harness::Claude) == Some(&AgentMode::Bypass)
    });
    let (session, _) = live.new_session();
    support::wait_until("the agent in the default mode", || {
        live.live_state(&session).mode.as_deref() == Some("bypassPermissions")
    });

    // One chosen for the session wins, with its model and effort.
    let start = |model: &str| Action::NewSession {
        parent: None,
        harness: Harness::Claude,
        cwd: live.env.home.path().to_str().unwrap().to_owned(),
        resume: None,
        fork: false,
        ask_approvals: true,
        model: Some(model.to_owned()),
        effort: Some("low".to_owned()),
        mode: Some(AgentMode::Auto),
        last_picked: false,
    };
    let ActResult::Done {
        created: Some(chasm_protocol::Created::Session { session }),
        ..
    } = app.act(start("haiku"))
    else {
        panic!("no session");
    };
    let row: (String, String, String) = (live.env.db())
        .query_row(
            "SELECT model, effort, mode FROM sessions WHERE session_id = ?1",
            [session.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row, ("haiku".into(), "low".into(), "auto".into()));
    assert_eq!(
        app.act(start(" ")),
        ActResult::Rejected {
            reason: Rejection::Unsupported {}
        }
    );

    // A harness without the mode, and a file whose channel entry wins.
    let pi = Action::SetDefaultMode {
        harness: Harness::Pi,
        mode: AgentMode::Plan,
    };
    assert_eq!(
        app.act(pi),
        ActResult::Rejected {
            reason: Rejection::Unsupported {}
        }
    );
    let channel = live.env.paths.channel.to_string();
    let overridden = format!(
        "channels:\n  {channel}:\n    agents:\n      default_mode:\n        claude: plan\n"
    );
    live.env.write_config(&overridden);
    wait_for(&mut app, handle, "the channel's mode", |c| {
        c.default_modes.get(&Harness::Claude) == Some(&AgentMode::Plan)
    });
    assert!(matches!(
        app.act(set(AgentMode::Bypass)),
        ActResult::Rejected {
            reason: Rejection::CannotWriteConfig { .. }
        }
    ));
    assert_eq!(
        fs::read_to_string(live.env.config_path()).unwrap(),
        overridden
    );
}

/// A config file that is a symlink, to a file not made yet, stays one: the
/// mode is written where it points, with a private file's permissions.
#[test]
fn a_default_mode_is_written_through_a_dangling_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use chasm_model::{AgentMode, Harness};
    use chasm_protocol::{ActResult, Action};
    let live = Live::with_config(&[], &[], "editor: zed\n");
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Workspace {});
    wait_for(&mut app, handle, "the config", |c| {
        c.editor.command.is_some()
    });
    let path = live.env.config_path();
    let dir = path.parent().unwrap().join("dotfiles");
    fs::create_dir(&dir).unwrap();
    fs::remove_file(&path).unwrap();
    symlink("dotfiles/chasm.yaml", &path).unwrap();
    let set = Action::SetDefaultMode {
        harness: Harness::Claude,
        mode: AgentMode::Plan,
    };
    assert!(matches!(app.act(set), ActResult::Done { .. }));
    assert!(
        fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let real = dir.join("chasm.yaml");
    assert_eq!(
        fs::read_to_string(&real).unwrap(),
        "agents:\n  default_mode:\n    claude: plan\n"
    );
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&real), 0o600);
    // Written again, it keeps the permissions it was given.
    fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
    let set = Action::SetDefaultMode {
        harness: Harness::Claude,
        mode: AgentMode::Bypass,
    };
    assert!(matches!(app.act(set), ActResult::Done { .. }));
    assert_eq!(mode(&real), 0o640);
    wait_for(&mut app, handle, "the mode", |c| {
        c.default_modes.get(&Harness::Claude) == Some(&AgentMode::Bypass)
    });
}

/// A setting written from the settings page changes its line, is
/// published with where the file sets it, and is taken out again by a
/// reset; a wrong value and a file that doesn't read are refused.
#[test]
fn a_setting_is_written_published_and_reset() {
    use chasm_config::Source;
    use chasm_protocol::{ActResult, Action, Rejection};
    let live = Live::with_config(&[], &[], "# mine\nui:\n  text_size: 14 # size\n");
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Workspace {});
    let first = wait_for(&mut app, handle, "the settings", |c| !c.settings.is_empty());
    let row = |c: &AppConfig, key: &str| c.settings.iter().find(|s| s.key == key).cloned();
    let size = row(&first, "ui.text_size").unwrap();
    assert_eq!((size.source, size.line), (Source::File, Some(3)));
    let set = |key: &str, value: Option<&str>| Action::SetConfig {
        key: key.to_owned(),
        value: value.map(str::to_owned),
    };
    let read = || fs::read_to_string(live.env.config_path()).unwrap();

    assert!(matches!(
        app.act(set("ui.text_size", Some("16"))),
        ActResult::Done { .. }
    ));
    assert_eq!(read(), "# mine\nui:\n  text_size: 16 # size\n");
    wait_for(&mut app, handle, "the size", |c| c.text_size == 16);

    assert!(matches!(
        app.act(set("agents.idle_stop", Some("off"))),
        ActResult::Done { .. }
    ));
    let off = wait_for(&mut app, handle, "idle stop off", |c| {
        c.idle_stop_secs.is_none()
    });
    let idle = row(&off, "agents.idle_stop").unwrap();
    assert_eq!(
        (idle.value.as_str(), idle.source, idle.line),
        ("off", Source::File, Some(5))
    );

    assert!(matches!(
        app.act(set("ui.text_size", None)),
        ActResult::Done { .. }
    ));
    assert_eq!(read(), "# mine\nagents:\n  idle_stop: off\n");
    let reset = wait_for(&mut app, handle, "the default size", |c| c.text_size == 14);
    assert_eq!(row(&reset, "ui.text_size").unwrap().source, Source::Default);

    let refused = |result| {
        matches!(
            result,
            ActResult::Rejected {
                reason: Rejection::CannotWriteConfig { .. }
            }
        )
    };
    assert!(refused(app.act(set("ui.text_size", Some("99")))));
    assert!(refused(app.act(set("keys.prefix_key", Some("ctrl-a")))));
    live.env.write_config("ui: [\n");
    wait_for(&mut app, handle, "the broken file", |c| {
        !c.diagnostics.is_empty()
    });
    assert!(refused(app.act(set("ui.text_size", Some("15")))));
    assert_eq!(read(), "ui: [\n");
}

#[test]
fn theme_files_are_published_chosen_and_followed_as_they_change() {
    use chasm_config::{ThemeId, ThemeSetting};
    use chasm_protocol::{ActResult, Action};

    fn theme(accent: &str) -> String {
        format!(
            "name: Mine\nbackground: \"#1e2326\"\nforeground: \"#d3c6aa\"\n\
             accent: \"{accent}\"\nred: \"#e67e80\"\ngreen: \"#a7c080\"\n\
             yellow: \"#dbbc7f\"\npurple: \"#d699b6\"\ncyan: \"#83c092\"\n"
        )
    }
    fn accent(id: ThemeId) -> [u8; 3] {
        match id {
            ThemeId::Custom(theme) => theme.colors.accent,
            _ => panic!("{id} is built in"),
        }
    }
    let in_force = |c: &AppConfig| match c.theme {
        ThemeSetting::Fixed(id) => id,
        ThemeSetting::System => panic!("the theme is system"),
    };

    let live = Live::with_config(&[], &[], "editor: zed\n");
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Workspace {});
    wait_for(&mut app, handle, "the config", |c| {
        c.editor.command.as_deref() == Some("zed")
    });

    // A theme added while chasmd runs, in a directory that wasn't there.
    let dir = live.env.config_path().with_file_name("themes");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("mine.yaml");
    fs::write(&file, theme("#7fbbb3")).unwrap();
    let listed = wait_for(&mut app, handle, "the theme", |c| {
        !c.custom_themes.is_empty()
    });
    assert_eq!(listed.custom_themes[0].label(), "Mine");
    assert_eq!(in_force(&listed), ThemeId::Default);

    let set = Action::SetConfig {
        key: "ui.theme".to_owned(),
        value: Some("mine".to_owned()),
    };
    assert!(matches!(app.act(set), ActResult::Done { .. }));
    let chosen = wait_for(&mut app, handle, "the chosen theme", |c| {
        in_force(c).as_str() == "mine"
    });
    assert_eq!(accent(in_force(&chosen)), [0x7f, 0xbb, 0xb3]);
    assert!(chosen.diagnostics.is_empty(), "{chosen:?}");

    // An edit in place.
    fs::write(&file, theme("#112233")).unwrap();
    wait_for(&mut app, handle, "the edited theme", |c| {
        accent(in_force(c)) == [0x11, 0x22, 0x33]
    });

    // A broken edit keeps the last colours and says where it is wrong.
    fs::write(&file, theme("#11223")).unwrap();
    let broken = wait_for(&mut app, handle, "the broken theme", |c| {
        !c.diagnostics.is_empty()
    });
    assert_eq!(accent(in_force(&broken)), [0x11, 0x22, 0x33]);
    assert_eq!(broken.diagnostics.len(), 1, "{broken:?}");
    assert_eq!(
        broken.diagnostics[0].file.as_deref(),
        Some("themes/mine.yaml")
    );
    assert_eq!(broken.diagnostics[0].line, Some(4));

    // Deleted: the default shows, and the setting is reported.
    fs::remove_file(&file).unwrap();
    let deleted = wait_for(&mut app, handle, "the deleted theme", |c| {
        c.custom_themes.is_empty()
    });
    assert_eq!(in_force(&deleted), ThemeId::Default);
    assert_eq!(deleted.diagnostics[0].key.as_deref(), Some("ui.theme"));

    // Back, it is in force again.
    fs::write(&file, theme("#7fbbb3")).unwrap();
    wait_for(&mut app, handle, "the restored theme", |c| {
        c.diagnostics.is_empty() && in_force(c).as_str() == "mine"
    });
}

/// A read-only config file, directly or behind a symlink, is published as
/// read-only and left unchanged when edits are attempted; a symlink to a
/// writable file stays editable.
#[test]
fn read_only_config_is_refused_directly_and_through_symlink() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use chasm_protocol::{ActResult, Action, FetchBody, FetchReq, Rejection};

    let initial = "ui:\n  text_size: 14\n";
    let live = Live::with_config(&[], &[], initial);
    let mut app = App::new(&live);
    let handle = app.subscribe(Topic::Workspace {});
    let first = wait_for(&mut app, handle, "initial config", |c| {
        !c.settings.is_empty()
    });
    assert!(!first.read_only);

    let path = live.env.config_path();
    let set = |size: &str| Action::SetConfig {
        key: "ui.text_size".to_owned(),
        value: Some(size.to_owned()),
    };
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

    // Direct read-only file.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let ino = fs::metadata(&path).unwrap().ino();
    wait_for(&mut app, handle, "read-only published", |c| c.read_only);

    match app.act(set("16")) {
        ActResult::Rejected {
            reason: Rejection::CannotWriteConfig { reason },
        } => assert!(
            reason.contains("read-only"),
            "expected read-only reason, got: {reason}"
        ),
        other => panic!("expected CannotWriteConfig, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);
    assert_eq!(mode(&path), 0o444);
    assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
    assert!(matches!(
        app.fetch(FetchReq::ConfigFile {}),
        Ok(FetchBody::ConfigFile { .. })
    ));

    // Symlink to a read-only target.
    let store = path.parent().unwrap().join("store");
    fs::create_dir(&store).unwrap();
    let target = store.join("config.yaml");
    fs::write(&target, initial).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();
    let target_ino = fs::metadata(&target).unwrap().ino();

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(&path).unwrap();
    symlink(&target, &path).unwrap();
    wait_for(&mut app, handle, "symlinked read-only published", |c| {
        c.read_only
    });

    match app.act(set("16")) {
        ActResult::Rejected {
            reason: Rejection::CannotWriteConfig { reason },
        } => assert!(
            reason.contains("read-only"),
            "expected read-only reason, got: {reason}"
        ),
        other => panic!("expected CannotWriteConfig, got {other:?}"),
    }
    assert!(
        fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), initial);
    assert_eq!(mode(&target), 0o444);
    assert_eq!(fs::metadata(&target).unwrap().ino(), target_ino);

    // Making the symlink target writable unlocks it and allows saving.
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    wait_for(&mut app, handle, "writable symlink published", |c| {
        !c.read_only
    });
    assert!(matches!(app.act(set("16")), ActResult::Done { .. }));
    assert!(
        fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "ui:\n  text_size: 16\n"
    );
}
