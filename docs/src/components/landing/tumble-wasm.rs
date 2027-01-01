//! Freestanding `#![no_std]` WebAssembly port of `tumble.ts` (480 Hz rigid-body
//! stone physics). Zero host imports, zero external crates, zero per-frame
//! allocations.
//!
//! Rebuild with `bun run build:wasm` in `docs/`.

#![no_std]

use core::arch::wasm32::{f64x2_extract_lane, f64x2_floor, f64x2_splat, f64x2_sqrt};
use core::panic::PanicInfo;
use core::slice;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

const HEAP_BYTES: usize = 2 * 1024 * 1024;

#[repr(align(16))]
struct Heap([u8; HEAP_BYTES]);

static mut HEAP: Heap = Heap([0; HEAP_BYTES]);
static mut HEAP_POS: usize = 0;

const SIZE: f64 = 8.0;
const GRAVITY: f64 = 2600.0;
const STEP: f64 = 1.0 / 480.0;
const BOUNCE: f64 = 0.5;
const FRICTION: f64 = 0.22;
const PARTS: usize = 2;
const FITS: i32 = 2;
const HOLDS: f64 = 0.11;

const INV_CELL: f64 = 1.0 / 40.0;
const HASH_MASK: i64 = 31;
const HASH_SIZE: usize = 1024;

const FL_THROWN: i32 = 1;
const FL_LEAP: i32 = 2;
const FL_STILL: i32 = 4;
const FL_COLD: i32 = 8;
const FL_DOWN: i32 = 16;

const EV_KNOCK: i32 = 1;
const EV_REST: i32 = 2;
const EV_BROKE: i32 = 3;
/// Keep headroom at the end of the event buffer so REST/BROKE never drop.
const EV_CRITICAL_RESERVE: usize = 512;

const SURF_LEFT: i32 = 0;
const SURF_RIGHT: i32 = 1;
const SURF_FLOOR: i32 = 2;
const SURF_STONE: i32 = 3;

const FORKS_I_OFF: usize = 16;
const ACT_OFF: usize = 144;

