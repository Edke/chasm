/**
 * The chasm of rift.ts in three dimensions, drawn with WebGL. The rims lie in
 * the plane of the page, so they stay with the text, and the rock behind them
 * recedes towards a camera that looks at the middle of the window. The stones
 * and the edges they hit share one depth, so what is drawn is what they touch.
 */
import { dweller, type Dweller } from './dweller';
import { SHADOWS, SHADOWS_HEAD, rimTable } from './rift-shadows';
import { SIZE, radius, type Point, type Stone } from './tumble';

type Vec = [number, number, number];
export interface Row { y: number; rims: number[]; middle: number }
/**
 * An island between two chutes. Each face has a rim, an edge that stones hit
 * and an end in the deep, and each of these has a tip above and below.
 */
export interface Isle {
  top: Point[];
  bottom: Point[];
  lines: { y: number; left: number[]; right: number[] }[];
}
export interface Scene {
  rows: Row[];
  isles: Isle[];
  basin: Point[];
  floor: number;
  height: number;
  offset: number;
  width: number;
  frameTop: number;
  open: number;
  light?: Point;
  falling: Stone[];
  lying: Stone[];
  lyingVersion: number;
  /** Stones in the plane of the page, beside the labels that they belong to. */
  flat: { x: number; y: number; turn: number; ours: boolean; glow: boolean; speed?: number }[];
  dweller: Dweller;
  /** Where the creature has its place: the middle of the pit, and how high up that is wide enough. */
  den: { x: number; roof: number };
  /** The parts of the page that show the chasm, or none for all of it. */
  bands?: { top: number; bottom: number }[];
  /** Opaque vertical band that covers the chasm (the demo window). */
  cover?: [number, number];
  /** The middle of the chasm in the part of the page from `from` to `to`. */
  middle(from: number, to: number): number;
}

/** From the eye to the page, and from the page to where the stones fall and to the end of the walls. */
const EYE = 1100;
const NEAR = 42;
const DEEP = 330;
/** A stone that is taken from the heap is before all else in the pit. */
const LIFTED = 12;
/** Before the creature's face. */
const LEAPS = 0;
/** The canvas reaches this far beyond the window, so that it scrolls with the page. */
const SPARE = 96;
const LIGHTS = 16;
/** The light of who lives in the pit, and of its halves while they fly apart. */
const HEARTHS = 3;
/** Seconds until a stone that came to rest has stopped glowing. */
const COOLS = 3;
const STRIDE = 14;
const NOISE_SIZE = 32;
const SHAPE = [1, 0.86, 1.04, 0.82, 0.98, 0.9];
const COS6 = SHAPE.map((_, i) => Math.cos((i / 6) * Math.PI * 2));
const SIN6 = SHAPE.map((_, i) => Math.sin((i / 6) * Math.PI * 2));
const COS3 = [0, 1, 2].map((i) => Math.cos(0.5 + (i / 3) * Math.PI * 2));
const SIN3 = [0, 1, 2].map((i) => Math.sin(0.5 + (i / 3) * Math.PI * 2));

const HOLE_VERTEX = `#version 300 es
layout(location=0) in vec3 at; layout(location=1) in float middle;
uniform vec2 eye, origin, size; uniform float open;
void main() {
  vec3 p = vec3(middle + (at.x - middle) * open, at.yz);
  float w = (${EYE}. + p.z) / ${EYE}.;
  vec2 s = (eye + (p.xy - eye) / w - origin) / size * 2. - 1.;
  gl_Position = vec4(s.x * w, -s.y * w, (p.z / 600. - .5) * w, w);
}`;

const HOLE_FRAGMENT = `#version 300 es
precision lowp float; out vec4 result;
void main() { result = vec4(.012, .017, .022, 1.); }`;

const VERTEX = `#version 300 es
layout(location=0) in vec3 at; layout(location=1) in float middle; layout(location=2) in vec3 normal;
layout(location=3) in vec3 color; layout(location=4) in vec3 corner; layout(location=5) in float glow;
uniform vec2 eye, origin, size; uniform float open, tall;
out vec3 p, k; out float day; flat out vec3 n, c; flat out float g;
void main() {
  p = vec3(middle + (at.x - middle) * open, at.yz);
  n = normal; c = color; k = corner; g = glow;
  day = mix(1.6, .42, pow(clamp(p.y / tall, 0., 1.), .6));
  float w = (${EYE}. + p.z) / ${EYE}.;
  vec2 s = (eye + (p.xy - eye) / w - origin) / size * 2. - 1.;
  gl_Position = vec4(s.x * w, -s.y * w, (p.z / 600. - .5) * w, w);
}`;

const SHADOW_R0 = SIZE * 0.7;
const SHADOW_R1 = SIZE * 1.7;
const SHADOW_R1_SQ = SHADOW_R1 * SHADOW_R1;

/** The rock's shader. */
const fragment = (shadows: boolean) => `#version 300 es
precision highp float;
precision lowp sampler3D;
in vec3 p, k; in float day; flat in vec3 n, c; flat in float g; out vec4 result;
uniform vec2 eye; uniform vec4 lamp; uniform vec4 stones[${LIGHTS}]; uniform int count;
uniform vec4 home[${HEARTHS}]; uniform vec3 hearth[${HEARTHS}]; uniform sampler3D noiseTex;
const vec3 SUN = vec3(-0.30151134, -0.72362723, -0.62312345);
vec3 n3(vec3 v) {
  vec3 i = floor(v), f = fract(v);
  return texture(noiseTex, (i + f * f * (3. - 2. * f) + .5) * ${(1 / NOISE_SIZE).toFixed(8)}).rgb;
}${shadows ? SHADOWS_HEAD : ''}
void main() {
  // Below zero it is how far the rock has its own color, whatever light falls on it.
  float own = g < 0. ? .16 : g;
  vec3 see = normalize(vec3(eye, -${EYE}.) - p);
  vec3 up = dot(n, see) < 0. ? -n : n;
  float grain = n3(p * .09).r * .6 + n3(p * .34).r * .4;
  if (own < .01) up = normalize(up + (n3(p * .1) - .5) * .24);
  vec3 base = c * (.86 + grain * .28);

  // Daylight comes from above and over the rim, and fades on the way down.
  float shade = exp(-max(p.z, 0.) * ${(1 / 120).toFixed(8)});
  vec3 sum = vec3(.88, .97, 1.) * day * shade * (.2 + 1.15 * max(0., dot(up, SUN)));
  vec3 shine = vec3(0.);

  if (lamp.w > 0.) {
    vec3 to = lamp.xyz - p;
    float far2 = dot(to, to);
    float invFar = inversesqrt(max(far2, 1e-6));
    float far = far2 * invFar;
    vec3 dir = to * invFar;
    float seen = 1.;
    if (own < .01) for (int i = 0; i < count; i++) {
      vec3 s = stones[i].xyz - p;
      float along = clamp(dot(s, dir), 0., far);
      vec3 d = s - dir * along;
      float d2 = dot(d, d);
      if (d2 < ${SHADOW_R1_SQ.toFixed(4)}) seen *= smoothstep(${SHADOW_R0.toFixed(4)}, ${SHADOW_R1.toFixed(4)}, sqrt(d2));
    }
    float strength = lamp.w * seen * 2.1 / (1. + far2 * ${(1 / (135 * 135)).toFixed(10)});
    sum += vec3(1., .95, .86) * strength * max(0., dot(up, dir));
    float h = max(0., dot(up, normalize(dir + see)));
    float h2 = h * h; float h4 = h2 * h2; float h8 = h4 * h4; float h16 = h8 * h8;
    shine += vec3(1., .97, .9) * strength * .5 * (h16 * h8 * h2);
  }
  float stoneScale = own > .01 ? .18 : 1.;
  for (int i = 0; i < count; i++) {
    vec3 to = stones[i].xyz + vec3(0., 0., -16.) - p;
    float far2 = dot(to, to);
    vec3 dir = to * inversesqrt(max(far2, 1e-6));
    // The stones themselves would bleach in their own light.
    float strength = stones[i].w * stoneScale / (1. + far2 * ${(1 / (46 * 46)).toFixed(10)});${shadows ? SHADOWS : ''}
    sum += vec3(.2, 1., .6) * strength * (.25 + .75 * max(0., dot(up, dir)));
    float h = max(0., dot(up, normalize(dir + see)));
    float h2 = h * h; float h4 = h2 * h2; float h8 = h4 * h4; float h16 = h8 * h8;
    shine += vec3(.35, 1., .7) * strength * .35 * (h16 * h2);
  }

  for (int i = 0; i < ${HEARTHS}; i++) if (home[i].w > 0.) {
    vec3 to = home[i].xyz - p;
    float far2 = dot(to, to);
    vec3 dir = to * inversesqrt(max(far2, 1e-6));
    sum += hearth[i] * (own > .01 ? .4 : 1.) / (1. + (far2 / (home[i].w * home[i].w)) * 2.) * (.3 + .7 * max(0., dot(up, dir)));
  }

  // Edges are chipped, and catch more light.
  vec3 near = k / fwidth(k);
  float edge = 1. - smoothstep(.3, 1.7, min(near.x, min(near.y, near.z)));
  vec3 lit = base * sum * (1. + edge * .75) + shine * (.5 + grain * .5) + c * own;
  lit = mix(vec3(.0009, .0013, .0016), lit, exp(-max(p.z - ${NEAR}., 0.) * ${(1 / 210).toFixed(8)}));
  lit = lit / (1. + lit * .22);
  lit = mix(lit, c, max(0., -g));
  result = vec4(pow(lit, vec3(1. / 2.2)), 1.);
}`;

