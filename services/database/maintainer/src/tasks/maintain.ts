import type { Pool } from 'pg';
import type { Logger } from '../logger.js';
import type { StateStore } from '../state.js';
import { runMaintain } from '../pg.js';

/**
 * Create monthly partitions for this month and the next two.
 * Both functions use CREATE TABLE IF NOT EXISTS, so repeat calls are harmless.
 * Without this, inserts into app.trip fail on the first day of a month that has
 * no partition (app.trip has no default partition).
 */
async function ensureMonthlyPartitions(pg: Pool, log: Logger): Promise<void> {
  await pg.query(`
      SELECT app.ensure_trip_partition((ops.today() + (i * 32))::date),
            data.ensure_partition((ops.today() + (i * 32))::date)
      FROM generate_series(0, 2) i
    `);
  log.info({}, 'monthly partitions ensured');
}

export async function runMaintainTask(pg: Pool, state: StateStore, log: Logger): Promise<void> {
  log.info({}, 'maintain starting');
  try {
    const report = await runMaintain(pg);
    log.info({ report }, 'maintain complete');
    await state.update({
      last_maintain_at: new Date().toISOString(),
      last_maintain_result: report,
    });
  } catch (err) {
    log.error({ err: String((err as Error).message) }, 'maintain failed');
    throw err;
  }

  // Runs after ops.maintain() so a partition problem never hides the maintain report.
  try {
    await ensureMonthlyPartitions(pg, log);
  } catch (err) {
    log.error({ err: String((err as Error).message) }, 'partition creation failed');
    throw err;
  }
}
