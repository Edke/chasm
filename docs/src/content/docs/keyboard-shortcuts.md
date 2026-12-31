---
title: Keyboard shortcuts
description: Navigate Chasm without a mouse using tmux-style prefix keys, direct shortcuts, numbered sidebar jumps, and the command palette.
---

Chasm is built to be driven entirely from the keyboard. **Prefix keys** (inspired by tmux) and **direct shortcuts** work side by side. Use whichever fits your muscle memory, or customize both in [Configuration](/configuration/).

## Finding any shortcut in the app

You never have to memorize everything up front:

- **All shortcuts card:** Press `⌘/` (macOS) or `Ctrl+Shift+I` (Linux/Windows) to open a live cheat sheet of your active bindings.
- **Prefix help card:** Press `<prefix> ?` while the prefix is armed to see every prefix key (actions that don't apply to the current pane are dimmed).
- **Command palette:** Press `⇧⌘P` (macOS), `Ctrl+Shift+P` (Linux/Windows), or `<prefix> :` to search every action and configured popup, with its shortcut shown right beside it.

![Command palette filtering worktree actions with shortcuts shown beside each entry](../../assets/screenshots/command-palette.png)

<p class="media-caption">Search every action and see its active shortcut beside each result.</p>

## How the prefix key works

The default prefix key is `Ctrl+F` (`⌃F` on macOS) on every platform.

Press and release the prefix key, then press the command key. Press the prefix key **twice** to send it through to the active terminal or editor (for example, `⌃F ⌃F` moves forward a character in an editor or sends `Ctrl+F` to a terminal app).

![Prefix help card showing available prefix keys with inapplicable actions dimmed](../../assets/screenshots/prefix-help.png)

<p class="media-caption">The prefix help card lists all prefix keys and dims unavailable actions.</p>

### Two-key sequences and sticky modes

A few prefix keys lead a two-key sequence:

- **`a` for agents:** Bare keys act on shells (`c`, `v`, `s`); prefixing with `a` acts on agents (`a c` new agent tab, `a v` / `a s` agent splits, `a n` new worktree with agent, `a i` agent in…).
- **`r` to resize (sticky):** Press `<prefix> r`, then tap `h`/`j`/`k`/`l` or arrow keys repeatedly to move dividers. While the Changes panel has focus, left and right move its edge instead. Press any other key to exit resize mode.
- **`m` to move/swap (sticky):** Press `<prefix> m`, then tap `h`/`j`/`k`/`l` (or arrows, `b`/`n`) to swap panes, or `u`/`d` to move the current project up or down in the sidebar.

If you prefer direct shortcuts only, you can disable the prefix key by setting `keys.prefix_key: none` in [Configuration](/configuration/).

> **Terminal passthrough:** On macOS, direct shortcuts use `⌘` so they never conflict with terminal programs. On Linux and Windows, direct shortcuts use `Ctrl+Shift+…` (plus `Ctrl+Tab`, `Ctrl+PgUp/PgDn`, `Ctrl+±/0`, `Ctrl+Alt+Enter` while text is selected, `Ctrl+Alt+N`, `Ctrl+Alt+E` and `Ctrl+Alt+F` on Linux, and `Ctrl+Shift+F3` on Windows) so plain `Ctrl` and `Alt` chords go straight to your shell or editor. The one exception, `⌥PageUp` / `⌥PageDown` (`Alt+PageUp` / `Alt+PageDown`) for [moving between messages](#moving-between-messages), goes to the terminal while one has focus.

## Panes and splits

| Action | Prefix | macOS | Linux / Windows |
| --- | --- | --- | --- |
| Split terminal right | `v` (or `%`) | `⌘D` | `Ctrl+Shift+D` |
| Split terminal down | `s` (or `"`) | `⇧⌘D` | `Ctrl+Shift+E` |
| Split agent right | `a v` | `⌘\` | - |
| Split agent down | `a s` | `⇧⌘\` | - |
| Focus pane (left/down/up/right) | `h` `j` `k` `l` (or arrows) | `⌃⌘H/J/K/L`, `⌃⌘Arrows`, `⌥⌘Arrows` | `Ctrl+Shift+H/J/K/L` |
| Next / previous pane | `o` (next) | `⌥⌘]` / `⌥⌘[` | `Ctrl+Shift+PgDn` / `Ctrl+Shift+PgUp` |
| Move / swap pane | `m` then `h`/`j`/`k`/`l` (or `{` / `}`) | `⌥⇧⌘Arrows` | - |
| Resize pane | `r` then `h`/`j`/`k`/`l` (or arrows) | `⌃⇧⌘Arrows` | - |
| Next layout | `.` | - | - |
| Zoom / unzoom pane or panel | `z` | `⌃⌘Z` or `⇧⌘↩` | `Ctrl+Shift+Enter` |
| Close pane | `x` | `⌘W` | `Ctrl+Shift+W` |

**Zoom** expands whatever has the keyboard — a split pane, the browser preview, a device, or the Changes panel — or the panel open beside a single-pane tab. Pressing it again puts it back, wherever the keyboard is.

**Next layout** rearranges all panes in the tab, stepping through side by side, stacked, main left (a large first pane with the others stacked beside it), main top and grid. With two panes, it switches between side by side and stacked and keeps their sizes. Panes keep their order, and a zoomed pane is unzoomed.

## Tabs (windows)

Each worktree has its own strip of tabs (called windows in tmux terminology) that can hold agents, terminals, or mixed splits.

| Action | Prefix | macOS | Linux / Windows |
| --- | --- | --- | --- |
| New agent tab | `a c` (or `a a`) | `⌘T` | `Ctrl+Shift+T` |
| New shell tab | `c` | `⌥⌘T` | `Ctrl+Shift+N` |
| New agent / shell in… | `a i` / `⌃I` | `⌘I` / `⇧⌘I` | - |
| Next / previous tab | `n` / `b` | `⇧⌘]` / `⇧⌘[` (or `⌃⌘N` / `⌃⌘P`) | `Ctrl+Tab` / `Ctrl+Shift+Tab` |
| Jump to tab 1–9 | `1`–`9` | `⌘1`–`9` | - |
| Last active tab | `Tab` | - | - |
| Choose window (switcher) | `w` | `⌘P` | `Ctrl+Shift+Space` |
| Rename tab | `,` | `⇧⌘R` | - |
| Close tab | `q` (or `&`) | `⇧⌘W` | - |
| Navigate back / forward | - | `⌘[` / `⌘]` | `Ctrl+PgUp` / `Ctrl+PgDn` |
| Reopen side chat | - | `⇧⌘T` | - |

## Sidebar, worktrees, and projects

The first 9 visible rows in the sidebar display a small `1`–`9` badge so you can jump straight to an active agent or terminal across projects without touching the mouse.

| Action | Prefix | macOS | Linux / Windows |
| --- | --- | --- | --- |
| Jump to sidebar row 1–9 | - | `⌥⌘1`–`9` | *(bind in config)* |
| Next / previous sidebar row | `)` / `(` | `⌥⌘J` / `⌥⌘K` | - |
| Next agent needing attention | `Space` | `⇧⌘A` | `Ctrl+Shift+A` |
| Allow / deny an agent's approval request | `y` / `u` | *(bind in config)* | *(bind in config)* |
| Copy the agent's last command | `⌃Y` | *(bind in config)* | *(bind in config)* |
| New worktree (with agent) | `a n` | `⌘N` | `Ctrl+Alt+N` (Linux only) |
| Open branch or PR | `g` | `⇧⌘N` | - |
| Switch project | `⌃J` | `⌘J` | - |
| Last project | `⌃L` | - | - |
| Focus on current project | `⌃O` | `⌥⌘F` | - |
| Move project up / down | `m u` / `m d` | `⌥⇧⌘K` / `⌥⇧⌘J` | - |
| Show / hide sidebar | `⌃S` | `⌃⌘S` | `Ctrl+Shift+X` |
| Show / hide changes (diff) panel | `d` | `⌘B` | `Ctrl+Shift+B` |
| Maximise changes panel | `⌃E` | `⇧⌘B` | - |
| Show / hide local browser preview | - | `⇧⌘L` | *(bind `toggle-browser` in config)* |
| Maximise browser preview | *(bind `maximise-browser` in config)* | - | - |
| Clear the project's browser data | *(bind `clear-browser-data` in config)* | - | - |
| Show / hide device | *(bind `toggle-device` in config)* | - | - |
| Open device… | *(bind `choose-device` in config)* | - | - |
| Inspect device | *(bind `inspect-device` in config)* | - | - |
| Look back on device | *(bind `look-back-device` in config)* | - | - |
| Close device | *(bind `close-device` in config)* | - | - |
| Open project | - | `⌘O` | `Ctrl+Shift+O` |
| [Open a file by name](#opening-a-file-by-name) | `f` | `⌘E` | `Ctrl+Alt+E` (Linux), `Ctrl+Shift+U` (Windows) |
| [Search the files' text](#searching-the-files) | `/` | `⇧⌘F` | `Ctrl+Alt+F` (Linux), `Ctrl+Shift+F3` (Windows) |
| Open worktree in editor | `e` | `⇧⌘O` | - |
| Rename session | `$` | `⌃⌘R` | - |
| Archive session | `⌃A` | `⌃⌘A` | - |
| Merge and remove worktree | `⌃M` | - | - |
| Remove / clean up worktrees | `⌃X` / `⌃W` | - | - |

With servers connected, press the Open project key again while the picker is open to switch it to the next machine. What you typed stays, and `Esc` takes you back to where you were.

`⇧`-click or `⌥`-click (`Alt`-click on Linux and Windows) chooses several sidebar rows. Archive session and Remove worktree then act on all the rows chosen instead of the one in view, as do Snooze and Mark as read from the command palette.

## Opening a file by name

Press `⌘E` (`Ctrl+Alt+E` on Linux, `Ctrl+Shift+U` on Windows) or `<prefix> f` to open any file of the worktree in view. Before you type, the window lists the files you opened recently, then the ones changed since the last commit.

- Type part of the name or the path. Words can come in any order: `keys config` finds `config/keys.rs`.
- Add a line number to open the file there: `dock.rs:200`.
- `Enter` opens the file in the Changes panel's viewer. `⌘↩` (`Ctrl+Enter` on Linux and Windows), or your shortcut for **Open worktree in editor** (`⇧⌘O` on macOS), opens it in your editor instead.

The window lists tracked files and untracked ones that git doesn't ignore. In a folder without git, it lists every file that isn't hidden.

To use another key, bind `open-file` in [Configuration](/configuration/).

## Searching the files

Press `⇧⌘F` (`Ctrl+Alt+F` on Linux, `Ctrl+Shift+F3` on Windows) or `<prefix> /` to search the text of the files in the worktree in view. Matching lines are listed under their files as you type, and the lines around the highlighted one show below the list.

| Action | macOS | Linux / Windows |
| --- | --- | --- |
| Open the line in the Changes panel's viewer | `↩` | `Enter` |
| Open the line in your editor | `⌘↩`, or your shortcut for **Open worktree in editor** | `Ctrl+Enter` |
| Match case | `⌥⌘C` | `Alt+C` |
| Whole word | `⌥⌘W` | `Alt+W` |
| Regular expression | `⌥⌘R` | `Alt+R` |
| Move between the text and the paths | `Tab` | `Tab` |

- Text you selected in a chat, a diff or a file is filled in, if it's a single line. Otherwise your last search is there again. In another project, its paths are left out.
- The paths field takes names and patterns separated by commas. `src, *.rs` searches only those, and `!tests` leaves `tests` out. A name matches at any depth. Start it with `/` to match from the top of the worktree.
- The list stops at the first 2,000 matching lines and says so. Narrow the search to see the rest.
- If a file changed since the search, its line opens where it is now. If the line is gone, Chasm says so.

The search covers the same files as [opening a file by name](#opening-a-file-by-name), but leaves out binary files and symbolic links.

To use another key, bind `search-files` in [Configuration](/configuration/).

## Popups

Press `<prefix> p` to toggle a floating overlay terminal scoped to the current worktree. It stays alive in the background when you hide it, so you can pop it open for quick git commands or checks and dismiss it right back to your chat.

You can also define custom popups (such as a fuzzy file picker or `lazygit`) and bind them to prefix or direct keys. See [Terminals](/terminals/) and [Configuration](/configuration/).

## Switching between agents and terminals

A few fast patterns for bouncing between chats and shells:

- **Within a split layout:** Use `<prefix> h/j/k/l` (or `⌃⌘H/J/K/L` on macOS, `Ctrl+Shift+H/J/K/L` on Linux/Windows) to move directly between an agent pane and a terminal split beside it, or `<prefix> o` to cycle panes.
- **Across tabs in a worktree:** Use `<prefix> Tab` to flip between your last two tabs, or `⌘1`–`9` / `<prefix> 1`–`9` for direct tab jumps.
- **Across worktrees and projects:** Use `⌥⌘1`–`9` (macOS) for numbered sidebar jumps, or `<prefix> Space` (`⇧⌘A` / `Ctrl+Shift+A`) to jump straight to the next agent waiting on your input or approval.

## Answering approval requests

Press `<prefix> y` to allow the request an agent is waiting on, once, or `<prefix> u` to deny it. The card shows these keys on its buttons when they'll answer it.

- They answer the agent in the selected pane. While a terminal is selected, they answer the agent in view that's waiting, as long as there's only one, and the cursor stays in the terminal.
- With several requests open, they answer the first, then the next.
- A request has to be on screen for half a second first, so a key pressed for one request doesn't answer another that has just replaced it. If the card is scrolled out of view, the first press scrolls to it.
- **Allow for session**, plans and an agent's private prompts are answered on the card.

To use a direct shortcut, bind `approve-request` and `deny-request` in [Configuration](/configuration/).

## Moving between messages

Press `⌥PageUp` (`Alt+PageUp` on Linux and Windows) to put the message above at the top of the chat. From the middle of a long reply, that's the prompt it answers. Press again to go further back. `⌥PageDown` (`Alt+PageDown`) goes to the next message, and after the last one to the end of the chat.

- On a MacBook keyboard, `PageUp` and `PageDown` are `Fn↑` and `Fn↓`, so press `⌥Fn↑` and `⌥Fn↓`.
- They work while you're typing a prompt, and leave your draft as it is.
- They stop at every message sent to the agent, as the ticks beside the chat do. That includes messages from other agents and scheduled wake-ups.
- Going back stops following a reply that's still being written. Going past the last message follows it again.
- A focused terminal keeps these keys. **Previous message** and **Next message** in the command palette work from there, as long as only one agent is in view.

To use other keys, bind `previous-message` and `next-message` in [Configuration](/configuration/).

## Showing every step

Press `⌃O` (`Ctrl+O` on Linux and Windows) to show each of the agent's commands, reads, searches and edits on a row of its own, and again to fold them into summaries. See [Every step in detail](/agents/#every-step-in-detail).

A focused terminal, web page or device keeps this key. From a terminal, use **Show every step** in the command palette, as long as only one agent is in view. After the prefix key, `⌃O` still focuses on the current project.

To use another key, bind `toggle-steps` in [Configuration](/configuration/).

## Scrolling a terminal

These move through the output of the terminal that has focus.

| Action | macOS | Linux / Windows |
| --- | --- | --- |
| Page up / down | `⌘PageUp` / `⌘PageDown` | `Shift+PageUp` / `Shift+PageDown` |
| Top / bottom | `⌘Home` / `⌘End` | `Shift+Home` / `Shift+End` |

- On a MacBook keyboard, press `⌘Fn↑` and `⌘Fn↓` for a page, and `⌘Fn←` and `⌘Fn→` for the top and the bottom.
- A page keeps one line of the last one in view, so you can read on from it.
- New output doesn't move the lines you're reading. Typing takes you back to the bottom.
- `PageUp`, `PageDown`, `Home` and `End` on their own go to the program.
- Full-screen programs such as `vim` and `less` have no scrollback, so these keys don't scroll there. On Linux and Windows the program gets them instead.

To use other keys, bind `terminal-page-up`, `terminal-page-down`, `terminal-top` and `terminal-bottom` under `keys.direct` in [Configuration](/configuration/). They work only while a terminal has focus, so the same keys keep their meaning elsewhere.

## Sending a terminal's selection to a chat

| Action | macOS | Linux / Windows |
| --- | --- | --- |
| Send the selected text to the chat beside the terminal | `⌘↩` | `Ctrl+Alt+Enter` |

- The text goes as a message of its own, and the chat's draft stays as it is. If the agent is working, it steers the running turn, or is queued if you've [set `Enter` to queue](/terminals/#send-it-at-once). See [Send output to an agent](/terminals/#send-it-at-once).
- It works while a terminal has focus and text is selected in it. Otherwise the key keeps its meaning: without a selection it goes to the program, and in a prompt `⌘↩` sends the prompt.

To use another key, bind `terminal-send-to-chat` under `keys.direct` in [Configuration](/configuration/).

## Copying the agent's last command

Press `<prefix> ⌃Y` to copy the last shell command the agent wrote in its replies, however far up the chat it is, then paste it where you want to run it. The cursor stays where it is.

- It copies from the agent in the selected pane. While a terminal is selected, it copies from the agent in view, as long as there's only one.
- The command is the last code block marked as a shell language, such as `sh`, `bash`, `console` or `powershell`. Blocks with no language aren't copied, as they often hold output. Neither are commands the agent ran itself.
- If the block shows `$ ` prompts and output, only the commands are copied when Chasm can tell them apart.
- There's no line break at the end, so a single-line command waits for you to press `Enter` after you paste it.

To use a direct shortcut, bind `copy-last-command` in [Configuration](/configuration/).

## Changes panel

These work while the Changes panel has focus.

| Action | Key |
| --- | --- |
| Previous / next row in the commit list | `↑` / `↓` or `K` / `J` |
| Extend the selection | `⇧↑` / `⇧↓` |
| Older / newer commit | `[` / `]` |
| Previous / next file | `P` / `N` |
| Everything since the base branch | `B` |
| Last turn | `L` |
| Uncommitted | `U` |
| Group commits by turn | `T` |
| Show / hide the commit list | `H` |
| Show / hide the file list | `F` |
| Refer to the selection in the chat | `A` |
| Next / previous comment, yours or from the pull request's review | `⇧N` / `⇧P` |
| Open or close the comment you went to | `Enter` |
| Leave the comment you went to out of what is sent, or include it again | `X` |
| Choose which chat gets your comments | `S` |
| Send your comments | `⌘↩` (macOS) / `Ctrl+Enter` (Linux/Windows) |
| Copy the commit's hash | `Y` |
| Ask the agent to commit what's uncommitted | `C` |
| Show 20 more / all of the unchanged lines at the first gap in view | `E` / `⇧E` |
| Open the whole file (Markdown opens rendered), or go back to the diff | `O` |
| Scroll the diff | `PageUp` / `PageDown` or `⇧Space` / `Space` |
| Top / end of the diff | `Home` / `End` |
| Undo the last discard or rebase | `⌘Z` (macOS) / `Ctrl+Z` (Linux/Windows) |
| Go to a line | `⌃G` |
| Show these keys in the panel | `?` |

To use other keys for comments, bind `next-comment`, `previous-comment`, `open-comment`, `leave-out-comment`, `choose-comment-chat` and `send-comments` in [Configuration](/configuration/).

## Chat composer

| Action | Key |
| --- | --- |
| Send prompt (steer a running turn, or [answer an open request](/agents/#answer-from-the-composer)) | `Enter` (or `⌘↩` on macOS, `Ctrl+Enter` on Linux/Windows) |
| New line, or the [next item in a list](/agents/#working-in-the-composer) | `⇧Enter` (`Shift+Enter`) |
| Queue follow-up while agent is running | `⌥Enter` (`Alt+Enter`) |
| [Edit your latest queued prompt](/agents/#queued-prompts) | `⌥⇧Enter` (`Alt+Shift+Enter`) |
| Save / cancel the edit of a queued prompt | `Enter` / `Esc` |
| Stop running turn (when composer is empty) | `Esc` |
| Rewind conversation & files (when idle) | `Esc Esc` |
| Answer multiple-choice agent question | `1`–`9` (`Enter` to advance / submit) |
| Move to the agent's open inline question, so digits answer it (press again to return) | `Tab` |
| Cycle agent (before first message) | `⇧Tab` |
| Increase / decrease reasoning effort | `⌥↑` / `⌥↓` (`Alt+Up` / `Alt+Down`) |
| Stash draft | `⌘S` (macOS) / `Ctrl+S` (Linux/Windows) |
| Paste long text as plain text (not a chip) | `⇧⌘V` (macOS) / `Ctrl+Shift+V` (Linux/Windows) |
| Recall previous / next prompt | `↑` / `↓` at the first / last line |
| Scroll transcript from composer | `PageUp` / `PageDown` |
| [Previous / next message](#moving-between-messages) | `⌥PageUp` / `⌥PageDown` (`Alt+PageUp` / `Alt+PageDown`) |
| [Show every step, or fold them](/agents/#every-step-in-detail) | `⌃O` (`Ctrl+O`), also outside the composer |
| Select attachment chip (from start of draft) | `Backspace` (`←`/`→` move · `Enter` mark up · `Backspace` remove) |
| Slash commands / files, chats and worktrees / issues and pull requests | `/` at start of prompt · `@` anywhere · `#` anywhere (`↑`/`↓` choose · `Tab` takes the first) |

On Linux, window managers such as dwm and xmonad open a terminal on `Alt+Shift+Enter`, and a keyboard layout switch on `Alt+Shift` keeps the shortcut from reaching Chasm. If yours does either, bind another key:

```yaml
keys:
  composer:
    ctrl-alt-enter: edit-queued
```

On macOS, you can also open the composer pickers directly: `⌥⌘A` (agent), `⌥⌘O` (model), `⌥⌘U` (mode), `⌥⌘E` (reasoning effort), `⌥⌘L` (location, in a new chat), and `⌥⌘B` (starting branch, in a new worktree). On Linux and Windows, location and starting branch use `Alt+L` and `Alt+B`.

## App, search, and profiles

| Action | Prefix | macOS | Linux / Windows |
| --- | --- | --- | --- |
| Command palette | `:` | `⇧⌘P` | `Ctrl+Shift+P` |
| Search past sessions | - | `⌘K` | `Ctrl+Shift+S` |
| Open history | - | `⌘Y` | `Ctrl+Shift+Y` |
| Find in pane (chat, terminal, diff, History, or browser preview; next / prev) | - | `⌘F` (`⌘G` / `⇧⌘G`) | `Ctrl+Shift+F` (`Ctrl+Shift+G` / `Ctrl+Shift+R`) |
| Switch profile / last profile | `⌃P` / - | `⇧⌘U` / `⇧⌘J` | - |
| Select theme | `t` | - | - |
| Annotate local browser preview, or comment on its selected text | - | `⇧⌘M` | `Ctrl+Shift+M` |
| Larger / smaller / reset text size | - | `⌘+` / `⌘-` / `⌘0` | `Ctrl++` / `Ctrl+-` / `Ctrl+0` |
| All shortcuts card | `?` | `⌘/` | `Ctrl+Shift+I` |
| Settings | - | `⌘,` | `Ctrl+,` |

See [Configuration](/configuration/) to rebind any prefix, direct, or composer shortcut, or to add custom popups and scripts.
