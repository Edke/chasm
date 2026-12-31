---
title: Tutorial
description: Set up project roots, open and close projects in the sidebar, start agents in worktrees, coordinate workers with /coordinator, and learn the everyday shortcuts.
---

Once Chasm is installed (see [Getting started](/getting-started/)), a few habits cover most day-to-day work.

## 1. Choose project roots

Chasm assumes your repositories live under one or more parent directories, such as `~/code` or `~/work`. Adding those directories as project roots lets Chasm scan the Git repositories directly inside them, so you can find and open any project by name with `⌘O` (`Ctrl+Shift+O` on Linux/Windows).

Add your roots in **Settings → Projects and worktrees** (`⌘,` on macOS, `Ctrl+,` on Linux/Windows) with **Add project root…**, or run **Add project root…** from the command palette (`⇧⌘P` / `Ctrl+Shift+P`). You can also set them in `~/.config/chasm/config.yaml`:

```yaml
project_roots:
  - ~/code
  - ~/work
```

You can still open a repository or plain folder from outside your roots with **Open folder…**, and Chasm keeps it in the picker afterwards.

### Open and close projects in the sidebar

Not every repository in your roots stays visible in the sidebar. Open the projects you are working on now with `⌘O` (`Ctrl+Shift+O`), and close a project when you switch away from it by right-clicking it and choosing **Close project** (or running **Close project** from the command palette).

![Open project picker listing recent projects with live counts and repositories found under ~/code](../../assets/screenshots/tutorial-open-project.png)
![Open project picker listing recent projects with live counts and repositories found under ~/code](../../assets/screenshots/tutorial-open-project-light.png)

<p class="media-caption">Press <code>⌘O</code> to open any repository from your project roots into the sidebar.</p>

