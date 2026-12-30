// A status bar item an agent makes: how high the waves are at one of the
// project's buoys, with a card for the rest.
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

const plainChrome = renderChrome;
renderChrome = () => {
  plainChrome();
  if (itemSince === undefined) return;
  const fresh = clock.now - itemSince < 600 ? 'fresh' : '';
  $('status').querySelector('.sp').insertAdjacentHTML('beforebegin', `<span class="sep"></span><span class="si-item ${fresh}" id="buoyItem">${pieces()}</span>`);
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
  if (itemSince === undefined) return;
  for (const item of document.querySelectorAll('.si-item')) item.innerHTML = pieces();
  const card = $('buoyCard');
  if (card) card.innerHTML = cardPieces();
}, 250);

/** Opens the item's card above it. */
function openItem() {
  const card = document.body.appendChild(Object.assign(document.createElement('div'), { id: 'buoyCard', innerHTML: cardPieces() }));
  card.style.left = `${$('buoyItem').getBoundingClientRect().left - 14}px`;
}
