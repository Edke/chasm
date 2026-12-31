import { readFileSync } from 'node:fs';
import { join } from 'node:path';

/** A theme as the app's HTML prototype has it, which is what the demo runs. */
export interface Theme {
  id: string;
  name: string;
  isDark: boolean;
  [color: string]: string | boolean;
}

const source = readFileSync(join(process.cwd(), '../prototype/js/themes.js'), 'utf8');
const list = source.match(/const THEMES = \[([\s\S]*?),?\n\];/)![1];

/** The app's built-in themes, the default first. The demo has no use for the terminal's own colors. */
export const themes: Theme[] = JSON.parse(`[${list}]`).map(({ ansi, termBg, termFg, ...theme }: Theme) => theme);
