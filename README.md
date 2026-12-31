# <picture><source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg"><img src="assets/logo-light.svg" alt="Chasm" width="224"></picture>

> Cross-harness agent session manager

A native GPU-accelerated coding agent workspace with a built-in terminal multiplexer.

Chasm is the spiritual successor to [workmux](https://github.com/raine/workmux). Workmux runs CLI agents in git worktrees inside tmux. Chasm keeps that worktree workflow and moves it into a native GPUI app backed by a local daemon, trading agent TUIs for a consistent chat UI alongside your terminals and diffs.

It's built to replace tmux without breaking muscle memory. There are prefix-based shortcuts, splits, popups (YES!), and sessions that stay alive when you close the window. I killed my tmux server on December 11, 2026 and have been using Chasm as a daily driver since.

<p align="center">
  <img src="assets/screenshot-2026-12-25.webp" alt="Chasm screenshot" />
  <br /><sub><a href="#screenshots">More screenshots below ↓</a></sub>
</p>

## What it does

- **One chat UI for five harnesses:** Claude Code, Codex, Antigravity, Pi, and OpenCode, with file-aware rewind, fork, `/side` chats, cross-harness handoff, and image markup.
- **Built-in GPU terminal multiplexer:** tabs, nested splits, floating popups, and per-worktree layouts alongside your chats.
- **Keyboard-first:** tmux-style prefix keys, direct shortcuts, window switcher, file/text search, and command palette.
- **Persistent sessions, on-demand harnesses:** active agents and terminals survive closing the window, restarts, and updates; transcripts stay searchable while idle harnesses use no RAM.
- **Worktrees and Git:** parallel branches, PR checkouts, `.chasm.yaml` hooks, GitHub issues/PRs in the sidebar, serialized rebases and merges, and 30-day snapshots.
- **Diffs and PR review:** inspect branch, commit, or turn diffs beside your chat, send inline and GitHub PR review comments to an agent, and merge or push in place.
- **Browser previews and iOS Simulators:** local or remote web previews with region annotations, plus per-worktree iOS Simulators (macOS) with view inspection and recorded replay.
- **Multi-agent, automations, and watches:** dispatch worker agents with auto-reports, run scheduled automations in their own worktrees, and watch issues, pages, or CI in the background.
- **Remote Linux servers over SSH:** keep agents and terminals working while your computer sleeps, sync changes back into local worktrees, and preview server ports.
- **Profiles, usage, and custom status bar:** isolated work/personal accounts, live plan pace and cost breakdowns, custom status bar widgets, and 100+ themes.
- **Scriptable like tmux:** automate worktrees, layouts, terminals, previews, devices, and agents via the `chasm` CLI.

## Install

**Homebrew on macOS (Apple silicon)**

```sh
brew install --cask raine/chasm/chasm
```

**Shell installer for macOS (Apple silicon) and Linux (x86-64)**

```sh
curl -fsSL https://raw.githubusercontent.com/raine/chasm/main/install.sh | bash
```

**Windows (x64, preview)**

```powershell
irm https://raw.githubusercontent.com/raine/chasm/main/install.ps1 | iex
```

Chasm updates itself after that. See [Install](https://chasm.build/getting-started/#install-chasm) for where files go, the packages Linux needs, and why Windows may warn about the executables.

## Docs

Read the full documentation at **[chasm.build](https://chasm.build/getting-started/)**, or point your agent to `chasm docs`:

- [Getting started](https://chasm.build/getting-started/): install, open your first project, and start a chat and terminal split
- [Tutorial](https://chasm.build/tutorial/): project roots, sidebar workflow, starting agents, `/coordinator`, and everyday shortcuts
- [Keyboard shortcuts](https://chasm.build/keyboard-shortcuts/): tmux-style prefix keys, direct shortcuts, and command palette
- [Agents](https://chasm.build/agents/): harnesses, prompts, approvals, rewind, fork, and side chats
- [Coordinating agents](https://chasm.build/coordinating-agents/): leads and workers, and answering workers from one chat
- [Changes](https://chasm.build/changes/): reviewing diffs, commenting on lines, and rebasing, merging, or pushing
- [Browser preview](https://chasm.build/browser-preview/): local and server pages beside a chat, with annotations
- [Devices](https://chasm.build/devices/): an iOS Simulator for each worktree, used by agents and by you, with inspect and recordings
- [Worktrees](https://chasm.build/worktrees/): parallel branches, PR checkouts, serialized rebase/merge, cleanup, and 30-day snapshots
- [Terminals](https://chasm.build/terminals/): GPU terminals, nested splits, overlay popups, and persistent sessions
- [Servers](https://chasm.build/servers/): agents on a Linux server over SSH, copying projects, files, ports, and connection problems
- [Automations](https://chasm.build/automations/): scheduled prompts that run in a new chat or worktree and notify you when there's something to know
- [Background watches](https://chasm.build/watches/): check issues, pages, or commands on a schedule and wake the chat's agent only on a match
- [Profiles & history](https://chasm.build/profiles-and-history/): isolated work/personal accounts, usage meters, and session search
- [Configuration](https://chasm.build/configuration/): `config.yaml` and `.chasm.yaml` reference
- [Shell completion](https://chasm.build/shell-completion/): `Tab` for commands, agents, branches and worktrees in zsh, bash and fish

## Performance

Against official Linux x86-64 releases of Orca and T3 Code on the same machine (Ryzen 9 9950X3D, CachyOS):

| | Chasm (`main`) | Orca `1.4.327` | T3 Code `0.1.18` |
| --- | ---: | ---: | ---: |
| **Installed size (extracted)** | **180 MiB** | 923 MiB | 686 MiB |
| **Cold startup** (1 repo, median of 5) | **287 ms** | 1,581 ms | 1,281 ms |
| **Empty workspace RAM** (16 worktrees; PSS) | **238 MiB** | 725 MiB | 763 MiB |
| **RAM in use** (6 chats, 10 terminals, diffs; PSS) | **419 MiB** | 1,170 MiB | 914 MiB |
| **RAM in use, Process Manager** (RSS) | **644 MiB** | 2,137 MiB | 1,621 MiB |
| **Active CPU** (10 dev terminals + 2 live dev servers) | **0.62%** | 5.71% | 4.16% |
| **Print 10 MB truecolor text** (`colour`, median of 3) | **0.04 s** (245 MB/s) | 3.50 s (2.7 MB/s) | 0.36 s (26.9 MB/s) |

On macOS (Apple M2 Max, 60 worktrees, 151 sessions, 20 terminals), Chasm uses ~116 MiB idle and ~153 MiB active RSS, and starts to ready in ~76 ms.

<details>
<summary>Full benchmarks, macOS numbers and methodology</summary>

**macOS**: measured on an Apple M2 Max (120 Hz) with 8 projects, 60 worktrees, 151 sessions, and 20 terminals (`scripts/bench`, `scripts/term-gui-bench`, `scripts/term-bench`):

- ~116 MiB idle and ~153 MiB active RSS.
- ~76 ms startup to ready, and ~258 ms reconnect across a `chasmd` restart.
- 3.6 ms mean terminal key-to-paint, and 1.58 ms p50 frames on 120 Hz fullscreen redraws (1.31 ms across 4 busy splits).
- 137.8 MB/s `colour` and 60.6 MB/s `cat` throughput in `chasm-shim` with packed cold scrollback (vs 95.9 MB/s Alacritty and 81.2 MB/s Ghostty `cat`, 120x40).
- 13.4 MiB shim RSS after printing 100k lines at 120 columns, of which it keeps the last 33,333 (vs 468.5 MiB Alacritty and 1,301.3 MiB Ghostty).

**Memory under active use** (4 repos / 16 worktrees with multi-file diffs, progressive stages, each settled 20-60s for GC on a quiet machine with `swap = 0`; `PSS` = `Pss + SwapPss`, `app PSS` excludes mock `claude` and terminal workload child scripts):

| Stage | Chasm (`main`) | Orca `1.4.327` | T3 Code `0.1.18` |
| --- | ---: | ---: | ---: |
| 0. Empty 16 worktrees @ 35s (PSS / anon / RSS) | 238 / 68 / 285 MiB | 725 / 456 / 1,223 MiB | 763 / 511 / 1,351 MiB |
| 1. + 6 Claude chats × 10 turns (PSS / app PSS / RSS) | 352 / 312 / 464 MiB | 1,042 / 1,001 / 1,797 MiB | 872 / 829 / 1,516 MiB |
| 2. + 10 dev terminals (4×12k + 4×4k + 2 dev; PSS / app PSS / RSS) | 419 / 339 / 644 MiB | 1,157 / 1,070 / 2,027 MiB | 917 / 868 / 1,624 MiB |
| 2. Active CPU during 10 terminals + 2 live dev servers | 0.62% | 5.71% | 4.16% |
| 3. + 4 multi-file diffs browsed (PSS / app PSS / anon / RSS) | 419 / 339 / 207 / 644 MiB | 1,170 / 1,083 / 877 / 2,137 MiB | 914 / 865 / 652 / 1,621 MiB |
| 4. + 2 local browser previews <sup>1</sup> (PSS / app PSS / RSS) | 676 / 596 / 1,168 MiB | 1,129 / 1,037 / 2,093 MiB | 918 / 868 / 1,625 MiB |
| 5. Final 60s settled soak <sup>1</sup> (PSS / app PSS / anon / RSS) | 664 / 583 / 351 / 1,168 MiB | 1,161 / 1,069 / 879 / 2,136 MiB | 913 / 865 / 658 / 1,607 MiB |
| 5. Final idle CPU (20s avg, % of 1 core) | 0.12% | 2.76% | 0.34% |

<sub><sup>1</sup> In Stage 4-5, Chasm spawned two live WebKitGTK preview renderers (`+244 MiB` PSS, `+144 MiB` private anon, settling to `664 MiB` PSS) and Orca spawned its Chromium `<webview>` renderer; T3 Code's right panel stayed on Files during automation so its Stage 4-5 numbers exclude browser preview renderers.</sub>

**Cold startup & terminal throughput** (`scripts/term_driver.py`, median of 3 runs; startup median of 5 runs):

| Metric | Chasm (`main`) | Orca `1.4.327` | T3 Code `0.1.18` |
| --- | ---: | ---: | ---: |
| Cold startup, wall clock in `systemd-run` (1 repo, median of 5) | 287 ms | 1,581 ms | 1,281 ms |
| `cat` (100 MB plain ASCII) | 87.0 MB/s | 11.9 MB/s | 162.4 MB/s |
| `colour` (10 MB truecolor per cell) | 244.6 MB/s (0.04 s) | 2.7 MB/s (3.50 s) | 26.9 MB/s (0.36 s) |
| `unicode` (10 MB CJK/emoji/combining) | 55.3 MB/s | 11.0 MB/s | 30.9 MB/s |
| `lines` (100,000 lines / 10.1 MB) | 96.8 MB/s (0.10 s) | 12.1 MB/s (0.80 s) | 165.2 MB/s (0.06 s) |
| Peak RAM after 130 MB terminal dump (@ 2s pre-GC / @ 20s post-GC, PSS) | 266 / 270 MiB | 2,147 / 891 MiB | 1,224 / 864 MiB |

**Methodology & notes:**

- **Builds**: Stripped Linux x86-64 release build of Chasm from `main` (post-`0.1.15`, `180 MiB` extracted with `chasm-webkit`), compared against official Linux x86-64 releases (`orca-linux.AppImage` `1.4.327`, `T3-Code-x86_64.AppImage` `0.1.18`). AppImages were extracted to disk beforehand so cold startup pays no squashfs/FUSE overhead.
- **Environment**: Isolated GPU-accelerated virtual `kwin_wayland` (`1440×900`, NVIDIA RTX 4090, driver `620.70.06`) running outside each app's cgroup, with fresh isolated `HOME`/`XDG_*` profiles (onboarding dismissed prior to timing). Structured chats ran against an identical deterministic mock `claude` CLI speaking Claude Code's `stream-json` protocol (thinking, tool calls, code blocks, and tables).
- **Startup timing**: Wall-clock launch against a settled `kwin_wayland` compositor (matching a live desktop session) inside `systemd-run --user --scope` with real user D-Bus (`chasm-app`'s internal `launch: workspace` median is `18 ms`).
- **Accounting**: Linux cgroup v2 (`systemd-run --user --scope`) plus `/proc/<pid>/smaps_rollup` (`Pss + SwapPss`, `Pss_Anon + SwapPss`, and `Rss + Swap` so zram-swapped pages are never hidden), summing every scope and slice spawned by each app and verified against `/proc/*/environ`: Orca's `app-orca\x2dide-*`, `orca-daemon-*`, `orca-terminal-host-*`, `orca_ptys_*.slice`, and `orca_agents.slice`, and T3 Code's `app-com.t3tools.T3Code-*`.
- **PSS vs. anon vs. RSS**: `PSS` splits shared library pages proportionally across processes (on a quiet Linux machine with NVIDIA Vulkan, ~170 MiB of Chasm's empty PSS is shared read-only NVIDIA Vulkan driver `.so` pages; private `anon` is `68 MiB` empty and `207 MiB` total / `131 MiB` app-only in Stage 3 vs. `877 / 797 MiB` Orca and `652 / 610 MiB` T3 Code). Summed `RSS` counts shared pages per process, closer to what Process Manager / Activity Monitor displays.
- **GC & scrollback differences**: Every stage settled 20-60s so Electron's V8 GC could shed transient heap before sampling. By default, Chasm keeps 10,000 scrollback lines per terminal in packed cold storage (configurable up to 4M cells, or 33,333 lines at 120 columns), T3 Code keeps ~10,500 lines in its live Ghostty WASM terminal (10 MB cap; 5,000 lines / 8 MiB server replay history), and Orca defaults to 5,000 rows.

</details>

## How it compares to Orca and T3 Code

Chasm covers most of the day-to-day workflow of [Orca](https://github.com/stablyai/orca) and [T3 Code](https://github.com/pingdotgg/t3code), including git worktrees, diffs with inline comments, rewind/fork/side chats, browser previews with annotations, multi-agent orchestration, searchable history, and multi-account usage tracking.

<details>
<summary>Full feature comparison</summary>

| | Chasm | Orca | T3 Code |
| --- | --- | --- | --- |
| **Runtime** | Native Rust (GPUI) | Electron + web | Electron + web |
| **Platforms** | macOS (arm64), Linux and Windows (x64) | macOS, Linux, Windows, web, iOS/Android | macOS, Linux, Windows, web, iOS/Android |
| **Chat UI agents** | Claude Code, Codex, Antigravity, Pi, OpenCode | 20+ structured chat + any terminal CLI | 9 built-in + any ACP agent |
| **Persistence** | Per-process shims (agents & terminals survive app close and daemon upgrades) | Daemon + Rust PTY host (terminals survive upgrades; chats auto-resume) | Background server (survives client close; threads auto-continue on restart) |
| **Layout** | Free tabs & nested splits (agents + terminals) | Free tabs & nested splits (any pane type) | Main thread + tabbed right panel (+ terminal splits, pop-outs) |
| **Keyboard / tmux** | Tmux prefix keys, direct shortcuts, command palette, overlay popups, scripted layouts | Direct shortcuts, command palette | Direct shortcuts, command palette |
| **Worktrees & Git** | `.chasm.yaml`, PR checkout, serialized rebase/merge, 30-day snapshots | `orca.yaml`, PR checkout & stacked PRs, GitHub/GitLab/Linear/Jira views | `t3.json`, multi-host PR review & merge, Linear/Jira views |
| **Diffs & review** | Uncommitted/branch/commit/turn diffs, file viewer, inline comments, GitHub review comments | Uncommitted/branch/commit/turn diffs, Monaco editor, inline comments | Uncommitted/branch/turn/commit diffs, file editor, inline comments |
| **Session tools** | Rewind (+ files), fork, `/side` chats, handoff, image markup | Rewind (+ files), fork, `/side` chats, handoff, chat ↔ CLI, image/video markup | Rewind (+ files), fork, `/side` chats, mid-thread switch, image markup |
| **Browser preview** | Localhost split, agent control, annotations | Embedded Chromium, agent control, Design Mode/annotations, extensions | Embedded/streamed browser, agent control, picker/annotations, recordings |
| **Orchestration** | `chasm` CLI, `/coordinator`, worker auto-reports, automations, watches, wake-ups | `orca` CLI, workers, automations, Slack/GitHub/Linear bots | Subagents, `t3` CLI, schedules, workflows |
| **History & accounts** | SQLite search (incl. external CLIs), isolated profiles, usage meters | Cross-agent history (incl. external CLIs), account switching, usage tracking | Cross-host search, multi-account, usage tracking |
| **Remote & mobile** | Linux servers over SSH (x86-64 and arm64) | SSH, remote server, cloud VMs, web, mobile | LAN/Tailscale, SSH, T3 Connect, web, mobile |

</details>

## Bro, why leave tmux??? (my tmux pain points)

- **Sessions get lost, and keeping them open eats RAM.** In tmux, an agent session is just a process sitting in a pane somewhere. You have to choose between leaving idle agents eating memory so you don't lose them, or closing panes and having to dig them back up later with each CLI's resume command or [claude-history](https://github.com/raine/claude-history). In Chasm, sessions are first-class. Transcripts live in SQLite, stay searchable and easy to reopen, and the harness CLI only runs when you actually use it.
- **Every harness has its own TUI.** Switching between Claude Code, Codex, etc. in tmux means having to deal with different terminal interfaces, shortcuts, and tooling. Chasm has them behind a consistent chat UI with shared commands, shortcuts, and skills, so switching harnesses feels like switching models rather than switching apps. Pi was partially a solution to this, but who wants to run a harness within a harness.
- **Everything beyond panes is a hack.** Tmux only gives you terminal panes, so even a [project sidebar](https://workmux.dev/guide/sidebar/) means running a separate TUI process in a split inside every single window. In a native GUI, a sidebar, diff panel, search, and notifications are just part of the app.

## Screenshots

<p align="center">
  <img src="docs/src/assets/screenshots/device.webp" alt="Agent chat beside a live iPhone simulator, where the agent taps a filter it has just added to a mountain huts app" />
  <br /><sub><strong>iOS Simulators (macOS).</strong> Each worktree gets its own simulator beside the chat. Watch the agent build your app and try it out, or take over yourself. <a href="https://chasm.build/devices/">See how.</a></sub>
</p>

<table>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/readme/subagents.webp" alt="Lead agent chat split beside a live background subagent pane showing progress, tokens, and tool calls" />
      <br /><sub><strong>Native subagents.</strong> Hand work to background subagents, inspect their live progress and tool calls in a side pane, and keep chatting with the lead.</sub>
    </td>
    <td width="50%" valign="top">
      <img src="assets/readme/browser.webp" alt="Live agent chat split beside a localhost browser preview with a spotlighted region annotation and note card" />
      <br /><sub><strong>Browser preview &amp; annotations.</strong> Open a local dev server beside your chat, mark any region on the page, and send a note straight to the agent.</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/readme/rewind.webp" alt="Rewind panel stepping back through earlier prompts with dimmed turns and rollback preview" />
      <br /><sub><strong>Rewind (<code>Esc Esc</code>).</strong> Step back to any earlier prompt, preview dimmed turns and file rollbacks, and undo until you send the next message.</sub>
    </td>
    <td width="50%" valign="top">
      <img src="assets/readme/window-switcher.webp" alt="Window switcher overlay listing projects, worktrees, PR badges, and live tabs" />
      <br /><sub><strong>Window switcher (<code>⌘P</code> / <code>Ctrl+Shift+Space</code>).</strong> Jump to any project, worktree, branch, or tab across profiles without touching the mouse.</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/readme/processes.webp" alt="Processes popover showing Chasm memory breakdown, idle agent cleanup, and per-worktree usage" />
      <br /><sub><strong>Processes &amp; memory breakdown.</strong> Memory and CPU per agent and terminal, grouped by worktree, with one-click stop for idle agents.</sub>
    </td>
    <td width="50%" valign="middle">
      <img src="assets/readme/usage.webp" alt="Status bar usage meter and hover popover showing 5-hour and weekly pace" />
      <br /><sub><strong>Usage limits &amp; pace.</strong> 5-hour and weekly limits with a marker for elapsed time so you can see your pace.</sub>
    </td>
  </tr>
</table>

<p align="center">
  <img src="docs/src/assets/screenshots/status-bar-loop.webp" width="620" alt="Four rows of custom status bar items, including CPU graphs, disk space, network traffic, battery, timers, world clocks, deploy steps, music, and weather" />
  <br /><sub><strong>Custom status bar.</strong> Put anything you want to keep an eye on in the status bar: a build server's CPU, deploys, disk space, the weather. Agents can write the widgets for you. <a href="https://chasm.build/status-bar/">See how.</a></sub>
</p>

<p align="center">
  <img src="docs/src/assets/screenshots/status-bar-server.webp" width="332" alt="Custom status bar widget for a build server with its hover card open, showing its CPU history, the load of each thread, temperatures, memory, swap and GPU, and the jobs running on it" />
  <br /><sub><strong>Example of a custom widget.</strong> A build server's CPU and job slots in the status bar, with temperatures, memory and each job's CPU use in the hover card.</sub>
</p>

<p align="center">
  <img src="assets/readme/open-branch.webp" width="680" alt="Open branch or PR picker listing local branches, remote branches, and pull requests with check status and review badges" />
  <br /><sub><strong>Open branch or PR (<code>⇧⌘N</code> / <code>&lt;prefix&gt; g</code>).</strong> Pick any local branch, remote branch, or pull request to open in its own worktree with an agent or just a shell.</sub>
</p>

<p align="center">
  <img src="assets/readme/quick-search.webp" width="680" alt="Quick search overlay filtering past sessions across harnesses with highlighted snippets" />
  <br /><sub><strong>Quick search (<code>⌘K</code> / <code>Ctrl+K</code>).</strong> Full-text search across every session from any harness or profile.</sub>
</p>

<p align="center">
  <img src="assets/readme/session-ref.webp" width="680" alt="Composer with a Cmd-clicked session reference chip inserted inline" />
  <br /><sub><strong>Cross-session references.</strong> <code>⌘</code>-click (<code>Ctrl</code>-click) any session in the sidebar to drop a live reference chip into your prompt.</sub>
</p>

<p align="center">
  <img src="assets/readme/themes.webp" alt="Chasm workspace sliced across five dark and light themes: Catppuccin Mocha, Tokyo Night Day, Gruvbox Dark, Rosé Pine Dawn, and Dracula" />
  <br /><sub><strong>100+ built-in themes.</strong> Catppuccin, Tokyo Night, Gruvbox, Rosé Pine, Dracula, Kanagawa, Nord, Solarized, and more — dark, light, or automatic with your OS. <a href="https://chasm.build/themes/">Or make your own.</a></sub>
</p>

## Credits

- [GPUI](https://www.gpui.rs/) from [Zed](https://github.com/zed-industries/zed) for the native UI framework.
- [`alacritty_terminal`](https://github.com/alacritty/alacritty) and [`vte`](https://github.com/alacritty/vte) for terminal emulation.
- [Orca](https://github.com/stablyai/orca) and [t3code](https://github.com/pingdotgg/t3code) for design and architecture inspiration.
