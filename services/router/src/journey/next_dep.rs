//! Next departures on the same route, for the transit legs of a final journey.
//! The client shows "next bus in N min" and can swap trips as live data moves.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::graph::alerts::ActiveAlerts;
use crate::graph::live::LiveDelays;
use crate::graph::types::days_from_epoch;
use crate::graph::Graph;

#[derive(Debug, Clone, Serialize)]
pub struct NextDep {
    pub trip_id: String,
    pub depart_at: DateTime<Utc>,
    pub arrive_at: DateTime<Utc>,
    /// true when the departure time comes from a live prediction.
    pub live: bool,
}

/// How far after the chosen trip to look.
const LOOK_AHEAD_MIN: i64 = 90;

/// The next `n` trips of the same route and direction that serve `from` then
/// `to`, after the chosen trip. Skips cancelled trips, skipped stops and
/// stops closed by an alert.
pub fn next_departures(
    graph: &Graph,
    live: &LiveDelays,
    alerts: &ActiveAlerts,
    trip_id: &str,
    from_stop_id: &str,
    to_stop_id: &str,
    chosen_dep: DateTime<Utc>,
    n: usize,
) -> Vec<NextDep> {
    let (Some(&ti), Some(&from), Some(&to)) = (
        graph.trip_idx_by_id.get(trip_id),
        graph.stop_idx_by_id.get(from_stop_id),
        graph.stop_idx_by_id.get(to_stop_id),
    ) else {
        return Vec::new();
    };
    let chosen = &graph.trips[ti as usize];
    let live_ok = live.feed_version == graph.feed_version && !live.feed_version.is_empty();

    let local = chosen_dep
        .with_timezone(&chrono_tz::America::Toronto)
        .date_naive();
    let days = [local.pred_opt(), Some(local), local.succ_opt()];

    // Pass 1: the chosen trip's scheduled departure (live times can differ).
    let window_lo = chosen_dep - Duration::hours(3);
    let window_hi = chosen_dep + Duration::minutes(LOOK_AHEAD_MIN + 180);
    let mut sched_chosen: Option<DateTime<Utc>> = None;
    let mut found: Vec<(u32, i32, DateTime<Utc>, u32, i32)> = Vec::new(); // trip, day, departs_at, pattern, seq

    for d in days.iter().flatten() {
        let day = days_from_epoch(*d);
        for group in graph.pattern_index.groups_at(from, day) {
            let start = group.partition_point(|e| e.departs_at < window_lo);
            for e in &group[start..] {
                if e.departs_at > window_hi {
                    break;
                }
                let dep = &graph.departures_flat[e.dep as usize];
                if dep.trip_idx == ti {
                    sched_chosen = Some(dep.departs_at);
                    continue;
                }
                if !dep.boardable || dep.route_idx != chosen.route_idx {
                    continue;
                }
                if graph.trips[dep.trip_idx as usize].direction_id != chosen.direction_id {
                    continue;
                }
                found.push((dep.trip_idx, day, dep.departs_at, dep.pattern_idx, dep.stop_sequence));
            }
        }
    }
    let after = sched_chosen.unwrap_or(chosen_dep);
    let until = after + Duration::minutes(LOOK_AHEAD_MIN);

    let mut out: Vec<(DateTime<Utc>, NextDep)> = Vec::new();
    for (trip_idx, day, sched_dep, pattern, from_seq) in found {
        if sched_dep <= after || sched_dep > until {
            continue;
        }
        if !alerts.can_board_alight(pattern, from) || !alerts.can_board_alight(pattern, to) {
            continue;
        }
        if live_ok && live.is_cancelled(trip_idx, day) {
            continue;
        }
        let stops = graph.trip_stops(trip_idx);
        let Some(fi) = stops
            .iter()
            .position(|s| s.stop_idx == from && s.stop_sequence == from_seq)
        else {
            continue;
        };
        let Some(ti2) = stops[fi + 1..].iter().position(|s| s.stop_idx == to) else {
            continue;
        };
        let to_ts = stops[fi + 1 + ti2];
        let (Some(d0), Some(d1)) = (stops[fi].departure_s, to_ts.departure_s) else {
            continue;
        };
        let sched_arr = sched_dep + Duration::seconds((d1 - d0).max(0) as i64);

        let mut dep = sched_dep;
        let mut arr = sched_arr;
        let mut is_live = false;
        if live_ok && live.has_trip(trip_idx) {
            if live.already_passed(trip_idx, day, from_seq)
                || live.is_skipped(trip_idx, day, from_seq)
                || live.is_skipped(trip_idx, day, to_ts.stop_sequence)
            {
                continue;
            }
            if let Some(p) = live.get(trip_idx, day, from_seq) {
                dep = p;
                arr = sched_arr + (p - sched_dep);
                is_live = true;
            }
            if let Some(p) = live.get(trip_idx, day, to_ts.stop_sequence) {
                arr = p;
            }
        }
        if dep <= chosen_dep {
            continue;
        }
        out.push((
            dep,
            NextDep {
                trip_id: graph.trips[trip_idx as usize].trip_id.clone(),
                depart_at: dep,
                arrive_at: arr,
                live: is_live,
            },
        ));
    }
    out.sort_by_key(|(d, _)| *d);
    out.truncate(n);
    out.into_iter().map(|(_, v)| v).collect()
}
