import {
  existsSync, mkdirSync, readdirSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync,
} from "node:fs";
import { resolve } from "node:path";
import { env, linux, root, type Env } from "./env";
import { die, exit } from "./output";
import { acquireLock, capture, must, mustAll, run, runAllStatuses } from "./proc";

export interface TargetDirs {
  /** Base target directory (and shared build lock directory on macOS). */
  base: string;
  /** Core binaries' target dir and output dir. */
  coreTarget: string;
  coreBin: string;
  /** `chasm-app`'s target dir and output dir. */
  appTarget: string;
  appBin: string;
}

interface TargetState {
  version: 1;
  /** Physical path of the worktree that last completed a build here, or null
   * while a build is in progress or after a failed/interrupted build. */
  root: string | null;
  /** Names of local (`source == null`) packages present when this target was
   * last prepared or built, so crates removed in another worktree are still
   * cleaned. */
  packages: string[];
}

const STATE_FILE = ".demo-worktree.json";

let cachedCommonDir: string | null | undefined;

async function gitCommonDir(): Promise<string | null> {
  if (cachedCommonDir !== undefined) return cachedCommonDir;
  const { status, out } = await capture(["git", "-C", root, "rev-parse", "--path-format=absolute", "--git-common-dir"], {
    stderr: "null",
  });
  cachedCommonDir = status === 0 && out ? out : null;
  return cachedCommonDir;
}

/** Canonical path used to identify a worktree across symlinks (e.g. `/tmp` vs
 * `/private/tmp`). */
export function worktreeKey(dir: string = root): string {
  try {
    return realpathSync(dir);
  } catch {
    return resolve(dir);
  }
}

function readTargetState(targetDir: string): TargetState | undefined {
  try {
    const parsed = JSON.parse(readFileSync(`${targetDir}/${STATE_FILE}`, "utf8")) as Partial<TargetState>;
    if (
      parsed.version !== 1
      || (parsed.root !== null && typeof parsed.root !== "string")
      || !Array.isArray(parsed.packages)
      || !parsed.packages.every((p) => typeof p === "string")
    ) {
      return undefined;
    }
    return { version: 1, root: parsed.root, packages: parsed.packages };
  } catch {
    return undefined;
  }
}

function writeTargetState(targetDir: string, state: TargetState): void {
  mkdirSync(targetDir, { recursive: true });
  const tmp = `${targetDir}/.${STATE_FILE}.${process.pid}.tmp`;
  writeFileSync(tmp, `${JSON.stringify(state)}\n`);
  renameSync(tmp, `${targetDir}/${STATE_FILE}`);
}

function sortedUnique(items: Iterable<string>): string[] {
  return [...new Set(items)].sort();
}

/** Removes local-crate artifacts and top-level outputs from `targetDir/debug`
 * while preserving compiled third-party crates under `debug/build/<crate>`.
 * Cargo hashes workspace crates by workspace-relative path and checks freshness
 * by mtime, so reusing a shared target across worktrees without clearing local
 * crates can link another worktree's older/newer rlibs or build scripts. */
function cleanLocalArtifacts(targetDir: string, packages: string[]): void {
  const debugDir = `${targetDir}/debug`;
  if (!existsSync(debugDir)) return;
  // Legacy Cargo layout (`deps/` and `.fingerprint/` with hashed filenames):
  // wipe `debug/` completely rather than guessing hashed artifact names.
  if (existsSync(`${debugDir}/.fingerprint`) || existsSync(`${debugDir}/deps`)) {
    rmSync(debugDir, { recursive: true, force: true });
    return;
  }
  const buildDir = `${debugDir}/build`;
  for (const pkg of packages) {
    rmSync(`${buildDir}/${pkg}`, { recursive: true, force: true });
  }
  rmSync(`${debugDir}/incremental`, { recursive: true, force: true });
  for (const entry of readdirSync(debugDir)) {
    if (
      entry === "build"
      || entry === "examples"
      || entry === "incremental"
      || entry.startsWith(".cargo-")
      || entry.startsWith(".mbx-")
    ) {
      continue;
    }
    rmSync(`${debugDir}/${entry}`, { recursive: true, force: true });
  }
}

/** Prepares a shared macOS `targetDir` before `cargo build` (caller must hold
 * the shared build lock). Preserves third-party crates across worktrees while
 * guaranteeing every local crate is rebuilt from `owner`. */
export function prepareTarget(targetDir: string, owner: string, localPkgs: string[]): void {
  const current = sortedUnique(localPkgs);
  const state = readTargetState(targetDir);
  if (!state) {
    // Untracked target dir: wipe `debug/` under the lock so no unknown
    // artifacts remain.
    rmSync(`${targetDir}/debug`, { recursive: true, force: true });
    writeTargetState(targetDir, { version: 1, root: null, packages: current });
    return;
  }
  if (state.root === owner) {
    const merged = sortedUnique([...state.packages, ...current]);
    if (merged.length !== state.packages.length) {
      writeTargetState(targetDir, { version: 1, root: owner, packages: merged });
    }
    return;
  }
  const toClean = sortedUnique([...state.packages, ...current]);
  // Mark dirty before deleting or invoking Cargo so an interrupted build
  // forces a clean on the next run too.
  writeTargetState(targetDir, { version: 1, root: null, packages: toClean });
  cleanLocalArtifacts(targetDir, toClean);
}

/** Records that `targetDir` finished building cleanly for `owner`. */
export function markTargetBuilt(targetDir: string, owner: string, localPkgs: string[]): void {
  writeTargetState(targetDir, { version: 1, root: owner, packages: sortedUnique(localPkgs) });
}

