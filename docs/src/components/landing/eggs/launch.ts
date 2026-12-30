import type { Rift } from '../rift';
import { call, crack, rumble } from '../sound';
import { arm, type Point } from './arm';
import { clamp, ease, frames, put } from './egg';

/** The height of the mark in the logo's file, which is the creature's outline. */
const MARK = 96;
/** How many stones it loses on its way up. */
const LOST = 24;
const mix = (a: number, b: number, t: number) => a + (b - a) * t;

/** The middle of the chute furthest to the right at a height of the page. */
function way(rift: Rift, y: number) {
  const right = rift.within(1e5, y);
  let left = right;
  while (right - left < 300 && Math.abs(rift.within(left - 6, y) - left + 6) < 0.1) left -= 6;
  return (left + right) / 2;
}

/**
 * Full of stones, the creature shoots up the whole chasm on what it burps, and
 * the page goes along. At the top it waves, takes its place in the logo, whose mark
 * it is, and closes its eyes.
 */
export async function launch(rift: Rift, signal: AbortSignal) {
  const pit = rift.pit!;
  const { frame } = rift;
  const logo = frame.querySelector<HTMLImageElement>('.logo img')!;
  const gone = () => {
    pit.stay = false;
    pit.size = 1;
    pit.vivid = 0;
    pit.drop = pit.turn = 0;
    pit.look = undefined;
    rift.show();
  };
  if (matchMedia('(prefers-reduced-motion: reduce)').matches) return gone();

  // It crouches, swells and shakes more and more.
  const full = pit.size;
  await frames((t) => {
    const k = clamp(t / 1.3);
    pit.look = [0, -1];
    pit.drop = 16 * k;
    pit.size = full * (1 + 0.14 * k * k);
    pit.turn = Math.sin(t * 58) * 0.07 * k;
    rumble(k * 0.8);
    rift.show();
    return k < 1;
  }, signal);

  const home = () => {
    const [a, b] = [logo.getBoundingClientRect(), frame.getBoundingClientRect()];
    return { x: a.left - b.left + a.height / 2, y: a.top - b.top + a.height / 2, size: a.height };
  };
  const [startX, startY] = rift.seen(pit.x, pit.y);
  const big = pit.size * 54;
  gone();
  // The mark's place in the logo is empty until it lands there.
  logo.style.clipPath = `inset(0 0 0 ${(MARK / logo.naturalWidth) * 100}%)`;
  const flyer = put(rift, [0, 0], 'flyer', `<svg width="1" height="1"><g class="limb"></g><g class="body"><svg width="${MARK}" height="${MARK}" viewBox="0 0 ${MARK} ${MARK}"><image href="${logo.src}" height="${MARK}" /></svg><g class="eyes"></g></g></svg>`, signal);
  const body = flyer.querySelector('.body')!;
  const eyes = flyer.querySelector('.eyes')!;
  const limb = flyer.querySelector('.limb')!;
  /** Shows it at a point, `size` high. The eyes look somewhere and are `open` from 0 to 1. */
  const show = ([x, y]: Point, size: number, turn: number, look: Point, open: number, squash = 0) => {
    const scale = size / MARK;
    body.setAttribute('transform', `translate(${x} ${y}) rotate(${turn}) scale(${scale * (1 + squash)} ${scale * (1 - squash)}) translate(-48 -48)`);
    eyes.innerHTML = open < 0.05 ? '' : [[27, 47, 9.5], [77, 51, 8.5]].map(([ex, ey, r]) =>
      `<ellipse cx="${ex}" cy="${ey}" rx="${r}" ry="${r * open}" fill="#eafff7"/><ellipse cx="${ex + look[0] * r * 0.42}" cy="${ey + look[1] * r * 0.42 * open}" rx="${r * 0.5}" ry="${r * 0.5 * open}" fill="#04140f"/>`).join('');
  };

  // The page follows it until the visitor scrolls by themselves.
  let follows = true;
  const own = new AbortController();
  for (const event of ['wheel', 'touchstart', 'keydown']) addEventListener(event, () => (follows = false), { signal: own.signal, passive: true });
  const clear = () => {
    own.abort();
    rumble(0);
    logo.style.clipPath = '';
  };
  signal.addEventListener('abort', clear, { once: true });

  call('burp');
  crack({ force: 1, depth: 1, grains: 20 });
  const top = home().y + 64;
  const seconds = clamp((startY - top) / 1900, 2.2, 4.2);
  const from = scrollY;
  let x = startX;
  let lost = 0;
  let sparked = 0;
  await frames((t, dt) => {
    const part = clamp(t / seconds);
    const up = ease(part);
    const y = mix(startY, top, up);
    const size = mix(big, 46, clamp(part * 1.6));
    const aim = way(rift, y);
    const was = x;
    x += (aim - x) * Math.min(1, dt * 9);
    const tilt = clamp((x - was) / (dt || 1) / 14, -28, 28);
    show([x, y], size, tilt, [clamp(tilt / 14, -1), -1], 1, -0.1 * Math.sin(part * Math.PI));
    // One fist goes ahead.
    const shoulder: Point = [x + size * 0.42, y + size * 0.1];
    const { back, front } = arm(shoulder, [x + size * 0.5, y - size * 0.55 - 22], -Math.PI / 2, 1, 1, clamp(part * 8));
    limb.innerHTML = back + front;
    const tail = y + size * 0.5;
    if (t - sparked > 0.035) {
      sparked = t;
      rift.burst({ x, y: tail, vx: 0, vy: 700, turn: 0, spin: 0, voice: 0.5 });
    }
    for (; lost < LOST * Math.min(1, part * 1.25); lost++) {
      rift.falling.push({ x: rift.within(x, tail), y: tail, vx: Math.random() * 120 - 60, vy: 260, turn: Math.random() * 6, spin: Math.random() * 12 - 6, voice: Math.random() });
      rift.go();
    }
    rumble(0.9 - part * 0.6);
    if (follows) {
      const middle = frame.getBoundingClientRect().top + scrollY + y - innerHeight * 0.45;
      scrollTo({ top: mix(from, middle, clamp(t / 0.5)), behavior: 'instant' });
    }
    return part < 1;
  }, signal);

  // Out at the top, it turns over in an arc and floats below its place.
  rumble(0);
  limb.innerHTML = '';
  const over: Point = [x, top];
  const float = (t: number): Point => [home().x + 24, home().y + 46 + Math.sin(t * 4) * 2];
  await frames((t) => {
    const part = clamp(t / 0.7);
    const to = float(0);
    show([mix(over[0], to[0], part), mix(over[1], to[1], part) - Math.sin(part * Math.PI) * 24], mix(46, 58, part), -360 * ease(part), [0, 0], 1);
    return part < 1;
  }, signal);

  // It looks around, and waves to the visitor.
  call('peek');
  await frames((t) => {
    const to = float(t);
    const look: Point = t < 0.4 ? [0, 0] : t < 0.75 ? [-1, 0] : t < 1.1 ? [1, 0] : [0, 0];
    const out = ease(clamp((t - 1.1) / 0.25)) * ease(clamp((2.6 - t) / 0.25));
    const swing = Math.sin(t * 13);
    const shoulder: Point = [to[0] + 32, to[1] + 14];
    const { back, front } = arm(shoulder, [shoulder[0] + (44 + swing * 8) * out, shoulder[1] - 22 * out], -Math.PI / 2 + swing * 0.45, 1, 0, out);
    limb.innerHTML = out > 0.04 ? back + front : '';
    show(to, 58, 0, look, Math.abs(t - 1.15) < 0.07 ? 0.1 : 1);
    return t < 2.7;
  }, signal);
  limb.innerHTML = '';

  // A dip to gather itself, and into its place.
  await frames((t) => {
    const dip = clamp(t / 0.22);
    const part = clamp((t - 0.22) / 0.24) ** 2;
    const [fx, fy] = float(2.7);
    const to = home();
    show([mix(fx, to.x, part), mix(fy + 9 * Math.sin(dip * Math.PI * 0.5), to.y, part)], mix(58, to.size, part), 0, [-0.5, -1], 1, 0.16 * dip * (1 - part));
    return part < 1;
  }, signal);
  crack({ force: 0.7, depth: 0.1, grains: 6 });
  const by = (dx: number, dy: number) => ({ translate: `${dx}px ${dy}px` });
  frame.animate([by(0, 0), by(-4, 3), by(3, -2), by(-2, 1), by(0, 0)], { duration: 260 });
  logo.animate([by(0, 0), by(9, 0), by(-2, 0), by(0, 0)], { duration: 420, easing: 'ease-out' });

  // It fits, closes its eyes and is a logo again.
  await frames((t) => {
    const to = home();
    show([to.x, to.y], to.size, 0, [0, 0], clamp((1.3 - t) / 0.3), Math.exp(-t * 9) * Math.cos(t * 34) * 0.35);
    return t < 1.35;
  }, signal);
  clear();
  flyer.remove();
}
