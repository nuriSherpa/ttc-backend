//! TEMPORARY per-stage timing for /plan (added by add_plan_timing.py).
//! Undo with: python3 add_plan_timing.py --undo
//! Set PLAN_TIMING=0 in the router's environment to switch it off.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::Instant;

pub struct Stage {
    name: &'static str,
    us: AtomicU64,
    n: AtomicU64,
}

impl Stage {
    const fn new(name: &'static str) -> Self {
        Stage { name, us: AtomicU64::new(0), n: AtomicU64::new(0) }
    }
}

pub static SETUP: Stage = Stage::new("setup");
pub static CANDIDATES: Stage = Stage::new("candidates");
// Nested in candidates or the pipeline, except tier4_direct (before candidates).
// Keep these out of the consecutive lap totals.
const DETAIL_TIMING: bool = true;
pub static STOPS: Stage = Stage::new("candidate_stops");
pub static ACCESS: Stage = Stage::new("access_routes_pair");
pub static FINISH: Stage = Stage::new("finish_candidates");
pub static T4_STOPS: Stage = Stage::new("t4_stops");
pub static T4_ACCESS: Stage = Stage::new("t4_access");
pub static T4_FINISH: Stage = Stage::new("t4_finish");
pub static TIER4_DIRECT: Stage = Stage::new("tier4_direct");
pub static WALK_OVER_CAP: Stage = Stage::new("walk_over_cap");
pub static WALK_OVER_GUARD: Stage = Stage::new("walk_over_guard");
pub static WALK_BETWEEN: Stage = Stage::new("walk_between");

pub fn detail_start() -> Option<Instant> {
    (DETAIL_TIMING && on()).then(Instant::now)
}

pub fn detail(stage: &Stage, start: Option<Instant>) {
    if let Some(start) = start {
        add(stage, start);
    }
}

// The request log merges equal stage names. Retain the final tier's
// contribution separately even for requests that visited all four tiers.
pub fn candidate_detail(all: &Stage, last: &Stage, final_tier: bool, start: Option<Instant>) {
    detail(all, start);
    if final_tier {
        detail(last, start);
    }
}

pub static SEARCH: Stage = Stage::new("search");
pub static ASSEMBLE: Stage = Stage::new("assemble");
pub static OCCUPANCY: Stage = Stage::new("occupancy");
pub static SCORE: Stage = Stage::new("score");
pub static BANNED: Stage = Stage::new("banned_pass");
pub static SUBWAY: Stage = Stage::new("subway_pass");
pub static TIER2: Stage = Stage::new("tier2");
pub static TIER3: Stage = Stage::new("tier3");
pub static TIER4: Stage = Stage::new("tier4");

static REQUESTS: AtomicU64 = AtomicU64::new(0);
const REPORT_EVERY: u64 = 1200;

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLAN_TIMING").map(|v| v != "0").unwrap_or(true))
}

pub fn add(stage: &Stage, start: Instant) {
    if on() {
        let us = start.elapsed().as_micros() as u64;
        stage.us.fetch_add(us, Relaxed);
        stage.n.fetch_add(1, Relaxed);
        crate::http::latency::stage(stage.name, us);
    }
}

pub fn mark(stage: &Stage) {
    if on() {
        stage.n.fetch_add(1, Relaxed);
    }
}

pub fn request_started() {
    if !on() {
        return;
    }
    let n = REQUESTS.fetch_add(1, Relaxed) + 1;
    if n % REPORT_EVERY == 0 {
        report(REPORT_EVERY);
    }
}

fn report(reqs: u64) {
    let stages = [
        &SETUP, &CANDIDATES, &SEARCH, &ASSEMBLE, &OCCUPANCY, &SCORE,
        &BANNED, &SUBWAY, &TIER2, &TIER3, &TIER4,
        &STOPS, &ACCESS, &FINISH, &TIER4_DIRECT, &WALK_BETWEEN,
        &T4_STOPS, &T4_ACCESS, &T4_FINISH, &WALK_OVER_CAP, &WALK_OVER_GUARD,
    ];
    let mut line = format!("PLAN_TIMING requests={}", reqs);
    for s in stages {
        let us = s.us.swap(0, Relaxed);
        let n = s.n.swap(0, Relaxed);
        line.push_str(&format!(
            " | {} calls={} ms/req={:.2}",
            s.name,
            n,
            us as f64 / 1000.0 / reqs as f64
        ));
    }
    tracing::info!("{}", line);
}
