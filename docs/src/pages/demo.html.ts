import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import inter from '@fontsource-variable/inter/files/inter-latin-wght-normal.woff2?url';
import mono from '@fontsource-variable/jetbrains-mono/files/jetbrains-mono-latin-wght-normal.woff2?url';
import { transform as minifyCss } from 'lightningcss';
import { minifySync } from 'vite';

// The front page's demo: the app's HTML prototype with data and a script of
// its own, as one file. The page is built from `docs`.
const prototype = join(process.cwd(), '../prototype');
const read = (path: string) => readFileSync(path, 'utf8');
const own = (name: string) => read(join(process.cwd(), 'src/demo', name));

// Prototype modules the scripted demo never invokes (modals, pickers, settings,
// live keyboard handlers, etc.).
const UNUSED_SCRIPTS = new Set([
  'data',
  'boot',
  'session-restore',
  'settings',
  'settings-config',
  'diagnostics',
  'servers',
  'automations-page',
  'remove-worktree',
  'prefix-hints',
  'branch-file-pickers',
  'keyboard',
  'quote',
  'updates',
  'worktree-setup',
  'session-rename',
  'handover',
  'text-size',
  'debug-info',
  'fork',
]);

const UNUSED_STYLES = new Set([
  'css/native.css',
  'css/cleanup.css',
  'css/media.css',
  'css/diagnostics.css',
]);

export function GET() {
  const page = read(join(prototype, 'index.html'));
  const icons = Object.fromEntries(
    ['buoy-fw', 'yard-portal', 'trail-tiles'].map((name) => [
      name,
      read(join(process.cwd(), `../scripts/demo_icons/${name}.svg`)).replace('<svg ', '<svg width="18" height="18" '),
    ]),
  );
  const scripts = [...page.matchAll(/<script src="js\/(.+?)\.js"><\/script>/g)]
    .map(([, name]) => name)
    .filter((name) => !UNUSED_SCRIPTS.has(name))
    .map((name) => {
      const src = read(join(prototype, `js/${name}.js`));
      // The demo only uses the default dark scheme; drop the other 100 schemes.
      if (name === 'themes') {
        return src.replace(
          /const THEMES = \[\s*(\{"id":"default"[^\n]+),[\s\S]*?\n\];/,
          'const THEMES = [\n  $1\n];',
        );
      }
      return src;
    });
  const code = [
    own('contain.js'),
    own('clock.js'),
    own('data.js'),
    ...scripts,
    `const ICONS = ${JSON.stringify(icons)};`,
    // The prototype's scripts share their globals: these keep to themselves.
    `window.demo = (() => {\n${own('phone.js')}\n${own('stream.js')}\n${own('status.js')}\n${own('play.js')}\nreturn demo;\n})();`,
  ]
    .join('\n;')
    .replaceAll('raine@', 'mira@')
    .replaceAll("'raine'", "'mira'")
    .replaceAll('cachy', 'studio')
    .replaceAll('iPhone 16 Pro', 'iPhone 17')
    .replace(/OS 18\.[24]/g, 'OS 27.3');
  const styles = [...page.matchAll(/<link rel="stylesheet" href="(.+?)">/g)]
    .map(([, path]) => path)
    .filter((path) => !UNUSED_STYLES.has(path))
    .map((path) =>
      // contain.js marks what has the focus.
      read(join(prototype, path)).replaceAll(':focus-within', ':has(.focused)').replace(/:focus(-visible)?\b/g, '.focused'),
    );
  const fonts = [['Inter', inter], ['JetBrains Mono', mono]].map(
    ([family, url]) => `@font-face { font-family: '${family}'; font-weight: 100 800; src: url('${url}') format('woff2'); }`,
  );
  const css = minifyCss({
    filename: 'demo.css',
    code: Buffer.from([...fonts, ...styles, own('demo.css')].join('\n')),
    minify: true,
  }).code.toString();
  const minified = minifySync('demo.js', code, { module: false, compress: true, mangle: { toplevel: false } });
  if (minified.errors.length) throw new Error(minified.errors.map((error) => error.message).join('\n'));

  const html = page
    .replace(/<title>.*?<\/title>/, '<title>Chasm demo</title><meta name="robots" content="noindex">')
    .replace(/<link rel="stylesheet".*?>\n/g, '')
    .replace(/<script src=.*?<\/script>\n/g, '')
    .replace('</head>', () => `<style>${css}</style></head>`)
    .replace('</body>', () => `<script>${minified.code.replaceAll('</script', '<\\/script')}</script></body>`);
  return new Response(html, { headers: { 'Content-Type': 'text/html; charset=utf-8' } });
}
