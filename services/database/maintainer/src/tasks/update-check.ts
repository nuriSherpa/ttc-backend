import type { Redis } from 'ioredis';
import { join } from 'node:path';
import type { Config } from '../config.js';
import type { Logger } from '../logger.js';
import type { StateStore } from '../state.js';
import type { Pool } from 'pg';
import { ensureStaticExport } from '../export/index.js';
import { findGtfsResource } from '../ckan.js';
import { downloadZip, extractZip, readFeedInfo } from '../gtfs-feed.js';
import { runLoader } from '../loader.js';
import { getActiveFeedVersion } from '../pg.js';
import { enqueueWalkBuild, waitForWalkBuild } from '../walk-build.js';

/** Days between now and `isoDate` (YYYY-MM-DD). */
function daysUntil(isoDate: string): number {
  const [y, m, d] = isoDate.split('-').map(Number) as [number, number, number];
  const target = Date.UTC(y, m - 1, d);
  const today = new Date();
  const todayUtc = Date.UTC(today.getUTCFullYear(), today.getUTCMonth(), today.getUTCDate());
  return Math.round((target - todayUtc) / 86_400_000);
}

/**
 * Three-phase feed activation:
 *
 *   Phase 1 (load):  load_gtfs.sh SKIP_ACTIVATE=1 — stages CSVs to core.*,
 *                    detects units to ops.units. Does NOT touch ref.* and
 *                    does NOT flip ops.feed. OLD FEED STILL SERVING.
 *
 *   Phase 2 (walk):  enqueueWalkBuild + waitForWalkBuild — walker computes
 *                    ref.transfer_pairs + ref.walk_pairs for new feed.
 *                    OLD FEED STILL SERVING.
 *
 *   Phase 3 (activate): SELECT ops.activate_feed(feed) — rebuilds ref.*,
 *                    flips ops.feed atomically. NEW FEED ACTIVE.
 *
 * If phase 2 fails or times out, ops.feed stays on old feed, and the next
 * hourly tick retries from phase 1 (idempotent — load_gtfs.sh deletes and
 * re-inserts core rows per feed_version).
 */
async function loadAndActivate(
  cfg: Config,
  pg: Pool,
  state: StateStore,
  log: Logger,
  feedVersion: string,
): Promise<void> {
  // ---- Phase 1 ----
  log.info({ feedVersion }, 'phase 1/3: loading GTFS to core.*');
  await runLoader(cfg.LOADER_SCRIPT, cfg.GTFS_DIR, feedVersion, log, {
    skipActivate: true,
  });

  // ---- Phase 2 ----
  if (cfg.WALKER_ENABLED) {
    log.info({ feedVersion }, 'phase 2/3: computing walk paths');
    const t0 = Date.now();
    try {
      await enqueueWalkBuild(pg, feedVersion, log);
      await waitForWalkBuild(pg, feedVersion, cfg.WALKER_TIMEOUT_MS, log);
      await state.update({
        last_walk_build_at: new Date().toISOString(),
        last_walk_build_status: 'ok',
      });
      log.info(
        { feedVersion, duration_s: Math.round((Date.now() - t0) / 1000) },
        'phase 2/3: walk paths ready',
      );
    } catch (err) {
      await state.update({
        last_walk_build_at: new Date().toISOString(),
        last_walk_build_status: 'failed',
      });
      throw err;
    }
  } else {
    log.warn(
      { feedVersion },
      'phase 2/3: WALKER_ENABLED=false — skipping walk compute, activating with current footpaths',
    );
  }

  // ---- Phase 3 ----
  log.info({ feedVersion }, 'phase 3/3: rebuilding ref.* + flipping ops.feed');
  await pg.query("SELECT ops.activate_feed('ttc', $1, 14)", [feedVersion]);
  log.info({ feedVersion }, 'phase 3/3: feed activated');
}

