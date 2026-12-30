/**
 * The chasm of rift.ts drawn flat, for browsers without WebGL 2: on one canvas
 * as tall as the page, of which only what changes is painted anew.
 */
import type { Row, Scene } from './rift-gl';
import { corners, radius, type Point } from './tumble';

type Rgb = [number, number, number];
interface Facet { points: Point[]; top: number; bottom: number; x: number; y: number; color: Rgb; depth: number }

const LEFT: Rgb[] = [[53, 77, 94], [82, 106, 124], [129, 150, 166], [188, 206, 217]];
const RIGHT: Rgb[] = [[0, 88, 62], [0, 132, 93], [16, 185, 129], [98, 232, 178]];
const DARK: Rgb = [7, 9, 12];
/** How far the light of the pointer reaches. */
const REACH = 300;

const mix = (a: Rgb, b: Rgb, t: number) => a.map((v, i) => v + (b[i] - v) * t) as Rgb;
const css = (c: Rgb) => `rgb(${c.map(Math.round).join()})`;
const clamp = (v: number, low = 0, high = 1) => Math.max(low, Math.min(high, v));

export function drawnFlat(frame: HTMLElement, scene: () => Scene) {
  const canvas = document.createElement('canvas');
  canvas.className = 'rift';
  canvas.ariaHidden = 'true';
  frame.append(canvas);
  const ctx = canvas.getContext('2d')!;

  let facets: Facet[] = [];
  let hole: Point[] = [];
  /** The page's ground between the chutes. */
  let islets: Point[][] = [];
  let built: { rows?: Row[]; open: number } = { open: -1 };
  let shone: number | undefined;
  /** What is to be painted in the next frame. */
  let due: [number, number] | undefined;

  function shape({ rows, isles, open }: Scene) {
    built = { rows, open };
    let seed = 11;
    const rand = () => ((seed = (seed * 16807) % 2147483647) / 2147483647);
    facets = [];
    // Only the picture opens: stones always fall between the open walls.
    const parted = rows.map((row) => ({ ...row, rims: row.rims.map((x) => row.middle + (x - row.middle) * open) }));
    const add = (points: Point[], palette: Rgb[], depth: number) => {
      const ys = points.map(([, y]) => y);
      const [a, b, c] = points;
      // Facets that face up catch the daylight.
      const slope = ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])) / 9000;
      const tone = clamp(0.5 + Math.sin(slope * 7 + a[1] * 0.021) * 0.34 + (rand() - 0.5) * 0.55) * (palette.length - 1);
      const low = Math.floor(tone);
      facets.push({
        points,
        top: Math.min(...ys),
        bottom: Math.max(...ys),
        x: (a[0] + b[0] + c[0]) / 3,
        y: (a[1] + b[1] + c[1]) / 3,
        color: mix(palette[low], palette[Math.min(low + 1, palette.length - 1)], tone - low),
        depth,
      });
    };
    const strip = (outer: number, inner: number, palette: Rgb[], depth: number) => {
      for (let i = 0; i + 1 < parted.length; i++) {
        const [r, s] = [parted[i], parted[i + 1]];
        const a: Point = [r.rims[outer], r.y];
        const b: Point = [s.rims[outer], s.y];
        const c: Point = [r.rims[inner], r.y + 16];
        const d: Point = [s.rims[inner], s.y + 16];
        if (i % 2) add([a, b, c], palette, depth), add([b, d, c], palette, depth);
        else add([a, d, c], palette, depth), add([a, b, d], palette, depth);
      }
    };
    strip(1, 2, LEFT, 0.72);
    strip(4, 3, RIGHT, 0.72);
    strip(0, 1, LEFT, 0);
    strip(5, 4, RIGHT, 0);
    islets = isles.map(({ top, bottom, lines }) => {
      const line = (on: 'left' | 'right', n: number) =>
        [top[n], ...lines.map((l): Point => [l[on][n], l.y]), bottom[n]].map(([x, y]): Point => {
          const { middle } = rows.find((r) => r.y >= y)!;
          return [middle + (x - middle) * open, y + (n ? 16 : 0)];
        });
      for (const [on, palette] of [['left', RIGHT], ['right', LEFT]] as const) {
        for (const [outer, inner, depth] of [[1, 2, 0.72], [0, 1, 0]]) {
          const [p, q] = [line(on, outer), line(on, inner)];
          for (let i = 0; i + 1 < p.length; i++) add([p[i], p[i + 1], q[i]], palette, depth), add([p[i + 1], q[i + 1], q[i]], palette, depth);
        }
      }
      return [...line('left', 0), ...line('right', 0).reverse()];
    });
    hole = [
      ...parted.map((r): Point => [r.rims[0], r.y]),
      ...parted.map((r): Point => [r.rims[5], r.y]).reverse(),
    ];
  }

  function fill(points: Point[], color: string) {
    ctx.beginPath();
    for (const [x, y] of points) ctx.lineTo(x, y);
    ctx.closePath();
    ctx.fillStyle = color;
    ctx.fill();
  }

  function rock(x: number, y: number, size: number, turn: number, ours = true, alpha = 1) {
    const outline = corners({ x, y, turn }, size);
    ctx.globalAlpha = alpha;
    outline.forEach((corner, i) => {
      const next = outline[(i + 1) % 6];
      const up = clamp(0.5 - ((corner[1] + next[1]) / 2 - y) / size / 1.7);
      fill([[x, y], corner, next], css(ours ? mix([64, 190, 142], [214, 255, 238], up) : mix([84, 98, 112], [214, 225, 233], up)));
    });
    ctx.globalAlpha = 1;
  }

  function paint() {
    const s = scene();
    const { rows, basin, floor, height, width, offset, open, light, lying, falling, flat, bands, frameTop } = s;
    let [from, to] = due!;
    due = undefined;
    if (!height || !width) return;
    // Safari draws nothing on a canvas taller than 16384 pixels.
    const scale = Math.min(devicePixelRatio, 2, 16000 / height);
    const [pw, ph] = [Math.round(width * scale), Math.round(height * scale)];
    if (canvas.width !== pw || canvas.height !== ph) {
      canvas.width = pw;
      canvas.height = ph;
      Object.assign(canvas.style, { width: `${width}px`, height: `${height}px` });
      [from, to] = [0, height];
    }
    canvas.style.left = `${offset}px`;
    if (built.rows !== rows || built.open !== open) {
      shape(s);
      [from, to] = [0, height];
    }
    if (open < 1) {
      // While it opens, only what is seen.
      from = Math.max(from, scrollY - frameTop);
      to = Math.min(to, scrollY - frameTop + innerHeight);
    }
    from = Math.max(0, Math.floor(from));
    to = Math.min(height, Math.ceil(to));
    if (to <= from) return;

    ctx.setTransform(scale, 0, 0, scale, -offset * scale, 0);
    ctx.save();
    ctx.beginPath();
    for (const band of bands ?? [{ top: -1, bottom: height }]) {
      const top = Math.max(from, band.top + 1);
      const bottom = Math.min(to, band.bottom);
      if (bottom > top) ctx.rect(offset, top, width, bottom - top);
    }
    ctx.clip();
    ctx.clearRect(offset, from, width, to - from);
    if (open > 0.01) {
      fill(hole, css(DARK));
      for (const f of facets) {
        if (f.bottom < from || f.top > to) continue;
        let lit = (0.94 - 0.56 * clamp(f.y / height) ** 0.7) * (1 - f.depth);
        if (light) lit += clamp(1 - Math.hypot(f.x - light[0], f.y - light[1]) / REACH) ** 1.5 * (f.depth ? 0.42 : 0.75);
        const color = css(lit > 1 ? mix(f.color, [240, 255, 249], clamp((lit - 1) * 0.6)) : mix(DARK, f.color, lit));
        fill(f.points, color);
        // Neighbours share an edge, which would show the ground through.
        ctx.strokeStyle = color;
        ctx.lineWidth = 0.7;
        ctx.stroke();
      }
      ctx.globalCompositeOperation = 'destination-out';
      for (const islet of islets) fill(islet, '#000');
      ctx.globalCompositeOperation = 'source-over';
      if (floor < to) {
        const [first, a, b, last] = basin;
        const [l, r] = [first[0], last[0]];
        const [x, room] = [(l + r) / 2, r - l];
        ctx.save();
        ctx.beginPath();
        for (const [hx, hy] of hole) ctx.lineTo(hx, hy);
        ctx.clip();
        fill([...basin, [r, height], [l, height]], '#1f272f');
        fill([first, a, [x - room * 0.34, height], [l, height]], '#34424e');
        fill([a, [x + room * 0.02, height], [x - room * 0.34, height]], '#28323b');
        fill([b, last, [r, height], [x + room * 0.3, height]], '#0d5a43');
        fill([b, [x + room * 0.3, height], [x + room * 0.02, height]], '#1a3a32');
        ctx.restore();
      }
      for (const { x, y, turn, ours, speed = 0 } of [...flat].reverse()) {
        if (y < from - 20 || y - speed * 0.05 > to + 20) continue;
        if (speed) for (let i = 4; i; i--) rock(x, y - i * speed * 0.011, 9, turn, ours, 0.1);
        rock(x, y, 9, turn, ours);
      }
      for (const st of [...lying, ...falling]) {
        const size = radius(st);
        if (st.y > from - size * 1.1 && st.y < to + size * 1.1) rock(st.x, st.y, size, st.turn);
      }
    }
    ctx.restore();
  }

  function ask(from = 0, to = Infinity) {
    if (due) due = [Math.min(due[0], from), Math.max(due[1], to)];
    else {
      due = [from, to];
      requestAnimationFrame(paint);
    }
  }

  return {
    ask,
    /** The pointer has moved, and its light with it. */
    shine(y: number) {
      ask(Math.min(shone ?? y, y) - REACH, Math.max(shone ?? y, y) + REACH);
      shone = y;
    },
  };
}
