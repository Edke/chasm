// Starts the prototype with the demo's data and plays the demo in it: keys
// are pressed at set times. It has no pointer: Chasm is worked from the keyboard.
/** How long the status bar has the start for itself. The rest's times count from its end. */
const INTRO = 6;
const STEPS = [
  { at: -INTRO, label: 'Status bar' },
  { at: 0, label: 'Chat' },
  { at: 8, label: 'Splits' },
  { at: 18.5, label: 'Diff' },
  { at: 27.3, label: 'Tabs' },
  { at: 34.5, label: 'Command palette' },
  { at: 40.5, label: 'Simulator' },
  { at: 59.4, label: 'Your own item' },
].map((step) => ({ ...step, at: step.at + INTRO }));
const END = 76 + INTRO;

SESSIONS = SESSIONS.filter((s) => OURS.sessions.includes(s.id));
for (let i = WORKTREES.length; i--; ) if (!OURS.worktrees.includes(WORKTREES[i].id)) WORKTREES.splice(i, 1);
delete WORKTREES.find;
delete PROJECTS.find;
AUTOS.length = 0;
STRAY.length = 0;
Object.assign(PROJ_SVGS, ICONS);
CHG_FILES['f-gps'] = DIFF;
S.proj = { work: 'buoy' };
S.sel = { work: 'gps' };
S.fopen = { trail: true, yard: true, buoy: true };
S.compactWorktrees = true;
Object.assign(CH, { open: false, view: 'all', timelineOpen: false, widthPct: 36 });
for (const s of SESSIONS) if (s.state === 'running') s.t0 = Date.now() - { gps: 78, huts: 215, passkey: 260 }[s.id] * 1000 || Date.now() - 64e3;

termPrompt = (t) => `<span class="term-c">${esc(termWt(t).name.split('/').pop())}</span> <span class="term-m">❯</span> `;

const paint = (text) => text.replace(/\{(\w) (.*?)\}/g, '<span class="term-$1">$2</span>');

// The simulator shows the demo's app, and says what the agent taps.
const makePlainDevice = makeDevice;
Object.assign(DEV_ICON, {
  inspect: '<path d="M13.5 5V4A1.5 1.5 0 0 0 12 2.5H4A1.5 1.5 0 0 0 2.5 4v8A1.5 1.5 0 0 0 4 13.5h1M6.5 6.5l7.75 2.8-3.45 1.5-1.5 3.45z"/>',
  history: '<circle cx="8" cy="8" r="6"/><path d="M8 4.8V8l2.2 1.4"/>',
});
makeDevice = (s) => {
  const pane = makePlainDevice(s);
  const part = (name) => pane.querySelector(`[data-${name}]`);
  part('screen').innerHTML = `<div class="phone">${phoneStatus}${phoneScreen}</div>`;
  part('marks').remove();
  part('strip').innerHTML = '<span class="ds-dot agent"></span><span class="ds-txt"></span><span class="recording">Recording</span>';
  return pane;
};
const plainRows = palSubRows;
palSubRows = () =>
  plainRows().map((row) => (PAL.sub === 'devices' ? { ...row, run: () => toggleDevice({ forceOpen: true }) } : row));

SESSIONS.find((s) => s.id === 'gps').steps[0].ms += INTRO * 1000;
render();

// Another tab of the passkey worktree: its dev server beside its tests.
{
  const worktree = WORKTREES.find((w) => w.id === 'y-pass');
  const shell = (cmd, output, holds) => {
    const t = newTerm(worktree);
    [termPrompt(t) + cmd, ...output].forEach((line) => termPrint(t, paint(line)));
    if (holds) t.run = { cmd, q: [], at: Date.now(), exit: 0, hold: true, name: 'node', pid: 47702, cpu: 0.4, cpu5: 0.5, mb: 142, ports: [], since: Date.now() - 24e5 };
    termInput(t);
    termHead(t);
    return { k: 'term', id: t.id };
  };
  const a = shell('npm run dev', ['&nbsp;', '  {g VITE} v7.2.4  ready in {c 412} ms', '&nbsp;', '  {g ➜}  Local:   {c http://localhost:5173/}', '&nbsp;', '{f 14:01:12} {c [vite]} hmr update {g /src/auth/passkey.ts}', '{f 14:01:40} {c [vite]} hmr update {g /src/pages/SignIn.tsx}'], true);
  const b = shell('npx vitest run src/auth', ['&nbsp;', ' {g ✓} src/auth/passkey.test.ts {f (6 tests)}', ' {g ✓} src/auth/session.test.ts {f (11 tests)}', ' {g ✓} src/auth/password.test.ts {f (8 tests)}', '&nbsp;', ' Test Files  {g 3 passed} (3)', '      Tests  {g 25 passed} (25)', '&nbsp;']);
  winsOf(worktree).list.push({ root: { k: 'split', dir: 'row', ratio: 0.5, a, b }, focus: b.id, zoom: false });
}
render();

