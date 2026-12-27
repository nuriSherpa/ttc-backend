import { Worker } from 'node:worker_threads';
import type { Pool } from 'pg';
import type { Redis } from 'ioredis';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

import { fetchFeed } from './http/fetch-feed.js';
import { loadFeeds, buildRequest, type RtFeed, type Kind } from './feeds.js';
import { prefixVehicles, prefixTrips, prefixAlerts } from './prefix.js';
import { writeAll } from './writers/postgres.js';
import { writeRedis } from './writers/redis.js';
import { writeRouterSnapshot } from './writers/router-snapshot.js';
import { writeDelays } from './writers/delays.js';
import { sweepStale } from './writers/sweep.js';
import { sweepRedis } from './writers/redis-sweep.js';
import { sweepAlerts } from './alerts/sweep.js';
import type { Config } from './config.js';
import type { Logger } from './logger.js';
import type { ParsedVehicle, ParsedTrip, ParsedAlert } from './decode/types.js';

const here = dirname(fileURLToPath(import.meta.url));
const workerPath = join(here, 'decode', 'worker.js');

const MAX_FEED_AGE_S: Record<Kind, number> = { vehicles: 300, trips: 300, alerts: 900 };
// YRT publishes alerts as a file regenerated whenever staff edit an alert, so its header
// is the time of the last edit, not of the last check. TTC is NOT in this list: its alert
// endpoint is known to freeze while still returning HTTP 200.
const ALERT_MAX_AGE_S_BY_SOURCE: Record<string, number> = { yrt: 90 * 24 * 3600 };

interface Decoded {
  entities: any[];
  headerTsMs: number | null;
}

// Per-feed scheduling state (in memory; rebuilt from ops.rt_feed every tick).
const nextDue = new Map<string, number>();
const failures = new Map<string, number>();
const ALERT_SWEEP_INTERVAL_MS = 10 * 60_000;
let lastAlertSweep = 0;
const keyOf = (f: RtFeed) => `${f.source}|${f.kind}|${f.url}`;

function decodeInWorker(kind: Kind, bytes: Uint8Array): Promise<Decoded> {
  return new Promise((resolve, reject) => {
    const worker = new Worker(workerPath);
    worker.once('message', (msg: any) => {
      worker.terminate();
      if (msg.ok) {
        resolve({
          entities: msg.entities,
          headerTsMs: typeof msg.header_ts_ms === 'number' ? msg.header_ts_ms : null,
        });
      } else reject(new Error(msg.error));
    });
    worker.once('error', reject);
    worker.postMessage({ kind, bytes });
  });
}

const ageS = (ts: number | null) => (ts == null ? null : Math.round((Date.now() - ts) / 1000));
/** No header timestamp = cannot tell, so do not block on it. */
const isFresh = (kind: Kind, ts: number | null, source?: string) =>
  ts == null ||
  ageS(ts)! <=
    ((kind === 'alerts' && source ? ALERT_MAX_AGE_S_BY_SOURCE[source] : undefined) ??
      MAX_FEED_AGE_S[kind]);

/** Runs a step and records how long it took, even when it fails. */
async function timed<T>(ms: Record<string, number>, name: string, step: () => Promise<T>): Promise<T> {
  const t = Date.now();
  try {
    return await step();
  } finally {
    ms[name] = Date.now() - t;
  }
}

interface FeedResult {
  feed: RtFeed;
  decoded: Decoded | null;
  error: string | null;
}

async function pollFeed(feed: RtFeed, cfg: Config, log: Logger): Promise<FeedResult> {
  let secret: string | null = null;
  try {
    const req = buildRequest(feed);
    secret = req.secret;
    const bytes = await fetchFeed(req.url, {
      timeoutMs: cfg.FETCH_TIMEOUT_MS,
      retries: cfg.FETCH_RETRIES,
      logger: log,
      label: req.label,
      secret,
    });
    const decoded = await decodeInWorker(feed.kind, bytes);
    return { feed, decoded, error: null };
  } catch (err) {
    let msg = (err as Error).message;
    if (secret) msg = msg.split(secret).join('***');
    log.error({ source: feed.source, kind: feed.kind, url: feed.url, err: msg }, 'feed failed');
    return { feed, decoded: null, error: msg };
  }
}

