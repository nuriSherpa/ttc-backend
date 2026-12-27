//! Layer 6 — assemble raw `Journey` (u32 offsets + stop_idx) into
//! `JourneyResponse` (ISO timestamps + resolved stops + explicit Wait legs).

use chrono::{DateTime, Duration, Utc};
use chrono_tz::America::Toronto;

use crate::context::loader::LatLon;
use crate::gates::types::Candidate;
use crate::graph::types::WalkMeta;
use crate::graph::Graph;
use crate::raptor::raptor::{Journey, JourneyLeg, LegKind};

use super::types::*;

/// route_id used for replacement shuttle buses. Frontend / handlers can
/// recognise shuttle legs by this id.
pub const SHUTTLE_ROUTE_ID: &str = "SHUTTLE";

pub fn assemble(
    graph: &Graph,
    journey: &Journey,
    depart_at: DateTime<Utc>,
    origin: &LatLon,
    destination: &LatLon,
    origin_candidates: &[Candidate],
    dest_candidates: &[Candidate],
) -> JourneyResponse {
    let origin_stop_idx = journey.legs.first().map(|l| l.to_stop).unwrap_or(u32::MAX);
    let dest_stop_idx = journey.legs.last().map(|l| l.from_stop).unwrap_or(u32::MAX);
    let origin_candidate = origin_candidates.iter().find(|c| c.stop_idx == origin_stop_idx);
    let dest_candidate = dest_candidates.iter().find(|c| c.stop_idx == dest_stop_idx);

    let mut out_legs: Vec<ResponseLeg> = Vec::with_capacity(journey.legs.len() + 2);
    let mut totals = Totals::default();

    // Seconds the first walk can start later and still catch the first vehicle.
    let first_shift: u32 = if SHIFT_ORIGIN_WALK
        && journey
            .legs
            .first()
            .zip(journey.legs.get(1))
            .map_or(false, |(a, n)| a.kind == LegKind::OriginWalk && n.depart_s > a.arrive_s)
    {
        journey.leave_in_s
    } else {
        0
    };

    for i in 0..journey.legs.len() {
        let origin_shift = if i == 0 { first_shift } else { 0 };
        let leg = &journey.legs[i];

        let mut response_leg = convert_leg(
            graph,
            leg,
            depart_at,
            origin,
            destination,
            origin_candidate,
            dest_candidate,
        );
        if origin_shift > 0 {
            if let ResponseLeg::Walk(w) = &mut response_leg {
                w.depart_at = w.depart_at + Duration::seconds(origin_shift as i64);
                w.arrive_at = w.arrive_at + Duration::seconds(origin_shift as i64);
            }
        }
        accumulate(&mut totals, &response_leg);
        out_legs.push(response_leg);

        if i + 1 < journey.legs.len() {
            let next = &journey.legs[i + 1];
            let gap = next.depart_s.saturating_sub(leg.arrive_s);
            if gap > 0 {
                let leave_in_s = if leg.kind == LegKind::OriginWalk && origin_shift == 0 {
                    journey.leave_in_s
                } else {
                    0
                };
                let wait = build_wait(
                    graph,
                    leg.to_stop,
                    leg.arrive_s + origin_shift,
                    next,
                    depart_at,
                    leave_in_s,
                );
                totals.total_wait_seconds += wait.duration_s;
                out_legs.push(ResponseLeg::Wait(wait));
            }
        }
    }

    let real_transfers = journey
        .legs
        .iter()
        .filter(|l| matches!(l.kind, LegKind::Transit | LegKind::Shuttle))
        .count()
        .saturating_sub(1) as u8;

    let actual_depart_at = journey
        .legs
        .first()
        .map(|l| depart_at + Duration::seconds(l.depart_s as i64 + first_shift as i64))
        .unwrap_or(depart_at);

    // SPEED: pre-allocate for the average route (~1024 pts)
    let mut geometry: Vec<[f64; 2]> = Vec::with_capacity(1024);
    for leg in &out_legs {
        match leg {
            ResponseLeg::Walk(w) => {
                if let Some(pts) = &w.shape {
                    geometry.extend_from_slice(pts);
                }
            }
            ResponseLeg::Transit(t) => {
                if let Some(pts) = &t.shape {
                    geometry.extend_from_slice(pts);
                }
            }
            _ => {}
        }
    }

    JourneyResponse {
        lead_s: journey.leave_in_s,
        legs: out_legs,
        depart_at: actual_depart_at,
        arrive_at: depart_at + Duration::seconds(journey.arrive_s as i64),
        total_seconds: journey.arrive_s,
        total_transit_seconds: totals.total_transit_seconds,
        total_wait_seconds: totals.total_wait_seconds,
        total_walk_seconds: totals.total_walk_seconds,
        total_walk_m: totals.total_walk_m,
        num_transfers: journey.num_transfers,
        real_transfers,
        waypoint_arrivals: vec![],
        geometry,
        warnings: vec![],
    }
}

