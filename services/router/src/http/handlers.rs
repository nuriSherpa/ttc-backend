use std::sync::atomic::Ordering;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use chrono::{DateTime, Datelike, Timelike, Utc};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::context::loader::{LatLon, PlanFilters};
use crate::http::errors::ApiError;
use crate::http::middleware::check_internal_token;
use crate::http::plan_timing as timing;
use crate::AppState;

use axum::extract::Query;

/// How many nearest stops get a real OSM route + geometry.
const MAX_REAL_ROUTES: usize = 24;

/// true: origin and destination walk routing run at the same time.
/// false: one after the other (previous behaviour).
const PARALLEL_WALK_SIDES: bool = true;

/// If either side is empty, the pipeline can only consider a direct walk.
const SKIP_UNPAIRED_ACCESS: bool = true;
/// Existing final-tier ceiling, also bounds stop discovery in all expansions.
const GTA_WALK_CAP_M: i32 = 5000;

/// A stop with no routable walk path is still offered if it is this close in a straight line.
const STRAIGHT_FALLBACK_M: f64 = 300.0;

/// Python's router has no darkness penalty. Keep false to match it exactly.
const ROUTE_DARK_PENALTY: bool = false;

#[derive(Deserialize)]
pub struct PlanRequest {
    pub user_id: Option<Uuid>,
    pub origin: LatLon,
    pub destination: LatLon,
    pub depart_at: Option<DateTime<Utc>>,
    pub arrive_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub filters: PlanFilters,
    #[serde(default)]
    pub preferences: Option<PlanFilters>,
    #[serde(default)]
    pub preset: Option<String>,
    /// agency -> pack version stored on the device
    #[serde(default)]
    pub packs: std::collections::HashMap<String, String>,
}

#[derive(Serialize)]
pub struct PlanResponse {
    pub recommended: Option<serde_json::Value>,
    pub alternatives: Vec<serde_json::Value>,
    pub meta: PlanMeta,
}

#[derive(Serialize)]
pub struct PlanMeta {
    pub as_of: DateTime<Utc>,
    pub data_freshness_s: u64,
    pub graph_loaded: bool,
    pub gates_applied: Vec<String>,
    pub warnings: Vec<String>,
}

// ────────────────────────────────────────────────────────────────────────────
// /health
// ────────────────────────────────────────────────────────────────────────────

pub async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let pg_ok = sqlx::query("SELECT 1")
        .fetch_one(&state.pg)
        .await
        .is_ok();

    let redis_ok = {
        let mut r = state.redis.clone();
        match r.get::<_, Option<String>>("__health_probe__").await {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(err = %e, "redis health check failed");
                false
            }
        }
    };

    let graph_loaded = state.graph_loaded.load(Ordering::Relaxed);
    let ok = pg_ok && redis_ok && graph_loaded;

    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    let body = Json(serde_json::json!({
        "ok": ok,
        "pg": pg_ok,
        "redis": redis_ok,
        "graph_loaded": graph_loaded,
        "uptime_s": state.started_at.elapsed().as_secs(),
        "version": "0.1.0",
    }));

    (status, body)
}

pub async fn graph_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    check_internal_token(&state, &headers)?;

    let graph = state.graph.read().await;

    Ok(Json(serde_json::json!({
        "feed_version": graph.feed_version,
        "loaded_at": graph.loaded_at,
        "load_duration_ms": graph.load_duration_ms,
        "horizon_days": graph.horizon_days,
        "stops": graph.stops.len(),
        "routes": graph.routes.len(),
        "trips": graph.trips.len(),
        "trip_stops": graph.trip_stops_flat.len(),
        "departures": graph.departures_flat.len(),
        "patterns": graph.patterns.len(),
        "pattern_stops": graph.pattern_stops_flat.len(),
        "station_nodes": graph.station_nodes.len(),
        "pathway_edges": graph.pathway_edges.len(),
    })))
}

// ────────────────────────────────────────────────────────────────────────────
// Route-signature helpers
// ────────────────────────────────────────────────────────────────────────────

fn primary_route_ids(
    journey: &crate::journey::types::JourneyResponse,
) -> Vec<String> {
    use crate::journey::types::ResponseLeg;

    journey
        .legs
        .iter()
        .filter_map(|leg| match leg {
            ResponseLeg::Transit(t) => Some(t.route.route_id.clone()),
            _ => None,
        })
        .collect()
}

fn route_chain(
    journey: &crate::journey::types::JourneyResponse,
) -> Vec<String> {
    primary_route_ids(journey)
}

fn mostly_rail(j: &crate::journey::types::JourneyResponse) -> bool {
    use crate::journey::types::ResponseLeg;

    let (mut rail, mut all) = (0u32, 0u32);

    for l in &j.legs {
        if let ResponseLeg::Transit(t) = l {
            all += t.duration_s;

            if matches!(t.route.route_type, 1 | 2) {
                rail += t.duration_s;
            }
        }
    }

    all == 0 || rail * 2 >= all
}

// ────────────────────────────────────────────────────────────────────────────
// Per-leg reliability + live occupancy
// ────────────────────────────────────────────────────────────────────────────

fn attach_reliability(
    journey: &mut crate::journey::types::JourneyResponse,
    cache: &crate::graph::reliability::ReliabilityCache,
    day_type: &str,
) {
    use crate::journey::types::ResponseLeg;

    for leg in &mut journey.legs {
        if let ResponseLeg::Transit(t) = leg {
            let hour = t
                .depart_at
                .with_timezone(&chrono_tz::America::Toronto)
                .hour() as u8;

            t.reliability_pct =
                crate::score::reliability::lookup(
                    cache,
                    &t.route.route_id,
                    day_type,
                    hour,
                );
        }
    }
}

