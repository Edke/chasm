import type { Rift } from '../rift';
import { call, rumble } from '../sound';
import { clamp, ease, frames } from './egg';
import { grit, spread } from './grit';

/** When it gives out, and how long and high it hops then. */
const POPS = 0.85;
const AIR = 0.34;
const HOP = 30;
/** When it has landed, looks at the visitor, burps, looks away, and up again. */
const LANDS = POPS + AIR;
const LOOKS = LANDS + 0.5;
const BURPS = LOOKS + 0.72;
const SHY = BURPS + 0.2;
const DARES = SHY + 0.5;
const DONE = DARES + 0.42;

/** From 1 to 0 and back, a blink around a moment. */
const blink = (t: number, at: number) => clamp(Math.abs(t - at) / 0.07);

/** It tries to launch, and only a puff comes out. */
export async function dud(rift: Rift, signal: AbortSignal) {
  const pit = rift.pit!;
  const bits = grit(rift);
  const over = () => {
    Object.assign(pit, { extra: undefined, drop: 0, turn: 0, squash: 0, gulp: 0, lids: 1 });
    rumble(0);
  };
  signal.addEventListener('abort', over, { once: true });
  pit.extra = bits;
  rift.tell();
  const full = pit.size;
  const base = () => pit.y + 47;
  const wide = 30 * full;
  const spring = { at: 0, speed: 0 };
  let [popped, landed, burped] = [false, false, false];
  await frames((t, dt) => {
    for (let left = dt; left > 0; left -= 1 / 240) {
      const step = Math.min(left, 1 / 240);
      spring.speed += (-700 * spring.at - 21 * spring.speed) * step;
      spring.at += spring.speed * step;
    }
    if (t < POPS) {
      // Just as it does before it really goes.
      const k = t / POPS;
      pit.look = [0, -1];
      pit.drop = 16 * k;
      pit.size = full * (1 + 0.14 * k * k);
      pit.turn = Math.sin(t * 58) * 0.07 * k;
      rumble(k * 0.8);
    } else {
      if (!popped) {
        popped = true;
        rumble(0);
        call('puff');
        spring.at = -0.1;
        for (let i = 0; i < 14; i++) {
          const side = i % 2 ? 1 : -1;
          bits.puff(pit.x + side * wide * (0.3 + Math.random() * 0.5), base() - 4 - Math.random() * 12, side * (60 + Math.random() * 190), -20 - Math.random() * 60, 26 + Math.random() * 26, 0.7 + Math.random() * 0.5, [0.085, 0.22, 0.16]);
        }
      }
      const air = (t - POPS) / AIR;
      if (air >= 1 && !landed) {
        landed = true;
        call('stamp', 1);
        spring.at = 0.1;
        spring.speed = 3.4;
        for (let i = 0; i < 12; i++) {
          const side = i % 2 ? 1 : -1;
          bits.shard(pit.x + side * wide * (0.5 + Math.random() * 0.4), base() - 8, side * (30 + Math.random() * 130), -120 - Math.random() * 190, 2.5 + Math.random() * 3.5);
        }
        rift.frame.animate([0, 2.5, -1, 0].map((y) => ({ translate: `0 ${y}px` })), { duration: 150 });
      }
      if (t >= BURPS && !burped) {
        burped = true;
        call('hic');
        spring.speed = -2.6;
        pit.gulp = 1;
        for (let i = 0; i < 5; i++) bits.puff(pit.x + spread(5), pit.y - 28 * (full - 1) - 8, spread(40), -60 - Math.random() * 50, 12 + Math.random() * 10, 0.6 + Math.random() * 0.3, [0.14, 0.42, 0.28]);
      }
      pit.gulp = Math.max(0, pit.gulp - dt * 4);
      pit.size = full * (1 + 0.14 * Math.exp(-(t - POPS) * 16));
      const jerk = clamp(1 - (t - BURPS) / 0.16) * (burped ? 1 : 0);
      pit.drop = air < 1 ? 16 * Math.exp(-(t - POPS) * 30) - 4 * HOP * air * (1 - air) : -5 * jerk;
      pit.squash = spring.at;

      // It still hopes, then sees who saw that, and looks anywhere else.
      pit.look = t < LOOKS ? [0, -1] : t < SHY ? [0, 0.1] : t < DARES ? [0.95, 0.35] : [0, -1];
      const shrug = ease(clamp((t - SHY) / 0.15)) * ease(clamp((DARES - t) / 0.15));
      // It sets its feet, left and right.
      const feet = t > DARES ? Math.sin(((t - DARES) / (DONE - DARES)) * Math.PI * 2) : 0;
      pit.turn = air < 1 ? -0.08 * Math.sin(air * Math.PI) : 0.05 * shrug - 0.1 * feet;
      const resolve = clamp((t - DARES) / 0.12);
      pit.lids = (air < 1 ? 1.2 : 1) * (1 - 0.45 * resolve) * blink(t, LOOKS + 0.3) * blink(t, LOOKS + 0.5) * (burped && t < SHY ? 0.35 : 1);
    }
    bits.step(dt);
    rift.paint();
    return t < DONE;
  }, signal);
  const { lids } = pit;
  over();
  // It keeps its eyes narrow for the next try.
  pit.lids = lids;
}