/// false = old behaviour (walk starts now, slack hidden inside the wait's timestamps).
const SHIFT_ORIGIN_WALK: bool = true;

#[derive(Default)]
struct Totals {
    total_transit_seconds: u32,
    total_wait_seconds: u32,
    total_walk_seconds: u32,
    total_walk_m: f64,
}

fn accumulate(totals: &mut Totals, leg: &ResponseLeg) {
    match leg {
        ResponseLeg::Walk(w) => {
            totals.total_walk_seconds += w.duration_s;
            totals.total_walk_m += w.distance_m;
        }
        ResponseLeg::Transit(t) => {
            totals.total_transit_seconds += t.duration_s;
        }
        ResponseLeg::Wait(w) => {
            totals.total_wait_seconds += w.duration_s;
        }
        ResponseLeg::Dwell(_) => {}
    }
}

fn convert_leg(
    graph: &Graph,
    leg: &JourneyLeg,
    depart_at: DateTime<Utc>,
    origin: &LatLon,
    destination: &LatLon,
    origin_candidate: Option<&Candidate>,
    dest_candidate: Option<&Candidate>,
) -> ResponseLeg {
    match leg.kind {
        LegKind::OriginWalk => {
            let (walk_m, straight_m, detour, breakdown, shape) =
                walk_facts(origin_candidate, 0.0);
            let to_stop = &graph.stops[leg.to_stop as usize];

            ResponseLeg::Walk(WalkLeg {
                walk_kind: WalkKind::Origin,
                from: Location {
                    lat: origin.lat,
                    lon: origin.lon,
                    label: "Origin".into(),
                    stop_id: None,
                },
                to: Location {
                    lat: to_stop.lat,
                    lon: to_stop.lon,
                    label: to_stop.name.clone(),
                    stop_id: Some(to_stop.stop_id.clone()),
                },
                depart_at: depart_at + Duration::seconds(leg.depart_s as i64),
                arrive_at: depart_at + Duration::seconds(leg.arrive_s as i64),
                duration_s: leg.arrive_s.saturating_sub(leg.depart_s),
                distance_m: walk_m,
                distance_m_straight: straight_m,
                detour_factor: detour,
                breakdown,
                shape,
                flags: None,
                unreliable_pct: None,
            })
        }
        LegKind::DestWalk => {
            let (walk_m, straight_m, detour, breakdown, shape) =
                walk_facts(dest_candidate, 0.0);
            let from_stop = &graph.stops[leg.from_stop as usize];

            ResponseLeg::Walk(WalkLeg {
                walk_kind: WalkKind::Destination,
                from: Location {
                    lat: from_stop.lat,
                    lon: from_stop.lon,
                    label: from_stop.name.clone(),
                    stop_id: Some(from_stop.stop_id.clone()),
                },
                to: Location {
                    lat: destination.lat,
                    lon: destination.lon,
                    label: "Destination".into(),
                    stop_id: None,
                },
                depart_at: depart_at + Duration::seconds(leg.depart_s as i64),
                arrive_at: depart_at + Duration::seconds(leg.arrive_s as i64),
                duration_s: leg.arrive_s.saturating_sub(leg.depart_s),
                distance_m: walk_m,
                distance_m_straight: straight_m,
                detour_factor: detour,
                breakdown,
                shape,
                flags: None,
                unreliable_pct: None,
            })
        }

        LegKind::TransferWalk => {
            let from_stop = &graph.stops[leg.from_stop as usize];
            let to_stop = &graph.stops[leg.to_stop as usize];
            let straight_m = haversine_m(from_stop.lat, from_stop.lon, to_stop.lat, to_stop.lon);

            // In-station transfers are timed by the pathway graph. The walker's street route
            // between two platforms is not how riders move, so it must not supply the
            // distance, drawn line or "detour" flag shown next to that time.
            let in_station = lookup_is_station(graph, leg.from_stop, leg.to_stop);
            let meta = if in_station {
                None
            } else {
                lookup_walk_meta(graph, leg.from_stop, leg.to_stop)
            };

            let walk_m = meta
                .map(|m| m.distance_m as f64)
                .or_else(|| lookup_transfer_m(graph, leg.from_stop, leg.to_stop))
                .unwrap_or(straight_m * 1.30);
            let walk_m = if in_station { straight_m * 1.30 } else { walk_m };
            let detour = if straight_m > 0.0 { walk_m / straight_m } else { 1.0 };

            // GTFS describes station connectivity and travel time. A chord
            // between platforms is not a mapped outdoor pedestrian route.
            let shape = lookup_walk_shape(graph, leg.from_stop, leg.to_stop).or_else(|| {
                in_station.then(|| vec![[from_stop.lat, from_stop.lon], [to_stop.lat, to_stop.lon]])
            });
            let flags = meta.map(|m| m.flags.clone()).filter(|v| !v.is_empty());
            let unreliable_pct = meta.map(|m| m.unreliable_pct).filter(|&p| p > 0.0);

            ResponseLeg::Walk(WalkLeg {
                walk_kind: WalkKind::Transfer,
                from: Location {
                    lat: from_stop.lat,
                    lon: from_stop.lon,
                    label: from_stop.name.clone(),
                    stop_id: Some(from_stop.stop_id.clone()),
                },
                to: Location {
                    lat: to_stop.lat,
                    lon: to_stop.lon,
                    label: to_stop.name.clone(),
                    stop_id: Some(to_stop.stop_id.clone()),
                },
                depart_at: depart_at + Duration::seconds(leg.depart_s as i64),
                arrive_at: depart_at + Duration::seconds(leg.arrive_s as i64),
                duration_s: leg.arrive_s.saturating_sub(leg.depart_s),
                distance_m: walk_m,
                distance_m_straight: straight_m,
                detour_factor: detour,
                breakdown: None,
                shape,
                flags,
                unreliable_pct,
            })
        }

        LegKind::Transit => {
            let trip_idx = leg
                .trip_idx
                .expect("Transit leg must have trip_idx (invariant of reconstruct)");
            let trip = &graph.trips[trip_idx as usize];
            let route = &graph.routes[trip.route_idx as usize];
            let from_stop = &graph.stops[leg.from_stop as usize];
            let to_stop = &graph.stops[leg.to_stop as usize];

            let headsign = trip
                .headsign
                .clone()
                .or_else(|| route.long_name.clone())
                .or_else(|| route.short_name.clone())
                .unwrap_or_else(|| route.route_id.clone());

            let intermediate = compute_intermediate_stops(graph, trip_idx, leg, depart_at);

            ResponseLeg::Transit(TransitLeg {
                route: RouteInfo {
                    route_id: route.route_id.clone(),
                    short_name: route.short_name.clone().unwrap_or_default(),
                    long_name: route.long_name.clone().unwrap_or_default(),
                    color: route.color.clone().unwrap_or_else(|| "#000000".into()),
                    text_color: route.text_color.clone().unwrap_or_else(|| "#ffffff".into()),
                    route_type: route.route_type,
                },
                live: leg.live,
                delay_s: leg.delay_s,
                wheelchair: trip.wheelchair_accessible,
                pattern_id: Some(graph.patterns[trip.pattern_idx as usize].pattern_id.clone()),
                next: Vec::new(),
                trip_id: trip.trip_id.clone(),
                headsign,
                from_stop: stop_to_info(from_stop),
                to_stop: stop_to_info(to_stop),
                depart_at: depart_at + Duration::seconds(leg.depart_s as i64),
                arrive_at: depart_at + Duration::seconds(leg.arrive_s as i64),
                duration_s: leg.arrive_s.saturating_sub(leg.depart_s),
                intermediate_stops: intermediate,
                shape: slice_transit_shape(graph, trip_idx, leg.from_stop, leg.to_stop).or_else(|| {
                    tracing::warn!(trip = %trip.trip_id, "no shape slice; falling back to stop-to-stop");
                    Some(vec![[from_stop.lat, from_stop.lon], [to_stop.lat, to_stop.lon]])
                }),
                occupancy: None,
                reliability_pct: None,
                alerts: vec![],
            })
        }

        // Produced only by raptor::plan(); your handler builds its own
        // walk-only journey, but the match must still be exhaustive.
        LegKind::DirectWalk => ResponseLeg::Walk(WalkLeg {
            walk_kind: WalkKind::Destination,
            from: Location {
                lat: origin.lat,
                lon: origin.lon,
                label: "Origin".into(),
                stop_id: None,
            },
            to: Location {
                lat: destination.lat,
                lon: destination.lon,
                label: "Destination".into(),
                stop_id: None,
            },
            depart_at: depart_at + Duration::seconds(leg.depart_s as i64),
            arrive_at: depart_at + Duration::seconds(leg.arrive_s as i64),
            duration_s: leg.arrive_s.saturating_sub(leg.depart_s),
            distance_m: leg.walk_m,
            distance_m_straight: haversine_m(
                origin.lat,
                origin.lon,
                destination.lat,
                destination.lon,
            ),
            detour_factor: 1.30,
            breakdown: None,
            shape: None,
            flags: None,
            unreliable_pct: None,
        }),

        // Replacement shuttle bus. Emitted as a normal transit leg with a
        // synthetic route so the frontend needs no new leg type.
        LegKind::Shuttle => {
            let from_stop = &graph.stops[leg.from_stop as usize];
            let to_stop = &graph.stops[leg.to_stop as usize];

            ResponseLeg::Transit(TransitLeg {
                route: RouteInfo {
                    route_id: SHUTTLE_ROUTE_ID.into(),
                    short_name: "Shuttle".into(),
                    long_name: "Replacement shuttle bus (estimated times)".into(),
                    color: "#8a8a8a".into(),
                    text_color: "#ffffff".into(),
                    route_type: 3,
                },
                live: false,
                delay_s: 0,
                wheelchair: None,
                pattern_id: None,
                next: Vec::new(),
                trip_id: "shuttle".into(),
                headsign: format!("Shuttle to {}", to_stop.name),
                from_stop: stop_to_info(from_stop),
                to_stop: stop_to_info(to_stop),
                depart_at: depart_at + Duration::seconds(leg.depart_s as i64),
                arrive_at: depart_at + Duration::seconds(leg.arrive_s as i64),
                duration_s: leg.arrive_s.saturating_sub(leg.depart_s),
                intermediate_stops: Vec::new(),
                shape: Some(vec![
                    [from_stop.lat, from_stop.lon],
                    [to_stop.lat, to_stop.lon],
                ]),
                occupancy: None,
                reliability_pct: None,
                alerts: vec![],
            })
        }
    }
}

