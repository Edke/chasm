use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;

pub(super) const HOME: &str = if cfg!(windows) {
    "C:/home/u"
} else {
    "/home/u"
};

fn parse(text: &str) -> Parsed {
    super::parse(text, "dev-x", Path::new(HOME))
}

fn config(text: &str) -> Config {
    parse(text).config.unwrap()
}

fn rendered(parsed: &Parsed) -> Vec<String> {
    parsed
        .diagnostics
        .iter()
        .map(|d| d.render("config.yaml"))
        .collect()
}

#[test]
fn notification_sounds_merge_and_validate_per_kind() {
    assert_eq!(
        config("").notification_sounds,
        NotificationSounds::default()
    );
    let [(a, _), (b, _), (c, _), (d, _), ..] = *SoundPlatform::CURRENT.built_in() else {
        panic!("too few built-in sounds");
    };
    let parsed = parse(&format!(
        "notifications:\n  sound: {{ needs_you: {a}, finished: {b}, shell: none }}\n\
         channels:\n  dev-x:\n    notifications:\n      sound: {{ needs_you: none, finished: Invalid, shell: {c} }}",
    ));
    assert_eq!(parsed.diagnostics.len(), 1);
    assert_eq!(
        parsed.diagnostics[0].key.as_deref(),
        Some("channels.dev-x.notifications.sound.finished")
    );
    let sounds = show(parsed.config.as_ref().unwrap(), &parsed);
    let rows: Vec<_> = sounds
        .iter()
        .filter(|s| s.key.starts_with("notifications.sound."))
        .map(|s| (s.value.as_str(), s.source))
        .collect();
    assert_eq!(
        rows,
        [
            ("none", Source::Channel),
            (b, Source::File),
            (c, Source::Channel)
        ]
    );

    for ext in SoundPlatform::CURRENT.extensions() {
        for file in [format!("Notify.{ext}"), format!("A short chime.{ext}")] {
            let sounds = config(&format!("notifications:\n  sound:\n    finished: {file}"))
                .notification_sounds;
            assert_eq!(sounds.finished.as_ref().unwrap().name(), file);
            let json = serde_json::to_string(&sounds).unwrap();
            assert_eq!(
                serde_json::from_str::<NotificationSounds>(&json).unwrap(),
                sounds
            );
        }
    }

    // Another platform's sound is refused with whose it is.
    let foreign = match SoundPlatform::CURRENT {
        SoundPlatform::MacOs => "message-new-instant",
        _ => "Glass",
    };
    let parsed = parse(&format!(
        "notifications:\n  sound:\n    needs_you: {foreign}"
    ));
    assert_eq!(parsed.diagnostics.len(), 1);
    assert!(
        parsed.diagnostics[0].message.contains(" sound; on "),
        "{}",
        parsed.diagnostics[0].message
    );

    for bad in [
        format!("../{a}"),
        "../test.wav".to_owned(),
        "/tmp/file.wav".to_owned(),
        "bad.mp3".to_owned(),
        ".wav".to_owned(),
        "''".to_owned(),
        format!("[{a}]"),
        "false".to_owned(),
    ] {
        let parsed = parse(&format!(
            "notifications:\n  sound: {{ needs_you: {bad}, shell: {d} }}"
        ));
        assert_eq!(parsed.diagnostics.len(), 1, "{bad}");
        assert_eq!(parsed.diagnostics[0].severity, Severity::Error);
        let sounds = parsed.config.unwrap().notification_sounds;
        assert_eq!(sounds.needs_you, None);
        assert_eq!(sounds.shell.as_ref().map(NotificationSound::name), Some(d));
    }
}

#[test]
fn every_key_is_read() {
    let shell = std::env::current_exe().unwrap();
    let c = config(&format!(
        "editor: zed --new-window\n\
         project_roots: [~/a]\n\
         retention:\n  keep: 1h 30m\n  prune_every: 45s\n\
         terminal:\n  shell: {}\n  shell_integration: false\n  scrollback: 500\n  cursor_blink: true\n  option_as_meta: true\n  padding_color: extend-always\n  remain_on_exit: true\n  copy_on_select: false\n  popup_size: 90%\n  popup_scope: global\n\
         worktree:\n  hook_timeout: 2m\n  cleanup:\n    idle_after: 3d\n    disposable: [target, .cache]\n\
         ui:\n  text_size: 17\n  inactive_pane_opacity: 0.8\n  window_decorations: server\n  keep_running: true\n  detailed_steps: true\n  project_icons: false\n  project_icon_size: 22\n\
         status_bar:\n  usage: {{ style: stacked }}\n\
         notifications: {{ banners: needs_you }}\n\
         updates: {{ check: false }}\n\
         agents:\n  idle_stop: off\n  idle_compact: true\n  auto_continue: false\n  default_harness: opencode\n\
         power: {{ keep_awake: off }}\n\
         sidebar:\n  outside_processes: all\n  hide_project_chevrons: true\n  compact_worktrees: true\n  sort: activity\n\
         changes:\n  commit_prompt: |\n    Commit it.\n    Don't push.\n  review_prompt: |\n    Fix them.\n    Reply to each.\n\
         devices: {{ enabled: true, max: 2 }}\n",
        serde_json::to_string(&shell).unwrap()
    ));
    assert_eq!(c.editor.command.as_deref(), Some("zed --new-window"));
    assert_eq!(c.project_roots, Some(vec![Path::new(HOME).join("a")]));
    assert_eq!(c.retention.keep, Duration::from_secs(5400));
    assert_eq!(c.retention.prune_every, Duration::from_secs(45));
    assert_eq!(c.terminal.shell.as_deref(), Some(shell.as_path()));
    assert!(!c.terminal.shell_integration);
    assert!(config("").terminal.shell_integration);
    assert_eq!(c.terminal.scrollback, Some(500));
    assert!(c.terminal.cursor_blink);
    assert!(c.terminal.option_as_meta);
    assert_eq!(
        config("").terminal.option_as_meta,
        cfg!(target_os = "linux")
    );
    assert_eq!(c.terminal.padding_color, PaddingColor::ExtendAlways);
    assert_eq!(config("").terminal.padding_color, PaddingColor::Extend);
    assert!(c.terminal.remain_on_exit);
    assert!(!c.terminal.copy_on_select);
    assert!(config("").terminal.copy_on_select);
    assert_eq!(c.worktree.hook_timeout, Duration::from_secs(120));
    assert_eq!(
        c.worktree.cleanup_idle_after,
        Duration::from_secs(3 * 86_400)
    );
    assert_eq!(c.worktree.cleanup_disposable, ["target", ".cache"]);
    assert_eq!(c.ui.text_size, 17);
    assert_eq!(c.status_bar.usage_style, UsageMeters::Stacked);
    assert_eq!(config("").status_bar.usage_style, UsageMeters::Columns);
    assert_eq!(c.ui.inactive_pane_opacity, 0.8);
    assert_eq!(c.ui.window_decorations, WindowDecorations::Server);
    assert_eq!(config("").ui.window_decorations, WindowDecorations::Client);
    assert!(c.ui.keep_running);
    assert!(!config("").ui.keep_running);
    assert!(c.ui.detailed_steps);
    assert!(!config("").ui.detailed_steps);
    assert_eq!(config("").ui.inactive_pane_opacity, 0.62);
    assert_eq!(
        config("ui: { inactive_pane_opacity: 1 }")
            .ui
            .inactive_pane_opacity,
        1.
    );
    assert_eq!(c.terminal.popup_size, SizeSpec::Dims(Dims::percent(90)));
    assert_eq!(
        config("").terminal.popup_size,
        SizeSpec::Preset(POPUP_SHELL_PRESET.into())
    );
    assert_eq!(c.terminal.popup_scope, PopupScope::Global);
    assert_eq!(config("").terminal.popup_scope, PopupScope::Worktree);
    assert!(!c.ui.project_icons);
    assert!(config("").ui.project_icons);
    assert_eq!(c.ui.project_icon_size, 22);
    assert_eq!(config("").ui.project_icon_size, 18);
    assert_eq!(c.banners, crate::BannerScope::NeedsYou);
    assert_eq!(Config::default().banners, crate::BannerScope::Everything);
    assert!(!c.updates.check);
    assert!(Config::default().updates.check);
    assert_eq!(c.agents.idle_stop, None);
    assert_eq!(
        Config::default().agents.idle_stop,
        Some(Duration::from_secs(3600))
    );
    assert!(c.agents.idle_compact);
    assert!(!Config::default().agents.idle_compact);
    assert!(!c.agents.auto_continue);
    assert!(Config::default().agents.auto_continue);
    assert_eq!(c.agents.default_harness, Some(Harness::OpenCode));
    assert_eq!(config("").agents.default_harness, None);
    assert_eq!(c.power.keep_awake, KeepAwake::Off);
    assert_eq!(Config::default().power.keep_awake, KeepAwake::WhileWorking);
    assert_eq!(c.sidebar.outside_processes, crate::OutsideProcesses::All);
    assert_eq!(
        Config::default().sidebar.outside_processes,
        crate::OutsideProcesses::None
    );
    assert!(c.sidebar.hide_project_chevrons);
    assert!(!config("").sidebar.hide_project_chevrons);
    assert!(c.sidebar.compact_worktrees);
    assert!(!config("").sidebar.compact_worktrees);
    assert_eq!(c.sidebar.sort, crate::SidebarSort::Activity);
    assert_eq!(Config::default().sidebar.sort, crate::SidebarSort::Manual);
    let prompt = c.changes.commit_prompt;
    assert_eq!(prompt.as_deref(), Some("Commit it.\nDon't push."));
    let prompt = c.changes.review_prompt;
    assert_eq!(prompt.as_deref(), Some("Fix them.\nReply to each."));
    let empty = config("changes: { commit_prompt: '', review_prompt: '' }");
    assert_eq!(empty.changes, crate::Changes::default());
    assert!(c.devices.enabled);
    assert_eq!(c.devices.max, Some(2));
    assert!(!Config::default().devices.enabled);
    assert_eq!(Config::default().devices.max, None);
    for (text, level) in [
        ("auto", None),
        ("everything", Some(GithubLevel::Everything)),
        ("for_me", Some(GithubLevel::ForMe)),
        ("off", Some(GithubLevel::Off)),
    ] {
        let parsed = parse(&format!("github: {{ show_new: {text} }}"));
        assert_eq!(parsed.diagnostics, [], "{text}");
        assert_eq!(parsed.config.unwrap().github.show_new, level, "{text}");
    }
}