async function recordHealth(pg: Pool, r: FeedResult): Promise<void> {
  const ok = r.decoded !== null;
  try {
    await pg.query(
      `UPDATE ops.rt_feed
          SET last_attempt_at      = now(),
              last_ok_at           = CASE WHEN $4::boolean THEN now() ELSE last_ok_at END,
              last_error           = $5,
              consecutive_failures = CASE WHEN $4::boolean THEN 0 ELSE consecutive_failures + 1 END,
              last_entity_count    = COALESCE($6::int, last_entity_count),
              last_header_ts       = COALESCE($7::timestamptz, last_header_ts)
        WHERE source = $1 AND kind = $2 AND url = $3`,
      [
        r.feed.source,
        // ops.rt_feed uses 'trip_updates' where the code says 'trips'
        r.feed.kind === 'trips' ? 'trip_updates' : r.feed.kind,
        r.feed.url,
        ok,
        r.error,
        r.decoded ? r.decoded.entities.length : null,
        r.decoded?.headerTsMs != null ? new Date(r.decoded.headerTsMs) : null,
      ],
    );
  } catch {
    /* health bookkeeping must never break ingestion */
  }
}

function merge<T>(results: FeedResult[], idOf: (e: T) => string): { rows: T[]; okCount: number } {
  const seen = new Set<string>();
  const rows: T[] = [];
  let okCount = 0;
  for (const { decoded } of results) {
    if (!decoded) continue;
    okCount++;
    for (const e of decoded.entities as T[]) {
      const id = idOf(e);
      if (seen.has(id)) continue;
      seen.add(id);
      rows.push(e);
    }
  }
  return { rows, okCount };
}

/** One agency: poll its due feeds, then write everything in ONE transaction. */
async function runSource(
  pg: Pool,
  source: string,
  feeds: RtFeed[],
  cfg: Config,
  log: Logger,
): Promise<boolean> {
  const slog = log.child({ source });
  const ms: Record<string, number> = {};
  const tFetch = Date.now();
  const results = await Promise.all(feeds.map((f) => pollFeed(f, cfg, slog)));

  const now = Date.now();
  for (const r of results) {
    const k = keyOf(r.feed);
    const n = r.decoded ? 0 : (failures.get(k) ?? 0) + 1;
    failures.set(k, n);
    // back off on repeated failure: poll, 2x, 3x ... up to 6x
    nextDue.set(
      k,
      now +
        r.feed.pollSeconds * 1000 * Math.min(n + 1, 6) -
        (n === 0 ? r.feed.pollSeconds * 1000 : 0),
    );
    await recordHealth(pg, r);
  }
  ms.fetch = Date.now() - tFetch;

  const prefix = feeds[0]!.idPrefix;
  const tz = feeds[0]!.timezone;
  const of = (kind: Kind) => results.filter((r) => r.feed.kind === kind);

  let vehicles: ParsedVehicle[] | null = null;
  let trips: ParsedTrip[] | null = null;
  let alerts: ParsedAlert[] | null = null;

  const veh = of('vehicles');
  if (veh.length > 0) {
    const m = merge<ParsedVehicle>(veh, (v) => v.vehicle_id);
    if (m.okCount > 0) vehicles = prefixVehicles(prefix, m.rows);
  }
  const trp = of('trips');
  if (trp.length > 0) {
    const m = merge<ParsedTrip>(trp, (t) => t.trip_id);
    if (m.okCount > 0) trips = prefixTrips(prefix, m.rows);
  }
  const alr = of('alerts');
  if (alr.length > 0) {
    // Reconcile only when EVERY alert feed of this agency succeeded and is fresh,
    // because reconcile deletes alerts missing from the snapshot.
    const allOk = alr.every((r) => r.decoded && isFresh('alerts', r.decoded.headerTsMs, source));
    if (allOk) alerts = prefixAlerts(prefix, merge<ParsedAlert>(alr, (a) => a.alert_id).rows);
    else slog.warn(
      { header_age_s: alr.map((r) => (r.decoded ? ageS(r.decoded.headerTsMs) : null)) },
      'alerts not fully available or stale; keeping previous alerts',
    );
  }

  for (const r of [...veh, ...trp]) {
    if (r.decoded && !isFresh(r.feed.kind, r.decoded.headerTsMs)) {
      slog.warn({ kind: r.feed.kind, age_s: ageS(r.decoded.headerTsMs) }, 'feed header is old');
    }
  }

  if (!vehicles && !trips && !alerts) return false;

  await timed(ms, 'write', () => writeAll(pg, source, tz, { vehicles, trips, alerts }, slog));
  slog.info(
    {
      vehicles: vehicles?.length ?? null,
      trips: trips?.length ?? null,
      alerts: alerts?.length ?? null,
      ms,
    },
    'written',
  );
  return true;
}

