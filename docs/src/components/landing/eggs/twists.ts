/** What can happen on a launch, and how likely each is. */
export const TWISTS = {
  dud: { name: 'Fails at first', chance: 0.35 },
  rocks: { name: 'Rocks come down', chance: 0.4 },
  split: { name: 'Splits at the fork', chance: 1 },
  reentry: { name: 'Falls back in', chance: 0.05 },
};
export type Twist = keyof typeof TWISTS;
export type Twists = ReadonlySet<Twist>;

/** What happens on the next launch. */
export const draw = (): Twists => new Set((Object.keys(TWISTS) as Twist[]).filter((twist) => Math.random() < TWISTS[twist].chance));
