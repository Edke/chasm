// The status bar's own items: those there from the start, of which the build
// server has a card, and one an agent makes, which shows how high the waves are
// at one of the project's buoys.
const BUOY = 'skarn-point.py';
const makesItem = (call) => call.tool === 'Bash' && call.arg === `chasm statusbar on ${BUOY}`;
/** When it was put in the bar, in the demo's milliseconds. */
let itemSince;

const wave = (n) => 1.45 + 0.42 * Math.sin(n / 3.1) + 0.24 * Math.sin(n / 1.3 + 1) + 0.13 * Math.sin(n * 1.9);
/** The last `count` readings, of which there are four a second. */
const waves = (count) => {
  const last = Math.floor(clock.now / 250);
  return Array.from({ length: count }, (_, i) => wave(last - count + 1 + i));
};
function graph(values, width, height) {
  const points = values.map((v, i) => `${((i / (values.length - 1)) * width).toFixed(1)} ${(height - 1 - (v / 2.4) * (height - 2)).toFixed(1)}`);
  return `<svg class="si-graph" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}"><path class="area" d="M0 ${height}L${points.join('L')}L${width} ${height}z" /><path d="M${points.join('L')}" /></svg>`;
}
const ring = (percent, name, value, color) => `<div class="si-ring"><svg width="32" height="32" viewBox="0 0 32 32"><circle cx="16" cy="16" r="13.5" /><circle cx="16" cy="16" r="13.5" pathLength="100" stroke-dasharray="${percent} 100" style="stroke: var(--${color})" /><text x="16" y="19.5">${percent}</text></svg><p>${name}<small>${value}</small></p></div>`;

const pieces = () => {
  const now = waves(32);
  return `<i class="si-dot"></i>Skarn Point${graph(now, 48, 14)}<b>${now.at(-1).toFixed(1)} m</b>`;
};
const cardPieces = () => {
  const now = waves(80);
  const row = (name, value) => `<div class="si-row">${name}<span>${value}</span></div>`;
  return `<div class="si-row si-head">Skarn Point<span><b>${now.at(-1).toFixed(1)} m</b> 6.4°</span></div>${graph(now, 256, 60)}
    <div class="si-rings">${ring(82, 'Battery', '3.9 V', 'run')}${ring(64, 'Signal', '−97 dBm', 'accent')}${ring(23, 'Sun', '1.2 W', 'wait')}</div>
    ${row('Highest wave today', '4.1 m')}${row('Restarts since the fix', '0')}`;
};
const itemCard = () => `<div class="si-made"><span class="si-item">${pieces()}</span><b>skarn-point</b><span>In your status bar</span><button class="btn">Remove</button></div>`;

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
  return `<i class="si-dot"></i>buildbox${graph(loads(32).map((v) => v * 2.4), 48, 14)}<b class="percent">${now}%</b>`;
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
  return `<div class="si-row si-head">buildbox<span><b>${Math.round(now * 100)}%</b> ${Math.round(58 + now * 24)}°</span></div>${history}
    <div class="si-row">${threads(0)}${threads(16)}</div>
    <div class="si-rings">${ring(43, 'Memory', '27.5 GB', 'accent')}${ring(71, 'Disk', '1.3 TB', 'wait')}${ring(18, 'GPU', '41°', 'run')}</div>
    ${job('fix/gps-noise', 'cargo test', 1, 8.4)}${job('feature/passkey-login', 'npx playwright test', 47, 5.2)}
    ${row('Online since 08:14', 'up 6 d 5 h')}`;
};

/** The items by name, on the side of the bar they are on. */
const ITEMS = {
  left: { buoy: () => itemSince !== undefined && pieces() },
  right: { timer, buildbox: buildServer },
};
const drawItem = Object.assign({}, ITEMS.left, ITEMS.right);
const plainChrome = renderChrome;
renderChrome = () => {
  plainChrome();
  const html = (side) =>
    Object.entries(ITEMS[side]).map(([name, draw]) => {
      const inside = draw();
      const fresh = name === 'buoy' && clock.now - itemSince < 600 ? 'fresh' : '';
      return inside && `<span class="si-item ${fresh}" data-item="${name}">${inside}</span>`;
    }).filter(Boolean);
  const sep = '<span class="sep"></span>';
  const space = $('status').querySelector('.sp');
  space.insertAdjacentHTML('beforebegin', html('left').map((item) => sep + item).join(''));
  space.insertAdjacentHTML('afterend', html('right').map((item) => item + sep).join(''));
};
const plainComplete = completeStep;
completeStep = (session) => {
  const made = makesItem(session.steps[0]);
  plainComplete(session);
  if (!made) return;
  itemSince = clock.now;
  renderChrome();
};
// The call that made it shows as its card.
const plainTool = toolHtml;
toolHtml = (call, key) => (makesItem(call) && !call.live ? itemCard() : plainTool(call, key));
// Its program isn't one of the project's files.
const plainFiles = filesHtml;
filesHtml = (session, turn, messages) => (messages.some(makesItem) ? '' : plainFiles(session, turn, messages));
setInterval(() => {
  for (const item of document.querySelectorAll('[data-item]')) item.innerHTML = drawItem[item.dataset.item]();
  for (const item of document.querySelectorAll('.si-made .si-item')) item.innerHTML = pieces();
  const card = $('itemCard');
  if (card) card.innerHTML = CARDS[card.dataset.of]();
}, 250);

const CARDS = { buildbox: serverCard, buoy: cardPieces };
/** Opens the card of the item `name` above it, and returns it. */
function openItem(name) {
  const card = document.body.appendChild(Object.assign(document.createElement('div'), { id: 'itemCard', innerHTML: CARDS[name]() }));
  card.dataset.of = name;
  const item = document.querySelector(`[data-item="${name}"]`).getBoundingClientRect();
  card.style.left = `${Math.min(item.left - 14, innerWidth - card.offsetWidth - 8)}px`;
  return card;
}
const closeItem = () => $('itemCard')?.remove();