#[test]
fn a_bad_value_keeps_the_default_and_the_rest_apply() {
    let parsed = parse("editor: zed\nretention:\n  keep: soon\n  prune_every: 1m\n");
    let c = parsed.config.as_ref().unwrap();
    assert_eq!(c.retention.keep, Config::default().retention.keep);
    assert_eq!(c.retention.prune_every, Duration::from_secs(60));
    assert_eq!(c.editor.command.as_deref(), Some("zed"));
    assert_eq!(
        rendered(&parsed),
        ["config.yaml:3: retention.keep: expected a duration like 7d, 10m or 30s, not \"soon\""]
    );
    assert!(parsed.has_errors());
    assert_eq!(parsed.source("retention.keep"), Source::Default);
    assert_eq!(parsed.source("retention.prune_every"), Source::File);
}

#[test]
fn wrong_values_of_each_kind_are_errors() {
    for (text, message) in [
        ("editor: [a]", "editor: expected a command, not a list"),
        (
            "retention: { keep: 0s }",
            "retention.keep: must be longer than 0",
        ),
        (
            "retention: 5",
            "retention: expected a mapping, not a scalar",
        ),
        (
            "terminal: { scrollback: -1 }",
            "terminal.scrollback: expected a number of lines, not \"-1\"",
        ),
        (
            "terminal: { cursor_blink: yes }",
            "terminal.cursor_blink: expected true or false, not \"yes\"",
        ),
        (
            "terminal: { shell: sh }",
            "terminal.shell: expected an absolute path, not \"sh\"",
        ),
        #[cfg(unix)]
        (
            "terminal: { shell: /nonexistent/sh }",
            "terminal.shell: /nonexistent/sh: No such file or directory (os error 2)",
        ),
        #[cfg(unix)]
        (
            "terminal: { shell: /etc }",
            "terminal.shell: /etc is not an executable file",
        ),
        (
            "ui: { text_size: 10 }",
            "ui.text_size: expected a text size from 11 to 22, not \"10\"",
        ),
    ] {
        let parsed = parse(text);
        assert_eq!(parsed.config, Some(Config::default()), "{text}");
        assert_eq!(
            rendered(&parsed),
            [format!("config.yaml:1: {message}")],
            "{text}"
        );
    }
}

#[test]
fn a_null_value_is_no_value() {
    let parsed = parse("editor:\nretention: ~\n");
    let defaults = Parsed::defaults();
    assert_eq!(
        (parsed.config, parsed.sources, parsed.diagnostics),
        (defaults.config, defaults.sources, defaults.diagnostics)
    );
}

#[test]
fn unknown_keys_warn_and_apply_the_rest() {
    let parsed = parse("editr: zed\nretention:\n  kep: 1d\n  keep: 2d\n");
    assert_eq!(
        parsed.config.as_ref().unwrap().retention.keep,
        Duration::from_secs(2 * 86_400)
    );
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:1: warning: editr: unknown key",
            "config.yaml:3: warning: retention.kep: unknown key",
        ]
    );
    assert!(!parsed.has_errors());
}

#[test]
fn a_syntax_error_applies_nothing() {
    let parsed = parse("editor: zed\nretention: [1d\n");
    assert_eq!(parsed.config, None);
    assert_eq!(parsed.diagnostics.len(), 1);
    let d = &parsed.diagnostics[0];
    assert_eq!(d.severity, Severity::Error);
    assert_eq!(d.key, None);
    assert!(d.line.is_some(), "{d:?}");
}

#[test]
fn the_channel_entry_overrides_the_top_level() {
    let parsed = parse(
        "channels:\n  dev-x:\n    retention: { keep: 1h }\n  stable:\n    editor: code\n\
         retention:\n  keep: 3d\n  prune_every: 5m\neditor: zed\n",
    );
    let c = parsed.config.as_ref().unwrap();
    assert_eq!(c.retention.keep, Duration::from_secs(3600));
    assert_eq!(c.retention.prune_every, Duration::from_secs(300));
    assert_eq!(c.editor.command.as_deref(), Some("zed"));
    assert_eq!(parsed.source("retention.keep"), Source::Channel);
    assert_eq!(parsed.source("retention.prune_every"), Source::File);
    assert_eq!(parsed.source("terminal.shell"), Source::Default);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
}

#[test]
#[cfg(unix)]
fn paths_expand_home() {
    assert_eq!(
        expand_home("~/bin/sh", Path::new(HOME)),
        Path::new("/home/u/bin/sh")
    );
    assert_eq!(expand_home("~", Path::new(HOME)), Path::new(HOME));
    assert_eq!(expand_home("/x/~/y", Path::new(HOME)), Path::new("/x/~/y"));
    let home = tempfile::tempdir().unwrap();
    let shell = home.path().join("sh");
    fs::write(&shell, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
    let parsed = super::parse("terminal: { shell: ~/sh }", "x", home.path());
    assert_eq!(parsed.config.unwrap().terminal.shell, Some(shell));
}

#[test]
fn the_path_follows_chasm_config_then_xdg_then_home() {
    let home = Path::new(HOME);
    let vars = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    };
    assert_eq!(
        path(vars(&[]), home),
        home.join(".config/chasm/config.yaml")
    );
    assert_eq!(
        path(vars(&[("XDG_CONFIG_HOME", HOME)]), home),
        home.join("chasm/config.yaml")
    );
    assert_eq!(
        path(vars(&[("XDG_CONFIG_HOME", "rel")]), home),
        home.join(".config/chasm/config.yaml")
    );
    assert_eq!(
        path(
            vars(&[("XDG_CONFIG_HOME", HOME), (CONFIG_ENV, "/c.yaml")]),
            home
        ),
        Path::new("/c.yaml")
    );
}

#[test]
fn a_missing_file_is_every_default() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        load_with_fonts(
            &dir.path().join("config.yaml"),
            "x",
            dir.path(),
            &env(dir.path(), dir.path()),
            &NoFonts,
            Themes::default()
        ),
        Parsed::defaults()
    );
    let unreadable = load(dir.path(), "x", dir.path());
    assert_eq!(unreadable.config, None);
    assert!(unreadable.has_errors());
}

#[test]
fn a_default_mode_is_one_of_its_harness_s_modes() {
    let parsed = parse(
        "agents:\n  default_mode:\n    claude: bypassPermissions\n    agy: plan\n    \
         codex: plan\n    pi: default\n    opencode: plan\n",
    );
    let c = parsed.config.as_ref().unwrap();
    assert_eq!(
        c.agents.default_mode,
        BTreeMap::from([
            (Harness::Claude, AgentMode::Bypass),
            (Harness::Agy, AgentMode::Plan),
            (Harness::OpenCode, AgentMode::Plan),
        ])
    );
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:5: agents.default_mode.codex: expected one of default, \
             acceptEdits, auto, bypassPermissions, not \"plan\"",
            "config.yaml:6: warning: agents.default_mode.pi: unknown key",
        ]
    );
}

#[test]
fn hiding_older_claude_models_is_opt_in_and_apart_from_codexs() {
    let hidden = |yaml: &str| {
        let agents = config(yaml).agents;
        (
            agents.hide_older_claude_models,
            agents.hide_older_codex_models,
        )
    };
    let enabled = "agents:\n  hide_older_models:\n    claude: true\n";
    assert_eq!(hidden(""), (false, false));
    assert_eq!(hidden(enabled), (true, false));
    assert_eq!(
        hidden("agents: { hide_older_models: { codex: true } }"),
        (false, true)
    );
    let overridden = format!(
        "{enabled}channels:\n  dev-x:\n    agents: {{ hide_older_models: {{ claude: false }} }}\n"
    );
    assert_eq!(hidden(&overridden), (false, false));
    let bad = parse("agents: { hide_older_models: { claude: sometimes } }");
    assert_eq!(
        rendered(&bad),
        [
            "config.yaml:1: agents.hide_older_models.claude: expected true or false, not \"sometimes\"",
        ]
    );
}

#[test]
fn agent_presets_are_checked_against_their_harness() {
    let parsed = parse(
        "agents:\n  presets:\n    fast: { model: opus, effort: low }\n    \
         rev: { harness: codex }\n    bad: { harness: agy, effort: max }\n    \
         odd: { harness: pi, model: nope }\n    \"a b\": {}\n    \
         new: { model: claude-mythos-6 }\n",
    );
    let presets = &parsed.config.as_ref().unwrap().agents.presets;
    // Claude's models are checked against those it lists when a preset
    // starts an agent; a name of the form it takes passes here.
    assert_eq!(presets.keys().collect::<Vec<_>>(), ["fast", "new", "rev"]);
    assert_eq!(presets["rev"].harness, Some(Harness::Codex));
    assert_eq!(presets["fast"].model.as_deref(), Some("opus"));
    assert_eq!(rendered(&parsed).len(), 3, "{:?}", rendered(&parsed));
}

