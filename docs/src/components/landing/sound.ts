/**
 * The sounds of the stones, made as they are heard. A kit makes the knock of
 * one hit. The space around it is the same for all: where it is from left to
 * right, how far away, and an echo that comes later and darker from the deep.
 */
import type { Surface } from './tumble';

export interface Knock {
  /** How hard, from 0 to 1. */
  force: number;
  /** How far down the page, from 0 to 1. */
  depth: number;
  /** How many screens away from the one in view. */
  away?: number;
  /** From -1 on the left to 1 on the right. */
  side?: number;
  /** The stone's own sound, from 0 to 1. */
  voice?: number;
  /** Its size, in pebbles. */
  grains?: number;
  on?: Surface;
}
interface Hit extends Required<Knock> { context: AudioContext; out: AudioNode; now: number }
interface Kit {
  name: string;
  /** Seconds of echo, the highest pitch it returns, and how much of it there is. */
  echo: { length: number; dull: number; amount: number };
  volume: number;
  /** How loud a stone is that slides, for kits in which it is heard. */
  scrape?: number;
  play(hit: Hit): void;
}

const vary = (by: number) => 1 - by / 2 + Math.random() * by;

/** A bigger stone sounds lower, and longer. */
const tune = (grains: number) => grains ** -0.42;

function click({ context, out, now, grains }: Hit, pitch: number, length: number, level: number, q = 0.9, wait = 0) {
  now += wait;
  const source = context.createBufferSource();
  source.buffer = noise;
  const band = context.createBiquadFilter();
  band.type = 'bandpass';
  band.frequency.value = pitch * tune(grains);
  band.Q.value = q;
  const gain = context.createGain();
  gain.gain.setValueAtTime(level, now);
  gain.gain.exponentialRampToValueAtTime(0.001, now + length);
  source.connect(band).connect(gain).connect(out);
  source.start(now, Math.random() * 0.4, length + 0.01);
}

function tone({ context, out, now, grains }: Hit, pitch: number, length: number, level: number, to = pitch) {
  pitch *= tune(grains);
  to *= tune(grains);
  length /= tune(grains);
  const source = context.createOscillator();
  source.frequency.setValueAtTime(pitch, now);
  if (to !== pitch) source.frequency.exponentialRampToValueAtTime(to, now + length);
  const gain = context.createGain();
  gain.gain.setValueAtTime(0.0001, now);
  gain.gain.linearRampToValueAtTime(level, now + 0.002);
  gain.gain.exponentialRampToValueAtTime(0.0005, now + length);
  source.connect(gain).connect(out);
  source.start(now);
  source.stop(now + length);
}

// Five notes that sound well in any order.
const SCALE = [0, 3, 5, 7, 10];

/** Chips and sand that come loose and trickle after a hard hit. */
function grit(hit: Hit, amount: number, pitch: number) {
  const grains = Math.round(amount * hit.force * 9);
  for (let i = 0; i < grains; i++) {
    const wait = 0.02 + Math.random() ** 1.7 * 0.34;
    click(hit, pitch * vary(1), 0.004 + Math.random() * 0.008, (0.3 * Math.random() + 0.08) * (1 - wait * 2), 2.2, wait);
  }
}

const PICKED = {
  rock: {
    name: 'Rock',
    echo: { length: 3.4, dull: 3400, amount: 1.15 },
    volume: 1.15,
    scrape: 0.5,
    play(hit) {
      const { force, voice, on } = hit;
      // The grey wall is heavy and dull, the green one harder and brighter.
      const hard = { left: 0.82, right: 1.22, floor: 0.62, stone: 1.5 }[on];
      const pitch = (430 + voice * 330) * hard;
      // A harder hit is a shorter touch, which wakes the higher tones.
      const bright = 0.25 + force * 0.75;
      [1, 1.47, 2.09, 2.94, 4.23, 5.87].forEach((ratio, i) =>
        tone(hit, pitch * ratio * vary(0.03), (0.055 + voice * 0.02) / (1 + i * 0.45), ((0.5 * bright ** (i * 0.55)) / (1 + i * 0.5)) * vary(0.9)),
      );
      click(hit, 1100 * hard + force * 2600, 0.012 + (1 - force) * 0.012, 0.9, 0.7);
      // The wall itself gives a little.
      if (on !== 'stone') tone(hit, (on === 'floor' ? 92 : 128) * vary(0.2), 0.11, force * 0.85, 62);
      // A corner seldom touches only once.
      if (Math.random() < 0.6) click(hit, 2400 * hard * vary(0.4), 0.006, 0.35, 1.2, 0.012 + Math.random() * 0.022);
      grit(hit, 1, 3800);
    },
  },
} satisfies Record<string, Kit>;

