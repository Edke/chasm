// The front page's terminal demo. Everything on screen follows from the time
// `t` in seconds, so it can be paused and entered at any step.

export const steps = [
  { keys: 'v', label: 'Split right', at: 3 },
  { keys: 's', label: 'Split down', at: 6.7 },
  { keys: 'h', label: 'Move left', at: 10.9 },
  { keys: 'p', label: 'Popup', at: 17.2 },
  { keys: 'c', label: 'New tab', at: 22.2 },
  { keys: '⌘Q', label: 'Quit', at: 28 },
];
const END = 34.5;

/** When a prefix and its key are shown before they act. */
const LEAD = 0.7;
const AT = {
  dev: 3.7,
  test: 7.4,
  back: 11.6,
  popup: 17.9,
  hide: 21.6,
  log: 22.9,
  close: 29.2,
  open: 31.4,
};
const presses: [at: number, key: string, label: string][] = [
  [AT.dev, 'v', 'Split right'],
  [AT.test, 's', 'Split down'],
  [AT.back, 'h', 'Move left'],
  [AT.popup, 'p', 'Popup'],
  [AT.hide, 'p', 'Hide popup'],
  [AT.log, 'c', 'New tab'],
  [AT.close, '⌘Q', 'Quit'],
];

const escape = (s: string) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;');
const paint = (color: string, s: string) => `<i class="${color}">${s}</i>`;
/** How many characters fit in a line of the terminal being drawn. */
let columns = 80;
const place = '~/c/y/passkey % ';
/** The prompt, with the branch at the right while the command leaves room. */
function prompt(command: string, t: number) {
  const dirty = t >= SAVED && t < COMMITTED;
  const branch = `passkey${dirty ? ' *' : ''} ■`;
  const right = `<i class="branch">${paint('green', '<b>passkey</b>')}${dirty ? paint('blue', ' *') : ''} ■</i>`;
  const fits = columns > place.length + command.length + branch.length + 1;
  return `${fits ? right : ''}${paint('cyan', '~/c/y/passkey')} ${paint('green', '%')} `;
}
const caret = '<i class="caret"></i>';

/** The part of `text` typed by `t`, from `at` on. */
const typed = (text: string, at: number, t: number, pace = 0.05) =>
  text.slice(0, Math.max(0, Math.floor((t - at) / pace)));

/** A command typed at `at`, and its lines so many seconds after it ran. */
function shell(t: number, at: number, command: string, lines: [number, string][], ends = true) {
  const ran = t - at - command.length * 0.05 - 0.25;
  if (ran < 0) return prompt(command, t) + typed(command, at, t) + caret;
  const out = lines.filter(([after]) => ran >= after).map(([, line]) => line);
  const done = ends && ran >= lines[lines.length - 1][0] + 0.15;
  return [prompt(command, t) + command, ...out, done ? prompt('', t) + caret : caret].join('\n');
}

function colour(code: string) {
  const kinds =
    /("[^"]*")|\b(import|from|export|async|function|const|await|if|return|null)\b|\b(string|User|Date)\b|\b(\d[\d_]*)\b|\b([a-z]\w*)(?=\()/g;
  return escape(code).replace(kinds, (all, text, word, type, number) =>
    paint(text ? 'green' : word ? 'pink' : type ? 'yellow' : number ? 'orange' : 'blue', all),
  );
}

const code = `import { store } from "../store"

export async function verify(id: string) {
  const sent = await store.take(id)
  if (!sent) return null

  const key = await store.key(sent.user)
  return check(key, sent)
}

export async function begin(user: User) {
  const id = crypto.randomUUID()
  await store.put(id, {
    user: user.id,
    expires: Date.now() + 60_000,
  })
  return { id, rpId: "yard.example" }
}`.split('\n');
const fix = '  if (isOld(sent)) return null';
const FIXING = 12.5;
const SAVED = 14.9;
const COMMITTED = AT.popup + 2.8;

