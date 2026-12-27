use super::*;
use std::hint::black_box;

// Square 50 m street grid plus a detached street, in the production binary format.
pub(crate) fn point(x: usize, y: usize) -> (f64, f64) {
    let [lat, lon] = latlon17(
        630_000.0 + 50.0 * x as f64 + 10.0,
        4_835_000.0 + 50.0 * y as f64,
    );
    (lat, lon)
}

pub(crate) fn grid(n: usize) -> WalkGraph {
    let dir = std::env::temp_dir().join(format!("router-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let mut xy: Vec<_> = (0..n * n).map(|i| (i % n, i / n)).collect();
    xy.extend([(n + 2, n / 2), (n + 3, n / 2)]);
    let nx: Vec<_> = xy.iter().map(|p| 630_000.0 + p.0 as f64 * 50.0).collect();
    let ny: Vec<_> = xy.iter().map(|p| 4_835_000.0 + p.1 as f64 * 50.0).collect();
    let mut edges = Vec::new();
    for i in 0..n * n {
        if i % n + 1 < n {
            edges.push((i, i + 1));
        }
        if i + n < n * n {
            edges.push((i, i + n));
        }
    }
    edges.push((n * n, n * n + 1));
    let m = edges.len();
    macro_rules! write_values {
        ($name:expr, $values:expr) => {
            fs::write(
                dir.join(concat!($name, ".bin")),
                ($values).flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>(),
            )
            .unwrap()
        };
    }
    write_values!("nx", nx.iter());
    write_values!("ny", ny.iter());
    write_values!("u", edges.iter().map(|e| e.0 as u32));
    write_values!("v", edges.iter().map(|e| e.1 as u32));
    write_values!("offsets", (0..=m).map(|i| 2 * i as u32));
    write_values!(
        "coords",
        edges
            .iter()
            .flat_map(|&(i, j)| [nx[i], ny[i], nx[j], ny[j]])
    );
    write_values!("main_ids", 0..m as u32);
    write_values!("safe_main_ids", 0..m as u32);
    write_values!("mult", (0..m).map(|_| 1.0f32));
    write_values!("pen", (0..m).map(|_| 0.0f32));
    write_values!("length", (0..m).map(|_| 50.0f32));
    fs::write(dir.join("tier.bin"), vec![0u8; m]).unwrap();
    fs::write(dir.join("kind.bin"), vec![0u8; m]).unwrap();
    let mut steps = vec![0u8; m];
    steps[0] = 1;
    fs::write(dir.join("steps.bin"), steps).unwrap();
    let mut stops: Vec<_> = (0..15).map(|i| point(n - 2, i)).collect();
    stops.push(point(n + 2, n / 2));
    let g = WalkGraph::load(&dir, &stops);
    fs::remove_dir_all(dir).unwrap();
    g
}

#[test]
fn connected_disconnected_and_step_free() {
    let g = grid(16);
    let a = point(0, 0);
    let b = point(14, 0);
    let island = point(18, 8);
    let env = WalkEnv::default();
    let accessible = WalkEnv {
        avoid_steps: true,
        ..env
    };
    let w = g.walk_between(a, b, env).unwrap();
    assert!((w.distance_m - 700.0).abs() < 1.0);
    assert!(g.walk_between(a, island, env).is_none());
    assert!(g.walk_between(a, b, accessible).is_none());
    assert!(g.walk_between(a, b, accessible).is_none());
    assert_eq!(g.walk_between(a, b, env).unwrap().geometry, w.geometry);

    let side = (a.0, a.1, &[1, 15, 3, 11][..], env);
    let other = (b.0, b.1, &[4, 10][..], env);
    let cold = g.access_routes_pair(side, other);
    assert_eq!(
        cold.0.iter().map(|x| x.stop_idx).collect::<Vec<_>>(),
        [1, 3, 11]
    );
    assert_eq!(cold.1.len(), 2);
    let warm = g.access_routes_pair(side, other);
    assert_eq!(format!("{cold:?}"), format!("{warm:?}"));
    let stairs = (a.0, a.1, side.2, accessible);
    assert!(g.access_routes_pair(stairs, other).0.is_empty());
    assert!(g.access_routes_pair(stairs, other).0.is_empty());
}

#[test]
#[ignore = "synthetic timing, run alone with --ignored --nocapture"]
fn walk_grid_timing() {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .try_init();
    let g = grid(80);
    g.warm_scratch();
    let a = point(1, 1);
    let b = point(1, 2);
    let island = point(82, 40);
    let env = WalkEnv::default();
    let ids: Vec<_> = (0..15).collect();
    let pair = || g.access_routes_pair((a.0, a.1, &ids, env), (b.0, b.1, &ids, env));
    for (name, reps) in [
        ("connected", 10),
        ("disconnected", 10),
        ("cold_pair", 10),
        ("warm_pair", 500),
    ] {
        let mut samples = Vec::new();
        for _ in 0..reps {
            if name != "warm_pair" {
                g.route_cache.lock().unwrap().clear();
            }
            let t = Instant::now();
            match name {
                "connected" => assert!(black_box(g.walk_between(a, point(77, 74), env)).is_some()),
                "disconnected" => assert!(black_box(g.walk_between(a, island, env)).is_none()),
                _ => assert_eq!(black_box(pair()).0.len(), 15),
            }
            samples.push(t.elapsed().as_nanos());
        }
        samples.sort_unstable();
        eprintln!("{name} median_us={:.2}", samples[reps / 2] as f64 / 1000.0);
    }
}

#[test]
fn bounds_respect_shortcuts_and_partial_edges() {
    let mut g = grid(16);
    // A station pathway with an unexpectedly small stored length.
    g.length[0] = 0.25;
    g.bounds = g.build_bounds();
    for (i, (&u, &v)) in g.u.iter().zip(&g.v).enumerate() {
        for k in 0..4 {
            let d = g.bounds[u as usize][k].abs_diff(g.bounds[v as usize][k]);
            assert!(d as f64 / 10.0 <= g.length[i] as f64);
        }
    }
    let snap = |x, y| {
        let (lat, lon) = point(x, y);
        g.snap_xy(utm17(lat, lon)).unwrap()
    };
    let mut a = snap(1, 2);
    let mut b = a;
    a.frac = 0.40;
    b.frac = 0.41;
    assert!(g.lower_metres(a, b) <= a.dist + b.dist + 0.51);
    let a = snap(0, 0);
    let b = snap(14, 0);
    assert!(g.lower_metres(a, b) < 660.0);
}

#[test]
fn bounds_are_no_longer_than_routed_walks() {
    let g = grid(24);
    let mut checked = 0;
    for i in 0..120 {
        let a = point((i * 3) % 23, i % 24);
        let b = point((i * 17 + 1) % 23, (i * 5 + 2) % 24);
        let env = WalkEnv {
            is_dark: i % 2 == 0,
            avoid_steps: i % 3 == 0,
            weather_multiplier: if i % 5 == 0 { 1.35 } else { 1.0 },
        };
        let Some(path) = g.walk_between(a, b, env) else {
            continue;
        };
        let from = g.snap_xy(utm17(a.0, a.1)).unwrap();
        let to = g.snap_xy(utm17(b.0, b.1)).unwrap();
        let lower = g.lower_metres(from, to);
        assert!(lower <= path.distance_m);
        checked += 1;
    }
    assert!(checked > 100);
}

#[test]
fn node_counts_ignore_repeated_arrivals_and_reset() {
    let mut sc = Scratch::default();
    sc.begin(4);
    sc.node_stamp.resize(3, 0);
    let mut p = SearchProfile {
        start: Instant::now(),
        threshold_ms: 0,
        expanded: 0,
        nodes: 0,
    };
    for v in [0, 1, 0, 1, 2, 1] {
        p.expand(&mut sc, v);
    }
    assert_eq!((p.nodes, p.expanded), (3, 6));
    sc.cur = u32::MAX;
    sc.begin(4);
    p.expand(&mut sc, 0);
    assert_eq!(p.nodes, 4);
}

#[test]
#[ignore = "synthetic cold calls, run alone with --ignored --nocapture"]
fn walk_skip_timing() {
    let g = grid(80);
    let env = WalkEnv::default();
    let a = point(1, 1);
    // About 2.8 km straight, inside the original 1.5x / 1.3 prefilter
    // but outside the 2.5 km acceptance cap.
    let b = point(57, 1);
    let mut samples = Vec::new();
    for _ in 0..50 {
        g.route_cache.lock().unwrap().clear();
        let start = Instant::now();
        let path = g.walk_between_checked(a, b, env, |lower| lower > 2500.0);
        samples.push(start.elapsed().as_nanos());
        assert!(path.as_ref().is_none_or(|w| w.distance_m > 2500.0));
        assert_eq!(path.is_none(), proven_walk_skips());
        if path.is_none() {
            assert!(g.route_cache.lock().unwrap().is_empty());
        }
    }
    samples.sort_unstable();
    eprintln!(
        "walk_skip={} median_us={:.2}",
        proven_walk_skips(),
        samples[25] as f64 / 1000.0
    );
}

#[test]
fn off_network_points_and_islands_do_not_get_fallbacks() {
    let g = grid(16);
    let a = point(1, 1);
    let b = point(4, 1);
    let off = (a.0 + 0.00001, a.1);
    assert!(g.walk_between(a, b, WalkEnv::default()).is_some());
    assert!(g.walk_between(off, b, WalkEnv::default()).is_none());
    assert!(g.access_routes(off.0, off.1, &[1], WalkEnv::default()).is_empty());
    assert!(g.walk_between(a, point(18, 8), WalkEnv::default()).is_none());
}

#[test]
#[ignore = "set WALK_V32_TEST_DIR to the Python divided-T export"]
fn read_v32_t_intersection() {
    let dir = std::env::var("WALK_V32_TEST_DIR").unwrap();
    let west = (43.65681691117553, -79.38792080058847);
    let east = (43.65681358847315, -79.38768526373656);
    let south = (43.656453569210505, -79.38769489903136);
    let local = (43.656683646344696, -79.38740971152558);
    let off = (43.656638643943275, -79.38741091614753);
    let graph = WalkGraph::load(dir, &[west, east, south, local, off]);
    let env = WalkEnv::default();
    assert!(graph.walk_between(west, east, env).is_none());
    assert!(graph.walk_between(east, off, env).is_none());
    let along = graph.walk_between(east, south, env).unwrap();
    assert!((along.distance_m - 40.0).abs() < 0.05);
    assert!(graph.walk_between(east, local, env).is_some());
    let access = graph.access_routes(east.0, east.1, &[0, 2, 3, 4], env);
    let mut ids: Vec<_> = access.into_iter().map(|a| a.stop_idx).collect();
    ids.sort_unstable();
    assert_eq!(ids, [2, 3]);
    assert_eq!(graph.steps.iter().filter(|&&x| x).count(), 1);
}

#[test]
#[ignore = "set WALK_V32_TEST_DIR to the V33 export of the T-intersection fixture"]
fn v33_terminal_access() {
    let dir = std::env::var("WALK_V32_TEST_DIR").unwrap();
    let ll = |x: f64, y: f64| {
        let [lat, lon] = latlon17(630000.0 + x, 4835000.0 + y);
        (lat, lon)
    };
    let origin = ll(10.5, 20.);
    let stop = ll(11.5, -20.);
    let graph = WalkGraph::load(dir, &[stop, ll(-9.5, 20.)]);
    assert_eq!(graph.access_reason(stop.0, stop.1), "no_surface");
    assert_eq!(graph.access_reason(ll(4., 20.).0, ll(4., 20.).1), "barrier");
    let env = WalkEnv::default();
    let side = (origin.0, origin.1, &[0, 1][..], env);
    let cold = graph.access_routes_pair(side, side);
    let warm = graph.access_routes_pair(side, side);
    assert_eq!(cold.0.len(), 1);
    assert_eq!(cold.0[0].stop_idx, 0);
    assert!((cold.0[0].distance_m - 43.).abs() < 0.05);
    assert_eq!(cold.0[0].geometry, warm.0[0].geometry);
    assert!((cold.0[0].geometry[0][1] - origin.1).abs() < 1e-7);
    assert!((cold.0[0].geometry.last().unwrap()[1] - stop.1).abs() < 1e-7);
}
