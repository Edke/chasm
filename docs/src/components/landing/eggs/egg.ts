import type { Rift } from '../rift';

/** Something odd that the page does when a visitor stumbles upon it. */
export interface Egg {
  name: string;
  by: 'Opus' | 'Astra';
  /** How a visitor finds it. */
  how: string;
  /** It is about the creature in the pit. */
  creature?: boolean;
  /** Waits to be found until `signal` aborts. Returns what sets it off at once. */
  start(rift: Rift, signal: AbortSignal): () => void;
}

export const clamp = (v: number, low = 0, high = 1) => Math.max(low, Math.min(high, v));
export const ease = (t: number) => (t < 0.5 ? 2 * t * t : 1 - (2 - 2 * t) ** 2 / 2);

/** Resolves after `ms`, and never once `signal` has aborted. */
export const wait = (ms: number, signal: AbortSignal) =>
  new Promise<void>((done) => {
    const timer = setTimeout(done, ms);
    signal.addEventListener('abort', () => clearTimeout(timer), { once: true });
  });

/** Resolves when `is` returns true. */
export async function until(is: () => boolean, signal: AbortSignal) {
  while (!is()) await wait(50, signal);
}

/** Calls `step` on each frame with the seconds since it began and since the last one, until it returns false. */
export function frames(step: (t: number, dt: number) => boolean | void, signal: AbortSignal) {
  return new Promise<void>((done) => {
    let first: number | undefined;
    let last = 0;
    const next = (now: number) => {
      if (signal.aborted) return;
      first ??= last = now;
      const on = step((now - first) / 1000, Math.min(0.05, (now - last) / 1000));
      last = now;
      if (on === false) done();
      else requestAnimationFrame(next);
    };
    requestAnimationFrame(next);
  });
}

/** Puts an element on the page at a point of the frame, for `ms` or until it is removed. */
export function put(rift: Rift, [x, y]: readonly [number, number], kind: string, html: string, signal: AbortSignal, ms?: number) {
  const el = document.createElement('div');
  el.className = `egg ${kind}`;
  el.innerHTML = html;
  el.style.left = `${x}px`;
  el.style.top = `${y}px`;
  rift.frame.append(el);
  signal.addEventListener('abort', () => el.remove(), { once: true });
  if (ms) void wait(ms, signal).then(() => el.remove());
  return el;
}

const toPit = () => scrollTo({ top: document.body.scrollHeight, behavior: 'smooth' });

/** Scrolls to the pit and resolves once the creature sits there, awake. */
export async function wakeUp(rift: Rift, signal: AbortSignal) {
  if (rift.lying.length + rift.falling.length < 50) rift.fill();
  toPit();
  await until(() => !rift.falling.length && (rift.pit?.up ?? 0) > 0.95, signal);
}
