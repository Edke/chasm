// Child processes, run as a shell runs them: in its process group, with its
// standard streams, and one at a time in the foreground (see signals.ts).
import { accessSync, closeSync, constants, openSync, statSync, write as writeAsync } from "node:fs";
import { constants as os } from "node:os";
import { promisify } from "node:util";
import { env, type Env } from "./env";
import { execve, moveDescriptor, pipe, setSignal, tryLock } from "./libc";
import { exit, say, write } from "./output";
import { foreground, ignored, pause, untrap } from "./signals";

export interface Options {
  /** Instead of this process's environment. */
  env?: Env;
  cwd?: string;
  /** Bytes to read, a descriptor, or "null" for none. */
  stdin?: string | Uint8Array | number | "null";
  /** A descriptor, or "null" to drop it. */
  stdout?: number | "null";
  stderr?: number | "null";
  /** A pipe of its own that `data` is written to, as descriptor `fd`. */
  feed?: { fd: number; data: Uint8Array };
  /** Doesn't pass on the fixture's lock (see `holdLock`). */
  unlocked?: boolean;
}

export interface Ended {
  status: number;
  signal: NodeJS.Signals | null;
}

const LOCK = 9;
let locked = false;

/** Opens directory `dir` as descriptor 9, which demo_linux.py locks as the
 * fixture's. An exec'd process keeps it, and so do children that aren't
 * started `unlocked`. */
export function holdLock(dir: string): void {
  moveDescriptor(openSync(dir, "r"), LOCK);
  locked = true;
}

/** Opens `dir` via `holdLock` and acquires an exclusive flock on descriptor 9,
 * printing `waiting` once if another process holds it. Closing descriptor 9 or
 * process exit (including SIGKILL) releases the lock. */
export async function acquireLock(dir: string, waiting: string): Promise<void> {
  holdLock(dir);
  if (tryLock(LOCK)) return;
  say(waiting);
  while (!tryLock(LOCK)) await pause(100);
}

/** Takes over the lock that the process exec'd into this one held. */
export function inheritLock(): boolean {
  try {
    locked = statSync(`/proc/self/fd/${LOCK}`).isDirectory();
  } catch {
    locked = false;
  }
  return locked;
}

export function releaseLock(): void {
  if (locked) closeSync(LOCK);
  locked = false;
}

/** The file that `name` runs, or why it can't. */
function find(name: string, path: string): { file: string } | { status: number; why: string } {
  const files = name.includes("/") ? [name] : path.split(":").map((dir) => `${dir || "."}/${name}`);
  let found: { status: number; why: string } | undefined;
  for (const file of files) {
    try {
      if (statSync(file).isDirectory()) {
        found ??= { status: 126, why: "Is a directory" };
        continue;
      }
      accessSync(file, constants.X_OK);
      return { file };
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "EACCES") found ??= { status: 126, why: "Permission denied" };
    }
  }
  if (found && name.includes("/")) return found;
  return { status: 127, why: name.includes("/") ? "No such file or directory" : "command not found" };
}

function environment(given: Env, file: string, cwd?: string): Record<string, string> {
  const all: Env = { ...given, _: file };
  if (cwd !== undefined) all.PWD = cwd;
  return Object.fromEntries(Object.entries(all).filter(([, value]) => value !== undefined)) as Record<string, string>;
}

type Child = Bun.Subprocess<any, any, any>;

