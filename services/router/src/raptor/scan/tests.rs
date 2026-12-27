use super::*;
use crate::graph::geo::GeoIndex;
use std::hint::black_box;
use std::time::Instant;

const BASE: i64 = 1_800_000_000;
const STOPS: usize = 32;
const RUNS: usize = 96;

// The scanner only needs stop/trip metadata for wheelchair mode, which is off here.
fn fixture(count: u32) -> (Graph, LiveDelays) {
    let mut lines = Lines::default();
    let mut live = LiveDelays::empty();
    for line in 0..count {
        let start = lines.runs.len() as u32;
        let first = lines.stops.len() as u32;
        for p in 0..STOPS {
            lines.stops.push(LineStop {
                stop_idx: p as u32,
                stop_sequence: p as i32 + 1,
                boardable: true,
            });
        }
        for i in 0..RUNS {
            let trip_idx = lines.runs.len() as u32;
            let base = BASE + (i as i64 - 48) * 180 + (line % 60) as i64;
            lines.runs.push(Run {
                trip_idx,
                epoch_day: 1,
                base,
                first: lines.times.len() as u32,
            });
            for p in 0..STOPS {
                lines.times.push(p as i32 * 60);
            }
            if line % 3 != 0 && i == 48 {
                live.live_trips.insert(trip_idx);
                live.first_live_seq.insert((trip_idx, 0), 2);
                live.skipped_stops.insert((trip_idx, 0, 4));
                for (seq, delta) in [(2, 240), (3, -130), (5, 3601), (7, -3601)] {
                    let t = base + (seq as i64 - 1) * 60 + delta;
                    live.map
                        .insert((trip_idx, 0, seq), DateTime::from_timestamp(t, 0).unwrap());
                }
            }
            if i == 49 {
                live.cancelled_trips.insert((trip_idx, 1));
            }
        }
        lines.lines.push(Line {
            pattern_idx: line,
            route_idx: line,
            stops: (first, lines.stops.len() as u32),
            runs: (start, lines.runs.len() as u32),
        });
    }
    let g = Graph {
        stops: vec![],
        stop_idx_by_id: HashMap::new(),
        routes: vec![],
        route_idx_by_id: HashMap::new(),
        trips: vec![],
        trip_idx_by_id: HashMap::new(),
        trip_stops_flat: vec![],
        trip_stops_range: vec![],
        departures_flat: vec![],
        departures_range: HashMap::new(),
        pattern_index: Default::default(),
        lines,
        patterns: vec![],
        pattern_idx_by_id: HashMap::new(),
        pattern_stops_flat: vec![],
        pattern_stops_range: vec![],
        station_nodes: vec![],
        station_idx_by_id: HashMap::new(),
        pathway_edges: vec![],
        pathway_edges_by_from: HashMap::new(),
        feed_version: String::new(),
        loaded_at: Utc::now(),
        load_duration_ms: 0,
        horizon_days: 1,
        geo_index: GeoIndex::build(&[]),
        transfer_table: Default::default(),
        walk_shapes: HashMap::new(),
        walk_meta: HashMap::new(),
        pattern_shapes: HashMap::new(),
        pattern_shape_positions: vec![],
    };
    (g, live)
}

fn scan(g: &Graph, live: &LiveDelays, start: i64, now: i64) -> Vec<StopState> {
    let mut best = vec![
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
        STOPS
    ];
    let ready: Vec<_> = (0..STOPS)
        .map(|p| Ready {
            at: start + p as i64 * 45,
            rank: (STOPS - p) as u32,
        })
        .collect();
    let mut scan = Scan {
        graph: g,
        t0: start,
        now,
        cutoff: start + 1800,
        dates: vec![1],
        prefs: &UserPrefs::default(),
        live,
        live_ok: true,
        alerts: &ActiveAlerts::default(),
        arrive_limit_s: INF,
        best: &mut best,
        won_by: vec![0; STOPS],
        result: RoundResult::default(),
    };
    for i in 0..g.lines.lines.len() {
        scan.scan_line(&g.lines, i, 0, &ready);
    }
    best
}

#[test]
fn bounds_are_directional_and_graph_specific() {
    if !TIGHT_LIVE_BOUNDS {
        return;
    }
    let (g, mut live) = fixture(2);
    live.bounds = g.lines.live_bounds(&live);
    assert_eq!(g.lines.slack(&live, true, 0), Slack::default());
    assert_eq!(
        g.lines.slack(&live, true, 1),
        Slack {
            late: 240,
            early: 130
        }
    );
    assert_eq!(g.lines.slack(&live, false, 1), Slack::default());
    assert_eq!(
        Lines::default().slack(&live, true, 0),
        Slack {
            early: MAX_LIVE_DELTA_S,
            late: MAX_LIVE_DELTA_S
        }
    );
}

#[test]
fn bounded_and_full_scans_agree() {
    let (mut g, mut live) = fixture(2);
    // Exercise both signs at the inclusive one-hour boundary, too.
    for d in [240, -130, 3600, -3600, 3601, -3601] {
        live.map.insert(
            (RUNS as u32 + 48, 0, 2),
            DateTime::from_timestamp(BASE + 61 + d, 0).unwrap(),
        );
        let mut bounds = g.lines.live_bounds(&live);
        for now in [BASE - 4000, BASE, BASE + 4000] {
            for offset in (-3800..=3800).step_by(73) {
                let full = scan(&g, &live, BASE + offset, now);
                std::mem::swap(&mut bounds, &mut live.bounds);
                let bounded = scan(&g, &live, BASE + offset, now);
                std::mem::swap(&mut bounds, &mut live.bounds);
                assert_eq!(format!("{full:?}"), format!("{bounded:?}"));
            }
        }
        // Include a case where the tracked line is the only one.
        if g.lines.lines.len() == 2 {
            g.lines.lines.remove(0);
        }
    }
}

#[test]
#[ignore = "synthetic timing, run alone with --ignored --nocapture"]
fn line_scan_timing() {
    let (g, mut live) = fixture(128);
    let mut bounds = g.lines.live_bounds(&live);
    for _ in 0..3 {
        for _ in 0..2 {
            let t = Instant::now();
            for i in 0..200 {
                black_box(scan(&g, &live, BASE - 480 + i * 3, BASE));
            }
            eprintln!(
                "bounded={} us/scan={:.1}",
                live.bounds.is_some(),
                t.elapsed().as_secs_f64() * 5000.0
            );
            std::mem::swap(&mut bounds, &mut live.bounds);
        }
    }
}
