import type { Rift } from '../rift';
import { until } from './egg';
import type { Twists } from './twists';

/** How much bigger it is once it is full. */
export const FED = 1.1;
/** How many stones it eats before it has to go. */
export const appetite = { full: 100 };
/** From what part of them on it is almost full. */
const NEARLY = 0.75;

/** The first stones it tastes one by one. */
const TASTES = [1, 1, 1, 2, 3, 5];

/**
 * It eats all there is, and then whatever is dropped to it, while someone
 * watches. It grows with it and takes on the logo's colors, and once it is full
 * it has to go.
 */
export async function feast(rift: Rift, signal: AbortSignal, twists?: Twists) {
  const [{ meal }, { launch }] = await Promise.all([import('./meal'), import('./launch')]);
  if (signal.aborted) return;
  const pit = rift.pit!;
  // A heap that is more than enough is eaten all the same, and it grows until the end of it.
  const all = Math.max(appetite.full, pit.eaten + rift.lying.length);
  const at = meal(rift, signal, () => {
    const part = Math.min(1, ++pit.eaten / all);
    pit.vivid = Math.min(1, 2 * part);
    // A bigger mouth eats faster, so it grows early.
    return 1 + FED * part ** 0.7 * (0.75 + 0.25 * part);
  });
  const full = () => pit.eaten >= appetite.full;
  const watched = () => !document.hidden && !rift.away(rift.floor);
  let tastes = 0;
  for (;;) {
    // Once it is full, some may still be on their way down.
    while (rift.lying.length || at.coming() || (full() && rift.falling.length)) {
      if (!watched()) await until(watched, signal);
      if (at.crowded()) {
        await at.gorge();
        tastes = TASTES.length;
      } else if (at.coming()) await at.snatch();
      else await at.stamp(TASTES[tastes++]);
    }
    if (full()) break;
    await at.beg(pit.eaten < NEARLY * appetite.full ? 'hungry' : 'nearly', () => watched() && (!!rift.lying.length || !!at.coming()));
  }
  await at.finish();
  at.end();
  pit.eaten = 0;
  await launch(rift, signal, twists);
}
