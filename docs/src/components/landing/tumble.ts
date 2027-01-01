/**
 * The physics of the stones: six-sided rigid bodies that fall, bounce, spin
 * and slide on the walls that rift.ts draws, and on each other. A rock that is
 * too big for the chute breaks where it hits, until only pebbles are left.
 */
export type Point = [x: number, y: number];

/** Where a stone lies: from the middle in widths of the floor, from the floor, and its turn. */
export type Place = [across: number, up: number, turn: number];

export interface Stone {
  x: number;
  y: number;
  vx: number;
  vy: number;
  turn: number;
  spin: number;
  /** Has reached the bottom, though it may still roll there. */
  down?: boolean;
  /** How many pebbles it is made of, which it breaks into. One if not given. */
  grains?: number;
  /** Seconds since it was let go or broke off. */
  age?: number;
  /** From 0 to 1, what sets its sound apart from the others'. */
  voice?: number;
  /** How fast it slides along what it touches. */
  slide?: number;
  /** The chute that it picked at a fork. */
  pick?: number;
  /** In the air over the rim, before it is between the walls. */
  thrown?: boolean;
  /** Falls again after it lay in the heap, and doesn't glow. */
  cold?: boolean;
  /** Jumps through the air before everything else, until it comes down past this height. */
  leap?: number;
  /** Where it was, and the seconds since, while it hardly moves. */
  still?: { x: number; y: number; since: number };
}

export type Surface = 'left' | 'right' | 'floor' | 'stone';

export interface Chute {
  /** Both walls from the top down, each with one x for every y. */
  left: Point[];
  right: Point[];
  /** The ground from left to right, with one y for every x. */
  floor: Point[];
  /** Rock that stands in the chute and splits it, from the top down. */
  islands: Island[];
  forks: Fork[];
  /** Edges that move, with where their ends are as the stones begin to move and how fast they go. */
  jaws?: Jaw[];
}

export interface Jaw { a: Point; b: Point; va: Point; vb: Point }

/** Where stones pick one of several chutes: the middle of each at its mouth, and how many took it. */
export interface Fork { top: number; bottom: number; mouths: number[]; taken: number[] }

/** Both faces of an island, which meet in a tip at either end. */
export interface Island { left: Point[]; right: Point[] }

export const SIZE = 8;
const SHAPE = [1, 0.86, 1.04, 0.82, 0.98, 0.9];
const COS6 = SHAPE.map((_, i) => Math.cos((i / 6) * Math.PI * 2));
const SIN6 = SHAPE.map((_, i) => Math.sin((i / 6) * Math.PI * 2));
const GRAVITY = 2600;
const STEP = 1 / 480;
const BOUNCE = 0.5;
const FRICTION = 0.22;
/** How often stones that press on each other are parted in a step. A pile that moves sinks into itself with fewer. */
const PARTS = 2;
/** The most pebbles that get through the chute in one piece. */
const FITS = 2;
/** Seconds that a piece holds before it can break again. */
const HOLDS = 0.11;

/** Half the width of a stone. */
export const radius = (s: { grains?: number }) => (s.grains === undefined || s.grains === 1 ? SIZE : SIZE * Math.sqrt(s.grains));
/** Two stones touch at this distance. */
const reach = (a: Stone, b: Stone) => (radius(a) + radius(b)) * 0.93;

const HASH_CELL = 40;
const INV_CELL = 1 / HASH_CELL;
const HASH_DIM = 32;
const HASH_MASK = HASH_DIM - 1;
const HASH_SIZE = HASH_DIM * HASH_DIM;

interface SpatialGrid {
  stamp: Int32Array;
  head: Int32Array;
  next: Int32Array;
  gen: number;
}
const makeGrid = (): SpatialGrid => ({
  stamp: new Int32Array(HASH_SIZE),
  head: new Int32Array(HASH_SIZE),
  next: new Int32Array(512),
  gen: 0,
});
const lyingGrid = makeGrid();
const fallingGrid = makeGrid();

function gridClear(g: SpatialGrid, cap: number) {
  if (cap > g.next.length) {
    let n = g.next.length;
    while (n < cap) n *= 2;
    g.next = new Int32Array(n);
  }
  if (++g.gen >= 0x7fffffff) {
    g.stamp.fill(0);
    g.gen = 1;
  }
}

