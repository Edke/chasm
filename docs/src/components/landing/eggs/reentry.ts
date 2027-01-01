import { hot, type Extra, type Flight } from '../dweller';
import { soar, spare, type Body, type Route } from '../flight';
import type { Rift } from '../rift';
import { call, crack, rumble } from '../sound';
import type { Surface } from '../tumble';
import { arm, type Point } from './arm';
import { clamp, ease, frames } from './egg';
import { grit, ground, spread } from './grit';

const mix = (a: number, b: number, t: number) => a + (b - a) * t;
const away = { x: 0, y: -4000 };
/** How it falls out of the air over the page, in pixels per second squared. */
const DROPS = 2700;
/** How fast it falls down the chasm, at first and at last, and how soon it is that fast again after a hit. */
const FAST = [1000, 3400];
const REGAINS = 14;
/** How large it is over the page, and its sides in the chasm. */
const NEAR = 104;
const SLIM = 36;
const BULK = 36 * 42;
/** How long it takes up, when it looks down, and when it falls. */
const LOOKS = 0.95;
const KNOWS = 1.25;
const FALLS = 1.95;
/** When it shows in the crater, comes out, shakes off what lies around it, and is itself again. */
const SHOWS = 1.15;
const RISES = 2.3;
const SHAKES = 3.9;
const ENDS = 5.4;

interface From {
  body: Body;
  path: () => Route;
  flight: Flight;
  /** Draws it over the page, as launch.ts does on its way to the logo. */
  show(at: Point, size: number, turn: number, look: Point, open: number, squash?: number): void;
  limb: Element;
  flyer: HTMLElement;
  /** What it was last drawn as: where, how large, how it leaned and how flat it was. */
  out: Point;
  size: number;
  lean: number;
  squash: number;
  /** How much larger things in the chasm are than on the page. */
  near: number;
  frameTop: number;
  follows: () => boolean;
}

/**
 * It comes out of the chasm too fast for the logo, hangs in the air until it
 * notices, and falls back all the way into the pit. There it cools down and
 * stays, for another try.
 */
