use chrono::{DateTime, NaiveDate, Utc};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use tracing::debug;

use crate::context::loader::UserPrefs;
use crate::graph::alerts::ActiveAlerts;
use crate::graph::live::{LiveDelays, MAX_LIVE_DELTA_S, MAX_LIVE_STALENESS_S};
use crate::graph::types::{days_from_epoch, Departure};
use crate::graph::Graph;
use super::raptor::{StopState, TripKind, DEFAULT_INTER_STOP_S, INF, ORIGIN_BUFFER_S};
use super::relax;

#[derive(Debug, Default)]
pub struct RoundResult {
    pub transit_improved: Vec<u32>,
    pub transfer_improved: Vec<u32>,
    pub boardable_count: usize,
    pub expanded_count: usize,
    /// Boardable departures whose trip had a live prediction at this stop.
    pub live_hits: usize,
    /// Boardable departures on live-tracked trips with no prediction here.
    pub live_misses: usize,
    /// Departures dropped because the vehicle already left that stop.
    pub passed_skipped: usize,
    /// Departures dropped because the trip is cancelled in real time.
    pub cancelled_skipped: usize,
    /// Routes that had an upcoming departure removed/limited by an alert.
    pub alert_routes: Vec<u32>,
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
    /// Adds the counters of a per-stop partial result.
    fn absorb_counts(&mut self, o: &RoundResult) {
        self.boardable_count += o.boardable_count;
        self.live_hits += o.live_hits;
        self.live_misses += o.live_misses;
        self.passed_skipped += o.passed_skipped;
        self.cancelled_skipped += o.cancelled_skipped;
        for &r in &o.alert_routes {
            self.note_alert(r);
        }
    }
    fn note_alert(&mut self, route_idx: u32) {
        if !self.alert_routes.contains(&route_idx) {
            self.alert_routes.push(route_idx);
        }
    }
}

/// Returns (effective time, whether a live prediction was actually used).
/// Staleness is judged against the real clock (`now`), not the requested
/// departure, so shifted runs don't wrongly discard fresh predictions.
fn effective_departs(
    scheduled: DateTime<Utc>,
    live: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> (DateTime<Utc>, bool) {
    match live {
        Some(pred) => {
            let delta_s = (pred - scheduled).num_seconds().abs();
            let stale = pred < now - chrono::Duration::seconds(MAX_LIVE_STALENESS_S);
            if delta_s > MAX_LIVE_DELTA_S || stale {
                (scheduled, false)
            } else {
                (pred, true)
            }
        }
        None => (scheduled, false),
    }
}

/// GTFS wheelchair_boarding: 2 = not accessible. 0/None (unknown) is allowed.
#[inline]
fn stop_blocked(graph: &Graph, stop_idx: u32) -> bool {
    graph.stops[stop_idx as usize].wheelchair_boarding == Some(2)
}

/// Below this many items a step runs on one thread: splitting costs more than
/// it saves. Tune with a benchmark on your own data.
const PAR_MIN_STOPS: usize = usize::MAX;
const PAR_MIN_TRIPS: usize = usize::MAX;

// Keep the same inclusive threshold for both the disabled and tuned settings.
fn parallel_at(count: usize, minimum: usize) -> bool {
    count >= minimum
}

/// Read-only inputs shared by every thread in a round.
struct Ctx<'a> {
    graph: &'a Graph,
    depart_at: DateTime<Utc>,
    now: DateTime<Utc>,
    service_dates: &'a [NaiveDate],
    board_cutoff: DateTime<Utc>,
    prefs: &'a UserPrefs,
    live: &'a LiveDelays,
    live_ok: bool,
    alerts: &'a ActiveAlerts,
    banned_routes: &'a [u32],
    /// Arrivals after this can't matter any more. INF until the destination is reached.
    arrive_limit_s: u32,
}

/// "Get on this trip, at this stop, at this time."
#[derive(Clone, Copy)]
struct Boarding {
    from_stop: u32,
    trip_idx: u32,
    pattern_idx: u32,
    epoch_day: i32,
    start_pos: usize,
    scheduled: DateTime<Utc>,
    effective: DateTime<Utc>,
    used_live: bool,
    /// The trip has live data, so timing can depend on where it was boarded.
    trip_has_live: bool,
}