export async function runCycle(
  pg: Pool,
  redis: Redis,
  cfg: Config,
  logger: Logger,
  force = false,
): Promise<void> {
  const t0 = Date.now();
  const all = await loadFeeds(pg);
  const now = Date.now();
  const due = all.filter((f) => force || (nextDue.get(keyOf(f)) ?? 0) <= now);
  if (due.length === 0) return;

  const bySource = new Map<string, RtFeed[]>();
  for (const f of due) {
    const arr = bySource.get(f.source) ?? [];
    arr.push(f);
    bySource.set(f.source, arr);
  }

  // Agencies run in parallel; one failing agency cannot affect another.
  const stepsMs: Record<string, number> = {};
  const wrote = await Promise.all(
    [...bySource].map(async ([source, feeds]) => {
      try {
        return await runSource(pg, source, feeds, cfg, logger);
      } catch (err) {
        logger.error({ source, err: (err as Error).message }, 'source cycle failed');
        return false;
      }
    }),
  );
  stepsMs.sources = Date.now() - t0;
  if (!wrote.some(Boolean)) return;

  const [redisRes, delayRes, snapRes] = await Promise.all([
    timed(stepsMs, 'redis', () => writeRedis(redis, pg)).catch((err) => {
      logger.error({ err: (err as Error).message }, 'redis write failed; Postgres is current');
      return null;
    }),
    timed(stepsMs, 'delays', () => writeDelays(pg, logger)).catch((err) => {
      logger.error({ err: (err as Error).message }, 'delay write failed');
      return null;
    }),
    timed(stepsMs, 'routerSnapshot', () => writeRouterSnapshot(redis, pg)).catch((err) => {
      logger.error({ err: (err as Error).message }, 'router snapshot failed');
      return null;
    }),
  ]);
  if (redisRes) logger.debug({ ...redisRes }, 'redis written');
  if (delayRes) logger.debug({ ...delayRes }, 'delays written');
  if (snapRes) logger.debug({ ...snapRes }, 'router snapshot written');

  await timed(stepsMs, 'sweepStale', () => sweepStale(pg, logger)).catch((err) =>
    logger.error({ err: (err as Error).message }, 'sweep failed'),
  );
  if (Date.now() - lastAlertSweep >= ALERT_SWEEP_INTERVAL_MS) {
    lastAlertSweep = Date.now();
    await timed(stepsMs, 'sweepAlerts', () => sweepAlerts(pg, logger)).catch((err) =>
      logger.error({ err: (err as Error).message }, 'alert sweep failed'),
    );
  }
  const swept = await timed(stepsMs, 'sweepRedis', () => sweepRedis(redis)).catch((err) => {
    logger.error({ err: (err as Error).message }, 'redis sweep failed');
    return null;
  });
  if (swept?.removed) logger.info({ swept }, 'redis sweep removed keys');
  logger.info(
    { sources: [...bySource.keys()], totalMs: Date.now() - t0, stepsMs },
    'cycle complete',
  );
}
