// `up`, outside the demo's isolated environment: builds, claims a channel
// for the fixture, stages the binaries and starts the rest (inner.ts) in
// that environment.
import { randomBytes } from "node:crypto";
import {
  accessSync, closeSync, constants, lstatSync, mkdirSync, openSync, readFileSync, rmSync, statSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { build, lockBuild, targetDirs, verifyTargets } from "./build";
import { CHASM_BINS, OWNER_FILE, reap, STAGE_MARK, teardown } from "./cleanup";
import { chdir, demoApp, env, linux, root, self, uid } from "./env";
import { dataRoot, home, isDirectory, isEmpty, isFile, isolation, linuxFixtureCommand, load, physical } from "./fixture";
import type { Options } from "./options";
import { die, exit, say, write } from "./output";
import { capture, exec, holdLock, must, output, passedOn, releaseLock, run, start } from "./proc";
import { endOnQuit, onExit, pause, SHELL_STATUSES, trap } from "./signals";
import { basename, dirname, values } from "./text";

/** The channel of fixture `dir`: named after its directory, with the path's
 * checksum telling apart fixtures with the same name. */
async function channelOf(dir: string): Promise<string> {
  const name = basename(dir).toLowerCase().replace(/[^a-z0-9]/g, "").slice(0, 30);
  const sum = await output(["cksum"], { stdin: dir });
  return `demo-${name}-${sum.split(" ")[0]}`;
}

function isExecutable(path: string): boolean {
  try {
    accessSync(path, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/** Copies the binaries into fixture `fixture`'s bin for `channel`, so
 * nothing the demo runs or records names this checkout's path (which holds
 * the user's home). On Linux, bin links to the copies, which are where
 * demo_linux.py says. A clone where the file system can; replaced by a
 * rename, so a running copy is left alone. */
async function stage(fixture: string, channel: string, { headless, binaries }: Options): Promise<void> {
  const dirs = binaries ? undefined : await targetDirs();
  const coreDir = binaries || dirs!.coreBin;
  const appDir = binaries || dirs!.appBin;
  const bin = `${fixture}/bin`;
  const dir = linux ? `/var/tmp/chasm-${channel}` : bin;
  mkdirSync(bin, { recursive: true });
  if (!linux) writeFileSync(`${bin}/${STAGE_MARK}`, `${channel}\n`);
  const link = async (name: string) => {
    if (linux) await must(["ln", "-sfn", `${dir}/${name}`, `${bin}/${name}`]);
  };
  for (const name of [...CHASM_BINS, "chasm"]) {
    if (linux && headless && name === "chasm-app") continue;
    const built = name === "chasm-app" ? appDir : coreDir;
    const [from, copy] = [`${built}/${name}`, `${dir}/.${name}.new`];
    if (!isExecutable(from)) {
      if (linux) die(`missing ${from}`);
      continue;
    }
    if (linux) await must(["cp", "--reflink=auto", from, copy]);
    else if ((await run(["cp", "-c", from, copy], { stderr: "null" })) !== 0) await must(["cp", from, copy]);
    await must(["mv", "-f", copy, `${dir}/${name}`]);
    await link(name);
  }
  // Like an installation, the staged app runs only the page helper beside
  // it. A build without WebKitGTK has none, so none from an earlier build
  // stays. Only the app where it was built finds the helper built with it.
  if (linux && !headless) {
    // Beside given binaries, whose build may be gone.
    const beside = `${appDir}/chasm-webkit`;
    const helper = binaries ? { status: isExecutable(beside) ? 0 : 1, out: beside } :
      await capture([`${appDir}/chasm-app`, "--print-webkit-helper"], { stderr: "null" });
    if (helper.status === 0) {
      await must(["cp", "--reflink=auto", helper.out, `${dir}/.chasm-webkit.new`]);
      await must(["mv", "-f", `${dir}/.chasm-webkit.new`, `${dir}/chasm-webkit`]);
      await link("chasm-webkit");
    } else {
      await must(["rm", "-f", `${dir}/chasm-webkit`, `${bin}/chasm-webkit`]);
    }
  }
}

/** Lets fixture `fixture`'s fontconfig, and the app's, which reads the same
 * configuration, see the user's own fonts and font settings on Linux, so
 * screenshots use the fonts the user picked. Only fonts reach the fixture:
 * its config names the user's font directories and fontconfig files. */
function hostFonts(fixture: string): void {
  const dir = `${fixture}/home/.config/fontconfig`;
  const data = env.XDG_DATA_HOME || `${home()}/.local/share`;
  const config = env.XDG_CONFIG_HOME || `${home()}/.config`;
  mkdirSync(dir, { recursive: true });
  writeFileSync(`${dir}/fonts.conf`, `<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <dir>${data}/fonts</dir>
  <dir>${home()}/.fonts</dir>
  <include ignore_missing="yes">${config}/fontconfig/conf.d</include>
  <include ignore_missing="yes">${config}/fontconfig/fonts.conf</include>
</fontconfig>
`);
}

/** Where a routed demo's launcher writes its log: beside the fixture, in a
 * directory only this user can reach. */
function routedLog(state: string): string {
  const base = dirname(state);
  if (!/^\/tmp\/chasm-routed-[0-9a-f]{16}$/.test(base) || basename(state) !== "fixture") {
    die("--detach needs --state /tmp/chasm-routed-ID/fixture");
  }
  const mask = process.umask(0o077);
  mkdirSync(base, { recursive: true });
  process.umask(mask);
  const info = statSync(base);
  if (info.uid !== uid || lstatSync(base).isSymbolicLink() || (info.mode & 0o7777) !== 0o700) {
    die(`${base} is not a private directory`);
  }
  return `${base}/up.log`;
}

/** Creates a log in the first temporary directory that takes it. */
function temporaryLog(): { log: string; fd: number } {
  for (const dir of [env.TMPDIR, env.TEMP, env.TMP, "/tmp", "/var/tmp", "/usr/tmp", "."]) {
    if (!dir) continue;
    const log = join(dir, `chasm-demo-up-${randomBytes(6).toString("hex")}`);
    try {
      return { log, fd: openSync(log, "wx", 0o600) };
    } catch {
      // The next may do.
    }
  }
  return die("no usable temporary directory for the log");
}

/** Starts the rest of this up in a session of its own so it outlives the
 * caller (and on the worker, frees the rroute command slot), then prints
 * its output once the app is ready (with --headless, once it is set up)
 * and ends the script. */
async function detach({ detach, control, given, state, binaries }: Options, lockHeld: boolean): Promise<never> {
  const kept = detach ? routedLog(state) : undefined;
  const mine = ["--detach", "--remote", "--local", "--foreground", "--no-build"];
  const args = [...given.filter((arg) => !mine.includes(arg)), "--local", "--foreground", "--no-build"];
  const { log, fd } = kept ? { log: kept, fd: openSync(kept, "w") } : temporaryLog();
  if (!kept) onExit(() => rmSync(log, { force: true }));
  trap({ SIGINT: 130 });
  endOnQuit();
  const childEnv = lockHeld && !binaries ? { ...env, CHASM_DEMO_LOCK_HELD: "1" } : undefined;
  const job = start([demoApp, ...args], fd, { session: true, unlocked: true, env: childEnv });
  closeSync(fd);
  let status = 0;
  try {
    const deadline = Date.now() + 180_000;
    for (;;) {
      const ended = job.ended();
      if (ended) {
        // A controlled app runs until down.
        status = passedOn(ended) || (control ? 1 : 0);
        break;
      }
      if (control && readFileSync(log).includes("chasm-app: ready")) break;
      if (Date.now() > deadline) {
        say("the demo didn't start within 180s");
        status = 1;
        break;
      }
      await pause(200);
    }
  } catch (error) {
    if (!job.ended()) {
      try {
        process.kill(-job.pid, "SIGTERM");
      } catch {
        // It has just ended.
      }
    }
    throw error;
  }
  write(1, readFileSync(log));
  exit(status);
}

/** Claims a channel for the empty `fixture` on macOS. */
async function claim(fixture: string, { scenario, state, binaries }: Options): Promise<void> {
  const channel = await channelOf(fixture);
  const coreDir = binaries || (await targetDirs()).coreBin;
  // Checked before exporting it, so the cleanup leaves the other alone.
  const status = await run([`${coreDir}/chasm`, "ctl", "status"], {
    env: { ...env, CHASM_CHANNEL: channel }, stdout: "null", stderr: "null",
  });
  if (status === 0) die(`channel ${channel} is in use`);
  env.CHASM_CHANNEL = channel;
  // Its paths show in the app; the home's would name the user.
  if (scenario !== "lab" && `${fixture}/`.startsWith(`${home()}/`)) {
    die(`--state ${state}: the ${scenario} scenario needs a directory outside ${home()}, e.g. under /tmp`);
  }
  // For reap, outside the fixture's own home.
  mkdirSync(`${dataRoot()}/${channel}`, { recursive: true });
  writeFileSync(`${dataRoot()}/${channel}/${OWNER_FILE}`, `root=${root}\nfixture=${fixture}\n`);
}

export async function up(options: Options): Promise<void> {
  const { headless, control, state } = options;
  const shown = !headless && !control;
  // An app without --control is a normal one, on the user's screen.
  if (shown) await must([`${root}/scripts/agent-visible-guard`, "run the app without --control or --headless"]);
  let fixture = "";
  if (linux) {
    if (shown) die("Linux requires --headless or --control");
    if (isDirectory(state)) fixture = physical(state);
  }
  if (options.detach && env.RROUTE_SIDE !== "remote") die("--detach is a routed up's own");
  if (options.binaries) {
    options.binaries = physical(options.binaries);
    if (!isExecutable(`${options.binaries}/chasmd`)) die(`no chasmd in ${options.binaries}`);
  } else {
    // Whatever demos of gone worktrees left behind.
    await reap({ dryRun: false, leaving: "" }, fixture);
  }

  // On macOS, hold one shared lock over build() and stage() together so two
  // worktrees don't build at once or overwrite each other's binaries before
  // they are staged.
  const takeBuildLock = !linux && !options.binaries && !env.CHASM_DEMO_LOCK_HELD;
  if (takeBuildLock) await lockBuild();

  if (options.build) {
    // Controlled, with offscreen shots (`shot`); otherwise as `just dev-app`
    // builds it.
    await build(headless ? undefined : ["-p", "chasm-app", ...(control ? ["--features", "demo-capture"] : [])]);
  } else if (!linux && !options.binaries) {
    await verifyTargets({ headless });
  }
  if (options.detach || (!options.foreground && control && state)) await detach(options, takeBuildLock);

  // Agents' records hold their environment.
  process.umask(0o077);
  if (state) {
    mkdirSync(state, { recursive: true });
    fixture = physical(state);
  } else {
    fixture = physical(await output(["mktemp", "-d", `${env.TMPDIR || "/tmp"}/chasm-demo.XXXXXX`]));
    onExit(linux
      ? async () => void (await run(["rmdir", fixture], { stderr: "null" }))
      : async () => void (await teardown(fixture, false)));
    trap(SHELL_STATUSES);
  }
  const ready = `${fixture}/demo.env`;
  if (linux) {
    holdLock(fixture);
    env.CHASM_CHANNEL = await output(
      linuxFixtureCommand("prepare", fixture, String(headless && state !== ""), String(process.pid)),
    );
    onExit(async () => {
      releaseLock();
      if (!isFile(ready)) await teardown(fixture, false);
    });
    chdir(fixture);
    if (isFile(ready)) options.scenario = values(readFileSync(ready, "utf8"), "scenario");
  } else if (isFile(ready)) {
    await load(fixture, options);
    options.scenario = values(readFileSync(ready, "utf8"), "scenario") || "lab";
  } else if (isEmpty(fixture)) {
    await claim(fixture, options);
  } else {
    die(`${fixture} is neither empty nor a finished demo fixture`);
  }
  await stage(fixture, env.CHASM_CHANNEL!, options);
  if (takeBuildLock) releaseLock();
  mkdirSync(`${fixture}/home`, { recursive: true });
  mkdirSync(`${fixture}/tmp`, { recursive: true });
  if (linux) hostFonts(fixture);
  const inner = [
    // Bun would cache its translation of the code in the fixture's home.
    "env", "-i", ...isolation(fixture), "BUN_RUNTIME_TRANSPILER_CACHE_PATH=0",
    ...self("__inner", "--state", fixture, "--scenario", options.scenario),
    ...(headless ? ["--headless"] : []),
    ...(control ? ["--control"] : []),
    ...(options.paused ? ["--paused"] : []),
    ...(state ? [] : ["--hold"]),
    ...(options.clock ? ["--clock", options.clock] : []),
    ...(options.story ? ["--story", options.story] : []),
  ];
  if (linux) await exec(inner);
  exit(await run(inner));
}