const SX: [f64; 6] = [1.0, 0.43, -0.52, -0.82, -0.49, 0.45];
const SY: [f64; 6] = [
    0.0,
    0.7447818472546172,
    0.9006664199358162,
    0.0,
    -0.8487048957087498,
    -0.7794228634059948,
];

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Pt {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HotStone {
    pub x: f64,
    pub y: f64,
    pub vx: f64,
    pub vy: f64,
    pub turn: f64,
    pub spin: f64,
    pub rad: f64,
    pub slide: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ColdStone {
    pub age: f64,
    pub leap: f64,
    pub still_x: f64,
    pub still_y: f64,
    pub still_since: f64,
    pub voice: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct StoneMeta {
    pub grains: i32,
    pub pick: i32,
    pub flags: i32,
    pub orig_id: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct JawBuf {
    pub ax: f64,
    pub ay: f64,
    pub bx: f64,
    pub by: f64,
    pub vax: f64,
    pub vay: f64,
    pub vbx: f64,
    pub vby: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Event {
    pub f0: f64,
    pub f1: f64,
    pub f2: f64,
    pub f3: f64,
    pub kind: i32,
    pub slot: i32,
    pub e0: i32,
    pub e1: i32,
}

#[inline(always)]
fn sqrt_f(x: f64) -> f64 {
    f64x2_extract_lane::<0>(f64x2_sqrt(f64x2_splat(x)))
}

#[inline(always)]
fn floor_f(x: f64) -> f64 {
    f64x2_extract_lane::<0>(f64x2_floor(f64x2_splat(x)))
}

#[inline(always)]
fn stone_radius(grains: i32) -> f64 {
    if grains <= 1 {
        SIZE
    } else {
        SIZE * sqrt_f(grains as f64)
    }
}

#[inline(always)]
fn min_f(a: f64, b: f64) -> f64 {
    if a < b { a } else { b }
}

#[inline(always)]
fn max_f(a: f64, b: f64) -> f64 {
    if a > b { a } else { b }
}

#[inline(always)]
fn clamp_f(x: f64, lo: f64, hi: f64) -> f64 {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

#[inline(always)]
fn yields_f(part: f64, ny: f64) -> f64 {
    clamp_f(part - ny * 0.35, 0.0, 1.0)
}

#[inline(always)]
fn hash_cell(x: f64, y: f64) -> usize {
    let cx = (floor_f(x * INV_CELL) as i64) & HASH_MASK;
    let cy = (floor_f(y * INV_CELL) as i64) & HASH_MASK;
    (cx | (cy << 5)) as usize
}

#[inline(always)]
fn fast_sin_cos(x: f64) -> (f64, f64) {
    let inv_tau = 0.15915494309189535;
    let tau = 6.283185307179586;
    let half_pi = 1.5707963267948966;
    let k = floor_f(x * inv_tau + 0.5);
    let mut r = x - k * tau;
    let mut flip = false;
    if r > half_pi {
        r = 3.141592653589793 - r;
        flip = true;
    } else if r < -half_pi {
        r = -3.141592653589793 - r;
        flip = true;
    }
    let r2 = r * r;
    let s = r
        * (1.0
            + r2 * (-0.16666666666666666
                + r2 * (0.008333333333333333
                    + r2 * (-0.0001984126984126984
                        + r2 * (0.0000027557319223985893 - r2 * 2.505210838544172e-8)))));
    let c = 1.0
        + r2 * (-0.5
            + r2 * (0.041666666666666664
                + r2 * (-0.001388888888888889
                    + r2 * (0.000024801587301587302 - r2 * 2.7557319223985893e-7))));
    if flip { (s, -c) } else { (s, c) }
}

fn rng_next_f64(work: &mut [i32]) -> f64 {
    let lo = (work[7] as u32) as u64;
    let hi = (work[8] as u32) as u64;
    let s = lo | (hi << 32);
    let x = if s == 0 { 0x9e37_79b9_7f4a_7c15u64 } else { s };
    let x1 = x ^ (x >> 12);
    let x2 = x1 ^ (x1 << 25);
    let x3 = x2 ^ (x2 >> 27);
    work[7] = (x3 & 0xffff_ffff) as u32 as i32;
    work[8] = ((x3 >> 32) & 0xffff_ffff) as u32 as i32;
    let out = x3.wrapping_mul(0x2545_f491_4f6c_dd1du64) >> 11;
    (out as f64) * (1.0 / 9007199254740992.0)
}

#[inline(always)]
fn beside_y(pts: &[Pt], off: usize, len: usize, value: f64) -> usize {
    let mut lo: usize = 0;
    let mut hi: usize = len - 1;
    while hi - lo > 1 {
        let mid = (lo + hi) >> 1;
        if pts[off + mid].y <= value {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    off + lo
}

#[inline(always)]
fn beside_x(pts: &[Pt], off: usize, len: usize, value: f64) -> usize {
    let mut lo: usize = 0;
    let mut hi: usize = len - 1;
    while hi - lo > 1 {
        let mid = (lo + hi) >> 1;
        if pts[off + mid].x <= value {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    off + lo
}

#[inline(always)]
fn across_line(pts: &[Pt], off: usize, len: usize, y: f64) -> f64 {
    let idx = beside_y(pts, off, len, y);
    let a = pts[idx];
    let b = pts[idx + 1];
    a.x + ((b.x - a.x) * (y - a.y)) / (b.y - a.y)
}

#[inline(always)]
fn island_heart(pts: &[Pt], l_off: usize, l_len: usize, r_off: usize, r_len: usize, y: f64) -> f64 {
    let y0 = pts[l_off].y;
    let y1 = pts[l_off + l_len - 1].y;
    let within = clamp_f(y, y0, y1);
    (across_line(pts, l_off, l_len, within) + across_line(pts, r_off, r_len, within)) * 0.5
}

fn lane_at(pts: &[Pt], meta: &[i32], x: f64, y: f64) -> (f64, f64) {
    let l_off = meta[0] as usize;
    let l_len = meta[1] as usize;
    let r_off = meta[2] as usize;
    let r_len = meta[3] as usize;
    let mut lo = across_line(pts, l_off, l_len, y);
    let mut hi = across_line(pts, r_off, r_len, y);
    let n_isle = meta[6] as usize;
    for ii in 0..n_isle {
        let base = 8 + ii * 4;
        let il_off = meta[base] as usize;
        let il_len = meta[base + 1] as usize;
        let ir_off = meta[base + 2] as usize;
        let ir_len = meta[base + 3] as usize;
        let y0 = pts[il_off].y;
        let y1 = pts[il_off + il_len - 1].y;
        if y >= y0 && y <= y1 {
            if x < island_heart(pts, il_off, il_len, ir_off, ir_len, y) {
                hi = min_f(hi, across_line(pts, il_off, il_len, y));
            } else {
                lo = max_f(lo, across_line(pts, ir_off, ir_len, y));
            }
        }
    }
    (lo, hi)
}

#[inline(always)]
fn fill_corners(poly: &mut [Pt; 6], sx: f64, sy: f64, turn: f64, rad: f64) {
    let (st, ct) = fast_sin_cos(turn);
    let rct = ct * rad;
    let rst = st * rad;
    for i in 0..6 {
        poly[i] = Pt {
            x: sx + rct * SX[i] - rst * SY[i],
            y: sy + rst * SX[i] + rct * SY[i],
        };
    }
}

#[inline(always)]
fn hit_stone_val(s: &mut HotStone, px: f64, py: f64, nx: f64, ny: f64, depth: f64) -> f64 {
    let inertia = 0.42 * s.rad * s.rad;
    s.x += nx * depth * 0.6;
    s.y += ny * depth * 0.6;
    let rx = px - s.x;
    let ry = py - s.y;
    let vx = s.vx - s.spin * ry;
    let vy = s.vy + s.spin * rx;
    let speed = -(vx * nx + vy * ny);
    if speed <= 0.0 {
        return 0.0;
    }
    let arm = rx * ny - ry * nx;
    let bounce = if speed > 45.0 { BOUNCE } else { 0.0 };
    let push = ((1.0 + bounce) * speed) / (1.0 + (arm * arm) / inertia);
    let tx = -ny;
    let ty = nx;
    let across = rx * ty - ry * tx;
    let vt = vx * tx + vy * ty;
    let tangent = vt.abs();
    if tangent > s.slide {
        s.slide = tangent;
    }
    let slide = -vt / (1.0 + (across * across) / inertia);
    let fp = FRICTION * push;
    let rub = clamp_f(slide, -fp, fp);
    s.vx += nx * push + tx * rub;
    s.vy += ny * push + ty * rub;
    s.spin += (arm * push + across * rub) / inertia;
    speed
}

fn wall_hit(s: &mut HotStone, pts: &[Pt], off: usize, len: usize, side: f64) -> f64 {
    let rad = s.rad;
    let max_r = rad * 1.05;
    let min_y = s.y - max_r;
    let max_y = s.y + max_r;
    let y_start = pts[off].y;
    let y_end = pts[off + len - 1].y;
    if max_y < y_start || min_y > y_end {
        return 0.0;
    }
    let mid_idx = beside_y(pts, off, len, s.y);
    let ma = pts[mid_idx];
    let mb = pts[mid_idx + 1];
    if min_y >= ma.y && max_y <= mb.y {
        let extreme = if side > 0.0 {
            max_f(ma.x, mb.x)
        } else {
            min_f(ma.x, mb.x)
        };
        if (extreme - s.x) * side + max_r <= 0.0 {
            return 0.0;
        }
    }
    let mut poly = [Pt::default(); 6];
    fill_corners(&mut poly, s.x, s.y, s.turn, rad);
    let mut hardest = 0.0;
    for p in poly {
        if p.y >= y_start && p.y <= y_end {
            let idx = if p.y >= ma.y && p.y <= mb.y {
                mid_idx
            } else {
                beside_y(pts, off, len, p.y)
            };
            let a = pts[idx];
            let b = pts[idx + 1];
            let at = a.x + ((b.x - a.x) * (p.y - a.y)) / (b.y - a.y);
            let into = (at - p.x) * side;
            if into > 0.0 {
                let dx = b.x - a.x;
                let dy = b.y - a.y;
                let inv = side / sqrt_f(dx * dx + dy * dy);
                let nx = dy * inv;
                let ny = -dx * inv;
                let h = hit_stone_val(s, p.x, p.y, nx, ny, into * nx.abs());
                if h > hardest {
                    hardest = h;
                }
            }
        }
    }
    let rad2 = rad * rad;
    for e in 0..2 {
        let edge = pts[mid_idx + e];
        let ex = edge.x - s.x;
        let ey = edge.y - s.y;
        if ex * ex + ey * ey <= rad2 {
            fill_corners(&mut poly, s.x, s.y, s.turn, rad);
            let mut least = 1.0e300;
            let mut n0 = 0.0;
            let mut n1 = 0.0;
            for k in 0..6 {
                let a = poly[k];
                let b = poly[if k == 5 { 0 } else { k + 1 }];
                let dx = b.x - a.x;
                let dy = b.y - a.y;
                let inv = 1.0 / sqrt_f(dx * dx + dy * dy);
                let nx = dy * inv;
                let ny = -dx * inv;
                let inside = -((edge.x - a.x) * nx + (edge.y - a.y) * ny);
                if inside < least {
                    least = inside;
                    n0 = nx;
                    n1 = ny;
                }
            }
            if least > 0.0 {
                let h = hit_stone_val(s, edge.x, edge.y, -n0, -n1, least);
                if h > hardest {
                    hardest = h;
                }
            }
        }
    }
    hardest
}

fn ground_hit(s: &mut HotStone, pts: &[Pt], off: usize, len: usize, dry_run: bool) -> f64 {
    let mut poly = [Pt::default(); 6];
    fill_corners(&mut poly, s.x, s.y, s.turn, s.rad);
    let mut hardest = 0.0;
    for p in poly {
        let idx = beside_x(pts, off, len, p.x);
        let a = pts[idx];
        let b = pts[idx + 1];
        let into = p.y - (a.y + ((b.y - a.y) * (p.x - a.x)) / (b.x - a.x));
        if into > 0.0 {
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let inv = 1.0 / sqrt_f(dx * dx + dy * dy);
            let nx = dy * inv;
            let ny = -dx * inv;
            if dry_run {
                let sx = s.x + nx * (into * -ny) * 0.6;
                let sy = s.y + ny * (into * -ny) * 0.6;
                let rx = p.x - sx;
                let ry = p.y - sy;
                let vx = s.vx - s.spin * ry;
                let vy = s.vy + s.spin * rx;
                let speed = -(vx * nx + vy * ny);
                if speed > hardest {
                    hardest = speed;
                }
            } else {
                let h = hit_stone_val(s, p.x, p.y, nx, ny, into * -ny);
                if h > hardest {
                    hardest = h;
                }
            }
        }
    }
    hardest
}

#[inline(always)]
fn jaw_hit(s: &mut HotStone, j: JawBuf, t: f64, r: f64) {
    let ax = j.ax + j.vax * t;
    let ay = j.ay + j.vay * t;
    let bx = j.bx + j.vbx * t;
    let by = j.by + j.vby * t;
    if s.x < min_f(ax, bx) - r || s.x > max_f(ax, bx) + r {
        return;
    }
    if s.y < min_f(ay, by) - r || s.y > max_f(ay, by) + r {
        return;
    }
    let ex = bx - ax;
    let ey = by - ay;
    let denom0 = ex * ex + ey * ey;
    let denom = if denom0 == 0.0 { 1.0 } else { denom0 };
    let part = clamp_f(((s.x - ax) * ex + (s.y - ay) * ey) / denom, 0.0, 1.0);
    let px = ax + ex * part;
    let py = ay + ey * part;
    let dx = s.x - px;
    let dy = s.y - py;
    let gap2 = dx * dx + dy * dy;
    if gap2 >= r * r || gap2 == 0.0 {
        return;
    }
    let gap = sqrt_f(gap2);
    let vx = j.vax + (j.vbx - j.vax) * part;
    let vy = j.vay + (j.vby - j.vay) * part;
    s.vx -= vx;
    s.vy -= vy;
    let _ = hit_stone_val(s, px, py, dx / gap, dy / gap, r - gap);
    s.vx += vx;
    s.vy += vy;
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn push_event(
    work: &mut [i32],
    evs: &mut [Event],
    kind: i32,
    slot: i32,
    e0: i32,
    e1: i32,
    f0: f64,
    f1: f64,
    f2: f64,
    f3: f64,
) {
    let idx = work[4] as usize;
    let limit = if kind == EV_KNOCK {
        evs.len().saturating_sub(EV_CRITICAL_RESERVE)
    } else {
        evs.len()
    };
    if idx >= limit {
        return;
    }
    evs[idx] = Event {
        f0,
        f1,
        f2,
        f3,
        kind,
        slot,
        e0,
        e1,
    };
    work[4] = (idx + 1) as i32;
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn grid_insert(
    work: &mut [i32],
    s_off: usize,
    h_off: usize,
    n_off: usize,
    stamp_gen: i32,
    idx: i32,
    x: f64,
    y: f64,
) {
    let h = hash_cell(x, y);
    let prev = if work[s_off + h] == stamp_gen {
        work[h_off + h]
    } else {
        -1
    };
    work[n_off + idx as usize] = prev;
    work[s_off + h] = stamp_gen;
    work[h_off + h] = idx;
}

fn spread_pile(
    hot: &mut [HotStone],
    meta_s: &[StoneMeta],
    work: &mut [i32],
    n_active: usize,
    pile_off: usize,
) {
    let mut plen: usize = 0;
    for i in 0..n_active {
        let slot = work[ACT_OFF + i];
        let m = meta_s[slot as usize];
        if (m.flags & (FL_THROWN | FL_LEAP)) == 0 && m.grains <= 1 {
            work[pile_off + plen] = slot;
            plen += 1;
        }
    }
    if plen < 2 {
        return;
    }
    const GAPS: [usize; 6] = [132, 57, 23, 10, 4, 1];
    for &gap in &GAPS {
        if gap < plen {
            for k in gap..plen {
                let cur = work[pile_off + k];
                let cur_y = hot[cur as usize].y;
                let mut j = k;
                while j >= gap {
                    let prev = work[pile_off + j - gap];
                    if hot[prev as usize].y < cur_y {
                        work[pile_off + j] = prev;
                        j -= gap;
                    } else {
                        break;
                    }
                }
                work[pile_off + j] = cur;
            }
        }
    }
    let r = SIZE * 2.0 * 0.93;
    let r2 = r * r;
    let stop_dy = -r - 6.0;
    for _ in 0..PARTS {
        for a in 0..plen {
            let s_slot = work[pile_off + a] as usize;
            let mut sx = hot[s_slot].x;
            let mut sy = hot[s_slot].y;
            let mut svx = hot[s_slot].vx;
            let mut svy = hot[s_slot].vy;
            let mut touched = false;
            for b in (a + 1)..plen {
                let o_slot = work[pile_off + b] as usize;
                let oy = hot[o_slot].y;
                let dy = oy - sy;
                if dy < stop_dy {
                    break;
                }
                let ox = hot[o_slot].x;
                let dx = ox - sx;
                let gap2 = dx * dx + dy * dy;
                if gap2 < r2 && gap2 > 0.0 {
                    let gap = sqrt_f(gap2);
                    let inv = 1.0 / gap;
                    let nx = dx * inv;
                    let ny = dy * inv;
                    let into = (r - gap) * 0.6;
                    let give = yields_f(0.5, ny);
                    let ig = into * give;
                    let i1 = into * (1.0 - give);
                    let o = &mut hot[o_slot];
                    o.x = ox + nx * ig;
                    o.y = oy + ny * ig;
                    sx -= nx * i1;
                    sy -= ny * i1;
                    let press = ((o.vx - svx) * nx + (o.vy - svy) * ny) * 0.5;
                    if press < 0.0 {
                        o.vx -= nx * press;
                        o.vy -= ny * press;
                        svx += nx * press;
                        svy += ny * press;
                    }
                    touched = true;
                }
            }
            if touched {
                let s = &mut hot[s_slot];
                s.x = sx;
                s.y = sy;
                s.vx = svx;
                s.vy = svy;
            }
        }
    }
}

#[inline(always)]
fn collide_pair(
    s: &mut HotStone,
    grains: i32,
    rad: f64,
    contact: f64,
    hot: &mut [HotStone],
    meta_s: &[StoneMeta],
    osu: usize,
) -> f64 {
    let ox = hot[osu].x;
    let oy = hot[osu].y;
    let dx = s.x - ox;
    let dy = s.y - oy;
    let r = (rad + hot[osu].rad) * 0.93;
    let gap2 = dx * dx + dy * dy;
    if gap2 >= r * r || gap2 == 0.0 {
        return 0.0;
    }
    let gap = sqrt_f(gap2);
    let inv = 1.0 / gap;
    let nx = dx * inv;
    let ny = dy * inv;
    let o_grains = meta_s[osu].grains;
    let part = (o_grains as f64) / ((grains + o_grains) as f64);
    let give = yields_f(part, ny);
    let was_x = s.x;
    let was_y = s.y;
    let was_vx = s.vx;
    let was_vy = s.vy;
    let ovx = hot[osu].vx;
    let ovy = hot[osu].vy;
    s.vx = was_vx - ovx;
    s.vy = was_vy - ovy;
    let px = s.x - nx * contact;
    let py = s.y - ny * contact;
    let hs = hit_stone_val(s, px, py, nx, ny, r - gap);
    let jx = s.vx - (was_vx - ovx);
    let jy = s.vy - (was_vy - ovy);
    let mx = s.x - was_x;
    let my = s.y - was_y;
    s.vx = was_vx + jx * part;
    s.vy = was_vy + jy * part;
    s.x = was_x + mx * give;
    s.y = was_y + my * give;
    let o = &mut hot[osu];
    o.vx = ovx - jx * (1.0 - part);
    o.vy = ovy - jy * (1.0 - part);
    o.x = ox - mx * (1.0 - give);
    o.y = oy - my * (1.0 - give);
    hs
}

fn choose_fork(
    s: &mut HotStone,
    sm: &mut StoneMeta,
    forks_f: &[f64],
    work: &mut [i32],
    n_forks: usize,
    dt: f64,
) {
    let mut found = n_forks;
    let mut i_off = FORKS_I_OFF;
    for fi in 0..n_forks {
        let f_off = work[i_off] as usize;
        let m_cnt = work[i_off + 1] as usize;
        if s.y > forks_f[f_off] && s.y < forks_f[f_off + 1] {
            found = fi;
            break;
        }
        i_off += 2 + m_cnt;
    }
    if found == n_forks {
        sm.pick = -1;
        return;
    }
    let f_off = work[i_off] as usize;
    let m_cnt = work[i_off + 1] as usize;
    if sm.pick < 0 {
        let mut least = work[i_off + 2];
        for k in 1..m_cnt {
            let v = work[i_off + 2 + k];
            if v < least {
                least = v;
            }
        }
        let mut n_free = 0usize;
        for k in 0..m_cnt {
            if work[i_off + 2 + k] == least {
                n_free += 1;
            }
        }
        let target = floor_f(rng_next_f64(work) * (n_free as f64)) as usize;
        let mut seen = 0usize;
        for k in 0..m_cnt {
            if work[i_off + 2 + k] == least {
                if seen == target {
                    sm.pick = k as i32;
                    break;
                }
                seen += 1;
            }
        }
        if sm.pick < 0 {
            sm.pick = 0;
        }
        work[i_off + 2 + sm.pick as usize] += 1;
    }
    let mouth = forks_f[f_off + 2 + sm.pick as usize];
    s.vx += ((mouth - s.x) * 170.0 - s.vx * 9.0) * dt;
}

fn overlaps_active(
    hot: &[HotStone],
    work: &[i32],
    n_active: usize,
    skip_slot: i32,
    px: f64,
    py: f64,
    p_rad: f64,
) -> bool {
    for i in 0..n_active {
        let slot = work[ACT_OFF + i];
        if slot != skip_slot {
            let o = hot[slot as usize];
            let dx = o.x - px;
            let dy = o.y - py;
            let r = (o.rad + p_rad) * 0.93;
            if dx * dx + dy * dy < r * r {
                return true;
            }
        }
    }
    false
}

fn overlaps_range(
    hot: &[HotStone],
    first_slot: usize,
    count: usize,
    px: f64,
    py: f64,
    p_rad: f64,
) -> bool {
    for i in 0..count {
        let o = hot[first_slot + i];
        let dx = o.x - px;
        let dy = o.y - py;
        let r = (o.rad + p_rad) * 0.93;
        if dx * dx + dy * dy < r * r {
            return true;
        }
    }
    false
}

fn overlaps_lying(lying: &[Pt], n_lying: usize, px: f64, py: f64, p_rad: f64) -> bool {
    let r = (SIZE + p_rad) * 0.93;
    let r2 = r * r;
    for l in &lying[..n_lying] {
        let dx = l.x - px;
        let dy = l.y - py;
        if dx * dx + dy * dy < r2 {
            return true;
        }
    }
    false
}

fn remove_active(work: &mut [i32], n_active: usize, slot: i32) -> usize {
    for i in 0..n_active {
        if work[ACT_OFF + i] == slot {
            for j in i..(n_active - 1) {
                work[ACT_OFF + j] = work[ACT_OFF + j + 1];
            }
            return n_active - 1;
        }
    }
    n_active
}

#[allow(clippy::too_many_arguments)]
fn shatter_rock(
    rock_slot: i32,
    hot: &mut [HotStone],
    cold: &mut [ColdStone],
    meta_s: &mut [StoneMeta],
    work: &mut [i32],
    n_active_in: usize,
    lying: &[Pt],
    n_lying: usize,
    near_lying: bool,
    pts: &[Pt],
    meta: &[i32],
    evs: &mut [Event],
    cap: usize,
) -> usize {
    let rock = hot[rock_slot as usize];
    let rm = meta_s[rock_slot as usize];
    let mut left_g = rm.grains;
    let want = if left_g > 7 {
        3 + floor_f(rng_next_f64(work) * 2.0) as i32
    } else {
        2
    };
    let count = if left_g < want { left_g } else { want };
    let first_new = work[1] as usize;
    let mut made = 0usize;
    let mut rem = count;
    while rem > 0 {
        let share = if rem == 1 {
            left_g
        } else {
            let raw =
                floor_f(((left_g as f64) / (rem as f64)) * (0.6 + rng_next_f64(work) * 0.8) + 0.5)
                    as i32;
            let max_s = left_g - rem + 1;
            if raw < 1 {
                1
            } else if raw > max_s {
                max_s
            } else {
                raw
            }
        };
        left_g -= share;
        let size = stone_radius(share);
        let mut px = rock.x;
        let mut py = rock.y;
        for n in 0..160usize {
            let up = if n > 30 { ((n - 30) as f64) * 1.2 } else { 0.0 };
            py = rock.y + (rng_next_f64(work) * 1.3 - 1.0) * rock.rad - up;
            let (l0, h0) = lane_at(pts, meta, rock.x, py - size);
            let (l1, h1) = lane_at(pts, meta, rock.x, py);
            let (l2, h2) = lane_at(pts, meta, rock.x, py + size);
            let low = max_f(l0, max_f(l1, l2)) + size;
            let high = min_f(h0, min_f(h1, h2)) - size;
            px = if low < high {
                low + rng_next_f64(work) * (high - low)
            } else {
                (low + high) * 0.5
            };
            if !overlaps_range(hot, first_new, made, px, py, size)
                && !overlaps_active(hot, work, n_active_in, rock_slot, px, py, size)
                && (!near_lying || !overlaps_lying(lying, n_lying, px, py, size))
            {
                break;
            }
        }
        let out = 50.0 + rng_next_f64(work) * 110.0;
        let dx = px - rock.x;
        let dy = py - rock.y;
        let d = sqrt_f(dx * dx + dy * dy);
        let ca = if d > 0.0 { dx / d } else { 1.0 };
        let sa = if d > 0.0 { dy / d } else { 0.0 };
        let slot_u = first_new + made;
        if slot_u < cap {
            hot[slot_u] = HotStone {
                x: px,
                y: py,
                vx: rock.vx * 0.5 + ca * out,
                vy: rock.vy * 0.62 + sa * out,
                turn: rng_next_f64(work) * 6.0,
                spin: rock.spin + (rng_next_f64(work) - 0.5) * 16.0,
                rad: size,
                slide: 0.0,
            };
            cold[slot_u] = ColdStone {
                age: 0.0,
                leap: 0.0,
                still_x: 0.0,
                still_y: 0.0,
                still_since: 0.0,
                voice: rng_next_f64(work),
            };
            meta_s[slot_u] = StoneMeta {
                grains: share,
                pick: -1,
                flags: rm.flags & (FL_COLD | FL_DOWN),
                orig_id: -1,
            };
            made += 1;
        }
        rem -= 1;
    }
    work[1] = (first_new + made) as i32;
    let mut pos = 0usize;
    while pos < n_active_in && work[ACT_OFF + pos] != rock_slot {
        pos += 1;
    }
    let mut n_active = n_active_in;
    if pos < n_active && n_active - 1 + made <= cap {
        let delta = made as isize - 1;
        if delta > 0 {
            let d = delta as usize;
            let mut k = n_active;
            while k > pos + 1 {
                k -= 1;
                work[ACT_OFF + k + d] = work[ACT_OFF + k];
            }
        } else if delta < 0 {
            for k in (pos + 1)..n_active {
                work[ACT_OFF + k - 1] = work[ACT_OFF + k];
            }
        }
        for m in 0..made {
            work[ACT_OFF + pos + m] = (first_new + m) as i32;
        }
        n_active = (n_active as isize + delta) as usize;
    }
    push_event(
        work,
        evs,
        EV_BROKE,
        rock_slot,
        first_new as i32,
        made as i32,
        rock.x,
        rock.y,
        rock.vx,
        rock.vy,
    );
    n_active
}

#[allow(clippy::too_many_arguments)]
fn tumble_step_impl(
    seconds: f64,
    pts: &[Pt],
    meta: &[i32],
    forks_f: &[f64],
    jaws: &[JawBuf],
    lying: &mut [Pt],
    hot: &mut [HotStone],
    cold: &mut [ColdStone],
    meta_s: &mut [StoneMeta],
    work: &mut [i32],
    evs: &mut [Event],
    cap: usize,
) -> i32 {
    let mut n_active = work[0] as usize;
    let mut n_lying = work[2] as usize;
    let n_jaws = work[3] as usize;
    work[4] = 0;
    if n_active == 0 {
        return 0;
    }

    let l_off = meta[0] as usize;
    let l_len = meta[1] as usize;
    let r_off = meta[2] as usize;
    let r_len = meta[3] as usize;
    let fl_off = meta[4] as usize;
    let fl_len = meta[5] as usize;
    let n_isle = meta[6] as usize;
    let n_forks = meta[7] as usize;

    let mut top = 1.0e300;
    for l in &lying[..n_lying] {
        if l.y < top {
            top = l.y;
        }
    }
    top -= SIZE * 8.0;

    let mut floor_top = 1.0e300;
    for p in &pts[fl_off..fl_off + fl_len] {
        if p.y < floor_top {
            floor_top = p.y;
        }
    }

    for i in 0..n_active {
        hot[work[ACT_OFF + i] as usize].slide = 0.0;
    }

    let mut jaw_top = 1.0e300;
    for j in &jaws[..n_jaws] {
        if j.ay - 40.0 < jaw_top {
            jaw_top = j.ay - 40.0;
        }
        if j.by - 40.0 < jaw_top {
            jaw_top = j.by - 40.0;
        }
    }

    let ls_off = ACT_OFF + cap;
    let lh_off = ls_off + HASH_SIZE;
    let ln_off = lh_off + HASH_SIZE;
    let fs_off = ln_off + cap;
    let fh_off = fs_off + HASH_SIZE;
    let fn_off = fh_off + HASH_SIZE;
    let pile_off = fn_off + cap;
    let step_off = pile_off + cap;

    let mut lying_gen = work[5];
    let mut lying_grid_built = n_lying > 16;
    if lying_grid_built {
        lying_gen += 1;
        if lying_gen >= 0x7fff_ff00 {
            work[ls_off..ls_off + HASH_SIZE].fill(0);
            lying_gen = 1;
        }
        for (k, p) in lying[..n_lying].iter().enumerate() {
            grid_insert(work, ls_off, lh_off, ln_off, lying_gen, k as i32, p.x, p.y);
        }
    }

    let mut fall_gen = work[6];
    let mut poly = [Pt::default(); 6];

    let mut left = seconds;
    while left > 1.0e-6 {
        let dt = if STEP < left { STEP } else { left };
        spread_pile(hot, meta_s, work, n_active, pile_off);
        let n_step = n_active;
        for ci in 0..n_step {
            work[step_off + ci] = work[ACT_OFF + ci];
        }
        let mut fall_grid_dirty = n_step > 12;
        let mut order_intact = true;
        let mut max_fall_rad = SIZE;

        for si_idx in 0..n_step {
            let slot = work[step_off + si_idx];
            let slot_u = slot as usize;
            let mut s = hot[slot_u];
            let mut cs = cold[slot_u];
            let mut sm = meta_s[slot_u];

            s.vy += GRAVITY * dt;
            s.x += s.vx * dt;
            s.y += s.vy * dt;
            s.turn += s.spin * dt;
            cs.age += dt;

            if (sm.flags & FL_LEAP) != 0 {
                if s.vy < 0.0 || s.y < cs.leap {
                    let (lo, hi) = lane_at(pts, meta, s.x, s.y);
                    s.x = clamp_f(s.x, lo + SIZE, hi - SIZE);
                    hot[slot_u] = s;
                    cold[slot_u] = cs;
                    continue;
                }
                sm.flags &= !FL_LEAP;
                fall_grid_dirty = true;
            }

            let grains = sm.grains;
            let big = grains > FITS;
            if (sm.flags & FL_THROWN) != 0 {
                let rw = across_line(pts, r_off, r_len, s.y);
                if s.x + SIZE > rw
                    && !(big && s.x < (rw + across_line(pts, l_off, l_len, s.y)) * 0.5 + SIZE)
                {
                    hot[slot_u] = s;
                    cold[slot_u] = cs;
                    meta_s[slot_u] = sm;
                    continue;
                }
                sm.flags &= !FL_THROWN;
                cs.age = 0.0;
                fall_grid_dirty = true;
            }

            let rad = s.rad;
            let near_lying = s.y > top;

            if big {
                let (from_x, to_x) = lane_at(pts, meta, s.x, s.y);
                let middle = (from_x + to_x) * 0.5;
                s.vx += (middle - s.x) * 40.0 * dt - s.vx * 6.0 * dt;
                let mut meets = false;
                if near_lying {
                    let r = (SIZE + rad) * 0.93;
                    let r2 = r * r;
                    for lp in &lying[..n_lying] {
                        let dx = lp.x - s.x;
                        let dy = lp.y - s.y;
                        if dx * dx + dy * dy < r2 {
                            meets = true;
                            break;
                        }
                    }
                }
                if !meets && s.y + rad >= floor_top {
                    meets = ground_hit(&mut s, pts, fl_off, fl_len, true) > 0.0;
                }
                let mut wedged = false;
                if !meets && cs.age > HOLDS {
                    fill_corners(&mut poly, s.x, s.y, s.turn, rad);
                    for cp in poly {
                        let (lo, hi) = lane_at(pts, meta, s.x, cp.y);
                        if cp.x < lo || cp.x > hi {
                            wedged = true;
                            break;
                        }
                    }
                }
                if meets || wedged {
                    hot[slot_u] = s;
                    cold[slot_u] = cs;
                    meta_s[slot_u] = sm;
                    n_active = shatter_rock(
                        slot, hot, cold, meta_s, work, n_active, lying, n_lying, near_lying, pts,
                        meta, evs, cap,
                    );
                    fall_grid_dirty = true;
                    order_intact = false;
                    continue;
                }
            } else if n_forks > 0 {
                choose_fork(&mut s, &mut sm, forks_f, work, n_forks, dt);
            }

            let mut speed = 0.0;
            let mut on = SURF_LEFT;
            if !big {
                let mut h = wall_hit(&mut s, pts, l_off, l_len, 1.0);
                if h > speed {
                    speed = h;
                    on = SURF_LEFT;
                }
                h = wall_hit(&mut s, pts, r_off, r_len, -1.0);
                if h > speed {
                    speed = h;
                    on = SURF_RIGHT;
                }
                for ii in 0..n_isle {
                    let base = 8 + ii * 4;
                    let il_off = meta[base] as usize;
                    let il_len = meta[base + 1] as usize;
                    let ir_off = meta[base + 2] as usize;
                    let ir_len = meta[base + 3] as usize;
                    let y0 = pts[il_off].y;
                    let y1 = pts[il_off + il_len - 1].y;
                    if s.y + rad >= y0 && s.y - rad <= y1 {
                        if s.x < island_heart(pts, il_off, il_len, ir_off, ir_len, s.y) {
                            h = wall_hit(&mut s, pts, il_off, il_len, -1.0);
                            if h > speed {
                                speed = h;
                                on = SURF_RIGHT;
                            }
                        } else {
                            h = wall_hit(&mut s, pts, ir_off, ir_len, 1.0);
                            if h > speed {
                                speed = h;
                                on = SURF_LEFT;
                            }
                        }
                    }
                }
                if s.y + rad >= floor_top {
                    h = ground_hit(&mut s, pts, fl_off, fl_len, false);
                    if h > speed {
                        speed = h;
                        on = SURF_FLOOR;
                    }
                }
            }

            if near_lying {
                let r = (rad + SIZE) * 0.93;
                let r2 = r * r;
                let contact = rad * 0.93;
                if lying_grid_built {
                    let qr = r + 1.0;
                    let x0 = floor_f((s.x - qr) * INV_CELL) as i64;
                    let x1 = floor_f((s.x + qr) * INV_CELL) as i64;
                    let y0 = floor_f((s.y - qr) * INV_CELL) as i64;
                    let y1 = floor_f((s.y + qr) * INV_CELL) as i64;
                    for cy in y0..=y1 {
                        let row = ((cy & HASH_MASK) << 5) as usize;
                        for cx in x0..=x1 {
                            let h = ((cx & HASH_MASK) as usize) | row;
                            if work[ls_off + h] == lying_gen {
                                let mut k = work[lh_off + h];
                                while k != -1 {
                                    let ku = k as usize;
                                    let lp = lying[ku];
                                    let dx = s.x - lp.x;
                                    let dy = s.y - lp.y;
                                    let gap2 = dx * dx + dy * dy;
                                    if gap2 < r2 && gap2 > 0.0 {
                                        let gap = sqrt_f(gap2);
                                        let inv = 1.0 / gap;
                                        let nx = dx * inv;
                                        let ny = dy * inv;
                                        let px = s.x - nx * contact;
                                        let py = s.y - ny * contact;
                                        let hs = hit_stone_val(&mut s, px, py, nx, ny, r - gap);
                                        if hs > speed {
                                            speed = hs;
                                            on = SURF_STONE;
                                        }
                                    }
                                    k = work[ln_off + ku];
                                }
                            }
                        }
                    }
                } else {
                    for lp in &lying[..n_lying] {
                        let dx = s.x - lp.x;
                        let dy = s.y - lp.y;
                        let gap2 = dx * dx + dy * dy;
                        if gap2 < r2 && gap2 > 0.0 {
                            let gap = sqrt_f(gap2);
                            let inv = 1.0 / gap;
                            let nx = dx * inv;
                            let ny = dy * inv;
                            let px = s.x - nx * contact;
                            let py = s.y - ny * contact;
                            let hs = hit_stone_val(&mut s, px, py, nx, ny, r - gap);
                            if hs > speed {
                                speed = hs;
                                on = SURF_STONE;
                            }
                        }
                    }
                }
            }

            let contact = rad * 0.93;
            if n_active > 12 {
                if fall_grid_dirty {
                    hot[slot_u] = s;
                    fall_gen += 1;
                    if fall_gen >= 0x7fff_ff00 {
                        work[fs_off..fs_off + HASH_SIZE].fill(0);
                        fall_gen = 1;
                    }
                    max_fall_rad = SIZE;
                    for k in 0..n_active {
                        let osu = work[ACT_OFF + k] as usize;
                        if (meta_s[osu].flags & (FL_THROWN | FL_LEAP)) == 0 {
                            let oh = hot[osu];
                            if oh.rad > max_fall_rad {
                                max_fall_rad = oh.rad;
                            }
                            grid_insert(
                                work, fs_off, fh_off, fn_off, fall_gen, k as i32, oh.x, oh.y,
                            );
                        }
                    }
                    fall_grid_dirty = false;
                }
                let qr = (rad + max_fall_rad) * 0.93 + 5.0;
                let x0 = floor_f((s.x - qr) * INV_CELL) as i64;
                let x1 = floor_f((s.x + qr) * INV_CELL) as i64;
                let y0 = floor_f((s.y - qr) * INV_CELL) as i64;
                let y1 = floor_f((s.y + qr) * INV_CELL) as i64;
                for cy in y0..=y1 {
                    let row = ((cy & HASH_MASK) << 5) as usize;
                    for cx in x0..=x1 {
                        let h = ((cx & HASH_MASK) as usize) | row;
                        if work[fs_off + h] == fall_gen {
                            let mut k = work[fh_off + h];
                            while k != -1 {
                                let ku = k as usize;
                                if !(order_intact && ku <= si_idx) {
                                    let os = work[ACT_OFF + ku];
                                    if os != slot {
                                        let hs = collide_pair(
                                            &mut s,
                                            grains,
                                            rad,
                                            contact,
                                            hot,
                                            meta_s,
                                            os as usize,
                                        );
                                        if hs > speed {
                                            speed = hs;
                                            on = SURF_STONE;
                                        }
                                    }
                                }
                                k = work[fn_off + ku];
                            }
                        }
                    }
                }
            } else {
                for k in 0..n_active {
                    let os = work[ACT_OFF + k];
                    if os != slot {
                        let osu = os as usize;
                        if (meta_s[osu].flags & (FL_THROWN | FL_LEAP)) == 0 {
                            let hs = collide_pair(&mut s, grains, rad, contact, hot, meta_s, osu);
                            if hs > speed {
                                speed = hs;
                                on = SURF_STONE;
                            }
                        }
                    }
                }
            }

            if n_jaws > 0 && !big && s.y > jaw_top {
                let jr = rad * 0.93;
                let jt = seconds - left;
                for j in &jaws[..n_jaws] {
                    jaw_hit(&mut s, *j, jt, jr);
                }
            }

            if !big
                && grains > 1
                && cs.age > HOLDS
                && (speed > 700.0 || (speed > 45.0 && (on == SURF_FLOOR || on == SURF_STONE)))
            {
                hot[slot_u] = s;
                cold[slot_u] = cs;
                meta_s[slot_u] = sm;
                n_active = shatter_rock(
                    slot, hot, cold, meta_s, work, n_active, lying, n_lying, near_lying, pts, meta,
                    evs, cap,
                );
                fall_grid_dirty = true;
                order_intact = false;
                continue;
            }

            if speed > 45.0 {
                push_event(work, evs, EV_KNOCK, slot, on, 0, speed, s.x, s.y, 0.0);
            }

            if (sm.flags & FL_STILL) == 0 {
                sm.flags |= FL_STILL;
                cs.still_x = s.x;
                cs.still_y = s.y;
                cs.still_since = 0.0;
            } else {
                let sx = s.x - cs.still_x;
                let sy = s.y - cs.still_y;
                if sx * sx + sy * sy > 6.25 {
                    cs.still_x = s.x;
                    cs.still_y = s.y;
                    cs.still_since = 0.0;
                }
            }
            cs.still_since += dt;

            hot[slot_u] = s;
            cold[slot_u] = cs;
            meta_s[slot_u] = sm;

            if cs.still_since > 0.3 {
                if grains > 1 {
                    n_active = shatter_rock(
                        slot, hot, cold, meta_s, work, n_active, lying, n_lying, near_lying, pts,
                        meta, evs, cap,
                    );
                    fall_grid_dirty = true;
                    order_intact = false;
                    continue;
                }
                n_active = remove_active(work, n_active, slot);
                fall_grid_dirty = true;
                order_intact = false;
                push_event(work, evs, EV_REST, slot, 0, 0, s.x, s.y, 0.0, 0.0);
                if n_lying < cap {
                    lying[n_lying] = Pt { x: s.x, y: s.y };
                    let new_idx = n_lying as i32;
                    n_lying += 1;
                    if s.y - SIZE * 8.0 < top {
                        top = s.y - SIZE * 8.0;
                    }
                    if lying_grid_built {
                        grid_insert(work, ls_off, lh_off, ln_off, lying_gen, new_idx, s.x, s.y);
                    } else if n_lying > 16 {
                        lying_gen += 1;
                        if lying_gen >= 0x7fff_ff00 {
                            work[ls_off..ls_off + HASH_SIZE].fill(0);
                            lying_gen = 1;
                        }
                        for (m, lp) in lying[..n_lying].iter().enumerate() {
                            grid_insert(
                                work, ls_off, lh_off, ln_off, lying_gen, m as i32, lp.x, lp.y,
                            );
                        }
                        lying_grid_built = true;
                    }
                }
            }
        }
        left -= STEP;
    }

    work[0] = n_active as i32;
    work[2] = n_lying as i32;
    work[5] = lying_gen;
    work[6] = fall_gen;
    work[4]
}

#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: usize, align: usize) -> *mut u8 {
    unsafe {
        let a = align.max(1);
        let p = (HEAP_POS + a - 1) & !(a - 1);
        if p + len > HEAP_BYTES {
            return core::ptr::null_mut();
        }
        HEAP_POS = p + len;
        core::ptr::addr_of_mut!(HEAP.0).cast::<u8>().add(p)
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn tumble_step(
    seconds: f64,
    pts_ptr: *const Pt,
    pts_len: usize,
    meta_ptr: *const i32,
    meta_len: usize,
    forks_f_ptr: *const f64,
    forks_f_len: usize,
    jaws_ptr: *const JawBuf,
    jaws_len: usize,
    lying_ptr: *mut Pt,
    lying_len: usize,
    hot_ptr: *mut HotStone,
    hot_len: usize,
    cold_ptr: *mut ColdStone,
    cold_len: usize,
    meta_s_ptr: *mut StoneMeta,
    meta_s_len: usize,
    work_ptr: *mut i32,
    work_len: usize,
    evs_ptr: *mut Event,
    evs_len: usize,
    cap: i32,
) -> i32 {
    unsafe {
        let pts = if pts_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(pts_ptr, pts_len)
        };
        let meta = if meta_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(meta_ptr, meta_len)
        };
        let forks_f = if forks_f_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(forks_f_ptr, forks_f_len)
        };
        let jaws = if jaws_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(jaws_ptr, jaws_len)
        };
        let lying = if lying_len == 0 {
            &mut []
        } else {
            slice::from_raw_parts_mut(lying_ptr, lying_len)
        };
        let hot = if hot_len == 0 {
            &mut []
        } else {
            slice::from_raw_parts_mut(hot_ptr, hot_len)
        };
        let cold = if cold_len == 0 {
            &mut []
        } else {
            slice::from_raw_parts_mut(cold_ptr, cold_len)
        };
        let meta_s = if meta_s_len == 0 {
            &mut []
        } else {
            slice::from_raw_parts_mut(meta_s_ptr, meta_s_len)
        };
        let work = if work_len == 0 {
            &mut []
        } else {
            slice::from_raw_parts_mut(work_ptr, work_len)
        };
        let evs = if evs_len == 0 {
            &mut []
        } else {
            slice::from_raw_parts_mut(evs_ptr, evs_len)
        };
        tumble_step_impl(
            seconds,
            pts,
            meta,
            forks_f,
            jaws,
            lying,
            hot,
            cold,
            meta_s,
            work,
            evs,
            cap as usize,
        )
    }
}
