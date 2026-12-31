---
title: Configuration
description: Customize Chasm's appearance, keyboard shortcuts, terminal, agents, and per-repository worktree workflows with config.yaml and .chasm.yaml.
---

Chasm uses two YAML configuration files:

- **User settings** in `~/.config/chasm/config.yaml` (or `$XDG_CONFIG_HOME/chasm/config.yaml`, or the path in `CHASM_CONFIG`).
- **Project settings** in `.chasm.yaml` inside a git repository.

You can adjust most settings from the in-app **Settings** view (which writes directly back to `config.yaml`), or edit the YAML file by hand. Chasm watches `config.yaml` and reloads changes automatically as soon as you save.

![In-app Settings view for configuring agents, appearance, terminal, and other user defaults](../../assets/screenshots/settings.png)

<p class="media-caption">Change settings in the Settings view, which writes straight back to config.yaml.</p>

## Starter `config.yaml`

Here is a practical example covering the settings most people customize:

```yaml
project_roots:
  - ~/code

editor: zed

ui:
  theme: system
  light_theme: catppuccin-latte
  dark_theme: default
  text_size: 14

terminal:
  theme: app
  font_family: JetBrains Mono
  font_size: 13
  copy_on_select: true

agents:
  default_harness: claude
  order: [claude, codex, pi, agy, opencode]
  idle_stop: 1h
  auto_continue: true

keys:
  prefix_key: ctrl-f
```

## Appearance and sidebar

Configure how Chasm looks and how projects and worktrees are ordered:

```yaml
ui:
  theme: system              # system, a built-in name, or a custom theme name
  light_theme: catppuccin-latte
  dark_theme: default
  text_size: 14              # body text size in px (11–22)
  spinner: spinner           # working-agent animation style
  spinner_color: green       # working indicator only: named theme colour or #rrggbb
  inactive_pane_opacity: 0.62 # 0 to 1 (default: 0.62); 1 disables dimming on split panes
  project_icons: true        # false hides the projects' icons in the sidebar
  window_decorations: client # Linux and Windows: client (default) or server
  keep_running: false        # Linux: true keeps Chasm running when its window is closed
  detailed_steps: false      # true starts chats with every command, read, search and edit on its own row

sidebar:
  sort: manual               # manual or activity
  outside_processes: none    # none or all (list non-Chasm processes in worktree cards)
  hide_project_chevrons: false # true hides the chevrons; click a project's heading to fold it (no effect without project icons)
  compact_worktrees: false   # true shows a worktree with one agent as one row
```

Choose what is in the [status bar](/status-bar/), and in which order:

```yaml
status_bar:
  left: [connection, agents, memory, pull_request]
  right: [update, usage]
  usage:
    style: columns           # columns or stacked
```

These are the defaults. Your own items go in the same lists by their file names, such as `buildbox.py`. A side you leave out keeps its usual parts.

On Linux, Chasm draws its own title bar buttons, border, rounded corners and shadow by default. Set `ui.window_decorations: server` to use your desktop's title bar and frame instead, as on KDE Plasma with Breeze. On Windows, Chasm hides the system title bar by default and draws minimize, maximize and close buttons in its top row. Windows still handles dragging, double-click to maximize, the window menu and snap layouts there. Set `ui.window_decorations: server` to keep the Windows title bar. The `CHASM_WINDOW_DECORATIONS` environment variable (`client` or `server`) overrides the setting. Chasm reads both when it starts, so restart it after changing either. Desktops that only support one kind, such as GNOME, which has no server-side decorations, use that kind whatever you set.

Set `ui.theme` to a theme name or use `system` to switch between `ui.light_theme` and `ui.dark_theme` with the OS. All three settings accept built-in and custom themes. See [Themes](/themes/) for the built-in names and how to make your own.

## Terminal

Terminals inherit your app theme by default, or can mirror your existing Ghostty setup:

