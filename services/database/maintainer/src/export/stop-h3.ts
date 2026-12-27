import type { Pool } from 'pg';
import { latLngToCell } from 'h3-js';
import type { Logger } from '../logger.js';

/** H3 cell as a decimal string for a BIGINT column. Computed per resolution, never derived. */
const cell = (lat: number, lon: number, res: number): string =>
  BigInt(`0x${latLngToCell(lat, lon, res)}`).toString();

/** Brings ref.stop_h3 in line with ref.stop_points. Safe to run repeatedly. */
export async function buildStopH3(pg: Pool, log: Logger): Promise<number> {
  const { rows } = await pg.query<{
    stop_id: string;
    source: string;
    stop_lat: number;
    stop_lon: number;
  }>('SELECT stop_id, source, stop_lat, stop_lon FROM ref.stop_points');

  await pg.query(
    `INSERT INTO ref.stop_h3 (stop_id, source, h3_r8, h3_r9, h3_r10)
     SELECT * FROM UNNEST($1::text[], $2::text[], $3::bigint[], $4::bigint[], $5::bigint[])
     ON CONFLICT (stop_id) DO UPDATE SET
       source = EXCLUDED.source,
       h3_r8  = EXCLUDED.h3_r8,
       h3_r9  = EXCLUDED.h3_r9,
       h3_r10 = EXCLUDED.h3_r10`,
    [
      rows.map((r) => r.stop_id),
      rows.map((r) => r.source),
      rows.map((r) => cell(r.stop_lat, r.stop_lon, 8)),
      rows.map((r) => cell(r.stop_lat, r.stop_lon, 9)),
      rows.map((r) => cell(r.stop_lat, r.stop_lon, 10)),
    ],
  );

  // Drop stops that no longer exist in the feed.
  await pg.query(
    `DELETE FROM ref.stop_h3 h
     WHERE NOT EXISTS (SELECT 1 FROM ref.stop_points s WHERE s.stop_id = h.stop_id)`,
  );

  log.info({ stops: rows.length }, 'stop H3 cells built');
  return rows.length;
}
