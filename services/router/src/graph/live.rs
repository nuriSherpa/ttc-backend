//! Layer 10 — live delay cache from the ingester's Redis snapshot `router:live`.
//!
//! Loads predicted arrival times into a hash map refreshed every 30s from
//! `AppState`. RAPTOR consumes it at board-decision time to reflect real
//! arrival times instead of schedule.
//!
//! `predicted_at` is authoritative — `delay_s` and `scheduled_at` are NULL
//! in the current ingestor, so we compare `predicted_at` directly against
//! the scheduled departure from `ref.departures`.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use redis::aio::ConnectionManager;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use tracing::info;

use super::types::days_from_epoch;
use super::Graph;
use crate::raptor::scan::LiveBounds;

/// Ignore live predictions whose delta from schedule exceeds 1 hour —
/// almost certainly bad data (wrong service_date, feed glitch, overnight).
pub const MAX_LIVE_DELTA_S: i64 = 3600;

/// Ignore live predictions whose absolute time is more than 5 min in the
/// past (relative to the real clock, not the requested departure).
pub const MAX_LIVE_STALENESS_S: i64 = 300;

pub const SNAPSHOT_KEY: &str = "router:live";
const SNAPSHOT_VERSION: u32 = 1;

#[derive(Deserialize)]
struct Snapshot {
    v: u32,
    /// When the ingester read the data (epoch ms).
    at: i64,
    /// (trip_id, service_date, stop_sequence, predicted_at ms, is_skipped)
    eta: Vec<(String, String, i32, Option<i64>, bool)>,
    /// (trip_id, service_date)
    cancelled: Vec<(String, String)>,
}

fn from_ms(ms: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_millis_opt(ms).single()
}

/// If the cache is older than this, the refresh task is probably dead:
/// stop trusting it and fall back to schedule (with a visible notice).
pub const MAX_CACHE_AGE_S: i64 = 300;

/// Live data is only meaningful for departures close to "now".
pub const LIVE_USE_WINDOW_S: i64 = 2 * 3600;

/// The ingester stamps many rows with the wrong `service_date` (about 64% of
/// rows carry yesterday's date while predicting this evening). Predictions
/// are therefore keyed WITHOUT the date; the |predicted - scheduled| <= 1h
/// guard in round.rs rejects any match that is really from another day.
const DAY_AGNOSTIC: i32 = 0;

/// Not an error: the user asked for a time far from now.
pub const REASON_NOT_NEAR_NOW: &str = "departure_not_near_now";

#[derive(Debug)]
pub struct LiveDelays {
    /// Feed version this cache was built against. If it doesn't match
    /// `graph.feed_version`, treat cache as empty — `trip_idx` values
    /// are only stable within one feed version.
    pub feed_version: String,
    pub graph_loaded_at: DateTime<Utc>,
    /// `(trip_idx, epoch_day, stop_sequence) -> predicted_at`
    pub map: FxHashMap<(u32, i32, i32), DateTime<Utc>>,
    /// Every `trip_idx` that appears in `map`. Lets the hot loop skip
    /// lookups for the (vast majority of) trips with no live data.
    pub live_trips: FxHashSet<u32>,
    /// `(trip_idx, epoch_day) -> lowest stop_sequence the feed still reports`.
    /// Stops BELOW this have already been served by the vehicle.
    pub first_live_seq: FxHashMap<(u32, i32), i32>,
    /// Trips cancelled in real time: `(trip_idx, epoch_day)`.
    pub cancelled_trips: FxHashSet<(u32, i32)>,
    /// Individual stop calls skipped in real time: `(trip_idx, epoch_day, stop_sequence)`.
    pub skipped_stops: FxHashSet<(u32, i32, i32)>,
    pub loaded_at: DateTime<Utc>,
    pub row_count: usize,
    pub(crate) bounds: Option<LiveBounds>,
}

impl LiveDelays {
    pub fn empty() -> Self {
        Self {
            graph_loaded_at: DateTime::<Utc>::MIN_UTC, feed_version: String::new(),
            map: FxHashMap::default(),
            live_trips: FxHashSet::default(),
            first_live_seq: FxHashMap::default(),
            cancelled_trips: FxHashSet::default(),
            skipped_stops: FxHashSet::default(),
            loaded_at: Utc::now(),
            row_count: 0,
            bounds: None,
        }
    }

    /// `None` means live data may be used for this query; `Some(reason)`
    /// says why the router must fall back to the schedule.
    pub fn unusable_reason(
        &self,
        graph: &Graph,
        depart_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<&'static str> {
        if self.feed_version.is_empty() {
            return Some("live cache is empty or was never loaded");
        }
        if self.graph_loaded_at != graph.loaded_at {
            return Some("live cache feed_version does not match graph feed_version");
        }
        if (now - self.loaded_at).num_seconds() > MAX_CACHE_AGE_S {
            return Some("live cache is stale (is the refresh task running?)");
        }
        if (depart_at - now).num_seconds().abs() > LIVE_USE_WINDOW_S {
            return Some(REASON_NOT_NEAR_NOW);
        }
        None
    }

