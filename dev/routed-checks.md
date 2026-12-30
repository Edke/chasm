# Routed checks

`just check`, `just check-all`, `just check-app` and `just check-pkg` use
the installed `rroute` client. On macOS, direct calls of `scripts/nextest`,
`scripts/clippy` and `scripts/clippy-darwin` route too, from any directory
of their checkout, with the same arguments, output and exit code. So do
`just clippy` and `just test`, which call them. On Linux, in CI and inside a
route they run in place. The routes live in `rroute.toml`.

With a worker configured, no check falls back to the Mac:

| What happens | Checks and tests | Merge gate |
| --- | --- | --- |
| The worker is busy | Waits, saying so, for up to 30 minutes (`CHASM_ROUTE_WAIT_S`, in seconds), then fails | The same |
| The connection breaks | Runs again there, twice at most, then fails | The same |
| The worker is off or runs Windows (changed SSH host key) | Fails with `NOT CHECKED` and the reason | Skips the checks and merges |
| Sync, SSH or setup error, missing pinned tools (exit 78), checkout outside the mirror root | Fails with the reason | Blocks the merge |
| A check fails | Its exit code | Blocks the merge |

A run without a result exits 125. nextest's exit 4 (no tests ran) is passed
on: macOS-only tests don't exist on the worker. `RROUTE=0` runs a check on
this machine; agents set it only when the user asks. `RROUTE=1` requires a
worker.

The worker is `RROUTE_HOST`, or the `cachy-remote` SSH alias, and
`RROUTE_WAKE_RELAY` or the `wake-relay` alias wakes it. Set either variable to
an empty value to disable its default. Without a worker, as on other people's
machines and in CI, checks run locally. A machine whose rroute has reached a
worker before (`~/.cache/rroute-client`) but finds no alias, or that has the
alias but no `rroute` client, is broken: checks fail there and say what is
missing.

Some work stays on the Mac because it edits the checkout, and compiles there:
`scripts/clippy --fix`, and tests with `CHASM_BLESS` set, even to an empty
value. To rewrite golden files on the worker instead, run
`scripts/bless PACKAGE...`, which copies the packages' `tests/` directories
back. Clippy ignores `CHASM_BLESS`.

Run doctests with
`scripts/route-check exec --exclude history -- cargo test --doc -p PACKAGE`.
`just check-ci` never routes: it is CI's own entry point. Neither do
builds of binaries the Mac needs, such as `just install`, `just dev-app`
and the benchmark, soak, upgrade and update tests.

`just check`, `just check-all`, and `scripts/post-merge-platform` also
type-check the workspace for Windows on the worker. To run that alone:
`scripts/route-check exec --exclude history -- scripts/check-windows --locked`.

On the worker, rustc checks each crate on eight threads, an unstable feature
that CI and releases don't use; see `scripts/lib/frontend-threads.sh`. If
rustc crashes or hangs in a check there, run it once without: empty
`frontend_threads` in that checkout first.

Commands from one checkout take turns on the worker, so clippy waits while
that checkout's tests run there.

### The merge gate

The gate runs one checkle group, picked by what the branch changes:

| Changes | Group |
| --- | --- |
| Only GPUI crates (`scripts/lib/gpui-packages`) | `gate-app`: the read-only checks, and the GPUI crates' lints, `check-app-plain` and changed-crate tests |
| Nothing that a GPUI crate depends on or that both halves share | `gate-check`: the read-only checks, default-member `clippy` and changed-crate `test` |
| Anything else | `gate`: `gate-check` and the GPUI crates' lints, `check-app-plain` and changed-crate tests at once |

Both `test` and `test-app` in the gate run tests only for the crates the
branch changes (or every crate in that group after a workspace-wide change).
Lints still compile all crates in the selected group, so API and type breaks in
unchanged dependents fail before merge, while a runtime or behaviour regression
in an unchanged dependent crate (including `chasm-app` after a core or lower
GPUI crate change) is caught later by CI or `just check-all` / `just check-app`.
`check-app-plain` runs `cargo check -p chasm-app --bins` without test-support
features to catch test helpers leaking into the shipped binary. When no
manifest, script, `LICENSE` or binary entry point changes, the gate also skips
the manifest-only checks (`no-gpui`, `shared-features`, `bundle-files`).