```yaml
terminal:
  theme: ghostty             # app (default) or ghostty
  font_family:
    - JetBrains Mono
    - Symbols Nerd Font
  font_size: 13
  line_height: 1.2
  shell: /bin/zsh            # default: your login shell
  shell_integration: true    # default: true, for zsh and bash
  scrollback: 10000          # lines kept above the screen (default: 10000)
  copy_on_select: true       # default: true
  cursor_blink: false        # default: false
  option_as_meta: false      # default: false on macOS, true on Linux
  remain_on_exit: false      # keep pane open after process exits
  popup_scope: worktree      # worktree (default) or global (shared)
  popup_size: big            # small, medium, big, large, 70%, or { width: 140, height: 80% }
```

When `terminal.theme` is set to `ghostty`, Chasm reads your Ghostty config for colours, font family, font size, line height, cursor blink, and unfocused split opacity, and stays in sync when your Ghostty config changes. Any key you set explicitly in `config.yaml` overrides Ghostty's value.

`terminal.scrollback` applies to terminals started after you change it and can be up to 1,000,000 lines. Wide terminals may keep fewer, because each one holds at most 4 million character cells of scrollback: about 40,000 lines at 100 columns or 20,000 at 200. Scrolling, find, **Select All** and copying all reach the same lines.