fn occupancy_from_code(code: i32) -> Option<(&'static str, u8)> {
    match code {
        0 => Some(("EMPTY", 0)),
        1 => Some(("MANY_SEATS_AVAILABLE", 1)),
        2 => Some(("FEW_SEATS_AVAILABLE", 2)),
        3 => Some(("STANDING_ROOM_ONLY", 3)),
        4 => Some(("CRUSHED_STANDING_ROOM_ONLY", 4)),
        5 => Some(("FULL", 5)),
        6 => Some(("NOT_ACCEPTING_PASSENGERS", 5)),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
struct OccupancySnapshot {
    /// (trip_id, occupancy code, received_at ms)
    rows: Vec<(String, i32, i64)>,
}

async fn attach_occupancy(
    redis: &redis::aio::ConnectionManager,
    journeys: &mut [crate::journey::types::JourneyResponse],
) {
    use crate::journey::types::{Occupancy, ResponseLeg};
    use std::collections::HashMap;

    let soon = Utc::now() + chrono::Duration::minutes(30);

    let mut ids: Vec<String> = Vec::new();

    for j in journeys.iter() {
        for leg in &j.legs {
            if let ResponseLeg::Transit(t) = leg {
                if t.depart_at <= soon {
                    ids.push(t.trip_id.clone());
                }
            }
        }
    }

    ids.sort();
    ids.dedup();

    if ids.is_empty() {
        return;
    }

    let snap: OccupancySnapshot =
        match tokio::time::timeout(
            std::time::Duration::from_millis(200),
            crate::db::redis::get_json(redis, "router:occupancy"),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("redis timed out")))
        {
            Ok(Some(s)) => s,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(err = %e, "occupancy lookup failed");
                return;
            }
        };

    let oldest = Utc::now() - chrono::Duration::minutes(5);
    let by_trip: HashMap<String, (i32, DateTime<Utc>)> = snap
        .rows
        .into_iter()
        .filter(|(t, _, _)| ids.binary_search(t).is_ok())
        .filter_map(|(t, o, ms)| Some((t, (o, DateTime::<Utc>::from_timestamp_millis(ms)?))))
        .filter(|(_, (_, at))| *at > oldest)
        .collect();

    for j in journeys.iter_mut() {
        for leg in &mut j.legs {
            if let ResponseLeg::Transit(t) = leg {
                if t.depart_at > soon {
                    continue;
                }

                if let Some(&(code, as_of)) = by_trip.get(&t.trip_id) {
                    if let Some((label, level)) = occupancy_from_code(code) {
                        t.occupancy = Some(Occupancy {
                            status: label.to_string(),
                            level,
                            as_of,
                        });
                    }
                }
            }
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Candidate preparation
// ────────────────────────────────────────────────────────────────────────────

struct Candidates {
    origin: Vec<crate::gates::types::Candidate>,
    dest: Vec<crate::gates::types::Candidate>,
}

fn station_access_candidates(
    graph: &crate::graph::Graph,
    prefs: &crate::context::loader::UserPrefs,
    mut candidates: Vec<crate::gates::types::Candidate>,
    boarding: bool,
) -> Vec<crate::gates::types::Candidate> {
    let initial = candidates.len();
    let mut improved = 0usize;
    let mut rail = 0usize;
    // Use the original street-accessible stops only. Never chain estimates.
    let seeds: Vec<_> = candidates.iter().filter(|c|
        graph.stops[c.stop_idx as usize].parent_station.is_some()
    ).cloned().collect();
    for seed in seeds {
        let Some(base) = seed.walk_estimate.as_ref() else { continue };
        let start = &graph.stops[seed.stop_idx as usize];
        let Some(parent) = start.parent_station.as_ref() else { continue };
        // Look in the right direction even for one-way station pathways.
        let mut consider = |id: u32, edge: &crate::graph::transfer_table::TransferEntry| {
            if id == seed.stop_idx || !edge.is_station { return; }
            let target = &graph.stops[id as usize];
            if target.parent_station.as_ref() != Some(parent)
                || (prefs.wheelchair_mode && target.wheelchair_boarding == Some(2)) {
                return;
            }
            let Some(extra) = crate::graph::transfer_table::effective_seconds(edge,prefs,1.0)
                else { return };
            let mut est = base.clone();
            est.seconds = est.seconds.saturating_add(extra);
            // The table records indoor traversal time but no detailed indoor
            // geometry. Retain the outdoor shape, never draw through tracks.
            est.breakdown.ingredients_applied.push("station_pathway".to_owned());
            let mut c = seed.clone();
            c.stop_idx = id;
            c.walk_estimate = Some(est);
            c.gates_passed.push("station_pathway");
            if let Some(previous) = candidates.iter_mut().find(|old| old.stop_idx == id) {
                if previous.walk_estimate.as_ref().is_some_and(|e|
                    e.seconds <= base.seconds.saturating_add(extra)) { return; }
                *previous = c;
            } else {
                candidates.push(c);
            }
            improved += 1;
        };
        if boarding {
            for edge in &graph.transfer_table.from[seed.stop_idx as usize] {
                consider(edge.to, edge);
            }
        } else {
            for (id, _) in graph.geo_index.nearest(start.lat, start.lon, 600., 128) {
                let stop = &graph.stops[id as usize];
                if stop.parent_station.as_ref() != Some(parent) { continue; }
                for edge in &graph.transfer_table.from[id as usize] {
                    if edge.to == seed.stop_idx { consider(id, edge); }
                }
            }
        }
    }
    for c in &candidates {
        if graph.lines.patterns_at(c.stop_idx,boarding).any(|pi| {
            let route = graph.patterns[pi as usize].route_idx;
            graph.routes[route as usize].route_type == 1
        }) {
            rail += 1;
            let stop = &graph.stops[c.stop_idx as usize];
            tracing::info!(boarding, platform = %stop.name,
                seconds = ?c.walk_estimate.as_ref().map(|e| e.seconds), "STATION_PLATFORM");
        }
    }
    tracing::info!(boarding, initial, improved, rail, "STATION_ACCESS");
    candidates
}

async fn verify_endpoint_walks(
    graph: &crate::graph::Graph,
    walk: &crate::graph::walk::WalkGraph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    pin: &LatLon, anchor: DateTime<Utc>,
    input: Vec<crate::gates::types::Candidate>,
) -> Vec<crate::gates::types::Candidate> {
    let mut out = Vec::with_capacity(input.len());
    let mut settings = None;
    for mut c in input {
        let Some(est) = c.walk_estimate.as_ref() else { continue };
        let pts = est.shape.as_deref().unwrap_or_default();
        let stop = &graph.stops[c.stop_idx as usize];
        let suspect = match pts {
            [a,b] => {
                let chord = haversine_m(a[0],a[1],b[0],b[1]);
                !chord.is_finite() || (est.walk_m-chord).abs() > 3.0_f64.max(chord*0.06)
            }
            [] | [_] => haversine_m(pin.lat,pin.lon,stop.lat,stop.lon) > 2.,
            _ => false,
        };
        if !suspect { out.push(c); continue; }
        let env = match settings {
            Some(v) => v,
            None => {
                let mult = crate::graph::weather::at(weather,pin.lat,pin.lon,anchor).await
                    .map(|w| w.condition.walk_penalty(w.severity) as f64).unwrap_or(1.);
                let v = route_env(mult,anchor,prefs.wheelchair_mode || prefs.avoid_stairs);
                settings = Some(v);
                v
            }
        };
        let route = tokio::task::block_in_place(|| walk.checked_stop_walk(
            (pin.lat,pin.lon),(stop.lat,stop.lon),env));
        let Some(route) = route else {
            tracing::info!(stop=%stop.stop_id, old_m=est.walk_m, "WALK_ENDPOINT no checked route");
            continue;
        };
        let ctx = crate::walk::types::WalkContext {
            from_lat:pin.lat, from_lon:pin.lon, to_lat:stop.lat, to_lon:stop.lon,
            raw_distance_m:route.distance_m / prefs.detour_factor.max(1.),
            depart_at:anchor, user:prefs, weather,
        };
        let mut fixed = crate::walk::pipeline::estimate(&ctx).await;
        tracing::info!(stop=%stop.stop_id, old_m=est.walk_m, new_m=fixed.walk_m,
                       points=route.geometry.len(), "WALK_ENDPOINT rerouted");
        fixed.shape = Some(route.geometry);
        c.walk_estimate = Some(fixed);
        out.push(c);
    }
    crate::gates::max_walk::apply(out,prefs).0
}

async fn prepare_candidates(
    graph: &crate::graph::Graph,
    walk: &crate::graph::walk::WalkGraph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    preset: crate::score::Preset,
    origin: &LatLon,
    destination: &LatLon,
    anchor: DateTime<Utc>,
    final_tier: bool,
) -> (Candidates, f64) {
    let _ = preset;
    let radius = prefs.max_walk_m.max(0) as f64 + 200.;
    tracing::info!(walk_budget_m=prefs.max_walk_m, radius_m=radius, "WALK_EXPAND");

    let (o, d) = if PARALLEL_WALK_SIDES {
        let start = timing::detail_start();
        let (oc, o_ids, o_env) = candidate_stops(
            graph, weather, prefs, origin.lat, origin.lon, radius, anchor, true,
        )
        .await;
        let (dc, d_ids, d_env) = candidate_stops(
            graph, weather, prefs, destination.lat, destination.lon, radius, anchor, false,
        )
        .await;

        // An empty side cannot acquire siblings. If a later tier might pair
        // the stops, keep warming its cache: shared Dijkstra and single-target
        // A* can otherwise choose different paths on the next expansion.
        let skip = SKIP_UNPAIRED_ACCESS && !final_tier && (oc.is_empty() || dc.is_empty());
        timing::candidate_detail(&timing::STOPS, &timing::T4_STOPS, final_tier, start);
        if skip {
            if final_tier {
                tracing::info!(origin_count=oc.len(), destination_count=dc.len(),
                    "WALK_ACCESS no paired candidate stops before walking");
            }
            return (Candidates { origin: Vec::new(), dest: Vec::new() }, radius);
        }

        let start = timing::detail_start();
        let (o_acc, d_acc) = tokio::task::block_in_place(|| {
            walk.pair_with_budget(
                (origin.lat, origin.lon, &o_ids, o_env),
                (destination.lat, destination.lon, &d_ids, d_env),
                prefs.max_walk_m as f64,
            )
        });

        if final_tier && (o_acc.is_empty() || d_acc.is_empty()) {
            tracing::info!(origin=walk.access_reason(origin.lat, origin.lon),
                destination=walk.access_reason(destination.lat, destination.lon),
                origin_lat=origin.lat, origin_lon=origin.lon,
                destination_lat=destination.lat, destination_lon=destination.lon,
                origin_stops=oc.len(), destination_stops=dc.len(),
                origin_routes=o_acc.len(), destination_routes=d_acc.len(),
                "WALK_ACCESS incomplete access");
        }
        timing::candidate_detail(&timing::ACCESS, &timing::T4_ACCESS, final_tier, start);
        let start = timing::detail_start();
        let pair = (
            finish_candidates(
                graph, weather, prefs, origin.lat, origin.lon, anchor, oc, o_env, o_acc,
            )
            .await,
            finish_candidates(
                graph, weather, prefs, destination.lat, destination.lon, anchor, dc, d_env,
                d_acc,
            )
            .await,
        );
        timing::candidate_detail(&timing::FINISH, &timing::T4_FINISH, final_tier, start);
        pair
    } else {
        tokio::join!(
            build_candidates(
                graph,
                walk,
                weather,
                prefs,
                origin.lat,
                origin.lon,
                radius,
                anchor,
                true,
            ),
            build_candidates(
                graph,
                walk,
                weather,
                prefs,
                destination.lat,
                destination.lon,
                radius,
                anchor,
                false,
            ),
        )
    };

    let o = verify_endpoint_walks(graph, walk, weather, prefs, origin, anchor, o).await;
    let d = verify_endpoint_walks(graph, walk, weather, prefs, destination, anchor, d).await;
    let o = station_access_candidates(graph, prefs, o, true);
    let d = station_access_candidates(graph, prefs, d, false);
    (Candidates { origin: o, dest: d }, radius)
}

// ────────────────────────────────────────────────────────────────────────────
// Walk-only option (real OSM path)
// ────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum WalkOffer {
    Disabled,
    TierOne,
    Fallback,
}

enum WalkUse<'a> {
    Normal,
    TierOne(&'a [crate::journey::types::JourneyResponse]),
    Tail,
    Hop,
}

// Use the same limits as the final guard. A slower option can still fill
// one of the three slots, even when it exceeds the soft limit.
fn duration_limits(fastest: i64) -> (i64, i64) {
    ((fastest * 3 / 2).max(fastest + 15 * 60), fastest * GUARD_HARD_X10 / 10)
}

fn optimistic_walk_seconds(metres: f64, prefs: &crate::context::loader::UserPrefs) -> u32 {
    // Real seconds use physical distance, not the A* preference weights.
    // All weather multipliers are >= 1. Mirror the pipeline's rounding,
    // including the f32 weather conversion and personal correction.
    let speed = prefs.walk_speed_mps.clamp(0.3, 3.0);
    let seconds = (metres / speed).round() as u32;
    let clear = seconds.min(seconds as f32 as u32);
    (clear as f64 * prefs.correction_ratio.unwrap_or(1.0)).round() as u32
}

fn loses_duration_guard(
    journeys: &[crate::journey::types::JourneyResponse],
    prefs: &crate::context::loader::UserPrefs,
    anchor: DateTime<Utc>,
    lower_m: f64,
) -> bool {
    use crate::journey::types::ResponseLeg;
    if !DURATION_GUARD || journeys.is_empty() {
        return false;
    }
    // Only tier one separates the walk before dominance and route dedupe.
    // Require every current option to be transit and within the hard cap.
    // Transfer pruning preserves at least one such ride. The slowest is a
    // safe upper bound even if dedupe or scoring removes the fastest one.
    let mut upper = 0;
    for j in journeys {
        if !j.legs.iter().any(|leg| matches!(leg, ResponseLeg::Transit(_)))
            || capped_walk_m(j) > prefs.max_walk_m as f64
        {
            return false;
        }
        upper = upper.max((j.arrive_at - anchor).num_seconds());
    }
    let (soft, hard) = duration_limits(upper);
    i64::from(optimistic_walk_seconds(lower_m, prefs)) > soft.max(hard)
}

/// Builds a walk-only journey from the OSM walk graph.
///
/// Returns None when the trip is too long to walk or no OSM path exists.
/// Never falls back to a straight-line route.
async fn walk_only_option(
    walk: &crate::graph::walk::WalkGraph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    origin: &LatLon,
    destination: &LatLon,
    anchor: DateTime<Utc>,
    time_mode: crate::score::TimeMode,
    weather_multiplier: f32,
    purpose: WalkUse<'_>,
) -> Option<crate::journey::types::JourneyResponse> {
    let direct_m = haversine_m(
        origin.lat,
        origin.lon,
        destination.lat,
        destination.lon,
    );

    let cap = prefs.max_walk_m.max(0) as f64;

    // Cheap pre-filter so graph search only runs for plausible walks.
    if direct_m > cap + 300. {
        return None;
    }

    // Wheelchair mode and avoid_stairs both activate step avoidance.
    let env = route_env(
        weather_multiplier as f64,
        anchor,
        prefs.wheelchair_mode || prefs.avoid_stairs,
    );

    let start = timing::detail_start();
    let mut skipped = None;
    let real = tokio::task::block_in_place(|| {
        walk.walk_between_checked(
            (origin.lat, origin.lon),
            (destination.lat, destination.lon),
            env,
            |lower_m| {
                if !matches!(time_mode, crate::score::TimeMode::LeaveAt)
                    || !prefs.detour_factor.is_finite()
                {
                    return false;
                }
                let limit = match purpose {
                    WalkUse::Tail => cap.min(MAX_TAIL_WALK_M),
                    WalkUse::Hop => cap.min(MAX_SKIP_WALK_M),
                    _ => cap,
                };
                if lower_m > limit {
                    skipped = Some(&timing::WALK_OVER_CAP);
                } else if let WalkUse::TierOne(journeys) = purpose {
                    if loses_duration_guard(journeys, prefs, anchor, lower_m) {
                        skipped = Some(&timing::WALK_OVER_GUARD);
                    }
                }
                skipped.is_some()
            },
        )
    });

    if let Some(stage) = skipped {
        timing::mark(stage);
        return None;
    }
    timing::detail(&timing::WALK_BETWEEN, start);
    let Some(r) = real else {
        tracing::warn!(
            "walk_between returned None: no suitable OSM path, skipping walk-only option"
        );
        return None;
    };

    let ctx = crate::walk::types::WalkContext {
        from_lat: origin.lat,
        from_lon: origin.lon,
        to_lat: destination.lat,
        to_lon: destination.lon,
        raw_distance_m: r.distance_m / prefs.detour_factor.max(1.0),
        depart_at: anchor,
        user: prefs,
        weather,
    };

    let est = crate::walk::pipeline::estimate(&ctx).await;

    if est.walk_m > cap {
        return None;
    }

    let depart = match time_mode {
        crate::score::TimeMode::ArriveBy => {
            anchor - chrono::Duration::seconds(est.seconds as i64)
        }
        crate::score::TimeMode::LeaveAt => anchor,
    };

    // Terminal geometry already includes checked connectors. Address pins
    // moved onto a path must not be connected a second time through buildings.
    let shape = r.geometry.clone();

    Some(make_walk_only_journey(
        depart,
        origin,
        destination,
        est.walk_m,
        est.seconds,
        est.breakdown,
        Some(shape),
    ))
}

// ────────────────────────────────────────────────────────────────────────────
// Internal pipeline helper
// ────────────────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_plan_pipeline(
    graph: &crate::graph::Graph,
    walk: &crate::graph::walk::WalkGraph,
    weather: &crate::graph::weather::WeatherCache,
    reliability: &crate::graph::reliability::ReliabilityCache,
    cands: &Candidates,
    radius: f64,
    origin: &LatLon,
    destination: &LatLon,
    anchor: DateTime<Utc>,
    time_mode: crate::score::TimeMode,
    preset: crate::score::Preset,
    effective_prefs: &crate::context::loader::UserPrefs,
    service_day: crate::context::loader::ServiceDay,
    hour_bucket: u8,
    live: &crate::graph::live::LiveDelays,
    alerts: &crate::graph::alerts::ActiveAlerts,
    weather_multiplier: f32,
    offer: WalkOffer,
    banned_routes: &[u32],
    redis: &redis::aio::ConnectionManager,
    tuning: &crate::score::Tuning,
    warnings: &mut Vec<String>,
) -> Vec<crate::score::ScoredJourney> {
    use crate::raptor::raptor::ShiftPolicy;
    use crate::score::ScoreContext;

    let apply_walk_only = !matches!(offer, WalkOffer::Disabled);

    crate::http::latency::lap("prepare_candidates");
    let mut assembled: Vec<crate::journey::types::JourneyResponse> =
        Vec::new();

    // Only reported if neither transit nor walking works.
    let mut pending_warning: Option<String> = None;

    let arrive_deadline = match time_mode {
        crate::score::TimeMode::ArriveBy => Some(anchor),
        crate::score::TimeMode::LeaveAt => None,
    };

    if cands.origin.is_empty() || cands.dest.is_empty() {
        let nearest = graph
            .geo_index
            .nearest(destination.lat, destination.lon, radius * 2.0, 1);

        let hint = nearest
            .first()
            .map(|(_, m)| format!("nearest stop {:.0}m from destination", m))
            .unwrap_or_else(|| {
                "no stops within expanded radius".to_string()
            });

        pending_warning = Some(format!(
            "No stops reachable at destination within {}m walk. {}.",
            effective_prefs.max_walk_m,
            hint
        ));
    } else {
        let (offsets, policy) = match time_mode {
            crate::score::TimeMode::LeaveAt => (
                if banned_routes.is_empty() {
                    vec![0, 300, 600, 900]
                } else {
                    vec![0, 600]
                },
                ShiftPolicy::EarliestArrival,
            ),

            crate::score::TimeMode::ArriveBy => {
                let offsets: Vec<i64> =
                    (-24..=0).map(|i| i * 300).collect();

                (offsets, ShiftPolicy::LatestDeparture)
            }
        };

        let __tsr = std::time::Instant::now();
        let mut shifted = tokio::task::block_in_place(|| {
            crate::raptor::raptor::run_shifted(
                graph,
                &cands.origin,
                &cands.dest,
                anchor,
                effective_prefs,
                weather_multiplier,
                &offsets,
                live,
                alerts,
                policy,
                banned_routes,
            )
        });
        crate::http::plan_timing::add(&crate::http::plan_timing::SEARCH, __tsr);
        crate::http::latency::lap("p_search");

        if let Some(deadline) = arrive_deadline {
            shifted.retain(|(j, base)| {
                let arrival =
                    *base + chrono::Duration::seconds(j.arrive_s as i64);

                arrival <= deadline
            });
        }

        // NOTE: alert-notice collection used to live here and iterated over
        // every shifted alternative. That caused detours on routes the user
        // never rides (e.g. 501/504 detours on a 503 trip) to leak into
        // `meta.warnings`. Warnings are now collected in `plan_core` from
        // the *final* returned journeys only.

        if shifted.is_empty() {
            pending_warning = Some(format!(
                "No route found departing at this hour within transfer limit ({}).",
                effective_prefs.max_transfers
            ));
        } else {
            let __ta = std::time::Instant::now();
            assembled = shifted
                .iter()
                .map(|(j, base)| {
                    crate::journey::assemble::assemble(
                        graph,
                        j,
                        *base,
                        origin,
                        destination,
                        &cands.origin,
                        &cands.dest,
                    )
                })
                .collect();
            crate::http::plan_timing::add(&crate::http::plan_timing::ASSEMBLE, __ta);
            crate::http::latency::lap("p_assemble");
        }
    }

    // A ride that needs as much walking as the whole trip on foot is pointless.
    // A transfer walk with no ride after it: show one walk to the destination.
    if MERGE_END_WALKS {
        use crate::journey::types::{ResponseLeg, WalkKind};
        for j in assembled.iter_mut() {
            let n = j.legs.len();
            if n < 2 || !j.legs.iter().any(|l| matches!(l, ResponseLeg::Transit(_))) {
                continue;
            }
            let (t, d) = match (&j.legs[n - 2], &j.legs[n - 1]) {
                (ResponseLeg::Walk(t), ResponseLeg::Walk(d))
                    if t.walk_kind == WalkKind::Transfer
                        && d.walk_kind == WalkKind::Destination =>
                {
                    (t.clone(), d.clone())
                }
                _ => continue,
            };
            let mut from = destination.clone();
            from.lat = t.from.lat;
            from.lon = t.from.lon;
            let mut long = effective_prefs.clone();
            long.max_walk_m = effective_prefs.max_walk_m.min(WALK_COMPARE_M);
            let Some(w) = walk_only_option(
                walk, weather, &long, &from, destination, t.depart_at,
                crate::score::TimeMode::LeaveAt, weather_multiplier,
                WalkUse::Normal,
            )
            .await
            else {
                continue;
            };
            let Some(mut leg) = w.legs.into_iter().find_map(|l| match l {
                ResponseLeg::Walk(x) => Some(x),
                _ => None,
            }) else {
                continue;
            };
            leg.walk_kind = WalkKind::Destination;
            leg.from = t.from.clone();
            leg.to = d.to.clone();
            leg.depart_at = t.depart_at;
            leg.arrive_at = t.depart_at + chrono::Duration::seconds(leg.duration_s as i64);
            // Arrive-by must not end up later than before.
            if matches!(time_mode, crate::score::TimeMode::ArriveBy) && leg.arrive_at > d.arrive_at {
                continue;
            }
            let old_s = t.duration_s + d.duration_s;
            j.total_walk_m += leg.distance_m - t.distance_m - d.distance_m;
            j.total_walk_seconds = j.total_walk_seconds.saturating_sub(old_s) + leg.duration_s;
            j.total_seconds = j.total_seconds.saturating_sub(old_s) + leg.duration_s;
            j.arrive_at = leg.arrive_at;
            j.legs.truncate(n - 2);
            j.legs.push(ResponseLeg::Walk(leg));
            j.geometry = j
                .legs
                .iter()
                .filter_map(|l| match l {
                    ResponseLeg::Walk(x) => x.shape.clone(),
                    ResponseLeg::Transit(x) => x.shape.clone(),
                    _ => None,
                })
                .flatten()
                .collect();
        }
    }

    // After a ride, walk to the destination if that beats waiting for the next one.
    if WALK_BEATS_WAIT {
        use crate::journey::types::{Location, ResponseLeg, WalkKind};
        for j in assembled.iter_mut() {
            let rides: Vec<usize> = j
                .legs
                .iter()
                .enumerate()
                .filter(|(_, l)| matches!(l, ResponseLeg::Transit(_)))
                .map(|(i, _)| i)
                .collect();
            for &a in rides.iter().take(rides.len().saturating_sub(1)) {
                let ResponseLeg::Transit(ta) = &j.legs[a] else {
                    continue;
                };
                let (a_end, at) = (ta.arrive_at, ta.to_stop.clone());
                // Cheap test first, so far-away stops cost no walk search.
                if haversine_m(at.lat, at.lon, destination.lat, destination.lon) > MAX_TAIL_WALK_M {
                    continue;
                }
                let mut from = destination.clone();
                from.lat = at.lat;
                from.lon = at.lon;
                let mut long = effective_prefs.clone();
                long.max_walk_m = effective_prefs.max_walk_m.min(WALK_COMPARE_M);
                let Some(w) = walk_only_option(
                    walk, weather, &long, &from, destination, a_end,
                    crate::score::TimeMode::LeaveAt, weather_multiplier,
                    WalkUse::Tail,
                )
                .await
                else {
                    continue;
                };
                let Some(mut leg) = w.legs.into_iter().find_map(|l| match l {
                    ResponseLeg::Walk(x) => Some(x),
                    _ => None,
                }) else {
                    continue;
                };
                let left_s = (j.arrive_at - a_end).num_seconds();
                tracing::info!(walk_m = leg.distance_m, walk_s = leg.duration_s, transit_s = left_s, "tail walk check");
                if leg.distance_m > MAX_TAIL_WALK_M
                    || leg.duration_s as f64 * WALK_TIME_WEIGHT > left_s as f64
                {
                    continue;
                }
                leg.walk_kind = WalkKind::Destination;
                leg.from = Location {
                    lat: at.lat,
                    lon: at.lon,
                    label: at.name.clone(),
                    stop_id: Some(at.stop_id.clone()),
                };
                leg.depart_at = a_end;
                leg.arrive_at = a_end + chrono::Duration::seconds(leg.duration_s as i64);

                let mut cand = j.clone();
                cand.arrive_at = leg.arrive_at;
                cand.legs.truncate(a + 1);
                cand.legs.push(ResponseLeg::Walk(leg));
                // Stay inside the rider's walking limit.
                if capped_walk_m(&cand)
                    > (effective_prefs.max_walk_m as f64).max(capped_walk_m(j))
                {
                    continue;
                }
                let (mut walk_s, mut walk_m, mut ride_s, mut n) = (0u32, 0.0_f64, 0u32, 0u8);
                for l in &cand.legs {
                    match l {
                        ResponseLeg::Walk(x) => {
                            walk_s += x.duration_s;
                            walk_m += x.distance_m;
                        }
                        ResponseLeg::Transit(x) => {
                            ride_s += x.duration_s;
                            n += 1;
                        }
                        _ => {}
                    }
                }
                cand.total_walk_seconds = walk_s;
                cand.total_walk_m = walk_m;
                cand.total_transit_seconds = ride_s;
                cand.total_seconds = (cand.arrive_at - cand.depart_at).num_seconds().max(0) as u32;
                cand.total_wait_seconds = cand.total_seconds.saturating_sub(walk_s + ride_s);
                cand.num_transfers = n.saturating_sub(1);
                cand.real_transfers = n.saturating_sub(1);
                cand.geometry = cand
                    .legs
                    .iter()
                    .filter_map(|l| match l {
                        ResponseLeg::Walk(x) => x.shape.clone(),
                        ResponseLeg::Transit(x) => x.shape.clone(),
                        _ => None,
                    })
                    .flatten()
                    .collect();
                *j = cand;
                break;
            }
        }
        let mut seen = std::collections::HashSet::new();
        assembled.retain(|j| {
            let key: Vec<String> = j
                .legs
                .iter()
                .filter_map(|l| match l {
                    ResponseLeg::Transit(t) => Some(t.trip_id.clone()),
                    _ => None,
                })
                .collect();
            key.is_empty() || seen.insert(key)
        });
    }

    // Short first ride: walk to the second vehicle instead.
    if matches!(time_mode, crate::score::TimeMode::LeaveAt)
        && !matches!(preset, crate::score::Preset::Comfort | crate::score::Preset::Accessible)
        && !effective_prefs.prefer_less_walking
        && !effective_prefs.wheelchair_mode
        && !effective_prefs.avoid_stairs
    {
        use crate::journey::types::{ResponseLeg, WalkKind};
        for j in assembled.iter_mut() {
            let rides: Vec<usize> = j.legs.iter().enumerate()
                .filter(|(_, l)| matches!(l, ResponseLeg::Transit(_)))
                .map(|(i, _)| i)
                .collect();
            if rides.len() < 2 { continue; }
            let (a, b) = (rides[0], rides[1]);
            let (ResponseLeg::Transit(ta), ResponseLeg::Transit(tb)) = (&j.legs[a], &j.legs[b]) else { continue; };
            if ta.duration_s > 360 { continue; }
            let (stop, next_dep, hop_s) = (tb.from_stop.clone(), tb.depart_at, ta.duration_s);
            let Some(start) = j.legs[..a].iter().find_map(|l| match l {
                ResponseLeg::Walk(w) => Some(w.from.clone()),
                _ => None,
            }) else { continue; };
            let mut from = destination.clone();
            from.lat = start.lat;
            from.lon = start.lon;
            let mut to = destination.clone();
            to.lat = stop.lat;
            to.lon = stop.lon;
            let mut long = effective_prefs.clone();
            long.max_walk_m = 1200;
            let Some(w) = walk_only_option(
                walk, weather, &long, &from, &to, anchor, time_mode, weather_multiplier,
                WalkUse::Normal,
            ).await else { continue; };
            let Some(mut leg) = w.legs.into_iter().find_map(|l| match l {
                ResponseLeg::Walk(x) => Some(x),
                _ => None,
            }) else { continue; };
            let leave = next_dep - chrono::Duration::seconds(leg.duration_s as i64 + SKIP_MARGIN_S);
            tracing::info!(walk_m = leg.distance_m, fits = leave >= anchor, "first hop check");
            if leave < anchor { continue; }
            leg.walk_kind = WalkKind::Transfer;
            leg.from = start;
            leg.to.label = stop.name.clone();
            leg.to.stop_id = Some(stop.stop_id.clone());
            leg.depart_at = leave;
            leg.arrive_at = leave + chrono::Duration::seconds(leg.duration_s as i64);
            let arrive = leg.arrive_at;
            let (mut old_s, mut old_m) = (0u32, 0.0_f64);
            for l in &j.legs[..b] {
                if let ResponseLeg::Walk(x) = l {
                    old_s += x.duration_s;
                    old_m += x.distance_m;
                }
            }
            let wait = j.legs[..b].iter().rev().find_map(|l| match l {
                ResponseLeg::Wait(x) => Some(x.clone()),
                _ => None,
            });
            j.total_walk_m += leg.distance_m - old_m;
            j.total_walk_seconds = j.total_walk_seconds.saturating_sub(old_s) + leg.duration_s;
            j.total_transit_seconds = j.total_transit_seconds.saturating_sub(hop_s);
            j.depart_at = leave;
            j.total_seconds = (j.arrive_at - leave).num_seconds().max(0) as u32;
            j.total_wait_seconds = j.total_seconds
                .saturating_sub(j.total_walk_seconds + j.total_transit_seconds);
            j.num_transfers = j.num_transfers.saturating_sub(1);
            j.real_transfers = j.real_transfers.saturating_sub(1);
            let mut legs = vec![ResponseLeg::Walk(leg)];
            if let Some(mut x) = wait {
                x.depart_at = arrive;
                x.arrive_at = next_dep;
                x.duration_s = SKIP_MARGIN_S as u32;
                legs.push(ResponseLeg::Wait(x));
            }
            j.legs.splice(..b, legs);
            j.geometry = j.legs.iter()
                .filter_map(|l| match l {
                    ResponseLeg::Walk(x) => x.shape.clone(),
                    ResponseLeg::Transit(x) => x.shape.clone(),
                    _ => None,
                })
                .flatten()
                .collect();
        }
    }

    // Ride, short hop, ride: walk instead if the third vehicle is still caught.
    if SKIP_SHORT_HOP {
        use crate::journey::types::{ResponseLeg, WalkKind};
        for j in assembled.iter_mut() {
            let rides: Vec<usize> = j
                .legs
                .iter()
                .enumerate()
                .filter(|(_, l)| matches!(l, ResponseLeg::Transit(_)))
                .map(|(i, _)| i)
                .collect();
            for k in rides.windows(3) {
                let (a, b, c) = (k[0], k[1], k[2]);
                let (ResponseLeg::Transit(ta), ResponseLeg::Transit(tb), ResponseLeg::Transit(tc)) =
                    (&j.legs[a], &j.legs[b], &j.legs[c])
                else {
                    continue;
                };
                let (a_end, hop_s, c_start) = (ta.arrive_at, tb.duration_s, tc.depart_at);
                let first = j.legs[a + 1..b].iter().find_map(|l| match l {
                    ResponseLeg::Walk(w) => Some(w.clone()),
                    _ => None,
                });
                let last = j.legs[b + 1..c].iter().rev().find_map(|l| match l {
                    ResponseLeg::Walk(w) => Some(w.clone()),
                    _ => None,
                });
                let (Some(first), Some(last)) = (first, last) else {
                    continue;
                };
                if haversine_m(first.from.lat, first.from.lon, last.to.lat, last.to.lon)
                    > MAX_SKIP_WALK_M
                {
                    continue;
                }
                let mut from = destination.clone();
                from.lat = first.from.lat;
                from.lon = first.from.lon;
                let mut to = destination.clone();
                to.lat = last.to.lat;
                to.lon = last.to.lon;
                let mut long = effective_prefs.clone();
                long.max_walk_m = effective_prefs.max_walk_m.min(WALK_COMPARE_M);
                let Some(w) = walk_only_option(
                    walk, weather, &long, &from, &to, a_end,
                    crate::score::TimeMode::LeaveAt, weather_multiplier,
                    WalkUse::Hop,
                )
                .await
                else {
                    continue;
                };
                let Some(mut leg) = w.legs.into_iter().find_map(|l| match l {
                    ResponseLeg::Walk(x) => Some(x),
                    _ => None,
                }) else {
                    continue;
                };
                let arrive = a_end + chrono::Duration::seconds(leg.duration_s as i64);
                let spare_s = (c_start - arrive).num_seconds();
                tracing::info!(walk_m = leg.distance_m, spare_s, "short hop check");
                if leg.distance_m > MAX_SKIP_WALK_M || spare_s < SKIP_MARGIN_S {
                    continue;
                }
                leg.walk_kind = WalkKind::Transfer;
                leg.from = first.from.clone();
                leg.to = last.to.clone();
                leg.depart_at = a_end;
                leg.arrive_at = arrive;

                let (mut old_walk_s, mut old_walk_m) = (0u32, 0.0_f64);
                for l in &j.legs[a + 1..c] {
                    if let ResponseLeg::Walk(x) = l {
                        old_walk_s += x.duration_s;
                        old_walk_m += x.distance_m;
                    }
                }
                let wait = j.legs[a + 1..c].iter().rev().find_map(|l| match l {
                    ResponseLeg::Wait(x) => Some(x.clone()),
                    _ => None,
                });
                j.total_walk_m += leg.distance_m - old_walk_m;
                j.total_walk_seconds =
                    j.total_walk_seconds.saturating_sub(old_walk_s) + leg.duration_s;
                j.total_transit_seconds = j.total_transit_seconds.saturating_sub(hop_s);
                j.total_wait_seconds = j
                    .total_seconds
                    .saturating_sub(j.total_walk_seconds + j.total_transit_seconds);
                j.num_transfers = j.num_transfers.saturating_sub(1);
                j.real_transfers = j.real_transfers.saturating_sub(1);

                let mut new_legs = vec![ResponseLeg::Walk(leg)];
                if let Some(mut x) = wait {
                    x.depart_at = arrive;
                    x.arrive_at = c_start;
                    x.duration_s = spare_s as u32;
                    new_legs.push(ResponseLeg::Wait(x));
                }
                j.legs.splice(a + 1..c, new_legs);
                j.geometry = j
                    .legs
                    .iter()
                    .filter_map(|l| match l {
                        ResponseLeg::Walk(x) => x.shape.clone(),
                        ResponseLeg::Transit(x) => x.shape.clone(),
                        _ => None,
                    })
                    .flatten()
                    .collect();
                break;
            }
        }
        // Removing a hop can leave two options with the same vehicles.
        let mut seen = std::collections::HashSet::new();
        assembled.retain(|j| {
            let key: Vec<String> = j
                .legs
                .iter()
                .filter_map(|l| match l {
                    ResponseLeg::Transit(t) => Some(t.trip_id.clone()),
                    _ => None,
                })
                .collect();
            key.is_empty() || seen.insert(key)
        });
    }

    if WALK_BEATS_RIDE {
        use crate::journey::types::ResponseLeg;
        let straight = haversine_m(origin.lat, origin.lon, destination.lat, destination.lon);
        // Walk to a stop, then walk on from it with no ride in between.
        let no_ride = |j: &crate::journey::types::JourneyResponse| {
            use crate::journey::types::WalkKind;
            let (mut o, mut d, mut other) = (false, false, false);
            for l in &j.legs {
                match l {
                    ResponseLeg::Walk(w) => match w.walk_kind {
                        WalkKind::Origin => o = true,
                        WalkKind::Destination => d = true,
                        WalkKind::Transfer => {}
                    },
                    _ => other = true,
                }
            }
            o && d && !other
        };
        let dropped_no_ride = {
            let n = assembled.len();
            assembled.retain(|j| !no_ride(j));
            assembled.len() < n
        };
        let suspect = dropped_no_ride
            || assembled.iter().any(|j| {
                j.total_walk_m >= straight
                    && !j.legs.iter().all(|l| matches!(l, ResponseLeg::Walk(_)))
            });
        if suspect {
            let mut long = effective_prefs.clone();
            long.max_walk_m = effective_prefs.max_walk_m.min(WALK_COMPARE_M);
            if let Some(w) = walk_only_option(
                walk, weather, &long, origin, destination, anchor, time_mode, weather_multiplier,
                WalkUse::Normal,
            )
            .await
            {
                let before = assembled.len();
                assembled.retain(|j| {
                    j.total_walk_m < w.total_walk_m
                        || j.legs.iter().all(|l| matches!(l, ResponseLeg::Walk(_)))
                });
                let normal_cap = effective_prefs.max_walk_m.max(0) as f64;
                let added_below = apply_walk_only && w.total_walk_m <= normal_cap;
                let may_add = apply_walk_only || effective_prefs.max_walk_m >= WALK_COMPARE_M;
                if (dropped_no_ride || assembled.len() < before) && may_add && !added_below {
                    assembled.push(w);
                }
            }
        }
    }

    // Walk-only is always considered, even when transit found nothing.
    if apply_walk_only {
        let purpose = match offer {
            WalkOffer::TierOne => WalkUse::TierOne(&assembled),
            _ => WalkUse::Normal,
        };
        if let Some(w) = walk_only_option(
            walk,
            weather,
            effective_prefs,
            origin,
            destination,
            anchor,
            time_mode,
            weather_multiplier,
            purpose,
        )
        .await
        {
            assembled.push(w);
        }
    }

    crate::http::latency::lap("p_walk_only");
    if assembled.is_empty() {
        if let Some(w) = pending_warning {
            warnings.push(w);
        }

        return Vec::new();
    }

    // Attach live occupancy before scoring so occupancy::score() can use it.
    let __to = std::time::Instant::now();
    attach_occupancy(redis, &mut assembled).await;
    crate::http::plan_timing::add(&crate::http::plan_timing::OCCUPANCY, __to);
    crate::http::latency::lap("p_occupancy");

    let score_ctx = ScoreContext {
        requested_depart_at: anchor,
        requested_arrive_at: arrive_deadline,
        mode: time_mode,
        max_walk_m: effective_prefs.max_walk_m,
        hour: hour_bucket,
        day_type: service_day.as_str().to_string(),
        reliability: if reliability.scores.is_empty() {
            None
        } else {
            Some(reliability)
        },
        tuning,
        detours: &alerts.detour_route_ids,
    };

    let __ts = std::time::Instant::now();
    let __out = drop_silly_transfers(
        graph,
        crate::score::score(assembled, preset, &score_ctx),
        time_mode,
    );
    crate::http::plan_timing::add(&crate::http::plan_timing::SCORE, __ts);
    crate::http::latency::lap("p_score");
    __out
}

// ────────────────────────────────────────────────────────────────────────────
// /plan
// ────────────────────────────────────────────────────────────────────────────

pub async fn plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut req): Json<PlanRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use crate::score::TimeMode;

    check_internal_token(&state, &headers)?;

    // Frontend sends `preferences` / top-level `preset`; the router reads `filters`.
    if let Some(p) = req.preferences.take() {
        let f = &mut req.filters;
        f.max_walk_m      = f.max_walk_m.or(p.max_walk_m);
        f.max_transfers   = f.max_transfers.or(p.max_transfers);
        f.wheelchair_mode = f.wheelchair_mode.or(p.wheelchair_mode);
        f.avoid_stairs    = f.avoid_stairs.or(p.avoid_stairs);
        f.prefer_subway   = f.prefer_subway.or(p.prefer_subway);
        f.avoid_crowding  = f.avoid_crowding.or(p.avoid_crowding);
        f.minimize_wait   = f.minimize_wait.or(p.minimize_wait);
    }
    if req.filters.preset.is_none() {
        req.filters.preset = req.preset.take();
    }

    let (time_mode, anchor) = match (req.depart_at, req.arrive_at) {
        (Some(d), None) => (TimeMode::LeaveAt, d),
        (None, Some(a)) => (TimeMode::ArriveBy, a),
        (None, None) => (TimeMode::LeaveAt, Utc::now()),

        (Some(_), Some(_)) => {
            return Err(ApiError::BadRequest(
                "specify depart_at XOR arrive_at, not both".into(),
            ));
        }
    };

    let mut resp = plan_core(
        &state,
        req.user_id,
        req.filters,
        req.origin,
        req.destination,
        time_mode,
        anchor,
    )
    .await?;
    let __tl = std::time::Instant::now();
    crate::packs::slim(&state, &req.packs, &mut resp).await;
    crate::http::latency::post_us(__tl.elapsed().as_micros() as u64);

    Ok(Json(resp))
}

