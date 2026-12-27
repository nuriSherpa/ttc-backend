import { parentPort } from 'node:worker_threads';
import GtfsRealtimeBindings from 'gtfs-realtime-bindings';
import type {
  ParsedVehicle,
  ParsedTrip,
  ParsedAlert,
  ParsedTripStop,
  DecodedFeed,
} from './types.js';

const { transit_realtime } = GtfsRealtimeBindings as unknown as {
  transit_realtime: typeof import('gtfs-realtime-bindings').transit_realtime;
};

type Input = {
  kind: 'vehicles' | 'trips' | 'alerts';
  bytes: Uint8Array;
};

function toDate(seconds: number | Long | null | undefined): Date | null {
  if (seconds == null) return null;

  const n = typeof seconds === 'number' ? seconds : Number(seconds);

  if (!Number.isFinite(n) || n <= 0) return null;

  return new Date(n * 1000);
}

function validateFeed(feed: any, kind: Input['kind']): void {
  if (!feed || !feed.header) {
    throw new Error(`${kind}: missing GTFS-Realtime feed header`);
  }

  if (
    typeof feed.header.gtfsRealtimeVersion !== 'string' ||
    !feed.header.gtfsRealtimeVersion.trim()
  ) {
    throw new Error(`${kind}: missing GTFS-Realtime version`);
  }

  // GTFS-Realtime Incrementality:
  // FULL_DATASET = 0
  // DIFFERENTIAL = 1
  //
  // A differential feed cannot be used as a complete database snapshot.
  const incrementality = feed.header.incrementality ?? 0;

  if (incrementality !== 0) {
    throw new Error(`${kind}: differential GTFS-Realtime feed rejected; expected FULL_DATASET`);
  }

  if (!Array.isArray(feed.entity)) {
    throw new Error(`${kind}: invalid or missing feed entity array`);
  }

  if (kind !== 'alerts') return;

  const seen = new Set<string>();

  for (const entity of feed.entity) {
    if (!entity || typeof entity.id !== 'string' || !entity.id.trim()) {
      throw new Error('alerts: entity with missing or invalid ID');
    }

    if (entity.isDeleted === true) {
      throw new Error(`alerts: deleted entity ${entity.id} found in FULL_DATASET feed`);
    }

    if (!entity.alert) {
      throw new Error(`alerts: entity ${entity.id} has no alert payload`);
    }

    if (seen.has(entity.id)) {
      throw new Error(`alerts: duplicate alert ID ${entity.id}`);
    }

    seen.add(entity.id);
  }
}

function pickTranslation(t: any): string | null {
  if (!t?.translation?.length) return null;

  const en = t.translation.find((x: any) => x.language === 'en' || !x.language);

  const chosen = en ?? t.translation[0];

  return chosen?.text ?? null;
}

function decodeVehicles(feed: any): ParsedVehicle[] {
  const out: ParsedVehicle[] = [];

  for (const entity of feed.entity ?? []) {
    const v = entity.vehicle;

    if (!v) continue;

    out.push({
      vehicle_id: v.vehicle?.id ?? entity.id,
      trip_id: v.trip?.tripId ?? null,
      route_id: v.trip?.routeId ?? null,
      direction_id:
        v.trip?.directionId === 0 || v.trip?.directionId === 1 ? v.trip.directionId : null,
      schedule_relationship: v.trip?.scheduleRelationship ?? null,
      lat: v.position?.latitude ?? null,
      lon: v.position?.longitude ?? null,
      bearing: v.position?.bearing ?? null,
      speed_mps: v.position?.speed ?? null,
      current_stop_id: v.stopId || null, // unsent reads as ""
      // An unsent field reads as 0 from the prototype, so test whether the feed sent it.
      current_stop_sequence: Object.prototype.hasOwnProperty.call(v, 'currentStopSequence')
        ? v.currentStopSequence
        : null,
      current_status: v.currentStatus ?? null,
      occupancy: Object.prototype.hasOwnProperty.call(v, 'occupancyStatus')
        ? v.occupancyStatus
        : null,
      vehicle_ts: toDate(v.timestamp),
      vehicle_label: v.vehicle?.label ?? null,
      start_date: v.trip?.startDate ?? null,
      congestion_level: v.congestionLevel ?? null,
    });
  }

  return out;
}

