//! Layer 8/9 — score sandwich + dominance filter.

pub mod comfort;
pub mod detour;
pub mod occupancy;
pub mod reliability;
pub mod time;
pub mod transfers;
pub mod types;
pub mod waiting;
pub mod walking;
pub mod weather;

pub use types::{Preset, ScoreReason, ScoredJourney, Weights};

use chrono::{DateTime, Utc};

use crate::graph::reliability::ReliabilityCache;
use crate::journey::types::{JourneyResponse, ResponseLeg};

/// Global multiplier for the reliability dimension weight.
///
/// Keep at 0.10 while historical reliability data accumulates.
/// Raise to approximately 0.5 once sufficient real data is available.
const RELIABILITY_WEIGHT_MULTIPLIER: f64 = 0.10;

/// Weight of the detour dimension. Raise to 2.0–3.0 if detours don't
/// change the ranking enough in testing.
const DETOUR_WEIGHT_SCALE: f64 = 4.0;

// ────────────────────────────────────────────────────────────────────────────
// User tuning
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Tuning {
    pub transfer_mult: f64,
    pub wait_mult: f64,
    pub comfort_mult: f64,
    pub walk_mult: f64,
    pub crowd_weight: f64,
    pub prefer_subway: bool,
}

impl Tuning {
    pub fn from_filters(
        f: &crate::context::loader::PlanFilters,
        prefs: &crate::context::loader::UserPrefs,
        preset: Preset,
    ) -> Self {
        let prefer_subway = f.prefer_subway.unwrap_or(preset == Preset::Comfort);

        Self {
            transfer_mult: match f.transfer_sensitivity.as_deref() {
                Some("low") => 0.5,
                Some("high") => 2.0,
                _ => 1.0,
            },

            wait_mult: if f.minimize_wait.unwrap_or(false) {
                2.0
            } else {
                1.0
            },

            // Comfort only counts when explicitly requested.
            comfort_mult: if prefer_subway {
                2.0
            } else if preset == Preset::Comfort {
                1.0
            } else {
                0.0
            },

            walk_mult: if prefs.prefer_less_walking {
                1.5
            } else {
                1.0
            },

            crowd_weight: if f.avoid_crowding.unwrap_or(false) {
                1.0
            } else {
                0.3
            },

            prefer_subway,
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Scoring context
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeMode {
    LeaveAt,
    ArriveBy,
}

pub struct ScoreContext<'a> {
    pub requested_depart_at: DateTime<Utc>,
    pub requested_arrive_at: Option<DateTime<Utc>>,
    pub mode: TimeMode,
    pub max_walk_m: i32,
    pub hour: u8,
    pub day_type: String,
    pub reliability: Option<&'a ReliabilityCache>,
    pub tuning: &'a Tuning,
    /// Route IDs with an active detour (from `ActiveAlerts::detour_route_ids`).
    pub detours: &'a rustc_hash::FxHashSet<String>,
}

// ────────────────────────────────────────────────────────────────────────────
// Layer 8 — journey scoring
// ────────────────────────────────────────────────────────────────────────────

pub fn score(
    journeys: Vec<JourneyResponse>,
    preset: Preset,
    ctx: &ScoreContext<'_>,
) -> Vec<ScoredJourney> {
    if journeys.is_empty() {
        return Vec::new();
    }

    let (fastest_arrival_s, window_s): (f64, i64) = match ctx.mode {
        TimeMode::LeaveAt => {
            let fastest = journeys
                .iter()
                .map(|j| (j.arrive_at - ctx.requested_depart_at).num_seconds().max(1))
                .min()
                .unwrap_or(1)
                .max(1);
            (fastest as f64, 3600)
        }
        TimeMode::ArriveBy => {
            let deadline = ctx.requested_arrive_at.unwrap_or(ctx.requested_depart_at);
            (1.0, (deadline - ctx.requested_depart_at).num_seconds().max(3600))
        }
    };

    // ── Apply dynamic user preference multipliers ───────────────────────────

    let mut weights = preset.weights();

    weights.transfers *= ctx.tuning.transfer_mult;
    weights.waiting *= ctx.tuning.wait_mult;
    weights.comfort *= ctx.tuning.comfort_mult;
    weights.walking *= ctx.tuning.walk_mult;

    // ── Score every journey ─────────────────────────────────────────────────

    let mut scored: Vec<ScoredJourney> = journeys
        .into_iter()
        .map(|j| {
            let mut reasons = Vec::new();

            // ── DEPARTURE SLIP ──────────────────────────────────────────────

            let slip_s = match ctx.mode {
                TimeMode::LeaveAt => first_departure_slack(&j)
                    .map(|d| (d - ctx.requested_depart_at).num_seconds())
                    .unwrap_or(0),

                TimeMode::ArriveBy => first_departure(&j)
                    .map(|d| {
                        (ctx.requested_arrive_at.unwrap_or(ctx.requested_depart_at) - d)
                            .num_seconds()
                    })
                    .unwrap_or(0),
            };

            // ── TIME ────────────────────────────────────────────────────────

            let (t_score, t_reason) = match ctx.mode {
                TimeMode::LeaveAt => {
                    let arrival_s = (j.arrive_at - ctx.requested_depart_at)
                        .num_seconds()
                        .max(1) as f64;

                    time::score(arrival_s, fastest_arrival_s)
                }

                TimeMode::ArriveBy => {
                    let deadline = ctx
                        .requested_arrive_at
                        .unwrap_or(ctx.requested_depart_at);

                    let slack_s = (deadline - j.arrive_at).num_seconds();

                    time::score_arrive_by(slack_s, window_s)
                }
            };

            reasons.push(ScoreReason {
                dimension: "time",
                score: t_score,
                weight: weights.time,
                reason: t_reason,
            });

            // ── WALKING ─────────────────────────────────────────────────────

            let (w_score, w_reason) =
                walking::score(j.total_walk_m, ctx.max_walk_m.max(1) as f64);

            reasons.push(ScoreReason {
                dimension: "walking",
                score: w_score,
                weight: weights.walking,
                reason: w_reason,
            });

            // ── TRANSFERS ───────────────────────────────────────────────────

            let (tr_score, tr_reason) = transfers::score(j.real_transfers);

            reasons.push(ScoreReason {
                dimension: "transfers",
                score: tr_score,
                weight: weights.transfers,
                reason: tr_reason,
            });

            // ── WAITING ─────────────────────────────────────────────────────
            //
            // Only LeaveAt departure slip represents waiting at the origin.
            // ArriveBy slip represents deadline minus departure, not waiting.

            let home_wait = if ctx.mode == TimeMode::LeaveAt {
                slip_s.max(0) as u32
            } else {
                0
            };

            let (wa_score, wa_reason) = waiting::score(
                j.total_wait_seconds + home_wait,
                j.total_seconds + home_wait,
            );

            reasons.push(ScoreReason {
                dimension: "waiting",
                score: wa_score,
                weight: weights.waiting,
                reason: wa_reason,
            });

            // ── WEATHER ─────────────────────────────────────────────────────

            if let Some((s, r)) = weather::score(&j) {
                reasons.push(ScoreReason {
                    dimension: "weather",
                    score: s,
                    weight: weights.weather,
                    reason: r,
                });
            }

            // ── RELIABILITY ─────────────────────────────────────────────────

            if let Some(cache) = ctx.reliability {
                if let Some((s, r)) = reliability::score(&j, cache, ctx.hour, &ctx.day_type) {
                    reasons.push(ScoreReason {
                        dimension: "reliability",
                        score: s,
                        weight: weights.reliability * RELIABILITY_WEIGHT_MULTIPLIER,
                        reason: r,
                    });
                }
            }

            // ── DETOUR ──────────────────────────────────────────────────────
            // Independent of reliability stats; skipped when no detours are active.

            if let Some((s, r)) = detour::score(&j, ctx.detours) {
                reasons.push(ScoreReason {
                    dimension: "detour",
                    score: s,
                    weight: weights.detour * DETOUR_WEIGHT_SCALE,
                    reason: r,
                });
            }

            // ── COMFORT ─────────────────────────────────────────────────────

            if weights.comfort > 0.0 {
                if let Some((s, r)) = comfort::score(&j) {
                    reasons.push(ScoreReason {
                        dimension: "comfort",
                        score: s,
                        weight: weights.comfort,
                        reason: r,
                    });
                }
            }

            // ── OCCUPANCY / CROWDING ────────────────────────────────────────

            if let Some((s, r)) = occupancy::score(&j) {
                reasons.push(ScoreReason {
                    dimension: "occupancy",
                    score: s,
                    weight: ctx.tuning.crowd_weight,
                    reason: r,
                });
            }

            // ── FINAL WEIGHTED SCORE ────────────────────────────────────────

            let total_weight: f64 = reasons.iter().map(|r| r.weight).sum();

            let total_score = if total_weight > 0.0 {
                reasons.iter().map(|r| r.score * r.weight).sum::<f64>() / total_weight
            } else {
                0.0
            };

            ScoredJourney {
                journey: j,
                score: total_score,
                reasons,
                departure_slip_s: slip_s,
            }
        })
        .collect();

    // ── Sort highest scoring journeys first ──────────────────────────────────

    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.departure_slip_s.cmp(&b.departure_slip_s))
    });

    scored
}