// ────────────────────────────────────────────────────────────────────────────
// plan_core
// ────────────────────────────────────────────────────────────────────────────

/// max_walk_m rule. true: the limit applies only to walking from the origin to
/// the first stop and from the last stop to the destination (transfer walks
/// don't count). false: old rule, total walk of the whole trip.
const END_WALK_LIMIT_ONLY: bool = true;
/// With END_WALK_LIMIT_ONLY: true = each end separately, false = both ends added.
const END_WALK_EACH: bool = true;
const DROP_BACKTRACKS: bool = true;
/// A later ride stopping this close to where you first boarded could have
/// been waited for there.
const SAME_PLACE_M: f64 = 150.0;
/// An extra transfer must save more than this many seconds.
const TRANSFER_COST_S: i64 = 300;

const TRANSFER_FALLBACK: bool = true;
const FALLBACK_TRANSFERS: i16 = 6;
const DURATION_GUARD: bool = true;
/// After the guard, refill to this many options with the least-slow dropped ones.
const GUARD_KEEP_MIN: usize = 3;
/// ...but never one slower than this many tenths of the fastest (25 = 2.5x).
const GUARD_HARD_X10: i64 = 25;
const NEXT_DEPARTURES: bool = true;
const NEXT_DEPARTURES_N: usize = 2;

