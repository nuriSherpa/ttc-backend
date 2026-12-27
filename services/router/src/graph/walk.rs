use rayon::prelude::*;
use rstar::{PointDistance, RTree, RTreeObject, AABB};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::collections::BinaryHeap;
use std::fs;
use std::path::Path;
use std::time::Instant;

mod bounds;
mod access;

/// Roll back both distance proofs without rebuilding the walking data.
pub(crate) fn proven_walk_skips() -> bool {
    const SKIP_PROVEN_WALKS: bool = true;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    SKIP_PROVEN_WALKS && *ON.get_or_init(|| {
        std::env::var("ROUTER_SKIP_PROVEN_WALKS").map_or(true, |v| v != "0")
    })
}

// ── Constants (matching Python walk_router.py) ──
const WALK_MPS: f64 = 1.35;
// Numerical tolerance for UTM conversion and OSM coordinate precision.
// Off-path legs require the versioned access index. Never change components.
const ON_PATH_M: f64 = 0.02;

const LAMBDAS: [f64; 7] = [0.0, 0.5, 1.0, 2.0, 4.0, 8.0, 20.0];
const TIER_EXTRA: [f64; 4] = [0.0, 0.10, 0.60, 1.40];
const K_CROSS: u8 = 3;
const K_CUT: u8 = 5;
const K_STATION: u8 = 6;
const K_SKYWALK: u8 = 7;
const TURN_FREE: f64 = 0.4363323129985824;
const TURN_FULL: f64 = 1.7453292519943295;
const TURN_COUNT: f64 = std::f64::consts::FRAC_PI_4;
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

// ── Speed / diagnostics ──
// Cheap relaxed counters, cumulative since start; logged when a call is slow.
static SEARCHES: AtomicU64 = AtomicU64::new(0);
static POPS: AtomicU64 = AtomicU64::new(0);
static FALLBACKS: AtomicU64 = AtomicU64::new(0);
static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

// ── Walk pool (add_walk_pool.py) ──
/// true: every walk search runs on one fixed rayon pool, so only
/// WALK_POOL_THREADS threads ever hold a (large) search buffer.
/// false: previous behaviour.
const USE_WALK_POOL: bool = true;
const WALK_POOL_THREADS: usize = 14;
/// A disconnected target otherwise forces the full search radius and wide retry.
const CHECK_COMPONENTS: bool = true;
/// Only a new target cost can change the shared search's stopping bound.
const REUSE_TARGET_BOUND: bool = true;
/// Turn penalties are nonnegative, so a losing edge cannot improve via a turn.
const SKIP_LOSING_TURNS: bool = true;
/// The comparison can repeat up to 15 full routes and never feeds the answer.
const COMPARE_OLD_SEARCH: bool = false;
/// Every Nth call also runs the old search and logs the differences. 0 = never.
const ONE_SEARCH_COMPARE_EVERY: u64 = 50;
/// false = always run every walk variant (old behaviour).
const SKIP_VARIANTS_WHEN_V0_SAFE: bool = true;
/// false = run the shelter search in all weather (old behaviour).
const SHELTER_ONLY_IN_BAD_WEATHER: bool = true;

fn walk_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(WALK_POOL_THREADS)
            .thread_name(|i| format!("walk-{i}"))
            .build()
            .expect("walk pool")
    })
}

/// Cached routes before the cache is cleared (bounds memory).
const ROUTE_CACHE_MAX: usize = 4096;
/// Hits need no large search buffers. Don't queue behind a cold OSM search.
const INLINE_WALK_HITS: bool = true;

/// When the corridor-limited search fails, retry once with a wide but FINITE
/// corridor. The old code searched the whole graph, which is extremely slow
/// when the target is unreachable.
const FALLBACK_MULT: f64 = 8.0;
const FALLBACK_EXTRA_M: f64 = 6000.0;

/// (source edge, source frac bits, target edge, target frac bits,
///  weather multiplier bits, flags)
type RouteKey = (u32, u64, u32, u64, u64, u8);

fn route_key(se: u32, sf: f64, te: u32, tf: f64, env: &WalkEnv) -> RouteKey {
    (
        se,
        sf.to_bits(),
        te,
        tf.to_bits(),
        env.weather_multiplier.to_bits(),
        (env.is_dark as u8) | ((env.avoid_steps as u8) << 1),
    )
}

struct CachedRoute {
    dist: f64,
    unr: f64,
    sheltered_m: f64,
    geometry: Vec<[f64; 2]>,
}

const SHELTER_TOL_MIN: f64 = 3.0;
const SHELTER_TOL_FRAC: f64 = 0.30;
const SHELTER_TOL_MAX_MIN: f64 = 8.0;
const SHELTER_MIN_GAIN_M: f64 = 60.0;
const SHELTER_DISCOUNT: f64 = 0.55;

#[derive(Debug, Clone, Copy)]
pub struct WalkEnv {
    pub weather_multiplier: f64,
    pub is_dark: bool,
    pub avoid_steps: bool,
}

impl Default for WalkEnv {
    fn default() -> Self {
        Self {
            weather_multiplier: 1.0,
            is_dark: false,
            avoid_steps: false,
        }
    }
}

// ── File readers ──
fn raw(dir: &Path, name: &str) -> Vec<u8> {
    fs::read(dir.join(format!("{name}.bin")))
        .unwrap_or_else(|e| panic!("{name}.bin: {e}"))
}