fn walk_facts(
    candidate: Option<&Candidate>,
    fallback_straight: f64,
) -> (f64, f64, f64, Option<crate::walk::types::WalkBreakdown>, Option<Vec<[f64; 2]>>) {
    if let Some(c) = candidate {
        if let Some(est) = c.walk_estimate.as_ref() {
            let straight = c.raw_distance_m;
            let real_walk_m = est.walk_m;
            let actual_detour = if straight > 1.0 { real_walk_m / straight } else { 1.30 };
            return (real_walk_m, straight, actual_detour, Some(est.breakdown.clone()), est.shape.clone());
        }
        return (0.0, c.raw_distance_m, 1.30, None, None);
    }
    (0.0, fallback_straight, 1.30, None, None)
}

fn build_wait(
    graph: &Graph,
    at_stop_idx: u32,
    prev_arrive_s: u32,
    next: &JourneyLeg,
    depart_at: DateTime<Utc>,
    leave_in_s: u32,
) -> WaitLeg {
    let stop = &graph.stops[at_stop_idx as usize];
    let wait_start = depart_at + Duration::seconds(prev_arrive_s as i64);
    let wait_end = depart_at + Duration::seconds(next.depart_s as i64);

    let mut reason = match next.kind {
        LegKind::Transit => {
            if let Some(tidx) = next.trip_idx {
                let trip = &graph.trips[tidx as usize];
                let route = &graph.routes[trip.route_idx as usize];
                let short = route.short_name.as_deref().unwrap_or(&route.route_id);
                let headsign = trip.headsign.as_deref().unwrap_or("");
                let local = wait_end.with_timezone(&Toronto);
                let live_tag = if next.live {
                    match next.delay_s {
                        d if d >= 60 => format!(" (live, {} min late)", (d + 30) / 60),
                        d if d <= -60 => format!(" (live, {} min early)", (-d + 30) / 60),
                        _ => " (live, on time)".to_string(),
                    }
                } else {
                    " (scheduled)".to_string()
                };
                if headsign.is_empty() {
                    format!("Next {} departs at {}{}", short, local.format("%H:%M"), live_tag)
                } else {
                    format!(
                        "Next {} {} departs at {}{}",
                        short,
                        headsign,
                        local.format("%H:%M"),
                        live_tag
                    )
                }
            } else {
                "Wait for connection".into()
            }
        }
        LegKind::Shuttle => "Wait for the replacement shuttle bus (timing estimated)".into(),
        _ => "Wait".into(),
    };

    // At the origin the wait is avoidable: tell the user when they can leave.
    if leave_in_s >= 60 {
        reason.push_str(&format!(
            ". You can leave about {} min later and still catch it",
            (leave_in_s + 30) / 60
        ));
    }

    WaitLeg {
        at: stop_to_info(stop),
        depart_at: wait_start,
        arrive_at: wait_end,
        // FIX: only the time actually spent standing at the stop counts as
        // waiting. The "leave about N min later" slack is time the user can
        // spend at home, not at the stop. Without this subtraction the
        // near-stop journey looks like it waits 190 s longer than the
        // far-stop journey, so the scorer picks the far stop to "save" wait
        // time — while making the user walk further for the same bus.
        duration_s: next
            .depart_s
            .saturating_sub(prev_arrive_s)
            .saturating_sub(leave_in_s),
        reason,
    }
}