const FAST_FIRST: bool = true;
const FAST_TIE_S: i64 = 180;
const FIRST_WALK_M: i32 = 800;

fn fast_key(s: &crate::score::ScoredJourney, mode: crate::score::TimeMode) -> i64 {
    match mode {
        crate::score::TimeMode::LeaveAt => s.journey.arrive_at.timestamp(),
        crate::score::TimeMode::ArriveBy => s.departure_slip_s,
    }
}

/// Fastest first. Options within FAST_TIE_S of the best share a bucket and
/// are ordered by score inside it.
fn rank_fast(v: &mut Vec<crate::score::ScoredJourney>, mode: crate::score::TimeMode) {
    let Some(best) = v.iter().map(|s| fast_key(s, mode)).min() else {
        return;
    };
    v.sort_by(|a, b| {
        let ba = (fast_key(a, mode) - best) / FAST_TIE_S;
        let bb = (fast_key(b, mode) - best) / FAST_TIE_S;
        ba.cmp(&bb).then_with(|| {
            b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal)
        })
    });
}

/// Plans computed at once. Extra requests get "busy" (503) instead of queueing.
const MAX_PLANS_IN_FLIGHT: usize = 64;
const WALK_BEATS_RIDE: bool = true;
/// false = keep short rides that walking could replace.
const SKIP_SHORT_HOP: bool = true;
/// Longest walk that may replace a ride.
const MAX_SKIP_WALK_M: f64 = 600.0;
/// Arrive at least this long before the next vehicle leaves.
const SKIP_MARGIN_S: i64 = 60;
/// false = always wait for the next vehicle.
const WALK_BEATS_WAIT: bool = true;
/// Longest walk that may replace the rest of a trip.
const MAX_TAIL_WALK_M: f64 = 1500.0;
/// 1.0 = walk whenever it is no slower. Higher = walking must save more.
const WALK_TIME_WEIGHT: f64 = 1.1;
/// false = keep a transfer walk followed by the final walk as two legs.
const MERGE_END_WALKS: bool = true;
/// Longest walk computed for that comparison (same as the last search tier).
const WALK_COMPARE_M: i32 = GTA_WALK_CAP_M;

static PLAN_SLOTS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_PLANS_IN_FLIGHT);

const WALK_WORD: &str = if END_WALK_LIMIT_ONLY { "walk to or from a stop" } else { "total walk" };

/// Walk distance checked against max_walk_m and the tier limits.
fn capped_walk_m(j: &crate::journey::types::JourneyResponse) -> f64 {
    if !END_WALK_LIMIT_ONLY {
        return j.total_walk_m;
    }
    use crate::journey::types::{ResponseLeg, WalkKind};
    let (mut origin, mut dest) = (0.0_f64, 0.0_f64);
    for leg in &j.legs {
        if let ResponseLeg::Walk(w) = leg {
            match w.walk_kind {
                WalkKind::Origin => origin += w.distance_m,
                WalkKind::Destination => dest += w.distance_m,
                WalkKind::Transfer => {}
            }
        }
    }
    if END_WALK_EACH { origin.max(dest) } else { origin + dest }
}

/// Every plan (HTTP and gRPC) goes through here so it is counted and timed.
pub async fn plan_core(
    state: &AppState,
    user_id: Option<Uuid>,
    filters: PlanFilters,
    origin: LatLon,
    destination: LatLon,
    time_mode: crate::score::TimeMode,
    anchor: DateTime<Utc>,
) -> Result<PlanResponse, ApiError> {
    crate::http::latency::timed(plan_core_inner(
        state, user_id, filters, origin, destination, time_mode, anchor,
    ))
    .await
}

