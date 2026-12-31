---
title: Worktrees
description: Run parallel tasks in isolated git worktrees, check out pull requests, rebase and merge cleanly, and restore removed worktrees from 30-day snapshots.
---

Git worktrees let you work on several branches of the same repository at once without stashing or switching branches. Chasm is built around this workflow: every worktree gets its own card in the sidebar, its own [agent sessions](/agents/), and its own [terminal tabs](/terminals/). On macOS, each local worktree can also have its own iOS Simulator (see [Devices](/devices/)).

## Projects and worktrees in the sidebar

Chasm organizes your workspace as a two-level hierarchy:

- **Projects** sit at the top level. A project is usually a git repository (or a plain folder if you are working outside git).
- **Worktrees** sit inside each git project: the main checkout plus any linked worktrees you create.

Each worktree holds its own tabs, agents, and terminals, and displays its branch name, live agent status, and pull request status when a GitHub PR is open for that branch. You can drag projects and worktrees into any order you prefer, or switch the sidebar to sort worktrees by recent activity so branches that need your attention float to the top. Hover over the pull request badge to see its card: when review comments are open, it shows how many, and clicking that line [opens them](/changes/#review-comments-from-github). Opening a new session leaves its worktree where it is; sending the first prompt moves it up.

Linked worktrees with no open agent, terminal, or tab fold into a collapsible row like **4 quiet worktrees** at the bottom of the project, along with worktrees whose agents are all archived or snoozed. The row also shows how many have uncommitted changes. A quiet worktree stays visible while selected and moves back out once you start an agent or terminal in it. The main checkout always stays visible.

Once you create an [automation](/automations/), an **Automations** section appears above your projects for its run chats. Any worktree created by a run still lives under its project among the quiet worktrees.

Selecting a worktree with no open tabs shows its branch status, recent sessions, and commits. Click a session to resume it, or **Show all** to browse the rest in [History](/profiles-and-history/#history-browser). Sessions from other worktrees that mention this worktree's path appear last, labeled with the worktree they ran in. Click a commit to view its changes in the Changes panel.

![Focused project in the sidebar showing worktrees, branches, PR status, and active sessions](../../assets/screenshots/sidebar-worktrees-narrow.png)

<p class="media-caption">Focused project sidebar with worktrees, PR badges, diff stats, and live sessions.</p>

### Keeping the main checkout up to date

When the main checkout's branch is behind the remote branch it tracks, its line in the sidebar says by how much, such as **3 behind**. Click the count to update, or use **Update from origin/main** in the main checkout's menu or **Update main checkout** in the command palette.

Updating fetches the remote branch and fast-forwards yours to match. If you have local commits the remote doesn't, Chasm rebases them on top like `git pull --rebase`. The tooltip, menu, and command palette preview this beforehand (for example, **2 behind, 4 of your own: puts yours on top**). Merge commits stay merges, your Git hooks and commit signing work as in any rebase, and nothing is pushed.

Uncommitted changes in files untouched by the new commits are preserved (stashed and restored during a rebase).

Updating changes nothing when:

- **Your commits conflict with the remote's.** Chasm names the files and offers to ask an agent to do the rebase, or to open a terminal for you to do it.
- **The new commits touch files with uncommitted changes.** Commit or discard those changes first.
- **A merge into the branch is under way.** Try again after it.
- **The remote can't be reached or needs a sign-in.** Chasm never asks for a password or a key.

Worktrees you started from a commit that was rebased this way still rebase and merge with only their own commits.

If an agent in the main checkout is running or waiting for input, Chasm warns you first because updating would modify files beneath it. Choose **Update anyway** to proceed.

Chasm checks each project's remote in the sidebar every five minutes, one project at a time. When a check fails, the count hides until the next check succeeds; hover over the row to see the failure and when the last check succeeded. For projects on a server, checks and updates run on the server using its credentials.

### Project icons

Each project has an icon beside its name. Chasm looks for a favicon, app icon, or logo in the repository; otherwise, it generates a coloured badge with the project's first letter.

To generate one with an agent, ask in any chat for that project, or right-click the project and choose **Change icon…** → **Ask an agent to make one…** to open a pre-filled prompt. The agent creates the icon and applies it in the sidebar:

![Claude replying with a new buoy icon for the buoy-fw project, which shows beside the project's name in the sidebar](../../assets/screenshots/project-icon.png)
![Claude replying with a new buoy icon for the buoy-fw project, which shows beside the project's name in the sidebar](../../assets/screenshots/project-icon-light.png)

<p class="media-caption">Ask for an icon in your own words, then ask for changes until you like it.</p>

To choose one yourself, right-click the project (or Home) and choose **Change icon…**. You can choose an image from the repository, a local file, an emoji, or the first letter. **Automatic** reverts to the detected icon (or the house icon for Home).

From a terminal in the project, run one of these:

```sh
chasm ctl project icon logo.svg     # an image
chasm ctl project icon --emoji 🚀   # an emoji
chasm ctl project icon --letter     # the first letter of its name
chasm ctl project icon --reset      # back to automatic
```

Add `--project <path>` to change another project's icon.

Images can be SVG, PNG, JPEG, WebP or ICO files up to 4 MB, and square ones look best. Chasm keeps its own copy, so you can move or delete the file. A favicon or logo it found in the repository is used in place instead, and the icon follows changes to that file.

If a repository icon has separate light and dark variants (such as `icon.svg` and `icon-dark.svg`), Chasm picks the one matching your theme. SVGs using `prefers-color-scheme` adapt automatically as well.

To hide all project icons, turn off **Project icons** under **Settings → Sidebar**. Any custom icons return if you turn it back on.

### Mute a project

Right-click a project and choose **Mute notifications**, or run it from the command palette for the active project. Muted projects suppress notification banners and sounds, including when an agent needs input or an [automation](/automations/) reports a result. A crossed-out bell appears beside the project name in the sidebar.

Unread indicators and waiting counts stay visible inside Chasm, while any active banners for the project are dismissed.

Muting persists across restarts and closing/reopening the project. **Unmute notifications** re-enables alerts for future events. Bind `mute-project` to toggle it with a shortcut.

## Creating a worktree

Open a new worktree from a project's menu or the command palette. You can:

- **Start a new branch** from your repository's default base branch (or another branch you pick).
- **Check out an existing branch or pull request** with [**Open branch or PR…**](#opening-a-branch-or-pull-request).
- **Skip naming the branch:** if you create a worktree along with an initial agent prompt and leave the branch name blank, Chasm generates a short branch name from your prompt automatically.

#### Where a new branch starts

If the base branch tracks a remote branch, such as `main` tracking `origin/main`, Chasm fetches it first, so that new work starts from the latest commits:

- **Your local base is only behind:** the new branch starts from the remote's latest commit. Your local base branch doesn't move.
- **Your local base has commits you haven't pushed:** the new branch starts from the local base. If the remote has new commits too, Chasm says how many are missing.
- **The fetch fails or takes longer than 15 seconds:** the new branch starts from the newest copy you have, and Chasm warns that it may be out of date. After a remote didn't answer in time, Chasm doesn't ask it again for a minute.

The fetch never asks for a password or a key. A base branch that tracks no remote branch is used as it is. For a project on a server, the fetch runs on the server with the credentials there.

Remote commits pulled in this way aren't counted as your branch's own commits in **Changes**, ahead counts, rebases, or merges.

### Opening a branch or pull request

Press `⇧⌘N` on macOS or `<prefix> g` on any platform to list your project's branches and open pull requests, newest first. **Open branch or PR…** is also available from the command palette, the project menu, and the **+** button when you hover over a project in the sidebar.

![Open branch or PR picker showing local branches, remote branches, and pull requests with check status and review badges](../../assets/screenshots/open-branch.png)

<p class="media-caption">Filter local branches, remote branches, and open pull requests in one list.</p>

Type part of a branch name, an author or a pull request's title. You can also type `#123` or paste a pull request link.

| Highlighted row | `Enter` | `⌘Enter` (`Ctrl+Enter` on Linux and Windows) |
| --- | --- | --- |
| A branch or PR without a worktree | Opens it in a new worktree with an agent waiting for a prompt, plus any panes you've configured | Opens it in a new worktree with just a shell |
| One tagged **open** | Goes to its worktree | Opens a new shell there |
| **Create new branch** | Creates the branch from the one named on the right, then opens it with an agent | The same, with just a shell |

If nothing matches, `Enter` does nothing. To create a branch with the name you typed, press `↓` to reach **Create new branch**, then `Enter`. `Tab` switches to your next project.

The list starts with the branches you've already fetched, then adds new ones from your remotes. If a remote doesn't respond, the list notes the failure and still lets you open local branches. Pull requests need a GitHub remote and the `gh` CLI. Branches work with any git host.

The new tab opens immediately while Chasm fetches the branch. You can type the agent's first prompt and press `Enter`; it queues and sends once the branch is ready. The tab header shows [setup progress](#worktree-setup).

With just a shell, setup hooks still run, but your configured panes don't open. The shell starts as soon as the branch is checked out while the hooks run, and anything you type beforehand is passed to the shell once it starts.

To write a first prompt before creating the worktree, press `⌘N` on macOS or `Ctrl+Alt+N` on Linux, click the project name in the composer (or press `⌥⌘L` / `Alt+L`), and choose **From branch or PR…**. Pick from the same list, then type your prompt and press `Enter`, or leave it empty to open an idle agent.

#### Remote branches

Opening `origin/search` creates a worktree on a local `search` branch that tracks it. The default merge target is the project's main branch. If you already have a local `search` branch, the list shows that one instead.

Chasm fetches the branch first so you get its latest commits. If the fetch fails (for example, while offline), Chasm uses your last fetched copy and warns that it may be out of date.

Opening a local branch leaves it as it is. If it's behind the remote branch it tracks, Chasm tells you by how many commits.

You can replace `origin` with any remote. If `origin` has no such branch, Chasm stops. With other remotes, it creates a local branch with the full name, such as `team/search`.

### From the terminal

Run `chasm add <branch>` (short for `chasm worktree add <branch>`) in your repository. It opens a worktree with your default agent waiting for a prompt. Pass `-p` to start work right away.

```sh
chasm add fix-login
chasm add update-docs -p "Document the login flow"
```

Choose a preset with `-a <preset>` or a harness with `--harness codex`. To check out a remote branch and open a shell without an agent, run `chasm add origin/search --no-agent`.

The app switches to the worktree unless you pass `--background` or an agent runs the command. Only the worktree path goes to stdout.

With a plain name like `fix-login`, Chasm checks out the local branch if it exists. Otherwise it [creates a branch from the latest base](#where-a-new-branch-starts) and prints a note if you've already fetched a remote branch with the same name.

For a remote branch, run `chasm add origin/search` without `--base`. The same syntax works with `chasm agent new --branch`.

Your shell can complete branch and worktree names with `Tab`. See [Shell completion](/shell-completion/).

### Moving a session to a worktree

If a conversation in the main checkout grows into a larger task, move it to a worktree instead of starting over. Ask the agent (for example, "continue this in a worktree") and it picks a branch name, moves when its turn ends, and resumes automatically.

To move it yourself, choose **Move to worktree…** from the session menu or the command palette. The dialog suggests a branch name made from the session's title. Press `Enter` to create a worktree on it, type another name, or pick one of the project's other worktrees. From a worktree, the main checkout comes first in the list.

You can also move any agent from a shell:

```sh
chasm agent move main --branch mobile-access           # to a new worktree
chasm agent move mobile-access --worktree my-project   # to one you already have
```

The first argument is the agent's address, as `chasm agent list` prints it. `--worktree` takes the name of a worktree's directory, including the main checkout's.

- The conversation, your draft, and any queued prompts move along, and the session opens in its own tab in the new worktree. The chat notes where it moved from and to.
- If the agent is working, the session moves when its turn ends. Until then, **Cancel** in the header or **Don't move to worktree** in the session menu cancels the move and returns any prompts sent since back to the composer.
- A new worktree is created first, so if creation fails, the session stays put: choose **Try again** or **Stay**. Its [setup hooks](#worktree-setup) run after the move, and prompts you send in the meantime wait for them.
- Background tasks the agent started (such as a dev server) stop when it moves. The dialog lists them.
- [Rewinding](/agents/#rewind-including-files) to a prompt before the move rewinds only the conversation, not files.

The new branch [starts from the latest base](#where-a-new-branch-starts), or from your local base if you bring uncommitted changes.

Uncommitted changes stay in the old worktree. To take them to a new worktree, press `Tab` in the dialog or click **Bring uncommitted changes**, ask the agent to bring them, or add `--with-changes`. All staged, unstaged and untracked files move, whoever changed them, and the old worktree is left clean. Ignored files stay. If the changes can't be moved, for example because they conflict with the new branch, everything stays as it was.

### Worktree setup

By default, new worktrees are created in a sibling directory named `<project>__worktrees/<branch-slug>` next to your main checkout (customizable in [Configuration](/configuration/#worktree-defaults)).

As Chasm creates the worktree, it runs through your repository's setup steps in order:

1. Fetches the branch, or the base of a new one, if it's on a remote.
2. Creates the git worktree and checks out the branch.
3. Copies or symlinks any files listed in `.chasm.yaml` (such as `.env` files or shared notes).
4. Runs your `post_create` hooks (such as installing dependencies).
5. Starts the commands of the project's configured panes, if you opened the worktree with an agent.

The tab header and sidebar row show the active setup step along with fetch and checkout progress; click the step to inspect its output.

- **Cancel** (available until checkout completes) removes the worktree and returns you to your previous tab. Any prompt you wrote stays in the archived session.
- **Skip** (while copying files or running a hook) aborts that step and moves to the next. Partially copied directories are cleaned up.

If the branch can't be fetched or checked out, choose **Try again** or **Remove**. If a later step fails, Chasm keeps what succeeded. You can review the output and retry the failed step. The **Continue anyway** button lets you skip a failed file copy or symlink step, a hook, or automatic branch naming.

Your configured panes are laid out from the start. Plain shells start once the files are checked out, and panes with a command wait for the hooks, so a dev server doesn't start before its dependencies are installed. If a hook fails, **Start anyway** in such a pane runs its command without waiting.

### Reusing installed dependencies and build output

A new worktree starts without the files git ignores, so dependencies are installed and code is built again in each one. To bring them along from the main checkout instead, list their directories under `files.copy`:

```yaml
worktree:
  files:
    copy:
      - node_modules
      - target
  hooks:
    post_create:
      - npm install
```

On macOS (APFS) and on Linux with btrfs or XFS, the copies share their disk space with the originals until either side changes. A large `node_modules` takes a few seconds and almost no space. On other file systems, or if your worktrees are on another disk, the files are copied in full, which can be slow and takes as much space again.

- **JavaScript:** keep the install hook, so a branch with other dependencies gets the right ones. Use `npm install`, not `npm ci`, which deletes `node_modules` and starts over.
- **Rust:** Cargo reuses the compiled dependencies and rebuilds your own crates.
- **Python virtual environments and CMake build directories:** don't copy them. They contain the path of the checkout they were made in, so `pip` or `cmake --build` in the new worktree would change the main checkout instead.

If a build or an install is writing to a directory while it's copied, Chasm warns you that the copy may be incomplete.

The sizes that Chasm shows for worktrees count shared space in full, so removing a worktree can free less than its size.

## Checking out pull requests

When a project has a GitHub remote, you can [open any open pull request](#opening-a-branch-or-pull-request) directly in its own worktree:

- If a worktree already has that PR's branch checked out, Chasm switches straight to it instead of creating a duplicate.
- For PRs from a fork, Chasm automatically adds a `fork-<owner>` remote, fetches the branch, and sets up upstream tracking.
- The local branch and worktree for a fork's PR are named `pr-<number>-<branch>`: PR #302 from a branch called `patch-2` opens as `pr-302-patch-2`. If a local branch already tracks the PR's branch, Chasm uses it under its existing name.
- Plain `git push` and `git pull` in that worktree use the fork's own branch, `patch-2` in this example. When you name a remote yourself, name the destination too (`git push <remote> HEAD:patch-2`), because `git push <remote> HEAD` creates a branch with the local name.
- PRs from the same repository keep their branch name. If a local branch with that name tracks something else, Chasm uses `<owner>-<branch>`.

## Serialized rebase and merge

When a worktree's branch is ready to update or land, you can **Rebase** or **Merge** it directly from the worktree's menu or [keyboard shortcuts](/keyboard-shortcuts/).

- **Rebase** replays your branch onto its base branch. If a conflict occurs, the rebase pauses in that worktree, names the conflicted files, and offers to open a terminal right there so you can resolve them. Then run `chasm worktree rebase --continue`.
- **Merge** rebases the branch onto its target branch (when needed), runs your repository's `pre_merge` hooks (such as tests or a merge gate), and fast-forwards the target branch. If a conflict would happen or a hook fails, nothing on the target branch changes.
- **A worktree started from a commit** tracks changes from that commit. If the commit isn't on your main branch, rebase and merge have no target branch yet; pick one with **Change base…** in the worktree menu, or pass `chasm worktree merge --into <branch>` / `chasm worktree rebase --onto <branch>`.
- **Merge and remove** (`<prefix> ⌃M`) runs the merge and immediately removes the worktree and its branch once the merge succeeds.

If the branch [started from newer remote commits](#where-a-new-branch-starts) than your local target has, merging moves the target forward to them too. If the target has since gained commits of its own, only the branch's own commits are rebased onto it.

Because multiple agents often finish work around the same time, Chasm **serializes merges targeting the same branch**. If two worktrees merge into `main` at once, they take turns cleanly: the second waits for the first to finish, rebases onto the updated `main`, runs its `pre_merge` checks, and then fast-forwards, preventing race conditions and broken merges.

If your repository's `pre_merge` hooks are slow tree checks (such as compiling and running tests), you can opt in to **batched merges** by setting `worktree.batch_merge: true` in `.chasm.yaml` (or in your `config.yaml` defaults). When several eligible branches (`rebase: true`, verification enabled, and the same `pre_merge` hooks, scope directory, and hook shell) wait in the queue for the same target, Chasm stacks them in a scratch worktree without modifying any member branch, runs `pre_merge` once on the combined tip (passing `CHASM_MERGE_BRANCHES` with all member names), and fast-forwards them together if checks pass. If checks fail, Chasm splits the stack to find and report only the failing branch (or the later branch of an incompatible pair) and lands the rest. A single waiting branch behaves identically to serial merges.

Do **not** enable `worktree.batch_merge` if your `pre_merge` hooks rely on running once per branch, inspect `$CHASM_BRANCH`, `$CHASM_WORKTREE`, or `$CHASM_HANDLE` for branch-specific logic or side effects, depend on `post_create` state not listed under `worktree.files`, or commit to the branch (a hook that moves `HEAD` falls back to serial execution).

Stopping the `chasm worktree merge` command, or interrupting the agent that runs it, cancels the merge. The running hook stops, the target branch stays where it was, and the next merge in the queue starts. The worktree keeps its branch and commits, though the branch may already be rebased onto the target. A merge that is already updating the target branch completes. If the agent didn't see it land, Chasm tells it with your next message, and that its worktree wasn't removed. Merges you start in the app continue if you quit it.

While a worktree is merging, its sidebar row shows its queue position, elapsed check time, or why an agent's last attempt failed. Hover over it to see the running hook, latest output, and queued branches ahead. The target branch row shows a count of landed merges for 30 seconds after the last one.

You can merge while an agent in the worktree is running a turn or waiting for your answer:

- If the branch already has every commit of its target, the merge goes ahead. It only moves the target branch forward and leaves the agent's branch and files alone.
- If the branch needs a rebase first, Chasm asks before it rebases under the agent. The target can also move while the `pre_merge` hooks run, so the question may come later, as a banner.
- Uncommitted changes to tracked files stop the merge. Chasm never stashes or commits an agent's work.
- If the agent commits while the hooks run, they run again on the new commits before anything lands.

Prompts you send to the agent during the merge wait until it ends. **Rebase** and **Merge and remove** stay blocked until the agent is done.

From a shell, use `chasm worktree merge --keep`, and add `-f` to agree to a rebase under a working agent. An agent that runs `chasm worktree merge` is refused while another agent works in that worktree.

## Cleaning up worktrees

### Removing a single worktree

Before removing a worktree, Chasm inspects it for uncommitted changes, unpushed commits, and running processes:

- **Clean worktrees** with nothing running are removed immediately.
- **Worktrees with changes, active Chasm agents or terminal commands, or unrecognized ignored files** open a confirmation sheet showing exactly what exists only in that worktree and what is still running there, letting you keep or delete the local branch, or cancel.

Snapshots exclude git-ignored files, so Chasm asks before deleting ones it can't tell are replaceable, such as `.env` or a data folder. It doesn't ask about:

- common build output, dependencies and caches, such as `target`, `node_modules` and `.venv`
- folders their tool marks as a cache, with a `CACHEDIR.TAG` file or a `.gitignore` containing only `*`
- ignored folders with no files in them
- names you list under `worktree.cleanup.disposable` in your [user configuration](/configuration/#worktree-defaults)

A terminal waiting at its prompt doesn't count as running anything, nor does the `gitstatusd` helper that Powerlevel10k keeps in the background. Commands you put in the background in a Chasm terminal do. Background leftover processes that Chasm didn't start (with no controlling terminal, and not an open desktop app or tmux) are stopped automatically when a removal goes ahead; processes in other terminals or open apps are left alone.

From a shell, `chasm worktree remove [<worktree>]` runs the same checks. If unique work, unrecognized ignored files, or a running Chasm agent or terminal command are found, it lists them and stops. Pass `-f` (`--force`) to remove the worktree anyway. Removing the worktree your shell is in closes that shell; `chasm worktree removed`, run from the project, lists the snapshot to restore.

If a worktree contains large ignored directories like `target` or `node_modules`, Chasm moves the directory into an internal trash folder so the removal feels instant, then deletes the files in the background at low disk priority.

### Bulk cleanup

Open **Cleanup** from a project's menu (or across all projects) to review worktrees that are ready to retire. Chasm groups candidates by why they can be removed:

- **PR merged** (preselected for removal along with their local branches)
- **Nothing beyond base** (no commits ahead of the base branch)
- **PR closed**
- **Remote branch gone**
- **Idle** (no activity for 14 days by default; adjustable via `worktree.cleanup.idle_after`)

Check **Delete branch** on a row to delete that worktree's local branch too. The header checkbox toggles it for all selected worktrees (merged or not), skipping any still being checked until their check finishes. The summary line above the list shows how many branches will be deleted and how many aren't merged. Deleted branch commits are still kept in the worktree's [snapshot](#30-day-snapshots).

A worktree with uncommitted changes, unpushed commits, or running processes is **held**: Chasm never preselects it, and its row explains why. To remove it anyway, check its box. It is then removed with the rest without a second confirmation:

- Uncommitted and untracked files are kept in its [snapshot](#30-day-snapshots); ignored files aren't.
- Running agents and commands in Chasm terminals are stopped, and queued prompts are dropped.
- Its branch stays unless you check **Delete branch** too.

If a worktree changes after you open the list, Chasm skips removing it and reports what changed (though a running agent there may already have been stopped). Group checkboxes skip held worktrees so you confirm each one individually. Click **Review…** to inspect a held worktree's files.

Some worktrees can't be selected until you resolve what their row reports: a lock, a merge conflict, changes inside a submodule, an untracked repository inside the worktree, a branch without commits, or another operation still in progress.

Worktrees left behind by [automation runs](/automations/#jobs-that-change-code) appear here too. Removing one keeps the run's chat, and future runs continue on schedule.

To remove specific worktrees, select them in the sidebar and choose to remove them. The same dialog opens with only those entries, and the header checkbox includes held worktrees.

Chasm removes up to four worktrees concurrently (even within the same project), so `pre_remove` hooks can overlap. If your hook modifies shared state, use a lock.

From a shell, `chasm worktree clean` lists merged worktrees, their size and what holds them (`--include` adds the other reasons). `chasm worktree clean -f` removes the ones nothing holds.

If you want merged worktrees removed automatically without opening Cleanup, list the project name under `worktree.remove_on_merge` in your [user configuration](/configuration/#worktree-defaults). Chasm will only auto-remove a merged worktree when nothing is holding it (no unmerged changes or running processes).

## 30-day snapshots

Every time Chasm removes a worktree (whether manually, through bulk Cleanup, or automatically after a merge), it first saves a **snapshot** inside your git repository (stored as a git ref for **30 days**).

A snapshot preserves:

- The worktree's `HEAD` commit (keeping its commits reachable even if the branch was deleted)
- Staged changes in the git index
- Unstaged modifications and untracked files

Ignored files (such as build artifacts and `node_modules`) are not stored in snapshots.

To bring a removed worktree back, open **Recently removed** from the project's menu and choose the snapshot to restore. Worktrees whose work is already on the base branch are folded into one line at the end of the list; click it to see them. Chasm recreates the worktree with its commits, staged changes, and working files intact, putting it back on its original branch and path if free, or creating `<branch>-restored` otherwise. Restore skips `post_create` hooks so nothing alters your recovered files.

## Per-repo workflows with `.chasm.yaml`

Commit a `.chasm.yaml` file in your repository root (or inside a monorepo package directory) to share worktree setup across everyone working in the repo. When you create a worktree from a subdirectory in a monorepo, Chasm looks upward for the nearest `.chasm.yaml` and scopes file copying, hooks, and working directories to that package.

```yaml
worktree:
  main_branch: main
  base_branch: main
  rebase: true

  files:
    copy:
      - .env.local
    symlink:
      - history
      - AGENTS.md

  hooks:
    post_create:
      - npm install
    pre_merge:
      - npm test
    pre_remove:
      - scripts/stop-dev-server || true

  panes:
    - kind: agent
      focus: true
    - kind: terminal
      split: right
      percent: 40
      command: npm run dev

ci:
  notify_success: true
```

Hooks run in `bash -c` by default (customizable via `worktree.hook_shell`) with these environment variables set:

| Variable | Description |
| --- | --- |
| `CHASM_HANDLE` | Worktree directory name (slug) |
| `CHASM_WORKTREE` | Absolute path to the worktree |
| `CHASM_PROJECT_ROOT` | Absolute path to the repository's main checkout |
| `CHASM_CONFIG_DIR` | Directory containing the active `.chasm.yaml` |
| `CHASM_BRANCH` | Current branch name (in `pre_merge` hooks; tip branch when batched) |
| `CHASM_TARGET_BRANCH` | Target branch being merged into (in `pre_merge` hooks) |
| `CHASM_MERGE_BRANCHES` | Space-separated member branches in queue order (in batched `pre_merge` hooks) |

See [Configuration](/configuration/#project-configuration-chasmyaml) for the full list of `.chasm.yaml` options and how they combine with your `config.yaml` defaults.

### Let an agent write it

Choose **Set up worktrees…** from the project menu or command palette to open a new chat in the main checkout with a pre-filled prompt. Review or edit it, then send. The agent inspects the repository, creates or updates `.chasm.yaml`, verifies it in a temporary worktree, removes the test worktree, and summarizes the result. It is instructed to check `.env` filenames without reading their contents and not to commit unless asked. Bind `set-up-worktrees` to assign a shortcut.

A new chat that starts in a new worktree tells you when the project needs this:

> `.env.local` won't be copied to the new worktree. **Set up worktrees…** ✕

This banner appears when git ignores `.env` files in the main checkout and neither `.chasm.yaml` nor the `worktree:` defaults in `config.yaml` copy or symlink them (Chasm inspects filenames only). Clicking the link opens the setup chat while keeping your draft intact; **✕** dismisses the banner permanently for that project.

The line doesn't show if a `post_create` hook is configured, because the hook may bring the files itself. It also leaves out files in directories that git ignores as a whole, such as `node_modules`.

### Migrating from `.workmux.yaml`

If you use `workmux add <branch>`, the Chasm equivalent is [`chasm add <branch>`](#from-the-terminal).

Chasm does not read `.workmux.yaml` directly. Existing Workmux files stay inactive until you migrate them to `.chasm.yaml`. The structure is closely aligned:

- Wrap `main_branch`, `base_branch`, `files`, `panes`, and hooks under a top-level `worktree:` key, with `post_create`, `pre_merge`, and `pre_remove` nested under `worktree.hooks:`.
- Replace Workmux pane splits (`horizontal` / `vertical`) with `right` / `down`, `percentage` with `percent`, and agent panes with `kind: agent` (terminal panes use `kind: terminal`).
- Rename Workmux hook variables to Chasm's equivalents: `WM_HANDLE` / `WORKMUX_HANDLE` → `CHASM_HANDLE`, `WM_WORKTREE_PATH` → `CHASM_WORKTREE`, `WM_PROJECT_ROOT` → `CHASM_PROJECT_ROOT`, `WM_CONFIG_DIR` → `CHASM_CONFIG_DIR`, `WM_BRANCH` → `CHASM_BRANCH`, and `WM_TARGET_BRANCH` → `CHASM_TARGET_BRANCH`.
- Machine-local path and naming preferences (`worktree_dir`, `worktree_naming`, `worktree_prefix`, `hook_shell`) belong in `~/.config/chasm/config.yaml` rather than the repo's `.chasm.yaml`.