function gridInsert(g: SpatialGrid, idx: number, x: number, y: number) {
  const h = (Math.floor(x * INV_CELL) & HASH_MASK) | ((Math.floor(y * INV_CELL) & HASH_MASK) << 5);
  g.next[idx] = g.stamp[h] === g.gen ? g.head[h] : -1;
  g.stamp[h] = g.gen;
  g.head[h] = idx;
}

/** The outline of a stone. */
export const corners = ({ x, y, turn }: { x: number; y: number; turn: number }, size: number) => {
  const [ct, st] = [Math.cos(turn) * size, Math.sin(turn) * size];
  return SHAPE.map((r, i): Point => [x + (ct * COS6[i] - st * SIN6[i]) * r, y + (st * COS6[i] + ct * SIN6[i]) * r]);
};

/** Scratch buffer for a stone's 6 corners (x0, y0, ..., x5, y5) to avoid per-step allocations. */
const poly = new Float64Array(12);
function fillCorners(s: Stone, size: number) {
  const ct = Math.cos(s.turn);
  const st = Math.sin(s.turn);
  for (let i = 0; i < 6; i++) {
    const r = size * SHAPE[i];
    poly[i * 2] = s.x + (ct * COS6[i] - st * SIN6[i]) * r;
    poly[i * 2 + 1] = s.y + (st * COS6[i] + ct * SIN6[i]) * r;
  }
}

/** Index `low` of the segment `[line[low], line[low + 1]]` beside `value` along `axis`. */
function besideIndex(line: Point[], value: number, axis: 0 | 1): number {
  let low = 0;
  let high = line.length - 1;
  while (high - low > 1) {
    const middle = (low + high) >> 1;
    if (line[middle][axis] <= value) low = middle;
    else high = middle;
  }
  return low;
}

/** The part of a line, sorted along `axis`, that is beside `value`. */
function beside(line: Point[], value: number, axis: 0 | 1): [Point, Point] {
  const low = besideIndex(line, value, axis);
  return [line[low], line[low + 1]];
}

/**
 * Pushes a stone off what it touches at `px`, `py`, where `nx`, `ny` points
 * away from the surface. Returns the speed of the hit.
 */
function hit(s: Stone, rad: number, px: number, py: number, nx: number, ny: number, depth: number) {
  // Resistance to being turned, of a hexagon with a mass of 1.
  const inertia = 0.42 * rad * rad;
  s.x += nx * depth * 0.6;
  s.y += ny * depth * 0.6;
  const rx = px - s.x;
  const ry = py - s.y;
  const vx = s.vx - s.spin * ry;
  const vy = s.vy + s.spin * rx;
  const speed = -(vx * nx + vy * ny);
  if (speed <= 0) return 0;
  const arm = rx * ny - ry * nx;
  // A slow touch doesn't bounce, or a stone would never come to rest.
  const push = ((1 + (speed > 45 ? BOUNCE : 0)) * speed) / (1 + (arm * arm) / inertia);
  const tx = -ny;
  const ty = nx;
  const across = rx * ty - ry * tx;
  const tangent = Math.abs(vx * tx + vy * ty);
  if (tangent > (s.slide ?? 0)) s.slide = tangent;
  const slide = -(vx * tx + vy * ty) / (1 + (across * across) / inertia);
  const rub = Math.max(-FRICTION * push, Math.min(FRICTION * push, slide));
  s.vx += nx * push + tx * rub;
  s.vy += ny * push + ty * rub;
  s.spin += (arm * push + across * rub) / inertia;
  return speed;
}