/** Glows and sparks, added to what is there. */
const DOTS = `#version 300 es
layout(location=0) in vec3 at; layout(location=1) in float wide; layout(location=2) in vec3 color;
uniform vec2 eye, origin, size; uniform float scale; out vec3 c;
void main() {
  float w = (${EYE}. + at.z) / ${EYE}.;
  vec2 s = (eye + (at.xy - eye) / w - origin) / size * 2. - 1.;
  gl_Position = vec4(s.x, -s.y, at.z / 600. - .5, 1.); gl_PointSize = wide * scale / w; c = color;
}`;
const DOT = `#version 300 es
precision mediump float; in vec3 c; out vec4 result;
void main() { float d = max(0., 1. - length(gl_PointCoord - .5) * 2.); result = vec4(c * d * d, 0.); }`;

const linear = (hex: number): Vec =>
  [hex >> 16, (hex >> 8) & 255, hex & 255].map((v) => (v / 255) ** 2.2) as Vec;
const LEFT = [0x526a7c, 0x71889a, 0x8fa5b4, 0xb4c6d1].map(linear);
const RIGHT = [0x00704e, 0x0b9468, 0x16b982, 0x5fdcae].map(linear);
const FLOOR = [0x3b4a56, 0x4b5d6a, 0x2f5548].map(linear);
const MINT = linear(0x7ff0c0);
const GREY = linear(0xaab7c2);

const STONE_VERTEX = `#version 300 es
layout(location=0) in vec3 uPos; layout(location=1) in vec3 uNorm; layout(location=2) in vec3 uCorner;
layout(location=3) in vec4 iPos; layout(location=4) in vec4 iStyle;
uniform vec2 eye, origin, size; uniform float tall;
out vec3 p, k; out float day; flat out vec3 n, c; flat out float g;
const vec3 MINT_C = vec3(${MINT[0]}, ${MINT[1]}, ${MINT[2]});
const vec3 GREY_C = vec3(${GREY[0]}, ${GREY[1]}, ${GREY[2]});
void main() {
  float ct = iStyle.x, st = iStyle.y, sz = iPos.w;
  p = vec3(iPos.x + (ct * uPos.x - st * uPos.y) * sz, iPos.y + (st * uPos.x + ct * uPos.y) * sz, iPos.z + uPos.z * sz);
  n = vec3(ct * uNorm.x - st * uNorm.y, st * uNorm.x + ct * uNorm.y, uNorm.z);
  c = mix(MINT_C, GREY_C, iStyle.w);
  k = uCorner; g = iStyle.z;
  day = mix(1.6, .42, pow(clamp(p.y / tall, 0., 1.), .6));
  float w = (${EYE}. + p.z) / ${EYE}.;
  vec2 s = (eye + (p.xy - eye) / w - origin) / size * 2. - 1.;
  gl_Position = vec4(s.x * w, -s.y * w, (p.z / 600. - .5) * w, w);
}`;

const STONE_VERTS = 30;
const INST_STRIDE = 8;
/** Unit stone mesh (10 facets, 30 vertices × 9 floats: pos3, norm3, corner3). */
const UNIT_STONE = (() => {
  const out = new Float32Array(STONE_VERTS * 9);
  const ex = SHAPE.map((r, i) => COS6[i] * r);
  const ey = SHAPE.map((r, i) => SIN6[i] * r);
  const tx = COS3.map((v) => v * 0.5);
  const ty = SIN3.map((v) => v * 0.5);
  const tz = -0.8;
  let o = 0;
  const push = (ax: number, ay: number, az: number, bx: number, by: number, bz: number, cx: number, cy: number, cz: number) => {
    const ux = bx - ax, uy = by - ay, uz = bz - az;
    const vx = cx - ax, vy = cy - ay, vz = cz - az;
    let nx = uy * vz - uz * vy;
    let ny = uz * vx - ux * vz;
    let nz = ux * vy - uy * vx;
    const inv = 1 / (Math.sqrt(nx * nx + ny * ny + nz * nz) || 1);
    nx *= inv; ny *= inv; nz *= inv;
    out[o++] = ax; out[o++] = ay; out[o++] = az; out[o++] = nx; out[o++] = ny; out[o++] = nz; out[o++] = 1; out[o++] = 0; out[o++] = 0;
    out[o++] = bx; out[o++] = by; out[o++] = bz; out[o++] = nx; out[o++] = ny; out[o++] = nz; out[o++] = 0; out[o++] = 1; out[o++] = 0;
    out[o++] = cx; out[o++] = cy; out[o++] = cz; out[o++] = nx; out[o++] = ny; out[o++] = nz; out[o++] = 0; out[o++] = 0; out[o++] = 1;
  };
  push(tx[0], ty[0], tz, tx[1], ty[1], tz, tx[2], ty[2], tz);
  for (let i = 0; i < 3; i++) {
    const i0 = i * 2, i1 = i0 + 1, i2 = (i0 + 2) % 6, t1 = (i + 1) % 3;
    push(ex[i0], ey[i0], 0, ex[i1], ey[i1], 0, tx[i], ty[i], tz);
    push(ex[i1], ey[i1], 0, ex[i2], ey[i2], 0, tx[i], ty[i], tz);
    push(ex[i2], ey[i2], 0, tx[t1], ty[t1], tz, tx[i], ty[i], tz);
  }
  return out;
})();

function fract(x: number) {
  return x - Math.floor(x);
}
function hash3(x: number, y: number, z: number) {
  const vx = fract(x * 0.3183 + 0.1) * 17;
  const vy = fract(y * 0.3183 + 0.1) * 17;
  const vz = fract(z * 0.3183 + 0.1) * 17;
  return fract(vx * vy * vz * (vx + vy + vz));
}

