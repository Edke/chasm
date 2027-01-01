/**
 * How the creature eats. Its halves are jaws, solid to the stones: they catch
 * what falls between them, and only what they close on is gone. What is piled
 * up above it comes down by its own weight, and what lies around it jumps when
 * it stamps.
 */
import type { Rift } from '../rift';
import { call, rumble } from '../sound';
import { settled, type Point, type Stone } from '../tumble';
import { clamp, ease, frames, wait } from './egg';

/** With so many stones above its head it lets them fall in, rather than stamp. */
const CROWDED = 12;
/** How many bites it takes to get going. */
const SLOW = 6;
/** It has no room between the walls to be bigger while they do. */
const ROOM = 1.65;
const GRAVITY = 2600;
/** How far above it a stone is that it gets ready for. */
const SIGHT = 900;

type Pit = NonNullable<Rift['pit']>;

/** Where a line from the lip down is at a height, or its end where it doesn't reach. */
function edge(line: Point[], y: number) {
  if (y <= line[0][1]) return line[0][0];
  for (let i = 1; i < line.length; i++) {
    const [a, b] = [line[i - 1], line[i]];
    if (y <= b[1]) return a[0] + ((b[0] - a[0]) * (y - a[1])) / (b[1] - a[1] || 1);
  }
  return line[line.length - 1][0];
}

function mouth(pit: Pit) {
  const { left, right } = pit.jaws();
  const lips = [left[3], right[2]];
  const [low, high] = [left.slice(3), right.slice(2)];
  return {
    lips,
    top: Math.min(lips[0][1], lips[1][1]),
    middle: (lips[0][0] + lips[1][0]) / 2,
    wide: lips[1][0] - lips[0][0],
    deep: Math.max(left[6][1], right[5][1]),
    /** From jaw to jaw at a height. */
    at: (y: number): Point => [edge(low, y), edge(high, y)],
  };
}

export interface Meal {
  /** Takes notice of the heap, and slowly opens up for it. */
  start(): Promise<void>;
  /** Eats until none are left that could fall in. */
  gorge(): Promise<void>;
  /** Makes the topmost stones jump into its mouth, as many as fit if not given. */
  stamp(count?: number): Promise<void>;
  /** Whether so many are piled up above it that it should gorge. */
  crowded(): boolean;
  /** The next stone that is about to reach it. */
  coming(): Stone | undefined;
  /** Gets under what is coming and bites it out of the air. */
  snatch(): Promise<void>;
  /** Waits for more with its mouth open, until there is some. */
  beg(how: NonNullable<Rift['pit']>['begs'], more: () => boolean): Promise<void>;
  /** Chews on what is left in its mouth and swallows. */
  finish(): Promise<void>;
  /** It is a creature like before, and stones fall through it. */
  end(): void;
}

