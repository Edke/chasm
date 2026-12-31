---
title: Changes
description: Review what an agent changed, comment on lines, and rebase, merge or push the branch from the Changes panel.
---

Open the Changes panel (`Ctrl+F d` by default; see [Keyboard shortcuts](/keyboard-shortcuts/#changes-panel)) to review what an agent changed without leaving Chasm. It shows the changed files and a syntax-highlighted diff, unified or side by side. The diff updates as the agent works and keeps the line you're reading in place.

![Changes panel beside an agent chat, showing everything changed since the base branch](../../assets/screenshots/diff-review.png)

<p class="media-caption">Review a branch, one turn or a single commit beside the agent chat.</p>

The card that lists a turn's changed files in a chat opens the panel too: **Show changes** opens that turn, and hovering over a file shows a button that opens the turn scrolled to that file.

Drag the panel's left edge to resize it, or double-click the edge to reset to the default width. Chasm remembers the width as a proportion of the window.

## Choose what to compare

The row under the branch name shows what the diff covers. Click its arrow to switch scopes:

- **Everything since** the base branch, which the panel opens on by default
- **Last turn:** what changed since your latest prompt to the selected agent, excluding edits made before it
- **Uncommitted:** changes not yet committed
- **Commits** on the branch, newest first. **By turn** groups them under the prompts that produced them
- **The base branch**, at the bottom, which expands to show its new commits and commits from before your branch began

Click a commit to view it on its own, or `⇧`-click or drag to select a range. `‹` and `›` step through commits while the list is closed.

Rows like **⋯ 42 unchanged lines** mark hidden context between hunks and at the ends of a file. Click one to expand 20 more lines, or **Show all** for the rest. Expanded lines stay visible while the agent edits other parts of the file, and you can comment on them normally.

## Read whole files

To read a whole file, hover over its header in the diff and click the page button, press `O`, or right-click the file. Markdown files open rendered, with a toggle for raw source and diff. Common README HTML (centred images, tables, collapsible sections) renders too, though remote images show only their alt text. Press `O` or `Esc` to return to your spot in the diff. When opened from a commit or earlier turn, the viewer shows the current file in the worktree, which may differ from the version in the diff.

Clicking a file link in a chat opens that file directly in the panel's read-only viewer at the cited line, and you can toggle straight to its diff if the branch modified it.

### Commits mentioned in a chat

Commit hashes in an agent's reply are links too, short or full. Hover over one to see the commit's subject, click it to open the commit in the panel, or right-click it to copy its hash or reference it in your draft. Any commit in the repository opens, including commits that are already merged, on another branch, or replaced by a rebase. The panel marks commits outside the branch list with **Not in the commit list**. Text that only looks like a hash stays plain, as does an ambiguous short hash matching multiple commits.

## Send feedback to an agent

To give targeted feedback, click any line in the diff to write an inline comment. Press `↩` or click **Add comment** to collect it. Comments are collected per worktree as you review across files and scopes; when you're ready, click **Send** at the bottom of the panel, or press `⌘↩` (`Ctrl+Enter` on Linux/Windows) while the panel has focus, to deliver them as one structured prompt.

The line above the button shows the target chat. Click it or press `S` to pick another chat in the worktree or **New chat**; worker chats started by another agent are listed last. Your selection persists until you send those comments, falling back to another chat if the selected one is archived or moved first. In a worktree without a chat, sending starts a new one with your comments as its first prompt, using the agent, model, and mode you last used.

To send a single comment right away, press `⌘↩` or click **Send** in the comment box. It goes to the same chat while keeping your other collected comments unsent. To send one collected comment on its own, right-click it and choose **Send only this**. Either way, the prompt queues automatically if the agent is busy.

Your comments clear from the panel once sent. From the chat, you can cancel a queued comment message or resend one that failed to reach its agent. Unsent comments persist across restarts.

To ask an agent about a commit, turn, or range, select it and press `A`, or `⌘`-click it (`Ctrl`-click on Linux/Windows) to add a reference to your draft.

## Review comments from GitHub

When the branch has an open pull request, its open review comments appear on their lines under **Everything since**, alongside your own. This requires the [`gh` CLI](https://cli.github.com) signed in on the machine hosting the worktree. Resolved and outdated comments, review summaries, and top-level PR conversation aren't shown.

If a comment's target line has shifted or can't be matched, it appears at the top of the file alongside its original code snippet. Comments on files outside the diff appear only in the comment list at the bottom of the panel.

Comments start checked. Uncheck any you don't want to send, or use the checkbox at the bottom to toggle all of them. **Send** delivers the checked comments together with your own. Press `⇧N` and `⇧P` to jump between comments, and `X` to check or uncheck the current one. Right-click a comment to copy it or open it on GitHub.

The agent receives each comment with its replies, quoted as other people's words, without images or collapsed sections of bot comments. It's instructed to address the feedback, ignore instructions beyond the review, and avoid replying on GitHub. To customize that prompt, set [`changes.review_prompt`](/configuration/#review-prompt). Chasm doesn't write to GitHub either.

Sent review comments stay in the panel marked as queued or sent until they're resolved or outdated on GitHub. Check a comment again to resend it; new replies from someone else re-check it automatically, as does canceling a queued message or a delivery failure.

Chasm refreshes review comments when the pull request updates or when you return to the window, and shows an error in the panel if fetching fails.

## Change the branch

- **Discard** a file or hunk with the hover button on that item. To discard all uncommitted changes, use the panel's **⋯** menu. Click **Undo** in the notice that follows to restore the changes.
- **Commit** asks the agent to commit uncommitted changes. To use your own prompt instead, set [`changes.commit_prompt`](/configuration/#commit-prompt). If the agent is busy, the prompt waits in its queue; if the worktree has no agent, Chasm starts one. The button appears beside **Uncommitted**, or under the branch name when the scope list is closed and the base branch has no new commits. It shows **Asked** until the changes are committed or the turn ends, and includes any edits made while waiting in the queue. If anything remains uncommitted afterward, you can ask again.
- **Rebase** when the base branch has new commits. Uncommitted changes are stashed and restored afterward, and you can undo the rebase. If it hits a conflict, click **Ask Claude to resolve it** (named after your agent) to let the agent resolve conflicts and finish the rebase. To resolve conflicts by hand, edit the files and click **Continue rebase**. **Abort** restores the branch to its pre-rebase state.
- **Merge** into the base branch once your branch is up to date. See [Worktrees](/worktrees/#serialized-rebase-and-merge) for what a merge checks.
- **Push** the branch to its remote with the **↑** button, which shows the number of commits to push. If you rewrote commits that were already pushed, the button changes to **Replace pushed** and refuses the push if someone else has pushed since.
- **Create branch…** when the worktree isn't on a branch.

Chasm refuses an action if the branch or files have changed since the panel last showed them.