/** Others to compare it with in the panel of the dev server. */
const OTHERS = {
  pebble: {
    name: 'Pebble',
    echo: { length: 2.8, dull: 3000, amount: 1 },
    volume: 1.9,
    scrape: 0.22,
    play(hit) {
      const { force, voice, on } = hit;
      const pitch = (690 + voice * 260) * { left: 0.93, right: 1.1, floor: 0.84, stone: 1.24 }[on];
      const bright = 0.4 + force * 0.6;
      [1, 1.83, 2.71, 4.1].forEach((ratio, i) =>
        tone(hit, pitch * ratio * vary(0.02), (0.06 + voice * 0.03) / (1 + i * 0.6), ((0.42 * bright ** i) / (1 + i)) * vary(0.6)),
      );
      click(hit, 1500 + force * 2400, 0.014 + (1 - force) * 0.01, 0.9);
      // A light stone chatters: it touches again before it is off.
      for (let i = 0, wait = 0; i < 2 && Math.random() < 0.55; i++) {
        wait += 0.014 + Math.random() * 0.03;
        click(hit, 2600 * vary(0.5), 0.007, 0.4 / (i + 1), 1.4, wait);
      }
      grit(hit, 0.35, 5200);
    },
  },
  boulder: {
    name: 'Boulder',
    echo: { length: 4.2, dull: 900, amount: 1.5 },
    volume: 0.85,
    scrape: 0.35,
    play(hit) {
      const pitch = (165 - hit.depth * 45) * (0.75 + hit.voice * 0.4) * vary(0.1);
      tone(hit, pitch * 1.6, 0.2, 0.9, pitch * 0.7);
      tone(hit, pitch * 3.1, 0.07, 0.25);
      click(hit, 420 + hit.force * 500, 0.05, 1.3, 0.6);
      click(hit, 2300, 0.012, 0.25 * hit.force);
      grit(hit, 1.2, 1500);
    },
  },
  crystal: {
    name: 'Crystal',
    echo: { length: 3.6, dull: 7000, amount: 0.9 },
    volume: 1.0,
    play(hit) {
      const pitch = 1500 * (0.75 + hit.voice * 0.6) * (hit.on === 'right' ? 1.26 : 1) * vary(0.02);
      [1, 2.32, 3.86, 5.51].forEach((ratio, i) => tone(hit, pitch * ratio, 0.6 / (1 + i * 0.8), 0.4 / (1 + i * 1.2)));
      click(hit, 7000, 0.008, 0.5);
    },
  },
  kalimba: {
    name: 'Kalimba',
    echo: { length: 3, dull: 3200, amount: 0.8 },
    volume: 0.85,
    play(hit) {
      // The tune goes down as the stone does.
      const step = Math.max(0, Math.round((1 - hit.depth) * 13 + (Math.random() - 0.5) * 3));
      const pitch = 146.8 * 2 ** ((SCALE[step % 5] + 12 * Math.floor(step / 5)) / 12);
      tone(hit, pitch, 0.55, 0.6);
      tone(hit, pitch * 2, 0.22, 0.14);
      tone(hit, pitch * 5.4, 0.05, 0.16);
      click(hit, 1800, 0.01, 0.25);
    },
  },
  drip: {
    name: 'Drip',
    echo: { length: 4.5, dull: 4200, amount: 1.5 },
    volume: 1.5,
    play(hit) {
      const pitch = (620 - hit.depth * 220) * vary(0.7);
      tone(hit, pitch, 0.09, 0.7, pitch * 2.3);
      tone(hit, pitch * 2.1, 0.03, 0.2, pitch * 3.4);
    },
  },
  original: {
    name: 'First pebble',
    echo: { length: 2.6, dull: 2400, amount: 1 },
    volume: 1.7,
    play(hit) {
      click(hit, 1500 + hit.force * 2200 + Math.random() * 500, 0.022, 1);
      const pitch = 780 * vary(0.35);
      [1, 1.83, 2.71, 4.1].forEach((ratio, i) => tone(hit, pitch * ratio, 0.07 / (1 + i * 0.6), 0.42 / (1 + i)));
    },
  },
} satisfies Record<string, Kit>;
type Kits = typeof PICKED & typeof OTHERS;
export const KITS = (import.meta.env.DEV ? { ...PICKED, ...OTHERS } : PICKED) as Kits;
export type Sound = keyof typeof KITS;

