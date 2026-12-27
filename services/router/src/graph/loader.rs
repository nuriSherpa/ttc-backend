use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use sqlx::{PgPool, Row};
use tracing::info;

use super::types::*;

/// Service days loaded from today onward, at startup and on every refresh.
const GRAPH_HORIZON_DAYS: i32 = 8;
/// true: also load yesterday, for trips that run past midnight.
const LOAD_YESTERDAY: bool = true;

pub struct LoadOptions {
    pub horizon_days: i32,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self { horizon_days: GRAPH_HORIZON_DAYS }
    }
}

/// Changes whenever anything the graph is built from changes.
pub async fn refresh_key<'e, E: sqlx::PgExecutor<'e>>(db: E) -> anyhow::Result<String> {
    sqlx::query_scalar(
        r#"SELECT concat_ws('|', a.snapshot_id, a.activated_at, s.network_version,
             s.router_version, ops.today(), w.status, w.finished_at,
             (SELECT string_agg(table_name || ':' || revision, ',' ORDER BY table_name)
                FROM ops.data_revision))
           FROM ops.active_snapshot a
           JOIN ops.network_snapshot s USING (snapshot_id)
           LEFT JOIN ops.walk_build w USING (snapshot_id)
           WHERE a.singleton"#,
    )
    .fetch_one(db)
    .await
    .context("reading refresh key")
}