fn compute_intermediate_stops(
    graph: &Graph,
    trip_idx: u32,
    leg: &JourneyLeg,
    depart_at: DateTime<Utc>,
) -> Vec<IntermediateStop> {
    let trip_stops = graph.trip_stops(trip_idx);

    let from_pos = trip_stops.iter().position(|ts| ts.stop_idx == leg.from_stop);
    let to_pos = trip_stops.iter().position(|ts| ts.stop_idx == leg.to_stop);

    let (Some(from_pos), Some(to_pos)) = (from_pos, to_pos) else {
        return Vec::new();
    };
    if from_pos >= to_pos {
        return Vec::new();
    }

    let base_dep_s = trip_stops[from_pos].departure_s.unwrap_or(0);

    let mut out = Vec::with_capacity(to_pos - from_pos - 1);
    for ts in &trip_stops[from_pos + 1..to_pos] {
        let stop = &graph.stops[ts.stop_idx as usize];
        let stop_dep_s = ts.departure_s.unwrap_or(base_dep_s);
        let delta = stop_dep_s.saturating_sub(base_dep_s).max(0) as u32;
        let offset_s = leg.depart_s + delta;
        let t = depart_at + Duration::seconds(offset_s as i64);

        out.push(IntermediateStop {
            stop_id: stop.stop_id.clone(),
            name: stop.name.clone(),
            arrive_at: t,
            depart_at: t,
            stop_sequence: ts.stop_sequence,
        });
    }
    out
}