/** Verifies that a shared macOS `targetDir` was last built cleanly from
 * `owner`, so `--no-build` cannot silently stage another worktree's binaries. */
export function verifyTargetOwner(targetDir: string, owner: string = worktreeKey()): void {
  const state = readTargetState(targetDir);
  if (state?.root === owner) return;
  const actual = state?.root ? `from ${state.root}` : "from an incomplete or untracked build";
  die(`${targetDir} was last built ${actual}, not ${owner}; rerun without --no-build`);
}

/** Verifies the macOS target directories `stage()` will read from. */
export async function verifyTargets({ headless }: { headless: boolean }): Promise<void> {
  if (linux) return;
  const { coreTarget, appTarget } = await targetDirs();
  const owner = worktreeKey();
  verifyTargetOwner(coreTarget, owner);
  if (!headless) verifyTargetOwner(appTarget, owner);
}

/** Names of all local (workspace and path-patched) packages in this checkout. */
async function localPackages(options: { env: Env }): Promise<string[]> {
  const { status, out } = await capture(
    ["cargo", "metadata", "--manifest-path", `${root}/Cargo.toml`, "--format-version", "1"],
    options,
  );
  if (status !== 0) die("cargo metadata failed");
  const meta = JSON.parse(out) as { packages?: Array<{ name?: string; source?: string | null }> };
  const names: string[] = [];
  for (const pkg of meta.packages ?? []) {
    if (pkg.source === null && pkg.name) names.push(pkg.name);
  }
  return sortedUnique(names);
}

/** Where `build` places the core binaries (shared with `scripts/nextest` on
 * Linux) and `chasm-app` (its own target dir so both build in parallel).
 * On macOS, worktrees share `<git-common-dir>/chasm-demo-target` unless
 * `CARGO_TARGET_DIR` is explicitly set. */
export async function targetDirs(): Promise<TargetDirs> {
  let base: string;
  if (linux) {
    base = `${root}/target`;
  } else if (env.CARGO_TARGET_DIR) {
    base = resolve(env.CARGO_TARGET_DIR);
  } else {
    const common = await gitCommonDir();
    base = common ? `${common}/chasm-demo-target` : `${root}/target`;
  }
  const coreTarget = `${base}/test`;
  const appTarget = `${base}/demo-app`;
  return {
    base,
    coreTarget,
    coreBin: `${coreTarget}/debug`,
    appTarget,
    appBin: `${appTarget}/debug`,
  };
}

/** Acquires the shared macOS build lock so two worktrees don't build into or
 * stage from the shared target directory at the same time. */
export async function lockBuild(): Promise<void> {
  if (linux) return;
  const { base } = await targetDirs();
  mkdirSync(base, { recursive: true });
  await acquireLock(base, `waiting for another demo build to finish (${base})`);
}

/** Environment matching `scripts/nextest` and `scripts/clippy` so demo builds
 * hit the shared cache and don't rebuild every binary on an app-only edit. */
function buildEnv(): Env {
  const vars: Env = { ...env };
  if (!vars.CHASM_BUILD_ID) vars.CHASM_BUILD_ID = "check";
  if (!vars.CHASM_BUILD_SEQ) vars.CHASM_BUILD_SEQ = "1";
  if (linux) {
    vars.PATH = `${root}/scripts/lib/bin:${vars.PATH ?? ""}`;
    vars.PKG_CONFIG = "chasm-pkg-config";
  }
  if (env.RROUTE_SIDE === "remote") {
    vars.RUSTC_BOOTSTRAP = "1";
    if (!/(?:^|\s)-Zthreads=/.test(vars.RUSTFLAGS ?? "")) {
      vars.RUSTFLAGS = vars.RUSTFLAGS ? `${vars.RUSTFLAGS} -Zthreads=8` : "-Zthreads=8";
    }
  }
  return vars;
}

/** Builds the binaries a demo runs, and the app with `app` as Cargo's
 * arguments. Two builds in parallel: one with chasm-app would unify the GPUI
 * graph's dependency features into chasmd's. Core binaries build with the
 * test profile and `chasm-check-features` in `<base>/test`. */
export async function build(app?: string[]): Promise<void> {
  const { coreTarget, appTarget } = await targetDirs();
  const cargo = ["cargo", "build", "--manifest-path", `${root}/Cargo.toml`];
  const packages = ["chasm-check-features", "chasm", "chasm-daemon", "chasm-shim", "chasm-fake"];
  if (!linux) packages.push("chasm-device-shim");
  const core = [
    ...cargo, "--profile", "test", "--target-dir", coreTarget,
    ...packages.flatMap((name) => ["-p", name]),
  ];
  const options = { env: buildEnv() };
  if (linux) {
    if (!app) return must(core, options);
    const appBuild = [...cargo, "--target-dir", appTarget, ...app];
    await mustAll([[core, options], [appBuild, options]]);
    return;
  }

  const owner = worktreeKey();
  const locals = await localPackages(options);
  prepareTarget(coreTarget, owner, locals);
  if (!app) {
    const status = await run(core, options);
    if (status !== 0) exit(status);
    markTargetBuilt(coreTarget, owner, locals);
    return;
  }
  prepareTarget(appTarget, owner, locals);
  const appBuild = [...cargo, "--target-dir", appTarget, ...app];
  const [coreStatus = 1, appStatus = 1] = await runAllStatuses([[core, options], [appBuild, options]]);
  if (coreStatus === 0) markTargetBuilt(coreTarget, owner, locals);
  if (appStatus === 0) markTargetBuilt(appTarget, owner, locals);
  const failed = coreStatus || appStatus;
  if (failed !== 0) exit(failed);
}
