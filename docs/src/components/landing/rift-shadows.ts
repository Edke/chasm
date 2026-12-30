/** The shadows that the rock throws in the light of a stone that falls. */
import type { Isle } from './rift-gl';
import type { Point } from './tumble';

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
  let i = 1;
  for (let n = 0; n < count; n++) {
    const y = n * RIM_STEP - 16;
    while (i < rows.length - 1 && rows[i].y < y) i++;
    const [a, b] = [rows[i - 1], rows[i]];
    const t = Math.max(0, Math.min(1, (y - a.y) / (b.y - a.y || 1)));
    const lanes = [0, 1, 2].map(() => [1, 2, 4, 3].map((rim) => a.rims[rim] + (b.rims[rim] - a.rims[rim]) * t));
    const hearts = [1e9, 1e9];
    isles.forEach(({ top, bottom, lines }, k) => {
      const edge = (on: 'left' | 'right', j: number) => {
        const line = [top[j], ...lines.map((l): Point => [l[on][j], l.y]), bottom[j]];
        const at = Math.max(line[0][1], Math.min(line[line.length - 1][1], y));
        const m = Math.max(1, line.findIndex((p) => p[1] >= at));
        const [p, q] = [line[m - 1], line[m]];
        return p[0] + ((q[0] - p[0]) * (at - p[1])) / (q[1] - p[1]);
      };
      const [l1, r1] = [edge('left', 1), edge('right', 1)];
      hearts[k] = (l1 + r1) / 2;
      for (const j of [1, 2]) {
        if (y < top[j][1] || y > bottom[j][1]) continue;
        // The table has the edges that are hit first, and then those in the deep, for either wall.
        for (let lane = 0; lane <= k; lane++) lanes[lane][1 + j] = Math.min(lanes[lane][1 + j], edge('left', j));
        for (let lane = k + 1; lane < 3; lane++) lanes[lane][j - 1] = Math.max(lanes[lane][j - 1], edge('right', j));
      }
    });
    lanes.forEach((lane, k) => table.set(lane, (k * count + n) * 4));
    table.set([...hearts, 0, 0], (3 * count + n) * 4);
  }
  return table;
}
