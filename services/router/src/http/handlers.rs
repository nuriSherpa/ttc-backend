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
use crate::AppState;

use axum::extract::Query;

/// How many nearest stops get a real OSM route + geometry.
const MAX_REAL_ROUTES: usize = 15;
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
    let pg_ok = sqlx::query("SELECT 1").fetch_one(&state.pg).await.is_ok();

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
        "feed_version":       graph.feed_version,
        "loaded_at":          graph.loaded_at,
        "load_duration_ms":   graph.load_duration_ms,
        "horizon_days":       graph.horizon_days,
        "stops":              graph.stops.len(),
        "routes":             graph.routes.len(),
        "trips":              graph.trips.len(),
        "trip_stops":         graph.trip_stops_flat.len(),
        "departures":         graph.departures_flat.len(),
        "patterns":           graph.patterns.len(),
        "pattern_stops":      graph.pattern_stops_flat.len(),
        "station_nodes":      graph.station_nodes.len(),
        "pathway_edges":      graph.pathway_edges.len(),
    })))
}

// ────────────────────────────────────────────────────────────────────────────
// Route-signature helpers
// ────────────────────────────────────────────────────────────────────────────

fn primary_route_ids(journey: &crate::journey::types::JourneyResponse) -> Vec<String> {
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

fn route_chain(journey: &crate::journey::types::JourneyResponse) -> Vec<String> {
    primary_route_ids(journey)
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
                crate::score::reliability::lookup(cache, &t.route.route_id, day_type, hour);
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

async fn attach_occupancy(pg: &sqlx::PgPool, journeys: &mut [crate::score::ScoredJourney]) {
    use crate::journey::types::{Occupancy, ResponseLeg};
    use std::collections::HashMap;

    let soon = Utc::now() + chrono::Duration::minutes(30);

    let mut ids: Vec<String> = Vec::new();
    for s in journeys.iter() {
        for leg in &s.journey.legs {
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

    let rows: Vec<(String, i32, DateTime<Utc>)> = match sqlx::query_as(
        r#"
        SELECT trip_id, occupancy::int4, received_at
        FROM rt.vehicle_latest
        WHERE trip_id = ANY($1)
          AND occupancy IS NOT NULL
          AND received_at > now() - interval '5 minutes'
        "#,
    )
    .bind(&ids)
    .fetch_all(pg)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(err = %e, "occupancy lookup failed");
            return;
        }
    };

    let by_trip: HashMap<String, (i32, DateTime<Utc>)> =
        rows.into_iter().map(|(t, o, a)| (t, (o, a))).collect();

    for s in journeys.iter_mut() {
        for leg in &mut s.journey.legs {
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

async fn prepare_candidates(
    graph: &crate::graph::Graph,
    walk: &crate::graph::walk::WalkGraph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    preset: crate::score::Preset,
    origin: &LatLon,
    destination: &LatLon,
    anchor: DateTime<Utc>,
) -> (Candidates, f64) {
    let walk_margin = (prefs.max_walk_m as f64) / prefs.detour_factor.max(1.0) + 50.0;
    let radius = match preset {
        crate::score::Preset::Fastest => walk_margin.max(1000.0),
        _ => walk_margin.max(400.0),
    };
    let (o, d) = tokio::join!(
        build_candidates(graph, walk, weather, prefs, origin.lat, origin.lon, radius, anchor),
        build_candidates(graph, walk, weather, prefs, destination.lat, destination.lon, radius, anchor),
    );
    (Candidates { origin: o, dest: d }, radius)
}

// ────────────────────────────────────────────────────────────────────────────
// Walk-only option (real OSM path)
// ────────────────────────────────────────────────────────────────────────────

/// Builds a walk-only journey from the OSM walk graph. Returns None when the
/// trip is too long to walk or no OSM path exists (never a straight line).
async fn walk_only_option(
    walk: &crate::graph::walk::WalkGraph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    origin: &LatLon,
    destination: &LatLon,
    anchor: DateTime<Utc>,
    time_mode: crate::score::TimeMode,
    weather_multiplier: f32,
) -> Option<crate::journey::types::JourneyResponse> {
    let direct_m = haversine_m(origin.lat, origin.lon, destination.lat, destination.lon);
    let cap = (prefs.max_walk_m as f64).max(2500.0);
    // cheap pre-filter so the graph search only runs for plausible walks
    if direct_m * prefs.detour_factor > cap * 1.5 {
        return None;
    }

    let env = route_env(weather_multiplier as f64, anchor);
    let real = tokio::task::block_in_place(|| {
        walk.walk_between(
            (origin.lat, origin.lon),
            (destination.lat, destination.lon),
            env,
        )
    });
    let Some(r) = real else {
        tracing::warn!("walk_between returned None: no OSM path, skipping walk-only option");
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
        crate::score::TimeMode::ArriveBy => anchor - chrono::Duration::seconds(est.seconds as i64),
        crate::score::TimeMode::LeaveAt => anchor,
    };

    // Exact origin and destination points at the ends of the OSM path.
    let mut shape: Vec<[f64; 2]> = Vec::with_capacity(r.geometry.len() + 2);
    shape.push([origin.lat, origin.lon]);
    shape.extend(r.geometry.iter().copied());
    shape.push([destination.lat, destination.lon]);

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
    weather_multiplier: f32,
    apply_walk_only: bool,
    banned_routes: &[u32],
    warnings: &mut Vec<String>,
) -> Vec<crate::score::ScoredJourney> {
    use crate::raptor::raptor::ShiftPolicy;
    use crate::score::ScoreContext;

    let mut assembled: Vec<crate::journey::types::JourneyResponse> = Vec::new();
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
            .unwrap_or_else(|| "no stops within expanded radius".to_string());
        pending_warning = Some(format!(
            "No stops reachable at destination within {}m walk. {}.",
            effective_prefs.max_walk_m, hint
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
                let offsets: Vec<i64> = (-24..=0).map(|i| i * 300).collect();
                (offsets, ShiftPolicy::LatestDeparture)
            }
        };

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
                policy,
                banned_routes,
            )
        });

        if let Some(deadline) = arrive_deadline {
            shifted.retain(|(j, base)| {
                let arrival = *base + chrono::Duration::seconds(j.arrive_s as i64);
                arrival <= deadline
            });
        }

        if shifted.is_empty() {
            pending_warning = Some(format!(
                "No route found departing at this hour within transfer limit ({}).",
                effective_prefs.max_transfers
            ));
        } else {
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
        }
    }

    // Walk-only is always considered, even when transit found nothing.
    if apply_walk_only {
        if let Some(w) = walk_only_option(
            walk,
            weather,
            effective_prefs,
            origin,
            destination,
            anchor,
            time_mode,
            weather_multiplier,
        )
        .await
        {
            assembled.push(w);
        }
    }

    if assembled.is_empty() {
        if let Some(w) = pending_warning {
            warnings.push(w);
        }
        return Vec::new();
    }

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
    };
    crate::score::score(assembled, preset, &score_ctx)
}