async fn plan_core_inner(
    state: &AppState,
    user_id: Option<Uuid>,
    filters: PlanFilters,
    origin: LatLon,
    destination: LatLon,
    time_mode: crate::score::TimeMode,
    anchor: DateTime<Utc>,
) -> Result<PlanResponse, ApiError> {
    use crate::score::Preset;

    // Held until this plan is finished.
    let _slot = PLAN_SLOTS.try_acquire().map_err(|_| ApiError::Busy)?;

    let __tp = std::time::Instant::now();
    let mut ctx = state
        .ctx_loader
        .build(user_id, filters, origin, destination, Some(anchor))
        .await
        .map_err(ApiError::Internal)?;

    let fast_first = FAST_FIRST
        && matches!(
            ctx.filters.preset.as_deref(),
            None | Some("") | Some("fast") | Some("fastest")
        );
    // Request-specific limits remain ceilings even when later tiers run.
    let walk_ceiling = ctx.filters.max_walk_m.unwrap_or(GTA_WALK_CAP_M).clamp(0,GTA_WALK_CAP_M);
    ctx.user.max_walk_m = FIRST_WALK_M.min(walk_ceiling);

    let prefs = &ctx.user;
    let preset = Preset::from_opt(ctx.filters.preset.as_deref());

    let tuning =
        crate::score::Tuning::from_filters(&ctx.filters, prefs, preset);

    tracing::info!(
        user_id = ?ctx.user_id,
        preset = preset.as_str(),
        mode = ?time_mode,
        anchor = %anchor,
        max_walk = prefs.max_walk_m,
        "plan request"
    );

    let weather_multiplier = crate::graph::weather::at(
        &state.weather,
        ctx.origin.lat,
        ctx.origin.lon,
        anchor,
    )
    .await
    .map(|w| w.condition.walk_penalty(w.severity))
    .unwrap_or(1.0);

    let graph = state.graph.read().await;
    let live = state.live.read().await.clone();
    let alerts_idx = state.alerts.read().await.clone();
    let active = alerts_idx.snapshot_for(&graph, anchor);
    let reliability = state.reliability.read().await;

    crate::http::plan_timing::add(&crate::http::plan_timing::SETUP, __tp);
    crate::http::plan_timing::request_started();
    let mut warnings: Vec<String> = Vec::new();
    if alerts_idx.unavailable(&graph) {
        warnings.push(
            "Service alerts are unavailable right now. Check for closures before you travel."
                .into(),
        );
    }
    let hard_cap = prefs.max_walk_m as f64;

    // Prepare candidates ONCE for tier 1 and banned-route.
    let __tc = std::time::Instant::now();
    let (cands, radius) = prepare_candidates(
        &graph,
        &state.walk(),
        &state.weather,
        prefs,
        preset,
        &ctx.origin,
        &ctx.destination,
        anchor,
        false,
    )
    .await;
    crate::http::plan_timing::add(&crate::http::plan_timing::CANDIDATES, __tc);

    crate::http::latency::lap("pre_tier1");
    // ── Tier 1: user's max_walk_m ──
    let scored = run_plan_pipeline(
        &graph,
        &state.walk(),
        &state.weather,
        &reliability,
        &cands,
        radius,
        &ctx.origin,
        &ctx.destination,
        anchor,
        time_mode,
        preset,
        prefs,
        ctx.service_day,
        ctx.hour_bucket,
        &live,
        &active,
        weather_multiplier,
        WalkOffer::TierOne,
        &[],
        &state.redis,
        &tuning,
        &mut warnings,
    )
    .await;

    let mut __ts_lines: Vec<String> = Vec::new();
    let (__ts_l1, mut __ts_prev) = __ts_fmt(
        1,
        &cands,
        radius,
        scored.iter().filter(|s| !is_walk_only(s)).count(),
        scored.len(),
        __tp.elapsed().as_millis(),
        None,
    );
    __ts_lines.push(__ts_l1);

    // Walk-only is exempt from the walk cap and handled separately.
    let (walks, transit): (Vec<_>, Vec<_>) = scored
        .into_iter()
        .filter(|s| {
            is_walk_only(s) || capped_walk_m(&s.journey) <= hard_cap
        })
        .partition(|s| is_walk_only(s));

    crate::http::latency::lap("tier1_pipeline");
    // ── Layer 9: dominance filter on tier-1 transit pool ──
    let __n_cap = transit.len();
    let mut transit = crate::score::dominance_filter(transit);
    let __n_dom = transit.len();
    if fast_first {
        rank_fast(&mut transit, time_mode);
    }

    {
        let mut seen: Vec<Vec<String>> = Vec::new();

        transit.retain(|s| {
            let chain = route_chain(&s.journey);

            if chain.is_empty() {
                return true;
            }

            if seen.contains(&chain) {
                false
            } else {
                seen.push(chain);
                true
            }
        });

        transit.truncate(3);
    }
    let __n_chain = transit.len();
    let mut __alt_stats = String::from("banned_search=not_run");

    crate::http::latency::lap("tier1_filter");
    // ── Layer 9: banned-route search for different alternatives ──
    if !transit.is_empty() && transit.len() < 3 {
        let primary_ids = primary_route_ids(&transit[0].journey);

        let mut alt_pool: Vec<crate::score::ScoredJourney> = Vec::new();

        for route_id in primary_ids.iter().take(3) {
            if let Some(route_idx) =
                graph.route_idx_by_id.get(route_id).copied()
            {
                crate::http::plan_timing::mark(&crate::http::plan_timing::BANNED);
                let mut alt_warnings: Vec<String> = Vec::new();

                let alt_scored = run_plan_pipeline(
                    &graph,
                    &state.walk(),
                    &state.weather,
                    &reliability,
                    &cands,
                    radius,
                    &ctx.origin,
                    &ctx.destination,
                    anchor,
                    time_mode,
                    preset,
                    prefs,
                    ctx.service_day,
                    ctx.hour_bucket,
                    &live,
                    &active,
                    weather_multiplier,
                    WalkOffer::Disabled,
                    &[route_idx],
                    &state.redis,
                    &tuning,
                    &mut alt_warnings,
                )
                .await;

                for alt in alt_scored {
                    if capped_walk_m(&alt.journey) <= hard_cap {
                        alt_pool.push(alt);
                    }
                }
            }
        }

        let kept_chains: Vec<Vec<String>> =
            transit.iter().map(|s| route_chain(&s.journey)).collect();

        alt_pool.retain(|alt| {
            !kept_chains.contains(&route_chain(&alt.journey))
        });

        alt_pool.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut seen_chains: Vec<Vec<String>> = Vec::new();

        alt_pool.retain(|alt| {
            let chain = route_chain(&alt.journey);

            if seen_chains.contains(&chain) {
                false
            } else {
                seen_chains.push(chain);
                true
            }
        });

        if fast_first {
            rank_fast(&mut alt_pool, time_mode);
        }
        let need = 3usize.saturating_sub(transit.len());
        __alt_stats = format!("banned_search primary={:?} new_alternatives={}", primary_ids, alt_pool.len());
        transit.extend(alt_pool.into_iter().take(need));
    }

    crate::http::latency::lap("banned_pass");
    // ── Subway preference pass ──
    let has_subway = |side: &[crate::gates::types::Candidate], boarding: bool| {
        side.iter().any(|c| graph.lines.patterns_at(c.stop_idx, boarding).any(|pi| {
            let route = graph.patterns[pi as usize].route_idx;
            graph.routes[route as usize].route_type == 1
        }))
    };
    let compare_rail = fast_first && has_subway(&cands.origin, true)
        && has_subway(&cands.dest, false);
    if (tuning.prefer_subway || compare_rail)
        && !transit.first().is_some_and(|s| mostly_rail(&s.journey))
    {
        let bus_routes: Vec<u32> = graph
            .routes
            .iter()
            .filter(|r| r.route_type == 3)
            .map(|r| r.id)
            .collect();

        crate::http::plan_timing::mark(&crate::http::plan_timing::SUBWAY);
        let mut w_sub: Vec<String> = Vec::new();

        let sub = run_plan_pipeline(
            &graph,
            &state.walk(),
            &state.weather,
            &reliability,
            &cands,
            radius,
            &ctx.origin,
            &ctx.destination,
            anchor,
            time_mode,
            preset,
            prefs,
            ctx.service_day,
            ctx.hour_bucket,
            &live,
            &active,
            weather_multiplier,
            WalkOffer::Disabled,
            &bus_routes,
            &state.redis,
            &tuning,
            &mut w_sub,
        )
        .await;

        let kept: Vec<Vec<String>> = transit
            .iter()
            .map(|s| route_chain(&s.journey))
            .collect();

        tracing::info!(rail_options = sub.len(), "STATION_COMPARE");
        transit.extend(sub.into_iter().filter(|s| {
            capped_walk_m(&s.journey) <= hard_cap
                && !kept.contains(&route_chain(&s.journey))
        }));
    }

    // Merge the walk option back and rank everything by score.
    let mut final_journeys: Vec<crate::score::ScoredJourney> = transit;
    final_journeys.extend(walks);

    final_journeys.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    crate::http::latency::lap("subway_pass");
    // ── Transfer fallback: same stops, more transfers ──
    // Skipped when the request itself set max_transfers.
    if TRANSFER_FALLBACK
        && !has_transit(&final_journeys)
        && ctx.filters.max_transfers.is_none()
        && prefs.max_transfers < FALLBACK_TRANSFERS
    {
        let mut p6 = prefs.clone();
        p6.max_transfers = FALLBACK_TRANSFERS;
        let mut w6: Vec<String> = Vec::new();

        let s6 = run_plan_pipeline(
            &graph,
            &state.walk(),
            &state.weather,
            &reliability,
            &cands,
            radius,
            &ctx.origin,
            &ctx.destination,
            anchor,
            time_mode,
            preset,
            &p6,
            ctx.service_day,
            ctx.hour_bucket,
            &live,
            &active,
            weather_multiplier,
            WalkOffer::Fallback,
            &[],
            &state.redis,
            &tuning,
            &mut w6,
        )
        .await;

        let f6: Vec<crate::score::ScoredJourney> = s6
            .into_iter()
            .filter(|s| is_walk_only(s) || capped_walk_m(&s.journey) <= hard_cap)
            .collect();

        if has_transit(&f6) {
            let mut f6 = crate::score::dominance_filter(f6);
            let mut seen: Vec<Vec<String>> = Vec::new();
            f6.retain(|s| {
                let chain = route_chain(&s.journey);
                if seen.contains(&chain) {
                    false
                } else {
                    seen.push(chain);
                    true
                }
            });
            f6.truncate(3);

            warnings.clear();
            warnings.push(format!(
                "No route within {} transfers. Showing routes with up to {}.",
                prefs.max_transfers, FALLBACK_TRANSFERS
            ));
            final_journeys = f6;
        }
    }

    crate::http::latency::lap("transfer_fallback");
    // ── Tier 2: 2× expansion ──
    if !has_transit(&final_journeys) {
        let tier2_walk = walk_ceiling.min(1600);

        if tier2_walk > prefs.max_walk_m {
            crate::http::plan_timing::mark(&crate::http::plan_timing::TIER2);
            let mut p2 = prefs.clone();
            p2.max_walk_m = tier2_walk;

            let __tc = std::time::Instant::now();
            let (cands2, radius2) = prepare_candidates(
                &graph,
                &state.walk(),
                &state.weather,
                &p2,
                preset,
                &ctx.origin,
                &ctx.destination,
                anchor,
                false,
            )
            .await;
            crate::http::plan_timing::add(&crate::http::plan_timing::CANDIDATES, __tc);

            let mut w2: Vec<String> = Vec::new();

            let s2 = run_plan_pipeline(
                &graph,
                &state.walk(),
                &state.weather,
                &reliability,
                &cands2,
                radius2,
                &ctx.origin,
                &ctx.destination,
                anchor,
                time_mode,
                preset,
                &p2,
                ctx.service_day,
                ctx.hour_bucket,
                &live,
                &active,
                weather_multiplier,
                WalkOffer::Fallback,
                &[],
                &state.redis,
                &tuning,
                &mut w2,
            )
            .await;

            let (__ts_l, __ts_p) = __ts_fmt(2, &cands2, radius2, s2.iter().filter(|s| !is_walk_only(s)).count(), s2.len(), __tp.elapsed().as_millis(), Some(__ts_prev));
    __ts_lines.push(__ts_l);
    __ts_prev = __ts_p;
    let mut f2: Vec<crate::score::ScoredJourney> = s2
                .into_iter()
                .filter(|s| {
                    is_walk_only(s)
                        || capped_walk_m(&s.journey) <= tier2_walk as f64
                })
                .collect();

            f2.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            if has_transit(&f2) {
                let rec_walk = capped_walk_m(&f2[0].journey);

                let min_walk = f2
                    .iter()
                    .map(|s| capped_walk_m(&s.journey))
                    .fold(f64::INFINITY, f64::min);

                let alt_note = if (min_walk - rec_walk).abs() > 50.0 {
                    format!(" (a slower option needs {:.0}m)", min_walk)
                } else {
                    String::new()
                };

                warnings.clear();

                warnings.push(format!(
                    "Expanded walking search to {} m. Recommended trip needs {:.0} m {}{}.",
                    tier2_walk, rec_walk, WALK_WORD, alt_note
                ));

                final_journeys = crate::score::dominance_filter(f2);
            }
        }
    }

    crate::http::latency::lap("tier2");
    // ── Tier 3: 4× expansion ──
    if !has_transit(&final_journeys) {
        let tier3_walk = walk_ceiling.min(3200);

        if tier3_walk > walk_ceiling.min(1600) {
            crate::http::plan_timing::mark(&crate::http::plan_timing::TIER3);
            let mut p3 = prefs.clone();
            p3.max_walk_m = tier3_walk;

            let __tc = std::time::Instant::now();
            let (cands3, radius3) = prepare_candidates(
                &graph,
                &state.walk(),
                &state.weather,
                &p3,
                preset,
                &ctx.origin,
                &ctx.destination,
                anchor,
                false,
            )
            .await;
            crate::http::plan_timing::add(&crate::http::plan_timing::CANDIDATES, __tc);

            let mut w3: Vec<String> = Vec::new();

            let s3 = run_plan_pipeline(
                &graph,
                &state.walk(),
                &state.weather,
                &reliability,
                &cands3,
                radius3,
                &ctx.origin,
                &ctx.destination,
                anchor,
                time_mode,
                preset,
                &p3,
                ctx.service_day,
                ctx.hour_bucket,
                &live,
                &active,
                weather_multiplier,
                WalkOffer::Fallback,
                &[],
                &state.redis,
                &tuning,
                &mut w3,
            )
            .await;

            let (__ts_l, __ts_p) = __ts_fmt(3, &cands3, radius3, s3.iter().filter(|s| !is_walk_only(s)).count(), s3.len(), __tp.elapsed().as_millis(), Some(__ts_prev));
    __ts_lines.push(__ts_l);
    __ts_prev = __ts_p;
    let mut f3: Vec<crate::score::ScoredJourney> = s3
                .into_iter()
                .filter(|s| {
                    is_walk_only(s)
                        || capped_walk_m(&s.journey) <= tier3_walk as f64
                })
                .collect();

            f3.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            if has_transit(&f3) {
                let rec_walk = capped_walk_m(&f3[0].journey);

                warnings.clear();

                warnings.push(format!(
                    "Expanded walking search to {} m. Recommended trip needs {:.0} m {}.",
                    tier3_walk, rec_walk, WALK_WORD
                ));

                final_journeys = crate::score::dominance_filter(f3);
            }
        }
    }

    crate::http::latency::lap("tier3");
    // ── Tier 4: final bounded access search ──
    let mut access_failure = None;
    if !has_transit(&final_journeys) {
        crate::http::plan_timing::mark(&crate::http::plan_timing::TIER4);
        let mut p5 = prefs.clone();
        p5.max_walk_m = walk_ceiling;

        crate::http::latency::lap("tier4_before_candidates");
        let __tc = std::time::Instant::now();
        let (cands5, radius5) = prepare_candidates(
            &graph,
            &state.walk(),
            &state.weather,
            &p5,
            preset,
            &ctx.origin,
            &ctx.destination,
            anchor,
            true,
        )
        .await;
        crate::http::plan_timing::add(&crate::http::plan_timing::CANDIDATES, __tc);

        crate::http::latency::lap("tier4_candidates");
        access_failure = Some((
            cands5.origin.iter().map(|c| graph.stops[c.stop_idx as usize].stop_id.clone()).collect::<Vec<String>>(),
            cands5.dest.is_empty()
        ));
        let mut w5: Vec<String> = Vec::new();

        let s5 = run_plan_pipeline(
            &graph,
            &state.walk(),
            &state.weather,
            &reliability,
            &cands5,
            radius5,
            &ctx.origin,
            &ctx.destination,
            anchor,
            time_mode,
            preset,
            &p5,
            ctx.service_day,
            ctx.hour_bucket,
            &live,
            &active,
            weather_multiplier,
            WalkOffer::Fallback,
            &[],
            &state.redis,
            &tuning,
            &mut w5,
        )
        .await;

        let (__ts_l, __ts_p) = __ts_fmt(4, &cands5, radius5, s5.iter().filter(|s| !is_walk_only(s)).count(), s5.len(), __tp.elapsed().as_millis(), Some(__ts_prev));
    __ts_lines.push(__ts_l);
    __ts_prev = __ts_p;
    let mut f5: Vec<crate::score::ScoredJourney> = s5
            .into_iter()
            .filter(|s| {
                if is_walk_only(s) { s.journey.total_walk_m <= walk_ceiling as f64 }
                else { capped_walk_m(&s.journey) <= walk_ceiling as f64 }
            })
            .collect();

        f5.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if has_transit(&f5) || (WALK_BEATS_RIDE && !f5.is_empty()) {
            let rec_walk = f5[0].journey.total_walk_m;

            warnings.clear();

            warnings.push(format!(
                "This trip includes {:.1} km of walking in total.",
                rec_walk / 1000.0
            ));

            final_journeys = crate::score::dominance_filter(f5);
            if !has_transit(&final_journeys) {
                warnings.clear();
                warnings.push(format!(
                    "Walking is the best option found: {:.1} km.",
                    rec_walk / 1000.0
                ));
            }
        } else if final_journeys.is_empty() && warnings.is_empty() {
            warnings.extend(w5);
        }
    }

    crate::http::latency::lap("tier4");
    // ── Tier 5: nearest running service advisory ──
    if final_journeys.is_empty() {
        warnings.clear();

        let origin_access = state.walk().access_reason(ctx.origin.lat,ctx.origin.lon);
        let dest_access = state.walk().access_reason(ctx.destination.lat,ctx.destination.lon);
        tracing::info!(origin=origin_access, destination=dest_access, walk_ceiling, "WALK_FAILURE");
        let note = match access_failure {
            Some((ref ids,_)) if ids.is_empty() && origin_access == "distance" =>
                "No walking path was found within snapping range of the start. Try a nearby entrance.",
            Some((ref ids,_)) if ids.is_empty() && origin_access == "barrier" =>
                "A mapped barrier prevented access from the starting pin. Try a public entrance.",
            Some((_,true)) if dest_access == "distance" =>
                "No walking path was found within snapping range of the destination. Try a nearby entrance.",
            Some((_,true)) if dest_access == "barrier" =>
                "A mapped barrier prevented access at the destination. Try a public entrance.",
            Some((ids,true)) if ids.is_empty() => "No eligible stops were reachable from either pin within the walking limits.",
            Some((ids,_)) if ids.is_empty() => "No eligible stop was reachable from the starting pin within the walking limits.",
            Some((_,true)) => "No eligible stop was reachable from the destination pin within the walking limits.",
            Some((ids,false)) if matches!(time_mode,crate::score::TimeMode::LeaveAt) => {
                let check = sqlx::query_scalar::<_,bool>(
                    "SELECT EXISTS (SELECT 1 FROM ref.departures WHERE stop_id = ANY($1::text[]) AND boardable = true AND departs_at >= $2 AND departs_at < $2 + interval '3 hours')")
                    .bind(ids).bind(anchor).fetch_one(&state.pg);
                match tokio::time::timeout(std::time::Duration::from_millis(500),check).await {
                    Ok(Ok(false)) => "No scheduled service at the reachable starting stops in the next 3 hours.",
                    Ok(Ok(true)) => "Stops are reachable at both ends. No connecting trip was found for this time and filters.",
                    _ => "No connecting trip found. Service availability could not be checked.",
                }
            }
            _ => "No connecting trip was found for this time and filters.",
        };
        warnings.push(note.to_string());
    }

    if TIER_STATS && __ts_lines.len() > 1 {
        tracing::info!("tierstat final={} {}", final_journeys.len(), __ts_lines.join(" | "));
    }
    if fast_first {
        rank_fast(&mut final_journeys, time_mode);
    }
    let __n_pre_guard = final_journeys.len();
    crate::http::latency::lap("tier5_advisory");
    // Drop options that take far longer than the fastest (leave-at only).
    if DURATION_GUARD && matches!(time_mode, crate::score::TimeMode::LeaveAt) {
        let wait_and_ride =
            |s: &crate::score::ScoredJourney| (s.journey.arrive_at - anchor).num_seconds();
        if let Some(fastest) = final_journeys.iter().map(wait_and_ride).min() {
            // Both limits must be passed: 1.5x and 15 minutes slower.
            let (limit, hard) = duration_limits(fastest);
            let mut kept = Vec::new();
            let mut dropped = Vec::new();
            for s in final_journeys.drain(..) {
                if wait_and_ride(&s) <= limit {
                    kept.push(s);
                } else {
                    dropped.push(s);
                }
            }
            final_journeys = kept;
            dropped.sort_by_key(|s| wait_and_ride(s));
            for s in dropped {
                if final_journeys.len() >= GUARD_KEEP_MIN {
                    break;
                }
                let t = wait_and_ride(&s);
                if t <= hard {
                    tracing::info!(fastest_s = fastest, kept_s = t, "guard floor kept a slower option");
                    final_journeys.push(s);
                } else {
                    tracing::info!(fastest_s = fastest, dropped_s = t, "guard dropped an option over the hard limit");
                }
            }
        }
    }

    tracing::info!(
        "stages cap={} dominance={} chains={} {} pre_guard={} post_guard={}",
        __n_cap, __n_dom, __n_chain, __alt_stats, __n_pre_guard, final_journeys.len()
    );
    use crate::score::Preset as P;
    match preset {
        P::Fastest => final_journeys.sort_by_key(|s| fast_key(s, time_mode)),
        // One cost in seconds: time plus penalties. Lower is better.
        P::Balanced | P::Comfort => final_journeys.sort_by_key(|s| {
            let j = &s.journey;
            let comfort = matches!(preset, P::Comfort);
            let walk_only = is_walk_only(s);
            let mut cost = if matches!(time_mode, crate::score::TimeMode::ArriveBy) {
                -j.depart_at.timestamp()
            } else {
                j.arrive_at.timestamp()
            };
            cost += j.real_transfers as i64 * if comfort { 480 } else { 300 };
            if comfort {
                cost += (j.total_walk_seconds / 2 + j.total_wait_seconds / 2) as i64;
                for l in &j.legs {
                    if let crate::journey::types::ResponseLeg::Transit(t) = l {
                        if matches!(t.route.route_id.as_str(), "ttc:1" | "ttc:2" | "ttc:4") {
                            cost -= (t.duration_s / 5) as i64;
                        }
                    }
                }
            } else if !walk_only {
                cost += (j.total_walk_seconds / 4) as i64;
            }
            (comfort && walk_only && j.total_seconds > 300, cost)
        }),
        P::Accessible => final_journeys
            .sort_by_key(|s| is_walk_only(s) && s.journey.total_seconds > 300),
        _ => prefer_walk(&mut final_journeys, &mut warnings),
    }

    crate::http::latency::lap("rank_guard");
    // ── Alert notices: attached to the leg that uses the route, at that leg's time ──
    {
        use crate::journey::types::ResponseLeg;

        for (i, s) in final_journeys.iter_mut().take(3).enumerate() {
            for leg in s.journey.legs.iter_mut() {
                if let ResponseLeg::Transit(t) = leg {
                    if let Some(ri) = graph.route_idx_by_id.get(&t.route.route_id).copied() {
                        t.alerts = alerts_idx.notices_at(&graph, ri, t.depart_at);
                    }
                    if NEXT_DEPARTURES
                        && t.route.route_id != crate::journey::assemble::SHUTTLE_ROUTE_ID
                    {
                        t.next = crate::journey::next_dep::next_departures(
                            &graph,
                            &live,
                            &active,
                            &t.trip_id,
                            &t.from_stop.stop_id,
                            &t.to_stop.stop_id,
                            t.depart_at,
                            NEXT_DEPARTURES_N,
                        );
                    }
                }
            }

            let mut own: Vec<String> = Vec::new();
            let uses_shuttle = s.journey.legs.iter().any(|leg| match leg {
                ResponseLeg::Transit(t) => {
                    t.route.route_id == crate::journey::assemble::SHUTTLE_ROUTE_ID
                }
                _ => false,
            });
            if uses_shuttle {
                for sh in &active.shuttles {
                    if let Some(n) =
                        active.hard_notices.iter().find(|n| n.alert_id == sh.alert_id)
                    {
                        if !own.contains(&n.text) {
                            own.push(n.text.clone());
                        }
                    }
                }
                own.push(
                    "Shuttle buses replace the subway on part of this trip; shuttle times are estimates."
                        .to_string(),
                );
            }

            if i == 0 {
                for w in &own {
                    if !warnings.contains(w) {
                        warnings.push(w.clone());
                    }
                }
            }
            s.journey.warnings = own;
        }
    }

    crate::http::latency::lap("alerts_next_dep");
    // Attach per-leg reliability before serializing.
    let day_type = ctx.service_day.as_str().to_string();

    for s in final_journeys.iter_mut() {
        attach_reliability(
            &mut s.journey,
            &reliability,
            &day_type,
        );
    }

    crate::http::latency::lap("reliability");
    // ── Slice top 3 ──
    // Never suggest a route for a time that has passed or has no schedule.
    {
        let now = Utc::now();
        let grace = chrono::Duration::minutes(2);
        let day = |t: DateTime<Utc>| t.with_timezone(&chrono_tz::America::Toronto).date_naive();
        // The graph loads 8 days: today plus 7 (GRAPH_HORIZON_DAYS).
        let last = day(now) + chrono::Duration::days(7);
        let problem = if anchor < now - grace {
            Some("That time has already passed. Choose a later time.".to_string())
        } else if day(anchor) > last {
            Some(format!("Schedules are only available up to {}. Choose an earlier date.", last.format("%B %-d")))
        } else {
            None
        };
        if let Some(message) = problem {
            final_journeys.clear();
            warnings.clear();
            warnings.push(message);
        } else if matches!(time_mode, crate::score::TimeMode::ArriveBy) {
            let had = !final_journeys.is_empty();
            final_journeys.retain(|s| s.journey.depart_at >= now - grace);
            if had && final_journeys.is_empty() {
                warnings.clear();
                warnings.push("You can no longer arrive by that time. Choose a later time.".to_string());
            }
        }
    }

    let (recommended, alternatives) = if final_journeys.is_empty() {
        (None, vec![])
    } else {
        let mut iter = final_journeys.into_iter();

        let first = iter.next().map(scored_to_json);

        let rest: Vec<serde_json::Value> =
            iter.take(2).map(scored_to_json_compact).collect();

        (first, rest)
    };

    crate::http::latency::lap("json_build");
    Ok(PlanResponse {
        recommended,
        alternatives,
        meta: PlanMeta {
            as_of: Utc::now(),
            data_freshness_s: (Utc::now() - live.loaded_at)
                .num_seconds()
                .max(0) as u64,
            graph_loaded: state.graph_loaded.load(Ordering::Relaxed),
            gates_applied: gates_applied(&preset),
            warnings,
        },
    })
}

