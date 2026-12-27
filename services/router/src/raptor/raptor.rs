use chrono::{DateTime, Utc};
use chrono_tz::America::Toronto;
use rayon::prelude::*;
use serde::Serialize;
use tracing::trace;

use crate::context::loader::UserPrefs;
use crate::gates::types::Candidate;
use crate::graph::alerts::ActiveAlerts;
use crate::graph::live::LiveDelays;
use crate::graph::Graph;
use super::{pareto, round, scan};

pub const HORIZON_SECONDS: u32 = 6 * 3600;
pub const INF: u32 = u32::MAX;
pub const DEFAULT_INTER_STOP_S: i32 = 60;
pub const MAX_PARETO_CANDIDATES: usize = 8;
/// Once the destination is reached, keep searching only for journeys arriving
/// at most this much later than the best one. Raise it to keep slower
/// alternatives (less walking, fewer transfers); lower it for more speed.
pub const PRUNE_SLACK_S: u32 = 10 * 60;

/// Safety buffer when boarding at the origin stop (replaces the transfer
/// margin that used to be applied there by mistake).
pub const ORIGIN_BUFFER_S: i64 = 30;
/// Walking wins if it is within this many seconds of the best transit
/// arrival: no waiting, no fare, no delay risk.
pub const WALK_PREFERENCE_S: u32 = 60;
/// When transit finds nothing, only offer a walk up to this long.
pub const MAX_FALLBACK_WALK_S: u32 = 3600;

/// true: also keep the trips reached after each round, so a trip with fewer
/// transfers is not lost when a later round finds a faster one.
pub const KEEP_EVERY_ROUND: bool = true;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TripKind {
    Origin,
    Transfer,
    Transit,
    /// Replacement shuttle bus from a service alert (estimated times).
    Shuttle,
}

