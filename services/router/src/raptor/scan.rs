//! Line-scanning RAPTOR round.
//!
//! The older search (`round.rs`) starts from every marked stop, finds a trip
//! for each pattern there, then rides each of those trips to the end. This one
//! starts from the lines: each line that touches a marked stop is walked once,
//! front to back, boarding the earliest trip it can catch on the way.
//!
//! A "line" is a set of trips with the same stops in the same order that never
//! overtake each other. That is what makes one pass enough.
//!
//! Set `USE_LINE_SCAN` to false to go back to the older search.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use rustc_hash::FxHashMap;
use tracing::debug;

use super::raptor::{StopState, TripKind, DEFAULT_INTER_STOP_S, INF, ORIGIN_BUFFER_S};
use super::relax;
use super::round::{self, RoundResult};
use crate::context::loader::UserPrefs;
use crate::graph::alerts::ActiveAlerts;
use crate::graph::live::{LiveDelays, MAX_LIVE_DELTA_S, MAX_LIVE_STALENESS_S};
use crate::graph::types::{days_from_epoch, Departure, TripStop};
use crate::graph::Graph;

pub const USE_LINE_SCAN: bool = true;
/// false = ties between boarding stops are broken by stop order only.
const PREFER_LESS_WALK_BOARDING: bool = true;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LineStop {
    stop_idx: u32,
    stop_sequence: i32,
    boardable: bool,
}

#[derive(Debug, Clone, Copy)]
struct Line {
    pattern_idx: u32,
    route_idx: u32,
    /// Range in `Lines::stops`.
    stops: (u32, u32),
    /// Range in `Lines::runs`, earliest first.
    runs: (u32, u32),
}

/// One trip on one service day.
#[derive(Debug, Clone, Copy)]
struct Run {
    trip_idx: u32,
    epoch_day: i32,
    /// Unix seconds that the trip's `departure_s` values count from.
    base: i64,
    /// This trip's first entry in `Lines::times`.
    first: u32,
}

// Recompute on live refresh, never in a plan. Disable for the original ±1h scan.
const TIGHT_LIVE_BOUNDS: bool = true;

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
struct Slack {
    late: i64,
    early: i64,
}

#[derive(Debug)]
pub(crate) struct LiveBounds {
    generation: Arc<()>,
    by_line: Vec<Slack>,
}

#[derive(Debug, Default)]
pub struct Lines {
    // A graph reload can change run ranges even under the same feed version.
    generation: Arc<()>,
    lines: Vec<Line>,
    stops: Vec<LineStop>,
    runs: Vec<Run>,
    /// Parallel to `trip_stops_flat`, gaps filled in and never decreasing.
    times: Vec<i32>,
    /// For stop `s`: `at_stop[at_start[s]..at_start[s + 1]]` = (line, position).
    at_start: Vec<u32>,
    at_stop: Vec<(u32, u32)>,
}

impl Lines {
    /// Bound every usable boarding prediction, including all service days.
    /// Stale predictions can only widen these bounds. Missing predictions
    /// use the schedule (zero), as do deltas rejected by Scan::effective.
    pub(crate) fn live_bounds(&self, live: &LiveDelays) -> Option<LiveBounds> {
        if !TIGHT_LIVE_BOUNDS {
            return None;
        }
        let mut by_line = Vec::with_capacity(self.lines.len());
        for line in &self.lines {
            let mut slack = Slack::default();
            let stops = &self.stops[line.stops.0 as usize..line.stops.1 as usize];
            for run in &self.runs[line.runs.0 as usize..line.runs.1 as usize] {
                if !live.has_trip(run.trip_idx) {
                    continue;
                }
                for (pos, stop) in stops.iter().enumerate() {
                    if let Some(p) = live.get(run.trip_idx, run.epoch_day, stop.stop_sequence) {
                        let scheduled = run.base + self.times[run.first as usize + pos] as i64;
                        let delta = p.timestamp() - scheduled;
                        if delta.abs() <= MAX_LIVE_DELTA_S {
                            slack.late = slack.late.max(delta);
                            slack.early = slack.early.max(-delta);
                        }
                    }
                }
            }
            by_line.push(slack);
        }
        Some(LiveBounds { generation: self.generation.clone(), by_line })
    }

