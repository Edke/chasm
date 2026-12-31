import { shine, type Ledge } from './shine';

/**
 * What bridges the chasm feels the stones below it. The demo's window and the
 * status bar hang on springs, and each stone that hits the rock under them or
 * passes by gives them a push, by its weight and speed. Its light shines
 * through the window.
 */
export interface Felt {
  what: 'hit' | 'break' | 'move';
  x: number;
  y: number;
  /** Where it was a moment ago, for a move. */
  from?: number;
  /** In pixels per second. */
  speed: number;
  grains: number;
}
export const NOTICES = { jolt: 'Bar jolts', spike: 'Graph spikes', shudder: 'Window shudders' };

/** Something on a spring that swings `beats` times a second and calms by `drag`. */
class Spring {
  at = 0;
  speed = 0;
  constructor(private beats: number, private drag: number, private most: number) {}
  push(speed: number) {
    this.speed += speed;
  }
  /** Moves on, and returns whether it still swings. */
  step(dt: number) {
    const pull = (this.beats * 2 * Math.PI) ** 2;
    // In small steps, as a stiff spring runs away in large ones.
    for (let left = dt; left > 1e-5; left -= 1 / 240) {
      const part = Math.min(1 / 240, left);
      this.speed += (-pull * this.at - this.drag * this.speed) * part;
      this.at = Math.max(-this.most, Math.min(this.most, this.at + this.speed * part));
    }
    if (Math.abs(this.at) > 0.03 || Math.abs(this.speed) > 1) return true;
    this.at = this.speed = 0;
    return false;
  }
}

export function bridges(frame: HTMLElement) {
  const stage = frame.querySelector<HTMLElement>('.workspace .stage')!;
  const bar = frame.querySelector<HTMLElement>('[data-strip]')!;
  const on: Record<keyof typeof NOTICES, boolean> = { jolt: true, spike: true, shudder: true };
  const glass = shine(stage);

  const windowUp = new Spring(8, 13, 9);
  const windowTurn = new Spring(6.5, 11, 0.5);
  const barUp = new Spring(10, 15, 7);
  const items = [...bar.children].map((el) => ({ el: el as HTMLElement, up: new Spring(8, 11, 8), x: 0 }));
  const place = { stage: [0, 0], left: 0, bar: 0 };

  // Unlike the box on the screen, the offsets leave out what the springs do.
  const top = (el: HTMLElement | null): number => (el && el !== frame ? el.offsetTop + top(el.offsetParent as HTMLElement | null) : 0);
  const left = (el: HTMLElement | null): number => (el && el !== frame ? el.offsetLeft + left(el.offsetParent as HTMLElement | null) : 0);
  new ResizeObserver(() => {
    place.stage = [top(stage), top(stage) + stage.offsetHeight];
    place.left = left(stage);
    glass.size(stage.offsetWidth, stage.offsetHeight);
    place.bar = top(bar);
    for (const item of items) item.x = left(item.el) + item.el.offsetWidth / 2;
  }).observe(frame);

  const allSprings = [windowUp, windowTurn, barUp, ...items.map((item) => item.up)];
  let last = 0;
  let swings = false;
  function swing(now: number) {
    const dt = Math.min(0.05, (now - last) / 1000);
    last = now;
    swings = false;
    for (let i = 0; i < allSprings.length; i++) if (allSprings[i].step(dt)) swings = true;
    const set = (el: HTMLElement, y: number, turn = 0) => {
      el.style.translate = y ? `0 ${y.toFixed(2)}px` : '';
      el.style.rotate = turn ? `${turn.toFixed(3)}deg` : '';
    };
    set(stage, windowUp.at, windowTurn.at);
    set(bar, barUp.at);
    for (const { el, up } of items) set(el, up.at);
    if (swings) requestAnimationFrame(swing);
  }
  function go() {
    if (swings) return;
    swings = true;
    last = performance.now();
    requestAnimationFrame(swing);
  }
  const either = () => (Math.random() < 0.5 ? -1 : 1);

  return {
    on,
    glass,
    /** Tells the window what the chasm below it looks like. */
    over(rows: () => Ledge[]) {
      glass.over(() => ({ rows: rows(), left: place.left, top: place.stage[0] }));
    },
    /** Returns whether one of them took the push, so that the page need not. */
    feel({ what, x, y, from = y, speed, grains }: Felt) {
      glass.at(x - place.left, y - place.stage[0], grains, what === 'move' ? 0 : what === 'break' ? 1 : Math.min(1, speed / 700));
      if (what !== 'move') {
        if (!on.shudder || y < place.stage[0] || y > place.stage[1]) return false;
        const force = what === 'break' ? 60 + grains * 14 : (speed / 900) * 48 * Math.sqrt(grains);
        windowUp.push(-force);
        windowTurn.push(force * 0.022 * either());
        go();
        return true;
      }
      if (from >= place.bar || y < place.bar) return false;
      const force = (speed / 900) * grains;
      if (on.jolt) {
        barUp.push(-135 * force);
        // What is nearest to the chasm hops the most.
        for (const item of items) item.up.push(-210 * force * Math.exp(-Math.abs(item.x - x) / 260) * (0.6 + Math.random() * 0.8));
        go();
      }
      if (on.spike) bar.dispatchEvent(new CustomEvent('surge', { detail: Math.min(1, 0.12 * force) }));
      return on.jolt;
    },
  };
}
