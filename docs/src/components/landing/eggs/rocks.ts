/**
 * Rocks come down the chasm while the creature is on its way up. It knocks the
 * small ones aside. A boulder stops it, and it has to push against that until
 * it breaks.
 */
import type { Body, Load } from '../flight';
import type { Rift } from '../rift';
import { crack } from '../sound';
import { radius, type Point, type Stone } from '../tumble';
import { clamp } from './egg';

/** It weighs as much as so many pebbles, full as it is. */
const WEIGHT = 8;
const GRAVITY = 2600;
/** How far above its middle stones hit it, and how far the boulder lies on it. */
const HEAD = 15;
const SUNK = 9;
/** How fast a boulder comes down, as it grinds along both walls. */
const GRINDS = 820;
/** How many pebbles the boulder is made of, and how many of them are left when it breaks. */
const BOULDER = 20;
const LEFT = [4, 7];
/** How fast the flame leaves it where it doesn't fly itself. */
const BLOWS = 950;
/** Where in the window it flies, from the top, and where when something comes from above. */
const USUAL = 0.45;
const LOW = 0.64;
const between = (a: number, b: number) => a + Math.random() * (b - a);

export interface Rocks {
  /** Whether stones are its to knock about. */
  readonly on: boolean;
  /** What weighs on the creature, and how hard it pushes. */
  readonly load: Load;
  /** How much faster or slower than usual it flies. */
  readonly pace: number;
  /** From 0 to 1, how flat it is pressed. */
  readonly press: number;
  /** How far its eyes are open, where that isn't as usual. */
  readonly open: number;
  /** From 0 to 1, how much its flame roars. */
  readonly roar: number;
  /** Where in the window it is, from the top. */
  readonly place: number;
  /** Goes on by `dt` seconds, before the creature does. Returns how hard it is hit. */
  step(body: Body, dt: number): number;
  /** Lets its flame stream on down where it is too slow to leave one. */
  stream(trail: Point[], body: Body, dt: number): void;
}