/** `ate` hears of every stone, and returns how big the creature gets by it. */
export function meal(rift: Rift, signal: AbortSignal, ate: () => number): Meal {
  const pit = rift.pit!;
  const body = { drop: 0, down: 0, squash: 0, press: 0, rest: 0, hop: 0 };
  let size = pit.size;
  let most = Infinity;
  let shoulders = false;
  /** What it gets under, if not the middle between the walls. */
  let under: number | undefined;
  let bites = 0;
  let before: Point[] | undefined;
  /** What jumped into its mouth. Many that land at once would push each other through its jaws. */
  let mouthful: Stone[] = [];
  let over = false;

  /** Its outlines as pairs of ends, and what closes the gaps to the walls. */
  const bars = () => {
    const { left, right } = pit.jaws();
    const ends: Point[] = [];
    for (const line of [left, right]) for (let i = 1; i < line.length; i++) ends.push(line[i - 1], line[i]);
    if (shoulders) {
      const [[lx, ly], [rx, ry]] = [left[1], right[1]];
      ends.push([Math.min(lx, rift.lane(pit.x, ly)[0]), ly - 6], [lx, ly], [rx, ry], [Math.max(rx, rift.lane(pit.x, ry)[1]), ry - 6]);
    }
    return ends;
  };
  const jawBuf: NonNullable<Rift['chute']['jaws']> = [];
  const steer = (dt: number) => {
    const now = bars();
    const was = before?.length === now.length ? before : now;
    before = now;
    const invDt = 1 / (dt || 1);
    const nJaws = now.length >> 1;
    jawBuf.length = nJaws;
    for (let j = 0; j < nJaws; j++) {
      const i = j * 2;
      const p0 = now[i], w0 = was[i];
      const p1 = now[i + 1], w1 = was[i + 1];
      const va0 = clamp((p0[0] - w0[0]) * invDt, -900, 900);
      const va1 = clamp((p0[1] - w0[1]) * invDt, -900, 900);
      const vb0 = clamp((p1[0] - w1[0]) * invDt, -900, 900);
      const vb1 = clamp((p1[1] - w1[1]) * invDt, -900, 900);
      let entry = jawBuf[j];
      if (!entry) {
        entry = jawBuf[j] = { a: [0, 0], b: [0, 0], va: [0, 0], vb: [0, 0] };
      }
      entry.a[0] = p0[0] - va0 * dt;
      entry.a[1] = p0[1] - va1 * dt;
      entry.b[0] = p1[0] - vb0 * dt;
      entry.b[1] = p1[1] - vb1 * dt;
      entry.va[0] = va0;
      entry.va[1] = va1;
      entry.vb[0] = vb0;
      entry.vb[1] = vb1;
    }
    rift.chute.jaws = jawBuf;
    if (mouthful.length) {
      const { top, deep, at } = mouth(pit);
      for (let i = 0; i < mouthful.length; i++) {
        const s = mouthful[i];
        if (s.leap !== undefined || s.y < top - 10 || s.y > deep) continue;
        const [low, high] = at(s.y);
        s.x = high - low < 12 ? (low + high) / 2 : clamp(s.x, low + 6, high - 6);
      }
    }
    return false;
  };

  const end = () => {
    if (over) return;
    over = true;
    rift.steers.delete(steer);
    rift.chute.jaws = undefined;
    rumble(0);
    Object.assign(pit, { meal: false, begs: undefined, maw: 0, drop: 0, squash: 0, shift: 0, gulp: 0, lids: 1, look: undefined });
    rift.tell();
  };
  signal.addEventListener('abort', end, { once: true });
  pit.meal = true;
  rift.tell();
  rift.steers.add(steer);

  // What its body does by itself: it gives way, swings back and puts on weight.
  void frames((_, dt) => {
    if (over) return false;
    for (let left = dt; left > 0; left -= 1 / 240) {
      const step = Math.min(left, 1 / 240);
      body.down += (-900 * body.drop - 26 * body.down) * step;
      body.drop += body.down * step;
      body.press += (1100 * (body.rest - body.squash) - 24 * body.press) * step;
      body.squash += body.press * step;
    }
    pit.drop = body.drop - body.hop;
    pit.squash = clamp(body.squash, -0.2, 0.24);
    pit.size += (Math.min(size, most) - pit.size) * Math.min(1, dt * 14);
    pit.lids += (1 - pit.lids) * Math.min(1, dt * 9);
    pit.gulp = Math.max(0, pit.gulp - dt * 4);
    const { top } = mouth(pit);
    const [low, high] = rift.lane(pit.x, top);
    pit.shift += (clamp((under ?? (low + high) / 2) - pit.x, -22, 22) - pit.shift) * Math.min(1, dt * (under === undefined ? 4 : 16));
  }, signal);

  /** Lets stones that lie fall again. */
  const loosen = (stones: Stone[]) => {
    if (!stones.length) return;
    const drop = new Set(stones);
    const lying = rift.lying;
    let keep = 0;
    let moved = 0;
    for (let i = 0; i < lying.length; i++) {
      const s = lying[i];
      if (drop.has(s)) {
        s.vx = s.vy = s.spin = 0;
        s.still = undefined;
        s.cold = true;
        rift.falling.push(s);
        moved++;
      } else {
        lying[keep++] = s;
      }
    }
    lying.length = keep;
    if (!moved) return;
    rift.save();
    rift.go();
  };

  /** Loosens lying stones that are above the mouth or caught inside it, in a single pass. */
  const loosenAboveAndCaught = () => {
    const lying = rift.lying;
    if (!lying.length) return;
    const { top, deep, at } = mouth(pit);
    let keep = 0;
    let moved = 0;
    for (let i = 0; i < lying.length; i++) {
      const s = lying[i];
      let take = false;
      if (edible(s)) {
        if (s.y < top + 6 && s.y > top - 1900) {
          take = true;
        } else if (s.y >= top && s.y <= deep) {
          const [low, high] = at(s.y);
          if (s.x > low - 4 && s.x < high + 4) take = true;
        }
      }
      if (take) {
        s.vx = s.vy = s.spin = 0;
        s.still = undefined;
        s.cold = true;
        rift.falling.push(s);
        moved++;
      } else {
        lying[keep++] = s;
      }
    }
    lying.length = keep;
    if (!moved) return;
    rift.save();
    rift.go();
  };

  const edible = (s: Stone) => !s.thrown && s.leap === undefined && (s.grains ?? 1) === 1;
  /** Those between its jaws, or as far as `beyond` above them. */
  const caught = (beyond = 0) => {
    const { top, deep, at } = mouth(pit);
    const inside = (s: Stone) => {
      if (!edible(s) || s.y < top - beyond || s.y > deep) return false;
      const [low, high] = at(s.y);
      return s.x > low - 4 && s.x < high + 4;
    };
    return [...rift.falling.filter(inside), ...rift.lying.filter(inside)];
  };

  /** Moves its jaws. */
  const jaw = async (to: number, seconds: number, bend: (t: number) => number, step?: () => void) => {
    const from = pit.maw;
    await frames((t) => {
      const part = clamp(t / seconds);
      pit.maw = from + (to - from) * bend(part);
      step?.();
      return part < 1;
    }, signal);
  };
  /** From 1 to 0 over its first bites. */
  const timid = () => clamp(1 - bites / SLOW);
  const open = (to: number, seconds: number) => jaw(to, seconds, (t) => 1 - (1 - t) ** 2);

  /** Closes on what is in its mouth, or on those of `only` that are. */
  async function snap(wide: number, only?: Stone[]) {
    const prey = new Set(caught(9).filter((s) => !only || only.includes(s)));
    let gone = 0;
    const crush = (s: Stone) => {
      prey.delete(s);
      let at = rift.falling.indexOf(s);
      if (at >= 0) {
        rift.falling.splice(at, 1);
      } else {
        at = rift.lying.indexOf(s);
        if (at < 0) return;
        rift.lying.splice(at, 1);
      }
      rift.crumble(s, gone++ < 16);
      size = ate();
    };
    await jaw(wide * 0.12, 0.07, (t) => t * t, () => {
      // It breaks where the jaws leave it no room, first those far down.
      const prevGone = gone;
      const { at } = mouth(pit);
      for (const s of prey) {
        const [low, high] = at(s.y);
        if (high - low < 13) crush(s);
      }
      if (gone > prevGone) rift.show();
    });
    const prevGone = gone;
    const { top, lips } = mouth(pit);
    for (const s of prey) if (s.y > top - 16 && s.x > lips[0][0] - 14 && s.x < lips[1][0] + 14) crush(s);
    if (gone > prevGone) rift.show();
    if (!gone) return 0;

    bites++;
    rift.save();
    call('bite', gone);
    body.down += Math.min(200, 60 + gone * 9);
    body.press += 5;
    pit.lids = 0.3;
    // The blow goes up into what lies on it, which also frees what is wedged there.
    for (const s of rift.falling) {
      const near = 1 - (top - s.y) / 90;
      if (near < 0 || near > 1 || !edible(s)) continue;
      s.vy -= 170 * near;
      s.vx += (Math.random() - 0.5) * 160 * near;
    }
    await wait(20, signal);
    return gone;
  }

  async function swallow() {
    call('gulp');
    body.press += 6;
    pit.gulp = 1;
    await wait(90, signal);
    body.press -= 8;
    await wait(40, signal);
  }

  const above = (list: Stone[]) => {
    const { top } = mouth(pit);
    return list.filter((s) => edible(s) && s.y < top + 6 && s.y > top - 1900);
  };

  const crowded = () => above(rift.lying).length + above(rift.falling.filter((s) => s.down)).length >= CROWDED;

  const coming = () => {
    const { top } = mouth(pit);
    let next: Stone | undefined;
    for (const s of rift.falling) if (edible(s) && !s.down && s.y < top + 6 && s.y > top - SIGHT && !(next && next.y > s.y)) next = s;
    return next;
  };

  return {
    end,
    crowded,
    coming,

    async start() {
      // At the heap, at whoever allowed it, and up to where it will come from.
      pit.look = [0, 0.9];
      await wait(420, signal);
      pit.look = [0, 0];
      await wait(380, signal);
      pit.look = [0, -1];
      const wide = Math.min(0.85, 1.25 / Math.sqrt(pit.size));
      await frames((t) => {
        const part = ease(clamp(t / 0.75));
        pit.maw = wide * part;
        body.rest = 0.1 * part;
        rumble(0.15 * part);
        return t < 0.95;
      }, signal);
    },

    async snatch() {
      const wide = Math.min(0.9, 1.1 / Math.sqrt(pit.size));
      const enough = 5 * pit.size ** 2;
      const from = pit.maw;
      let since = 0;
      await frames((t, dt) => {
        const next = coming();
        const { top, middle } = mouth(pit);
        if (next) {
          under = next.x;
          const far = Math.hypot(next.x - middle, next.y - top) || 1;
          pit.look = [(next.x - middle) / far, (next.y - top) / far];
          // It opens as the stone gets close, and ducks a little to spring at it.
          const near = clamp(1 - (top - next.y) / 420);
          pit.maw = Math.max(pit.maw, from + (wide - from) * near);
          body.rest = 0.1 * near;
        }
        const now = caught().length;
        since = now ? since + dt : 0;
        // More of a burst may be right behind it.
        return now >= enough ? false : now ? since < (next ? 0.12 : 0.03) : t < 0.25 || !!next;
      }, signal);
      body.rest = 0;
      const gone = await snap(wide);
      under = undefined;
      if (coming()) return open(wide, 0.06);
      await jaw(0, 0.05, (t) => t);
      if (gone) await swallow();
    },

    async beg(how, more) {
      pit.look = [0, 0.3];
      await jaw(0, 0.1, (t) => t);
      pit.begs = how;
      rift.tell();
      await frames((t) => {
        // Up to where they come from, then to whoever could drop one, and a smack of its lips.
        const turn = t % 5.2;
        pit.look = turn < 3.2 ? [0, -1] : [0, 0];
        const gapes = clamp(turn / 0.35) * clamp((3.2 - turn) / 0.25);
        const smacks = turn > 3.9 && turn < 4.5 ? Math.abs(Math.sin(((turn - 3.9) / 0.3) * Math.PI)) : 0;
        pit.maw = 0.34 * gapes * (1 + 0.12 * Math.sin(turn * 5)) + 0.16 * smacks;
        return !more();
      }, signal);
      pit.begs = undefined;
      rift.tell();
    },

    async gorge() {
      most = ROOM;
      shoulders = true;
      pit.look = [0, -1];
      rumble(0.15);
      for (let few = 0; few < 2 && (!bites || crowded()); ) {
        const wide = Math.min(1, 1.25 / Math.sqrt(pit.size));
        const enough = 5 * pit.size ** 2;
        const calm = timid();
        await open(wide, 0.08 + 0.2 * calm);
        body.rest = 0;
        await frames((t) => {
          // Nothing holds the pile up any more, nor what came to rest in its mouth.
          loosenAboveAndCaught();
          for (let i = 0; i < rift.falling.length; i++) {
            const s = rift.falling[i];
            if (s.cold) s.still = undefined;
          }
          const now = caught().length;
          return now >= enough ? t < 0.16 * calm : t < (now ? 0.18 : 0.4);
        }, signal);
        const gone = await snap(wide);
        few = gone < 6 ? few + 1 : 0;
        if (gone && bites % 4 === 0) await swallow();
      }
      rumble(0);
      shoulders = false;
      most = Infinity;
      await jaw(0, 0.06, (t) => t);
      await swallow();
    },

    async stamp(count = Math.round(4.5 * pit.size ** 2)) {
      // What has nothing under it any more comes down first.
      loosen(settled(rift.lying, rift.chute).loose);
      const slow = rift.falling.filter((s) => edible(s) && s.down && Math.hypot(s.vx, s.vy) < 250);
      const jumps = [...rift.lying.filter(edible), ...slow].sort((a, b) => a.y - b.y).slice(0, count);
      if (!jumps.length) return void (await wait(50, signal));

      const wide = 0.85;
      const from = pit.maw;
      const calm = timid();
      rumble(0);
      pit.look = [clamp((jumps[0].x - pit.x) / 40, -1, 1), 0.6];
      body.rest = 0.16;
      await wait(80 + 140 * calm, signal);
      body.rest = -0.05;
      const high = 12 + 8 * pit.size;
      await frames((t) => {
        const part = clamp(t / 0.13);
        body.hop = 4 * high * part * (1 - part);
        pit.maw = from + (wide - from) * part;
        return part < 1;
      }, signal);
      body.hop = body.rest = 0;
      body.down += 160;
      body.press += 5;
      call('stamp', count);

      loosen(jumps.filter((s) => rift.lying.includes(s)));
      // They are aimed at where its mouth is once it stands.
      Object.assign(pit, { drop: 0, squash: 0, maw: wide });
      const { top, middle, wide: gap } = mouth(pit);
      jumps.forEach((s) => {
        // Up over its lips and down between them, where it meets the jaws.
        const into = top + 9 * pit.size;
        const peak = Math.min(s.y - 12, top - 18 - Math.random() * Math.min(60, 9 * (count - 1)));
        s.vy = -Math.sqrt(2 * GRAVITY * (s.y - peak));
        const time = -s.vy / GRAVITY + Math.sqrt((2 * (into - peak)) / GRAVITY);
        const to = middle + (count > 1 ? (Math.random() - 0.5) * 0.5 * gap : 0);
        s.vx = (to - s.x) / time;
        s.spin = (Math.random() - 0.5) * 22;
        s.leap = into;
      });
      mouthful = jumps;
      rift.go();
      pit.look = [0, -1];
      // While it takes them one by one, it leaves alone what it stands in.
      const only = count < 4 ? jumps : undefined;
      for (let n = 0; n < 3; n++) {
        const flying = () => jumps.some((s) => s.leap !== undefined);
        let landed = 0;
        await frames((t, dt) => {
          landed = flying() ? 0 : landed + dt;
          return t < 0.6 && landed < 0.05 && (!!only || caught().length < count);
        }, signal);
        await snap(wide, only);
        if (!flying() && !caught(9).some((s) => !only || only.includes(s))) break;
        await open(wide, 0.07);
      }
      mouthful = [];
      await jaw(0, 0.05, (t) => t);
      if (bites % 4 === 0) await swallow();
      else if (calm) await wait(160 * calm, signal);
    },

    async finish() {
      pit.look = [0, 0.3];
      for (let i = 0; i < 2; i++) {
        await open(0.22, 0.08);
        await jaw(0, 0.07, (t) => t * t);
        call('bite', 1);
        body.press += 3;
        pit.lids = 0.4;
      }
      await wait(90, signal);
      await swallow();
      await wait(250, signal);
      pit.look = [0, 0];
      await wait(450, signal);
    },
  };
}
