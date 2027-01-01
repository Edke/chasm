import type { Rift } from '../rift';
import { put, wait, wakeUp, type Egg } from './egg';
import type { Twists } from './twists';

/** The app's own card for an approval. */
const ASK = `<p><span class="icon icon-approval"></span>Allow the creature to <code>Eat</code> this?</p>
  <div class="what"><svg viewBox="0 0 20 20" aria-hidden="true"><path fill="#43dea0" d="m2 11 4-8 8-1 5 7-3 8-9 1z" /><path fill="#b9ffe4" d="m2 11 4-8 8-1-4 8z" /><path fill="#0b8a63" d="m7 18 3-8 9-1-3 8z" /></svg>1 stone <span>from the top of the heap</span></div>
  <div class="answers"><button type="button">Allow once</button><button type="button">Always allow stones</button><button type="button">Deny</button></div>`;

/** How much bigger it is after a whole heap. */
export const FED = 1.1;

/** The first stones it tastes one by one. */
const TASTES = [1, 1, 1, 2, 3, 5];

/** It eats the whole heap, grows with it, takes on the logo's colors, and then it has to go. */
export async function feast(rift: Rift, signal: AbortSignal, twists?: Twists) {
  const [{ meal }, { launch }] = await Promise.all([import('./meal'), import('./launch')]);
  if (signal.aborted) return;
  const pit = rift.pit!;
  const all = rift.lying.length;
  let eaten = 0;
  const at = meal(rift, signal, () => {
    const part = Math.min(1, ++eaten / all);
    pit.vivid = Math.min(1, 2 * part);
    // A bigger mouth eats faster, so it grows early.
    return 1 + FED * part ** 0.7 * (0.75 + 0.25 * part);
  });
  let tastes = 0;
  // Some may still be on their way down.
  while (rift.lying.length || rift.falling.length) {
    if (at.crowded()) {
      await at.gorge();
      tastes = TASTES.length;
    } else await at.stamp(TASTES[tastes++]);
  }
  await at.finish();
  at.end();
  await launch(rift, signal, twists);
}

/** Opens the card beside the pit. */
export function askCard(rift: Rift, signal: AbortSignal) {
  const pit = rift.pit!;
  const card = put(rift, rift.seen(pit.x + 122, pit.y - 6), 'ask', ASK, signal);
  card.role = 'dialog';
  card.ariaLabel = 'The creature asks for approval';
  return { card, buttons: [...card.querySelectorAll('button')] };
}

/** The creature is an agent too, and asks before it eats. */
export const permission: Egg = {
  name: 'Permission prompt',
  by: 'Opus',
  how: 'With the creature awake, leave it alone for six seconds',
  creature: true,
  start(rift, signal) {
    let busy = false;

    async function ask(): Promise<void> {
      const pit = rift.pit!;
      busy = pit.stay = true;
      pit.look = [0.1, 1];
      await wait(800, signal);
      pit.look = [0, 0];
      await wait(600, signal);
      pit.look = undefined;
      const { card, buttons } = askCard(rift, signal);
      const answer = await new Promise<number>((done) => buttons.forEach((b, i) => b.addEventListener('click', () => done(i))));
      if (answer === 2) {
        card.classList.add('denied');
        card.innerHTML = '<p>You’re absolutely right. Stones are not food.</p>';
        pit.hide = true;
        await wait(3000, signal);
        pit.hide = false;
        card.remove();
      } else {
        card.remove();
        if (answer === 0) {
          const { meal } = await import('./meal');
          if (signal.aborted) return;
          const at = meal(rift, signal, () => pit.size);
          await at.stamp(1);
          await at.finish();
          at.end();
          await wait(4000, signal);
          if (rift.lying.length) return ask();
        } else await feast(rift, signal);
      }
      pit.stay = busy = false;
      pit.look = undefined;
    }

    signal.addEventListener('abort', () => {
      if (rift.pit) Object.assign(rift.pit, { stay: false, hide: false, size: 1, vivid: 0, look: undefined, drop: 0, turn: 0 });
    });
    // It asks once in a while, not each time it has sat for long enough.
    let next = 0;
    let moved = performance.now();
    for (const event of ['pointermove', 'keydown', 'wheel']) window.addEventListener(event, () => (moved = performance.now()), { signal, passive: true });
    const timer = setInterval(() => {
      if (document.hidden) return;
      const pit = rift.pit;
      if (!pit || pit.stay || performance.now() < next || pit.up < 0.95 || !rift.lying.length || rift.away(rift.floor)) return;
      if (Math.min(pit.calm - 3, (performance.now() - moved) / 1000) < 6 || rift.frame.querySelector('.egg')) return;
      next = performance.now() + 60_000;
      void ask();
    }, 250);
    signal.addEventListener('abort', () => clearInterval(timer));
    return () => {
      if (!busy) void wakeUp(rift, signal).then(() => {
        if (!busy) return ask();
      });
    };
  },
};