// ────────────────────────────────────────────────────────────────────────────
// /plan
// ────────────────────────────────────────────────────────────────────────────
pub async fn plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PlanRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use crate::score::TimeMode;

    check_internal_token(&state, &headers)?;

    let (time_mode, anchor) = match (req.depart_at, req.arrive_at) {
        (Some(d), None) => (TimeMode::LeaveAt, d),
        (None, Some(a)) => (TimeMode::ArriveBy, a),
        (None, None) => (TimeMode::LeaveAt, Utc::now()),
        (Some(_), Some(_)) => {
            return Err(ApiError::BadRequest(
                "specify depart_at XOR arrive_at, not both".into(),
            ))
        }
    };

    let resp = plan_core(
        &state,
        req.user_id,
        req.filters,
        req.origin,
        req.destination,
        time_mode,
        anchor,
    )
    .await?;
    Ok(Json(resp))
}

// ────────────────────────────────────────────────────────────────────────────
// plan_core
// ────────────────────────────────────────────────────────────────────────────
pub async fn plan_core(
    state: &AppState,
    user_id: Option<Uuid>,
    filters: PlanFilters,
    origin: LatLon,
    destination: LatLon,
    time_mode: crate::score::TimeMode,
    anchor: DateTime<Utc>,
) -> Result<PlanResponse, ApiError> {
    use crate::score::Preset;

    let ctx = state
        .ctx_loader
        .build(user_id, filters, origin, destination, Some(anchor))
        .await
        .map_err(ApiError::Internal)?;

    let prefs = &ctx.user;
    let preset = Preset::from_opt(ctx.filters.preset.as_deref());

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
    let live = state.live.read().await;
    let reliability = state.reliability.read().await;

    let mut warnings: Vec<String> = Vec::new();
    let hard_cap = prefs.max_walk_m as f64;

    // Prepare candidates ONCE for tier 1 and banned-route
    let (cands, radius) = prepare_candidates(
        &graph,
        &state.walk,
        &state.weather,
        prefs,
        preset,
        &ctx.origin,
        &ctx.destination,
        anchor,
    )
    .await;

    // ── Tier 1: user's max_walk_m ──
    let scored = run_plan_pipeline(
        &graph,
        &state.walk,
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
        weather_multiplier,
        true,
        &[],
        &mut warnings,
    )
    .await;

    // Walk-only is exempt from the walk cap and handled separately so the
    // dominance filter and truncate(3) can't silently remove it.
    let (walks, transit): (Vec<_>, Vec<_>) = scored
        .into_iter()
        .filter(|s| is_walk_only(s) || s.journey.total_walk_m <= hard_cap)
        .partition(|s| is_walk_only(s));

    // ── Layer 9: dominance filter on tier-1 transit pool ──
    let mut transit = crate::score::dominance_filter(transit);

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

    // ── Layer 9: banned-route search for genuinely different alternatives ──
    if !transit.is_empty() && transit.len() < 3 {
        let primary_ids = primary_route_ids(&transit[0].journey);

        let mut alt_pool: Vec<crate::score::ScoredJourney> = Vec::new();

        for route_id in primary_ids.iter().take(1) {
            if let Some(route_idx) = graph.route_idx_by_id.get(route_id).copied() {
                let mut alt_warnings: Vec<String> = Vec::new();
                let alt_scored = run_plan_pipeline(
                    &graph,
                    &state.walk,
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
                    weather_multiplier,
                    false,
                    &[route_idx],
                    &mut alt_warnings,
                )
                .await;

                for alt in alt_scored {
                    if alt.journey.total_walk_m <= hard_cap {
                        alt_pool.push(alt);
                    }
                }
            }
        }

        let kept_chains: Vec<Vec<String>> =
            transit.iter().map(|s| route_chain(&s.journey)).collect();
        alt_pool.retain(|alt| !kept_chains.contains(&route_chain(&alt.journey)));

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

        let need = 3usize.saturating_sub(transit.len());
        transit.extend(alt_pool.into_iter().take(need));
    }

    // Merge the walk option back and rank everything by score.
    let mut final_journeys: Vec<crate::score::ScoredJourney> = transit;
    final_journeys.extend(walks);
    final_journeys.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // ── Tier 2: 2× expansion (runs when there is no transit journey) ──
    if !has_transit(&final_journeys) {
        let tier2_walk = (prefs.max_walk_m * 2).min(5000) as i32;
        if tier2_walk > prefs.max_walk_m {
            let mut p2 = prefs.clone();
            p2.max_walk_m = tier2_walk;

            let (cands2, radius2) = prepare_candidates(
                &graph, &state.walk, &state.weather, &p2, preset, &ctx.origin, &ctx.destination, anchor,
            )
            .await;

            let mut w2: Vec<String> = Vec::new();
            let s2 = run_plan_pipeline(
                &graph,
                &state.walk,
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
                weather_multiplier,
                true,
                &[],
                &mut w2,
            )
            .await;

            let mut f2: Vec<crate::score::ScoredJourney> = s2
                .into_iter()
                .filter(|s| is_walk_only(s) || s.journey.total_walk_m <= tier2_walk as f64)
                .collect();
            f2.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            if has_transit(&f2) {
                let rec_walk = f2[0].journey.total_walk_m;
                let min_walk = f2
                    .iter()
                    .map(|s| s.journey.total_walk_m)
                    .fold(f64::INFINITY, f64::min);
                let alt_note = if (min_walk - rec_walk).abs() > 50.0 {
                    format!(" (a slower option needs {:.0}m)", min_walk)
                } else {
                    String::new()
                };
                warnings.clear();
                warnings.push(format!(
                    "No journey within max_walk_m={}m. Expanded to {}m. \
                     Recommended route needs {:.0}m total walk{}. \
                     Raise max_walk_m to at least {:.0}m to fit.",
                    prefs.max_walk_m,
                    tier2_walk,
                    rec_walk,
                    alt_note,
                    rec_walk.ceil()
                ));
                final_journeys = crate::score::dominance_filter(f2);
            }
        }
    }

    // ── Tier 3: 4× expansion ──
    if !has_transit(&final_journeys) {
        let tier3_walk = (prefs.max_walk_m * 4).min(5000) as i32;
        if tier3_walk > prefs.max_walk_m * 2 {
            let mut p3 = prefs.clone();
            p3.max_walk_m = tier3_walk;

            let (cands3, radius3) = prepare_candidates(
                &graph, &state.walk, &state.weather, &p3, preset, &ctx.origin, &ctx.destination, anchor,
            )
            .await;

            let mut w3: Vec<String> = Vec::new();
            let s3 = run_plan_pipeline(
                &graph,
                &state.walk,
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
                weather_multiplier,
                true,
                &[],
                &mut w3,
            )
            .await;

            let mut f3: Vec<crate::score::ScoredJourney> = s3
                .into_iter()
                .filter(|s| is_walk_only(s) || s.journey.total_walk_m <= tier3_walk as f64)
                .collect();
            f3.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            if has_transit(&f3) {
                let rec_walk = f3[0].journey.total_walk_m;
                warnings.clear();
                warnings.push(format!(
                    "No journey within max_walk_m={}m. Deep-search to {}m found a route needing {:.0}m total walk. \
                     Raise max_walk_m to at least {:.0}m.",
                    prefs.max_walk_m,
                    tier3_walk,
                    rec_walk,
                    rec_walk.ceil()
                ));
                final_journeys = crate::score::dominance_filter(f3);
            }
        }
    }

    // ── Tier 4: no walking cap (anywhere in the GTA) ──
    if !has_transit(&final_journeys) {
        const GTA_WALK_CAP_M: i32 = 20_000;
        let mut p5 = prefs.clone();
        p5.max_walk_m = GTA_WALK_CAP_M;

        let (cands5, radius5) = prepare_candidates(
            &graph, &state.walk, &state.weather, &p5, preset, &ctx.origin, &ctx.destination, anchor,
        )
        .await;

        let mut w5: Vec<String> = Vec::new();
        let s5 = run_plan_pipeline(
            &graph,
            &state.walk,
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
            weather_multiplier,
            false,
            &[],
            &mut w5,
        )
        .await;

        let mut f5: Vec<crate::score::ScoredJourney> = s5
            .into_iter()
            .filter(|s| s.journey.total_walk_m <= GTA_WALK_CAP_M as f64)
            .collect();
        f5.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if has_transit(&f5) {
            let rec_walk = f5[0].journey.total_walk_m;
            warnings.clear();
            warnings.push(format!(
                "No TTC stop is close to your start or destination, so this route includes {:.1} km of walking.",
                rec_walk / 1000.0
            ));
            final_journeys = crate::score::dominance_filter(f5);
        } else if final_journeys.is_empty() && warnings.is_empty() {
            warnings.extend(w5);
        }
    }

    // ── Tier 5: nearest running service advisory ──
    if final_journeys.is_empty() {
        warnings.clear();
        let advisory = query_nearest_running_service(
            &state.pg,
            ctx.destination.lat,
            ctx.destination.lon,
            anchor,
        )
        .await;

        match advisory {
            Some(adv) => warnings.push(format!(
                "No transit route available at this hour. \
                 Nearest stop with running service: {} (route {}, {:.0}m away, next departure in {} min). \
                 Walk there, or try again at a different time.",
                adv.stop_name, adv.route_short_name, adv.dist_m, adv.next_dep_min
            )),
            None => warnings.push(
                "No transit route available. No running TTC service within 30km of the destination at this hour. \
                 This location may require walking or a different mode of transport.".to_string(),
            ),
        }
    }

    prefer_walk(&mut final_journeys, &mut warnings);

    // ── Attach per-leg reliability and live occupancy before serializing ──
    let day_type = ctx.service_day.as_str().to_string();
    for s in final_journeys.iter_mut() {
        attach_reliability(&mut s.journey, &reliability, &day_type);
    }
    attach_occupancy(&state.pg, &mut final_journeys).await;

    // ── Slice top 3 ──
    let (recommended, alternatives) = if final_journeys.is_empty() {
        (None, vec![])
    } else {
        let mut iter = final_journeys.into_iter();
        let first = iter.next().map(scored_to_json);
        let rest: Vec<serde_json::Value> = iter.take(2).map(scored_to_json_compact).collect();
        (first, rest)
    };

    Ok(PlanResponse {
        recommended,
        alternatives,
        meta: PlanMeta {
            as_of: Utc::now(),
            data_freshness_s: (Utc::now() - live.loaded_at).num_seconds().max(0) as u64,
            graph_loaded: state.graph_loaded.load(Ordering::Relaxed),
            gates_applied: gates_applied(&preset),
            warnings,
        },
    })
}