/// Step 1: the first catchable trip of every pattern serving one stop.
fn boardings_at(ctx: &Ctx, from_stop_idx: u32, from: StopState) -> (Vec<Boarding>, RoundResult) {
    let mut out: Vec<Boarding> = Vec::new();
    let mut counts = RoundResult::default();

    // Don't board at a stop marked not accessible.
    if from.arrival_s == INF || (ctx.prefs.wheelchair_mode && stop_blocked(ctx.graph, from_stop_idx)) {
        return (out, counts);
    }

    // Origin: only a small safety buffer. Transfers: user's connection time.
    let margin_s = if from.kind == TripKind::Origin {
        ORIGIN_BUFFER_S
    } else {
        ctx.prefs.min_connection_s.max(0)
    };
    let ready_at = ctx.depart_at + chrono::Duration::seconds(from.arrival_s as i64 + margin_s);

    // How far a live prediction can move a departure from its schedule.
    let slack = chrono::Duration::seconds(if ctx.live_ok { MAX_LIVE_DELTA_S } else { 0 });
    let earliest_sched = ready_at - slack;
    let latest_sched = ctx.board_cutoff + slack;
    let deps: &[Departure] = &ctx.graph.departures_flat;

    for date in ctx.service_dates {
        let epoch_day = days_from_epoch(*date);

        for group in ctx.graph.pattern_index.groups_at(from_stop_idx, epoch_day) {
            let first = group.partition_point(|e| e.departs_at < earliest_sched);
            let mut best: Option<Boarding> = None;

            for entry in &group[first..] {
                if entry.departs_at > latest_sched {
                    break;
                }
                // Nothing scheduled this late can beat the trip already found.
                if best.map_or(false, |b| entry.departs_at - slack >= b.effective) {
                    break;
                }
                let d = &deps[entry.dep as usize];
                if ctx.banned_routes.contains(&d.route_idx) {
                    continue;
                }
                if ctx.live_ok && ctx.live.already_passed(d.trip_idx, epoch_day, d.stop_sequence) {
                    counts.passed_skipped += 1;
                    continue;
                }

                let trip_has_live = ctx.live_ok && ctx.live.has_trip(d.trip_idx);
                let live_pred = if trip_has_live {
                    ctx.live.get(d.trip_idx, epoch_day, d.stop_sequence)
                } else {
                    None
                };
                let (effective, used_live) = effective_departs(d.departs_at, live_pred, ctx.now);

                if effective < ready_at || effective > ctx.board_cutoff || !d.boardable {
                    continue;
                }
                // A blocked route or stop blocks the whole group: stop reading it.
                if ctx.alerts.blocked_routes.contains(&d.route_idx)
                    || !ctx.alerts.can_board_alight(d.pattern_idx, from_stop_idx)
                {
                    counts.note_alert(d.route_idx);
                    break;
                }
                if ctx.live_ok && ctx.live.is_cancelled(d.trip_idx, epoch_day) {
                    counts.cancelled_skipped += 1;
                    continue;
                }
                if trip_has_live && ctx.live.is_skipped(d.trip_idx, epoch_day, d.stop_sequence) {
                    continue;
                }
                if ctx.prefs.wheelchair_mode
                    && ctx.graph.trips[d.trip_idx as usize].wheelchair_accessible == Some(2)
                {
                    continue;
                }

                counts.boardable_count += 1;
                if trip_has_live {
                    if live_pred.is_some() {
                        counts.live_hits += 1;
                    } else {
                        counts.live_misses += 1;
                    }
                }
                if best.map_or(false, |b| effective >= b.effective) {
                    continue;
                }

                // stop_sequence increases along a trip; fall back to linear if it misses.
                let trip_stops = ctx.graph.trip_stops(d.trip_idx);
                let start_pos = trip_stops
                    .binary_search_by_key(&d.stop_sequence, |ts| ts.stop_sequence)
                    .ok()
                    .or_else(|| trip_stops.iter().position(|ts| ts.stop_sequence == d.stop_sequence));
                let Some(start_pos) = start_pos else {
                    continue;
                };

                let boarding = Boarding {
                    from_stop: from_stop_idx,
                    trip_idx: d.trip_idx,
                    pattern_idx: d.pattern_idx,
                    epoch_day,
                    start_pos,
                    scheduled: d.departs_at,
                    effective,
                    used_live,
                    trip_has_live,
                };
                // With live delays a later-scheduled trip can leave first. Ride
                // both, since either may be ahead further down the line.
                if let Some(earlier) = best.replace(boarding) {
                    out.push(earlier);
                }
            }

            out.extend(best);
        }
    }
    (out, counts)
}

