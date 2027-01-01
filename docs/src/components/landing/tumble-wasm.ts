/**
 * Bridge to the freestanding Rust WebAssembly port of `tumble.ts`.
 * Loaded lazily on the first stone drop so idle visits pay zero extra bytes.
 */
import wasmUrl from './tumble.wasm?url';
import { SIZE, type Chute, type Point, type Stone, type Surface } from './tumble';

const CAP = 2048;
const MAX_PTS = 4096;
const MAX_META = 256;
const MAX_FORKS_F = 128;
const MAX_JAWS = 64;
const MAX_EVENTS = 8192;

const HOT_STRIDE = 8;
const COLD_STRIDE = 6;
const META_STRIDE = 4;
const FORKS_I_OFF = 16;
const ACT_OFF = 144;
const WORK_LEN = ACT_OFF + CAP + 1024 * 2 + CAP + 1024 * 2 + CAP + CAP + CAP;

const FL_THROWN = 1;
const FL_LEAP = 2;
const FL_STILL = 4;
const FL_COLD = 8;
const FL_DOWN = 16;
const SURFS: Surface[] = ['left', 'right', 'floor', 'stone'];

interface WasmExports {
  memory: WebAssembly.Memory;
  alloc(len: number, align: number): number;
  tumble_step(
    seconds: number,
    ptsPtr: number,
    ptsLen: number,
    metaPtr: number,
    metaLen: number,
    forksFPtr: number,
    forksFLen: number,
    jawsPtr: number,
    jawsLen: number,
    lyingPtr: number,
    lyingLen: number,
    hotPtr: number,
    hotLen: number,
    coldPtr: number,
    coldLen: number,
    metaSPtr: number,
    metaSLen: number,
    workPtr: number,
    workLen: number,
    evsPtr: number,
    evsLen: number,
    cap: number,
  ): number;
}

export type WasmTumbleRunner = (
  falling: Stone[],
  lying: Stone[],
  chute: Chute,
  seconds: number,
  knock: (stone: Stone, speed: number, on: Surface) => void,
  rest: (stone: Stone) => void,
  broke: (rock: Stone) => void,
) => boolean;

async function instantiate(): Promise<WebAssembly.Instance> {
  const resp = await fetch(wasmUrl);
  if (typeof WebAssembly.instantiateStreaming === 'function') {
    try {
      return (await WebAssembly.instantiateStreaming(resp.clone(), {})).instance;
    } catch {
      // Fallback if a dev proxy omits the application/wasm content type.
    }
  }
  const bytes = await resp.arrayBuffer();
  return (await WebAssembly.instantiate(bytes, {})).instance;
}