// ────────────────────────────────────────────────────────────────────────────
// Nearest running service advisory
// ────────────────────────────────────────────────────────────────────────────
#[derive(Debug)]
struct Advisory {
    stop_name: String,
    dist_m: f64,
    route_short_name: String,
    next_dep_min: i64,
}

async fn query_nearest_running_service(
    pg: &sqlx::PgPool,
    lat: f64,
    lon: f64,
    after: DateTime<Utc>,
) -> Option<Advisory> {
    let row: Option<(String, f64, String, i32)> = sqlx::query_as(
        r#"
        WITH candidate AS (
            SELECT
                s.stop_id,
                s.stop_name,
                (6371000 * acos(
                    cos(radians($1::float8)) * cos(radians(s.stop_lat)) *
                    cos(radians(s.stop_lon) - radians($2::float8)) +
                    sin(radians($1::float8)) * sin(radians(s.stop_lat))
                ))::float8 AS dist_m
            FROM ref.stop_points s
            WHERE s.stop_lat BETWEEN $1::float8 - 0.25 AND $1::float8 + 0.25
              AND s.stop_lon BETWEEN $2::float8 - 0.35 AND $2::float8 + 0.35
        ),
        route_next AS (
            SELECT
                d.stop_id,
                r.route_short_name,
                MIN(d.departs_at) AS next_at
            FROM ref.departures d
            JOIN core.routes r ON d.route_id = r.route_id
            WHERE d.departs_at > $3::timestamptz
              AND d.departs_at < $3::timestamptz + interval '3 hours'
              AND d.boardable = true
              AND d.stop_id IN (SELECT stop_id FROM candidate)
            GROUP BY d.stop_id, r.route_short_name
        ),
        ranked AS (
            SELECT
                stop_id,
                route_short_name,
                next_at,
                ROW_NUMBER() OVER (PARTITION BY stop_id ORDER BY next_at) AS rn
            FROM route_next
        )
        SELECT
            c.stop_name,
            c.dist_m,
            r.route_short_name,
            GREATEST(1, EXTRACT(EPOCH FROM (r.next_at - $3::timestamptz))::int / 60) AS next_dep_min
        FROM candidate c
        JOIN ranked r ON r.stop_id = c.stop_id AND r.rn = 1
        WHERE c.dist_m < 30000
        ORDER BY c.dist_m
        LIMIT 1
        "#,
    )
    .bind(lat)
    .bind(lon)
    .bind(after)
    .fetch_optional(pg)
    .await
    .ok()
    .flatten();

    row.map(|(stop_name, dist_m, route_short_name, next_dep_min)| Advisory {
        stop_name,
        dist_m,
        route_short_name,
        next_dep_min: next_dep_min as i64,
    })
}

