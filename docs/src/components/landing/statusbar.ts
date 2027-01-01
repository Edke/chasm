// The items of the status bar in its section: what each draws in the bar and in
// its card `t` seconds after the page opened. Like a real item's program, they
// draw everything anew each time, and no more than once a second.
interface Item {
  name: string;
  /** Seconds between two drawings. */
  every: number;
  bar(t: number): string;
  card(t: number): string;
}

const clamp = (n: number) => Math.max(0, Math.min(1, n));
const f = (n: number) => n.toFixed(1);
const svg = (width: number, height: number, inside: string) =>
  `<svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" aria-hidden="true">${inside}</svg>`;
const range = <T>(count: number, make: (i: number) => T) => Array.from({ length: count }, (_, i) => make(i));
const row = (name: string, value: string) => `<p class="ends"><span>${name}</span><span>${value}</span></p>`;
const clock = (seconds: number) => `${Math.floor(seconds / 60)}:${String(Math.floor(seconds % 60)).padStart(2, '0')}`;
const foot = (inside: string) => `<p class="foot">${inside}</p>`;
const head = (name: string, value: string) => `<p class="ends"><b>${name}</b><span>${value}</span></p>`;

// The build server
const JOBS = [[-50, 3, 0.55], [-39, 4, 0.9], [-27, 1.5, 0.35], [-17, 3, 0.75], [-3, 4, 0.8], [12, 2, 0.5], [24, 4, 0.9], [40, 3, 0.6]];
/** While something is wrong with the build server: how busy it is, the process that does it, and what its card says instead. */
export const incident: { load?: number; process?: string; card?: string } = {};

/** Work that came on top of the jobs, by drawing. */
const surges = new Map<number, number>();
/** How busy it is at the `n`th drawing. Its jobs come round again every 64. */
const load = (n: number) => {
  if (incident.load !== undefined) return incident.load;
  const at = (((n + 52) % 64) + 64) % 64 - 52;
  return clamp(0.05 + 0.03 * Math.sin(n * 1.9) + JOBS.reduce((sum, [mid, length, part]) => sum + part * Math.exp(-(((at - mid) / length) ** 2)), surges.get(n) ?? 0));
};
const heat = (part: number) => (part > 0.8 ? 'orange' : part > 0.5 ? 'purple' : 'blue');
const cell = (x: number, y: number, size: number, part: number) =>
  `<rect x="${x}" y="${y}" width="${size}" height="${size}" rx="${size / 4}" fill="var(--${part < 0.12 ? 'dim' : heat(part)})" opacity="${part < 0.12 ? 1 : f(0.5 + part / 2)}" />`;
const thread = (n: number, i: number) => clamp(load(n) * (1 + 0.5 * Math.sin(i * 5 + n)));
const server: Item = {
  name: 'Build server',
  every: 2,
  bar(t) {
    const n = Math.floor(t / 2);
    const points = range(32, (i) => `${f((i / 31) * 48)} ${f(13 - load(n - 31 + i) * 12)}`).join('L');
    const graph = `<linearGradient id="load" gradientUnits="userSpaceOnUse" x2="0" y2="14"><stop stop-color="var(--orange)" /><stop offset="1" stop-color="var(--blue)" /></linearGradient>
      <path fill="url(#load)" opacity=".22" d="M0 14L${points}L48 14z" /><path fill="none" stroke="url(#load)" stroke-width="1.3" stroke-linejoin="round" d="M${points}" />`;
    return `<i class="dot"></i>build-box${svg(48, 14, graph)}<b class="percent">${Math.round(load(n) * 100)}%</b>${svg(27, 14, range(8, (i) => cell((i % 4) * 7, i < 4 ? 0.5 : 7.5, 6, thread(n, i))).join(''))}`;
  },
  card(t) {
    if (incident.card) return incident.card;
    const n = Math.floor(t / 2);
    const dots: Record<string, string> = { blue: '', purple: '', orange: '', dim: '' };
    for (let x = 0; x < 52; x++) {
      const height = Math.round(load(n - 51 + x) * 11);
      for (let y = 0; y < 11; y++) dots[y >= height ? 'dim' : y > 8 ? 'orange' : y > 5 ? 'purple' : 'blue'] += `M${x * 5} ${51 - y * 5}h3v3h-3z`;
    }
    const history = Object.entries(dots).map(([color, d]) => `<path fill="var(--${color})" d="${d}" />`).join('');
    const threads = range(32, (i) => cell((i % 16) * 16.3, i < 16 ? 0 : 16.3, 13.3, thread(n, i))).join('');
    const ring = (name: string, value: string, percent: number, color: string) =>
      `<p>${svg(32, 32, `<g fill="none" stroke-width="3"><circle cx="16" cy="16" r="13.5" stroke="var(--dim)" /><circle cx="16" cy="16" r="13.5" stroke="var(--${color})" stroke-linecap="round" pathLength="100" stroke-dasharray="${percent} 100" transform="rotate(-90 16 16)" /></g><text x="16" y="19.5">${percent}</text>`)}<span>${name}<small>${value}</small></span></p>`;
    const busy = Math.round(load(n) * 100);
    return `${head('build-box', `<b>${busy}%</b> ${Math.round(48 + load(n) * 34)}°`)}${svg(258, 54, history)}${svg(258, 30, threads)}
      <div class="rings">${ring('Memory', '27.5 GB', 43, 'blue')}${ring('Disk', '1.3 TB', 71, 'orange')}${ring('GPU', '41°', 18, 'green')}</div>
      ${incident.process ?? ''}${row('gps-checksum <small>cargo test</small>', clock(12 + n * 2))}${row('passkey-login <small>playwright</small>', clock(48 + n * 2))}${foot('Up for 6 days')}`;
  },
};

