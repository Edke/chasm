// The trail-tiles app on the simulator's screen, in the iPhone's own points: a
// list of mountain huts with a filter.
const DUSK = ['#34498f', '#b98d86', '#56659a', '#2d3c68', '#1b2a52'];
const DAY = ['#4fa3d8', '#a9d8ea', '#6fb08e', '#4a8a70', '#23523f'];
const NIGHT = ['#33285a', '#a0628a', '#6b4678', '#43305f', '#241b40'];
const LAKE = ['#3a89b4', '#9fd2dc', '#5e9fb3', '#37718c', '#1b4a60'];
/** Name, place, height, beds, open in winter, wood stove, colours. */
const HUTS = [
  ['Kestrel Hut', 'Upper Farrow', '1,840 m', 24, true, true, DUSK],
  ['Larkspur Hut', 'Farrow Meadows', '1,320 m', 36, false, true, DAY],
  ['Lantern Cabin', 'Osk Valley', '1,610 m', 12, true, true, NIGHT],
  ['Heron Lodge', 'Lake Tolm', '980 m', 48, true, false, LAKE],
  ['Birch Bothy', 'Osk Valley', '740 m', 8, false, true, DAY],
  ['Ptarmigan Hut', 'Skarn Pass', '2,050 m', 20, true, false, DUSK],
  ['Wren Shelter', 'Osk Valley', '890 m', 6, true, false, LAKE],
  ['Clover Barn', 'Farrow Meadows', '620 m', 16, false, false, DAY],
  ['Alder House', 'Lake Tolm', '1,010 m', 30, true, true, NIGHT],
];

const line = (path) => `<svg class="line" viewBox="0 0 16 16"><path d="${path}" /></svg>`;
const solid = (path, box = '0 0 16 16') => `<svg class="solid" viewBox="${box}"><path d="${path}" /></svg>`;
const flake = line('M8 1.5v13M2.4 4.75l11.2 6.5M13.6 4.75 2.4 11.25M6.2 2.6 8 4.3l1.8-1.7M6.2 13.4 8 11.7l1.8 1.7');
const sun = line('M8 5.2a2.8 2.8 0 1 0 0 5.6 2.8 2.8 0 0 0 0-5.6M8 1.4v1.3M8 13.3v1.3M1.4 8h1.3M13.3 8h1.3M3.3 3.3l1 1M11.7 11.7l1 1M3.3 12.7l1-1M11.7 4.3l1-1');
const flame = solid('M8.6 1c.4 2.6 4.4 4.3 4.4 8.4A5 5 0 0 1 8 14.8a5 5 0 0 1-5-5.2c0-1.9 1-3.3 2-4.3.2 1 .6 1.6 1.3 2C6.2 4.8 6.9 2.5 8.6 1M8 9.2c-.9.9-1.6 1.6-1.6 2.7a1.6 1.6 0 0 0 3.2 0c0-1.1-.7-1.8-1.6-2.7');
const mountain = solid('M1 13 6.2 5.5l2 2.8L10.6 4 17 13zM0 13l3-4.5L6 13z', '0 0 17 16');
const bed = solid('M1 3h1.6v5.5H17V13h-1.6v-2H2.6v2H1zm2.6 2h4.2a1 1 0 0 1 1 1v1.7H3.6zM10 5h4.5A2.5 2.5 0 0 1 17 7.5v.2h-7z', '0 0 18 16');

const cabin = (x, y, scale) => `<g transform="translate(${x} ${y}) scale(${scale})">
  <path fill="#ef7a35" d="M46-32h6v10h-6zM-2-2 12-20h42L70-2h-6v14H4V-2z" />
  <path fill="none" stroke="#f1f4f9" stroke-width="1.6" d="M2-2h18M50-2h16M4 3h14M52 3h12M4 8h14M52 8h12M12-14h10M46-14h12" />
  <path fill="#ef7a35" stroke="#f1f4f9" stroke-width="2" stroke-linejoin="round" d="M12 1 35-22 58 1h-6v12H18V1z" />
  <path fill="#f1f4f9" d="M30 13V2h10v11zM22 3h5v5h-5zm21 0h5v5h-5zM32-9h6v5h-6z" /></g>`;
const tree = (x, y, scale) => `<path transform="translate(${x} ${y}) scale(${scale})" d="M0-50 8-34H4l9 15H7L17 0H2v6h-4V0h-15l10-19h-6l9-15h-4z" />`;

let skies = 0;
const sky = ([top, low], height) => {
  const id = `sky${++skies}`;
  return `<linearGradient id="${id}" x2="0" y2="1"><stop stop-color="${top}" /><stop offset="1" stop-color="${low}" /></linearGradient><path fill="url(#${id})" d="M0 0h402v${height}H0z" />`;
};

