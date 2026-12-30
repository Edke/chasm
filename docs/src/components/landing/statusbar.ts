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
const head = (name: string, value: string) => `<p class="ends"><b>${name}</b><span>${value}</span></p>`;

// The build server
const JOBS = [[-50, 3, 0.55], [-39, 4, 0.9], [-27, 1.5, 0.35], [-17, 3, 0.75], [-3, 4, 0.8], [12, 2, 0.5], [24, 4, 0.9], [40, 3, 0.6]];
/** How busy it is at the `n`th drawing. Its jobs come round again every 64. */
const load = (n: number) => {
  const at = (((n + 52) % 64) + 64) % 64 - 52;
  return clamp(0.05 + 0.03 * Math.sin(n * 1.9) + JOBS.reduce((sum, [mid, length, part]) => sum + part * Math.exp(-(((at - mid) / length) ** 2)), 0));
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
    const n = Math.floor(t / 2);
    const dots: Record<string, string> = { blue: '', purple: '', orange: '', dim: '' };
    for (let x = 0; x < 52; x++) {
      const height = Math.round(load(n - 51 + x) * 11);
      for (let y = 0; y < 11; y++) dots[y >= height ? 'dim' : y > 8 ? 'orange' : y > 5 ? 'purple' : 'blue'] += `M${x * 5} ${51 - y * 5}h3v3h-3z`;
    }
    const history = Object.entries(dots).map(([color, d]) => `<path fill="var(--${color})" d="${d}" />`).join('');
    const threads = range(32, (i) => cell((i % 16) * 16.3, i < 16 ? 0 : 16.3, 13.3, thread(n, i))).join('');
    return `${head('build-box', `<b>${Math.round(load(n) * 100)}%</b> ${Math.round(48 + load(n) * 34)}°`)}${svg(258, 54, history)}${svg(258, 30, threads)}${row('Memory', '27.5 of 64 GB')}${row('Up for', '6 days')}`;
  },
};

// A buoy at sea
const swell = (x: number, t: number, size: number) => size * (Math.sin(x + t * 0.5) + 0.35 * Math.sin(x * 2.3 + t * 0.8));
const sea = (width: number, base: number, size: number, stretch: number, t: number, bottom: number) =>
  `M0 ${bottom}L${range(Math.ceil(width / 3) + 1, (i) => `${i * 3} ${f(base + swell((i * 3) / stretch, t, size))}`).join('L')}L${width} ${bottom}z`;
const buoyAt = (x: number, base: number, size: number, stretch: number, t: number, scale: number) => {
  const tilt = (swell((x + 2) / stretch, t, size) - swell((x - 2) / stretch, t, size)) * 9;
  return `<g transform="translate(${x} ${f(base + swell(x / stretch, t, size))}) rotate(${f(tilt)}) scale(${scale})"><path fill="var(--orange)" d="M-5 1h10L2.2-8h-4.4z" /><path stroke="var(--orange)" stroke-width="1.4" d="M0-8v-4" /><circle cy="-12.5" r="1.7" fill="${Math.floor(t) % 3 === 0 ? '#fff' : 'var(--red)'}" /></g>`;
};
const buoy: Item = {
  name: 'Waves at a buoy',
  every: 1,
  bar: (t) => `${svg(30, 18, `${buoyAt(15, 13, 1.3, 5, t, 0.85)}<path fill="var(--blue)" opacity=".75" d="${sea(30, 14, 1.3, 5, t, 18)}" />`)}<b>1.4 m</b>`,
  card: (t) => {
    const stars = [[18, 14], [52, 30], [88, 10], [150, 22], [236, 40], [178, 9]].map(([x, y], i) => `<circle cx="${x}" cy="${y}" r=".9" fill="#fff" opacity="${f(0.45 + 0.35 * Math.sin(t + i * 2))}" />`).join('');
    const scene = `<linearGradient id="night" x2="0" y2="1"><stop stop-color="#1b2550" /><stop offset="1" stop-color="#8a5a7c" /></linearGradient><path fill="url(#night)" d="M0 0h258v104H0z" />${stars}<circle cx="212" cy="26" r="9" fill="#f4f1ea" />
      <path fill="#3d5b9e" d="${sea(258, 70, 3, 26, t * 0.7 + 2, 104)}" />${buoyAt(112, 78, 4.5, 24, t, 2.1)}<path fill="#2b4380" d="${sea(258, 80, 4.5, 24, t, 104)}" /><path fill="#1c2e5c" d="${sea(258, 93, 3.5, 19, t * 1.2 + 4, 104)}" />`;
    return `${head('Skarn Point', '<b>1.4 m</b> every 4.2 s')}<div class="scene">${svg(258, 104, scene)}</div>${row('Water', '6.4°')}${row('Battery', '82%')}`;
  },
};