// ────────────────────────────────────────────────────────────────────────────
// Departure helper
// ────────────────────────────────────────────────────────────────────────────

const SLIP_INCLUDES_LEAVE_LATER: bool = true;

/// First departure plus the avoidable "leave later" slack that build_wait
/// removed from the origin wait's duration_s but kept in its timestamps.
fn first_departure_slack(j: &JourneyResponse) -> Option<DateTime<Utc>> {
    let base = first_departure(j)?;
    if !SLIP_INCLUDES_LEAVE_LATER {
        return Some(base);
    }
    for leg in &j.legs {
        match leg {
            ResponseLeg::Transit(_) => break,
            ResponseLeg::Wait(w) => {
                let span = (w.arrive_at - w.depart_at).num_seconds();
                let slack = (span - w.duration_s as i64).max(0);
                return Some(base + chrono::Duration::seconds(slack));
            }
            _ => {}
        }
    }
    Some(base)
}

fn first_departure(j: &JourneyResponse) -> Option<DateTime<Utc>> {
    match j.legs.first()? {
        ResponseLeg::Walk(w) => Some(w.depart_at),
        ResponseLeg::Transit(t) => Some(t.depart_at),
        ResponseLeg::Wait(w) => Some(w.depart_at),
        ResponseLeg::Dwell(d) => Some(d.arrive_at),
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Layer 9 — dominance filter
// ────────────────────────────────────────────────────────────────────────────

pub fn dominance_filter(mut journeys: Vec<ScoredJourney>) -> Vec<ScoredJourney> {
    if journeys.len() <= 1 {
        return journeys;
    }

    journeys.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut kept: Vec<ScoredJourney> = Vec::with_capacity(journeys.len());

    for j in journeys {
        let dominated = kept.iter().any(|k| dominates(k, &j));

        if !dominated {
            kept.push(j);
        }
    }

    kept
}

/// true: "better" means arrives no later AND lets you leave no earlier.
/// false: compares total_seconds (previous behaviour).
const DOMINANCE_USES_CLOCK_TIMES: bool = true;

fn dominates(a: &ScoredJourney, b: &ScoredJourney) -> bool {
    if DOMINANCE_USES_CLOCK_TIMES {
        let (a_j, b_j) = (&a.journey, &b.journey);
        let (a_leave, b_leave) = (first_departure_slack(a_j), first_departure_slack(b_j));

        let equal_or_better = a.score >= b.score
            && a_j.arrive_at <= b_j.arrive_at
            && a_leave >= b_leave
            && a_j.total_walk_m <= b_j.total_walk_m
            && a_j.real_transfers <= b_j.real_transfers;

        let strictly_better = a.score > b.score
            || a_j.arrive_at < b_j.arrive_at
            || a_leave > b_leave
            || a_j.total_walk_m < b_j.total_walk_m
            || a_j.real_transfers < b_j.real_transfers;

        return equal_or_better && strictly_better;
    }

    let a_j = &a.journey;
    let b_j = &b.journey;

    let equal_or_better = a.score >= b.score
        && a_j.total_seconds <= b_j.total_seconds
        && a_j.total_walk_m <= b_j.total_walk_m
        && a_j.real_transfers <= b_j.real_transfers;

    let strictly_better = a.score > b.score
        || a_j.total_seconds < b_j.total_seconds
        || a_j.total_walk_m < b_j.total_walk_m
        || a_j.real_transfers < b_j.real_transfers;

    equal_or_better && strictly_better
}