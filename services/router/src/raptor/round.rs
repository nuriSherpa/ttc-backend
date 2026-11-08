use chrono::{DateTime, NaiveDate, Utc};
use rustc_hash::FxHashMap;
use tracing::debug;

use crate::context::loader::UserPrefs;
use crate::graph::live::{LiveDelays, MAX_LIVE_DELTA_S, MAX_LIVE_STALENESS_S};
use crate::graph::types::days_from_epoch;
use crate::graph::Graph;
use super::raptor::{StopState, TripKind, INF, DEFAULT_INTER_STOP_S};
use super::relax;

#[derive(Debug, Default)]
pub struct RoundResult {
    pub transit_improved: Vec<u32>,
    pub transfer_improved: Vec<u32>,
    pub boardable_count: usize,
    pub expanded_count: usize,
}

impl RoundResult {
    pub fn all_improved(&self) -> Vec<u32> {
        let mut all = self.transit_improved.clone();
        all.extend(self.transfer_improved.iter().copied());
        all.sort_unstable();
        all.dedup();
        all
    }
    pub fn is_empty(&self) -> bool {
        self.transit_improved.is_empty() && self.transfer_improved.is_empty()
    }
}

fn effective_departs(
    scheduled: DateTime<Utc>,
    live: Option<DateTime<Utc>>,
    depart_at: DateTime<Utc>,
) -> DateTime<Utc> {
    match live {
        Some(pred) => {
            let delta_s = (pred - scheduled).num_seconds().abs();
            let stale = pred < depart_at - chrono::Duration::seconds(MAX_LIVE_STALENESS_S);
            if delta_s > MAX_LIVE_DELTA_S || stale {
                scheduled
            } else {
                pred
            }
        }
        None => scheduled,
    }
}