    fn slack(&self, live: &LiveDelays, live_ok: bool, line: usize) -> Slack {
        if !live_ok {
            return Slack::default();
        }
        if let Some(b) = &live.bounds {
            if Arc::ptr_eq(&self.generation, &b.generation) {
                return b.by_line[line];
            }
        }
        Slack { late: MAX_LIVE_DELTA_S, early: MAX_LIVE_DELTA_S }
    }

    /// Patterns a rider can use at `stop`: to get on (`boarding`) or to get off.
    pub fn patterns_at(&self, stop: u32, boarding: bool) -> impl Iterator<Item = u32> + '_ {
        let (a, b) = (self.at_start[stop as usize], self.at_start[stop as usize + 1]);
        self.at_stop[a as usize..b as usize].iter().filter_map(move |&(l, pos)| {
            let line = self.lines[l as usize];
            let usable = if boarding {
                pos + 1 < line.stops.1 - line.stops.0
                    && self.stops[(line.stops.0 + pos) as usize].boardable
            } else {
                pos > 0
            };
            usable.then_some(line.pattern_idx)
        })
    }

    pub fn build(
        n_stops: usize,
        departures: &[Departure],
        ranges: &HashMap<(u32, i32), (u32, u32)>,
        trip_stops_flat: &[TripStop],
        trip_stops_range: &[(u32, u32)],
    ) -> Self {
        let mut times = vec![0i32; trip_stops_flat.len()];
        for &(start, len) in trip_stops_range {
            let mut last: Option<i32> = None;
            for i in start as usize..(start + len) as usize {
                let t = trip_stops_flat[i]
                    .departure_s
                    .unwrap_or_else(|| last.map_or(0, |l| l + DEFAULT_INTER_STOP_S));
                let t = last.map_or(t, |l| t.max(l));
                times[i] = t;
                last = Some(t);
            }
        }

        // Which trips run on which days, and where each can be boarded.
        let n_trips = trip_stops_range.len();
        let mut boardable = vec![false; trip_stops_flat.len()];
        let mut ids: Vec<(u32, u32)> = vec![(u32::MAX, u32::MAX); n_trips]; // (pattern, route)
        let mut base: FxHashMap<(u32, i32), i64> = FxHashMap::default();
        let mut uneven = 0usize;
        let mut buckets: Vec<_> = ranges.iter().map(|(&k, &r)| (r, k.1)).collect();
        buckets.sort_unstable();
        for ((start, len), epoch_day) in buckets {
            for d in &departures[start as usize..(start + len) as usize] {
                let (first, n) = trip_stops_range[d.trip_idx as usize];
                let calls = &trip_stops_flat[first as usize..(first + n) as usize];
                let Ok(pos) = calls.binary_search_by_key(&d.stop_sequence, |c| c.stop_sequence)
                else {
                    continue;
                };
                let i = first as usize + pos;
                boardable[i] |= d.boardable;
                ids[d.trip_idx as usize] = (d.pattern_idx, d.route_idx);
                let from_row = d.departs_at.timestamp() - times[i] as i64;
                let b = *base.entry((d.trip_idx, epoch_day)).or_insert(from_row);
                uneven += (b != from_row) as usize;
            }
        }
        if uneven > 0 {
            tracing::warn!(uneven, "departure rows that disagree with their trip's stop times");
        }

        // Group runs by (pattern, route, exact stop list).
        let mut keys: Vec<(u32, i32, i64)> = base.iter().map(|(&(t, d), &b)| (t, d, b)).collect();
        keys.sort_unstable();
        let mut groups: FxHashMap<(u32, u32, Vec<LineStop>), Vec<Run>> = FxHashMap::default();
        for (trip_idx, epoch_day, base) in keys {
            let (first, n) = trip_stops_range[trip_idx as usize];
            let stops: Vec<LineStop> = (first as usize..(first + n) as usize)
                .map(|i| LineStop {
                    stop_idx: trip_stops_flat[i].stop_idx,
                    stop_sequence: trip_stops_flat[i].stop_sequence,
                    boardable: boardable[i],
                })
                .collect();
            let (pattern, route) = ids[trip_idx as usize];
            groups
                .entry((pattern, route, stops))
                .or_default()
                .push(Run { trip_idx, epoch_day, base, first });
        }

        let mut ordered: Vec<_> = groups.into_iter().collect();
        ordered.sort_by_key(|(k, runs)| (k.0, k.1, runs[0].base, runs[0].first));

        let mut out = Lines::default();
        for ((pattern_idx, route_idx, stops), mut runs) in ordered {
            let n = stops.len();
            let at = |r: &Run, p: usize| r.base + times[r.first as usize + p] as i64;
            runs.sort_by_key(|r| (at(r, 0), r.trip_idx, r.epoch_day));

            // Split so that no trip passes another within a line.
            let mut split: Vec<Vec<Run>> = Vec::new();
            for r in runs {
                let fits = split.iter_mut().find(|line| {
                    let last = line.last().unwrap();
                    (0..n).all(|p| at(last, p) <= at(&r, p))
                });
                match fits {
                    Some(line) => line.push(r),
                    None => split.push(vec![r]),
                }
            }

            let stops_from = out.stops.len() as u32;
            out.stops.extend(stops);
            for line in split {
                let runs_from = out.runs.len() as u32;
                out.runs.extend(line);
                out.lines.push(Line {
                    pattern_idx,
                    route_idx,
                    stops: (stops_from, stops_from + n as u32),
                    runs: (runs_from, out.runs.len() as u32),
                });
            }
        }

        let mut pairs: Vec<(u32, u32, u32)> = Vec::new();
        for (l, line) in out.lines.iter().enumerate() {
            let stops = &out.stops[line.stops.0 as usize..line.stops.1 as usize];
            for (p, s) in stops.iter().enumerate() {
                pairs.push((s.stop_idx, l as u32, p as u32));
            }
        }
        pairs.sort_unstable();
        out.at_start = vec![0; n_stops + 1];
        for &(s, _, _) in &pairs {
            out.at_start[s as usize + 1] += 1;
        }
        for s in 0..n_stops {
            out.at_start[s + 1] += out.at_start[s];
        }
        out.at_stop = pairs.into_iter().map(|(_, l, p)| (l, p)).collect();
        out.times = times;
        out.runs.shrink_to_fit();
        out.stops.shrink_to_fit();
        tracing::info!(lines = out.lines.len(), runs = out.runs.len(), "built search lines");
        out
    }
}

