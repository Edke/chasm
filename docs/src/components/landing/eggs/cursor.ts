import { call } from '../sound';
import { clamp, ease, frames, put, wait, wakeUp, type Egg } from './egg';
import type { Point } from './arm';
import { feast } from './feast';
import { askCard } from './permission';

/** The system's own arrow is black on a Mac, and white elsewhere. */
const [FILL, EDGE] = /Mac/.test(navigator.userAgent) ? ['#000', '#fff'] : ['#fff', '#000'];
const ARROW = `<svg viewBox="0 0 16 24" width="16" height="24"><path fill="${FILL}" stroke="${EDGE}" stroke-width="1.2" stroke-linejoin="round" d="M1 1v18l4.3-4 2.9 6.9 3.2-1.4-2.9-6.7h6z" /></svg>`;
/** How close to the creature a pointer is near it, and how many milliseconds it puts up with that. */
const NEAR = 110;
const PATIENCE = 2000;
const between = (a: Point, b: Point, t: number): Point => [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];

/**
 * The creature snatches a pointer that stays near it, and approves its own
 * request with it. The page can't move the real one, so that is hidden until
 * the creature has thrown it back.
 */
export const cursor: Egg = {
  name: 'Borrows your cursor',
  by: 'Astra',
  how: 'Keep the cursor near the creature for two seconds',
  creature: true,
  start(rift, signal) {
    /** Where the real pointer is in the window. */
    let pointer: Point | undefined;
    const root = document.documentElement;
    const inFrame = ([x, y]: Point): Point => {
      const { left, top } = rift.frame.getBoundingClientRect();
      return [x - left, y - top];
    };

    async function play() {
      const pit = rift.pit!;
      // Before anything is waited for, or it would start again meanwhile.
      pit.stay = true;
      const { arm } = await import('./arm');
      if (signal.aborted) return;
      const head = () => rift.seen(pit.x, pit.y);
      const held = (): Point => [head()[0] - 6, head()[1] - 50];
      const start = pointer ? inFrame(pointer) : held();
      // Its hands are behind the arrow, and their fingers close over it.
      // They cover all that the arms reach, as Safari doesn't repaint what is drawn beyond an image.
      const corner: Point = [head()[0] - 300, head()[1] - 300];
      const layer = () => put(rift, corner, 'arm', `<svg width="800" height="600" viewBox="${corner.join(' ')} 800 600"></svg>`, signal);
      const arms = layer();
      const arrow = put(rift, [0, 0], 'arrow', ARROW, signal);
      const fingers = layer();
      root.classList.add('taken');
      call('peek');

      /** Shows the arrow with its tip at a point, and how far each arm is out to it. */
      const show = (tip: Point, left: number, right: number, turn = 0) => {
        arrow.style.translate = `${tip[0] - 1}px ${tip[1] - 1}px`;
        arrow.style.rotate = `${turn}deg`;
        const drawn = [left, right].map((out, i) => {
          if (out < 0.04) return { back: '', front: '' };
          const side = i ? 1 : -1;
          const shoulder: Point = [head()[0] + side * 31, head()[1] + 21];
          // Together the hands hold the arrow from both sides. One alone comes
          // from below, so that what the arrow points at can be read.
          const alone = 1 - (i ? left : right);
          const grasp: Point = [tip[0] + 7 + side * 11 * (1 - alone) + 5 * alone, tip[1] + 18 + 6 * alone];
          const angle = Math.atan2(tip[1] + 6 - grasp[1], tip[0] + 7 - grasp[0]);
          return arm(shoulder, between(shoulder, grasp, out), angle, side, clamp((out - 0.8) / 0.2), out);
        });
        arms.firstElementChild!.innerHTML = drawn.map((d) => d.back).join('');
        fingers.firstElementChild!.innerHTML = drawn.map((d) => d.front).join('');
        const [hx, hy] = head();
        const far = Math.hypot(tip[0] - hx, tip[1] - hy) || 1;
        pit.look = [((tip[0] - hx) / far) * clamp(far / 40), ((tip[1] - hy) / far) * clamp(far / 40)];
      };
      /** Moves the arrow to a point in `seconds`. */
      let at = start;
      const go = async (to: Point, seconds: number, left: [number, number], right: [number, number]) => {
        const from = at;
        await frames((t) => {
          const part = ease(clamp(t / seconds));
          at = between(from, to, part);
          show(at, left[0] + (left[1] - left[0]) * part, right[0] + (right[1] - right[0]) * part);
          return part < 1;
        }, signal);
      };
      const hold = (seconds: number, look?: Point) =>
        frames((t) => {
          if (look) pit.look = look;
          return t < seconds;
        }, signal);

      // The nearer hand grabs it, so that no arm crosses its face, and the
      // other one helps to pull it down.
      const near = start[0] < head()[0];
      const [left, right] = [Number(near), Number(!near)];
      await go(start, 0.35, [0, left], [0, right]);
      await hold(0.15);
      await go(held(), 0.45, [left, 1], [right, 1]);
      await hold(0.5);
      // It has an idea.
      const { card, buttons } = askCard(rift, signal);
      card.style.pointerEvents = 'none';
      await hold(0.8, [1, -0.1]);
      await hold(0.5, [0, 0]);

      const middle = (b: Element): Point => {
        const { left, top, width, height } = b.getBoundingClientRect();
        return inFrame([left + width / 2, top + height / 2]);
      };
      /** It draws back, strikes the button with the arrow and leans on it, and all of it gives way and springs back. */
      const strike = async (button: HTMLElement) => {
        const from = at;
        const aim = middle(button);
        const back: Point = [aim[0] - 12, aim[1] - 24];
        pit.lids = 0.55;
        await frames((t) => {
          const part = ease(clamp(t / 0.26));
          at = between(from, back, part);
          show(at, 0, 1, -14 * part);
          arrow.style.scale = String(1 + 0.18 * part);
          pit.turn = -0.13 * part;
          pit.drop = -4 * part;
          rift.paint();
          return t < 0.34;
        }, signal);
        await frames((t) => {
          const part = clamp(t / 0.07) ** 2;
          at = between(back, aim, part);
          show(at, 0, 1, -14 * (1 - part));
          arrow.style.scale = String(1.18 - 0.3 * part);
          pit.turn = -0.13 + 0.25 * part;
          pit.drop = -4 + 10 * part;
          rift.paint();
          return part < 1;
        }, signal);

        // What it hits is the part of the card that goes in furthest.
        const box = card.getBoundingClientRect();
        const [cx, cy] = inFrame([box.left + box.width / 2, box.top + box.height / 2]);
        const tilt: Point = [(-(aim[1] - cy) / box.height) * 26, ((aim[0] - cx) / box.width) * 22];
        let sunk = 0;
        let speed = 26;
        let down = true;
        button.classList.add('pressed', 'clicked');
        call('press');
        await frames((t, dt) => {
          if (down && t > 0.17) {
            down = false;
            button.classList.remove('pressed');
            call('release');
          }
          for (let left = dt; left > 0; left -= 1 / 240) {
            const step = Math.min(left, 1 / 240);
            speed += (((down ? 1 : 0) - sunk) * 1100 - speed * 22) * step;
            sunk += speed * step;
          }
          card.style.transform = `perspective(700px) translateY(${4 * sunk}px) rotateX(${tilt[0] * sunk}deg) rotateY(${tilt[1] * sunk}deg)`;
          // The arrow stays on the button while it is down, and then bounces off.
          const off = clamp((t - 0.17) / 0.22);
          const [x, y] = middle(button);
          at = [x - 4 * off, y - 12 * off * (2 - off)];
          show(at, 0, 1);
          arrow.style.scale = String(0.88 + 0.12 * off);
          pit.turn = 0.12 * (1 - off);
          pit.drop = 6 * (1 - off);
          pit.lids = 0.55 + 0.45 * off;
          rift.paint();
          return t < 0.55;
        }, signal);
        card.style.transform = '';
      };
      const [once, always] = buttons;
      await go(held(), 0.25, [1, 0], [1, 1]);
      await go(middle(once), 0.9, [0, 0], [1, 1]);
      once.classList.add('over');
      await hold(0.65);
      once.classList.remove('over');
      await go(middle(always), 0.45, [0, 0], [1, 1]);
      always.classList.add('over');
      await hold(0.4);
      await strike(always);
      card.classList.add('leaves');
      void wait(160, signal).then(() => card.remove());

      // It flies in an arc to wherever the pointer is by then.
      const from = at;
      await frames((t) => {
        const part = clamp(t / 0.6);
        const to = pointer ? inFrame(pointer) : start;
        const [x, y] = between(from, to, part);
        show([x, y - Math.sin(part * Math.PI) * 90], 0, clamp(1 - t * 4), 360 * part);
        return part < 1;
      }, signal);
      arrow.remove();
      arms.remove();
      fingers.remove();
      root.classList.remove('taken');

      pit.look = undefined;
      await feast(rift, signal);
      pit.stay = false;
      pit.look = undefined;
    }

    window.addEventListener('pointermove', (event) => {
      if (event.pointerType !== 'touch') pointer = [event.clientX, event.clientY];
    }, { signal });
    root.addEventListener('pointerleave', () => (pointer = undefined), { signal });
    const free = () => !!rift.pit && !rift.pit.stay;
    const lingers = () => {
      if (document.hidden || !pointer || !free() || rift.pit!.up < 0.95) return false;
      const [x, y] = inFrame(pointer);
      const [hx, hy] = rift.seen(rift.pit!.x, rift.pit!.y);
      return Math.hypot(x - hx, y - hy) < NEAR;
    };
    let since: number | undefined;
    const timer = setInterval(() => {
      if (!lingers()) return void (since = undefined);
      since ??= performance.now();
      if (performance.now() - since >= PATIENCE) void play();
    }, 100);
    signal.addEventListener('abort', () => {
      clearInterval(timer);
      root.classList.remove('taken');
      if (rift.pit) Object.assign(rift.pit, { stay: false, size: 1, vivid: 0, eaten: 0, look: undefined, drop: 0, turn: 0, lids: 1 });
    });
    return () => {
      if (free()) void wakeUp(rift, signal).then(() => {
        if (free()) return play();
      });
    };
  },
};
