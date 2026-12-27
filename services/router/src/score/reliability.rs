//! Reliability dimension — uses real route × hour × day_type scores.
//!
//! Lookup is fuzzy: exact (route, day, hour) first, then ±1h, ±2h,
//! then any hour for that (route, day) combo. This handles sparse
//! tables where only certain hours are populated.
//!
//! Detours are scored separately in `score/detour.rs`.

use crate::graph::reliability::ReliabilityCache;
use crate::journey::types::{JourneyResponse, ResponseLeg};

pub fn lookup(cache: &ReliabilityCache, route_id: &str, day_type: &str, hour: u8) -> Option<f32> {
    let mut key = (route_id.to_string(), day_type.to_string(), hour);

    if let Some(&s) = cache.scores.get(&key) {
        return Some(s);
    }
    for delta in [1u8, 2u8] {
        if hour >= delta {
            key.2 = hour - delta;
            if let Some(&s) = cache.scores.get(&key) {
                return Some(s);
            }
        }
        if hour + delta <= 23 {
            key.2 = hour + delta;
            if let Some(&s) = cache.scores.get(&key) {
                return Some(s);
            }
        }
    }
    for h in 0u8..24 {
        key.2 = h;
        if let Some(&s) = cache.scores.get(&key) {
            return Some(s);
        }
    }
    None
}

pub fn score(
    j: &JourneyResponse,
    cache: &ReliabilityCache,
    hour: u8,
    day_type: &str,
) -> Option<(f64, String)> {
    if cache.scores.is_empty() {
        return None;
    }

    let mut scores = Vec::new();
    let mut routes_seen = Vec::new();
    for leg in &j.legs {
        if let ResponseLeg::Transit(t) = leg {
            let rid = t.route.route_id.clone();
            if let Some(s) = lookup(cache, &rid, day_type, hour) {
                scores.push(s as f64);
                routes_seen.push(rid);
            }
        }
    }

    if scores.is_empty() {
        return None;
    }

    let avg = scores.iter().sum::<f64>() / scores.len() as f64;
    let reason = format!(
        "avg on-time {:.0}% across {} leg{} ({})",
        avg,
        scores.len(),
        if scores.len() == 1 { "" } else { "s" },
        routes_seen.join(", ")
    );
    Some((avg, reason))
}