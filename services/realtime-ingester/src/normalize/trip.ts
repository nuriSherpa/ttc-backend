// Trip-update normalization: one vocabulary for every agency. Pure functions, no I/O.
import type { ParsedTripStop } from '../decode/types.js';

export type TripState =
  | 'scheduled' | 'added' | 'unscheduled' | 'canceled' | 'replacement' | 'duplicated' | 'deleted' | 'new' | 'unknown';

/**
 * TripDescriptor.ScheduleRelationship. Note the numbering: 4 is unused, REPLACEMENT is 5,
 * DUPLICATED 6, DELETED 7, NEW 8. Unset means SCHEDULED.
 */
export function tripStateOf(rel: number | null | undefined): TripState {
  switch (rel) {
    case null: case undefined: case 0: return 'scheduled';
    case 1: return 'added';
    case 2: return 'unscheduled';
    case 3: return 'canceled';
    case 5: return 'replacement';
    case 6: return 'duplicated';
    case 7: return 'deleted';
    case 8: return 'new';
    default: return 'unknown';
  }
}

/** A trip the router must not board. */
export const isCancelledState = (s: TripState): s is 'canceled' | 'deleted' =>
  s === 'canceled' || s === 'deleted';

export type StopKind = 'timed' | 'skipped' | 'no_data';

/** Skipped stops often carry no time (MiWay); NO_DATA stops carry none by definition. */
export function stopKind(s: ParsedTripStop): StopKind {
  if (s.is_skipped) return 'skipped';
  return s.arrival_time || s.departure_time ? 'timed' : 'no_data';
}

/**
 * The time to compare with the static departure: departure when the feed gives one, else
 * arrival (last stop of a trip, TTC). Arrival-only feeds are the common case.
 */
export const predictedOf = (s: ParsedTripStop): Date | null => s.departure_time ?? s.arrival_time ?? null;

/** 0..1 trust in a live prediction: a vehicle actually reporting beats a schedule echo. */
export const etaConfidence = (hasLiveVehicle: boolean): number => (hasLiveVehicle ? 0.95 : 0.6);
export const PROPAGATED_CONFIDENCE = 0.5;