// A deploy
const STAGES = [['Build', 72], ['Test', 220], ['Sign', 26], ['Deploy', 48]] as const;
const stage = (i: number, x: number, y: number, t: number) => {
  const at = Math.floor(t / 8) % 3;
  if (i < at + 2) return `<circle cx="${x}" cy="${y}" r="5" fill="var(--green)" /><path fill="none" stroke="var(--pane)" stroke-width="1.5" d="m${x - 2.3} ${y + 0.1} 1.7 1.7 2.9-3.3" />`;
  if (i > at + 2) return `<circle cx="${x}" cy="${y}" r="3" fill="var(--faint)" />`;
  return `<circle cx="${x}" cy="${y}" r="4.2" fill="none" stroke="var(--dim)" stroke-width="1.8" /><circle cx="${x}" cy="${y}" r="4.2" fill="none" stroke="var(--blue)" stroke-width="1.8" pathLength="100" stroke-dasharray="${Math.round((t % 8) * 12.5)} 100" stroke-linecap="round" transform="rotate(-90 ${x} ${y})" />`;
};
const deploy: Item = {
  name: 'Deploy',
  every: 1,
  bar(t) {
    const at = (Math.floor(t / 8) % 3) + 2;
    const links = range(3, (i) => `<path stroke="var(--faint)" d="M${13 + i * 17} 7h4" />`).join('');
    return `${svg(64, 14, links + range(4, (i) => stage(i, 6.5 + i * 17, 7, t)).join(''))}<b class="phase">${STAGES[at]?.[0] ?? 'Live'}</b>`;
  },
  card(t) {
    const at = (Math.floor(t / 8) % 3) + 2;
    const rows = STAGES.map(([name, seconds], i) => {
      const time = i < at ? clock(seconds) : i === at ? clock((seconds * (t % 8)) / 8) : '';
      return `<p class="ends"><span>${svg(12, 12, stage(i, 6, 6, t))}${name}</span><span>${time}</span></p>`;
    });
    return `${head('Deploy yard-portal', '#219')}${rows.join('')}${foot('<code>a4f9c2d</code> Round invoice totals once')}`;
  },
};

// How an API is doing
const latency = (n: number) => 38 + 9 * Math.sin(n * 1.7) + 6 * Math.sin(n * 0.6 + 2) + (((n % 19) + 19) % 19 === 7 ? 96 : ((n % 11) + 11) % 11 === 3 ? 28 : 0);
const latencies = (t: number, count: number, step: number, wide: number, height: number, most: number) =>
  range(count, (i) => {
    const ms = latency(Math.floor(t / 15) - count + 1 + i);
    const tall = Math.max(2, Math.min(1, ms / most) * height);
    return `<rect x="${f(i * step)}" y="${f(height - tall)}" width="${wide}" height="${f(tall)}" rx="${wide / 4}" fill="var(--${ms > 90 ? 'orange' : 'green'})" opacity="${ms > 90 ? 1 : 0.75}" />`;
  }).join('');
const api: Item = {
  name: 'How the API is doing',
  every: 15,
  bar: (t) => `API${svg(47, 14, latencies(t, 12, 4, 2.8, 14, 75))}<b>${Math.round(latency(Math.floor(t / 15)))} ms</b>`,
  card: (t) => `${head('yard-portal API', '<i class="dot"></i>Up 99.98%')}${svg(258, 48, latencies(t, 32, 8.15, 5.4, 48, 140))}
    ${row('Slowest 5%', '134 ms')}${row('Failed requests', '0.02%')}${foot('<i class="dot late"></i>POST /checkout timed out <span>3×</span>')}`,
};