const caps = document.body.appendChild(Object.assign(document.createElement('div'), { id: 'caps' }));

const at = (seconds, run) => setTimeout(run, (seconds + INTRO) * 1000);
const target = (find) => (typeof find === 'string' ? document.querySelector(find) : find());
/** Shows a key press, and what it does, at `seconds`. `run` does it, or is what to click for it. */
function press(seconds, keys, label, run) {
  at(seconds - 0.45, () => {
    caps.innerHTML = keys.map((key) => `<kbd>${key}</kbd>`).join('') + `<span>${label}</span>`;
    caps.classList.add('on');
  });
  at(seconds - 0.08, () => caps.classList.add('down'));
  at(seconds, () => (typeof run === 'string' ? target(run).click() : run()));
  at(seconds + 0.12, () => caps.classList.remove('down'));
  at(seconds + 0.6, () => caps.classList.remove('on'));
}
/** Types a command in the focused terminal and prints `lines`. */
function command(seconds, text, lines, holds) {
  const term = () => TERMS[curLayout().focus];
  let t;
  [...text].forEach((c, i) =>
    at(seconds + i * 0.045, () => {
      t ??= term();
      t.input += c;
      t.cur = t.input.length;
      termInput(t);
    }),
  );
  at(seconds + text.length * 0.045 + 0.25, () => {
    termPrint(t, termPrompt(t) + esc(text));
    t.input = '';
    t.cur = 0;
    termRun(t, text, lines, 0, holds);
  });
}
const lines = (wait, ...all) => all.map((line, i) => [i ? wait : 260, paint(line) || '&nbsp;']);
/** Goes to the next file of the diff, `path`. */
function nextFile(seconds, path) {
  let from;
  let by;
  press(seconds, ['N'], 'Next file', () => {
    const diff = $('chdiff');
    let name = [...diff.querySelectorAll('*')].find((e) => e.textContent.trim().startsWith(path));
    while (getComputedStyle(name).position !== 'sticky' && name.parentElement !== diff) name = name.parentElement;
    from = diff.scrollTop;
    by = name.getBoundingClientRect().top - diff.getBoundingClientRect().top;
  });
  for (let i = 1; i <= 18; i++)
    at(seconds + i / 60, () => ($('chdiff').scrollTop = from + by * (1 - (1 - i / 18) ** 3)));
}

// Status bar: the build server's card, while the agent's tests run on it.
const pointAt = (seconds, name, until) => {
  at(seconds, () => {
    const card = openItem(name).getBoundingClientRect();
    caps.innerHTML = '<span>With the pointer on it</span>';
    caps.style.left = `${card.right + 220 < innerWidth ? card.right + 110 : card.left - 110}px`;
    caps.classList.add('on');
  });
  at(until, () => {
    closeItem();
    caps.classList.remove('on');
    caps.style.left = '';
  });
};
pointAt(0.9 - INTRO, 'buildbox', -0.4);

// Splits
press(8.6, ['⇧', '⌘', 'D'], 'Split down', '#chatActs [data-pact="splitD"], #main [data-pact="splitD"]');
command(9.3, 'just replay storm', lines(230,
  '{f 14:02:07}  {g fix}   53.3613 N',
  '{f 14:02:08}  {y skip}  $GPG{r \\xff}1.6',
  '{f 14:02:09}  {g fix}   53.3614 N',
  '{f 14:02:10}  {g fix}   53.3614 N',
  '{g 3571} fixes, {y 29} skipped',
  '0 panics',
));
press(13.4, ['⌘', 'D'], 'Split right', () => target(`[data-leaf="${curLayout().focus}"] [data-pact="splitR"]`).click());
command(14.1, 'just size', lines(160,
  'flash  {c 61.2 KB} of 256 KB  {g 24%}',
  'ram    {c 19.2 KB} of  64 KB  {g 30%}',
));

// Diff
press(19.2, ['⌘', 'B'], 'Show changes', '[data-open-scope="uncommitted"]');
nextFile(21.6, 'src/main.rs');
nextFile(23.6, 'tests/gps_noise.rs');

