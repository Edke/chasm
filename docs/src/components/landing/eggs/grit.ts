import { hot, type Extra, type Facet, type Vec } from '../dweller';
import type { Rift } from '../rift';
import { clamp } from './egg';

/** A piece of rock. `heat` is from 0 to 1, and it cools. */
interface Shard { x: number; y: number; z: number; vx: number; vy: number; turn: number; spin: number; size: number; left: number; heat: number; color: Vec }
/** Dust or smoke, which spreads as it slows down and thins out. */
interface Puff { x: number; y: number; z: number; vx: number; vy: number; wide: number; age: number; life: number; color: Vec }

const ROCK: Vec[] = [[0.05, 0.075, 0.095], [0.11, 0.155, 0.19], [0.008, 0.16, 0.09], [0.02, 0.3, 0.17]];
const GRAVITY = 1700;
export const spread = (by: number) => (Math.random() * 2 - 1) * by;

/** How high the ground of the pit is at `x`. */
export function ground({ chute: { floor } }: Rift, x: number) {
  const i = clamp(floor.findIndex((p) => p[0] > x), 1, floor.length - 1);
  const [a, b] = [floor[i - 1], floor[i]];
  return a[1] + (b[1] - a[1]) * clamp((x - a[0]) / (b[0] - a[0]));
}

/** Loose pieces and dust in the pit, drawn as its `extra`. */
export function grit(rift: Rift) {
  let shards: Shard[] = [];
  let puffs: Puff[] = [];
  return {
    shard(x: number, y: number, vx: number, vy: number, size: number, heat = 0, left = 1.2) {
      shards.push({ x, y, z: 10 + Math.random() * 40, vx, vy, size, heat, left, turn: Math.random() * 6, spin: spread(14), color: ROCK[Math.floor(Math.random() * ROCK.length)] });
    },
    puff(x: number, y: number, vx: number, vy: number, wide: number, life: number, color: Vec) {
      puffs.push({ x, y, z: 12 + Math.random() * 30, vx, vy, wide, life, age: 0, color });
    },
    step(dt: number) {
      shards = shards.filter((s) => (s.left -= dt) > 0);
      for (const s of shards) {
        s.vy += GRAVITY * dt;
        s.x += s.vx * dt;
        s.y += s.vy * dt;
        s.turn += s.spin * dt;
        s.heat *= Math.exp(-dt * 1.1);
        const [low, high] = rift.lane(s.x, s.y);
        if (s.x < low || s.x > high) (s.x = clamp(s.x, low, high)), (s.vx *= -0.4);
        const under = ground(rift, s.x) - s.size * 0.5;
        if (s.y < under || s.vy < 0) continue;
        s.y = under;
        s.vy *= Math.abs(s.vy) < 90 ? 0 : -0.32;
        s.vx *= 0.55;
        s.spin *= 0.4;
      }
      puffs = puffs.filter((p) => (p.age += dt) < p.life);
      for (const p of puffs) {
        const slow = Math.exp(-dt * 2.6);
        p.vx *= slow;
        p.vy = (p.vy + 22) * slow - 22;
        p.x += p.vx * dt;
        p.y += p.vy * dt;
      }
    },
    facets(facet: Facet) {
      for (const { x, y, z, turn, size: full, left, heat, color } of shards) {
        const size = full * Math.min(1, left / 0.25);
        const [r, g, b] = hot(heat);
        const at = (n: number, long: number) => [x + Math.cos(turn + n * 2.1) * size * long, y + Math.sin(turn + n * 2.1) * size * long];
        const corners = [at(0, 1), at(1, 0.8), at(2, 1.1)];
        corners.forEach(([ax, ay], i) => {
          const [bx, by] = corners[(i + 1) % 3];
          facet(ax, ay, z, bx, by, z, x, y, z - size, color[0] + r, color[1] + g, color[2] + b, 0.14 + heat * 1.3);
        });
      }
    },
    dots(dot: Parameters<Extra['dots']>[0]) {
      for (const s of shards) if (s.heat > 0.1) dot(s.x, s.y, s.z - 8, s.size * 6, 0.4 * s.heat, 0.12 * s.heat ** 2, 0.02 * s.heat ** 3);
      for (const { x, y, z, wide, age, life, color: [r, g, b] } of puffs) {
        const part = age / life;
        const thick = Math.min(1, age / 0.06) * (1 - part) ** 1.5;
        dot(x, y, z, wide * (1 + 1.6 * Math.sqrt(part)), r * thick, g * thick, b * thick);
      }
    },
  };
}
