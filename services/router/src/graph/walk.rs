use rayon::prelude::*;
use rstar::{PointDistance, RTree, RTreeObject, AABB};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs;
use std::path::Path;
use std::time::Instant;

// ── Constants (matching Python walk_router.py) ──
const WALK_MPS: f64 = 1.35;
const SAFE_SNAP_RADIUS_M: f64 = 25.0;

const LAMBDAS: [f64; 7] = [0.0, 0.5, 1.0, 2.0, 4.0, 8.0, 20.0];
const TIER_EXTRA: [f64; 4] = [0.0, 0.10, 0.60, 1.40];
const K_CROSS: u8 = 3;
const K_CUT: u8 = 5;
const K_STATION: u8 = 6;
const K_SKYWALK: u8 = 7; // sheltered corridor / skywalk / PATH (exported by Python)
const TURN_FREE: f64 = 0.4363323129985824; // 25 deg
const TURN_FULL: f64 = 1.7453292519943295; // 100 deg
const TURN_COUNT: f64 = 0.7853981633974483; // 45 deg
const TURN_PEN_M: f64 = 14.0;
const CROSS_TURN_MULT: f64 = 2.5;
const CORRIDOR_MULT: f64 = 3.0;
const CORRIDOR_EXTRA_M: f64 = 700.0;
const HF: f64 = 0.95;
const DEV_TOL_M: f64 = 25.0;
const DEV_TOL_FRAC: f64 = 0.05;
const DEV_SPAN_MIN_M: f64 = 80.0;
const DEV_SPAN_FRAC: f64 = 0.12;
const DEV_CAP: f64 = 3.0;
const SHORT_UNRELIABLE_M: f64 = 12.0;
const RISK_MIN_PER_100M: f64 = 1.0;
const TURN_MIN: f64 = 0.1;
const CROSS_MIN: f64 = 0.15;
const WIGGLE_MIN_PER_100M: f64 = 0.4;
const RELIABLE_BUCKET_M: f64 = 25.0;

// ── Shelter (skywalk) preference ──
/// Extra minutes we accept to use a skywalk route: max(MIN, FRAC * fastest), capped, * weather mult.
const SHELTER_TOL_MIN: f64 = 3.0;
const SHELTER_TOL_FRAC: f64 = 0.30;
const SHELTER_TOL_MAX_MIN: f64 = 8.0;
/// Skywalk route must add at least this many sheltered metres vs the default winner,
/// otherwise the gap is "very little" and we don't bother.
const SHELTER_MIN_GAIN_M: f64 = 60.0;
/// Cost factor on sheltered edges in the dedicated shelter-biased search.
const SHELTER_DISCOUNT: f64 = 0.55;

#[derive(Debug, Clone, Copy)]
pub struct WalkEnv {
    pub weather_multiplier: f64,
    pub is_dark: bool,
}

impl Default for WalkEnv {
    fn default() -> Self {
        Self { weather_multiplier: 1.0, is_dark: false }
    }
}

// ── File readers ──
fn raw(dir: &Path, name: &str) -> Vec<u8> {
    fs::read(dir.join(format!("{name}.bin"))).unwrap_or_else(|e| panic!("{name}.bin: {e}"))
}
fn f64s(dir: &Path, n: &str) -> Vec<f64> {
    raw(dir, n).chunks_exact(8).map(|c| f64::from_le_bytes(c.try_into().unwrap())).collect()
}
fn f32s(dir: &Path, n: &str) -> Vec<f32> {
    raw(dir, n).chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
}
fn u32s(dir: &Path, n: &str) -> Vec<u32> {
    raw(dir, n).chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
}

// ── Lat/Lon -> UTM 17N (EPSG:32617) ──
pub fn utm17(lat: f64, lon: f64) -> [f64; 2] {
    let (a, f, k0) = (6378137.0_f64, 1.0 / 298.257223563, 0.9996);
    let e2 = f * (2.0 - f);
    let ep2 = e2 / (1.0 - e2);
    let phi = lat.to_radians();
    let lam = (lon + 81.0).to_radians();
    let (s, c, t) = (phi.sin(), phi.cos(), phi.tan());
    let n = a / (1.0 - e2 * s * s).sqrt();
    let tt = t * t;
    let cc = ep2 * c * c;
    let aa = c * lam;
    let (e4, e6) = (e2 * e2, e2 * e2 * e2);
    let m = a
        * ((1.0 - e2 / 4.0 - 3.0 * e4 / 64.0 - 5.0 * e6 / 256.0) * phi
            - (3.0 * e2 / 8.0 + 3.0 * e4 / 32.0 + 45.0 * e6 / 1024.0) * (2.0 * phi).sin()
            + (15.0 * e4 / 256.0 + 45.0 * e6 / 1024.0) * (4.0 * phi).sin()
            - (35.0 * e6 / 3072.0) * (6.0 * phi).sin());
    let x = k0
        * n
        * (aa
            + (1.0 - tt + cc) * aa.powi(3) / 6.0
            + (5.0 - 18.0 * tt + tt * tt + 72.0 * cc - 58.0 * ep2) * aa.powi(5) / 120.0)
        + 500_000.0;
    let y = k0
        * (m + n * t
            * (aa * aa / 2.0
                + (5.0 - tt + 9.0 * cc + 4.0 * cc * cc) * aa.powi(4) / 24.0
                + (61.0 - 58.0 * tt + tt * tt + 600.0 * cc - 330.0 * ep2) * aa.powi(6) / 720.0));
    [x, y]
}