// Tabs
press(26.6, ['⌘', 'B'], 'Hide changes', '#chg [data-chact="close"]');
press(28.3, ['⌥', '⌘', '4'], 'Go to session 4', '[data-sel="passkey"]');
press(30.4, ['⌘', '2'], 'Go to tab 2', () => document.querySelectorAll('#wtabs .wtab')[1].click());
press(32.8, ['⌘', '1'], 'Go to tab 1', () => document.querySelectorAll('#wtabs .wtab')[0].click());

// Command palette
press(35.2, ['⌥', '⌘', '2'], 'Go to session 2', '[data-sel="huts"]');
press(36.8, ['⇧', '⌘', 'P'], 'Command palette', palOpen);
const type = (seconds, text) =>
  [...text].forEach((c, i) =>
    at(seconds + i * 0.1, () => {
      $('palQ').value += c;
      $('palQ').dispatchEvent(new Event('input'));
    }),
  );
type(37.5, 'open dev');
press(39.1, ['↵'], 'Run', () => palRun(PAL.i));
press(40.5, ['↵'], 'Open', () => palRun(PAL.i));

// Simulator: the agent tries out its filter as a hiker would.
const phone = (find) => document.querySelector(`#devicePane ${find}`);
const says = (html) => (phone('.ds-txt').innerHTML = html);
const huts = SESSIONS.find((s) => s.id === 'huts');
/** How far the list is scrolled, and the hut's page is in. */
const screen = { scroll: 0, page: 0 };
function drawScreen() {
  const { scroll, page } = screen;
  phone('.huts-page').style.transform = `translateY(${-scroll}px)`;
  phone('.huts-bar').style.opacity = Math.min(1, Math.max(0, (scroll - 90) / 60));
  phone('.huts').style.transform = `translateX(${page * -120}px)`;
  phone('.hut-page').style.transform = `translateX(${(1 - page) * 110}%)`;
  phone('.phone-status').classList.toggle('dark', scroll > 120 && page < 0.5);
}
/** Calls `draw` for each frame of `length` seconds with how far it is, slowing down. */
function glideFor(seconds, length, draw) {
  const frames = Math.round(length * 60);
  for (let i = 0; i <= frames; i++) at(seconds + i / 60, () => draw(1 - (1 - i / frames) ** 3, i));
}
function move(seconds, length, what, to) {
  let from;
  glideFor(seconds, length, (part, i) => {
    if (!i) from = screen[what];
    screen[what] = from + ((typeof to === 'function' ? to() : to) - from) * part;
    drawScreen();
  });
}
const show = (marks, on) => marks.forEach((mark) => phone(mark).classList.toggle('on', on));
const put = (mark, box) => {
  for (const [side, value] of Object.entries(box)) phone(mark).style[side] = `${value}px`;
};
/** Taps what `find` finds, which `run` answers. */
function tap(seconds, line, find, run) {
  at(seconds, () => {
    const whole = phone('.phone').getBoundingClientRect();
    const box = phone(find).getBoundingClientRect();
    const [left, top, width, height] = [box.left - whole.left, box.top - whole.top, box.width, box.height].map((n) => (n * 402) / whole.width);
    put('.aim', { left: left - 4, top: top - 4, width: width + 8, height: height + 8 });
    put('.finger', { left: left + width / 2, top: top + height / 2 });
    show(['.aim', '.finger'], true);
    says(line);
  });
  at(seconds + 0.55, () => {
    phone('.finger').classList.add('down');
    run?.();
  });
  at(seconds + 0.95, () => {
    phone('.finger').classList.remove('down');
    show(['.aim', '.finger'], false);
  });
}
/** Drags a finger from `from` to `to`, and the list goes on to `end`. */
function scroll(seconds, line, from, to, end) {
  at(seconds, () => {
    says(line);
    phone('.trail').style.clipPath = to < from ? 'polygon(0 0, 100% 0, 60% 100%, 40% 100%)' : 'polygon(40% 0, 60% 0, 100% 100%, 0 100%)';
    put('.trail', { left: 300, top: from, height: 0 });
    put('.finger', { left: 300, top: from });
    show(['.trail', '.finger'], true);
  });
  glideFor(seconds + 0.2, 0.5, (part) => {
    const y = from + (to - from) * part;
    put('.finger', { top: y });
    put('.trail', { top: Math.min(from, y), height: Math.abs(y - from) });
  });
  move(seconds + 0.2, 1, 'scroll', end);
  at(seconds + 0.85, () => show(['.trail', '.finger'], false));
}
const step = (arg) => ({ tool: 'Bash', arg: `chasm device ${arg}`, ms: 600000, out: '' });
/** Ends the command that runs, with what it printed. */
const done = (seconds, out) => at(seconds, () => Object.assign(huts.steps[0], { ms: Math.min(1000, Date.now() - huts.steps[0].t0), exit: 0, out }));
/** Has the agent write `text`, and then run `steps`. */
const write = (seconds, text, ...steps) =>
  at(seconds, () => {
    huts.pending = text;
    huts.then = steps.length ? () => (huts.steps = steps.map(step)) : null;
  });
