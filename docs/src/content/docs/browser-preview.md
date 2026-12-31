---
title: Browser preview
description: Open local web pages beside a chat, mark up what should change, and view pages running on a server.
---

When you're building a web app, open the built-in browser preview beside your chat to view pages served from `localhost`. It includes standard navigation controls (address bar, back/forward, reload) without leaving your workspace.

## Open a page

Click the globe in the chat's header, or run **Toggle Local Page** (`⇧⌘L` on macOS, or from the command palette), to open or hide the preview beside a chat. When a single web server is running in the chat's worktree and the preview has no page open yet, it opens straight onto that server's page; otherwise it opens the start page, where you can type an address or pick from the servers running in the worktree.

Clicking a link to a local page in a chat opens it beside that chat. `Shift`-click it to use your system browser instead, or right-click it to choose or to copy the link. Links to other sites always open in the system browser, as do local pages where Chasm's browser isn't available, such as on Windows.

A web page's port works the same way, wherever Chasm lists it: click `:5173` on a row in the sidebar to open the page beside that row's chat, or `Shift`-click it for your system browser. Right-click the port to choose or to copy the address. In **Open port…** in the command palette, press `Enter` or `Shift+Enter`. A port of a terminal, or of a program you started outside Chasm, opens beside a chat in the same worktree.

A port opens in the system browser if its worktree has no chat, or if programs in several worktrees listen on the same port number.

Your agent can open pages beside your chat too, and use the same page to check its work: read it, click through it, wait for something to appear or go away, and take screenshots, also while you are in another chat. It can take them at a phone, tablet or desktop size, and in light or dark. That never changes a page you are looking at, and a page the agent changed is back at the pane's size and in its usual theme when you open its chat.

## Size and appearance

Drag the divider to share the space between the chat and the page. For more room, press `⇧⌘↩` (`⌃⌘Z`, `<prefix> z`, or `Ctrl+Shift+Enter` on Linux) from the page or from a single-pane chat, click the maximise button beside close, or run **Maximise the local page** from the command palette: the page fills the main area while the sidebar stays. The same key or button puts it back beside the chat at the share it had. Selecting a chat, tab or worktree also brings the chat back, as does opening the changes panel. Sending notes keeps the page maximised and confirms in a toast with a button to open the chat. To give **Maximise the local page** its own key (which also opens the page if hidden), bind `maximise-browser` in your [configuration](/configuration/).

Pages see light or dark as your system is set, whatever Chasm's theme. The button beside **Annotate** switches every preview between **Auto**, **Light** and **Dark**.

## Find on page

While the browser preview has focus (the page or its address bar), press `⌘F` (`Ctrl+Shift+F` on Linux) to open the find bar and search the page. Matches are highlighted in the page with the active match scrolled into view. Press `Enter` / `⇧Enter` or `⌘G` / `⇧⌘G` (`Ctrl+Shift+G` / `Ctrl+Shift+R` on Linux) to move between matches, and `Esc` to close the bar, clear highlights and return focus to the page.

## Sign-ins and site data

Pages in one project share their cookies and site data, across all its chats and worktrees, and keep them when you close the page or restart Chasm. Sign in to your app once and every chat in the project is signed in, including an agent checking its work. Other projects don't see any of it. Cookies don't depend on the port, so two worktrees serving on different `localhost` ports share a sign-in, and signing out in one can sign out the other.

To start over, run **Clear browser data** from the command palette. It deletes the cookies and site data of the selected project only and reloads its open pages. Closing a project in Chasm keeps its data for when you open it again, so clear it first if you don't want that.

The data stays on your computer, unencrypted, in files only your user account can read. On macOS, it's in `~/Library/WebKit`. On Linux, it's in `~/.local/share/chasm`, beside Chasm's other data. Before macOS 14, pages of a project share a sign-in only until you quit Chasm.

## Annotate a page

To give visual feedback on what's rendered, click **Annotate** (or run **Annotate the local page** from the command palette). Chasm freezes the current frame so you can drag to select any region of the page and write a note about what should change.

- Press `Enter` to send a note (or steer a working agent right away), `⌥Enter` (`Alt+Enter` on Linux) to queue it until the turn ends, `⌘↩` (`Ctrl+Enter` on Linux) to add it to the tray at the bottom of the pane, and `⇧Enter` for a new line. In the tray, `Enter` edits a kept note, `⌘↩` (`Ctrl+Enter` on Linux) sends or steers all kept notes as one prompt, and `⌥Enter` (`Alt+Enter` on Linux) queues them while the agent works.
- To comment on text, select it on the page and click the **Comment** button that appears beside it, or press `⇧⌘M` (`Ctrl+Shift+M` on Linux). The same note opens on the selected text, and the agent gets that text word for word with the page's address, the heading above it and some of the text around it. Notes on text and on areas can go in one prompt.
- Each note automatically attaches a cropped screenshot of the selected region along with its page layout context, so the agent sees exactly what you're pointing at.

The **Comment** button doesn't appear for text in form fields, editors or embedded frames. Of a very long selection, the agent gets about the first 40 KB. Annotate still works on all of these.

## Pages on a server

In the browser preview beside a chat on a [server](/servers/), `localhost` refers to that server. For example, if your agent starts a dev server on port 3000, enter `localhost:3000` in the address bar or pick it from the preview's start page. The start page lists web servers running in the chat's worktree.

The address bar shows the page's address on the server and the server's name. You can follow links, open new windows and annotate the page as you would locally.

Chasm forwards the page's port and the other ports in use by programs in the worktree. If your frontend runs on port 3000 and its API on 8000, the page can reach both. Chasm also forwards ports that open later and ports you navigate to in the preview.

If a page tries to reach a port Chasm hasn't forwarded, such as an API running in Docker, the preview offers to forward it. Click **Forward 8000** for a service on port 8000.

The preview can reach forwarded ports on the server and load resources from other sites. It can't reach services running on your computer's `localhost`.

If a port is already in use on your computer, Chasm loads the page through another port and shows **via :5174** in the address bar, for example. Calls the page makes to the original port number are blocked. To use that number, free the port on your computer, right-click the server's heading in the sidebar and stop forwarding that port. Then reopen the page.

If the connection drops, the preview shows that it's reconnecting and reloads the page when the server is back.

While Chasm is connected, agents on the server can open and control the preview with `chasm browser`. Their screenshots are saved on the server.
