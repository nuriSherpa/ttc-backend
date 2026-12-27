//! Request latency log for /plan (added by add_latency_log.py).
//! Undo with: python3 add_latency_log.py --undo      Off: LATENCY=0 in the router environment.
//!
//! One summary line every LATENCY_EVERY_S seconds (default 10) while plans are running:
//!   LATENCY window_s=10.0 rps=812 ok=8120 busy=0 err=0 p50=7ms p95=20ms p99=50ms max=140ms
//!           core_avg=8.1ms post_avg=0.9ms resp_avg_kb=4.2 inflight_peak=31 lag_avg=0.2ms lag_max=6ms
//! and one line for every plan slower than LATENCY_SLOW_MS (default 300):
//!   SLOW_PLAN total_ms=412 options=3 in_flight=40 laps=tier1_pipeline:300.0ms,json_build:50.0ms,... inner=candidates:210.1ms,...
//! laps = the whole plan cut into consecutive pieces (they add up to total); inner = finer timers inside a lap.
//! The LATENCY line ends with laps_avg=: the average time per lap over all plans in the window.
//!
//! How to read it while load testing:
//!   p95/p99 climb while core_avg stays flat      -> requests are waiting for a CPU (lag_max rises too)
//!   busy > 0                                     -> the 64-plan limit was hit
//!   post_avg large                               -> response packing / serialising is the cost
//!   stages in SLOW_PLAN                          -> which part of a slow plan took the time
//! Percentiles are the upper edge of the bucket they fall in (1,2,3,5,7,10,15,20,30,50,75,100,150,200,300,500ms...).

use super::errors::ApiError;
use super::handlers::PlanResponse;
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const BOUNDS_MS: [u64; 20] = [
    1, 2, 3, 5, 7, 10, 15, 20, 30, 50, 75, 100, 150, 200, 300, 500, 750, 1000, 2000, 5000,
];
#[allow(clippy::declare_interior_mutable_const)]
const ZERO: AtomicU64 = AtomicU64::new(0);
static HIST: [AtomicU64; 21] = [ZERO; 21];
static OK: AtomicU64 = AtomicU64::new(0);
static BUSY: AtomicU64 = AtomicU64::new(0);
static ERR: AtomicU64 = AtomicU64::new(0);
static MAX_US: AtomicU64 = AtomicU64::new(0);
static CORE_US: AtomicU64 = AtomicU64::new(0);
static POST_US: AtomicU64 = AtomicU64::new(0);
static POST_N: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static BYTES_N: AtomicU64 = AtomicU64::new(0);
static LAG_SUM_US: AtomicU64 = AtomicU64::new(0);
static LAG_N: AtomicU64 = AtomicU64::new(0);
static LAG_MAX_US: AtomicU64 = AtomicU64::new(0);
static INFLIGHT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static LAST_MS: AtomicU64 = AtomicU64::new(0);
static START: OnceLock<Instant> = OnceLock::new();