// ────────────────────────────────────────────────────────────────────────────
// Helpers
// ────────────────────────────────────────────────────────────────────────────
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
    serde_json::json!({
        "journey": s.journey,
        "score": (s.score * 10.0).round() / 10.0,
        "reasons": s.reasons,
        "departure_slip_s": s.departure_slip_s,
    })
}

fn scored_to_json_compact(mut s: crate::score::ScoredJourney) -> serde_json::Value {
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
    let arrive_at = depart_at + chrono::Duration::seconds(walk_s as i64);
    let detour = breakdown.detour_factor.unwrap_or(1.30);
    let straight = if detour > 0.0 { walk_m / detour } else { walk_m };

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
        geometry: shape.unwrap_or_default(),
    }
}

fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const R: f64 = 6_371_000.0;
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dphi = (lat2 - lat1).to_radians();
    let dlambda = (lon2 - lon1).to_radians();
    let a = (dphi / 2.0).sin().powi(2)
        + phi1.cos() * phi2.cos() * (dlambda / 2.0).sin().powi(2);
    2.0 * R * a.sqrt().asin()
}

fn is_dark_at(t: DateTime<Utc>) -> bool {
    let l = t.with_timezone(&chrono_tz::America::Toronto);
    let h = l.hour() as f64 + l.minute() as f64 / 60.0;
    let (rise, set) = match l.month() {
        1 => (7.7, 17.1), 2 => (7.2, 17.8), 3 => (7.0, 19.2),
        4 => (6.3, 19.9), 5 => (5.7, 20.5), 6 => (5.4, 21.0),
        7 => (5.7, 20.9), 8 => (6.2, 20.3), 9 => (6.8, 19.4),
        10 => (7.4, 18.2), 11 => (7.0, 16.9), _ => (7.5, 16.7),
    };
    h < rise || h > set
}

