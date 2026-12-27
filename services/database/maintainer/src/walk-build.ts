import type { Pool } from 'pg';
import type { Logger } from './logger.js';

export interface SnapshotHandle {
  snapshotId: number;
  status: 'building' | 'ready' | 'active' | 'failed' | 'superseded';
}

/** Create-or-return the snapshot for the current set of active feeds. */
export async function beginSnapshot(pg: Pool, walkerVersion: string): Promise<SnapshotHandle> {
  const { rows } = await pg.query<{ begin_snapshot: string }>(
    'SELECT ops.begin_snapshot($1) AS begin_snapshot',
    [walkerVersion],
  );
  const snapshotId = Number(rows[0]!.begin_snapshot);
  const { rows: st } = await pg.query<{ status: string }>(
    'SELECT status FROM ops.network_snapshot WHERE snapshot_id = $1',
    [snapshotId],
  );
  if (!st[0]) throw new Error(`snapshot ${snapshotId} vanished`);
  return { snapshotId, status: st[0].status as SnapshotHandle['status'] };
}

/** Enqueue (or retry) a walk build for this snapshot. */
export async function requestWalkBuild(pg: Pool, snapshotId: number): Promise<void> {
  await pg.query('SELECT ops.request_walk_build($1)', [snapshotId]);
}

/** Poll until snapshot reaches 'ready'/'active', or fails / times out. */
export async function waitForWalkBuild(
  pg: Pool,
  snapshotId: number,
  timeoutMs: number,
  log: Logger,
): Promise<void> {
  const started = Date.now();
  let lastLog = 0;

  while (Date.now() - started < timeoutMs) {
    const { rows } = await pg.query<{
      ns_status: string;
      wb_status: string | null;
      wb_error: string | null;
      n_pairs: number | null;
      n_computed: number | null;
    }>(
      `SELECT s.status  AS ns_status,
              w.status  AS wb_status,
              w.error   AS wb_error,
              w.n_pairs,
              w.n_computed
         FROM ops.network_snapshot s
         LEFT JOIN ops.walk_build w USING (snapshot_id)
        WHERE s.snapshot_id = $1`,
      [snapshotId],
    );
    const row = rows[0];
    if (!row) throw new Error(`snapshot ${snapshotId} vanished`);

    if (row.ns_status === 'ready' || row.ns_status === 'active') {
      log.info({ snapshotId, n_pairs: row.n_pairs, n_computed: row.n_computed }, 'walk build ok');
      return;
    }
    if (row.ns_status === 'failed' || row.wb_status === 'failed') {
      throw new Error(`walk build failed: ${row.wb_error ?? 'unknown error'}`);
    }

    const elapsed = Date.now() - started;
    if (elapsed - lastLog > 120_000) {
      log.info(
        {
          snapshotId,
          ns: row.ns_status,
          wb: row.wb_status,
          elapsed_min: Math.round(elapsed / 60_000),
        },
        'walk build in progress',
      );
      lastLog = elapsed;
    }
    await new Promise((r) => setTimeout(r, 15_000));
  }
  throw new Error(`walk build timed out after ${timeoutMs} ms`);
}

export async function activateSnapshot(pg: Pool, snapshotId: number): Promise<void> {
  await pg.query('SELECT ops.activate_snapshot($1)', [snapshotId]);
}
