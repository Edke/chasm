---
title: Servers
description: Run agents and terminals on a Linux server over SSH, send work there from your computer and bring the changes back.
---

You can start an agent on a Linux server from a new chat on your computer. The agent keeps working if you close Chasm, put your computer to sleep or lose your connection.

Each server has its own section in the sidebar, alongside your local projects. You can open projects there, create worktrees, run terminals and review changes. The files and chat history stay on the server.

![Sidebar with the projects of This Mac above those of the server build-box, beside a chat on build-box whose agent is running a load test](../../assets/screenshots/server-projects.png)
![Sidebar with the projects of This Mac above those of the server build-box, beside a chat on build-box whose agent is running a load test](../../assets/screenshots/server-projects-light.png)

<p class="media-caption">The same project can be on both machines. The chat's header names the server it runs on.</p>

Only one Chasm window can be connected to a given server at a time. To switch computers, disconnect the server in the first window and reconnect it in the other.

## Add a server

Chasm uses your computer's `ssh` and `~/.ssh/config`. If you use a jump host or a different SSH port, set it up there first.

Try connecting from a terminal, replacing `build-box` with your server's name:

```sh
ssh build-box
```

Check and accept the host key on your first connection. Chasm needs to log in without prompting for a password or passphrase. If your SSH key has a passphrase, unlock it with `ssh-add`.

### Server requirements

- Linux on x86-64 or arm64 with glibc 2.35 or later, such as Ubuntu 22.04 or Debian 12. Distributions that use musl, including Alpine, won't work.
- Git 2.36 or later. Ubuntu 22.04 ships Git 2.34, so upgrade Git first.
- Python 3.8 or later for the installer.
- A home directory and `~/.local` that only you can write to. If your group can write to `~/.local`, run `chmod go-w ~/.local` on the server.
- systemd user services.

### Connect and install Chasm

1. Open **Settings → Servers** and click **Add server…**, or choose **Add server…** from the command palette.
2. Pick a host from your SSH config or enter a hostname or `user@host`.
3. Click **Connect**. If Chasm isn't installed on the server, click **Install**, then **Done** once the checks pass.

![Dialog Chasm installed on build-box, with three steps checked: copy the binaries over SSH, start the background service, and check that it outlives the last login](../../assets/screenshots/server-added.png)
![Dialog Chasm installed on build-box, with three steps checked: copy the binaries over SSH, start the background service, and check that it outlives the last login](../../assets/screenshots/server-added-light.png)

<p class="media-caption">The last check makes sure that agents keep running after you log out.</p>

Chasm installs a background service for your account in `~/.local/lib/chasm`. It also turns on systemd's lingering for your account, which keeps agents and terminals running after you log out. Some servers, such as those without polkit, only let an administrator do that. The dialog then shows a `sudo` command to run on the server before you click **Retry**.

**Installation details** shows which files Chasm will install and where. To install it yourself, expand **Install it yourself**, run the command on the server and connect again.

If a check fails, the dialog shows what went wrong, the output from SSH or the server, and a command to fix it where available. Make the change and click **Retry**.

## Start an agent on a server

Open a new chat on your computer. Before sending your first message, click the location in the composer or press `⌥⌘L` (`Alt+L` on Linux and Windows). The list groups projects and worktrees by machine.

Under the server's name, choose where the agent should work:

- Pick an existing worktree to work on the files already there.
- Pick **From main** to create a new worktree from `main`. The name follows the project's main branch.
- Pick **Use current files** to [send a copy of the worktree on your computer](#send-work-in-progress).

![New chat with its location list open and filtered to trail-tiles: worktrees on This Mac, then those on build-box, where From main is selected](../../assets/screenshots/server-launch.png)
![New chat with its location list open and filtered to trail-tiles: worktrees on This Mac, then those on build-box, where From main is selected](../../assets/screenshots/server-launch-light.png)

<p class="media-caption">Type a project's name to see where you can start on each machine.</p>

With an existing or new worktree selected, type your prompt and press `Enter`. The agent starts on the server.

You can also open a project under the server's heading in the sidebar and start a chat there as usual.

### Install and sign in to agents

Each server needs its own installation and login for the agents you use. If none is ready, open a new chat on the server and use **Install** and **Sign in**. You can also type `/login` in a chat.

Sign-in runs in a terminal on the server. For Codex, open the link in any browser and enter the one-time code from the terminal. For other agents, follow the instructions in the terminal.

## Open a project on the server

Right-click the server's heading in the sidebar and choose **Open project…**, or hover over the heading and click the folder button.

Type a path to browse folders on the server (`~` is your home directory there). Folders starting with your query sort first. To initialize a new Git repository at a nonexistent path, choose **Create** below the list.

### Copy a project from your computer

1. Right-click the server's heading and choose **Copy project from this Mac…** (**Copy project from this machine…** on Linux and Windows).
2. Pick a local Git project and a destination folder on the server.
3. Review the branch and commit, then click **Copy to build-box**.

Chasm copies the main branch and its history, up to 512 MB compressed. Other branches, uncommitted changes, ignored files such as `.env`, and chats stay on your computer.

Chasm copies the address of `origin` if it can be used on another machine, stripping any password or token. The server needs its own Git credentials to push.

### Send work in progress

To have an agent work on your current edits without committing or pushing them first, open a new chat in the local worktree, press `⌥⌘L` (`Alt+L` on Linux and Windows) and choose **Use current files** under the server.

If the server doesn't have a copy of the project, choose **Create a copy on build-box…** first.

Chasm lists the files it will send. The copy includes your current commit, uncommitted edits and untracked files. Ignored files stay behind. Check **Committed files only** to leave out uncommitted work, or **Run the project's setup hooks** to run them on the server.

Enter your prompt and click **Send to build-box**. The agent works in a new worktree on the server. Your local branch and files stay as they are.

The new branch includes any commits you hadn't pushed. If you send uncommitted files, Chasm puts them in a commit on the new branch. Pushing that branch publishes those commits too.

### Bring changes back

Right-click a worktree on the server and choose **Bring changes back…**. Review the commits and files, choose whether to **Include uncommitted files**, then click **Create worktree**.

Chasm puts the changes in a new worktree on your computer. You can review or [merge them](/worktrees/#serialized-rebase-and-merge) there.

## Find a past chat

Search (`⌘K` on macOS, `Ctrl+Shift+S` on Linux and Windows) and [History](/profiles-and-history/#history-browser) include sessions from every connected machine. Each result names the machine it ran on. Continue a session to pick up where you left off on that machine.

## Work with files

Click a file in **Changes**, a chat or a terminal to view it in Chasm. Type `@` in a chat to find files in the server's worktree, or press `⌘E` to [open one by name](/keyboard-shortcuts/#opening-a-file-by-name).

Chasm opens files inside the server's projects and worktrees, showing text, Markdown, and common image formats. Text files display up to 2 MB, and images up to 32 MB. Videos, PDFs, HEIC/AVIF images, and [text search across files](/keyboard-shortcuts/#searching-the-files) aren't supported on servers.

### Send files from your computer

Paste, drop or attach a file in a chat to copy it to the server for the agent. Paste or drop files into a terminal to copy them and insert their paths on the server. You can't send folders.

Images can be up to 32 MB. Videos and other files have no size limit, but the transfer must leave at least 512 MB free on the server.

By default, the server deletes these copies after a week, except for files still attached to an unsent prompt.

To use a local image as a project's icon, right-click the project on the server and choose **Change icon…**. The server keeps a copy for as long as the project uses it.

### Open files in your editor

Choose **Open in Editor** to open a file or worktree in VS Code, Cursor or Zed on your computer. The editor connects to the server over SSH. VS Code and Cursor need their Remote - SSH extension.

If the editor's command-line tool, such as `code`, isn't installed, the menu item is disabled and tells you what's missing.

## Open a web page or forward a port

Click a web port in the sidebar. Chasm forwards the port to your computer and opens the page [beside the chat](/browser-preview/#pages-on-a-server). `Shift`-click it to use your system browser instead. A `localhost` link in a server's chat or terminal, and a port in a worktree without a chat, always open in the system browser.

![Chat on build-box about contour lines, beside a preview of the map page that runs on the server's port 8000](../../assets/screenshots/server-page.webp)
![Chat on build-box about contour lines, beside a preview of the map page that runs on the server's port 8000](../../assets/screenshots/server-page-light.webp)

<p class="media-caption">A page from port 8000 on the server, beside the chat that made it.</p>

If the port is already in use on your computer, Chasm picks another and shows both numbers. For example, **localhost:5174 → build-box :5173** means you can open `localhost:5174` on your computer to reach port 5173 on `build-box`.

Right-click a port to copy its address, forward a service such as a database, or stop forwarding it. Right-click the server's heading to see all its forwarded ports and stop any of them.

## Settings, popups and scripts

Your [keyboard shortcuts, popups and scripts](/configuration/) work on connected servers. Popup and script commands run on the server, so the programs and files they use need to be installed there. In a popup's `dir`, `~` is your home directory on the server.

A popup sends its result back to the chat or terminal you opened it from.

Each server has its own config file for agents and terminals. While viewing a project on the server, choose **Open config file** from the command palette to edit it.

## Run automations on a server

An [automation](/automations/) on a server runs on the server's schedule even while your computer is off or disconnected. Create one by [naming the server in your prompt](/automations/#on-a-server), or by asking from a chat on that server.

## Disconnect and reconnect

Right-click the server's heading and choose **Disconnect**. Agents and terminals keep running. Choose **Reconnect** to return.

While connected, you get the same notifications as for local agents, with the server's name included. While disconnected, you won't get notifications from that server. When you reconnect, **While away** in the sidebar summarizes what happened, and notifications for anything the server's [automations](/automations/#results-and-notifications) found arrive then too.

If you quit Chasm while viewing a server chat, Chasm restores that chat and its browser preview on reopen. While reconnecting, you can use your local chats; if you start typing or clicking elsewhere, Chasm won't take focus back once the server connects.

## Update Chasm on a server

When you have a newer release on your computer, Chasm updates the server over SSH. Running agents and terminals continue through the update. If it fails, open **Settings → Servers** to see why and click **Retry update**.

If the server has a newer release, update Chasm on your computer. If the server runs the Chasm desktop app, update it through that app.

## Remove a server

In **Settings → Servers**, click **Forget…** to remove the saved connection. Chasm, its agents and its automations keep running on the server.

To remove Chasm from the server too, check **Also uninstall Chasm from the server**. This stops running agents and closes terminals, and its automations won't run any more. The option isn't there if the server runs the Chasm desktop app.

Either way, your projects, chat history and settings stay on the server, so you can add it again later.

## Connection problems

| Problem | What to do |
| --- | --- |
| **Offline** | Chasm reconnects automatically. You can still read what's already loaded. If it stays offline, check your network or VPN and try `ssh build-box` in a terminal. It should connect without prompting. |
| **In use elsewhere** | Disconnect the server in the other Chasm window, then click **Reconnect** here. |
| **Identity changed**, or **Identity mismatch** in Settings | Check that the address points to the right server. If you rebuilt or replaced it, choose **Re-pair…** in **Settings → Servers**. |
| Chasm on the server is too old | [Update Chasm](#update-chasm-on-a-server). |
| A port won't open | Check that the program is still listening on that port on the server. |
