//! Per-agency static data packs: gzipped JSON the app downloads once and
//! keeps. The version is a fingerprint of the content, so it only changes
//! when the agency's data changes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use flate2::{write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::PgPool;
use tokio::sync::RwLock;
use tracing::info;

use crate::graph::Graph;
use crate::http::errors::ApiError;
use crate::http::handlers::PlanResponse;
use crate::http::middleware::check_internal_token;
use crate::AppState;

/// false: no packs are built and /packs/check returns an empty list.
const BUILD_PACKS: bool = true;

/// false: /plan always returns every shape.
const SLIM_PLAN: bool = true;

/// An agency is "nearby" if it has a stop this close to the user.
const NEARBY_M: f64 = 1500.0;

/// Bump when the JSON layout changes.
const FORMAT: u32 = 1;

pub type SharedPacks = Arc<RwLock<Arc<PackStore>>>;

#[derive(Default)]
pub struct PackStore {
    packs: BTreeMap<String, Pack>,
}

struct Pack {
    version: String,
    gz: Bytes,
    stops: Vec<(f64, f64)>,
    routes: HashSet<String>,
    walks: HashSet<(String, String)>,
}

#[derive(Serialize)]
struct PackFile<'a> {
    format: u32,
    agency: &'a str,
    stops: Vec<PackStop<'a>>,
    routes: Vec<PackRoute<'a>>,
    patterns: Vec<PackPattern<'a>>,
    walks: Vec<PackWalk<'a>>,
}

#[derive(Serialize)]
struct PackStop<'a> {
    stop_id: &'a str,
    name: &'a str,
    lat: f64,
    lon: f64,
    wheelchair_boarding: Option<i16>,
    parent_station: Option<&'a str>,
}

#[derive(Serialize)]
struct PackRoute<'a> {
    route_id: &'a str,
    short_name: Option<&'a str>,
    long_name: Option<&'a str>,
    route_type: i16,
    color: Option<&'a str>,
    text_color: Option<&'a str>,
}

#[derive(Serialize)]
struct PackPattern<'a> {
    pattern_id: &'a str,
    route_id: &'a str,
    direction_id: Option<i16>,
    headsign: Option<&'a str>,
    stop_ids: Vec<&'a str>,
    /// Index into `shape` for each entry of `stop_ids`.
    shape_pos: Vec<u32>,
    shape: Vec<[f64; 2]>,
}

#[derive(Serialize)]
struct PackWalk<'a> {
    from_stop_id: &'a str,
    to_stop_id: &'a str,
    distance_m: Option<f32>,
    shape: Vec<[f64; 2]>,
}

/// Five decimals is about 1 m.
fn round5(v: f64) -> f64 {
    (v * 1e5).round() / 1e5
}

/// FNV-1a: small, and gives the same value on every build.
fn fingerprint(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub async fn build(pg: &PgPool, graph: &Graph) -> anyhow::Result<PackStore> {
    if !BUILD_PACKS {
        return Ok(PackStore::default());
    }
    let stop_source: HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>("SELECT stop_id, source FROM ref.stop_points")
            .fetch_all(pg)
            .await?
            .into_iter()
            .filter(|(id, _)| graph.stop_idx_by_id.contains_key(id))
            .collect();
    let route_source: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT route_id, source FROM ref.routes WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton)",
    )
    .fetch_all(pg)
    .await?
    .into_iter()
    .collect();

    // Compression is CPU work: keep it off the async workers.
    tokio::task::block_in_place(|| assemble(graph, &stop_source, &route_source))
}