// ────────────────────────────────────────────────────────────────────────────
// Nearest running service advisory
// ────────────────────────────────────────────────────────────────────────────

const TIER_STATS: bool = true;

fn __ts_fmt(
    tier: u8,
    c: &Candidates,
    radius: f64,
    raw_transit: usize,
    total: usize,
    ms: u128,
    prev: Option<(u64, u64)>,
) -> (String, (u64, u64)) {
    if !TIER_STATS {
        return (String::new(), (0, 0));
    }
    use std::hash::{Hash, Hasher};
    let h = |v: &Vec<crate::gates::types::Candidate>| -> u64 {
        let mut s = std::collections::hash_map::DefaultHasher::new();
        for x in v {
            x.stop_idx.hash(&mut s);
            x.walk_estimate
                .as_ref()
                .map(|e| e.walk_m.to_bits())
                .unwrap_or(0)
                .hash(&mut s);
        }
        s.finish()
    };
    let cur = (h(&c.origin), h(&c.dest));
    let same = match prev {
        Some(p) => if p == cur { "1" } else { "0" },
        None => "-",
    };
    (
        format!(
            "t{} o={} d={} r={:.0} same={} raw={} all={} ms={}",
            tier,
            c.origin.len(),
            c.dest.len(),
            radius,
            same,
            raw_transit,
            total,
            ms
        ),
        cur,
    )
}

fn gates_applied(preset: &crate::score::Preset) -> Vec<String> {
    let mut v = vec![
        "geo".into(),
        "accessibility".into(),
        "walk".into(),
        "max_walk".into(),
    ];

    if matches!(preset, crate::score::Preset::Accessible) {
        v.push("preset:accessible".into());
    }

    v
}

fn scored_to_json(s: crate::score::ScoredJourney) -> serde_json::Value {
    let v = scored_to_json_raw(s);
    if crate::http::compact::enabled() {
        crate::http::compact::option(v, true)
    } else {
        v
    }
}

fn scored_to_json_raw(
    s: crate::score::ScoredJourney,
) -> serde_json::Value {
    serde_json::json!({
        "journey": s.journey,
        "score": (s.score * 10.0).round() / 10.0,
        "reasons": s.reasons,
        "departure_slip_s": s.departure_slip_s,
    })
}

fn scored_to_json_compact(s: crate::score::ScoredJourney) -> serde_json::Value {
    if crate::http::compact::enabled() {
        crate::http::compact::option(scored_to_json_raw(s), false)
    } else {
        scored_to_json_compact_old(s)
    }
}

fn scored_to_json_compact_old(
    mut s: crate::score::ScoredJourney,
) -> serde_json::Value {
    use crate::journey::types::ResponseLeg;

    for leg in &mut s.journey.legs {
        match leg {
            ResponseLeg::Transit(t) => t.intermediate_stops.clear(),
            ResponseLeg::Walk(w) => w.breakdown = None,
            _ => {}
        }
    }

    serde_json::json!({
        "journey": s.journey,
        "score": (s.score * 10.0).round() / 10.0,
        "reasons": s.reasons,
        "departure_slip_s": s.departure_slip_s,
    })
}

fn make_walk_only_journey(
    depart_at: DateTime<Utc>,
    origin: &LatLon,
    dest: &LatLon,
    walk_m: f64,
    walk_s: u32,
    breakdown: crate::walk::types::WalkBreakdown,
    shape: Option<Vec<[f64; 2]>>,
) -> crate::journey::types::JourneyResponse {
    use crate::journey::types::*;

    let arrive_at =
        depart_at + chrono::Duration::seconds(walk_s as i64);

    let detour = breakdown.detour_factor.unwrap_or(1.30);

    let straight = if detour > 0.0 {
        walk_m / detour
    } else {
        walk_m
    };

    let walk_leg = WalkLeg {
        walk_kind: WalkKind::Destination,

        from: Location {
            lat: origin.lat,
            lon: origin.lon,
            label: "Origin".into(),
            stop_id: None,
        },

        to: Location {
            lat: dest.lat,
            lon: dest.lon,
            label: "Destination".into(),
            stop_id: None,
        },

        depart_at,
        arrive_at,
        duration_s: walk_s,
        distance_m: walk_m,
        distance_m_straight: straight,
        detour_factor: detour,
        breakdown: Some(breakdown),
        shape: shape.clone(),
        flags: None,
        unreliable_pct: None,
    };

    JourneyResponse {
        lead_s: 0,
        legs: vec![ResponseLeg::Walk(walk_leg)],
        depart_at,
        arrive_at,
        total_seconds: walk_s,
        total_transit_seconds: 0,
        total_wait_seconds: 0,
        total_walk_seconds: walk_s,
        total_walk_m: walk_m,
        num_transfers: 0,
        real_transfers: 0,
        waypoint_arrivals: vec![],
        warnings: vec![],
        geometry: shape.unwrap_or_default(),
    }
}