/// A marked stop's state as it was when the round began.
#[derive(Clone, Copy)]
struct Ready {
    /// Earliest unix second a vehicle may leave. `i64::MAX` = can't board here.
    at: i64,
    /// Position in `marked`, used to break ties the same way every time.
    rank: u32,
}

const NOT_READY: Ready = Ready { at: i64::MAX, rank: u32::MAX };

struct Scan<'a> {
    graph: &'a Graph,
    /// `depart_at` as unix seconds, rounded up.
    t0: i64,
    now: i64,
    cutoff: i64,
    dates: Vec<i32>,
    prefs: &'a UserPrefs,
    live: &'a LiveDelays,
    live_ok: bool,
    alerts: &'a ActiveAlerts,
    arrive_limit_s: u32,
    best: &'a mut [StopState],
    /// Rank behind each stop's current improvement from this round.
    won_by: Vec<u32>,
    result: RoundResult,
}

/// The trip being ridden along a line.
#[derive(Clone, Copy)]
struct Riding {
    run: usize,
    from_stop: u32,
    rank: u32,
    /// Seconds after `depart_at` at boarding.
    board_s: u32,
    board_time: i32,
}

impl<'a> Scan<'a> {
    /// (effective departure, live prediction used), same rules as `round.rs`.
    fn effective(&self, scheduled: i64, live: Option<DateTime<Utc>>) -> (i64, bool) {
        match live {
            Some(p) => {
                let p = p.timestamp();
                if (p - scheduled).abs() > MAX_LIVE_DELTA_S || p < self.now - MAX_LIVE_STALENESS_S {
                    (scheduled, false)
                } else {
                    (p, true)
                }
            }
            None => (scheduled, false),
        }
    }