If you keep work and personal projects in separate folders with different accounts, see [profiles](#5-use-profiles-optional) below.

## 2. Start agents with `⌘T` and `⌘N`

Choose between working in place and isolating a task on its own branch:

- `⌘T` (`Ctrl+Shift+T` on Linux/Windows, `<prefix> a c`) opens a new agent tab in the current worktree. Use it for questions, quick work in the main checkout, or a coordinator chat.
- `⌘N` (`Ctrl+Alt+N` on Linux, `<prefix> a n` on any platform) starts an agent in a new git [worktree](/worktrees/) on its own branch, so parallel tasks don't touch each other's files. Leave the branch name blank to let Chasm generate one from your prompt, or type a branch name or pick a base branch before sending. On an empty chat in the main checkout, `⌘N` switches that chat to start in a new worktree.
- `⇧⌘N` (`<prefix> g`) checks out an existing local branch, remote branch, or GitHub pull request in its own worktree.

![New chat composer after pressing Cmd+N, set to start Claude Code in yard-portal on a new feature/extend-hire branch from main](../../assets/screenshots/tutorial-new-worktree.png)
![New chat composer after pressing Cmd+N, set to start Claude Code in yard-portal on a new feature/extend-hire branch from main](../../assets/screenshots/tutorial-new-worktree-light.png)

<p class="media-caption">Press <code>⌘N</code> to start an agent on a new branch in its own worktree.</p>

Before sending the first message in a new chat, press `⇧Tab` to switch between your installed agents (Claude Code, Codex, Antigravity, Pi, OpenCode).

If a chat in the main checkout grows into a bigger change, ask the agent to "continue this in a worktree" or run **Move to worktree…** from the command palette to move the session onto a new branch.

## 3. Delegate work with `/coordinator`

Running a standing coordinator is one of the most effective ways to work in Chasm: keep one coordinator chat open per project and let it drive the work across worktrees for you.

Open a chat in the main checkout (`⌘T`) and send `/coordinator`. You can send it on its own and give tasks afterwards, or include a first task right after it. The coordinator answers questions itself and dispatches code changes to worker agents in separate worktrees.

- **One chat for the project:** throw bugs, screenshots, ideas, and questions into a single thread. The coordinator manages worktrees for you, spinning up new ones, reusing existing workers, and cleaning up merged ones.
- **Clean context:** exploration, debugging, and test output stay inside each worker's session, so the coordinator keeps the big picture across dozens of tasks without filling up its context window.
- **Quiet notifications, approvals in one place:** workers report back silently to their lead. You are notified only when a worker needs you or fails, or when the coordinator finishes, and waiting worker requests also show above the coordinator's composer so you can allow, deny, or open them there.
- **Full visibility:** every worker is still a regular session in a real worktree with its own diffs and terminals, so you can jump straight into any task to inspect it, try changes yourself, or steer it directly.
- **Mix harnesses and stopping points:** the coordinator can pick different harnesses or models per task, stop prototypes for review before merging, or run inside a feature worktree so workers merge into that branch instead of `main`.

![Coordinator chat in yard-portal main beside three worker worktrees in the sidebar: credit-notes finished with a grey check mark, invoice-emails working, and late-fees waiting for approval, with its Allow and Deny bar above the composer](../../assets/screenshots/tutorial-coordinator.png)
![Coordinator chat in yard-portal main beside three worker worktrees in the sidebar: credit-notes finished with a grey check mark, invoice-emails working, and late-fees waiting for approval, with its Allow and Deny bar above the composer](../../assets/screenshots/tutorial-coordinator-light.png)

<p class="media-caption">A coordinator in <code>main</code> with three workers in the sidebar and a waiting approval bar above the composer.</p>

### Example: routing side issues to a coordinator

Because any agent in Chasm can message another with `chasm agent send`, a standing coordinator also works as an inbox for side issues. For example, you can add a rule to your repository's `AGENTS.md` telling workers to report flaky tests they run into to the coordinator so it can have them fixed, then continue with their own task.

See [Coordinating agents](/coordinating-agents/) for notification rules and answering workers from the lead's chat.

## 4. Most useful shortcuts

Direct shortcuts and tmux-style prefix keys (`Ctrl+F` by default) work side by side. For a prefix shortcut, press and release `Ctrl+F`, then press the next key (for example `Ctrl+F` then `d` for the Changes panel). Press `⇧⌘P` (`Ctrl+Shift+P`) to search every action in the command palette with its shortcut shown beside it, or `⌘/` (`Ctrl+Shift+I`, `<prefix> ?`) to view all active bindings.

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
- Type `/side <question>` to ask a quick tangent beside your chat without adding it to the main thread.

![Composer prompt ending in @invo with the mention menu listing matching files, worktrees, and chats](../../assets/screenshots/tutorial-at-mention.png)
![Composer prompt ending in @invo with the mention menu listing matching files, worktrees, and chats](../../assets/screenshots/tutorial-at-mention-light.png)

<p class="media-caption">Type <code>@</code> in the composer to reference files, worktrees, and other chats.</p>

See [Keyboard shortcuts](/keyboard-shortcuts/) for pane movement, approval keys, Changes panel shortcuts, and terminal scrolling, and [Configuration](/configuration/) to rebind keys or disable the prefix key.

## 5. Use profiles (optional)

If you use separate accounts for work and personal projects (or different clients), you can keep them isolated in one Chasm window with profiles. Each profile has its own project roots (`roots`), harness config directories, environment variables, and sidebar view, so projects under each root open in the right profile with the right credentials automatically.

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

Once two or more profiles are configured, a profile switcher appears at the top of the sidebar. Switch profiles from there or press `⇧⌘U` (`<prefix> ⌃P`), and press `⇧⌘J` on macOS to jump straight back to the previous one. See [Profiles & history](/profiles-and-history/#profiles) for all profile keys and credential isolation details.

## Where to go from here

You now know 90% of what it takes to be productive in Chasm.

You can get a long way with this basic setup alone, and when a project needs more, Chasm adapts to how you work. Its building blocks (the `chasm` CLI, `.chasm.yaml` hooks, custom popups, and scheduled agents) let you shape deeper workflows around your own codebase:

- Automate branch setup and merge checks in [Configuration](/configuration/) and [Worktrees](/worktrees/).
- Run recurring jobs or monitor issues and CI with [Automations](/automations/) and [Background watches](/watches/).
- Put [browser previews](/browser-preview/), [simulators and emulators](/devices/), or your own [status bar widgets](/status-bar/) beside your chats.
- Keep agents running on a Linux machine while your laptop sleeps with [Servers](/servers/).