const thumbnail = (colours) => `<svg class="hut-view" viewBox="0 0 104 112">${sky(colours, 90)}
  <circle cx="79" cy="28" r="9" fill="#f6f4f0" />
  <path fill="${colours[2]}" d="M0 74 24 55l16 10 37-20 27 21v30H0z" /><path fill="#fff" d="m77 45-14 8 6-.5 5 3 5-3 9 1.5z" />
  <path fill="${colours[3]}" d="M0 86 30 70l26 12 28-14 20 12v24H0z" />
  <g fill="${colours[4]}">${tree(12, 95, .55)}${tree(27, 96, .42)}${tree(94, 94, .46)}</g>
  <path fill="#f1f4f9" d="M0 96q28-9 56-3t48-2v30H0z" />${cabin(43, 88, .55)}</svg>`;

const badge = (winter) => `<em class="${winter ? '' : 'warm'}">${winter ? `${flake}Open in winter` : `${sun}Summer only`}</em>`;
const hutRow = ([name, place, height, beds, winter, stove, colours]) => `<div class="hut ${winter ? '' : 'summer'} ${stove ? '' : 'cold'}" data-hut="${name}"><div>
  ${thumbnail(colours)}<span><b>${name}</b><small>${place}</small><small class="facts">${mountain}${height}${bed}${beds}</small>
  ${badge(winter)}</span>${line('m6 3.5 4.5 4.5L6 12.5')}</div></div>`;

const phoneStatus = `<div class="phone-status"><b>9:41</b>
  <svg viewBox="0 0 78 14"><path d="M0 9h3.2v4H0zm5-2.5h3.2V13H5zM10 4h3.2v9H10zm5-3h3.2v12H15z" />
    <path d="M32 1.2c3.2 0 6.1 1.2 8.3 3.3l-1.6 1.7A9.7 9.7 0 0 0 32 3.5c-2.6 0-4.9 1-6.7 2.7l-1.6-1.7A12 12 0 0 1 32 1.2m0 4.3c2 0 3.8.8 5.2 2l-1.6 1.7A5.3 5.3 0 0 0 32 7.8c-1.4 0-2.6.5-3.6 1.4l-1.6-1.7a7.6 7.6 0 0 1 5.2-2m0 4.2c.9 0 1.6.3 2.2.8L32 12.9l-2.2-2.4c.6-.5 1.3-.8 2.2-.8" />
    <rect x="47" y="1" width="26" height="12" rx="3.8" /><path d="M74.5 5v4q1.8-.6 1.8-2t-1.8-2" opacity=".6" /></svg></div>`;

const scene = (colours) => `<svg viewBox="0 0 402 272" preserveAspectRatio="xMidYMax slice">${sky(colours, 240)}
    <g fill="#fff" opacity=".8"><circle cx="28" cy="69" r="1.3" /><circle cx="117" cy="102" r="1" /><circle cx="262" cy="70" r="1.2" /><circle cx="386" cy="114" r="1.2" /><circle cx="236" cy="112" r="1" /></g>
    <circle cx="338" cy="81" r="20" fill="#f4f2ee" />
    <path fill="${colours[2]}" d="M0 206 62 164l56 26 56-32 52 14 74-52 102 66v50H0z" />
    <path fill="#fff" d="m300 120-38 27 17-3 12 7 14-8 12 6 17-6z" />
    <path fill="${colours[3]}" d="M0 222l70-20 62 22 78-10 92-40 100 52v40H0z" />
    <g fill="${colours[4]}">${tree(20, 246, 0.75)}${tree(54, 248, 0.95)}${tree(96, 248, 1.05)}${tree(128, 248, 0.7)}${tree(156, 247, 0.8)}</g>
    <path fill="#f1f4f9" d="M0 256q90-26 190-6t212-4v30H0z" />${cabin(207, 247, 1)}</svg>`;

/** The page of one hut. */
const hutPage = ([name, place, height, beds, winter, stove, colours]) => `<section class="hut-page">
  <header>${scene(colours)}<span class="go-back">${line('M10 3 5 8l5 5')}</span></header>
  <div><h4>${name}</h4><p>${place}</p>${badge(winter)}
    <dl><div>${mountain}<dd>${height}</dd><dt>Height</dt></div><div>${bed}<dd>${beds}</dd><dt>Beds</dt></div><div>${flame}<dd>${stove ? 'Yes' : 'No'}</dd><dt>Wood stove</dt></div></dl>
    <h5>Open months</h5><ol>${[...'JFMAMJJASOND'].map((month, i) => `<li class="${winter || (i > 4 && i < 9) ? 'open' : ''}">${month}</li>`).join('')}</ol>
    <b class="book">Reserve a bed</b></div></section>`;

const phoneScreen = `<div class="huts"><div class="huts-page">
  <header>${scene(DUSK)}<h4>Mountain huts</h4><p>9 huts along the Farrow Trail</p></header>
  <nav><span class="winter">${flake}Open in winter</span><span class="stove">${flame}Wood stove</span></nav>
  <div class="hut-list">${HUTS.map(hutRow).join('')}</div>
</div><b class="huts-bar">Mountain huts</b></div>
${hutPage(HUTS.find(([name]) => name === 'Alder House'))}
<i class="aim"></i><i class="trail"></i><i class="finger"></i>`;
