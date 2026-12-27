import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdir, mkdtemp, readFile, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { deriveGta, type ExtractFn } from '../src/map-derive.js';

const log: any = { debug() {}, info() {}, warn() {}, error() {}, child: () => log };
const fakeExtract: ExtractFn = async (_p, _poly, out) => {
  await writeFile(out, 'OSMHeader' + 'x'.repeat(100));
};
const ver = async () => 'osmium test';

async function setup(parentSha = 'a'.repeat(64)) {
  const dir = await mkdtemp(join(tmpdir(), 'derive-'));
  const root = join(dir, 'raw', 'osm_ontario');
  await mkdir(join(root, 'versions', 'v1'), { recursive: true });
  await writeFile(join(root, 'versions', 'v1', 'o.osm.pbf'), 'data');
  await writeFile(join(root, 'manifest.json'), JSON.stringify({ version: 'v1', sha256: parentSha, file: 'versions/v1/o.osm.pbf' }));
  const poly = join(dir, 'poly.geojson');
  await writeFile(poly, '{"a":1}');
  return { dir, root, poly };
}

test('publishes, skips when inputs unchanged, republishes when parent changes', async () => {
  const { dir, root, poly } = await setup();
  const o = { mapDir: dir, polygonFile: poly, minBytes: 10 };
  const first = await deriveGta(o, log, fakeExtract, ver);
  assert.equal(first.status, 'published');
  const m = JSON.parse(await readFile(join(dir, 'raw', 'osm_gta', 'manifest.json'), 'utf8'));
  assert.equal(m.parent_version, 'v1');
  await stat(join(dir, 'raw', 'osm_gta', m.file));

  assert.equal((await deriveGta(o, log, fakeExtract, ver)).status, 'skipped');

  await writeFile(join(root, 'manifest.json'), JSON.stringify({ version: 'v2', sha256: 'b'.repeat(64), file: 'versions/v1/o.osm.pbf' }));
  assert.equal((await deriveGta(o, log, fakeExtract, ver)).status, 'published');
});

test('a tiny or failed clip keeps the last good version', async () => {
  const { dir, root, poly } = await setup();
  const o = { mapDir: dir, polygonFile: poly, minBytes: 10 };
  await deriveGta(o, log, fakeExtract, ver);
  const before = await readFile(join(dir, 'raw', 'osm_gta', 'manifest.json'), 'utf8');
  const tiny: ExtractFn = async (_p, _q, out) => writeFile(out, 'OSMHeader');
  await writeFile(join(root, 'manifest.json'), JSON.stringify({ version: 'v2', sha256: 'b'.repeat(64), file: 'versions/v1/o.osm.pbf' }));
  let published = false;
  try {
    published = (await deriveGta({ ...o, minBytes: 1000 }, log, tiny, ver)).status === 'published';
  } catch {
    published = false;
  }
  assert.equal(published, false);
  assert.equal(await readFile(join(dir, 'raw', 'osm_gta', 'manifest.json'), 'utf8'), before);
});