#[test]
fn editor_takes_a_file_template_and_where_it_runs() {
    let parsed = parse(
        "editor:\n  command: nvim\n  file: nvim +{line} {path}\n  in: split-right\n  keep: true\n  size: 90%\n",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", rendered(&parsed));
    let editor = parsed.config.unwrap().editor;
    assert_eq!(editor.command.as_deref(), Some("nvim"));
    assert_eq!(editor.file.unwrap().words, ["nvim", "+{line}", "{path}"]);
    assert_eq!(editor.place, crate::Place::SplitRight);
    assert!(editor.keep);
    assert!(editor.size.is_some());

    // A channel's editor replaces the whole of it.
    let parsed = parse(
        "editor: { file: 'nvim {path}', in: split-down }\nchannels: { dev-x: { editor: zed } }\n",
    );
    let editor = parsed.config.unwrap().editor;
    assert_eq!(editor.command.as_deref(), Some("zed"));
    assert_eq!(editor.file, None);
    assert_eq!(editor.place, crate::Place::Auto);

    for (text, message) in [
        (
            "editor: { in: left }",
            "editor: in: expected one of auto, split-right, split-down, tab, popup, app, not \"left\"",
        ),
        (
            "editor: { file: 'nvim +{line}' }",
            "editor: file: the command needs {path} for the file",
        ),
        (
            "editor: { file: 'nvim {file}' }",
            "editor: file: unknown placeholder {file}",
        ),
        (
            "editor: { keep: 1 }",
            "editor: keep: expected true or false",
        ),
        ("editor: { wait: true }", "editor: wait: unknown key"),
    ] {
        let parsed = parse(text);
        let got = rendered(&parsed);
        assert!(
            got.len() == 1 && got[0].contains(message),
            "{text}: {got:?}"
        );
        // A wrong editor keeps the default.
        assert_eq!(parsed.config.unwrap().editor, crate::Editor::default());
    }
}

#[test]
fn a_wrong_name_in_the_status_bar_costs_only_itself() {
    let parsed = parse(
        "status_bar:\n  left:\n    - agents\n    - memroy\n    - a/b.sh\n    - disk.sh\n    \
         - agents\n  right:\n    - usage\n    - disk.sh\n    - [x]\n",
    );
    let layout = parsed.config.as_ref().unwrap().status_bar.layout();
    let names = |side: &[BarEntry]| show_entries(side);
    assert_eq!(names(&layout.left), "[agents, disk.sh]");
    assert_eq!(names(&layout.right), "[usage]");
    assert_eq!(parsed.source("status_bar.left"), Source::File);
    let problems = rendered(&parsed);
    assert_eq!(problems.len(), 5, "{problems:#?}");
    assert!(problems[0].starts_with(
        "config.yaml:4: status_bar.left: nothing is called \"memroy\": Chasm's own are connection,"
    ));
    assert!(problems[1].starts_with("config.yaml:5: status_bar.left: \"a/b.sh\" isn't"));
    assert_eq!(
        problems[2],
        "config.yaml:7: status_bar.left: agents is already in status_bar.left"
    );
    assert_eq!(
        problems[3],
        "config.yaml:10: status_bar.right: disk.sh is already in status_bar.left"
    );
    assert!(problems[4].starts_with("config.yaml:11: status_bar.right: expected a name such as"));

    // A channel's list replaces the file's for its side.
    let parsed = parse(
        "status_bar: { left: [a.sh], right: [b.sh] }\nchannels:\n  dev-x:\n    status_bar: { right: [a.sh] }\n",
    );
    assert_eq!(
        rendered(&parsed),
        ["config.yaml:4: channels.dev-x.status_bar.right: a.sh is already in status_bar.left"]
    );
}

#[test]
fn show_lists_each_named_entry_with_its_source() {
    let parsed = parse(
        "popups:\n  p: { command: a }\n  q: { command: q, size: { width: 120, height: 30% } }\n\
         popup_sizes: { wide: { width: 100, height: 20 } }\n\
         keys:\n  prefix:\n    ctrl-y: popup p\n    ctrl-g: popup p --x\n    x: none\n\
         agents: { presets: { fast: { model: haiku } } }\n\
         profiles:\n  work: { env: { API_KEY: secret-value } }\n\
         channels:\n  dev-x:\n    popups:\n      p: { command: b }\n    keys:\n      prefix:\n        ctrl-y: none\n",
    );
    assert_eq!(parsed.diagnostics, []);
    let shown = show(parsed.config.as_ref().unwrap(), &parsed);
    let line = |key: &str| {
        let s = shown.iter().find(|s| s.key == key);
        let s = s.unwrap_or_else(|| panic!("no {key} in {shown:?}"));
        (s.value.as_str(), s.source)
    };
    assert_eq!(line("keys.prefix.ctrl-y"), ("none", Source::Channel));
    assert_eq!(line("keys.prefix.ctrl-g"), ("popup p --x", Source::File));
    assert_eq!(line("keys.prefix.x"), ("none", Source::File));
    assert_eq!(line("keys.prefix.c"), ("new-shell-tab", Source::Default));
    assert_eq!(
        line("keys.prefix_key"),
        (DEFAULT_PREFIX_KEY, Source::Default)
    );
    assert_eq!(
        line(if cfg!(not(target_os = "macos")) {
            "keys.direct.ctrl-shift-t"
        } else {
            "keys.direct.cmd-t"
        }),
        ("new-agent-tab", Source::Default)
    );
    assert_eq!(line("popups.p.command"), ("b", Source::Channel));
    assert_eq!(line("popups.p.size"), ("medium", Source::Channel));
    assert_eq!(line("popups.q.command"), ("q", Source::File));
    assert_eq!(
        line("popups.q.size"),
        ("{ width: 120, height: 30% }", Source::File)
    );
    assert_eq!(
        line("popup_sizes.wide"),
        ("{ width: 100, height: 20 }", Source::File)
    );
    assert_eq!(line("agents.presets.fast.model"), ("haiku", Source::File));
    assert_eq!(line("profiles.work.env"), ("[API_KEY]", Source::File));
    assert!(shown.iter().all(|s| !s.value.contains("secret-value")));
}

#[test]
fn keys_popups_and_sizes_are_read() {
    let parsed = parse(
        "popups:\n  files:\n    command: chasm-file-picker\n    size: 60%\n  add:\n    command: aven tui\n    size: { width: 120, height: 30% }\n    dir: worktree\n    paste: typed\n    title: add a task\n  big:\n    command: top\n    size: large\n\
         popup_sizes:\n  large: 70%\n  wide: { width: 100, height: 20 }\n\
         keys:\n  prefix_key: ctrl-space\n  prefix:\n    ctrl-f: popup files --zoxide\n    x: none\n    c: toggle-zoom\n  direct:\n    cmd-shift-e: popup add\n",
    );
    assert_eq!(rendered(&parsed), Vec::<String>::new());
    let c = parsed.config.unwrap();
    assert_eq!(c.keys.prefix_key.as_deref(), Some("ctrl-space"));
    assert_eq!(
        c.keys.prefix["ctrl-f"],
        KeyBinding::Popup {
            name: "files".into(),
            args: "--zoxide".into()
        }
    );
    assert_eq!(c.keys.prefix["x"], KeyBinding::None);
    assert_eq!(c.keys.direct.len(), 1);
    let files = &c.popups["files"];
    assert_eq!(files.size, SizeSpec::Dims(Dims::percent(60)));
    assert_eq!(files.dir, Dir::Pane);
    assert_eq!(files.paste, Paste::Paste);
    let add = &c.popups["add"];
    assert_eq!(
        add.size,
        SizeSpec::Dims(Dims {
            width: Dim::Cells(120),
            height: Dim::Percent(30)
        })
    );
    assert_eq!(add.dir, Dir::Worktree);
    assert_eq!(add.paste, Paste::Typed);
    assert_eq!(add.title.as_deref(), Some("add a task"));
    assert_eq!(files.title, None);
    assert_eq!(c.popups["big"].size, SizeSpec::Preset("large".into()));
    assert_eq!(c.popup_sizes["large"], Dims::percent(70));
}

#[test]
fn bad_keys_and_popups_are_errors_that_leave_the_default() {
    for (text, message) in [
        #[cfg(not(target_os = "macos"))]
        (
            "keys: { prefix_key: ctrl-v }",
            "keys.prefix_key: \"ctrl-v\" can't be the prefix: the app needs it",
        ),
        #[cfg(target_os = "macos")]
        (
            "keys: { prefix_key: cmd-v }",
            "keys.prefix_key: \"cmd-v\" can't be the prefix: the app needs it",
        ),
        (
            "keys: { prefix_key: f }",
            "keys.prefix_key: \"f\" would take a plain key as the prefix; use one with ctrl, alt or cmd",
        ),
        (
            "keys: { prefix: { x: bogus } }",
            "keys.prefix.x: expected a command, `popup <name>` or `none`, not \"bogus\"",
        ),
        (
            "keys: { prefix: { hyper-x: none } }",
            "keys.prefix.hyper-x: expected a key like ctrl-f or cmd-shift-e, not \"hyper-x\"",
        ),
        (
            "keys: { prefix: { ctrl-f: popup nope } }",
            "keys.prefix.ctrl-f: no popup named \"nope\"",
        ),
        (
            "popups: { a: { size: 60% } }",
            "popups.a: a popup needs a command",
        ),
        (
            "popups: { a: { command: null, size: 60% } }",
            "popups.a: a popup needs a command",
        ),
        (
            "popups: { a: { command: x, size: 120% } }",
            "popups.a.size: expected a size like 60% or 120 cells, not \"120%\"",
        ),
        (
            "popups: { a: { command: x, size: { width: 5 } } }",
            "popups.a.size: a size needs both width and height",
        ),
        (
            "popups: { a: { command: x, paste: sometimes } }",
            "popups.a.paste: expected paste or typed, not \"sometimes\"",
        ),
        ("popups: [a]", "popups: expected a mapping, not a list"),
    ] {
        let parsed = parse(text);
        let c = parsed.config.as_ref().unwrap();
        assert_eq!(c.keys, Keys::default(), "{text}");
        assert!(
            rendered(&parsed).iter().any(|d| d.ends_with(message)),
            "{text}: {:?}",
            rendered(&parsed)
        );
    }
}

#[test]
fn a_direct_key_that_is_the_prefix_key_is_dropped() {
    let parsed = parse(
        "keys:\n  prefix_key: ctrl-f\n  direct:\n    ctrl-f: split-right\n    cmd-j: split-down\n",
    );
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:4: keys.direct.ctrl-f: is the prefix key; bind it under keys.prefix, \
          or change keys.prefix_key"
        ]
    );
    let keys = parsed.config.unwrap().keys;
    assert!(!keys.direct.contains_key("ctrl-f"));
    assert_eq!(keys.line_of(true, "ctrl-f"), None);
    assert!(keys.direct.contains_key("cmd-j"));
    // Under another prefix key, ctrl-f is free.
    let parsed = parse("keys:\n  prefix_key: ctrl-space\n  direct:\n    ctrl-f: split-right\n");
    assert!(!parsed.has_errors());
}