    fn note_alert(&mut self, route_idx: u32) {
        if !self.result.alert_routes.contains(&route_idx) {
            self.result.alert_routes.push(route_idx);
        }
    }

    #[inline]
    fn improve(&mut self, target: u32, rank: u32, state: StopState) {
        let t = target as usize;
        let old = self.best[t].arrival_s;
        if state.arrival_s < old || (state.arrival_s == old && rank < self.won_by[t]) {
            if state.arrival_s < old {
                self.result.transit_improved.push(target);
            }
            self.best[t] = state;
            self.won_by[t] = rank;
        }
    }

    fn wheelchair_blocked(&self, stop_idx: u32) -> bool {
        self.prefs.wheelchair_mode
            && self.graph.stops[stop_idx as usize].wheelchair_boarding == Some(2)
    }

    fn scan_line(&mut self, lines: &Lines, index: usize, from_pos: usize, ready: &[Ready]) {
        let line = lines.lines[index];
        let stops = &lines.stops[line.stops.0 as usize..line.stops.1 as usize];
        let runs = &lines.runs[line.runs.0 as usize..line.runs.1 as usize];
        let slack = lines.slack(self.live, self.live_ok, index);
        let mut riding: Option<Riding> = None;

        for pos in from_pos..stops.len() {
            let here = stops[pos];
            let stop = here.stop_idx;

            if riding.is_some() && !self.alerts.can_leave(line.pattern_idx, stops[pos - 1].stop_idx) {
                riding = None; // closed segment: can't ride further
            }

            // Get off here.
            if let Some(r) = riding {
                let time = lines.times[runs[r.run].first as usize + pos];
                let arrival_s = r.board_s + (time - r.board_time) as u32;
                if arrival_s <= self.arrive_limit_s
                    && arrival_s <= self.best[stop as usize].arrival_s
                    && self.alerts.can_board_alight(line.pattern_idx, stop)
                    && !self.wheelchair_blocked(stop)
                {
                    self.improve(
                        stop,
                        r.rank,
                        StopState {
                            arrival_s,
                            from_stop: r.from_stop,
                            trip_idx: runs[r.run].trip_idx,
                            kind: TripKind::Transit,
                            board_departs_s: r.board_s,
                            walk_m: 0.0,
                            live: false,
                            delay_s: 0,
                        },
                    );
                }
            }

            // Get on here.
            let Ready { at, rank } = ready[stop as usize];
            if at == i64::MAX || !here.boardable || at > self.cutoff {
                continue;
            }
            let time_at = |run: &Run| run.base + lines.times[run.first as usize + pos] as i64;
            // Already on a trip that leaves before the rider could be here:
            // no earlier one is catchable. (Live delays can break that.)
            if let Some(r) = riding {
                if !self.live_ok && at > time_at(&runs[r.run]) {
                    continue;
                }
            }

            let blocked = self.alerts.blocked_routes.contains(&line.route_idx)
                || !self.alerts.can_board_alight(line.pattern_idx, stop);
            let mut best_effective = i64::MAX;
            let first = runs.partition_point(|run| time_at(run) < at - slack.late);

            for (i, run) in runs.iter().enumerate().skip(first) {
                let scheduled = time_at(run);
                // Nothing scheduled this late can beat what is already found.
                if scheduled > self.cutoff + slack.early || scheduled - slack.early >= best_effective {
                    break;
                }
                // Later trips than the one being ridden only matter if live.
                if !self.live_ok && riding.map_or(false, |r| i > r.run) {
                    break;
                }
                if !self.dates.contains(&run.epoch_day) {
                    continue;
                }
                if self.live_ok
                    && self.live.already_passed(run.trip_idx, run.epoch_day, here.stop_sequence)
                {
                    self.result.passed_skipped += 1;
                    continue;
                }
                let has_live = self.live_ok && self.live.has_trip(run.trip_idx);
                let prediction = if has_live {
                    self.live.get(run.trip_idx, run.epoch_day, here.stop_sequence)
                } else {
                    None
                };
                let (effective, used_live) = self.effective(scheduled, prediction);
                if effective < at || effective > self.cutoff {
                    continue;
                }
                if blocked {
                    self.note_alert(line.route_idx);
                    break;
                }
                if self.live_ok && self.live.is_cancelled(run.trip_idx, run.epoch_day) {
                    self.result.cancelled_skipped += 1;
                    continue;
                }
                if has_live && self.live.is_skipped(run.trip_idx, run.epoch_day, here.stop_sequence)
                {
                    continue;
                }
                if self.prefs.wheelchair_mode
                    && self.graph.trips[run.trip_idx as usize].wheelchair_accessible == Some(2)
                {
                    continue;
                }

                self.result.boardable_count += 1;
                if has_live {
                    if prediction.is_some() {
                        self.result.live_hits += 1;
                    } else {
                        self.result.live_misses += 1;
                    }
                }
                if effective >= best_effective {
                    continue;
                }
                best_effective = effective;

                if has_live {
                    // Predictions can differ stop by stop, so a live trip is
                    // followed on its own to the end of the line.
                    self.result.expanded_count += 1;
                    self.ride_live(lines, line, run, pos, rank, effective, scheduled, used_live);
                    continue;
                }
                // Switch to an earlier trip, or to a better boarding stop for
                // the same one (affects only stops further on).
                if riding.map_or(true, |r| i < r.run || (i == r.run && rank < r.rank)) {
                    self.result.expanded_count += 1;
                    riding = Some(Riding {
                        run: i,
                        from_stop: stop,
                        rank,
                        board_s: (effective - self.t0) as u32,
                        board_time: lines.times[run.first as usize + pos],
                    });
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ride_live(
        &mut self,
        lines: &Lines,
        line: Line,
        run: &Run,
        board_pos: usize,
        rank: u32,
        effective: i64,
        scheduled: i64,
        used_live: bool,
    ) {
        let stops = &lines.stops[line.stops.0 as usize..line.stops.1 as usize];
        let from_stop = stops[board_pos].stop_idx;
        let board_s = (effective - self.t0) as u32;
        let delay_s = if used_live { (effective - scheduled) as i32 } else { 0 };
        let board_time = lines.times[run.first as usize + board_pos];
        let mut last_arrival_s = board_s;

        for pos in board_pos + 1..stops.len() {
            if !self.alerts.can_leave(line.pattern_idx, stops[pos - 1].stop_idx) {
                break;
            }
            let here = stops[pos];
            let delta = (lines.times[run.first as usize + pos] - board_time) as u32;
            let static_s = board_s + delta;
            let mut arrival_s = static_s;
            let prediction = self.live.get(run.trip_idx, run.epoch_day, here.stop_sequence);
            if prediction.is_some() {
                let (eff, _) = self.effective(scheduled + delta as i64, prediction);
                arrival_s = (eff - self.t0).max(0) as u32;
            }
            // Out-of-order live data: fall back to the schedule.
            if arrival_s < board_s || arrival_s < last_arrival_s {
                arrival_s = static_s.max(last_arrival_s);
            }
            last_arrival_s = arrival_s;
            if arrival_s > self.arrive_limit_s {
                break;
            }
            let target = here.stop_idx;
            if arrival_s > self.best[target as usize].arrival_s
                || !self.alerts.can_board_alight(line.pattern_idx, target)
                || self.live.is_skipped(run.trip_idx, run.epoch_day, here.stop_sequence)
                || self.wheelchair_blocked(target)
            {
                continue;
            }
            self.improve(
                target,
                rank,
                StopState {
                    arrival_s,
                    from_stop,
                    trip_idx: run.trip_idx,
                    kind: TripKind::Transit,
                    board_departs_s: board_s,
                    walk_m: 0.0,
                    live: used_live,
                    delay_s,
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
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
    if !USE_LINE_SCAN {
        return round::expand_round(
            graph, best, marked, depart_at, service_dates, board_cutoff, prefs,
            weather_multiplier, live, alerts, banned_routes, arrive_limit_s,
        );
    }

    let lines = &graph.lines;
    let now = Utc::now();
    let t0 = depart_at.timestamp() + (depart_at.timestamp_subsec_nanos() > 0) as i64;
    let mut cutoff = board_cutoff.timestamp();
    if arrive_limit_s != INF {
        cutoff = cutoff.min(depart_at.timestamp() + arrive_limit_s as i64);
    }

    // Read the marked stops before changing anything, so one round can't
    // chain two vehicles together. Queue each line from its first marked stop.
    let mut ready = vec![NOT_READY; graph.stops.len()];
    let mut from = vec![u32::MAX; lines.lines.len()];
    let mut queue: Vec<u32> = Vec::new();
    for (rank, &s) in marked.iter().enumerate() {
        let state = best[s as usize];
        if state.arrival_s == INF
            || (prefs.wheelchair_mode && graph.stops[s as usize].wheelchair_boarding == Some(2))
        {
            continue;
        }
        let margin = if state.kind == TripKind::Origin {
            ORIGIN_BUFFER_S
        } else {
            prefs.min_connection_s.max(0)
        };
        // Walking needed to stand at this stop. Lower rank wins ties, so the
        // boarding stop with less walking is kept for the same vehicle.
        let walk_s = match state.kind {
            TripKind::Origin => state.arrival_s,
            TripKind::Transfer => state.arrival_s.saturating_sub(state.board_departs_s),
            _ => 0,
        };
        let rank = if PREFER_LESS_WALK_BOARDING {
            (walk_s.min(0xFFFF) << 16) | (rank as u32).min(0xFFFF)
        } else {
            rank as u32
        };
        ready[s as usize] = Ready { at: t0 + state.arrival_s as i64 + margin, rank };
        let (a, b) = (lines.at_start[s as usize], lines.at_start[s as usize + 1]);
        for &(line, pos) in &lines.at_stop[a as usize..b as usize] {
            let first = &mut from[line as usize];
            if *first == u32::MAX {
                queue.push(line);
            }
            *first = (*first).min(pos);
        }
    }
    queue.sort_unstable();

    let live_ok = live.unusable_reason(graph, depart_at, now).is_none();
    let mut scan = Scan {
        graph,
        t0,
        now: now.timestamp(),
        cutoff,
        dates: service_dates.iter().map(|&d| days_from_epoch(d)).collect(),
        prefs,
        live,
        live_ok,
        alerts,
        arrive_limit_s,
        best,
        won_by: vec![0; graph.stops.len()],
        result: RoundResult::default(),
    };
    for &l in &queue {
        let line = lines.lines[l as usize];
        if banned_routes.contains(&line.route_idx) {
            continue;
        }
        scan.scan_line(lines, l as usize, from[l as usize] as usize, &ready);
    }

    let Scan { best, mut result, .. } = scan;
    result.transit_improved.sort_unstable();
    result.transit_improved.dedup();

    debug!(
        from_stops = marked.len(),
        lines = queue.len(),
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
    for s in &alerts.shuttles {
        for (a, b) in [(s.from_stop, s.to_stop), (s.to_stop, s.from_stop)] {
            let st = best[a as usize];
            if st.arrival_s == INF {
                continue;
            }
            if prefs.wheelchair_mode && graph.stops[b as usize].wheelchair_boarding == Some(2) {
                continue;
            }
            let margin = if st.kind == TripKind::Origin {
                ORIGIN_BUFFER_S as u32
            } else {
                prefs.min_connection_s.max(0) as u32
            };
            let depart = st.arrival_s + margin + s.headway_s / 2;
            let arrive = depart + s.travel_s;
            if arrive < best[b as usize].arrival_s {
                best[b as usize] = StopState {
                    arrival_s: arrive,
                    from_stop: a,
                    trip_idx: u32::MAX,
                    kind: TripKind::Shuttle,
                    board_departs_s: depart,
                    walk_m: 0.0,
                    live: false,
                    delay_s: 0,
                };
                result.transfer_improved.push(b);
            }
        }
    }

    result
}

#[cfg(test)]
mod tests;
