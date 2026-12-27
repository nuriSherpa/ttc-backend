use super::*;
use crate::context::loader::UserPrefs;
use crate::graph::walk::tests::{grid, point};
use crate::journey::types::*;
use crate::score::TimeMode;

fn ride(anchor: DateTime<Utc>, seconds: u32) -> JourneyResponse {
    let p = LatLon {
        lat: 43.65,
        lon: -79.38,
    };
    let stop = StopInfo {
        stop_id: "ttc:1".into(),
        name: "Test".into(),
        lat: p.lat,
        lon: p.lon,
        wheelchair_boarding: None,
        parent_station: None,
    };
    let mut j = make_walk_only_journey(anchor, &p, &p, 0.0, seconds, Default::default(), None);
    j.total_walk_seconds = 0;
    j.total_transit_seconds = seconds;
    j.legs = vec![ResponseLeg::Transit(TransitLeg {
        wheelchair: None,
        live: false,
        delay_s: 0,
        pattern_id: None,
        next: vec![],
        route: RouteInfo {
            route_id: "ttc:1".into(),
            short_name: String::new(),
            long_name: String::new(),
            color: String::new(),
            text_color: String::new(),
            route_type: 1,
        },
        trip_id: "test".into(),
        headsign: String::new(),
        from_stop: stop.clone(),
        to_stop: stop,
        depart_at: anchor,
        arrive_at: j.arrive_at,
        duration_s: seconds,
        intermediate_stops: vec![],
        shape: None,
        occupancy: None,
        reliability_pct: None,
        alerts: vec![],
    })];
    j
}

#[test]
fn never_prune_a_walk_that_could_fill_the_floor() {
    let anchor = Utc::now();
    let mut prefs = UserPrefs {
        walk_speed_mps: 1.0,
        ..Default::default()
    };
    let rides = [ride(anchor, 1000)];
    assert_eq!(duration_limits(1000), (1900, 2500));
    assert!(!loses_duration_guard(&rides, &prefs, anchor, 1901.0));
    assert!(!loses_duration_guard(&rides, &prefs, anchor, 2500.0));
    assert!(loses_duration_guard(&rides, &prefs, anchor, 2501.0));
    assert!(!loses_duration_guard(&[], &prefs, anchor, 2501.0));
    assert!(!loses_duration_guard(
        &[ride(anchor, 200)],
        &prefs,
        anchor,
        1100.0
    ));
    prefs.correction_ratio = Some(0.7);
    assert!(!loses_duration_guard(&rides, &prefs, anchor, 2501.0));
    prefs.correction_ratio = None;
    prefs.walk_speed_mps = 4.0;
    assert_eq!(optimistic_walk_seconds(3000.0, &prefs), 1000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leave_at_skip_does_not_poison_arrive_by_or_fallback() {
    let g = grid(48);
    let weather = Default::default();
    let prefs = UserPrefs::default();
    let anchor = Utc::now();
    let rides = [ride(anchor, 500)];
    let pos = |x| {
        let (lat, lon) = point(x, 1);
        LatLon { lat, lon }
    };
    let a = pos(1);
    let b = pos(44);
    let run =
        |mode, purpose| walk_only_option(&g, &weather, &prefs, &a, &b, anchor, mode, 1.0, purpose);
    let first = run(TimeMode::LeaveAt, WalkUse::TierOne(&rides)).await;
    assert_eq!(first.is_none(), crate::graph::walk::proven_walk_skips());
    let arrived = run(TimeMode::ArriveBy, WalkUse::TierOne(&rides))
        .await
        .unwrap();
    let fall = run(TimeMode::LeaveAt, WalkUse::Normal).await.unwrap();
    assert_eq!(arrived.arrive_at, anchor);
    assert_eq!(arrived.total_walk_m, fall.total_walk_m);
    assert_eq!(arrived.geometry, fall.geometry);
    assert!(fall.total_seconds > 1400);
}
