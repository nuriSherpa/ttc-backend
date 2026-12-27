import type { Pool } from 'pg';

export type Kind = 'vehicles' | 'trips' | 'alerts';

export interface RtFeed {
  source: string;
  kind: Kind;
  url: string;
  pollSeconds: number;
  secretRef: string | null;
  authParam: string;
  idPrefix: string;
  timezone: string;
}

const KIND: Record<string, Kind> = {
  vehicles: 'vehicles',
  trip_updates: 'trips',
  alerts: 'alerts',
};

export async function loadFeeds(pg: Pool): Promise<RtFeed[]> {
  const { rows } = await pg.query(`
    SELECT f.source, f.kind, f.url, f.poll_seconds, f.secret_ref, f.config,
           a.id_prefix, a.timezone
      FROM ops.rt_feed f
      JOIN ops.agency a USING (source)
     WHERE f.enabled AND a.enabled
       AND f.kind IN ('vehicles','trip_updates','alerts')
     ORDER BY f.source, f.kind, f.url`);
  return rows.map((r) => ({
    source: r.source,
    kind: KIND[r.kind]!,
    url: r.url,
    pollSeconds: r.poll_seconds,
    secretRef: r.secret_ref,
    authParam: r.config?.authQueryParam ?? 'key',
    idPrefix: r.id_prefix,
    timezone: r.timezone,
  }));
}

/** `url` carries the API key; `label` is the only form that may be logged. */
export function buildRequest(f: RtFeed): { url: string; label: string; secret: string | null } {
  if (!f.secretRef) return { url: f.url, label: f.url, secret: null };
  const key = process.env[f.secretRef];
  if (!key) throw new Error(`env var ${f.secretRef} is not set`);
  const u = new URL(f.url);
  u.searchParams.set(f.authParam, key);
  return { url: u.toString(), label: f.url, secret: key };
}
