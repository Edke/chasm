# Releasing and self-update

Chasm updates itself from GitHub releases on `raine/chasm`
(`crates/chasm-update`). When a `vX.Y.Z` tag is pushed, one GitHub workflow
per platform builds it and `.github/workflows/release.yml` signs the
manifest and publishes. The macOS app is normally built, signed and notarized
on a Mac beforehand, and otherwise on GitHub. This page covers the one-time
setup, cutting a release, what the workflow does, what a release contains, and
how to test the updater against a local feed.

## One-time setup

The workflow runs only once `raine/chasm` is public (free macOS runners), and
needs a release key and seven secrets.

### The release key

Every release's `manifest.json` is signed with a minisign key whose public
half is compiled into Chasm (`chasm_update::verify::RELEASE_PUBLIC_KEY`).
While that is `None`, every build refuses to install updates ("this Chasm has
no release signing key") and `chasm-release` refuses to sign a release
without `--test-key`.

The release key's ID is `DECE366A407FFB4B`. Its secret half is the
Bitwarden secure note "chasm release manifest signing key (minisign)" and the
`CHASM_MANIFEST_KEY` secret. To replace it:

1. Generate the key pair in a private directory:

   ```sh
   dir="$(mktemp -d)"
   cargo run -p chasm-release -- keygen "$dir"
   ```

   It prints the public key and writes `chasm-release.key` (the unencrypted
   secret key) and `chasm-release.pub`.
2. Set `RELEASE_PUBLIC_KEY` in `crates/chasm-update/src/verify.rs` to
   `Some("<the printed public key>")` and commit it. Only builds made after
   this commit can update themselves.
3. Keep `chasm-release.key` in Bitwarden and add it as the
   `CHASM_MANIFEST_KEY` secret (below). Then delete `$dir`. Never commit the
   secret key.

`verify::RELEASE_CODESIGN_REQUIREMENT` names Chasm's Developer ID team,
YG824X87Y2, the team of the certificate below.

### The release environment and its secrets

The jobs that sign run in the GitHub environment `release`, which holds the
secrets. Create it and allow deployments from `main` (for dry runs) and
tags matching `v*`:

```sh
gh api -X PUT repos/raine/chasm/environments/release
```

Then add the secrets to the environment (`gh secret set NAME --env release
--repo raine/chasm`, which reads the value from stdin):

| Secret | Value |
| --- | --- |
| `APPLE_DEVELOPER_ID_CERT_BASE64` | The "Developer ID Application: Zendit Oy (YG824X87Y2)" certificate and its private key, exported from Keychain Access as a `.p12`, base64 (`base64 -i cert.p12`) |
| `APPLE_DEVELOPER_ID_CERT_PASSWORD` | The `.p12` export password |
| `ASC_KEY_ID` | The App Store Connect API key's ID |
| `ASC_ISSUER_ID` | The API key's issuer ID |
| `ASC_KEY_P8` | The API key, the contents of `AuthKey_<ID>.p8` |
| `CHASM_MANIFEST_KEY` | The contents of `chasm-release.key` |
| `RELEASE_TOKEN` | GitHub token with Contents read and write access to `raine/homebrew-chasm` |

The Apple values are the ones aven's release uses. The first job of
`release-macos.yml` fails, naming the secret, when any of them is missing,
those `release.yml` uses included. Only a `vX.Y.Z` tag needs
`CHASM_MANIFEST_KEY` and `RELEASE_TOKEN`.

`release.yml` runs at the tag it publishes, so the `v*` rule covers it too.

### The Mac that signs

`just release-macos-build` takes the same two Apple credentials from the
keychain of the Mac it runs on:

- The "Developer ID Application: Zendit Oy (YG824X87Y2)" certificate with its
  private key. macOS may ask the first time whether `codesign` may use the
  key: choose Always Allow.
- The App Store Connect API key, saved once as the notary profile
  `chasm-notary` in the login keychain. Without `--keychain` it would go to one
  that can't be read while the screen is locked:

  ```sh
  xcrun notarytool store-credentials chasm-notary \
    --keychain ~/Library/Keychains/login.keychain-db \
    --key AuthKey_<ID>.p8 --key-id <ID> --issuer <ISSUER_ID>
  ```

These check both:

```sh
scripts/sign-macos-release --check && scripts/notarize-macos-release --check
```

## Versions

Every crate inherits the workspace version in the root `Cargo.toml`. A source
build reports `X.Y.Z+<hash>`. A release build is made with `CHASM_RELEASE=1`
and `CHASM_BUILD_ID=X.Y.Z` (`scripts/package` and `scripts/release-linux`
read both), and reports exactly `X.Y.Z`. `CHASM_BUILD_SEQ` orders builds, and
an update needs both a higher version and a higher build sequence than the
running build. The workflow uses the release commit's time for every build.

Every distribution carries `LICENSE` and `THIRD_PARTY_LICENSES`, the
notices of the crates Chasm ships. `scripts/third-party-licenses` generates
the latter with cargo-about 0.9.3 into `target/third-party-licenses/` when a
distribution is assembled; it isn't committed. A release build fails without
cargo-about, and the workflow installs that version. Other builds warn and
leave the file out.

Release builds never enable the `update-test` feature: it lets environment
variables replace the trust roots. The workflow fails if a shipped binary
contains that feature's code.

## Cutting a release

Agents keep merging into `main`, and pushing it, while a release's checks
run, so cut a release in a detached checkout of the commit whose notes were
reviewed and publish it by its tag alone. Commits that land on `main`
meanwhile, locally or on GitHub, wait for the next release:

```sh
git worktree add --detach ../chasm__worktrees/release-vX.Y.Z COMMIT
cd ../chasm__worktrees/release-vX.Y.Z
```

There, run `scripts/update-model-prices` and commit what it changes: the
prices the usage page uses until chasmd has fetched newer ones.

Then write the `## Unreleased` section of `CHANGELOG.md` from the commits
since the last tag (`git log vX.Y.Z..HEAD`), reading their `Changelog:`
trailers, and commit it. Feature commits don't touch the changelog (see
`AGENTS.md`). Entries are one bullet per change, on one source line, starting
with `New:`, `UX:`, `Perf:`, `Fix:`, `Changed:` or `Breaking:`; the app and
`chasm changelog` show them. Push the commit to a branch of its own,
`git push origin HEAD:refs/heads/release-vX.Y.Z`, and follow CI with
`scripts/release-checks start "$(git rev-parse HEAD)"` (see
[Checks before tagging](#checks-before-tagging)). Fixes for failures in tests
go on top, in the same checkout, pushed to the same branch. Once it passes:

```sh
just release X.Y.Z
```

This checks that the checkout is on `main` or detached and clean, that
`X.Y.Z` is newer than the latest `vX.Y.Z` tag, that Unreleased has entries
and that `scripts/release-checks status` passes the checked-out commit.
Otherwise it changes nothing. It sets the workspace version, renames
`## Unreleased` to `## vX.Y.Z (YYYY-MM-DD)` under a new empty Unreleased,
commits "release vX.Y.Z" and tags `vX.Y.Z`. It builds and pushes nothing.

Then build, sign and notarize the macOS app in the same checkout, on a Mac with
Apple silicon that [has the credentials](#the-mac-that-signs):

```sh
just release-macos-build vX.Y.Z
```

The release then needs no macOS runner, which GitHub may take long to give or
not give at all (see [The macOS build](#the-macos-build)). Skip it to have
runners build and sign the app.

Publishing is pushing the tag, the command `just release` prints:

```sh
git push origin vX.Y.Z
```

The tag starts a run for each platform, which builds whatever commit the tag
points at, so what moves `main` meanwhile can't change the release. Once
the release is published, not before, merge it into `main` in the main checkout
and push that, then delete the release branch and remove the release checkout:

```sh
git merge -m "release vX.Y.Z" vX.Y.Z && git push origin main
git push origin --delete release-vX.Y.Z
git worktree remove ../chasm__worktrees/release-vX.Y.Z
```

On a `main` checkout nothing else is merging into, `just release` prints
`git push --atomic origin main vX.Y.Z` instead.

To be woken when one of `release-macos.yml`, `release-linux.yml` and
`release-windows.yml` fails, or all have passed:

```sh
chasm agent ci watch --tag vX.Y.Z --success
```

When one fails for a transient reason (a job never got a runner, notarization
timed out), retry it at once, whatever the others are doing:

```sh
gh run rerun RUN --failed
```

Nothing else is needed: publication starts by itself once all three have
succeeded. For any other failure, fix it and
[cut the same version again](#cutting-an-unpublished-version-again).

Each platform that succeeds starts a run of `release.yml`. While another
platform isn't done, that run ends green without publishing, and its summary
says what it waits for. If the run that publishes fails, rerun its failed
jobs the same way, or start it again:

```sh
gh workflow run release.yml --ref vX.Y.Z
```

Both are safe at any time. A publication that stopped halfway starts over
from its draft, and a published release is left alone. If only `update-tap`
fails, the release is already public: fix the tap or token and rerun that
job.

### Cutting an unpublished version again

A version is used up only once it is published. Until then nobody has it, so
fix what failed and release the same version, not the next one. This must say
`release not found` or `true` (a draft, which publication replaces):

```sh
gh release view vX.Y.Z --json isDraft --jq .isDraft
```

If it says `false`, the version is public: leave its tag alone and release the
next one. Otherwise go back to the commit before the release commit, in the
release checkout, and commit the fix there:

```sh
git switch --detach vX.Y.Z^
```

Push it to the release branch and wait for
[its checks](#checks-before-tagging), as before the first cut. They include the
Linux release build, but not the Windows one: after a failure there, try it with
`gh workflow run release-windows.yml --ref release-vX.Y.Z`. Then remove the old
tag, on GitHub too, as `just release` and `just release-macos-build` refuse a
tag that exists there:

```sh
git tag -d vX.Y.Z
git push origin :refs/tags/vX.Y.Z
```

Continue from `just release X.Y.Z` above. The macOS app has to be built again,
since the release commit is a new one.

### Checks before tagging

CI on the pushed commit and a trial build of the Linux release gate the tag.
The push to `release-vX.Y.Z` starts both. The trial runs `release-linux.yml` as
the tag would, with version X.Y.Z, so it also checks the upgrade from the
latest release. It takes about 45 minutes and publishes nothing. Hosted runners can take a while to
start, macOS ones especially, so once the commit is pushed, follow it from the
release checkout, which must be clean and stay on that commit:

```sh
scripts/release-checks start "$(git rev-parse HEAD)"
```

It follows CI, runs the local equivalents of its jobs when they are called
for, and ends with a verdict: pass, fail, or wait when a job has to be rerun
on GitHub first. It goes on in the background if the terminal closes. Run it
again to watch, or to continue after a restart of the Mac. `status SHA` (with
`--json` for scripts) shows the verdict and the reason for each job, and
`stop SHA` ends the local checks. It only reads from GitHub.

`CHECKS` in `scripts/release-checks` lists CI's jobs and the commands that
stand in for each, and `TRIAL_JOBS` the trial's. A job added to or renamed in
`ci.yml`, or renamed in `release-linux.yml`, needs the same change there; until
then there is no verdict.

- **On the Linux worker**, the equivalents of the Linux jobs start with CI.
- **On the Mac**, a macOS job's equivalent starts once the job has waited two
  minutes for a runner. GitHub starts a macOS job within a minute when it has
  capacity, and otherwise after 5 or 10 minutes or not at all. A failing test
  gets the three tries it gets in CI. The Mac's
  global Git config can hide files and set an identity CI lacks, so these
  checks run with `GIT_CONFIG_GLOBAL=/dev/null`.

On a `release-v*` branch the desktop app's job runs on GetMac, a paid service
with 100 free minutes a month, of which a run takes about 20. Once they are
used up the job waits in the queue, and the Mac's equivalent stands in as
above. GetMac's machines can't open a video encoder, so the job leaves out
`playback::tests` of `chasm-device-capture`; the nightly run on `main` and the
Mac's equivalent have them.

Starting a local check doesn't mean its result counts. A local pass of the
same commands on the same commit stands in only for a hosted job that never
ran: GitHub cancelled it for want of a runner, or it has waited in the queue
for more than 15 minutes. If the job gets a runner after all, its own result
decides. For the desktop app, the Linux worker's checks must have passed too,
as their `clippy-darwin` covers the job's lint step.

A local pass doesn't override a job that ran and failed, even one that fails
later. Read the job's log first. CI tries a failing test three times, so a
test that fails the job is not transient, even if it passes elsewhere on the
same commit: don't rerun the job, but reproduce the failure at once and fix it.
If it doesn't reproduce as it is, imitate what the runner lacks, such as speed
or a fast network. Rerun a job, once, with `gh run rerun RUN --failed`, only
when something other than a test failed in passing, such as a download. If its rerun gets no runner, the failure
stands. The ubuntu shell fixtures, the Windows workspace and the trial Linux
release have no local equivalent; wait for them.

A local result is worth nothing if the checkout moved or had uncommitted
changes while the check ran, or if the check was interrupted. `start` runs
such a check again. It repeats a failed one only with `--retry-local`.

### The macOS build

`scripts/macos-release-build prepare vX.Y.Z`, which `just
release-macos-build` runs, makes what `release-macos.yml` would otherwise make
on two runners: the signed and notarized app and its debug symbols, packed as
release assets with their checksums. It uses the same scripts and makes the
same checks of the packed app as the workflow. It needs the Xcode with the
Metal toolchain that is selected on the Mac, `cargo-about` 0.9.3,
[the credentials](#the-mac-that-signs), which it checks before it builds, and
`gh` signed in with write access to the repository. The checkout must be clean
and at the tag before and after the build.

It compiles everything with the toolchain's own cargo. A wrapper such as mbx
would take crates from a cache that every checkout on the Mac writes to.

It uploads the assets to the `macos-builds` prerelease, in one file named by its
SHA-256, and makes the tag again at the same commit with a
`macos-build-sha256:` line in its message. The workflow reads that line and
accepts only a file with that checksum. A tag already on GitHub is refused,
since its run has started.

- To try it without uploading or changing the tag, add `--no-upload`. It still
  signs and notarizes.
- To have runners build and sign after all, before the tag is pushed, make the tag
  again without the line: `git tag -f -a vX.Y.Z -m "chasm X.Y.Z" vX.Y.Z^{}`.
- `git push` must send the tag as `prepare` left it. Making it again by hand
  loses the line, and runners then build and sign.

A file in `macos-builds` is needed only until its release is published.

### Dry runs and test tags

```sh
gh workflow run release.yml --ref main
```

builds, signs and notarizes every platform and writes the manifest without
publishing. It builds the workspace version and dates `## Unreleased` in its
copy of the changelog. All of it is one run, so all of it is the same commit
even when `main` moves, but a platform can only be retried once the others
are done. `gh workflow run release-linux.yml --ref main` tries one platform
alone.

A tag with a `-` (`v0.3.0-rc.1`, whose `0.3.0` must be the workspace version)
goes through the separate platform runs as a release does, and stops before
publishing. It can name a macOS build too. A dry run on a branch has no tag,
so a runner builds the app.

Download the assets with `gh run download RUN -n release-assets`, where RUN
is the run of `release.yml`. These runs never use `CHASM_MANIFEST_KEY`: they
sign the manifest with `--test-key` and a key `chasm-release keygen` makes
for the run, whose public key the "Write and sign the manifest" step prints.
Give it as `CHASM_UPDATE_PUBKEY` to an `update-test` build to install the
assets.

## What the workflows do

`scripts/release-version` runs first on every platform. It checks that the
tag is `v` plus the workspace version, and for a `vX.Y.Z` tag that the
changelog has the dated `## vX.Y.Z (YYYY-MM-DD)` heading and that Chasm has a
release key compiled in. The version and `CHASM_BUILD_SEQ` come from the
commit alone, so every platform gets the same.

**`release-macos.yml`**

1. **preflight** (`release` environment) checks the secrets and reads the
   checksum of the macOS build from the tag's message.
2. **build** has no secrets. With a checksum it runs on ubuntu-latest, fetches
   [the signed build](#the-macos-build) and hands it to `release.yml`; **sign**
   is then skipped. Without one it runs on macos-15
   (arm64) and makes it with `scripts/macos-release-build build`:
   `scripts/package --no-symbols` as a release build, signed ad hoc, packed
   with the binaries' dSYMs and `chasm-release`.
3. **sign** (`release` environment) compiles nothing. It signs with
   `scripts/sign-macos-release`, notarizes and staples with
   `scripts/notarize-macos-release`, and packs `Chasm.app` with bsdtar
   (`scripts/macos-release-build pack`). Then
   it checks that the archive holds only `Chasm.app`'s directories and
   regular files, that the extracted copy passes
   `scripts/verify-macos-release --notarized`, and that the archive passes
   `chasm-release verify-archive`: the updater's extractor and the checks it
   makes before installing (Info.plist, the release code signing
   requirement, each binary's `--version`).

**`release-linux.yml`** (ubuntu-22.04, no secrets) runs `scripts/release-linux
build` in the pinned Ubuntu 22.04 container. It builds the desktop archive and,
from the same binaries, the headless server archive
(`chasm-X.Y.Z-linux-x86_64-headless.tar.gz`: `chasm`, `chasmd` and
`chasm-shim`), which the app installs on remote servers. It checks that each
binary in both prints `NAME X.Y.Z` for `--version` and lacks the `update-test`
feature, and runs `chasm-release verify-archive` on both (extraction,
`SHA256SUMS`, `--version`; `--headless` also refuses an archive with
`chasm-app`). The container also cross-compiles the arm64 server archive,
`chasm-X.Y.Z-linux-aarch64-headless.tar.gz`. The app has no arm64 Linux build.
When an earlier release exists, `scripts/release-linux check` upgrades its Linux
archive to the new one with live sessions. It also hands `release.yml` its build of `chasm-release`.

Its **check-arm64** job (ubuntu-22.04-arm, no secrets) runs `scripts/release-linux
check-arm64` on the arm64 archive in an arm64 Ubuntu 22.04 container: the files
and `--version`, the libraries and glibc the binaries need, and an installed
chasmd that answers `chasm bridge` and runs a terminal. Publication waits for
it. To run it on an x86-64 machine, see
[linux-install.md](linux-install.md#building-and-checking-archives-from-source).

**`release-windows.yml`** (windows-2025, no secrets) runs `python
scripts/release-windows.py`. It checks that `chasm-app.exe` is a GUI program
and the other three are console programs, and all four versions with the
updater's extractor, then tests installation and removal under Windows
PowerShell. The archive is covered by the signed manifest. The executables
have no Authenticode signature.

Each ends with **start-publication**, which starts `release.yml` at the tag.
It may start workflows, so it has no secrets and checks nothing out.

**`release.yml`**

1. **gate** decides with `scripts/release-publication gate` whether every
   platform's run has succeeded. It has no secrets.
2. **release** (`release` environment) compiles nothing. It asks the gate
   again, downloads the platforms' artifacts, checks the exact set of files
   and their checksums, and writes and signs `manifest.json` with
   `chasm-release` and `CHASM_MANIFEST_KEY`. Then it adds the version-less
   copies of the platform archives and their checksums. It creates the
   GitHub release `vX.Y.Z` as a draft, with the changelog section as its
   notes, compares what GitHub stored with what it signed, and publishes it,
   marked latest unless a newer release exists. A draft keeps
   `releases/latest` from pointing at a release without its manifest. Only
   one release job runs at a time in the repository; others queue.
3. **update-tap** runs after publication and pushes the latest stable
   macOS archive's version and SHA-256 digest to `raine/homebrew-chasm`.
   Dry runs and prerelease tags skip this job.

### How publication is gated

GitHub reruns nothing in a run that is still going, which is why each
platform has a run of its own.

`release.yml` runs at the tag because `workflow_dispatch` uses the workflow
file and scripts of the ref it is given. The tagged commit therefore decides
how it is published. `workflow_run` would do the waiting itself, but always
runs the default branch's workflow, which may have moved on. `GITHUB_TOKEN`
may start a workflow only through `workflow_dispatch` and
`repository_dispatch`.

Every platform starts `release.yml` unconditionally. If each looked first
whether the others were done, two finishing together could each see the other
unfinished. The run that starts it is itself still ending, so the gate gives
runs that only have `start-publication` left up to five minutes.

For each platform the gate takes the newest run and requires this
repository, the platform's workflow file, a push of this tag, this exact
commit, and success in the latest attempt. The tag must still point at the
commit. Artifacts are the newest of their name in that run, must match the
digest GitHub recorded and hold exactly the expected files. The script
downloads them itself because `actions/download-artifact` takes the highest
ID for the newest, and IDs don't follow upload time.

What happens otherwise:

| Situation | Result |
| --- | --- |
| A platform is building, failed or was cancelled | Green run, nothing published. The platform's success starts it again |
| Two platforms finish together | Both runs may pass the gate. Their release jobs run one after the other, and the second finds the release published |
| A platform is rerun after publication | Nothing changes: its artifacts are ignored |
| A publication stopped with a draft left | The next one deletes the draft, if GitHub Actions made it, and starts over. It refuses a person's draft |
| The published release lacks assets or has others | Fails. A published release is never changed |
| The tag moved or a platform has no run for this tag and commit | Fails |

`scripts/test-release-publication` tests all this against a stand-in `gh`. CI
runs it and `scripts/test-release-checks`, but `just check` and the merge gate
don't: run them by hand after changing the release scripts or workflows.

### macOS signing

Release bundles are signed with "Developer ID Application: Zendit Oy
(YG824X87Y2)", the hardened runtime and a secure timestamp. Every
executable in `Contents/MacOS` gets its own identifier,
`fi.zendit.chasm.NAME`, as `scripts/assemble-bundle` gives it, and the
bundle gets `fi.zendit.chasm`. The script `chasm-file-picker` keeps its
signature in extended attributes.

The executables have no entitlements. The browser pane's WKWebView runs
pages, including their JIT, in WebKit's own processes. It always denies
camera and microphone access. Chasm loads no libraries outside the system's
and its own, and sends no Apple Events itself.

To test the scripts without the certificate, build a bundle and sign it with
a local identity (`scripts/signing-identity` creates "chasm local signing"):

```sh
out="$(mktemp -d)"
CHASM_RELEASE=1 CHASM_BUILD_ID=0.2.0 CHASM_SIGNING_IDENTITY=- \
  scripts/package --no-symbols --out "$out"
scripts/sign-macos-release --identity "chasm local signing" "$out/Chasm.app"
```

That signs and verifies with `--any-identity`, which skips the Developer ID,
team and timestamp checks. Notarization needs the real certificate.

## Release assets

A release `vX.Y.Z` has these assets:

| File | Contents |
| --- | --- |
| `chasm-X.Y.Z-macos-aarch64.tar.gz` | `Chasm.app/` at the root, signed, notarized and stapled |
| `chasm-X.Y.Z-macos-aarch64-dsym.tar.gz` | The macOS binaries' debug symbols (`NAME.dSYM`), to symbolicate crash reports |
| `chasm-X.Y.Z-linux-x86_64.tar.gz` | `chasm-linux/` from `scripts/release-linux` |
| `chasm-X.Y.Z-linux-x86_64-debug.tar.gz` | Split debug symbols (`NAME.debug`) for the Linux x86-64 binaries, to symbolicate crash reports |
| `chasm-X.Y.Z-linux-x86_64-headless.tar.gz`, `chasm-X.Y.Z-linux-aarch64-headless.tar.gz` | `chasm-linux/` with only the server: `chasm`, `chasmd` and `chasm-shim` |
| `chasm-X.Y.Z-linux-aarch64-headless-debug.tar.gz` | Split debug symbols (`NAME.debug`) for the Linux arm64 server binaries, to symbolicate crash reports |
| `chasm-X.Y.Z-windows-x86_64.tar.gz` | `chasm-windows/` with the app, CLI, daemon, shim, version marker and licenses |
| `chasm-macos-aarch64.tar.gz`, `chasm-linux-x86_64.tar.gz`, `chasm-linux-x86_64-headless.tar.gz`, `chasm-linux-aarch64-headless.tar.gz`, `chasm-windows-x86_64.tar.gz` | Copies for `releases/latest/download/NAME`. The manifest and the updater use only the versioned names |
| `*.sha256` | Each archive's checksum, in `shasum -a 256` format, naming the file beside it |
| `CHANGELOG.md` | The repository's changelog at the tag |
| `manifest.json`, `manifest.json.sig` | From `chasm-release manifest` |

The macOS archive is made with the system `tar` (bsdtar):

```sh
COPYFILE_DISABLE=1 /usr/bin/tar -czf chasm-X.Y.Z-macos-aarch64.tar.gz -C <dir> Chasm.app
```

`chasm-file-picker`'s signature lives in `com.apple.cs.*` extended
attributes. bsdtar stores them as PAX records, and the updater restores
exactly those. `COPYFILE_DISABLE=1` keeps AppleDouble `._` files out.
bsdtar restores extended attributes on extraction only as root or with
`--xattrs`. Without them the bundle's signature fails ("code object is
not signed at all"). Release archives contain only directories and regular
files: the updater refuses links and devices.

`chasm-release manifest DIR --version X.Y.Z --build-seq N --key FILE`, in a
directory holding the archives and `CHANGELOG.md`, writes `manifest.json`
and `manifest.json.sig`. The manifest holds the version, build sequence,
the date from the changelog heading, the protocol, and each archive's and
the changelog's name, size and SHA-256. The tool checks the changelog's
format and refuses a key other than the compiled-in release key unless
given `--test-key`.

`chasm-release verify-archive ARCHIVE --version X.Y.Z --build-seq N` checks
an archive for the platform it runs on as the updater would before
installing it. `--codesign-requirement REQ` replaces the release
requirement, to check a bundle signed with a local identity.

## Trust model

The manifest's minisign signature protects against tampering with release
assets after publishing and with the download path. It doesn't protect
against someone who can run the release workflow, since the key is a secret
of that workflow's environment. On macOS the staged bundle must also satisfy
the Developer ID requirement, so the release key alone can't install an
arbitrary bundle. The workflows' jobs that compile code have no secrets, and
those with secrets run only system tools, the repository's scripts and
`chasm-release`. A Mac that builds and signs does both as one user, so code
that the build runs could reach the keychain.

A macOS build made and signed before the tag was pushed is trusted because the tag's
message has its checksum: replacing the uploaded file fails the run, and
choosing another takes the right to push a `v*` tag, which is enough to
release anything. Nothing shows that such a build came from the tagged
commit, and the workflow, which has no Mac then, doesn't check its Apple
signature again. So the Mac that makes it is trusted as much as the repository.

## How clients find releases

The updater reads `https://github.com/raine/chasm/releases/latest/download/manifest.json`
only for the latest version, then fetches every file pinned to that tag
(`releases/download/vX.Y.Z/…`). It verifies the signature before parsing
the manifest, and each file's size and SHA-256 before using it. A missing
latest manifest means no release yet. State lives in the channel's data
directory under `update/` (`state.json`, `update.lock`, `downloads/`).

On macOS only a stable-channel `Chasm.app` in a writable directory updates
itself. The release is extracted next to it, checked (Info.plist, code
signature, each binary's `--version`), and swapped in with
`renamex_np(RENAME_SWAP)`. The previous bundle waits in
`.chasm-update-previous/` until the new build next runs. On Linux the
release's own `install` reinstalls the tree with the options recorded in
`.chasm-channel` and `.chasm-links`. Then the new build's `chasm ctl upgrade`
replaces chasmd. Shims keep running.

## Testing against a local feed

Build with the test feature and a release identity:

```sh
CHASM_RELEASE=1 CHASM_BUILD_ID=0.2.1 CHASM_BUILD_SEQ=<n> \
  cargo build --release -p chasm -p chasm-daemon -p chasm-shim -p chasm-device-shim \
  --features chasm/update-test
```

Lay a feed out as GitHub does (`latest/download/manifest.json` and
`download/vX.Y.Z/<files>`), sign it with a key from `chasm-release keygen`
and `--test-key`, and point the build at it:

```sh
CHASM_UPDATE_FEED=http://127.0.0.1:8000  # or file:///path; plain http only on loopback
CHASM_UPDATE_PUBKEY=<public key line>
CHASM_UPDATE_CODESIGN_REQUIREMENT='identifier "fi.zendit.chasm"'  # macOS, for locally signed bundles
```

`CHASM_UPDATE_FEED` works in every build, since the signature still applies.
The other two only work with `update-test`. Use a throwaway `CHASM_CHANNEL`
and bundle path, never the installed Chasm. An installed app obeys
`CHASM_CHANNEL` only under dev control (`CHASM_DEV_CONTROL=1` in a build with
the `dev-control` feature).

`crates/chasm-update/tests/update.rs` does this in-process with a loopback
server, stub executables and temporary installations. `just update-test`
does it end to end with packaged releases: it installs 0.2.0 on a throwaway
channel, updates it to 0.2.1 through the offscreen app and through `chasm
update`, and checks chasmd's handover, live sessions and the relaunch
(`--help`).
