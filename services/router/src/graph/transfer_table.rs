use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::graph::geo::GeoIndex;
use crate::graph::types::{PathwayEdge, StationNode, Stop};
use crate::context::loader::UserPrefs;

/// The pace `ref.walk_pairs.seconds` was computed at by the walker.
/// Verified in the walk precompute pipeline: `avg_mps ≈ 1.35`.
const WALKER_SPEED_MPS: f64 = 1.35;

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
    // Step 2 — build adjacency in station_node space
    // ──────────────────────────────────────────────────────────────
    let mut adjacency: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
    for e in pathway_edges {
        let traversal_s = e.traversal_s.unwrap_or(60).max(1) as u32;
        adjacency
            .entry(e.from_idx)
            .or_default()
            .push((e.to_idx, traversal_s));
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
    // Step 4 — in-station Dijkstra per (from_stop, to_stop) pair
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

            // Dijkstra from from_node over the pathway graph
            let mut dist: HashMap<u32, u32> = HashMap::new();
            let mut heap: BinaryHeap<Reverse<(u32, u32)>> = BinaryHeap::new();
            dist.insert(from_node, 0);
            heap.push(Reverse((0, from_node)));

            while let Some(Reverse((d, node))) = heap.pop() {
                if let Some(&existing) = dist.get(&node) {
                    if d > existing {
                        continue;
                    }
                }
                if let Some(neighbors) = adjacency.get(&node) {
                    for &(next, w) in neighbors {
                        let nd = d + w;
                        if dist.get(&next).map_or(true, |&x| nd < x) {
                            dist.insert(next, nd);
                            heap.push(Reverse((nd, next)));
                        }
                    }
                }
            }

            // Store distances to every other stop in this station
            for (j, &to_stop_idx) in stop_indices.iter().enumerate() {
                if i == j {
                    continue;
                }
                let Some(to_node) = node_ids[j] else { continue };
                if let Some(&seconds) = dist.get(&to_node) {
                    from[from_stop_idx as usize].push(TransferEntry {
                        to: to_stop_idx,
                        base_seconds: seconds,
                        base_m: 0.0,
                        is_station: true,
                        unreliable_pct: 0.0,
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
    // time at 1.35 m/s. Replaces the old geo_index-based estimate
    // (dist_m / 1.4 + 60s buffer) that ignored crossings, detours,
    // and street furniture.
    //
    // Skips pairs already covered by station-Dijkstra — pathways.txt
    // is authoritative for in-station routing.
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
/// personal correction ratio, max_walk_m limit, and current weather.
pub fn effective_seconds(
    entry: &TransferEntry,
    user: &UserPrefs,
    weather_multiplier: f32,
) -> Option<u32> {
    let correction = user.correction_ratio.unwrap_or(1.0);
    let speed = user.walk_speed_mps.clamp(0.3, 3.0);

    if entry.is_station {
        // Station transfer: base is a real pathway-graph traversal time.
        // Scale by user speed ratio + correction + weather.
        let speed_ratio = 1.40 / speed;
        let seconds = entry.base_seconds as f64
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
        let seconds = entry.base_seconds as f64
            * speed_ratio
            * reliability_mult
            * (weather_multiplier as f64);
        Some(seconds.round() as u32)
    }
}