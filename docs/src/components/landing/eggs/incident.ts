import { call } from '../sound';
import { incident as state } from '../statusbar';
import type { Stone } from '../tumble';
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
    let outageTime = 0;
    let openSince = 0;
    let barY = 0;
    const measureBar = () => {
      barY = bar.getBoundingClientRect().top - rift.frame.getBoundingClientRect().top;
    };
    measureBar();
    const ro = new ResizeObserver(measureBar);
    ro.observe(rift.frame);
    const draw = () => bar.dispatchEvent(new CustomEvent('surge', { detail: 0 }));

    /** True only when the bar and the card above it are actually in view. */
    const barVisible = () => {
      const r = bar.getBoundingClientRect();
      return r.top >= 140 && r.bottom <= innerHeight;
    };
    const cardOpen = () => server.matches(':hover, :focus-within') && barVisible();

    const steer = (dt: number) => {
      if (down) {
        outageTime += dt;
        const drag = Math.exp(-dt * 6);
        for (let i = 0; i < rift.falling.length; i++) {
          const s = rift.falling[i];
          const phase = (s.voice ?? 0.5) * 6.283;
          s.vx *= drag;
          s.vy *= drag;
          // Brake into gentle zero-G drift and bobbing so it reads as weightless, not frozen.
          const driftX = s.vx + Math.cos(outageTime * 1.7 + phase) * 10;
          const driftY = s.vy - 18 + Math.sin(outageTime * 2.4 + phase) * 14;
          s.y += driftY * dt;
          s.x = rift.within(s.x + driftX * dt, s.y);
          const spin = Math.abs(s.spin) > 0.5 ? s.spin * 0.22 : phase > 3.14 ? 0.9 : -0.9;
          s.turn += spin * dt;
        }
        return true;
      }
      if (busy || !rift.falling.length) {
        openSince = 0;
        return false;
      }
      const now = performance.now();
      for (let i = 0; i < rift.falling.length; i++) {
        const s = rift.falling[i];
        if ((before.get(s) ?? s.y) < barY && s.y >= barY) passed.push(now);
        before.set(s, s.y);
      }
      let keep = 0;
      for (let i = 0; i < passed.length; i++) if (now - passed[i] < 1500) passed[keep++] = passed[i];
      passed.length = keep;
      if (cardOpen()) {
        if (!openSince) openSince = now;
        if (passed.length > 4 && now - openSince >= 250) void fail();
      } else {
        openSince = 0;
      }
      return false;
    };

    const restore = () => {
      down = false;
      server.classList.remove('overloaded', 'incident');
      state.load = state.process = state.card = undefined;
      draw();
    };

    async function fail() {
      busy = true;
      openSince = 0;
      server.classList.add('overloaded');
      state.load = 1;
      state.process = '<p class="ends hot"><span>gravity <small>42069</small></span><span>3198%</span></p>';
      draw();
      // Abort cleanly if the visitor closes the card or scrolls away during the spike.
      for (let i = 0; i < 11; i++) {
        await wait(100, signal);
        if (!cardOpen()) {
          restore();
          busy = false;
          return;
        }
      }
      server.classList.remove('overloaded');
      server.classList.add('incident');
      state.load = 0;
      outageTime = 0;
      down = true;
      call('switch');
      state.card = '<p class="ends"><b>build-box</b><span class="oom-tag"><i class="dot"></i>SIGKILL</span></p><div class="oom"><p class="oom-title"><b>OOM killed</b><code>gravity</code></p><p class="oom-meta"><span>pid 42069</span><span>63.8 / 64 GB</span><span>exit 137</span></p></div><div class="oom-track"><i></i></div><p class="foot">Restarting <code>gravity.service</code><b data-left>3s</b></p>';
      draw();
      for (let left = 3; left; left--) {
        const label = server.querySelector('[data-left]');
        if (label) label.textContent = `${left}s`;
        for (let tick = 0; tick < 10; tick++) {
          await wait(100, signal);
          if (!barVisible()) break;
        }
        if (!barVisible()) break;
      }
      restore();
      // Gravity kicks back in: jolt the bar and nudge suspended stones downward.
      for (let i = 0; i < rift.falling.length; i++) rift.falling[i].vy = Math.max(rift.falling[i].vy, 60);
      call('stamp', 6);
      bar.animate({ translate: ['0 0', '0 9px', '0 -4px', '0 3px', '0 -1px', '0 0'] }, 520);
      await wait(4000, signal);
      busy = false;
    }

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
