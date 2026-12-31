/**
 * Who lives in the pit. Nobody shows until enough stones lie there. Then it is
 * either a creature, the logo's split rock with an eye in each half, that looks
 * over the heap and hides from falling stones, or a window that lights up in
 * the wall at the back, where someone walks by.
 */
import type { Point, Stone } from './tumble';

type Vec = [number, number, number];
export type Dweller = 'creature' | 'light' | 'nobody';
/** The window can be chosen only in the panel of the dev server. */
const LIGHT = import.meta.env.DEV;
/** This many stones wake it. */
export const WAKES = 50;

interface Pit {
  kind: Dweller;
  floor: number;
  middle: number;
  /** How high up there is room for the creature. */
  roof: number;
  lying: Stone[];
  falling: Stone[];
  pointer?: Point;
  still: boolean;
}
/** The creature on its way through the chasm. */
export interface Flight {
  x: number;
  y: number;
  z: number;
  turn: number;
  wide: number;
  high: number;
  /** From 0 to 1, how far its eyes are open. */
  open: number;
  /** From 0 to 1, how brightly it lights the walls. */
  bright: number;
  /** Where it just was, the latest first. */
  trail: Point[];
}
export type Facet = (points: [Vec, Vec, Vec], color: Vec, glow?: number) => void;

// The logo, in its own 96 units. The third number is how far a corner stands out.
const L = { a: [1, 32, 0], b: [24, 5, 0], c: [62, 1, 0], d: [24, 23, 17], e: [36, 42, 6], f: [50, 54, 3], g: [9, 72, 15], h: [36, 94, 0], i: [2, 78, 0] } satisfies Record<string, Vec>;
const R = { a: [49, 40, 4], b: [69, 5, 0], c: [93, 16, 0], d: [73, 32, 17], e: [65, 65, 16], f: [60, 54, 5], g: [39, 95, 0], h: [94, 74, 0], i: [86, 83, 0] } satisfies Record<string, Vec>;
const GREY: [Vec, Vec, Vec, number][] = [
  [L.a, L.b, L.d, 2], [L.b, L.c, L.d, 2], [L.d, L.c, L.e, 1], [L.d, L.e, L.f, 1], [L.d, L.f, L.g, 1],
  [L.a, L.d, L.g, 0], [L.a, L.g, L.i, 0], [L.g, L.f, L.h, 0], [L.g, L.h, L.i, 0],
];
const GREEN: [Vec, Vec, Vec, number][] = [
  [R.a, R.b, R.d, 2], [R.b, R.c, R.d, 2], [R.a, R.d, R.f, 1], [R.d, R.e, R.f, 1], [R.f, R.e, R.g, 1],
  [R.d, R.c, R.e, 0], [R.c, R.h, R.e, 0], [R.e, R.h, R.i, 0], [R.e, R.i, R.g, 0],
];
const GREYS: Vec[] = [[0.13, 0.19, 0.25], [0.32, 0.42, 0.5], [0.62, 0.74, 0.8]];
const GREENS: Vec[] = [[0, 0.17, 0.09], [0.01, 0.42, 0.22], [0.12, 0.8, 0.48]];
/** The logo's own colors, for each facet of the two halves. */
const hex = (color: number) => [16, 8, 0].map((by) => (((color >> by) & 255) / 255) ** 2.2) as Vec;
const LOGO_GREY = [0xdce8ee, 0xdce8ee, 0xbcced9, 0xbcced9, 0xbcced9, 0x8196a6, 0x8196a6, 0x526a7c, 0x354d5e].map(hex);
const LOGO_GREEN = [0x83f5c5, 0x83f5c5, 0x43dea0, 0x43dea0, 0x43dea0, 0x10b981, 0x10b981, 0x00845d, 0x00845d].map(hex);
/** How far the halves reach back, and their outlines: first where they face each other, then around the outside. */
const THICK = 36;
const EDGES: { inner: Vec[]; outer: Vec[] }[] = [
  { inner: [L.c, L.e, L.f, L.h], outer: [L.h, L.i, L.a, L.b, L.c] },
  { inner: [R.b, R.a, R.f, R.g], outer: [R.g, R.i, R.h, R.c, R.b] },
];
/** Where its teeth are, from 0 at the lips down to 1, and how long. */
const TEETH = [[0.04, 11], [0.3, 13], [0.56, 10], [0.8, 7]];
const FLESH: Vec = [0.004, 0.12, 0.07];
const TOOTH: Vec = [0.72, 0.9, 0.82];
const SCALE = 0.56;
/** How wide and high the logo is in its own units. */
export const MARK = 96;
/** Behind the heap, and in the wall at the back. */
const BEHIND = 92;
/** Before the heap, which it breaks through when that is too high to look over. */
const BEFORE = 28;
const BACK = 236;
const COS12 = Array.from({ length: 13 }, (_, i) => Math.cos((i / 12) * Math.PI * 2));
const SIN12 = Array.from({ length: 13 }, (_, i) => Math.sin((i / 12) * Math.PI * 2));

