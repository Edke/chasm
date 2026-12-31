/**
 * The light of the stones that pass below the demo's window, seen through it.
 * It is drawn small and stretched, as light through thick glass has no edges.
 */
const SCALE = 1 / 4;
/** Seconds until the light a stone leaves behind is down to a third. */
const LINGERS = 0.16;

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

export function shine(stage: HTMLElement) {
  const el = document.createElement('canvas');
  el.className = 'shine';
  el.ariaHidden = 'true';
  stage.append(el);
  const ctx = el.getContext('2d', { alpha: false })!;
  let light: HTMLCanvasElement | undefined;
  let lit: { x: number; y: number; reach: number; power: number }[] = [];
  let last = 0;
  let dark = 0;
  let drawing = false;

  function draw(now: number) {
    const dt = Math.min(0.05, (now - last) / 1000);
    last = now;
    ctx.globalCompositeOperation = 'source-over';
    ctx.globalAlpha = 1 - Math.exp(-dt / LINGERS);
    ctx.fillStyle = '#000';
    ctx.fillRect(0, 0, el.width, el.height);
    // The brightest wins, so that many stones don't add up to white.
    ctx.globalCompositeOperation = 'lighten';
    for (const { x, y, reach, power } of lit) {
      ctx.globalAlpha = power;
      ctx.drawImage(light!, (x - reach) * SCALE, (y - reach) * SCALE, reach * 2 * SCALE, reach * 2 * SCALE);
    }
    dark = lit.length ? 0 : dark + dt;
    lit = [];
    // The last of it goes with the element, as so few shades would show steps.
    el.style.opacity = String(Math.max(0, Math.min(1, 1.5 - dark * 2)));
    drawing = dark < 0.75;
    if (drawing) requestAnimationFrame(draw);
    else {
      ctx.globalAlpha = 1;
      ctx.globalCompositeOperation = 'source-over';
      ctx.fillRect(0, 0, el.width, el.height);
    }
  }

  return {
    size(width: number, height: number) {
      const [w, h] = [Math.ceil(width * SCALE), Math.ceil(height * SCALE)];
      if (el.width !== w || el.height !== h) Object.assign(el, { width: w, height: h });
    },
    /** Lights the window for one frame where a stone is, from its own top left corner. `flash` is from 0 to 1. */
    at(x: number, y: number, grains: number, flash = 0) {
      const reach = 105 + 26 * Math.sqrt(grains) + flash * 90;
      if (y < -reach || y > el.height / SCALE + reach) return;
      light ??= lamp();
      lit.push({ x, y, reach, power: Math.min(1, 0.5 + 0.05 * Math.sqrt(grains) + flash * 0.4) });
      if (drawing) return;
      drawing = true;
      last = performance.now();
      requestAnimationFrame(draw);
    },
  };
}
