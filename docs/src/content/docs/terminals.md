---
title: Terminals
description: GPU-accelerated terminals in tabs, nested splits, and overlay popups with per-worktree layouts and sessions that survive app restarts.
---

Chasm includes a native, GPU-accelerated terminal multiplexer built directly alongside your agent chats. It's designed for people coming from tmux, giving you prefix keys, tabs, nested splits, floating popups, and persistent sessions without needing a separate terminal emulator or tmux server.

## Built-in GPU terminal

Every terminal pane is rendered natively on the GPU and backed by `alacritty_terminal`, keeping typing responsive even when multiple splits are streaming heavy output.

Out of the box, terminals support:

- **Scrollback:** keeps the last 10,000 lines by default. Set `terminal.scrollback` in [Configuration](/configuration/#terminal) to keep more or fewer. Scroll with the wheel, a trackpad or [the keyboard](/keyboard-shortcuts/#scrolling-a-terminal).
- **Scrollback search:** search across both the live screen and scrollback history with case-sensitivity and regex toggles.
- **Clickable links and paths:** `⌘`-click (`Ctrl`-click on Linux/Windows) a URL to open it in your browser, or a file path from a compiler error or stack trace (like `src/main.rs:12:5`) to jump straight to that file and line. Local pages, such as `http://localhost:5173`, open in [Chasm's browser](/browser-preview/) beside an agent in the same tab or worktree; add `Shift` to open them in your system browser.
- **Copy on select:** selecting text copies it to your clipboard automatically (can be toggled in [Configuration](/configuration/)).
- **Add output to a chat:** select text, right-click it, and choose **Add to 'chat title'** to attach it to that chat's draft, or press `⌘↩` (`Ctrl+Alt+Enter` on Linux and Windows) to send it immediately to the chat beside the terminal. See [Send output to an agent](#send-output-to-an-agent).

## Send output to an agent

Select text in a terminal, right-click, and choose **Add to 'Fix login'**. The text becomes a chip in that chat's draft (such as **Terminal: just dev**) and focus moves to the chat so you can write your question. Nothing is sent until you submit, and anything already in the draft stays intact. While you're editing a queued prompt, the chip goes to that prompt instead.

The menu names the target chat: the one beside the terminal in its tab, or beneath it for a popup. If the tab has several chats, Chasm picks the most recently used one; if it has none, it picks the most recent chat in that worktree, or offers **Add to a new chat** if the worktree has none.

The selection can extend into scrollback. Wrapped lines are joined and ANSI colors are stripped, just like copying. The agent receives the text tagged as output from that terminal (with its name and working directory), not as your own words. Large selections are attached as a file, like [long pastes](/agents/#files-images-and-long-text).

To do the same without the mouse, run **Add terminal selection to chat** from the command palette, or bind a key to `terminal-add-to-chat` in [Configuration](/configuration/) (unbound by default).

If a command is still running in a popup, the popup stays open and the chip is added once it closes.

### Send it at once

To send the text without writing a message, select it and press `⌘↩` (`Ctrl+Alt+Enter` on Linux and Windows), or right-click and choose **Send to 'Fix login'**. It sends directly to the chat as a separate message:

- Anything already typed or attached in that chat's draft stays unsent.
- If the agent is idle, it starts working on it. If the agent is running, the message behaves like pressing `Enter` in that chat: it steers the current turn, or queues if you set `Enter` to `send` under `keys.composer` in [Configuration](/configuration/).
- If the agent is waiting for an answer or approval, the message doesn't answer or deny it, and the request stays open.
- A brief notice names the chat and indicates whether the message was sent or queued.
- The terminal keeps focus, and the selection clears once sent. If sending fails, the selection stays and Chasm explains why.

This only sends to a visible chat: one beside the terminal in its tab, or beneath its popup (using the most recent one if there are several). If no chat is visible (for example, when the terminal is zoomed), the shortcut falls back to adding the selection to the draft, and the menu hides **Send to**.

If the top of the selection has already scrolled out of the buffer, nothing is sent automatically; the remaining text is added to the chat's draft instead so you can review it first.

With no selection, the shortcut passes through to the terminal program. To rebind it, set `terminal-send-to-chat` in [Configuration](/configuration/) (available in the command palette as **Send terminal selection to chat**).

## Finished commands

When a command finishes in a terminal you aren't looking at, the sidebar marks that terminal until you open it. The mark is the same whether the command succeeded or failed.

This works without setup in zsh (5.1 or later) and bash, including the bash 3.2 shipped with macOS. Chasm loads a small script when it opens the terminal to report prompts and commands via OSC 133 marks. Your shell config files aren't modified and load as usual. If your shell already emits OSC 133 marks (as fish 4 does), Chasm skips loading the script.

The script isn't loaded in these cases:

- shells you start inside a terminal, over `ssh` or with `exec`
- a terminal opened to run a command
- zsh when `/etc/zshenv` sets `ZDOTDIR`, or when you have no zsh startup files yet
- bash 3.2 when your startup files check `login_shell` or you have a `~/.bash_logout`. Bash 3.2 can only load the script when it isn't a login shell, so `logout` doesn't work there either; use `exit`.

If your `.zshrc` assigns both `precmd_functions=(…)` and `preexec_functions=(…)`, use `+=` instead, or the script's hooks are dropped.

To turn it off, set `terminal.shell_integration: false` in [Configuration](/configuration/), or use **Settings → Terminal → Shell integration**.

## Tabs and nested splits

Agents can open terminals too, for dev servers or long-running tasks.

You can freely mix terminal panes and [agent chats](/agents/) in the same layout:

- **Tabs (windows):** create new shell or agent tabs, switch between them by number (`1`–`9`), jump back to the last tab, or rename tabs to keep long-running servers and tasks organized.
- **Nested splits:** split any pane right or down with a new shell or a new agent. Splits nest arbitrarily, so you can keep an agent chat on one side and a dev server stacked above a test runner on the other.
- **Resize and rearrange:** drag dividers with the mouse or resize and swap panes from the keyboard.
- **Pane zoom:** toggle zoom (`Ctrl+F z` by default) to temporarily expand the focused pane to fill the entire workspace, then toggle it back to restore your split layout.

All layout actions work through tmux-style prefix keys (`Ctrl+F` by default), direct shortcuts, or the command palette. See [Keyboard Shortcuts](/keyboard-shortcuts/) for the full list.

![Mixed split layout with an agent chat on the left and stacked terminal panes on the right](../../assets/screenshots/terminals-splits.png)

<p class="media-caption">Combine agent chats and stacked GPU terminals in any split layout.</p>

## Overlay popups

Popups float over your current workspace without disturbing your tabs or split ratios.

### Popup shell

Press `Ctrl+F p` (or run **Popup shell** from the command palette) to toggle a floating scratch terminal over your current view. Press `Ctrl+F p` again, or click outside the popup, to hide it while keeping your shell running in the background.

By default, each worktree gets its own popup shell. If you prefer a single shared scratch terminal across every project and worktree in your profile, set `terminal.popup_scope: global` in [Configuration](/configuration/).

![Floating popup shell overlay above a dimmed workspace](../../assets/screenshots/popup-shell.png)

<p class="media-caption">The popup shell floats over your workspace and keeps running when hidden.</p>

### Custom command popups

You can also define custom popups in your [configuration](/configuration/) for interactive CLI tools (such as a fuzzy file finder, git UI, or snippet picker) and bind them to keys. When a custom popup exits and writes output, Chasm can insert the result straight into whichever chat composer or terminal pane had focus when you opened it.

## Per-worktree layouts

Each [worktree](/worktrees/) keeps its own independent set of tabs, nested splits, and pane ratios. Switching to another worktree in the sidebar swaps in that worktree's layout immediately, and switching back returns your panes, scroll positions, and active tab exactly as you left them.

## Sessions that stay alive

Every terminal runs inside an independent background process managed separately from the window itself. That means:

- **Closing the window** never kills your shells, dev servers, or running builds.
- **Restarting or updating Chasm** reconnects cleanly to every live terminal with its screen and scrollback intact.

When a shell or command exits on its own, its pane closes by default. If you'd rather keep exited panes visible so you can read their output and press `Enter` to restart them, enable `terminal.remain_on_exit: true` in [Configuration](/configuration/). An exited pane keeps its last screen but not its scrollback, so copy or search longer output while the command still runs.