For merges into `main` on the Linux worker (`gate-check`, `gate-app` and
`gate`, including merge trains), `clippy-darwin`, `clippy-darwin-app`,
`check-windows`, `windows-cc` and `check-app-plain` leave the gate and run
after the merge via `scripts/post-merge-platform` (`platform-post-merge`),
coalescing rapid merges into one check on `cachy` and reporting failures to
the `Coordinator` session (and
`<git-common-dir>/platform-check/last-failure.log`). A macOS-only or
Windows-only compile or lint error, or a `test-support` helper leaking into
the shipped `chasm-app` binary, can therefore sit on `main` briefly until that
post-merge run catches it. On a Mac, the local Objective-C `clang` check still
runs in the gate, local non-worker `gate` and `gate-app` still include
`check-app-plain`, and explicit `just check`, `just check-all` and
`just check-app` still run the complete platform checks (`remote-check`,
`remote-check-all`, `remote-app`).

A merge into another branch than `main` skips the lints for macOS and the
type check for Windows. That branch's own merge into `main` runs them on
everything it brings.

A test that fails is tried twice more. If it then passes, the gate goes on and
adds it to `flaky-tests.tsv` in the repository's Git directory. `just flaky`
shows how often each test was retried. A successful merge doesn't show the
gate's output, so this list is where flaky tests come to light.

Each passed gate adds the seconds of its compiling steps, and how busy the
worker was, to `gate-times.tsv` in the same directory.

The gate clears `CHASM_BLESS` so checks always compare fixtures. When a branch
needs checks, it probes the worker and, if that fails to connect, calls
`rroute machine wake` once and waits up to one minute. Without a configured
worker, or after `rroute disable`, it runs the checks locally. Other checks
still need `RROUTE=0` for that.

If the worker can't be reached, the gate says why, skips the checks and lets
the merge through. CI checks `main` when it is pushed.

chasm stops a hook after `worktree.hook_timeout` (10 minutes by default),
waiting included, and doesn't merge then.

Checkle logs are written to `target/check-logs/` in the client checkout,
including on remote check failures.

## Offscreen UI batches

Run `just ui` on macOS with Vision and Xcode's Swift available. This opt-in
command forces one Linux route even if `RROUTE=0`. It never retries locally.
The worker needs the demo tools (including zsh and ImageMagick), fonts, a
working headless WGPU adapter and, for `browser`, WebKitGTK 4.1 with GTK 3's
`broadwayd`. It builds once, then takes a per-user GPU lock
for up to 180 seconds of waiting. Each scenario gets a fresh frozen, paused
showcase with 150 seconds for startup, actions and fixture scanning. Cleanup
has a separate 60-second command deadline.

```sh
just ui --scenario showcase
just ui --repeat 10
python3 scripts/ui_test.py
```

