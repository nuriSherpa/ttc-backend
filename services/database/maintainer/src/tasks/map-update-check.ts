import type { Pool } from 'pg';
import { deriveGta } from '../map-derive.js';
import { beginSnapshot, requestWalkBuild } from '../walk-build.js';
import type { Config } from '../config.js';
import type { Logger } from '../logger.js';
import { downloadAndPublish, datasetRoot, readCurrentManifest } from '../map-download.js';
import { loadMapDatasets, type MapDataset } from '../map-datasets.js';
import { resolveDataset } from '../map-resolvers.js';
import type { MapDatasetState, StateStore } from '../state.js';

const RETRY_AFTER_FAILURE_MS = 60 * 60_000;
const EMPTY: MapDatasetState = {
  current_version: null,
  last_attempt_at: null,
  last_success_at: null,
  last_error: null,
};
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
let running = false;

function isDue(ds: MapDataset, s: MapDatasetState | undefined, now: number): boolean {
  if (!s?.last_attempt_at) return true;
  const attempt = Date.parse(s.last_attempt_at);
  const ok = s.last_success_at ? Date.parse(s.last_success_at) : 0;
  const age = now - attempt;
  if (ok < attempt) {
    // The last attempt never finished: retry after an hour if it failed, immediately if it was interrupted.
    return s.last_error ? age >= RETRY_AFTER_FAILURE_MS : true;
  }
  return age >= ds.check_interval_hours * 3_600_000;
}

function describe(err: unknown): string {
  const e = err as Error & { cause?: { code?: string; message?: string } };
  const c = e.cause ? ` (${e.cause.code ?? e.cause.message ?? 'unknown cause'})` : '';
  return `${e.message}${c}`;
}

async function checkOne(cfg: Config, ds: MapDataset, state: StateStore, log: Logger) {
  const dlog = log.child({ task: 'map-dataset', dataset: ds.id });
  const patch = (p: Partial<MapDatasetState>) => {
    const all = state.get().map_datasets;
    return state.update({ map_datasets: { ...all, [ds.id]: { ...(all[ds.id] ?? EMPTY), ...p } } });
  };
  const now = () => new Date().toISOString();

  await patch({ last_attempt_at: now() });
  try {
    const resolved = await resolveDataset(ds.resolver, dlog);
    const current = await readCurrentManifest(datasetRoot(cfg.MAP_DATA_DIR, ds.id));

    if (current && current.fingerprint === resolved.fingerprint) {
      dlog.info({ version: current.version }, 'dataset unchanged');
      await patch({ current_version: current.version, last_success_at: now(), last_error: null });
      return;
    }

    dlog.info(
      { url: resolved.url, bytes: resolved.bytes, current: current?.version ?? null },
      'new version available; downloading',
    );

    for (let attempt = 1; ; attempt++) {
      try {
        const { manifest } = await downloadAndPublish(
          { dataset: ds, resolved, mapDir: cfg.MAP_DATA_DIR },
          dlog,
        );
        await patch({ current_version: manifest.version, last_success_at: now(), last_error: null });
        return;
      } catch (err) {
        if (attempt >= 3) throw err;
        dlog.warn({ attempt, err: describe(err) }, 'download failed; retrying');
        await sleep(attempt * 120_000);
      }
    }
  } catch (err) {
    const msg = describe(err);
    dlog.error({ err: msg }, 'dataset update failed; keeping last good version');
    await patch({ last_error: msg });
  }
}

/** Called on a short tick; only datasets that are due are checked. */
export async function runMapUpdateCheck(cfg: Config, state: StateStore, log: Logger, pg?: Pool): Promise<void> {
  if (!cfg.MAP_ENABLED) return;
  if (running) {
    log.warn({}, 'map update check already running; skipping');
    return;
  }
  running = true;
  try {
    const datasets = await loadMapDatasets(cfg.MAP_DATASETS_FILE);
    for (const ds of datasets) {
      if (!ds.enabled) continue;
      if (!isDue(ds, state.get().map_datasets[ds.id], Date.now())) continue;
      await checkOne(cfg, ds, state, log); // sequential: one download at a time
    }
    if (cfg.DERIVE_GTA) await deriveOne(cfg, state, log, pg);
  } finally {
    running = false;
  }
}

async function deriveOne(cfg: Config, state: StateStore, log: Logger, pg?: Pool) {
  const dlog = log.child({ task: 'map-derive', dataset: 'osm_gta' });
  const all = () => state.get().map_datasets;
  const patch = (p: Partial<MapDatasetState>) =>
    state.update({ map_datasets: { ...all(), osm_gta: { ...(all().osm_gta ?? EMPTY), ...p } } });
  const now = () => new Date().toISOString();
  await patch({ last_attempt_at: now() });
  try {
    const r = await deriveGta({ mapDir: cfg.MAP_DATA_DIR, polygonFile: cfg.GTA_POLYGON_FILE }, dlog);
    if (r.status === 'no-parent') return;
    await patch({ current_version: r.version ?? null, last_success_at: now(), last_error: null });
    if (r.status === 'published' && cfg.MAP_TRIGGER_WALK_BUILD && pg) {
      try {
        const snap = await beginSnapshot(pg, cfg.WALKER_VERSION);
        await requestWalkBuild(pg, snap.snapshotId);
        dlog.info({ snapshotId: snap.snapshotId }, 'walk build requested');
      } catch (err) {
        dlog.warn({ err: describe(err) }, 'could not request walk build');
      }
    }
  } catch (err) {
    const msg = describe(err);
    dlog.error({ err: msg }, 'derive failed; keeping last good version');
    await patch({ last_error: msg });
  }
}
