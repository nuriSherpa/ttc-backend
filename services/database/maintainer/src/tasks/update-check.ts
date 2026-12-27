import type { Pool } from 'pg';
import type { Redis } from 'ioredis';
import { join } from 'node:path';
import { stat } from 'node:fs/promises';
import type { Config } from '../config.js';
import type { Logger } from '../logger.js';
import type { StateStore } from '../state.js';
import { ensureStaticExport } from '../export/index.js';
import { downloadZip, extractZip, readFeedInfoLoose } from '../gtfs-feed.js';
import { runLoader } from '../loader.js';
import { loadSources, resolveResource, type FeedSource } from '../sources.js';
import { seedAgencies } from '../seed.js';
import {
  beginSnapshot,
  requestWalkBuild,
  waitForWalkBuild,
  activateSnapshot,
} from '../walk-build.js';

const exists = (p: string) =>
  stat(p).then(
    () => true,
    () => false,
  );

function daysUntil(isoDate: string): number {
  const [y, m, d] = isoDate.split('-').map(Number) as [number, number, number];
  const target = Date.UTC(y, m - 1, d);
  const t = new Date();
  const today = Date.UTC(t.getUTCFullYear(), t.getUTCMonth(), t.getUTCDate());
  return Math.round((target - today) / 86_400_000);
}

type SourceEntry = {
  last_modified_seen: string;
  feed_version: string;
  start_date: string;
  end_date: string;
};

async function refreshSource(
  cfg: Config,
  source: FeedSource,
  prev: SourceEntry | undefined,
  log: Logger,
): Promise<{ entry: SourceEntry; dir: string }> {
  const root = join(cfg.STATE_DIR, 'sources', source.id);
  const dir = join(root, 'gtfs');
  const zip = join(root, 'gtfs.zip');
  const slog = log.child({ source: source.id });

  const resource = await resolveResource(source, slog);
  if (!resource) throw new Error('no usable resource');

  const hasDir = await exists(dir);
  const unchanged =
    prev &&
    hasDir &&
    resource.last_modified !== '' &&
    prev.last_modified_seen === resource.last_modified;

  if (unchanged) {
    slog.info({ feed_version: prev!.feed_version }, 'source unchanged');
    return { entry: prev!, dir };
  }

  await downloadZip(resource.url, zip, slog);
  await extractZip(zip, dir, slog);
  const info = await readFeedInfoLoose(dir, zip);

  // Namespace the version by source so two agencies can never share a
  // feed_version (core.* deletes and ops.feed_version are keyed on it).
  const feed_version = info.feed_version.startsWith(`${source.id}-`)
    ? info.feed_version
    : `${source.id}-${info.feed_version}`;

  const entry: SourceEntry = {
    last_modified_seen: resource.last_modified,
    feed_version,
    start_date: info.start_date,
    end_date: info.end_date,
  };
  slog.info(entry, 'source feed metadata');
  return { entry, dir };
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
    const sources = await loadSources(cfg.FEEDS_FILE);
    // ops.agency must contain every source before any loader runs.
    await seedAgencies(pg, sources, log, cfg.ACTIVATE_DAYS_BEFORE_START);

    const prev = state.get();
    const sourcesState = { ...prev.sources };
    const activeSources = { ...prev.active_sources };
    const pending = { ...prev.pending_sources };

    // Forget state of disabled/removed sources so re-enabling one triggers a fresh load.
    const keep = new Set(sources.filter((s) => s.enabled).map((s) => s.id));
    for (const m of [sourcesState, activeSources, pending] as Record<string, unknown>[]) {
      for (const k of Object.keys(m)) if (!keep.has(k)) delete m[k];
    }

    // ---- Phase 1: per-source refresh + load/activate ----
    for (const source of sources) {
      if (!source.enabled) continue;
      const slog = log.child({ source: source.id });
      try {
        const r = await refreshSource(cfg, source, sourcesState[source.id], slog);
        sourcesState[source.id] = r.entry;

        if (activeSources[source.id] === r.entry.feed_version) {
          delete pending[source.id];
          continue;
        }

        const threshold = source.activateDaysBeforeStart ?? cfg.ACTIVATE_DAYS_BEFORE_START;
        const days = daysUntil(r.entry.start_date);
        if (days > threshold) {
          slog.info(
            { start_date: r.entry.start_date, days_left: days, threshold },
            'new feed ready; holding until due',
          );
          pending[source.id] = {
            feed_version: r.entry.feed_version,
            start_date: r.entry.start_date,
            end_date: r.entry.end_date,
          };
          continue;
        }

        // Persist so a crash mid-load doesn't lose track of the pending feed.
        await state.update({ sources: sourcesState, pending_sources: pending });

        await runLoader(cfg.LOADER_SCRIPT, source.id, r.dir, r.entry.feed_version, slog);

        try {
          await pg.query('SELECT ops.gc_old_feeds($1, 2)', [source.id]);
        } catch (err) {
          slog.warn({ err: String((err as Error).message) }, 'gc_old_feeds failed (non-fatal)');
        }

        activeSources[source.id] = r.entry.feed_version;
        delete pending[source.id];
        await state.update({
          sources: sourcesState,
          active_sources: activeSources,
          pending_sources: pending,
        });
      } catch (err) {
        slog.error({ err: String((err as Error).message) }, 'source refresh/load failed');
        // Keep going; the next tick retries just this source.
      }
    }

    await state.update({
      sources: sourcesState,
      active_sources: activeSources,
      pending_sources: pending,
    });

    // ---- Phase 2: snapshot + walk build ----
    log.info({}, 'phase 2/3: snapshot + walk build');
    const snap = await beginSnapshot(pg, cfg.WALKER_VERSION);
    log.info({ snapshotId: snap.snapshotId, status: snap.status }, 'snapshot resolved');

    if (snap.status === 'ready') {
      await activateSnapshot(pg, snap.snapshotId);
      log.info({ snapshotId: snap.snapshotId }, 'snapshot activated');
    } else if (snap.status === 'building') {
      await requestWalkBuild(pg, snap.snapshotId);
      await waitForWalkBuild(pg, snap.snapshotId, cfg.WALKER_TIMEOUT_MS, log);
      await activateSnapshot(pg, snap.snapshotId);
      log.info({ snapshotId: snap.snapshotId }, 'snapshot activated');
    } else {
      log.info(
        { snapshotId: snap.snapshotId, status: snap.status },
        'snapshot already in target state',
      );
    }

    // ---- Phase 3: GC old walk pairs ----
    try {
      await pg.query('SELECT ops.gc_walk_pairs()');
    } catch (err) {
      log.warn({ err: String((err as Error).message) }, 'gc_walk_pairs failed (non-fatal)');
    }

    await state.update({
      last_check_at: new Date().toISOString(),
      active_sources: activeSources,
      pending_sources: pending,
      last_snapshot_id: snap.snapshotId,
      last_snapshot_status: snap.status,
    });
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
