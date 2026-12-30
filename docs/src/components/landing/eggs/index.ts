import type { Rift } from '../rift';
import { cursor } from './cursor';
import type { Egg } from './egg';
import { incident } from './incident';
import { permission } from './permission';

export const EGGS = { permission, cursor, incident } satisfies Record<string, Egg>;
export type EggName = keyof typeof EGGS;

/** Hides the eggs on the page, and takes them away again. */
export function eggs(rift: Rift) {
  const hidden = new Map<EggName, { stop: AbortController; show: () => void }>();
  const all = {
    set(name: EggName, on: boolean) {
      const egg = hidden.get(name);
      if (on === !!egg) return;
      if (egg) {
        egg.stop.abort();
        hidden.delete(name);
        return;
      }
      const stop = new AbortController();
      hidden.set(name, { stop, show: EGGS[name].start(rift, stop.signal) });
    },
    /** Sets one off at once. */
    show: (name: EggName) => hidden.get(name)?.show(),
  };
  for (const name of Object.keys(EGGS) as EggName[]) all.set(name, true);
  return all;
}
