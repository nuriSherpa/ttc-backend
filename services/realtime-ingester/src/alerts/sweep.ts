import type { Pool } from 'pg';
import type { Logger } from '../logger.js';

const GRACE = `interval '6 hours'`;

/**
 * Removes feed alerts that are over or no longer reported. Reconciliation in writeAlerts already
 * drops alerts missing from a fresh feed; this catches alerts whose end has passed and alerts that
 * stopped being refreshed (feed down/frozen for longer than the grace). Rule/manual alerts are kept.
 * rt.alert_impact rows go with their alert (ON DELETE CASCADE).
 */
export async function sweepAlerts(pg: Pool, log: Logger): Promise<number> {
  const client = await pg.connect();
  try {
    await client.query('BEGIN');
    const dead = `SELECT alert_id FROM rt.alert
                   WHERE kind_origin = 'feed'
                     AND ((active_until IS NOT NULL AND active_until < now() - ${GRACE})
                          OR last_seen_at < now() - ${GRACE})`;
    await client.query(`DELETE FROM rt.alert_informed_entity WHERE alert_id IN (${dead})`);
    await client.query(`DELETE FROM rt.alert_active_period WHERE alert_id IN (${dead})`);
    const res = await client.query(
      `DELETE FROM rt.alert WHERE kind_origin = 'feed'
         AND ((active_until IS NOT NULL AND active_until < now() - ${GRACE})
              OR last_seen_at < now() - ${GRACE})`,
    );
    await client.query('COMMIT');
    if (res.rowCount) log.info({ removed: res.rowCount }, 'alerts: swept expired/unseen alerts');
    return res.rowCount ?? 0;
  } catch (err) {
    await client.query('ROLLBACK').catch(() => undefined);
    log.warn({ err }, 'alerts: sweep failed');
    return 0;
  } finally {
    client.release();
  }
}
