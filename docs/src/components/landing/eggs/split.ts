import { MIDDLES, MARK, type Flight } from '../dweller';
import { route, soar, type Body, type Load, type Route } from '../flight';
import type { Rift } from '../rift';
import { call, crack } from '../sound';
import type { Point, Surface } from '../tumble';
import { clamp } from './egg';

/** How far before the fork it begins to crack, and where it comes apart. */
const CRACKS = 560;
const PARTS = 104;
/** How fast it would fly without walls as it cracks, each half for itself, and both with their flames in one again. */
const STRAINS = 1800;
const ALONE = 1450;
const JOINED = 2700;
/** What of a half doesn't give way, how much it swells once it has room, and how far it turns to show its raw side. */
const CORE = 12;
const SWELLS = 1.4;
const SHOWS = 0.46;
/** How far one gets ahead of the other. */
const LEAD = 46;
const GRAINS = 2;
/** How far apart the lights of a flame are, and how many it has. */
const FLAME = 6;
const LONG = 30;

/** Something on a spring around `to`. */
class Spring {
  speed = 0;
  constructor(public at: number, private pull: number, private drag: number) {}
  step(dt: number, to = 0) {
    for (let left = dt; left > 1e-6; left -= 1 / 240) {
      const part = Math.min(1 / 240, left);
      this.speed += ((to - this.at) * this.pull - this.speed * this.drag) * part;
      this.at += this.speed * part;
    }
    return this.at;
  }
}

interface Half {
  /** -1 for the grey one on the left, 1 for the green one. */
  side: -1 | 1;
  body: Body;
  path?: Route;
  flight: Flight;
  /** How far it is turned from where the whole of it is, or from upright. */
  tilt: Spring;
  yaw: Spring;
  /** How much narrower and longer a hit makes it. */
  give: Spring;
  look: Point;
  wince: number;
  sparked: number;
}

/**
 * Where the chasm forks, the creature cracks and comes apart. Each half takes a
 * branch and they race. Where the branches meet they slam into one again.
 */
