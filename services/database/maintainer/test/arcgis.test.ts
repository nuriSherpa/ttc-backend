import { test } from 'node:test';
import assert from 'node:assert/strict';
import { resolveArcgisLayer } from '../src/map-arcgis.js';

const log: any = { debug() {}, info() {}, warn() {}, error() {}, child: () => log };

const cfg: any = {
  type: 'arcgis_layer',
  layer_url: 'https://x.test/arcgis/rest/services/S/MapServer/0',
  where: '1=1',
  out_fields: '*',
  geometry: true,
  page_size: 2,
  page_delay_ms: 0,
  refresh_days: 30,
  est_bytes_per_feature: 100,
};

function server(total: number, serve: number) {
  const orig = globalThis.fetch;
  globalThis.fetch = (async (u: any) => {
    const url = new URL(String(u));
    const q = url.searchParams;
    if (url.pathname.endsWith('/query')) {
      if (q.get('returnCountOnly')) return Response.json({ count: total });
      const after = Number(/OBJECTID > (-?\d+)/.exec(q.get('where') ?? '')?.[1] ?? -1);
      const limit = Number(q.get('resultRecordCount'));
      const features: unknown[] = [];
      for (let id = Math.max(after + 1, 1); id <= serve && features.length < limit; id++) {
        features.push({ type: 'Feature', id, properties: { OBJECTID: id }, geometry: null });
      }
      return Response.json({ type: 'FeatureCollection', features });
    }
    return Response.json({ objectIdField: 'OBJECTID', fields: [] });
  }) as typeof fetch;
  return () => {
    globalThis.fetch = orig;
  };
}

async function collect(it: AsyncIterable<Buffer>) {
  const parts: Buffer[] = [];
  for await (const c of it) parts.push(c);
  return Buffer.concat(parts).toString('utf8');
}

test('pages by object id and emits one feature per line', async () => {
  const restore = server(5, 5);
  try {
    const r = await resolveArcgisLayer(cfg, log);
    assert.equal(r.fileName, 'features.geojsonl');
    const lines = (await collect(r.open!())).trim().split('\n');
    assert.equal(lines.length, 5);
    assert.equal(JSON.parse(lines[4]!).id, 5);
  } finally {
    restore();
  }
});

test('an incomplete download is rejected', async () => {
  const restore = server(100, 5);
  try {
    const r = await resolveArcgisLayer(cfg, log);
    await assert.rejects(collect(r.open!()), /incomplete download/);
  } finally {
    restore();
  }
});

test('an empty layer is rejected at resolve time', async () => {
  const restore = server(0, 0);
  try {
    await assert.rejects(resolveArcgisLayer(cfg, log), /no features/);
  } finally {
    restore();
  }
});
