import type { Logger } from './logger.js';
import type { MapResolver } from './map-datasets.js';
import { resolveArcgisLayer } from './map-arcgis.js';

type Init = Parameters<typeof fetch>[1];

const UA = { 'User-Agent': 'projectt-maintainer/0.1 (map data updater)' };

export interface Resolved {
  url: string;
  /** Changes when the remote file changes. Compared with the stored manifest. */
  fingerprint: string;
  lastModified: string | null;
  etag: string | null;
  bytes: number;
  checksum: { algo: 'md5' | 'sha256'; value: string; url: string } | null;
  /** Set by resolvers that build the file themselves (e.g. paged ArcGIS layers). */
  fileName?: string;
  open?: () => AsyncIterable<Buffer>;
}

export function httpGet(url: string, init: Init = {}, timeoutMs = 30_000): Promise<Response> {
  return fetch(url, {
    headers: UA,
    redirect: 'follow',
    signal: AbortSignal.timeout(timeoutMs),
    ...init,
  });
}

export function parseChecksum(text: string, algo: 'md5' | 'sha256'): string {
  const len = algo === 'md5' ? 32 : 64;
  const m = new RegExp(`^([a-f0-9]{${len}})(?:\\s|$)`, 'i').exec(text.trim());
  if (!m) throw new Error(`unexpected ${algo} file format`);
  return m[1]!.toLowerCase();
}

export async function fetchChecksum(url: string, algo: 'md5' | 'sha256'): Promise<string> {
  const res = await httpGet(url);
  if (!res.ok) throw new Error(`checksum fetch failed: HTTP ${res.status} for ${url}`);
  return parseChecksum(await res.text(), algo);
}

async function head(url: string) {
  const res = await httpGet(url, { method: 'HEAD' });
  if (!res.ok) throw new Error(`HEAD failed: HTTP ${res.status} for ${url}`);
  return {
    lastModified: res.headers.get('last-modified'),
    etag: res.headers.get('etag'),
    bytes: Number(res.headers.get('content-length') ?? 0),
    finalUrl: res.url || url,
  };
}

interface CkanResource {
  format?: string;
  name?: string;
  url?: string;
  last_modified?: string | null;
  size?: number | null;
}

export async function resolveDataset(r: MapResolver, log: Logger): Promise<Resolved> {
  if (r.type === 'arcgis_layer') return resolveArcgisLayer(r, log);
  if (r.type === 'direct') {
    const h = await head(r.url);
    const checksum = r.checksum_url
      ? {
          algo: r.checksum_algo,
          value: await fetchChecksum(r.checksum_url, r.checksum_algo),
          url: r.checksum_url,
        }
      : null;
    return {
      url: h.finalUrl,
      fingerprint: checksum
        ? `${checksum.algo}:${checksum.value}`
        : `${h.finalUrl}|${h.lastModified}|${h.etag}|${h.bytes}`,
      lastModified: h.lastModified,
      etag: h.etag,
      bytes: h.bytes,
      checksum,
    };
  }

  if (r.type === 'html_links') {
    const res = await httpGet(r.page_url);
    if (!res.ok) throw new Error(`catalogue page failed: HTTP ${res.status}`);
    const html = await res.text();
    const re = new RegExp(r.link_pattern);
    const links = [...html.matchAll(/href\s*=\s*["']([^"']+)["']/gi)]
      .map((m) => m[1]!)
      .filter((href) => re.test(href))
      .map((href) => new URL(href, r.page_url).href);
    if (links.length === 0) throw new Error(`no links matched ${r.link_pattern} on ${r.page_url}`);
    const url = r.pick === 'first' ? links[0]! : links[links.length - 1]!;
    log.debug({ candidates: links.length, url }, 'html_links resolved');
    const h = await head(url);
    return {
      url: h.finalUrl,
      fingerprint: `${h.finalUrl}|${h.lastModified}|${h.bytes}`,
      lastModified: h.lastModified,
      etag: h.etag,
      bytes: h.bytes,
      checksum: null,
    };
  }

  // ckan
  const res = await httpGet(
    `${r.base_url}/api/3/action/package_show?id=${encodeURIComponent(r.package)}`,
    { headers: { ...UA, Accept: 'application/json' } },
  );
  if (!res.ok) throw new Error(`CKAN HTTP ${res.status}`);
  const body = (await res.json()) as { success?: boolean; result?: { resources?: CkanResource[] } };
  if (!body.success) throw new Error('CKAN response not successful');
  const fmt = r.prefer_format.toLowerCase();
  const needle = r.name_contains?.toLowerCase();
  const matches = (body.result?.resources ?? [])
    .filter((x) => x.url && (x.format ?? '').toLowerCase() === fmt)
    .filter((x) => !needle || (x.name ?? '').toLowerCase().includes(needle))
    .sort((a, b) => (b.last_modified ?? '').localeCompare(a.last_modified ?? ''));
  const pick = matches[0];
  if (!pick) throw new Error(`no ${fmt} resource matched in package ${r.package}`);
  return {
    url: pick.url!,
    fingerprint: `${pick.url}|${pick.last_modified ?? ''}|${pick.size ?? ''}`,
    lastModified: pick.last_modified ?? null,
    etag: null,
    bytes: Number(pick.size ?? 0),
    checksum: null,
  };
}
