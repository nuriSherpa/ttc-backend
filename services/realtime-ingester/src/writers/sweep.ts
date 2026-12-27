import type { Pool } from 'pg';
import type { Logger } from '../logger.js';

/** Once a minute is plenty; the ingester cycle is much shorter. */
const MIN_INTERVAL_MS = 60_000;
let lastRun = 0;

/**
 * Calls rt.sweep_stale() and logs what it returns. Throttled.
 * Returns the result rows, or null when skipped.
 */
export async function sweepStale(pg: Pool, log?: Logger): Promise<unknown[] | null> {
  const now = Date.now();
  if (now - lastRun < MIN_INTERVAL_MS) return null;
  const { rows } = await pg.query('SELECT * FROM rt.sweep_stale()');
  lastRun = now; // only after success, so a failed sweep is retried next cycle
  log?.info({ swept: rows }, 'sweep_stale ran');
  return rows;
}