export function rocks(rift: Rift, signal: AbortSignal): Rocks {
  const bar = rift.atElement(rift.frame.querySelector('[data-strip]')!)[1];
  const fork = rift.chute.forks.at(-1)?.bottom ?? bar / 2;
  /** Where it notices them: above the status bar, with room left to the fork. */
  const notices = bar - (bar - fork) * between(0.02, 0.14);
  /** How long the boulder holds, and when it cracks before that. */
  const holds = between(1, 1.7);
  const count = holds > 1.3 ? 3 : 2;
  const heaves = Array.from({ length: count }, (_, i) => ((i + between(0.55, 0.95)) * holds) / (count + 0.25));

  let state: 'waits' | 'comes' | 'struggles' | 'through' | 'over' = 'waits';
  /** Seconds in this state. */
  let since = 0;
  let boulder: Stone | undefined;
  /** What falls on the boulder later. */
  let second: Stone | undefined;
  /** These don't break before they are told to. */
  const whole = new Set<Stone>();
  const met = new WeakSet<Stone>();
  let heaved = 0;
  let heaving = 0;
  let broke = 0;
  const now = { load: { mass: 0, thrust: 1 } as Load, pace: 1, press: 0, open: 1, roar: 0, place: USUAL };

  const fall = (x: number, y: number, grains: number, speed: number) => {
    const s: Stone = { x: grains > 2 ? x : rift.within(x, y), y, vx: between(-60, 60), vy: speed, turn: Math.random() * 6, spin: between(1.5, 4) * (Math.random() < 0.5 ? -1 : 1), voice: Math.random(), grains };
    rift.falling.push(s);
    if (grains > 2) whole.add(s);
    return s;
  };
  const middle = (y: number) => {
    const [low, high] = rift.lane(rift.within(0, y), y);
    return (low + high) / 2;
  };
  /** Breaks a rock into so many pebbles. What else it was made of is dust. */
  const shatter = (s: Stone, left: number) => {
    if (!whole.delete(s)) return;
    const size = s.grains!;
    rift.burst({ ...s, grains: size * 1.6 });
    for (let i = 0; i < 1 + size / 2; i++) rift.crumble(s, true);
    s.grains = left;
    // A rock that hasn't moved for a while falls apart by itself.
    s.still = { x: s.x, y: s.y, since: 1 };
  };
  const jolt = (by: number) => {
    const at = (x: number, y: number) => ({ translate: `${x * by}px ${y * by}px` });
    rift.frame.animate([at(0, 0), at(-0.4, 1), at(0.5, -0.6), at(-0.2, 0.3), at(0, 0)], { duration: 260 });
  };
  const sounds = (s: Stone, force: number, grains: number) => crack({ force, depth: clamp(s.y / rift.floor), grains });

  // Each of them comes as the stones are about to move.
  const steer = (dt: number) => {
    for (const s of whole) {
      s.age = 0;
      if (s === boulder && state === 'struggles') continue;
      // It would roll out over the page on the stones below it.
      s.vx += ((middle(s.y) - s.x) * 220 - s.vx * 18) * dt;
      s.vy += (GRINDS - s.vy) * Math.min(1, dt * 5) - GRAVITY * dt;
    }
    return false;
  };
  const end = () => {
    state = 'over';
    whole.clear();
    rift.steers.delete(steer);
  };
  signal.addEventListener('abort', end, { once: true });

  /** They start above the window, the small ones first. */
  const come = (body: Body) => {
    state = 'comes';
    since = 0;
    const above = body.y - innerHeight * USUAL - 40;
    for (let i = 0; i < 4; i++) fall(middle(above) + between(-14, 14), above - i * between(50, 90), 1, between(700, 1000));
    const y = above - between(230, 300);
    fall(middle(y), y, 3, GRINDS);
    const by = y - between(330, 430);
    boulder = fall(middle(by), by, BOULDER, GRINDS);
    for (let i = 0; i < 4; i++) fall(middle(by) + between(-14, 14), by - 60 - i * between(30, 60), 1, GRINDS);
    const sy = by - between(520, 760);
    second = fall(middle(sy), sy, 5, GRINDS);
    rift.steers.add(steer);
    rift.go();
  };

  return {
    get on() { return state !== 'waits' && state !== 'over'; },
    get load() { return now.load; },
    get pace() { return now.pace; },
    get press() { return now.press; },
    get open() { return now.open; },
    get roar() { return now.roar; },
    get place() { return now.place; },
    step(body, dt) {
      if (state === 'over') return 0;
      if (state === 'waits') {
        if (body.y > notices) return 0;
        come(body);
      }
      since += dt;
      const { load } = now;
      const to = (key: 'pace' | 'press' | 'open' | 'roar' | 'place', goal: number, rate: number) => (now[key] += (goal - now[key]) * Math.min(1, dt * rate));
      let blow = 0;
      /** The speed that a rock takes from it. */
      const hit = (s: Stone, bounce: number) => {
        const speed = s.vy - body.vy;
        const grains = s.grains ?? 1;
        body.vy += (speed * (1 + bounce) * grains) / (grains + WEIGHT);
        blow = Math.max(blow, speed * Math.min(1, grains / 4));
      };

      // What is small bounces off and falls past it.
      for (const s of rift.falling) {
        if (s === boulder || met.has(s) || (whole.has(s) && s === second && state !== 'through')) continue;
        const near = HEAD + radius(s);
        if (s.y > body.y + 8 || s.y < body.y - near - (s.vy - body.vy) * dt || Math.abs(s.x - body.x) > near + 6) continue;
        met.add(s);
        const aside = Math.sign(s.x - body.x || between(-1, 1));
        if (state !== 'through') hit(s, 0.2);
        rift.felt({ ...s }, s.y, { speed: between(420, 700), on: 'stone' });
        if (whole.has(s)) {
          sounds(s, 0.7, s.grains!);
          shatter(s, Math.min(s.grains!, 3));
        }
        s.vx = aside * between(160, 380);
        s.vy = state === 'through' ? between(-260, 240) : between(60, 320);
        s.spin = aside * between(8, 20);
      }

      if (state === 'comes') {
        // It sees them, and brakes.
        to('pace', 0.5, 7);
        to('open', 1.35, 16);
        to('roar', 0.9, 5);
        to('place', LOW, 5);
        const s = boulder!;
        const rests = body.y - SUNK - radius(s) * 0.93;
        if (s.y + (s.vy - body.vy) * dt < rests) return blow;
        state = 'struggles';
        since = 0;
        hit(s, 0.12);
        load.mass = BOULDER / WEIGHT;
        load.thrust = 0.6;
        now.press = 0.75;
        sounds(s, 1, BOULDER);
        rift.chipped(s, 900);
        jolt(6);
      }

      if (state === 'struggles') {
        const s = boulder!;
        const grains = s.grains!;
        // It pushes up in heaves, and slips back in between.
        heaving -= dt;
        if (heaved < heaves.length && since > heaves[heaved]) {
          heaved++;
          heaving = 0.24;
          s.grains = grains - 1.5;
          sounds(s, 0.55, 6);
          rift.chipped(s, 800);
          rift.crumble(s, true);
        }
        const last = holds - since;
        const want = since < 0.22 ? 160 : heaving > 0 ? -330 : last < 0.16 ? 130 : 45;
        // As hard as that takes, but it needs a moment to get there.
        const needs = (GRAVITY * load.mass - (want - body.vy) * 16 * (1 + load.mass)) / 9500;
        load.thrust += (clamp(needs, 0.2, 4.5) - load.thrust) * Math.min(1, dt * 15);
        load.mass = grains / WEIGHT;
        if (second && s.y - second.y < (radius(s) + radius(second)) * 0.93 + 30) {
          // One more on top of it.
          body.vy += (second.vy - body.vy) * (second.grains! / (WEIGHT + grains + second.grains!));
          blow = Math.max(blow, 500);
          sounds(second, 0.8, second.grains!);
          shatter(second, 2);
          second = undefined;
          now.press = Math.min(1, now.press + 0.3);
          jolt(3);
        }
        to('pace', 1, 8);
        to('press', heaving > 0 ? 0.55 : last < 0.16 ? 1 : 0.8, 14);
        to('open', heaving > 0 ? 0.3 : last < 0.16 ? 0.25 : 0.75, 18);
        to('roar', heaving > 0 ? 1 : 0.75, 12);
        to('place', 0.56, 3);
        body.vx += between(-1, 1) * 900 * Math.sqrt(dt);
        s.vx = (body.x - s.x) * 14;
        s.vy = body.vy - GRAVITY * dt;
        s.y = body.y - SUNK - radius(s) * 0.93;
        s.spin += (body.vx * 0.02 - s.spin) * Math.min(1, dt * 9);
        if (since < holds) return blow;
        state = 'through';
        since = 0;
        broke = body.y;
        load.mass = 0;
        load.thrust = 2.4;
        sounds(s, 1, BOULDER);
        shatter(s, Math.round(between(LEFT[0], LEFT[1])));
        s.vy = -260;
        jolt(8);
        body.vy = Math.min(body.vy, -500);
      }

      if (state === 'through') {
        load.thrust = 1 + 1.4 * Math.exp(-since * 4);
        now.pace = 1 + 0.7 * Math.exp(-Math.max(0, since - 0.3) * 3.5);
        to('press', 0, 18);
        to('open', 1.25, 20);
        to('roar', 0.9, 4);
        to('place', USUAL, 2.5);
        if (since > 1.2 && body.y < broke - 900) {
          Object.assign(now, { pace: 1, press: 0, open: 1, roar: 0, load: { mass: 0, thrust: 1 } });
          end();
        }
      }
      return blow;
    },
    stream(trail, body, dt) {
      const far = Math.max(0, BLOWS + body.vy) * dt;
      if (state === 'waits' || !far) return;
      for (const at of trail) {
        at[1] += far;
        at[0] = rift.within(at[0], at[1]);
      }
    },
  };
}
