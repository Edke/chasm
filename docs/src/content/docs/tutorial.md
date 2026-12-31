---
title: Tutorial
description: Set up project roots, open and close projects in the sidebar, start agents in worktrees, coordinate workers with /coordinator, and learn the everyday shortcuts.
---

If you haven't installed Chasm yet, start with [Getting started](/getting-started/).

## 1. Choose project roots

Chasm expects your repositories to live under one or more parent folders, like `~/code` or `~/work`. Add those folders as project roots and Chasm scans the git repositories directly inside them, so you can find and open any project by name with `⌘O` (`Ctrl+Shift+O` on Linux/Windows).

Click **Add project root…** in **Settings → Projects and worktrees** (`⌘,` on macOS, `Ctrl+,` on Linux/Windows), or run the same command from the command palette (`⇧⌘P` / `Ctrl+Shift+P`). You can also list them in `~/.config/chasm/config.yaml`:

```yaml
project_roots:
  - ~/code
  - ~/work
```

You can still open a repository or plain folder from outside your roots with **Open folder…**, and Chasm keeps it in the picker afterwards.

### Open and close projects in the sidebar

Projects in your roots don't all stay in the sidebar. Open the ones you're working on with `⌘O` (`Ctrl+Shift+O`), and close a project when you switch away by right-clicking it and choosing **Close project** (also in the command palette).

![Open project picker listing recent projects with live counts and repositories found under ~/code](../../assets/screenshots/tutorial-open-project.png)
![Open project picker listing recent projects with live counts and repositories found under ~/code](../../assets/screenshots/tutorial-open-project-light.png)

<p class="media-caption">Press <code>⌘O</code> to open any repository from your project roots into the sidebar.</p>