/// WalkEnv for graph routing. Darkness only matters when ROUTE_DARK_PENALTY is on.
fn route_env(weather_multiplier: f64, t: DateTime<Utc>) -> crate::graph::walk::WalkEnv {
    crate::graph::walk::WalkEnv {
        weather_multiplier,
        is_dark: ROUTE_DARK_PENALTY && is_dark_at(t),
    }
}

fn is_walk_only(s: &crate::score::ScoredJourney) -> bool {
    use crate::journey::types::ResponseLeg;
    s.journey.legs.len() == 1 && matches!(s.journey.legs[0], ResponseLeg::Walk(_))
}

fn has_transit(v: &[crate::score::ScoredJourney]) -> bool {
    v.iter().any(|s| !is_walk_only(s))
}

/// Puts the walk first when it takes 10 minutes or less, or when it is about
/// as fast as the best transit option (transit time already includes waiting).
fn prefer_walk(journeys: &mut Vec<crate::score::ScoredJourney>, warnings: &mut Vec<String>) {
    let Some(wi) = journeys.iter().position(|s| is_walk_only(s)) else { return };
    let best_transit = journeys
        .iter()
        .filter(|s| !is_walk_only(s))
        .map(|s| s.journey.total_seconds)
        .min();
    let walk_s = journeys[wi].journey.total_seconds;

    let prefer = walk_s <= 10 * 60
        || best_transit.map_or(false, |t| walk_s <= 20 * 60 && walk_s <= t + 120);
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
    let results = graph.geo_index.nearest(q.lat, q.lon, q.radius, q.limit);
    let elapsed_us = t0.elapsed().as_micros() as u64;

    let stops: Vec<serde_json::Value> = results
        .iter()
        .map(|(idx, dist)| {
            let s = &graph.stops[*idx as usize];
            serde_json::json!({
                "stop_idx":          idx,
                "stop_id":           s.stop_id,
                "stop_name":         s.name,
                "distance_m":        (*dist * 10.0).round() / 10.0,
                "lat":               s.lat,
                "lon":               s.lon,
                "wheelchair_boarding": s.wheelchair_boarding,
                "parent_station":    s.parent_station,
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
        state.ctx_loader.load_user_prefs(uid).await.unwrap_or_default()
    } else {
        crate::context::loader::UserPrefs::default()
    };

    let depart_at = q.depart_at.unwrap_or_else(Utc::now);
    let t0 = std::time::Instant::now();
    let graph = state.graph.read().await;
    let candidates = graph.geo_index.nearest(q.lat, q.lon, q.radius, q.limit);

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
            "lat": q.lat, "lon": q.lon, "radius_m": q.radius,
            "limit": q.limit, "depart_at": depart_at,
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
    };
    let t0 = std::time::Instant::now();
    let r = state
        .walk
        .walk_between((q.from_lat, q.from_lon), (q.to_lat, q.to_lon), env);
    let us = t0.elapsed().as_micros() as u64;
    Ok(Json(match r {
        None => serde_json::json!({ "found": false, "us": us }),
        Some(r) => serde_json::json!({
            "found": true,
            "us": us,
            "distance_m": r.distance_m,
            "minutes": r.minutes,
            "unreliable_m": r.unreliable_m,
            "points": r.geometry.len(),
            "coordinates": r.geometry.iter().map(|p| [p[1], p[0]]).collect::<Vec<_>>(),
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
        accessibility, max_walk,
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
        state.ctx_loader.load_user_prefs(uid).await.unwrap_or_default()
    } else {
        crate::context::loader::UserPrefs::default()
    };
    let depart_at = q.depart_at.unwrap_or_else(Utc::now);

    let graph = state.graph.read().await;

    let raw = graph.geo_index.nearest(q.lat, q.lon, q.radius, q.limit);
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

    let (candidates, acc_dropped) = accessibility::apply(candidates, &graph, &prefs);

    let mut candidates_with_walk = Vec::with_capacity(candidates.len());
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
        c.walk_estimate = Some(crate::walk::pipeline::estimate(&ctx).await);
        c.gates_passed.push("walk");
        candidates_with_walk.push(c);
    }

    let (mut final_candidates, mw_dropped) = max_walk::apply(candidates_with_walk, &prefs);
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
            "lat": q.lat, "lon": q.lon,
            "radius_m": q.radius, "limit": q.limit,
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

pub async fn build_candidates(
    graph: &crate::graph::Graph,
    walk: &crate::graph::walk::WalkGraph,
    weather: &crate::graph::weather::WeatherCache,
    prefs: &crate::context::loader::UserPrefs,
    lat: f64,
    lon: f64,
    radius: f64,
    depart_at: DateTime<Utc>,
) -> Vec<crate::gates::types::Candidate> {
    use crate::gates::{accessibility, max_walk, types::Candidate};

    let raw = graph.geo_index.nearest(lat, lon, radius, 15);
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

    let (candidates, _) = accessibility::apply(candidates, graph, prefs);

    // ── 1. Dynamic WalkEnv ──
    let weather_hour = crate::graph::weather::at(weather, lat, lon, depart_at).await;
    let weather_multiplier = weather_hour
        .map(|w| w.condition.walk_penalty(w.severity) as f64)
        .unwrap_or(1.0);
    let env = route_env(weather_multiplier, depart_at);

    // ── 2. Real OSM distances + geometry ──
    let ids: Vec<u32> = candidates
        .iter()
        .map(|c| c.stop_idx)
        .take(MAX_REAL_ROUTES)
        .collect();
    let acc = tokio::task::block_in_place(|| walk.access_routes(lat, lon, &ids, env));
    let by_stop: std::collections::HashMap<u32, crate::graph::walk::Access2> =
        acc.into_iter().map(|a| (a.stop_idx, a)).collect();

    // ── 3. Modular walk pipeline (speed, weather, correction, ...) ──
    let mut with_walk = Vec::with_capacity(candidates.len());
    for mut c in candidates {
        let stop = &graph.stops[c.stop_idx as usize];

        // base_distance multiplies raw by detour_factor, so divide it out
        // here and walk_m ends up equal to the real OSM distance.
        let (raw_m, geom) = match by_stop.get(&c.stop_idx) {
            Some(a) => (
                a.distance_m / prefs.detour_factor.max(1.0),
                Some(a.geometry.clone()),
            ),
            None => (c.raw_distance_m, None),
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

        let mut est = crate::walk::pipeline::estimate(&ctx).await;
        est.shape = geom;

        c.walk_estimate = Some(est);
        c.gates_passed.push("walk");
        with_walk.push(c);
    }

    let (candidates, _) = max_walk::apply(with_walk, prefs);
    candidates
}

pub async fn raptor(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<RaptorQuery>,
) -> Result<impl IntoResponse, ApiError> {
    check_internal_token(&state, &headers)?;

    let prefs = if let Some(uid) = q.user_id {
        state.ctx_loader.load_user_prefs(uid).await.unwrap_or_default()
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
    let live = state.live.read().await;
    let t0 = std::time::Instant::now();

    let origin_candidates = build_candidates(
        &graph,
        &state.walk,
        &state.weather,
        &prefs,
        q.origin_lat,
        q.origin_lon,
        q.radius,
        depart_at,
    )
    .await;

    let dest_candidates = build_candidates(
        &graph,
        &state.walk,
        &state.weather,
        &prefs,
        q.dest_lat,
        q.dest_lon,
        q.radius,
        depart_at,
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
                            graph.stops[leg.from_stop as usize].name.clone()
                        };
                        let to_name = if leg.to_stop == u32::MAX {
                            "destination".to_string()
                        } else {
                            graph.stops[leg.to_stop as usize].name.clone()
                        };
                        let route_info = leg.trip_idx.map(|tidx| {
                            let trip = &graph.trips[tidx as usize];
                            let route = &graph.routes[trip.route_idx as usize];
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
                serde_json::to_value(resp).expect("JourneyResponse is Serialize")
            })
            .collect()
    };

    Ok(Json(serde_json::json!({
        "query": {
            "origin": {"lat": q.origin_lat, "lon": q.origin_lon},
            "destination": {"lat": q.dest_lat, "lon": q.dest_lon},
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