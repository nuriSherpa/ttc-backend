import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdir, mkdtemp, readdir, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { MapDataset } from '../src/map-datasets.js';
import { datasetRoot, downloadAndPublish, pruneVersions, readCurrentManifest } from '../src/map-download.js';
import { parseChecksum, resolveDataset, type Resolved } from '../src/map-resolvers.js';

const log: any = { debug() {}, info() {}, warn() {}, error() {}, child: () => log };

function mockFetch(handler: (url: string, init?: any) => Response) {
  const orig = globalThis.fetch;
  globalThis.fetch = (async (u: any, i: any) => handler(String(u), i)) as typeof fetch;
  return () => {
    globalThis.fetch = orig;
  };
}

const dataset = (over: Partial<MapDataset> = {}): MapDataset =>
  ({
    id: 'test_ds',
    enabled: true,
    check_interval_hours: 24,
    keep_versions: 2,
    resolver: { type: 'direct', url: 'https://x.test/a.csv', checksum_algo: 'md5' },
    validate: { type: 'any', min_bytes: 10 },
    ...over,
  }) as MapDataset;

const resolved = (over: Partial<Resolved> = {}): Resolved => ({
  url: 'https://x.test/a.csv',
  fingerprint: 'f1',
  lastModified: 'Wed, 16 Dec 2026 10:00:00 GMT',
  etag: null,
  bytes: 100,
  checksum: null,
  ...over,
});

const file = (body: string) =>
  new Response(body, {
    headers: { 'content-length': String(Buffer.byteLength(body)), 'last-modified': 'Wed, 16 Dec 2026 10:00:00 GMT' },
  });

test('parseChecksum accepts md5/sha256 lines and rejects junk', () => {
  assert.equal(parseChecksum(`${'A'.repeat(32)}  file.pbf\n`, 'md5'), 'a'.repeat(32));
  assert.equal(parseChecksum('b'.repeat(64), 'sha256'), 'b'.repeat(64));
  assert.throws(() => parseChecksum('<html>moved</html>', 'md5'));
});

test('html_links picks the first matching link', async () => {
  const restore = mockFetch((url, init) =>
    init?.method === 'HEAD'
      ? new Response(null, { headers: { 'content-length': '123', 'last-modified': 'x' } })
      : new Response(
          '<a href="/n1/pub/46-26-0002/2022001/202606.zip">a</a><a href="https://h.test/n1/pub/46-26-0002/2022001/202512.zip">b</a><a href="/other.zip">c</a>',
        ),
  );
  try {
    const r = await resolveDataset(
      { type: 'html_links', page_url: 'https://h.test/page.htm', link_pattern: '/46-26-0002/2022001/[0-9]{4,6}\\.zip$', pick: 'first' },
      log,
    );
    assert.equal(r.url, 'https://h.test/n1/pub/46-26-0002/2022001/202606.zip');
    assert.equal(r.bytes, 123);
  } finally {
    restore();
  }
});

test('ckan picks the 4326 csv', async () => {
  const body = {
    success: true,
    result: {
      resources: [
        { format: 'CSV', name: 'Address Points - 2952.csv', url: 'https://c.test/2952.csv', last_modified: '2026-12-17T00:00:00', size: 1 },
        { format: 'CSV', name: 'Address Points - 4326.csv', url: 'https://c.test/4326.csv', last_modified: '2026-12-17T00:00:00', size: 2 },
        { format: 'GeoJSON', name: 'Address Points - 4326.geojson', url: 'https://c.test/x.geojson', size: 3 },
      ],
    },
  };
  const restore = mockFetch(() => new Response(JSON.stringify(body)));
  try {
    const r = await resolveDataset(
      { type: 'ckan', base_url: 'https://c.test', package: 'p', prefer_format: 'csv', name_contains: '4326' },
      log,
    );
    assert.equal(r.url, 'https://c.test/4326.csv');
  } finally {
    restore();
  }
});

test('publish, then identical re-download does not create a new version', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'map-'));
  const restore = mockFetch(() => file('a'.repeat(100)));
  try {
    const first = await downloadAndPublish({ dataset: dataset(), resolved: resolved(), mapDir: dir }, log);
    assert.equal(first.published, true);
    const root = datasetRoot(dir, 'test_ds');
    assert.equal((await readCurrentManifest(root))?.version, first.manifest.version);

    const second = await downloadAndPublish(
      { dataset: dataset(), resolved: resolved({ fingerprint: 'f2' }), mapDir: dir },
      log,
    );
    assert.equal(second.published, false);
    assert.equal((await readdir(join(root, 'versions'))).length, 1);
    assert.equal((await readCurrentManifest(root))?.fingerprint, 'f2');
  } finally {
    restore();
  }
});

test('checksum mismatch keeps the last good version and cleans staging', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'map-'));
  let body = 'a'.repeat(100);
  const restore = mockFetch((url) => (url.endsWith('.md5') ? new Response('c'.repeat(32)) : file(body)));
  try {
    const good = await downloadAndPublish({ dataset: dataset(), resolved: resolved(), mapDir: dir }, log);
    body = 'b'.repeat(100);
    const bad = resolved({
      fingerprint: 'f9',
      checksum: { algo: 'md5', value: 'c'.repeat(32), url: 'https://x.test/a.csv.md5' },
    });
    await assert.rejects(downloadAndPublish({ dataset: dataset(), resolved: bad, mapDir: dir }, log), /mismatch/);
    assert.equal((await readCurrentManifest(datasetRoot(dir, 'test_ds')))?.version, good.manifest.version);
    await assert.rejects(stat(join(dir, 'staging', 'test_ds')));
  } finally {
    restore();
  }
});

test('rejects tiny files, truncated bodies and non-PBF data', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'map-'));
  let restore = mockFetch(() => file('tiny'));
  try {
    await assert.rejects(downloadAndPublish({ dataset: dataset(), resolved: resolved(), mapDir: dir }, log), /too small/);
  } finally {
    restore();
  }
  restore = mockFetch(() => file('x'.repeat(100)));
  try {
    const pbf = dataset({ validate: { type: 'pbf', min_bytes: 10 } });
    await assert.rejects(downloadAndPublish({ dataset: pbf, resolved: resolved(), mapDir: dir }, log), /PBF/);
    assert.equal(await readCurrentManifest(datasetRoot(dir, 'test_ds')), null);
  } finally {
    restore();
  }
});

test('prune keeps the newest N and never the current one', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'map-'));
  const versions = join(dir, 'versions');
  for (const v of ['20261201-aaaaaaaa', '20261202-bbbbbbbb', '20261203-cccccccc', '20261204-dddddddd']) {
    await mkdir(join(versions, v), { recursive: true });
  }
  await pruneVersions(dir, 2, '20261201-aaaaaaaa', log);
  assert.deepEqual((await readdir(versions)).sort(), ['20261201-aaaaaaaa', '20261203-cccccccc', '20261204-dddddddd']);
});
