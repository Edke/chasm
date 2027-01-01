/**
 * The light of the stones that pass below the demo's window, as the window
 * shows it. The light itself is drawn small and stretched, as it has no edges.
 */
export const GLOWS = {
  off: 'Off',
  glass: 'Thick glass',
  comet: 'Comet',
  letters: 'Lit letters',
  xray: 'X-ray',
  rim: 'Lit rim',
  ripples: 'Ripples',
};
export type Glow = keyof typeof GLOWS;

/** A height of the chasm, and where its walls have their edges there, from left to right. */
export interface Ledge { y: number; rims: number[] }

/** `lingers`: seconds until the light left behind is down to a third. `reach` and `power` are for one light. */
const LIGHT: Record<Glow, { lingers: number; reach: number; power: number }> = {
  off: { lingers: 0.1, reach: 1, power: 0 },
  glass: { lingers: 0.16, reach: 1, power: 1 },
  comet: { lingers: 0.42, reach: 0.42, power: 1.7 },
  letters: { lingers: 0.2, reach: 1.65, power: 1 },
  xray: { lingers: 0.3, reach: 1.7, power: 1.9 },
  rim: { lingers: 0.22, reach: 7, power: 1.9 },
  ripples: { lingers: 0.14, reach: 0.7, power: 0.75 },
};
/** Seconds that a ring takes to spread and fade. */
const RING = 0.9;

/** A round light on black, to be drawn at any size. */
function lamp() {
  const el = document.createElement('canvas');
  el.width = el.height = 128;
  const ctx = el.getContext('2d')!;
  const light = ctx.createRadialGradient(64, 64, 0, 64, 64, 64);
  for (const [at, part] of [[0, 1], [0.08, 0.8], [0.2, 0.46], [0.4, 0.2], [0.65, 0.06], [1, 0]]) {
    light.addColorStop(at, `rgb(${120 * part ** 1.5} ${235 * part} ${175 * part})`);
  }
  ctx.fillStyle = light;
  ctx.fillRect(0, 0, 128, 128);
  return el;
}

function black(ctx: CanvasRenderingContext2D, part = 1) {
  ctx.globalCompositeOperation = 'source-over';
  ctx.globalAlpha = part;
  ctx.fillStyle = '#000';
  ctx.fillRect(0, 0, ctx.canvas.width, ctx.canvas.height);
  ctx.globalAlpha = 1;
}

