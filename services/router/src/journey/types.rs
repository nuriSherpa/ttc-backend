//! Layer 6 — production JSON shapes for journey assembly.
//!
//! These types are the API-facing response format, distinct from the raw
//! `raptor::raptor::Journey` (which uses `depart_s: u32` offsets and
//! `stop_idx: u32`). Assembly converts one into the other.

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::walk::types::WalkBreakdown;

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_zero_i32(n: &i32) -> bool {
    *n == 0
}
fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

/// Top-level response for a single journey.
///
/// `total_seconds == total_transit_seconds + total_wait_seconds
///                  + total_walk_seconds` (plus any dwells, empty for Layer 6).
#[derive(Debug, Clone, Serialize)]
pub struct JourneyResponse {
    /// How long the rider can leave later and still catch the first vehicle.
    #[serde(skip_serializing_if = "is_zero_u32", default)]
    pub lead_s: u32,
    pub legs: Vec<ResponseLeg>,

    pub depart_at: DateTime<Utc>,
    pub arrive_at: DateTime<Utc>,
    pub total_seconds: u32,

    // Category totals — always sum to total_seconds (Layer 6: no dwells).
    pub total_transit_seconds: u32,
    pub total_wait_seconds: u32,
    pub total_walk_seconds: u32,

    pub total_walk_m: f64,

    /// RAPTOR's count of transfer-relaxation steps. Includes long
    /// "walks-to-destination-stop" that RAPTOR treats as transfers
    /// (e.g. Test 6's Warden→Roper walk before DestWalk). Use for
    /// diagnostics only — prefer `real_transfers` for scoring/display.
    pub num_transfers: u8,

    /// Real transfers = (number of Transit legs) - 1.
    ///
    /// Definitionally correct: every Transit leg after the first
    /// required a transfer to reach. Independent of how RAPTOR
    /// structures the intermediate walk legs, so it survives any
    /// change to transfer-table behavior. This is what scoring uses.
    pub real_transfers: u8,

    /// Empty until Layer 6.5 (waypoints).
    pub waypoint_arrivals: Vec<WaypointArrival>,

    /// Alert notices scoped to the routes/shuttles this journey actually uses.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub warnings: Vec<String>,

    /// Whole-route polyline: all leg shapes concatenated in order.
    /// Empty vec means no shape data — frontend can fall back to
    /// drawing straight lines between leg endpoints.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub geometry: Vec<[f64; 2]>,
}

/// One leg of the journey, tagged with `"kind"` in JSON.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResponseLeg {
    Walk(WalkLeg),
    Transit(TransitLeg),
    Wait(WaitLeg),
    #[allow(dead_code)] // Layer 6.5 (waypoints)
    Dwell(DwellLeg),
}

/// Which role this walk plays in the journey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WalkKind {
    Origin,
    Transfer,
    Destination,
}

#[derive(Debug, Clone, Serialize)]
pub struct WalkLeg {
    pub walk_kind: WalkKind,
    pub from: Location,
    pub to: Location,
    pub depart_at: DateTime<Utc>,
    pub arrive_at: DateTime<Utc>,
    pub duration_s: u32,
    pub distance_m: f64,
    pub distance_m_straight: f64,
    pub detour_factor: f64,

    /// Full ingredient audit trail when available (origin/dest walks).
    /// Transfer walks are derived from `transfer_table` and carry `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<WalkBreakdown>,

    /// OSM polyline [[lat, lon], ...]. Populated for transfer walks
    /// when ref.walk_pairs.geometry is available; None for origin/dest
    /// walks (the client renders those straight-line).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<Vec<[f64; 2]>>,

    /// Walker flags: "mostly_unreliable", "detour", "far_snap",
    /// "disconnected_fallback". Only set on transfer walks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<Vec<String>>,

    /// % of the walk that traverses unreliable infrastructure.
    /// Only set on transfer walks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreliable_pct: Option<f32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransitLeg {
    /// GTFS trip wheelchair_accessible: 1 yes, 2 no, 0/None unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wheelchair: Option<i16>,
    /// Boarding time came from a live prediction.
    #[serde(skip_serializing_if = "is_false", default)]
    pub live: bool,
    /// Live boarding time minus scheduled, seconds (late is positive).
    #[serde(skip_serializing_if = "is_zero_i32", default)]
    pub delay_s: i32,
    /// Static timetable pattern; the client slices its shape with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern_id: Option<String>,
    /// The next trips of the same route (filled for the final journeys only).
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub next: Vec<crate::journey::next_dep::NextDep>,
    pub route: RouteInfo,
    pub trip_id: String,
    pub headsign: String,
    pub from_stop: StopInfo,
    pub to_stop: StopInfo,
    pub depart_at: DateTime<Utc>,
    pub arrive_at: DateTime<Utc>,
    pub duration_s: u32,
    pub intermediate_stops: Vec<IntermediateStop>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<Vec<[f64; 2]>>,

    /// Live crowding for the vehicle, only for imminent departures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occupancy: Option<Occupancy>,

    /// Historical on-time score (0-100) for this route at this hour.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reliability_pct: Option<f32>,


        /// Service alerts for this leg's route, evaluated at this leg's time.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub alerts: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Occupancy {
    pub status: String,
    pub level: u8,
    pub as_of: DateTime<Utc>,
}

/// A wait at a stop between two legs.
///
/// Field names match `WalkLeg`/`TransitLeg` for uniform client handling:
/// `depart_at` is when the wait begins (previous leg's arrival),
/// `arrive_at` is when the wait ends (next leg's departure).
#[derive(Debug, Clone, Serialize)]
pub struct WaitLeg {
    pub at: StopInfo,
    pub depart_at: DateTime<Utc>,
    pub arrive_at: DateTime<Utc>,
    pub duration_s: u32,
    /// Human-readable reason, e.g. "Next 68 Warden Station departs at 00:07".
    pub reason: String,
}

/// A dwell at a user waypoint (Layer 6.5). Not emitted yet.
#[derive(Debug, Clone, Serialize)]
pub struct DwellLeg {
    pub at: Location,
    pub label: String,
    pub arrive_at: DateTime<Utc>,
    pub depart_at: DateTime<Utc>,
    pub duration_s: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Location {
    pub lat: f64,
    pub lon: f64,
    pub label: String,
    pub stop_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StopInfo {
    pub stop_id: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub wheelchair_boarding: Option<i16>,
    pub parent_station: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RouteInfo {
    pub route_id: String,
    pub short_name: String,
    pub long_name: String,
    pub color: String,
    pub text_color: String,
    pub route_type: i16,
}

#[derive(Debug, Clone, Serialize)]
pub struct IntermediateStop {
    pub stop_id: String,
    pub name: String,
    /// Arrival and departure coincide in the current schema (only
    /// `TripStop.departure_s` is loaded); they can diverge later if
    /// `arrival_s` is added.
    pub arrive_at: DateTime<Utc>,
    pub depart_at: DateTime<Utc>,
    pub stop_sequence: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct WaypointArrival {
    pub label: String,
    pub arrive_at: DateTime<Utc>,
    pub depart_at: DateTime<Utc>,
    pub dwell_s: u32,
}