import type { Pool } from 'pg';
import type { Logger } from '../logger.js';

interface LastState {
  trip_id: string | null;
  ordinal: number | null;
  stop_id: string | null;
  seen: number;
}
interface Transition {
  source: string;
  vehicle_id: string;
  trip_id: string;
  route_id: string;
  direction_id: number;
  current_ordinal: number;
  vehicle_ts: Date;
}

const lastState = new Map<string, LastState>(); // key = source|vehicle_id
const PRUNE_SECONDS = 900;
/** A stuck query must not hold up the whole ingest cycle again. */
const STATEMENT_TIMEOUT = '10s';

// The vehicle's current_ordinal comes from ref.trip_stops of ITS OWN trip, so the trip is always
// in static GTFS and the scheduled call is an exact primary-key lookup on
// ref.departures (service_date, trip_id, ordinal). The previous version matched on
// (source, route_id, direction_id, ordinal), which no index covers: it scanned about 40k
// departures per vehicle and took 1-2 minutes per cycle on the full table.
const BATCH_INSERT_SQL = `
  WITH input AS (
    SELECT * FROM unnest(
      $1::text[], $2::text[], $3::text[], $4::int[], $5::int[], $6::timestamptz[], $7::text[]
    ) AS t(vehicle_id, trip_id, route_id, direction_id, current_ordinal, vehicle_ts, source)
  ),
  matched AS (
    SELECT i.source, i.vehicle_id, i.trip_id, i.vehicle_ts,
           d.departs_at, d.route_id, d.direction_id, d.stop_id
    FROM input i
    JOIN LATERAL (
      SELECT d.departs_at, d.route_id, d.direction_id, d.stop_id
      FROM ref.departures d
      WHERE d.service_date = ANY (ARRAY[ops.today() - 1, ops.today()])
        AND d.trip_id      = i.trip_id
        AND d.ordinal      = i.current_ordinal - 1
        -- up to 90 min late or 30 min early. Wide on purpose so real delays are not trimmed;
        -- a wrong service day is about 24 h off, so it still cannot match.
        AND d.departs_at BETWEEN i.vehicle_ts - interval '90 minutes'
                             AND i.vehicle_ts + interval '30 minutes'
      ORDER BY abs(EXTRACT(EPOCH FROM (d.departs_at - i.vehicle_ts)))
      LIMIT 1
    ) d ON true
  )
  INSERT INTO data.delay_observation (
    source, observed_date, hour_bucket, day_of_week,
    route_id, direction_id, trip_id, stop_id,
    scheduled_at, observed_at, delay_seconds, vehicle_id, sample_source
  )
  SELECT
    m.source,
    (m.vehicle_ts AT TIME ZONE 'America/Toronto')::date,
    EXTRACT(HOUR FROM m.vehicle_ts AT TIME ZONE 'America/Toronto')::smallint,
    EXTRACT(DOW  FROM m.vehicle_ts AT TIME ZONE 'America/Toronto')::smallint,
    m.route_id, m.direction_id, m.trip_id, m.stop_id,
    m.departs_at, m.vehicle_ts,
    EXTRACT(EPOCH FROM (m.vehicle_ts - m.departs_at))::int,
    m.vehicle_id,
    CASE WHEN m.source = 'ttc' THEN 'ttc_feed' ELSE 'agency_feed' END
  FROM matched m
  ON CONFLICT (source, trip_id, stop_id, observed_date) DO NOTHING
  RETURNING observation_id
`;

export interface DelayStats {
  transitions: number;
  written: number;
  errors: number;
  ms: number;
}

export async function writeDelays(pg: Pool, log: Logger): Promise<DelayStats> {
  const t0 = Date.now();
  let written = 0;
  let errors = 0;

  // quality = 'ok' means: has position and a matched trip, and the vehicle's own timestamp is fresh.
  const { rows } = await pg.query<{
    source: string;
    vehicle_id: string;
    trip_id: string | null;
    route_id: string | null;
    direction_id: number | null;
    current_ordinal: number | null;
    current_stop_id: string | null;
    vehicle_ts: Date | null;
  }>(`
    SELECT source, vehicle_id, trip_id, route_id, direction_id,
           current_ordinal, current_stop_id, vehicle_ts
      FROM rt.vehicle_latest
     WHERE received_at > now() - interval '2 minutes'
       AND quality = 'ok'
  `);

  const nowSec = Math.floor(Date.now() / 1000);
  const transitions: Transition[] = [];

  for (const v of rows) {
    const key = `${v.source}|${v.vehicle_id}`;
    const prev = lastState.get(key);
    const curr: LastState = {
      trip_id: v.trip_id,
      ordinal: v.current_ordinal,
      stop_id: v.current_stop_id,
      seen: nowSec,
    };

    if (
      prev &&
      prev.trip_id != null &&
      curr.trip_id != null &&
      prev.trip_id === curr.trip_id &&
      prev.ordinal != null &&
      curr.ordinal != null &&
      curr.ordinal > prev.ordinal &&
      v.route_id != null &&
      v.direction_id != null &&
      v.vehicle_ts != null
    ) {
      transitions.push({
        source: v.source,
        vehicle_id: v.vehicle_id,
        trip_id: curr.trip_id,
        route_id: v.route_id,
        direction_id: v.direction_id,
        current_ordinal: curr.ordinal,
        vehicle_ts: v.vehicle_ts,
      });
    }
    lastState.set(key, curr);
  }

  if (transitions.length > 0) {
    const client = await pg.connect();
    try {
      await client.query('BEGIN');
      await client.query(`SET LOCAL statement_timeout = '${STATEMENT_TIMEOUT}'`);
      const res = await client.query(BATCH_INSERT_SQL, [
        transitions.map((t) => t.vehicle_id),
        transitions.map((t) => t.trip_id),
        transitions.map((t) => t.route_id),
        transitions.map((t) => t.direction_id),
        transitions.map((t) => t.current_ordinal),
        transitions.map((t) => t.vehicle_ts),
        transitions.map((t) => t.source),
      ]);
      await client.query('COMMIT');
      written = res.rowCount ?? 0;
    } catch (err) {
      errors = 1;
      await client.query('ROLLBACK').catch(() => undefined);
      log.error({ err: String(err), count: transitions.length }, 'batch delay insert failed');
    } finally {
      client.release();
    }
  }

  for (const [id, s] of lastState) if (nowSec - s.seen > PRUNE_SECONDS) lastState.delete(id);
  return { transitions: transitions.length, written, errors, ms: Date.now() - t0 };
}
