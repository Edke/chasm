/**
 * The chasm that divides the front page. It runs through every visible
 * `[data-rift]` element, an empty grid column: two faceted walls that fit each
 * other, as in the logo. This shapes them and moves the stones between them,
 * and rift-gl.ts draws it all, or rift-flat.ts where there is no WebGL 2.
 */
import type { Felt } from './bridges';
import { WAKES, WAKES_NEXT, type Dweller } from './dweller';
import type { drawnFlat } from './rift-flat';
import { drawn, type Isle, type Row, type Scene } from './rift-gl';
import { call, canKnock, crack, knock, scrape } from './sound';
import { SIZE, lane, radius, settled, tumble, type Chute, type Fork, type Place, type Point, type Stone, type Surface } from './tumble';

interface Anchor {
  top: number; bottom: number; left: number; right: number; calm: boolean;
  /** How many chutes it splits into here, and how much room they have. */
  fork?: { count: number; left: number; right: number };
}
/** The stone that times the apps, which falls without touching the walls. */
interface Timed { x: number; y: number; speed: number; pull: number; until: number }
/** The canvas reaches this far to the right of the chasm, where rocks are thrown from. */
const BESIDE = 90;
/** How a stone in the hand is turned, as the one on the button is. */
const HELD = 0.35;

export interface Mark { y: number; ours: boolean }
/** How the creature in the pit is. */
export type Mood = 'asleep' | 'awake' | 'eating' | 'hungry' | 'nearly' | 'leaving' | 'gone' | 'back';

const STORE = 'chasm-heap';
/** What a stone needs between the walls, also where they run askew. */
const PASSAGE = SIZE * 5;

const clamp = (v: number, low = 0, high = 1) => Math.max(low, Math.min(high, v));