fn stop_to_info(s: &crate::graph::types::Stop) -> StopInfo {
    StopInfo {
        stop_id: s.stop_id.clone(),
        name: s.name.clone(),
        lat: s.lat,
        lon: s.lon,
        wheelchair_boarding: s.wheelchair_boarding,
        parent_station: s.parent_station.clone(),
    }
}

fn lookup_transfer_m(graph: &Graph, from_stop: u32, to_stop: u32) -> Option<f64> {
    let entries = graph.transfer_table.from.get(from_stop as usize)?;
    entries
        .iter()
        .find(|e| e.to == to_stop)
        .map(|e| e.base_m as f64)
}

fn lookup_is_station(graph: &Graph, from_stop: u32, to_stop: u32) -> bool {
    graph
        .transfer_table
        .from
        .get(from_stop as usize)
        .map_or(false, |v| v.iter().any(|e| e.to == to_stop && e.is_station))
}

fn lookup_walk_shape(graph: &Graph, from_stop: u32, to_stop: u32) -> Option<Vec<[f64; 2]>> {
    let from_id = &graph.stops[from_stop as usize].stop_id;
    let to_id = &graph.stops[to_stop as usize].stop_id;
    graph
        .walk_shapes
        .get(&(from_id.clone(), to_id.clone()))
        .map(|arc| (**arc).clone())
}