class FloatStream {
  data: Float32Array;
  len = 0;
  constructor(initial: number) {
    this.data = new Float32Array(initial);
  }
  reset() {
    this.len = 0;
  }
  grow(extra: number) {
    const need = this.len + extra;
    if (need <= this.data.length) return;
    let cap = this.data.length || 256;
    while (cap < need) cap *= 2;
    const next = new Float32Array(cap);
    next.set(this.data.subarray(0, this.len));
    this.data = next;
  }
  facet(
    ax: number, ay: number, az: number, am: number,
    bx: number, by: number, bz: number, bm: number,
    cx: number, cy: number, cz: number, cm: number,
    cr: number, cg: number, cb: number, glow = 0,
  ) {
    const ux = bx - ax, uy = by - ay, uz = bz - az;
    const vx = cx - ax, vy = cy - ay, vz = cz - az;
    let nx = uy * vz - uz * vy;
    let ny = uz * vx - ux * vz;
    let nz = ux * vy - uy * vx;
    const inv = 1 / (Math.sqrt(nx * nx + ny * ny + nz * nz) || 1);
    nx *= inv; ny *= inv; nz *= inv;
    this.grow(STRIDE * 3);
    const d = this.data;
    let o = this.len;
    d[o++] = ax; d[o++] = ay; d[o++] = az; d[o++] = am; d[o++] = nx; d[o++] = ny; d[o++] = nz; d[o++] = cr; d[o++] = cg; d[o++] = cb; d[o++] = 1; d[o++] = 0; d[o++] = 0; d[o++] = glow;
    d[o++] = bx; d[o++] = by; d[o++] = bz; d[o++] = bm; d[o++] = nx; d[o++] = ny; d[o++] = nz; d[o++] = cr; d[o++] = cg; d[o++] = cb; d[o++] = 0; d[o++] = 1; d[o++] = 0; d[o++] = glow;
    d[o++] = cx; d[o++] = cy; d[o++] = cz; d[o++] = cm; d[o++] = nx; d[o++] = ny; d[o++] = nz; d[o++] = cr; d[o++] = cg; d[o++] = cb; d[o++] = 0; d[o++] = 0; d[o++] = 1; d[o++] = glow;
    this.len = o;
  }
  facetVec(points: [Vec, Vec, Vec], middles: Vec, color: Vec, glow = 0) {
    const [a, b, c] = points;
    this.facet(a[0], a[1], a[2], middles[0], b[0], b[1], b[2], middles[1], c[0], c[1], c[2], middles[2], color[0], color[1], color[2], glow);
  }
  point(x: number, y: number, z: number, wide: number, r: number, g: number, b: number) {
    this.grow(7);
    const d = this.data;
    let o = this.len;
    d[o++] = x; d[o++] = y; d[o++] = z; d[o++] = wide; d[o++] = r; d[o++] = g; d[o++] = b;
    this.len = o;
  }
  stoneInst(x: number, y: number, z: number, size: number, turn: number, glow: number, grey = 0) {
    this.grow(INST_STRIDE);
    const d = this.data;
    let o = this.len;
    d[o++] = x; d[o++] = y; d[o++] = z; d[o++] = size;
    d[o++] = Math.cos(turn); d[o++] = Math.sin(turn); d[o++] = glow; d[o++] = grey;
    this.len = o;
  }
}