fn assemble(
    graph: &Graph,
    stop_source: &HashMap<String, String>,
    route_source: &HashMap<String, String>,
) -> anyhow::Result<PackStore> {
    let started = Instant::now();
    let mut files: BTreeMap<&str, PackFile> = BTreeMap::new();
    for agency in stop_source.values().chain(route_source.values()) {
        files.entry(agency).or_insert_with(|| PackFile {
            format: FORMAT,
            agency,
            stops: vec![],
            routes: vec![],
            patterns: vec![],
            walks: vec![],
        });
    }

    for s in &graph.stops {
        let Some(agency) = stop_source.get(&s.stop_id) else { continue };
        if let Some(f) = files.get_mut(agency.as_str()) {
            f.stops.push(PackStop {
                stop_id: &s.stop_id,
                name: &s.name,
                lat: s.lat,
                lon: s.lon,
                wheelchair_boarding: s.wheelchair_boarding,
                parent_station: s.parent_station.as_deref(),
            });
        }
    }

    for r in &graph.routes {
        let Some(agency) = route_source.get(&r.route_id) else { continue };
        if let Some(f) = files.get_mut(agency.as_str()) {
            f.routes.push(PackRoute {
                route_id: &r.route_id,
                short_name: r.short_name.as_deref(),
                long_name: r.long_name.as_deref(),
                route_type: r.route_type,
                color: r.color.as_deref(),
                text_color: r.text_color.as_deref(),
            });
        }
    }

    for (i, p) in graph.patterns.iter().enumerate() {
        let route_id = &graph.routes[p.route_idx as usize].route_id;
        let Some(agency) = route_source.get(route_id) else { continue };
        let Some(f) = files.get_mut(agency.as_str()) else { continue };
        let (base, len) = graph.pattern_stops_range[i];
        let range = base as usize..(base + len) as usize;
        let shape = graph.pattern_shapes.get(&p.pattern_id);
        f.patterns.push(PackPattern {
            pattern_id: &p.pattern_id,
            route_id,
            direction_id: p.direction_id,
            headsign: p.headsign.as_deref(),
            stop_ids: graph.pattern_stops_flat[range.clone()]
                .iter()
                .map(|ps| graph.stops[ps.stop_idx as usize].stop_id.as_str())
                .collect(),
            shape_pos: if shape.is_some() {
                graph.pattern_shape_positions[range].iter().map(|x| x.0).collect()
            } else {
                vec![]
            },
            shape: shape.map_or_else(Vec::new, |pts| {
                pts.iter().map(|q| [round5(q[0]), round5(q[1])]).collect()
            }),
        });
    }

    // A walk between two agencies goes into both packs.
    let mut walks: Vec<_> = graph.walk_shapes.iter().collect();
    walks.sort_unstable_by(|a, b| a.0.cmp(b.0));
    for (key, pts) in walks {
        let (from, to) = key;
        let a = stop_source.get(from);
        let b = stop_source.get(to).filter(|b| Some(*b) != a);
        for agency in a.into_iter().chain(b) {
            if let Some(f) = files.get_mut(agency.as_str()) {
                f.walks.push(PackWalk {
                    from_stop_id: from,
                    to_stop_id: to,
                    distance_m: graph.walk_meta.get(key).map(|m| m.distance_m),
                    shape: pts.iter().map(|q| [round5(q[0]), round5(q[1])]).collect(),
                });
            }
        }
    }

    let mut packs = BTreeMap::new();
    for (agency, file) in files {
        let json = serde_json::to_vec(&file)?;
        let version = fingerprint(&json);
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&json)?;
        let gz = Bytes::from(enc.finish()?);
        info!(
            agency,
            version = %version,
            json_bytes = json.len(),
            gz_bytes = gz.len(),
            "pack built"
        );
        packs.insert(
            agency.to_string(),
            Pack {
                version,
                gz,
                stops: file.stops.iter().map(|s| (s.lat, s.lon)).collect(),
                routes: file.routes.iter().map(|r| r.route_id.to_string()).collect(),
                walks: file
                    .walks
                    .iter()
                    .map(|w| (w.from_stop_id.to_string(), w.to_stop_id.to_string()))
                    .collect(),
            },
        );
    }
    info!(ms = started.elapsed().as_millis() as u64, "packs built");
    Ok(PackStore { packs })
}

fn field<'a>(leg: &'a Map<String, Value>, key: &str, name: &str) -> Option<&'a str> {
    leg.get(key)?.get(name)?.as_str()
}

/// The pattern id, if the app can cut this leg's shape out of a current pack.
/// Mirrors the conditions in journey::assemble::slice_transit_shape.
fn rebuildable_pattern(graph: &Graph, current: &[&Pack], leg: &Map<String, Value>) -> Option<String> {
    let route_id = field(leg, "route", "route_id")?;
    if !current.iter().any(|p| p.routes.contains(route_id)) {
        return None;
    }
    let trip = *graph.trip_idx_by_id.get(leg.get("trip_id")?.as_str()?)?;
    let pat = graph.trips[trip as usize].pattern_idx as usize;
    let pattern = graph.patterns.get(pat)?;
    graph.pattern_shapes.get(&pattern.pattern_id)?;
    let from = *graph.stop_idx_by_id.get(field(leg, "from_stop", "stop_id")?)?;
    let to = *graph.stop_idx_by_id.get(field(leg, "to_stop", "stop_id")?)?;
    let (base, len) = graph.pattern_stops_range[pat];
    let (mut a, mut b) = (None, None);
    for i in base..base + len {
        let stop = graph.pattern_stops_flat[i as usize].stop_idx;
        if stop == from {
            a = Some(i as usize);
        }
        if stop == to {
            b = Some(i as usize);
            break;
        }
    }
    let (a, b) = (a?, b?);
    (a < b && graph.pattern_shape_positions[b].0 > graph.pattern_shape_positions[a].0)
        .then(|| pattern.pattern_id.clone())
}

