import type { FastifyRequest, FastifyReply } from 'fastify';
import { getRedis } from '../lib/redis';

interface LegReq {
  idx: number;
  from_stop?: string;
  to_stop?: string;
  route_id?: string;
  route_short_name?: string;
  trip_id?: string;
  scheduled_depart_at?: string;
  scheduled_arrive_at?: string;
}

type Source = 'LIVE' | 'EST' | 'SCHED' | 'MISSING';

interface TimeSide {
  predicted_at: string | null;
  scheduled_at: string | null;
  delta_s: number | null;
  source: Source;
  vehicle_id?: string | null;
  headsign?: string | null;
  stops_away?: number | null;
}

interface LegRes extends LegReq {
  depart: TimeSide;
  arrive: TimeSide;
}

interface RedisArrival {
  route?: string;
  route_id?: string;
  route_short_name?: string;
  headsign?: string;
  at?: number | string;
  predicted_at?: string | number;
  scheduled_at?: string;
  src?: string;
  source?: string;
  vehicle?: string;
  vehicle_id?: string;
  trip_id?: string;
  stops_away?: number;
}

const ARRIVAL_PREFIX = process.env.REDIS_ARRIVAL_PREFIX || 'arr:';

function normalizeRoute(value: string | null | undefined): string {
  return String(value || '')
    .toUpperCase()
    .replace(/[^A-Z0-9]/g, '');
}

function parseArrivals(raw: string | null): RedisArrival[] {
  if (!raw) return [];

  try {
    const value = JSON.parse(raw);

    if (Array.isArray(value)) return value;

    if (Array.isArray(value.arr)) return value.arr;
    if (Array.isArray(value.arrivals)) return value.arrivals;
    if (Array.isArray(value.data)) return value.data;
    if (Array.isArray(value.list)) return value.list;

    return [];
  } catch (error) {
    console.error('[LiveLegs] Invalid Redis arrival JSON:', error);
    return [];
  }
}

function toISO(value: string | number | null | undefined): string | null {
  if (value == null || value === '') return null;

  // The ingestor publishes Unix timestamps in seconds.
  if (typeof value === 'number' || /^\d+$/.test(String(value))) {
    const timestamp = Number(value);
    const date = new Date(timestamp < 100000000000 ? timestamp * 1000 : timestamp);

    return Number.isFinite(date.getTime()) ? date.toISOString() : null;
  }

  const date = new Date(value);

  return Number.isFinite(date.getTime()) ? date.toISOString() : null;
}

function normalizeSource(value: string | undefined): Source {
  const source = String(value || '').toLowerCase();

  if (source === 'live') return 'LIVE';
  if (source === 'est' || source === 'estimated') return 'EST';
  if (source === 'sched' || source === 'scheduled') return 'SCHED';

  return 'SCHED';
}

function pickPredicted(arrival: RedisArrival): string | null {
  return toISO(arrival.predicted_at ?? arrival.at);
}

function pickScheduled(arrival: RedisArrival, fallback: string | null): string | null {
  return toISO(arrival.scheduled_at) ?? fallback;
}

function getRouteKeys(leg: LegReq): Set<string> {
  const keys = new Set<string>();

  if (leg.route_id) keys.add(normalizeRoute(leg.route_id));
  if (leg.route_short_name) {
    keys.add(normalizeRoute(leg.route_short_name));
  }

  keys.delete('');

  return keys;
}

function matchArrival(
  arrivals: RedisArrival[],
  tripId: string | undefined,
  routeKeys: Set<string>,
  scheduledAt: string | undefined,
  nowMs: number,
): RedisArrival | null {
  // Exact trip match when the publisher provides trip IDs.
  if (tripId) {
    const byTrip = arrivals.find((arrival) => String(arrival.trip_id || '') === tripId);

    if (byTrip) return byTrip;
  }

  if (!routeKeys.size) return null;

  const target = scheduledAt ? new Date(scheduledAt).getTime() : nowMs;

  let best: RedisArrival | null = null;
  let bestDelta = 20 * 60 * 1000;

  for (const arrival of arrivals) {
    const arrivalRoute = normalizeRoute(
      arrival.route_id ?? arrival.route_short_name ?? arrival.route,
    );

    if (!routeKeys.has(arrivalRoute)) continue;

    const predicted = pickPredicted(arrival);
    if (!predicted) continue;

    const timestamp = new Date(predicted).getTime();
    if (!Number.isFinite(timestamp)) continue;

    const difference = Math.abs(timestamp - target);

    if (difference < bestDelta) {
      bestDelta = difference;
      best = arrival;
    }
  }

  return best;
}