export function splits(rift: Rift, flight: Flight) {
  const half = (side: -1 | 1): Half => ({
    side,
    body: { x: 0, y: 0, vx: 0, vy: 0 },
    flight: { ...flight, bright: 0, trail: [] },
    tilt: new Spring(0, 420, 22),
    yaw: new Spring(0, 260, 24),
    give: new Spring(0, 900, 24),
    look: [0, -1],
    wince: 0,
    sparked: 0,
  });
  const halves = [half(-1), half(1)] as const;
  let phase: 'whole' | 'cracks' | 'apart' | 'joins' | 'done' = 'whole';
  /** Seconds since the phase began. */
  let since = 0;
  /** How wide the crack is, and how far the green half is below the grey one. */
  const gap = new Spring(0, 1000, 20);
  const slip = new Spring(0, 900, 34);
  const size = new Spring(1, 240, 22);
  /** How much narrower and longer it is, and how it rocks, once they have met. */
  const squash = new Spring(0, 1300, 15);
  const rocks = new Spring(0, 620, 11);
  /** From 0 to 1, how much of the light comes from the halves. */
  let alone = 0;
  const ahead = Math.random() < 0.5 ? 1 : -1;

  let chute: Rift['chute'] | undefined;
  /** Where the first island begins and the last one ends, from above. */
  let fork: { top: number; bottom: number } | undefined;
  const survey = () => {
    if (chute === rift.chute) return;
    chute = rift.chute;
    const { islands } = chute;
    fork = islands.length ? { top: Math.min(...islands.map((i) => i.left[0][1])), bottom: Math.max(...islands.map((i) => i.left.at(-1)![1])) } : undefined;
    for (const h of halves) h.path = fork && route(chute, CORE, fork.top - 300, fork.bottom + 300, h.side < 0 ? 0 : islands.length);
  };
  survey();
  const enter = (next: typeof phase) => {
    phase = next;
    since = 0;
  };
  /** How far the middle of a half is from the crack. */
  const beside = (h: Half) => Math.abs(MIDDLES[h.side < 0 ? 0 : 1] - MARK / 2) * (flight.wide / MARK) * size.at;
  const stone = ({ x, y, vx, vy }: Body) => ({ x, y, vx, vy, turn: 0, spin: 0, grains: GRAINS });
  const spray = (x: number, y: number, vx: number, vy: number, grains: number) => rift.burst({ x, y, vx, vy, turn: 0, spin: 0, grains });
  /** Splinters of it, some of which fly out of the chasm. */
  const splinter = (body: Body, count: number) => {
    for (let i = 0; i < count; i++) rift.crumble({ ...stone(body), x: body.x + Math.random() * 30 - 15, y: body.y + Math.random() * 50 - 25 }, true);
  };
  const snap = (y: number, force: number) => crack({ force, depth: clamp(y / rift.floor), away: rift.away(y), grains: 8 });

  function part(body: Body) {
    for (const h of halves) {
      const { x, y } = h.flight;
      Object.assign(h.body, { x, y, vx: body.vx + h.side * 240, vy: body.vy });
      h.tilt.at = h.flight.turn;
      h.tilt.speed += h.side * 7;
      h.flight.trail = flight.trail.map(([x, y]): Point => [x, y]);
    }
    // Each takes its share of the flame along.
    alone = 0.6;
    snap(body.y, 0.8);
    spray(body.x, body.y, 0, -400, 7);
    splinter(body, 3);
    enter('apart');
  }

  /** Both fly for themselves. `body` stays in the middle of them. */
  function race(body: Body, seconds: number) {
    const [grey, green] = halves;
    const { top, bottom } = fork!;
    for (const h of halves) h.flight.open = (h.wince = Math.max(0, h.wince - seconds)) ? 0.2 : 1;
    for (let left = seconds; left > 1e-6; left -= 1 / 120) {
      const dt = Math.min(1 / 120, left);
      // First one is ahead and then the other, whichever gives its flame more.
      const way = clamp((bottom - (grey.body.y + green.body.y) / 2) / (bottom - top)) * Math.PI * 2;
      const pace = -(grey.body.vy + green.body.vy) / 2;
      const lead = ahead * LEAD * Math.sin(way);
      const gains = way > 0 && way < Math.PI * 2 ? (ahead * LEAD * Math.cos(way) * Math.PI * 2 * pace) / (bottom - top) : 0;
      const push = (lead - (green.body.y - grey.body.y)) * 90 + (gains - (green.body.vy - grey.body.vy)) * 11;
      for (const h of halves) {
        h.body.vy += h.side * push * dt;
        let hit: { speed: number; on: Surface } | undefined;
        const from = h.body.y;
        soar(h.body, h.path!, ALONE, dt, (speed, on) => {
          if (speed > (hit?.speed ?? 0)) hit = { speed, on };
        });
        if (!hit || hit.speed < 110) continue;
        const at = stone(h.body);
        at.x += hit.on === 'left' ? -CORE : CORE;
        rift.felt(at, from, hit);
        h.tilt.speed += (hit.on === 'left' ? 1 : -1) * Math.min(9, hit.speed / 55);
        h.give.speed += Math.min(8, hit.speed / 60);
        if (hit.speed > 260) h.wince = 0.12;
      }
    }
    body.x = (grey.body.x + green.body.x) / 2;
    body.y = (grey.body.y + green.body.y) / 2;
    body.vx = (grey.body.vx + green.body.vx) / 2;
    body.vy = (grey.body.vy + green.body.vy) / 2;
    const met = green.body.x - grey.body.x <= beside(grey) + beside(green);
    if (Math.max(grey.body.y, green.body.y) < top && (met || body.y < top - 90)) join(body);
  }

  function join(body: Body) {
    const [grey, green] = halves;
    const force = clamp((grey.body.vx - green.body.vx) / 700, 0.6, 1);
    gap.at = green.body.x - grey.body.x - beside(grey) - beside(green);
    gap.speed = 190 * force;
    slip.at = green.body.y - grey.body.y;
    slip.speed = green.body.vy - grey.body.vy;
    squash.speed = 17 * force;
    rocks.speed = (slip.at < 0 ? -1 : 1) * 8 * force;
    for (const h of halves) {
      h.tilt.at -= flight.turn;
      h.wince = 0.17;
    }
    flight.trail = [];
    // What they lose as they hit each other.
    body.vy *= 0.5;
    call('stamp', 8);
    snap(body.y, 1);
    spray(body.x, body.y, 0, -900, 24);
    splinter(body, 6);
    const { frame } = rift;
    const by = (x: number, y: number) => ({ translate: `${x}px ${y}px` });
    frame.animate([by(0, 0), by(-3, 5), by(3, -3), by(-1.5, 1.5), by(0, 0)], { duration: 280 });
    enter('joins');
  }

  return {
    get apart() { return phase === 'apart'; },
    /** Flies the whole of it as `soar` does, or the halves. */
    soar(body: Body, path: Route, pace: number, dt: number, knock: (speed: number, on: Surface) => void, load?: Load) {
      since += dt;
      survey();
      if (!fork && flight.halves) {
        // The page has changed, and no longer forks.
        flight.halves = undefined;
        enter('done');
      }
      if (phase === 'whole' && fork && body.y < fork.bottom + CRACKS && body.y > fork.bottom) {
        enter('cracks');
        flight.halves = [halves[0].flight, halves[1].flight];
        gap.speed = 150;
        snap(body.y, 0.45);
        spray(body.x, body.y, 0, -500, 3);
      }
      if (phase === 'cracks' && body.y < fork!.bottom + PARTS) part(body);
      if (phase === 'apart') return race(body, dt);
      soar(body, path, phase === 'cracks' ? STRAINS : phase !== 'joins' ? pace : since < 0.07 ? -body.vy : since < 0.32 ? JOINED : pace, dt, knock, load);
    },
    /** Puts the halves where they are seen, after the whole of it has its shape. */
    show(body: Body, dt: number) {
      if (phase === 'whole' || phase === 'done') return;
      const apart = phase === 'apart';
      const cracks = phase === 'cracks';
      alone = clamp(alone + (apart ? dt : -dt) / 0.12);
      size.step(dt, apart ? SWELLS : 1);
      squash.step(dt);
      rocks.step(dt);
      slip.step(dt);
      // It pulls and gives way again, each time further.
      gap.step(dt, cracks ? 4 + since * 26 + Math.sin(since * 48) * 2.5 : 0);
      if (!cracks && gap.at < 0) [gap.at, gap.speed] = [0, Math.abs(gap.speed) * 0.4];
      const turn = flight.turn + rocks.at;
      const [cos, sin] = [Math.cos(turn), Math.sin(turn)];
      for (const h of halves) {
        const { side, flight: f, body: own } = h;
        const other = halves[side < 0 ? 1 : 0].flight;
        h.give.step(dt);
        h.yaw.step(dt, apart ? -side * SHOWS : cracks ? -side * 0.25 : 0);
        if (apart) {
          h.tilt.step(dt, clamp(Math.atan2(own.vx, -own.vy), -0.8, 0.8));
          [f.x, f.y, f.turn] = [own.x, own.y, h.tilt.at];
        } else {
          h.tilt.step(dt, cracks ? side * Math.min(0.2, since * 0.6) : 0);
          const a = side * (beside(h) * (1 - squash.at) + gap.at / 2);
          const b = (side * slip.at) / 2;
          [f.x, f.y, f.turn] = [flight.x + a * cos - b * sin, flight.y + a * sin + b * cos, turn + h.tilt.at];
          f.open = (h.wince = Math.max(0, h.wince - dt)) ? 0.12 : flight.open;
        }
        f.wide = flight.wide * size.at * (1 - squash.at) * (1 - h.give.at);
        f.high = flight.high * size.at * (1 + squash.at) * (1 + h.give.at);
        f.z = flight.z;
        f.yaw = h.yaw.at;
        // They look at each other, but for the way ahead once they are one.
        const far = Math.hypot(other.x - f.x, other.y - f.y) || 1;
        const to: Point = phase === 'joins' && since > 0.5 ? [Math.sin(turn), -Math.cos(turn)] : [(other.x - f.x) / far, (other.y - f.y) / far - (apart ? 0.5 : 0)];
        const turns = Math.min(1, dt * 22);
        h.look = [h.look[0] + (to[0] - h.look[0]) * turns, h.look[1] + (to[1] - h.look[1]) * turns];
        f.look = h.look;
        f.bright = 1.35 * alone;
        if (apart) {
          for (let far; (far = Math.hypot(f.x - f.trail[0][0], f.y - f.trail[0][1])) >= FLAME; ) {
            const [x, y] = f.trail[0];
            f.trail.unshift([x + ((f.x - x) * FLAME) / far, y + ((f.y - y) * FLAME) / far]);
          }
          if (f.trail.length > LONG) f.trail.length = LONG;
          for (const s of rift.falling) {
            if (s.y > f.y || Math.hypot(s.x - f.x, s.y - f.y) > CORE + 14) continue;
            s.vy = Math.min(s.vy, own.vy * 1.15);
            s.vx += (s.x - f.x) * 12;
          }
          if ((h.sparked += dt) > 0.04) {
            h.sparked = 0;
            spray(f.x, f.y + f.high * 0.5, 0, 700, 1);
          }
        }
      }
      if (apart) flight.trail = [];
      // Its light comes out through the crack, and flashes as that closes.
      flight.bright *= cracks ? 1 + Math.min(0.8, since * 2.5) : apart ? 0 : 1 + 1.8 * Math.exp(-since * 8);
      if (phase === 'joins' && since > 0.95) {
        flight.halves = undefined;
        enter('done');
      }
    },
  };
}
