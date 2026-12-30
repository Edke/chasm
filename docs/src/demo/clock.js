// The demo's own time. It moves only when `tick` moves it, so the demo can be
// paused, and any moment of it reached at once.
const clock = (() => {
  const RealDate = Date;
  const start = new RealDate(2026, 11, 30, 14, 2).getTime();
  const timers = new Map();
  let frames = [];
  let now = 0;
  let ids = 0;

  const add = (run, wait, every, args) => {
    timers.set(++ids, { run, at: now + Math.max(1, wait || 0), every: every && Math.max(1, wait || 0), args });
    return ids;
  };
  window.setTimeout = (run, wait, ...args) => add(run, wait, false, args);
  window.setInterval = (run, wait, ...args) => add(run, wait, true, args);
  window.clearTimeout = window.clearInterval = (id) => timers.delete(id);
  window.requestAnimationFrame = (run) => {
    frames.push([++ids, run]);
    return ids;
  };
  window.cancelAnimationFrame = (id) => (frames = frames.filter(([other]) => other !== id));
  performance.now = () => now;
  window.Date = class extends RealDate {
    constructor(...args) {
      if (args.length) super(...args);
      else super(start + now);
    }
    static now() {
      return start + now;
    }
  };

  let seed = 7;
  Math.random = () => {
    seed = (seed * 16807) % 2147483647;
    return seed / 2147483647;
  };

  return {
    get now() {
      return now;
    },
    /** Runs what is due up to `to`, in order. */
    tick(to) {
      for (;;) {
        let next;
        for (const [id, timer] of timers) if (timer.at <= to && (!next || timer.at < next[1].at)) next = [id, timer];
        if (!next) break;
        const [id, timer] = next;
        now = Math.max(now, timer.at);
        if (timer.every) timer.at = now + timer.every;
        else timers.delete(id);
        timer.run(...timer.args);
      }
      now = to;
      const due = frames;
      frames = [];
      for (const [, run] of due) run(now);
    },
  };
})();