// ── UTM 17N -> [lat, lon] ──
pub fn latlon17(x: f64, y: f64) -> [f64; 2] {
    let a: f64 = 6378137.0;
    let f: f64 = 1.0 / 298.257223563;
    let k0: f64 = 0.9996;
    let e2: f64 = f * (2.0 - f);
    let ep2: f64 = e2 / (1.0 - e2);
    let e1: f64 = (1.0 - (1.0 - e2).sqrt()) / (1.0 + (1.0 - e2).sqrt());

    let x = x - 500000.0;
    let m = y / k0;
    let mu = m / (a * (1.0 - e2 / 4.0 - 3.0 * e2 * e2 / 64.0 - 5.0 * e2 * e2 * e2 / 256.0));

    let phi1 = mu
        + (3.0 * e1 / 2.0 - 27.0 * e1 * e1 * e1 / 32.0) * (2.0 * mu).sin()
        + (21.0 * e1 * e1 / 16.0 - 55.0 * e1 * e1 * e1 / 32.0) * (4.0 * mu).sin()
        + (151.0 * e1 * e1 * e1 / 96.0) * (6.0 * mu).sin();

    let c1: f64 = ep2 * phi1.cos() * phi1.cos();
    let t1: f64 = phi1.tan() * phi1.tan();
    let n1: f64 = a / (1.0 - e2 * phi1.sin() * phi1.sin()).sqrt();
    let r1: f64 = a * (1.0 - e2) / (1.0 - e2 * phi1.sin() * phi1.sin()).powf(1.5);
    let d: f64 = x / (n1 * k0);

    let lat = phi1
        - (n1 * phi1.tan() / r1)
            * (d * d / 2.0
                - (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1 * c1 - 9.0 * ep2) * d.powi(4) / 24.0
                + (61.0 + 90.0 * t1 + 298.0 * c1 + 45.0 * t1 * t1 - 252.0 * ep2 - 3.0 * c1 * c1)
                    * d.powi(6) / 720.0);
    let lon = (d - (1.0 + 2.0 * t1 + c1) * d.powi(3) / 6.0
        + (5.0 - 2.0 * c1 + 28.0 * t1 - 3.0 * c1 * c1 + 8.0 * ep2 + 24.0 * t1 * t1)
            * d.powi(5) / 120.0)
        / phi1.cos();

    [lat.to_degrees(), lon.to_degrees() - 81.0]
}

#[inline(always)]
fn edist(a: [f64; 2], b: [f64; 2]) -> f64 {
    let (dx, dy) = (a[0] - b[0], a[1] - b[1]);
    (dx * dx + dy * dy).sqrt()
}

// ── Segment R-Tree ──
#[derive(Clone)]
struct Seg {
    a: [f64; 2],
    b: [f64; 2],
    edge: u32,
    idx: u32,
}

