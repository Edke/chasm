import { expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { markTargetBuilt, prepareTarget, targetDirs, verifyTargetOwner } from "../build";
import { env, linux, root } from "../env";
import { Exit } from "../output";
import { capture, captureBytes, pipeline, run, runFor } from "../proc";

/** Prints the signals a program starts with ignored. */
const IGNORED = ["perl", "-e", `print join " ", grep { ($SIG{$_} // "") eq "IGNORE" } qw(HUP INT PIPE QUIT TERM USR1 XFSZ)`];

test("a child gets a shell's statuses", async () => {
  expect(await run(["bash", "-c", "exit 3"])).toBe(3);
  expect(await run(["bash", "-c", "kill -TERM $$"])).toBe(143);
  expect(await run(["no-such-command"], { stderr: "null" })).toBe(127);
  expect(await run(["/no/such/file"], { stderr: "null" })).toBe(127);
  expect(await run(["/etc/passwd"], { stderr: "null" })).toBe(126);
});

test("a capture drops the newlines at its end", async () => {
  expect(await capture(["printf", "a\\n\\nb\\n\\n\\n"])).toEqual({ status: 0, out: "a\n\nb" });
});

test("children start with no signal ignored", async () => {
  expect(await capture(IGNORED)).toEqual({ status: 0, out: "" });
});

test("a deadline kills the child", async () => {
  expect(await runFor(0.1, ["sleep", "30"])).toBeUndefined();
  expect(await runFor(30, ["true"])).toEqual({ status: 0, signal: null });
});

test("a pipeline fails with its last failure", async () => {
  const shell = (script: string): [string[]] => [["bash", "-c", script]];
  expect(await pipeline(shell("exit 2"), shell("cat"))).toBe(2);
  expect(await pipeline(shell("exit 2"), shell("cat >/dev/null; exit 3"))).toBe(3);
  expect(await pipeline(shell("yes"), shell("head -c 1 >/dev/null"))).toBe(141);
});

test("a fed descriptor is a pipe holding all the data", async () => {
  const data = Buffer.alloc(300_000, "x");
  const { status, bytes } = await captureBytes(
    ["bash", "-c", "[[ -p /dev/fd/4 ]] && cat /dev/fd/4"], { feed: { fd: 4, data } },
  );
  expect([status, bytes.length]).toEqual([0, data.length]);
});

test("exec keeps the pid, the lock and the environment, and resets signals", async () => {
  const script = `echo $$ $GIVEN; [[ -d /dev/fd/9 || -d /proc/self/fd/9 ]] && echo locked; "$@"`;
  const child = Bun.spawn(
    [process.execPath, join(import.meta.dir, "exec.ts"), import.meta.dir, "bash", "-c", script, "bash", ...IGNORED],
    { stdout: "pipe", stderr: "inherit" },
  );
  const out = await new Response(child.stdout).text();
  expect(out).toBe(`${child.pid} given\nlocked\n`);
});

test("the lock is held whatever descriptors are open", async () => {
  for (const open of ["{3..6}", "{3..8}", "{3..9}"]) {
    const script = `for fd in ${open}; do eval "exec $fd</dev/null"; done; exec "$@"`;
    const child = Bun.spawn([
      "bash", "-c", script, "bash", process.execPath, join(import.meta.dir, "exec.ts"), import.meta.dir,
      "bash", "-c", "[[ -d /dev/fd/9 || -d /proc/self/fd/9 ]] && echo locked",
    ], { stdout: "pipe", stderr: "inherit" });
    expect([open, await new Response(child.stdout).text()]).toEqual([open, "locked\n"]);
  }
});

test("acquireLock waits with a message and recovers when the holder is SIGKILLed", async () => {
  const dir = mkdtempSync(join(tmpdir(), "demo-lock."));
  const lockHelper = `
    import { acquireLock } from ${JSON.stringify(join(import.meta.dir, "../proc.ts"))};
    await acquireLock(process.argv[1]!, "waiting for lock");
    console.log("acquired");
    if (process.argv[2] === "hold") await Bun.sleep(60_000);
  `;
  const holder = Bun.spawn([process.execPath, "-e", lockHelper, dir, "hold"], {
    stdout: "pipe", stderr: "pipe",
  });
  let waiter: Bun.Subprocess<"ignore", "pipe", "pipe"> | undefined;
  try {
    const reader = holder.stdout.getReader();
    const first = await reader.read();
    expect(Buffer.from(first.value ?? []).toString()).toContain("acquired");

    waiter = Bun.spawn([process.execPath, "-e", lockHelper, dir, "once"], {
      stdout: "pipe", stderr: "pipe",
    });
    await Bun.sleep(250);
    // Still blocked while holder is alive.
    expect(waiter.exitCode).toBeNull();

    // SIGKILL the holder: kernel releases the flock, waiter acquires it.
    holder.kill("SIGKILL");
    await holder.exited;

    expect(await waiter.exited).toBe(0);
    expect(await new Response(waiter.stdout).text()).toBe("acquired\n");
    expect(await new Response(waiter.stderr).text()).toBe("demo-app: waiting for lock\n");
  } finally {
    holder.kill("SIGKILL");
    waiter?.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
});

test("targetDirs shares git-common-dir on macOS and respects CARGO_TARGET_DIR", async () => {
  const saved = env.CARGO_TARGET_DIR;
  try {
    delete env.CARGO_TARGET_DIR;
    const defaultDirs = await targetDirs();
    if (linux) {
      expect(defaultDirs.base).toBe(`${root}/target`);
    } else {
      const common = (await capture(["git", "-C", root, "rev-parse", "--path-format=absolute", "--git-common-dir"])).out;
      expect(defaultDirs.base).toBe(`${common}/chasm-demo-target`);
      expect(defaultDirs.coreBin).toBe(`${common}/chasm-demo-target/test/debug`);
      expect(defaultDirs.appBin).toBe(`${common}/chasm-demo-target/demo-app/debug`);
    }

    env.CARGO_TARGET_DIR = "/tmp/custom-demo-target";
    const customDirs = await targetDirs();
    if (linux) {
      expect(customDirs.base).toBe(`${root}/target`);
    } else {
      expect(customDirs.base).toBe("/tmp/custom-demo-target");
      expect(customDirs.coreBin).toBe("/tmp/custom-demo-target/test/debug");
      expect(customDirs.appBin).toBe("/tmp/custom-demo-target/demo-app/debug");
    }
  } finally {
    if (saved === undefined) delete env.CARGO_TARGET_DIR;
    else env.CARGO_TARGET_DIR = saved;
  }
});

function populateTarget(targetDir: string, crates: string[]): void {
  const debug = join(targetDir, "debug");
  for (const name of crates) {
    mkdirSync(join(debug, "build", name, "hash1"), { recursive: true });
    writeFileSync(join(debug, "build", name, "hash1", "out"), name);
  }
  mkdirSync(join(debug, "incremental", "chasm-1"), { recursive: true });
  mkdirSync(join(debug, "examples"), { recursive: true });
  mkdirSync(join(debug, ".mbx-build-script-shims"), { recursive: true });
  writeFileSync(join(debug, ".cargo-lock"), "");
  writeFileSync(join(debug, ".mbx-launcher-root"), debug);
  writeFileSync(join(debug, "chasm-shim"), "bin");
  writeFileSync(join(debug, "libchasm_core.rlib"), "rlib");
}

test("prepareTarget cleans local crates on worktree switch and preserves third-party crates", () => {
  const dir = mkdtempSync(join(tmpdir(), "demo-target-state."));
  try {
    const wtA = "/worktrees/a";
    const wtB = "/worktrees/b";

    // Untracked pre-existing target dir is wiped once on first prepare.
    populateTarget(dir, ["chasm-core", "serde"]);
    prepareTarget(dir, wtA, ["chasm-core", "chasm-only-a"]);
    expect(existsSync(join(dir, "debug"))).toBe(false);
    expect(() => verifyTargetOwner(dir, wtA)).toThrow(Exit);

    // Completed build for wtA: same worktree keeps everything.
    populateTarget(dir, ["chasm-core", "chasm-only-a", "serde"]);
    markTargetBuilt(dir, wtA, ["chasm-core", "chasm-only-a"]);
    verifyTargetOwner(dir, wtA);
    expect(() => verifyTargetOwner(dir, wtB)).toThrow(Exit);

    prepareTarget(dir, wtA, ["chasm-core", "chasm-only-a"]);
    expect(existsSync(join(dir, "debug", "build", "chasm-core"))).toBe(true);
    expect(existsSync(join(dir, "debug", "chasm-shim"))).toBe(true);

    // Switching to wtB cleans both wtA's and wtB's local crates, incremental,
    // and top-level outputs while keeping third-party crates and Cargo/mbx files.
    prepareTarget(dir, wtB, ["chasm-core", "chasm-only-b"]);
    expect(existsSync(join(dir, "debug", "build", "serde"))).toBe(true);
    expect(existsSync(join(dir, "debug", ".cargo-lock"))).toBe(true);
    expect(existsSync(join(dir, "debug", ".mbx-launcher-root"))).toBe(true);
    expect(existsSync(join(dir, "debug", "build", "chasm-core"))).toBe(false);
    expect(existsSync(join(dir, "debug", "build", "chasm-only-a"))).toBe(false);
    expect(existsSync(join(dir, "debug", "incremental"))).toBe(false);
    expect(existsSync(join(dir, "debug", "chasm-shim"))).toBe(false);
    expect(existsSync(join(dir, "debug", "libchasm_core.rlib"))).toBe(false);
    // Until markTargetBuilt runs, neither worktree owns the target.
    expect(() => verifyTargetOwner(dir, wtB)).toThrow(Exit);
    expect(() => verifyTargetOwner(dir, wtA)).toThrow(Exit);

    // An incomplete build (root: null) forces another clean even for wtB.
    populateTarget(dir, ["chasm-core", "chasm-only-b", "serde"]);
    prepareTarget(dir, wtB, ["chasm-core", "chasm-only-b"]);
    expect(existsSync(join(dir, "debug", "build", "serde"))).toBe(true);
    expect(existsSync(join(dir, "debug", "build", "chasm-only-b"))).toBe(false);

    // Legacy Cargo layout (.fingerprint / deps) wipes debug/ on switch.
    populateTarget(dir, ["chasm-core", "serde"]);
    mkdirSync(join(dir, "debug", ".fingerprint"), { recursive: true });
    markTargetBuilt(dir, wtB, ["chasm-core"]);
    prepareTarget(dir, wtA, ["chasm-core"]);
    expect(existsSync(join(dir, "debug"))).toBe(false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
