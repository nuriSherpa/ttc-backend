//! Detour dimension: penalizes journeys that ride a route with an active
//! detour. Independent of reliability stats.

use rustc_hash::FxHashSet;

use crate::journey::types::{JourneyResponse, ResponseLeg};

/// Score (0-100 scale, same as other dimensions) lost per detoured route.
const PENALTY_PER_ROUTE: f64 = 25.0;

pub fn score(j: &JourneyResponse, detours: &FxHashSet<String>) -> Option<(f64, String)> {
    if detours.is_empty() {
        return None; // no alerts: dimension doesn't participate
    }

    let mut hit: Vec<String> = Vec::new();
    let mut any_transit = false;

    for leg in &j.legs {
        if let ResponseLeg::Transit(t) = leg {
            any_transit = true;
            let rid = &t.route.route_id;
            if detours.contains(rid) && !hit.contains(rid) {
                hit.push(rid.clone());
            }
        }
    }

    // Walk-only: no transit legs, dimension not applicable. Returning None
    // keeps the dimension out of the weighted average so walk and transit
    // are ranked on the same dimensions.
    if !any_transit {
        return None;
    }

    let s = (100.0 - PENALTY_PER_ROUTE * hit.len() as f64).max(0.0);
    let reason = if hit.is_empty() {
        "no active detours on this route".to_string()
    } else {
        format!("active detour on {}", hit.join(", "))
    };
    Some((s, reason))
}