/** Keeps a stone on its side of a wall. `side` is 1 for the left wall, -1 for the right. */
function wall(s: Stone, line: Point[], side: 1 | -1, rad: number) {
  const maxR = rad * 1.05;
  const minY = s.y - maxR;
  const maxY = s.y + maxR;
  const lineStartY = line[0][1];
  const lineEndY = line[line.length - 1][1];
  if (maxY < lineStartY || minY > lineEndY) return 0;
  const midIdx = besideIndex(line, s.y, 1);
  const ma = line[midIdx];
  const mb = line[midIdx + 1];
  if (minY >= ma[1] && maxY <= mb[1]) {
    const extreme = side === 1 ? (ma[0] > mb[0] ? ma[0] : mb[0]) : (ma[0] < mb[0] ? ma[0] : mb[0]);
    if ((extreme - s.x) * side + maxR <= 0) return 0;
  }
  let hardest = 0;
  fillCorners(s, rad);
  for (let i = 0; i < 6; i++) {
    const px = poly[i * 2];
    const py = poly[i * 2 + 1];
    if (py < lineStartY || py > lineEndY) continue;
    const idx = py >= ma[1] && py <= mb[1] ? midIdx : besideIndex(line, py, 1);
    const a = line[idx];
    const b = line[idx + 1];
    const at = a[0] + ((b[0] - a[0]) * (py - a[1])) / (b[1] - a[1]);
    const into = (at - px) * side;
    if (into <= 0) continue;
    const dx = b[0] - a[0];
    const dy = b[1] - a[1];
    const inv = side / Math.sqrt(dx * dx + dy * dy);
    const nx = dy * inv;
    const ny = -dx * inv;
    const h = hit(s, rad, px, py, nx, ny, into * Math.abs(nx));
    if (h > hardest) hardest = h;
  }
  // An edge of rock can also poke into a side of the stone.
  const rad2 = rad * rad;
  for (let e = 0; e < 2; e++) {
    const edge = line[midIdx + e];
    const ex = edge[0] - s.x;
    const ey = edge[1] - s.y;
    if (ex * ex + ey * ey > rad2) continue;
    fillCorners(s, rad);
    let least = Infinity;
    let n0 = 0;
    let n1 = 0;
    for (let i = 0; i < 6; i++) {
      const ax = poly[i * 2];
      const ay = poly[i * 2 + 1];
      const j = (i + 1) % 6;
      const dx = poly[j * 2] - ax;
      const dy = poly[j * 2 + 1] - ay;
      const inv = 1 / Math.sqrt(dx * dx + dy * dy);
      const nx = dy * inv;
      const ny = -dx * inv;
      const inside = -((edge[0] - ax) * nx + (edge[1] - ay) * ny);
      if (inside < least) {
        least = inside;
        n0 = nx;
        n1 = ny;
      }
    }
    if (least > 0) {
      const h = hit(s, rad, edge[0], edge[1], -n0, -n1, least);
      if (h > hardest) hardest = h;
    }
  }
  return hardest;
}

/** Keeps a stone off an edge that moves, `t` seconds after it began to. */
function jaw(s: Stone, rad: number, { a, b, va, vb }: Jaw, t: number, r: number) {
  const ax = a[0] + va[0] * t;
  const ay = a[1] + va[1] * t;
  const bx = b[0] + vb[0] * t;
  const by = b[1] + vb[1] * t;
  // Fast AABB reject
  if (s.x < (ax < bx ? ax : bx) - r || s.x > (ax > bx ? ax : bx) + r) return;
  if (s.y < (ay < by ? ay : by) - r || s.y > (ay > by ? ay : by) + r) return;
  const ex = bx - ax;
  const ey = by - ay;
  const part = Math.max(0, Math.min(1, ((s.x - ax) * ex + (s.y - ay) * ey) / (ex * ex + ey * ey || 1)));
  const px = ax + ex * part;
  const py = ay + ey * part;
  const dx = s.x - px;
  const dy = s.y - py;
  const gap2 = dx * dx + dy * dy;
  if (gap2 >= r * r || gap2 === 0) return;
  const gap = Math.sqrt(gap2);
  const vx = va[0] + (vb[0] - va[0]) * part;
  const vy = va[1] + (vb[1] - va[1]) * part;
  s.vx -= vx;
  s.vy -= vy;
  hit(s, rad, px, py, dx / gap, dy / gap, r - gap);
  s.vx += vx;
  s.vy += vy;
}

function ground(s: Stone, line: Point[], rad: number) {
  let hardest = 0;
  fillCorners(s, rad);
  for (let i = 0; i < 6; i++) {
    const px = poly[i * 2];
    const py = poly[i * 2 + 1];
    const idx = besideIndex(line, px, 0);
    const a = line[idx];
    const b = line[idx + 1];
    const into = py - (a[1] + ((b[1] - a[1]) * (px - a[0])) / (b[0] - a[0]));
    if (into <= 0) continue;
    const dx = b[0] - a[0];
    const dy = b[1] - a[1];
    const inv = 1 / Math.sqrt(dx * dx + dy * dy);
    const nx = dy * inv;
    const ny = -dx * inv;
    const h = hit(s, rad, px, py, nx, ny, into * -ny);
    if (h > hardest) hardest = h;
  }
  return hardest;
}

