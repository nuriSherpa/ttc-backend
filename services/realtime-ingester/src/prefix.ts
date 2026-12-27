import type { ParsedVehicle, ParsedTrip, ParsedAlert } from './decode/types.js';

const p = (prefix: string, v: string | null | undefined): string | null => (v ? prefix + v : null);

export function prefixVehicles(prefix: string, rows: ParsedVehicle[]): ParsedVehicle[] {
  return rows.map((v) => ({
    ...v,
    vehicle_id: prefix + v.vehicle_id,
    trip_id: p(prefix, v.trip_id),
    route_id: p(prefix, v.route_id),
    current_stop_id: p(prefix, v.current_stop_id),
  }));
}

export function prefixTrips(prefix: string, rows: ParsedTrip[]): ParsedTrip[] {
  return rows.map((t) => ({
    ...t,
    trip_id: prefix + t.trip_id,
    route_id: p(prefix, t.route_id),
    vehicle_id: p(prefix, t.vehicle_id),
    stops: t.stops.map((s) => ({ ...s, stop_id: prefix + s.stop_id })),
  }));
}

export function prefixAlerts(prefix: string, rows: ParsedAlert[]): ParsedAlert[] {
  return rows.map((a) => ({
    ...a,
    source_alert_id: a.alert_id,
    alert_id: prefix + a.alert_id,
    informed_entities: a.informed_entities.map((e) => ({
      ...e, // agency_id stays as the feed published it
      route_id: p(prefix, e.route_id),
      trip_id: p(prefix, e.trip_id),
      stop_id: p(prefix, e.stop_id),
    })),
  }));
}
