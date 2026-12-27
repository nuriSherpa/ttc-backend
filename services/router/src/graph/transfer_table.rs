use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::graph::geo::GeoIndex;
use crate::graph::types::{PathwayEdge, StationNode, Stop};
use crate::context::loader::UserPrefs;

/// The pace `ref.walk_pairs.seconds` was computed at by the walker.
/// Verified in the walk precompute pipeline: `avg_mps ≈ 1.35`.
const WALKER_SPEED_MPS: f64 = 1.35;

/// GTFS pathway modes.
const MODE_STAIRS: i16 = 2;
const MODE_ESCALATOR: i16 = 4;

#[derive(Debug, Clone)]
pub struct TransferEntry {
    pub to: u32,
    /// Pre-computed at generic 1.40 m/s (station transfers) or
    /// WALKER_SPEED_MPS (precomputed footpaths). No weather applied here.
    pub base_seconds: u32,
    /// Actual walking meters. Zero for station transfers (pathway graph
    /// captures real stairs/elevators, not straight-line distance).
    /// Real OSM path distance for precomputed footpaths.
    pub base_m: f32,
    /// True = pathway-graph-derived (in-station). False = precomputed footpath.
    pub is_station: bool,
    /// Reliability penalty 0–100. Set for precomputed footpaths;
    /// 0.0 for station transfers (pathways.txt already encodes real cost).
    pub unreliable_pct: f32,
    /// Fastest in-station path that uses no stairs (mode 2 / stair_count > 0).
    /// None = every path needs stairs. Used when `avoid_stairs` is set.
    pub no_stairs_seconds: Option<u32>,
    /// Fastest in-station path with no stairs AND no escalators.
    /// None = no such path. Used when `wheelchair_mode` is set.
    pub step_free_seconds: Option<u32>,
}

/// One row from ref.walk_pairs. `distance_m` is real OSM path length,
/// not straight-line. Populated by walk_router.py.
#[derive(Debug, Clone)]
pub struct PrecomputedFootpath {
    pub from_stop_id: String,
    pub to_stop_id: String,
    pub seconds: u32,
    pub distance_m: f32,
    pub unreliable_pct: f32,
}

#[derive(Debug, Default)]
pub struct TransferTable {
    /// Indexed by from_stop_idx. Each entry is one transfer edge.
    pub from: Vec<Vec<TransferEntry>>,
}

impl TransferTable {
    pub fn total_edges(&self) -> usize {
        self.from.iter().map(|v| v.len()).sum()
    }
}

/// Pathway edge in station_node space, with the flags the three searches need.
struct Adj {
    to: u32,
    w: u32,
    no_stairs: bool,
    step_free: bool,
}

/// Dijkstra over the pathway graph using only edges accepted by `ok`.
fn shortest(
    adj: &HashMap<u32, Vec<Adj>>,
    from: u32,
    ok: impl Fn(&Adj) -> bool,
) -> HashMap<u32, u32> {
    let mut dist: HashMap<u32, u32> = HashMap::new();
    let mut heap: BinaryHeap<Reverse<(u32, u32)>> = BinaryHeap::new();
    dist.insert(from, 0);
    heap.push(Reverse((0, from)));

    while let Some(Reverse((d, node))) = heap.pop() {
        if dist.get(&node).map_or(false, |&x| d > x) {
            continue;
        }
        if let Some(neighbors) = adj.get(&node) {
            for e in neighbors.iter().filter(|e| ok(*e)) {
                let nd = d + e.w;
                if dist.get(&e.to).map_or(true, |&x| nd < x) {
                    dist.insert(e.to, nd);
                    heap.push(Reverse((nd, e.to)));
                }
            }
        }
    }
    dist
}

