# Install Chasm on Linux

## Requirements

The experimental archive targets x86-64 Linux with glibc 2.35 or later. The
headless server archive also comes for arm64.
Use **Git 2.36 or later** for `git worktree list --porcelain -z`. Ubuntu
22.04 ships Git 2.34, so upgrade Git first (for example with the Ubuntu
Git maintainers' `ppa:git-core/ppa`). No compiler is needed.

Use an X11 or Wayland desktop with fonts and a working Vulkan or EGL/OpenGL
driver. The release check uses Xvfb with Mesa software rendering. Hardware
acceleration and real Wayland and X11 desktops need separate testing.
Session D-Bus and a notification service enable desktop banners.

All four programs use libc and libgcc_s. The daemon and app also use
libm. The app links libxcb, libxkbcommon and libxkbcommon-x11, even on
Wayland. For a Mesa desktop on Ubuntu, install the following packages
after configuring a current Git source.

```sh
sudo apt install bash python3 git ca-certificates libgcc-s1 libfontconfig1 \
  libfreetype6 libwayland-client0 libwayland-cursor0 libx11-xcb1 \
  libxkbcommon-x11-0 libvulkan1 mesa-vulkan-drivers libegl1 libgl1-mesa-dri \
  fonts-dejavu-core
git --version
```

The browser pane is optional. Its page helper, `chasm-webkit`, links
WebKitGTK 4.1 and GTK 3, and runs GTK 3's `broadwayd` from `/usr/bin`. It
shows pages with WebKitGTK 2.52 or later, as in Ubuntu 24.04. With an older
WebKitGTK, the pane reports that it is too old. WebKit's sandbox runs pages
under bubblewrap, which needs unprivileged user namespaces. On Ubuntu,
install `libwebkit2gtk-4.1-0` and `libgtk-3-bin` for the pane, before or
after installing Chasm.

Install the CLI for each agent provider you use. The optional file picker
requires `fd` or `fdfind` and an `fzf` with `--freeze-right`. Its
`--zoxide` mode also needs `zoxide`.

## Install

Run these commands as your regular user in a directory containing the
archive and its checksum. Substitute the version you downloaded.

```sh
archive=chasm-0.1.0-test.2-linux-x86_64.tar.gz
sha256sum -c "$archive.sha256" &&
  dest=$(mktemp -d) &&
  tar -xzf "$archive" -C "$dest" &&
  cd "$dest/chasm-linux" &&
  sha256sum -c SHA256SUMS &&
  ./install
```

The installer needs Python 3.8 or later at `/usr/bin/python3` and Bash.
Open **chasm** from the applications menu or run `~/.local/lib/chasm/chasm-app`.
Add `~/.local/bin` to your shell's PATH
if needed, then run `chasm ctl channel` to see the channel and its paths.

From a source checkout, `just install` first builds the release binaries from
a copy of the checkout, uncommitted changes included, in `chasm-install` in
its git directory. It also needs WebKitGTK 4.1 and GTK 3's development files
(`libwebkit2gtk-4.1-dev` and `libgtk-3-dev` on Ubuntu). Use
`just install --no-build` to install the binaries built last, by an install
or in `target/release`, with the page helper built for that `chasm-app`.
With [cargo-about](https://github.com/EmbarkStudios/cargo-about) 0.9.3
installed, the installation also gets `THIRD_PARTY_LICENSES`, the notices of
the crates Chasm uses. Without it, the installer warns and leaves that file
out.

Without WebKitGTK or GTK 3, Chasm installs with its page helper and the
installer names the library the helper can't load. Installing the browser
packages later enables the pane without reinstalling Chasm.

To check the browser pane without opening a window, run
`~/.local/lib/chasm/chasm-app --check-browser`. It shows a page served on
loopback with the installed helper and freezes it as a note would, or
says why it can't.

## Locations and channels

| Stable install | Contents |
| --- | --- |
| `~/.local/lib/chasm/` | App, daemon, shim, CLI, page helper, file picker, desktop resources and license notices (`LICENSE`, `THIRD_PARTY_LICENSES`) |
| `~/.local/bin/chasm` | Link to the CLI |
| `$XDG_DATA_HOME/applications/fi.zendit.chasm.desktop` | Launcher pointing at the installed app by absolute path |
| `$XDG_DATA_HOME/icons/hicolor/{32x32,48x48,64x64,128x128,256x256,512x512}/apps/fi.zendit.chasm.png` | App icon |

An unset or relative `XDG_DATA_HOME` defaults to `~/.local/share`.
Installing, upgrading and removing also refresh an existing desktop entry
cache and icon theme cache there with `update-desktop-database` and
`gtk-update-icon-cache`, when they are installed. Use the
same options and data home for installation, upgrades and removal.
The installer refuses to replace another file at any of these paths except
the icons, where it keeps the file, says so and goes on. Upgrading or
removing an installation made before the icon was PNG-only also removes its
`icons/hicolor/scalable/apps/fi.zendit.chasm.svg` link.
Keep the application directory separate from other installs. Paths must
be printable without colons, and the app path cannot contain `=`.

```sh
./install --channel preview --dest "$HOME/apps" --bin-dir "$HOME/bin"
```

This installs `~/apps/chasm-preview/`, `~/bin/chasm-preview` and a separate
**Chasm (preview)** launcher. The app and CLI read the channel from the
installation. `CHASM_CHANNEL` overrides it for the CLI and chasmd. Each channel has its own
desktop identity, `fi.zendit.chasm.preview` here: the name of its desktop
entry and icons, its Wayland app ID and X11 window class, and the
`desktop-entry` of its notifications. Stable's is `fi.zendit.chasm`.

## Daemon and sessions

The app starts a detached chasmd on demand. From a shell, use
`chasm ctl start`, `chasm ctl status`, `chasm ctl stop` and `chasm ctl restart`.
A lock allows one daemon per channel. Closing the window leaves chasmd
running. There is no systemd service or automatic crash restart. Start
chasmd again to reconnect to surviving agents and terminals. Their shims
run independently of chasmd. Logging out can end those processes and a
reboot always does. Saved session history stays on disk.

The first launcher determines chasmd's environment. Installed launches
append missing `~/.local/bin` and `~/.cargo/bin` directories to PATH.
For agents available only after shell initialization, run `chasm ctl restart`
from that shell. Managed children get the installation directory first
on PATH so they can find `chasm` and `chasm-file-picker`. Terminals use
the account's login shell unless you set `terminal.shell` in the config.

## Upgrade and remove

Run `./install` from the new distribution. It stages the whole tree and
exchanges directories atomically on filesystems that support it. Elsewhere
two renames leave a brief gap during which launches can fail. The installer
restores the previous directory if the second rename fails. If a launch
overlaps the exchange and reports that the installation changed, retry it.

Run `chasm ctl restart` to switch an already running daemon immediately. A
running app restarts itself if it can't talk to the new daemon, and otherwise
offers "New version ready · Restart" in its status bar. See `dev/compatibility.md` in
the source checkout for protocol changes and recovery.

Before uninstalling, quit the app, end any runs you no longer need and
run `chasm ctl stop`. Run `./install --uninstall` from the distribution
or `just uninstall` from source. Removal leaves processes, config and
channel data alone. Reinstall before launching new runs.

## Building and checking archives from source

On an x86-64 Linux host with rootless Podman and rustup, install the
toolchain in `rust-toolchain.toml` with the minimal profile. From a clean
checkout, give each build a unique version and increasing numeric build
sequence (for example, commit time in Unix seconds). To exercise a
same-protocol upgrade, build one revision twice.

```sh
scripts/release-linux build 0.1.0-test.1 1797198914
scripts/release-linux build 0.1.0-test.2 1797198915
scripts/release-linux check \
  target/linux-release/chasm-0.1.0-test.1-linux-x86_64.tar.gz \
  target/linux-release/chasm-0.1.0-test.2-linux-x86_64.tar.gz
```

Builds need cargo-about 0.9.3 on the host, which generates
`THIRD_PARTY_LICENSES` outside the container.
Builds use the pinned Ubuntu 22.04 base, Rust toolchain and Cargo lockfile.
The version becomes the build ID. Archive timestamps, owners and order are
fixed. System packages receive updates, so separate builds need not be
byte-identical. Each build writes the desktop archive and a headless
server archive, `chasm-VERSION-linux-x86_64-headless.tar.gz`, from the same
binaries. It also cross-compiles the arm64 server archive,
`chasm-VERSION-linux-aarch64-headless.tar.gz`, adding Rust's
`aarch64-unknown-linux-gnu` target to the toolchain. The archives, SHA-256
files and Cargo cache stay under `target/linux-release/`. Nothing is
published.

Check trusted local archives with the newer archive's `.fake-claude`
test executable alongside it. Keep this fixture out of the distribution.
The check uses a fresh compiler-free Jammy container with
networking disabled. It checks ELF dependencies, installs both builds,
restarts the daemon with a live agent and terminal, reopens the app under
Xvfb, reads history and uninstalls. The older archive may predate the
page helper. Each installation with a helper runs
`chasm-app --check-browser`, which must show the page if the container's
WebKitGTK is 2.52 or later and otherwise report it too old. A moved app
must run only the helper beside it. A second Jammy container, without
WebKitGTK and GTK 3, installs and upgrades to the newer archive, checks
the installer's advice and refuses a damaged helper. A third container,
Ubuntu 24.04, installs the newer archive and must show and freeze the
page, installed and moved. Networking is disabled in all three, and the
container's `/proc` paths are unmasked so WebKit's sandbox can mount its
own. This is separate from the merge gate.

Check the arm64 server archive on an arm64 Linux machine with Podman:

```sh
scripts/release-linux check-arm64 0.1.0-test.2 \
  target/linux-release/chasm-0.1.0-test.2-linux-aarch64-headless.tar.gz
```

It installs the archive in an arm64 Ubuntu 22.04 container with networking
disabled, starts chasmd, talks to it through `chasm bridge` and runs a
terminal. An x86-64 machine can run it once `qemu-aarch64-static` is
registered in `binfmt_misc` with the `F` flag.

The upgrade check tests reopening from disk. For the in-app restart path,
also run `scripts/nextest -p chasm-app restart_after_linux_tree_replacement` on Linux.

The archive contains one `chasm-linux/` directory with this guide as
`README.md`, `SHA256SUMS` and executable `scripts/install-linux` as `install`,
alongside the app icons `assets/icon/chasm-32.png` to `chasm-512.png`
(`scripts/render-icon` writes them from `chasm-mac.png`),
the license notices
`scripts/bundle-files --notices` lists (`LICENSE` and the
`THIRD_PARTY_LICENSES` that `scripts/third-party-licenses` generates), the
executable files
listed by `scripts/bundle-files target/release` using their basenames
and `chasm-webkit`, the helper that `chasm-app --print-webkit-helper` names.
The installer checks that the four binaries run with `--version` and
report the same build ID, and checks the picker's Bash syntax. It refuses
a helper whose SHA-256 differs from the one `chasm-app` was built with. The
helper must also report that build ID, unless it can't start because a
shared library is missing. chasm-app runs only the helper beside it, except when it runs from
the Cargo profile directory that built it.
Run `scripts/test-linux-install` on Linux for ownership and rollback tests.
`scripts/nextest -p chasm --test cli_claude -E 'test(linux_install)'` exercises the desktop entry
with a windowless probe, a real daemon, a terminal and a fake agent.