export async function runUpdateCheck(
  cfg: Config,
  pg: Pool,
  redis: Redis,
  state: StateStore,
  log: Logger,
): Promise<void> {
  log.info({}, 'update check starting');

  try {
    const s = state.get();

    // 1. Query CKAN for the current ZIP resource.
    const resource = await findGtfsResource(cfg.CKAN_PACKAGE, cfg.GTFS_RESOURCE_NAME, log);
    if (!resource) {
      log.warn({}, 'no gtfs zip resource found on ckan');
      await state.update({ last_check_at: new Date().toISOString() });
      return;
    }

    // 2. If we've seen this exact resource before AND we have no pending feed,
    //    there's nothing to do.
    const alreadySeen = s.last_modified_seen === resource.last_modified;
    const hasPending = s.pending !== null;

    if (alreadySeen && !hasPending) {
      log.info({ last_modified: resource.last_modified }, 'no change on ckan');
      await state.update({ last_check_at: new Date().toISOString() });
      return;
    }

    // 3. Pending feed — is it due for activation?
    if (hasPending) {
      const p = s.pending!;
      const days = daysUntil(p.start_date);
      if (days <= cfg.ACTIVATE_DAYS_BEFORE_START) {
        log.info(
          { feed_version: p.feed_version, start_date: p.start_date, days },
          'activating pending feed',
        );
        try {
          await loadAndActivate(cfg, pg, state, log, p.feed_version);
          await state.update({
            active_feed_version: p.feed_version,
            pending: null,
            last_check_at: new Date().toISOString(),
          });
        } catch (err) {
          log.error(
            { err: String((err as Error).message), feed_version: p.feed_version },
            'pending feed activation failed — will retry next tick',
          );
          // Leave pending in place; retry next tick.
        }
        return;
      }
      log.info(
        { feed_version: p.feed_version, start_date: p.start_date, days },
        'pending feed not yet due',
      );
      // Fall through: also check whether CKAN has something newer.
    }

    // 4. Fresh download path.
    const zipPath = join(cfg.STATE_DIR, 'gtfs.zip');
    await downloadZip(resource.url, zipPath, log);
    await extractZip(zipPath, cfg.GTFS_DIR, log);

    const info = await readFeedInfo(cfg.GTFS_DIR);
    log.info(info, 'downloaded feed metadata');

    // 5. Already active?
    const active = await getActiveFeedVersion(pg);
    if (active === info.feed_version) {
      log.info({ feed_version: info.feed_version }, 'feed already active, skipping load');
      await state.update({
        last_check_at: new Date().toISOString(),
        last_modified_seen: resource.last_modified,
        active_feed_version: info.feed_version,
      });
      return;
    }

    // 6. Too far in the future?
    const days = daysUntil(info.start_date);
    if (days > cfg.ACTIVATE_DAYS_BEFORE_START) {
      log.info(
        { feed_version: info.feed_version, start_date: info.start_date, days },
        'new feed downloaded; holding activation until due',
      );
      await state.update({
        last_check_at: new Date().toISOString(),
        last_modified_seen: resource.last_modified,
        pending: {
          feed_version: info.feed_version,
          start_date: info.start_date,
          end_date: info.end_date,
          zip_path: zipPath,
        },
      });
      return;
    }

    // 7. Activate now — three-phase.
    try {
      await loadAndActivate(cfg, pg, state, log, info.feed_version);
      await state.update({
        last_check_at: new Date().toISOString(),
        last_modified_seen: resource.last_modified,
        active_feed_version: info.feed_version,
        pending: null,
      });
      log.info({ feed_version: info.feed_version }, 'feed activated');
    } catch (err) {
      log.error(
        { err: String((err as Error).message), feed_version: info.feed_version },
        'failed to activate new feed — will retry next tick',
      );
      // Do NOT update last_modified_seen — retry from phase 1 next tick.
      await state.update({ last_check_at: new Date().toISOString() });
      throw err;
    }
  } finally {
    try {
      await ensureStaticExport(pg, redis, log);
    } catch (err) {
      log.error(
        { err: String((err as Error).message) },
        'static export failed; will retry next tick',
      );
    }
  }
}
