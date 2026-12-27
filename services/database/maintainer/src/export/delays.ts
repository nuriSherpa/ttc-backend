import type { Pool } from 'pg';
import type { Redis } from 'ioredis';
import type { Logger } from '../logger.js';

const KEY = 'analytics:delays';
const WINDOW_HOURS = 2;
/** Cells with fewer arrivals than this are hidden: too little to judge. */
const MIN_ARRIVALS = 20;
/** Outlives a few missed runs, then the API reports no data instead of old data. */
const TTL_SECONDS = 900;

// A delay over 30 min counts only if another vehicle on the same route was
// also late, so one mislabelled bus can't turn a cell red.
const SQL = `
  WITH d AS (
    SELECT stop_id, route_id, vehicle_id, delay_seconds
    FROM data.delay_observation
    WHERE observed_date >= ((now() - make_interval(hours => $1)) AT TIME ZONE 'America/Toronto')::date
      AND observed_at >= now() - make_interval(hours => $1)
  ), late AS (
    SELECT route_id, count(DISTINCT vehicle_id) AS vehicles
    FROM d WHERE delay_seconds > 900
    GROUP BY route_id
  )
  SELECT to_hex(h.h3_r8) AS cell,
         count(*)::int AS arrivals,
         round((percentile_cont(0.5) WITHIN GROUP (ORDER BY d.delay_seconds) / 60.0)::numeric, 1)::float8 AS median_min,
         round(100.0 * count(*) FILTER (WHERE d.delay_seconds > 300) / count(*), 1)::float8 AS pct_over_5_min
  FROM d
  JOIN ref.stop_h3 h USING (stop_id)
  LEFT JOIN late l USING (route_id)
  WHERE abs(d.delay_seconds) <= 1800 OR l.vehicles >= 2
  GROUP BY h.h3_r8
  HAVING count(*) >= $2
`;

/** Summarises recent delays per H3 cell into Redis for the map. */
export async function exportDelayCells(pg: Pool, redis: Redis, log: Logger): Promise<number> {
  const { rows } = await pg.query(SQL, [WINDOW_HOURS, MIN_ARRIVALS]);
  const body = JSON.stringify({
    generated_at: new Date().toISOString(),
    window_hours: WINDOW_HOURS,
    cells: rows,
  });
  await redis.set(KEY, body, 'EX', TTL_SECONDS);
  log.info({ cells: rows.length }, 'delay cells exported');
  return rows.length;
}
