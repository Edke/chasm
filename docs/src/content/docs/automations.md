---
title: Automations
description: Have an agent do a job on a schedule, such as a nightly fix or a daily check, and hear about it only when there is something to know.
---

An automation is a saved prompt with a schedule. Each time it's due, Chasm starts a new agent with that prompt in its own chat. You're notified when the agent finds something, makes changes, needs input, or hits an error; otherwise it stays quiet.

Use one for recurring tasks you want running over weeks or months:

- "Every night at 2, find a flaky test and fix it."
- "Check the error log every morning at 9 and tell me about errors that are new."
- "Every weekday at 8, label the new issues and tell me about crashes."
- "Check `build-box` once a day for signs of a failing disk."

Not sure whether you need an automation, a [background watch](/watches/), or a [wake-up](/agents/#wake-ups)? See [Scheduling agents](/agents/#scheduling-agents).

## Creating an automation

Describe what you want in any chat. Say what the agent should do, when it should run, and what's worth reporting. If the task changes code, mention that too so each run gets [its own worktree](#jobs-that-change-code).

The agent writes the prompt and activates the automation immediately. A card in the chat shows when and where it runs, with which agent, and the prompt.

![Card of the automation New errors: every day at 9:00 on This Mac, in the main checkout of yard-portal, with its prompt and the buttons Edit, Run now and Pause](../../assets/screenshots/automation-card.png)
![Card of the automation New errors: every day at 9:00 on This Mac, in the main checkout of yard-portal, with its prompt and the buttons Edit, Run now and Pause](../../assets/screenshots/automation-card-light.png)

<p class="media-caption">Review the prompt before the first run: it's everything the agent receives.</p>

A prompt can start with one of the agent's slash commands (such as `/triage new issues`), which sends it as that command.

Click **Run now** to test it immediately, then click the card's title to inspect the run. If you don't like the result, [change the prompt](#changing-an-automation) and run it again.

Each automation belongs to one project (or to Home if it isn't project-specific), defaulting to the project of the chat where you created it.

## Following the runs

Once you have an automation, an **Automations** section appears above your projects in the sidebar with one row per automation, showing the latest run's status (or when the first run is scheduled).

![Automations in the sidebar, beside the page of New errors with a run that found an error, its result and its chat](../../assets/screenshots/automation-run.png)
![Automations in the sidebar, beside the page of New errors with a run that found an error, its result and its chat](../../assets/screenshots/automation-run-light.png)

<p class="media-caption">A blue dot marks something new. "To merge" means that a run left changes for you.</p>

| Row | Meaning |
| --- | --- |
| Clock | It hasn't run yet |
| Spinner | A run is in progress, or the agent is working on your reply |
| Green check mark | The agent answered your reply, and you haven't looked yet |
| Grey check mark | The latest run had nothing to report |
| Blue dot and a line of text | A run found something or left changes you haven't viewed yet (turns grey once opened) |
| Shield or question mark | A run [needs you](#when-a-run-needs-you) |
| Red cross | The latest run failed or couldn't complete (turns grey once opened) |
| **to merge** | A run has [changes waiting to merge](#jobs-that-change-code) |
| **Paused** | It won't run until you resume it |
| Pencil | Unsaved edits in the automation editor, or an unsent reply draft in the run |

A finding stays marked until you open it, even if later runs find nothing. Click a row to open the run that needs you or has something new, or else the latest one. Runs with unmerged changes take priority over older findings.

The automation page shows the run's summary above its chat. Click **3 runs** at the top to list all runs, click a history bar beside it to open that run, or use the arrows to step between runs. The header also shows when the next run is scheduled or what it's waiting on.

To find an automation from the keyboard, open the command palette and choose **Automations…**. `Enter` opens the highlighted one, and `⌘Enter` (`Ctrl+Enter` on Linux and Windows) runs it now.

### Replying to a run

Reply in a run's chat as in any other, for example to ask for a fix or more detail. The agent works in the same directory as the run, so replying to a main-checkout run edits your main checkout files. Replying doesn't block the next scheduled run.

Each run receives summaries of recent runs (including which ones you replied to) and can read those chats, so it avoids reporting the same findings again.

A reply lasts only as long as its chat, which is [deleted after 30 days](#what-is-kept). If you give an ongoing instruction (such as "ignore that from now on"), the agent updates the automation's prompt and confirms the change.

## Results and notifications

Each run ends with a one-line summary and decides whether to notify you, based on what your prompt says is worth reporting.

| How a run ends | What happens |
| --- | --- |
| Nothing to report | No notification. The result is on the run's page |
| Something to report | You're notified, and the row is marked |
| Left changes in its worktree | You're notified, whatever the agent says about the run |
| Failed, couldn't complete (for example, an unreachable server), or exited without reporting a status | You're notified, and the row turns red |

Repeated failures of the same kind notify you only once (all runs where the agent reports it couldn't complete count as one kind, even if the underlying causes differ). Once you've opened the failed run, the row turns grey and no longer counts as needing you, though it keeps counting failures until a run succeeds. A different kind of failure, or one after a successful run, marks it again.

If a run is still in progress when the next one is due, Chasm notifies you once. Chasm never stops a run on its own. Click **Stop** on its row to end it, or stop the agent in the run's chat at any time.

For notifications outside the window, turn on [banners](/configuration/#notification-banners). Automations show banners even if you've limited them to agents that need you; [muting the project](/worktrees/#mute-a-project) silences them. Anything that happened while Chasm was closed is reported when you reopen it.

## When a run needs you

A run can ask for an approval or an answer, like any agent. You're notified, and its row shows what it's asking. Click the row to [answer it](/agents/#approvals-and-questions) and let the run continue.

No new runs start while it's waiting; afterward, the run's page shows how many scheduled runs were skipped.

A run can also wait on CI, a background command, or a worker agent it started, and stays active until that finishes.

### Permissions

Each automation has its own permission mode, initialized from your new-chat default (or whatever you request). Changing your global default later doesn't change existing automations.

An approval, or **Allow for session**, applies only to that run. If runs stop every night to ask for the same thing, choose a mode with more autonomy under **Edit**. In a mode that never asks, an agent runs commands while you aren't there to see them.

## Jobs that change code

An automation works in one of two places:

- **Main checkout:** each run works in the main repository directory. Best for read-only checks.
- **New worktree each run:** each run gets a fresh [worktree](/worktrees/) on a branch like `auto/flaky-tests/dec-30`, branched from the latest main branch (including newer remote commits if local main is behind). Best for tasks that modify files.

If you asked for a job that changes code and its card says **in the main checkout**, click **Edit** and change **Working copy**.

A run that changes nothing has its worktree removed. If it leaves commits, edited files, or untracked files that Git doesn't ignore, the worktree stays and the row says **to merge**.

### Merging or removing the changes

Open the run. Under its result is a line with the branch and how many lines changed:

1. Click the line counts to read the diff.
2. Reply to the run to ask for adjustments; the agent continues in the same worktree.
3. If the line says files aren't committed, reply "commit this". Merging takes only commits, and uncommitted files keep blocking the next run.
4. Click **Merge into main** to merge on this machine without pushing. The worktree is cleaned up within a minute (unless an agent or terminal is active in it; merging outside Chasm can take up to ten minutes to detect). Or click **Remove…** to discard the changes. A removed worktree can be [restored for 30 days](/worktrees/#30-day-snapshots).

You can also ask the agent to open a pull request, or have the automation's prompt say so, and merge that on GitHub.

**No new run starts while changes are waiting**, preventing duplicate work. The page shows **Waiting for you**, and due runs are skipped. The next run starts on schedule once the changes are merged or the worktree is removed. If you merged on GitHub, Chasm detects it by the next due time. Restoring a removed worktree puts its changes back in the waiting state.

Removing the worktree of an active run stops that run.

You can still reply to a run after its worktree has been removed (even a run that changed nothing): sending a reply recreates the worktree, or explains why it couldn't while keeping your draft. Changes made in a restored worktree don't block the next run or badge the sidebar row, so merge or remove them from the run's page.

## Changing an automation

Ask any agent, including the one in a run's chat: "Run the error check at 8 instead", or "Leave out timeouts from now on".

To edit it yourself, click **Edit** on the automation's page or card, or right-click its row. You can change its name, schedule, project, working copy, agent, model, effort, permission mode, and prompt. Then click **Save**, or press `⌘Enter` (`Ctrl+Enter` on Linux and Windows).

- **Schedule:** every day, weekdays, chosen days of the week, an interval of a minute or more, or a cron expression. On this machine, the line below previews the next two runs. Times use the time zone of the machine running the automation; if a server's differs from yours, the row's tooltip, page, and card note it.
- A new time counts from now. If you change 9:00 to 8:00 at half past eight, the next run is tomorrow.
- An active run keeps the settings it started with.
- You can't change the project while a run is active or has changes waiting.
- You can navigate away before saving and return to your unsaved edits by clicking the automation row, even after restarting Chasm. **Cancel** and `Esc` confirm before discarding edits.

### Running, pausing and deleting

These are on the automation's page and in the menu when you right-click its row:

- **Run now** starts a run immediately, even while paused (disabled while a run is active or changes are waiting).
- **Pause** stops future runs while letting an active run finish. **Resume** picks up at the next scheduled time without catching up on missed runs.
- **Delete automation and results** (under **⋯** on the page) deletes the automation, its results, and its run chats. There's no confirmation, but **Undo** appears at the bottom right for 8 seconds (including when deleted by an agent or CLI command) to restore everything. An active run stops a few seconds afterward. A worktree with changes stays along with its branch; click **quiet worktrees** at the end of its project in the sidebar to find it.

## When your computer sleeps or Chasm is closed

An automation runs on the machine it belongs to, with that machine's files, tools and sign-ins. Runs don't need the Chasm window: they start even if you've closed it.

| Meanwhile | What happens |
| --- | --- |
| The computer sleeps | It runs once, about two minutes after waking, however many runs it missed |
| A run hit its agent's usage limit | It continues once the limit resets, or when the computer wakes after that |
| The computer was restarted | Nothing runs until you open Chasm. Then a missed run starts |
| The project was closed in Chasm | It keeps running |
| The project's folder is gone | It pauses and tells you. Bring the folder back and click **Resume**, or choose another project under **Edit** |

For a job that must run at night, keep the computer awake or use a server.

### On a server

To run an automation on a connected [server](/servers/), name the server when you ask: "Every night at 2 on `build-box`, …". The project must be open there. No card appears in your chat, so look for the new row under **Automations**. The server runs the schedule even while your computer sleeps, and reports any findings when you reconnect.

The **Automations** section lists automations across all machines, tagging remote rows with the server's name. While a server is disconnected, its rows show **Not connected** and their last known status until you quit Chasm.

To move an automation to another machine, click **Edit** on its page and choose the **Machine** and project there, or ask an agent to move it. Disconnected machines can't be selected, and you can't move an automation while a run is active or has unmerged changes.

Previous runs and their chats are deleted, and the automation starts fresh on the new machine. If the connection drops during a move, the automation stays here paused, and Chasm warns that it may exist on the other machine too.

## What is kept

- **Results** are kept for as long as the automation exists.
- **A run's chat** is deleted 30 days after its last message. Replying resets the 30-day timer.
- **A worktree with changes** and its chat are kept until you merge or remove it. Deleting the automation deletes the chat and keeps the worktree.

Automation run chats appear only on the automation's page and are excluded from [History](/profiles-and-history/#history-browser) and search.

## From the terminal

`chasm automation` does the same from a shell. Agents use it too.

```sh
chasm automation list
chasm automation show "New errors"              # settings, prompt and latest runs
chasm automation add "New errors" --cron "0 9 * * *" --file prompt.md
chasm automation add "Flaky tests" --cron "0 2 * * *" --new-worktree "Find a flaky test and fix it."
chasm automation change "New errors" --cron "0 8 * * *"
chasm automation run "New errors"               # also pause, resume and delete
```

`add` uses the project of the folder you're in, or the one you name with `--project`. If the project already has an automation with that name or prompt, `add` says so and still makes another. `--on` names another machine. `delete` can't be undone from the terminal, only with **Undo** in the app. Add `--help` to a command for its other options.