/** Where a wall is at a height. */
export const across = (line: Point[], y: number) => {
  const idx = besideIndex(line, y, 1);
  const a = line[idx];
  const b = line[idx + 1];
  return a[0] + ((b[0] - a[0]) * (y - a[1])) / (b[1] - a[1]);
};

/** The middle of an island at a height, and of its tip beyond that. */
const heart = ({ left, right }: Island, y: number) => {
  const within = Math.max(left[0][1], Math.min(left[left.length - 1][1], y));
  return (across(left, within) + across(right, within)) / 2;
};

/** From wall to wall at a height, in the part of the chute where `x` is. */
export function lane({ left, right, islands }: Chute, x: number, y: number): [number, number] {
  let low = across(left, y);
  let high = across(right, y);
  for (const island of islands) {
    if (y < island.left[0][1] || y > island.left[island.left.length - 1][1]) continue;
    if (x < heart(island, y)) high = Math.min(high, across(island.left, y));
    else low = Math.max(low, across(island.right, y));
  }
  return [low, high];
}

/** Draws a stone towards the chute that it picks, so that all of them get some. */
function choose(s: Stone, forks: Fork[], dt: number) {
  let fork: Fork | undefined;
  for (let i = 0; i < forks.length; i++) {
    const f = forks[i];
    if (s.y > f.top && s.y < f.bottom) {
      fork = f;
      break;
    }
  }
  if (!fork) return (s.pick = undefined);
  if (s.pick === undefined) {
    const least = Math.min(...fork.taken);
    const free = fork.taken.flatMap((n, k) => (n === least ? [k] : []));
    s.pick = free[Math.floor(Math.random() * free.length)];
    fork.taken[s.pick]++;
  }
  s.vx += ((fork.mouths[s.pick] - s.x) * 170 - s.vx * 9) * dt;
}

/** Breaks a rock into pieces that lie between the walls and clear of all others. */
function shatter(rock: Stone, falling: Stone[], lying: Stone[], nearLying: boolean, chute: Chute): Stone[] {
  let left = rock.grains!;
  const count = Math.min(left, left > 7 ? 3 + Math.floor(Math.random() * 2) : 2);
  const pieces: Stone[] = [];
  const rockRad = radius(rock);
  const overlaps = (list: Stone[], piece: Stone) => {
    for (let k = 0; k < list.length; k++) {
      const o = list[k];
      if (o === rock) continue;
      const dx = o.x - piece.x;
      const dy = o.y - piece.y;
      const r = reach(o, piece);
      if (dx * dx + dy * dy < r * r) return true;
    }
    return false;
  };
  for (let i = count; i; i--) {
    const share = i === 1 ? left : Math.max(1, Math.min(left - i + 1, Math.round((left / i) * (0.6 + Math.random() * 0.8))));
    left -= share;
    const size = radius({ grains: share });
    const piece: Stone = { ...rock, grains: share, age: 0, still: undefined, pick: undefined, thrown: false, voice: Math.random(), turn: Math.random() * 6 };
    for (let n = 0; n < 160; n++) {
      // First where the rock was, then further and further up.
      piece.y = rock.y + (Math.random() * 1.3 - 1) * rockRad - Math.max(0, n - 30) * 1.2;
      const lanes = [piece.y - size, piece.y, piece.y + size].map((y) => lane(chute, rock.x, y));
      const low = Math.max(...lanes.map(([from]) => from)) + size;
      const high = Math.min(...lanes.map(([, to]) => to)) - size;
      piece.x = low < high ? low + Math.random() * (high - low) : (low + high) / 2;
      if (!overlaps(pieces, piece) && !overlaps(falling, piece) && (!nearLying || !overlaps(lying, piece))) break;
    }
    const out = 50 + Math.random() * 110;
    const angle = Math.atan2(piece.y - rock.y, piece.x - rock.x);
    piece.vx = rock.vx * 0.5 + Math.cos(angle) * out;
    piece.vy = rock.vy * 0.62 + Math.sin(angle) * out;
    piece.spin = rock.spin + (Math.random() - 0.5) * 16;
    pieces.push(piece);
  }
  return pieces;
}

/**
 * How much of the way out of each other a stone goes, and the other the rest,
 * where `ny` points from the other to it. The one below goes less far, so that a
 * pile holds what lies on it.
 */
const yields = (part: number, ny: number) => Math.max(0, Math.min(1, part - ny * 0.35));

const pile: Stone[] = [];