// A deploy
const STAGES = [['Build', 72], ['Test', 220], ['Sign', 26], ['Deploy', 48]] as const;
const clock = (seconds: number) => `${Math.floor(seconds / 60)}:${String(Math.floor(seconds % 60)).padStart(2, '0')}`;
const stage = (i: number, x: number, y: number, t: number) => {
  const at = Math.floor(t / 8) % 3;
  if (i < at + 2) return `<circle cx="${x}" cy="${y}" r="5" fill="var(--green)" /><path fill="none" stroke="var(--pane)" stroke-width="1.5" d="m${x - 2.3} ${y + 0.1} 1.7 1.7 2.9-3.3" />`;
  if (i > at + 2) return `<circle cx="${x}" cy="${y}" r="3" fill="var(--faint)" />`;
  return `<circle cx="${x}" cy="${y}" r="4.2" fill="none" stroke="var(--dim)" stroke-width="1.8" /><circle cx="${x}" cy="${y}" r="4.2" fill="none" stroke="var(--blue)" stroke-width="1.8" pathLength="100" stroke-dasharray="${Math.round((t % 8) * 12.5)} 100" transform="rotate(-90 ${x} ${y})" />`;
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
    return `${head('Deploy to production', '#219')}${rows.join('')}`;
  },
};