/// True only for a stored transfer walk that a current pack contains.
fn walk_is_stored(graph: &Graph, current: &[&Pack], leg: &Map<String, Value>) -> bool {
    let (Some(from), Some(to)) = (field(leg, "from", "stop_id"), field(leg, "to", "stop_id")) else {
        return false;
    };
    let key = (from.to_string(), to.to_string());
    if !current.iter().any(|p| p.walks.contains(&key)) {
        return false;
    }
    let sent = leg
        .get("shape")
        .and_then(|v| serde_json::from_value::<Vec<[f64; 2]>>(v.clone()).ok());
    matches!((sent, graph.walk_shapes.get(&key)), (Some(s), Some(w)) if s == **w)
}

/// Remove shapes the app can rebuild from the packs listed in `have`.
pub async fn slim(state: &AppState, have: &HashMap<String, String>, plan: &mut PlanResponse) {
    if !SLIM_PLAN || have.is_empty() {
        return;
    }
    let graph = state.graph.read().await;
    let store = state.packs.read().await.clone();
    let current: Vec<&Pack> = have
        .iter()
        .filter_map(|(agency, v)| store.packs.get(agency).filter(|p| p.version == *v))
        .collect();
    if current.is_empty() {
        return;
    }
    for option in plan.recommended.iter_mut().chain(plan.alternatives.iter_mut()) {
        let Some(journey) = option.get_mut("journey").and_then(Value::as_object_mut) else {
            continue;
        };
        // Repeats every leg shape, and the app draws from the legs.
        journey.remove("geometry");
        let Some(legs) = journey.get_mut("legs").and_then(Value::as_array_mut) else {
            continue;
        };
        for leg in legs.iter_mut().filter_map(Value::as_object_mut) {
            if !leg.contains_key("shape") {
                continue;
            }
            match leg.get("kind").and_then(Value::as_str) {
                Some("transit") => {
                    if let Some(id) = rebuildable_pattern(&graph, &current, leg) {
                        leg.remove("shape");
                        leg.insert("pattern_id".into(), id.into());
                    }
                }
                Some("walk") => {
                    if walk_is_stored(&graph, &current, leg) {
                        leg.remove("shape");
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Deserialize)]
pub struct CheckRequest {
    lat: Option<f64>,
    lon: Option<f64>,
    /// agency -> version already stored on the device
    #[serde(default)]
    have: HashMap<String, String>,
}

/// Short-range distance, accurate enough to pick a nearby agency.
fn meters(a: (f64, f64), b: (f64, f64)) -> f64 {
    let x = (b.1 - a.1).to_radians() * a.0.to_radians().cos();
    let y = (b.0 - a.0).to_radians();
    x.hypot(y) * 6_371_000.0
}

pub async fn check(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CheckRequest>,
) -> Result<impl IntoResponse, ApiError> {
    check_internal_token(&state, &headers)?;
    let store = state.packs.read().await.clone();

    let distances: Vec<Option<f64>> = store
        .packs
        .values()
        .map(|p| {
            let here = (req.lat?, req.lon?);
            p.stops.iter().map(|s| meters(here, *s)).min_by(f64::total_cmp)
        })
        .collect();
    let closest = distances.iter().flatten().copied().min_by(f64::total_cmp);

    let packs: Vec<_> = store
        .packs
        .iter()
        .zip(&distances)
        .map(|((agency, p), d)| {
            let status = match req.have.get(agency) {
                None => "missing",
                Some(v) if *v == p.version => "current",
                Some(_) => "outdated",
            };
            // Outside every agency's area, the closest one counts as nearby.
            let nearby = d.is_some_and(|d| d <= NEARBY_M || Some(d) == closest);
            serde_json::json!({
                "agency": agency,
                "version": p.version,
                "bytes": p.gz.len(),
                "url": format!("/packs/{agency}/{}", p.version),
                "nearby": nearby,
                "status": status,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({ "packs": packs })))
}

pub async fn download(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((agency, version)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    check_internal_token(&state, &headers)?;
    let store = state.packs.read().await.clone();
    let Some(p) = store.packs.get(&agency).filter(|p| p.version == version) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CONTENT_ENCODING, "gzip"),
            (header::CACHE_CONTROL, "private, max-age=31536000, immutable"),
        ],
        p.gz.clone(),
    )
        .into_response())
}
