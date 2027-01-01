import { MARK, type Flight } from '../dweller';
import { route, soar, spare } from '../flight';
import type { Rift } from '../rift';
import { call, crack, rumble } from '../sound';
import type { Surface } from '../tumble';
import { arm, type Point } from './arm';
import { clamp, ease, frames, put } from './egg';
import { dud } from './dud';
import { reentry } from './reentry';
import { rocks } from './rocks';
import { splits } from './split';
import { draw, type Twists } from './twists';

/** How many stones it loses on its way up. */
const LOST = 24;
/** How fast it flies, and how fast it comes out at the top. */
const PACE = 1900;
const LEAVES = 640;
/** And when that is too fast. */
const RUSH = 1500;
/** What of it doesn't give way when it hits a wall, around its middle. */
const CORE = 13;
/** The most of the chasm's width that it fills on its way, and its area there. */
const SLIM = 35;
const BULK = 34 * 44;
/** It weighs as much as a rock of so many pebbles. */
const GRAINS = 3;
/** How far apart the lights of its flame are. */
const FLAME = 6;
/** How many pixels someone scrolls before the page is theirs again. */
const OWN = 300;
const mix = (a: number, b: number, t: number) => a + (b - a) * t;

/**
 * Full of stones, the creature squeezes into the chasm and shoots up through all
 * of it on what it burps, and the page goes along. At the top it waves, takes its
 * place in the logo, whose mark it is, and closes its eyes.
 */