export function drawn(frame: HTMLElement, scene: () => Scene, say: Parameters<typeof dweller>[0]) {
  const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
  const pit = dweller(say);
  const canvas = document.createElement('canvas');
  canvas.className = 'rift';
  canvas.ariaHidden = 'true';
  const gl = canvas.getContext('webgl2', { antialias: true, stencil: true, premultipliedAlpha: true, powerPreference: 'low-power' })!;
  if (!gl) return;
  frame.append(canvas);

  const compileShader = (type: number, source: string) => {
    const shader = gl.createShader(type)!;
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(shader)!);
    return shader;
  };
  const link = <T extends string>(vs: WebGLShader, fs: WebGLShader, names: readonly T[]) => {
    const made = gl.createProgram()!;
    gl.attachShader(made, vs);
    gl.attachShader(made, fs);
    gl.linkProgram(made);
    const u = {} as Record<T, WebGLUniformLocation | null>;
    for (const name of names) u[name] = gl.getUniformLocation(made, name);
    return { made, u };
  };
  const compile = <T extends string>(vertex: string, fragmentSrc: string, names: readonly T[]) => {
    const vs = compileShader(gl.VERTEX_SHADER, vertex);
    const fs = compileShader(gl.FRAGMENT_SHADER, fragmentSrc);
    const prog = link(vs, fs, names);
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    return prog;
  };

  const holeProg = compile(HOLE_VERTEX, HOLE_FRAGMENT, ['eye', 'origin', 'size', 'open'] as const);
  const rockVS = compileShader(gl.VERTEX_SHADER, VERTEX);
  const stoneVS = compileShader(gl.VERTEX_SHADER, STONE_VERTEX);
  const ROCK_UNIFORMS = ['eye', 'origin', 'size', 'open', 'tall', 'lamp', 'stones', 'count', 'home', 'hearth', 'noiseTex', 'rims', 'key', 'thrown'] as const;
  const STONE_UNIFORMS = ['eye', 'origin', 'size', 'tall', 'lamp', 'stones', 'count', 'home', 'hearth', 'noiseTex', 'rims', 'key', 'thrown'] as const;
  const compileRock = () => {
    const fs = compileShader(gl.FRAGMENT_SHADER, fragment(shadows));
    const r = link(rockVS, fs, ROCK_UNIFORMS);
    gl.useProgram(r.made);
    gl.uniform1i(r.u.noiseTex, 0);
    gl.uniform1i(r.u.rims, 1);
    const s = link(stoneVS, fs, STONE_UNIFORMS);
    gl.useProgram(s.made);
    gl.uniform1i(s.u.noiseTex, 0);
    gl.uniform1i(s.u.rims, 1);
    gl.deleteShader(fs);
    return { rock: r, stoneProg: s };
  };
  let shadows = true;
  let { rock, stoneProg } = compileRock();
  const dots = compile(DOTS, DOT, ['eye', 'origin', 'size', 'scale'] as const);

  // 3D value-noise table, sampled with hardware trilinear filtering.
  const noiseTex = gl.createTexture();
  gl.activeTexture(gl.TEXTURE0);
  gl.bindTexture(gl.TEXTURE_3D, noiseTex);
  const texData = new Uint8Array(NOISE_SIZE * NOISE_SIZE * NOISE_SIZE * 4);
  for (let z = 0, o = 0; z < NOISE_SIZE; z++) {
    for (let y = 0; y < NOISE_SIZE; y++) {
      for (let x = 0; x < NOISE_SIZE; x++) {
        texData[o++] = Math.round(hash3(x, y, z) * 255);
        texData[o++] = Math.round(hash3(x + 40, y + 40, z + 40) * 255);
        texData[o++] = Math.round(hash3(x + 80, y + 80, z + 80) * 255);
        texData[o++] = 255;
      }
    }
  }
  gl.texImage3D(gl.TEXTURE_3D, 0, gl.RGBA8, NOISE_SIZE, NOISE_SIZE, NOISE_SIZE, 0, gl.RGBA, gl.UNSIGNED_BYTE, texData);
  gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_WRAP_S, gl.REPEAT);
  gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_WRAP_T, gl.REPEAT);
  gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_WRAP_R, gl.REPEAT);
  const rimsTex = gl.createTexture();
  gl.activeTexture(gl.TEXTURE1);
  gl.bindTexture(gl.TEXTURE_2D, rimsTex);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);

  const layout = (sizes: number[]) => {
    const array = gl.createVertexArray();
    const buffer = gl.createBuffer();
    gl.bindVertexArray(array);
    gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
    const stride = sizes.reduce((a, b) => a + b) * 4;
    let from = 0;
    sizes.forEach((size, i) => {
      gl.enableVertexAttribArray(i);
      gl.vertexAttribPointer(i, size, gl.FLOAT, false, stride, from);
      from += size * 4;
    });
    return { array, buffer, cap: 0 };
  };
  const unitStoneBuf = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, unitStoneBuf);
  gl.bufferData(gl.ARRAY_BUFFER, UNIT_STONE, gl.STATIC_DRAW);

  const instLayout = () => {
    const array = gl.createVertexArray();
    const buffer = gl.createBuffer();
    gl.bindVertexArray(array);
    gl.bindBuffer(gl.ARRAY_BUFFER, unitStoneBuf);
    const vStride = 9 * 4;
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 3, gl.FLOAT, false, vStride, 0);
    gl.enableVertexAttribArray(1);
    gl.vertexAttribPointer(1, 3, gl.FLOAT, false, vStride, 12);
    gl.enableVertexAttribArray(2);
    gl.vertexAttribPointer(2, 3, gl.FLOAT, false, vStride, 24);
    gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
    const iStride = INST_STRIDE * 4;
    gl.enableVertexAttribArray(3);
    gl.vertexAttribPointer(3, 4, gl.FLOAT, false, iStride, 0);
    gl.vertexAttribDivisor(3, 1);
    gl.enableVertexAttribArray(4);
    gl.vertexAttribPointer(4, 4, gl.FLOAT, false, iStride, 16);
    gl.vertexAttribDivisor(4, 1);
    return { array, buffer, cap: 0 };
  };

  const walls = layout([3, 1, 3, 3, 3, 1]);
  const heapInstBuf = instLayout();
  const looseInstBuf = instLayout();
  const loose = layout([3, 1, 3, 3, 3, 1]);
  const lights = layout([3, 1, 3]);
  const upload = (slot: { buffer: WebGLBuffer | null; cap: number }, stream: FloatStream, usage: number) => {
    gl.bindBuffer(gl.ARRAY_BUFFER, slot.buffer);
    if (stream.len === 0) return;
    if (stream.len <= slot.cap) {
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, stream.data.subarray(0, stream.len));
    } else {
      gl.bufferData(gl.ARRAY_BUFFER, stream.data, usage);
      slot.cap = stream.data.length;
    }
  };

  let rowY = new Float32Array(0);
  let rowCount = 0;
  let holes = 0;
  let isleHoles = 0;
  let isleHolesStart = 0;
  let isleStart = 0;
  let isleCount = 0;
  let isleMinY = Infinity;
  let isleMaxY = -Infinity;
  let floorStart = 0;
  let floorCount = 0;
  const wallStream = new FloatStream(65536);

  /** Builds the rock. The page calls this when its layout changes. */
  function shape() {
    const { rows, isles, basin, height, floor } = scene();
    let seed = 7;
    const rand = () => ((seed = (seed * 16807) % 2147483647) / 2147483647);
    wallStream.reset();
    rowCount = Math.max(0, rows.length - 1);
    rowY = new Float32Array(rows.length);
    for (let i = 0; i < rows.length; i++) rowY[i] = rows[i].y;

    const flat: Vec = [0, 0, 0];
    for (let i = 0; i < rowCount; i++) {
      const [r, s] = [rows[i], rows[i + 1]];
      const [a, b, c, d]: Vec[] = [[r.rims[0], r.y, 0], [r.rims[5], r.y, 0], [s.rims[0], s.y, 0], [s.rims[5], s.y, 0]];
      wallStream.facetVec([a, b, c], [r.middle, r.middle, s.middle], flat);
      wallStream.facetVec([b, d, c], [r.middle, s.middle, s.middle], flat);
    }
    holes = wallStream.len / STRIDE;

    // Generate left then right lines and colors in the exact same sequence, then interleave by row for Y-culling.
    const sides = ([[0, 1, 2, LEFT, 1], [5, 4, 3, RIGHT, -1]] as const).map(([rim, near, deep, palette, side]) => {
      const lines = rows.map(({ y, rims, middle }) => {
        const [x0, x1, x2] = [rims[rim], rims[near], rims[deep]];
        const step = 0.35 + rand() * 0.3;
        return {
          middle,
          points: [
            [x0, y, 0],
            [x0 + (x1 - x0) * step - side * rand() * 5, y + 6 + rand() * 12, NEAR * (0.2 + rand() * 0.35)],
            [x1, y + 16, NEAR],
            [x1 - side * (2 + rand() * 12), y + 16 + (rand() - 0.5) * 34, NEAR + 55 + rand() * 40],
            [x1 + (x2 - x1) * (0.4 + rand() * 0.5), y + 16 + (rand() - 0.5) * 40, NEAR + 130 + rand() * 50],
            [x2 + side * rand() * 10, y + 16, DEEP],
          ] as Vec[],
        };
      });
      const colors: Vec[] = [];
      for (let i = 0; i < rowCount; i++) {
        for (let j = 0; j < 10; j++) colors.push(palette[Math.floor(rand() ** 1.3 * 4)]);
      }
      return { lines, colors };
    });

    for (let i = 0; i < rowCount; i++) {
      for (let sIdx = 0; sIdx < 2; sIdx++) {
        const { lines, colors } = sides[sIdx];
        const r = lines[i];
        const s = lines[i + 1];
        const m = r.middle;
        const n = s.middle;
        let ci = i * 10;
        for (let j = 0; j < 5; j++) {
          const [a, b, c, d] = [r.points[j], r.points[j + 1], s.points[j], s.points[j + 1]];
          const c0 = colors[ci++];
          const c1 = colors[ci++];
          if ((i + j) % 2) {
            wallStream.facetVec([a, b, c], [m, m, n], c0);
            wallStream.facetVec([b, d, c], [m, n, n], c1);
          } else {
            wallStream.facetVec([a, d, c], [m, n, n], c0);
            wallStream.facetVec([a, b, d], [m, m, n], c1);
          }
        }
      }
    }

    // What the islands leave of the page, and then their faces.
    isleHolesStart = wallStream.len / STRIDE;
    isleMinY = Infinity;
    isleMaxY = -Infinity;
    for (const { top, bottom, lines } of isles) {
      if (top[0][1] < isleMinY) isleMinY = top[0][1];
      if (bottom[0][1] > isleMaxY) isleMaxY = bottom[0][1];
      const span = [{ y: top[0][1], left: top[0][0], right: top[0][0] }, ...lines.map((l) => ({ y: l.y, left: l.left[0], right: l.right[0] })), { y: bottom[0][1], left: bottom[0][0], right: bottom[0][0] }];
      for (let i = 0; i + 1 < span.length; i++) {
        const [r, s] = [span[i], span[i + 1]];
        putOpen([[r.left, r.y, 0], [r.right, r.y, 0], [s.left, s.y, 0]], flat);
        putOpen([[r.right, r.y, 0], [s.right, s.y, 0], [s.left, s.y, 0]], flat);
      }
    }
    isleStart = wallStream.len / STRIDE;
    isleHoles = isleStart - isleHolesStart;
    for (const { top, bottom, lines } of isles) {
      // Both faces share their tips.
      const tip = (t: Point[], down: number): Vec[] => {
        const over = (a: Point, b: Point, part: number): Point => [a[0] + (b[0] - a[0]) * part, a[1] + (b[1] - a[1]) * part];
        const [a, b, c, d] = [over(t[0], t[1], 0.5), over(t[1], t[2], 0.2), over(t[1], t[2], 0.6), t[2]];
        return [[...t[0], 0], [a[0], a[1] + 8, NEAR * 0.4], [t[1][0], t[1][1] + 16, NEAR], [b[0], b[1] + 16 + down * 4, NEAR + 70], [c[0], c[1] + 16, NEAR + 155], [d[0], d[1] + 16, DEEP]];
      };
      const [first, end] = [tip(top, 1), tip(bottom, -1)];
      for (const [on, palette, side] of [['left', RIGHT, -1], ['right', LEFT, 1]] as const) {
        const points = [
          first,
          ...lines.map(({ y, [on]: [x0, x1, x2] }): Vec[] => [
            [x0, y, 0],
            [x0 + (x1 - x0) * (0.35 + rand() * 0.3) - side * rand() * 4, y + 6 + rand() * 12, NEAR * (0.2 + rand() * 0.35)],
            [x1, y + 16, NEAR],
            [x1 - side * (-2 - rand() * 5), y + 16 + (rand() - 0.5) * 30, NEAR + 55 + rand() * 40],
            [x1 + (x2 - x1) * (0.4 + rand() * 0.4), y + 16 + (rand() - 0.5) * 34, NEAR + 130 + rand() * 50],
            [x2, y + 16, DEEP],
          ]),
          end,
        ];
        const colors = points.flatMap(() => Array.from({ length: 10 }, () => palette[Math.floor(rand() ** 1.3 * 4)]));
        for (let i = 0; i + 1 < points.length; i++) {
          for (let j = 0; j < 5; j++) {
            const [a, b, c, d] = [points[i][j], points[i][j + 1], points[i + 1][j], points[i + 1][j + 1]];
            const [c0, c1] = [colors[i * 10 + j * 2], colors[i * 10 + j * 2 + 1]];
            if ((i + j) % 2) putOpen([a, b, c], c0), putOpen([b, d, c], c1);
            else putOpen([a, d, c], c0), putOpen([a, b, d], c1);
          }
        }
      }
    }
    isleCount = wallStream.len / STRIDE - isleStart;

    floorStart = wallStream.len / STRIDE;
    if (Number.isFinite(floor)) {
      const points = basin.flatMap((p, i) => {
        const next = basin[i + 1];
        return next ? [p, [(p[0] + next[0]) / 2, (p[1] + next[1]) / 2] as Point] : [p];
      });
      const depths = [0, NEAR * 0.55, NEAR * 1.5, NEAR * 2.6, DEEP];
      for (let i = 0; i + 1 < points.length; i++) {
        const [p, q] = [points[i], points[i + 1]];
        const color = () => FLOOR[Math.floor(rand() * 3)];
        const at = (point: Point, z: number): Vec => [point[0], point[1] + (z > NEAR * 1.6 ? -Math.abs(Math.sin(point[0] * 3 + z)) * 12 : 0), z];
        for (let j = 0; j + 1 < depths.length; j++) {
          const [a, b, c, d] = [at(p, depths[j]), at(q, depths[j]), at(p, depths[j + 1]), at(q, depths[j + 1])];
          wallStream.facetVec([a, b, c], [a[0], b[0], c[0]], color());
          wallStream.facetVec([b, d, c], [b[0], d[0], c[0]], color());
        }
        const [a, b, c, d]: Vec[] = [[p[0], p[1], 0], [q[0], q[1], 0], [p[0] - 14, height + 60, -4], [q[0] + 14, height + 60, -4]];
        wallStream.facetVec([a, b, c], [a[0], b[0], c[0]], color());
        wallStream.facetVec([b, d, c], [b[0], d[0], c[0]], color());
      }
    }
    floorCount = wallStream.len / STRIDE - floorStart;
    gl.bindBuffer(gl.ARRAY_BUFFER, walls.buffer);
    gl.bufferData(gl.ARRAY_BUFFER, wallStream.data.subarray(0, wallStream.len), gl.STATIC_DRAW);

    const table = rimTable(rows, isles, height);
    gl.activeTexture(gl.TEXTURE1);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA32F, table.length / 16, 4, 0, gl.RGBA, gl.FLOAT, table);
  }
  /** The walls open around the middle of the chasm, and all on them does too. */
  const middleAt = (y: number) => {
    const { rows } = scene();
    const i = Math.max(1, Math.min(rows.length - 1, rowAt(y)));
    const [a, b] = [rows[i - 1], rows[i]];
    return a.middle + (b.middle - a.middle) * Math.max(0, Math.min(1, (y - a.y) / (b.y - a.y || 1)));
  };
  const putOpen = (points: [Vec, Vec, Vec], color: Vec) => wallStream.facetVec(points, points.map(([, y]) => middleAt(y)) as Vec, color);

  let builtLyingVersion = -1;
  let heapCount = 0;
  let heapSumX = 0;
  let heapSumY = 0;
  let heapMinY = Infinity;
  let heapMaxY = -Infinity;
  const heapInstStream = new FloatStream(4096);
  const looseInstStream = new FloatStream(4096);
  const solidsStream = new FloatStream(8192);
  const pointsStream = new FloatStream(2048);
  const shiningBuf = new Float32Array(LIGHTS * 4);
  const homes = new Float32Array(HEARTHS * 4);
  const hearths = new Float32Array(HEARTHS * 3);
  const viewFalling: Stone[] = [];
  const slidBuf: Stone[] = [];
  const warmBuf: Stone[] = [];
  const defaultBand = [{ top: 0, bottom: 0 }];

  /** The stones of the heap that still glow, and when each came to rest. They are drawn apart from the others. */
  const embers = new Map<Stone, number>();
  /** Where the timed stone ended, and when. */
  let ended: { x: number; y: number; at: number } | undefined;
  const cooling = (at: number, now: number) => (1 - Math.max(0, Math.min(1, (now - at) / 1000 / COOLS))) ** 2;
  const heat = (s: Stone, now: number) => cooling(embers.get(s)!, now);

  function syncHeap(lying: Stone[], version: number, now: number) {
    let cooled = false;
    for (const s of embers.keys()) if (!heat(s, now)) cooled = embers.delete(s);
    if (version === builtLyingVersion && !cooled) return;
    builtLyingVersion = version;
    if (embers.size) {
      const all = new Set(lying);
      for (const s of embers.keys()) if (!all.has(s)) embers.delete(s);
    }
    heapInstStream.reset();
    let sx = 0, sy = 0;
    heapMinY = Infinity;
    heapMaxY = -Infinity;
    for (let i = 0; i < lying.length; i++) {
      const s = lying[i];
      sx += s.x;
      sy += s.y;
      if (s.y < heapMinY) heapMinY = s.y;
      if (s.y > heapMaxY) heapMaxY = s.y;
      if (!embers.has(s)) heapInstStream.stoneInst(s.x, s.y, s.thrown ? LIFTED : NEAR, SIZE, s.turn, 0.12, 0);
    }
    heapSumX = sx;
    heapSumY = sy;
    heapCount = heapInstStream.len / INST_STRIDE;
    upload(heapInstBuf, heapInstStream, gl.STATIC_DRAW);
  }

  function rowAt(y: number) {
    let low = 0;
    let high = rowCount;
    while (low < high) {
      const mid = (low + high) >> 1;
      if (rowY[mid] < y) low = mid + 1;
      else high = mid;
    }
    return low;
  }

  const pitFacet = (
    ax: number, ay: number, az: number,
    bx: number, by: number, bz: number,
    cx: number, cy: number, cz: number,
    cr: number, cg: number, cb: number,
    glow = 0,
  ) => solidsStream.facet(ax, ay, az, ax, bx, by, bz, bx, cx, cy, cz, cx, cr, cg, cb, glow);

  let sparks: { x: number; y: number; vx: number; vy: number; left: number }[] = [];
  let crumbs: { x: number; y: number; z: number; vx: number; vy: number; turn: number; spin: number; size: number; left: number }[] = [];
  let top = -1;
  let lastOffset = NaN;
  let eye: Point | undefined;
  let lamp = 0;
  let keyStone: Stone | undefined;
  /** From 0 to 1, how far the light that throws shadows has come on. */
  let throws = 0;
  let asked = false;
  let idleTimer = 0;
  let last = 0;

  function render(now: number) {
    asked = false;
    if (document.hidden) return;
    const dt = last ? Math.min(0.08, (now - last) / 1000) : 0.016;
    last = now;
    const s = scene();
    const { offset, width, height, frameTop, open, light, falling, lying, lyingVersion, flat, bands, floor, middle, basin, den, dweller: kind } = s;
    const seen = scrollY - frameTop;
    const tall = Math.min(height, innerHeight + SPARE * 2);
    const scale = Math.min(devicePixelRatio, 2);
    const pw = Math.round(width * scale);
    const ph = Math.round(tall * scale);
    if (canvas.width !== pw || canvas.height !== ph) {
      canvas.width = pw;
      canvas.height = ph;
      Object.assign(canvas.style, { left: `${offset}px`, width: `${width}px`, height: `${tall}px` });
      lastOffset = offset;
      top = -1;
    }
    // Between moves the canvas scrolls as the text does, and the rims never lag behind it.
    if (top < 0 || (seen < top + 24 && top > 0) || (seen + innerHeight > top + tall - 24 && top + tall < height)) {
      top = Math.max(0, Math.min(height - tall, seen - SPARE));
      canvas.style.translate = `0 ${top}px`;
    }
    if (offset !== lastOffset) {
      lastOffset = offset;
      canvas.style.left = `${offset}px`;
    }

    // The eye is over the chasm, and leans a little towards the pointer.
    const y = seen + innerHeight / 2;
    let x = middle(seen, seen + innerHeight);
    if (light) x += Math.max(-46, Math.min(46, (light[0] - x) * 0.12));
    if (!eye) eye = [x, y];
    eye[0] += (x - eye[0]) * Math.min(1, dt * 7);
    eye[1] = y;
    lamp += ((light ? 1 : 0) - lamp) * Math.min(1, dt * 6);

    syncHeap(lying, lyingVersion, now);

    const viewMin = top - 80;
    const viewMax = top + tall + 80;
    const over = (st: Stone) => st.thrown || radius(st) > SIZE * 1.5;

    let lightCount = 0;
    const addLight = (lx: number, ly: number, lz: number, lw: number) => {
      if (lightCount >= LIGHTS) return;
      const o = lightCount * 4;
      shiningBuf[o] = lx;
      shiningBuf[o + 1] = ly;
      shiningBuf[o + 2] = lz;
      shiningBuf[o + 3] = lw;
      lightCount++;
    };
    slidBuf.length = 0;
    viewFalling.length = 0;
    for (let i = 0; i < falling.length; i++) {
      const f = falling[i];
      if (f.cold) slidBuf.push(f);
      else if (f.y > viewMin && f.y < viewMax) viewFalling.push(f);
    }
    if ((lying.length || slidBuf.length) && floor < top + tall + 200) {
      // The heap takes over the light of a stone as fast as that cools.
      let cold = lying.length + slidBuf.length;
      let hx = heapSumX;
      let hy = heapSumY;
      for (let i = 0; i < slidBuf.length; i++) {
        hx += slidBuf[i].x;
        hy += slidBuf[i].y;
      }
      for (const st of embers.keys()) {
        const h = heat(st, now);
        cold -= h;
        hx -= st.x * h;
        hy -= st.y * h;
      }
      if (cold > 0.001) addLight(hx / cold, hy / cold - 12, NEAR - 22, Math.min(2.2, Math.min(1, cold) * 0.5 + cold * 0.06));
    }
    if (ended && !cooling(ended.at, now)) ended = undefined;
    const fades = !!ended && ended.y > viewMin && ended.y < viewMax;
    if (ended && fades) addLight(ended.x, ended.y, 0, 1.3 * cooling(ended.at, now));
    let anyFlatGlow = false;
    for (let i = flat.length - 1; i >= 0; i--) {
      const f = flat[i];
      if (f.glow) {
        anyFlatGlow = true;
        if (f.y > viewMin && f.y < viewMax) addLight(f.x, f.y, 0, 1.3);
      }
    }
    if (viewFalling.length > LIGHTS - 2) {
      viewFalling.sort((a, b) => (b.grains ?? 1) - (a.grains ?? 1));
    }
    const firstFalling = lightCount;
    let key = -1;
    const maxFallLights = Math.min(viewFalling.length, LIGHTS - 2);
    for (let i = 0; i < maxFallLights && lightCount < LIGHTS; i++) {
      const f = viewFalling[i];
      if (f === keyStone) key = lightCount;
      addLight(f.x, f.y, over(f) ? 0 : NEAR, 1.5 + (f.grains ?? 1) * 0.14);
    }

    warmBuf.length = 0;
    if (embers.size) {
      for (const st of embers.keys()) {
        if (st.y > viewMin && st.y < viewMax) warmBuf.push(st);
      }
      if (warmBuf.length > 1) {
        warmBuf.sort((a, b) => Number(b === keyStone) - Number(a === keyStone) || heat(b, now) - heat(a, now));
      }
      for (let i = 0; i < warmBuf.length && lightCount < LIGHTS; i++) {
        const st = warmBuf[i];
        if (st === keyStone) key = lightCount;
        addLight(st.x, st.y, NEAR, 1.64 * heat(st, now));
      }
    }

    if (shadows) {
      // One stone keeps the shadows for as long as it is in view, or they would jump.
      // Once it lies still, the next one that falls gets them.
      const waited = key >= 0 && maxFallLights > 0 && embers.has(keyStone!);
      throws = Math.max(0, Math.min(1, throws + (waited ? -dt : dt) * 4));
      if (key < 0 || (waited && !throws)) {
        keyStone = undefined;
        key = -1;
        for (let i = 0; i < maxFallLights; i++) if (!keyStone || (viewFalling[i].grains ?? 1) > (keyStone.grains ?? 1)) (keyStone = viewFalling[i]), (key = firstFalling + i);
        if (key < 0 && firstFalling && (fades || anyFlatGlow)) key = firstFalling - 1;
        if (key < 0) throws = 0;
      }
    }
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.disable(gl.SCISSOR_TEST);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT | gl.STENCIL_BUFFER_BIT);

    looseInstStream.reset();
    for (let i = 0; i < viewFalling.length; i++) {
      const f = viewFalling[i];
      if (!over(f)) looseInstStream.stoneInst(f.x, f.y, NEAR, radius(f), f.turn, 0.5, 0);
    }
    for (let i = 0; i < slidBuf.length; i++) {
      const st = slidBuf[i];
      if (st.y > viewMin && st.y < viewMax) looseInstStream.stoneInst(st.x, st.y, st.leap === undefined ? NEAR : LEAPS, SIZE, st.turn, 0.12, 0);
    }
    for (let i = 0; i < warmBuf.length; i++) {
      const st = warmBuf[i];
      looseInstStream.stoneInst(st.x, st.y, NEAR, SIZE, st.turn, 0.12 + 0.38 * heat(st, now), 0);
    }
    for (let i = 0; i < flat.length; i++) {
      const f = flat[i];
      if (f.y > viewMin && f.y < viewMax) looseInstStream.stoneInst(f.x, f.y, 0, 9, f.turn, f.glow ? 0.5 : f.ours ? 0.25 : 0.02, f.ours ? 0 : 1);
    }
    const insideInst = looseInstStream.len / INST_STRIDE;
    for (let i = 0; i < viewFalling.length; i++) {
      const f = viewFalling[i];
      if (over(f)) looseInstStream.stoneInst(f.x, f.y, -2, radius(f), f.turn, 0.3, 0);
    }
    const outsideInst = looseInstStream.len / INST_STRIDE - insideInst;
    if (looseInstStream.len) upload(looseInstBuf, looseInstStream, gl.STREAM_DRAW);

    solidsStream.reset();
    let crumbKeep = 0;
    for (let ci = 0; ci < crumbs.length; ci++) {
      const c = crumbs[ci];
      c.left -= dt;
      if (c.left <= 0) continue;
      crumbs[crumbKeep++] = c;
      c.vy += 1500 * dt;
      c.x += c.vx * dt;
      c.y += c.vy * dt;
      c.turn += c.spin * dt;
      const size = c.size * Math.min(1, c.left / 0.12);
      const c0x = c.x + Math.cos(c.turn) * size, c0y = c.y + Math.sin(c.turn) * size;
      const c1x = c.x + Math.cos(c.turn + 2.1) * size, c1y = c.y + Math.sin(c.turn + 2.1) * size;
      const c2x = c.x + Math.cos(c.turn + 4.2) * size, c2y = c.y + Math.sin(c.turn + 4.2) * size;
      const c3x = c.x + Math.cos(c.turn + 6.3) * size, c3y = c.y + Math.sin(c.turn + 6.3) * size;
      const cz = c.z - size;
      pitFacet(c0x, c0y, c.z, c1x, c1y, c.z, c.x, c.y, cz, MINT[0], MINT[1], MINT[2], 0.2);
      pitFacet(c1x, c1y, c.z, c2x, c2y, c.z, c.x, c.y, cz, MINT[0], MINT[1], MINT[2], 0.2);
      pitFacet(c2x, c2y, c.z, c3x, c3y, c.z, c.x, c.y, cz, MINT[0], MINT[1], MINT[2], 0.2);
    }
    crumbs.length = crumbKeep;

    // Whoever lives in the pit does so only while it can be seen.
    const { flight } = pit.state;
    const lives = (!!flight || floor < seen + innerHeight + 240) && pit.live(dt, { kind, floor, middle: kind === 'creature' ? den.x : (basin[0][0] + basin[3][0]) / 2, roof: den.roof, lying, falling, pointer: light, still });
    homes.fill(0);
    if (lives) {
      pit.draw(pitFacet);
      for (let i = 0; i < (flight?.halves ? HEARTHS : 1); i++) {
        const { at, color, wide } = pit.light(i ? i - 1 : undefined);
        homes.set(at, i * 4);
        homes[i * 4 + 3] = wide;
        hearths.set(color, i * 3);
      }
    }
    pit.state.extra?.facets(pitFacet);
    const looseVerts = solidsStream.len / STRIDE;
    if (solidsStream.len) upload(loose, solidsStream, gl.STREAM_DRAW);

    const lampX = light?.[0] ?? 0;
    const lampY = light?.[1] ?? 0;
    const lightsSub = lightCount ? shiningBuf.subarray(0, lightCount * 4) : null;

    gl.useProgram(rock.made);
    gl.uniform2f(rock.u.eye, eye[0], eye[1]);
    gl.uniform2f(rock.u.origin, offset, top);
    gl.uniform2f(rock.u.size, width, tall);
    gl.uniform1f(rock.u.open, open);
    gl.uniform1f(rock.u.tall, height);
    gl.uniform4f(rock.u.lamp, lampX, lampY, -70, lamp);
    gl.uniform1i(rock.u.count, lightCount);
    gl.uniform1i(rock.u.key, key);
    gl.uniform1f(rock.u.thrown, throws);
    if (lightsSub) gl.uniform4fv(rock.u.stones, lightsSub);
    gl.uniform4fv(rock.u.home, homes);
    if (lives) gl.uniform3fv(rock.u.hearth, hearths);

    let sparkKeep = 0;
    for (let i = 0; i < sparks.length; i++) {
      const sp = sparks[i];
      sp.left -= dt;
      if (sp.left <= 0) continue;
      sp.vy += 1500 * dt;
      sp.x += sp.vx * dt;
      sp.y += sp.vy * dt;
      sparks[sparkKeep++] = sp;
    }
    sparks.length = sparkKeep;

    pointsStream.reset();
    for (let i = 0; i < lightCount; i++) {
      const o = i * 4;
      const strength = shiningBuf[o + 3];
      pointsStream.point(shiningBuf[o], shiningBuf[o + 1], shiningBuf[o + 2] - 12, 50 + strength * 16, 0.05 * strength, 0.24 * strength, 0.14 * strength);
    }
    for (let i = 0; i < viewFalling.length; i++) {
      const f = viewFalling[i];
      if (over(f)) continue;
      // What the eye keeps of a fast stone.
      for (let k = 1; k < 7; k++) {
        pointsStream.point(f.x - f.vx * k * 0.006, f.y - f.vy * k * 0.006, NEAR, 15 - k * 1.6, 0.05, 0.22 - k * 0.03, 0.13 - k * 0.018);
      }
    }
    for (let i = 0; i < warmBuf.length; i++) {
      const st = warmBuf[i];
      const h = heat(st, now);
      for (let k = 1; k < 7; k++) pointsStream.point(st.x, st.y, NEAR, 15 - k * 1.6, 0.05 * h, (0.22 - k * 0.03) * h, (0.13 - k * 0.018) * h);
    }
    if (flight) {
      // Behind it, or its own colors would drown in its light.
      const warm = Math.min(1, pit.state.heat);
      const blend = (cold: number, hot: number) => cold + (hot - cold) * warm;
      for (const { x: fx, y: fy, z: fz, bright, trail } of flight.halves ? [flight, ...flight.halves] : [flight]) {
        pointsStream.point(fx, fy, fz + 12, 120 + 40 * warm, blend(0.05, 0.5) * bright, blend(0.24, 0.17) * bright, blend(0.15, 0.03) * bright);
        for (let i = 0; i < trail.length; i++) {
          const left = (1 - i / trail.length) * bright;
          pointsStream.point(trail[i][0], trail[i][1], fz + 4, 10 + 24 * left, blend(0.05 * left ** 3, 0.42 * left), blend(0.3 * left, 0.19 * left ** 2), blend(0.19 * left, 0.04 * left ** 4));
        }
      }
    } else if (lives) {
      pointsStream.point(homes[0], homes[1], homes[2], homes[3] * 0.9, hearths[0] * 0.13, hearths[1] * 0.13, hearths[2] * 0.13);
    }
    for (let i = 0; i < sparks.length; i++) {
      const sp = sparks[i];
      pointsStream.point(sp.x, sp.y, NEAR - 10, 5, sp.left * 1.6, sp.left * 2.6, sp.left * 2.1);
    }
    pit.state.extra?.dots((...dot) => pointsStream.point(...dot));
    const pointCount = pointsStream.len / 7;
    if (pointCount) upload(lights, pointsStream, gl.STREAM_DRAW);

    // Cull wall rows to the canvas range (accounting for vertical facet jitter).
    const firstRow = Math.max(0, rowAt(top - 60) - 1);
    const lastRow = Math.min(rowCount, rowAt(top + tall + 60));
    const drawRows = Math.max(0, lastRow - firstRow);
    const drawIsles = isleCount > 0 && isleMaxY >= top - 60 && isleMinY <= top + tall + 60;
    const drawFloor = floorCount > 0 && floor < top + tall + 120;
    const drawHeap = heapCount > 0 && heapMaxY >= top - 40 && heapMinY <= top + tall + 40;
    const hasStones = drawHeap || insideInst > 0 || outsideInst > 0;
    if (hasStones) {
      gl.useProgram(stoneProg.made);
      gl.uniform2f(stoneProg.u.eye, eye[0], eye[1]);
      gl.uniform2f(stoneProg.u.origin, offset, top);
      gl.uniform2f(stoneProg.u.size, width, tall);
      gl.uniform1f(stoneProg.u.tall, height);
      gl.uniform4f(stoneProg.u.lamp, lampX, lampY, -70, lamp);
      gl.uniform1i(stoneProg.u.count, lightCount);
      gl.uniform1i(stoneProg.u.key, key);
      gl.uniform1f(stoneProg.u.thrown, throws);
      if (lightsSub) gl.uniform4fv(stoneProg.u.stones, lightsSub);
      gl.uniform4fv(stoneProg.u.home, homes);
      if (lives) gl.uniform3fv(stoneProg.u.hearth, hearths);
    }

    defaultBand[0].bottom = height;
    const bandList = bands ?? defaultBand;
    for (let bi = 0; bi < bandList.length; bi++) {
      const band = bandList[bi];
      const low = Math.max(0, tall - (band.bottom - top));
      const high = Math.min(tall, tall - (band.top - top));
      if (high <= low) continue;
      if (low > 0 || high < tall) {
        gl.enable(gl.SCISSOR_TEST);
        gl.scissor(0, Math.round(low * scale), canvas.width, Math.round((high - low) * scale));
      } else {
        gl.disable(gl.SCISSOR_TEST);
      }
      // The opening between the rims, through which everything else is seen.
      gl.enable(gl.STENCIL_TEST);
      gl.disable(gl.DEPTH_TEST);
      gl.disable(gl.BLEND);
      gl.stencilFunc(gl.ALWAYS, 1, 1);
      gl.stencilOp(gl.KEEP, gl.KEEP, gl.REPLACE);
      gl.useProgram(holeProg.made);
      gl.uniform2f(holeProg.u.eye, eye[0], eye[1]);
      gl.uniform2f(holeProg.u.origin, offset, top);
      gl.uniform2f(holeProg.u.size, width, tall);
      gl.uniform1f(holeProg.u.open, open);
      gl.bindVertexArray(walls.array);
      if (drawIsles && isleHoles) {
        // The second bit keeps the page's ground on the islands from opening.
        gl.colorMask(false, false, false, false);
        gl.stencilMask(2);
        gl.stencilFunc(gl.ALWAYS, 2, 2);
        gl.drawArrays(gl.TRIANGLES, isleHolesStart, isleHoles);
        gl.colorMask(true, true, true, true);
        gl.stencilMask(1);
        gl.stencilFunc(gl.EQUAL, 1, 2);
      }
      if (drawRows) gl.drawArrays(gl.TRIANGLES, firstRow * 6, drawRows * 6);
      gl.stencilMask(255);
      gl.stencilFunc(gl.EQUAL, 1, 1);
      gl.stencilOp(gl.KEEP, gl.KEEP, gl.KEEP);
      gl.enable(gl.DEPTH_TEST);
      gl.useProgram(rock.made);
      if (drawRows) gl.drawArrays(gl.TRIANGLES, holes + firstRow * 60, drawRows * 60);
      if (drawIsles) gl.drawArrays(gl.TRIANGLES, isleStart, isleCount);
      if (drawFloor) gl.drawArrays(gl.TRIANGLES, floorStart, floorCount);
      if (looseVerts) {
        gl.bindVertexArray(loose.array);
        gl.drawArrays(gl.TRIANGLES, 0, looseVerts);
      }
      if (hasStones) {
        gl.useProgram(stoneProg.made);
        if (drawHeap) {
          gl.bindVertexArray(heapInstBuf.array);
          gl.drawArraysInstanced(gl.TRIANGLES, 0, STONE_VERTS, heapCount);
        }
        if (insideInst || outsideInst) {
          gl.bindVertexArray(looseInstBuf.array);
          if (insideInst) gl.drawArraysInstanced(gl.TRIANGLES, 0, STONE_VERTS, insideInst);
          if (outsideInst) {
            gl.disable(gl.STENCIL_TEST);
            gl.bindBuffer(gl.ARRAY_BUFFER, looseInstBuf.buffer);
            const byteOff = insideInst * INST_STRIDE * 4;
            gl.vertexAttribPointer(3, 4, gl.FLOAT, false, INST_STRIDE * 4, byteOff);
            gl.vertexAttribPointer(4, 4, gl.FLOAT, false, INST_STRIDE * 4, byteOff + 16);
            gl.drawArraysInstanced(gl.TRIANGLES, 0, STONE_VERTS, outsideInst);
            gl.vertexAttribPointer(3, 4, gl.FLOAT, false, INST_STRIDE * 4, 0);
            gl.vertexAttribPointer(4, 4, gl.FLOAT, false, INST_STRIDE * 4, 16);
            gl.enable(gl.STENCIL_TEST);
          }
        }
      }
      if (pointCount) {
        gl.useProgram(dots.made);
        gl.uniform2f(dots.u.eye, eye[0], eye[1]);
        gl.uniform2f(dots.u.origin, offset, top);
        gl.uniform2f(dots.u.size, width, tall);
        gl.uniform1f(dots.u.scale, scale);
        gl.depthMask(false);
        gl.enable(gl.BLEND);
        gl.blendFunc(gl.ONE, gl.ONE);
        gl.bindVertexArray(lights.array);
        gl.drawArrays(gl.POINTS, 0, pointCount);
        gl.depthMask(true);
      }
    }

    const active = warmBuf.length > 0 || fades || sparks.length > 0 || crumbs.length > 0 || Math.abs(x - eye[0]) > 0.3 || (!!light && lamp < 0.98);
    if (active || (lives && !still && pit.brisk)) {
      ask();
    } else if (lives && !still) {
      // Gentle breathing or steady glow does not need 60 Hz.
      if (!idleTimer) idleTimer = window.setTimeout(() => { idleTimer = 0; ask(); }, 42);
    }
  }

  function visible(from: number, to: number) {
    const { frameTop, cover } = scene();
    const seen = scrollY - frameTop;
    if (to + 160 < seen || from - 160 > seen + innerHeight) return false;
    if (cover && from - 100 >= cover[0] && to + 100 <= cover[1]) return false;
    return true;
  }

  function ask(from?: number, to?: number) {
    if (document.hidden || asked) return;
    if (from !== undefined && to !== undefined && !visible(from, to)) return;
    if (idleTimer) {
      clearTimeout(idleTimer);
      idleTimer = 0;
    }
    asked = true;
    requestAnimationFrame(render);
  }
  addEventListener('scroll', () => ask(), { passive: true });
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      if (idleTimer) {
        clearTimeout(idleTimer);
        idleTimer = 0;
      }
    } else {
      last = 0;
      ask();
    }
  });

  return {
    pit: pit.state,
    seen(x: number, y: number): Point {
      const w = (EYE + NEAR) / EYE;
      return eye ? [eye[0] + (x - eye[0]) / w, eye[1] + (y - eye[1]) / w] : [x, y];
    },
    shape,
    ask,
    /** Whether a falling stone's light throws shadows. */
    shade(on: boolean) {
      if (on === shadows) return;
      shadows = on;
      gl.deleteProgram(rock.made);
      gl.deleteProgram(stoneProg.made);
      ({ rock, stoneProg } = compileRock());
      ask();
    },
    /** A stone came to rest, and cools. */
    rest(s: Stone) {
      if (!still) embers.set(s, performance.now());
    },
    /** The timed stone is done, and its light fades there. */
    end(x: number, y: number) {
      ended = { x, y, at: performance.now() };
    },
    /** What flies off a rock that breaks. */
    burst(s: Stone) {
      if (!visible(s.y, s.y)) return;
      const size = radius(s);
      for (let i = 0; i < 6 + s.grains! * 2.5; i++) {
        const angle = Math.random() * Math.PI * 2;
        const pace = 80 + Math.random() * 90 * Math.sqrt(s.grains!);
        sparks.push({ x: s.x + Math.cos(angle) * size * 0.7, y: s.y + Math.sin(angle) * size * 0.7, vx: Math.cos(angle) * pace, vy: Math.sin(angle) * pace + s.vy * 0.3, left: 0.2 + Math.random() * 0.45 });
      }
    },
    crumble(s: Stone, out: boolean) {
      if (!visible(s.y, s.y)) return;
      for (let i = 0; i < 3 && crumbs.length < 60; i++) {
        const flies = out && !i;
        crumbs.push({
          x: s.x + (Math.random() - 0.5) * 8,
          y: s.y + (Math.random() - 0.5) * 8,
          z: flies ? LEAPS : NEAR,
          vx: (Math.random() - 0.5) * (flies ? 260 : 60),
          vy: flies ? -260 - Math.random() * 160 : -40,
          turn: Math.random() * 6,
          spin: (Math.random() - 0.5) * 30,
          size: 2.5 + Math.random() * 2,
          left: flies ? 0.5 : 0.28,
        });
      }
    },
    /** Chips fly off where a stone hits hard. */
    chip(s: Stone, speed: number) {
      if (speed < 170 || !visible(s.y, s.y)) return;
      for (let i = 0; i < Math.min(9, speed / 90); i++) {
        const angle = Math.random() * Math.PI * 2;
        const pace = 60 + Math.random() * speed * 0.35;
        sparks.push({ x: s.x, y: s.y, vx: Math.cos(angle) * pace, vy: Math.sin(angle) * pace - 60, left: 0.15 + Math.random() * 0.3 });
      }
    },
  };
}
