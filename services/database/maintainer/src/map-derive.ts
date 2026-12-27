import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { mkdir, open, readFile, rename, rm, stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { promisify } from 'node:util';
import type { Logger } from './logger.js';
import { datasetRoot, pruneVersions, readCurrentManifest } from './map-download.js';

const execFileP = promisify(execFile);

export interface DerivedManifest {
  dataset: string;
  version: string;
  sha256: string;
  bytes: number;
  file: string;
  downloaded_at: string; // kept so the walker's existing reader stays compatible
  derived_from: string; // parent dataset id
  parent_version: string;
  parent_sha256: string;
  polygon_sha256: string;
  osmium_version: string;
  input_key: string; // parent_sha256|polygon_sha256, the skip rule
}

export interface DeriveOpts {
  mapDir: string;
  polygonFile: string;
  parentId?: string;
  id?: string;
  minBytes?: number;
  keepVersions?: number;
}

export type ExtractFn = (parentPbf: string, polygon: string, out: string) => Promise<void>;

export const osmiumExtract: ExtractFn = async (pbf, polygon, out) => {
  await execFileP(
    'osmium',
    ['extract', '-p', polygon, '--strategy=complete_ways', '-f', 'pbf', pbf, '-o', out, '--overwrite'],
    { timeout: 30 * 60_000, maxBuffer: 1 << 20 },
  );
};

async function osmiumVersion(): Promise<string> {
  const { stdout } = await execFileP('osmium', ['--version']);
  return stdout.split('\n')[0]!.trim();
}

function sha256File(path: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const h = createHash('sha256');
    createReadStream(path)
      .on('data', (c) => h.update(c))
      .on('end', () => resolve(h.digest('hex')))
      .on('error', reject);
  });
}

const exists = (p: string) => stat(p).then(() => true, () => false);

async function readPointer(root: string): Promise<Partial<DerivedManifest> | null> {
  try {
    const m = JSON.parse(await readFile(join(root, 'manifest.json'), 'utf8')) as Partial<DerivedManifest>;
    return m.file && (await exists(join(root, m.file))) ? m : null;
  } catch {
    return null;
  }
}

export async function deriveGta(
  opts: DeriveOpts,
  log: Logger,
  extract: ExtractFn = osmiumExtract,
  getOsmiumVersion: () => Promise<string> = osmiumVersion,
): Promise<{ status: 'skipped' | 'published' | 'no-parent'; version?: string }> {
  const { mapDir, polygonFile } = opts;
  const parentId = opts.parentId ?? 'osm_ontario';
  const id = opts.id ?? 'osm_gta';
  const minBytes = opts.minBytes ?? 50 * 1024 * 1024;

  const parentRoot = datasetRoot(mapDir, parentId);
  const parent = await readCurrentManifest(parentRoot);
  if (!parent) {
    log.warn({ parent: parentId }, 'no published parent dataset; skipping derive');
    return { status: 'no-parent' };
  }

  const polygonSha = createHash('sha256').update(await readFile(polygonFile)).digest('hex');
  const inputKey = `${parent.sha256}|${polygonSha}`;
  const root = datasetRoot(mapDir, id);
  const current = await readPointer(root);
  if (current?.input_key === inputKey) {
    log.info({ version: current.version }, 'derived dataset up to date');
    return { status: 'skipped', version: current.version };
  }

  const staging = join(mapDir, 'staging', id);
  await rm(staging, { recursive: true, force: true });
  await mkdir(staging, { recursive: true });
  await mkdir(join(root, 'versions'), { recursive: true });
  const name = 'gta.osm.pbf';
  const part = join(staging, `partial-${name}`); // must end in .osm.pbf so osmium detects the format
  const started = Date.now();

  try {
    await extract(join(parentRoot, parent.file), polygonFile, part);

    const bytes = (await stat(part)).size;
    if (bytes < minBytes) throw new Error(`clip too small: ${bytes} < ${minBytes} bytes`);
    const fh = await open(part, 'r');
    try {
      const buf = Buffer.alloc(64);
      await fh.read(buf, 0, 64, 0);
      if (!buf.includes('OSMHeader')) throw new Error('clip is not an OSM PBF file');
    } finally {
      await fh.close();
    }

    const sha256 = await sha256File(part);
    const version = `${parent.version}-p${polygonSha.slice(0, 6)}`;
    const manifest: DerivedManifest = {
      dataset: id,
      version,
      sha256,
      bytes,
      file: `versions/${version}/${name}`,
      downloaded_at: new Date().toISOString(),
      derived_from: parentId,
      parent_version: parent.version,
      parent_sha256: parent.sha256,
      polygon_sha256: polygonSha,
      osmium_version: await getOsmiumVersion(),
      input_key: inputKey,
    };

    // Build the version dir completely, then rename it into place.
    const finalDir = join(root, 'versions', version);
    if (!(await exists(finalDir))) {
      const tmpDir = `${finalDir}.tmp`;
      await rm(tmpDir, { recursive: true, force: true });
      await mkdir(tmpDir);
      await rename(part, join(tmpDir, name));
      await writeFile(join(tmpDir, 'manifest.json'), JSON.stringify(manifest, null, 2));
      await rename(tmpDir, finalDir);
    }
    const ptr = join(root, 'manifest.json');
    await writeFile(`${ptr}.tmp`, JSON.stringify(manifest, null, 2));
    await rename(`${ptr}.tmp`, ptr); // written last; consumers read only this

    log.info({ version, bytes, ms: Date.now() - started }, 'derived dataset published');
    await pruneVersions(root, opts.keepVersions ?? 2, version, log);
    return { status: 'published', version };
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
}