/// The keys that scroll a terminal, or send from it, work in one alone, whatever their
/// modifiers, and leave the composer its own.
#[test]
fn keys_of_a_terminal_are_a_terminals_alone() {
    let parsed = parse(
        "keys:\n  direct:\n    alt-x: terminal-page-up\n    ctrl-u: terminal-top\n    alt-s: terminal-send-to-chat\n  composer:\n    shift-home: send\n    cmd-home: send\n    alt-x: send\n    alt-s: send\n",
    );
    assert_eq!(rendered(&parsed), Vec::<String>::new());
    let bound = parsed.config.unwrap().keys.composer_bindings();
    for key in ["shift-home", "cmd-home", "alt-x", "alt-s"] {
        assert!(bound.iter().any(|(k, _)| k == key), "{key}");
    }
}

#[test]
fn one_key_written_two_ways_warns_and_the_later_wins() {
    let parsed = parse(
        "keys:\n  direct:\n    cmd-shift-e: split-right\n    shift-cmd-e: split-down\n    cmd-j: none\n    cmd-j: none\n",
    );
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:4: warning: keys.direct.shift-cmd-e: is the same key as \
          keys.direct.cmd-shift-e (line 3); this line wins"
        ]
    );
    let keys = parsed.config.unwrap().keys;
    assert_eq!(keys.direct.len(), 2);
    assert_eq!(
        keys.direct["shift-cmd-e"],
        KeyBinding::Command("split-down".into())
    );
    assert_eq!(keys.line_of(true, "cmd-shift-e"), Some(4));
}

/// Installed font families, `None` for none listed; those named in
/// `proportional` aren't monospaced.
struct TestFonts {
    installed: Option<Vec<String>>,
    proportional: Vec<String>,
}

impl Fonts for TestFonts {
    fn installed(&self) -> Option<Vec<String>> {
        self.installed.clone()
    }

    fn monospaced(&self, family: &str) -> bool {
        !self.proportional.iter().any(|f| f == family)
    }
}

/// No fonts may be asked about.
struct NoFonts;

impl Fonts for NoFonts {
    fn installed(&self) -> Option<Vec<String>> {
        panic!("listed the installed fonts")
    }

    fn monospaced(&self, _: &str) -> bool {
        panic!("asked about a font")
    }
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

/// `text` read with `installed` as the installed font families, all
/// monospaced.
fn parse_fonts(text: &str, installed: &[&str]) -> Parsed {
    let fonts = TestFonts {
        installed: Some(names(installed)),
        proportional: Vec::new(),
    };
    super::parse_with_fonts(text, "dev-x", Path::new(HOME), &fonts)
}

/// Ghostty's files under `home` and `xdg` only, without bundled themes.
fn env(home: &Path, xdg: &Path) -> ghostty::Env {
    ghostty::Env {
        home: home.to_owned(),
        xdg: xdg.to_owned(),
        theme_dirs: Vec::new(),
    }
}

fn from_home(home: &Path) -> Parsed {
    load_with_fonts(
        &home.join("config.yaml"),
        "dev-x",
        home,
        &env(home, &home.join("xdg")),
        &TestFonts {
            installed: Some(names(&["Menlo", "Iosevka", "Courier New", "Helvetica"])),
            proportional: names(&["Helvetica"]),
        },
        Themes::default(),
    )
}

#[test]
fn terminal_defaults_follow_ghostty_in_file_order_then_alacritty() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let ghostty = home.join("xdg").join("ghostty");
    fs::create_dir_all(&ghostty).unwrap();
    fs::write(
        home.join("xdg/alacritty.toml"),
        "[font]\nnormal = { family = 'Courier New' }\nsize = 19",
    )
    .unwrap();
    fs::write(ghostty.join("config"), "# font-family = Menlo\nfont-family = Missing\nfont-family = Helvetica\nfont-family = \"iosevka\"\n").unwrap();
    let config = ghostty.join("config.ghostty");
    fs::write(&config, "font-family=Menlo").unwrap();
    let parsed = from_home(home);
    assert_eq!(parsed.diagnostics, []);
    assert_eq!(parsed.source("terminal.font_family"), Source::Ghostty);
    assert_eq!(parsed.config.unwrap().terminal.font.family, ["Iosevka"]);
    fs::write(&config, "font-family =\nfont-family=Menlo").unwrap();
    assert_eq!(
        from_home(home).config.unwrap().terminal.font.family,
        ["Menlo"]
    );
    fs::write(
        &config,
        "font-family = \"\"\nfont-family-bold=Menlo\nfont-family=Helvetica",
    )
    .unwrap();
    let parsed = from_home(home);
    assert_eq!(parsed.diagnostics, []);
    assert_eq!(parsed.source("terminal.font_family"), Source::Alacritty);
    let mut expected = Config::default();
    expected.terminal.font.family = names(&["Courier New"]);
    assert_eq!(parsed.config.unwrap(), expected);

    let unlisted = TestFonts {
        installed: None,
        proportional: vec![],
    };
    assert_eq!(
        load_with_fonts(
            &home.join("config.yaml"),
            "dev-x",
            home,
            &env(home, &home.join("xdg")),
            &unlisted,
            Themes::default()
        ),
        Parsed::defaults()
    );
}

#[test]
fn explicit_families_win_and_diagnostics_name_the_effective_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::write(
        home.join(".alacritty.toml"),
        "font.normal.family = 'Iosevka'",
    )
    .unwrap();
    let chasm = home.join("config.yaml");
    fs::write(&chasm, "terminal: {font_size: 15, line_height: 1.2}").unwrap();
    let font = from_home(home).config.unwrap().terminal.font;
    assert_eq!(font.family, ["Iosevka"]);
    assert_eq!(font.size, 15.);
    assert_eq!(font.line_height, 1.2);
    fs::write(&chasm, "terminal: {font_family: Menlo}").unwrap();
    let parsed = from_home(home);
    assert_eq!(parsed.source("terminal.font_family"), Source::File);
    assert_eq!(parsed.config.unwrap().terminal.font.family, ["Menlo"]);
    fs::write(&chasm, "terminal: {font_family: Menlo}\nchannels:\n  dev-x:\n    terminal: {font_family: [Courier New, Menlo]}").unwrap();
    let parsed = from_home(home);
    assert_eq!(parsed.source("terminal.font_family"), Source::Channel);
    assert_eq!(
        parsed.config.unwrap().terminal.font.family,
        ["Courier New", "Menlo"]
    );
    fs::write(&chasm, "terminal: {font_family: Missing}").unwrap();
    let parsed = from_home(home);
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:1: warning: terminal.font_family: font family \"Missing\" is not installed; using \"Iosevka\""
        ]
    );
    assert_eq!(parsed.source("terminal.font_family"), Source::Alacritty);
    fs::write(&chasm, "terminal: {font_family: []}").unwrap();
    let parsed = from_home(home);
    assert!(parsed.has_errors());
    assert_eq!(parsed.config.unwrap().terminal.font.family, ["Iosevka"]);
}

#[test]
fn unsuitable_external_files_silently_leave_the_stack_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let ghostty = home.join("xdg/ghostty/config");
    fs::create_dir_all(&ghostty).unwrap();
    fs::write(home.join(".alacritty.toml"), "font.normal.family = 'Menlo'").unwrap();
    let alacritty = home.join("xdg/alacritty.toml");
    for text in [
        "[font.normal",
        "font.normal.family = 3",
        "font.normal.family = 'Missing'",
        "font.normal.family = 'Helvetica'",
        "[font.bold]\nfamily='Menlo'",
    ] {
        fs::write(&alacritty, text).unwrap();
        assert_eq!(from_home(home), Parsed::defaults());
    }
    fs::remove_dir(&ghostty).unwrap();
    fs::write(&ghostty, b"font-family=Menlo\n\xff").unwrap();
    assert_eq!(from_home(home), Parsed::defaults());
    fs::write(
        &ghostty,
        format!("font-family=Menlo\n#{}", "x".repeat(300_000)),
    )
    .unwrap();
    assert_eq!(from_home(home), Parsed::defaults());
    fs::remove_file(&ghostty).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/dev/zero", &ghostty).unwrap();
    assert_eq!(from_home(home), Parsed::defaults());
}

#[test]
fn a_font_family_not_installed_warns_and_the_next_is_used() {
    let parsed = parse_fonts(
        "terminal:\n  font_family:\n    - Nope Mono\n    - menlo\n    - Gone\n    - Menlo\n",
        &["Menlo", "Monaco"],
    );
    assert!(!parsed.has_errors());
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:3: warning: terminal.font_family: font family \"Nope Mono\" is not installed; using \"Menlo\"",
            "config.yaml:5: warning: terminal.font_family: font family \"Gone\" is not installed; using \"Menlo\"",
        ]
    );
    let c = parsed.config.as_ref().unwrap();
    assert_eq!(c.terminal.font.family, ["Menlo"]);
    assert_eq!(parsed.source("terminal.font_family"), Source::File);
}

#[test]
fn unlisted_fonts_are_kept_as_written() {
    let parsed = super::parse_with_fonts(
        "terminal: { font_family: [A, B] }\n",
        "dev-x",
        Path::new(HOME),
        &TestFonts {
            installed: None,
            proportional: names(&["A"]),
        },
    );
    assert_eq!(parsed.diagnostics, []);
    assert_eq!(parsed.config.unwrap().terminal.font.family, ["A", "B"]);
}

#[test]
fn bad_terminal_font_values_are_errors_that_keep_the_default() {
    for (text, message) in [
        (
            "terminal: { font_family: [] }",
            "terminal.font_family: expected a font family or a list of them, not an empty list",
        ),
        (
            "terminal: { font_family: [Menlo, ''] }",
            "terminal.font_family: expected a font family or a list of them, not an empty string",
        ),
        (
            "terminal: { font_family: { a: b } }",
            "terminal.font_family: expected a font family or a list of them, not a mapping",
        ),
        (
            "terminal: { font_size: 5 }",
            "terminal.font_size: expected a size in points from 6 to 72, not \"5\"",
        ),
        (
            "terminal: { font_size: big }",
            "terminal.font_size: expected a size in points from 6 to 72, not \"big\"",
        ),
        (
            "terminal: { font_size: .nan }",
            "terminal.font_size: expected a size in points from 6 to 72, not \".nan\"",
        ),
        (
            "terminal: { line_height: 0.5 }",
            "terminal.line_height: expected a multiple of the font size from 1 to 3, not \"0.5\"",
        ),
    ] {
        let parsed = parse_fonts(text, &["Menlo"]);
        assert_eq!(
            parsed.config.as_ref().unwrap().terminal.font,
            TerminalFont::default(),
            "{text}"
        );
        assert_eq!(
            rendered(&parsed),
            [format!("config.yaml:1: {message}")],
            "{text}"
        );
    }
}