/** Parts the stones of a pile that moves, from the bottom up, and takes away the speed at which they press together. */
function spread(falling: Stone[]) {
  pile.length = 0;
  for (let i = 0; i < falling.length; i++) {
    const s = falling[i];
    if (!s.thrown && s.leap === undefined && (s.grains ?? 1) === 1) pile.push(s);
  }
  if (pile.length < 2) return;
  pile.sort((a, b) => b.y - a.y);
  const r = SIZE * 2 * 0.93;
  for (let n = 0; n < PARTS; n++) {
    for (let i = 0; i < pile.length; i++) {
      const s = pile[i];
      for (let k = i + 1; k < pile.length; k++) {
        const o = pile[k];
        const dy = o.y - s.y;
        // They are in order, but for how far they were just moved.
        if (dy < -r - 6) break;
        const dx = o.x - s.x;
        const gap2 = dx * dx + dy * dy;
        if (gap2 >= r * r || gap2 === 0) continue;
        const gap = Math.sqrt(gap2);
        const nx = dx / gap;
        const ny = dy / gap;
        const into = (r - gap) * 0.6;
        const give = yields(0.5, ny);
        o.x += nx * into * give;
        o.y += ny * into * give;
        s.x -= nx * into * (1 - give);
        s.y -= ny * into * (1 - give);
        const press = ((o.vx - s.vx) * nx + (o.vy - s.vy) * ny) / 2;
        if (press >= 0) continue;
        o.vx -= nx * press;
        o.vy -= ny * press;
        s.vx += nx * press;
        s.vy += ny * press;
      }
    }
  }
}

const stepBuf: Stone[] = [];
let wasmRun: ((
  falling: Stone[],
  lying: Stone[],
  chute: Chute,
  seconds: number,
  knock: (stone: Stone, speed: number, on: Surface) => void,
  rest: (stone: Stone) => void,
  broke: (rock: Stone) => void,
) => boolean) | null = null;
let wasmAsked = false;

function requestWasm() {
  if (wasmAsked || typeof WebAssembly === 'undefined') return;
  wasmAsked = true;
  void import('./tumble-wasm')
    .then(({ initTumbleWasm }) => initTumbleWasm())
    .then((runner) => { wasmRun = runner; })
    .catch(() => {});
}

/**
 * Moves the stones that fall by `seconds`. `lying` are the ones at rest, which
 * don't move again. `knock` hears of every hit, and `rest` of every stone that
 * has come to rest. `broke` hears of every rock that breaks.
 */
