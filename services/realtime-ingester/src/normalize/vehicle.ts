// Vehicle-position normalization: removes placeholder values and flags unusable rows. Pure.
import type { ParsedVehicle } from '../decode/types.js';
import { tripStateOf, type TripState } from './trip.js';

export interface NormalizedVehicle extends ParsedVehicle {
  /** Seconds between the vehicle's own timestamp and now; null when it has no usable timestamp. */
  ts_age_s: number | null;
  trip_state: TripState;
}

/** Agencies whose bearing/speed/congestion are constants, not measurements (GO: always 0). */
const PLACEHOLDER_MOTION = new Set(['go']);
/** Agencies whose occupancy is a constant placeholder. */
const NO_OCCUPANCY = new Set(['go']);
const MAX_FUTURE_TS_MS = 120_000;
const MAX_SPEED_MPS = 45; // 162 km/h: nothing in this network goes faster

// Occupancy is stored on the TTC scale: 0 = seats available, 2 = limited (few seats or
// standing room), 5 = crowded or full, NULL = unknown. Raw GTFS-RT OccupancyStatus in, scale out.
function normalizeOccupancy(source: string, v: number | null): number | null {
  if (v == null || NO_OCCUPANCY.has(source)) return null;
  switch (v) {
    case 0: case 1: return 0;
    case 2: case 3: return 2;
    case 4: case 5: case 6: return 5;
    default: return null;
  }
}

export function normalizeVehicle(source: string, v: ParsedVehicle, nowMs: number = Date.now()): NormalizedVehicle {
  const posOk =
    v.lat != null && v.lon != null &&
    Number.isFinite(v.lat) && Number.isFinite(v.lon) &&
    Math.abs(v.lat) <= 90 && Math.abs(v.lon) <= 180 &&
    !(v.lat === 0 && v.lon === 0);

  const placeholder = PLACEHOLDER_MOTION.has(source);
  const bearing = !placeholder && v.bearing != null && v.bearing >= 0 && v.bearing <= 360 ? v.bearing : null;
  const speed = !placeholder && v.speed_mps != null && v.speed_mps >= 0 && v.speed_mps <= MAX_SPEED_MPS ? v.speed_mps : null;

  let ts = v.vehicle_ts;
  if (ts && (!Number.isFinite(ts.getTime()) || ts.getTime() - nowMs > MAX_FUTURE_TS_MS)) ts = null;

  return {
    ...v,
    lat: posOk ? v.lat : null,
    lon: posOk ? v.lon : null,
    bearing: posOk ? bearing : null,
    speed_mps: posOk ? speed : null,
    occupancy: normalizeOccupancy(source, v.occupancy),
    congestion_level: placeholder ? null : v.congestion_level,
    vehicle_ts: ts,
    ts_age_s: ts ? Math.max(0, Math.round((nowMs - ts.getTime()) / 1000)) : null,
    trip_state: tripStateOf(v.schedule_relationship),
  };
}