let audio: { context: AudioContext; near: GainNode; echoes: Record<string, ConvolverNode>; rub: { level: GainNode; band: BiquadFilterNode; side: StereoPannerNode }; growl?: { low: BiquadFilterNode; gain: GainNode } } | undefined;
let noise: AudioBuffer;
let last = { at: 0, force: 0 };
let kit: Sound = 'rock';

export const choose = (sound: Sound) => (kit = sound);

/**
 * The echo of a chasm: the first returns come from one wall and then the other,
 * and what follows gets denser and loses its high tones, as they do in air.
 */
function chasm(context: AudioContext, length: number) {
  const rate = context.sampleRate;
  const total = Math.floor(rate * length);
  const made = context.createBuffer(2, total, rate);
  const returns = [0.041, 0.067, 0.113, 0.171, 0.262, 0.389, 0.547];
  const invRate = 1 / rate;
  const decayPass = Math.exp(-4.6 / (length * rate));
  const decayAmp = Math.exp(-6.8 / (length * rate));
  const rampEnd = Math.min(total, Math.ceil(rate / 9));
  for (let side = 0; side < 2; side++) {
    const data = made.getChannelData(side);
    let soft = 0;
    let ePass = 1;
    let eAmp = 1;
    for (let i = 0; i < total; i++) {
      const pass = 0.06 + 0.7 * ePass;
      soft += pass * (Math.random() * 2 - 1 - soft);
      const ramp = i < rampEnd ? i * invRate * 9 : 1;
      data[i] = (soft * 0.2 * ramp * eAmp) / Math.sqrt(pass);
      ePass *= decayPass;
      eAmp *= decayAmp;
    }
    for (let n = 0; n < returns.length; n++) {
      const at = returns[n];
      const start = Math.floor((at + (n % 2 === side ? 0 : 0.011)) * rate);
      const level = (0.72 ** n * (n % 2 === side ? 0.9 : 0.35)) / (1 + n * 0.6);
      const count = rate * 0.003 * (1 + n);
      for (let i = 0; i < count; i++) data[start + i] += (Math.random() * 2 - 1) * level;
    }
  }
  return made;
}