export function shine(stage: HTMLElement) {
  const canvas = () => document.createElement('canvas').getContext('2d', { alpha: false })!;
  const [seen, relief, sink, tint] = [canvas(), canvas(), canvas(), canvas()];
  const drawnLight = canvas();
  /** One whose shades are read in every frame, which is slow from the graphics card. */
  const readLight = document.createElement('canvas').getContext('2d', { alpha: false, willReadFrequently: true })!;
  let light = drawnLight;
  let lightScale = 1 / 4;
  const el = seen.canvas;
  el.className = 'shine';
  el.ariaHidden = 'true';
  sink.canvas.className = 'shine sink';
  tint.canvas.className = 'shine tint';
  for (const { canvas } of [sink, tint]) canvas.ariaHidden = 'true';
  stage.append(el, sink.canvas, tint.canvas);

  let kind: Glow = 'letters';
  let width = 0;
  let height = 0;
  let ledges: () => { rows: Ledge[]; left: number; top: number } = () => ({ rows: [], left: 0, top: 0 });
  /** What the relief was drawn from. */
  let drawn: unknown[] = [];
  let bulb: HTMLCanvasElement | undefined;
  let lit: { x: number; y: number; reach: number; power: number }[] = [];
  let before: typeof lit = [];
  let rings: { x: number; y: number; age: number; force: number }[] = [];
  let last = 0;
  let dark = 0;
  let drawing = false;

  /** The app's background, from 0 to 1 for each colour. */
  let ground = [0.08, 0.08, 0.08];
  function look() {
    const page = stage.querySelector('iframe')?.contentDocument?.body;
    // Drawing with it turns any way to write a colour into #rrggbb.
    if (page) sink.fillStyle = getComputedStyle(page).getPropertyValue('--bg').trim();
    const color = parseInt(String(sink.fillStyle).slice(1), 16);
    if (!Number.isNaN(color)) ground = [color >> 16, (color >> 8) & 255, color & 255].map((c) => c / 255);
    mix();
  }

  /**
   * Lights what is written on the window and not the window. `seen` divides
   * by what the light leaves over, which lifts dark grey too. `sink` takes off
   * just what that adds to the app's background, and `tint` colours the rest.
   * Here is what each of them has for every strength of the light.
   */
  const shades = [seen, sink, tint].map((ctx) => ({
    ctx,
    of: new Uint32Array(256),
    image: undefined as ImageData | undefined,
    to: undefined as Uint32Array | undefined,
  }));
  function mix() {
    // On a light theme there is nothing to lift.
    const dim = Math.max(...ground) < 0.5;
    const pack = (rgb: number[]) => rgb.reduce((all, v, c) => all + Math.round(Math.max(0, Math.min(1, v)) * 255) * 256 ** c, 255 * 256 ** 3);
    for (let i = 0; i < 256; i++) {
      // Even around the stone, and gone where the last shades would show steps.
      const part = Math.max(0, Math.min(1, (i / 255 - 0.035) * 3.2));
      const lit = dim ? part * part * (3 - 2 * part) : 0;
      const by = lit * 0.62;
      const left = [1 - lit * 0.42, 1, 1 - lit * 0.2];
      shades[0].of[i] = pack([by, by, by]);
      // After all three, the background is what it was.
      shades[1].of[i] = pack(ground.map((g, c) => g / (1 - by) - g / left[c]));
      shades[2].of[i] = pack(left);
    }
  }
  function letters() {
    const { width: w, height: h } = light.canvas;
    if (!w || !h) return;
    const from = light.getImageData(0, 0, w, h).data;
    for (let si = 0; si < shades.length; si++) {
      const s = shades[si];
      if (!s.image || s.image.width !== w || s.image.height !== h) {
        s.image = s.ctx.createImageData(w, h);
        s.to = new Uint32Array(s.image.data.buffer);
      }
      const to = s.to!;
      const lut = s.of;
      for (let i = 0; i < to.length; i++) to[i] = lut[from[i * 4 + 1]];
      s.ctx.putImageData(s.image, 0, 0);
    }
  }

  /** What the light falls on, in white and grey on black: the chasm's walls, or the window's edge. */
  function carve() {
    const { rows, left, top } = ledges();
    const now = [kind, rows, width, height, left, top];
    if (now.every((v, i) => v === drawn[i])) return;
    drawn = now;
    Object.assign(relief.canvas, { width: el.width, height: el.height });
    black(relief);
    const scale = el.width / width;
    relief.setTransform(scale, 0, 0, scale, 0, 0);
    if (kind === 'rim') {
      for (const [wide, shade] of [[46, 20], [30, 34], [17, 60], [8, 120], [3, 255]]) {
        relief.strokeStyle = `rgb(${shade} ${shade} ${shade})`;
        relief.lineWidth = wide;
        relief.beginPath();
        relief.roundRect(0, 0, width, height, 9.6);
        relief.stroke();
      }
    } else {
      relief.translate(-left, -top);
      relief.lineJoin = 'round';
      for (let i = 1; i < rows.length; i++) {
        const [a, b] = [rows[i - 1], rows[i]];
        if (b.y < top || a.y > top + height) continue;
        for (const n of [0, 1, 3, 4]) {
          // Two facets for each piece of a wall, one of them turned to the light.
          const corners = [[a.rims[n], a.y], [a.rims[n + 1], a.y], [b.rims[n + 1], b.y], [b.rims[n], b.y]];
          const inner = n === 1 || n === 3;
          [[0, 1, 2], [0, 2, 3]].forEach((facet, k) => {
            const shade = (inner ? 70 : 130) + ((i * 37 + n * 53 + k * 71) % 90);
            relief.fillStyle = `rgb(${shade} ${shade} ${shade})`;
            relief.strokeStyle = inner ? '#aaa' : '#fff';
            relief.lineWidth = 0.8;
            relief.beginPath();
            for (const c of facet) relief.lineTo(corners[c][0], corners[c][1]);
            relief.closePath();
            relief.fill();
            relief.stroke();
          });
        }
      }
    }
    relief.setTransform(1, 0, 0, 1, 0, 0);
  }

  let lastOpacity = '';
  function draw(now: number) {
    const dt = Math.min(0.05, (now - last) / 1000);
    last = now;
    black(light, 1 - Math.exp(-dt / LIGHT[kind].lingers));
    // The brightest wins, so that many stones don't add up to white.
    light.globalCompositeOperation = 'lighten';
    for (let li = 0; li < lit.length; li++) {
      const { x, y, reach, power } = lit[li];
      light.globalAlpha = power;
      // From where it was a frame ago, or a fast one would leave a row of dots.
      let fx = x;
      let fy = y;
      for (let bi = 0; bi < before.length; bi++) {
        const b = before[bi];
        if (Math.abs(b.x - x) < 30 && Math.abs(b.y - y) < 45) {
          fx = b.x;
          fy = b.y;
          break;
        }
      }
      const dx = x - fx;
      const dy = y - fy;
      const steps = Math.max(1, Math.ceil(Math.sqrt(dx * dx + dy * dy) / (reach * 0.08)));
      const rw = reach * 2 * lightScale;
      for (let i = 1; i <= steps; i++) {
        const px = fx + (dx * i) / steps;
        const py = fy + (dy * i) / steps;
        light.drawImage(bulb!, (px - reach) * lightScale, (py - reach) * lightScale, rw, rw);
      }
    }
    const tmp = before;
    before = lit;
    lit = tmp;
    lit.length = 0;

    const ew = el.width;
    const eh = el.height;
    seen.globalAlpha = 1;
    seen.globalCompositeOperation = 'source-over';
    if (kind === 'letters') letters();
    else seen.drawImage(light.canvas, 0, 0, ew, eh);
    if (kind === 'xray' || kind === 'rim') {
      carve();
      seen.globalCompositeOperation = 'multiply';
      seen.drawImage(relief.canvas, 0, 0, ew, eh);
    }
    if (kind === 'rim') {
      // The edge is far from most stones, so what gets there is made four times as bright.
      seen.globalCompositeOperation = 'lighter';
      for (let i = 0; i < 2; i++) seen.drawImage(el, 0, 0);
    }
    if (kind === 'xray') {
      // A little of the light itself, or the stone would have no place.
      seen.globalCompositeOperation = 'lighten';
      seen.globalAlpha = 0.3;
      seen.drawImage(light.canvas, 0, 0, ew, eh);
    }
    if (rings.length) {
      seen.globalCompositeOperation = 'lighten';
      const scale = ew / width;
      let keep = 0;
      for (let ri = 0; ri < rings.length; ri++) {
        const ring = rings[ri];
        ring.age += dt;
        if (ring.age >= RING) continue;
        rings[keep++] = ring;
        const { x, y, age, force } = ring;
        // The second one follows the first.
        for (let li = 0; li < 2; li++) {
          const late = li ? 0.13 : 0;
          const t = (age - late) / (RING - late);
          if (t <= 0) continue;
          seen.globalAlpha = (1 - t) ** 2 * (0.25 + force * 0.6) * (late ? 0.5 : 1);
          seen.strokeStyle = '#7bf0c0';
          seen.lineWidth = (1.5 + force * 5 * (1 - t)) * scale;
          seen.beginPath();
          seen.arc(x * scale, y * scale, (12 + (110 + force * 210) * (1 - (1 - t) ** 2.2)) * scale, 0, 7);
          seen.stroke();
        }
      }
      rings.length = keep;
    }

    dark = before.length || rings.length ? 0 : dark + dt;
    // The last of it goes with the element, as so few shades would show steps.
    const { lingers } = LIGHT[kind];
    const nextOp = kind === 'letters' ? '1' : String(Math.max(0, Math.min(1, 1.5 - (dark / lingers) * 0.32)));
    if (nextOp !== lastOpacity) {
      lastOpacity = nextOp;
      el.style.opacity = nextOp;
    }
    drawing = dark < lingers * 4.7;
    if (drawing) requestAnimationFrame(draw);
    else clear();
  }

  function clear() {
    for (const ctx of [light, seen, sink]) black(ctx);
    tint.fillStyle = '#fff';
    tint.fillRect(0, 0, tint.canvas.width, tint.canvas.height);
  }

  function fit() {
    light = kind === 'letters' ? readLight : drawnLight;
    lightScale = kind === 'letters' ? 1 / 8 : 1 / 4;
    // Only what has edges needs to be sharp.
    const scale = kind === 'xray' || kind === 'rim' || kind === 'ripples' ? Math.min(2, devicePixelRatio) / 1.5 : lightScale;
    for (const [ctx, by] of [[light, lightScale], [seen, scale], [sink, lightScale], [tint, lightScale]] as const) {
      const [w, h] = [Math.ceil(width * by), Math.ceil(height * by)];
      if (ctx.canvas.width !== w || ctx.canvas.height !== h) {
        Object.assign(ctx.canvas, { width: w, height: h });
        clear();
      }
    }
  }

  el.dataset.glow = kind;
  clear();

  return {
    size(w: number, h: number) {
      [width, height] = [w, h];
      fit();
    },
    choose(next: Glow) {
      kind = next;
      el.dataset.glow = kind;
      lit = [];
      rings = [];
      fit();
      clear();
    },
    /** Says where the walls of the chasm are, and where the window is over it. */
    over(where: typeof ledges) {
      ledges = where;
    },
    /** Lights the window for one frame where a stone is, from its own top left corner. `flash` is from 0 to 1. */
    at(x: number, y: number, grains: number, flash = 0) {
      if (kind === 'off') return;
      const by = LIGHT[kind];
      const reach = (105 + 26 * Math.sqrt(grains) + flash * 90) * by.reach;
      if (y < -reach || y > height + reach) return;
      bulb ??= lamp();
      lit.push({ x, y, reach, power: Math.min(1, (0.5 + 0.05 * Math.sqrt(grains) + flash * 0.4) * by.power) });
      if (kind === 'ripples' && flash > 0.12 && y > 0 && y < height && rings.length < 24) rings.push({ x, y, age: 0, force: Math.min(1, flash * (0.5 + 0.12 * grains)) });
      if (drawing) return;
      drawing = true;
      if (kind === 'letters') look();
      last = performance.now();
      requestAnimationFrame(draw);
    },
  };
}