/// Drops boardings that can't reach anything new: the same trip already taken,
/// in marked-stop order, from the same position or further up the line. The
/// first boarding found wins ties, so riders aren't sent further than needed.
/// Trips with live data keep every boarding, because the out-of-order guard in
/// `ride` depends on where the ride started. So does a ride that a closed
/// segment cuts short before it gets to the later boarding stop.
fn one_ride_per_trip(ctx: &Ctx, mut all: Vec<Boarding>) -> Vec<Boarding> {
    let mut furthest: FxHashMap<(u32, i32), usize> = FxHashMap::default();
    furthest.reserve(all.len());
    all.retain(|b| {
        if b.trip_has_live {
            return true;
        }
        let pos = furthest.entry((b.trip_idx, b.epoch_day)).or_insert(usize::MAX);
        let cut_off = *pos < b.start_pos && {
            let stops = ctx.graph.trip_stops(b.trip_idx);
            stops[*pos..b.start_pos]
                .iter()
                .any(|s| !ctx.alerts.can_leave(b.pattern_idx, s.stop_idx))
        };
        let reaches_more = b.start_pos < *pos || cut_off;
        *pos = (*pos).min(b.start_pos);
        reaches_more
    });
    all
}

/// Step 2: ride one trip and report the stops it would improve.
fn ride(ctx: &Ctx, b: &Boarding, best: &[StopState], mut improve: impl FnMut(u32, StopState)) {
    let trip_stops = ctx.graph.trip_stops(b.trip_idx);
    let trip_has_live = ctx.live_ok && ctx.live.has_trip(b.trip_idx);

    let board_seconds = (b.effective - ctx.depart_at).num_seconds() as u32;
    let board_delay_s: i32 = if b.used_live {
        (b.effective - b.scheduled).num_seconds() as i32
    } else {
        0
    };
    let base_dep_s = trip_stops[b.start_pos].departure_s.unwrap_or(0);

    let mut last_known_s: i32 = base_dep_s;
    let mut last_arrival_s = board_seconds;
    let mut prev_stop = b.from_stop;

    for ts in &trip_stops[b.start_pos + 1..] {
        if !ctx.alerts.can_leave(b.pattern_idx, prev_stop) {
            break; // closed segment: can't ride further
        }
        prev_stop = ts.stop_idx;

        let stop_time = ts.departure_s.unwrap_or(last_known_s + DEFAULT_INTER_STOP_S);
        last_known_s = stop_time;

        let delta_s = stop_time.saturating_sub(base_dep_s).max(0) as u32;
        let static_arrival_s = board_seconds + delta_s;

        let live_pred_ts = if trip_has_live {
            ctx.live.get(b.trip_idx, b.epoch_day, ts.stop_sequence)
        } else {
            None
        };

        let mut arrival_s = match live_pred_ts {
            Some(_) => {
                let scheduled_at = b.scheduled + chrono::Duration::seconds(delta_s as i64);
                let (eff, _) = effective_departs(scheduled_at, live_pred_ts, ctx.now);
                (eff - ctx.depart_at).num_seconds().max(0) as u32
            }
            None => static_arrival_s,
        };

        // Monotonicity guard: fall back to static if live data is out of order
        if arrival_s < board_seconds || arrival_s < last_arrival_s {
            arrival_s = static_arrival_s.max(last_arrival_s);
        }
        last_arrival_s = arrival_s;
        // Arrivals only grow along a trip, so nothing further on can matter.
        if arrival_s > ctx.arrive_limit_s {
            break;
        }

        let target_idx = ts.stop_idx;
        // Cheapest test first: most stops are not improved.
        if arrival_s >= best[target_idx as usize].arrival_s {
            continue;
        }
        if !ctx.alerts.can_board_alight(b.pattern_idx, target_idx)
            || (trip_has_live && ctx.live.is_skipped(b.trip_idx, b.epoch_day, ts.stop_sequence))
        {
            continue; // ride past, can't get off
        }
        if ctx.prefs.wheelchair_mode && stop_blocked(ctx.graph, target_idx) {
            continue;
        }

        improve(
            target_idx,
            StopState {
                arrival_s,
                from_stop: b.from_stop,
                trip_idx: b.trip_idx,
                kind: TripKind::Transit,
                board_departs_s: board_seconds,
                walk_m: 0.0,
                live: b.used_live,
                delay_s: board_delay_s,
            },
        );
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
    alerts: &ActiveAlerts,
    banned_routes: &[u32],
    arrive_limit_s: u32,
) -> RoundResult {
    let mut result = RoundResult::default();
    let now = Utc::now();
    // No point boarding anything that leaves after the arrival limit.
    let board_cutoff = if arrive_limit_s == INF {
        board_cutoff
    } else {
        board_cutoff.min(depart_at + chrono::Duration::seconds(arrive_limit_s as i64))
    };
    let live_ok = live.unusable_reason(graph, depart_at, now).is_none();
    let ctx = Ctx {
        graph,
        depart_at,
        now,
        service_dates,
        board_cutoff,
        prefs,
        live,
        live_ok,
        alerts,
        banned_routes,
        arrive_limit_s,
    };

    // Step 1. Every stop reads `best` as it was when the round began, so one
    // round can't chain two vehicles together.
    let found: Vec<(Vec<Boarding>, RoundResult)> = {
        let snapshot: &[StopState] = best;
        let at = |&s: &u32| boardings_at(&ctx, s, snapshot[s as usize]);
        if parallel_at(marked.len(), PAR_MIN_STOPS) {
            marked.par_iter().map(at).collect()
        } else {
            marked.iter().map(at).collect()
        }
    };

    let mut boardings: Vec<Boarding> = Vec::new();
    for (b, counts) in found {
        result.absorb_counts(&counts);
        boardings.extend(b);
    }
    let rides = one_ride_per_trip(&ctx, boardings);
    result.expanded_count = rides.len();

    // Step 2. Threads only read `best`; updates are applied in ride order.
    if parallel_at(rides.len(), PAR_MIN_TRIPS) {
        let snapshot: &[StopState] = best;
        let updates: Vec<Vec<(u32, StopState)>> = rides
            .par_iter()
            .map(|b| {
                let mut u = Vec::new();
                ride(&ctx, b, snapshot, |t, s| u.push((t, s)));
                u
            })
            .collect();
        for (target, state) in updates.into_iter().flatten() {
            if state.arrival_s < best[target as usize].arrival_s {
                best[target as usize] = state;
                result.transit_improved.push(target);
            }
        }
    } else {
        let mut updates: Vec<(u32, StopState)> = Vec::new();
        for b in &rides {
            ride(&ctx, b, best, |t, s| updates.push((t, s)));
            for (target, state) in updates.drain(..) {
                if state.arrival_s < best[target as usize].arrival_s {
                    best[target as usize] = state;
                    result.transit_improved.push(target);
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
        live_hits = result.live_hits,
        live_misses = result.live_misses,
        passed_skipped = result.passed_skipped,
        cancelled_skipped = result.cancelled_skipped,
        banned = banned_routes.len(),
        "transit step"
    );

    for &stop_idx in &result.transit_improved {
        let arrival_at_stop = best[stop_idx as usize].arrival_s;
        for (to_idx, new_arrival) in relax::same_station_transfers(
            graph,
            stop_idx,
            arrival_at_stop,
            prefs,
            weather_multiplier,
        ) {
            if new_arrival <= arrive_limit_s && new_arrival < best[to_idx as usize].arrival_s {
                best[to_idx as usize] = StopState {
                    arrival_s: new_arrival,
                    from_stop: stop_idx,
                    trip_idx: u32::MAX,
                    kind: TripKind::Transfer,
                    board_departs_s: arrival_at_stop,
                    walk_m: 0.0,
                    live: false,
                    delay_s: 0,
                };
                result.transfer_improved.push(to_idx);
            }
        }
    }

    // Replacement shuttles from subway-closure alerts (both directions).
    // Expected wait = half the headway; travel time is the alert parser's
    // placeholder estimate, so these legs are labelled as estimates.
    for s in &alerts.shuttles {
        for (from, to) in [(s.from_stop, s.to_stop), (s.to_stop, s.from_stop)] {
            let st = best[from as usize];
            if st.arrival_s == INF {
                continue;
            }
            if prefs.wheelchair_mode && stop_blocked(graph, to) {
                continue;
            }
            let margin = if st.kind == TripKind::Origin {
                ORIGIN_BUFFER_S as u32
            } else {
                prefs.min_connection_s.max(0) as u32
            };
            let depart = st.arrival_s + margin + s.headway_s / 2;
            let arrive = depart + s.travel_s;
            if arrive < best[to as usize].arrival_s {
                best[to as usize] = StopState {
                    arrival_s: arrive,
                    from_stop: from,
                    trip_idx: u32::MAX,
                    kind: TripKind::Shuttle,
                    board_departs_s: depart,
                    walk_m: 0.0,
                    live: false,
                    delay_s: 0,
                };
                result.transfer_improved.push(to);
            }
        }
    }

    result
}