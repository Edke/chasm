// @ts-check
import { readFileSync } from 'node:fs';
import starlight from '@astrojs/starlight';
import { defineConfig } from 'astro/config';
import { parse } from 'yaml';

/** @type {{ group: string, pages: string[] }[]} */
const groups = parse(readFileSync(new URL('./sidebar.yaml', import.meta.url), 'utf8'));

/**
 * Fontsource's `swap` draws a page in the system font until Inter is there,
 * which shows as a blink. `optional` keeps the font a page is first drawn in.
 */
const keepFirstFont = {
  postcssPlugin: 'keep-first-font',
  Declaration: {
    /** @param {{ value: string }} decl */
    'font-display'(decl) {
      if (decl.value === 'swap') decl.value = 'optional';
    },
  },
};

const site = 'https://chasm.build';

export default defineConfig({
  site,
  vite: {
    css: { postcss: { plugins: [keepFirstFont] } },
    server: { fs: { allow: ['.', '../assets', '../crates/chasm-app-base/assets', '../scripts/demo_icons'] } },
  },
  integrations: [
    starlight({
      title: 'Chasm',
      logo: {
        dark: '../assets/logo-dark.svg',
        light: '../assets/logo-light.svg',
        replacesTitle: true,
      },
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/raine/chasm' }],
      sidebar: groups.map(({ group, pages }) => ({ label: group, items: pages })),
      head: [
        { tag: 'meta', attrs: { property: 'og:image', content: `${site}/social-card.png` } },
        { tag: 'meta', attrs: { property: 'og:image:width', content: '2400' } },
        { tag: 'meta', attrs: { property: 'og:image:height', content: '1260' } },
        { tag: 'meta', attrs: { property: 'og:image:alt', content: 'Chasm: a native workspace for coding agents' } },
        { tag: 'script', attrs: { src: '/image-zoom.js', defer: true } },
        { tag: 'script', attrs: { src: '/still-loops.js', defer: true } },
      ],
      components: { Head: './src/components/Head.astro' },
      customCss: ['./src/styles/docs.css'],
      expressiveCode: {
        themes: ['github-dark', 'github-light'],
        useStarlightUiThemeColors: true,
        styleOverrides: {
          borderRadius: '8px',
          frames: { frameBoxShadowCssValue: 'none' },
        },
      },
    }),
  ],
});