#[test]
fn titles_are_generated_with_haiku_unless_set_otherwise() {
    let c = Config::default();
    assert!(c.titles.generate);
    assert_eq!(c.titles.harness, None);
    assert_eq!(c.titles.candidates(), Titles::HARNESSES);
    assert_eq!(c.titles.model(Harness::Claude), Some("haiku"));
    assert_eq!(c.titles.model(Harness::Pi), None);
    let c = config("titles: { generate: false, model: claude-haiku-5-5 }\n");
    assert!(!c.titles.generate);
    assert_eq!(c.titles.model(Harness::Claude), Some("claude-haiku-5-5"));
    assert_eq!(
        config("titles: { model: '  ' }\n")
            .titles
            .model(Harness::Claude),
        Some("haiku")
    );
    assert_eq!(
        config("titles: { model: '--help' }\n")
            .titles
            .model(Harness::Claude),
        Some("haiku")
    );
    let c = config("titles: { harness: codex }\n");
    assert_eq!(c.titles.harness, Some(Harness::Codex));
    assert_eq!(c.titles.candidates(), [Harness::Codex]);
    assert_eq!(c.titles.model(Harness::Codex), None);
}

#[test]
fn direnv_is_on_unless_turned_off() {
    assert!(config("").agents.direnv);
    assert!(!config("agents: { direnv: false }\n").agents.direnv);
}

