export type Point = [number, number];

/** From dark to light, as the half of the creature that the arm belongs to. */
const TONES = { left: ['#3f5362', '#71899a', '#93abb9', '#c3d3dc'], right: ['#0a6343', '#1a9c6b', '#34c08a', '#86ecc6'] };

const line = (points: Point[]) => `M${points.map((p) => p.map((v) => v.toFixed(1)).join(' ')).join('L')}Z`;

/** A cut stone: facets from its outline to a peak, lighter the more they face up. */
function gem(points: Point[], peak: Point, tones: string[]) {
  // A thin dark rim keeps it apart from what it passes over.
  let out = `<path d="${line(points)}" fill="${tones[1]}" stroke="#0b0e11" stroke-opacity=".55" stroke-width="1.6" stroke-linejoin="round"/>`;
  points.forEach((p, i) => {
    const q = points[(i + 1) % points.length];
    // Square to the edge, and away from the peak.
    let [x, y] = [q[1] - p[1], p[0] - q[0]];
    if (x * (p[0] - peak[0]) + y * (p[1] - peak[1]) < 0) [x, y] = [-x, -y];
    const up = (-y - x * 0.35) / (Math.hypot(x, y) || 1);
    const color = tones[Math.max(0, Math.min(3, Math.floor((up + 1) * 2)))];
    out += `<path d="${line([p, q, peak])}" fill="${color}" stroke="${color}" stroke-width=".3"/>`;
  });
  return out;
}

/** Places points given ahead of a spot and beside it. */
const placed = ([x, y]: Point, angle: number) => {
  const [cos, sin] = [Math.cos(angle), Math.sin(angle)];
  return ([a, b]: Point): Point => [x + a * cos - b * sin, y + a * sin + b * cos];
};

/** How long the upper arm and the forearm are, unless they have to stretch. */
const BONE = 33;

/** Where the elbow is: out to the side when the hand is up, below when it is beside. */
function elbow(from: Point, to: Point, side: 1 | -1, out: number): Point {
  const [x, y] = [to[0] - from[0], to[1] - from[1]];
  const far = Math.hypot(x, y) || 1;
  const bone = Math.max(far * 0.53, BONE * Math.min(1, out * 2));
  const bend = (Math.sqrt(bone * bone - (far * far) / 4) / far) * side;
  return [from[0] + x / 2 - y * bend, from[1] + y / 2 + x * bend];
}

/** One long crystal between two joints, thickest near the first. */
function bone(from: Point, to: Point, wide: number, tones: string[]) {
  const long = Math.hypot(to[0] - from[0], to[1] - from[1]);
  const place = placed(from, Math.atan2(to[1] - from[1], to[0] - from[0]));
  const shape: Point[] = [[-3, -wide * 0.45], [long * 0.24, -wide], [long * 0.8, -wide * 0.72], [long + 3, -wide * 0.3], [long + 2, wide * 0.45], [long * 0.62, wide * 0.8], [long * 0.12, wide * 0.8]];
  return gem(shape.map(place), place([long * 0.34, -wide * 0.1]), tones);
}

/**
 * An arm of two crystals from the shoulder `from` to a hand at `spot`. The hand
 * points along `angle`, and its fingers fold over the palm as `grip` goes from
 * 0 to 1. `out` is how far the arm is out. `front` is what closes over the
 * thing it holds.
 */
export function arm(from: Point, spot: Point, angle: number, side: 1 | -1, grip: number, out: number) {
  const size = 1.2 * Math.min(1, out * 4);
  const tones = TONES[side < 0 ? 'left' : 'right'];
  const turned = placed(spot, angle);
  const place = ([x, y]: Point) => turned([x * size, y * size]);
  /** One blunt stone, from its root to `long` ahead of it. */
  const finger = (root: Point, turn: number, long: number, wide: number) => {
    const own = placed(root, turn);
    const shape: Point[] = [[0, -wide * 0.8], [long * 0.55, -wide], [long - 1, -wide * 0.6], [long, wide * 0.35], [long * 0.6, wide], [0, wide * 0.8]];
    return gem(shape.map(own).map(place), place(own([long * 0.6, -wide * 0.15])), tones);
  };
  const palm = ([[-8, -4], [-5, -7.5], [3, -8], [6, -4], [6, 4], [3, 8], [-5, 7.5], [-8, 4]] as Point[]).map(place);
  const open = 1 - grip;
  const fingers = [-1, 0, 1].map((n) => finger([4.5 * open - 1.5, n * 5.2], n * 0.32 * open, (n ? 11 : 12.5) - 3.5 * grip, 2.7));
  // The thumb is on the side of the creature, and lies across the closed fist.
  const thumb = finger([-4 - grip, -side * 7], side * (-0.95 + grip * 1.9), 10, 2.6);
  const joint = elbow(from, spot, side, out);
  const limbs = bone(from, joint, 7.5 * size, tones) + bone(joint, spot, 6 * size, tones);
  return { back: limbs + gem(palm, place([-1, -1]), tones), front: fingers.join('') + thumb };
}