By default all scenarios run in filename order. Repeat accepts 1 through 10
passes and stops on failure. Look under the printed `target/ui-runs/<id>/`
for per-pass PNGs, `worker.json` (step seconds and hashes) and `results.json`
(client timings and final status). Timings include nested steps. Only trust
captures after the command succeeds, including the local Vision scan.
Keep them private. See [UI testing](ui.md#offscreen-regression-tests-on-cachy)
for scenario coverage and differences from macOS.

Each invocation occupies one rroute command slot during the remote job,
including the GPU wait. A long repeat can block another checkout. The
message `no free command slot: slot wait expired` means the worker never
launched the suite. Allow other checks to finish. The worker's
`RROUTE_SLOT_WAIT` defaults to 600 seconds; setting it on the Mac has no
effect. Change the worker's job limit with
`RROUTE_HOST=cachy-remote rroute machine slots COUNT`. The
separate `GPU lock timed out` happens after both builds. A failed
scenario stops the batch at that case. Check the last printed step and
the failed entries in `worker.json` if pulled. A top-level
`"failure": "publish"` means the worker failed to publish the report
and captures together, even if all cases passed. A missing report alone
cannot distinguish a prelaunch failure from a broken connection.

On cancellation or lost transport, rroute can kill the entire worker job
before cleanup runs. Run `just ui --scenario terminal` in the **same
checkout** once the route is free. After building and acquiring the GPU
lock, the worker calls `scripts/demo-app down` for interrupted fixtures
and clears private `target/ui-runs/.staging` before starting a fresh case.
Recovery can fail if ownership cannot be verified. Preserve that state
for diagnosis. Don't remove shared locks or stop another checkout's jobs.
Completed run directories remain on both sides. A failed or interrupted
client run may have partial files even when the worker finished.

Add a module such as `scripts/ui_scenarios/navigation.py` with a lowercase
name starting with a letter. Select it with `just ui --scenario navigation`.
No registration is needed. See `showcase.py` for the six standard scenes.

```python
def run(ui):
    with ui.step("open history"):
        ui.demo("click-id", "history")
        ui.wait_id("history-close")
        ui.check("visible=false" in ui.demo("front"), "expected a hidden frame")
        ui.shot("history")
```

`ui.demo(command, *args)` supplies the state, returns stripped stdout and
fails on nonzero exit or timeout. Use hidden demo-app controls only.
`ui.wait_id(target)` uses the three-second painted target check and
returns its `Bounds` in points. `ui.shot(name, until=check)` captures
again until `check(image)` holds and returns the decoded image, whose
`at(x, y)` reads a point's colour for `ui.near(colour, expected)`.
`ui.check(condition, message)` fails the case on false. Keep step names and
messages free of private data. Take at least one native 1360×860-point
capture per case with `ui.shot(name)` using unique lowercase names without
extensions. The suite handles scanning and teardown.

## Routed demos

A routed demo runs `scripts/demo-app` on the Linux worker, so the Mac
builds nothing. Use it for behaviour checks. It takes the same scenarios
and stories as a local demo, such as the default lab or `--scenario agents
--story three`, and runs hidden, headless and isolated in the same way.

```sh
state=$(mktemp -d)/demo
scripts/demo-app up --control --state "$state"
scripts/demo-app front --state "$state" --size 1360x860
scripts/demo-app click-id --state "$state" history
scripts/demo-app keys --state "$state" escape
scripts/demo-app trigger --state "$state" done
scripts/demo-app shot --state "$state" "$state.png"
scripts/demo-app down --state "$state"
```

On macOS, `up --control --state DIR` and `up --headless --state DIR` route to
the Linux worker by default (as do `--remote` and `RROUTE=1`). Pass `--local`
(or `RROUTE=0`) to run on the Mac instead. On the Mac, `DIR` holds only
`routed.env`, a handle naming the worker and the fixture there,
`/tmp/chasm-routed-<id>/fixture`. Every command given the same `--state DIR`
runs on the worker. `shot` writes its PNG on the Mac, and `paste`, `drop` and
`pick` copy their files to the worker. `scan` looks for the worker user's strings in
the fixture there, and reads `SHOTS_DIR` with Vision on the Mac, looking for
the Mac user's. `up` builds on the worker and returns once the app is ready
(local `up --control --state DIR` also detaches and returns once ready). The
demo keeps running until `down --state DIR`, which removes the fixture and its
processes on the worker and then `DIR`.

Each command holds an rroute slot only while it runs, so an idle demo
doesn't block other checks. A demo still uses worker memory, so bring it
down when you're done. `scripts/demo-app reap` also reaps this
checkout's routed demos. On the worker, `reap` from any checkout removes
routed demos whose checkout mirror rroute has deleted.

`up` never falls back from a configured worker to the Mac. It waits for a
busy worker as checks do, and fails with `NOT STARTED` and the reason when
the worker can't be reached. `--local` or `RROUTE=0` runs the demo on the
Mac; agents use them for that only when the user asks. On a machine without
a worker, default routing and `--remote` run the demo there and say so, and
`RROUTE=1` fails.

Two tests cover this, and no other check runs them. After changing
`scripts/demo-app` or what it calls, run `scripts/test-demo-routed` on the
Mac: it drives a routed demo and checks that nothing of it stays on the
worker. `scripts/test-demo-lifecycle` runs real demos on Linux and checks
that interrupted and stale ones are cleaned up. From the Mac, run it with
`scripts/route-check exec --exclude history -- scripts/test-demo-lifecycle`.

Linux key bindings differ: press `ctrl` where macOS has `cmd`; the
prefix is `ctrl-f` on both. `front --visible` is refused
on Linux. Names of files you paste, drop or pick must be distinct and free
of spaces.

Use a local Mac demo (`--local`) instead for:

- macOS-only features, such as the memory breakdown, Quick Look posters
  and AppKit windows, menus and focus.
- `shoot`, which captures and scans the showcase's scenes in one run on
  the Mac.
- Pixel-level review and screenshots shared with the user (native 2×,
  omit `--scale`). Linux fonts and spacing differ.

A Mac demo has its own clipboard: copy and paste work inside it, but it can't
check copying to or from other apps. Pages in the browser pane, and programs
such as `pbcopy` run in a demo's terminal, still use the user's clipboard, so
don't copy or paste with those.

On macOS, local demo builds share `<git-common-dir>/chasm-demo-target` across
worktrees (unless `CARGO_TARGET_DIR` is set) and hold one shared `flock` lock
over building and staging so concurrent worktrees take turns without
overwriting each other's binaries. Switching worktrees (or recovering from an
incomplete build) cleans workspace and path-dependency artifacts while keeping
compiled third-party crates shared, so a demo never links another worktree's
crates; `--no-build` checks that the shared target was last built from the
current worktree.