const files = [
  ['blue:assets', 'blue:node_modules', 'README.md'],
  ['blue:docs', 'package.json', 'blue:src'],
  ['index.html', 'blue:public', 'blue:tests'],
  ['LICENSE', 'red:release.sh', 'vite.config.ts'],
]
  .map((row) =>
    row
      .map((cell) => {
        const [name, color] = cell.split(':').reverse();
        return (color ? paint(color, name) : name) + ' '.repeat(18 - name.length);
      })
      .join(''),
  )
  .join('\n');

function editor(t: number, rows: number) {
  const command = 'nvim src/auth/passkey.ts';
  if (t < 1.9) return `${prompt('ls', t)}ls\n${files}\n${prompt(command, t)}${typed(command, 0.4, t)}${caret}`;
  const lines = [...code];
  const fixing = t >= FIXING;
  if (fixing) lines.splice(5, 0, typed(fix, FIXING, t, 0.055));
  const current = fixing ? 5 : 4;
  const insert = fixing && t < SAVED - 0.6;
  const shown = Array.from({ length: Math.max(1, rows - 2) }, (_, i) => i).map((i) => {
    if (i >= lines.length) return `<span class="row">${paint('dim', '~')}</span>`;
    const line = lines[i];
    const on = i === current;
    // In normal mode the cursor is on a character, not after it.
    const text = !on
      ? colour(line)
      : insert
        ? colour(line) + caret
        : colour(line).replace(/(.)(<\/i>)$/, '<i class="at">$1</i>$2');
    return `<span class="row${on ? ' current' : ''}"><i class="ln">${i + 1}</i>${text}</span>`;
  });
  const command2 = t >= SAVED - 0.5 && t < SAVED + 1.6 ? (t < SAVED ? ':w' : '"passkey.ts" written') : '';
  return (
    `<span class="buffer">${shown.join('')}</span>` +
    `<span class="status"><b class="${insert ? 'insert' : ''}">${insert ? 'INSERT' : 'NORMAL'}</b>` +
    `passkey.ts${fixing && t < SAVED ? ' [+]' : ''}<span>${current + 1}:${lines[current].length + (insert ? 1 : 0)}</span></span>` +
    `<span class="cmdline">${command2 || ' '}</span>`
  );
}

const tick = paint('green', '✓');
const dev = (t: number) =>
  shell(
    t,
    AT.dev + 0.4,
    'npm run dev',
    [
      [0.3, ''],
      [0.6, ` ${paint('green', '<b>VITE</b> v7.2.4')}  ${paint('dim', 'ready in')} 412 ms`],
      [0.6, ''],
      [0.7, ` ${paint('green', '➜')}  Local  ${paint('cyan', 'http://localhost:5173')}`],
      [0.8, ''],
      ...((t >= SAVED + 0.25
        ? [[0, `${paint('dim', '14:02:19')} ${paint('green', 'hmr update')} passkey.ts`]]
        : []) as [number, string][]),
    ],
    false,
  );

function tests(t: number) {
  const again = t - SAVED - 0.5;
  if (again < 0)
    return shell(
      t,
      AT.test + 0.4,
      'npm test -- --watch',
      [
        [0.3, ''],
        [0.6, ` ${tick} session.test.ts  ${paint('dim', '5 tests')}`],
        [0.9, ` ${tick} billing.test.ts  ${paint('dim', '6 tests')}`],
        [1.2, ` ${paint('red', '✗ passkey.test.ts')}  ${paint('dim', '8 tests')}`],
        [1.3, `   ${paint('red', 'refuses an old challenge')}`],
        [1.4, ''],
        [1.5, ` ${paint('fail', ' FAIL ')} ${paint('red', '1 failed')}, 18 passed`],
      ],
      false,
    );
  const lines: [number, string][] = [
    [0, ` ${paint('dim', 'Rerun')} ${paint('blue', 'src/auth/passkey.ts')}`],
    [0, ''],
    [0.3, ` ${tick} session.test.ts  ${paint('dim', '5 tests')}`],
    [0.45, ` ${tick} billing.test.ts  ${paint('dim', '6 tests')}`],
    [0.7, ` ${tick} passkey.test.ts  ${paint('dim', '8 tests')}`],
    [0.8, ''],
    [0.9, ` ${paint('pass', ' PASS ')} ${paint('green', '19 passed')}`],
  ];
  return [...lines.filter(([after]) => again >= after).map(([, line]) => line), caret].join('\n');
}