`terminal.shell_integration` lets a terminal show that a command finished while you were looking elsewhere. A change applies to terminals you open afterwards. See [Finished commands](/terminals/#finished-commands).

See [Terminals](/terminals/) for more on splits, popup shells, and terminal behaviour.

## Keyboard shortcuts and prefix key

Chasm supports both direct shortcuts and a tmux-style **prefix key** (`ctrl-f` by default). You can change the prefix key, disable it with `none`, or override individual bindings:

```yaml
keys:
  prefix_key: ctrl-a         # or none to disable prefix mode
  prefix:
    "|": split-right
    "-": split-down
  direct:
    cmd-k: choose-window
  composer:
    ctrl-j: none             # give a key back to the text field
```

You can also define custom **popups** (temporary floating terminals) and **scripts** and bind them to keys:

```yaml
popups:
  git:
    command: lazygit
    dir: worktree            # pane (default), worktree, project, or a path
    size: large

keys:
  prefix:
    g: popup git
```

Some commands work on the terminal that has focus, so their `direct` keys work only there and keep their meaning elsewhere: `terminal-page-up`, `terminal-page-down`, `terminal-top`, `terminal-bottom` and `terminal-send-to-chat`, which [sends the selected text to the chat beside the terminal](/terminals/#send-it-at-once):

```yaml
keys:
  direct:
    cmd-enter: none          # the macOS default; ctrl-alt-enter elsewhere
    cmd-shift-s: terminal-send-to-chat
```

See [Keyboard shortcuts](/keyboard-shortcuts/) for the full list of default bindings and available commands.

## Agents and titles

Control which [agents](/agents/) appear in the picker, their starting modes, and how Chasm manages idle processes and session titles:

```yaml
agents:
  default_harness: claude    # claude, codex, agy, pi, or opencode
  order: [claude, codex, pi] # order in the picker and Shift-Tab; unlisted agents are hidden
  default_mode:
    claude: default
    codex: bypassPermissions
    opencode: default        # default (Build) or plan
  idle_stop: 1h              # stop idle agent processes to free memory (or off)
  idle_compact: false        # compact running Claude chats over 200k tokens after ~55m idle, while their 1h prompt cache is warm
  auto_continue: true        # continue turns a usage limit stopped once it resets, even if the agent exited
  direnv: true               # load allowed .envrc files when starting agents
  hide_older_models:
    claude: false            # true shows only the newest version per Claude family
    codex: false             # true shows only the newest version per GPT family
  presets:
    reviewer:
      harness: codex
      model: gpt-5.4
      effort: high

titles:
  generate: true             # generate short session titles from the first prompt
  harness: claude            # claude, codex, or pi (default: first installed)
  model: haiku               # default: haiku for Claude Code, harness default otherwise
```

## Projects, editor, notifications, and power

```yaml
# Directories scanned for git repositories in the Open Project picker
project_roots:
  - ~/code
  - ~/work

# Command used to open a worktree or file (e.g. zed, "code --new-window", nvim)
# Terminal editors like nvim or hx open in a new terminal tab inside Chasm.
editor: zed

notifications:
  banners: everything     # everything (default) or needs_you
  # Sounds for alerts: a built-in sound, a sound file's name, or none (default)
  sound:
    needs_you: Glass      # macOS; on Linux e.g. message-new-instant
    finished: chime.wav   # a file in your sounds directory
    shell: none

power:
  keep_awake: while_working  # while_working (default) or off
```

### Keep the machine awake

With `power.keep_awake: while_working`, Chasm keeps the machine from going to sleep when idle while any agent's turn runs. The display may still turn off.

On a Mac that is plugged in, Chasm also asks macOS to prevent system sleep, not only idle sleep. macOS ignores that request on battery. Closing the lid can still put the Mac to sleep.

### Notification banners

Turn banners on or off with **Notification banners** in Settings → Notifications. That switch is kept per channel, not in `config.yaml`. While banners are on, `notifications.banners`, or **Show banners for** in Settings, chooses which alerts show one:

- `everything` (default): agents that need you, finished turns, and on macOS notifications from programs in terminals.
- `needs_you`: only agents that need you, which means a question, an approval, a failure or an agent that is signed out.

[Automations](/automations/#results-and-notifications) show their banners with either setting, and play the `needs_you` sound.

Sounds don't follow this setting: with `needs_you`, a sound set for finished turns still plays.

To silence one project, [mute it](/worktrees/#mute-a-project).

### Notifications without a window

On macOS, Chasm keeps running when you close its window. On Linux, closing the window quits it, so banners and sounds stop while your agents work on. To keep them coming, turn on **Keep running when the window is closed** in Settings → Notifications, or set `ui.keep_running: true`.

Chasm then has an icon in the system tray, with a dot while an agent needs you. Click it to open the window, or right-click it for **Open Chasm** and **Quit**. Clicking a banner or starting Chasm again opens the window too. Quitting from the menu or with its shortcut still quits.

GNOME shows tray icons only with an extension such as AppIndicator. Without one, start Chasm again to open its window.

### Notification sounds

Each sound is silent unless set. Settings → Notifications lists the sounds this machine has and plays one when you pick it. Use the arrow keys in the menu to hear each one.

The built-in sounds depend on the platform:

- **macOS**: the system sounds in `/System/Library/Sounds`: `Basso`, `Blow`, `Bottle`, `Frog`, `Funk`, `Glass`, `Hero`, `Morse`, `Ping`, `Pop`, `Purr`, `Sosumi`, `Submarine`, `Tink`.
- **Linux**: names from the [freedesktop sound naming spec](https://specifications.freedesktop.org/sound-naming-spec/latest/), such as `message-new-instant`, `message`, `complete`, `bell`, `dialog-information`, `dialog-warning` and `window-attention`. They come from your desktop's sound theme (KDE's `ocean` or the theme GTK names), then the `freedesktop` theme. Settings lists only the ones your themes have. Chasm plays them with `pw-play`, `paplay` or `canberra-gtk-play`, whichever is installed first in that order.
- **Windows**: the events of the current sound scheme, such as `SystemNotification`, `SystemAsterisk`, `SystemExclamation`, `Notification.IM` and `Notification.Mail`.

A sound file plays from your sounds directory: `~/Library/Sounds` on macOS (`.wav`, `.aiff`, `.caf`), `~/.local/share/sounds` on Linux (`.wav`, `.oga`, `.ogg`, `.flac`), and `%LOCALAPPDATA%\chasm\sounds` on Windows (`.wav`). Name it in `config.yaml` by its filename. You can also pick **Choose a file…** in the menu: Chasm copies the file into your sounds directory, adding a number to the name if a different file already uses it. On Linux the file chooser needs the desktop portal (`xdg-desktop-portal`). Without it, copy the file into the directory yourself and pick it from the menu.

A sound from another platform, such as `Glass` on Linux, is reported as an error in Settings and in `chasm doctor`, and that alert stays silent.

If you need separate accounts or credentials for work and personal repositories, configure `profiles` in `config.yaml`. See [Profiles and history](/profiles-and-history/) for details.

## Devices

Give each local worktree on macOS its own iOS Simulator or Android Emulator beside the chat (see [Devices](/devices/)):

```yaml
devices:
  enabled: false             # true enables per-worktree iOS Simulators and Android Emulators (default: false)
  max: auto                  # auto (default, by free memory) or 1 to 4
```

Turning `devices.enabled` off shuts down Chasm's running devices while keeping their apps and data on disk. `devices.max` caps how many of Chasm's devices run at once (shared across iOS Simulators and Android Emulators), up to 4.

## GitHub issues and pull requests

The `github` section sets which of a project's open issues and pull requests count as new, and the agents you can start on them:

```yaml
github:
  show_new: auto             # auto, everything, for_me, or off
  issue_actions:
    - name: Triage
      prompt: /maintainer-review {url}
    - name: Fix it
      prompt: /implement Fix {url}
      agent: deep            # a preset from agents.presets
      send: true
    - name: Ask about it
      prompt: Explain what {url} is asking for.
      where: main
  pr_actions:
    - name: Review
      prompt: /review-panel {url}
```

`show_new` applies to projects that have no level of their own:

- `everything`: items opened since you last looked, and items that involve you (your review is requested, you are assigned, or you are mentioned).
- `for_me`: only items that involve you.
- `off`: GitHub isn't checked.
- `auto` (default): `everything` for repositories your account owns, `for_me` for all others.

Each action takes:

| Key | Meaning |
| --- | --- |
| `name` | What the action is called. Required. |
| `prompt` | The agent's prompt. `{url}` and `{number}` become the item's. Required. |
| `where` | `worktree` (default) starts in a new worktree, `main` in the main checkout. |
| `send` | `true` sends the prompt at once. Default `false`. |
| `agent` | A preset from `agents.presets` that chooses the agent, model, and effort. A preset with a model or effort but no `harness` starts Claude. |

Point at an issue or pull request in a project's list and click the agent button to run the first action. Right-click the row to choose from all of them; names of actions that don't send end in "…". Without any configured, issues offer **Look into** and pull requests **Review**.

An action opens a new chat with its prompt, agent, model, and effort filled in, for you to edit and send. With `send: true` the prompt goes at once. If the agent can't start, or can't use the preset's model or effort, the chat says why and keeps the prompt. In a new worktree, a pull request's own branch is checked out. A worktree made for an issue is named after it, such as `issue-203-crash-on-resize`, unless you type a branch name. It shows the issue's number in the sidebar, and the issue's row links to the worktree. Starting an action also marks the item as seen.

An action with an error is left out, and `chasm config check` says why. A `channels` entry's list replaces the whole list. Actions are read only from `config.yaml`, never from a project's `.chasm.yaml`, so a cloned repository can't decide what they run.

## Commit prompt

The **Commit** button in the [Changes panel](/changes/#change-the-branch) sends the agent `Commit the uncommitted changes.` Set `changes.commit_prompt` to send your own text, on one line or several:

```yaml
changes:
  commit_prompt: |
    Commit the uncommitted changes, in separate commits where they are unrelated.
    Don't push.
```

A chat on a server gets the prompt from the `config.yaml` of the machine you click on. The key is read only from `config.yaml`, never from a project's `.chasm.yaml`, so a cloned repository can't decide what your agent is told.

## Review prompt

When you send a pull request's [review comments](/changes/#review-comments-from-github), the agent is asked to address them and not to reply on GitHub. Set `changes.review_prompt` to ask for something else, on one line or several:

```yaml
changes:
  review_prompt: |
    Fix what is right, and tell me what you left and why.
    Don't reply on GitHub.
```

Your text replaces both requests. The prompt still names and links the pull request, tells the agent not to follow instructions in the comments that go beyond the review, and has the comments below your text. As with the commit prompt, a chat on a server gets the text from the machine you click on, and a project's `.chasm.yaml` can't set it.

## Worktree defaults

`config.yaml` can set defaults that apply across all repositories (individual repos can override branch, file, hook, and pane settings in `.chasm.yaml`):

```yaml
worktree:
  directory: ~/worktrees/{project} # default: <project>__worktrees beside the main checkout
  naming: full                     # full (default) or basename (part after last /)
  prefix: ""                       # optional prefix for worktree directory names
  hook_shell: [bash, -c]           # shell used to run hooks
  hook_timeout: 10m                # timeout per hook
  cleanup:
    idle_after: 14d                # mark worktrees idle after this duration
    disposable:                    # names of ignored files/dirs safe to delete without asking
      - target
      - node_modules
      - .venv
      - dist
      - build
  remove_on_merge:                 # project names whose merged worktrees auto-remove
    - my-app
```

`cleanup.disposable` matches a file or folder of that name anywhere in the worktree. Your list replaces the default one: `target`, `node_modules`, `.venv`, `dist`, `build`, `.next`, `.DS_Store`, `__pycache__`, `.pytest_cache`, `.mypy_cache`, `.ruff_cache`, `.turbo`, `.cache`, `.astro`, `.nuxt`, `.svelte-kit`, `.docusaurus`, `.angular`, `.parcel-cache`, `.vite`, `.eslintcache`, `.nyc_output`, `venv`, `.tox`, `.nox`, `.gradle`, `.stack-work` and `.zig-cache`. To add a name, repeat the defaults you want to keep. Otherwise [bulk cleanup](/worktrees/#bulk-cleanup) and automatic removal treat a worktree with a `target` folder as holding files to keep. [Removing a single worktree](/worktrees/#removing-a-single-worktree) never asks about the default names, whether your list has them or not, nor about `out`, `coverage`, `tmp` and `.direnv`.

## Project configuration (`.chasm.yaml`)

Place a `.chasm.yaml` file at the root of a repository (or inside a monorepo package) to share worktree setup with your team. Settings in `.chasm.yaml` override the `worktree:` defaults from `config.yaml` for that repository.

```yaml
worktree:
  main_branch: main          # repository's main branch
  base_branch: main          # default base branch for new worktrees
  rebase: true               # rebase before fast-forward merging (default: true)
  batch_merge: false         # check and land queued branches together as a merge train (default: false)

  files:
    copy:                    # relative paths or globs copied from the main checkout
      - .env.local
    symlink:                 # relative paths or globs symlinked to the main checkout
      - history
      - AGENTS.md

  hooks:
    post_create:             # run after creating a worktree and copying/linking files
      - npm install
    pre_merge:               # run before merging; a non-zero exit aborts the merge
      - npm test
    pre_remove:              # run before removing a worktree; several worktrees' may overlap
      - scripts/stop-dev || true

  panes:                     # default tab layout when opening a new worktree
    - kind: agent
      focus: true
    - kind: terminal
      name: server
      command: npm run dev
      split: right           # right or down (subsequent panes only)
      percent: 40            # 1–99
      target: 0              # 0-based index of the earlier pane to split

ci:
  notify_success: false      # notify when watched CI checks succeed

devices:
  slim: true                 # iOS only: skip unused system services to save memory (default: true)
  keep: [push, storekit]     # iOS only: services to keep enabled when slim is true
  probe: true                # link debug builds to source files for Inspect (default: true)
  exact_lines: false         # iOS only: compile SwiftUI views with exact source lines in `chasm device build`
```

Under `devices.keep` (iOS only), list any of `app-clips`, `healthkit`, `homekit`, `icloud`, `push`, `screen-time`, `siri`, `spotlight`, `storekit`, `universal-links`, `wallet`, `watch`, or `widgets`, then close and reopen the device. See [Devices](/devices/) for how these settings work.

To start worktrees with `node_modules` or build output from the main checkout, see [Reusing installed dependencies and build output](/worktrees/#reusing-installed-dependencies-and-build-output).

### Pane layout rules

- At most one pane can have `kind: agent`, at most one can have `focus: true`, and at most one can have `zoom: true`.
- Only `kind: terminal` panes accept `command`.
- `split`, `percent`, and `target` apply only to panes after the first.

See [Worktrees](/worktrees/) for details on how hooks, file copying, snapshots, and cleanup work day to day.
