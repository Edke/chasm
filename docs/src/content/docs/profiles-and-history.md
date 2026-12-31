---
title: Profiles & history
description: Isolate work and personal accounts with profiles, track plan usage across accounts, and search past sessions from Chasm and external CLIs.
---

Chasm keeps your accounts cleanly separated with **profiles** and keeps every conversation searchable and easy to resume with **local session history**.

## Profiles

If you use separate accounts for work and personal projects, or work across multiple clients, profiles let you isolate them inside a single Chasm installation. Each profile gets its own:

- **Harness config directories** (`claude_dir`, `codex_dir`, `pi_dir`, and optionally `gh_config_dir`)
- **Credentials and environment variables** (`env`)
- **Project roots** (`roots`) that automatically assign repositories to the right profile
- **Sidebar view**, showing only the active profile's projects, worktrees and [automations](/automations/)

Without a `profiles` section in your config, Chasm runs a single default profile using your normal environment and standard harness directories.

### Configuring profiles

Define profiles under `profiles` in `config.yaml` (see [Configuration](/configuration/) for file locations and editing):

```yaml
profiles:
  work:
    label: Work
    color: "#7aa2f7"
    default: true
    roots:
      - ~/work
    claude_dir: ~/.claude-work
    codex_dir: ~/.codex-work
    pi_dir: ~/.pi-work/agent
    gh_config_dir: ~/.config/gh-work
    env:
      GH_HOST: github.example.com

  personal:
    label: Personal
    color: "#9ece6a"
    roots:
      - ~/code
    claude_dir: ~/.claude
    codex_dir: ~/.codex
    pi_dir: ~/.pi/agent
    agy: false
```

`label` and `color` set the name and dot shown in the sidebar (by default, the capitalized ID and a color by position). `default: true` marks the profile shown first and offered first for folders outside every profile's `roots`; without one, the first profile is the default. A harness directory left unset uses the standard one (`~/.claude`, `~/.codex`, `~/.pi/agent`), and without `gh_config_dir` every profile shares gh's own config, where gh picks the login by host.

A few important details about how profile isolation works:

- **No credential bleed**: When profiles are configured, agents, terminals, and hooks only receive credentials from their profile's harness directories and `env`, never ambient credentials from elsewhere on your machine.
- **Directories have their own keys**: `env` can't set `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `PI_CODING_AGENT_DIR`, `GH_CONFIG_DIR`, or `CHASM_` variables; use the profile's directory keys instead.
- **A profile with errors isn't applied**: If any of a profile's keys is wrong (including a misspelled key), Chasm leaves the whole profile out until it's fixed rather than start agents with the wrong account.
- **Sign in once per directory**: Chasm never creates missing harness config directories automatically, so a typo won't quietly look like a signed-out account. Sign in to each custom directory once before starting agents in that profile.
- **Automatic project matching**: Any repository under a profile's `roots` is assigned to that profile automatically (when roots overlap, the deepest match wins). If you open a folder outside every profile's `roots`, Chasm asks which profile it belongs to.
- **Per-profile harness toggles**: Set `codex: false`, `agy: false`, or `opencode: false` on a profile that doesn't have an account for that harness. (Because Antigravity shares a single login across profiles, turning `agy: false` keeps it out of profiles where you don't want it used.)
- **Shell awareness**: Every terminal started in a profile receives `CHASM_PROFILE` set to the profile's ID, so your shell config can adapt prompts or aliases if you want.

### Switching profiles & moving projects

When you have two or more profiles configured, a profile button appears at the top of the sidebar with the active profile's color dot and name.

- **Open the profile switcher**: Click the sidebar profile button, press `⇧⌘U` (macOS), use `Prefix` + `⌃P`, or run **Switch profile** from the command palette. The switcher shows each profile's roots, live agent count, and whether any agents or automations in another profile need you.
- **Jump back to the previous profile**: Press `⇧⌘J` (macOS) or run **Last profile** from the command palette to flip straight back without opening the switcher.
- **Move a project**: Right-click a project in the sidebar to move it to another profile. Future agents and terminals in that project will use the new profile's accounts, while existing sessions keep the profile they were started in.

## Usage meters

The right side of the bottom status bar shows live plan usage meters for the **active profile's** accounts, covering Claude Code, Codex, and Antigravity. When you switch profiles, the meters switch to that profile's accounts.

