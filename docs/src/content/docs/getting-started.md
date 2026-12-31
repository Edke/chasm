---
title: Getting started
description: Install Chasm, open your first project, and start working with agents and terminals.
---

Chasm is a native coding agent workspace with a built-in terminal multiplexer. It brings your AI coding agents, git worktrees, terminals, and diffs into one fast, keyboard-first app.

![Chasm workspace showing projects and worktrees in the sidebar, an active agent chat, tabs, and a status bar with custom items](../../assets/screenshots/overview.png)

<p class="media-caption">Projects, worktrees, agent chats, and terminal tabs in one window, with <a href="/status-bar/">your own items</a> in the status bar.</p>

Already installed? Jump straight to the [Tutorial](/tutorial/).

## Install Chasm

### macOS (Apple silicon)

Install Chasm with Homebrew or the shell installer. Both include the `chasm` CLI and support automatic updates.

**Homebrew** installs `Chasm.app` in `/Applications` by default and links `chasm` into Homebrew's `bin` directory.

```sh
brew install --cask raine/chasm/chasm
```

**The shell installer** installs `Chasm.app` in `~/Applications` and links `chasm` into `~/.local/bin`.

```sh
curl -fsSL https://raw.githubusercontent.com/raine/chasm/main/install.sh | bash
```

### Linux (x86-64)

```sh
curl -fsSL https://raw.githubusercontent.com/raine/chasm/main/install.sh | bash
```

This installs Chasm into `~/.local/lib/chasm`, links `chasm` into `~/.local/bin`, and adds a desktop launcher.

**Linux requirements:**
- glibc 2.35 or later and **Git 2.36 or later** (Ubuntu 22.04 ships Git 2.34, so upgrade Git first).
- An X11 or Wayland desktop with Vulkan or OpenGL/EGL drivers and system fonts.
- Optional: for the embedded browser preview pane, install WebKitGTK 4.1 (`libwebkit2gtk-4.1-0`, version 2.52+) and `libgtk-3-bin`.

### Windows (x64)

On Windows 10 (1809+) or Windows 11, run this in PowerShell:

```powershell
irm https://raw.githubusercontent.com/raine/chasm/main/install.ps1 | iex
```

This installs Chasm into `%LOCALAPPDATA%\Programs\Chasm` and adds a Start menu shortcut.

> The Windows build is currently a preview and is not yet Authenticode-signed, so Windows SmartScreen may warn on first launch.

### Shell completion

To complete `chasm` commands, agents and branches with `Tab`, add one line to your shell's startup file. See [Shell completion](/shell-completion/).

### Agent CLIs

Chasm runs the coding agent CLIs you already have installed (**Claude Code**, **Codex**, **Antigravity**, **Pi**, and **OpenCode**) using your existing accounts and logins. Install whichever agent CLIs you use before starting a chat.

## Open your first project

Open Chasm from your Applications folder, launcher, or Start menu. Click **Open project…** and choose a Git repository or any other folder. Chasm opens it with a new agent chat.

From a terminal, `chasm open` opens the current directory with a shell instead.

## Start an agent chat

Once your project is open:

1. Use the chat that opened with the project, or open another with `⌘T` (macOS) or `Ctrl+Shift+T` (Linux/Windows), or `<prefix> a c`.
2. In the composer footer, choose your agent harness, model, mode, or reasoning effort if you want to change the defaults. New chats start with the model and effort you last picked, and before sending your first message `⇧Tab` cycles through available agents.
3. Type your prompt and press `Enter`.

A few composer tips right away:
- Type `@` to mention files from the current worktree, another chat or a worktree.
- Type `#` to refer to a GitHub issue or pull request.
- Type `/` at the start of a message for slash commands and skills.
- While an agent is running, `Enter` steers the current turn and `⌥Enter` (`Alt+Enter`) queues a follow-up. `⌥⇧Enter` (`Alt+Shift+Enter`) edits the latest one you queued.

See [Agents](/agents/) for more on harnesses, approvals, rewind, fork, side chats, and handoffs, and [Changes](/changes/) for reviewing what an agent did.

## Open a terminal split

Every worktree can mix agent chats and GPU-accelerated terminals in any layout of tabs and nested splits:

- **Split terminal right:** `⌘D` (macOS) / `Ctrl+Shift+D` (Linux/Windows), or `<prefix> v`
- **Split terminal down:** `⇧⌘D` (macOS) / `Ctrl+Shift+E` (Linux/Windows), or `<prefix> s`
- **New terminal tab:** `⌥⌘T` (macOS) / `Ctrl+Shift+N` (Linux/Windows), or `<prefix> c`
- **Quick overlay shell:** `<prefix> p` toggles a floating popup terminal over the current worktree

Move between splits with `<prefix> h/j/k/l` (or `⌃⌘H/J/K/L` on macOS, `Ctrl+Shift+H/J/K/L` on Linux/Windows). See [Terminals](/terminals/) and [Keyboard Shortcuts](/keyboard-shortcuts/) for the full workflow.

## How Chasm is organized

Chasm's mental model is a simple hierarchy:

```
Project (git repo or folder)
 └─ Worktree (main checkout or linked git worktree)
     └─ Tabs & Splits (agent chats + terminals)
```

- **Projects & Worktrees:** Each git repository in your sidebar can have multiple worktrees running in parallel (one per feature, bug fix, or PR). Each worktree keeps its own layout of tabs and splits, plus its own diff view. See [Worktrees](/worktrees/).
- **Always-on background daemon (`chasmd`):** Agents and terminals run in lightweight shims managed by the local `chasmd` daemon, completely separate from the app window. Closing the Chasm window, or restarting Chasm for an update, never interrupts running agents or shells. Reopen the app and everything is still running. If an update replaces the background daemon with one the open window can't talk to, Chasm restarts its window by itself and brings back what you were typing.
- **Persistent, searchable sessions:** Chat transcripts are stored locally in SQLite, while agent CLI processes only run when you actively use them. You can close or archive sessions freely and search or resume them later without burning RAM on idle processes. See [Profiles & History](/profiles-and-history/).

## Next steps

- Follow the [Tutorial](/tutorial/) to set up project roots, start agents in worktrees, use `/coordinator`, and learn the everyday shortcuts.
- Schedule agents to run later with [automations, watches, and wake-ups](/agents/#scheduling-agents).
- Learn the prefix key, direct shortcuts, and numbered sidebar jumps in [Keyboard Shortcuts](/keyboard-shortcuts/).
- Run agents on a Linux server over SSH with [Servers](/servers/).
- Customize keybindings, themes, popups, and project defaults in [Configuration](/configuration/).
- Check recent releases in the [Changelog](/changelog/).