function buildSide(arrival: RedisArrival | null, scheduledFallback: string | null): TimeSide {
  if (!arrival) {
    return {
      predicted_at: null,
      scheduled_at: scheduledFallback,
      delta_s: null,
      source: 'MISSING',
    };
  }

  const predicted = pickPredicted(arrival);
  const scheduled = pickScheduled(arrival, scheduledFallback);

  let delta: number | null = null;

  if (predicted && scheduled) {
    const p = new Date(predicted).getTime();
    const s = new Date(scheduled).getTime();

    if (Number.isFinite(p) && Number.isFinite(s)) {
      delta = Math.round((p - s) / 1000);
    }
  }

  return {
    predicted_at: predicted,
    scheduled_at: scheduled,
    delta_s: delta,
    source: normalizeSource(arrival.source ?? arrival.src),
    vehicle_id: arrival.vehicle_id ?? arrival.vehicle ?? null,
    headsign: arrival.headsign ?? null,
    stops_away: arrival.stops_away ?? null,
  };
}

export const handleLiveLegs = async (req: FastifyRequest, reply: FastifyReply) => {
  try {
    const body = req.body as { legs?: LegReq[] } | undefined;

    const legs = Array.isArray(body?.legs) ? body.legs : [];

    if (!legs.length) {
      return reply.send({
        legs: [],
        now: new Date().toISOString(),
      });
    }

    // Collect all unique stops.
    const stops = new Set<string>();

    for (const leg of legs) {
      if (leg.from_stop) stops.add(String(leg.from_stop));
      if (leg.to_stop) stops.add(String(leg.to_stop));
    }

    // Fetch all Redis arrival records in one MGET.
    const redis = getRedis();

    const stopIds = [...stops];

    const keys = stopIds.map((stopId) => `${ARRIVAL_PREFIX}${stopId}`);

    const values = keys.length ? await redis.mget(...keys) : [];

    // Map Redis records to individual stops.
    const byStop = new Map<string, RedisArrival[]>();

    stopIds.forEach((stopId, index) => {
      byStop.set(stopId, parseArrivals(values[index] ?? null));
    });

    const nowMs = Date.now();

    const output: LegRes[] = legs.map((leg) => {
      const routeKeys = getRouteKeys(leg);

      const fromArrivals = byStop.get(String(leg.from_stop || '')) || [];

      const toArrivals = byStop.get(String(leg.to_stop || '')) || [];

      const fromHit = matchArrival(
        fromArrivals,
        leg.trip_id,
        routeKeys,
        leg.scheduled_depart_at,
        nowMs,
      );

      const toHit = matchArrival(
        toArrivals,
        leg.trip_id,
        routeKeys,
        leg.scheduled_arrive_at,
        nowMs,
      );

      return {
        ...leg,
        depart: buildSide(fromHit, leg.scheduled_depart_at ? toISO(leg.scheduled_depart_at) : null),
        arrive: buildSide(toHit, leg.scheduled_arrive_at ? toISO(leg.scheduled_arrive_at) : null),
      };
    });

    return reply.send({
      legs: output,
      now: new Date(nowMs).toISOString(),
      redis: {
        connected: redis.status === 'ready',
        stops_checked: stops.size,
        records_found: [...byStop.values()].filter((arrivals) => arrivals.length > 0).length,
      },
    });
  } catch (error) {
    req.log.error(error, '[LiveLegs] Failed to fetch Redis arrivals');

    return reply.status(500).send({
      error: 'LIVE_LEGS_ERROR',
      message: 'Unable to retrieve live leg information',
    });
  }
};