fn haversine_m(
    lat1: f64,
    lon1: f64,
    lat2: f64,
    lon2: f64,
) -> f64 {
    const R: f64 = 6_371_000.0;

    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dphi = (lat2 - lat1).to_radians();
    let dlambda = (lon2 - lon1).to_radians();

    let a = (dphi / 2.0).sin().powi(2)
        + phi1.cos()
            * phi2.cos()
            * (dlambda / 2.0).sin().powi(2);

    2.0 * R * a.sqrt().asin()
}

fn is_dark_at(t: DateTime<Utc>) -> bool {
    let l = t.with_timezone(&chrono_tz::America::Toronto);

    let h = l.hour() as f64 + l.minute() as f64 / 60.0;

    let (rise, set) = match l.month() {
        1 => (7.7, 17.1),
        2 => (7.2, 17.8),
        3 => (7.0, 19.2),
        4 => (6.3, 19.9),
        5 => (5.7, 20.5),
        6 => (5.4, 21.0),
        7 => (5.7, 20.9),
        8 => (6.2, 20.3),
        9 => (6.8, 19.4),
        10 => (7.4, 18.2),
        11 => (7.0, 16.9),
        _ => (7.5, 16.7),
    };

    h < rise || h > set
}

/// WalkEnv for graph routing.
///
/// Darkness only matters when ROUTE_DARK_PENALTY is enabled.
/// Wheelchair mode and avoid_stairs both activate step avoidance.
fn route_env(
    weather_multiplier: f64,
    t: DateTime<Utc>,
    avoid_steps: bool,
) -> crate::graph::walk::WalkEnv {
    crate::graph::walk::WalkEnv {
        weather_multiplier,
        is_dark: ROUTE_DARK_PENALTY && is_dark_at(t),
        avoid_steps,
    }
}

fn is_walk_only(
    s: &crate::score::ScoredJourney,
) -> bool {
    use crate::journey::types::ResponseLeg;

    s.journey.legs.len() == 1
        && matches!(s.journey.legs[0], ResponseLeg::Walk(_))
}

fn has_transit(
    v: &[crate::score::ScoredJourney],
) -> bool {
    v.iter().any(|s| !is_walk_only(s))
}

/// Puts the walk first when it takes 10 minutes or less, or when it is about
/// as fast as the best transit option (transit time already includes waiting).
fn prefer_walk(
    journeys: &mut Vec<crate::score::ScoredJourney>,
    warnings: &mut Vec<String>,
) {
    let Some(wi) = journeys.iter().position(|s| is_walk_only(s)) else {
        return;
    };

    let best_transit = journeys
        .iter()
        .filter(|s| !is_walk_only(s))
        .map(|s| s.journey.total_seconds)
        .min();

    let walk_s = journeys[wi].journey.total_seconds;

    let prefer = walk_s <= 10 * 60
        || best_transit.map_or(false, |t| {
            walk_s <= 20 * 60 && walk_s <= t + 120
        });

    if !prefer {
        return;
    }

    if wi != 0 {
        let w = journeys.remove(wi);
        journeys.insert(0, w);
    }

    if let Some(t) = best_transit {
        warnings.push(format!(
            "Walking takes about {} min, versus {} min by transit including waiting. Walking is faster or about the same.",
            (walk_s + 30) / 60,
            (t + 30) / 60
        ));
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Debug endpoints
// ────────────────────────────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
pub struct NearestQuery {
    pub lat: f64,
    pub lon: f64,

    #[serde(default = "default_radius")]
    pub radius: f64,

    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_radius() -> f64 {
    1000.0
}

fn default_limit() -> usize {
    15
}

pub async fn nearest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<NearestQuery>,
) -> Result<impl IntoResponse, ApiError> {
    check_internal_token(&state, &headers)?;

    if q.radius <= 0.0 || q.radius > 10_000.0 {
        return Err(ApiError::BadRequest(format!(
            "radius must be 0 < r <= 10000, got {}",
            q.radius
        )));
    }

    if q.limit == 0 || q.limit > 50 {
        return Err(ApiError::BadRequest(format!(
            "limit must be 1..=50, got {}",
            q.limit
        )));
    }

    let t0 = std::time::Instant::now();

    let graph = state.graph.read().await;

    let results =
        graph.geo_index.nearest(q.lat, q.lon, q.radius, q.limit);

    let elapsed_us = t0.elapsed().as_micros() as u64;

    let stops: Vec<serde_json::Value> = results
        .iter()
        .map(|(idx, dist)| {
            let s = &graph.stops[*idx as usize];

            serde_json::json!({
                "stop_idx": idx,
                "stop_id": s.stop_id,
                "stop_name": s.name,
                "distance_m": (*dist * 10.0).round() / 10.0,
                "lat": s.lat,
                "lon": s.lon,
                "wheelchair_boarding": s.wheelchair_boarding,
                "parent_station": s.parent_station,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "query": {
            "lat": q.lat,
            "lon": q.lon,
            "radius_m": q.radius,
            "limit": q.limit
        },
        "count": stops.len(),
        "elapsed_us": elapsed_us,
        "results": stops,
    })))
}

#[derive(Deserialize)]
pub struct WalkQuery {
    pub lat: f64,
    pub lon: f64,

    #[serde(default = "default_radius")]
    pub radius: f64,

    #[serde(default = "default_limit")]
    pub limit: usize,

    pub user_id: Option<Uuid>,
    pub depart_at: Option<DateTime<Utc>>,
}

pub async fn walk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WalkQuery>,
) -> Result<impl IntoResponse, ApiError> {
    check_internal_token(&state, &headers)?;

    if q.radius <= 0.0 || q.radius > 10_000.0 {
        return Err(ApiError::BadRequest(format!(
            "radius must be 0 < r <= 10000, got {}",
            q.radius
        )));
    }

    if q.limit == 0 || q.limit > 50 {
        return Err(ApiError::BadRequest(format!(
            "limit must be 1..=50, got {}",
            q.limit
        )));
    }

    let prefs = if let Some(uid) = q.user_id {
        state
            .ctx_loader
            .load_user_prefs(uid)
            .await
            .unwrap_or_default()
    } else {
        crate::context::loader::UserPrefs::default()
    };

    let depart_at = q.depart_at.unwrap_or_else(Utc::now);

    let t0 = std::time::Instant::now();

    let graph = state.graph.read().await;

    let candidates =
        graph.geo_index.nearest(q.lat, q.lon, q.radius, q.limit);

    let mut results = Vec::with_capacity(candidates.len());

    for (stop_idx, distance_m) in candidates {
        let stop = &graph.stops[stop_idx as usize];

        let ctx = crate::walk::types::WalkContext {
            from_lat: q.lat,
            from_lon: q.lon,
            to_lat: stop.lat,
            to_lon: stop.lon,
            raw_distance_m: distance_m,
            depart_at,
            user: &prefs,
            weather: &state.weather,
        };

        let est = crate::walk::pipeline::estimate(&ctx).await;

        results.push(serde_json::json!({
            "stop_id": stop.stop_id,
            "stop_name": stop.name,
            "stop_idx": stop_idx,
            "raw_distance_m": (distance_m * 10.0).round() / 10.0,
            "walk_seconds": est.seconds,
            "walk_m": (est.walk_m * 10.0).round() / 10.0,
            "confidence": (est.confidence * 100.0).round() / 100.0,
            "breakdown": est.breakdown,
        }));
    }

    drop(graph);

    let elapsed_us = t0.elapsed().as_micros() as u64;

    Ok(Json(serde_json::json!({
        "query": {
            "lat": q.lat,
            "lon": q.lon,
            "radius_m": q.radius,
            "limit": q.limit,
            "depart_at": depart_at,
        },
        "user": {
            "user_id": q.user_id,
            "correction_ratio": prefs.correction_ratio,
            "walk_speed_mps": prefs.walk_speed_mps,
            "detour_factor": prefs.detour_factor,
        },
        "count": results.len(),
        "elapsed_us": elapsed_us,
        "results": results,
    })))
}

/// Debug: raw OSM walk between two points, for comparing with the Python
/// router's /route. Returns coordinates as [lon, lat] like Python does.
#[derive(Deserialize)]
pub struct WalkRouteQuery {
    pub from_lat: f64,
    pub from_lon: f64,
    pub to_lat: f64,
    pub to_lon: f64,

    #[serde(default)]
    pub dark: bool,
}

pub async fn walk_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WalkRouteQuery>,
) -> Result<impl IntoResponse, ApiError> {
    check_internal_token(&state, &headers)?;

    let env = crate::graph::walk::WalkEnv {
        weather_multiplier: 1.0,
        is_dark: q.dark,
        avoid_steps: false,
    };

    let t0 = std::time::Instant::now();

    let r = state.walk().walk_between(
        (q.from_lat, q.from_lon),
        (q.to_lat, q.to_lon),
        env,
    );

    let us = t0.elapsed().as_micros() as u64;

    Ok(Json(match r {
        None => serde_json::json!({
            "found": false,
            "us": us
        }),

        Some(r) => serde_json::json!({
            "found": true,
            "us": us,
            "distance_m": r.distance_m,
            "minutes": r.minutes,
            "unreliable_m": r.unreliable_m,
            "points": r.geometry.len(),
            "coordinates": r.geometry
                .iter()
                .map(|p| [p[1], p[0]])
                .collect::<Vec<_>>(),
        }),
    }))
}

#[derive(Deserialize)]
pub struct GatesQuery {
    pub lat: f64,
    pub lon: f64,

    #[serde(default = "default_radius")]
    pub radius: f64,

    #[serde(default = "default_limit")]
    pub limit: usize,

    pub user_id: Option<Uuid>,
    pub depart_at: Option<DateTime<Utc>>,
}

pub async fn gates(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<GatesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    use crate::gates::{
        accessibility,
        max_walk,
        types::{Candidate, GateStats},
    };

    check_internal_token(&state, &headers)?;

    if q.radius <= 0.0 || q.radius > 10_000.0 {
        return Err(ApiError::BadRequest(format!(
            "radius out of range: {}",
            q.radius
        )));
    }

    if q.limit == 0 || q.limit > 50 {
        return Err(ApiError::BadRequest(format!(
            "limit out of range: {}",
            q.limit
        )));
    }

    let prefs = if let Some(uid) = q.user_id {
        state
            .ctx_loader
            .load_user_prefs(uid)
            .await
            .unwrap_or_default()
    } else {
        crate::context::loader::UserPrefs::default()
    };

    let depart_at = q.depart_at.unwrap_or_else(Utc::now);

    let graph = state.graph.read().await;

    let raw =
        graph.geo_index.nearest(q.lat, q.lon, q.radius, q.limit);

    let input_count = raw.len();

    let candidates: Vec<Candidate> = raw
        .into_iter()
        .map(|(stop_idx, raw_distance_m)| Candidate {
            stop_idx,
            raw_distance_m,
            walk_estimate: None,
            gates_passed: vec!["geo"],
            gate_failed: None,
        })
        .collect();

    let (candidates, acc_dropped) =
        accessibility::apply(candidates, &graph, &prefs);

    let mut candidates_with_walk =
        Vec::with_capacity(candidates.len());

    for mut c in candidates {
        let stop = &graph.stops[c.stop_idx as usize];

        let ctx = crate::walk::types::WalkContext {
            from_lat: q.lat,
            from_lon: q.lon,
            to_lat: stop.lat,
            to_lon: stop.lon,
            raw_distance_m: c.raw_distance_m,
            depart_at,
            user: &prefs,
            weather: &state.weather,
        };

        c.walk_estimate =
            Some(crate::walk::pipeline::estimate(&ctx).await);

        c.gates_passed.push("walk");
        candidates_with_walk.push(c);
    }

    let (mut final_candidates, mw_dropped) =
        max_walk::apply(candidates_with_walk, &prefs);

    for c in &mut final_candidates {
        c.gates_passed.push("max_walk");
    }

    let output_count = final_candidates.len();

    let stats = GateStats {
        input: input_count,
        accessibility_dropped: acc_dropped,
        max_walk_dropped: mw_dropped,
        output: output_count,
    };

    let results: Vec<serde_json::Value> = final_candidates
        .iter()
        .map(|c| {
            let stop = &graph.stops[c.stop_idx as usize];
            let est = c.walk_estimate.as_ref().unwrap();

            serde_json::json!({
                "stop_id": stop.stop_id,
                "stop_name": stop.name,
                "wheelchair_boarding": stop.wheelchair_boarding,
                "raw_distance_m": (c.raw_distance_m * 10.0).round() / 10.0,
                "walk_m": (est.walk_m * 10.0).round() / 10.0,
                "walk_seconds": est.seconds,
                "gates_passed": c.gates_passed,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "query": {
            "lat": q.lat,
            "lon": q.lon,
            "radius_m": q.radius,
            "limit": q.limit,
            "depart_at": depart_at,
        },
        "user": {
            "user_id": q.user_id,
            "wheelchair_mode": prefs.wheelchair_mode,
            "avoid_stairs": prefs.avoid_stairs,
            "max_walk_m": prefs.max_walk_m,
            "correction_ratio": prefs.correction_ratio,
        },
        "stats": stats,
        "results": results,
    })))
}

#[derive(Deserialize)]
pub struct RaptorQuery {
    pub origin_lat: f64,
    pub origin_lon: f64,
    pub dest_lat: f64,
    pub dest_lon: f64,

    #[serde(default = "default_radius")]
    pub radius: f64,

    pub user_id: Option<Uuid>,
    pub depart_at: Option<DateTime<Utc>>,

    #[serde(default)]
    pub raw: bool,
}

// ────────────────────────────────────────────────────────────────────────────
// Candidate building with real OSM routes
// ────────────────────────────────────────────────────────────────────────────

pub async fn build_candidates(
    graph: &crate::graph::Graph,
    walk: &crate::graph::walk::WalkGraph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    lat: f64,
    lon: f64,
    radius: f64,
    depart_at: DateTime<Utc>,
    boarding: bool,
) -> Vec<crate::gates::types::Candidate> {
    let (candidates, ids, env) =
        candidate_stops(graph, weather, prefs, lat, lon, radius, depart_at, boarding).await;

    let acc = tokio::task::block_in_place(|| {
        walk.access_with_budget(lat, lon, &ids, env, prefs.max_walk_m as f64)
    });

    finish_candidates(
        graph, weather, prefs, lat, lon, depart_at, candidates, env, acc,
    )
    .await
}