const filter = (chip, count) => {
  phone(`.${chip}`).classList.add('chosen');
  phone('.huts').classList.add(`${chip}-only`);
  phone('.huts header p').textContent = `${count} huts along the Farrow Trail`;
};

at(40.6, () => says('Thinking…'));
tap(42, 'Tapping <b>Open in winter</b>', '.winter', () => filter('winter', 6));
write(43.4, 'Nine huts became six. Does that last when I open one and come back?',
  'scroll down --until "Alder House"', 'tap "Alder House"', 'back');
done(43.4, 'Tapped "Open in winter".');

scroll(45.2, 'Scrolling to <b>Alder House</b>', 640, 300, () => phone('.huts-page').offsetHeight - 874);
done(46.6, 'Scrolled down to "Alder House".');
tap(47, 'Tapping <b>Alder House</b>', '[data-hut="Alder House"] > div');
move(47.6, 0.5, 'page', 1);
done(48.2, 'Tapped "Alder House".');
tap(49.6, 'Going back', '.go-back');
move(50.2, 0.5, 'page', 0);
write(50.9, 'It does. Now together with the wood stove filter:', 'scroll up --until "Wood stove"', 'tap "Wood stove"');
done(50.9, 'Went back.');

scroll(52.5, 'Scrolling to <b>Wood stove</b>', 320, 660, 0);
done(53.8, 'Scrolled up to "Wood stove".');
tap(54.2, 'Tapping <b>Wood stove</b>', '.stove', () => filter('stove', 3));
write(55.7, `The winter filter works. On the phone:

- It takes the list from 9 huts to 6
- It stays on when you open a hut and come back
- With Wood stove on as well, 3 huts are left

Both filters are still on, so you can try them yourself.`);
done(55.7, 'Tapped "Wood stove".');
at(58.4, () => says('<b>Agent</b> has control'));

// Your own item: an agent makes one.
press(60, ['⌥', '⌘', '7'], 'Go to session 7', '[data-sel="sleep"]');
{
  const prompt = "Show the waves at the Skarn Point buoy in my status bar.";
  const input = (value) => {
    $('input').value = value;
    $('input').dispatchEvent(new Event('input', { bubbles: true }));
  };
  [...prompt].forEach((_, i) => at(60.9 + i * 0.04, () => input(prompt.slice(0, i + 1))));
  press(63.8, ['↵'], 'Send', () => {
    const session = SESSIONS.find((s) => s.id === 'sleep');
    input('');
    S.open['fold:sleep:1'] = true;
    session.msgs.push({ user: prompt });
    reply(session, "That's the program. Now I'll put it in the bar.", [
      { tool: 'Write', arg: `~/.config/chasm/statusbar/${BUOY}`, ms: 1200, res: '48 lines', out: '' },
    ]);
    session.then = () => {
      session.steps = [{ tool: 'Bash', arg: `chasm statusbar on ${BUOY}`, ms: 800, exit: 0, out: '' }];
      session.pending = `The Skarn Point buoy is in your status bar now. It shows how high the waves are, and its dot turns red if the buoy goes quiet.

Rest the pointer on it for battery, signal and sun.`;
    };
    render();
  });
}
pointAt(69.8, 'buoy', END);

const demo = {
  steps: STEPS,
  end: END,
  get now() {
    return clock.now / 1000;
  },
  /** Plays up to `seconds`. */
  to(seconds) {
    clock.tick(seconds * 1000);
  },
  /** Jumps ahead to `seconds`, without what moves on the way. */
  jump(seconds) {
    document.body.dataset.jump = '';
    for (let t = clock.now; t < seconds * 1000; ) clock.tick((t = Math.min(t + 50, seconds * 1000)));
    void document.body.offsetWidth;
    delete document.body.dataset.jump;
  },
};