export function tumble(
  falling: Stone[],
  lying: Stone[],
  chute: Chute,
  seconds: number,
  knock: (stone: Stone, speed: number, on: Surface) => void,
  rest: (stone: Stone) => void,
  broke: (rock: Stone) => void = () => {},
) {
  if (!falling.length) return;
  if (wasmRun) {
    if (wasmRun(falling, lying, chute, seconds, knock, rest, broke)) return;
  } else {
    requestWasm();
  }
  let top = Infinity;
  for (let i = 0; i < lying.length; i++) if (lying[i].y < top) top = lying[i].y;
  top -= SIZE * 8;
  let floorTop = Infinity;
  for (let i = 0; i < chute.floor.length; i++) if (chute.floor[i][1] < floorTop) floorTop = chute.floor[i][1];
  for (let i = 0; i < falling.length; i++) falling[i].slide = 0;
  const { jaws } = chute;
  let jawTop = Infinity;
  if (jaws) for (const { a, b } of jaws) jawTop = Math.min(jawTop, a[1] - 40, b[1] - 40);

  const useLyingGrid = lying.length > 16;
  if (useLyingGrid) {
    gridClear(lyingGrid, lying.length + falling.length);
    for (let i = 0; i < lying.length; i++) gridInsert(lyingGrid, i, lying[i].x, lying[i].y);
  }
  let lyingGridBuilt = useLyingGrid;

  const rebuildFallingGrid = () => {
    gridClear(fallingGrid, falling.length);
    let maxR = SIZE;
    for (let k = 0; k < falling.length; k++) {
      const o = falling[k];
      if (o.thrown || o.leap !== undefined) continue;
      const r = radius(o);
      if (r > maxR) maxR = r;
      gridInsert(fallingGrid, k, o.x, o.y);
    }
    return maxR;
  };

  for (let left = seconds; left > 1e-6; left -= STEP) {
    const dt = Math.min(STEP, left);
    spread(falling);
    const nStep = falling.length;
    for (let i = 0; i < nStep; i++) stepBuf[i] = falling[i];
    let useFallGrid = nStep > 12;
    let fallGridDirty = useFallGrid;
    let orderIntact = true;
    let maxFallRad = SIZE;
    for (let si = 0; si < nStep; si++) {
      const s = stepBuf[si];
      s.vy += GRAVITY * dt;
      s.x += s.vx * dt;
      s.y += s.vy * dt;
      s.turn += s.spin * dt;
      s.age = (s.age ?? 0) + dt;
      if (s.leap !== undefined) {
        if (s.vy < 0 || s.y < s.leap) {
          const [low, high] = lane(chute, s.x, s.y);
          s.x = Math.max(low + SIZE, Math.min(high - SIZE, s.x));
          continue;
        }
        s.leap = undefined;
        fallGridDirty = true;
      }
      const grains = s.grains ?? 1;
      const big = grains > FITS;
      if (s.thrown) {
        const rightWall = across(chute.right, s.y);
        if (s.x + SIZE > rightWall && !(big && s.x < (rightWall + across(chute.left, s.y)) / 2 + SIZE)) continue;
        s.thrown = false;
        s.age = 0;
        fallGridDirty = true;
      }
      const rad = radius(s);
      const nearLying = s.y > top;
      if (big) {
        // It is wider than the chute, and hits both rims rather than fall between them.
        const [from, to] = lane(chute, s.x, s.y);
        const middle = (from + to) / 2;
        s.vx += (middle - s.x) * 40 * dt - s.vx * 6 * dt;
        let meets = false;
        if (nearLying) {
          for (let k = 0; k < lying.length; k++) {
            const o = lying[k];
            const dx = o.x - s.x;
            const dy = o.y - s.y;
            const r = reach(o, s);
            if (dx * dx + dy * dy < r * r) {
              meets = true;
              break;
            }
          }
        }
        if (!meets && s.y + rad >= floorTop) {
          meets = ground({ ...s }, chute.floor, rad) > 0;
        }
        let wedged = false;
        if (!meets && s.age > HOLDS) {
          fillCorners(s, rad);
          for (let c = 0; c < 6; c++) {
            const cx = poly[c * 2];
            const cy = poly[c * 2 + 1];
            const [low, high] = lane(chute, s.x, cy);
            if (cx < low || cx > high) {
              wedged = true;
              break;
            }
          }
        }
        if (meets || wedged) {
          falling.splice(falling.indexOf(s), 1, ...shatter(s, falling, lying, nearLying, chute));
          fallGridDirty = true;
          orderIntact = false;
          broke(s);
          continue;
        }
      }
      else if (chute.forks.length) choose(s, chute.forks, dt);
      let speed = 0;
      let on = 'left' as Surface;
      if (!big) {
        let h = wall(s, chute.left, 1, rad);
        if (h > speed) { speed = h; on = 'left'; }
        h = wall(s, chute.right, -1, rad);
        if (h > speed) { speed = h; on = 'right'; }
        for (let ii = 0; ii < chute.islands.length; ii++) {
          const island = chute.islands[ii];
          if (s.y + rad < island.left[0][1] || s.y - rad > island.left[island.left.length - 1][1]) continue;
          if (s.x < heart(island, s.y)) {
            h = wall(s, island.left, -1, rad);
            if (h > speed) { speed = h; on = 'right'; }
          } else {
            h = wall(s, island.right, 1, rad);
            if (h > speed) { speed = h; on = 'left'; }
          }
        }
        if (s.y + rad >= floorTop) {
          h = ground(s, chute.floor, rad);
          if (h > speed) { speed = h; on = 'floor'; }
        }
      }
      if (nearLying) {
        const r = (rad + SIZE) * 0.93;
        const r2 = r * r;
        const contact = rad * 0.93;
        if (lyingGridBuilt) {
          const qr = r + 1;
          const x0 = Math.floor((s.x - qr) * INV_CELL);
          const x1 = Math.floor((s.x + qr) * INV_CELL);
          const y0 = Math.floor((s.y - qr) * INV_CELL);
          const y1 = Math.floor((s.y + qr) * INV_CELL);
          const lgStamp = lyingGrid.stamp;
          const lgHead = lyingGrid.head;
          const lgNext = lyingGrid.next;
          const lgGen = lyingGrid.gen;
          for (let cy = y0; cy <= y1; cy++) {
            const row = (cy & HASH_MASK) << 5;
            for (let cx = x0; cx <= x1; cx++) {
              const h = (cx & HASH_MASK) | row;
              if (lgStamp[h] !== lgGen) continue;
              for (let k = lgHead[h]; k !== -1; k = lgNext[k]) {
                const other = lying[k];
                const dx = s.x - other.x;
                const dy = s.y - other.y;
                const gap2 = dx * dx + dy * dy;
                if (gap2 >= r2 || gap2 === 0) continue;
                const gap = Math.sqrt(gap2);
                const nx = dx / gap;
                const ny = dy / gap;
                const hs = hit(s, rad, s.x - nx * contact, s.y - ny * contact, nx, ny, r - gap);
                if (hs > speed) { speed = hs; on = 'stone'; }
              }
            }
          }
        } else {
          for (let k = 0; k < lying.length; k++) {
            const other = lying[k];
            const dx = s.x - other.x;
            const dy = s.y - other.y;
            const gap2 = dx * dx + dy * dy;
            if (gap2 >= r2 || gap2 === 0) continue;
            const gap = Math.sqrt(gap2);
            const nx = dx / gap;
            const ny = dy / gap;
            const hs = hit(s, rad, s.x - nx * contact, s.y - ny * contact, nx, ny, r - gap);
            if (hs > speed) { speed = hs; on = 'stone'; }
          }
        }
      }
      if (falling.length > 12) {
        useFallGrid = true;
        if (fallGridDirty) {
          maxFallRad = rebuildFallingGrid();
          fallGridDirty = false;
        }
        const qr = (rad + maxFallRad) * 0.93 + 5;
        const x0 = Math.floor((s.x - qr) * INV_CELL);
        const x1 = Math.floor((s.x + qr) * INV_CELL);
        const y0 = Math.floor((s.y - qr) * INV_CELL);
        const y1 = Math.floor((s.y + qr) * INV_CELL);
        const fgStamp = fallingGrid.stamp;
        const fgHead = fallingGrid.head;
        const fgNext = fallingGrid.next;
        const fgGen = fallingGrid.gen;
        const contact = rad * 0.93;
        for (let cy = y0; cy <= y1; cy++) {
          const row = (cy & HASH_MASK) << 5;
          for (let cx = x0; cx <= x1; cx++) {
            const h = (cx & HASH_MASK) | row;
            if (fgStamp[h] !== fgGen) continue;
            for (let k = fgHead[h]; k !== -1; k = fgNext[k]) {
              if (orderIntact && k <= si) continue;
              const other = falling[k];
              if (other === s) continue;
              const dx = s.x - other.x;
              const dy = s.y - other.y;
              const r = (rad + radius(other)) * 0.93;
              const gap2 = dx * dx + dy * dy;
              if (gap2 >= r * r || gap2 === 0) continue;
              const gap = Math.sqrt(gap2);
              const nx = dx / gap;
              const ny = dy / gap;
              const oGrains = other.grains ?? 1;
              const part = oGrains / (grains + oGrains);
              const give = yields(part, ny);
              const wasX = s.x;
              const wasY = s.y;
              const wasVx = s.vx;
              const wasVy = s.vy;
              s.vx -= other.vx;
              s.vy -= other.vy;
              const hs = hit(s, rad, s.x - nx * contact, s.y - ny * contact, nx, ny, r - gap);
              if (hs > speed) { speed = hs; on = 'stone'; }
              const jx = s.vx - (wasVx - other.vx);
              const jy = s.vy - (wasVy - other.vy);
              const mx = s.x - wasX;
              const my = s.y - wasY;
              s.vx = wasVx + jx * part;
              s.vy = wasVy + jy * part;
              s.x = wasX + mx * give;
              s.y = wasY + my * give;
              other.vx -= jx * (1 - part);
              other.vy -= jy * (1 - part);
              other.x -= mx * (1 - give);
              other.y -= my * (1 - give);
            }
          }
        }
      } else {
        const contact = rad * 0.93;
        for (let k = 0; k < falling.length; k++) {
          const other = falling[k];
          if (other === s || other.thrown || other.leap !== undefined) continue;
          const dx = s.x - other.x;
          const dy = s.y - other.y;
          const r = (rad + radius(other)) * 0.93;
          const gap2 = dx * dx + dy * dy;
          if (gap2 >= r * r || gap2 === 0) continue;
          const gap = Math.sqrt(gap2);
          const nx = dx / gap;
          const ny = dy / gap;
          const oGrains = other.grains ?? 1;
          const part = oGrains / (grains + oGrains);
          const give = yields(part, ny);
          const wasX = s.x;
          const wasY = s.y;
          const wasVx = s.vx;
          const wasVy = s.vy;
          s.vx -= other.vx;
          s.vy -= other.vy;
          const hs = hit(s, rad, s.x - nx * contact, s.y - ny * contact, nx, ny, r - gap);
          if (hs > speed) { speed = hs; on = 'stone'; }
          const jx = s.vx - (wasVx - other.vx);
          const jy = s.vy - (wasVy - other.vy);
          const mx = s.x - wasX;
          const my = s.y - wasY;
          s.vx = wasVx + jx * part;
          s.vy = wasVy + jy * part;
          s.x = wasX + mx * give;
          s.y = wasY + my * give;
          other.vx -= jx * (1 - part);
          other.vy -= jy * (1 - part);
          other.x -= mx * (1 - give);
          other.y -= my * (1 - give);
        }
      }
      if (jaws && !big && s.y > jawTop) {
        const jr = rad * 0.93;
        const jt = seconds - left;
        for (let k = 0; k < jaws.length; k++) jaw(s, rad, jaws[k], jt, jr);
      }
      if (!big && grains > 1 && s.age > HOLDS && (speed > 700 || (speed > 45 && (on === 'floor' || on === 'stone')))) {
        falling.splice(falling.indexOf(s), 1, ...shatter(s, falling, lying, nearLying, chute));
        fallGridDirty = true;
        orderIntact = false;
        broke(s);
        continue;
      }
      if (speed > 45) knock(s, speed, on);
      if (!s.still) {
        s.still = { x: s.x, y: s.y, since: 0 };
      } else {
        const sx = s.x - s.still.x;
        const sy = s.y - s.still.y;
        if (sx * sx + sy * sy > 6.25) {
          s.still.x = s.x;
          s.still.y = s.y;
          s.still.since = 0;
        }
      }
      s.still.since += dt;
      if (s.still.since > 0.3) {
        if (grains > 1) {
          falling.splice(falling.indexOf(s), 1, ...shatter(s, falling, lying, nearLying, chute));
          fallGridDirty = true;
          orderIntact = false;
          broke(s);
          continue;
        }
        falling.splice(falling.indexOf(s), 1);
        fallGridDirty = true;
        orderIntact = false;
        const prevLyingLen = lying.length;
        rest(s);
        if (lying.length > prevLyingLen) {
          if (s.y - SIZE * 8 < top) top = s.y - SIZE * 8;
          if (lyingGridBuilt) {
            if (lying.length > lyingGrid.next.length) {
              gridClear(lyingGrid, lying.length + 64);
              for (let i = 0; i < lying.length; i++) gridInsert(lyingGrid, i, lying[i].x, lying[i].y);
            } else {
              gridInsert(lyingGrid, lying.length - 1, s.x, s.y);
            }
          } else if (lying.length > 16) {
            gridClear(lyingGrid, lying.length + falling.length);
            for (let i = 0; i < lying.length; i++) gridInsert(lyingGrid, i, lying[i].x, lying[i].y);
            lyingGridBuilt = true;
          }
        }
      }
    }
  }
  stepBuf.length = 0;
}

/** Splits stones into those that lie on the ground, or on others that do, and those in the air. */
export function settled(stones: Stone[], { floor }: Chute) {
  const lying: Stone[] = [];
  const loose: Stone[] = [];
  const sorted = stones.slice().sort((a, b) => b.y - a.y);
  const maxReach = SIZE * 2 * 0.93 + 3;
  for (let i = 0; i < sorted.length; i++) {
    const s = sorted[i];
    const [a, b] = beside(floor, s.x, 0);
    const groundY = a[1] + ((b[1] - a[1]) * (s.x - a[0])) / (b[0] - a[0]);
    let held = s.y + SIZE * 1.5 > groundY;
    if (!held) {
      const sr = radius(s);
      for (let k = lying.length - 1; k >= 0; k--) {
        const o = lying[k];
        const dy = o.y - s.y;
        if (dy > maxReach) break;
        const dx = s.x - o.x;
        const r = (sr + radius(o)) * 0.93 + 3;
        if (dx * dx + dy * dy < r * r) {
          held = true;
          break;
        }
      }
    }
    (held ? lying : loose).push(s);
  }
  return { lying, loose };
}
