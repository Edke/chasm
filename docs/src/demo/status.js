// The status bar's own items: a timer, and a build server with a card.
function graph(values, width, height) {
  const points = values.map((v, i) => `${((i / (values.length - 1)) * width).toFixed(1)} ${(height - 1 - (v / 2.4) * (height - 2)).toFixed(1)}`);
  return `<svg class="si-graph" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}"><path class="area" d="M0 ${height}L${points.join('L')}L${width} ${height}z" /><path d="M${points.join('L')}" /></svg>`;
}
const ring = (percent, name, value, color) => `<div class="si-ring"><svg width="32" height="32" viewBox="0 0 32 32"><circle cx="16" cy="16" r="13.5" /><circle cx="16" cy="16" r="13.5" pathLength="100" stroke-dasharray="${percent} 100" style="stroke: var(--${color})" /><text x="16" y="19.5">${percent}</text></svg><p>${name}<small>${value}</small></p></div>`;

const clamp = (n) => Math.max(0, Math.min(1, n));
const quarter = () => Math.floor(clock.now / 250);
/** How busy the build server is, from 0 to 1, at the `n`th quarter of a second. */
const load = (n) => clamp(0.52 + 0.24 * Math.sin(n / 7) + 0.17 * Math.sin(n / 2.6 + 1) + 0.1 * Math.sin(n * 1.7));
const heat = (part) => (part > 0.8 ? 'wait' : part > 0.5 ? 'purple' : 'accent');
const loads = (count) => Array.from({ length: count }, (_, i) => load(quarter() - count + 1 + i));
const cell = (x, y, size, color, opacity = 1) => `<rect x="${x}" y="${y}" width="${size}" height="${size}" rx="${size / 4}" fill="var(--${color})" opacity="${opacity}" />`;
const drawing = (width, height, html) => `<svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}">${html}</svg>`;
const thread = (i) => clamp(load(quarter() / 2 + i * 11) + 0.15 * Math.sin(i * 5));

const buildServer = () => {
  const now = Math.round(load(quarter()) * 100);
  return `<i class="si-dot"></i>build-box${graph(loads(32).map((v) => v * 2.4), 48, 14)}<b class="percent">${now}%</b>`;
};
const timer = () => {
  const left = 17 * 60 + 52 - Math.floor(clock.now / 1000);
  return `<svg width="15" height="15" viewBox="0 0 15 15" class="si-timer"><circle cx="7.5" cy="7.5" r="6" /><circle cx="7.5" cy="7.5" r="6" pathLength="100" stroke-dasharray="${left / 15} 100" /></svg><b>${Math.floor(left / 60)}:${String(left % 60).padStart(2, '0')}</b>`;
};
const serverCard = () => {
  const row = (name, value) => `<div class="si-row">${name}<span>${value}</span></div>`;
  const columns = loads(56).map((v) => Math.round(v * 12));
  // One path for each colour, of the dots that are lit and those that aren't.
  const dots = { accent: '', purple: '', wait: '', wash: '' };
  columns.forEach((height, x) => {
    for (let y = 0; y < 12; y++) dots[y >= height ? 'wash' : y > 9 ? 'wait' : y > 5 ? 'purple' : 'accent'] += `M${x * 5} ${56 - y * 5}h3v3h-3z`;
  });
  const history = drawing(278, 60, Object.entries(dots).map(([color, d]) => `<path d="${d}" fill="var(--${color})" />`).join(''));
  const threads = (from) => drawing(130, 31, Array.from({ length: 16 }, (_, i) => cell((i % 8) * 16.6, i < 8 ? 0 : 17, 13.5, heat(thread(from + i)), 0.45 + thread(from + i) * 0.55)).join(''));
  const job = (name, command, since, cores) => {
    const values = Array.from({ length: 24 }, (_, i) => load(quarter() - 23 + i + since) * 2.4);
    const time = since + Math.floor(clock.now / 1000);
    return `<div class="si-job"><div class="si-row">${name}<span>${Math.floor(time / 60)}:${String(time % 60).padStart(2, '0')}</span></div><div class="si-row"><small>${command}</small><span>${graph(values, 40, 13)}${(cores * (0.6 + values.at(-1) / 5)).toFixed(1)} cores</span></div></div>`;
  };
  const now = load(quarter());
  return `<div class="si-row si-head">build-box<span><b>${Math.round(now * 100)}%</b> ${Math.round(58 + now * 24)}°</span></div>${history}
    <div class="si-row">${threads(0)}${threads(16)}</div>
    <div class="si-rings">${ring(43, 'Memory', '27.5 GB', 'accent')}${ring(71, 'Disk', '1.3 TB', 'wait')}${ring(18, 'GPU', '41°', 'run')}</div>
    ${job('gps-checksum', 'cargo test checksum', 1, 8.4)}${job('feature/passkey-login', 'npx playwright test', 47, 5.2)}
    ${row('Online since 08:14', 'up 6 d 5 h')}`;
};

const ITEMS = { timer, server: buildServer };
const plainChrome = renderChrome;
renderChrome = () => {
  plainChrome();
  const items = Object.entries(ITEMS).map(([name, draw]) => `<span class="si-item" data-item="${name}">${draw()}</span><span class="sep"></span>`);
  $('status').querySelector('.sp').insertAdjacentHTML('afterend', items.join(''));
};
setInterval(() => {
  for (const item of document.querySelectorAll('[data-item]')) item.innerHTML = ITEMS[item.dataset.item]();
  const card = $('itemCard');
  if (card) card.innerHTML = serverCard();
}, 250);

/** Opens the card of the item `name` above it, and returns it. */
function openItem(name) {
  const card = document.body.appendChild(Object.assign(document.createElement('div'), { id: 'itemCard', innerHTML: serverCard() }));
  const item = document.querySelector(`[data-item="${name}"]`).getBoundingClientRect();
  card.style.left = `${Math.min(item.left - 14, innerWidth - card.offsetWidth - 8)}px`;
  return card;
}
const closeItem = () => $('itemCard')?.remove();