/// First half: nearby stops, gates and walk settings (before routing).
/// false: simply the 15 closest stops.
const ONE_STOP_PER_LINE: bool = true;
/// How many stops to look at before choosing.
const STOP_SEARCH_LIMIT: usize = 2048;

/// Up to MAX_REAL_ROUTES stops covering as many patterns as possible.
/// `stops` must be nearest first.
fn spread_over_lines(
    graph: &crate::graph::Graph,
    stops: Vec<crate::gates::types::Candidate>,
    boarding: bool,
    route_limit: usize,
) -> Vec<crate::gates::types::Candidate> {
    let mut covered = std::collections::HashSet::new();
    let (mut chosen, mut rest) = (Vec::new(), Vec::new());
    for c in stops {
        let mut adds = false;
        for pattern in graph.lines.patterns_at(c.stop_idx, boarding) {
            adds |= covered.insert(pattern);
        }
        if adds || chosen.len() < 6 {
            chosen.push(c);
        } else {
            rest.push(c);
        }
    }
    chosen.extend(rest);
    let mut extra = 0usize;
    let mut pos = 0usize;
    chosen.retain(|c| {
        pos += 1;
        if pos <= route_limit { return true; }
        if extra >= 6 { return false; }
        let subway = graph.lines.patterns_at(c.stop_idx, boarding).any(|pi| {
            let route = graph.patterns[pi as usize].route_idx;
            graph.routes[route as usize].route_type == 1
        });
        if subway { extra += 1; }
        subway
    });
    chosen.sort_by(|a, b| a.raw_distance_m.total_cmp(&b.raw_distance_m));
    chosen
}

async fn candidate_stops(
    graph: &crate::graph::Graph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    lat: f64,
    lon: f64,
    radius: f64,
    depart_at: DateTime<Utc>,
    boarding: bool,
) -> (
    Vec<crate::gates::types::Candidate>,
    Vec<u32>,
    crate::graph::walk::WalkEnv,
) {
    use crate::gates::{
        accessibility,
        types::Candidate,
    };

    let limit = if ONE_STOP_PER_LINE { STOP_SEARCH_LIMIT } else { 15 };
    let raw = graph.geo_index.nearest(lat, lon, radius.min(GTA_WALK_CAP_M as f64 + 200.), limit);
    let route_limit = match prefs.max_walk_m {
        ..=800 => MAX_REAL_ROUTES,
        ..=1600 => 40,
        ..=3200 => 64,
        _ => 96,
    };

    let candidates: Vec<Candidate> = raw
        .into_iter()
        .map(|(stop_idx, raw_distance_m)| Candidate {
            stop_idx,
            raw_distance_m,
            walk_estimate: None,
            gates_passed: vec!["geo"],
            gate_failed: None,
        })
        .collect();

    let (candidates, _) =
        accessibility::apply(candidates, graph, prefs);

    let candidates = if ONE_STOP_PER_LINE {
        spread_over_lines(graph, candidates, boarding, route_limit)
    } else {
        candidates
    };

    // ── 1. Dynamic WalkEnv ──
    let weather_hour =
        crate::graph::weather::at(weather, lat, lon, depart_at).await;

    let weather_multiplier = weather_hour
        .map(|w| w.condition.walk_penalty(w.severity) as f64)
        .unwrap_or(1.0);

    // Wheelchair mode and avoid_stairs both activate step avoidance.
    let env = route_env(
        weather_multiplier,
        depart_at,
        prefs.wheelchair_mode || prefs.avoid_stairs,
    );

    // ── 2. Real OSM distances + geometry ──
    let ids: Vec<u32> = candidates
        .iter()
        .map(|c| c.stop_idx)
        .take(route_limit + 6)
        .collect();

    (candidates, ids, env)
}

/// Second half: attach the routed walks and apply the max-walk gate.
#[allow(clippy::too_many_arguments)]
async fn finish_candidates(
    graph: &crate::graph::Graph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    lat: f64,
    lon: f64,
    depart_at: DateTime<Utc>,
    candidates: Vec<crate::gates::types::Candidate>,
    _env: crate::graph::walk::WalkEnv,
    acc: Vec<crate::graph::walk::Access2>,
) -> Vec<crate::gates::types::Candidate> {
    use crate::gates::max_walk;

    let by_stop: std::collections::HashMap<
        u32,
        crate::graph::walk::Access2,
    > = acc
        .into_iter()
        .map(|a| (a.stop_idx, a))
        .collect();

    // ── 3. Modular walk pipeline (speed, weather, correction, ...) ──
    let mut with_walk = Vec::with_capacity(candidates.len());

    for mut c in candidates {
        if !by_stop.contains_key(&c.stop_idx) { continue; }
        let stop = &graph.stops[c.stop_idx as usize];

        // Divide out detour_factor because base_distance multiplies it.
        // This makes walk_m equal to the real OSM route distance.
                let (raw_m, geom) = match by_stop.get(&c.stop_idx) {
            Some(a) => (
                a.distance_m / prefs.detour_factor.max(1.0),
                Some(a.geometry.clone()),
            ),

            // No routable path: join a straight line to the stop if it is close.
            None => {
                let d = haversine_m(lat, lon, stop.lat, stop.lon);
                if d > STRAIGHT_FALLBACK_M {
                    continue;
                }
                (d, Some(vec![[lat, lon], [stop.lat, stop.lon]]))
            }
        };

        let ctx = crate::walk::types::WalkContext {
            from_lat: lat,
            from_lon: lon,
            to_lat: stop.lat,
            to_lon: stop.lon,
            raw_distance_m: raw_m,
            depart_at,
            user: prefs,
            weather,
        };

        let mut est =
            crate::walk::pipeline::estimate(&ctx).await;

        est.shape = geom;

        c.walk_estimate = Some(est);
        c.gates_passed.push("walk");

        with_walk.push(c);
    }

    let (candidates, _) =
        max_walk::apply(with_walk, prefs);

    // Sharing a station name or being just across the street proves no access.
    candidates
}

/// "Old Mill Station - Westbound Platform" -> "old mill station".
fn station_name(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    lower
        .find(" station")
        .map(|i| lower[..i + " station".len()].to_string())
}

/// True when a later ride, on any route, stops where an earlier ride was
/// boarded: you could have waited there for it.
fn backtracks(graph: &crate::graph::Graph, j: &crate::journey::types::JourneyResponse) -> bool {
    use crate::journey::types::ResponseLeg;

    let rides: Vec<_> = j
        .legs
        .iter()
        .filter_map(|l| match l {
            ResponseLeg::Transit(t) => Some(t),
            _ => None,
        })
        .collect();

    rides.iter().enumerate().any(|(i, first)| {
        let start = &first.from_stop;
        let station = station_name(&start.name);
        let near = |id: &String| {
            graph.stop_idx_by_id.get(id).is_some_and(|&s| {
                let stop = &graph.stops[s as usize];
                haversine_m(start.lat, start.lon, stop.lat, stop.lon) <= SAME_PLACE_M
                    || (station.is_some() && station_name(&stop.name) == station)
            })
        };
        rides[i + 1..].iter().any(|later| {
            near(&later.from_stop.stop_id)
                || later.intermediate_stops.iter().any(|s| near(&s.stop_id))
                || near(&later.to_stop.stop_id)
        })
    })
}

/// Removes backtracking trips, then trips whose extra transfers save too
/// little time. Never removes the option with the fewest transfers.
fn drop_silly_transfers(
    graph: &crate::graph::Graph,
    mut journeys: Vec<crate::score::ScoredJourney>,
    mode: crate::score::TimeMode,
) -> Vec<crate::score::ScoredJourney> {
    if DROP_BACKTRACKS {
        let has_sane = journeys
            .iter()
            .any(|s| !is_walk_only(s) && !backtracks(graph, &s.journey));
        if has_sane {
            journeys.retain(|s| !backtracks(graph, &s.journey));
        }
    }

    if TRANSFER_COST_S > 0 {
        // Departure, arrival, transfers and walking of each transit option.
        let facts: Vec<Option<(i64, i64, i64, f64)>> = journeys
            .iter()
            .map(|s| {
                (!is_walk_only(s)).then(|| {
                    (
                        s.departure_slip_s,
                        s.journey.arrive_at.timestamp(),
                        s.journey.real_transfers as i64,
                        s.journey.total_walk_m,
                    )
                })
            })
            .collect();

        let mut i = 0;
        journeys.retain(|_| {
            let b = facts[i];
            i += 1;
            let Some((b_slip, b_arrive, b_transfers, b_walk)) = b else {
                return true;
            };
            !facts.iter().flatten().any(|&(a_slip, a_arrive, a_transfers, a_walk)| {
                let saved = (b_transfers - a_transfers) * TRANSFER_COST_S;
                let about_as_good = match mode {
                    crate::score::TimeMode::LeaveAt => a_arrive <= b_arrive + saved,
                    // Slip is "deadline minus departure": smaller leaves later.
                    crate::score::TimeMode::ArriveBy => a_slip <= b_slip + saved,
                };
                a_transfers < b_transfers && about_as_good && a_walk <= b_walk + 400.0
            })
        });
    }

    journeys
}

// ────────────────────────────────────────────────────────────────────────────
// /raptor
// ────────────────────────────────────────────────────────────────────────────

pub async fn raptor(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<RaptorQuery>,
) -> Result<impl IntoResponse, ApiError> {
    check_internal_token(&state, &headers)?;

    let prefs = if let Some(uid) = q.user_id {
        state
            .ctx_loader
            .load_user_prefs(uid)
            .await
            .unwrap_or_default()
    } else {
        crate::context::loader::UserPrefs::default()
    };

    let depart_at = q.depart_at.unwrap_or_else(Utc::now);

    let weather_multiplier = crate::graph::weather::at(
        &state.weather,
        q.origin_lat,
        q.origin_lon,
        depart_at,
    )
    .await
    .map(|w| w.condition.walk_penalty(w.severity))
    .unwrap_or(1.0);

    let graph = state.graph.read().await;
    let live = state.live.read().await.clone();
    let alerts_idx = state.alerts.read().await.clone();
    let active = alerts_idx.snapshot_for(&graph, depart_at);

    let t0 = std::time::Instant::now();

    let origin_candidates = build_candidates(
        &graph,
        &state.walk(),
        &state.weather,
        &prefs,
        q.origin_lat,
        q.origin_lon,
        q.radius,
        depart_at,
        true,
    )
    .await;

    let dest_candidates = build_candidates(
        &graph,
        &state.walk(),
        &state.weather,
        &prefs,
        q.dest_lat,
        q.dest_lon,
        q.radius,
        depart_at,
        false,
    )
    .await;

    if origin_candidates.is_empty() || dest_candidates.is_empty() {
        return Ok(Json(serde_json::json!({
            "error": "no_candidates",
            "origin_candidates": origin_candidates.len(),
            "dest_candidates": dest_candidates.len(),
        })));
    }

    let journeys = crate::raptor::raptor::run(
        &graph,
        &origin_candidates,
        &dest_candidates,
        depart_at,
        &prefs,
        weather_multiplier,
        &live,
        &active,
        &[],
    );

    let elapsed_us = t0.elapsed().as_micros() as u64;

    let journeys_json: Vec<serde_json::Value> = if q.raw {
        journeys
            .iter()
            .map(|j| {
                let legs_json: Vec<serde_json::Value> = j
                    .legs
                    .iter()
                    .map(|leg| {
                        use crate::raptor::raptor::LegKind;

                        let from_name = if leg.from_stop == u32::MAX {
                            "origin".to_string()
                        } else {
                            graph.stops[leg.from_stop as usize]
                                .name
                                .clone()
                        };

                        let to_name = if leg.to_stop == u32::MAX {
                            "destination".to_string()
                        } else {
                            graph.stops[leg.to_stop as usize]
                                .name
                                .clone()
                        };

                        let route_info = leg.trip_idx.map(|tidx| {
                            let trip = &graph.trips[tidx as usize];
                            let route =
                                &graph.routes[trip.route_idx as usize];

                            serde_json::json!({
                                "route_id": route.route_id,
                                "short_name": route.short_name,
                                "headsign": trip.headsign,
                            })
                        });

                        serde_json::json!({
                            "kind": match leg.kind {
                                LegKind::OriginWalk => "origin_walk",
                                LegKind::Transit => "transit",
                                LegKind::TransferWalk => "transfer_walk",
                                LegKind::DestWalk => "dest_walk",
                                LegKind::DirectWalk => "direct_walk",
                                LegKind::Shuttle => "shuttle",
                            },
                            "from": from_name,
                            "to": to_name,
                            "depart_s": leg.depart_s,
                            "arrive_s": leg.arrive_s,
                            "duration_s": leg.arrive_s.saturating_sub(leg.depart_s),
                            "walk_m": (leg.walk_m * 10.0).round() / 10.0,
                            "trip": route_info,
                        })
                    })
                    .collect();

                serde_json::json!({
                    "depart_s": j.depart_s,
                    "arrive_s": j.arrive_s,
                    "total_seconds": j.arrive_s,
                    "num_transfers": j.num_transfers,
                    "total_walk_m": (j.total_walk_m * 10.0).round() / 10.0,
                    "legs": legs_json,
                })
            })
            .collect()
    } else {
        let origin = LatLon {
            lat: q.origin_lat,
            lon: q.origin_lon,
        };

        let destination = LatLon {
            lat: q.dest_lat,
            lon: q.dest_lon,
        };

        journeys
            .iter()
            .map(|j| {
                let resp = crate::journey::assemble::assemble(
                    &graph,
                    j,
                    depart_at,
                    &origin,
                    &destination,
                    &origin_candidates,
                    &dest_candidates,
                );

                serde_json::to_value(resp)
                    .expect("JourneyResponse is Serialize")
            })
            .collect()
    };

    Ok(Json(serde_json::json!({
        "query": {
            "origin": {
                "lat": q.origin_lat,
                "lon": q.origin_lon
            },
            "destination": {
                "lat": q.dest_lat,
                "lon": q.dest_lon
            },
            "depart_at": depart_at,
            "radius_m": q.radius,
        },
        "user": {
            "user_id": q.user_id,
            "wheelchair_mode": prefs.wheelchair_mode,
            "max_transfers": prefs.max_transfers,
            "correction_ratio": prefs.correction_ratio,
        },
        "stats": {
            "origin_candidates": origin_candidates.len(),
            "dest_candidates": dest_candidates.len(),
            "journeys_found": journeys.len(),
            "elapsed_us": elapsed_us,
            "raw": q.raw,
        },
        "journeys": journeys_json,
    })))
}
#[cfg(test)]
mod walk_tests;