export async function launch(rift: Rift, signal: AbortSignal, twists: Twists = draw()) {
  const pit = rift.pit!;
  pit.back = false;
  const { frame } = rift;
  const logo = frame.querySelector<HTMLImageElement>('.logo img')!;
  const gone = () => {
    pit.stay = false;
    pit.size = 1;
    pit.vivid = 0;
    pit.drop = pit.turn = 0;
    pit.look = undefined;
    pit.left = true;
    rift.save();
    rift.show();
  };
  if (matchMedia('(prefers-reduced-motion: reduce)').matches) return gone();

  if (twists.has('dud')) await dud(rift, signal);
  const hard = twists.has('dud') ? 1.5 : 1;
  // It crouches, swells and shakes more and more.
  const full = pit.size;
  await frames((t) => {
    const k = clamp(t / 1.3);
    pit.look = [0, -1];
    pit.drop = 16 * hard * k;
    pit.size = full * (1 + 0.14 * hard * k * k);
    pit.turn = Math.sin(t * 58) * 0.07 * hard * k;
    rumble(k * 0.8 * hard);
    rift.paint();
    return k < 1;
  }, signal);

  let homeCache: { x: number; y: number; size: number } | undefined;
  const readHome = () => {
    const a = logo.getBoundingClientRect();
    const b = frame.getBoundingClientRect();
    homeCache = { x: a.left - b.left + a.height / 2, y: a.top - b.top + a.height / 2, size: a.height };
    return homeCache;
  };
  const home = () => homeCache ?? readHome();
  const frameTop = frame.getBoundingClientRect().top + scrollY;
  // The page follows it until the visitor means to go elsewhere, which a finger
  // that rests on a trackpad doesn't.
  let follows = true;
  let scrolled = 0;
  const own = new AbortController();
  window.addEventListener('wheel', (event) => {
    scrolled += Math.abs(event.deltaY) * (event.deltaMode ? 16 : 1);
    if (scrolled > OWN) follows = false;
    // Or both would move the page.
    if (follows) event.preventDefault();
  }, { signal: own.signal, passive: false });
  window.addEventListener('keydown', ({ key }) => {
    if ([' ', 'ArrowUp', 'ArrowDown', 'PageUp', 'PageDown', 'Home', 'End'].includes(key)) follows = false;
  }, { signal: own.signal });
  window.addEventListener('touchmove', () => (follows = false), { signal: own.signal, passive: true });
  const clear = () => {
    own.abort();
    rumble(0);
    pit.flight = undefined;
    pit.back = false;
    rift.tell();
    logo.style.clipPath = '';
  };
  signal.addEventListener('abort', clear, { once: true, signal: own.signal });
  // The mark's place in the logo is empty until it lands there.
  // It is as wide as the logo is high.
  logo.style.clipPath = `inset(0 0 0 ${(home().size / logo.getBoundingClientRect().width) * 100}%)`;

  call('burp');
  crack({ force: 1, depth: 1, grains: 20 });
  const top = home().y + 230;
  // Where the middle of it is now, crouched and swollen.
  const start = pit.y + 21 + pit.drop - (pit.size - 1) * 24;
  const body = { x: pit.x, y: start, vx: 0, vy: hard > 1 ? -700 : 0 };
  let { chute } = rift;
  let path = route(chute, CORE, top - 60, start + 40);
  let bulk = (pit.size * 54) ** 2;
  let wide = Math.sqrt(bulk);
  const flight: Flight = { x: body.x, y: start, z: 60, turn: 0, wide, high: wide, open: 1, bright: 0, trail: [] };
  let spin = 0;
  let wince = 0;
  let lost = 0;
  let sparked = 0;
  let seen = scrollY;
  pit.flight = flight;
  pit.lids = 1;
  rift.tell();
  const halves = twists.has('split') ? splits(rift, flight) : undefined;
  const self = { x: body.x, y: start, vx: 0, vy: 0, turn: 0, spin: 0, grains: GRAINS };
  const rock = twists.has('rocks') ? rocks(rift, signal) : undefined;
  const hitStone = { x: body.x, y: start, vx: 0, vy: 0, turn: 0, spin: 0, grains: GRAINS };
  await frames((t, dt) => {
    if (rift.chute !== chute) {
      path = route((chute = rift.chute), CORE, top - 60, start + 40);
      homeCache = undefined;
    }
    const from = body.y;
    const pace = mix(twists.has('reentry') ? RUSH : LEAVES, PACE, clamp((body.y - top) / 700)) * (rock?.pace ?? 1);
    const blow = rock?.step(body, dt) ?? 0;
    let hit: { speed: number; on: Surface } | undefined;
    (halves?.soar ?? soar)(body, path, pace, dt, (speed, on) => {
      if (speed > (hit?.speed ?? 0)) hit = { speed, on };
    }, rock?.load);
    const { x, y } = body;
    self.x = x; self.y = y; self.vx = body.vx; self.vy = body.vy; self.turn = flight.turn;
    rift.felt(self, from);
    if (hit && hit.speed > 110) {
      hitStone.x = x + (hit.on === 'left' ? -CORE : CORE);
      hitStone.y = y; hitStone.vx = body.vx; hitStone.vy = body.vy; hitStone.turn = flight.turn;
      rift.felt(hitStone, from, hit);
      spin += (hit.on === 'left' ? 1 : -1) * Math.min(9, hit.speed / 55);
      if (hit.speed > 260) wince = 0.14;
    }

    // It leans into the bends, and a hit makes it wobble.
    spin += ((clamp(Math.atan2(body.vx, rock?.on ? Math.max(500, -body.vy) : -body.vy), -0.8, 0.8) - flight.turn) * 420 - spin * 22) * dt;
    flight.turn += spin * dt;
    // Soft as it is, it fills what room there is and gets longer where that is little.
    const flat = clamp(t / 0.45);
    bulk += (BULK - bulk) * Math.min(1, dt * 4.5);
    const room = halves?.apart ? SLIM : Math.min(mix(1e3, SLIM + 9 * (rock?.press ?? 0), clamp((flat - 0.2) / 0.5)), Math.sqrt(bulk) * 1.1, 2 * (CORE + spare(body, path)) + 12 * (rock?.press ?? 0));
    wide += (room - wide) * Math.min(1, dt * (room < wide ? 45 : 14));
    if (blow > 300) wince = 0.12;
    wince = Math.max(0, wince - dt);
    flight.x = x;
    flight.y = y;
    flight.wide = wide;
    flight.z = mix(60, 42, flat);
    flight.high = Math.min(wide * 1.9, bulk / wide) * (1 - 0.24 * (rock?.press ?? 0));
    flight.open = wince ? 0.2 : (rock?.open ?? 1);
    flight.bright = clamp(t / 0.15) * (1 + 1.2 * (rock?.roar ?? 0) * (0.8 + Math.random() * 0.2));
    // As close at any speed, or the flame would come apart.
    const { trail } = flight;
    if (!trail.length) trail.push([x, y]);
    rock?.stream(trail, body, dt);
    for (let far; (far = Math.hypot(x - trail[0][0], y - trail[0][1])) >= FLAME; ) {
      const [fx, fy] = trail[0];
      trail.unshift([fx + ((x - fx) * FLAME) / far, fy + ((y - fy) * FLAME) / far]);
    }
    if (trail.length > 40) trail.length = 40;

    // A stone in its way goes up with it.
    for (let i = 0; i < rift.falling.length && !rock?.on; i++) {
      const s = rift.falling[i];
      if (s.y > y || Math.hypot(s.x - x, s.y - y) > CORE + 14) continue;
      s.vy = Math.min(s.vy, body.vy * 1.15);
      s.vx += (s.x - x) * 12;
    }
    const tail = y + flight.high * 0.5;
    if (t - sparked > 0.035 && !halves?.apart) {
      sparked = t;
      rift.burst({ x, y: tail, vx: 0, vy: 700, turn: 0, spin: 0, voice: 0.5 });
    }
    const part = clamp((start - y) / (start - top));
    for (; lost < LOST * Math.min(1, part * 1.25) && !halves?.apart; lost++) {
      rift.falling.push({ x: rift.within(x, tail + 8), y: tail + 8, vx: Math.random() * 120 - 60, vy: 260, turn: Math.random() * 6, spin: Math.random() * 12 - 6, voice: Math.random() });
      rift.go();
    }
    rumble(Math.max(0.9 - part * 0.6, rock?.roar ?? 0));
    // The page is where the creature was drawn last, so that it doesn't tremble in the window.
    if (follows) {
      const middle = frameTop + from - innerHeight * (rock?.place ?? 0.45);
      seen += (middle - seen) * Math.min(1, dt * mix(4, 14, clamp(t / 0.5)));
      scrollTo({ top: seen, behavior: 'instant' });
    }
    halves?.show(body, dt);
    rift.paint();
    return y > top;
  }, signal);

  // Out over the rim, where the page itself is what it moves on.
  const flyer = put(
    rift,
    [0, 0],
    'flyer',
    // As large as where it flies, as Safari doesn't repaint what is drawn beyond an image.
    `<svg width="${frame.clientWidth}" height="${home().y + 400}"><g class="limb"></g><g class="body"><svg width="${MARK}" height="${MARK}" viewBox="0 0 ${MARK} ${MARK}"><image href="${logo.src}" height="${MARK}" /></svg><g class="eyes"><ellipse cx="27" cy="47" rx="9.5" fill="#eafff7"/><ellipse rx="4.75" fill="#04140f"/><ellipse cx="77" cy="51" rx="8.5" fill="#eafff7"/><ellipse rx="4.25" fill="#04140f"/></g></g></svg>`,
    signal,
  );
  const shape = flyer.querySelector('.body')!;
  const eyes = flyer.querySelector('.eyes') as SVGGElement;
  const [w0, p0, w1, p1] = [...eyes.children] as SVGEllipseElement[];
  const limb = flyer.querySelector('.limb')!;
  /** Shows it at a point, `size` high. The eyes look somewhere and are `open` from 0 to 1. */
  const show = ([x, y]: Point, size: number, turn: number, look: Point, open: number, squash = 0) => {
    const scale = size / MARK;
    shape.setAttribute('transform', `translate(${x} ${y}) rotate(${turn}) scale(${scale * (1 + squash)} ${scale * (1 - squash)}) translate(-48 -48)`);
    if (open < 0.05) {
      eyes.style.display = 'none';
    } else {
      eyes.style.display = '';
      w0.setAttribute('ry', String(9.5 * open));
      p0.setAttribute('cx', String(27 + look[0] * 9.5 * 0.42));
      p0.setAttribute('cy', String(47 + look[1] * 9.5 * 0.42 * open));
      p0.setAttribute('ry', String(4.75 * open));
      w1.setAttribute('ry', String(8.5 * open));
      p1.setAttribute('cx', String(77 + look[0] * 8.5 * 0.42));
      p1.setAttribute('cy', String(51 + look[1] * 8.5 * 0.42 * open));
      p1.setAttribute('ry', String(4.25 * open));
    }
  };
  const out = rift.seen(flight.x, flight.y);
  // How large it was in the deep, as the eye sees it on the page.
  const near = rift.seen(flight.x + 1, 0)[0] - rift.seen(flight.x, 0)[0];
  const [size, squash] = [((flight.wide + flight.high) / 2) * near, (flight.wide - flight.high) / (flight.wide + flight.high)];
  const lean = (flight.turn * 180) / Math.PI;
  // On the page before it is gone from the chasm, or it would blink.
  show(out, size, lean, [0, -1], 1, squash);
  if (twists.has('reentry')) {
    await reentry(rift, signal, { body, path: () => (rift.chute === chute ? path : (path = route((chute = rift.chute), CORE, top - 60, start + 40))), flight, show, limb, flyer, out, size, lean, squash, near, frameTop, follows: () => follows });
    // The logo stays without its mark.
    own.abort();
    return flyer.remove();
  }
  pit.flight = undefined;
  gone();
  rift.burst({ x: body.x, y: body.y + 10, vx: 0, vy: -500, turn: 0, spin: 0, voice: 0.5, grains: 5 });
  crack({ force: 0.6, depth: 0.05, grains: 5 });

  // It keeps its speed, turns over in an arc that brings it closer, and floats below its place.
  rumble(0);
  const float = (t: number): Point => [home().x + 24, home().y + 46 + Math.sin(t * 4) * 2];
  const airs = 0.95;
  await frames((t) => {
    const part = clamp((t + 1 / 60) / airs);
    const to = float(0);
    // From one place to the other, at first with the speed it had and at last with none.
    const [ends, begins] = [part * part * (3 - 2 * part), part * (1 - part) ** 2 * airs];
    show(
      [mix(out[0], to[0], ends) + body.vx * begins, mix(out[1], to[1], ends) + body.vy * begins],
      mix(size, 58, ease(clamp(part * 1.5))) + Math.sin(part * Math.PI) * 16, mix(lean, -360, ease(part)), [mix(0, -1, clamp(part * 3)), mix(-1, 0, clamp(part * 2))], 1, squash * (1 - clamp(part * 4)),
    );
    rift.paint();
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
