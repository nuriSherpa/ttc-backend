import type { Redis } from 'ioredis';
import type { Pool } from 'pg';

/**
 * Snapshots the router reads instead of querying rt.* itself. The queries mirror the ones the
 * router used (services/router/src/graph/live.rs, alerts.rs, http/handlers.rs), so change both
 * sides together and bump VERSION if a shape changes.
 */
const VERSION = 1;
const LIVE_TTL_S = 300; // router's MAX_CACHE_AGE_S
const ALERTS_TTL_S = 900;

const ms = (col: string) => `floor(extract(epoch FROM ${col}) * 1000)::float8`;

const ETA_SQL = `
  SELECT DISTINCT ON (trip_id, stop_sequence)
         trip_id, service_date::text AS d, stop_sequence, ${ms('predicted_at')} AS p,
         COALESCE(is_skipped, false) AS s
    FROM rt.stop_eta
   WHERE received_at > now() - interval '15 minutes'
   ORDER BY trip_id, stop_sequence, received_at DESC`;

const CANCELLED_SQL = `
  SELECT DISTINCT trip_id, service_date::text AS d
    FROM rt.trip_cancellations
   WHERE received_at > now() - interval '2 hours'`;

const ALERTS_SQL = `
  SELECT a.alert_id AS id, a.header_text AS header, a.description_text AS descr,
         ${ms('a.active_from')} AS active_from, ${ms('a.active_until')} AS active_until,
         ${ms('a.first_seen_at')} AS first_seen, a.daily_window::text AS daily,
         COALESCE(array_agg(DISTINCT e.route_id) FILTER (WHERE e.route_id IS NOT NULL), '{}') AS routes,
         (SELECT COALESCE(json_agg(json_build_array(${ms('p.start_at')}, ${ms('p.end_at')})), '[]'::json)
            FROM rt.alert_active_period p WHERE p.alert_id = a.alert_id) AS periods
    FROM rt.alert a
    LEFT JOIN rt.alert_informed_entity e ON e.alert_id = a.alert_id
   WHERE a.received_at > now() - interval '2 hours'
     AND ((a.active_until IS NOT NULL AND a.active_until > now())
       OR (a.active_until IS NULL AND a.received_at > now() - interval '15 minutes'))
   GROUP BY a.alert_id, a.header_text, a.description_text, a.active_from, a.active_until,
            a.first_seen_at, a.daily_window`;

const OCCUPANCY_SQL = `
  SELECT trip_id, occupancy::int4 AS o, ${ms('received_at')} AS at
    FROM rt.vehicle_latest
   WHERE trip_id IS NOT NULL AND occupancy IS NOT NULL
     AND received_at > now() - interval '5 minutes'`;

export interface SnapshotStats {
  etas: number;
  cancelled: number;
  alerts: number;
  occupancy: number;
  bytes: number;
}

export async function writeRouterSnapshot(redis: Redis, pg: Pool): Promise<SnapshotStats> {
  const at = Date.now(); // taken before the reads, so the snapshot never looks newer than its data
  const [eta, cancelled, alerts, occ] = await Promise.all([
    pg.query(ETA_SQL),
    pg.query(CANCELLED_SQL),
    pg.query(ALERTS_SQL),
    pg.query(OCCUPANCY_SQL),
  ]);

  const live = JSON.stringify({
    v: VERSION,
    at,
    eta: eta.rows.map((r) => [r.trip_id, r.d, r.stop_sequence, r.p, r.s]),
    cancelled: cancelled.rows.map((r) => [r.trip_id, r.d]),
  });
  const al = JSON.stringify({ v: VERSION, at, alerts: alerts.rows });
  const oc = JSON.stringify({ v: VERSION, at, rows: occ.rows.map((r) => [r.trip_id, r.o, r.at]) });

  const res = await redis
    .pipeline()
    .set('router:live', live, 'EX', LIVE_TTL_S)
    .set('router:alerts', al, 'EX', ALERTS_TTL_S)
    .set('router:occupancy', oc, 'EX', LIVE_TTL_S)
    .exec();
  const failed = res?.find(([err]) => err)?.[0];
  if (failed) throw failed;

  return {
    etas: eta.rows.length,
    cancelled: cancelled.rows.length,
    alerts: alerts.rows.length,
    occupancy: occ.rows.length,
    bytes: live.length + al.length + oc.length,
  };
}