    #[inline]
    pub fn has_trip(&self, trip_idx: u32) -> bool {
        self.live_trips.contains(&trip_idx)
    }

    #[inline]
    pub fn get(
        &self,
        trip_idx: u32,
        _epoch_day: i32,
        stop_sequence: i32,
    ) -> Option<DateTime<Utc>> {
        self.map.get(&(trip_idx, DAY_AGNOSTIC, stop_sequence)).copied()
    }

    /// True when the feed tracks this trip and no longer reports this stop:
    /// the vehicle already left it (possibly earlier than scheduled).
    #[inline]
    pub fn already_passed(&self, trip_idx: u32, _epoch_day: i32, stop_sequence: i32) -> bool {
        self.first_live_seq
            .get(&(trip_idx, DAY_AGNOSTIC))
            .map_or(false, |&first| stop_sequence < first)
    }

    #[inline]
    pub fn is_cancelled(&self, trip_idx: u32, epoch_day: i32) -> bool {
        self.cancelled_trips.contains(&(trip_idx, epoch_day))
    }

    #[inline]
    pub fn is_skipped(&self, trip_idx: u32, _epoch_day: i32, stop_sequence: i32) -> bool {
        self.skipped_stops
            .contains(&(trip_idx, DAY_AGNOSTIC, stop_sequence))
    }
}

pub async fn load(redis: &ConnectionManager, graph: &Graph) -> anyhow::Result<LiveDelays> {
    // A missing key is an error so the caller keeps its previous cache, which then ages out.
    let snap: Snapshot = crate::db::redis::get_json(redis, SNAPSHOT_KEY)
        .await
        .context("reading router:live")?
        .context("router:live is missing (is the ingester publishing?)")?;
    anyhow::ensure!(snap.v == SNAPSHOT_VERSION, "router:live has version {}", snap.v);
    // Age is measured from when the data was read, not from when we fetched it.
    let loaded_at = from_ms(snap.at).context("router:live has a bad timestamp")?;

    let rows: Vec<(String, i32, Option<DateTime<Utc>>, bool)> = snap
        .eta
        .into_iter()
        .map(|(trip, _date, seq, p, skipped)| (trip, seq, p.and_then(from_ms), skipped))
        .collect();
    let cancelled_rows: Vec<(String, NaiveDate)> = snap
        .cancelled
        .into_iter()
        .filter_map(|(trip, d)| Some((trip, NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok()?)))
        .collect();

    let mut map: FxHashMap<(u32, i32, i32), DateTime<Utc>> =
        FxHashMap::with_capacity_and_hasher(rows.len(), Default::default());
    let mut live_trips: FxHashSet<u32> = FxHashSet::default();
    let mut first_live_seq: FxHashMap<(u32, i32), i32> = FxHashMap::default();
    let mut skipped_stops: FxHashSet<(u32, i32, i32)> = FxHashSet::default();
    let mut unresolved = 0usize;

    for (trip_id, stop_sequence, predicted_at, is_skipped) in &rows {
        let Some(&trip_idx) = graph.trip_idx_by_id.get(trip_id) else {
            unresolved += 1;
            continue;
        };
        let day = DAY_AGNOSTIC;

        first_live_seq
            .entry((trip_idx, day))
            .and_modify(|m| {
                if *stop_sequence < *m {
                    *m = *stop_sequence;
                }
            })
            .or_insert(*stop_sequence);

        if *is_skipped {
            skipped_stops.insert((trip_idx, day, *stop_sequence));
        } else if let Some(p) = predicted_at {
            map.insert((trip_idx, day, *stop_sequence), *p);
            live_trips.insert(trip_idx);
        }
    }

    let mut cancelled_trips: FxHashSet<(u32, i32)> =
        FxHashSet::with_capacity_and_hasher(cancelled_rows.len(), Default::default());
    let mut cancelled_unresolved = 0usize;
    for (trip_id, service_date) in &cancelled_rows {
        if let Some(&trip_idx) = graph.trip_idx_by_id.get(trip_id) {
            cancelled_trips.insert((trip_idx, days_from_epoch(*service_date)));
        } else {
            cancelled_unresolved += 1;
        }
    }

    info!(
        rows = rows.len(),
        resolved_predictions = map.len(),
        unresolved,
        live_trips = live_trips.len(),
        skipped_resolved = skipped_stops.len(),
        cancelled_rows = cancelled_rows.len(),
        cancelled_resolved = cancelled_trips.len(),
        cancelled_unresolved,
        "live delays loaded"
    );

    let mut snapshot = LiveDelays {
        graph_loaded_at: graph.loaded_at, feed_version: graph.feed_version.clone(),
        row_count: map.len(),
        map,
        live_trips,
        first_live_seq,
        cancelled_trips,
        skipped_stops,
        loaded_at,
        bounds: None,
    };
    snapshot.bounds = graph.lines.live_bounds(&snapshot);
    Ok(snapshot)
}