fn proj(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> (f64, f64) {
    let (abx, aby) = (b[0] - a[0], b[1] - a[1]);
    let l2 = abx * abx + aby * aby;
    let t = if l2 > 0.0 {
        (((p[0] - a[0]) * abx + (p[1] - a[1]) * aby) / l2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (qx, qy) = (a[0] + abx * t - p[0], a[1] + aby * t - p[1]);
    (t, qx * qx + qy * qy)
}
impl RTreeObject for Seg {
    type Envelope = AABB<[f64; 2]>;
    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners(self.a, self.b)
    }
}
impl PointDistance for Seg {
    fn distance_2(&self, p: &[f64; 2]) -> f64 {
        proj(self.a, self.b, *p).1
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Snap {
    pub edge: u32,
    pub frac: f64,
    pub dist: f64,
    pub pt: [f64; 2],
    pub idx: u32,
}

// ── A* heap item ──
struct HeapItem {
    f: f64,
    cnt: u64,
    g: f64,
    hh: u32,
    k2: i8,
}
impl PartialEq for HeapItem {
    fn eq(&self, o: &Self) -> bool {
        self.cnt == o.cnt
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, o: &Self) -> Ordering {
        o.f.total_cmp(&self.f).then(o.cnt.cmp(&self.cnt))
    }
}

// ── Reusable search buffers (one per thread) ──
#[derive(Default)]
struct Scratch {
    g: Vec<f64>,
    parent: Vec<i64>,
    stamp: Vec<u32>,
    cur: u32,
    heap: BinaryHeap<HeapItem>,
    // per-ROUTE cache of the deviation multiplier (shared by all lambda searches)
    dm: Vec<f64>,
    dm_stamp: Vec<u32>,
    rcur: u32,
}
thread_local! { static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default()); }

impl Scratch {
    fn begin(&mut self, nh: usize) {
        if self.g.len() < nh {
            self.g.resize(nh, 0.0);
            self.parent.resize(nh, 0);
            self.stamp.resize(nh, 0);
        }
        if self.cur == u32::MAX {
            self.stamp.fill(0);
            self.cur = 0;
        }
        self.cur += 1;
        self.heap.clear();
    }
    fn begin_route(&mut self, ne: usize) {
        if self.dm.len() < ne {
            self.dm.resize(ne, 0.0);
            self.dm_stamp.resize(ne, 0);
        }
        if self.rcur == u32::MAX {
            self.dm_stamp.fill(0);
            self.rcur = 0;
        }
        self.rcur += 1;
    }
    #[inline]
    fn dev_mult(&mut self, e: usize, f: impl FnOnce() -> f64) -> f64 {
        if self.dm_stamp[e] == self.rcur {
            self.dm[e]
        } else {
            let v = f();
            self.dm[e] = v;
            self.dm_stamp[e] = self.rcur;
            v
        }
    }
    #[inline]
    fn get(&self, h: u32) -> f64 {
        let i = h as usize;
        if self.stamp[i] == self.cur { self.g[i] } else { f64::INFINITY }
    }
    #[inline]
    fn set(&mut self, h: u32, g: f64, p: i64) {
        let i = h as usize;
        self.stamp[i] = self.cur;
        self.g[i] = g;
        self.parent[i] = p;
    }
}

#[derive(Clone, Debug)]
pub struct Anchor {
    e: u32,
    frac: f64,
    pt: [f64; 2],
    pub dist: f64,
    idx: u32,
    opts: [(u32, f64, Option<f64>); 2], // (node, metres along edge, heading at node)
}

fn heading_of(p: &[[f64; 2]]) -> Option<f64> {
    for k in (1..p.len()).rev() {
        let (dx, dy) = (p[k][0] - p[k - 1][0], p[k][1] - p[k - 1][1]);
        if dx * dx + dy * dy > 1e-6 {
            return Some(dy.atan2(dx));
        }
    }
    None
}
fn turn_angle(a: f64, b: f64) -> f64 {
    let tau = std::f64::consts::TAU;
    ((b - a + std::f64::consts::PI).rem_euclid(tau) - std::f64::consts::PI).abs()
}
fn turn_pen(a: f64, b: f64) -> f64 {
    let d = turn_angle(a, b);
    if d <= TURN_FREE {
        0.0
    } else {
        TURN_PEN_M * ((d - TURN_FREE) / (TURN_FULL - TURN_FREE)).min(1.0)
    }
}

struct Dev {
    on: bool,
    a: [f64; 2],
    dx: f64,
    dy: f64,
    direct: f64,
    tol: f64,
    span: f64,
}
impl Dev {
    fn new(s: [f64; 2], t: [f64; 2]) -> Self {
        let (dx, dy) = (t[0] - s[0], t[1] - s[1]);
        let direct = (dx * dx + dy * dy).sqrt();
        Dev {
            on: direct >= 50.0,
            a: s,
            dx,
            dy,
            direct,
            tol: DEV_TOL_M.max(DEV_TOL_FRAC * direct),
            span: DEV_SPAN_MIN_M.max(DEV_SPAN_FRAC * direct),
        }
    }
    #[inline]
    fn dist(&self, p: [f64; 2]) -> f64 {
        let u = (((p[0] - self.a[0]) * self.dx + (p[1] - self.a[1]) * self.dy)
            / (self.direct * self.direct))
            .clamp(0.0, 1.0);
        let (qx, qy) = (p[0] - (self.a[0] + u * self.dx), p[1] - (self.a[1] + u * self.dy));
        (qx * qx + qy * qy).sqrt()
    }
    fn mult(&self, g: &WalkGraph, e: usize) -> f64 {
        let d = 0.5 * (self.dist(g.nxy[g.u[e] as usize]) + self.dist(g.nxy[g.v[e] as usize]));
        let x = ((d - self.tol).max(0.0) / self.span).min(DEV_CAP);
        1.0 + x * x
    }
}

struct Found {
    cost: f64,
    k1: usize,
    k2: usize,
    chain: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct Access2 {
    pub stop_idx: u32,
    pub distance_m: f64,
    pub unreliable_m: f64,
    pub sheltered_m: f64,
    pub minutes: f64,
    pub geometry: Vec<[f64; 2]>, // [lat, lon] polyline
}

struct Cand {
    k1: usize,
    k2: usize,
    chain: Vec<u32>,
    dist: f64,
    unr: f64,
    sheltered_m: f64,
    minutes: f64,
    turns: u32,
    cross: u32,
    score: f64,
    geometry: Vec<[f64; 2]>, // filled for the winner only
}

/// Max path length (metres) that could still survive the tolerance filters,
/// given the fastest route found so far. Used to shrink the A* ellipse.
fn allowed_m(fastest_min: f64, wm: f64) -> f64 {
    let tol = 8.0f64.min(4.0f64.max(0.5 * fastest_min));
    let stol = (SHELTER_TOL_MIN.max(SHELTER_TOL_FRAC * fastest_min) * wm).min(SHELTER_TOL_MAX_MIN * wm);
    (fastest_min + tol.max(stol)) * 60.0 * WALK_MPS + 1.0
}

// ── Main WalkGraph ──
pub struct WalkGraph {
    u: Vec<u32>,
    v: Vec<u32>,
    length: Vec<f32>,
    tier: Vec<u8>,
    coords: Vec<f64>,
    offsets: Vec<u32>,
    adj_ptr: Vec<u32>,
    adj: Vec<(u32, u32)>,
    main_tree: RTree<Seg>,
    safe_tree: RTree<Seg>,
    kind: Vec<u8>,
    sheltered: Vec<bool>,
    any_sheltered: bool,
    pen: Vec<f32>,
    nxy: Vec<[f64; 2]>,
    wl: Vec<Vec<f32>>,
    dep: Vec<f64>,
    arr: Vec<f64>,
    stop_anchors: Vec<Option<Anchor>>,
}

impl WalkGraph {
    /// `stops[i] = (lat, lon)` in the same order as graph.stops (stop_idx).
    pub fn load(dir: impl AsRef<Path>, stops: &[(f64, f64)]) -> Self {
        let d = dir.as_ref();
        let nx = f64s(d, "nx");
        let ny = f64s(d, "ny");
        let u = u32s(d, "u");
        let v = u32s(d, "v");
        let length = f32s(d, "length");
        let mut tier = raw(d, "tier");
        let coords = f64s(d, "coords");
        let offsets = u32s(d, "offsets");
        let mult = f32s(d, "mult");
        let pen = f32s(d, "pen");
        let kind = raw(d, "kind");
        let n_nodes = nx.len();
        let ne = u.len();

        // Sheltered = station pathways + skywalks. They are never "unreliable"
        // and never get dark/weather penalties -> force tier 0.
        let sheltered: Vec<bool> =
            kind.iter().map(|&k| k == K_STATION || k == K_SKYWALK).collect();
        for e in 0..ne {
            if sheltered[e] {
                tier[e] = 0;
            }
        }
        let any_sheltered = sheltered.iter().any(|&b| b);

        // CSR adjacency
        let mut ptr = vec![0u32; n_nodes + 1];
        for e in 0..ne {
            ptr[u[e] as usize + 1] += 1;
            ptr[v[e] as usize + 1] += 1;
        }
        for i in 0..n_nodes {
            ptr[i + 1] += ptr[i];
        }
        let mut fill = ptr.clone();
        let mut adj = vec![(0u32, 0u32); 2 * ne];
        for e in 0..ne {
            let (a, b) = (u[e] as usize, v[e] as usize);
            adj[fill[a] as usize] = (b as u32, e as u32);
            fill[a] += 1;
            adj[fill[b] as usize] = (a as u32, e as u32);
            fill[b] += 1;
        }

        let build = |ids: &[u32]| {
            let mut segs = Vec::new();
            for &e in ids {
                let (s, t) = (offsets[e as usize] as usize, offsets[e as usize + 1] as usize);
                for i in 0..(t - s).saturating_sub(1) {
                    let a = [coords[2 * (s + i)], coords[2 * (s + i) + 1]];
                    let b = [coords[2 * (s + i + 1)], coords[2 * (s + i + 1) + 1]];
                    segs.push(Seg { a, b, edge: e, idx: i as u32 });
                }
            }
            RTree::bulk_load(segs)
        };
        let main_tree = build(&u32s(d, "main_ids"));
        let safe_tree = build(&u32s(d, "safe_main_ids"));

        let mut g = Self {
            u,
            v,
            length,
            tier,
            coords,
            offsets,
            adj_ptr: ptr,
            adj,
            main_tree,
            safe_tree,
            kind,
            sheltered,
            any_sheltered,
            pen: pen.clone(),
            nxy: nx.iter().zip(&ny).map(|(&x, &y)| [x, y]).collect(),
            wl: Vec::new(),
            dep: Vec::new(),
            arr: Vec::new(),
            stop_anchors: Vec::new(),
        };

        g.prepare(&mult, &pen);
        let snaps: Vec<Option<Snap>> =
            stops.iter().map(|&(la, lo)| g.snap_xy(utm17(la, lo))).collect();
        let anchors: Vec<Option<Anchor>> =
            snaps.into_iter().map(|s| s.map(|sn| g.make_anchor(sn))).collect();
        g.stop_anchors = anchors;
        g
    }

    fn prepare(&mut self, mult: &[f32], pen: &[f32]) {
        self.wl = LAMBDAS
            .iter()
            .map(|&lam| {
                (0..self.u.len())
                    .map(|e| {
                        (self.length[e] as f64
                            * mult[e] as f64
                            * (1.0 + TIER_EXTRA[self.tier[e] as usize] * lam)
                            + pen[e] as f64) as f32
                    })
                    .collect()
            })
            .collect();

        let ne = self.u.len();
        let (mut dep, mut arr) = (vec![0.0; 2 * ne], vec![0.0; 2 * ne]);
        for e in 0..ne {
            let (s, t) = (self.offsets[e] as usize, self.offsets[e + 1] as usize);
            let c = |i: usize| [self.coords[2 * i], self.coords[2 * i + 1]];
            let (p0, p1, q1, q0) =
                (c(s), c((s + 1).min(t - 1)), c(t.saturating_sub(2).max(s)), c(t - 1));
            let b_start = (p1[1] - p0[1]).atan2(p1[0] - p0[0]);
            let b_end = (q0[1] - q1[1]).atan2(q0[0] - q1[0]);
            dep[2 * e] = b_start;
            arr[2 * e] = b_end;
            dep[2 * e + 1] = b_end + std::f64::consts::PI;
            arr[2 * e + 1] = b_start + std::f64::consts::PI;
        }
        self.dep = dep;
        self.arr = arr;
    }

    fn snap_in(&self, tree: &RTree<Seg>, p: [f64; 2]) -> Option<Snap> {
        let s = tree.nearest_neighbor(&p)?;
        let (t, d2) = proj(s.a, s.b, p);
        let e = s.edge as usize;
        let (st, en) = (self.offsets[e] as usize, self.offsets[e + 1] as usize);
        let (mut cum, mut total, mut seg_len) = (0.0, 0.0, 0.0);
        for i in 0..(en - st - 1) {
            let (x0, y0) = (self.coords[2 * (st + i)], self.coords[2 * (st + i) + 1]);
            let (x1, y1) = (self.coords[2 * (st + i + 1)], self.coords[2 * (st + i + 1) + 1]);
            let l = (x1 - x0).hypot(y1 - y0);
            if (i as u32) < s.idx {
                cum += l;
            }
            if i as u32 == s.idx {
                seg_len = l;
            }
            total += l;
        }
        let frac = if total > 0.0 { (cum + t * seg_len) / total } else { 0.0 };
        let pt = [s.a[0] + (s.b[0] - s.a[0]) * t, s.a[1] + (s.b[1] - s.a[1]) * t];
        Some(Snap { edge: s.edge, frac, dist: d2.sqrt(), pt, idx: s.idx })
    }

    fn snap_xy(&self, p: [f64; 2]) -> Option<Snap> {
        let near = self.snap_in(&self.main_tree, p)?;
        if near.dist <= 3.0 {
            return Some(near);
        }
        if let Some(s) = self.snap_in(&self.safe_tree, p) {
            if s.dist <= SAFE_SNAP_RADIUS_M && s.dist < near.dist + 10.0 {
                return Some(s);
            }
        }
        Some(near)
    }

    fn make_anchor(&self, sn: Snap) -> Anchor {
        let e = sn.edge as usize;
        let (st, en) = (self.offsets[e] as usize, self.offsets[e + 1] as usize);
        let seg: Vec<[f64; 2]> =
            (st..en).map(|i| [self.coords[2 * i], self.coords[2 * i + 1]]).collect();
        let i = sn.idx as usize;
        let mut to_start = vec![sn.pt];
        to_start.extend(seg[..=i].iter().rev());
        let mut to_end = vec![sn.pt];
        to_end.extend(seg[i + 1..].iter());
        let len = self.length[e] as f64;
        Anchor {
            e: sn.edge,
            frac: sn.frac,
            pt: sn.pt,
            dist: sn.dist,
            idx: sn.idx,
            opts: [
                (self.u[e], sn.frac * len, heading_of(&to_start)),
                (self.v[e], (1.0 - sn.frac) * len, heading_of(&to_end)),
            ],
        }
    }

    #[inline]
    fn hh_of(&self, n: u32, e: u32) -> u32 {
        2 * e + (self.u[e as usize] != n) as u32
    }
    #[inline]
    fn hh_to(&self, hh: u32) -> u32 {
        let e = (hh >> 1) as usize;
        if hh & 1 == 0 { self.v[e] } else { self.u[e] }
    }

    /// A* over (edge, direction) states.
    /// `limit`  : ellipse bound on |s-n|+|n-t| (INFINITY = unbounded)
    /// `disc`   : cost factor on sheltered edges (1.0 = normal, <1 = prefer skywalks)
    #[allow(clippy::too_many_arguments)]
    fn search(
        &self,
        sc: &mut Scratch,
        s: &Anchor,
        t: &Anchor,
        lam: usize,
        limit: f64,
        dev: &Dev,
        env: &WalkEnv,
        disc: f64,
    ) -> Option<Found> {
        sc.begin(self.u.len() * 2);

        let wm = env.weather_multiplier.max(1.0);
        let dark = env.is_dark;
        let wl = &self.wl[lam];
        let hf = HF * disc.min(1.0);

        let wt = |sc: &mut Scratch, e: usize| -> f64 {
            let dm = if dev.on { sc.dev_mult(e, || dev.mult(self, e)) } else { 1.0 };
            let mut w = wl[e] as f64 * dm;
            if self.sheltered[e] {
                w *= disc;
            } else {
                if dark && self.tier[e] >= 2 {
                    w *= 1.5;
                }
                w *= wm;
            }
            w
        };

        let (se, te) = (s.e as usize, t.e as usize);
        let (wse, wte) = (wt(sc, se), wt(sc, te));
        let c2 = [t.frac * wte, (1.0 - t.frac) * wte];
        let tn = [t.opts[0].0, t.opts[1].0];
        let tk = |n: u32| {
            if n == tn[0] {
                Some(0usize)
            } else if n == tn[1] {
                Some(1)
            } else {
                None
            }
        };
        let (spt, tpt) = (s.pt, t.pt);
        let h = |n: u32| edist(self.nxy[n as usize], tpt);
        let bounded = limit.is_finite();
        let inside = |n: u32| {
            if !bounded {
                return true;
            }
            let p = self.nxy[n as usize];
            edist(p, spt) + edist(p, tpt) <= limit
        };
        let xmul = |e: u32| if self.kind[e as usize] == K_CROSS { CROSS_TURN_MULT } else { 1.0 };

        let mut cnt = 0u64;
        let mut zero: Option<(f64, usize, usize)> = None;

        for k1 in 0..2 {
            let (n1, _, hd) = s.opts[k1];
            let c1 = if k1 == 0 { s.frac } else { 1.0 - s.frac } * wse;
            if let Some(k) = tk(n1) {
                let tot = c1 + c2[k];
                if zero.map_or(true, |z| tot < z.0) {
                    zero = Some((tot, k1, k));
                }
            }
            for a in self.adj_ptr[n1 as usize]..self.adj_ptr[n1 as usize + 1] {
                let (nb, e) = self.adj[a as usize];
                if e as usize == se || e as usize == te || !inside(nb) {
                    continue;
                }
                let hh = self.hh_of(n1, e);
                let tp = hd.map_or(0.0, |h0| turn_pen(h0, self.dep[hh as usize]) * xmul(e));
                let g0 = c1 + tp + wt(sc, e as usize);
                if g0 < sc.get(hh) {
                    sc.set(hh, g0, -(k1 as i64 + 1));
                    cnt += 1;
                    sc.heap.push(HeapItem { f: g0 + hf * h(nb), cnt, g: g0, hh, k2: -1 });
                }
            }
        }

        let mut found: Option<Found> = None;
        while let Some(it) = sc.heap.pop() {
            if it.k2 >= 0 {
                let mut chain = Vec::new();
                let mut x = it.hh;
                let k1;
                loop {
                    chain.push(x);
                    let pv = sc.parent[x as usize];
                    if pv < 0 {
                        k1 = (-pv - 1) as usize;
                        break;
                    }
                    x = pv as u32;
                }
                chain.reverse();
                found = Some(Found { cost: it.g, k1, k2: it.k2 as usize, chain });
                break;
            }
            if it.g > sc.get(it.hh) {
                continue;
            }
            let v = self.hh_to(it.hh);
            if let Some(k) = tk(v) {
                cnt += 1;
                sc.heap.push(HeapItem {
                    f: it.g + c2[k],
                    cnt,
                    g: it.g + c2[k],
                    hh: it.hh,
                    k2: k as i8,
                });
            }
            let (a_in, rev) = (self.arr[it.hh as usize], it.hh ^ 1);
            for a in self.adj_ptr[v as usize]..self.adj_ptr[v as usize + 1] {
                let (n2, e2) = self.adj[a as usize];
                let h2 = self.hh_of(v, e2);
                if h2 == rev || e2 as usize == se || e2 as usize == te || !inside(n2) {
                    continue;
                }
                let ng = it.g + turn_pen(a_in, self.dep[h2 as usize]) * xmul(e2) + wt(sc, e2 as usize);
                if ng < sc.get(h2) {
                    sc.set(h2, ng, it.hh as i64);
                    cnt += 1;
                    sc.heap.push(HeapItem { f: ng + hf * h(n2), cnt, g: ng, hh: h2, k2: -1 });
                }
            }
        }
        match (zero, found) {
            (Some(z), f) if f.as_ref().map_or(true, |f| z.0 <= f.cost) => {
                Some(Found { cost: z.0, k1: z.1, k2: z.2, chain: vec![] })
            }
            (_, f) => f,
        }
    }

    /// True when the path (incl. both anchor edges) only uses tier-0 edges.
    /// Then higher lambdas cannot change the optimum -> stop the lambda loop.
    fn all_tier0(&self, s: &Anchor, t: &Anchor, f: &Found) -> bool {
        self.tier[s.e as usize] == 0
            && self.tier[t.e as usize] == 0
            && f.chain.iter().all(|&hh| self.tier[(hh >> 1) as usize] == 0)
    }

    /// Mean distance of the path's vertices from the straight line s->t (matches Python `_wiggle`).
    fn wiggle(&self, s: &Anchor, t: &Anchor, chain: &[u32]) -> f64 {
        let (ax, ay) = (s.pt[0], s.pt[1]);
        let (dx, dy) = (t.pt[0] - ax, t.pt[1] - ay);
        let l2 = dx * dx + dy * dy;
        if l2 < 1.0 {
            return 0.0;
        }
        let (mut sum, mut n) = (0.0f64, 0usize);
        let mut add = |x: f64, y: f64| {
            let u = (((x - ax) * dx + (y - ay) * dy) / l2).clamp(0.0, 1.0);
            let (qx, qy) = (x - (ax + u * dx), y - (ay + u * dy));
            sum += (qx * qx + qy * qy).sqrt();
            n += 1;
        };
        add(ax, ay);
        add(t.pt[0], t.pt[1]);
        for &hh in chain {
            let e = (hh >> 1) as usize;
            let (st, en) = (self.offsets[e] as usize, self.offsets[e + 1] as usize);
            for i in st..en {
                add(self.coords[2 * i], self.coords[2 * i + 1]);
            }
        }
        sum / n as f64
    }

    fn eval(&self, s: &Anchor, t: &Anchor, f: Found, env: &WalkEnv) -> Cand {
        let risky = |e: usize| self.tier[e] > 1;
        let mut pieces = vec![(risky(s.e as usize), s.opts[f.k1].1)];
        let mut sh = if self.sheltered[s.e as usize] { s.opts[f.k1].1 } else { 0.0 };
        let mut cross = 0u32;
        for &hh in &f.chain {
            let e = (hh >> 1) as usize;
            let l = self.length[e] as f64;
            pieces.push((risky(e), l));
            if self.sheltered[e] {
                sh += l;
            }
            if self.kind[e] == K_CROSS || (self.kind[e] == K_CUT && self.pen[e] > 0.0) {
                cross += 1;
            }
        }
        pieces.push((risky(t.e as usize), t.opts[f.k2].1));
        if self.sheltered[t.e as usize] {
            sh += t.opts[f.k2].1;
        }
        let merge = |v: Vec<(bool, f64)>| {
            let mut out: Vec<(bool, f64)> = Vec::new();
            for (r, m) in v {
                match out.last_mut() {
                    Some(l) if l.0 == r => l.1 += m,
                    _ => out.push((r, m)),
                }
            }
            out
        };
        let mut runs = merge(pieces);
        for r in runs.iter_mut() {
            if r.0 && r.1 < SHORT_UNRELIABLE_M {
                r.0 = false;
            }
        }
        let runs = merge(runs);
        let dist: f64 = runs.iter().map(|r| r.1).sum();
        let unr: f64 = runs.iter().filter(|r| r.0).map(|r| r.1).sum();
        let turns = f
            .chain
            .windows(2)
            .filter(|w| turn_angle(self.arr[w[0] as usize], self.dep[w[1] as usize]) >= TURN_COUNT)
            .count() as u32;
        let wig = self.wiggle(s, t, &f.chain);
        let minutes = dist / WALK_MPS / 60.0;

        // Weather only hurts the part of the walk that is outdoors.
        let wm = env.weather_multiplier.max(1.0);
        let exposed = (dist - sh).max(0.0);
        let eff_minutes = (sh + exposed * wm) / WALK_MPS / 60.0;
        let mut score = eff_minutes
            + RISK_MIN_PER_100M * unr / 100.0
            + TURN_MIN * turns as f64
            + CROSS_MIN * cross as f64
            + WIGGLE_MIN_PER_100M * wig / 100.0;
        if env.is_dark {
            score += unr / 50.0;
        }
        Cand {
            k1: f.k1,
            k2: f.k2,
            chain: f.chain,
            dist,
            unr,
            sheltered_m: sh,
            minutes,
            turns,
            cross,
            score,
            geometry: vec![],
        }
    }

    fn same_edge_geometry(&self, s: &Anchor, t: &Anchor) -> Vec<[f64; 2]> {
        let base = self.offsets[s.e as usize] as usize;
        let vtx = |i: usize| [self.coords[2 * (base + i)], self.coords[2 * (base + i) + 1]];
        let forward = s.frac <= t.frac;
        let (a, b) = if forward { (s, t) } else { (t, s) };
        let mut pts = vec![a.pt];
        for i in (a.idx as usize + 1)..=(b.idx as usize) {
            pts.push(vtx(i));
        }
        pts.push(b.pt);
        if !forward {
            pts.reverse();
        }
        pts.into_iter().map(|p| latlon17(p[0], p[1])).collect()
    }

    fn build_geometry(
        &self,
        s: &Anchor,
        t: &Anchor,
        k1: usize,
        k2: usize,
        chain: &[u32],
    ) -> Vec<[f64; 2]> {
        let mut pts: Vec<[f64; 2]> = Vec::new();
        let vtx = |i: usize| [self.coords[2 * i], self.coords[2 * i + 1]];

        // ── Source edge: s.pt → s.opts[k1].0 ──
        let (st_s, en_s) = (
            self.offsets[s.e as usize] as usize,
            self.offsets[s.e as usize + 1] as usize,
        );
        let i_s = s.idx as usize;
        pts.push(s.pt);
        if k1 == 0 {
            for j in (0..=i_s).rev() {
                pts.push(vtx(st_s + j));
            }
        } else {
            for j in (i_s + 1)..(en_s - st_s) {
                pts.push(vtx(st_s + j));
            }
        }

        // ── Chain edges (full interior) ──
        let mut cur = s.opts[k1].0;
        for &hh in chain {
            let e = (hh >> 1) as usize;
            let (st, en) = (self.offsets[e] as usize, self.offsets[e + 1] as usize);
            if self.u[e] == cur {
                for j in (st + 1)..en {
                    pts.push(vtx(j));
                }
                cur = self.v[e];
            } else {
                for j in (st..en - 1).rev() {
                    pts.push(vtx(j));
                }
                cur = self.u[e];
            }
        }

        // ── Target edge: t.opts[k2].0 → t.pt ──
        let (st_t, en_t) = (
            self.offsets[t.e as usize] as usize,
            self.offsets[t.e as usize + 1] as usize,
        );
        let i_t = t.idx as usize;
        let n_t = en_t - st_t;
        if k2 == 0 {
            for j in 1..=i_t {
                pts.push(vtx(st_t + j));
            }
        } else {
            for j in ((i_t + 1)..(n_t - 1)).rev() {
                pts.push(vtx(st_t + j));
            }
        }
        pts.push(t.pt);

        pts.into_iter().map(|p| latlon17(p[0], p[1])).collect()
    }

    /// Run one search variant and push the (deduplicated) candidate.
    /// Returns true if the lambda loop may stop early.
    #[allow(clippy::too_many_arguments)]
    fn try_variant(
        &self,
        sc: &mut Scratch,
        s: &Anchor,
        t: &Anchor,
        lam: usize,
        disc: f64,
        dev: &Dev,
        env: &WalkEnv,
        base_limit: f64,
        min_min: &mut f64,
        cands: &mut Vec<Cand>,
    ) -> bool {
        let wm = env.weather_multiplier.max(1.0);
        let tight = min_min.is_finite();
        let limit = if tight { base_limit.min(allowed_m(*min_min, wm)) } else { base_limit };
        let mut f = self.search(sc, s, t, lam, limit, dev, env, disc);
        // Unbounded fallback only for the very first search; later ones are
        // pointless outside the tolerance window anyway.
        if f.is_none() && !tight {
            f = self.search(sc, s, t, lam, f64::INFINITY, dev, env, disc);
        }
        let Some(f) = f else { return false };
        let tier0 = disc >= 1.0 && self.all_tier0(s, t, &f);
        let c = self.eval(s, t, f, env);
        if c.minutes < *min_min {
            *min_min = c.minutes;
        }
        if !cands.iter().any(|x| x.k1 == c.k1 && x.k2 == c.k2 && x.chain == c.chain) {
            cands.push(c);
        }
        tier0
    }

    fn route(&self, s: &Anchor, t: &Anchor, env: &WalkEnv) -> Option<Cand> {
        if s.e == t.e {
            let e = s.e as usize;
            let dist = (s.frac - t.frac).abs() * self.length[e] as f64;
            let unr = if self.tier[e] > 1 { dist } else { 0.0 };
            let sh = if self.sheltered[e] { dist } else { 0.0 };
            let minutes = dist / WALK_MPS / 60.0;
            return Some(Cand {
                k1: 0,
                k2: 0,
                chain: vec![],
                dist,
                unr,
                sheltered_m: sh,
                minutes,
                turns: 0,
                cross: 0,
                score: minutes + RISK_MIN_PER_100M * unr / 100.0,
                geometry: self.same_edge_geometry(s, t),
            });
        }

        let dev = Dev::new(s.pt, t.pt);
        let direct = edist(s.pt, t.pt);
        let base_limit = (direct * CORRIDOR_MULT).max(direct + CORRIDOR_EXTRA_M);
        let wm = env.weather_multiplier.max(1.0);

        let mut cands: Vec<Cand> = Vec::with_capacity(LAMBDAS.len() + 1);
        SCRATCH.with(|cell| {
            let mut guard = cell.borrow_mut();
            let sc: &mut Scratch = &mut *guard;
            sc.begin_route(self.u.len());
            let mut min_min = f64::INFINITY;

            for lam in 0..LAMBDAS.len() {
                let stop = self.try_variant(
                    sc, s, t, lam, 1.0, &dev, env, base_limit, &mut min_min, &mut cands,
                );
                if stop {
                    break;
                }
            }
            // Shelter-biased pass: guarantees a skywalk-heavy candidate exists.
            if self.any_sheltered {
                self.try_variant(
                    sc, s, t, 0, SHELTER_DISCOUNT, &dev, env, base_limit, &mut min_min, &mut cands,
                );
            }
        });

        let fastest = cands.iter().map(|c| c.minutes).fold(f64::INFINITY, f64::min);
        if !fastest.is_finite() {
            return None;
        }
        let tol = 8.0f64.min(4.0f64.max(0.5 * fastest));
        let bucket = |c: &Cand| (c.unr / RELIABLE_BUCKET_M).round();
        let mut best = cands
            .iter()
            .enumerate()
            .filter(|(_, c)| c.minutes - fastest <= tol)
            .min_by(|a, b| bucket(a.1).total_cmp(&bucket(b.1)).then(a.1.score.total_cmp(&b.1.score)))
            .map(|(i, _)| i)?;

        // Skywalk preference: don't skip it unless the gain is negligible.
        if self.any_sheltered {
            let stol = (SHELTER_TOL_MIN.max(SHELTER_TOL_FRAC * fastest) * wm)
                .min(SHELTER_TOL_MAX_MIN * wm);
            if let Some((i, c)) = cands
                .iter()
                .enumerate()
                .filter(|(_, c)| c.minutes - fastest <= stol)
                .max_by(|a, b| a.1.sheltered_m.total_cmp(&b.1.sheltered_m))
            {
                if c.sheltered_m - cands[best].sheltered_m >= SHELTER_MIN_GAIN_M {
                    best = i;
                }
            }
        }

        let mut best = cands.swap_remove(best);
        best.geometry = self.build_geometry(s, t, best.k1, best.k2, &best.chain); // winner only
        Some(best)
    }

    /// User location -> best walk to each stop. Call from async code via
    /// `tokio::task::block_in_place(|| walk.access_routes(...))`.
    pub fn access_routes(&self, lat: f64, lon: f64, stops: &[u32], env: WalkEnv) -> Vec<Access2> {
        let t0 = Instant::now();
        let Some(sn) = self.snap_xy(utm17(lat, lon)) else { return vec![] };
        let src = self.make_anchor(sn);

        let one = |&sidx: &u32| -> Option<Access2> {
            let t = self.stop_anchors.get(sidx as usize)?.as_ref()?;
            let c = self.route(&src, t, &env)?;
            let d = c.dist + src.dist + t.dist;
            Some(Access2 {
                stop_idx: sidx,
                distance_m: d,
                unreliable_m: c.unr,
                sheltered_m: c.sheltered_m,
                minutes: d / WALK_MPS / 60.0,
                geometry: c.geometry,
            })
        };
        let out: Vec<Access2> = if stops.len() >= 3 {
            stops.par_iter().filter_map(one).collect()
        } else {
            stops.iter().filter_map(one).collect()
        };
        tracing::debug!(us = t0.elapsed().as_micros() as u64, stops = stops.len(), "access_routes");
        out
    }

    /// Real graph walk between two arbitrary (lat, lon) points.
    pub fn walk_between(&self, a: (f64, f64), b: (f64, f64), env: WalkEnv) -> Option<Access2> {
        let sa = self.make_anchor(self.snap_xy(utm17(a.0, a.1))?);
        let sb = self.make_anchor(self.snap_xy(utm17(b.0, b.1))?);
        let c = self.route(&sa, &sb, &env)?;
        let d = c.dist + sa.dist + sb.dist;
        Some(Access2 {
            stop_idx: u32::MAX,
            distance_m: d,
            unreliable_m: c.unr,
            sheltered_m: c.sheltered_m,
            minutes: d / WALK_MPS / 60.0,
            geometry: c.geometry,
        })
    }
}