/** Browsers allow sound only after a click, so each click that makes some calls this. */
export function wake() {
  if (!audio) {
    const context = new AudioContext();
    noise = context.createBuffer(1, context.sampleRate, context.sampleRate);
    const ch = noise.getChannelData(0);
    for (let i = 0; i < ch.length; i++) ch[i] = Math.random() * 2 - 1;
    const near = context.createGain();
    const limit = context.createDynamicsCompressor();
    limit.threshold.value = -14;
    limit.ratio.value = 6;
    limit.attack.value = 0.002;
    limit.release.value = 0.12;
    // The first moment of a crack is over before the limiter acts.
    const spare = context.createGain();
    spare.gain.value = 0.78;
    near.connect(limit).connect(spare).connect(context.destination);

    const source = context.createBufferSource();
    source.buffer = noise;
    source.loop = true;
    const band = context.createBiquadFilter();
    band.type = 'bandpass';
    band.Q.value = 0.8;
    const level = context.createGain();
    level.gain.value = 0;
    const side = context.createStereoPanner();
    source.connect(band).connect(level).connect(side).connect(near);
    source.start();
    audio = { context, near, echoes: {}, rub: { level, band, side } };
  }
  const { context, near, echoes } = audio;
  if (!echoes[kit]) {
    const { length, dull } = KITS[kit].echo;
    const echo = (echoes[kit] = context.createConvolver());
    echo.buffer = chasm(context, length);
    const filter = context.createBiquadFilter();
    filter.type = 'lowpass';
    filter.frequency.value = dull;
    echo.connect(filter).connect(near);
  }
  void context.resume();
}

const nearness = (away: number) => 1 / (1 + away * 0.5);

export function canKnock(force: number) {
  if (!audio) return false;
  const dt = audio.context.currentTime - last.at;
  return dt >= 0.028 && (dt >= 0.07 || force >= last.force * 0.6);
}

export function knock(what: Knock) {
  if (!audio) return;
  const { context } = audio;
  const { force } = what;
  const now = context.currentTime;
  // The corners of one stone hit within moments. The ear takes the hardest.
  if (now - last.at < 0.028 || (now - last.at < 0.07 && force < last.force * 0.6)) return;
  last = { at: now, force };
  sound(what, (KITS[kit] as Kit).play);
}

/** A rock that breaks: the snap, the weight behind it and what trickles off. */
export function crack(what: Knock) {
  sound(what, (hit) => {
    const { force } = hit;
    click(hit, 2600, 0.03, 1.5, 0.5);
    click(hit, 900, 0.09, 1.3, 0.6, 0.004);
    for (let i = 0; i < 4; i++) click(hit, 3400 * vary(0.9), 0.01, 0.8 * vary(0.8), 1.6, 0.01 + Math.random() * 0.07);
    tone(hit, 150, 0.2 + force * 0.12, 0.5 + force * 0.8, 58);
    grit({ ...hit, force: 0.5 + force }, 2, 5200);
    (KITS[kit] as Kit).play(hit);
  });
}

/** What is heard from the pit when someone there wakes, hides or turns on the light. */
export function call(what: 'peek' | 'duck' | 'switch' | 'press' | 'release' | 'bite' | 'gulp' | 'stamp' | 'burp' | 'puff' | 'hic', stones = 1) {
  sound({ force: 0.5, depth: 0.7, voice: 0.5 }, (hit) => {
    if (what === 'switch') {
      click(hit, 3200, 0.006, 0.9, 2);
      click(hit, 2100, 0.008, 0.7, 2, 0.05);
    } else if (what === 'press') {
      // A heavy hand on a small switch.
      click(hit, 2300, 0.007, 1, 1.6);
      click(hit, 640, 0.03, 0.9, 0.8, 0.003);
      tone(hit, 165, 0.1, 0.9, 62);
    } else if (what === 'release') {
      click(hit, 3300, 0.005, 0.7, 2);
      tone(hit, 340, 0.035, 0.22, 460);
    } else if (what === 'peek') {
      tone(hit, 520, 0.12, 0.3, 700);
      tone({ ...hit, now: hit.now + 0.17 }, 640, 0.2, 0.32, 980);
    } else if (what === 'bite') {
      // Teeth on teeth, the weight behind them, and what breaks in between.
      click(hit, 2400, 0.012, 0.7, 1.4);
      tone(hit, 120 * vary(0.15), 0.09, Math.min(1, 0.5 + stones * 0.03), 55);
      for (let i = 0; i < Math.min(7, 2 + stones); i++) click(hit, 1550 * vary(0.8), 0.014, 0.9 * vary(0.6), 1.2, 0.006 + Math.random() * 0.085);
      grit(hit, 0.8, 3000);
    } else if (what === 'gulp') {
      tone(hit, 190, 0.13, 0.8, 80);
    } else if (what === 'stamp') {
      tone(hit, 95, 0.14, 1, 48);
      click(hit, 520, 0.03, 0.9, 0.7);
      grit(hit, Math.min(1.5, 0.4 + stones * 0.15), 2400);
    } else if (what === 'burp') {
      for (let i = 0; i < 9; i++) tone({ ...hit, now: hit.now + i * 0.034 }, (118 - i * 5) * vary(0.1), 0.06, 0.9, 74);
    } else if (what === 'puff') {
      // Air that gets out, and nothing behind it.
      click(hit, 900, 0.07, 0.9, 0.7);
      click(hit, 480, 0.11, 0.6, 0.6, 0.03);
      tone(hit, 210, 0.09, 0.4, 120);
    } else if (what === 'hic') {
      for (let i = 0; i < 3; i++) tone({ ...hit, now: hit.now + i * 0.04 }, (205 + i * 22) * vary(0.06), 0.05, 0.55, 130);
    } else tone(hit, 760, 0.11, 0.35, 300);
  });
}