pub fn expand_round(
    graph: &Graph,
    best: &mut [StopState],
    marked: &[u32],
    depart_at: DateTime<Utc>,
    service_dates: &[NaiveDate],
    board_cutoff: DateTime<Utc>,
    prefs: &UserPrefs,
    weather_multiplier: f32,
    live: &LiveDelays,
    banned_routes: &[u32],
) -> RoundResult {
    let mut result = RoundResult::default();
    let live_ok = !live.feed_version.is_empty() && live.feed_version == graph.feed_version;

    // (trip, service day) -> (earliest position scanned this round, boarded with live data?)
    let mut scanned: FxHashMap<(u32, i32), (usize, bool)> = FxHashMap::default();

    for &from_stop_idx in marked {
        let from_arrival = best[from_stop_idx as usize].arrival_s;
        if from_arrival == INF {
            continue;
        }

        let board_after = depart_at + chrono::Duration::seconds(from_arrival as i64);
        let boarding_margin = if from_arrival == 0 {
            chrono::Duration::zero()
        } else {
            chrono::Duration::seconds(prefs.min_connection_s.max(0))
        };
        let board_after_with_margin = board_after + boarding_margin;

        // Anything scheduled earlier than this can't be caught even with the
        // largest accepted live delay, so binary search can skip it.
        let earliest_sched =
            board_after_with_margin - chrono::Duration::seconds(MAX_LIVE_DELTA_S);

        // (pattern, stop_sequence) -> earliest effective departure boarded at this stop.
        let mut pattern_best: Vec<(u32, i32, DateTime<Utc>)> = Vec::new();

        for date in service_dates {
            let epoch_day = days_from_epoch(*date);
            let Some(departures) = graph.departures_at(from_stop_idx, *date) else {
                continue;
            };

            // Assumes `departures` is sorted by `departs_at`.
            let first = departures.partition_point(|d| d.departs_at < earliest_sched);

            for d in &departures[first..] {
                if !banned_routes.is_empty() && banned_routes.contains(&d.route_idx) {
                    continue;
                }

                let trip_has_live = live_ok && live.has_trip(d.trip_idx);
                let live_pred = if trip_has_live {
                    live.get(d.trip_idx, epoch_day, d.stop_sequence)
                } else {
                    None
                };
                let effective = effective_departs(d.departs_at, live_pred, depart_at);

                if effective < board_after_with_margin {
                    continue;
                }
                if effective > board_cutoff {
                    break;
                }
                if !d.boardable {
                    continue;
                }
                result.boardable_count += 1;

                // Only the first catchable trip of each pattern can improve
                // downstream arrivals; later ones on the same pattern are slower.
                match pattern_best
                    .iter_mut()
                    .find(|e| e.0 == d.pattern_idx && e.1 == d.stop_sequence)
                {
                    Some(e) => {
                        if effective >= e.2 {
                            continue;
                        }
                        e.2 = effective;
                    }
                    None => pattern_best.push((d.pattern_idx, d.stop_sequence, effective)),
                }

                let trip_stops = graph.trip_stops(d.trip_idx);

                // stop_sequence increases along a trip; fall back to linear if it misses.
                let start_pos = match trip_stops
                    .binary_search_by_key(&d.stop_sequence, |ts| ts.stop_sequence)
                {
                    Ok(p) => Some(p),
                    Err(_) => trip_stops
                        .iter()
                        .position(|ts| ts.stop_sequence == d.stop_sequence),
                };
                let Some(start_pos) = start_pos else {
                    continue;
                };

                // Skip a trip already scanned from an earlier-or-equal position this
                // round, but only when neither boarding used live data.
                let had_live = live_pred.is_some();
                let key = (d.trip_idx, epoch_day);
                if let Some(&(prev_pos, prev_live)) = scanned.get(&key) {
                    if prev_pos <= start_pos && !prev_live && !had_live {
                        continue;
                    }
                }
                scanned
                    .entry(key)
                    .and_modify(|v| {
                        if start_pos < v.0 {
                            *v = (start_pos, had_live);
                        }
                    })
                    .or_insert((start_pos, had_live));

                let board_seconds = (effective - depart_at).num_seconds() as u32;
                let base_dep_s = trip_stops[start_pos].departure_s.unwrap_or(0);
                result.expanded_count += 1;

                let mut last_known_s: i32 = base_dep_s;
                let mut last_arrival_s = board_seconds;

                for ts in &trip_stops[start_pos + 1..] {
                    let stop_time = ts.departure_s.unwrap_or(last_known_s + DEFAULT_INTER_STOP_S);
                    last_known_s = stop_time;

                    let delta_s = stop_time.saturating_sub(base_dep_s).max(0) as u32;
                    let static_arrival_s = board_seconds + delta_s;

                    let live_pred_ts = if trip_has_live {
                        live.get(d.trip_idx, epoch_day, ts.stop_sequence)
                    } else {
                        None
                    };

                    let mut arrival_s = match live_pred_ts {
                        Some(_) => {
                            let scheduled_at =
                                d.departs_at + chrono::Duration::seconds(delta_s as i64);
                            let eff = effective_departs(scheduled_at, live_pred_ts, depart_at);
                            (eff - depart_at).num_seconds().max(0) as u32
                        }
                        None => static_arrival_s,
                    };

                    // Monotonicity guard: fall back to static if live data is out of order
                    if arrival_s < board_seconds || arrival_s < last_arrival_s {
                        arrival_s = static_arrival_s.max(last_arrival_s);
                    }

                    last_arrival_s = arrival_s;

                    let target_idx = ts.stop_idx;
                    if arrival_s < best[target_idx as usize].arrival_s {
                        best[target_idx as usize] = StopState {
                            arrival_s,
                            from_stop: from_stop_idx,
                            trip_idx: d.trip_idx,
                            kind: TripKind::Transit,
                            board_departs_s: board_seconds,
                            walk_m: 0.0,
                        };
                        result.transit_improved.push(target_idx);
                    }
                }
            }
        }
    }

    // A stop improved several times was pushed several times; dedupe so the
    // transfer pass doesn't repeat identical work.
    result.transit_improved.sort_unstable();
    result.transit_improved.dedup();

    debug!(
        from_stops = marked.len(),
        boardable = result.boardable_count,
        expanded = result.expanded_count,
        transit_improved = result.transit_improved.len(),
        live_ok,
        banned = banned_routes.len(),
        "transit step"
    );

    let arrival_array: Vec<u32> = best.iter().map(|s| s.arrival_s).collect();

    for &stop_idx in &result.transit_improved {
        let arrival_at_stop = best[stop_idx as usize].arrival_s;
        for (to_idx, new_arrival) in relax::same_station_transfers(
            graph,
            stop_idx,
            arrival_at_stop,
            &arrival_array,
            prefs,
            weather_multiplier,
        ) {
            if new_arrival < best[to_idx as usize].arrival_s {
                best[to_idx as usize] = StopState {
                    arrival_s: new_arrival,
                    from_stop: stop_idx,
                    trip_idx: u32::MAX,
                    kind: TripKind::Transfer,
                    board_departs_s: arrival_at_stop,
                    walk_m: 0.0,
                };
                result.transfer_improved.push(to_idx);
            }
        }
    }

    result
}