If you keep work and personal projects in separate folders with different accounts, see [profiles](#5-use-profiles-optional) below.

## 2. Start agents with `⌘T` and `⌘N`

- `⌘T` (`Ctrl+Shift+T` on Linux/Windows, `<prefix> a c`) opens a new agent tab in the current worktree. Use it for questions, quick work in the main checkout, or a coordinator chat.
- `⌘N` (`Ctrl+Alt+N` on Linux, `<prefix> a n` on any platform) starts an agent in a new git [worktree](/worktrees/) on its own branch so parallel tasks don't touch each other's files. Leave the branch name blank to let Chasm generate one from your prompt, or type a branch name or pick a base branch before sending. On an empty chat in the main checkout, `⌘N` switches it to start in a new worktree.
- `⇧⌘N` (`<prefix> g`) checks out an existing local branch, remote branch, or GitHub pull request in its own worktree.

![New chat composer after pressing Cmd+N, set to start Claude Code in yard-portal on a new feature/extend-hire branch from main](../../assets/screenshots/tutorial-new-worktree.png)
![New chat composer after pressing Cmd+N, set to start Claude Code in yard-portal on a new feature/extend-hire branch from main](../../assets/screenshots/tutorial-new-worktree-light.png)

<p class="media-caption">Press <code>⌘N</code> to start an agent on a new branch in its own worktree.</p>

Before sending the first message in a new chat, press `⇧Tab` to switch between your installed agents (Claude Code, Codex, Antigravity, Pi, OpenCode).

If a chat in the main checkout grows into a bigger change, ask the agent to "continue this in a worktree" or run **Move to worktree…** from the command palette to move the session onto a new branch.

When an agent finishes, press `⌘B` (`Ctrl+Shift+B` on Linux/Windows, `<prefix> d`) to open the [Changes](/changes/) panel beside the chat. You can review the diff, click any line to leave comments for the agent, and rebase, merge, or push the branch from there.

## 3. Delegate work with `/coordinator`

Keeping one coordinator chat open per project is one of the best ways to use Chasm. Open a chat in the main checkout (`⌘T`) and send `/coordinator`, either on its own before giving tasks or with your first task right after it. The coordinator answers questions itself and dispatches code changes to worker agents in separate worktrees.

- Keep one thread for the whole project. Drop in bugs, screenshots, ideas, or questions, and the coordinator manages the worktrees for you: it creates new ones, reuses existing workers as needed, and removes merged ones.
- Exploration, debugging, and test output stay inside each worker's session, so the coordinator keeps track of dozens of tasks without filling up its context window.
- Workers report back to the coordinator silently. You only get notified when a worker needs you or fails, or when the coordinator finishes. Waiting worker requests also show above the coordinator's composer so you can allow, deny, or open them right there.
- Every worker is still a regular session in a real worktree with its own diffs and terminals. You can jump into any task to inspect it, try changes yourself, or steer the agent directly.
- The coordinator can pick different harnesses or models per task, stop prototypes for review before merging, or run inside a feature worktree so workers merge into that branch instead of `main`.

![Coordinator chat in yard-portal main beside three worker worktrees in the sidebar: credit-notes finished with a grey check mark, invoice-emails working, and late-fees waiting for approval, with its Allow and Deny bar above the composer](../../assets/screenshots/tutorial-coordinator.png)
![Coordinator chat in yard-portal main beside three worker worktrees in the sidebar: credit-notes finished with a grey check mark, invoice-emails working, and late-fees waiting for approval, with its Allow and Deny bar above the composer](../../assets/screenshots/tutorial-coordinator-light.png)

<p class="media-caption">A coordinator in <code>main</code> with three workers in the sidebar and a waiting approval bar above the composer.</p>

### Example: routing side issues to a coordinator

Because any agent can message another with `chasm agent send`, a coordinator also works as an inbox for side issues. For example, you can add a rule to your repository's `AGENTS.md` telling workers to report flaky tests to the coordinator so it can have them fixed, then continue with their own task.

See [Coordinating agents](/coordinating-agents/) for notification rules and answering workers from the lead's chat.

## 4. Most useful shortcuts

Direct shortcuts and tmux-style prefix keys (`Ctrl+F` by default) both work. For a prefix shortcut, press and release `Ctrl+F`, then press the next key (for example, `Ctrl+F` then `d` for the Changes panel). Press `⇧⌘P` (`Ctrl+Shift+P`) to search every action in the command palette with its shortcut shown beside it, or `⌘/` (`Ctrl+Shift+I`, `<prefix> ?`) to see all active bindings.

With several agents running, `⇧⌘A` (`Ctrl+Shift+A`, `<prefix> Space`) jumps to the next agent needing your attention, or you can click the count buttons beside **Search sessions** in the sidebar. Press `⌘P` (`Ctrl+Shift+Space`, `<prefix> w`) to switch between any project, worktree, or tab.

![Top of the sidebar showing Search sessions with the amber waiting-on-you count button and green unread-finished count button beside it, and the amber button's tooltip displaying the Shift+Cmd+A shortcut](../../assets/screenshots/tutorial-attention.png)

<p class="media-caption">The count buttons beside Search sessions jump to agents waiting on you or with unread replies (<code>⇧⌘A</code>).</p>

| Action | macOS | Linux / Windows | Prefix |
| --- | --- | --- | --- |
| Open project | `⌘O` | `Ctrl+Shift+O` | - |
| New agent tab (current worktree) | `⌘T` | `Ctrl+Shift+T` | `a c` |
| New agent in a new worktree | `⌘N` | `Ctrl+Alt+N` (Linux) | `a n` |
| Open branch or PR | `⇧⌘N` | - | `g` |
| Window switcher (projects, worktrees, tabs) | `⌘P` | `Ctrl+Shift+Space` | `w` |
| Next agent needing attention | `⇧⌘A` | `Ctrl+Shift+A` | `Space` |
| Jump to sidebar rows 1-9 | `⌥⌘1`-`9` | *(bind in config)* | - |
| Search past sessions | `⌘K` | `Ctrl+Shift+S` | - |
| Toggle Changes (diff) panel | `⌘B` | `Ctrl+Shift+B` | `d` |
| Split terminal right / down | `⌘D` / `⇧⌘D` | `Ctrl+Shift+D` / `Ctrl+Shift+E` | `v` / `s` |
| Open file by name | `⌘E` | `Ctrl+Alt+E` (Linux), `Ctrl+Shift+U` (Windows) | `f` |
| Search file text | `⇧⌘F` | `Ctrl+Alt+F` (Linux), `Ctrl+Shift+F3` (Windows) | `/` |
| Close pane | `⌘W` | `Ctrl+Shift+W` | `x` |
| Command palette | `⇧⌘P` | `Ctrl+Shift+P` | `:` |
| All shortcuts | `⌘/` | `Ctrl+Shift+I` | `?` |

Inside the chat composer:

- Type `@` to refer to files, other sessions, or worktrees (or `⌘`-click / `Ctrl`-click a session or worktree in the sidebar).
- While an agent is running, `Enter` steers the current turn and `⌥Enter` (`Alt+Enter`) queues a follow-up.
- Press `Esc Esc` while idle to [rewind](/agents/#rewind-including-files) to an earlier prompt and optionally revert modified files.
- Type `/side <question>` to ask a quick question beside your chat without adding it to the main thread.

![Composer prompt ending in @invo with the mention menu listing matching files, worktrees, and chats](../../assets/screenshots/tutorial-at-mention.png)
![Composer prompt ending in @invo with the mention menu listing matching files, worktrees, and chats](../../assets/screenshots/tutorial-at-mention-light.png)

<p class="media-caption">Type <code>@</code> in the composer to reference files, worktrees, and other chats.</p>

See [Keyboard shortcuts](/keyboard-shortcuts/) for pane movement, approval keys, Changes panel shortcuts, and terminal scrolling. To rebind keys or turn off the prefix key, see [Configuration](/configuration/).

## 5. Use profiles (optional)

If you use separate accounts for work and personal projects (or different clients), profiles let you keep them apart in one Chasm window. Each profile has its own project roots (`roots`), harness config directories, environment variables, and sidebar view, so projects under each root open in the right profile with the right credentials.

Define them under `profiles` in `~/.config/chasm/config.yaml`:

```yaml
profiles:
  work:
    label: Work
    roots:
      - ~/work
    claude_dir: ~/.claude-work

  personal:
    label: Personal
    roots:
      - ~/code
```

Once you have two or more profiles, a switcher appears at the top of the sidebar. Switch from there or press `⇧⌘U` (`<prefix> ⌃P`), and on macOS press `⇧⌘J` to jump back to the previous profile. See [Profiles & history](/profiles-and-history/#profiles) for the rest of the profile options and how credentials stay separate.

## Where to go from here

That's about 90% of what you need to be productive in Chasm. You can get far with this setup alone. When a project needs more, Chasm adapts to how you work, and its building blocks (the `chasm` CLI, `.chasm.yaml` hooks, and scheduled agents) let you build more complex workflows on top:

- Automate branch setup and merge checks with [Configuration](/configuration/) and [Worktrees](/worktrees/).
- Run recurring jobs or watch issues and CI with [Automations](/automations/) and [Background watches](/watches/).
- Put [browser previews](/browser-preview/), [simulators and emulators](/devices/), or your own [status bar widgets](/status-bar/) beside your chats.
- Keep agents running on a Linux machine while your laptop sleeps with [Servers](/servers/).