export async function initTumbleWasm(): Promise<WasmTumbleRunner> {
  const instance = await instantiate();
  const ex = instance.exports as unknown as WasmExports;

  const alloc = (bytes: number, align = 8) => {
    const p = ex.alloc(bytes, align) >>> 0;
    if (!p) throw new Error('tumble.wasm alloc failed');
    return p;
  };

  const pPts = alloc(MAX_PTS * 16, 8);
  const pMeta = alloc(MAX_META * 4, 4);
  const pForksF = alloc(MAX_FORKS_F * 8, 8);
  const pJaws = alloc(MAX_JAWS * 64, 8);
  const pLying = alloc(CAP * 16, 8);
  const pHot = alloc(CAP * HOT_STRIDE * 8, 8);
  const pCold = alloc(CAP * COLD_STRIDE * 8, 8);
  const pMetaS = alloc(CAP * META_STRIDE * 4, 4);
  const pWork = alloc(WORK_LEN * 4, 4);
  const pEvs = alloc(MAX_EVENTS * 48, 8);

  let memBuf = ex.memory.buffer;
  let vPts!: Float64Array;
  let vMeta!: Int32Array;
  let vForksF!: Float64Array;
  let vJaws!: Float64Array;
  let vLying!: Float64Array;
  let vHot!: Float64Array;
  let vCold!: Float64Array;
  let vMetaS!: Int32Array;
  let vWork!: Int32Array;
  let vEvF!: Float64Array;
  let vEvI!: Int32Array;

  const refresh = () => {
    memBuf = ex.memory.buffer;
    vPts = new Float64Array(memBuf, pPts, MAX_PTS * 2);
    vMeta = new Int32Array(memBuf, pMeta, MAX_META);
    vForksF = new Float64Array(memBuf, pForksF, MAX_FORKS_F);
    vJaws = new Float64Array(memBuf, pJaws, MAX_JAWS * 8);
    vLying = new Float64Array(memBuf, pLying, CAP * 2);
    vHot = new Float64Array(memBuf, pHot, CAP * HOT_STRIDE);
    vCold = new Float64Array(memBuf, pCold, CAP * COLD_STRIDE);
    vMetaS = new Int32Array(memBuf, pMetaS, CAP * META_STRIDE);
    vWork = new Int32Array(memBuf, pWork, WORK_LEN);
    vEvF = new Float64Array(memBuf, pEvs, MAX_EVENTS * 6);
    vEvI = new Int32Array(memBuf, pEvs, MAX_EVENTS * 12);
  };
  refresh();
  vWork.fill(0);
  vWork[7] = (Math.random() * 0xffffffff) | 0;
  vWork[8] = (Math.random() * 0xffffffff) | 0;

  let cachedChute: Chute | null = null;
  let chuteFits = false;
  let ptsCount = 0;
  let metaLen = 0;
  let forksFLen = 0;

  function syncChute(chute: Chute): boolean {
    if (chute === cachedChute) return chuteFits;
    cachedChute = chute;
    let totalPts = chute.left.length + chute.right.length + chute.floor.length;
    for (let i = 0; i < chute.islands.length; i++) {
      totalPts += chute.islands[i].left.length + chute.islands[i].right.length;
    }
    const needMeta = 8 + chute.islands.length * 4;
    let needForksF = 0;
    let needForksI = 0;
    for (let i = 0; i < chute.forks.length; i++) {
      const m = chute.forks[i].mouths.length;
      needForksF += 2 + m;
      needForksI += 2 + m;
    }
    if (totalPts > MAX_PTS || needMeta > MAX_META || needForksF > MAX_FORKS_F || needForksI > ACT_OFF - FORKS_I_OFF) {
      chuteFits = false;
      return false;
    }
    let off = 0;
    const put = (line: Point[]) => {
      const start = off;
      for (let i = 0; i < line.length; i++) {
        vPts[off * 2] = line[i][0];
        vPts[off * 2 + 1] = line[i][1];
        off++;
      }
      return [start, line.length] as const;
    };
    const [lo, ll] = put(chute.left);
    const [ro, rl] = put(chute.right);
    const [fo, fl] = put(chute.floor);
    vMeta[0] = lo;
    vMeta[1] = ll;
    vMeta[2] = ro;
    vMeta[3] = rl;
    vMeta[4] = fo;
    vMeta[5] = fl;
    vMeta[6] = chute.islands.length;
    vMeta[7] = chute.forks.length;
    let m = 8;
    for (let i = 0; i < chute.islands.length; i++) {
      const [ilo, ill] = put(chute.islands[i].left);
      const [iro, irl] = put(chute.islands[i].right);
      vMeta[m++] = ilo;
      vMeta[m++] = ill;
      vMeta[m++] = iro;
      vMeta[m++] = irl;
    }
    ptsCount = off;
    metaLen = m;
    let ff = 0;
    let fi = FORKS_I_OFF;
    for (let i = 0; i < chute.forks.length; i++) {
      const f = chute.forks[i];
      vWork[fi++] = ff;
      vWork[fi++] = f.mouths.length;
      vForksF[ff++] = f.top;
      vForksF[ff++] = f.bottom;
      for (let k = 0; k < f.mouths.length; k++) {
        vForksF[ff++] = f.mouths[k];
        vWork[fi++] = f.taken[k];
      }
    }
    forksFLen = ff;
    chuteFits = true;
    return true;
  }

  const slotMap: Stone[] = new Array(CAP);

  return function runTumbleWasm(falling, lying, chute, seconds, knock, rest, broke) {
    if (ex.memory.buffer !== memBuf) refresh();
    const jaws = chute.jaws;
    const nJaws = jaws ? jaws.length : 0;
    const nLying = lying.length;
    const nFall = falling.length;
    // Account for potential shattering of multi-grain rocks into individual pebbles.
    let maxSlots = nFall;
    for (let i = 0; i < nFall; i++) {
      const g = falling[i].grains ?? 1;
      if (g > 1) maxSlots += g * 2;
    }
    if (maxSlots > CAP || nLying + nFall > CAP || nJaws > MAX_JAWS || !syncChute(chute)) {
      return false;
    }

    if (chute.forks.length) {
      let fi = FORKS_I_OFF;
      for (let i = 0; i < chute.forks.length; i++) {
        fi += 2;
        const t = chute.forks[i].taken;
        for (let k = 0; k < t.length; k++) vWork[fi++] = t[k];
      }
    }

    for (let i = 0; i < nJaws; i++) {
      const j = jaws![i];
      const o = i * 8;
      vJaws[o] = j.a[0];
      vJaws[o + 1] = j.a[1];
      vJaws[o + 2] = j.b[0];
      vJaws[o + 3] = j.b[1];
      vJaws[o + 4] = j.va[0];
      vJaws[o + 5] = j.va[1];
      vJaws[o + 6] = j.vb[0];
      vJaws[o + 7] = j.vb[1];
    }

    for (let i = 0; i < nLying; i++) {
      vLying[i * 2] = lying[i].x;
      vLying[i * 2 + 1] = lying[i].y;
    }

    for (let i = 0; i < nFall; i++) {
      const s = falling[i];
      slotMap[i] = s;
      vWork[ACT_OFF + i] = i;
      const hf = i * HOT_STRIDE;
      const cf = i * COLD_STRIDE;
      const mi = i * META_STRIDE;
      const g = s.grains ?? 1;
      vHot[hf] = s.x;
      vHot[hf + 1] = s.y;
      vHot[hf + 2] = s.vx;
      vHot[hf + 3] = s.vy;
      vHot[hf + 4] = s.turn;
      vHot[hf + 5] = s.spin;
      vHot[hf + 6] = g === 1 ? SIZE : SIZE * Math.sqrt(g);
      vHot[hf + 7] = 0;
      vCold[cf] = s.age ?? 0;
      vCold[cf + 1] = s.leap ?? 0;
      if (s.still) {
        vCold[cf + 2] = s.still.x;
        vCold[cf + 3] = s.still.y;
        vCold[cf + 4] = s.still.since;
      }
      vCold[cf + 5] = s.voice ?? 0.5;
      vMetaS[mi] = g;
      vMetaS[mi + 1] = s.pick ?? -1;
      vMetaS[mi + 2] =
        (s.thrown ? FL_THROWN : 0) |
        (s.leap !== undefined ? FL_LEAP : 0) |
        (s.still ? FL_STILL : 0) |
        (s.cold ? FL_COLD : 0) |
        (s.down ? FL_DOWN : 0);
      vMetaS[mi + 3] = i;
    }

    vWork[0] = nFall;
    vWork[1] = nFall;
    vWork[2] = nLying;
    vWork[3] = nJaws;
    vWork[4] = 0;

    const nEvents = ex.tumble_step(
      seconds,
      pPts,
      ptsCount,
      pMeta,
      metaLen,
      pForksF,
      forksFLen,
      pJaws,
      nJaws,
      pLying,
      CAP,
      pHot,
      CAP,
      pCold,
      CAP,
      pMetaS,
      CAP,
      pWork,
      WORK_LEN,
      pEvs,
      MAX_EVENTS,
      CAP,
    );

    if (ex.memory.buffer !== memBuf) refresh();

    if (chute.forks.length) {
      let fi = FORKS_I_OFF;
      for (let i = 0; i < chute.forks.length; i++) {
        fi += 2;
        const t = chute.forks[i].taken;
        for (let k = 0; k < t.length; k++) t[k] = vWork[fi++];
      }
    }

    for (let e = 0; e < nEvents; e++) {
      const fb = e * 6;
      const ib = e * 12 + 8;
      const kind = vEvI[ib];
      const slot = vEvI[ib + 1];
      if (kind === 3) {
        const rock = slotMap[slot];
        rock.x = vEvF[fb];
        rock.y = vEvF[fb + 1];
        rock.vx = vEvF[fb + 2];
        rock.vy = vEvF[fb + 3];
        const firstChild = vEvI[ib + 2];
        const count = vEvI[ib + 3];
        for (let c = 0; c < count; c++) {
          const cs = firstChild + c;
          const ch = cs * HOT_STRIDE;
          const cc = cs * COLD_STRIDE;
          const cm = cs * META_STRIDE;
          slotMap[cs] = {
            ...rock,
            x: vHot[ch],
            y: vHot[ch + 1],
            vx: vHot[ch + 2],
            vy: vHot[ch + 3],
            turn: vHot[ch + 4],
            spin: vHot[ch + 5],
            grains: vMetaS[cm],
            age: vCold[cc],
            still: undefined,
            pick: undefined,
            thrown: false,
            leap: undefined,
            voice: vCold[cc + 5],
          };
        }
        broke(rock);
      } else if (kind === 1) {
        const s = slotMap[slot];
        s.x = vEvF[fb + 1];
        s.y = vEvF[fb + 2];
        knock(s, vEvF[fb], SURFS[vEvI[ib + 2]]);
      } else if (kind === 2) {
        const s = slotMap[slot];
        const h = slot * HOT_STRIDE;
        s.x = vHot[h];
        s.y = vHot[h + 1];
        s.vx = vHot[h + 2];
        s.vy = vHot[h + 3];
        s.turn = vHot[h + 4];
        s.spin = vHot[h + 5];
        s.slide = vHot[h + 7];
        rest(s);
      }
    }

    const nOut = vWork[0];
    falling.length = nOut;
    for (let i = 0; i < nOut; i++) {
      const slot = vWork[ACT_OFF + i];
      const s = slotMap[slot];
      const h = slot * HOT_STRIDE;
      const c = slot * COLD_STRIDE;
      const m = slot * META_STRIDE;
      s.x = vHot[h];
      s.y = vHot[h + 1];
      s.vx = vHot[h + 2];
      s.vy = vHot[h + 3];
      s.turn = vHot[h + 4];
      s.spin = vHot[h + 5];
      s.slide = vHot[h + 7];
      s.age = vCold[c];
      const fl = vMetaS[m + 2];
      s.thrown = (fl & FL_THROWN) !== 0;
      if ((fl & FL_LEAP) === 0) s.leap = undefined;
      const p = vMetaS[m + 1];
      s.pick = p >= 0 ? p : undefined;
      if ((fl & FL_STILL) !== 0) {
        if (!s.still) s.still = { x: vCold[c + 2], y: vCold[c + 3], since: vCold[c + 4] };
        else {
          s.still.x = vCold[c + 2];
          s.still.y = vCold[c + 3];
          s.still.since = vCold[c + 4];
        }
      }
      falling[i] = s;
    }

    return true;
  };
}
