import type { Logger } from './logger.js';
import type { MapResolver } from './map-datasets.js';
import type { Resolved } from './map-resolvers.js';

type ArcgisResolver = Extract<MapResolver, { type: 'arcgis_layer' }>;

const UA = { 'User-Agent': 'projectt-maintainer/0.1 (map data updater)' };
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function getJson(
  url: string,
  params: Record<string, string>,
  tries = 4,
  timeoutMs = 120_000,
): Promise<any> {
  const full = `${url}?${new URLSearchParams(params).toString()}`;
  let lastErr: unknown;
  for (let i = 1; i <= tries; i++) {
    try {
      const res = await fetch(full, {
        headers: UA,
        redirect: 'follow',
        signal: AbortSignal.timeout(timeoutMs),
      });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const body = (await res.json()) as any;
      if (body?.error) throw new Error(`arcgis error ${body.error.code}: ${body.error.message}`);
      return body;
    } catch (err) {
      lastErr = err;
      if (i < tries) await sleep(i * 3000);
    }
  }
  throw lastErr;
}

export async function resolveArcgisLayer(r: ArcgisResolver, log: Logger): Promise<Resolved> {
  const layer = r.layer_url.replace(/\/+$/, '');
  const meta = await getJson(layer, { f: 'json' });
  const oid: string =
    r.oid_field ??
    meta.objectIdField ??
    (meta.fields ?? []).find((f: any) => f.type === 'esriFieldTypeOID')?.name ??
    'OBJECTID';

  const cnt = Number(
    (await getJson(`${layer}/query`, { where: r.where, returnCountOnly: 'true', f: 'json' })).count,
  );
  if (!Number.isFinite(cnt) || cnt <= 0) throw new Error(`layer reports no features: ${layer}`);

  let editMax: number | null = null;
  if (r.edit_field) {
    try {
      const st = await getJson(`${layer}/query`, {
        where: r.where,
        outStatistics: JSON.stringify([
          { statisticType: 'max', onStatisticField: r.edit_field, outStatisticFieldName: 'm' },
        ]),
        f: 'json',
      });
      const v = st.features?.[0]?.attributes?.m;
      editMax = typeof v === 'number' ? v : null;
    } catch {
      /* statistics unsupported: fall back to count + age */
    }
  }

  const lastEdit: number | null = meta.editingInfo?.lastEditDate ?? null;
  const bucket = Math.floor(Date.now() / (r.refresh_days * 86_400_000));
  const stamp = editMax ?? lastEdit;

  async function* pages(): AsyncGenerator<Buffer> {
    let last = -1;
    let total = 0;
    let n = 0;
    for (;;) {
      const body = await getJson(`${layer}/query`, {
        where: `(${r.where}) AND ${oid} > ${last}`,
        outFields: r.out_fields,
        outSR: '4326',
        returnGeometry: String(r.geometry),
        geometryPrecision: '6',
        orderByFields: `${oid} ASC`,
        resultRecordCount: String(r.page_size),
        f: 'geojson',
      });
      const feats: any[] = body.features ?? [];
      if (feats.length === 0) break;
      const before = last;
      const lines: string[] = [];
      for (const f of feats) {
        const id = f.properties?.[oid] ?? f.id;
        if (typeof id !== 'number') throw new Error(`feature without numeric ${oid} in ${layer}`);
        if (id > last) last = id;
        lines.push(JSON.stringify(f));
      }
      if (last === before) throw new Error(`paging stalled at ${oid}=${last} in ${layer}`);
      total += feats.length;
      n++;
      yield Buffer.from(lines.join('\n') + '\n');
      if (n % 50 === 0) log.info({ layer, features: total, of: cnt }, 'arcgis paging');
      if (r.page_delay_ms > 0) await sleep(r.page_delay_ms);
    }
    if (total < cnt * 0.98) throw new Error(`incomplete download: got ${total} of ${cnt} features`);
  }

  return {
    url: layer,
    fingerprint: `arcgis|${layer}|${r.where}|n=${cnt}|stamp=${stamp ?? ''}|b=${bucket}`,
    lastModified: stamp ? new Date(stamp).toUTCString() : null,
    etag: null,
    bytes: cnt * r.est_bytes_per_feature,
    checksum: null,
    fileName: 'features.geojsonl',
    open: pages,
  };
}