## Temporary checkouts

The worker mirrors a checkout at its absolute path. For a merge preview or
other throwaway checkout, start in a checkout that already routes to Linux
and create a sibling under the same parent.

```sh
root=$(git rev-parse --show-toplevel)
scratch=$(mktemp -d "$(dirname "$root")/chasm-check.XXXXXXXX")
git worktree add --detach "$scratch" HEAD
```

Apply the changes you want to test in that worktree. When the result must
come from Linux, use `(cd "$scratch" && RROUTE=1 just check)` so a routing
failure is visible. After saving any results and discarding any temporary
edits, remove the worktree with `git worktree remove "$scratch"`.

The same placement rule applies to a temporary clone. A plain `mktemp -d`
usually puts it outside the worker's mirror root, where checks fail.
Ordinary test fixtures and logs can still
use the system temporary directory.

## Linux worker setup

Install client and worker builds from the same rroute revision, including
named routes and their replay policy. Follow rroute's machine setup
instructions for the mirror root, SSH, mbx and its Cargo shim, slots, cache,
and optional idle timer. Worker setup needs Rustup and a C toolchain.
Install Bash, Python 3.11 or newer, jq, just, curl, clang, llvm-ar and
[Bun](https://bun.sh) 1.5 or newer on the worker, and link `bun` from
`~/.local/bin`, which routed commands have on PATH.
Install fd and fzf to exercise the file-picker tests.

Run these commands from the client checkout after configuring the worker.

```sh
scripts/route-check machine status
RROUTE=1 scripts/route-check exec --exclude history -- scripts/install-worker-tools
RROUTE=1 just check
```

`just install-worker-tools` runs the same provisioner from a Chasm checkout
on the worker. It installs the Rust version in `rust-toolchain.toml` with
Clippy, rustfmt and the Darwin target. It installs the pinned checkle,
cargo-nextest, cargo-machete and shellcheck in
`~/.local/share/chasm/check-tools/`. Each set of pins has its own directory.
Routed checks select that directory while keeping the worker's mbx Cargo
shim first. Rerun provisioning when the Chasm tool pins change.

Before handing an existing legacy mirror path to rroute, stop legacy
checks for the checkout and verify that the mirror and its registry entry
belong to Chasm. Clean its mbx state and retire both the legacy mirror and
its registry entry before the first rroute run at that path. Use the
rroute idle timer once legacy checks have drained and the legacy timer
has been disabled.