/** The same numbers on every visit, so that the rock keeps its shape. */
function random(seed: number) {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/**
 * `landed` hears how many stones are at the bottom, at first and whenever that
 * changes, whether more are on their way, and how the creature is where there
 * is one. `feel` is called for all that one does on the way. It returns whether something took the push.
 */
export function mount(frame: HTMLElement, landed: (count: number, more: boolean, mood?: Mood) => void, feel: (felt: Felt) => boolean) {
  const wide = matchMedia('(min-width: 66rem)');
  const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
  const stage = frame.querySelector<HTMLElement>('.workspace .stage');

  let anchors: Anchor[] = [];
  let rows: Row[] = [];
  let isles: Isle[] = [];
  let forks: Fork[] = [];
  let basinPts: Point[] = [];
  let height = 0;
  let width = 0;
  let offset = 0;
  let frameTop = 0;
  let frameLeft = 0;
  let cover: [number, number] | undefined;
  let open = still ? 1 : 0;
  let floor = Infinity;
  let light: Point | undefined;
  let marks: Mark[] = [];
  let timed: Timed | undefined;
  let resident: Dweller = 'creature';
  let lyingVersion = 0;

  let solid: ReturnType<typeof drawn>;
  let plain: ReturnType<typeof drawnFlat> | undefined;
  /** Draws anew what is between two heights of the page, or all of it. */
  const paint = (from?: number, to?: number) => (solid ?? plain)?.ask(from, to);
  let last = 0;
  let ticking = false;
  let chute: Chute = { left: [], right: [], floor: [], islands: [], forks: [] };
  const falling: Stone[] = [];
  /** The stone in the visitor's hand, which only grows until it is dropped. */
  let held: Stone | undefined;
  let lying: Stone[] = [];
  /** Where the stones at rest lie, which holds when the page changes its size. */
  let places: Place[] = JSON.parse(localStorage.getItem(STORE) ?? '[]');
  let placesDirty = false;
  let saveTimer = 0;
  /** Asked before each step. While one returns true, it moves the stones instead of the physics. */
  const steers = new Set<(dt: number) => boolean>();
  const fallingWithHeld: Stone[] = [];

  const sceneObj: Scene = {
    rows,
    isles,
    basin: basinPts,
    floor,
    height,
    offset,
    width,
    frameTop,
    open,
    light,
    falling,
    lying,
    lyingVersion,
    flat: [],
    dweller: resident,
    den: { x: 0, roof: 0 },
    bands: undefined,
    cover: undefined,
    middle(from, to) {
      let sum = 0;
      let all = 0;
      for (let i = 0; i < anchors.length; i++) {
        const a = anchors[i];
        const part = Math.max(0, Math.min(to, a.bottom) - Math.max(from, a.top));
        sum += part * ((a.left + a.right) / 2);
        all += part;
      }
      return all ? sum / all : at((from + to) / 2).x;
    },
  };

  function currentScene(): Scene {
    sceneObj.rows = rows;
    if (held) {
      fallingWithHeld.length = falling.length + 1;
      for (let i = 0; i < falling.length; i++) fallingWithHeld[i] = falling[i];
      fallingWithHeld[falling.length] = held;
      sceneObj.falling = fallingWithHeld;
    } else {
      sceneObj.falling = falling;
    }
    sceneObj.isles = isles;
    sceneObj.basin = basinPts;
    sceneObj.floor = floor;
    sceneObj.height = height;
    sceneObj.offset = offset;
    sceneObj.width = width;
    sceneObj.frameTop = frameTop;
    sceneObj.open = open;
    sceneObj.light = light;
    sceneObj.lying = lying;
    sceneObj.lyingVersion = lyingVersion;
    sceneObj.dweller = resident;
    sceneObj.bands = wide.matches ? undefined : anchors;
    sceneObj.cover = cover;
    const flat = sceneObj.flat;
    flat.length = 0;
    for (let i = 0; i < marks.length; i++) {
      const m = marks[i];
      flat.push({ x: at(m.y).x, y: m.y, turn: m.y * 0.05, ours: m.ours, glow: false });
    }
    if (timed) flat.push({ x: timed.x, y: timed.y, turn: timed.y * 0.05, ours: true, glow: true, speed: timed.speed });
    return sceneObj;
  }

  /** The middle of the chasm and half its width at a height of the page. */
  function at(y: number) {
    let before = anchors[0];
    for (const next of anchors) {
      if (y < next.top) {
        const t = clamp((y - before.bottom) / (next.top - before.bottom || 1));
        const from = [(before.left + before.right) / 2, before.right - before.left];
        const to = [(next.left + next.right) / 2, next.right - next.left];
        return { x: from[0] + (to[0] - from[0]) * t, room: from[1] + (to[1] - from[1]) * t, calm: before.calm && next.calm };
      }
      before = next;
      if (y <= next.bottom) break;
    }
    return { x: (before.left + before.right) / 2, room: before.right - before.left, calm: before.calm };
  }

  /** The ground at the bottom, from wall to wall. */
  function basin(): Point[] {
    const { x, room } = at(floor);
    return [[x - room / 2, floor - 26], [x - room * 0.24, floor - 4], [x + room * 0.22, floor - 2], [x + room / 2, floor - 30]];
  }

  /**
   * Splits the chasm into chutes that run apart, beside each other and back
   * together, between islands of the page's own ground. Returns where it ends.
   */
  function split({ bottom, left, right, fork }: Anchor, y0: number, rand: () => number) {
    const x = (left + right) / 2;
    const y1 = bottom - 12;
    // Half of what is between the rims, between the edges that stones hit, and at the end of the walls.
    const halves = [PASSAGE / 2 + 15, PASSAGE / 2 + 3, 6];
    const sway = 11;
    const { count } = fork!;
    const apart = (fork!.right - fork!.left - 2 * (halves[0] + sway + 3)) / (count - 1);
    // They leave the middle almost together, or its stones would miss the first, and come back one by one.
    const [parts, joins] = [12, 56];
    const chutes = Array.from({ length: count }, (_, k) => {
      const to = (k - (count - 1) / 2) * apart;
      // No wall is flatter than 45 degrees.
      const run = Math.abs(to) * 1.12 + 14;
      const last = k === count - 1;
      const [leaves, back] = [y0 + (last ? parts : 0), y1 - (last ? 0 : joins)];
      return { to, leaves, apart: leaves + run, turns: back - run, back };
    });
    const part = (k: number, y: number) => {
      const { leaves, apart: out, turns, back } = chutes[k];
      return clamp(Math.min((y - leaves) / (out - leaves), (back - y) / (back - turns)));
    };
    const ys = [y0, y1];
    for (const c of chutes) if (c.to) ys.push(c.leaves, (c.leaves + c.apart) / 2, c.apart, c.turns, (c.turns + c.back) / 2, c.back);
    const [from, until] = [Math.max(...chutes.map((c) => c.apart)), Math.min(...chutes.map((c) => c.turns))];
    const steps = Math.max(1, Math.round((until - from) / 66));
    for (let i = 1; i < steps; i++) ys.push(from + ((until - from) * (i + (rand() - 0.5) * 0.4)) / steps);
    ys.sort((a, b) => a - b);
    // Two that are almost at one height would make slivers.
    for (let i = ys.length - 2; i > 0; i--) if (ys[i + 1] - ys[i] < 16) ys.splice(i, 1);
    /** For each height, what the chutes have to the left and to the right of their middles. */
    const cuts = ys.map((y, i) =>
      chutes.map(({ to }, k) => {
        const p = part(k, y);
        const bend = ys[i] > from - 30 && ys[i] < until + 30 ? ((i + k) % 2 ? 1 : -1) * sway * (0.5 + rand() * 0.5) : 0;
        const middle = x + to * p + bend;
        const wide = halves.map((half, n) => half + (n ? 0 : rand() * 5));
        return { left: wide.map((half) => middle - half), right: wide.map((half) => middle + half) };
      }),
    );
    ys.forEach((y, i) => {
      const edge = (on: 'left' | 'right', n: number) => (on === 'left' ? Math.min : Math.max)(...cuts[i].map((c) => c[on][n]));
      rows.push({
        y,
        middle: x,
        rims: [edge('left', 0), edge('left', 1), edge('left', 2), edge('right', 2), edge('right', 1), edge('right', 0)],
      });
    });
    const tips: number[] = [];
    for (let k = 0; k + 1 < count; k++) {
      const gap = (y: number) => chutes[k + 1].to * part(k + 1, y) - chutes[k].to * part(k, y);
      // Where two chutes have run far enough apart, their walls part. The deeper the wall, the sooner.
      const tip = (start: number, down: 1 | -1) => halves.map((half): Point => {
        let y = start;
        while (gap(y) < half * 2) y += down;
        return [x + (chutes[k].to * part(k, y) + chutes[k + 1].to * part(k + 1, y)) / 2, y];
      });
      const [top, bottom] = [tip(y0, 1), tip(y1, -1)];
      tips.push(top[1][1]);
      const lines = ys.flatMap((y, i) => (y > top[0][1] + 14 && y < bottom[0][1] - 14 ? [{ y, left: cuts[i][k].right, right: cuts[i][k + 1].left }] : []));
      isles.push({ top, bottom, lines });
    }
    // The outer chutes have one tip beside their mouth, and the others two.
    const mouths = chutes.map(({ to }, k) => x + to * part(k, Math.max(tips[k - 1] ?? 0, tips[k] ?? 0)));
    forks.push({ top: y0 - 130, bottom: Math.max(...tips) + 24, mouths, taken: mouths.map(() => 0) });
    return y1;
  }

  function shapeRows() {
    const rand = random(11);
    rows = [];
    isles = [];
    forks = [];
    const splits = anchors.filter((a) => a.fork);
    let side = 1;
    for (let y = -40; y < height + 160; ) {
      if (splits[0] && y > splits[0].top - 45) {
        const fork = splits.shift()!;
        const { x, room } = at(fork.top);
        const above = rows.at(-1);
        const half = PASSAGE / 2 + 3;
        const slack = above ? Math.max(Math.abs(x - half - above.rims[1]), Math.abs(x + half - above.rims[4])) + above.y : 0;
        y = split(fork, Math.max(fork.top + 10, slack), rand) + (62 + rand() * 40) * clamp(room / 110, 0.8, 1.35);
        continue;
      }
      const { x, room, calm } = at(y);
      const sway = room * (calm ? 0.05 : 0.17) * (0.55 + rand() * 0.45) * side;
      const half = room * (calm ? 0.42 : 0.3);
      const inner = 0.4 + rand() * 0.24;
      const lean = (rand() - 0.5) * 0.36;
      let near = x + sway - half * clamp(inner + lean, 0.2, 0.86);
      let far = x + sway + half * clamp(inner - lean, 0.2, 0.86);
      const short = Math.max(0, PASSAGE - (far - near)) / 2;
      near -= short;
      far += short;
      // No wall is flatter than 45 degrees, or stones would lie on it.
      const above = rows.at(-1);
      if (above) y = Math.max(y, above.y + Math.abs(near - above.rims[1]), above.y + Math.abs(far - above.rims[4]));
      rows.push({
        y,
        middle: x + sway,
        rims: [
          x + sway - half - rand() * room * 0.05,
          near,
          x + sway - half * (calm ? 0.3 : 0.14),
          x + sway + half * (calm ? 0.3 : 0.14),
          far,
          x + sway + half + rand() * room * 0.05,
        ],
      });
      side = -side;
      const from = y;
      // A long run, then a short cut back: the bolt in the logo.
      y += (side > 0 ? 95 + rand() * 75 : 38 + rand() * 34) * clamp(room / 110, 0.8, 1.35);
      // Where the column changes its width, so does the chasm, and it is
      // narrow for all of the narrow one.
      const next = anchors.findIndex((a, n) => n && a.top > from && Math.abs(a.right - anchors[n - 1].right) > 2);
      if (next > 0) {
        const { top, right } = anchors[next];
        const turn = right < anchors[next - 1].right ? top - 55 : top - 1;
        if (y > turn - 40) y = from < turn - 40 ? turn : top + 60;
      }
    }

    basinPts = basin();
    // Stones hit the edges of the near walls, and pass in front of the far ones.
    chute = {
      left: rows.map((r): Point => [r.rims[1], r.y + 16]),
      right: rows.map((r): Point => [r.rims[4], r.y + 16]),
      floor: basinPts,
      forks,
      islands: isles.map(({ top, bottom, lines }) => {
        const face = (on: 'left' | 'right') => [top[1], ...lines.map((l): Point => [l[on][1], l.y]), bottom[1]].map(([px, py]): Point => [px, py + 16]);
        return { left: face('left'), right: face('right') };
      }),
    };
    const [from, to] = lane(chute, at(floor).x, floor - 80);
    const x = (from + to) / 2;
    let roof = floor - 50;
    for (; roof > floor - 400; roof -= 4) {
      const [low, high] = lane(chute, x, roof);
      if (low > x - 29 || high < x + 29) break;
    }
    sceneObj.den = { x, roof };
  }

  function measure() {
    const origin = frame.getBoundingClientRect();
    frameTop = origin.top + scrollY;
    frameLeft = origin.left + scrollX;
    // Where the falling stones are between the walls, which are about to move.
    const between = falling.map((s) => {
      const [low, high] = lane(chute, s.x, s.y);
      return { s, part: (s.x - low) / (high - low), up: floor - s.y };
    });
    anchors = [...frame.querySelectorAll<HTMLElement>('[data-rift]')]
      .filter((el) => el.offsetParent)
      .map((el) => {
        const r = el.getBoundingClientRect();
        if (el.dataset.rift === 'floor') floor = r.bottom - origin.top - 46;
        const count = Number(el.dataset.fork ?? 1);
        const [left, right] = [r.left - origin.left, r.right - origin.left];
        return { top: r.top - origin.top, bottom: r.bottom - origin.top, left, right, calm: !!el.dataset.rift, fork: count > 1 ? { count, left, right } : undefined };
      });
    const outer = [Math.min(...anchors.map((a) => a.left)), Math.max(...anchors.map((a) => a.right))];
    anchors.forEach((a, n) => {
      if (!a.fork) return;
      // The chasm itself is as wide as above.
      const [middle, half] = [(a.left + a.right) / 2, (anchors[n - 1].right - anchors[n - 1].left) / 2];
      [a.left, a.right] = [middle - half, middle + half];
    });
    if (!wide.matches) floor = Infinity;
    // While the demo fills the screen, its window is not in its place.
    const away = !!stage?.closest('.big');
    if (stage && wide.matches && !away) {
      const sr = stage.getBoundingClientRect();
      // Inset so rounded corners and spring shudder stay uncovered.
      cover = [sr.top - origin.top + 20, sr.bottom - origin.top - 20];
    } else if (!away) cover = undefined;
    if (!anchors.length) return;
    height = origin.height;
    offset = outer[0] - 12;
    width = outer[1] + BESIDE - offset;
    shapeRows();
    solid?.shape();
    for (const { s, part, up } of between) {
      if (s.thrown) continue;
      s.leap = undefined;
      if (s.down && Number.isFinite(up) && floor < Infinity) s.y = floor - up;
      const [low, high] = lane(chute, s.x, s.y);
      s.x = clamp(low + part * (high - low), low + SIZE, high - SIZE);
    }
    const { x, room } = at(floor);
    // The page may have changed since they came to rest.
    if (placesDirty) flushSave();
    const stones = places.map(([across, up, turn]): Stone => ({ x: x + across * room, y: floor - up, turn, vx: 0, vy: 0, spin: 0, down: true }));
    const { lying: held, loose } = settled(stones, chute);
    lying = held;
    lyingVersion++;
    if (loose.length) {
      falling.push(...loose);
      places = held.map(place);
      if (still) finish();
      else go();
    }
    tell();
    paint();
  }

  /** Where the ear has something at `x`, from -1 on the left to 1 on the right. */
  const side = (x: number) => clamp(((x + frameLeft - scrollX) / innerWidth) * 2 - 1, -1, 1);

  /** How many screens a height of the page is from the one in view. */
  function away(y: number) {
    const seen = y + frameTop - scrollY;
    return Math.max(0, -seen, seen - innerHeight) / innerHeight;
  }

  /** Halfway between the walls that stones hit. */
  function middleOf(y: number) {
    const [from, to] = lane(chute, at(y).x, y);
    return (from + to) / 2;
  }

  function place(s: Stone): Place {
    const { x, room } = at(floor);
    return [(s.x - x) / room, floor - s.y, s.turn];
  }

  /** How many stones have reached the bottom. */
  const arrived = () => falling.reduce((sum, s) => sum + (s.down ? 1 : 0), lying.length);
  let told = 0;
  function tell() {
    told = arrived();
    const how = mood();
    // What it eats out of the air never arrives.
    const left = how === 'eating' ? falling.reduce((sum, s) => sum + (s.grains ?? 1), lying.length) : told;
    landed(left, falling.length > 0, how);
  }
  function mood(): Mood | undefined {
    const pit = solid?.pit;
    if (!pit || floor === Infinity) return;
    if (pit.flight) return 'leaving';
    if (pit.meal) return pit.begs ?? 'eating';
    if (pit.back) return 'back';
    const wakes = told >= (pit.left ? WAKES_NEXT : WAKES);
    if (wakes) pit.left = false;
    if (pit.stay || wakes) return 'awake';
    return pit.left ? 'gone' : 'asleep';
  }

  function flushSave() {
    if (saveTimer) {
      clearTimeout(saveTimer);
      saveTimer = 0;
    }
    if (!placesDirty) return;
    placesDirty = false;
    places = lying.map(place);
    localStorage.setItem(STORE, JSON.stringify(places));
  }

  /** Keeps the heap for the next visit. */
  function save() {
    lyingVersion++;
    placesDirty = true;
    if (!saveTimer) saveTimer = window.setTimeout(flushSave, 250);
    tell();
  }
  addEventListener('pagehide', flushSave);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) flushSave();
  });

  function move(seconds: number, heard: boolean) {
    let pitTop = floor - 60;
    for (let i = 0; i < lying.length; i++) {
      const y = lying[i].y - 20;
      if (y < pitTop) pitTop = y;
    }
    const sx = scrollX;
    const sy = scrollY;
    const iw = innerWidth;
    const ih = innerHeight;
    const invIh = 1 / (ih || 1);
    const invIw = 1 / (iw || 1);
    const fastSide = (x: number) => clamp(((x + frameLeft - sx) * invIw) * 2 - 1, -1, 1);
    const fastAway = (y: number) => {
      const seen = y + frameTop - sy;
      return Math.max(0, -seen, seen - ih) * invIh;
    };
    tumble(
      falling,
      lying,
      chute,
      seconds,
      (s, speed, on) => {
        if (!s.cold) solid?.chip(s, speed);
        // A rock counts once it is in pieces.
        if (!s.down && (s.grains ?? 1) === 1 && (on === 'floor' || (on === 'stone' && s.y > pitTop))) s.down = true;
        if (!heard) return;
        feel({ what: 'hit', x: s.x, y: s.y, speed, grains: s.grains ?? 1 });
        const force = clamp(speed / 900);
        if (canKnock(force)) knock({ force, depth: clamp(s.y / height), away: fastAway(s.y), side: fastSide(s.x), voice: s.voice, grains: s.grains, on });
      },
      (s) => {
        s.down = true;
        lying.push(s);
        if (s.y - 20 < pitTop) pitTop = s.y - 20;
        if (!s.cold) solid?.rest(s);
        s.cold = false;
        save();
      },
      (rock) => {
        const grains = rock.grains!;
        solid?.burst(rock);
        if (!heard) return;
        crack({ force: clamp(0.35 + grains / 20), depth: clamp(rock.y / height), away: fastAway(rock.y), side: fastSide(rock.x), grains });
        // The page feels the big ones, while they can be seen.
        const taken = feel({ what: 'break', x: rock.x, y: rock.y, speed: Math.hypot(rock.vx, rock.vy), grains });
        const jolt = taken || fastAway(rock.y) ? 0 : Math.min(7, grains * 0.45);
        if (jolt > 1) {
          const by = (x: number, y: number) => ({ translate: `${x * jolt}px ${y * jolt}px` });
          frame.animate([by(0, 0), by(-0.5, 1), by(0.6, -0.6), by(-0.3, 0.35), by(0.1, -0.1), by(0, 0)], { duration: 170 + grains * 9 });
        }
      },
    );
  }

  /** Lets the stones fall at once, for visitors who prefer reduced motion. */
  function finish() {
    for (let i = 0; i < 3600 && falling.length; i++) move(1 / 60, false);
  }

  const beforeS: Stone[] = [];
  const beforeY: number[] = [];

  function tick(now: number) {
    const dt = Math.min(0.05, (now - last) / 1000);
    last = now;
    const nBefore = falling.length;
    for (let i = 0; i < nBefore; i++) {
      beforeS[i] = falling[i];
      beforeY[i] = falling[i].y;
    }
    // Every one of them is asked, as they may keep count.
    let steered = false;
    for (const steer of steers) if (steer(dt)) steered = true;
    if (!steered) move(dt, true);
    let rubbing: Stone | undefined;
    let maxSlide = 0;
    for (let i = 0; i < falling.length; i++) {
      const s = falling[i];
      if ((s.slide ?? 0) > maxSlide) {
        maxSlide = s.slide!;
        rubbing = s;
      }
    }
    scrape(clamp(maxSlide / 700), rubbing ? away(rubbing.y) : 0, rubbing ? side(rubbing.x) : 0);
    for (let i = 0; i < nBefore; i++) {
      const s = beforeS[i];
      const y = beforeY[i];
      feel({ what: 'move', x: s.x, y: s.y, from: y, speed: Math.abs(s.vy), grains: s.grains ?? 1 });
      const beside = radius(s) + 12;
      paint(Math.min(y, s.y) - beside, Math.max(y, s.y) + beside);
    }
    beforeS.length = 0;
    beforeY.length = 0;
    if (timed) {
      const { y, speed } = timed;
      timed.speed += timed.pull * dt;
      timed.y = Math.min(timed.until, y + ((speed + timed.speed) / 2) * dt);
      const to = timed.y;
      if (to === timed.until) {
        solid?.end(timed.x, to);
        timed = undefined;
      }
      paint(y - speed * 0.05 - 20, to + 20);
    }
    if (arrived() !== told) tell();
    ticking = falling.length > 0 || !!timed || steered;
    if (ticking) requestAnimationFrame(tick);
  }
  function go() {
    if (ticking) return;
    ticking = true;
    last = performance.now();
    requestAnimationFrame(tick);
  }

  window.addEventListener('pointermove', (event) => {
    if (event.pointerType === 'touch') return;
    const px = event.clientX - (frameLeft - scrollX);
    const py = event.clientY - (frameTop - scrollY);
    if (light) {
      light[0] = px;
      light[1] = py;
    } else light = [px, py];
    if (plain) plain.shine(py);
    else paint();
  });

  measure();
  solid = drawn(frame, currentScene, call);
  if (solid) solid.shape();
  else {
    void import('./rift-flat').then(({ drawnFlat }) => {
      plain = drawnFlat(frame, currentScene);
      paint();
    });
  }
  tell();
  paint();
  new ResizeObserver(measure).observe(frame);
  if (!still) {
    const start = performance.now();
    const part = (now: number) => {
      const t = clamp((now - start) / 1100);
      open = 1 - (1 - t) ** 4;
      paint();
      if (t < 1) requestAnimationFrame(part);
    };
    requestAnimationFrame(part);
  }

  const topOf = (el: Element) => el.getBoundingClientRect().top + scrollY - frameTop;
  const middleOn = (el: Element): Point => {
    const box = el.getBoundingClientRect();
    return [box.left + box.width / 2 - (frameLeft - scrollX) - frame.clientLeft, topOf(el) + box.height / 2];
  };
  return {
    /** The middle of the stones that fall. */
    get latest() { return falling.length ? falling.reduce((sum, s) => sum + s.y, 0) / falling.length : undefined; },
    /** Whether the light of a falling stone throws shadows. */
    shade: (on: boolean) => solid?.shade(on),
    /** Splits the chasm into so many chutes where the page has it fork. */
    fork(count: number) {
      const el = frame.querySelector<HTMLElement>('[data-fork]')!;
      if (Number(el.dataset.fork) === count) return;
      el.dataset.fork = String(count);
      measure();
    },
    /** Who lives in the pit, once there are enough stones. */
    house(who: Dweller) {
      resident = who;
      paint();
    },
    /** Lets just enough stones fall into the pit to wake it. */
    fill() {
      this.rain((solid?.pit?.left ? WAKES_NEXT : WAKES) - lying.length - falling.length, floor - 330);
    },
    /** Lets stones fall from inside the chasm, one above the other from `y` up. */
    rain(count: number, y: number) {
      for (let i = 0; i < count; i++) {
        const from = y - i * 26;
        falling.push({ x: middleOf(from), y: from, vx: Math.random() * 60 - 30, vy: 200, turn: Math.random() * 6, spin: Math.random() * 8 - 4, voice: Math.random() });
      }
      go();
    },
    // What easter eggs hold on to.
    frame,
    falling,
    get lying() { return lying; },
    get floor() { return floor; },
    get pit() { return solid?.pit; },
    steers,
    save,
    /** Says how many stones there are and what the creature is up to. */
    tell,
    go,
    /** From wall to wall at a height, in the part of the chasm where `x` is. */
    lane: (x: number, y: number) => lane(chute, x, y),
    /** The closest to `x` that a stone can be at a height. */
    within(x: number, y: number) {
      const [low, high] = lane(chute, x, y);
      return clamp(x, low + SIZE, high - SIZE);
    },
    /** Leaves crumbs of a stone that was crushed. One of them flies `out`, and the others fall. */
    crumble: (s: Stone, out: boolean) => solid?.crumble(s, out),
    away,
    /** The edges of the walls, from the top of the page down. */
    get rows() { return rows; },
    /** The walls as the stones meet them, made anew when the page changes its size. */
    get chute() { return chute; },
    /** What flies through the chasm is felt and heard there as a stone would be. `from` is the height it was at. */
    felt(s: Stone, from: number, hit?: { speed: number; on: Surface }) {
      const grains = s.grains ?? 1;
      if (!hit) return void feel({ what: 'move', x: s.x, y: Math.max(from, s.y), from: Math.min(from, s.y), speed: Math.abs(s.vy), grains });
      solid?.chip(s, hit.speed);
      feel({ what: 'hit', x: s.x, y: s.y, speed: hit.speed, grains });
      knock({ force: clamp(hit.speed / 900), depth: clamp(s.y / height), away: away(s.y), side: side(s.x), voice: 0.2, grains, on: hit.on });
    },
    /** Draws anew after stones of the heap have changed. */
    show() {
      lyingVersion++;
      paint();
    },
    /** Draws anew without marking the heap dirty. */
    paint() {
      paint();
    },
    /** The center of an element in the frame's coordinates. */
    atElement(el: Element): Point {
      return middleOn(el);
    },
    /** Chips fly off a stone that is hit at a speed. */
    chipped: (s: Stone, speed: number) => solid?.chip(s, speed),
    burst: (s: Stone) => solid?.burst({ ...s, grains: s.grains ?? 1 }),
    /** Where something at the depth of the stones is seen on the page. */
    seen: (x: number, y: number): Point => solid?.seen(x, y) ?? [x, y],
    /** Takes all stones away. */
    clear() {
      falling.length = lying.length = 0;
      save();
      paint();
    },
    /** Shows a stone of so many pebbles over `from`, to be dropped from there. Returns false if only the page can draw one. */
    hold(from: Element | Point, grains: number) {
      if (!solid) return false;
      const [x, y] = Array.isArray(from) ? from : middleOn(from);
      if (!held) held = { x, y, vx: 0, vy: 0, turn: HELD, spin: 0, voice: Math.random(), thrown: true, grains };
      else {
        held.x = x;
        held.y = y;
        held.grains = grains;
      }
      const beside = radius(held) + 12;
      paint(y - beside, y + beside);
      return true;
    },
    /** Puts the stone in the hand away. */
    unhand() {
      held = undefined;
      paint();
    },
    /** Throws a stone of so many pebbles over the rim from `from`. It falls through the whole page. */
    drop(from: Element, grains = 1) {
      const [x, y] = held ? [held.x, held.y] : middleOn(from);
      const stone = held ?? { turn: Math.random() * 6, voice: Math.random(), thrown: true };
      held = undefined;
      falling.push(Object.assign(stone, { x, y, grains, vx: -210 - Math.random() * 120, vy: -170 - Math.random() * 60, spin: -4 - Math.random() * 6 }));
      if (!still) return go();
      finish();
      paint();
    },
    /** Drops a stone from the top of `shaft`, with `pull` in pixels per second squared. */
    time(shaft: Element, pull: number, distance: number) {
      const y = topOf(shaft);
      timed = { x: at(y).x, y, speed: 0, pull, until: y + distance };
      go();
    },
    mark(shaft: Element, atMarks: { y: number; ours: boolean }[]) {
      const y = topOf(shaft);
      marks = atMarks.map((m) => ({ ...m, y: y + m.y }));
      paint(y - 40, y + shaft.clientHeight + 40);
    },
  };
}

export type Rift = ReturnType<typeof mount>;