pub async fn load(pg: &PgPool, opts: LoadOptions) -> anyhow::Result<(Graph, String)> {
    let started = Instant::now();
    info!(horizon_days = opts.horizon_days, "graph load starting");

    let mut tx = pg.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let key = refresh_key(&mut *tx).await?;

    // 1. Active snapshot: network_version stands in for the old feed_version
    let (snapshot_id, router_version, feed_version): (i64, String, String) = sqlx::query_as(
        "SELECT s.snapshot_id, s.router_version, s.network_version \
         FROM ops.active_snapshot a \
         JOIN ops.network_snapshot s USING (snapshot_id) \
         WHERE a.singleton",
    )
    .fetch_one(&mut *tx)
    .await
    .context("reading active snapshot")?;

    // 2. Stops
    let rows = sqlx::query(
        "SELECT stop_id, stop_name, stop_lat, stop_lon, wheelchair_boarding, parent_station \
         FROM ref.stop_points WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton) ORDER BY stop_id",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.stop_points")?;

    let mut stops = Vec::with_capacity(rows.len());
    let mut stop_idx_by_id: HashMap<String, u32> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let stop_id: String = row.get("stop_id");
        stop_idx_by_id.insert(stop_id.clone(), idx as u32);
        stops.push(Stop {
            id: idx as u32,
            stop_id,
            name: row.get("stop_name"),
            lat: row.get("stop_lat"),
            lon: row.get("stop_lon"),
            wheelchair_boarding: row.get("wheelchair_boarding"),
            parent_station: row.get("parent_station"),
        });
    }
    info!(count = stops.len(), "loaded stops");

    // 3. Routes
    let rows = sqlx::query(
        "SELECT route_id, short_name AS route_short_name, long_name AS route_long_name, \
                route_type, color AS route_color, text_color AS route_text_color \
         FROM ref.routes WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton) ORDER BY route_id",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.routes")?;

    let mut routes = Vec::with_capacity(rows.len());
    let mut route_idx_by_id: HashMap<String, u32> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let route_id: String = row.get("route_id");
        route_idx_by_id.insert(route_id.clone(), idx as u32);
        routes.push(Route {
            id: idx as u32,
            route_id,
            short_name: row.get("route_short_name"),
            long_name: row.get("route_long_name"),
            route_type: row.get("route_type"),
            color: row.get("route_color"),
            text_color: row.get("route_text_color"),
        });
    }
    info!(count = routes.len(), "loaded routes");

    // 4. Patterns
    let rows = sqlx::query(
        "SELECT pattern_id, route_id, direction_id, headsign, n_stops \
         FROM ref.patterns WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton) ORDER BY pattern_id",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.patterns")?;

    let mut patterns = Vec::with_capacity(rows.len());
    let mut pattern_idx_by_id: HashMap<String, u32> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let pattern_id: String = row.get("pattern_id");
        let route_id: String = row.get("route_id");
        let route_idx = *route_idx_by_id
            .get(&route_id)
            .with_context(|| format!("pattern {} references unknown route {}", pattern_id, route_id))?;
        pattern_idx_by_id.insert(pattern_id.clone(), idx as u32);
        patterns.push(Pattern {
            id: idx as u32,
            pattern_id,
            route_idx,
            direction_id: row.get("direction_id"),
            headsign: row.get("headsign"),
            n_stops: row.get::<i32, _>("n_stops") as u32,
        });
    }
    info!(count = patterns.len(), "loaded patterns");

    // 5. Trips (+ wheelchair_accessible from core.trips)
    //
    // If this query fails at startup with "column wheelchair_accessible does
    // not exist", replace the `ct.wheelchair_accessible::smallint` expression
    // with `NULL::smallint` to boot without trip-level accessibility.
    let rows = sqlx::query(
        "SELECT t.trip_id, t.route_id, t.direction_id, t.headsign, t.pattern_id, t.n_stops, \
                t.wheelchair_accessible::smallint AS wheelchair_accessible \
         FROM ref.trips t \
         WHERE t.source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton) ORDER BY t.trip_id",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.trips")?;

    let mut trips = Vec::with_capacity(rows.len());
    let mut trip_idx_by_id: HashMap<String, u32> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let trip_id: String = row.get("trip_id");
        let route_id: String = row.get("route_id");
        let pattern_id: String = row.get("pattern_id");
        let route_idx = *route_idx_by_id
            .get(&route_id)
            .with_context(|| format!("trip {} references unknown route {}", trip_id, route_id))?;
        let pattern_idx = *pattern_idx_by_id
            .get(&pattern_id)
            .with_context(|| format!("trip {} references unknown pattern {}", trip_id, pattern_id))?;
        trip_idx_by_id.insert(trip_id.clone(), idx as u32);
        trips.push(Trip {
            id: idx as u32,
            trip_id,
            route_idx,
            direction_id: row.get("direction_id"),
            headsign: row.get("headsign"),
            pattern_idx,
            n_stops: row.get::<i32, _>("n_stops") as u32,
            wheelchair_accessible: row.get("wheelchair_accessible"),
        });
    }
    info!(count = trips.len(), "loaded trips");

    // 6. Trip stops — flat Vec + per-trip ranges
    let rows = sqlx::query(
        "SELECT trip_id, stop_sequence, stop_id, departure_s, boardable \
         FROM ref.trip_stops WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton) ORDER BY trip_id, ordinal",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.trip_stops")?;

    let mut trip_stops_flat: Vec<TripStop> = Vec::with_capacity(rows.len());
    let mut trip_stops_range: Vec<(u32, u32)> = vec![(0, 0); trips.len()];
    let mut current_trip_idx: Option<u32> = None;
    let mut current_start: u32 = 0;

    for row in rows.iter() {
        let trip_id: String = row.get("trip_id");
        let stop_id: String = row.get("stop_id");
        let trip_idx = *trip_idx_by_id
            .get(&trip_id)
            .with_context(|| format!("trip_stops references unknown trip {}", trip_id))?;
        let stop_idx = *stop_idx_by_id
            .get(&stop_id)
            .with_context(|| format!("trip_stops references unknown stop {}", stop_id))?;

        if current_trip_idx != Some(trip_idx) {
            if let Some(prev) = current_trip_idx {
                let end = trip_stops_flat.len() as u32;
                trip_stops_range[prev as usize] = (current_start, end - current_start);
            }
            current_trip_idx = Some(trip_idx);
            current_start = trip_stops_flat.len() as u32;
        }

        trip_stops_flat.push(TripStop {
            stop_idx,
            stop_sequence: row.get("stop_sequence"),
            departure_s: row.get("departure_s"),
            boardable: row.get("boardable"),
        });
    }
    if let Some(prev) = current_trip_idx {
        let end = trip_stops_flat.len() as u32;
        trip_stops_range[prev as usize] = (current_start, end - current_start);
    }
    info!(count = trip_stops_flat.len(), "loaded trip stops");

    // 7. Pattern stops — flat + ranges
    //
    // NOTE: dist_m is still loaded (PatternStop requires it) but shape slicing
    // no longer uses it; stops are snapped to shapes by geometry for every agency.
    let rows = sqlx::query(
        "SELECT pattern_id, stop_id, dist_m \
         FROM ref.pattern_stops WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton) ORDER BY pattern_id, ordinal",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.pattern_stops")?;

    let mut pattern_stops_flat: Vec<PatternStop> = Vec::with_capacity(rows.len());
    let mut pattern_stops_range: Vec<(u32, u32)> = vec![(0, 0); patterns.len()];
    let mut current_pat_idx: Option<u32> = None;
    let mut current_start: u32 = 0;

    for row in rows.iter() {
        let pattern_id: String = row.get("pattern_id");
        let stop_id: String = row.get("stop_id");
        let pat_idx = *pattern_idx_by_id
            .get(&pattern_id)
            .with_context(|| format!("pattern_stops references unknown pattern {}", pattern_id))?;
        let stop_idx = *stop_idx_by_id
            .get(&stop_id)
            .with_context(|| format!("pattern_stops references unknown stop {}", stop_id))?;

        if current_pat_idx != Some(pat_idx) {
            if let Some(prev) = current_pat_idx {
                let end = pattern_stops_flat.len() as u32;
                pattern_stops_range[prev as usize] = (current_start, end - current_start);
            }
            current_pat_idx = Some(pat_idx);
            current_start = pattern_stops_flat.len() as u32;
        }

        pattern_stops_flat.push(PatternStop {
            stop_idx,
            dist_m: row.get("dist_m"),
        });
    }
    if let Some(prev) = current_pat_idx {
        let end = pattern_stops_flat.len() as u32;
        pattern_stops_range[prev as usize] = (current_start, end - current_start);
    }
    info!(count = pattern_stops_flat.len(), "loaded pattern stops");

    // ──────────────────────────────────────────────────────────────
    // 8. Departures — STREAMED (not fetch_all — 9.3M rows would OOM)
    // ──────────────────────────────────────────────────────────────
    let mut departures_flat: Vec<Departure> = Vec::with_capacity(3_000_000);
    let mut departures_range: HashMap<(u32, i32), (u32, u32)> =
        HashMap::with_capacity(500_000);

    let mut current_key: Option<(u32, i32)> = None;
    let mut current_start: u32 = 0;
    let mut processed: u64 = 0;

    let mut stream = sqlx::query(
        "SELECT trip_id, ordinal, stop_sequence, stop_id, departs_at, service_date, \
       route_id, pattern_id, boardable
        FROM ref.departures
        WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton) AND service_date BETWEEN ops.today() - $2 AND ops.today() + ($1 - 1)
        ORDER BY stop_id, service_date, departs_at",
    )
    .bind(opts.horizon_days)
    .bind(i32::from(LOAD_YESTERDAY))
    .fetch(&mut *tx);

    while let Some(row) = stream.try_next().await.context("streaming ref.departures")? {
        let trip_id: String = row.get("trip_id");
        let stop_id: String = row.get("stop_id");
        let route_id: String = row.get("route_id");
        let pattern_id: Option<String> = row.get("pattern_id");

        let trip_idx = *trip_idx_by_id
            .get(&trip_id)
            .with_context(|| format!("departures references unknown trip {}", trip_id))?;
        let stop_idx = *stop_idx_by_id
            .get(&stop_id)
            .with_context(|| format!("departures references unknown stop {}", stop_id))?;
        let route_idx = *route_idx_by_id
            .get(&route_id)
            .with_context(|| format!("departures references unknown route {}", route_id))?;
        let pattern_idx = pattern_id
            .as_ref()
            .and_then(|p| pattern_idx_by_id.get(p).copied())
            .unwrap_or(u32::MAX);

        let departs_at: DateTime<Utc> = row.get("departs_at");
        let service_date: chrono::NaiveDate = row.get("service_date");
        let key = (stop_idx, days_from_epoch(service_date));

        if current_key != Some(key) {
            if let Some(prev) = current_key {
                let end = departures_flat.len() as u32;
                departures_range.insert(prev, (current_start, end - current_start));
            }
            current_key = Some(key);
            current_start = departures_flat.len() as u32;
        }

        departures_flat.push(Departure {
            trip_idx,
            ordinal: row.get("ordinal"),
            stop_sequence: row.get("stop_sequence"),
            stop_idx,
            departs_at,
            route_idx,
            pattern_idx,
            boardable: row.get("boardable"),
        });

        processed += 1;
        if processed % 1_000_000 == 0 {
            info!(processed, "departures streaming");
        }
    }
    drop(stream);
    if let Some(prev) = current_key {
        let end = departures_flat.len() as u32;
        departures_range.insert(prev, (current_start, end - current_start));
    }

    departures_flat.shrink_to_fit();
    departures_range.shrink_to_fit();
    let lines = crate::raptor::scan::Lines::build(
        stops.len(),
        &departures_flat,
        &departures_range,
        &trip_stops_flat,
        &trip_stops_range,
    );

    let index_started = Instant::now();
    let pattern_index =
        super::pattern_index::PatternIndex::build(&departures_flat, &departures_range);
    info!(elapsed_ms = index_started.elapsed().as_millis() as u64, "built pattern index");

    info!(
        count = departures_flat.len(),
        buckets = departures_range.len(),
        "loaded departures"
    );

    // 9. Station nodes
    let rows = sqlx::query(
        "SELECT stop_id, station_id, stop_name, location_type, \
                stop_lat, stop_lon, wheelchair_boarding \
         FROM ref.station_nodes WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton) ORDER BY stop_id",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.station_nodes")?;

    let mut station_nodes = Vec::with_capacity(rows.len());
    let mut station_idx_by_id: HashMap<String, u32> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let stop_id: String = row.get("stop_id");
        station_idx_by_id.insert(stop_id.clone(), idx as u32);
        station_nodes.push(StationNode {
            id: idx as u32,
            stop_id,
            station_id: row.get("station_id"),
            name: row.get("stop_name"),
            location_type: row.get("location_type"),
            lat: row.get("stop_lat"),
            lon: row.get("stop_lon"),
            wheelchair_boarding: row.get("wheelchair_boarding"),
        });
    }
    info!(count = station_nodes.len(), "loaded station nodes");

    // ──────────────────────────────────────────────────────────────
    // 9b. GTFS says wheelchair_boarding 0/NULL on a platform means
    //     "inherit from the parent station". Resolve that here so the
    //     accessibility checks see the real value.
    // ──────────────────────────────────────────────────────────────
    {
        let inherited: HashMap<&str, i16> = station_nodes
            .iter()
            .filter_map(|n| {
                n.wheelchair_boarding
                    .filter(|&w| w != 0)
                    .map(|w| (n.stop_id.as_str(), w))
            })
            .collect();

        let mut resolved = 0usize;
        for s in stops.iter_mut() {
            if matches!(s.wheelchair_boarding, None | Some(0)) {
                if let Some(&w) = s
                    .parent_station
                    .as_deref()
                    .and_then(|p| inherited.get(p))
                {
                    s.wheelchair_boarding = Some(w);
                    resolved += 1;
                }
            }
        }
        info!(resolved, "wheelchair_boarding inherited from parent stations");
    }

    // 10. Pathway edges
    let rows = sqlx::query(
        "SELECT from_id, to_id, mode, traversal_s, length_m, stair_count \
         FROM ref.pathway_edges WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton)",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.pathway_edges")?;

    let mut pathway_edges = Vec::with_capacity(rows.len());
    let mut pathway_edges_by_from: HashMap<u32, Vec<u32>> = HashMap::new();

    for row in rows.iter() {
        let from_id: String = row.get("from_id");
        let to_id: String = row.get("to_id");

        let from_idx = station_idx_by_id
            .get(&from_id)
            .copied()
            .or_else(|| stop_idx_by_id.get(&from_id).copied());
        let to_idx = station_idx_by_id
            .get(&to_id)
            .copied()
            .or_else(|| stop_idx_by_id.get(&to_id).copied());

        let (Some(from_idx), Some(to_idx)) = (from_idx, to_idx) else {
            continue;
        };

        let edge_idx = pathway_edges.len() as u32;
        pathway_edges.push(PathwayEdge {
            from_idx,
            to_idx,
            mode: row.get("mode"),
            traversal_s: row.get("traversal_s"),
            length_m: row.get("length_m"),
            stair_count: row.get("stair_count"),
        });
        pathway_edges_by_from.entry(from_idx).or_default().push(edge_idx);
    }
    info!(count = pathway_edges.len(), "loaded pathway edges");

    // ──────────────────────────────────────────────────────────────
    // 11 + 12. ref.walk_pairs — fetched ONCE, used for both the
    //          RAPTOR footpaths (gated on ops.walk_build.status)
    //          and the response walk shapes/metadata.
    // ──────────────────────────────────────────────────────────────
    let walk_status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM ops.walk_build WHERE snapshot_id = $1",
    ).bind(snapshot_id).fetch_optional(&mut *tx).await.context("fetching ops.walk_build status")?;

    let walk_rows = sqlx::query(
        r#"WITH act AS (
  SELECT stop_id FROM ref.stop_points WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton)),
lk AS (
  SELECT from_stop_id, to_stop_id, seconds::float8 AS seconds, coalesce(distance_m, 0)::float8 AS distance_m, geometry FROM ref.station_exit_links WHERE router_version = $1),
p AS (
  SELECT coalesce(a.from_stop_id, w.from_stop_id) AS from_stop_id, coalesce(b.to_stop_id, w.to_stop_id) AS to_stop_id,
         (w.seconds + coalesce(a.seconds, 0) + coalesce(b.seconds, 0))::float8 AS seconds,
         (w.distance_m + coalesce(a.distance_m, 0) + coalesce(b.distance_m, 0))::float8 AS distance_m,
         w.unreliable_pct::float8 AS unreliable_pct, w.flags,
         CASE WHEN w.geometry IS NULL THEN NULL ELSE coalesce(a.geometry, '[]'::jsonb) || w.geometry || coalesce(b.geometry, '[]'::jsonb) END AS geometry
    FROM ref.walk_pairs w
    LEFT JOIN (SELECT lk.* FROM lk JOIN ref.station_exits e ON e.exit_id = lk.to_stop_id) a ON a.to_stop_id = w.from_stop_id
    LEFT JOIN (SELECT lk.* FROM lk JOIN ref.station_exits e ON e.exit_id = lk.from_stop_id) b ON b.from_stop_id = w.to_stop_id
   WHERE w.router_version = $1
  UNION ALL
  SELECT from_stop_id, to_stop_id, seconds, distance_m, 0::float8, ARRAY['walk_v33']::text[], geometry FROM lk)
SELECT DISTINCT ON (from_stop_id, to_stop_id) * FROM p
 WHERE from_stop_id <> to_stop_id AND from_stop_id IN (SELECT stop_id FROM act) AND to_stop_id IN (SELECT stop_id FROM act)
 ORDER BY from_stop_id, to_stop_id, seconds"#,
    ).bind(&router_version).fetch_all(&mut *tx).await.context("loading ref.walk_pairs")?;


    let mut footpaths: Vec<super::transfer_table::PrecomputedFootpath> =
        if walk_status.as_deref() == Some("ok") {
            walk_rows
                .iter()
                .map(|row| super::transfer_table::PrecomputedFootpath {
                    from_stop_id: row.get("from_stop_id"),
                    to_stop_id: row.get("to_stop_id"),
                    seconds: row.get::<f64, _>("seconds").ceil() as u32,
                    distance_m: row.get::<f64, _>("distance_m") as f32,
                    unreliable_pct: row.get::<f64, _>("unreliable_pct") as f32,
                })
                .collect()
        } else {
            tracing::warn!(
                feed_version = %feed_version,
                status = ?walk_status,
                "walk_build not ok — RAPTOR will have station-only transfers"
            );
            Vec::new()
        };

    let mut walk_shapes: HashMap<(String, String), Arc<Vec<[f64; 2]>>> =
        HashMap::with_capacity(walk_rows.len());
    let mut walk_meta: HashMap<(String, String), WalkMeta> =
        HashMap::with_capacity(walk_rows.len());

    for row in &walk_rows {
        let from: String = row.get("from_stop_id");
        let to: String = row.get("to_stop_id");
        let key = (from, to);

        walk_meta.insert(
            key.clone(),
            WalkMeta {
                distance_m: row.get::<f64, _>("distance_m") as f32,
                unreliable_pct: row.get::<f64, _>("unreliable_pct") as f32,
                flags: row.get::<Vec<String>, _>("flags"),
            },
        );

        let geom: Option<serde_json::Value> = row.get("geometry");
        if let Some(geom) = geom {
            if let Ok(pts) = serde_json::from_value::<Vec<[f64; 2]>>(geom) {
                if pts.len() >= 2 {
                    walk_shapes.insert(key, Arc::new(pts));
                }
            }
        }
    }
    drop(walk_rows);

    // The previous walker could bridge disconnected components. A stored
    // distance or even a shape alone does not establish v33 provenance.
    let previous = footpaths.len();
    footpaths.retain(|entry| {
        let key = (entry.from_stop_id.clone(), entry.to_stop_id.clone());
        walk_shapes.contains_key(&key)
            && walk_meta.get(&key).is_some_and(|m| m.flags.iter().any(|f| f == "walk_v33"))
    });
    for m in walk_meta.values_mut() {
        m.flags.retain(|f| f != "walk_v33");
    }
    info!(
        count = footpaths.len(),
        skipped_without_v33_shape = previous - footpaths.len(),
        walk_status = ?walk_status,
        "loaded precomputed footpaths"
    );

    info!(
        meta = walk_meta.len(),
        shapes = walk_shapes.len(),
        "loaded walk shapes"
    );

    // ──────────────────────────────────────────────────────────────
    // 13. Pattern shapes (transit polylines per pattern_id)
    //
    // Agency-agnostic: any feed-supplied distance (3rd value) is IGNORED
    // and cumulative meters are recomputed from the geometry. Works the
    // same for TTC, GO (NULL distances) or any future feed.
    // ──────────────────────────────────────────────────────────────
    let shape_rows = sqlx::query(
        "SELECT pattern_id, pts FROM ref.pattern_shapes WHERE source IN (SELECT m.source FROM ops.network_member m JOIN ops.active_snapshot a ON a.snapshot_id = m.snapshot_id WHERE a.singleton)",
    )
    .fetch_all(&mut *tx)
    .await
    .context("loading ref.pattern_shapes")?;
    tx.commit().await?;

    let mut pattern_shapes: HashMap<String, Arc<Vec<[f64; 3]>>> =
        HashMap::with_capacity(shape_rows.len());
    let mut bad_shapes = 0usize;

    for row in shape_rows {
        let pid: String = row.get("pattern_id");
        let pts_json: serde_json::Value = row.get("pts");

        // Tolerant parse: [[lat, lon, dist_or_null], ...]
        let Ok(raw) = serde_json::from_value::<Vec<Vec<Option<f64>>>>(pts_json) else {
            bad_shapes += 1;
            continue;
        };

        let mut pts: Vec<[f64; 3]> = Vec::with_capacity(raw.len());
        let mut cum = 0.0f64;
        for p in &raw {
            let (Some(Some(lat)), Some(Some(lon))) = (p.first(), p.get(1)) else {
                continue; // skip malformed vertex
            };
            if let Some(prev) = pts.last() {
                cum += haversine_m(prev[0], prev[1], *lat, *lon);
            }
            pts.push([*lat, *lon, cum]);
        }

        if pts.len() < 2 {
            bad_shapes += 1;
            continue;
        }
        pattern_shapes.insert(pid, Arc::new(pts));
    }

    info!(count = pattern_shapes.len(), bad_shapes, "loaded pattern shapes");

    // ──────────────────────────────────────────────────────────────
    // 14. Pre-compute (start, end) shape vertex indices per pattern stop
    //
    // One algorithm for every agency: monotone snap of the ordered stops
    // onto the shape (minimum total squared distance, indices non-decreasing).
    // ──────────────────────────────────────────────────────────────
    let mut pattern_shape_positions: Vec<(u32, u32)> =
        vec![(0, 0); pattern_stops_flat.len()];

    let mut snapped_patterns = 0usize;
    let mut degenerate_stops = 0usize;

    for (pat_idx, pattern) in patterns.iter().enumerate() {
        let Some(shape) = pattern_shapes.get(&pattern.pattern_id) else {
            continue;
        };
        let (base, len) = pattern_stops_range[pat_idx];
        if len == 0 {
            continue;
        }

        let stop_coords: Vec<(f64, f64)> = (0..len)
            .map(|i| {
                let ps = &pattern_stops_flat[(base + i) as usize];
                let s = &stops[ps.stop_idx as usize];
                (s.lat, s.lon)
            })
            .collect();

        let idxs = snap_stops_monotone(shape, &stop_coords);

        for i in 0..len as usize {
            let start = idxs[i] as u32;
            let end = if i + 1 < idxs.len() {
                idxs[i + 1] as u32
            } else {
                (shape.len() - 1) as u32
            };
            if end <= start {
                degenerate_stops += 1;
            }
            pattern_shape_positions[(base as usize) + i] = (start, end);
        }
        snapped_patterns += 1;
    }

    info!(
        positions = pattern_shape_positions.len(),
        snapped_patterns,
        degenerate_stops,
        "pattern shape positions computed"
    );

    let duration = started.elapsed();

    let geo_index = super::geo::GeoIndex::build(&stops);
    let cell_count = geo_index.cell_count();

    // Build transfer table (station Dijkstra + precomputed footpaths)
    let transfer_table = super::transfer_table::build(
        &stops,
        &stop_idx_by_id,
        &station_nodes,
        &station_idx_by_id,
        &pathway_edges,
        &geo_index,
        &footpaths,
    );
    let transfer_edges = transfer_table.total_edges();
    info!(edges = transfer_edges, "transfer table built");

    let graph = Graph {
        stops,
        stop_idx_by_id,
        routes,
        route_idx_by_id,
        trips,
        trip_idx_by_id,
        trip_stops_flat,
        trip_stops_range,
        departures_flat,
        departures_range,
        pattern_index,
        lines,
        patterns,
        pattern_idx_by_id,
        pattern_stops_flat,
        pattern_stops_range,
        station_nodes,
        station_idx_by_id,
        pathway_edges,
        pathway_edges_by_from,
        feed_version,
        loaded_at: Utc::now(),
        load_duration_ms: duration.as_millis() as u64,
        horizon_days: opts.horizon_days,
        geo_index,
        transfer_table,
        walk_shapes,
        walk_meta,
        pattern_shapes,
        pattern_shape_positions,
    };

    info!(cells = cell_count, "geo index built");

    info!(
        duration_ms = graph.load_duration_ms,
        stops = graph.stops.len(),
        departures = graph.departures_flat.len(),
        "graph load complete"
    );

    Ok((graph, key))
}

