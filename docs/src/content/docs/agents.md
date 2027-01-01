---
title: Agents
description: Run Claude Code, Codex, Antigravity, Pi, and OpenCode in one native chat UI, with queued prompts, approvals, rewind, forks, and side chats.
---

Chasm puts Claude Code, Codex, Antigravity, Pi, and OpenCode behind a single native chat interface. Every harness shares the same composer, shortcuts, [changes panel](/changes/), and session tools, so switching between agents feels like switching models rather than switching apps.

Session transcripts are stored locally and stay visible and searchable at all times, while the underlying agent process starts only when needed, such as when you send a prompt or a [background watch](/watches/) wakes it. You can keep dozens of sessions open across [worktrees](/worktrees/) without idle agents eating memory.

On macOS, agents can also build, launch, and test iOS apps on a per-worktree [device](/devices/) shown beside the chat.

## Harness, model and permissions

Before sending your first message in a new session, pick which harness to run from the agent selector in the composer. Once a conversation is underway, you can still change settings from the composer footer or the command palette:

- **Model:** switch models mid-session without losing context.
- **Permission mode:** choose how much autonomy the agent has (such as Default, Accept edits, Plan, Auto, or Bypass permissions, depending on the harness).
- **Reasoning effort & speed:** adjust thinking effort and speed tiers where supported by the model.

### What new chats start with

A new chat starts with the model and reasoning effort you last used for that harness, across all projects. Changing them mid-session updates that memory, so a one-off switch carries over to the next new chat. Reasoning effort is remembered per model. Until you make a choice, new chats use the harness's own defaults, and selecting the harness default returns to them. If a remembered model is no longer available, Chasm falls back to the harness default. Each [profile](/profiles-and-history/) keeps its own choices.

Agents started with `chasm agent new`, by another agent, or from a GitHub action ignore that memory and use the harness defaults unless given an explicit model or effort.

### Claude in Chrome

Chasm honors Claude Code's **Enabled by default** setting for Claude in Chrome (`claudeInChromeDefaultEnabled` in `~/.claude.json`, or in your [profile's](/profiles-and-history/) `claude_dir`). When it is turned on in Claude Code (`/chrome`), Chasm passes `--chrome` when starting or resuming Claude Code chats so the browser tools load automatically.

Turning the setting on or off in Claude Code applies to new chats right away, and to an existing chat the next time its Claude process restarts (for example, after stopping and resuming the chat, or after an [idle stop](/configuration/)).

### Pi subagents

Pi doesn't ship a built-in subagent tool, so Chasm loads its own `subagent` extension for Pi sessions you run inside Chasm, without changing `~/.pi/agent` or standalone Pi in a terminal. Each subagent shows as a native card with live progress and a transcript pane beside the chat. If you already have a Pi extension that registers a `subagent` tool, Chasm leaves yours in charge (rendered as a regular tool call).

## Working in the composer

Type `/` at the start of a prompt for harness commands, skills, and Chasm's built-in commands like `/clear`, `/new`, `/compact`, `/merge`, `/rebase`, `/pr`, `/worktree`, and `/coordinator`.

To quote an agent's reply, highlight the text and press `>` (or click the floating quote button). It goes into your draft as a blockquote.

Press `Shift+Enter` for a new line. Inside a Markdown list, it continues the list with a bullet, an unchecked checkbox, or the next number (renumbering items below it). Pressing `Backspace` right away removes the marker, and `Shift+Enter` on an empty item ends the list or outdents a nested one. Sending right after creating an empty item drops the empty item. This works in diff comments, page annotations, automation prompts, and other agent input fields too.

### Files, images and long text