function decodeTrips(feed: any): ParsedTrip[] {
  const byTripId = new Map<string, ParsedTrip>();

  for (const entity of feed.entity ?? []) {
    const tu = entity.tripUpdate;

    if (!tu?.trip?.tripId) continue;

    const stops: ParsedTripStop[] = [];

    for (const stu of tu.stopTimeUpdate ?? []) {
      if (stu.stopSequence == null || !stu.stopId) continue;

      stops.push({
        stop_sequence: stu.stopSequence,
        stop_id: stu.stopId,
        arrival_time: toDate(stu.arrival?.time),
        departure_time: toDate(stu.departure?.time),
        is_skipped: stu.scheduleRelationship === 1,
      });
    }

    const candidate: ParsedTrip = {
      trip_id: tu.trip.tripId,
      route_id: tu.trip.routeId ?? null,
      direction_id:
        tu.trip.directionId === 0 || tu.trip.directionId === 1 ? tu.trip.directionId : null,
      schedule_relationship: tu.trip.scheduleRelationship ?? null,
      start_date: tu.trip.startDate ?? null,
      vehicle_id: tu.vehicle?.id ?? null,
      timestamp: toDate(tu.timestamp),
      stops,
    };

    const existing = byTripId.get(candidate.trip_id);

    if (!existing) {
      byTripId.set(candidate.trip_id, candidate);
      continue;
    }

    const isScheduled = (r: number | null) => r === 0;

    if (
      isScheduled(candidate.schedule_relationship) &&
      !isScheduled(existing.schedule_relationship)
    ) {
      byTripId.set(candidate.trip_id, candidate);
    } else if (
      isScheduled(existing.schedule_relationship) &&
      !isScheduled(candidate.schedule_relationship)
    ) {
      // Keep existing scheduled trip.
    } else if (candidate.stops.length > existing.stops.length) {
      byTripId.set(candidate.trip_id, candidate);
    }
  }

  return Array.from(byTripId.values());
}

function decodeAlerts(feed: any): ParsedAlert[] {
  const out: ParsedAlert[] = [];

  for (const entity of feed.entity ?? []) {
    const a = entity.alert;

    // validateFeed() already guarantees these fields.
    if (!a) {
      throw new Error(`alerts: missing payload for ${entity.id}`);
    }

    const seen = new Set<string>();
    const entities: ParsedAlert['informed_entities'] = [];

    for (const ie of a.informedEntity ?? []) {
      const key = [
        ie.agencyId ?? '',
        ie.routeId ?? '',
        ie.routeType ?? '',
        ie.directionId ?? '',
        ie.trip?.tripId ?? '',
        ie.stopId ?? '',
      ].join('|');

      if (seen.has(key)) continue;

      seen.add(key);

      entities.push({
        agency_id: ie.agencyId ?? null,
        route_id: ie.routeId ?? null,
        route_type: Object.prototype.hasOwnProperty.call(ie, 'routeType') ? ie.routeType : null,
        direction_id: Object.prototype.hasOwnProperty.call(ie, 'directionId')
          ? ie.directionId
          : null,
        trip_id: ie.trip?.tripId ?? null,
        stop_id: ie.stopId ?? null,
      });
    }

    const periods: ParsedAlert['active_periods'] = (a.activePeriod ?? []).map((p: any) => ({
      start_at: toDate(p.start),
      end_at: toDate(p.end),
    }));

    out.push({
      alert_id: entity.id,
      cause: a.cause ?? null,
      effect: a.effect ?? null,
      severity_level: a.severityLevel ?? null,
      header_text: pickTranslation(a.headerText),
      description_text: pickTranslation(a.descriptionText),
      tts_header_text: pickTranslation(a.ttsHeaderText),
      tts_description_text: pickTranslation(a.ttsDescriptionText),
      url: pickTranslation(a.url),
      active_periods: periods,
      informed_entities: entities,
    });
  }

  return out;
}

parentPort?.on('message', (input: Input) => {
  try {
    const feed = transit_realtime.FeedMessage.decode(input.bytes);

    validateFeed(feed, input.kind);

    // ← NEW: surface the feed's own header timestamp so cycle.ts can
    //   detect frozen feeds (TTC's alerts endpoint is known to freeze while
    //   still returning HTTP 200 with valid-looking entities).
    const headerDate = toDate(feed.header.timestamp);
    const headerTsMs = headerDate ? headerDate.getTime() : null;

    let entities: DecodedFeed['entities'];

    switch (input.kind) {
      case 'vehicles':
        entities = decodeVehicles(feed);
        break;

      case 'trips':
        entities = decodeTrips(feed);
        break;

      case 'alerts':
        entities = decodeAlerts(feed);
        break;
    }

    parentPort!.postMessage({
      ok: true,
      kind: input.kind,
      entities,
      header_ts_ms: headerTsMs, // ← NEW
    });
  } catch (err) {
    parentPort!.postMessage({
      ok: false,
      error: err instanceof Error ? err.message : String(err),
    });
  }
});
