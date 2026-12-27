import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createWriteStream } from 'node:fs';
import { mkdir, readdir, readFile, rename, rm, stat, statfs, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import { promisify } from 'node:util';
import type { Logger } from './logger.js';
import type { MapDataset } from './map-datasets.js';
import { fetchChecksum, httpGet, type Resolved } from './map-resolvers.js';

const execFileP = promisify(execFile);
const DOWNLOAD_TIMEOUT_MS = 2 * 60 * 60 * 1000;

export interface DatasetManifest {
  dataset: string;
  version: string;
  source_url: string;
  fingerprint: string;
  provider_last_modified: string | null;
  etag: string | null;
  checksum_algo: string | null;
  checksum_provider: string | null;
  sha256: string;
  bytes: number;
  file: string; // relative to the dataset root
  downloaded_at: string;
}

export const datasetRoot = (mapDir: string, id: string) => join(mapDir, 'raw', id);

const exists = (p: string) =>
  stat(p).then(
    () => true,
    () => false,
  );

/** The published manifest, or null if absent, corrupt, or pointing at a missing file. */
export async function readCurrentManifest(root: string): Promise<DatasetManifest | null> {
  try {
    const m = JSON.parse(await readFile(join(root, 'manifest.json'), 'utf8')) as DatasetManifest;
    return (await exists(join(root, m.file))) ? m : null;
  } catch {
    return null;
  }
}

function fileNameFor(url: string, id: string): string {
  let base = '';
  try {
    base = decodeURIComponent(new URL(url).pathname.split('/').pop() ?? '');
  } catch {
    /* fall through */
  }
  base = base.replace(/[^A-Za-z0-9._-]+/g, '_');
  return base && base !== '.' && base !== '..' ? base : `${id}.bin`;
}

function versionId(lastModified: string | null, sha256: string): string {
  let d = lastModified ? new Date(lastModified) : new Date();
  if (Number.isNaN(d.getTime())) d = new Date();
  return `${d.toISOString().slice(0, 10).replace(/-/g, '')}-${sha256.slice(0, 8)}`;
}

async function validateKind(kind: 'pbf' | 'zip' | 'any', file: string, head: Buffer) {
  if (kind === 'pbf' && !head.includes('OSMHeader')) throw new Error('not an OSM PBF file');
  if (kind === 'zip') {
    if (head.subarray(0, 2).toString('latin1') !== 'PK') throw new Error('not a zip file');
    await execFileP('unzip', ['-tq', file], { timeout: 15 * 60_000, maxBuffer: 1 << 20 });
  }
}

export async function pruneVersions(
  root: string,
  keep: number,
  current: string,
  log: Logger,
): Promise<void> {
  const dir = join(root, 'versions');
  const names = await readdir(dir);
  for (const n of names.filter((n) => n.endsWith('.tmp'))) {
    await rm(join(dir, n), { recursive: true, force: true });
  }
  const done = names
    .filter((n) => !n.endsWith('.tmp'))
    .sort()
    .reverse();
  for (const n of done.filter((n, i) => i >= keep && n !== current)) {
    await rm(join(dir, n), { recursive: true, force: true });
    log.info({ version: n }, 'pruned old version');
  }
}

async function writePointer(root: string, manifest: DatasetManifest) {
  const ptr = join(root, 'manifest.json');
  await writeFile(`${ptr}.tmp`, JSON.stringify(manifest, null, 2));
  await rename(`${ptr}.tmp`, ptr);
}

export async function downloadAndPublish(
  opts: { dataset: MapDataset; resolved: Resolved; mapDir: string },
  log: Logger,
): Promise<{ manifest: DatasetManifest; published: boolean }> {
  const { dataset, resolved, mapDir } = opts;
  const root = datasetRoot(mapDir, dataset.id);
  const staging = join(mapDir, 'staging', dataset.id);
  const { type: kind, min_bytes: minBytes } = dataset.validate;

  await rm(staging, { recursive: true, force: true });
  await mkdir(staging, { recursive: true });
  await mkdir(join(root, 'versions'), { recursive: true });

  const info = await statfs(mapDir);
  const free = info.bavail * info.bsize;
  const need = Math.max(resolved.bytes, minBytes) * 1.5;
  if (free < need) throw new Error(`not enough disk space: ${free} free, ${need} needed`);

  const name = resolved.fileName ?? fileNameFor(resolved.url, dataset.id);
  const part = join(staging, `${name}.part`);
  const started = Date.now();

  try {
    const res = resolved.open
      ? new Response(Readable.toWeb(Readable.from(resolved.open())) as never, {
          headers: resolved.lastModified ? { 'last-modified': resolved.lastModified } : {},
        })
      : await httpGet(resolved.url, {}, DOWNLOAD_TIMEOUT_MS);
    if (!res.ok || !res.body) throw new Error(`download failed: HTTP ${res.status}`);

    const sha = createHash('sha256');
    const provider = resolved.checksum ? createHash(resolved.checksum.algo) : null;
    let bytes = 0;
    let head: Buffer = Buffer.alloc(0);

    await pipeline(
      Readable.fromWeb(res.body as never),
      async function* (src: AsyncIterable<Buffer>) {
        for await (const chunk of src) {
          if (head.length < 64) head = Buffer.concat([head, chunk]).subarray(0, 64);
          sha.update(chunk);
          provider?.update(chunk);
          bytes += chunk.length;
          yield chunk;
        }
      },
      createWriteStream(part),
    );

    const expectedLen = Number(res.headers.get('content-length') ?? 0);
    if (expectedLen && bytes !== expectedLen) {
      throw new Error(`truncated download: ${bytes} of ${expectedLen} bytes`);
    }
    if (bytes < minBytes) throw new Error(`file too small: ${bytes} < ${minBytes} bytes`);

    if (resolved.checksum && provider) {
      const got = provider.digest('hex');
      let ok = got === resolved.checksum.value;
      if (!ok) {
        // The provider may have published a newer file while we downloaded.
        ok = got === (await fetchChecksum(resolved.checksum.url, resolved.checksum.algo));
      }
      if (!ok) throw new Error(`${resolved.checksum.algo} mismatch for ${resolved.url}`);
    }

    await validateKind(kind, part, head);

    const sha256 = sha.digest('hex');
    const current = await readCurrentManifest(root);
    if (current && current.sha256 === sha256) {
      const same = {
        ...current,
        fingerprint: resolved.fingerprint,
        provider_last_modified: resolved.lastModified,
      };
      await writePointer(root, same);
      log.info({ version: current.version }, 'downloaded file identical to current; not republishing');
      return { manifest: same, published: false };
    }

    const lastModified = res.headers.get('last-modified') ?? resolved.lastModified;
    const version = versionId(lastModified, sha256);
    const manifest: DatasetManifest = {
      dataset: dataset.id,
      version,
      source_url: resolved.url,
      fingerprint: resolved.fingerprint,
      provider_last_modified: lastModified,
      etag: res.headers.get('etag') ?? resolved.etag,
      checksum_algo: resolved.checksum?.algo ?? null,
      checksum_provider: resolved.checksum?.value ?? null,
      sha256,
      bytes,
      file: `versions/${version}/${name}`,
      downloaded_at: new Date().toISOString(),
    };

    // Build the version dir completely, then rename it into place.
    const finalDir = join(root, 'versions', version);
    if (!(await exists(finalDir))) {
      const tmpDir = `${finalDir}.tmp`;
      await rm(tmpDir, { recursive: true, force: true });
      await mkdir(tmpDir);
      await rename(part, join(tmpDir, name)); // same volume, so atomic
      await writeFile(join(tmpDir, 'manifest.json'), JSON.stringify(manifest, null, 2));
      await rename(tmpDir, finalDir);
    }
    await writePointer(root, manifest); // written last; consumers read only this

    log.info({ version, bytes, ms: Date.now() - started }, 'dataset published');
    await pruneVersions(root, dataset.keep_versions, version, log);
    return { manifest, published: true };
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
}