// ──────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────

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

/// Assign each ordered stop a shape vertex index so indices are
/// non-decreasing and total squared distance (stop -> vertex) is minimal.
/// O(stops * shape_len) time and memory; fine for transit-sized inputs.
fn snap_stops_monotone(shape: &[[f64; 3]], stops: &[(f64, f64)]) -> Vec<usize> {
    let n = shape.len();
    let m = stops.len();
    if n == 0 || m == 0 {
        return vec![0; m];
    }

    // Local equirectangular metric in meters (accurate at city scale).
    let cos_lat = stops[0].0.to_radians().cos();
    let d2 = |s: (f64, f64), p: &[f64; 3]| -> f64 {
        let dy = (p[0] - s.0) * 111_320.0;
        let dx = (p[1] - s.1) * 111_320.0 * cos_lat;
        dx * dx + dy * dy
    };

    // parent[i*n + j] = best vertex k <= j for stop i-1, given stop i sits at j
    let mut parent = vec![0u32; n * m];
    let mut prev_cost: Vec<f64> = shape.iter().map(|p| d2(stops[0], p)).collect();
    let mut cur_cost = vec![0.0f64; n];

    for i in 1..m {
        let mut best = f64::MAX;
        let mut best_k = 0usize;
        for j in 0..n {
            if prev_cost[j] < best {
                best = prev_cost[j];
                best_k = j;
            }
            cur_cost[j] = best + d2(stops[i], &shape[j]);
            parent[i * n + j] = best_k as u32;
        }
        std::mem::swap(&mut prev_cost, &mut cur_cost);
    }

    // Backtrack from the cheapest final vertex.
    let mut j = prev_cost
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(j, _)| j)
        .unwrap_or(0);

    let mut out = vec![0usize; m];
    out[m - 1] = j;
    for i in (1..m).rev() {
        j = parent[i * n + j] as usize;
        out[i - 1] = j;
    }
    out
}