struct Req {
    last: Instant,
    inner: Vec<(&'static str, u64)>,
    laps: Vec<(&'static str, u64)>,
}
type Stages = Arc<Mutex<Req>>;
static LAPS_TOTAL: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());
tokio::task_local! {
    static STAGES: Stages;
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LATENCY").map(|v| v != "0").unwrap_or(true))
}

/// Called by plan_timing for every timed stage of the current plan.
pub fn stage(name: &'static str, us: u64) {
    let _ = STAGES.try_with(|s| {
        if let Ok(mut v) = s.lock() {
            v.inner.push((name, us));
        }
    });
}

/// Marks the end of one piece of the plan: the time since the previous mark is filed under `name`.
pub fn lap(name: &'static str) {
    let _ = STAGES.try_with(|s| {
        if let Ok(mut v) = s.lock() {
            let now = Instant::now();
            let us = now.duration_since(v.last).as_micros() as u64;
            v.last = now;
            v.laps.push((name, us));
        }
    });
}

/// Time spent after plan_core (pack slimming).
pub fn post_us(us: u64) {
    if on() {
        POST_US.fetch_add(us, Relaxed);
        POST_N.fetch_add(1, Relaxed);
    }
}

/// Size of the serialised response.
pub fn bytes(n: usize) {
    if on() {
        BYTES.fetch_add(n as u64, Relaxed);
        BYTES_N.fetch_add(1, Relaxed);
    }
}

struct InFlight;
impl InFlight {
    fn enter() -> Self {
        let n = INFLIGHT.fetch_add(1, Relaxed) + 1;
        PEAK.fetch_max(n, Relaxed);
        InFlight
    }
}
impl Drop for InFlight {
    fn drop(&mut self) {
        INFLIGHT.fetch_sub(1, Relaxed);
    }
}

fn start_lag_probe() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tokio::spawn(async {
            loop {
                let t = Instant::now();
                tokio::time::sleep(Duration::from_millis(50)).await;
                let lag = t.elapsed().saturating_sub(Duration::from_millis(50)).as_micros() as u64;
                LAG_SUM_US.fetch_add(lag, Relaxed);
                LAG_N.fetch_add(1, Relaxed);
                LAG_MAX_US.fetch_max(lag, Relaxed);
            }
        });
    });
}