// Pull requests that wait for a review
const PULLS = [
  ['Passkey sign-in', 'yard-portal', 142, 6, 'green'],
  ['Contour lines every 20 m', 'trail-tiles', 86, 31, 'green'],
  ['Pack readings smaller', 'buoy-fw', 41, 12, 'orange'],
] as const;
const reviews: Item = {
  name: 'Pull requests to review',
  every: 60,
  bar: () => `${svg(14, 14, '<g fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round"><circle cx="3.5" cy="3" r="1.7" /><circle cx="3.5" cy="11" r="1.7" /><circle cx="10.5" cy="11" r="1.7" /><path d="M3.5 4.7v4.6M10.5 9.3V5.4A2.4 2.4 0 0 0 8.1 3H6.7M8.2 1.3 6.5 3l1.7 1.7" /></g>')}<b>3</b> to review`,
  card: () => `${head('Waiting for your review', '3')}${PULLS.map(([title, repo, plus, minus, color]) => `<p class="pull"><i class="dot ${color === 'orange' ? 'late' : ''}"></i><span>${title}<small>${repo}</small></span><span><em>+${plus}</em> <del>−${minus}</del></span></p>`).join('')}`,
};

// What is playing
const LENGTH = 252;
const played = (t: number) => (74 + t) % LENGTH;
const loudness = (i: number) => clamp(0.5 + 0.3 * Math.sin(i * 0.55) + 0.28 * Math.sin(i * 2.3 + 1) - (i < 4 || i > 60 ? 0.3 : 0));
const music: Item = {
  name: 'What is playing',
  every: 1,
  bar: (t) => {
    const ring = (color: string, dash = '') => `<circle cx="7" cy="7" r="5.6" fill="none" stroke="var(--${color})" stroke-width="2" ${dash} />`;
    return `${svg(14, 14, ring('dim') + ring('pink', `pathLength="100" stroke-dasharray="${f((played(t) / LENGTH) * 100)} 100" transform="rotate(-90 7 7)"`))}Slow Harbour`;
  },
  card(t) {
    const cover = `<path fill="#15262e" d="M0 0h48v48H0z" /><g fill="none" stroke="#ee7f9f">${range(6, (i) => `<circle cx="24" cy="30" r="${4 + i * 5}" opacity="${f(1 - i * 0.15)}" stroke-width="1.6" />`).join('')}</g><path fill="#0e1a20" d="M0 30h48v18H0z" /><path stroke="#ee7f9f" stroke-width="1.6" d="M12 35h24M16 39.5h16M20 44h8" />`;
    const wave = range(65, (i) => {
      const tall = 2 + loudness(i) * 24;
      return `<rect x="${i * 4}" y="${f(13 - tall / 2)}" width="2.4" height="${f(tall)}" rx="1.2" fill="var(--${i / 65 < played(t) / LENGTH ? 'pink' : 'faint'})" />`;
    });
    return `<div class="track"><span class="scene">${svg(48, 48, cover)}</span><p><b>Slow Harbour</b><br />The Night Ferries</p></div>${svg(258, 26, wave.join(''))}<p class="ends"><span>${clock(played(t))}</span><span>${clock(LENGTH)}</span></p>`;
  },
};

