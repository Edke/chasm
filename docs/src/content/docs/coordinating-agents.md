---
title: Coordinating agents
description: Have one agent split work across others, answer their requests from one chat, and know when Chasm notifies you.
---

Ask an agent to split up a job, or start your prompt with `/coordinator`. It can start other agents in separate [worktrees](/worktrees/), send them tasks, and collect their results as they finish. The agent that starts them is the lead, and the others are its workers.

## How workers report back

When a worker finishes a turn that another agent asked for, its report goes back to the lead agent, which continues on its own. The sidebar shows the worker with a grey check mark.

## When you're notified

You get no notification, sound or unread mark for a worker's report to its lead. You are still notified when:

- a worker needs an approval or an answer, fails or is signed out
- a worker finishes a turn you prompted, alone or together with the agent
- the report can't reach the agent, for example because you archived it
- the coordinating agent itself finishes

Agents started with `chasm agent new --detach` have no lead agent, so they notify you like any other session.

## Answer workers from their lead's chat

When workers are waiting for input, their requests also appear above the lead chat's composer, oldest first. Click **Allow** or **Deny** directly, or click **2 more** to see the rest. Questions, plans, and other requests that need more than yes or no show an **Open** button that jumps to the worker's chat. Clicking the worker's name opens its chat too, if you want **Allow for session** or want to deny with feedback.

Worker requests can only be answered by clicking: approval shortcuts and composer messages still go to the lead agent. Newly arrived request buttons wait half a second before accepting clicks so a click meant for the previous request doesn't accidentally answer the new one.

In the conversation, each request a worker reports is a single line. Once it's answered, the line says how, such as "You allowed rate-limits".