#[derive(Debug, Clone, Copy)]
pub struct StopState {
    pub arrival_s: u32,
    pub from_stop: u32,
    pub trip_idx: u32,
    pub kind: TripKind,
    pub board_departs_s: u32,
    pub walk_m: f64,
    /// Boarding time came from a live prediction.
    pub live: bool,
    /// Live boarding time minus scheduled (positive = late, negative = early).
    pub delay_s: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum LegKind {
    OriginWalk,
    Transit,
    TransferWalk,
    DestWalk,
    /// Origin straight to destination on foot, no transit.
    DirectWalk,
    /// Replacement shuttle bus during a subway closure (estimated times).
    Shuttle,
}

#[derive(Debug, Clone, Serialize)]
pub struct JourneyLeg {
    pub kind: LegKind,
    pub from_stop: u32,
    pub to_stop: u32,
    pub depart_s: u32,
    pub arrive_s: u32,
    pub trip_idx: Option<u32>,
    pub walk_m: f64,
    /// Transit legs only: true when based on a live prediction.
    pub live: bool,
    /// Transit legs only: seconds late (+) or early (-) vs schedule.
    pub delay_s: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Journey {
    pub legs: Vec<JourneyLeg>,
    pub depart_s: u32,
    pub arrive_s: u32,
    pub num_transfers: u8,
    pub total_walk_m: f64,
    pub real_transfers: u8,
    /// Unavoidable waiting at stops (transfers + the small origin buffer).
    pub wait_s: u32,
    pub non_rail_s: u32,
    /// "Leave in N seconds" — the user can delay leaving by this much and
    /// still catch the first vehicle, instead of waiting at the stop.
    pub leave_in_s: u32,
    /// Alert texts that apply to the routes/shuttles this journey uses.
    pub warnings: Vec<String>,
}

/// Why a result looks the way it does; intended for the UI.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    LiveDataUnavailable { reason: String },
    SubwayDisrupted { route_idxs: Vec<u32>, texts: Vec<String> },
    ServiceDisrupted { route_idxs: Vec<u32>, texts: Vec<String> },
    WalkingFastest { walk_s: u32, saved_s: u32 },
    NoTransitFound,
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub journeys: Vec<Journey>,
    pub notices: Vec<Notice>,
}

#[derive(Debug, Default, Clone)]
pub struct RunStats {
    pub live_reason: Option<&'static str>,
    pub boardable: usize,
    pub live_hits: usize,
    pub live_misses: usize,
    pub passed_skipped: usize,
    pub cancelled_skipped: usize,
    pub alert_routes: Vec<u32>,
}

impl RunStats {
    fn absorb(&mut self, r: &round::RoundResult, with_alerts: bool) {
        self.boardable += r.boardable_count;
        self.live_hits += r.live_hits;
        self.live_misses += r.live_misses;
        self.passed_skipped += r.passed_skipped;
        self.cancelled_skipped += r.cancelled_skipped;
        for &rt in r.alert_routes.iter().filter(|_| with_alerts) {
            if !self.alert_routes.contains(&rt) {
                self.alert_routes.push(rt);
            }
        }
    }
}

pub fn run(
    graph: &Graph,
    origin_candidates: &[Candidate],
    dest_candidates: &[Candidate],
    depart_at: DateTime<Utc>,
    prefs: &UserPrefs,
    weather_multiplier: f32,
    live: &LiveDelays,
    alerts: &ActiveAlerts,
    banned_routes: &[u32],
) -> Vec<Journey> {
    run_inner(
        graph,
        origin_candidates,
        dest_candidates,
        depart_at,
        prefs,
        weather_multiplier,
        live,
        alerts,
        banned_routes,
    )
    .0
}

/// Full planner for the API layer: transit journeys + walking alternative +
/// notices (disruptions, live-data status).
///
/// `direct_walk` is `(seconds, meters)` of walking origin -> destination,
/// computed with the same speed/weather model as the candidate walk estimates.
pub fn plan(
    graph: &Graph,
    origin_candidates: &[Candidate],
    dest_candidates: &[Candidate],
    depart_at: DateTime<Utc>,
    prefs: &UserPrefs,
    weather_multiplier: f32,
    live: &LiveDelays,
    alerts: &ActiveAlerts,
    banned_routes: &[u32],
    direct_walk: Option<(u32, f64)>,
) -> Plan {
    let (mut journeys, stats) = run_inner(
        graph,
        origin_candidates,
        dest_candidates,
        depart_at,
        prefs,
        weather_multiplier,
        live,
        alerts,
        banned_routes,
    );

    let mut notices: Vec<Notice> = Vec::new();

    if let Some(reason) = stats.live_reason {
        if reason != crate::graph::live::REASON_NOT_NEAR_NOW {
            notices.push(Notice::LiveDataUnavailable {
                reason: reason.to_string(),
            });
        }
    }

    // Disruptions that actually removed an upcoming departure near the user.
    let (mut subway, mut other) = (Vec::new(), Vec::new());
    for &r in &stats.alert_routes {
        let rt = graph.routes[r as usize].route_type;
        if matches!(rt, 1) {
            subway.push(r);
        } else {
            other.push(r);
        }
    }
    if !subway.is_empty() {
        let texts = alerts.notices_for(subway.iter().copied());
        notices.push(Notice::SubwayDisrupted { route_idxs: subway, texts });
    }
    if !other.is_empty() {
        let texts = alerts.notices_for(other.iter().copied());
        notices.push(Notice::ServiceDisrupted { route_idxs: other, texts });
    }

    for j in journeys.iter_mut() {
        j.warnings = journey_warnings(graph, alerts, j);
    }

    let best_transit = journeys.iter().map(|j| j.arrive_s).min();
    if best_transit.is_none() {
        notices.push(Notice::NoTransitFound);
    }

    if let Some((walk_s, walk_m)) = direct_walk {
        let include = match best_transit {
            Some(t) => walk_s <= t.saturating_add(WALK_PREFERENCE_S),
            None => walk_s <= MAX_FALLBACK_WALK_S,
        };
        if include {
            notices.push(Notice::WalkingFastest {
                walk_s,
                saved_s: best_transit.map_or(0, |t| t.saturating_sub(walk_s)),
            });
            journeys.insert(0, walk_only(walk_s, walk_m));
        }
    }

    Plan { journeys, notices }
}

/// Alert texts scoped to what this journey actually uses (routes + shuttles).
fn journey_warnings(graph: &Graph, alerts: &ActiveAlerts, j: &Journey) -> Vec<String> {
    let routes = j
        .legs
        .iter()
        .filter(|l| l.kind == LegKind::Transit)
        .filter_map(|l| l.trip_idx)
        .map(|ti| graph.trips[ti as usize].route_idx);
    let mut out = alerts.notices_for(routes);

    let mut used_shuttle = false;
    for l in j.legs.iter().filter(|l| l.kind == LegKind::Shuttle) {
        used_shuttle = true;
        for s in alerts.shuttles.iter().filter(|s| {
            (s.from_stop == l.from_stop && s.to_stop == l.to_stop)
                || (s.from_stop == l.to_stop && s.to_stop == l.from_stop)
        }) {
            if let Some(n) = alerts.hard_notices.iter().find(|n| n.alert_id == s.alert_id) {
                if !out.contains(&n.text) {
                    out.push(n.text.clone());
                }
            }
        }
    }
    if used_shuttle {
        out.push("Shuttle buses replace the subway here; shuttle times are estimates.".to_string());
    }
    out
}

fn walk_only(seconds: u32, meters: f64) -> Journey {
    Journey {
        legs: vec![JourneyLeg {
            kind: LegKind::DirectWalk,
            from_stop: u32::MAX,
            to_stop: u32::MAX,
            depart_s: 0,
            arrive_s: seconds,
            trip_idx: None,
            walk_m: meters,
            live: false,
            delay_s: 0,
        }],
        depart_s: 0,
        arrive_s: seconds,
        num_transfers: 0,
        total_walk_m: meters,
        real_transfers: 0,
        wait_s: 0,
        non_rail_s: 0,
        leave_in_s: 0,
        warnings: Vec::new(),
    }
}

fn run_inner(
    graph: &Graph,
    origin_candidates: &[Candidate],
    dest_candidates: &[Candidate],
    depart_at: DateTime<Utc>,
    prefs: &UserPrefs,
    weather_multiplier: f32,
    live: &LiveDelays,
    alerts: &ActiveAlerts,
    banned_routes: &[u32],
) -> (Vec<Journey>, RunStats) {
    let board_cutoff = depart_at + chrono::Duration::seconds(HORIZON_SECONDS as i64);

    let toronto_today = depart_at.with_timezone(&Toronto).date_naive();
    let toronto_yesterday = toronto_today - chrono::Duration::days(1);
    let mut service_dates = vec![toronto_yesterday, toronto_today];
    // Late-night queries: the horizon can reach into tomorrow's service day.
    let cutoff_date = board_cutoff.with_timezone(&Toronto).date_naive();
    if cutoff_date > toronto_today {
        service_dates.push(cutoff_date);
    }

    let mut stats = RunStats::default();
    stats.live_reason = live.unusable_reason(graph, depart_at, Utc::now());
    if let Some(reason) = stats.live_reason {
        if reason != crate::graph::live::REASON_NOT_NEAR_NOW {
            tracing::warn!(reason, "live data NOT used; routing on schedule only");
        }
    }

    let mut best: Vec<StopState> = vec![
        StopState {
            arrival_s: INF,
            from_stop: u32::MAX,
            trip_idx: u32::MAX,
            kind: TripKind::Origin,
            board_departs_s: 0,
            walk_m: 0.0,
            live: false,
            delay_s: 0,
        };
        graph.stops.len()
    ];

    let mut marked: Vec<u32> = Vec::new();
    for c in origin_candidates {
        // A candidate without a walk estimate is skipped instead of panicking.
        let Some(est) = c.walk_estimate.as_ref() else {
            continue;
        };
        let idx = c.stop_idx as usize;
        if est.seconds < best[idx].arrival_s {
            best[idx] = StopState {
                arrival_s: est.seconds,
                from_stop: u32::MAX,
                trip_idx: u32::MAX,
                kind: TripKind::Origin,
                board_departs_s: 0,
                walk_m: est.walk_m,
                live: false,
                delay_s: 0,
            };
            // Dedupe while preserving order (keeps tie-breaking identical).
            if !marked.contains(&c.stop_idx) {
                marked.push(c.stop_idx);
            }
        }
    }

    let max_rounds = (prefs.max_transfers as u32) + 1;
    let mut r = 0;
    let mut earlier: Vec<Journey> = Vec::new();
    while r < max_rounds && !marked.is_empty() {
        r += 1;
        trace!(round = r, marked = marked.len(), "raptor round");

        // Best door-to-door arrival found so far (INF if none yet).
        let best_at_dest = dest_candidates
            .iter()
            .filter_map(|c| {
                let walk_s = c.walk_estimate.as_ref()?.seconds;
                Some(best[c.stop_idx as usize].arrival_s.saturating_add(walk_s))
            })
            .min()
            .unwrap_or(INF);

        let result = scan::expand_round(
            graph,
            &mut best,
            &marked,
            depart_at,
            &service_dates,
            board_cutoff,
            prefs,
            weather_multiplier,
            live,
            alerts,
            banned_routes,
            best_at_dest.saturating_add(PRUNE_SLACK_S),
        );

        // Only round 1 counts as "alert blocks service near the user"; later
        // rounds also touch closed segments the user never needed.
        stats.absorb(&result, r == 1);

        if result.is_empty() {
            break;
        }
        marked = result.all_improved();

        // Taken now, before a later round overwrites these arrivals.
        if KEEP_EVERY_ROUND && r < max_rounds {
            for c in dest_candidates {
                let st = best[c.stop_idx as usize];
                let Some(est) = c.walk_estimate.as_ref() else {
                    continue;
                };
                if st.arrival_s == INF
                    || (st.kind == TripKind::Transfer
                        && dest_candidates
                            .iter()
                            .any(|d| d.stop_idx == st.from_stop && d.walk_estimate.is_some()))
                {
                    continue;
                }
                let arrival = st.arrival_s + est.seconds;
                if let Some(mut j) = reconstruct(&best, c, est.seconds, est.walk_m, arrival) {
                    annotate(graph, &mut j);
                    earlier.push(j);
                }
            }
        }
    }

    let reached = dest_candidates
        .iter()
        .filter(|c| best[c.stop_idx as usize].arrival_s != INF)
        .count();

    let mut journeys: Vec<Journey> = Vec::new();
    let mut footpath_egress_skipped = 0usize;
    for c in dest_candidates {
        let st = best[c.stop_idx as usize];
        if st.arrival_s == INF {
            continue;
        }
        let Some(est) = c.walk_estimate.as_ref() else {
            continue;
        };
        // A destination walk should start at the stop where the rider got off a vehicle.
        // If this stop was reached by a footpath and the stop before it has its own walk
        // estimate, skip it: the journey from that stop ends in one direct walk instead
        // of "walk to transfer" followed by the destination walk.
        if st.kind == TripKind::Transfer
            && dest_candidates
                .iter()
                .any(|d| d.stop_idx == st.from_stop && d.walk_estimate.is_some())
        {
            footpath_egress_skipped += 1;
            continue;
        }
        let final_arrival = st.arrival_s + est.seconds;

        if let Some(mut j) = reconstruct(&best, c, est.seconds, est.walk_m, final_arrival) {
            annotate(graph, &mut j);
            journeys.push(j);
        }
    }

    // Add the earlier trips that differ from those already collected.
    let mut seen: std::collections::HashSet<_> = journeys.iter().map(transit_chain).collect();
    journeys.extend(earlier.into_iter().filter(|j| seen.insert(transit_chain(j))));

    let reconstructed = journeys.len();
    let out = pareto::filter(journeys, MAX_PARETO_CANDIDATES);

    if stats.live_reason.is_none() && stats.boardable > 0 && stats.live_hits + stats.live_misses == 0
    {
        tracing::warn!(
            boardable = stats.boardable,
            live_trips = live.live_trips.len(),
            "live cache is loaded but NO boardable trip matched it; \
             check trip_id mapping, service_date and stop_sequence in rt.stop_eta"
        );
    }

    tracing::info!(
        rounds_run = r,
        max_rounds,
        origins = origin_candidates.len(),
        dests = dest_candidates.len(),
        reached,
        footpath_egress_skipped,
        reconstructed,
        after_pareto = out.len(),
        banned = banned_routes.len(),
        live_enabled = stats.live_reason.is_none(),
        live_hits = stats.live_hits,
        live_misses = stats.live_misses,
        passed_skipped = stats.passed_skipped,
        cancelled_skipped = stats.cancelled_skipped,
        alert_routes = stats.alert_routes.len(),
        "raptor diag"
    );

    (out, stats)
}

fn annotate(graph: &Graph, j: &mut Journey) {
    let (mut transit, mut non_rail) = (0u8, 0u32);
    let mut wait = 0u32;
    let mut origin_wait = 0u32;

    for (i, l) in j.legs.iter().enumerate() {
        if l.kind == LegKind::Shuttle {
            transit += 1;
            non_rail += l.arrive_s.saturating_sub(l.depart_s);
        }
        if l.kind == LegKind::Transit {
            transit += 1;

            if let Some(ti) = l.trip_idx {
                let rt =
                    graph.routes[graph.trips[ti as usize].route_idx as usize].route_type;

                if !matches!(rt, 1 | 2) {
                    non_rail += l.arrive_s.saturating_sub(l.depart_s);
                }
            }
        }

        if let Some(next) = j.legs.get(i + 1) {
            let gap = next.depart_s.saturating_sub(l.arrive_s);
            // A shuttle's wait is an expected headway wait, not a schedule
            // the user can time, so it never turns into "leave later".
            if l.kind == LegKind::OriginWalk && next.kind != LegKind::Shuttle {
                origin_wait = gap;
            } else {
                wait += gap;
            }
        }
    }

    // The wait at the origin stop is avoidable: tell the user when to leave.
    // Only the safety buffer remains as real waiting.
    j.leave_in_s = origin_wait.saturating_sub(ORIGIN_BUFFER_S as u32);
    j.real_transfers = transit.saturating_sub(1);
    j.wait_s = wait + (origin_wait - j.leave_in_s);
    j.non_rail_s = non_rail;
}

fn reconstruct(
    best: &[StopState],
    dest_candidate: &Candidate,
    dest_walk_s: u32,
    dest_walk_m: f64,
    final_arrival_s: u32,
) -> Option<Journey> {
    let dest_stop = dest_candidate.stop_idx;
    let mut reversed_legs: Vec<JourneyLeg> = Vec::new();
    let mut num_transfers: u8 = 0;
    let mut cursor = dest_stop;

    // Guard against parent-pointer cycles.
    let max_steps = best.len();
    let mut steps = 0usize;

    while best[cursor as usize].kind != TripKind::Origin {
        steps += 1;
        if steps > max_steps {
            return None;
        }

        let st = best[cursor as usize];
        if st.from_stop == u32::MAX {
            return None;
        }
        match st.kind {
            TripKind::Transit => {
                reversed_legs.push(JourneyLeg {
                    kind: LegKind::Transit,
                    from_stop: st.from_stop,
                    to_stop: cursor,
                    depart_s: st.board_departs_s,
                    arrive_s: st.arrival_s,
                    trip_idx: Some(st.trip_idx),
                    walk_m: 0.0,
                    live: st.live,
                    delay_s: st.delay_s,
                });
                cursor = st.from_stop;
            }
            TripKind::Transfer => {
                num_transfers += 1;
                reversed_legs.push(JourneyLeg {
                    kind: LegKind::TransferWalk,
                    from_stop: st.from_stop,
                    to_stop: cursor,
                    depart_s: st.board_departs_s,
                    arrive_s: st.arrival_s,
                    trip_idx: None,
                    walk_m: 0.0,
                    live: false,
                    delay_s: 0,
                });
                cursor = st.from_stop;
            }
            TripKind::Shuttle => {
                reversed_legs.push(JourneyLeg {
                    kind: LegKind::Shuttle,
                    from_stop: st.from_stop,
                    to_stop: cursor,
                    depart_s: st.board_departs_s,
                    arrive_s: st.arrival_s,
                    trip_idx: None,
                    walk_m: 0.0,
                    live: false,
                    delay_s: 0,
                });
                cursor = st.from_stop;
            }
            TripKind::Origin => unreachable!(),
        }
    }

    let origin_stop = cursor;
    let origin_state = best[origin_stop as usize];

    let mut legs: Vec<JourneyLeg> = Vec::with_capacity(reversed_legs.len() + 2);

    legs.push(JourneyLeg {
        kind: LegKind::OriginWalk,
        from_stop: u32::MAX,
        to_stop: origin_stop,
        depart_s: 0,
        arrive_s: origin_state.arrival_s,
        trip_idx: None,
        walk_m: origin_state.walk_m,
        live: false,
        delay_s: 0,
    });

    reversed_legs.reverse();
    legs.extend(reversed_legs);

    legs.push(JourneyLeg {
        kind: LegKind::DestWalk,
        from_stop: dest_stop,
        to_stop: u32::MAX,
        depart_s: final_arrival_s.saturating_sub(dest_walk_s),
        arrive_s: final_arrival_s,
        trip_idx: None,
        walk_m: dest_walk_m,
        live: false,
        delay_s: 0,
    });

    for w in legs.windows(2) {
        if w[1].depart_s < w[0].arrive_s {
            return None;
        }
    }

    Some(Journey {
        legs,
        depart_s: 0,
        arrive_s: final_arrival_s,
        num_transfers,
        total_walk_m: origin_state.walk_m + dest_walk_m,
        real_transfers: 0,
        wait_s: 0,
        non_rail_s: 0,
        leave_in_s: 0,
        warnings: Vec::new(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftPolicy {
    EarliestArrival,
    LatestDeparture,
}

pub fn run_shifted(
    graph: &Graph,
    origin_candidates: &[Candidate],
    dest_candidates: &[Candidate],
    anchor: DateTime<Utc>,
    prefs: &UserPrefs,
    weather_multiplier: f32,
    offsets_s: &[i64],
    live: &LiveDelays,
    alerts: &ActiveAlerts,
    policy: ShiftPolicy,
    banned_routes: &[u32],
) -> Vec<(Journey, DateTime<Utc>)> {
    use std::collections::hash_map::Entry;
    use std::collections::HashMap;

    // Run every offset in parallel. `collect` keeps offset order, so the merge
    // below sees the same sequence as the old sequential loop.
    // If this fails to compile because a type isn't `Sync`, change
    // `par_iter()` to `iter()` and drop the rayon import.
    let per_offset: Vec<(DateTime<Utc>, Vec<Journey>)> = offsets_s
        .par_iter()
        .map(|&offset| {
            let shifted_depart = anchor + chrono::Duration::seconds(offset);
            let journeys = run(
                graph,
                origin_candidates,
                dest_candidates,
                shifted_depart,
                prefs,
                weather_multiplier,
                live,
                alerts,
                banned_routes,
            );
            (shifted_depart, journeys)
        })
        .collect();

    let mut best: HashMap<Vec<(u32, u32, u32)>, (Journey, DateTime<Utc>, DateTime<Utc>)> =
        HashMap::new();

    for (shifted_depart, journeys) in per_offset {
        for j in journeys {
            let absolute_arrival = shifted_depart + chrono::Duration::seconds(j.arrive_s as i64);
            let chain = transit_chain(&j);

            match best.entry(chain) {
                Entry::Vacant(v) => {
                    v.insert((j, shifted_depart, absolute_arrival));
                }
                Entry::Occupied(mut o) => {
                    let (prev_base, prev_arrival) = {
                        let v = o.get();
                        (v.1, v.2)
                    };
                    let replace = match policy {
                        ShiftPolicy::EarliestArrival => absolute_arrival < prev_arrival,
                        ShiftPolicy::LatestDeparture => shifted_depart > prev_base,
                    };
                    if replace {
                        o.insert((j, shifted_depart, absolute_arrival));
                    }
                }
            }
        }
    }

    // Deterministic output order (HashMap order is random).
    let mut out: Vec<(Journey, DateTime<Utc>, DateTime<Utc>)> = best.into_values().collect();
    out.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then(a.0.num_transfers.cmp(&b.0.num_transfers))
            .then(a.1.cmp(&b.1))
    });

    out.into_iter().map(|(j, base, _)| (j, base)).collect()
}

fn transit_chain(j: &Journey) -> Vec<(u32, u32, u32)> {
    j.legs
        .iter()
        .filter(|l| matches!(l.kind, LegKind::Transit | LegKind::Shuttle))
        .map(|l| (l.trip_idx.unwrap_or(u32::MAX), l.from_stop, l.to_stop))
        .collect()
}