// A satellite's next pass
const orbit = (t: number, rx: number, ry: number) => [Math.cos(t) * rx, Math.sin(t) * ry];
const satellite: Item = {
  name: 'Next satellite pass',
  every: 1,
  bar(t) {
    const [x, y] = orbit(t * 0.25, 7.6, 3);
    const moon = `<circle cx="${f(x)}" cy="${f(y)}" r="1.6" fill="var(--strong)" />`;
    const planet = '<circle r="3.6" fill="var(--purple)" />';
    return `${svg(18, 16, `<g transform="translate(9 8) rotate(-28)"><ellipse rx="7.6" ry="3" fill="none" stroke="var(--faint)" />${y < 0 ? moon + planet : planet + moon}</g>`)}<b>12 min</b>`;
  },
  card(t) {
    const along = (Math.floor(t + 12) % 40) / 40;
    const angle = Math.PI * (1 - along);
    const [x, y] = [129 + Math.cos(angle) * 104, 84 - Math.sin(angle) * 66];
    const rings = [[104, 66], [70, 44], [36, 22]].map(([rx, ry]) => `<path fill="none" stroke="var(--dim)" d="M${129 - rx} 84a${rx} ${ry} 0 0 1 ${rx * 2} 0" />`).join('');
    const path = `<path fill="none" stroke="var(--purple)" stroke-width="1.6" pathLength="100" stroke-dasharray="${Math.round(along * 100)} 100" d="M25 84a104 66 0 0 1 208 0" />`;
    const sky = `${rings}${path}<path stroke="var(--faint)" d="M8 84h242" /><path fill="var(--orange)" d="M126 84h6l-3-9z" /><path stroke="var(--purple)" stroke-dasharray="2 3" opacity=".6" d="M129 76L${f(x)} ${f(y)}" />
      <g transform="translate(${f(x)} ${f(y)}) rotate(${Math.round(along * 180 - 90)})"><path fill="var(--blue)" d="M-9-2h6v4h-6zM3-2h6v4H3z" /><path fill="var(--strong)" d="M-2.5-3h5v6h-5z" /></g>`;
    return `${head('Next pass', 'in <b>12 min</b>')}${svg(258, 92, sky)}${row('Rises', '21:44 in the north-west')}${row('Highest', '64°')}`;
  },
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
    const cover = `<path fill="#2a2350" d="M0 0h64v64H0z" /><circle cx="32" cy="35" r="17" fill="#ef6f8e" /><circle cx="32" cy="35" r="11" fill="#f7a072" />${range(4, (i) => `<path fill="none" stroke="#2a2350" stroke-width="3" d="M0 ${40 + i * 6}q8-4 16 0t16 0 16 0 16 0" />`).join('')}`;
    const wave = range(65, (i) => {
      const tall = 2 + loudness(i) * 24;
      return `<rect x="${i * 4}" y="${f(13 - tall / 2)}" width="2.4" height="${f(tall)}" rx="1.2" fill="var(--${i / 65 < played(t) / LENGTH ? 'pink' : 'faint'})" />`;
    });
    return `<div class="track"><span class="scene">${svg(64, 64, cover)}</span><p><b>Slow Harbour</b><br />The Night Ferries</p></div>${svg(258, 26, wave.join(''))}<p class="ends"><span>${clock(played(t))}</span><span>${clock(LENGTH)}</span></p>`;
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
  return svg(r * 2, r * 2, `<g transform="translate(${r} ${r})"><circle r="${r - 0.75}" fill="${day ? '#e9edf2' : '#303a63'}" />${hand((h % 12) / 12 + m / 720, r * 0.45, r / 7)}${hand(m / 60, r * 0.7, r / 9)}</g>`);
};
const clocks: Item = {
  name: 'Clocks',
  every: 5,
  bar: () => {
    const time = timeIn('Asia/Tokyo');
    return `${dial(time, 7.5)}Tokyo <b>${time}</b>`;
  },
  card: () => `<div class="dials">${CITIES.map(([city, zone]) => { const time = timeIn(zone); return `<p>${dial(time, 26)}<b>${time}</b>${city}</p>`; }).join('')}</div>`,
};

export const ITEMS: Record<string, Item> = { server, buoy, deploy, satellite, music, clocks };

/** Keeps the bar in `root` drawn while it can be seen. */
export function mount(root: HTMLElement) {
  const widgets = [...root.querySelectorAll<HTMLElement>('[data-item]')].map((el) => ({
    el,
    item: ITEMS[el.dataset.item!],
    bar: el.querySelector<HTMLElement>('.now')!,
    card: el.querySelector<HTMLElement>('.card')!,
    drawn: 0,
  }));
  const still = matchMedia('(prefers-reduced-motion: reduce)');
  const open = performance.now();
  let timer = 0;
  const draw = () => {
    const t = (performance.now() - open) / 1000;
    for (const w of widgets) {
      if (t - w.drawn < w.item.every - 0.1 || (still.matches && w.item !== clocks)) continue;
      w.drawn = t;
      w.bar.innerHTML = w.item.bar(t);
      if (w.el.matches(':hover, :focus-within')) w.card.innerHTML = w.item.card(t);
    }
  };
  for (const w of widgets)
    for (const event of ['pointerenter', 'focusin']) w.el.addEventListener(event, () => (w.card.innerHTML = w.item.card(still.matches ? 0 : (performance.now() - open) / 1000)));
  // The page was built at another time.
  for (const w of widgets) if (w.item === clocks) w.bar.innerHTML = clocks.bar(0);
  new IntersectionObserver(([entry]) => {
    clearInterval(timer);
    if (entry.isIntersecting) timer = window.setInterval(draw, 250);
  }).observe(root);
}
