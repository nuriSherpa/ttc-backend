import { readFile, writeFile, rename, mkdir } from 'node:fs/promises';
import { dirname, join } from 'node:path';

export interface SourceState {
  last_modified_seen: string;
  feed_version: string;
  start_date: string;
  end_date: string;
}

export interface PendingSource {
  feed_version: string;
  start_date: string;
  end_date: string;
}

export interface MapDatasetState {
  current_version: string | null;
  last_attempt_at: string | null;
  last_success_at: string | null;
  last_error: string | null;
}

export interface MaintainerState {
  last_check_at: string | null;

  /** @deprecated read `active_sources[id]` instead. */
  last_modified_seen: string | null;
  /** @deprecated no single active feed anymore. */
  active_feed_version: string | null;

  last_nightly_at: string | null;
  last_walk_build_at: string | null;
  last_walk_build_status: string | null;

  /** Per-source: downloaded but not yet activated (not due yet). */
  pending_sources: Record<string, PendingSource>;

  last_maintain_at: string | null;
  last_maintain_result: unknown;

  /** Latest downloaded feed metadata per source. */
  sources: Record<string, SourceState>;

  /** source id -> feed_version currently in ops.feed. */
  active_sources: Record<string, string>;

  /** Last snapshot we created/activated. */
  last_snapshot_id: number | null;
  last_snapshot_status: string | null;

  /** Map datasets (OSM, addresses): per-dataset download state. */
  map_datasets: Record<string, MapDatasetState>;
}

const EMPTY: MaintainerState = {
  last_check_at: null,
  last_modified_seen: null,
  active_feed_version: null,
  last_nightly_at: null,
  last_walk_build_at: null,
  last_walk_build_status: null,
  pending_sources: {},
  last_maintain_at: null,
  last_maintain_result: null,
  sources: {},
  active_sources: {},
  last_snapshot_id: null,
  last_snapshot_status: null,
  map_datasets: {},
};

export class StateStore {
  private path: string;
  private current: MaintainerState = { ...EMPTY };

  constructor(private dir: string) {
    this.path = join(dir, 'state.json');
  }

  async load(): Promise<void> {
    try {
      const parsed = JSON.parse(await readFile(this.path, 'utf8')) as Partial<MaintainerState> & {
        pending?: PendingSource | null;
        pending_sources?: Record<string, PendingSource>;
      };
      this.current = {
        ...EMPTY,
        ...parsed,
        sources: { ...EMPTY.sources, ...(parsed.sources ?? {}) },
        active_sources: { ...EMPTY.active_sources, ...(parsed.active_sources ?? {}) },
        pending_sources: {
          ...EMPTY.pending_sources,
          ...(parsed.pending_sources ?? {}),
          // one-time migration from single-value pending
          ...(parsed.pending ? { legacy: parsed.pending } : {}),
        },
      };
      if (parsed.pending) delete (this.current.pending_sources as any).legacy;
    } catch {
      this.current = { ...EMPTY };
    }
  }

  get(): MaintainerState {
    return this.current;
  }

  private writing: Promise<void> = Promise.resolve();

  /** Writes are queued so concurrent tasks never collide on the .tmp file. */
  async update(patch: Partial<MaintainerState>): Promise<void> {
    this.current = { ...this.current, ...patch };
    const snapshot = JSON.stringify(this.current, null, 2);
    const run = this.writing.then(() => this.persist(snapshot));
    this.writing = run.catch(() => {});
    await run;
  }

  private async persist(json: string): Promise<void> {
    await mkdir(dirname(this.path), { recursive: true });
    const tmp = this.path + '.tmp';
    await writeFile(tmp, json);
    await rename(tmp, this.path);
  }
}