/// Wraps one plan. Counts it, times it, logs it if slow.
pub async fn timed<F>(f: F) -> Result<PlanResponse, ApiError>
where
    F: Future<Output = Result<PlanResponse, ApiError>>,
{
    if !on() {
        return f.await;
    }
    start_lag_probe();
    let _guard = InFlight::enter();
    let in_flight = INFLIGHT.load(Relaxed);
    let stages: Stages = Arc::new(Mutex::new(Req { last: Instant::now(), inner: Vec::new(), laps: Vec::new() }));
    let t0 = Instant::now();
    let res = STAGES.scope(stages.clone(), f).await;
    let us = t0.elapsed().as_micros() as u64;
    if let Ok(mut v) = stages.lock() {
        let tail = Instant::now().duration_since(v.last).as_micros() as u64;
        v.laps.push(("tail", tail));
        if let Ok(mut all) = LAPS_TOTAL.lock() {
            for (n, u) in v.laps.iter() {
                match all.iter_mut().find(|(m, _)| m == n) {
                    Some(e) => e.1 += u,
                    None => all.push((n, *u)),
                }
            }
        }
    }

    let slot = BOUNDS_MS.iter().position(|b| us <= b * 1000).unwrap_or(BOUNDS_MS.len());
    HIST[slot].fetch_add(1, Relaxed);
    CORE_US.fetch_add(us, Relaxed);
    MAX_US.fetch_max(us, Relaxed);
    match &res {
        Ok(_) => OK.fetch_add(1, Relaxed),
        Err(ApiError::Busy) => BUSY.fetch_add(1, Relaxed),
        Err(_) => ERR.fetch_add(1, Relaxed),
    };

    if us > env_u64("LATENCY_SLOW_MS", 300) * 1000 {
        let mut merged: Vec<(&'static str, u64)> = Vec::new();
        let mut laps: Vec<(&'static str, u64)> = Vec::new();
        if let Ok(v) = stages.lock() {
            for (n, u) in v.inner.iter() {
                match merged.iter_mut().find(|(m, _)| m == n) {
                    Some(e) => e.1 += u,
                    None => merged.push((n, *u)),
                }
            }
            laps = v.laps.clone();
        }
        merged.sort_by(|a, b| b.1.cmp(&a.1));
        laps.sort_by(|a, b| b.1.cmp(&a.1));
        let list: Vec<String> =
            merged.iter().map(|(n, u)| format!("{}:{:.1}ms", n, *u as f64 / 1000.0)).collect();
        let lap_list: Vec<String> = laps
            .iter()
            .filter(|(_, u)| *u >= 100)
            .map(|(n, u)| format!("{}:{:.1}ms", n, *u as f64 / 1000.0))
            .collect();
        let options = match &res {
            Ok(r) => r.recommended.is_some() as usize + r.alternatives.len(),
            Err(_) => 0,
        };
        tracing::info!(
            "SLOW_PLAN total_ms={:.0} options={} in_flight={} laps={} inner={}",
            us as f64 / 1000.0,
            options,
            in_flight,
            if lap_list.is_empty() { "-".to_string() } else { lap_list.join(",") },
            if list.is_empty() { "-".to_string() } else { list.join(",") }
        );
    }

    maybe_report();
    res
}

fn pct(counts: &[u64], total: u64, q: f64) -> String {
    let target = ((total as f64) * q).ceil().max(1.0) as u64;
    let mut seen = 0;
    for (i, c) in counts.iter().enumerate() {
        seen += c;
        if seen >= target {
            return match BOUNDS_MS.get(i) {
                Some(b) => format!("{}ms", b),
                None => ">5000ms".to_string(),
            };
        }
    }
    "-".to_string()
}

fn maybe_report() {
    let start = START.get_or_init(Instant::now);
    let now_ms = start.elapsed().as_millis() as u64;
    let last = LAST_MS.load(Relaxed);
    if now_ms.saturating_sub(last) < env_u64("LATENCY_EVERY_S", 10) * 1000 {
        return;
    }
    if LAST_MS.compare_exchange(last, now_ms, Relaxed, Relaxed).is_err() {
        return;
    }
    let window = (now_ms - last).max(1) as f64 / 1000.0;
    let counts: Vec<u64> = HIST.iter().map(|h| h.swap(0, Relaxed)).collect();
    let total: u64 = counts.iter().sum();
    if total == 0 {
        return;
    }
    let (ok, busy, err) = (OK.swap(0, Relaxed), BUSY.swap(0, Relaxed), ERR.swap(0, Relaxed));
    let core = CORE_US.swap(0, Relaxed) as f64 / 1000.0 / total as f64;
    let (pn, bn) = (POST_N.swap(0, Relaxed), BYTES_N.swap(0, Relaxed));
    let post = if pn > 0 { POST_US.swap(0, Relaxed) as f64 / 1000.0 / pn as f64 } else { 0.0 };
    let kb = if bn > 0 { BYTES.swap(0, Relaxed) as f64 / 1024.0 / bn as f64 } else { 0.0 };
    let (ln, lsum) = (LAG_N.swap(0, Relaxed), LAG_SUM_US.swap(0, Relaxed));
    let lag_avg = if ln > 0 { lsum as f64 / 1000.0 / ln as f64 } else { 0.0 };
    let lag_max = LAG_MAX_US.swap(0, Relaxed) as f64 / 1000.0;
    let peak = PEAK.swap(INFLIGHT.load(Relaxed), Relaxed);
    let laps_avg = match LAPS_TOTAL.lock() {
        Ok(mut all) => {
            let mut v: Vec<(&'static str, u64)> = std::mem::take(&mut *all);
            v.sort_by(|a, b| b.1.cmp(&a.1));
            v.iter()
                .take(8)
                .map(|(n, u)| format!("{}:{:.1}ms", n, *u as f64 / 1000.0 / total as f64))
                .collect::<Vec<_>>()
                .join(",")
        }
        Err(_) => String::new(),
    };
    tracing::info!(
        "LATENCY window_s={:.1} rps={:.0} ok={} busy={} err={} p50={} p95={} p99={} max={:.0}ms core_avg={:.1}ms post_avg={:.1}ms resp_avg_kb={:.1} inflight_peak={} lag_avg={:.1}ms lag_max={:.0}ms laps_avg={}",
        window,
        total as f64 / window,
        ok,
        busy,
        err,
        pct(&counts, total, 0.50),
        pct(&counts, total, 0.95),
        pct(&counts, total, 0.99),
        MAX_US.swap(0, Relaxed) as f64 / 1000.0,
        core,
        post,
        kb,
        peak,
        lag_avg,
        lag_max,
        laps_avg,
    );
}