export function dweller(say: (what: 'peek' | 'duck' | 'switch') => void) {
  /** Where the creature is and how it feels, and what others make it do. */
  const state = {
    x: 0,
    y: 0,
    up: 0,
    /** Seconds that it has been stroked, and that it has sat in peace. */
    stroked: 0,
    calm: 0,
    size: 1,
    /** From 0 for a color of the chasm's rock to 1 for the logo's. */
    vivid: 0,
    /** Stays though there are too few stones. */
    stay: false,
    /** Has flown off, until there are enough stones to wake another. */
    left: false,
    hide: false,
    /** From 0 to 1, how far its halves are tipped apart, to be filled from above. */
    maw: 0,
    /** Is eating. Nothing scares it then, and it stays before the stones. */
    meal: false,
    /** How much flatter and wider it is than at rest, how far to the side, and how wide its eyes are open. */
    squash: 0,
    shift: 0,
    lids: 1,
    /** From 1 to 0, a glow as something goes down. */
    gulp: 0,
    /** Where the stones meet its halves: from the outside over the lip, the fourth and the third corner, down to where they stand. */
    jaws: () => {
      const place = placed();
      const line = (corners: Vec[], side: number) => corners.map(([x, y]): Point => {
        const [px, py] = place([x, y, 0], side);
        return [px, py];
      });
      return { left: line([L.i, L.a, L.b, L.c, L.e, L.f, L.h], -1), right: line([R.h, R.c, R.b, R.a, R.f, R.g], 1) };
    },
    look: undefined as Point | undefined,
    /** How far below its place it is, and how far it has turned over. */
    drop: 0,
    turn: 0,
    /** It has left the pit, and is here instead. */
    flight: undefined as Flight | undefined,
  };
  let up = 0;
  let speed = 0;
  let goal = 0;
  let calm = 0;
  let awake = 0;
  let top = 0;
  let ground = 0;
  /** From 0 to 1, how far it is from sitting on the heap to breaking through it. */
  let through = 0;
  let count = -1;
  let blink = 1;
  let nextBlink = 3;
  let glance: Point = [0, 0];
  let nextGlance = 0;
  let gape = 0;
  let time = 0;
  let look: Point = [0, 0];
  let pit: Pit | undefined;
  let was: Dweller = 'nobody';
  let brisk = true;

  /** Moves on by `dt` seconds. Returns whether there is anything to draw. */
  function live(dt: number, now: Pit) {
    pit = now;
    const { kind, lying, falling, floor, middle, roof, pointer, still } = pit;
    if (kind !== was) (was = kind), (up = speed = goal = calm = awake = 0), (count = lying.length);
    if (state.flight) return (brisk = true);
    if (kind === 'nobody' || (lying.length < WAKES && !state.stay)) {
      up = speed = goal = calm = awake = 0;
      count = lying.length;
      state.up = state.calm = state.stroked = 0;
      brisk = false;
      return false;
    }
    time += dt;
    if (LIGHT && kind === 'light') {
      if (!awake) say('switch');
      awake += dt;
      const round = (awake % 11) / 5;
      brisk = !still && (awake < 0.9 || (awake > 2.5 && round < 1));
      return true;
    }

    // The page may have changed its size.
    if (top && ground) top += floor - ground;
    ground = floor;
    let heap = floor - 20;
    for (let i = 0; i < lying.length; i++) {
      const s = lying[i];
      if (!s.thrown && Math.abs(s.x - middle) < 34 && s.y < heap && !(state.meal && s.y < top - 2)) heap = s.y;
    }
    const lowest = Math.min(floor - 20, roof + 60);
    const buried = state.meal || heap < lowest ? 1 : 0;
    heap = Math.max(heap, lowest);
    // What lands on its head doesn't lift it while it eats.
    if (state.meal) heap = Math.max(heap, top);
    // Out of sight it changes at once.
    through = up < 0.05 || still ? buried : through + Math.max(-dt * 2.5, Math.min(dt * 2.5, buried - through));
    top = top && Math.abs(top - heap) < 200 ? top + (heap - top) * Math.min(1, dt * 5) : heap;

    // A stone that is about to land, or just did, sends it down.
    let danger = state.hide || lying.length > count;
    if (!danger) {
      for (let i = 0; i < falling.length; i++) {
        if (falling[i].y > floor - 620) {
          danger = true;
          break;
        }
      }
    }
    count = lying.length;
    if (danger && !state.meal) {
      if (goal > 0.3) say('duck');
      goal = 0;
      calm = 0;
    } else {
      calm += dt;
      // First only the eyes, then all of it, unless something has its attention.
      const next = state.meal || state.look || calm > 3.2 ? 1 : calm > 1.5 ? 0.42 : 0;
      if (next > goal && !goal) say('peek');
      goal = next;
    }
    if (still) up = 1;
    else {
      const pull = goal < up ? 420 : 90;
      speed += ((goal - up) * pull - speed * (goal < up ? 34 : 13)) * dt;
      up += speed * dt;
    }

    const headX = middle;
    const headY = top - 30;
    const dx = pointer ? pointer[0] - headX : 0;
    const dy = pointer ? pointer[1] - headY : 0;
    const far = Math.hypot(dx, dy);
    if ((nextGlance -= dt) < 0) {
      nextGlance = 0.8 + Math.random() * 2.4;
      glance[0] = Math.random() * 2 - 1;
      glance[1] = Math.random() * 1.2 - 0.7;
    }
    // It watches the pointer, or looks about when there is none.
    const eyeX = state.look ? state.look[0] : pointer && far < 900 ? (dx / (far || 1)) * Math.min(1, far / 60) : glance[0];
    const eyeY = state.look ? state.look[1] : pointer && far < 900 ? (dy / (far || 1)) * Math.min(1, far / 60) : glance[1];
    const follow = Math.min(1, dt * 11);
    look[0] += (eyeX - look[0]) * follow;
    look[1] += (eyeY - look[1]) * follow;
    // Close to it, the pointer strokes it.
    const stroked = !state.look && !!pointer && far < 38 && up > 0.8;
    const gapeGoal = stroked ? 1 : 0;
    gape += (gapeGoal - gape) * Math.min(1, dt * 8);
    if (stroked) state.stroked += dt;
    state.x = middle;
    state.y = headY;
    state.up = up;
    state.calm = calm;
    nextBlink -= dt;
    if (nextBlink < 0) nextBlink = Math.random() < 0.2 ? 0.22 : 2 + Math.random() * 4;
    blink = Math.min(stroked ? 0.28 : 1, Math.abs(nextBlink - 0.08) < 0.08 ? Math.abs(nextBlink - 0.08) / 0.08 : 1);
    brisk =
      !still &&
      (state.meal ||
        Math.abs(goal - up) > 0.005 ||
        Math.abs(speed) > 0.02 ||
        through !== buried ||
        Math.abs(gape - gapeGoal) > 0.01 ||
        Math.abs(look[0] - eyeX) > 0.01 ||
        Math.abs(look[1] - eyeY) > 0.01 ||
        nextBlink < 0.22);
    return true;
  }

  /** Its depth: it comes out of the heap from behind. */
  const depth = () => BEHIND + (BEFORE - BEHIND) * through * Math.max(0, Math.min(1, up));

  const disc = (facet: Facet, x: number, y: number, z: number, wide: number, high: number, color: Vec, glow: number) => {
    const center: Vec = [x, y, z];
    for (let i = 0; i < 12; i++) {
      facet([center, [x + COS12[i] * wide, y + SIN12[i] * high, z], [x + COS12[i + 1] * wide, y + SIN12[i + 1] * high, z]], color, glow);
    }
  };

  /** The two halves of the logo and their eyes. `size` is how large those are for each unit of it. */
  function body(facet: Facet, place: (corner: Vec, side: number) => Vec, size: number, open: number) {
    const { vivid } = state;
    for (const [half, colors, logo, side] of [[GREY, GREYS, LOGO_GREY, -1], [GREEN, GREENS, LOGO_GREEN, 1]] as const) {
      half.forEach(([a, b, c, tone], i) => {
        const color = colors[tone].map((v, k) => v + (logo[i][k] - v) * vivid) as Vec;
        facet([place(a, side), place(b, side), place(c, side)], color, vivid ? -vivid : 0.16);
      });
    }
    // The sides, which show as it turns, and what is inside once it opens.
    const back = ([x, y]: Vec): Vec => [x, y, -THICK];
    const quad = (a: Vec, b: Vec, side: number, color: Vec, glow: number) => {
      const [p, q, r, s] = [place(a, side), place(b, side), place(back(b), side), place(back(a), side)];
      facet([p, q, r], color, glow);
      facet([p, r, s], color, glow);
    };
    EDGES.forEach(({ inner, outer }, k) => {
      const side = k ? 1 : -1;
      const [colors, logo] = k ? [GREENS, LOGO_GREEN] : [GREYS, LOGO_GREY];
      const rock = colors[0].map((v, i) => v + (logo[8][i] - v) * vivid) as Vec;
      for (let i = 1; i < outer.length; i++) quad(outer[i - 1], outer[i], side, rock, vivid ? -vivid * 0.6 : 0.1);
      for (let i = 1; i < inner.length; i++) quad(inner[i - 1], inner[i], side, FLESH, 0.3);
      if (state.maw < 0.05) return;
      const [lip, deep] = [inner[0], inner[1]];
      for (const row of [0, 1]) {
        for (const [at, long] of TEETH) {
          const [x, y] = [lip[0] + (deep[0] - lip[0]) * at, lip[1] + (deep[1] - lip[1]) * at];
          const z = row ? -THICK * 0.8 : 1;
          const tip = place([x - side * long * state.maw, y - 3, z - 3], side);
          const [a, b, c] = [place([x, y - 1, z + 3], side), place([x, y + 7, z + 3], side), place([x, y + 3, z - 5], side)];
          facet([a, b, tip], TOOTH, 0.25);
          facet([b, c, tip], TOOTH, 0.12);
          facet([c, a, tip], TOOTH, 0.18);
        }
      }
    });
    for (const [x, y, r, side] of [[27, 47, 9.5, -1], [77, 51, 8.5, 1]]) {
      const [ex, ey, ez] = place([x, y, 21], side);
      const wide = r * size;
      disc(facet, ex, ey, ez, wide, wide * open, [0.8, 1, 0.92], 1.5);
      if (open > 0.4) disc(facet, ex + look[0] * wide * 0.42, ey + look[1] * wide * 0.42 * open, ez - 1, wide * 0.5, wide * 0.5 * open, [0.001, 0.012, 0.01], 0.01);
    }
  }

  function flying(facet: Facet, { x, y, z, turn, wide, high, open }: Flight) {
    const [cos, sin] = [Math.cos(turn), Math.sin(turn)];
    const size = Math.min(wide, high) / MARK;
    look = [sin, -cos];
    body(facet, ([px, py, pz]) => {
      const [a, b] = [((px - 48) * wide) / MARK, ((py - 48) * high) / MARK];
      return [x + a * cos - b * sin, y + a * sin + b * cos, z - pz * size];
    }, size, open);
  }

  /** Where the corners of its halves are, as it sits in the pit. */
  function placed() {
    const { middle } = pit!;
    const sway = Math.sin(time * 1.7);
    const y0 = top - 9 + (1 - up) * 62 * (1 - through) + sway * 0.9 + state.drop;
    // The halves breathe, and part when it is stroked.
    const apart = 1.6 + sway * 0.5 + gape * 3;
    const lean = look[0] * 0.07 + Math.sin(time * 0.9) * 0.03 + state.turn;
    const cl = Math.cos(lean);
    const sl = Math.sin(lean);
    const ox = middle + look[0] * 2 + state.shift;
    const [across, along] = [1 + state.squash * 0.7, 1 - state.squash];
    // It turns its head to what it looks at, and leans over to show the inside of its mouth.
    const [yaw, pitch] = [look[0] * 0.42, state.maw * 0.5 - look[1] * 0.16 * (1 - state.maw)];
    const [cq, sq] = [Math.cos(yaw), Math.sin(yaw)];
    const [cp, sp] = [Math.cos(pitch), Math.sin(pitch)];
    const size = SCALE * state.size;
    const base = depth();
    return ([x, y, z]: Vec, side: number): Vec => {
      // Each half tips outwards over the point it stands on.
      const tip = (side * state.maw * 0.66) / Math.sqrt(state.size);
      const [fromX, fromY] = [x - 48, y - 92];
      const tx = fromX * Math.cos(tip) - fromY * Math.sin(tip);
      const ty = fromX * Math.sin(tip) + fromY * Math.cos(tip);
      const tz = z * cp - ty * sp;
      const px = (tx * cq + tz * sq) * size * across + side * apart;
      const py = ((ty * cp + z * sp) * along + 44) * size - (state.size - 1) * 24;
      return [ox + px * cl - py * sl, y0 + px * sl + py * cl, base - (tz * cq - tx * sq) * size];
    };
  }

  function creature(facet: Facet) {
    body(facet, placed(), SCALE * state.size, Math.max(0.12, blink * state.lids));
  }

  /** How bright the window is: it flickers on and then glows evenly. */
  const lit = () => {
    if (pit!.still) return 1;
    if (awake < 0.9) return [0, 0.7, 0.1, 0, 0.9, 0.25, 0.8, 0.4, 1][Math.floor(awake * 10)] ?? 1;
    return 0.95 + Math.sin(time * 2.1) * 0.03 + Math.sin(time * 5.3) * 0.02;
  };
  const windowY = () => pit!.floor - 124;

  function home(facet: Facet) {
    const { middle, still } = pit!;
    const y = windowY();
    const [wide, high] = [15, 21];
    const quad = (x0: number, y0: number, x1: number, y1: number, z: number, color: Vec, glow: number) => {
      facet([[x0, y0, z], [x1, y0, z], [x0, y1, z]], color, glow);
      facet([[x1, y0, z], [x1, y1, z], [x0, y1, z]], color, glow);
    };
    const stone: Vec = [0.2, 0.25, 0.29];
    const on = lit();
    // The wall it is in, then the frame, the light, and the bars before it.
    quad(middle - 70, y - 130, middle + 70, y + 210, BACK + 6, [0.06, 0.08, 0.09], 0);
    quad(middle - wide - 5, y - high - 5, middle + wide + 5, y + high + 5, BACK, stone, 0.02);
    quad(middle - wide - 9, y + high + 4, middle + wide + 9, y + high + 9, BACK - 12, stone, 0.12 * on);
    quad(middle - wide, y - high, middle + wide, y + 2, BACK - 1, [1, 0.55, 0.16], 4.6 * on);
    quad(middle - wide, y + 2, middle + wide, y + high, BACK - 1, [1, 0.42, 0.09], 3.6 * on);
    // Every now and then someone goes by, and stops for a moment in the middle.
    const round = still ? 0.5 : (awake % 11) / 5;
    if (awake > 2.5 && round < 1) {
      const step = round < 0.4 ? round / 0.8 : round < 0.65 ? 0.5 : 0.5 + (round - 0.65) / 0.7;
      const x = middle - 30 + step * 60;
      const bob = round < 0.4 || round > 0.65 ? Math.abs(Math.sin(awake * 7)) * 1.4 : 0;
      const dark: Vec = [0.05, 0.02, 0.005];
      const inside = (v: number) => Math.max(middle - wide, Math.min(middle + wide, v));
      for (const [half, from, to] of [[5, -7, 3], [8.5, 3, high]]) {
        const [x0, x1] = [inside(x - half), inside(x + half)];
        if (x1 > x0) quad(x0, y + from - bob, x1, y + to, BACK - 2, dark, 0.4);
      }
    }
    quad(middle - 1.2, y - high, middle + 1.2, y + high, BACK - 4, stone, 0.03);
    quad(middle - wide, y - 3, middle + wide, y - 0.8, BACK - 4, stone, 0.03);
  }

  return {
    state,
    live,
    get brisk() { return brisk; },
    draw(facet: Facet) {
      if (state.flight) flying(facet, state.flight);
      else if (LIGHT && pit?.kind === 'light') home(facet);
      else creature(facet);
    },
    /** The light it gives, and the glow around it. */
    light(): { at: Vec; color: Vec; wide: number } {
      const { kind, middle } = pit!;
      if (state.flight) {
        const { x, y, z, bright } = state.flight;
        return { at: [x, y, z - 30], color: [0.5 * bright, 1.9 * bright, 1.3 * bright], wide: 120 };
      }
      if (LIGHT && kind === 'light') return { at: [middle, windowY() + 14, BACK - 60], color: [1, 0.55, 0.2].map((v) => v * 2.6 * lit()) as Vec, wide: 150 };
      const bright = Math.max(0, up) * 0.9 * (0.4 + 0.6 * blink) * (1 + state.gulp * 0.5);
      return { at: [middle, top - 30 + state.drop, depth() - 40], color: [0.6 * bright, bright, 0.85 * bright], wide: 60 };
    },
  };
}
