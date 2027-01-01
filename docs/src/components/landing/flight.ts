/**
 * How the creature flies up the chasm: a round body with a rocket behind it,
 * between the same walls that the stones hit. It sees the bends coming and
 * steers for the straightest way through, but has the momentum to miss it.
 */
import { across, type Chute, type Surface } from './tumble';

export interface Body { x: number; y: number; vx: number; vy: number }

/** What it pushes up, in its own weights, and how hard it pushes, where 1 is as usual. */
export interface Load { mass: number; thrust: number }

/** For every `GRID` pixels down from `top`, how far to each side the middle of the body can be. */
export interface Route { top: number; low: Float64Array; high: Float64Array; line: Float64Array }

const GRID = 4;
const STEP = 1 / 480;
const BOUNCE = 0.3;
/** As the stones have it. Its own weight is a part of its thrust. */
const GRAVITY = 2600;
const FREE: Load = { mass: 0, thrust: 1 };
/** How fast it gets up to speed, comes back to its line, and turns into a bend. */
const THRUST = 5;
const RETURN = 34;
const STEER = 85;

/** The way up from `bottom` to `top` for a body of `size` around its middle, through one chute of each fork, or the one to `pick` from the left. */
export function route(chute: Chute, size: number, top: number, bottom: number, pick = Math.floor(Math.random() * (chute.islands.length + 1))): Route {
  const count = Math.ceil((bottom - top) / GRID) + 2;
  const more = Math.ceil(size / GRID);
  // The walls themselves, also where the body only reaches with its rim.
  const walls = Array.from({ length: count + more * 2 }, (_, i) => {
    const y = top + (i - more) * GRID;
    let [low, high] = [across(chute.left, y), across(chute.right, y)];
    chute.islands.forEach(({ left, right }, k) => {
      if (y < left[0][1] || y > left.at(-1)![1]) return;
      if (pick <= k) high = Math.min(high, across(left, y));
      else low = Math.max(low, across(right, y));
    });
    return [low, high];
  });
  const low = new Float64Array(count);
  const high = new Float64Array(count);
  const line = new Float64Array(count);
  for (let i = 0; i < count; i++) {
    [low[i], high[i]] = [-Infinity, Infinity];
    for (let k = -more; k <= more; k++) {
      const reach = size * size - (k * GRID) ** 2;
      if (reach < 0) continue;
      const wall = walls[i + more + k];
      low[i] = Math.max(low[i], wall[0] + Math.sqrt(reach));
      high[i] = Math.min(high[i], wall[1] - Math.sqrt(reach));
    }
    line[i] = (low[i] + high[i]) / 2;
    // Where it is too tight, it has to squeeze through the middle.
    if (low[i] > high[i]) low[i] = high[i] = line[i];
  }
  // Pulled taut like a string between the walls.
  for (let n = 0; n < 300; n++) {
    for (let i = 1; i < count - 1; i++) line[i] = Math.max(low[i], Math.min(high[i], (line[i - 1] + line[i + 1]) / 2));
  }
  return { top, low, high, line };
}

/** What a line of the route is at a height, and how much it leans there. */
function sample(line: Float64Array, top: number, y: number): [x: number, slope: number] {
  const at = Math.max(0, Math.min(line.length - 1.001, (y - top) / GRID));
  const i = Math.floor(at);
  const slope = line[i + 1] - line[i];
  return [line[i] + slope * (at - i), slope / GRID];
}

/** How far the middle of the body is from the closest wall beyond its size. */
export function spare({ x, y }: Body, { top, low, high }: Route) {
  const [[left, a], [right, b]] = [sample(low, top, y), sample(high, top, y)];
  return Math.min((x - left) / Math.hypot(1, a), (right - x) / Math.hypot(1, b));
}

/** Moves the body by `seconds`, up at `pace` where nothing slows it. `knock` hears of every hit. */
export function soar(body: Body, { top, low, high, line }: Route, pace: number, seconds: number, knock: (speed: number, on: Surface) => void, { mass, thrust } = FREE) {
  for (let left = seconds; left > 1e-6; left -= STEP) {
    const dt = Math.min(STEP, left);
    body.vy += (((-pace - body.vy) * THRUST * thrust + GRAVITY * mass) / (1 + mass)) * dt;
    const [aim, slope] = sample(line, top, body.y);
    body.vx += (slope * body.vy + (aim - body.x) * RETURN - body.vx) * STEER * dt;
    body.x += body.vx * dt;
    body.y += body.vy * dt;
    for (const [wall, side, on] of [[low, 1, 'left'], [high, -1, 'right']] as const) {
      const [x, lean] = sample(wall, top, body.y);
      if ((x - body.x) * side <= 0) continue;
      body.x = x;
      const long = Math.hypot(1, lean) * side;
      const [nx, ny] = [1 / long, -lean / long];
      const speed = -(body.vx * nx + body.vy * ny);
      if (speed <= 0) continue;
      const push = speed * (speed > 45 ? 1 + BOUNCE : 1);
      body.vx += nx * push;
      body.vy += ny * push;
      if (speed > 45) knock(speed, on);
    }
  }
}
