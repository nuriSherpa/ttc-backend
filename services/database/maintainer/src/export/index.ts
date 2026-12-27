import type { Pool } from 'pg';
import type { Redis } from 'ioredis';
import type { Logger } from '../logger.js';
import { exportStops } from './stops.js';
import { exportRoutes } from './routes.js';
import { buildStopH3 } from './stop-h3.js';

export interface StaticExportResult {
  exported: boolean;
  feedVersion: string | null;
  stops?: number;
  routes?: number;
}

/**
 * Idempotent. Compares the set of active feeds (one per agency, from
 * ops.active_feed) against meta:static.feed_version in Redis.
 * Match -> no-op. Mismatch -> full export.
 *
 * Guard: if any active feed is missing from core.feed_info, skip, so a
 * failed load never overwrites the last good export with empty data.
 */
export async function ensureStaticExport(
  pg: Pool,
  redis: Redis,
  log: Logger,
): Promise<StaticExportResult> {
  const { rows: feeds } = await pg.query<{ source: string; feed_version: string }>(
    `SELECT source, feed_version FROM ops.active_feed ORDER BY source`,
  );
  if (feeds.length === 0) {
    log.warn({}, 'no active feed: skipping static export');
    return { exported: false, feedVersion: null };
  }

  const active = feeds.map((f) => `${f.source}=${f.feed_version}`).join('|');

  const { rows: known } = await pg.query<{ feed_version: string }>(
    'SELECT feed_version FROM core.feed_info WHERE feed_version = ANY($1::text[])',
    [feeds.map((f) => f.feed_version)],
  );
  if (known.length !== feeds.length) {
    log.warn({ active }, 'static export: an active feed has no core.feed_info row, skipping');
    return { exported: false, feedVersion: active };
  }

  const cached = await redis.hget('meta:static', 'feed_version');
  if (cached === active) {
    log.debug({ active }, 'static export: cache current');
    return { exported: false, feedVersion: cached };
  }

  log.info({ active, cached: cached ?? null }, 'static export: cache stale, running');

  const stops = await exportStops(pg, redis, log);
  const routes = await exportRoutes(pg, redis, log);
  await buildStopH3(pg, log);

  // Written LAST: a matching feed_version is the commit marker.
  await redis.hset('meta:static', {
    feed_version: active,
    exported_at: new Date().toISOString(),
    stops: String(stops),
    routes: String(routes),
  });

  log.info({ active, stops, routes }, 'static export complete');
  return { exported: true, feedVersion: active, stops, routes };
}
