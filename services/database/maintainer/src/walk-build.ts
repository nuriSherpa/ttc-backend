import type { Pool } from 'pg';
import type { Logger } from './logger.js';

/**
 * Queue a walk build. If a previous successful build exists for this feed,
 * wipe stale walk/transfer data first (assumes the feed was just reloaded
 * with possibly-new stop coordinates). Retries of failed builds preserve
 * existing data so walker can resume.
 */
export async function enqueueWalkBuild(pg: Pool, feedVersion: string, log: Logger): Promise<void> {
  const { rows } = await pg.query<{ status: string }>(
    'SELECT status FROM ops.walk_build WHERE feed_version = $1',
    [feedVersion],
  );
  const prev = rows[0]?.status;

  if (prev === 'ok') {
    log.info({ feedVersion }, 'walk build: prior ok — wiping stale pairs');
    await pg.query('DELETE FROM ref.walk_pairs     WHERE feed_version = $1', [feedVersion]);
    await pg.query('DELETE FROM ref.transfer_pairs WHERE feed_version = $1', [feedVersion]);
  }

  await pg.query(
    `
    INSERT INTO ops.walk_build (feed_version, status, requested_at)
    VALUES ($1, 'pending', now())
    ON CONFLICT (feed_version) DO UPDATE SET
      status       = 'pending',
      error        = NULL,
      requested_at = now(),
      started_at   = NULL,
      finished_at  = NULL,
      n_pairs      = NULL,
      n_computed   = NULL
    `,
    [feedVersion],
  );
  log.info({ feedVersion, prev: prev ?? 'none' }, 'walk build enqueued');
}

/**
 * Poll ops.walk_build until status='ok' or 'failed' or timeout.
 * Throws on failed/timeout so update-check aborts feed activation and
 * retries next tick.
 */
export async function waitForWalkBuild(
  pg: Pool,
  feedVersion: string,
  timeoutMs: number,
  log: Logger,
): Promise<void> {
  const started = Date.now();
  let lastLog = 0;

  while (Date.now() - started < timeoutMs) {
    const { rows } = await pg.query<{
      status: string;
      error: string | null;
      n_pairs: number | null;
      n_computed: number | null;
    }>(
      `SELECT status, error, n_pairs, n_computed
         FROM ops.walk_build WHERE feed_version = $1`,
      [feedVersion],
    );
    const row = rows[0];
    if (!row) throw new Error(`walk_build row vanished for feed ${feedVersion}`);

    if (row.status === 'ok') {
      log.info({ feedVersion, n_pairs: row.n_pairs, n_computed: row.n_computed }, 'walk build ok');
      return;
    }
    if (row.status === 'failed') {
      throw new Error(`walk build failed: ${row.error ?? 'unknown error'}`);
    }

    const elapsed = Date.now() - started;
    if (elapsed - lastLog > 120_000) {
      log.info(
        { feedVersion, status: row.status, elapsed_min: Math.round(elapsed / 60_000) },
        'walk build in progress',
      );
      lastLog = elapsed;
    }

    await new Promise((r) => setTimeout(r, 15_000));
  }

  throw new Error(`walk build timed out after ${timeoutMs} ms`);
}