- **At a glance**: Each provider displays compact bars for its active rate-limit windows (such as 5-hour and weekly windows). Bars stay neutral while you're on pace, turn amber when usage is ahead of the time elapsed in the window, and turn red at 90% or above.
- **Detailed tooltip**: Hover over any meter to see exact percentages, a tick mark showing how much of each window has passed, reset times, and a pace projection (either when you'll run out at your current rate or roughly how much allowance will remain at reset). Below the provider name, it shows the account and plan read from the harness's login files (omitted for API-key logins).
- **Stays current automatically**: Claude Code and Antigravity usage is polled in the background as well as after turns, so meters reflect activity even from sessions outside Chasm.
- **Bar style**: Set `status_bar.usage.style` in `config.yaml` to `columns` (vertical bars, default) or `stacked` (horizontal bars with a percentage readout).
- **From a terminal**: Run `chasm usage` to print the same numbers, one line per limit window with reset times (agents can run it too, for example before starting a large task). Readings older than 10 minutes show their timestamp, and readings from before a window reset are omitted.

### What used up a plan

Click a provider's meter, or run **Show usage** from the command palette, to see which chats, projects, and models used up its weekly limit day by day. Another tab shows all agents together.

Use the top-left menu to pick a time range: the current or previous limit week for Claude Code, the last 7 days for other agents, or 30 days, 90 days, and all time for any agent. The chart groups by day (or by week for 90 days and month for all time).

- **Tokens**: The bars and the **New** column count uncached input and output; cached input has its own column.
- **Share of the limit**: For Claude Code, each chat shows roughly how much of the weekly limit it used, marked `~`. Because Claude only reports the total, each increase is split across chats that ran since the last report in proportion to their cost.
- **Cost**: An estimate at API prices (not what a subscription charges). Uses the agent's reported figure when available, otherwise estimates from [models.dev](https://models.dev) pricing (bundled with Chasm and refreshed at most once a day when you open the page). Models without known pricing show no cost.
- **Sessions outside Chasm**: Older sessions and terminal sessions are read from the agents' own logs in the background. Clicking one opens it in History.
- **How far back it goes**: Starts from whatever agent logs exist on first scan, then stores the figures locally without expiration so they survive agent log cleanup. Those older chats keep their titles, though they can no longer be opened.
- **Deleted sessions**: Deleting a session in History erases its title while keeping its usage counted under its project as **Deleted chat**.
- **Servers**: Each connected [server](/servers/) tracks its own usage. The page shows the active machine (named beside the title); switch to a chat or project on another machine to view its usage.
- **Long lists**: Top chats appear individually, and the rest are summed by project at the bottom.
- **Workers**: Agents started by a chat count toward it. You can also list every chat individually.

## Session history & search

In a terminal multiplexer, keeping past agent chats handy usually means leaving idle agent processes sitting in RAM, or closing them and hunting down session IDs later.

Chasm stores sessions locally instead:

- **Stored locally in SQLite**: Transcripts are kept locally and indexed in a background full-text search index. Harness CLIs only run while you're actively using a session, so you can archive or close tabs freely without losing context or wasting memory.
- **Chasm + external CLI sessions**: History indexes both Chasm sessions and conversations started directly in external CLIs (including Claude Code, Codex, Antigravity, Pi, and OpenCode) across your configured profiles.
- **Scoped to your active profile**: Both Quick Search and the History browser default to the active profile so work and personal history stay separate. Click **All profiles** whenever you want to search across every profile at once.

### Quick search

Press `⌘K` (macOS) or `Ctrl+Shift+S` (Linux and Windows) to search past sessions as you type.

Each result shows the session title, harness, project and branch (or directory path), last active time, and the matching message snippet. Press `Enter` on a result to:

- **Switch to it** if it's already a live Chasm session
- **Restore it** if it was archived in Chasm
- **Continue it in Chasm** if it came from an external CLI, resuming the conversation in its original directory (or opening it read-only if that directory no longer exists)

Matching on message text opens the session scrolled to that message with find active and highlighted (`Enter` jumps to the next match, `Esc` closes find). Matches on title, project, or branch (or on messages removed by a rewind) open normally.

![Quick search overlay filtering past sessions with matching snippets](../../assets/screenshots/quick-search.png)

<p class="media-caption">Search past sessions across harnesses with matching snippets as you type.</p>

### Snoozing sessions

Snoozing tucks a session under **Snoozed** at the bottom of the sidebar until a chosen time, until it needs input, or until you wake it manually. Right-click the session, click the alarm clock on its row, or run **Snooze session…** from the command palette. With multiple sessions selected, all of them are snoozed.

**Another time…** accepts a custom time. The line under the field previews the parsed date and time; press `Enter` to confirm or `Esc` to go back.

| Type | Snoozes until |
| --- | --- |
| `30m`, `2h`, `3d` | That long from now |
| `14:00`, `14.00`, `2pm` | That time today, or tomorrow if it has passed |
| `tomorrow`, `tomorrow 14` | Tomorrow |
| `thu`, `thu 14` | The next Thursday, which is today if it's Thursday and the time hasn't passed |
| `5 jan`, `5 jan 10:00`, `31.12.`, `31/12` | That date, next year if it has passed |

A date without a time defaults to 9:00. Chasm doesn't guess on ambiguous dates like `5.1.` or `1/5`, asking which you meant instead (use `5 jan` or `1 may` to be explicit). Times use your local time zone, including for sessions on [servers](/servers/).

### Restoring archived sessions

Click **Archived** at the bottom of the sidebar, or run **Restore an archived session…** from the command palette, to list your 20 most recently archived sessions with their project and archive time. Click one, or select it with the arrow keys and press `Enter`, to restore it.

Type to filter across all archived sessions in the active profile (showing the top 20 matches, including sessions archived on connected [servers](/servers/) labeled with the server's name). Choose **Browse all in History…** at the bottom to open History filtered to **Archived**.

#### Watches and wake-ups

Archiving a session stops its [watches](/watches/), CI watches, and [wake-ups](/agents/#wake-ups). The **Undo** notice reports how many were stopped. **Archive finished sessions** in the project menu skips sessions with active watches or wake-ups.

Undoing the archive or restoring the session later brings back everything the archive stopped (without reviving anything that had already ended):

- Watches and repeating wake-ups resume at their next scheduled time without catching up on missed runs; paused watches stay paused.
- An overdue one-time wake-up fires once immediately.
- Anything that can't resume (such as a merged PR or deleted directory) stops and explains why in the chat.

[Automations](/automations/) keep running if you archive the chat where you created them.

### History browser

For browsing and filtering, open **History** from the sidebar or press `⌘Y` (macOS) / `Ctrl+Shift+Y` (Linux and Windows).

The History view pairs a filterable session list with a side-by-side conversation preview (with folded tool calls and selectable text). It lists the sessions of the [servers](/servers/) you're connected to as well, with the machine's name on each. You can filter by:

- **Machine**, once you've added a server
- **Harness** (Claude Code, Codex, Antigravity, Pi, OpenCode)
- **Time range** (Today, Last 7 days, Last 30 days, or Any time)
- **Project** (a specific project, or sessions outside your listed projects)
- **Worktree state** (on a branch, or has a pull request)
- **Status** (archived sessions only, including those whose worktree or project is gone)

[Automation](/automations/) run chats appear on the automation's page rather than in History or search.

Type to search titles, folders, and messages. Results rank by relevance: rarer terms weigh more than common ones, and title or prompt matches rank above body text. You don't need to remember exact wording:

- **Extra or mismatched words don't hide a session.** Strong partial matches still appear, tagged with what's missing (such as `no audit`).
- **Spacing doesn't matter.** `browser mcp` matches `browsermcp` and vice versa.

The preview shows the message that matched, highlighted. Press `⌘F` (macOS) or `Ctrl+Shift+F` (Linux and Windows) to search the rest of the conversation in the preview, and `Enter` in the search field to open the session at that message.

Choose **Day** to see the same matches by when they were last active, or **Project** to group them. Without a search, History lists every session, newest first.

To see the sessions of one worktree, right-click it in the sidebar and choose **Past sessions**. History lists the sessions that ran in it, newest first, then those that ran elsewhere but mention its path in a prompt or reply, such as the one that created it. The project filter shows the worktree's name; pick another project or click **Clear** to list everything again.

Right-click any session, or use the actions in the preview, to **Continue**, **Fork** into a fresh branch of the conversation (see [Agents](/agents/)), **Open worktree**, copy its session link, ID, or CLI resume command, **Reveal** its transcript file, or **Delete** it (moving the transcript files to the Trash after confirmation; `⌘⌫` on macOS or `Ctrl+Shift+Backspace` on Linux and Windows).

![History browser showing filterable past sessions and a side-by-side conversation preview](../../assets/screenshots/history.png)

<p class="media-caption">Filter past sessions beside a live preview with one-click resume or fork.</p>

:::tip[Hiding automated tool sessions]
Sessions started by background tools like `consult-llm` are hidden from History automatically so they don't clutter your chats. If you use other tools that write session logs, you can list them under `history.hidden_sources` in `config.yaml`, and toggle hidden tool sessions back on anytime from the History harness filter.
:::

## Next steps

- Learn how to launch, fork, and rewind agent sessions in [Agents](/agents/).
- See all `profiles`, `status_bar`, and `history` options in [Configuration](/configuration/).
- New to Chasm? Start with [Getting Started](/getting-started/).