fn lookup_walk_meta<'a>(
    graph: &'a Graph,
    from_stop: u32,
    to_stop: u32,
) -> Option<&'a WalkMeta> {
    let from_id = &graph.stops[from_stop as usize].stop_id;
    let to_id = &graph.stops[to_stop as usize].stop_id;
    graph.walk_meta.get(&(from_id.clone(), to_id.clone()))
}

/// Slice a pattern's shape polyline between two stops on a transit leg.
///
/// `pattern_shape_positions[i].0` = shape vertex index at pattern stop i.
/// We use `.0` for both endpoints — that lands exactly at `to_stop`'s vertex.
fn slice_transit_shape(
    graph: &Graph,
    trip_idx: u32,
    from_stop_idx: u32,
    to_stop_idx: u32,
) -> Option<Vec<[f64; 2]>> {
    let trip = &graph.trips[trip_idx as usize];
    let pattern = &graph.patterns[trip.pattern_idx as usize];
    let shape = graph.pattern_shapes.get(&pattern.pattern_id)?;
    let (base, len) = graph.pattern_stops_range[trip.pattern_idx as usize];

    let mut from_ord: Option<u32> = None;
    let mut to_ord: Option<u32> = None;
    for i in 0..len {
        let ps = &graph.pattern_stops_flat[(base + i) as usize];
        if ps.stop_idx == from_stop_idx { from_ord = Some(i); }
        if ps.stop_idx == to_stop_idx { to_ord = Some(i); break; }
    }
    let (from_ord, to_ord) = (from_ord?, to_ord?);
    if from_ord >= to_ord { return None; }

    let (start, _) = graph.pattern_shape_positions[(base + from_ord) as usize];
    let (end, _)   = graph.pattern_shape_positions[(base + to_ord)   as usize];

    let lo = start as usize;
    
    // +1 includes the final vertex so we capture the end of the track segment
    let hi = (end as usize + 1).min(shape.len());
    
    if hi <= lo + 1 {
        return None;
    }

    // 1. Extract the raw GTFS shape slice
    let mut pts: Vec<[f64; 2]> = shape[lo..hi].iter().map(|p| [p[0], p[1]]).collect();

    // 2. Force the shape to connect perfectly to the platforms
    let from_stop = &graph.stops[from_stop_idx as usize];
    let to_stop = &graph.stops[to_stop_idx as usize];

    // Snap the first point to the boarding platform
    if let Some(first) = pts.first_mut() {
        *first = [from_stop.lat, from_stop.lon];
    }
    
    // Snap the last point to the alighting platform
    if let Some(last) = pts.last_mut() {
        *last = [to_stop.lat, to_stop.lon];
    }

    Some(pts)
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