import type { Pool } from 'pg';
import type { Logger } from './logger.js';
import type { FeedSource } from './sources.js';

/** Upsert one ops.agency row per source. feeds.json is the source of truth. */
export async function seedAgencies(
  pool: Pool,
  sources: FeedSource[],
  log: Logger,
  defaultActivateDays: number,
): Promise<void> {
  const client = await pool.connect();
  try {
    await client.query('BEGIN');
    for (const s of sources) {
      await client.query(
        `INSERT INTO ops.agency
           (source, name, id_prefix, timezone, resolver,
            activate_days_before_start, has_realtime, enabled, bbox)
         VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, $9::float8[])
         ON CONFLICT (source) DO UPDATE
           SET name                       = EXCLUDED.name,
               id_prefix                  = EXCLUDED.id_prefix,
               timezone                   = EXCLUDED.timezone,
               resolver                   = EXCLUDED.resolver,
               activate_days_before_start = EXCLUDED.activate_days_before_start,
               has_realtime               = EXCLUDED.has_realtime,
               enabled                    = EXCLUDED.enabled,
               bbox                       = COALESCE(EXCLUDED.bbox, ops.agency.bbox)`,
        [
          s.id,
          s.name ?? s.id,
          s.idPrefix,
          s.timezone,
          JSON.stringify(s.resolver),
          s.activateDaysBeforeStart ?? defaultActivateDays,
          s.hasRealtime,
          s.enabled,
          s.bbox ?? null,
        ],
      );
    }

    // feeds.json is the source of truth: agencies missing from the file are disabled (data kept).
    const { rows: unlisted } = await client.query<{ source: string }>(
      `UPDATE ops.agency SET enabled = false
        WHERE source <> ALL($1::text[]) AND enabled
        RETURNING source`,
      [sources.map((s) => s.id)],
    );
    for (const { source } of unlisted) {
      log.warn({ source }, 'agency not in feeds.json: disabled (data kept)');
    }

    // ---- realtime feeds: feeds.json is the source of truth for ops.rt_feed ----
    const RT_KINDS = ['vehicles', 'trip_updates', 'alerts'] as const;
    const DEFAULT_POLL = { vehicles: 30, trip_updates: 30, alerts: 60 } as const;

    for (const s of sources) {
      const rt = s.realtime;
      for (const kind of RT_KINDS) {
        const feed = rt?.[kind];
        if (!feed) {
          await client.query(
            `UPDATE ops.rt_feed SET enabled = false WHERE source = $1 AND kind = $2 AND enabled`,
            [s.id, kind],
          );
          continue;
        }
        const params = [
          s.id,
          kind,
          feed.url,
          feed.pollSeconds ?? DEFAULT_POLL[kind],
          rt?.secretEnv ?? null,
          s.enabled,
          JSON.stringify(rt?.secretEnv ? { authQueryParam: rt.authQueryParam } : {}),
        ];
        const upd = await client.query(
          `UPDATE ops.rt_feed
              SET adapter = 'gtfs_rt_pb', url = $3, poll_seconds = $4,
                  secret_ref = $5, enabled = $6, config = $7::jsonb
            WHERE source = $1 AND kind = $2`,
          params,
        );
        if (upd.rowCount === 0) {
          await client.query(
            `INSERT INTO ops.rt_feed (source, kind, adapter, url, poll_seconds, secret_ref, enabled, config)
             VALUES ($1, $2, 'gtfs_rt_pb', $3, $4, $5, $6, $7::jsonb)`,
            params,
          );
        }
      }
    }
    await client.query(
      `UPDATE ops.rt_feed SET enabled = false WHERE source <> ALL($1::text[]) AND enabled`,
      [sources.map((s) => s.id)],
    );

    await client.query('COMMIT');
    log.info(
      { sources: sources.map((s) => ({ id: s.id, enabled: s.enabled })) },
      'ops.agency seeded from feeds.json',
    );
  } catch (err) {
    await client.query('ROLLBACK');
    throw err;
  } finally {
    client.release();
  }
}