function spawn(argv: string[], options: Options, stdout: number | "pipe" | "null" | undefined, detached = false): Child | number {
  const vars = options.env ?? env;
  const found = find(argv[0]!, vars.PATH ?? "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin");
  if ("status" in found) {
    if (options.stderr === undefined) write(2, `demo-app: ${argv[0]}: ${found.why}\n`);
    return found.status;
  }
  let command = [found.file, ...argv.slice(1)];
  if (ignored.length > 0) {
    // Bun starts children with every signal at its default action.
    const names = ignored.map((signal) => signal.slice(3)).join(" ");
    command = ["/bin/sh", "-c", `trap '' ${names}; exec "$@"`, "sh", ...command];
  }
  const { stdin } = options;
  const stdio: unknown[] = [
    stdin === undefined ? "inherit" : stdin === "null" ? "ignore" : typeof stdin === "string" ? Buffer.from(stdin) : stdin,
    stdout === undefined ? "inherit" : stdout === "null" ? "ignore" : stdout,
    options.stderr === undefined ? "inherit" : options.stderr === "null" ? "ignore" : options.stderr,
  ];
  const fds: Record<number, number> = {};
  if (locked && !options.unlocked) fds[LOCK] = LOCK;
  const fed = options.feed && { ends: pipe(), ...options.feed };
  if (fed) fds[fed.fd] = fed.ends[0];
  for (const [to, from] of Object.entries(fds)) {
    while (stdio.length < Number(to)) stdio.push(null);
    stdio[Number(to)] = from;
  }
  const child = Bun.spawn(command, {
    argv0: ignored.length > 0 ? undefined : argv[0],
    cwd: options.cwd,
    env: environment(vars, found.file, options.cwd),
    stdio: stdio as any,
    detached,
  });
  if (fed) {
    closeSync(fed.ends[0]);
    void writeAll(fed.ends[1], fed.data);
  }
  return child;
}

/** Writes `data` to pipe `fd` as it is read, then closes it. */
async function writeAll(fd: number, data: Uint8Array): Promise<void> {
  try {
    for (let rest = data; rest.length > 0; ) {
      rest = rest.subarray((await promisify(writeAsync)(fd, rest)).bytesWritten);
    }
  } catch {
    // The reader has gone, whose status tells how that went.
  } finally {
    closeSync(fd);
  }
}

async function ended(child: Child | number): Promise<Ended> {
  if (typeof child === "number") return { status: child, signal: null };
  const status = await child.exited;
  return { status, signal: child.signalCode as NodeJS.Signals | null };
}

/** Runs `argv` and returns its status, 128 and more for a signal's. */
export async function run(argv: string[], options: Options = {}): Promise<number> {
  return foreground(async () => {
    const { status, signal } = await ended(spawn(argv, options, options.stdout));
    return { result: status, signal };
  });
}

/** Runs `argv`, killed after `seconds`, when this returns undefined. */
export async function runFor(seconds: number, argv: string[], options: Options = {}): Promise<Ended | undefined> {
  return foreground(async () => {
    const child = spawn(argv, options, options.stdout);
    let late = false;
    const timer = setTimeout(() => {
      late = true;
      if (typeof child !== "number") child.kill("SIGKILL");
    }, seconds * 1000);
    const { status, signal } = await ended(child);
    clearTimeout(timer);
    return { result: late ? undefined : { status, signal }, signal };
  });
}

/** Runs `argv`, whose failure ends the script with its status. */
export async function must(argv: string[], options: Options = {}): Promise<void> {
  const status = await run(argv, options);
  if (status !== 0) exit(status);
}

/** Runs each command in parallel and returns each command's exit status. */
export async function runAllStatuses(commands: [string[], Options?][]): Promise<number[]> {
  return foreground(async () => {
    const children = commands.map(([argv, options = {}]) => spawn(argv, options, options.stdout));
    const results = await Promise.all(children.map(ended));
    const signal = results.find((r) => r.signal !== null)?.signal ?? null;
    return { result: results.map((r) => r.status), signal };
  });
}

/** Runs each command in parallel and returns the first non-zero status. */
export async function runAll(commands: [string[], Options?][]): Promise<number> {
  return (await runAllStatuses(commands)).find((status) => status !== 0) ?? 0;
}

/** Runs each command in parallel, exiting with the first failure's status. */
export async function mustAll(commands: [string[], Options?][]): Promise<void> {
  const status = await runAll(commands);
  if (status !== 0) exit(status);
}

