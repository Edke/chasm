import type { Stone } from '../tumble';
import { incident as state } from '../statusbar';
import { until, wait, type Egg } from './egg';

/** A shower of stones is too much for the build server, and gravity runs on it. */
export const incident: Egg = {
  name: 'Production incident',
  by: 'Astra',
  how: 'Keep the build server’s card open while many stones fall past the status bar',
  start(rift, signal) {
    const bar = document.querySelector<HTMLElement>('[data-strip]')!;
    const server = bar.querySelector<HTMLElement>('[data-item="server"]')!;
    const before = new WeakMap<Stone, number>();
    const passed: number[] = [];
    let busy = false;
    let down = false;
    let barY = 0;
    const measureBar = () => {
      barY = bar.getBoundingClientRect().top - rift.frame.getBoundingClientRect().top;
    };
    measureBar();
    const ro = new ResizeObserver(measureBar);
    ro.observe(rift.frame);
    const draw = () => bar.dispatchEvent(new CustomEvent('surge', { detail: 0 }));

    const steer = (dt: number) => {
      if (down) {
        for (let i = 0; i < rift.falling.length; i++) rift.falling[i].turn += rift.falling[i].spin * dt * 0.04;
        return true;
      }
      if (busy || !rift.falling.length) return false;
      const now = performance.now();
      for (let i = 0; i < rift.falling.length; i++) {
        const s = rift.falling[i];
        if ((before.get(s) ?? s.y) < barY && s.y >= barY) passed.push(now);
        before.set(s, s.y);
      }
      let keep = 0;
      for (let i = 0; i < passed.length; i++) if (now - passed[i] < 1500) passed[keep++] = passed[i];
      passed.length = keep;
      if (passed.length > 4 && server.matches(':hover, :focus-within')) void fail();
      return false;
    };
    async function fail() {
      busy = true;
      state.load = 1;
      state.process = '<p class="ends hot"><span>gravity <small>42069</small></span><span>3198%</span></p>';
      draw();
      await wait(1100, signal);
      state.load = 0;
      down = true;
      for (let left = 3; left; left--) {
        state.card = `<p class="ends"><b>build-box</b><span class="hot">0%</span></p><p class="oom"><b>OOM killed gravity</b><br />restarting in ${left}s…</p>`;
        draw();
        await wait(1000, signal);
      }
      restore();
      bar.animate({ translate: ['0 0', '0 9px', '0 -4px', '0 3px', '0 -1px', '0 0'] }, 520);
      await wait(4000, signal);
      busy = false;
    }
    const restore = () => {
      down = false;
      state.load = state.process = state.card = undefined;
      draw();
    };
    rift.steers.add(steer);
    signal.addEventListener('abort', () => {
      ro.disconnect();
      rift.steers.delete(steer);
      restore();
    });
    return async () => {
      if (busy) return;
      bar.scrollIntoView({ block: 'center', behavior: 'smooth' });
      await wait(900, signal);
      server.focus({ preventScroll: true });
      const y = bar.getBoundingClientRect().top - rift.frame.getBoundingClientRect().top;
      // Enough of them that some hang above the bar when it happens.
      rift.rain(34, y - 420);
      await until(() => busy, signal);
      await until(() => !busy, signal);
      server.blur();
    };
  },
};
