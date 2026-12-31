---
title: What Chasm reads and sends
description: Every network request Chasm makes by itself, what each one sends, how to turn it off, and which files Chasm reads and keeps on your computer.
---

Chasm has no telemetry, analytics, or user accounts. The agents you run talk to their own providers just as they do outside Chasm. Everything Chasm itself requests, reads, and stores is listed below.

## What Chasm requests

- **Updates:** 30 seconds after launch and then every 6 hours, Chasm checks releases on `github.com` and downloads newer versions in the background. The request includes Chasm's version. Turn it off with `updates.check: false`.
- **Claude Code plan usage:** every minute and after turns, Chasm queries `api.anthropic.com` for your plan usage using Claude Code's access token. There is no setting for this.
- **Antigravity plan usage:** every minute and after turns, Chasm queries `daily-cloudcode-pa.googleapis.com` for your plan usage using Antigravity's access token and version. There is no setting for this.
- **Session titles:** once per new session, Chasm sends the first prompt (truncated if long) to a model via your Claude Code, Codex, or Pi login to generate a title. Turn it off with `titles.generate: false`.
- **Model prices:** when you open the usage page (at most once a day), Chasm downloads the price list from `models.dev`. The request includes no personal or account data. There is no setting for this.
- **New issues and pull requests:** every 5 minutes, Chasm checks GitHub via your `gh` login for new items in your sidebar projects. Turn it off with `github.show_new: off`.
- **Worktree pull requests:** Chasm periodically checks GitHub via your `gh` login for PRs matching your worktree branches. Nothing is sent if `gh` isn't installed or signed in.

The settings go in [`config.yaml`](/configuration/):

```yaml
updates:
  check: false
titles:
  generate: false
github:
  show_new: off
```

Plan usage is requested only for the active [profile](/profiles-and-history/), and only if you're signed in to that agent. Chasm reads the token the agent stored and doesn't renew or change it. Codex reports its usage while it runs, so Chasm doesn't request it.

Git contacts your repository's remote when an action needs it, such as creating a worktree from a remote branch, pushing, or opening a pull request.

[Servers](/servers/), [automations](/automations/), and [watches](/watches/) connect only to the hosts and services you configure. Pages in the [browser preview](/browser-preview/) make their own requests.

## What Chasm reads

- **Sessions:** the session files of Claude Code, Codex, Antigravity, Pi, and OpenCode, including sessions from outside Chasm, so that you can search and resume them. Chasm doesn't change these files. If you delete a session, they go to the Trash.
- **Logins:** the access tokens of Claude Code and Antigravity for plan usage, and the account names in the agents' login files. On macOS, the tokens can be in the Keychain.
- **Projects:** the files and Git data of the projects you open, and the folders in `project_roots`, where Chasm looks for repositories.

## What Chasm stores

Chats, the search index, and settings for your projects stay on your computer:

| System | Folder |
| --- | --- |
| macOS | `~/Library/Application Support/chasm` |
| Linux | `~/.local/share/chasm` |
| Windows | `%LOCALAPPDATA%\chasm` |

The search index holds your prompts and the agents' replies, but not their reasoning or the output of tools. Crash reports are written to the `crashes` folder and aren't sent anywhere.