const popup = (t: number) =>
  shell(t, AT.popup + 0.4, 'git commit -am "Refuse old challenges"', [
    [0.2, `[passkey ${paint('yellow', '7c1e0d2')}] Refuse old challenges`],
    [0.2, ` 1 file changed, ${paint('green', '1 insertion(+)')}`],
  ]);

const requests: [string, string, number, number][] = [
  ['GET', '/api/session', 200, 4],
  ['POST', '/api/passkey/begin', 200, 11],
  ['GET', '/api/invoices', 200, 23],
  ['POST', '/api/passkey/verify', 200, 17],
  ['GET', '/api/invoices/88', 304, 3],
  ['GET', '/api/session', 200, 5],
  ['POST', '/api/passkey/verify', 401, 6],
  ['GET', '/api/invoices', 200, 19],
];
function log(t: number) {
  const command = 'tail -f log/api.log';
  const ran = t - AT.log - 0.4 - command.length * 0.05 - 0.25;
  if (ran < 0) return prompt(command, t) + typed(command, AT.log + 0.4, t) + caret;
  const lines = [prompt(command, t) + command];
  // It starts with the last ten lines, as tail does.
  const count = 10 + Math.floor(ran / 0.28);
  for (let i = 0; i < count; i++) {
    const [method, path, status, ms] = requests[(i * 3) % 8];
    const time = `14:02:${String(24 + Math.floor(i * 0.28)).padStart(2, '0')}`;
    const tone = status >= 400 ? 'red' : status >= 300 ? 'yellow' : 'green';
    lines.push(
      `${paint('dim', time)}  ${paint(tone, String(status))}  ${paint(method === 'GET' ? 'blue' : 'pink', method.padEnd(4))}  ` +
        `${path.padEnd(20)} ${paint('dim', `${ms} ms`.padStart(5))}  ${paint('meter', '■'.repeat(Math.ceil(ms / 2)))}`,
    );
  }
  return [...lines, caret].join('\n');
}

const panes = { edit: editor, dev, test: tests, log, popup };