/** Runs `argv` and returns its status and what it wrote to stdout. With
 * `each`, that gets the output as it comes instead. */
export async function captureBytes(
  argv: string[],
  options: Options = {},
  each?: (chunk: Uint8Array) => void,
): Promise<{ status: number; bytes: Buffer }> {
  return foreground(async () => {
    const child = spawn(argv, options, "pipe");
    const chunks: Uint8Array[] = [];
    if (typeof child !== "number") {
      for await (const chunk of child.stdout as ReadableStream<Uint8Array>) {
        if (each) each(chunk);
        else chunks.push(chunk);
      }
    }
    const { status, signal } = await ended(child);
    return { result: { status, bytes: Buffer.concat(chunks) }, signal };
  });
}

/** The text a shell's $(..) makes of a command's output. */
export function substituted(bytes: Buffer): string {
  return bytes.toString().replaceAll("\0", "").replace(/\n+$/, "");
}

export async function capture(argv: string[], options: Options = {}): Promise<{ status: number; out: string }> {
  const { status, bytes } = await captureBytes(argv, options);
  return { status, out: substituted(bytes) };
}

/** What `argv` prints. Its failure ends the script with its status. */
export async function output(argv: string[], options: Options = {}): Promise<string> {
  const { status, out } = await capture(argv, options);
  if (status !== 0) exit(status);
  return out;
}

/** Runs `from | to` and returns the status of the last that failed. */
export async function pipeline(from: [string[], Options?], to: [string[], Options?]): Promise<number> {
  return foreground(async () => {
    const [read, write] = pipe();
    const first = spawn(from[0], from[1] ?? {}, write);
    const second = spawn(to[0], { ...to[1], stdin: read }, to[1]?.stdout);
    closeSync(read);
    closeSync(write);
    const [a, b] = await Promise.all([ended(first), ended(second)]);
    return { result: b.status || a.status, signal: b.signal ?? a.signal };
  });
}

/** A child in the background. */
export interface Job {
  pid: number;
  /** How it ended, once it has. */
  ended(): Ended | undefined;
}

/** Starts `argv` in the background, reading nothing and writing to `out`.
 * It ignores interrupts, or with `session` is out of their reach, in a
 * session of its own. */
export function start(
  argv: string[],
  out: number,
  { session = false, unlocked = false, env: vars }: { session?: boolean; unlocked?: boolean; env?: Env } = {},
): Job {
  const command = session ? argv : ["/bin/sh", "-c", `trap '' INT QUIT; exec "$@"`, "sh", ...argv];
  const child = spawn(command, { stdin: "null", stderr: out, unlocked, env: vars }, out, session);
  if (typeof child === "number") exit(child);
  let end: Ended | undefined;
  void ended(child).then((result) => (end = result));
  return { pid: child.pid, ended: () => end };
}

/** The exit status that passes on how a child ended, less than 256 by its
 * signal's number if that ended it. */
export function passedOn({ status, signal }: Ended): number {
  return signal ? 256 - os.signals[signal] : status;
}

/** Replaces this process by `argv`, which keeps its pid and the lock. */
export async function exec(argv: string[]): Promise<never> {
  const found = find(argv[0]!, env.PATH ?? "");
  if ("status" in found) {
    write(2, `demo-app: ${argv[0]}: ${found.why}\n`);
    exit(found.status);
  }
  await untrap();
  // What Bun ignores, a program expects at its default action.
  for (const signal of ["SIGPIPE", "SIGXFSZ"] as const) setSignal(signal, "default");
  for (const signal of ignored) setSignal(signal, "ignore");
  const vars = Object.entries(environment(env, found.file)).map(([name, value]) => `${name}=${value}`);
  execve(found.file, argv, vars);
  write(2, `demo-app: cannot run ${argv[0]}\n`);
  exit(126);
}

/** Waits in a child, which an interrupt ends as any other. */
export async function sleep(seconds: number): Promise<void> {
  await must(["sleep", String(seconds)]);
}