Drag and drop files, paste screenshots, or use the file picker to attach images and videos. Type `@` to reference files in the current worktree. The first match is chosen: `Enter` adds it, and `Tab` opens a folder. You can also [add text you select in a terminal](/terminals/#send-output-to-an-agent).

Long pasted text collapses into a chip. Press `⇧⌘V` (macOS) or `Ctrl+Shift+V` (Linux/Windows) to paste it inline as plain text. When your message and pasted blocks exceed 100,000 bytes combined, Chasm attaches the largest pastes as files with a short excerpt and labels their chips **Goes as a file** (a single message over 100,000 bytes is sent as a file too). The agent can read these files without asking.

### Chats and worktrees

The `@` menu also lists other chats and worktrees below the first few files so the agent can reference them, starting with the current project (newest first). Typing filters by name across all projects; archived chats aren't shown. Omit spaces to match multi-word titles: `@fixlogin` finds "Fix the login page". `⌘`-clicking a chat or worktree in the sidebar (`Ctrl`-click on Linux/Windows) inserts the same reference.

### Issues and pull requests

Type `#` to reference an issue or pull request from the project's GitHub repository. Open items Chasm has already loaded appear immediately. Type a number like `#123` or words from the title with `-` in place of spaces (`#invoice-total`). Pause typing and Chasm searches GitHub for more matches, including closed and merged ones. Press `↑` or `↓` and `Enter` to insert a match, or `Tab` for the first one. Until you pick one, `Enter` sends the prompt as typed so you can still write `fixes #123`. The agent receives the number, title, URL, and whether it's an issue or pull request. Click the reference in a sent message to open it on GitHub. This requires `gh` to be signed in and the project's [GitHub setting](/configuration/#github-issues-and-pull-requests) not set to `off`.

### Image markup

Click any pasted or dropped image in your draft to open Chasm's markup overlay before sending. You can annotate screenshots with:

- **Arrows, boxes, and highlights** to point at specific UI elements
- **Numbered callouts** with text notes that are sent alongside the image so the agent knows what each mark refers to

Marks stay editable until you send the prompt, so you can reopen an attached image and tweak your annotations at any time. Inside the markup overlay, single-key shortcuts switch tools (`V` move, `A` arrow, `R` box, `H` highlight, `T` callout, `C` color) and `⌘↩` (`Ctrl+Enter` on Linux/Windows) saves your edits.

### Queued prompts

While an agent is running, `⌥Enter` (`Alt+Enter`) queues your message. Queued prompts are listed above the composer and sent one by one as turns end. You can reorder them, send one right away or remove one. After removing one, **Undo** puts it back in its place.

To change a prompt you've queued, click **Edit** on its row, or press `⌥⇧Enter` (`Alt+Shift+Enter`) to edit the latest one. The composer shows the prompt, attachments included, and sets your draft aside until you're done. `Enter` saves the prompt in its place and `Esc` cancels. Saving never answers an open request.

If the prompt's turn comes while you're editing it, it waits, along with the prompts behind it. Prompts ahead of it are sent as usual. After 10 minutes without a change, the queue moves on and the prompt is sent as it was before the edit. This also applies if you switch to another chat or quit Chasm. If a prompt is sent or removed while you have unsaved changes to it, your version goes to the session's stashed drafts.

You can only edit your own prompts, not those queued by other agents or by Chasm.

### Every step in detail

By default, chats collapse agent activity into summaries like **Ran 26 commands and read 1 file**, and collapse a finished turn into a single **Worked for** line. Press `⌃O` (`Ctrl+O` on Linux/Windows) to expand every command, read, search, and edit into its own row in order, for both the active turn and finished turns. Press it again to collapse them. Each row's output stays collapsed until you click it.

- Applies to the current chat and its subagent transcripts while keeping your scroll position (and staying pinned at the bottom if you were already there).
- **Show every step** and **Fold steps** in the command palette do the same.
- To start chats expanded by default, enable **Show every step in chats** in **Settings → Appearance**, or set [`ui.detailed_steps`](/configuration/#appearance-and-sidebar). Chats you've toggled manually keep their state.
- When a terminal, web page, or device has focus, `⌃O` goes to it instead.

### Context and usage

Hover over the context meter beside the send button to see how full the context window is and how many tokens the chat has used across all turns. Context size reflects the agent's latest model call or compaction. With agents that report a cost, it also shows their estimate at API prices, which isn't what a subscription charges. A chat that continues an earlier conversation counts only its own turns.

Under **Work in this chat**, Chasm breaks down how the agent spent its time:

- **Model calls:** how many times the agent called the model. Most turns take several calls, with tools run in between.
- **Model time:** total time from each request to the end of the model's response.
- **Tool time:** time spent running tools while the model was idle. Tools running in parallel are counted once, and time spent waiting for your approval or answer isn't counted.
- **First token, on average:** average time until the model starts responding.
- **Writing speed:** output tokens per second, measured from a response's first token to its end.

Subagent calls aren't included, though time spent waiting on a subagent counts as tool time.

The last two metrics are calculated from calls that report first-token timestamps and are omitted if none do (Antigravity never reports them). Codex and OpenCode store timing in their own files; if those files are missing for part of a chat, or if Claude Code didn't record request timestamps, model and tool time are prefixed with **at least**.

Older chats are calculated the first time you open them.

### Run a command from a reply

When a reply includes a shell code block, click **Run in terminal** (▷) at its top right. A terminal opens to the right of the chat in the chat's directory and runs the commands in your default shell. Focus moves to the terminal so you can respond to interactive prompts like passwords, and the shell stays open afterward with the commands in its history.

- Subsequent commands run from the same chat reuse that terminal if its shell is sitting at an empty prompt. Otherwise, a new terminal opens below it so nothing is typed into a running program.
- If the block shows `$ ` prompts and output, only the commands run; comments are stripped too.
- Multiple commands run in order, just as if you had pasted them.
- In a chat on a server, the commands run on that server.

The button appears on completed blocks tagged as a POSIX-style shell or fish (`sh`, `bash`, `zsh`, `fish`, or `console`). It's hidden if Chasm can't distinguish commands from output, if a command is incomplete (such as an unclosed quote), if the block contains hidden characters or unusually long lines, or if the chat's worktree no longer exists.

To run a command somewhere else, [copy it](/keyboard-shortcuts/#copying-the-agents-last-command) instead.

## Approvals and questions

When an agent wants to run a shell command or edit files outside its current permission mode, Chasm pauses the turn and shows an inline approval card right above the composer. You can approve or deny the action directly from the card, or with `<prefix> y` and `<prefix> u` (see [Keyboard shortcuts](/keyboard-shortcuts/#answering-approval-requests)). You can also adjust the session's permission mode in the composer footer to grant more autonomy.

![Agent chat showing an inline command approval prompt and composer controls](../../assets/screenshots/approval.png)

<p class="media-caption">Approve or deny commands inline, with model and mode controls right below.</p>

### Allow for session

**Allow for session** also lets similar calls through without asking in this chat. The button shows the pattern it allows, and its tooltip explains it:

- `git push …`: any command starting with `git push`, whatever follows it.
- `git status`: that exact command.
- `matching rm *.txt`: commands matching that pattern, where `*` matches anything.
- `read /tmp/…`: any file in that folder.
- `any WebSearch`: every use of that tool.

When commands are chained with `&&`, `;`, or a pipe, each command must be allowed.

How long the rule lasts depends on the agent:

- **Claude Code:** lasts for the rest of the session, surviving stop/resume, rewind, context clears, and worktree moves. Forked sessions start without it.
- **Codex:** lasts for the same command in the same folder, or the same files, until Codex restarts or you clear its context. Codex also restarts after a rewind, a move, or an [idle stop](/configuration/).

Other agents choose their own label (such as **Always allow**) and decide how long it lasts.

### Questions

When an agent asks a multiple-choice question, press `1`–`9` to pick an option directly (`Esc` leaves the composer if you're typing so digits pick again). A question shown inside the conversation doesn't pause the agent, so `Esc` still stops the turn there: press `Tab` in the composer to move to the question, then a digit to answer it.

### Answer from the composer

The composer can answer a request too. Its placeholder and button say what sending does:

- **Deny:** with an approval open, a message denies it. Claude gets your message as the reason. Other agents get it as a prompt after the denial. For a plan, the button says **Keep planning**.
- **Answer:** with a single question open, a message answers it in your own words. If the question only accepts its listed options, the button says **Deny**: the question is declined and your message is sent afterward.
- **Steer** or **Queue:** the message goes to the agent as usual, and the request stays open. This is also what happens when an agent asks several questions at once.

A message only answers a request that had been on screen for at least half a second before you started typing, or was already open when you switched to the chat. If a request arrives while you're typing, your draft sends as a normal message and the request stays open. Send or clear the draft, and the next message answers it. Claude, Codex, and Pi receive a message sent this way right after you answer; for Antigravity and OpenCode, Chasm holds it in the queue until then.

### Bypass permissions

In **Bypass permissions** mode, agents run commands and edit files without asking. Claude Code still pauses on shell commands that could delete an unpredictable path, such as `rm -rf $DIR/*` when `$DIR` might be empty. Chasm sends those commands back to Claude without running them so Claude can rewrite them more safely, showing them as **Sent back to Claude** in the chat. If Claude or one of its subagents has three commands sent back in a row during a single turn, Chasm asks you about the next one.

## Notifications

Chasm marks an agent in the sidebar when it finishes a turn or is waiting for your approval or input. The first time an agent finishes or needs you while another app is in front, Chasm offers to turn on system notification banners in that chat; you can also turn **Notification banners** on or off in **Settings → Notifications**. You can [show banners only when an agent needs you](/configuration/#notification-banners) or [mute a project](/worktrees/#mute-a-project). A worker that reports to the agent that started it [doesn't notify you when it finishes](/coordinating-agents/#when-youre-notified). An [automation](/automations/#results-and-notifications) notifies you when a run finds something, leaves changes, needs you or fails.

## Scheduling agents

Ask in any chat in plain words and the agent picks the right one for you, or name it yourself. Which one fits depends on whether the work belongs to this chat and whether each check needs a full agent turn:

![Timeline comparing Automation (new agent in its own chat each scheduled time), Background watch (quiet lookup checks inside this chat until a match wakes the agent), and Wake-up (agent schedules itself to wake later in this chat, once or repeatedly)](../../assets/diagrams/scheduling.svg)
![Timeline comparing Automation (new agent in its own chat each scheduled time), Background watch (quiet lookup checks inside this chat until a match wakes the agent), and Wake-up (agent schedules itself to wake later in this chat, once or repeatedly)](../../assets/diagrams/scheduling-light.svg)

- **[Automation](/automations/):** Starts a fresh agent in its own chat (or a new worktree) on a repeating schedule. Keeps running after you archive the chat you made it in, and costs one full agent run each scheduled time.

  *"Every night at 2, find a flaky test and fix it."*

- **[Background watch](/watches/):** Runs a read-only lookup command on a schedule and wakes this chat's agent only when something matches. Costs no turn in this chat while nothing matches (only the lookup command, plus a small checking model if it uses one), and stops when you archive the chat.

  *"Every 15 minutes, tell me about new issues that mention a startup crash."*

- **[Wake-up](#wake-ups):** Lets an agent schedule itself to come back later in this chat, once or on a repeating schedule, instead of waiting or polling. Costs one agent turn each time it fires, and stops when you archive the chat.

  *"Check the staging deploy in 15 minutes"* or *"Every 10 minutes until the migration finishes, check its status."*

For GitHub Actions checks on a pull request, branch, tag, or run, an agent can also watch CI directly (`chasm agent ci watch`).

All three run in Chasm's background daemon, so closing the window doesn't stop them. While your computer sleeps, nothing runs; about two minutes after waking, any missed times collapse into one run, check, or wake. After a restart, nothing runs until you open Chasm (or until the daemon starts at login on a server), and missed times again run once. On a connected [server](/servers/), they run on the server's clock even while your computer sleeps or is offline.

### Wake-ups

Ask your agent to check back later, or run `chasm agent wakeup add` from a shell:

- `--in` and `--at` wake the agent once.
- `--every` (at least 1 minute) and `--cron` (5-field local time) wake it repeatedly, until you cancel the wake-up or until `--max-runs` or `--expires-in` ends it.

A wake waits until the agent is idle, has no open approval or question, and has nothing you typed queued ahead of it. If another scheduled time arrives while a wake is already waiting, they fold into one wake.

A small clock icon on the session in the sidebar marks chats with an active wake-up, watch, or CI watch; hover over it to see when it runs next. Inside the chat, the clock in the header shows the time of the next wake-up. Click it to list them all, read their prompts, and click **Cancel**. One-time wake-ups also show an inline row in the chat with **Cancel**. To find a wake-up in another chat, choose **Wake-ups…** in the command palette. From a shell, run `chasm agent wakeup list` and `chasm agent wakeup rm`.

Wake-ups can't be paused, only cancelled. Archiving the chat stops them; restoring it brings back repeating ones from their next scheduled time and fires an overdue one-time wake-up right away (see [Restoring archived sessions](/profiles-and-history/#watches-and-wake-ups)). Inside an automation run, only one-time wake-ups (`--in`, `--at`) and CI watches are available, because the automation's own schedule handles repeating.

## Rewind, branch off or hand over

### Rewind (including files)

Made a wrong turn or want to try a different approach? Press `Esc Esc` while the agent is idle (or open **Rewind…** from the Session menu or command palette) to bring up a timeline of your earlier prompts above the composer.

As you step through prompts, Chasm dims the later turns in the transcript and previews what rewinding to that point will affect: the conversation, running background tasks, and any files modified since. You can rewind just the conversation, or press `Tab` (or `Shift+Enter`) to restore the modified files back to how they were before that prompt. After rewinding, an **Undo** button appears in the notice so you can revert the rewind until you send another prompt.

![Rewind panel showing the prompt timeline, dimmed later turn, and chat, agent, and file impact preview](../../assets/screenshots/rewind.png)

<p class="media-caption">The rewind timeline dims later turns and previews what will be reverted.</p>

After [moving a session to another worktree](/worktrees/#moving-a-session-to-a-worktree), rewinding to an earlier prompt only rewinds the conversation, not files.

### Fork

Use **Fork** from the Session menu or command palette to branch a conversation from its latest reply into a new session. Both sessions keep their own independent history from that point on, making it easy to explore an alternative direction without losing your original thread.

### Side chats

When you have a quick tangent or question while an agent is working, or just don't want to pollute the main thread's context, type `/side <question>` (or `/btw <question>`) in the composer.

Chasm opens a side chat right beside your main session so you can get an answer in parallel. It sees the main session's conversation and recent agent activity.

To write a longer prompt or attach images, send `/side` or `/btw` on its own. An empty side chat opens with the cursor in its composer, and anything attached to your draft moves there. It doesn't start an agent until you send the first prompt, at which point it reads the main session's current state. Closing it without writing anything discards it.

Closing a side chat you've used, or one with a draft, tucks it away without cluttering the sidebar, and you can reopen it later from the pane header or the **Reopen side chat** command.

### Hand over to another agent

To continue with a different harness, use **Hand over to…** from the session menu (or **Continue in another agent…** in the command palette). Chasm starts a new session with the target harness in the same worktree and passes along the conversation so far, leaving the original session intact.