export function mount(root: HTMLElement) {
  const find = <E extends HTMLElement>(s: string) => root.querySelector<E>(s)!;
  const desk = find('.desk');
  const press = find('.press');
  const play = find('[data-play]');
  const tabCount = find('.tab .count');
  const marks = [...root.querySelectorAll<HTMLElement>('[data-step]')];
  const drawn = new Map<string, string>();
  const paneEls = Object.entries(panes).map(([id, show]) => {
    const pane = find(`[data-pane='${id}']`);
    const pre = pane.querySelector('pre')!;
    const name = pane.querySelector('h3 .name')!;
    return { id, show, pane, pre, name, fit: 1, cols: 80 };
  });
  let layoutKey = '';
  let lastPressHtml = '';

  function measurePanes() {
    for (const p of paneEls) {
      const style = getComputedStyle(p.pre);
      const room = p.pre.clientHeight - 2 * parseFloat(style.paddingTop);
      p.fit = Math.max(1, Math.floor((room + 1) / parseFloat(style.lineHeight)));
      p.cols = Math.floor((p.pre.clientWidth - 2 * parseFloat(style.paddingLeft)) / (parseFloat(style.fontSize) * 0.6));
    }
  }

  function draw(t: number) {
    const right = t >= AT.dev;
    const down = t >= AT.test;
    const second = t >= AT.log;
    const over = t >= AT.popup && t < AT.hide;
    const focus = second ? 'log' : over ? 'popup' : t >= AT.back || t < AT.dev ? 'edit' : t < AT.test ? 'dev' : 'test';
    desk.classList.toggle('right', right);
    desk.classList.toggle('down', down);
    desk.classList.toggle('second', second);
    desk.classList.toggle('over', over);
    desk.classList.toggle('shut', t >= AT.close && t < AT.open);

    tabCount.textContent = down ? '3' : right ? '2' : '';

    const nextLayout = `${right}${down}${second}${over}`;
    if (nextLayout !== layoutKey) {
      layoutKey = nextLayout;
      measurePanes();
    }

    for (const p of paneEls) {
      p.pane.classList.toggle('focus', p.id === focus);
      columns = p.cols;
      const text = p.show(t, p.fit);
      const key = `${p.fit} ${text}`;
      if (drawn.get(p.id) === key) continue;
      drawn.set(p.id, key);
      const full = p.id === 'edit' && t >= 1.9;
      p.pre.classList.toggle('full', full);
      // A terminal shows the last whole lines that fit.
      p.pre.innerHTML = full ? text : text.split('\n').slice(-p.fit).join('\n');
      p.name.textContent = full ? 'nvim' : 'zsh';
    }

    const pressed = presses.find(([at]) => t >= at - LEAD && t < at + 0.7);
    press.classList.toggle('on', !!pressed);
    if (pressed) {
      const [at, key, label] = pressed;
      // The prefix comes first, except before a shortcut of its own.
      const prefix = key.length > 1 ? '' : `<kbd class="${t >= at - 0.45 ? 'down' : ''}">⌃F</kbd>`;
      const html = `${prefix}<kbd class="${t >= at - 0.1 ? 'down' : ''}">${key}</kbd>${label}`;
      if (html !== lastPressHtml) {
        lastPressHtml = html;
        press.innerHTML = html;
      }
    }
    marks.forEach((mark, i) => {
      const from = steps[i].at;
      const to = steps[i + 1]?.at ?? END;
      mark.style.setProperty('--done', String(Math.max(0, Math.min(1, (t - from) / (to - from)))));
      mark.classList.toggle('on', t >= from && t < to);
    });
  }

  let t = 0;
  let last = 0;
  let running = false;
  const label = () => (play.textContent = running ? 'Pause' : t >= END ? 'Replay' : 'Play');

  function frame(now: number) {
    if (!running) return;
    t = Math.min(END, t + Math.min(0.1, (now - last) / 1000));
    last = now;
    draw(t);
    if (t >= END) {
      running = false;
      label();
    } else requestAnimationFrame(frame);
  }

  function run(on: boolean) {
    if (on && !running) {
      if (t >= END) t = 0;
      last = performance.now();
      requestAnimationFrame(frame);
    }
    running = on;
    label();
  }

  play.addEventListener('click', () => run(!running));
  marks.forEach((mark, i) =>
    mark.addEventListener('click', () => {
      t = steps[i].at;
      run(true);
    }),
  );
  new ResizeObserver(() => {
    layoutKey = '';
    draw(t);
  }).observe(desk);
  // Seeks from the console: root.dispatchEvent(new CustomEvent('seek', { detail: 12 })).
  root.addEventListener('seek', (e) => {
    run(false);
    t = (e as CustomEvent<number>).detail;
    draw(t);
  });

  if (matchMedia('(prefers-reduced-motion: reduce)').matches) {
    t = 16.8;
    draw(t);
    return;
  }
  draw(t);
  const seen = new IntersectionObserver(
    ([entry]) => {
      if (!entry.isIntersecting) return;
      seen.disconnect();
      run(true);
    },
    { threshold: 0.5 },
  );
  seen.observe(desk);
}
