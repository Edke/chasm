// The status bar's own items: a build server with a card, and the free disk space.
function graph(values, width, height) {
  const points = values.map((v, i) => `${((i / (values.length - 1)) * width).toFixed(1)} ${(height - 1 - (v / 2.4) * (height - 2)).toFixed(1)}`);
  return `<svg class="si-graph" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}"><path class="area" d="M0 ${height}L${points.join('L')}L${width} ${height}z" /><path d="M${points.join('L')}" /></svg>`;
}
const ring = (percent, name, value, color) => `<div class="si-ring"><svg width="32" height="32" viewBox="0 0 32 32"><circle cx="16" cy="16" r="13.5" /><circle cx="16" cy="16" r="13.5" pathLength="100" stroke-dasharray="${percent} 100" style="stroke: var(--${color})" /><text x="16" y="19.5">${percent}</text></svg><p>${name}<small>${value}</small></p></div>`;

const clamp = (n) => Math.max(0, Math.min(1, n));
const TICK = 2000;
const tick = () => Math.floor(clock.now / TICK);
/** The jobs the build server ran: at which tick, for how long, and how busy they kept it. */
const JOBS = [[-47, 2, 0.5], [-38, 4, 0.85], [-24, 1.2, 0.3], [-15, 3, 0.7], [4.5, 2.6, 0.62], [20, 1, 0.35], [29, 1.6, 0.5]];
/** How busy the build server is, from 0 to 1, at the `n`th tick. */
const load = (n) => clamp(0.03 + 0.02 * Math.sin(n * 1.9) + JOBS.reduce((sum, [at, length, part]) => sum + part * Math.exp(-(((n - at) / length) ** 2)), 0));
const heat = (part) => (part > 0.8 ? 'wait' : part > 0.5 ? 'purple' : 'accent');
const loads = (count) => Array.from({ length: count }, (_, i) => load(tick() - count + 1 + i));
const cell = (x, y, size, color, opacity = 1) => `<rect x="${x}" y="${y}" width="${size}" height="${size}" rx="${size / 4}" fill="var(--${color})" opacity="${opacity}" />`;
const drawing = (width, height, html) => `<svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}">${html}</svg>`;
const thread = (i) => clamp(load(tick()) * (1 + 0.5 * Math.sin(i * 5 + tick())));
const threadCell = (x, y, size, part) => (part < 0.12 ? cell(x, y, size, 'wash') : cell(x, y, size, heat(part), 0.5 + part * 0.5));

const buildServer = () => {
  const cells = Array.from({ length: 8 }, (_, i) => threadCell((i % 4) * 7, i < 4 ? 0.5 : 7.5, 6, thread(i)));
  return `<i class="si-dot"></i>build-box${graph(loads(32).map((v) => v * 2.4), 48, 14)}<b class="percent">${Math.round(load(tick()) * 100)}<small>%</small></b>${drawing(27, 14, cells.join(''))}`;
};
const DISK = '<svg class="si-icon" xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M2 9.25 4 3.75h8l2 5.5"/><rect x="2" y="9.25" width="12" height="4" rx="1.2"/><path d="M11.25 11.25h.01"/></svg>';
const disk = () => `${DISK}<b>201 GB</b>`;
const serverCard = () => {
  const row = (name, value) => `<div class="si-row">${name}<span>${value}</span></div>`;
  const columns = loads(56).map((v) => Math.round(v * 12));
  // One path for each colour, of the dots that are lit and those that aren't.
  const dots = { accent: '', purple: '', wait: '', wash: '' };
  columns.forEach((height, x) => {
    for (let y = 0; y < 12; y++) dots[y >= height ? 'wash' : y > 9 ? 'wait' : y > 5 ? 'purple' : 'accent'] += `M${x * 5} ${56 - y * 5}h3v3h-3z`;
  });
  const history = drawing(278, 60, Object.entries(dots).map(([color, d]) => `<path d="${d}" fill="var(--${color})" />`).join(''));
  const threads = (from) => drawing(130, 31, Array.from({ length: 16 }, (_, i) => threadCell((i % 8) * 16.6, i < 8 ? 0 : 17, 13.5, thread(from + i))).join(''));
  const job = (name, command, since, cores) => {
    const values = Array.from({ length: 24 }, (_, i) => load(tick() - 23 + i) * 2.4);
    const time = since + (tick() * TICK) / 1000;
    return `<div class="si-job"><div class="si-row">${name}<span>${Math.floor(time / 60)}:${String(time % 60).padStart(2, '0')}</span></div><div class="si-row"><small>${command}</small><span>${graph(values, 40, 13)}${(cores * (0.6 + values.at(-1) / 5)).toFixed(1)} cores</span></div></div>`;
  };
  const now = load(tick());
  return `<div class="si-row si-head">build-box<span><b>${Math.round(now * 100)}%</b> ${Math.round(58 + now * 24)}°</span></div>${history}
    <div class="si-row">${threads(0)}${threads(16)}</div>
    <div class="si-rings">${ring(43, 'Memory', '27.5 GB', 'accent')}${ring(71, 'Disk', '1.3 TB', 'wait')}${ring(18, 'GPU', '41°', 'run')}</div>
    ${job('gps-checksum', 'cargo test checksum', 1, 8.4)}${job('feature/passkey-login', 'npx playwright test', 47, 5.2)}
    ${row('Online since 08:14', 'up 6 d 5 h')}`;
};

const ITEMS = { server: buildServer, disk };
const plainChrome = renderChrome;
renderChrome = () => {
  plainChrome();
  const items = Object.entries(ITEMS).map(([name, draw]) => `<span class="sep"></span><span class="si-item" data-item="${name}">${draw()}</span>`);
  $('status').querySelector('.sp').insertAdjacentHTML('beforebegin', items.join(''));
};
setInterval(() => {
  for (const item of document.querySelectorAll('[data-item]')) item.innerHTML = ITEMS[item.dataset.item]();
  const card = $('itemCard');
  if (card) card.innerHTML = serverCard();
}, TICK);

/** Opens the card of the item `name` above it, and returns it. */
function openItem(name) {
  const card = document.body.appendChild(Object.assign(document.createElement('div'), { id: 'itemCard', innerHTML: serverCard() }));
  const item = document.querySelector(`[data-item="${name}"]`).getBoundingClientRect();
  card.style.left = `${Math.min(item.left - 14, innerWidth - card.offsetWidth - 8)}px`;
  return card;
}
const closeItem = () => $('itemCard')?.remove();
