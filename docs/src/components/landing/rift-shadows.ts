/** The shadows that the rock throws in the light of a stone that falls. */
import type { Isle } from './rift-gl';

/** The table of the rims has one entry for so many pixels down the page. */
export const RIM_STEP = 4;

export const SHADOWS_HEAD = `
uniform highp sampler2D rims; uniform int key; uniform float thrown;
/** How much of the light at \`from\` the ledges between it and \`to\` let through. */
float passes(vec3 from, vec3 to) {
  float left = 1.;
  int last = textureSize(rims, 0).x - 2;
  // The chute that it shines into.
  vec4 hearts = texelFetch(rims, ivec2(min(int(max(0., to.y / ${RIM_STEP}.)), last), 3), 0);
  int lane = int(to.x > hearts.x) + int(to.x > hearts.y);
  for (int i = 1; i < 14; i++) {
    float t = float(i) / 14.;
    vec3 r = mix(from, to, t);
    float v = max(0., r.y / ${RIM_STEP}.);
    int n = min(int(v), last);
    vec4 e = mix(texelFetch(rims, ivec2(n, lane), 0), texelFetch(rims, ivec2(n + 1, lane), 0), fract(v));
    float z = smoothstep(42., 330., r.z);
    float room = min(r.x - mix(e.x, e.y, z), mix(e.z, e.w, z) - r.x) + max(0., 42. - r.z) * .7 + 12. * t * t;
    left = min(left, smoothstep(-7. - 9. * t, 3., room));
  }
  return left;
}`;
/** The light of one stone reaches further, and throws shadows. */
export const SHADOWS = `
    if (i == key && g < .01) {
      float wide = stones[i].w * 1.5 / (1. + far2 / 9000.);
      if (wide * thrown > .02) wide *= passes(stones[i].xyz, p);
      strength = mix(strength, wide, thrown);
    }`;

/** The edges that stones hit and the ends of the walls behind them, for each step down the page. */
export function rimTable(rows: { y: number; rims: number[] }[], isles: Isle[], height: number) {
  const count = Math.ceil(height / RIM_STEP) + 2;
  // A line for each chute, all the same where there is one, and a line with the middles of the islands.
  const table = new Float32Array(count * 16);
  // Pre-build island polylines once so the row loop does zero allocations.
  const isleData = isles.map(({ top, bottom, lines }) => {
    const makeLine = (on: 'left' | 'right', j: number) => {
      const len = lines.length + 2;
      const xs = new Float64Array(len);
      const ys = new Float64Array(len);
      xs[0] = top[j][0];
      ys[0] = top[j][1];
      for (let m = 0; m < lines.length; m++) {
        xs[m + 1] = lines[m][on][j];
        ys[m + 1] = lines[m].y;
      }
      xs[len - 1] = bottom[j][0];
      ys[len - 1] = bottom[j][1];
      return { xs, ys, len, idx: 1 };
    };
    return {
      top1Y: top[1][1], bot1Y: bottom[1][1],
      top2Y: top[2][1], bot2Y: bottom[2][1],
      l1: makeLine('left', 1), r1: makeLine('right', 1),
      l2: makeLine('left', 2), r2: makeLine('right', 2),
    };
  });
  const sampleEdge = (line: { xs: Float64Array; ys: Float64Array; len: number; idx: number }, y: number) => {
    const { xs, ys, len } = line;
    const at = y <= ys[0] ? ys[0] : y >= ys[len - 1] ? ys[len - 1] : y;
    let m = line.idx;
    while (m < len - 1 && ys[m] < at) m++;
    line.idx = m;
    const py = ys[m - 1];
    return xs[m - 1] + ((xs[m] - xs[m - 1]) * (at - py)) / (ys[m] - py || 1);
  };

  let i = 1;
  const rowsLast = rows.length - 1;
  const c4 = count * 4;
  for (let n = 0; n < count; n++) {
    const y = n * RIM_STEP - 16;
    while (i < rowsLast && rows[i].y < y) i++;
    const a = rows[i - 1];
    const b = rows[i];
    const t = Math.max(0, Math.min(1, (y - a.y) / (b.y - a.y || 1)));
    const r1 = a.rims[1] + (b.rims[1] - a.rims[1]) * t;
    const r2 = a.rims[2] + (b.rims[2] - a.rims[2]) * t;
    const r4 = a.rims[4] + (b.rims[4] - a.rims[4]) * t;
    const r3 = a.rims[3] + (b.rims[3] - a.rims[3]) * t;
    let l00 = r1, l01 = r2, l02 = r4, l03 = r3;
    let l10 = r1, l11 = r2, l12 = r4, l13 = r3;
    let l20 = r1, l21 = r2, l22 = r4, l23 = r3;
    let h0 = 1e9, h1 = 1e9;
    for (let k = 0; k < isleData.length; k++) {
      const id = isleData[k];
      const eL1 = sampleEdge(id.l1, y);
      const eR1 = sampleEdge(id.r1, y);
      if (k === 0) h0 = (eL1 + eR1) * 0.5;
      else if (k === 1) h1 = (eL1 + eR1) * 0.5;
      if (y >= id.top1Y && y <= id.bot1Y) {
        if (k >= 0 && eL1 < l02) l02 = eL1;
        if (k >= 1 && eL1 < l12) l12 = eL1;
        if (k < 1 && eR1 > l10) l10 = eR1;
        if (k < 2 && eR1 > l20) l20 = eR1;
      }
      if (y >= id.top2Y && y <= id.bot2Y) {
        const eL2 = sampleEdge(id.l2, y);
        const eR2 = sampleEdge(id.r2, y);
        if (k >= 0 && eL2 < l03) l03 = eL2;
        if (k >= 1 && eL2 < l13) l13 = eL2;
        if (k < 1 && eR2 > l11) l11 = eR2;
        if (k < 2 && eR2 > l21) l21 = eR2;
      }
    }
    const o0 = n * 4;
    table[o0] = l00; table[o0 + 1] = l01; table[o0 + 2] = l02; table[o0 + 3] = l03;
    const o1 = c4 + o0;
    table[o1] = l10; table[o1 + 1] = l11; table[o1 + 2] = l12; table[o1 + 3] = l13;
    const o2 = c4 * 2 + o0;
    table[o2] = l20; table[o2 + 1] = l21; table[o2 + 2] = l22; table[o2 + 3] = l23;
    const o3 = c4 * 3 + o0;
    table[o3] = h0; table[o3 + 1] = h1; table[o3 + 2] = 0; table[o3 + 3] = 0;
  }
  return table;
}