fn f64s(dir: &Path, n: &str) -> Vec<f64> {
    raw(dir, n)
        .chunks_exact(8)
        .map(|c| f64::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

fn f32s(dir: &Path, n: &str) -> Vec<f32> {
    raw(dir, n)
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

fn u32s(dir: &Path, n: &str) -> Vec<u32> {
    raw(dir, n)
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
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
            - (3.0 * e2 / 8.0 + 3.0 * e4 / 32.0 + 45.0 * e6 / 1024.0)
                * (2.0 * phi).sin()
            + (15.0 * e4 / 256.0 + 45.0 * e6 / 1024.0)
                * (4.0 * phi).sin()
            - (35.0 * e6 / 3072.0) * (6.0 * phi).sin());

    let x = k0
        * n
        * (aa
            + (1.0 - tt + cc) * aa.powi(3) / 6.0
            + (5.0 - 18.0 * tt + tt * tt + 72.0 * cc - 58.0 * ep2)
                * aa.powi(5)
                / 120.0)
        + 500_000.0;

    let y = k0
        * (m + n
            * t
            * (aa * aa / 2.0
                + (5.0 - tt + 9.0 * cc + 4.0 * cc * cc) * aa.powi(4) / 24.0
                + (61.0 - 58.0 * tt + tt * tt + 600.0 * cc - 330.0 * ep2)
                    * aa.powi(6)
                    / 720.0));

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
    let mu = m
        / (a
            * (1.0
                - e2 / 4.0
                - 3.0 * e2 * e2 / 64.0
                - 5.0 * e2 * e2 * e2 / 256.0));

    let phi1 = mu
        + (3.0 * e1 / 2.0 - 27.0 * e1 * e1 * e1 / 32.0) * (2.0 * mu).sin()
        + (21.0 * e1 * e1 / 16.0 - 55.0 * e1 * e1 * e1 / 32.0)
            * (4.0 * mu).sin()
        + (151.0 * e1 * e1 * e1 / 96.0) * (6.0 * mu).sin();

    let c1: f64 = ep2 * phi1.cos() * phi1.cos();
    let t1: f64 = phi1.tan() * phi1.tan();
    let n1: f64 = a / (1.0 - e2 * phi1.sin() * phi1.sin()).sqrt();
    let r1: f64 =
        a * (1.0 - e2) / (1.0 - e2 * phi1.sin() * phi1.sin()).powf(1.5);
    let d: f64 = x / (n1 * k0);

    let lat = phi1
        - (n1 * phi1.tan() / r1)
            * (d * d / 2.0
                - (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1 * c1 - 9.0 * ep2)
                    * d.powi(4)
                    / 24.0
                + (61.0
                    + 90.0 * t1
                    + 298.0 * c1
                    + 45.0 * t1 * t1
                    - 252.0 * ep2
                    - 3.0 * c1 * c1)
                    * d.powi(6)
                    / 720.0);

    let lon = (d
        - (1.0 + 2.0 * t1 + c1) * d.powi(3) / 6.0
        + (5.0 - 2.0 * c1 + 28.0 * t1 - 3.0 * c1 * c1 + 8.0 * ep2
            + 24.0 * t1 * t1)
            * d.powi(5)
            / 120.0)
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
        (((p[0] - a[0]) * abx + (p[1] - a[1]) * aby) / l2)
            .clamp(0.0, 1.0)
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
    input: [f64; 2],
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

// WALK_PROFILE_MS=0 logs every search. Unset avoids node marks and clock reads.
// One intersection can be expanded from several different incoming edges.
const PROFILE_WALK_SEARCH: bool = false;

fn profile_threshold() -> Option<u64> {
    static MS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MS.get_or_init(|| std::env::var("WALK_PROFILE_MS").ok()?.parse().ok())
}

struct SearchProfile {
    start: Instant,
    threshold_ms: u64,
    expanded: u64,
    nodes: u64,
}

impl SearchProfile {
    fn start(sc: &mut Scratch, n: usize) -> Option<Self> {
        if !PROFILE_WALK_SEARCH {
            return None;
        }
        let threshold_ms = profile_threshold()?;
        if sc.node_stamp.len() < n {
            sc.node_stamp.resize(n, 0);
        }
        Some(Self { start: Instant::now(), threshold_ms, expanded: 0, nodes: 0 })
    }

    #[inline]
    fn expand(&mut self, sc: &mut Scratch, v: u32) {
        self.expanded += 1;
        let mark = &mut sc.node_stamp[v as usize];
        if *mark != sc.cur {
            *mark = sc.cur;
            self.nodes += 1;
        }
    }

    fn finish(self, kind: &str, pops: u64, targets: usize, found: usize, limit: f64) {
        let elapsed = self.start.elapsed();
        if elapsed.as_millis() >= self.threshold_ms as u128 {
            tracing::info!(
                "WALK_SEARCH kind={kind} ms={:.3} nodes={} expanded={} pops={pops} targets={targets} found={found} limit={limit:.0}",
                elapsed.as_secs_f64() * 1000.0, self.nodes, self.expanded,
            );
        }
    }
}

// ── Reusable search buffers (one per thread) ──
// One primary stop projection and its retry share the exact same source,
// graph, environment and budget. Never share this across source snaps or tiers.
// A* may reuse Scratch between calls, so retain values rather than references.
#[derive(Default)]
struct WalkRetryCheckpoint {
    ready: bool,
    sequence: u64,
    // Settled directed edge, arrival node, distance and parent in pop order.
    settled: Vec<(u32, u32, f64, i64)>,
    // Live heap entries with their original insertion order and parent.
    frontier: Vec<(u32, u64, f64, i64)>,
}

#[derive(Default)]
struct Scratch {
    g: Vec<f64>,
    parent: Vec<i64>,
    stamp: Vec<u32>,
    node_stamp: Vec<u32>,
    cur: u32,
    heap: BinaryHeap<HeapItem>,
    dm: Vec<f64>,
    dm_stamp: Vec<u32>,
    rcur: u32,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

impl Scratch {
    fn begin(&mut self, nh: usize) {
        if self.g.len() < nh {
            self.g.resize(nh, 0.0);
            self.parent.resize(nh, 0);
            self.stamp.resize(nh, 0);
        }

        if self.cur == u32::MAX {
            self.stamp.fill(0);
            self.node_stamp.fill(0);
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
        if self.stamp[i] == self.cur {
            self.g[i]
        } else {
            f64::INFINITY
        }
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
    input: [f64; 2],
    e: u32,
    frac: f64,
    pt: [f64; 2],
    pub dist: f64,
    idx: u32,
    opts: [(u32, f64, Option<f64>); 2],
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
        let u = (((p[0] - self.a[0]) * self.dx
            + (p[1] - self.a[1]) * self.dy)
            / (self.direct * self.direct))
            .clamp(0.0, 1.0);

        let (qx, qy) = (
            p[0] - (self.a[0] + u * self.dx),
            p[1] - (self.a[1] + u * self.dy),
        );

        (qx * qx + qy * qy).sqrt()
    }

    fn mult(&self, g: &WalkGraph, e: usize) -> f64 {
        let d = 0.5
            * (self.dist(g.nxy[g.u[e] as usize])
                + self.dist(g.nxy[g.v[e] as usize]));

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
    pub geometry: Vec<[f64; 2]>,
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
    geometry: Vec<[f64; 2]>,
}

fn allowed_m(fastest_min: f64, wm: f64) -> f64 {
    let tol = 8.0f64.min(4.0f64.max(0.5 * fastest_min));
    let stol = (SHELTER_TOL_MIN.max(SHELTER_TOL_FRAC * fastest_min) * wm)
        .min(SHELTER_TOL_MAX_MIN * wm);

    (fastest_min + tol.max(stol)) * 60.0 * WALK_MPS + 1.0
}

// Label the undirected graph once. Including stairs is conservative even when
// steps are forbidden: a match never certifies a path, a mismatch rules it out.
fn component_ids(ptr: &[u32], adj: &[(u32, u32)]) -> Vec<u32> {
    let mut ids = vec![u32::MAX; ptr.len() - 1];
    let mut todo = Vec::new();
    for root in 0..ids.len() {
        if ids[root] != u32::MAX {
            continue;
        }
        ids[root] = root as u32;
        todo.push(root);
        while let Some(v) = todo.pop() {
            for &(n, _) in &adj[ptr[v] as usize..ptr[v + 1] as usize] {
                let n = n as usize;
                if ids[n] == u32::MAX {
                    ids[n] = root as u32;
                    todo.push(n);
                }
            }
        }
    }
    ids
}

/// Max distance for the last-resort straight-line attach. WALK_FALLBACK_SNAP_M=0 disables.
fn fallback_snap_m() -> f64 {
    static V: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("WALK_FALLBACK_SNAP_M")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(150.0)
    })
}

// ── Main WalkGraph ──
pub struct WalkGraph {
    u: Vec<u32>,
    v: Vec<u32>,
    length: Vec<f32>,
    tier: Vec<u8>,
    coords: Vec<f64>,
    offsets: Vec<u32>,
    components: Vec<u32>,
    bounds: Vec<[i32; 4]>,
    adj_ptr: Vec<u32>,
    adj: Vec<(u32, u32)>,
    main_tree: RTree<Seg>,
    access: Option<access::Index>,
    kind: Vec<u8>,
    sheltered: Vec<bool>,
    any_sheltered: bool,
    steps: Vec<bool>,
    pen: Vec<f32>,
    nxy: Vec<[f64; 2]>,
    wl: Vec<Vec<f32>>,
    dep: Vec<f64>,
    arr: Vec<f64>,
    stop_xy: Vec<[f64;2]>,
    stop_anchors: Vec<Option<Anchor>>,
    route_cache: Mutex<HashMap<RouteKey, Option<Arc<CachedRoute>>>>,
}

impl WalkGraph {
    pub fn load(dir: impl AsRef<Path>, stops: &[(f64, f64)]) -> Self {
        let root = dir.as_ref();
        let current = root.join("current");
        let pinned = if current.is_symlink() {
            current.canonicalize().expect("broken current-snap graph")
        } else {
            root.to_path_buf()
        };
        let d = pinned.as_path();
        for key in ["offsets", "kind", "xy", "doors", "lateral"] {
            assert!(d.join(format!("access_{key}.bin")).is_file(),
                    "Incomplete walking export at {:?}. Publish the indexed graph first.", d);
        }
        tracing::info!(dir = %d.display(), "WALK_ACCESS indexed graph");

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

        // Optional: one byte per edge. Missing file means no edges are stairs.
        let steps: Vec<bool> = fs::read(d.join("steps.bin"))
            .map(|bytes| bytes.into_iter().map(|b| b != 0).collect())
            .unwrap_or_default();

        let n_nodes = nx.len();
        let ne = u.len();

        // Sheltered = station pathways + skywalks.
        let sheltered: Vec<bool> = kind
            .iter()
            .map(|&k| k == K_STATION || k == K_SKYWALK)
            .collect();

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
                let (s, t) = (
                    offsets[e as usize] as usize,
                    offsets[e as usize + 1] as usize,
                );

                for i in 0..(t - s).saturating_sub(1) {
                    let a = [
                        coords[2 * (s + i)],
                        coords[2 * (s + i) + 1],
                    ];
                    let b = [
                        coords[2 * (s + i + 1)],
                        coords[2 * (s + i + 1) + 1],
                    ];

                    segs.push(Seg {
                        a,
                        b,
                        edge: e,
                        idx: i as u32,
                    });
                }
            }

            RTree::bulk_load(segs)
        };

        let main_tree = build(&u32s(d, "main_ids"));
        if !d.join("walk-v32.json").is_file() {
            tracing::warn!("Walking graph has no v32 manifest. Rebuild before serving routes.");
        }

        let mut g = Self {
            u,
            v,
            length,
            tier,
            coords,
            offsets,
            bounds: Vec::new(),
            components: if CHECK_COMPONENTS { component_ids(&ptr, &adj) } else { Vec::new() },
            adj_ptr: ptr,
            adj,
            main_tree,
            access: access::Index::load(d, ne),
            kind,
            sheltered,
            any_sheltered,
            steps,
            pen: pen.clone(),
            nxy: nx.iter().zip(&ny).map(|(&x, &y)| [x, y]).collect(),
            wl: Vec::new(),
            dep: Vec::new(),
            arr: Vec::new(),
            stop_xy: stops.iter().map(|&(lat,lon)| utm17(lat,lon)).collect(),
            stop_anchors: Vec::new(),
            route_cache: Mutex::new(HashMap::new()),
        };

        g.prepare(&mult, &pen);
        if proven_walk_skips() {
            let start = Instant::now();
            g.bounds = g.build_bounds();
            tracing::info!("WALK_BOUNDS nodes={} build_ms={}", g.bounds.len(), start.elapsed().as_millis());
        }

        let mut rejected: std::collections::BTreeMap<&'static str, usize> = std::collections::BTreeMap::new();
        // A stop may legitimately be on a smaller pedestrian network.
        // Keep its nearest checked projection. Retry against the trip only if needed.
        let snaps: Vec<Option<Snap>> = stops.iter().map(|&(la, lo)| {
            g.resolve(utm17(la, lo), true).map_err(|reason| {
                *rejected.entry(reason).or_insert(0usize) += 1;
            }).ok()
        }).collect();
        let connected = snaps.iter().flatten().count();
        tracing::info!(total=stops.len(), connected, ?rejected, "WALK_ACCESS");

        let anchors: Vec<Option<Anchor>> = snaps
            .into_iter()
            .map(|s| s.map(|sn| g.make_anchor(sn)))
            .collect();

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
            let (s, t) = (
                self.offsets[e] as usize,
                self.offsets[e + 1] as usize,
            );

            let c = |i: usize| [self.coords[2 * i], self.coords[2 * i + 1]];

            let (p0, p1, q1, q0) = (
                c(s),
                c((s + 1).min(t - 1)),
                c(t.saturating_sub(2).max(s)),
                c(t - 1),
            );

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

    fn project_segment(&self, s: &Seg, p: [f64; 2]) -> Option<Snap> {
        let (t, d2) = proj(s.a, s.b, p);
        let e = s.edge as usize;

        let (st, en) = (
            self.offsets[e] as usize,
            self.offsets[e + 1] as usize,
        );

        let (mut cum, mut total, mut seg_len) = (0.0, 0.0, 0.0);

        for i in 0..(en - st - 1) {
            let (x0, y0) = (
                self.coords[2 * (st + i)],
                self.coords[2 * (st + i) + 1],
            );
            let (x1, y1) = (
                self.coords[2 * (st + i + 1)],
                self.coords[2 * (st + i + 1) + 1],
            );

            let l = (x1 - x0).hypot(y1 - y0);

            if (i as u32) < s.idx {
                cum += l;
            }

            if i as u32 == s.idx {
                seg_len = l;
            }

            total += l;
        }

        let frac = if total > 0.0 {
            (cum + t * seg_len) / total
        } else {
            0.0
        };

        let pt = [
            s.a[0] + (s.b[0] - s.a[0]) * t,
            s.a[1] + (s.b[1] - s.a[1]) * t,
        ];

        Some(Snap {
            input: p,
            edge: s.edge,
            frac,
            dist: d2.sqrt(),
            pt,
            idx: s.idx,
        })
    }

    fn snap_limit(stop: bool) -> f64 {
        if stop { return 40.; }
        let n = fallback_snap_m();
        if n.is_finite() { n.clamp(10., 150.) } else { 60. }
    }

    fn network_id(&self, edge: u32) -> u32 {
        if self.components.is_empty() { return 0; }
        self.components[self.u[edge as usize] as usize]
    }

    // Keep physical offset separately for address pins moved to the path.
    // Only checked terminal legs qualify. Never add links between networks.
    fn checked_snaps(&self, p: [f64; 2], stop: bool, cap: usize)
        -> Result<Vec<(Snap, f64)>, &'static str>
    {
        self.local_path_choices(p, stop, cap, true)
    }

    fn local_path_choices(&self, p: [f64; 2], stop: bool, cap: usize, distinct: bool)
        -> Result<Vec<(Snap, f64)>, &'static str>
    {
        match self.path_choices(p, stop, cap, distinct, false) {
            Err(_) if !stop => {
                let found = self.path_choices(p, stop, cap, distinct, true);
                if found.is_ok() { tracing::warn!("WALK_FALLBACK used nearest path"); }
                found
            }
            strict => strict,
        }
    }

    fn path_choices(&self, p: [f64; 2], stop: bool, cap: usize, distinct: bool, relaxed: bool)
        -> Result<Vec<(Snap, f64)>, &'static str>
    {
        if !p.iter().all(|v| v.is_finite()) { return Err("invalid_coordinate"); }
        let limit = Self::snap_limit(stop);
        let mut result: Vec<(Snap, f64)> = Vec::new();
        let mut edges = std::collections::HashSet::new();
        let mut reason = "distance";
        for (seg, d2) in self.main_tree.nearest_neighbor_iter_with_distance_2(&p) {
            if d2 > limit * limit || (!distinct && d2 > 25. * 25.) { break; }
            if result.len() >= cap && d2.sqrt() > result[cap-1].1 { break; }
            if edges.contains(&seg.edge) { continue; }
            let id = self.network_id(seg.edge);
            if distinct && result.iter().any(|(s, d)| self.network_id(s.edge) == id
                    && (*d < d2.sqrt() || s.edge <= seg.edge)) { continue; }
            let mut snap = self.project_segment(seg, p).ok_or("no_path")?;
            let offset = snap.dist;
            if offset > ON_PATH_M {
                let idx = self.access.as_ref().ok_or("missing_index")?;
                match idx.terminal(p, snap, stop) {
                    Err(msg) => { if !(relaxed && msg == "barrier" && !idx.crosses_hard(p, snap.pt)) { reason = msg; continue; } }
                    Ok(true) => { snap.input = snap.pt; snap.dist = 0.; }
                    Ok(false) => {}
                }
            }
            if distinct { result.retain(|(s, _)| self.network_id(s.edge) != id); }
            if !stop {
                snap.input = snap.pt;
                snap.dist = 0.;
            }
            edges.insert(seg.edge);
            result.push((snap, offset));
            result.sort_by(|a,b| a.1.total_cmp(&b.1).then(a.0.edge.cmp(&b.0.edge)));
            result.truncate(cap);
        }
        if result.is_empty() { Err(reason) } else { Ok(result) }
    }

    fn resolve(&self, p: [f64; 2], stop: bool) -> Result<Snap, &'static str> {
        Ok(self.checked_snaps(p, stop, 1)?[0].0)
    }

    pub(crate) fn access_reason(&self, lat: f64, lon: f64) -> &'static str {
        let p = utm17(lat, lon);
        match self.resolve(p, false) {
            Ok(_) => "attached",
            Err(reason) => {
                if p.iter().all(|v| v.is_finite()) {
                    let nearest_m = self.main_tree.nearest_neighbor_iter_with_distance_2(&p)
                        .next().map(|(_, d2)| d2.sqrt().round());
                    tracing::info!(reason, ?nearest_m, limit_m = Self::snap_limit(false),
                                   "WALK_ACCESS no validated connector");
                }
                reason
            }
        }
    }

    fn snap_xy(&self, p: [f64; 2]) -> Option<Snap> {
        self.resolve(p, false).ok()
    }

    fn shared_snaps(&self, left: &[(Snap, f64)], right: &[(Snap, f64)]) -> Option<(Snap, Snap)> {
        let mut best = None;
        let mut cost = f64::INFINITY;
        for &(a, da) in left {
            for &(b, db) in right {
                if da + db < cost && self.network_id(a.edge) == self.network_id(b.edge) {
                    best = Some((a, b));
                    cost = da + db;
                }
            }
        }
        best
    }

    fn direct_snaps(&self, p: [f64; 2], q: [f64; 2]) -> Option<(Snap, Snap)> {
        let a = self.snap_xy(p)?;
        let b = self.snap_xy(q)?;
        if self.network_id(a.edge) == self.network_id(b.edge) { return Some((a,b)); }
        self.shared_snaps(&self.checked_snaps(p, false, 16).ok()?,
                          &self.checked_snaps(q, false, 16).ok()?)
    }

    fn make_anchor(&self, sn: Snap) -> Anchor {
        let e = sn.edge as usize;

        let (st, en) = (
            self.offsets[e] as usize,
            self.offsets[e + 1] as usize,
        );

        let seg: Vec<[f64; 2]> = (st..en)
            .map(|i| [self.coords[2 * i], self.coords[2 * i + 1]])
            .collect();

        let i = sn.idx as usize;

        let mut to_start = vec![sn.pt];
        to_start.extend(seg[..=i].iter().rev());

        let mut to_end = vec![sn.pt];
        to_end.extend(seg[i + 1..].iter());

        let len = self.length[e] as f64;

        Anchor {
            input: sn.input,
            e: sn.edge,
            frac: sn.frac,
            pt: sn.pt,
            dist: sn.dist,
            idx: sn.idx,
            opts: [
                (self.u[e], sn.frac * len, heading_of(&to_start)),
                (
                    self.v[e],
                    (1.0 - sn.frac) * len,
                    heading_of(&to_end),
                ),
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
        if hh & 1 == 0 {
            self.v[e]
        } else {
            self.u[e]
        }
    }

    /// A* over (edge, direction) states.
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
        wide_retry: bool,
    ) -> Option<Found> {
        sc.begin(self.u.len() * 2);
        SEARCHES.fetch_add(1, AtomicOrdering::Relaxed);
        let mut pops = 0u64;
        let mut profile = SearchProfile::start(sc, self.nxy.len());

        let wm = env.weather_multiplier.max(1.0);
        let dark = env.is_dark;
        let avoid_steps = env.avoid_steps;
        let wl = &self.wl[lam];
        let hf = HF * disc.min(1.0);

        let wt = |sc: &mut Scratch, e: usize| -> f64 {
            // Stair edges are effectively blocked when avoidance is enabled.
            if avoid_steps && self.steps.get(e).copied().unwrap_or(false) {
                return 1.0e7;
            }

            let dm = if dev.on {
                sc.dev_mult(e, || dev.mult(self, e))
            } else {
                1.0
            };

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
                Some(1usize)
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

        let xmul = |e: u32| {
            if self.kind[e as usize] == K_CROSS {
                CROSS_TURN_MULT
            } else {
                1.0
            }
        };

        let mut cnt = 0u64;
        let mut zero: Option<(f64, usize, usize)> = None;

        for k1 in 0..2 {
            let (n1, _, hd) = s.opts[k1];

            let c1 = (if k1 == 0 {
                s.frac
            } else {
                1.0 - s.frac
            }) * wse;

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

                // Avoid expanding stair edges at all.
                if avoid_steps && self.steps.get(e as usize).copied().unwrap_or(false) {
                    continue;
                }

                let hh = self.hh_of(n1, e);
                let tp = hd.map_or(0.0, |h0| {
                    turn_pen(h0, self.dep[hh as usize]) * xmul(e)
                });

                let g0 = c1 + tp + wt(sc, e as usize);

                if g0 < sc.get(hh) {
                    sc.set(hh, g0, -(k1 as i64 + 1));
                    cnt += 1;

                    sc.heap.push(HeapItem {
                        f: g0 + hf * h(nb),
                        cnt,
                        g: g0,
                        hh,
                        k2: -1,
                    });
                }
            }
        }

        let mut found: Option<Found> = None;

        while let Some(it) = sc.heap.pop() {
            pops += 1;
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

                found = Some(Found {
                    cost: it.g,
                    k1,
                    k2: it.k2 as usize,
                    chain,
                });

                break;
            }

            if it.g > sc.get(it.hh) {
                continue;
            }

            let v = self.hh_to(it.hh);
            if let Some(p) = profile.as_mut() {
                p.expand(sc, v);
            }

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

                if h2 == rev
                    || e2 as usize == se
                    || e2 as usize == te
                    || (!SKIP_LOSING_TURNS && !inside(n2))
                {
                    continue;
                }

                // Never traverse a stair edge when avoidance is enabled.
                if avoid_steps && self.steps.get(e2 as usize).copied().unwrap_or(false) {
                    continue;
                }

                let weight = wt(sc, e2 as usize);
                let old = sc.get(h2);
                if SKIP_LOSING_TURNS && (it.g + weight >= old || !inside(n2)) {
                    continue;
                }
                let ng = it.g + turn_pen(a_in, self.dep[h2 as usize]) * xmul(e2) + weight;

                if ng < old {
                    sc.set(h2, ng, it.hh as i64);
                    cnt += 1;

                    sc.heap.push(HeapItem {
                        f: ng + hf * h(n2),
                        cnt,
                        g: ng,
                        hh: h2,
                        k2: -1,
                    });
                }
            }
        }

        POPS.fetch_add(pops, AtomicOrdering::Relaxed);
        if let Some(p) = profile {
            let kind = if wide_retry {
                "astar_wide"
            } else if disc < 1.0 {
                "astar_shelter"
            } else if lam == 0 {
                "astar_base"
            } else {
                "astar_variant"
            };
            p.finish(kind, pops, 1, usize::from(zero.is_some() || found.is_some()), limit);
        }

        match (zero, found) {
            (Some(z), f) if f.as_ref().map_or(true, |f| z.0 <= f.cost) => {
                Some(Found {
                    cost: z.0,
                    k1: z.1,
                    k2: z.2,
                    chain: vec![],
                })
            }
            (_, f) => f,
        }
    }

    fn all_tier0(&self, s: &Anchor, t: &Anchor, f: &Found) -> bool {
        self.tier[s.e as usize] == 0
            && self.tier[t.e as usize] == 0
            && f.chain
                .iter()
                .all(|&hh| self.tier[(hh >> 1) as usize] == 0)
    }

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
            let (st, en) = (
                self.offsets[e] as usize,
                self.offsets[e + 1] as usize,
            );

            for i in st..en {
                add(self.coords[2 * i], self.coords[2 * i + 1]);
            }
        }

        sum / n as f64
    }

    fn eval(&self, s: &Anchor, t: &Anchor, f: Found, env: &WalkEnv) -> Cand {
        let risky = |e: usize| self.tier[e] > 1;

        let mut pieces = vec![(risky(s.e as usize), s.opts[f.k1].1)];
        let mut sh = if self.sheltered[s.e as usize] {
            s.opts[f.k1].1
        } else {
            0.0
        };

        let mut cross = 0u32;

        for &hh in &f.chain {
            let e = (hh >> 1) as usize;
            let l = self.length[e] as f64;

            pieces.push((risky(e), l));

            if self.sheltered[e] {
                sh += l;
            }

            if self.kind[e] == K_CROSS
                || (self.kind[e] == K_CUT && self.pen[e] > 0.0)
            {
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
            .filter(|w| {
                turn_angle(self.arr[w[0] as usize], self.dep[w[1] as usize])
                    >= TURN_COUNT
            })
            .count() as u32;

        let wig = self.wiggle(s, t, &f.chain);
        let minutes = dist / WALK_MPS / 60.0;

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
        let vtx = |i: usize| {
            [
                self.coords[2 * (base + i)],
                self.coords[2 * (base + i) + 1],
            ]
        };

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

        pts.into_iter()
            .map(|p| latlon17(p[0], p[1]))
            .collect()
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

        let mut cur = s.opts[k1].0;

        for &hh in chain {
            let e = (hh >> 1) as usize;
            let (st, en) = (
                self.offsets[e] as usize,
                self.offsets[e + 1] as usize,
            );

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

        pts.into_iter()
            .map(|p| latlon17(p[0], p[1]))
            .collect()
    }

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
        unreachable: &mut bool,
    ) -> bool {
        let wm = env.weather_multiplier.max(1.0);
        let tight = min_min.is_finite();

        let limit = if tight {
            base_limit.min(allowed_m(*min_min, wm))
        } else {
            base_limit
        };

        let mut f = self.search(sc, s, t, lam, limit, dev, env, disc, false);

        if f.is_none() && !tight {
            FALLBACKS.fetch_add(1, AtomicOrdering::Relaxed);
            let wide = (dev.direct * FALLBACK_MULT).max(dev.direct + FALLBACK_EXTRA_M);
            f = self.search(sc, s, t, lam, wide, dev, env, disc, true);
            if f.is_none() {
                // Reachability does not depend on lambda or the shelter
                // discount, so no later variant can succeed either.
                *unreachable = true;
            }
        }

        let Some(f) = f else {
            return false;
        };

        let tier0 = disc >= 1.0 && self.all_tier0(s, t, &f);

        // Within one route, eval uses the same anchors and environment.
        // A repeated chain already contributed its minutes to min_min.
        // Search cost can vary by lambda, so it is not part of path identity.
        if cands
            .iter()
            .any(|x| x.k1 == f.k1 && x.k2 == f.k2 && x.chain == f.chain)
        {
            return tier0;
        }

        let c = self.eval(s, t, f, env);
        if c.minutes < *min_min {
            *min_min = c.minutes;
        }
        cands.push(c);
        tier0
    }

    fn disconnected(&self, s: &Anchor, t: &Anchor) -> bool {
        CHECK_COMPONENTS
            && self.components[s.opts[0].0 as usize] != self.components[t.opts[0].0 as usize]
    }

    fn route(&self, s: &Anchor, t: &Anchor, env: &WalkEnv) -> Option<Cand> {
        if self.disconnected(s, t) {
            return None;
        }
        // VARIANT_STATS (add_variant_stats.py): last slot is the shelter variant.
        const NV: usize = LAMBDAS.len() + 1;
        const ZERO: AtomicU64 = AtomicU64::new(0);
        static ROUTES: AtomicU64 = AtomicU64::new(0);
        static RUNS: [AtomicU64; NV] = [ZERO; NV];
        static US: [AtomicU64; NV] = [ZERO; NV];
        static FOUND: [AtomicU64; NV] = [ZERO; NV];
        static CHOSEN: [AtomicU64; NV] = [ZERO; NV];

        // Records one variant run and which new paths it was first to find.
        let done = |v: usize, t0: Instant, n_cands: usize, found_by: &mut Vec<usize>| {
            RUNS[v].fetch_add(1, AtomicOrdering::Relaxed);
            US[v].fetch_add(t0.elapsed().as_micros() as u64, AtomicOrdering::Relaxed);
            while found_by.len() < n_cands {
                found_by.push(v);
                FOUND[v].fetch_add(1, AtomicOrdering::Relaxed);
            }
        };

        // Same-edge routes bypass A*. Reject them explicitly if that edge is a stair.
        if env.avoid_steps && s.e == t.e {
            if self.steps.get(s.e as usize).copied().unwrap_or(false) {
                return None;
            }
        }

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

        // If either endpoint lies on a stair edge, no stair-free route is possible
        // using this snap. Return None rather than silently traversing the stair.
        if env.avoid_steps {
            let source_is_steps = self.steps.get(s.e as usize).copied().unwrap_or(false);
            let target_is_steps = self.steps.get(t.e as usize).copied().unwrap_or(false);

            if source_is_steps || target_is_steps {
                return None;
            }
        }

        let dev = Dev::new(s.pt, t.pt);
        let direct = edist(s.pt, t.pt);
        let base_limit = (direct * CORRIDOR_MULT).max(direct + CORRIDOR_EXTRA_M);
        let wm = env.weather_multiplier.max(1.0);

        let mut cands: Vec<Cand> = Vec::with_capacity(LAMBDAS.len() + 1);

        let mut found_by: Vec<usize> = Vec::new();

        SCRATCH.with(|cell| {
            let mut guard = cell.borrow_mut();
            let sc: &mut Scratch = &mut *guard;

            sc.begin_route(self.u.len());
            let mut min_min = f64::INFINITY;
            let mut unreachable = false;

            for lam in 0..LAMBDAS.len() {
                let t0 = Instant::now();
                let stop = self.try_variant(
                    sc,
                    s,
                    t,
                    lam,
                    1.0,
                    &dev,
                    env,
                    base_limit,
                    &mut min_min,
                    &mut cands,
                    &mut unreachable,
                );

                done(lam, t0, cands.len(), &mut found_by);

                if SKIP_VARIANTS_WHEN_V0_SAFE
                    && lam == 0
                    && cands
                        .first()
                        .map_or(false, |c| (c.unr / RELIABLE_BUCKET_M).round() == 0.0)
                {
                    break;
                }

                if stop || unreachable {
                    break;
                }
            }

            if self.any_sheltered
                && !unreachable
                && (!SHELTER_ONLY_IN_BAD_WEATHER || env.weather_multiplier > 1.0)
            {
                let t0 = Instant::now();
                self.try_variant(
                    sc,
                    s,
                    t,
                    0,
                    SHELTER_DISCOUNT,
                    &dev,
                    env,
                    base_limit,
                    &mut min_min,
                    &mut cands,
                    &mut unreachable,
                );
                done(NV - 1, t0, cands.len(), &mut found_by);
            }
        });

        let fastest = cands
            .iter()
            .map(|c| c.minutes)
            .fold(f64::INFINITY, f64::min);

        if !fastest.is_finite() {
            return None;
        }

        let tol = 8.0f64.min(4.0f64.max(0.5 * fastest));
        let bucket = |c: &Cand| (c.unr / RELIABLE_BUCKET_M).round();

        let mut best = cands
            .iter()
            .enumerate()
            .filter(|(_, c)| c.minutes - fastest <= tol)
            .min_by(|a, b| {
                bucket(a.1)
                    .total_cmp(&bucket(b.1))
                    .then(a.1.score.total_cmp(&b.1.score))
            })
            .map(|(i, _)| i)?;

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

        // VARIANT_GAIN: how much better is a non-v0 winner than v0's path?
        {
            static ALL: AtomicU64 = AtomicU64::new(0);
            static OTHER: AtomicU64 = AtomicU64::new(0);
            static SAFER: AtomicU64 = AtomicU64::new(0);
            static SHORT25: AtomicU64 = AtomicU64::new(0);
            static SHORT100: AtomicU64 = AtomicU64::new(0);
            if found_by[0] == 0 && found_by[best] != 0 {
                OTHER.fetch_add(1, AtomicOrdering::Relaxed);
                let gain_m = cands[0].dist - cands[best].dist;
                if bucket(&cands[best]) < bucket(&cands[0]) {
                    SAFER.fetch_add(1, AtomicOrdering::Relaxed);
                } else if gain_m >= 100.0 {
                    SHORT100.fetch_add(1, AtomicOrdering::Relaxed);
                } else if gain_m >= 25.0 {
                    SHORT25.fetch_add(1, AtomicOrdering::Relaxed);
                }
            }
            let n = ALL.fetch_add(1, AtomicOrdering::Relaxed) + 1;
            if n % 10_000 == 0 {
                tracing::info!(
                    "VARIANT_GAIN routes={n} other_won={} safer={} shorter_100m={} shorter_25m={}",
                    OTHER.load(AtomicOrdering::Relaxed),
                    SAFER.load(AtomicOrdering::Relaxed),
                    SHORT100.load(AtomicOrdering::Relaxed),
                    SHORT25.load(AtomicOrdering::Relaxed),
                );
            }
        }

        CHOSEN[found_by[best]].fetch_add(1, AtomicOrdering::Relaxed);
        let total = ROUTES.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        if total % 10_000 == 0 {
            let mut line = format!("VARIANT_STATS routes={total}");
            for v in 0..NV {
                let runs = RUNS[v].load(AtomicOrdering::Relaxed);
                let name = if v == NV - 1 { "shelter".to_string() } else { format!("v{v}") };
                line.push_str(&format!(
                    " | {name} runs={runs} avg_us={} total_ms={} found={} chosen={}",
                    US[v].load(AtomicOrdering::Relaxed) / runs.max(1),
                    US[v].load(AtomicOrdering::Relaxed) / 1000,
                    FOUND[v].load(AtomicOrdering::Relaxed),
                    CHOSEN[v].load(AtomicOrdering::Relaxed),
                ));
            }
            tracing::info!("{}", line);
        }

        let mut best = cands.swap_remove(best);

        // Final safety validation: don't return a route containing a stair edge.
        if env.avoid_steps {
            let has_steps = |e: usize| self.steps.get(e).copied().unwrap_or(false);

            if has_steps(s.e as usize)
                || has_steps(t.e as usize)
                || best
                    .chain
                    .iter()
                    .any(|&hh| has_steps((hh >> 1) as usize))
            {
                return None;
            }
        }

        best.geometry = self.build_geometry(s, t, best.k1, best.k2, &best.chain);
        Some(best)
    }

    /// `route()` with a cache. Identical (source, target, env) requests, such
    /// as the app polling /plan with the same origin and destination, skip the
    /// search entirely. Failed searches are cached too: they are the slowest.
    fn route_cached(&self, s: &Anchor, t: &Anchor, env: &WalkEnv) -> Option<Arc<CachedRoute>> {
        let key = route_key(s.e, s.frac, t.e, t.frac, env);

        if let Ok(cache) = self.route_cache.lock() {
            if let Some(hit) = cache.get(&key) {
                CACHE_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                return hit.clone();
            }
        }
        CACHE_MISSES.fetch_add(1, AtomicOrdering::Relaxed);

        let result = self.route(s, t, env).map(|c| {
            Arc::new(CachedRoute {
                dist: c.dist,
                unr: c.unr,
                sheltered_m: c.sheltered_m,
                geometry: c.geometry,
            })
        });

        if let Ok(mut cache) = self.route_cache.lock() {
            if cache.len() >= ROUTE_CACHE_MAX {
                cache.clear();
            }
            cache.insert(key, result.clone());
        }
        result
    }

    /// Dijkstra from `src` to every stop at once (lambda 0, no deviation
    /// penalty). A stop is redone with `route()` if it is not reached or its
    /// path has unreliable distance.
    fn access_one_search(
        &self,
        src: &Anchor,
        targets: Vec<(u32, &Anchor)>,
        env: &WalkEnv,
        budget: f64,
        retry: bool,
        checkpoint: &mut WalkRetryCheckpoint,
    ) -> Vec<Access2> {
        static CALLS: AtomicU64 = AtomicU64::new(0);
        static TOTAL: AtomicU64 = AtomicU64::new(0);
        static FELL_BACK: AtomicU64 = AtomicU64::new(0);
        static COMPARED: AtomicU64 = AtomicU64::new(0);
        static LONGER: AtomicU64 = AtomicU64::new(0);
        static SHORTER: AtomicU64 = AtomicU64::new(0);
        const Z: AtomicU64 = AtomicU64::new(0);
        static FB_N: [AtomicU64; 4] = [Z; 4];
        static FB_US: [AtomicU64; 4] = [Z; 4];

        let call = CALLS.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        let compare = COMPARE_OLD_SEARCH
            && ONE_SEARCH_COMPARE_EVERY != 0
            && call % ONE_SEARCH_COMPARE_EVERY == 0;

        let key = |t: &Anchor| route_key(src.e, src.frac, t.e, t.frac, env);

        let mut done: Vec<Option<Option<Arc<CachedRoute>>>> = match self.route_cache.lock() {
            Ok(c) => targets.iter().map(|(_, t)| c.get(&key(t)).cloned()).collect(),
            Err(_) => vec![None; targets.len()],
        };

        let wm = env.weather_multiplier.max(1.0);
        let wl = &self.wl[0];
        let stair = |e: usize| env.avoid_steps && self.steps.get(e).copied().unwrap_or(false);
        let wt = |e: usize| -> f64 {
            let mut w = wl[e] as f64;
            if !self.sheltered[e] {
                if env.is_dark && self.tier[e] >= 2 {
                    w *= 1.5;
                }
                w *= wm;
            }
            w
        };
        let xmul = |e: u32| {
            if self.kind[e as usize] == K_CROSS {
                CROSS_TURN_MULT
            } else {
                1.0
            }
        };

        // Targets for the shared search: not cached, not on the source edge.
        let mut open: Vec<usize> = (0..targets.len())
            .filter(|&i| {
                let t = targets[i].1;
                done[i].is_none() && t.e != src.e && !stair(t.e as usize) && !stair(src.e as usize)
            })
            .collect();

        // Keep the original cap even if the farthest target is disconnected.
        // Shrinking it could change which connected routes fall back to A*.
        let mut cap = 0.0f64;
        open.retain(|&i| {
            let t = targets[i].1;
            let d = edist(src.pt, t.pt);
            cap = cap.max((d * CORRIDOR_MULT).max(d + CORRIDOR_EXTRA_M) * wm);
            // Leave the miss to route_cached below. It records the negative
            // result without searching, preserving the cache for later tiers.
            !self.disconnected(src, t)
        });

        let mut found: Vec<(usize, Found)> = Vec::new();

        if !open.is_empty() {
            let mut want: std::collections::HashMap<u32, Vec<(usize, usize, f64)>> =
                std::collections::HashMap::new();
            for (j, &i) in open.iter().enumerate() {
                let t = targets[i].1;
                let w = wt(t.e as usize);
                want.entry(t.opts[0].0).or_default().push((j, 0, t.frac * w));
                want.entry(t.opts[1].0).or_default().push((j, 1, (1.0 - t.frac) * w));
            }

            SCRATCH.with(|cell| {
                let sc = &mut *cell.borrow_mut();
                sc.begin(self.u.len() * 2);
                let mut profile = SearchProfile::start(sc, self.nxy.len());
                let mut pops = 0u64;
                let se = src.e as usize;
                let wse = wt(se);
                // (cost, k1, k2, last state; None = shares a node with the source)
                let mut best: Vec<Option<(f64, usize, usize, Option<u32>)>> =
                    vec![None; open.len()];
                let mut cnt = 0u64;
                // Keep V1 for modes outside the paired validation workload.
                let resume = retry && checkpoint.ready;
                let mut capture = !retry && !env.avoid_steps && !env.is_dark;
                if resume {
                    static RESUMED: AtomicU64 = AtomicU64::new(0);
                    let n = RESUMED.fetch_add(1, AtomicOrdering::Relaxed) + 1;
                    if n == 1 || n % 512 == 0 {
                        tracing::info!("WALK_RESUME_V4 count={n}");
                    }
                }

                for k1 in 0..2 {
                    let (n1, _, hd) = src.opts[k1];
                    let c1 = (if k1 == 0 { src.frac } else { 1.0 - src.frac }) * wse;

                    if let Some(list) = want.get(&n1) {
                        for &(j, k2, c2) in list {
                            if best[j].map_or(true, |b| c1 + c2 < b.0) {
                                best[j] = Some((c1 + c2, k1, k2, None));
                            }
                        }
                    }

                    if resume { continue; }
                    for a in self.adj_ptr[n1 as usize]..self.adj_ptr[n1 as usize + 1] {
                        let (_, e) = self.adj[a as usize];
                        if e as usize == se || stair(e as usize) {
                            continue;
                        }
                        let hh = self.hh_of(n1, e);
                        let tp = hd.map_or(0.0, |h0| turn_pen(h0, self.dep[hh as usize]) * xmul(e));
                        let g = c1 + tp + wt(e as usize);
                        if g < sc.get(hh) {
                            sc.set(hh, g, -(k1 as i64 + 1));
                            cnt += 1;
                            sc.heap.push(HeapItem { f: g, cnt, g, hh, k2: -1 });
                        }
                    }
                }

                let mut bound = None;
                let mut cursor = 0usize;
                let mut replaying = resume;
                loop {
                    // Rebuild the parent links in Scratch, using the new target
                    // list and stopping bound. Settled edges need no relaxations.
                    let it = if replaying && cursor < checkpoint.settled.len() {
                        let (hh, _, g, parent) = checkpoint.settled[cursor];
                        sc.set(hh, g, parent);
                        cursor += 1;
                        HeapItem { f: g, g, hh, cnt: 0, k2: -1 }
                    } else {
                        if replaying {
                            for &(hh, seq, g, parent) in &checkpoint.frontier {
                                sc.set(hh, g, parent);
                                sc.heap.push(HeapItem { f: g, g, hh, cnt: seq, k2: -1 });
                            }
                            cnt = checkpoint.sequence;
                            replaying = false;
                        }
                        let Some(item) = sc.heap.pop() else { break };
                        item
                    };
                    pops += 1;
                    let limit = *bound.get_or_insert_with(|| {
                        best.iter()
                            .map(|b| b.map_or(f64::INFINITY, |b| b.0))
                            .fold(0.0f64, f64::max)
                    });
                    if !REUSE_TARGET_BOUND {
                        bound = None;
                    }
                    if it.g >= limit || it.g > cap {
                        // This state was popped but never processed.
                        if capture { sc.heap.push(it); }
                        break;
                    }
                    if it.g > sc.get(it.hh) {
                        continue;
                    }
                    let v = if replaying {
                        checkpoint.settled[cursor - 1].1
                    } else {
                        self.hh_to(it.hh)
                    };
                    if capture {
                        if checkpoint.settled.len() < 262_144 {
                            checkpoint.settled.push((it.hh, v, it.g, sc.parent[it.hh as usize]));
                        } else {
                            // Bound storage only. Finish this solve and retry from scratch.
                            capture = false;
                        }
                    }
                    if let Some(p) = profile.as_mut() {
                        p.expand(sc, v);
                    }

                    if let Some(list) = want.get(&v) {
                        for &(j, k2, c2) in list {
                            if (it.hh >> 1) != targets[open[j]].1.e
                                && best[j].map_or(true, |b| it.g + c2 < b.0)
                            {
                                best[j] = Some((it.g + c2, 0, k2, Some(it.hh)));
                                bound = None;
                            }
                        }
                    }

                    if replaying { continue; }
                    let (a_in, rev) = (self.arr[it.hh as usize], it.hh ^ 1);
                    for a in self.adj_ptr[v as usize]..self.adj_ptr[v as usize + 1] {
                        let (_, e2) = self.adj[a as usize];
                        let h2 = self.hh_of(v, e2);
                        if h2 == rev || e2 as usize == se || stair(e2 as usize) {
                            continue;
                        }
                        let weight = wt(e2 as usize);
                        let old = sc.get(h2);
                        if SKIP_LOSING_TURNS && it.g + weight >= old {
                            continue;
                        }
                        let ng = it.g + turn_pen(a_in, self.dep[h2 as usize]) * xmul(e2) + weight;
                        if ng < old {
                            sc.set(h2, ng, it.hh as i64);
                            cnt += 1;
                            sc.heap.push(HeapItem { f: ng, cnt, g: ng, hh: h2, k2: -1 });
                        }
                    }
                }

                if capture && sc.heap.len() <= 32_768 {
                    checkpoint.sequence = cnt;
                    for item in sc.heap.iter() {
                        // Stale entries would fail the normal distance check.
                        if item.g == sc.get(item.hh) {
                            checkpoint.frontier.push((
                                item.hh, item.cnt, item.g, sc.parent[item.hh as usize],
                            ));
                        }
                    }
                    checkpoint.ready = true;
                }
                if let Some(p) = profile {
                    let reached = best.iter().flatten().count();
                    p.finish("dijkstra", pops, open.len(), reached, cap);
                }
                for (j, b) in best.into_iter().enumerate() {
                    let Some((cost, mut k1, k2, end)) = b else {
                        continue;
                    };
                    let mut chain = Vec::new();
                    if let Some(mut x) = end {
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
                    }
                    found.push((open[j], Found { cost, k1, k2, chain }));
                }
            });
        }

        let mut unreliable = vec![false; targets.len()];
        for (i, f) in found {
            let t = targets[i].1;
            let mut c = self.eval(src, t, f, env);
            if (c.unr / RELIABLE_BUCKET_M).round() != 0.0 {
                if c.dist > budget * 1.1 + 50.0 { done[i] = Some(None); continue; }
                unreliable[i] = true;
                continue;
            }
            c.geometry = self.build_geometry(src, t, c.k1, c.k2, &c.chain);
            if compare {
                if let Some(old) = self.route(src, t, env) {
                    COMPARED.fetch_add(1, AtomicOrdering::Relaxed);
                    if c.dist > old.dist + 25.0 {
                        LONGER.fetch_add(1, AtomicOrdering::Relaxed);
                    } else if c.dist + 25.0 < old.dist {
                        SHORTER.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                }
            }
            let r = Some(Arc::new(CachedRoute {
                dist: c.dist,
                unr: c.unr,
                sheltered_m: c.sheltered_m,
                geometry: c.geometry,
            }));
            if let Ok(mut cache) = self.route_cache.lock() {
                if cache.len() >= ROUTE_CACHE_MAX {
                    cache.clear();
                }
                cache.insert(key(t), r.clone());
            }
            done[i] = Some(r);
        }

        if call % 1000 == 0 {
            tracing::info!("FALLBACK n={:?} us={:?}", FB_N, FB_US);
        }
        let missing = done.iter().filter(|d| d.is_none()).count() as u64;
        FELL_BACK.fetch_add(missing, AtomicOrdering::Relaxed);
        TOTAL.fetch_add(targets.len() as u64, AtomicOrdering::Relaxed);
        if call % 1000 == 0 {
            tracing::info!(
                "ONE_SEARCH calls={call} stops={} fell_back={} compared={} longer_25m={} shorter_25m={}",
                TOTAL.load(AtomicOrdering::Relaxed),
                FELL_BACK.load(AtomicOrdering::Relaxed),
                COMPARED.load(AtomicOrdering::Relaxed),
                LONGER.load(AtomicOrdering::Relaxed),
                SHORTER.load(AtomicOrdering::Relaxed),
            );
        }

        targets
            .iter()
            .zip(done)
            .enumerate()
            .filter_map(|(i, (&(sidx, t), d))| {
                let c = match d {
                    Some(c) => c,
                    None => {
                        let why = if self.disconnected(src, t) { 0 }
                            else if t.e == src.e { 1 }
                            else if unreliable[i] { 2 }
                            else { 3 };
                        let t0 = Instant::now();
                        let r = self.route_cached(src, t, env);
                        FB_N[why].fetch_add(1, AtomicOrdering::Relaxed);
                        FB_US[why].fetch_add(t0.elapsed().as_micros() as u64, AtomicOrdering::Relaxed);
                        r
                    }
                }?;
                let dist = c.dist;
                Some(Access2 {
                    stop_idx: sidx,
                    distance_m: dist,
                    unreliable_m: c.unr,
                    sheltered_m: c.sheltered_m,
                    minutes: dist / WALK_MPS / 60.0,
                    geometry: c.geometry.clone(),
                })
            })
            .collect()
    }

    // Existing shared Dijkstra and route cache, with a bounded set of projections.
    fn nearby_access(&self, p: [f64;2], stops: &[u32], env: &WalkEnv, budget: f64) -> Vec<Access2> {
        if stops.is_empty() { return Vec::new(); }
        let mut results = HashMap::<u32,Access2>::new();
        let mut pending: Vec<u32> = stops.iter().copied()
            .filter(|&id| self.stop_xy.get(id as usize).map_or(false, |&q| edist(p, q) <= budget))
            .collect();
        let mut tried = std::collections::HashSet::new();
        let mut alternate = HashMap::<u32,Vec<Anchor>>::new();
        let mut searches = 0usize;
        let mut first_m = None;
        let max_m = Self::snap_limit(false);
        // Enumerate by distance, retaining nearby edges and distinct components.
        let pins = self.checked_snaps(p,false,12);
        let rejection = pins.as_ref().err().copied();
        let mut choices = pins.unwrap_or_default();
        for (s,d) in self.local_path_choices(p,false,4,false).unwrap_or_default() {
            if !choices.iter().any(|(t,_)| s.edge == t.edge) { choices.push((s,d)); }
        }
        choices.sort_by(|a,b| a.1.total_cmp(&b.1).then(a.0.edge.cmp(&b.0.edge)));
        let step = |e:u32| env.avoid_steps && self.steps.get(e as usize).copied().unwrap_or(false);
        let mut networks = HashMap::<u32,usize>::new();
        for radius in [10_f64,25.,50.,75.,100.,150.] {
            if pending.is_empty() { break; }
            for &(s,d) in &choices {
                if pending.is_empty() || searches >= 8 { break; }
                if d > radius.min(max_m) || step(s.edge) || !tried.insert(s.edge) { continue; }
                let network = self.network_id(s.edge);
                let count = networks.entry(network).or_default();
                if *count >= 2 { continue; }
                *count += 1;
                first_m.get_or_insert(d);
                let src = self.make_anchor(s);
                // The primary anchor is cheap. Only look up other projections if
                // the primary is absent, disconnected, inaccessible or failed.
                let mut checkpoint = WalkRetryCheckpoint::default();
                for retry in [false,true] {
                    if pending.is_empty() || searches >= 8 { break; }
                    let mut owned = Vec::<(u32,Anchor)>::new();
                    for &id in &pending {
                        let i = id as usize;
                        let Some(&q) = self.stop_xy.get(i) else { continue };
                        let primary = self.stop_anchors.get(i).and_then(Option::as_ref);
                        let usable = |t:&Anchor| !step(t.e) && !self.disconnected(&src,t);
                        if !retry {
                            if let Some(t) = primary.filter(|t| usable(t)) {
                                owned.push((id,t.clone()));
                            }
                        } else {
                            let others = alternate.entry(id).or_insert_with(|| {
                                let mut v = self.checked_snaps(q,true,5).unwrap_or_default();
                                for (x,offset) in self.local_path_choices(q,true,3,false).unwrap_or_default() {
                                    if !v.iter().any(|(y,_)| x.edge == y.edge) { v.push((x,offset)); }
                                }
                                v.sort_by(|a,b| a.1.total_cmp(&b.1));
                                v.into_iter().filter(|(x,_)| !primary.is_some_and(|t| t.e==x.edge))
                                    .map(|(x,_)| self.make_anchor(x)).collect()
                            });
                            if let Some(t) = others.iter().find(|t| usable(t)) { owned.push((id,t.clone())); }
                        }
                    }
                    if owned.is_empty() { continue; }
                    searches += 1;
                    let targets: Vec<(u32,&Anchor)> = owned.iter().map(|(id,t)| (*id,t)).collect();
                    for route in self.access_one_search(&src, targets, env, budget, retry, &mut checkpoint) {
                        if route.distance_m.is_finite() && route.distance_m <= budget
                            && (route.geometry.len() >= 2 || route.distance_m <= 2.) {
                            results.insert(route.stop_idx,route);
                        }
                    }
                    pending.retain(|id| !results.contains_key(id));
                }
            }
        }
        // Last resort only. Both endpoints and the whole segment must be
        // inside one mapped pedestrian surface, with no intervening obstacle.
        if !env.avoid_steps {
            for &id in &pending {
                let Some(&q) = self.stop_xy.get(id as usize) else { continue };
                let d = edist(p,q);
                if d > 0.02 && d <= budget.min(25.) && self.access.as_ref().is_some_and(|idx| idx.public_walk(p,q)) {
                    results.insert(id, Access2 {
                        stop_idx:id, distance_m:d, unreliable_m:d, sheltered_m:0.,
                        minutes:d/WALK_MPS/60., geometry:vec![latlon17(p[0],p[1]),latlon17(q[0],q[1])],
                    });
                }
            }
        }
        let nearest_m = if results.is_empty() && p.iter().all(|x| x.is_finite()) {
            self.main_tree.nearest_neighbor_iter_with_distance_2(&p).next().map(|(_,d)| d.sqrt().round())
        } else { None };
        tracing::info!(?first_m, ?nearest_m, ?rejection, walk_budget_m=budget, searches, stops=stops.len(), reached=results.len(),
                       limit_m=max_m, "WALK_NEARBY");
        stops.iter().filter_map(|id| results.remove(id)).collect()
    }

    pub fn access_routes(&self, lat:f64, lon:f64, stops:&[u32], env:WalkEnv) -> Vec<Access2> {
        self.access_with_budget(lat,lon,stops,env,5000.)
    }

    pub(crate) fn access_with_budget(&self,lat:f64,lon:f64,stops:&[u32],env:WalkEnv,budget:f64) -> Vec<Access2> {
        let run = || self.nearby_access(utm17(lat,lon),stops,&env,budget.clamp(0.,5000.));
        if USE_WALK_POOL { walk_pool().install(run) } else { run() }
    }

    /// `access_routes` for two points at once, sharing the walk pool.
    pub fn access_routes_pair(
        &self,
        a: (f64, f64, &[u32], WalkEnv),
        b: (f64, f64, &[u32], WalkEnv),
    ) -> (Vec<Access2>, Vec<Access2>) {
        self.pair_with_budget(a,b,5000.)
    }

    pub(crate) fn pair_with_budget(&self, a:(f64,f64,&[u32],WalkEnv), b:(f64,f64,&[u32],WalkEnv),
        budget:f64) -> (Vec<Access2>,Vec<Access2>) {
        let run_a = || self.access_with_budget(a.0,a.1,a.2,a.3,budget);
        let run_b = || self.access_with_budget(b.0,b.1,b.2,b.3,budget);

        // No nested parallelism: a waiting worker would pick up other plans.
        let run = || (run_a(), run_b());
        if USE_WALK_POOL { walk_pool().install(run) } else { run() }
    }

    /// Allocate the per-thread search buffers up front.
    pub fn warm_scratch(&self) {
        let ne = self.u.len();
        let run = || {
            SCRATCH.with(|cell| {
                let mut sc = cell.borrow_mut();
                sc.begin(ne * 2);
                sc.begin_route(ne);
            })
        };
        if USE_WALK_POOL {
            walk_pool().broadcast(|_| run());
        } else {
            rayon::broadcast(|_| run());
        }
    }

    pub fn walk_between(
        &self,
        a: (f64, f64),
        b: (f64, f64),
        env: WalkEnv,
    ) -> Option<Access2> {
        self.walk_between_checked(a, b, env, |_| false)
    }

    // Leave cache hits alone. A proven skip is local to this plan and must
    // never insert a negative result for another rider or a wider tier.
    pub(crate) fn walk_between_checked(
        &self,
        a: (f64, f64),
        b: (f64, f64),
        env: WalkEnv,
        skip: impl FnOnce(f64) -> bool,
    ) -> Option<Access2> {
        let p = utm17(a.0, a.1);
        let q = utm17(b.0, b.1);
        let direct = (p[0]-q[0]).hypot(p[1]-q[1]);
        let primary = self.direct_snaps(p,q);
        if direct > 300. || !direct.is_finite() {
            let (x,y) = primary?;
            return self.walk_on_pair(x,y,env,skip);
        }
        // A lower bound for one pair cannot be used to discard other pairs.
        let mut best = primary.and_then(|(x,y)| self.walk_on_pair(x,y,env, |_| false))
            .filter(|r| direct <= 2. || r.distance_m > 0.1);
        if best.as_ref().is_some_and(|r| r.distance_m <= direct * 1.15 + 3.) {
            return best;
        }
        let options = |pin| {
            let mut v = self.local_path_choices(pin,false,4,false).unwrap_or_default();
            if let Some(&(_,d)) = v.first() { v.retain(|(_,m)| *m <= d + 5.); }
            v
        };
        let left = options(p);
        let right = options(q);
        for &(x,_) in &left {
            for &(y,_) in &right {
                if self.network_id(x.edge) != self.network_id(y.edge)
                    || primary.is_some_and(|(u,v)| u.edge == x.edge && v.edge == y.edge) { continue; }
                let bound = x.dist + (x.pt[0]-y.pt[0]).hypot(x.pt[1]-y.pt[1]) + y.dist;
                if best.as_ref().is_some_and(|r| r.distance_m <= bound + 0.1) { continue; }
                if x.edge == y.edge && (x.frac-y.frac).abs() < 1e-9 && direct > 2. { continue; }
                if let Some(candidate) = self.walk_on_pair(x,y,env, |_| false) {
                    if best.as_ref().map_or(true, |r| candidate.distance_m < r.distance_m) {
                        best = Some(candidate);
                    }
                }
            }
        }
        if best.is_none() && !env.avoid_steps && direct > 0.02 && direct <= 25.
            && self.access.as_ref().is_some_and(|idx| idx.public_walk(p,q))
        {
            return Some(Access2 {
                stop_idx:u32::MAX, distance_m:direct, unreliable_m:direct, sheltered_m:0.,
                minutes:direct/WALK_MPS/60., geometry:vec![[a.0,a.1],[b.0,b.1]],
            });
        }
        if best.is_none() {
            let nearest = |pin: [f64;2]| self.main_tree.nearest_neighbor_iter_with_distance_2(&pin)
                .next().map(|(seg,d2)| (seg.edge,self.network_id(seg.edge),d2.sqrt()));
            tracing::info!(direct_m=direct, left=left.len(), right=right.len(),
                origin_edge_network_metres=?nearest(p), destination_edge_network_metres=?nearest(q),
                origin=?self.resolve(p,false).err(), destination=?self.resolve(q,false).err(),
                "WALK_LOCAL no connected pair");
        }
        best
    }

    // A stop must pass stop-specific barrier and distance checks, even on retry.
    pub(crate) fn checked_stop_walk(&self, pin: (f64,f64), stop: (f64,f64),
                                    env: WalkEnv) -> Option<Access2> {
        let p = utm17(pin.0,pin.1);
        let q = utm17(stop.0,stop.1);
        let mut left = self.checked_snaps(p,false,4).ok()?;
        let mut right = self.checked_snaps(q,true,4).ok()?;
        let near = left[0];
        if near.0.input == near.0.pt && near.1 > ON_PATH_M {
            left.truncate(1);
        } else {
            left.retain(|(x,d)| *d <= near.1 + 12. && (x.dist > 0. || *d <= ON_PATH_M));
            if let Ok(extra) = self.local_path_choices(p,false,3,false) {
                for (x,d) in extra {
                    if d <= near.1 + 12. && (x.dist > 0. || d <= ON_PATH_M)
                        && !left.iter().any(|(y,_)| y.edge == x.edge) {
                        left.push((x,d));
                    }
                }
            }
        }
        let nearest_stop = right[0].1;
        right.retain(|(_,d)| *d <= nearest_stop + 8.);
        let mut best: Option<Access2> = None;
        for (a,_) in left {
            for &(b,_) in &right {
                if self.network_id(a.edge) != self.network_id(b.edge) { continue; }
                let lower = a.dist + b.dist + (a.pt[0]-b.pt[0]).hypot(a.pt[1]-b.pt[1]);
                if best.as_ref().is_some_and(|r| r.distance_m <= lower) { continue; }
                let Some(r) = self.walk_on_pair(a,b,env, |_| false) else { continue };
                if r.geometry.len()<2 || !r.distance_m.is_finite() { continue; }
                if best.as_ref().map_or(true, |old| r.distance_m < old.distance_m) {
                    best = Some(r);
                }
            }
        }
        best
    }

    fn walk_on_pair(&self, a: Snap, b: Snap, env: WalkEnv,
                    skip: impl FnOnce(f64) -> bool) -> Option<Access2> {
        let hit = if INLINE_WALK_HITS {
            let key = route_key(a.edge, a.frac, b.edge, b.frac, &env);
            self.route_cache.lock().ok().and_then(|cache| cache.get(&key).cloned())
        } else {
            None
        };
        let c = if let Some(c) = hit {
            CACHE_HITS.fetch_add(1, AtomicOrdering::Relaxed);
            c?
        } else {
            if !self.bounds.is_empty() && skip(self.lower_metres(a, b)) {
                return None;
            }
            let sa = self.make_anchor(a);
            let sb = self.make_anchor(b);
            let route = || self.route_cached(&sa, &sb, &env);
            // Disconnected anchors need no search buffer or worker slot.
            if USE_WALK_POOL && !self.disconnected(&sa, &sb) {
                walk_pool().install(route)?
            } else {
                route()?
            }
        };
        let d = c.dist + a.dist + b.dist;

        Some(Access2 {
            stop_idx: u32::MAX,
            distance_m: d,
            unreliable_m: c.unr + a.dist + b.dist,
            sheltered_m: c.sheltered_m,
            minutes: d / WALK_MPS / 60.0,
            geometry: access::geometry(&c.geometry, a.input, a.dist, b.input, b.dist),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