/** Plays a hit where it is, with the echo of the chasm. */
function sound({ force, depth, away = 0, side = 0, voice = 0.5, grains = 1, on = 'left' }: Knock, play: (hit: Hit) => void) {
  if (!audio?.echoes[kit]) return;
  const { context, near, echoes } = audio;
  const now = context.currentTime;
  const { volume, echo } = KITS[kit] as Kit;
  const out = context.createGain();
  out.gain.value = volume * (0.05 + 0.6 * force ** 1.5) * nearness(away);
  const far = context.createBiquadFilter();
  far.type = 'lowpass';
  far.frequency.value = 12000 / (1 + away * 1.6);
  const place = context.createStereoPanner();
  place.pan.value = Math.max(-1, Math.min(1, side * 0.6 + { left: -0.18, right: 0.18, floor: 0, stone: 0 }[on]));
  const dry = context.createGain();
  dry.gain.value = 1 - depth * 0.5;
  const wet = context.createGain();
  wet.gain.value = (0.14 + depth * 0.6) * echo.amount;
  const late = context.createDelay(0.3);
  late.delayTime.value = depth * 0.11;
  out.connect(far).connect(place);
  place.connect(dry).connect(near);
  place.connect(wet).connect(late).connect(echoes[kit]);
  play({ context, out, now, force, depth, away, side, voice, grains, on });
  // Lets the finished knock be collected.
  setTimeout(() => {
    out.disconnect();
    late.disconnect();
  }, 1500);
}

/** The rumble of a rock that grows, from 0 for none to 1. */
export function rumble(level: number) {
  if (!audio) return;
  const { context, near } = audio;
  if (!audio.growl) {
    const source = context.createBufferSource();
    source.buffer = noise;
    source.loop = true;
    source.playbackRate.value = 0.5;
    const low = context.createBiquadFilter();
    low.type = 'lowpass';
    low.Q.value = 5;
    const gain = context.createGain();
    gain.gain.value = 0;
    source.connect(low).connect(gain).connect(near);
    source.start();
    audio.growl = { low, gain };
  }
  const now = context.currentTime;
  audio.growl.gain.gain.setTargetAtTime(level * 0.5, now, level ? 0.05 : 0.03);
  audio.growl.low.frequency.setTargetAtTime(70 + level * 170, now, 0.05);
}

/** The rub of a stone that slides, for as long as it does. `pace` is from 0 to 1. */
export function scrape(pace: number, away: number, side: number) {
  if (!audio) return;
  const { context, rub } = audio;
  const now = context.currentTime;
  const level = ((KITS[kit] as Kit).scrape ?? 0) * pace ** 1.3 * 0.22 * nearness(away);
  rub.level.gain.setTargetAtTime(level, now, level ? 0.012 : 0.045);
  rub.band.frequency.setTargetAtTime((900 + pace * 2600) / (1 + away * 0.5), now, 0.03);
  rub.side.pan.setTargetAtTime(side * 0.6, now, 0.03);
}