// Clocks, which tell the real time
const CITIES = [['Lisbon', 'Europe/Lisbon'], ['Denver', 'America/Denver'], ['Tokyo', 'Asia/Tokyo']] as const;
const timeIn = (timeZone: string) => new Intl.DateTimeFormat('en-GB', { timeZone, hour: '2-digit', minute: '2-digit' }).format();
const dial = (time: string, r: number) => {
  const [h, m] = time.split(':').map(Number);
  const day = h > 6 && h < 19;
  const hand = (turn: number, length: number, width: number) =>
    `<path stroke="${day ? '#20252c' : '#fff'}" stroke-width="${width}" stroke-linecap="round" d="M0 0L${f(Math.sin(turn * 2 * Math.PI) * length)} ${f(-Math.cos(turn * 2 * Math.PI) * length)}" />`;
  const ticks = r > 10 ? range(12, (i) => `<path stroke="${day ? '#20252c' : '#fff'}" opacity=".4" d="M0 ${f(-r * 0.86)}v${f(r * 0.12)}" transform="rotate(${i * 30})" />`).join('') : '';
  return svg(r * 2, r * 2, `<g transform="translate(${r} ${r})"><circle r="${r - 0.75}" fill="${day ? '#e9edf2' : '#303a63'}" />${ticks}${hand((h % 12) / 12 + m / 720, r * 0.45, r > 10 ? 1.8 : 1.1)}${hand(m / 60, r * 0.7, r > 10 ? 1.3 : 0.9)}</g>`);
};
const clocks: Item = {
  name: 'Clocks',
  every: 5,
  bar: () => {
    const time = timeIn('Asia/Tokyo');
    return `${dial(time, 7.5)}Tokyo <b>${time}</b>`;
  },
  card() {
    const offset = (timeZone: string) => new Intl.DateTimeFormat('en-GB', { timeZone, timeZoneName: 'shortOffset' }).formatToParts().find(({ type }) => type === 'timeZoneName')!.value.replace('GMT', 'UTC');
    const cities = CITIES.map(([city, zone]) => ({ city, time: timeIn(zone), offset: offset(zone) }));
    // The 24 hours around now, with those anyone works in lit.
    const hours = cities.map(({ time }, y) => range(24, (i) => {
      const hour = (Number(time.slice(0, 2)) + i + 12) % 24;
      return `<rect x="${f(i * 10.8)}" y="${y * 9}" width="9" height="6" rx="1.5" fill="var(--${hour >= 9 && hour < 18 ? 'blue' : 'dim'})" />`;
    }).join('')).join('');
    return `${cities.map(({ city, time, offset }) => `<p class="city">${dial(time, 13)}<span>${city}<small>${offset}</small></span><b>${time}</b></p>`).join('')}<div class="foot">${svg(258, 28, `${hours}<path stroke="var(--strong)" stroke-width="1.5" d="M134 -1v27" />`)}</div>`;
  },
};

export const ITEMS: Record<string, Item> = { deploy, api, reviews, server, music, clocks };

/** Keeps the bar in `root` drawn while it can be seen. */
export function mount(root: HTMLElement) {
  const widgets = [...root.querySelectorAll<HTMLElement>('[data-item]')].map((el) => ({
    el,
    item: ITEMS[el.dataset.item!],
    bar: el.querySelector<HTMLElement>('.now')!,
    card: el.querySelector<HTMLElement>('.card')!,
    drawn: 0,
    lastCard: '',
  }));
  const setCard = (w: (typeof widgets)[number], html: string) => {
    if (w.lastCard === html) return;
    w.lastCard = html;
    w.card.innerHTML = html;
  };
  const still = matchMedia('(prefers-reduced-motion: reduce)');
  const open = performance.now();
  let timer = 0;
  // The build server's card is open while no other one is.
  const isShown = (el: HTMLElement) =>
    el.matches(':hover, :focus-within') || (el.dataset.item === 'server' && !root.querySelector('li:is(:hover, :focus-within)'));
  const draw = () => {
    const t = (performance.now() - open) / 1000;
    for (const w of widgets) {
      if (t - w.drawn < w.item.every - 0.1 || (still.matches && w.item !== clocks)) continue;
      w.drawn = t;
      w.bar.innerHTML = w.item.bar(t);
      if (isShown(w.el)) setCard(w, w.item.card(t));
    }
  };
  // The stones that fall below the bar can give the build server work.
  let shown = 0;
  root.addEventListener('surge', (event) => {
    const t = (performance.now() - open) / 1000;
    const n = Math.floor(t / 2);
    const add = (event as CustomEvent<number>).detail;
    [0.3, 0.75, 1, 0.55, 0.2].forEach((part, i) => surges.set(n - 2 + i, Math.min(1, (surges.get(n - 2 + i) ?? 0) + add * part)));
    const now = performance.now();
    if (add > 0 && now - shown < 70) return;
    shown = now;
    const w = widgets.find((entry) => entry.item === server)!;
    w.bar.innerHTML = server.bar(t);
    if (isShown(w.el)) setCard(w, server.card(t));
  });
  // As in the app, a card fades in, unless it takes the place of another.
  let closed = -Infinity;
  for (const w of widgets) {
    for (const event of ['pointerenter', 'focusin']) {
      w.el.addEventListener(event, () => {
        const now = performance.now();
        setCard(w, w.item.card(still.matches ? 0 : (now - open) / 1000));
        const isOpen = event === 'pointerenter' ? w.el.matches(':focus') : w.el.matches(':hover');
        if (!isOpen && !still.matches && now - closed > 100) w.card.animate({ opacity: [0, 1] }, { duration: 120, easing: 'ease-out' });
      });
    }
    for (const event of ['pointerleave', 'focusout']) w.el.addEventListener(event, () => (closed = performance.now()));
  }
  // The page was built at another time.
  for (const w of widgets) if (w.item === clocks) w.bar.innerHTML = clocks.bar(0);
  new IntersectionObserver(([entry]) => {
    clearInterval(timer);
    if (entry.isIntersecting) timer = window.setInterval(draw, 250);
  }).observe(root);
}