#[test]
fn hidden_sources_default_to_consult_llm_and_read_both_harness_forms() {
    let home = Path::new(HOME);
    let none = |_: &str| None;
    let defaults = Config::default().history.hidden_sources(none, home);
    assert_eq!(
        defaults[0].path,
        Path::new(HOME).join(".local/state/consult-llm/sessions/history.jsonl")
    );
    assert!(!defaults[0].dir);
    assert_eq!(
        defaults[1].path,
        Path::new(HOME).join(".local/state/consult-llm/sessions/active")
    );
    assert!(defaults[1].dir);
    let state = |v: &str| (v == "XDG_STATE_HOME").then(|| OsString::from(HOME));
    let moved = Config::default().history.hidden_sources(state, home);
    assert_eq!(
        moved[0].path,
        home.join("consult-llm/sessions/history.jsonl")
    );
    assert_eq!(moved[1].path, home.join("consult-llm/sessions/active"));

    let c = config(
        "history:\n  hidden_sources:\n\
         \x20   - path: ~/a.jsonl\n      id_field: sid\n      harness: claude\n\
         \x20   - path: ~/b.jsonl\n      id_field: tid\n      harness_field: kind\n\
         \x20     harness_values: { cx: codex }\n\
         \x20   - path: ~/c.jsonl\n      id_field: tid\n      harness_field: h\n\
         \x20   - dir: ~/runs\n      id_field: sid\n      harness: agy\n",
    );
    let sources = c.history.hidden_sources(none, home);
    assert_eq!(sources.len(), 4);
    assert_eq!(sources[0].path, Path::new(HOME).join("a.jsonl"));
    assert!(!sources[0].dir);
    assert_eq!(sources[3].path, Path::new(HOME).join("runs"));
    assert!(sources[3].dir);
    assert_eq!(
        sources[3].render(),
        format!(
            "{{dir: {}, id_field: sid, harness: agy}}",
            home.join("runs").display()
        )
    );
    let line = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
    assert_eq!(
        sources[0].session_of(&line(r#"{"sid":"abc"}"#)),
        Some((Harness::Claude, "abc".into()))
    );
    assert_eq!(
        sources[1].session_of(&line(r#"{"kind":"cx","tid":"t1"}"#)),
        Some((Harness::Codex, "t1".into()))
    );
    assert_eq!(
        sources[1].session_of(&line(r#"{"kind":"api","tid":"t1"}"#)),
        None
    );
    assert_eq!(
        sources[1].session_of(&line(r#"{"kind":"cx","tid":""}"#)),
        None
    );
    assert_eq!(sources[1].session_of(&line(r#"{"kind":"cx"}"#)), None);
    assert_eq!(
        sources[2].session_of(&line(r#"{"h":"pi","tid":"p"}"#)),
        Some((Harness::Pi, "p".into()))
    );
    assert_eq!(
        sources[2].session_of(&line(r#"{"h":"pi_cli","tid":"p"}"#)),
        None
    );
    assert!(
        config("history:\n  hidden_sources: []\n")
            .history
            .hidden_sources(none, home)
            .is_empty()
    );
}

#[test]
fn a_bad_hidden_source_is_an_error_that_keeps_the_default() {
    for (text, message) in [
        (
            "- {path: rel.jsonl, id_field: x, harness: claude}",
            "absolute path",
        ),
        ("- {path: ~/a, harness: claude}", "id_field is missing"),
        ("- {id_field: x, harness: claude}", "path or dir is missing"),
        (
            "- {path: ~/a, dir: ~/b, id_field: x, harness: claude}",
            "expected one path or dir",
        ),
        (
            "- {path: ~/a, id_field: x}",
            "expected harness or harness_field",
        ),
        (
            "- {path: ~/a, id_field: x, harness: gpt}",
            "expected one of",
        ),
        (
            "- {path: ~/a, id_field: x, harness: pi, harness_field: y}",
            "can't be set",
        ),
        (
            "- {path: ~/a, id_field: x, harness: pi, extra: 1}",
            "unknown key",
        ),
    ] {
        let parsed = parse(&format!("history:\n  hidden_sources:\n    {text}\n"));
        let out = rendered(&parsed).join("\n");
        assert!(out.contains(message), "{text}: {out}");
        assert!(out.contains("history.hidden_sources"), "{out}");
        assert_eq!(parsed.config.unwrap().history.hidden_sources, None);
    }
}

fn profiles(c: &Config) -> &[Profile] {
    c.profiles.as_deref().expect("profiles configured")
}

fn ids(c: &Config) -> Vec<&str> {
    profiles(c).iter().map(|p| p.id.as_str()).collect()
}

#[test]
fn profiles_are_read_with_defaults_and_home_expanded() {
    let parsed = parse(
        "profiles:\n  personal:\n    roots: [~/code]\n  work:\n    label: Acme Corp\n    color: '#AABBCC'\n    roots: [~/work, ~/w]\n    claude_dir: ~/.claude-work\n    pi_dir: ~/.pi-work/agent\n    codex_dir: ~/.codex-work\n    gh_config_dir: ~/.gh-work\n    env: { GEMINI_API_KEY: k, EMPTY: }\n    agy: false\n    codex: false\n    default: true\n",
    );
    let c = parsed.config.clone().unwrap();
    let [personal, work] = profiles(&c) else {
        panic!("{:?}", c.profiles)
    };
    assert_eq!(personal.id, "personal");
    assert_eq!(personal.label, "Personal");
    assert_eq!(personal.roots, [Path::new(HOME).join("code")]);
    assert_eq!(personal.claude_dir, Path::new(HOME).join(".claude"));
    assert_eq!(personal.pi_dir, Path::new(HOME).join(".pi/agent"));
    assert_eq!(personal.codex_dir, Path::new(HOME).join(".codex"));
    assert_eq!(personal.gh_config_dir, None);
    assert!(personal.agy && !personal.default);
    assert_eq!(work.label, "Acme Corp");
    assert_eq!(work.color, "#aabbcc");
    assert_ne!(personal.color, work.color);
    assert_eq!(
        work.roots,
        [Path::new(HOME).join("work"), Path::new(HOME).join("w")]
    );
    assert_eq!(work.claude_dir, Path::new(HOME).join(".claude-work"));
    assert_eq!(work.gh_config_dir, Some(Path::new(HOME).join(".gh-work")));
    assert_eq!(work.env["GEMINI_API_KEY"], "k");
    assert_eq!(work.env["EMPTY"], "");
    assert!(!work.agy && !work.codex && work.default);
    assert!(personal.codex);
    assert_eq!(default_profile(profiles(&c)).unwrap().id, "work");
    assert!(!parsed.has_errors(), "{:?}", rendered(&parsed));
    // Set directories that don't exist warn, on their own line; unset
    // ones are a harness not used.
    let shown = rendered(&parsed);
    assert!(
        shown.contains(&format!("config.yaml:8: warning: profiles.work.claude_dir: {} doesn't exist; sign in there once, chasm doesn't create it", work.claude_dir.display())),
        "{shown:?}"
    );
    assert!(
        !shown.iter().any(|d| d.contains("profiles.personal.")),
        "{shown:?}"
    );
    // Codex is off there, so its directory isn't looked for.
    assert!(
        !shown.iter().any(|d| d.contains("work.codex_dir")),
        "{shown:?}"
    );
    // Values stay out of debug output.
    assert!(!format!("{work:?}").contains("\"k\""));
}

#[test]
fn a_lone_profile_is_the_default_and_several_need_one() {
    let c = config("profiles:\n  solo:\n");
    assert!(profiles(&c)[0].default);
    let parsed = parse("profiles:\n  a: {}\n  b: {}\n");
    let c = parsed.config.clone().unwrap();
    assert!(profiles(&c)[0].default && !profiles(&c)[1].default);
    assert!(
        rendered(&parsed)
            .iter()
            .any(|d| d.contains("no profile has default: true; a is"))
    );
    let parsed = parse("profiles: { a: {}, b: { default: true }, c: { default: true } }\n");
    let c = parsed.config.clone().unwrap();
    let defaults: Vec<_> = profiles(&c)
        .iter()
        .filter(|p| p.default)
        .map(|p| &p.id)
        .collect();
    assert_eq!(defaults, ["b"]);
    assert!(parsed.has_errors());
}

#[test]
fn a_profile_with_an_error_is_left_out() {
    let parsed = parse(
        "profiles:\n  good: { default: true }\n  bad:\n    claude_dir: relative\n  env:\n    env: { CLAUDE_CONFIG_DIR: /x, OK: y }\n  chasm:\n    env: { CHASM_PROFILE: x }\n  'no way': {}\n  typo:\n    claud_dir: /x\n  nul:\n    env: { K: \"a\\0b\" }\n  good: {}\n",
    );
    let c = parsed.config.clone().unwrap();
    assert_eq!(ids(&c), ["good"]);
    let shown = rendered(&parsed);
    for expected in [
        "profiles.bad.claude_dir: expected an absolute directory",
        "profiles.bad: this profile isn't applied until its errors are fixed",
        "profiles.env.env.CLAUDE_CONFIG_DIR: is set with the profile's claude_dir",
        "profiles.chasm.env.CHASM_PROFILE: is chasm's own",
        "a profile's id is letters",
        "profiles.typo.claud_dir: unknown key",
        "profiles.nul.env.K: a variable can't hold a NUL",
        "profiles.good: is a profile already",
    ] {
        assert!(
            shown.iter().any(|d| d.contains(expected)),
            "{expected}: {shown:?}"
        );
    }
}

#[test]
fn profiles_all_in_error_are_none_not_the_implicit_one() {
    let c = config("profiles:\n  bad:\n    claude_dir: relative\n");
    assert_eq!(c.profiles, Some(Vec::new()));
}

#[test]
fn a_channel_s_profiles_replace_the_top_level_ones() {
    let parsed = parse(
        "profiles:\n  a: { claude_dir: ~/nope }\n  b: { default: true }\nchannels:\n  dev-x:\n    profiles:\n      c: {}\n",
    );
    let c = parsed.config.clone().unwrap();
    assert_eq!(ids(&c), ["c"]);
    // The replaced profiles' directories aren't checked.
    assert!(parsed.diagnostics.is_empty(), "{:?}", rendered(&parsed));
}

#[test]
fn sequences_are_bound_after_the_prefix_only() {
    let parsed =
        parse("keys:\n  prefix:\n    g d: toggle-zoom\n  direct:\n    cmd-g d: split-down\n");
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:5: keys.direct.cmd-g d: a direct key is one key; sequences go under keys.prefix"
        ]
    );
    let keys = parsed.config.unwrap().keys;
    assert!(keys.prefix.contains_key("g d"));
    assert_eq!(keys.line_of(false, "g d"), Some(3));
    let parsed = parse("keys:\n  prefix:\n    g d x: toggle-zoom\n");
    assert_eq!(
        rendered(&parsed),
        ["config.yaml:3: keys.prefix.g d x: expected one key or two, like a c, not \"g d x\""]
    );
}

#[test]
fn a_sequence_after_a_key_bound_alone_is_dropped() {
    let parsed =
        parse("keys:\n  prefix:\n    g: toggle-zoom\n    g d: split-down\n    g x: none\n");
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:4: keys.prefix.g d: never runs: g is bound alone (line 3), \
             so it runs before a key can follow"
        ]
    );
    let keys = parsed.config.unwrap().keys;
    assert!(!keys.prefix.contains_key("g d"));
    assert!(keys.prefix.contains_key("g"));
    // A key dropped for another error leaves its sequences be.
    let parsed = parse("keys:\n  prefix:\n    g: popup nope\n    g d: split-down\n");
    assert_eq!(
        rendered(&parsed),
        ["config.yaml:3: keys.prefix.g: no popup named \"nope\""]
    );
    assert!(parsed.config.unwrap().keys.prefix.contains_key("g d"));
}

#[test]
fn a_channel_key_replaces_the_sequences_it_overlaps() {
    let c = config(
        "keys:\n  prefix:\n    g d: split-down\n    h: split-right\n\
         channels:\n  dev-x:\n    keys:\n      prefix:\n        g: toggle-zoom\n        h x: split-down\n",
    );
    let keys: Vec<&str> = c.keys.prefix.keys().map(String::as_str).collect();
    assert_eq!(keys, ["g", "h x"]);
}

#[test]
fn without_a_prefix_the_prefix_keys_are_unbound_but_kept() {
    let parsed = parse("keys:\n  prefix_key: none\n  prefix:\n    x: toggle-zoom\n");
    let keys = parsed.config.unwrap().keys;
    assert_eq!(keys.prefix_key, None);
    assert!(keys.prefix_bindings().is_empty());
    assert!(keys.prefix.contains_key("x"));
    // A direct ctrl-f is free: nothing is armed by it.
    assert!(!parse("keys:\n  prefix_key: none\n  direct:\n    ctrl-f: split-right\n").has_errors());
}

#[test]
fn composer_keys_are_read_and_checked() {
    let parsed = parse(
        "keys:\n  composer:\n    enter: none\n    cmd-enter: send\n    alt-cmd-enter: steer\n",
    );
    assert_eq!(rendered(&parsed), Vec::<String>::new());
    let keys = parsed.config.unwrap().keys;
    let bound = keys.composer_bindings();
    let has = |k: &str, c: &str| bound.contains(&(k.to_owned(), KeyBinding::Command(c.to_owned())));
    assert!(!bound.iter().any(|(k, _)| k == "enter"));
    assert!(has("cmd-enter", "send") && has("alt-cmd-enter", "steer"));
    assert!(
        has(
            if cfg!(not(target_os = "macos")) {
                "ctrl-s"
            } else {
                "cmd-s"
            },
            "stash-draft"
        ) && has("escape", "stop")
    );
    for (text, message) in [
        (
            "keys:\n  composer:\n    x: send\n",
            "config.yaml:3: keys.composer.x: \"x\" types in the text field; use one with ctrl, alt or cmd",
        ),
        #[cfg(not(target_os = "macos"))]
        (
            "keys:\n  composer:\n    ctrl-v: send\n",
            "config.yaml:3: keys.composer.ctrl-v: \"ctrl-v\" can't be rebound: the text field needs it",
        ),
        #[cfg(target_os = "macos")]
        (
            "keys:\n  composer:\n    cmd-v: send\n",
            "config.yaml:3: keys.composer.cmd-v: \"cmd-v\" can't be rebound: the text field needs it",
        ),
        (
            "keys:\n  composer:\n    cmd-enter: split-right\n",
            "config.yaml:3: keys.composer.cmd-enter: expected send, steer, stash-draft, edit-queued, stop, cycle-agent, cycle-mode, increase-effort, decrease-effort, choose-location, choose-base or `none`, not \"split-right\"",
        ),
    ] {
        assert_eq!(rendered(&parse(text)), [message], "{text}");
    }
}

#[test]
fn scripts_bind_only_personal_names_without_arguments() {
    let parsed = parse(
        "scripts:\n  dev: {command: x}\n  bad: {command: ' '}\nkeys:\n  prefix:\n    d: script dev\n    b: script bad\n  direct:\n    cmd-d: script dev\n    cmd-y: script dev extra\nchannels:\n  dev-x:\n    scripts:\n      dev: {command: y}\n",
    );
    let issues = rendered(&parsed).join("\n");
    assert!(
        issues.contains("no script named")
            && issues.contains("script <name>")
            && issues.contains("empty string"),
        "{issues}"
    );
    let cfg = parsed.config.unwrap();
    assert_eq!(
        cfg.scripts["dev"],
        Script {
            title: "dev".into(),
            command: "y".into()
        }
    );
    assert_eq!(cfg.keys.prefix["d"], KeyBinding::Script("dev".into()));
    assert_eq!(cfg.keys.direct["cmd-d"], cfg.keys.prefix["d"]);
    assert!(!cfg.keys.prefix.contains_key("b"));
    assert!(!cfg.keys.direct.contains_key("cmd-y"));
}

#[test]
fn theme_keys_parse_override_and_diagnose() {
    // Defaults
    let defaults = config("");
    assert_eq!(defaults.ui.theme, ThemeSetting::Fixed(ThemeId::Default));
    assert_eq!(defaults.ui.light_theme, ThemeId::CatppuccinLatte);
    assert_eq!(defaults.ui.dark_theme, ThemeId::Default);

    // All valid slugs for ui.theme
    for &expected in ThemeSetting::ALL {
        let slug = expected.as_str();
        let parsed = parse(&format!("ui:\n  theme: {slug}\n"));
        assert!(
            parsed.diagnostics.is_empty(),
            "{slug}: {:?}",
            parsed.diagnostics
        );
        assert_eq!(parsed.config.unwrap().ui.theme, expected, "{slug}");
    }

    // All valid built-in slugs for ui.light_theme and ui.dark_theme
    for &id in ThemeId::ALL {
        let slug = id.as_str();
        let parsed = parse(&format!(
            "ui:\n  light_theme: {slug}\n  dark_theme: {slug}\n"
        ));
        assert!(
            parsed.diagnostics.is_empty(),
            "{slug}: {:?}",
            parsed.diagnostics
        );
        let cfg = parsed.config.unwrap();
        assert_eq!(cfg.ui.light_theme, id, "{slug}");
        assert_eq!(cfg.ui.dark_theme, id, "{slug}");
    }

    // Reject "system" for light_theme/dark_theme and unknown names, keeping other valid keys
    let parsed = parse(
        "ui:\n  theme: system\n  light_theme: system\n  dark_theme: unknown\n  text_size: 16\n",
    );
    let cfg = parsed.config.as_ref().unwrap();
    assert_eq!(cfg.ui.theme, ThemeSetting::System);
    assert_eq!(cfg.ui.light_theme, ThemeId::CatppuccinLatte);
    assert_eq!(cfg.ui.dark_theme, ThemeId::Default);
    assert_eq!(cfg.ui.text_size, 16);
    assert_eq!(parsed.source("ui.theme"), Source::File);
    assert_eq!(parsed.source("ui.light_theme"), Source::Default);
    assert_eq!(parsed.source("ui.dark_theme"), Source::Default);
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:3: ui.light_theme: expected a theme's name, not \"system\"; \
             Select theme… in the command palette lists them",
            "config.yaml:4: ui.dark_theme: expected a theme's name, not \"unknown\"; \
             Select theme… in the command palette lists them",
        ]
    );

    // A family's name and a misspelt one say what may be meant.
    let bad_theme = parse("ui:\n  theme: solarized\n  dark_theme: Tokio Night\n");
    assert_eq!(
        rendered(&bad_theme),
        [
            "config.yaml:2: ui.theme: expected a theme's name or system, not \"solarized\"; \
             did you mean solarized-dark or solarized-light?",
            "config.yaml:3: ui.dark_theme: expected a theme's name, not \"Tokio Night\"; \
             did you mean tokyo-night?",
        ]
    );

    // Non-scalar values are diagnosed cleanly
    let non_scalar = parse("ui:\n  theme: [default]\n  light_theme: { a: b }\n");
    assert_eq!(non_scalar.diagnostics.len(), 2);
    assert!(rendered(&non_scalar)[0].contains("not a list"));
    assert!(rendered(&non_scalar)[1].contains("not a mapping"));

    // Channel override precedence (and invalid channel value falls back to file value)
    let overridden = parse(
        "ui:\n  theme: catppuccin-mocha\n  light_theme: catppuccin-latte\n  dark_theme: catppuccin-frappe\n\
         channels:\n  dev-x:\n    ui:\n      theme: system\n      light_theme: default\n      dark_theme: catppuccin-macchiato\n",
    );
    assert!(
        overridden.diagnostics.is_empty(),
        "{:?}",
        overridden.diagnostics
    );
    let cfg = overridden.config.as_ref().unwrap();
    assert_eq!(cfg.ui.theme, ThemeSetting::System);
    assert_eq!(cfg.ui.light_theme, ThemeId::Default);
    assert_eq!(cfg.ui.dark_theme, ThemeId::CatppuccinMacchiato);
    assert_eq!(overridden.source("ui.theme"), Source::Channel);
    assert_eq!(overridden.source("ui.light_theme"), Source::Channel);
    assert_eq!(overridden.source("ui.dark_theme"), Source::Channel);

    let bad_channel = parse(
        "ui:\n  dark_theme: catppuccin-mocha\n\
         channels:\n  dev-x:\n    ui:\n      dark_theme: system\n",
    );
    assert_eq!(bad_channel.diagnostics.len(), 1);
    assert_eq!(
        bad_channel.diagnostics[0].key.as_deref(),
        Some("channels.dev-x.ui.dark_theme")
    );
    assert_eq!(
        bad_channel.config.as_ref().unwrap().ui.dark_theme,
        ThemeId::CatppuccinMocha
    );
    assert_eq!(bad_channel.source("ui.dark_theme"), Source::File);
}

/// A Ghostty config under `home/xdg/ghostty` with a theme of its own.
fn ghostty_fixture(home: &Path) -> PathBuf {
    let dir = home.join("xdg").join("ghostty");
    fs::create_dir_all(dir.join("themes")).unwrap();
    fs::write(
        dir.join("themes/Fixture"),
        "background = #202020\nforeground = c0c0c0\npalette = 1=#00ff00\npalette = 2=#0000ff\ncursor-color = #ff00ff\nfont-size = 30\n",
    )
    .unwrap();
    fs::write(
        dir.join("config"),
        "font-family = Iosevka\nfont-family = Missing\nfont-family = Menlo\nfont-size = 15\n\
         theme = Fixture\npalette = 1=#ff0000\nbackground = \"#101010\"\n\
         unfocused-split-opacity = 0.05\nconfig-file = ?extra\nconfig-file = ?absent\n",
    )
    .unwrap();
    fs::write(
        dir.join("extra"),
        "cursor-style-blink = false\nconfig-file = config\n",
    )
    .unwrap();
    dir
}

#[test]
fn terminals_follow_ghostty_under_explicit_keys() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let ghostty = ghostty_fixture(home);
    let chasm = home.join("config.yaml");
    fs::write(&chasm, "terminal: {theme: ghostty, font_size: 11}\n").unwrap();
    let parsed = from_home(home);
    assert_eq!(parsed.diagnostics, []);
    let config = parsed.config.clone().unwrap();
    let found = config.terminal.ghostty.as_deref().unwrap();
    assert_eq!(
        found.files,
        [ghostty.join("config"), ghostty.join("extra")].map(|p| p.display().to_string())
    );
    assert_eq!(found.theme.as_deref(), Some("Fixture"));
    let colors = found.dark;
    assert_eq!(found.light, colors);
    assert_eq!(colors.background, [0x10; 3]);
    assert_eq!(colors.foreground, [0xc0; 3]);
    assert_eq!(colors.ansi[1], [0xff, 0, 0], "the config's palette wins");
    assert_eq!(colors.ansi[2], [0, 0, 0xff], "the theme's fills in");
    assert_eq!(colors.ansi[3], [0xf0, 0xc6, 0x74], "Ghostty's default");
    assert_eq!(colors.cursor, [0xff, 0, 0xff]);
    assert_eq!(colors.cursor_text, [0x10; 3]);
    assert_eq!(colors.bold, colors.foreground);
    let font = &config.terminal.font;
    assert_eq!(font.family, ["Iosevka", "Menlo"]);
    assert_eq!(font.size, 11.);
    assert_eq!(font.line_height, TerminalFont::MIN_LINE_HEIGHT);
    assert!(!config.terminal.cursor_blink);
    assert_eq!(
        config.ui.inactive_pane_opacity, 0.15,
        "clamped as Ghostty does"
    );
    assert_eq!(parsed.source("terminal.font_size"), Source::File);
    for key in [
        "terminal.font_family",
        "terminal.line_height",
        "terminal.cursor_blink",
        "ui.inactive_pane_opacity",
    ] {
        assert_eq!(parsed.source(key), Source::Ghostty, "{key}");
    }
    for watched in [
        "config",
        "config.ghostty",
        "extra",
        "absent",
        "themes/Fixture",
    ] {
        assert!(parsed.watch.contains(&ghostty.join(watched)), "{watched}");
    }

    // Unset in Ghostty's config: Ghostty's defaults.
    fs::write(ghostty.join("config"), "theme = Fixture\n").unwrap();
    let config = from_home(home).config.unwrap();
    assert!(config.terminal.cursor_blink);
    assert_eq!(config.ui.inactive_pane_opacity, 0.7);
    assert_eq!(config.terminal.ghostty.unwrap().dark.background, [0x20; 3]);

    // `app` leaves every key and colour to chasm.
    fs::write(&chasm, "terminal: {theme: app}\n").unwrap();
    let parsed = from_home(home);
    assert_eq!(parsed.config.unwrap().terminal.ghostty, None);
    assert_eq!(parsed.watch, Vec::<PathBuf>::new());
}

#[test]
fn a_ghostty_theme_pair_gives_each_appearance_its_colours() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let ghostty = ghostty_fixture(home);
    let bundled = home.join("bundled");
    fs::create_dir_all(&bundled).unwrap();
    fs::write(
        bundled.join("Day"),
        "background=#eeeeee\nforeground=#111111",
    )
    .unwrap();
    fs::write(ghostty.join("config"), "theme = dark:Fixture, light:Day\n").unwrap();
    fs::write(home.join("config.yaml"), "terminal:\n  theme: ghostty\n").unwrap();
    let mut env = env(home, &home.join("xdg"));
    env.theme_dirs = vec![bundled.clone()];
    let parsed = load_with_fonts(
        &home.join("config.yaml"),
        "dev-x",
        home,
        &env,
        &TestFonts {
            installed: Some(names(&["Menlo"])),
            proportional: Vec::new(),
        },
        Themes::default(),
    );
    assert_eq!(parsed.diagnostics, []);
    let found = parsed.config.unwrap().terminal.ghostty.unwrap();
    assert_eq!(found.dark.background, [0x20; 3]);
    assert_eq!(found.light.background, [0xee; 3]);
    assert_eq!(found.light.foreground, [0x11; 3]);
    // A user theme of the same name would shadow the bundled one.
    assert!(parsed.watch.contains(&ghostty.join("themes/Day")));
    assert!(parsed.watch.contains(&bundled.join("Day")));
}

#[test]
fn ghostty_problems_are_warnings_on_terminal_theme() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::write(home.join("config.yaml"), "terminal:\n  theme: ghostty\n").unwrap();
    let parsed = from_home(home);
    let shown = rendered(&parsed);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(
        shown[0].starts_with("config.yaml:2: warning: terminal.theme: no Ghostty config in "),
        "{shown:?}"
    );
    assert!(shown[0].ends_with("; terminals use the app theme's colours"));
    let config = parsed.config.unwrap();
    assert_eq!(config.terminal.ghostty, None);
    assert_eq!(config.terminal.font.size, TerminalFont::DEFAULT_SIZE);
    assert!(parsed.watch.contains(&home.join("xdg/ghostty/config")));

    let ghostty = home.join("xdg").join("ghostty");
    fs::create_dir_all(&ghostty).unwrap();
    fs::write(
        ghostty.join("config"),
        "theme = Nowhere\nconfig-file = gone\n",
    )
    .unwrap();
    let parsed = from_home(home);
    assert_eq!(
        rendered(&parsed),
        [
            format!(
                "config.yaml:2: warning: terminal.theme: Ghostty: config-file {} not found",
                ghostty.join("gone").display()
            ),
            "config.yaml:2: warning: terminal.theme: Ghostty: theme \"Nowhere\" not found; using Ghostty's default colours".to_owned(),
        ]
    );
    let found = parsed.config.unwrap().terminal.ghostty.unwrap();
    assert_eq!(found.dark.background, [0x28, 0x2c, 0x34]);
}

#[test]
fn ci_is_project_only() {
    for text in [
        "ci: {notify_success: true}",
        "channels: {dev-x: {ci: {notify_success: true}}}",
    ] {
        let parsed = parse(text);
        assert!(
            rendered(&parsed)
                .iter()
                .any(|d| d.contains("ci") && d.contains("unknown")),
            "{:?}",
            rendered(&parsed)
        );
        assert!(
            !show(parsed.config.as_ref().unwrap(), &parsed)
                .iter()
                .any(|r| r.key.starts_with("ci."))
        );
    }
    for bad in [
        "ci: {notify_success: 'true'}",
        "ci: {notify_success: true, notify_success: false}",
        "worktree: {directory: foo}",
        "channels: {}",
        "worktree: {hooks: {pre_merge: foo}}",
    ] {
        assert!(
            worktree::parse_project(bad, &Default::default()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn shared_project_defaults_replace_lists_per_leaf() {
    let settings = parse(
        "worktree: {directory: ../trees, naming: basename, files: {copy: [.env]}, hooks: {post_create: [setup]}}\nchannels: {dev-x: {worktree: {files: {symlink: [history]}, rebase: false}}}",
    );
    assert!(settings.diagnostics.is_empty(), "{:?}", rendered(&settings));
    let c = settings.config.as_ref().unwrap();
    assert!(
        show(c, &settings)
            .iter()
            .any(|r| r.key == "worktree.rebase" && r.source == Source::Channel)
    );
    let selected=worktree::parse_project("worktree: {rebase: null, files: {copy: []}, hooks: {pre_merge: [check]}, panes: [{kind: agent}, {kind: terminal, command: claude, split: down, percent: 35, target: 0}]}",&c.worktree.defaults).unwrap();
    assert!(!selected.keys.contains("worktree.rebase"));
    let d = selected.defaults;
    assert_eq!(d.rebase, Some(false));
    assert!(d.copy.is_empty() && d.basename);
    assert_eq!(d.symlink, ["history"]);
    assert_eq!(d.post_create, ["setup"]);
    assert_eq!(d.pre_merge, ["check"]);
    assert_eq!(d.panes[1].kind, worktree::PaneKind::Terminal);
    for invalid in [
        "directory: trees",
        "hook_shell: [bash]",
        "cleanup: {}",
        "remove_on_merge: []",
        "rebase: true, rebase: false",
        "panes: [{kind: agent, command: bash}]",
        "panes: [{kind: terminal, target: 0}]",
        "panes: [{kind: agent},{kind: agent}]",
    ] {
        assert!(
            worktree::parse_project(&format!("worktree: {{{invalid}}}"), &d).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn project_input_is_bounded_and_globs_are_checked_before_planning() {
    let project = |text: &str| worktree::parse_project(text, &Default::default());
    for text in ["null", "~", "---", "worktree: {main_branch: inf}"] {
        project(text).unwrap();
    }
    for text in [
        "worktree: {files: {copy: ['[']}}",
        "worktree: {files: {copy: [../secret]}}",
        "worktree: {files: {copy: &list [a], symlink: *list}}",
    ] {
        assert!(project(text).is_err(), "{text}");
    }
    let deep = format!("{}a{}", "[".repeat(32), "]".repeat(32));
    assert!(project(&deep).unwrap_err().contains("shallow"));
}

#[test]
fn ui_spinner_and_color_parse_override_and_edit() {
    // Editing through with_setting quotes #rrggbb so YAML does not treat it as a comment.
    let home = Path::new("/home/test");
    let mut text = String::new();
    text = with_setting(
        &text,
        "stable",
        home,
        &[],
        "ui.spinner",
        Some("neural-matrix"),
    )
    .unwrap();
    text = with_setting(
        &text,
        "stable",
        home,
        &[],
        "ui.spinner_color",
        Some("#7aa2f7"),
    )
    .unwrap();
    let reparsed = parse(&text);
    assert_eq!(reparsed.diagnostics, [], "{text}");
    let cfg = reparsed.config.unwrap();
    assert_eq!(cfg.ui.spinner, SpinnerStyle::NeuralMatrix);
    assert_eq!(
        cfg.ui.spinner_color,
        SpinnerColor::Hex {
            r: 0x7a,
            g: 0xa2,
            b: 0xf7,
        }
    );
    assert!(with_setting(&text, "stable", home, &[], "ui.spinner", Some("bogus")).is_err());
    assert!(
        with_setting(
            &text,
            "stable",
            home,
            &[],
            "ui.spinner_color",
            Some("#12345")
        )
        .is_err()
    );
}

#[test]
fn github_actions_keep_their_order_and_take_a_later_preset() {
    let parsed = parse(
        "github:\n  issue_actions:\n    - name: Triage\n      prompt: /triage {url}\n    \
         - name: Fix it\n      prompt: Fix {url}\n      agent: deep\n      send: true\n    \
         - name: Ask\n      prompt: Explain {url}\n      where: main\n  \
         pr_actions:\n    - { name: Review, prompt: 'Review {url}' }\n\
         agents:\n  presets:\n    deep: { harness: codex, model: gpt-5.4, effort: high }\n",
    );
    assert_eq!(parsed.diagnostics, []);
    let github = &parsed.config.as_ref().unwrap().github;
    let names: Vec<_> = github.issue_actions.iter().map(|a| &a.name).collect();
    assert_eq!(names, ["Triage", "Fix it", "Ask"]);
    let fix = &github.issue_actions[1];
    assert_eq!(fix.harness, Some(Harness::Codex));
    assert_eq!(fix.model.as_deref(), Some("gpt-5.4"));
    assert_eq!(fix.effort.as_deref(), Some("high"));
    assert!(fix.send && !fix.main);
    assert!(github.issue_actions[2].main);
    assert_eq!(github.pr_actions.len(), 1);

    let shown = show(parsed.config.as_ref().unwrap(), &parsed);
    let line = |key: &str| {
        let s = shown.iter().find(|s| s.key == key).unwrap();
        (s.value.as_str(), s.source)
    };
    assert_eq!(
        line("github.issue_actions.2.model"),
        ("gpt-5.4", Source::File)
    );
    assert_eq!(line("github.issue_actions.3.where"), ("main", Source::File));
    assert_eq!(line("github.pr_actions.1.name"), ("Review", Source::File));
}

#[test]
fn a_bad_github_action_is_dropped_alone() {
    let parsed = parse(
        "github:\n  issue_actions:\n    - name: a\n      prompt: a\n      agent: nope\n    \
         - name: b\n      prompt: b\n      where: here\n    \
         - prompt: c\n    - name: d\n    - name: e\n      prompt: e\n",
    );
    let actions = &parsed.config.as_ref().unwrap().github.issue_actions;
    assert_eq!(actions.iter().map(|a| &a.name).collect::<Vec<_>>(), ["e"]);
    assert_eq!(
        rendered(&parsed),
        [
            "config.yaml:5: github.issue_actions.1.agent: no preset \"nope\" in agents.presets",
            "config.yaml:8: github.issue_actions.2.where: expected worktree or main, not \"here\"",
            "config.yaml:9: github.issue_actions.3: an action needs a name",
            "config.yaml:10: github.issue_actions.4: an action needs a prompt",
        ]
    );
}

#[test]
fn a_channels_github_actions_replace_the_files() {
    let parsed = parse(
        "github:\n  issue_actions: [{ name: a, prompt: a }]\n  \
         pr_actions: [{ name: p, prompt: p }]\n\
         channels:\n  dev-x:\n    github:\n      issue_actions: [{ name: b, prompt: b }]\n",
    );
    assert_eq!(parsed.diagnostics, []);
    let github = parsed.config.unwrap().github;
    assert_eq!(github.issue_actions.len(), 1);
    assert_eq!(github.issue_actions[0].name, "b");
    assert_eq!(github.pr_actions[0].name, "p");
}

#[test]
fn a_github_prompt_takes_the_items_url_and_number() {
    let parsed = parse("github: { pr_actions: [{ name: r, prompt: '{number}: {url} {title}' }] }");
    let action = &parsed.config.unwrap().github.pr_actions[0];
    assert_eq!(
        action.prompt_for("https://github.com/o/r/pull/7", 7),
        "7: https://github.com/o/r/pull/7 {title}"
    );
}

#[test]
fn a_theme_file_can_be_chosen_wherever_a_theme_can() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    fs::create_dir(dir.path().join("themes")).unwrap();
    let file = dir.path().join("themes/mine.yaml");
    let theme = "background: \"#1e2326\"\nforeground: \"#d3c6aa\"\naccent: \"#7fbbb3\"\n\
        red: \"#e67e80\"\ngreen: \"#a7c080\"\nyellow: \"#dbbc7f\"\npurple: \"#d699b6\"\n\
        cyan: \"#83c092\"\n";
    fs::write(&file, theme).unwrap();
    let text = "ui:\n  theme: mine\n  dark_theme: mine\n  light_theme: min\n";
    fs::write(&path, text).unwrap();
    let parsed = load(&path, "stable", dir.path());
    let ui = &parsed.config.as_ref().unwrap().ui;
    let mine = ui.custom_themes[0];
    assert_eq!(ui.theme, ThemeSetting::Fixed(mine));
    assert_eq!(ui.dark_theme, mine);
    // The names a theme can have include the user's.
    assert_eq!(parsed.diagnostics.len(), 1);
    assert!(parsed.diagnostics[0].message.contains("did you mean mine?"));
    assert!(parsed.watch.contains(&file));

    // Written by name, once its file is known.
    let set = |themes: &[ThemeId]| {
        with_setting("", "stable", dir.path(), themes, "ui.theme", Some("mine"))
    };
    assert_eq!(set(&[mine]).unwrap(), "ui:\n  theme: mine\n");
    assert!(set(&[]).is_err());

    // A broken file's problem comes before the setting it breaks.
    fs::write(&file, "background: [\n").unwrap();
    let broken = load(&path, "stable", dir.path());
    assert_eq!(
        broken.diagnostics[0].file.as_deref(),
        Some("themes/mine.yaml")
    );
    assert_eq!(broken.diagnostics.len(), 4);
    assert_eq!(broken.config.unwrap().ui.theme, ThemeSetting::default());
}

#[test]
fn a_project_keeps_features_of_its_devices_or_turns_slimming_off() {
    let project = |text: &str| worktree::parse_project(text, &Default::default());
    let devices = |text: &str| project(text).unwrap().devices;
    assert_eq!(devices(""), worktree::Devices::default());
    assert!(devices("").slim);
    let kept = devices("devices: { keep: [storekit, push, push] }");
    assert_eq!(Vec::from_iter(kept.keep), ["push", "storekit"]);
    assert!(!devices("devices: { slim: false }").slim);
    assert!(devices("devices: { slim: false }").probe);
    assert!(!devices("devices: { probe: false }").probe);
    assert!(!devices("").exact_lines);
    assert!(devices("devices: { exact_lines: true }").exact_lines);
    let unknown = project("devices: { keep: [pusch] }").unwrap_err();
    assert!(unknown.contains("pusch") && unknown.contains("universal-links"));
    assert!(project("devices: { slim: 'no' }").is_err());
}
