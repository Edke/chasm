---
title: Devices
description: Give each local worktree on macOS its own iOS Simulator or Android Emulator beside the chat, let agents build and test your app, step in directly, and replay what happened.
---

On macOS, Chasm can give each local worktree an iOS Simulator or Android Emulator of its own (one device per worktree), shown live beside its chat.

- **iOS Simulators** require Xcode with an iOS Simulator runtime installed (Xcode → Settings → Components).
- **Android Emulators** require an existing Android SDK (`ANDROID_HOME` / `ANDROID_SDK_ROOT` or `~/Library/Android/sdk`) with the Android Emulator, platform-tools, Command-line Tools (`avdmanager`, `apkanalyzer`), and at least one system image matching your Mac's architecture (`arm64-v8a` on Apple Silicon, `x86_64` on Intel) installed (via Android Studio → SDK Manager or `sdkmanager`).

![Agent chat beside an iPhone simulator, where the agent taps a filter in an app it has just changed; the line under the screen says what it taps](../../assets/screenshots/device.webp)

## Turn it on and open a device

Enable devices in **Settings → Devices** (**Give worktrees a device of their own**), or set `devices.enabled: true` in [config.yaml](/configuration/#devices).

In iOS, Android, and cross-platform projects, a phone button appears in the chat header. Click it to open a device, run **Show device** or **Open device…** from the command palette, or ask your agent to build and try the app. The first device of a model and OS version takes a few minutes to prepare once; later ones open in seconds.

When an agent starts or uses a device, the pane opens beside the chat once if nothing else is there and the window is wide enough. If you hide it, it stays hidden, with a dot on the header button and a phone icon in the sidebar row while it runs.

## Let the agent try it, and step in

Agents use `chasm device` to build, install (`.app` or `.apk`), launch, tap, type, scroll, take screenshots, and read logs and crashes (`chasm device --help` works in your terminal too). Agents can also list and add device bases (`chasm device bases add`) to open a specific model or OS version; refreshing and deleting bases stay user-only. For example, ask: “Run the app on this worktree's device. Filter the list to huts open in winter, check that the count matches and leave the filter on for me.” When an agent finishes, it leaves the app open for you to try. The phone button under its reply replays how it left the app.

Click, drag, scroll, pinch (`Option`-drag), type, paste (`⌘V`), and copy text (`⌘C` / `⌘X`) directly on the screen. The toolbar and **⋯** menu hold hardware buttons (**Home**, **Side/Power button**, volume, plus **Back** and **Recents** on Android), **Show or hide keyboard** (iOS), **Rotate**, **Fold** / **Unfold** (on folding devices, also in the command palette), **Add screenshot to chat**, and **Copy screenshot**.

A border around the frame and the strip below show who has control and what the agent is doing. Clicking the screen takes control and stops the agent's current action. Agents can still read the screen and logs while waiting; if one asks for control, choose **Hand over** or **Not now**. Click **Hand back** or press `⇧Esc` to return control (`⇧Esc` also focuses the chat; clicking the chat keeps control). Control returns 30 seconds after you hide the pane or switch away.

## Inspect elements and send notes

![Inspect in the simulator pane: a badge in the app is outlined, and its card links to the lines that made it and has a note for the agent](../../assets/screenshots/device-inspect-side.webp)

Click the pointer button above the device (or run **Inspect device** / **⋯ → Inspect**) to freeze the screen and inspect views.

Hovering outlines elements and shows their file and line in the strip when source links are available. Clicking opens a card with the view's size, parent views, clickable source links (when available), and a note box. Press `Enter` (or `⌘↩`) or click **Send** (**Steer** while the agent works) to send a cropped screenshot, element details (and code location when available), and your note to the chat right away, or press `⌥Enter` (or click **Queue**) to queue it until the turn ends (`⇧Enter` adds a new line; `Esc` clears or exits).

Source links work for iOS debug builds, Android debug builds (Jetpack Compose `.kt:line` and XML layouts `.xml:line`), and React Native's new architecture with Metro (on both iOS and Android); click **Launch it again** if the app was launched outside Chasm. On iOS, SwiftUI views link to their file by default; set `devices.exact_lines: true` in [.chasm.yaml](/configuration/#project-configuration-chasmyaml) and build with `chasm device build` for exact lines (pass `--plain` if a view looks or behaves differently). Jetpack Compose gives exact lines automatically in debug builds without `devices.exact_lines`.

## Look back at what happened

![Looking back at the moment the agent tapped a button in the app, with the timeline and its buttons below the screen](../../assets/screenshots/device-look-back-side.webp)

Chasm records each run locally on your Mac: video, actions, errors, crashes, and device logs. Video pauses in password fields and passwords typed into them aren't stored, though an app that logs a password itself still writes it to its log. Click **Recording** in the strip to pause or resume (agent actions and requested screenshots are still logged).

Click the clock button (or run **Look back on device**) to open the timeline, or click **See what happened** after a crash.

- Drag the track to scrub, and scroll or pinch to zoom. Press `Space` to play, `←` / `→` for frames, `⇧←` / `⇧→` for actions, and `Esc` or **Back to live** to return.
- Toggle the log button for synced logs; click any line to jump there.
- Click **Add to message** to attach the frame, nearby actions, and logs to your draft, or **Show turn** / **Changes** to open the agent turn and diff.
- Open the video button to replay past runs, delete one, or **Save this one to Downloads** as an MP4 (kept up to 20 runs or 14 days per device, 10 GB total).

## Memory, lifecycle, and project settings

Each simulator or emulator uses several gigabytes of memory. By default, Chasm runs as many as free memory allows, up to 4 of its own devices (shared across iOS Simulators and Android Emulators). Set **Devices at once** in **Settings → Devices** or `devices.max` in [config.yaml](/configuration/#devices) for a cap of 1 to 4. Extra opens queue and offer to close another worktree's device.

Hiding the pane leaves the device running; unused devices close after 10 minutes while keeping apps and data. Click the power button or run **Close device** to free memory right away. Switching models or platforms with **Open device…** asks before replacing the device and deleting its apps and data. Removing a worktree deletes its device and recordings; closed devices are also removed after 14 days unused, when disk space is low or when there are more than 12.

On iOS 18.5 and later, simulators skip background services most apps don't need (such as push, StoreKit, iCloud, and widgets). Check **⋯ → Features turned off**, list needed ones under `devices.keep` in [.chasm.yaml](/configuration/#project-configuration-chasmyaml) (or set `devices.slim: false`), then close and reopen the device. `devices.slim`, `devices.keep`, and `devices.exact_lines` apply to iOS only.

iOS Simulators live in a separate device set from Xcode's, so `xcodebuild test` can't target them, and Android Emulators run in Chasm's own AVD set. Moving a chat to another worktree leaves its device behind.