export async function reentry(rift: Rift, signal: AbortSignal, from: From) {
  const pit = rift.pit!;
  const { body, flight, show, limb, flyer, out, near, frameTop } = from;
  const bits = grit(rift);
  const over = () => Object.assign(pit, { extra: undefined, rise: undefined, look: undefined, heat: 0, vivid: 0, size: 1, drop: 0, turn: 0, squash: 0, lids: 1 });
  signal.addEventListener('abort', over, { once: true });

  // Over the page it is no longer in the chasm, nor yet in the pit.
  const leaves = { x: body.x, y: body.y, speed: body.vy / near };
  Object.assign(flight, away, { trail: [], bright: 0 });
  rift.burst({ x: leaves.x, y: leaves.y + 10, vx: 0, vy: -700, turn: 0, spin: 0, voice: 0.5, grains: 9 });
  crack({ force: 0.8, depth: 0.05, grains: 9 });
  rumble(0);
  call('peek');

  // It brakes in the air while it comes closer, and hangs there.
  const peak = out[1] - 142;
  const brake = (out[1] - peak) / -leaves.speed;
  const aside = -34;
  const back: Point = rift.seen(leaves.x, leaves.y);
  const turns = from.lean > 0 ? 360 : -360;
  const height = (t: number) => mix(peak, out[1], Math.exp(-t / brake)) + Math.sin(Math.max(0, t - 0.3) * 3.4) * 3;
  const edge = height(FALLS);
  const flail = { phase: 0 };
  let size = from.size;
  let [x, y] = out;
  let fell = 0;
  await frames((now, dt) => {
    const t = now + 1 / 60;
    const fall = Math.max(0, t - FALLS);
    // First its feet go, and then all of it.
    fell = (DROPS * fall * fall) / 2;
    y = t < FALLS ? height(t) : edge + fell;
    const down = clamp((y - edge) / (back[1] - edge));
    const closer = ease(clamp(t / 0.55));
    size = t < FALLS ? mix(from.size, NEAR, closer) : mix(NEAR, SLIM / near, down ** 0.8);
    x = mix(out[0] + aside * ease(clamp(t / 0.8)), back[0], ease(down));
    const panic = clamp((t - KNOWS - 0.12) / 0.1);
    flail.phase += dt * 27;
    const turn = mix(from.lean, turns, 1 - (1 - clamp(t / 0.7)) ** 2) + (t > 0.7 ? -turns : 0) + Math.sin(t * 31) * 3 * panic * (1 - down);
    // To the logo that it missed, down, at the visitor, and down again.
    const look: Point = t < 0.45 ? [0, -1] : t < LOOKS ? [-1, -0.35] : t < KNOWS ? [0, 1] : t < KNOWS + 0.34 ? [0, 0] : [0, 1];
    const open = t < LOOKS ? 1 : Math.abs(t - KNOWS - 0.17) < 0.05 ? 0.1 : mix(1, 1.28, clamp((t - LOOKS) / 0.08));
    // It gets longer as it falls.
    const squash = mix(from.squash, 0, clamp(t / 0.15)) - 0.08 * down;
    show([x, y], size, turn, look, open, squash);
    const reach = panic * (1 - clamp((down - 0.35) / 0.45));
    limb.setAttribute('transform', `translate(${x} ${y}) rotate(${turn}) scale(${size / 62})`);
    limb.innerHTML = reach < 0.04 ? '' : [-1, 1].map((side) => {
      const swing = flail.phase + (side > 0 ? 2.2 : 0);
      const shoulder: Point = [side * 24, 8];
      const hand: Point = [shoulder[0] + side * (30 + Math.cos(swing) * 10) * reach, shoulder[1] - (8 + Math.sin(swing) * 30) * reach];
      const { back, front } = arm(shoulder, hand, Math.atan2(hand[1] - shoulder[1], hand[0] - shoulder[0]), side as 1 | -1, 0, reach);
      return back + front;
    }).join('');
    rift.paint();
    return down < 1;
  }, signal);
  limb.innerHTML = '';

  // Down the chasm. It is drawn there a frame later than on the page,
  // which shows it until then.
  const speed = Math.sqrt(2 * DROPS * fell);
  const pace0 = speed * near;
  Object.assign(body, { x: leaves.x, y: leaves.y + (y - back[1]) * near + pace0 / 30, vx: 0, vy: pace0 });
  let seen = scrollY;
  const bottom = document.documentElement.scrollHeight - innerHeight;
  const follow = (y: number, part: number) => {
    if (!from.follows()) return;
    seen += (clamp(frameTop + y - innerHeight * 0.45, 0, bottom) - seen) * Math.min(1, part);
    scrollTo({ top: seen, behavior: 'instant' });
  };
  const fallsFrom = body.y;
  const deep = ground(rift, pit.x) - fallsFrom;
  let turn = 0;
  let spin = 0.6;
  let wide = SLIM;
  let wince = 0;
  let part = 0;
  let sparked = 0;
  let first = true;
  const trail: Point[] = [[body.x, body.y]];
  const self = { x: 0, y: 0, vx: 0, vy: 0, turn: 0, spin: 0, grains: 4 };
  const land = () => {
    let top = ground(rift, body.x);
    for (const s of rift.lying) if (Math.abs(s.x - body.x) < 20) top = Math.min(top, s.y - 6);
    return top - 14;
  };
  pit.extra = bits;
  await frames((t, dt) => {
    if (first) {
      first = false;
      show([x, y + speed / 60], size, 0, [0, 1], 1.28, -0.08);
    } else {
      flyer.style.display = 'none';
      const was = body.y;
      const path = from.path();
      let hit: { speed: number; on: Surface } | undefined;
      const pace = mix(FAST[0], FAST[1], part);
      body.vy += (pace - body.vy) * (1 - Math.exp(-dt * REGAINS));
      soar(body, path, -pace, dt, (speed, on) => {
        if (speed > (hit?.speed ?? 0)) hit = { speed, on };
      });
      Object.assign(self, { x: body.x, y: body.y, vx: body.vx, vy: body.vy, turn });
      rift.felt(self, was);
      if (hit && hit.speed > 110) {
        const side = hit.on === 'left' ? -1 : 1;
        rift.felt({ ...self, x: body.x + side * 15, vy: -body.vy * 0.2 }, was, hit);
        spin = -side * Math.min(13, 3 + hit.speed / 60);
        if (hit.speed > 420) wince = 0.1;
      }
      const room = Math.min(SLIM, 2 * (13 + spare(body, path)));
      wide += (room - wide) * Math.min(1, dt * (room < wide ? 45 : 14));
      follow(was, dt * mix(5, 15, clamp(t / 0.6)));
    }
    part = clamp((body.y - fallsFrom) / deep);
    turn += spin * dt;
    spin *= Math.exp(-dt * 0.9);
    wince = Math.max(0, wince - dt);
    pit.heat = ease(clamp((part - 0.06) / 0.5));
    for (let far; (far = Math.hypot(body.x - trail[0][0], body.y - trail[0][1])) >= 7; ) {
      const [fx, fy] = trail[0];
      trail.unshift([fx + ((body.x - fx) * 7) / far, fy + ((body.y - fy) * 7) / far]);
    }
    trail.length = Math.min(trail.length, Math.round(mix(12, 64, pit.heat)));
    // However it is turned, it gives way to the walls beside it.
    const high = Math.min(wide * 1.5, BULK / wide);
    const across = Math.sin(turn) ** 2;
    Object.assign(flight, { x: body.x, y: body.y, turn, wide: mix(wide, high, across), high: mix(high, wide, across), z: 42, trail, bright: clamp(t / 0.3), open: wince ? 0.2 : 1.15, look: [0, 1] });
    if (t - sparked > 0.03) {
      sparked = t;
      for (let i = 0; i < 3; i++) bits.puff(body.x + spread(12), body.y - 12 - Math.random() * 50, spread(150), body.vy * 0.25, 5 + Math.random() * 6, 0.35 + Math.random() * 0.5, [1.5 * pit.heat, 0.55 + 0.1 * pit.heat, 0.35 * (1 - pit.heat)]);
    }
    bits.step(dt);
    rumble(0.25 + 0.75 * part);
    rift.paint();
    return body.y < land();
  }, signal);

  // It hits the ground, and what lies there is thrown up.
  const at: Point = [body.x, ground(rift, body.x)];
  const jolt = (i: number, n: number) => (1 - i / n) ** 2 * 15;
  rift.frame.animate(Array.from({ length: 13 }, (_, i) => ({ translate: `${spread(0.5) * jolt(i, 12)}px ${(i % 2 ? 1 : -0.8) * jolt(i, 12)}px` })), { duration: 620 });
  rumble(0);
  crack({ force: 1, depth: 1, grains: 32 });
  call('stamp', 12);
  rift.burst({ x: at[0], y: at[1] - 20, vx: 0, vy: -900, turn: 0, spin: 0, voice: 0.5, grains: 28 });
  const { lying, falling } = rift;
  for (const s of lying) {
    const beside = s.x - at[0];
    const force = Math.exp(-((beside / 60) ** 2));
    Object.assign(s, { still: undefined, vx: Math.sign(beside || 1) * (60 + 170 * Math.random()) * force, vy: -(260 + 520 * Math.random()) * (0.3 + 0.7 * force), spin: spread(14), cold: true });
    falling.push(s);
  }
  lying.length = 0;
  rift.save();
  rift.go();
  for (let i = 0; i < 34; i++) bits.shard(at[0] + spread(22), at[1] - 10, spread(330), -180 - Math.random() * 620, 2.5 + Math.random() * 5, 0.5 + Math.random() * 0.5, 1.4 + Math.random() * 1.4);
  for (let i = 0; i < 16; i++) bits.puff(at[0] + spread(20), at[1] - 14, spread(300), -40 - Math.random() * 120, 46 + Math.random() * 30, 1 + Math.random() * 0.9, [0.19, 0.16, 0.14]);

  // Slabs of the ground stand up around it.
  const slabs = Array.from({ length: 7 }, (_, i) => {
    const side = (i - 3) / 3;
    const x = at[0] + side * 52 + spread(4);
    return { x, z: 10 + 22 * (1 - side * side) * Math.random() + Math.abs(side) * 24, lean: side * 0.75 + spread(0.12), long: 26 + Math.random() * 12 + Math.abs(side) * 20, wide: 13 + Math.random() * 7, falls: Math.random() * 0.25, green: side > 0 };
  });
  let time = 0;
  let sink = 0;
  const crater: Extra['facets'] = (facet) => {
    const [r, g, b] = hot(0.85 * Math.exp(-time * 0.62));
    for (const s of slabs) {
      const up = Math.min(1, time / 0.07) * (1 + 0.25 * Math.exp(-time * 9) * Math.cos(time * 40));
      const gone = clamp((sink - s.falls) / 0.45);
      if (gone === 1) continue;
      // They tip over outwards, and slide down.
      const lean = s.lean + (Math.sign(s.lean || 1) * 1.5 - s.lean) * gone ** 2;
      const y = ground(rift, s.x) + 5 + 30 * gone ** 3;
      const long = s.long * up;
      const [tx, ty] = [s.x + Math.sin(lean) * long, y - Math.cos(lean) * long];
      const [mx, my] = [s.x + Math.sin(lean) * long * 0.45, y - Math.cos(lean) * long * 0.45];
      const rock = s.green ? [0.008, 0.15, 0.085] : [0.07, 0.1, 0.13];
      const side = (light: number, warm: number) => [rock[0] * light + r * warm, rock[1] * light + g * warm, rock[2] * light + b * warm, 0.12 + 1.2 * warm * r] as const;
      facet(s.x - s.wide, y, s.z, mx, my, s.z - 9, tx, ty, s.z, ...side(1.5, 0.12));
      facet(s.x + s.wide, y, s.z, mx, my, s.z - 9, tx, ty, s.z, ...side(0.8, 0.3));
      facet(s.x - s.wide, y, s.z, s.x + s.wide, y, s.z, mx, my, s.z - 9, ...side(1, 0.8));
    }
  };
  // Three chips go round its head while it is dizzy.
  let dizzy = 0;
  const chips: Extra['facets'] = (facet) => {
    if (dizzy < 0.02) return;
    for (let i = 0; i < 3; i++) {
      const a = time * 5.2 + (i * Math.PI * 2) / 3;
      const [cx, cy, cz] = [pit.x + Math.cos(a) * 34, pit.y - 20 + Math.sin(a) * 5 + pit.drop, 70 - Math.sin(a) * 40];
      const size = 4.6 * dizzy;
      const corner = (n: number): [number, number, number] => [cx + Math.cos(a * 1.7 + n * 2.1) * size, cy + Math.sin(a * 1.7 + n * 2.1) * size, cz];
      for (let n = 0; n < 3; n++) facet(...corner(n), ...corner(n + 1), cx, cy, cz - size, 0.22, 0.86, 0.53, 0.5);
    }
  };
  pit.extra = {
    facets(facet) {
      bits.facets(facet);
      crater(facet);
      chips(facet);
    },
    dots(dot) {
      bits.dots(dot);
      const flash = Math.exp(-time * 11);
      if (flash > 0.01) dot(at[0], at[1] - 30, 0, 300 + 200 * (1 - flash), 1.5 * flash, 0.95 * flash, 0.5 * flash);
    },
  };
  Object.assign(pit, { rise: 0, size: 1, vivid: 0, drop: 0, turn: 0, back: true });
  pit.flight = undefined;
  rift.tell();

  let smoked = 0;
  let [shook, coughed] = [false, false];
  await frames((t, dt) => {
    time = t;
    if (t < 0.8) follow(at[1], dt * 12);
    pit.heat = 0.95 * clamp(1 - t / 4.3) ** 0.85 + 3 * Math.exp(-t * 12);
    if (t - smoked > 0.07 && t < 3.6) {
      smoked = t;
      const thin = 1 - t / 3.8;
      bits.puff(at[0] + spread(26), at[1] - 16, spread(34), -150 - Math.random() * 190, 24 + Math.random() * 26, 1.2 + Math.random() * 0.8, [0.1 * thin + 0.05 * pit.heat, 0.1 * thin, 0.095 * thin]);
    }
    // Only its eyes at first, which go round in circles.
    pit.rise = t < SHOWS ? 0 : t < RISES ? 0.5 : 1;
    const daze = ease(clamp((t - SHOWS) / 0.3)) * (1 - clamp((t - SHAKES) / 0.1));
    dizzy = daze * clamp((t - RISES) / 0.3);
    const roll = t * 6.5;
    const shake = t < SHAKES ? 0 : Math.exp(-(t - SHAKES) * 5) * Math.sin((t - SHAKES) * 42);
    pit.look = t < SHAKES ? [Math.cos(roll) * daze, Math.sin(roll) * daze] : t < SHAKES + 0.5 ? [0, 0] : t < SHAKES + 1.05 ? [0, -1] : [0, 0];
    pit.turn = Math.sin(t * 3.1) * 0.13 * daze + shake * 0.24;
    pit.lids = t < SHAKES ? 0.62 : clamp(Math.abs(t - SHAKES - 0.2) / 0.14) * clamp(Math.abs(t - SHAKES - 1.2) / 0.07);
    if (t > SHAKES) {
      sink = t - SHAKES;
      if (!shook) {
        shook = true;
        call('stamp', 3);
        for (let i = 0; i < 12; i++) bits.shard(pit.x + spread(24), pit.y - 10 + spread(20), spread(260), -80 - Math.random() * 260, 2 + Math.random() * 3, 0, 0.9);
      }
    }
    if (t > SHAKES + 1.25 && !coughed) {
      coughed = true;
      call('hic');
      pit.gulp = 1;
      for (let i = 0; i < 6; i++) bits.puff(pit.x + spread(5), pit.y - 6, spread(40), -50 - Math.random() * 60, 12 + Math.random() * 10, 0.9, [0.16, 0.155, 0.15]);
    }
    pit.gulp = Math.max(0, pit.gulp - dt * 4);
    bits.step(dt);
    rift.paint();
    return t < ENDS;
  }, signal);
  over();
  pit.gulp = 0;
  pit.stay = false;
  rift.tell();
}