pub fn build(
    stops: &[Stop],
    stop_idx_by_id: &HashMap<String, u32>,
    station_nodes: &[StationNode],
    station_idx_by_id: &HashMap<String, u32>,
    pathway_edges: &[PathwayEdge],
    _geo_index: &GeoIndex,
    footpaths: &[PrecomputedFootpath],
) -> TransferTable {
    let n_stops = stops.len();
    let mut from: Vec<Vec<TransferEntry>> = vec![Vec::new(); n_stops];

    // ──────────────────────────────────────────────────────────────
    // Step 1 — map station_node_idx → stop_idx where they overlap
    // ──────────────────────────────────────────────────────────────
    let mut node_to_stop: HashMap<u32, u32> = HashMap::new();
    for sn in station_nodes {
        if let Some(&stop_idx) = stop_idx_by_id.get(&sn.stop_id) {
            node_to_stop.insert(sn.id, stop_idx);
        }
    }

    // ──────────────────────────────────────────────────────────────
    // Step 2 — build adjacency in station_node space.
    // Keeps the pathway mode / stair count so we can compute stairs-free
    // and step-free times, not just the fastest time.
    // ──────────────────────────────────────────────────────────────
    let mut adjacency: HashMap<u32, Vec<Adj>> = HashMap::new();
    for e in pathway_edges {
        let no_stairs = e.mode != MODE_STAIRS && e.stair_count.unwrap_or(0) == 0;
        adjacency.entry(e.from_idx).or_default().push(Adj {
            to: e.to_idx,
            w: e.traversal_s.unwrap_or(60).max(1) as u32,
            no_stairs,
            step_free: no_stairs && e.mode != MODE_ESCALATOR,
        });
    }

    // ──────────────────────────────────────────────────────────────
    // Step 3 — group stops by parent_station
    // ──────────────────────────────────────────────────────────────
    let mut by_station: HashMap<String, Vec<u32>> = HashMap::new();
    for (stop_idx, stop) in stops.iter().enumerate() {
        if let Some(parent) = &stop.parent_station {
            by_station
                .entry(parent.clone())
                .or_default()
                .push(stop_idx as u32);
        }
    }

    // ──────────────────────────────────────────────────────────────
    // Step 4 — in-station Dijkstra per (from_stop, to_stop) pair,
    // three variants: any path, no stairs, step-free.
    // ──────────────────────────────────────────────────────────────
    let mut station_pairs: HashSet<(u32, u32)> = HashSet::new();

    for (_parent, stop_indices) in &by_station {
        if stop_indices.len() < 2 {
            continue;
        }

        let node_ids: Vec<Option<u32>> = stop_indices
            .iter()
            .map(|&sidx| {
                let stop_id = &stops[sidx as usize].stop_id;
                station_idx_by_id.get(stop_id).copied()
            })
            .collect();

        for (i, &from_stop_idx) in stop_indices.iter().enumerate() {
            let Some(from_node) = node_ids[i] else { continue };

            let all = shortest(&adjacency, from_node, |_| true);
            let ns = shortest(&adjacency, from_node, |e| e.no_stairs);
            let sf = shortest(&adjacency, from_node, |e| e.step_free);

            // Store distances to every other stop in this station
            for (j, &to_stop_idx) in stop_indices.iter().enumerate() {
                if i == j {
                    continue;
                }
                let Some(to_node) = node_ids[j] else { continue };
                if let Some(&seconds) = all.get(&to_node) {
                    from[from_stop_idx as usize].push(TransferEntry {
                        to: to_stop_idx,
                        base_seconds: seconds,
                        base_m: 0.0,
                        is_station: true,
                        unreliable_pct: 0.0,
                        no_stairs_seconds: ns.get(&to_node).copied(),
                        step_free_seconds: sf.get(&to_node).copied(),
                    });
                    station_pairs.insert((from_stop_idx, to_stop_idx));
                }
            }
        }
    }

    // ──────────────────────────────────────────────────────────────
    // Step 5 — precomputed footpaths (replaces straight-line proximity)
    //
    // ref.walk_pairs is the walker's output: real OSM path distance and
    // time at 1.35 m/s. Skips pairs already covered by station-Dijkstra —
    // pathways.txt is authoritative for in-station routing.
    //
    // Street walks are assumed step-free (the walk graph has no steps
    // data yet). Set the two fields to None here to be stricter.
    // ──────────────────────────────────────────────────────────────
    let mut dropped_unknown_from = 0usize;
    let mut dropped_unknown_to = 0usize;
    let mut dropped_station_covered = 0usize;

    for fp in footpaths {
        let Some(&from_idx) = stop_idx_by_id.get(&fp.from_stop_id) else {
            dropped_unknown_from += 1;
            continue;
        };
        let Some(&to_idx) = stop_idx_by_id.get(&fp.to_stop_id) else {
            dropped_unknown_to += 1;
            continue;
        };
        if from_idx == to_idx {
            continue;
        }
        if station_pairs.contains(&(from_idx, to_idx)) {
            dropped_station_covered += 1;
            continue;
        }
        from[from_idx as usize].push(TransferEntry {
            to: to_idx,
            base_seconds: fp.seconds,
            base_m: fp.distance_m,
            is_station: false,
            unreliable_pct: fp.unreliable_pct,
            no_stairs_seconds: Some(fp.seconds),
            step_free_seconds: Some(fp.seconds),
        });
    }

    tracing::debug!(
        footpaths_in = footpaths.len(),
        dropped_unknown_from,
        dropped_unknown_to,
        dropped_station_covered,
        edges_after = from.iter().map(|v| v.len()).sum::<usize>(),
        "footpath transfer edges built"
    );

    TransferTable { from }
}

/// Called from relax.rs at query time. Applies the user's walk speed,
/// personal correction ratio, max_walk_m limit, current weather and
/// accessibility needs.
///
/// Returns None when the transfer is not usable for this user:
///   - wheelchair_mode: no step-free path
///   - avoid_stairs:    no stairs-free path
///   - footpath longer than max_walk_m
pub fn effective_seconds(
    entry: &TransferEntry,
    user: &UserPrefs,
    weather_multiplier: f32,
) -> Option<u32> {
    // Pick the base time for this user's accessibility needs.
    let base_seconds = if user.wheelchair_mode {
        entry.step_free_seconds?
    } else if user.avoid_stairs {
        entry.no_stairs_seconds?
    } else {
        entry.base_seconds
    };

    let correction = user.correction_ratio.unwrap_or(1.0);
    let speed = user.walk_speed_mps.clamp(0.3, 3.0);

    if entry.is_station {
        // Station transfer: base is a real pathway-graph traversal time.
        // Scale by user speed ratio + correction + weather.
        let speed_ratio = 1.40 / speed;
        let seconds = base_seconds as f64
            * speed_ratio
            * correction
            * (weather_multiplier as f64);
        Some(seconds.round() as u32)
    } else {
        // Precomputed footpath. `base_seconds` was computed at WALKER_SPEED_MPS
        // (1.35 m/s) on a real OSM path. We:
        //   1. enforce max_walk_m against real distance
        //   2. rescale to the user's actual pace
        //   3. apply the reliability penalty (2× at pct=50, 3× at pct=100)
        //   4. apply weather
        if entry.base_m > user.max_walk_m as f32 {
            return None;
        }
        let effective_speed = speed / correction;
        let speed_ratio = WALKER_SPEED_MPS / effective_speed;
        let reliability_mult = 1.0 + 2.0 * (entry.unreliable_pct as f64 / 100.0);
        let seconds = base_seconds as f64
            * speed_ratio
            * reliability_mult
            * (weather_multiplier as f64);
        Some(seconds.round() as u32)
    }
}