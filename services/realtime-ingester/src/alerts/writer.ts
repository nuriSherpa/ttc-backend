import type { PoolClient } from 'pg';
import type { ParsedAlert } from '../decode/types.js';
import {
  keepAlert,
  normalizeAlert,
  PARSER_VERSION,
  type Impact,
  type NormalizedAlert,
} from './normalize.js';

type WarnLog = { warn: (obj: Record<string, unknown>, msg: string) => void };

// "source|alert_id" -> hash of what was last written as impacts. Unchanged alerts skip the
// impact upsert, but only while their impact rows still exist in the DB (see writeAlerts).
const written = new Map<string, string>();
const cacheKey = (source: string, alertId: string) => `${source}|${alertId}`;

/** Hash of the normalized output itself, so anything that changes what gets written changes the hash. */
function hashOf(n: NormalizedAlert): string {
  return JSON.stringify([PARSER_VERSION, n.impacts]);
}

/** Replaces this source's feed alerts with `allRows`, normalizes them, writes impacts. */
export async function writeAlerts(
  client: PoolClient,
  source: string,
  allRows: ParsedAlert[],
  log?: WarnLog,
): Promise<void> {
  const rows = allRows.filter(keepAlert);
  const norm = rows.map((r) => normalizeAlert(source, r));
  const currentIds = rows.map((r) => r.alert_id);
  const currentSet = new Set(currentIds);

  // Reconcile ONLY this agency's feed-originated alerts. Rule/manual alerts are never touched.
  const stale = `SELECT alert_id FROM rt.alert
                  WHERE source = $1 AND kind_origin = 'feed' AND NOT (alert_id = ANY($2::text[]))`;
  await client.query(`DELETE FROM rt.alert_informed_entity WHERE alert_id IN (${stale})`, [
    source,
    currentIds,
  ]);
  await client.query(`DELETE FROM rt.alert_active_period   WHERE alert_id IN (${stale})`, [
    source,
    currentIds,
  ]);
  await client.query(
    `DELETE FROM rt.alert WHERE source = $1 AND kind_origin = 'feed' AND NOT (alert_id = ANY($2::text[]))`,
    [source, currentIds],
  ); // impacts cascade
  const prefix = `${source}|`;
  for (const k of [...written.keys()])
    if (k.startsWith(prefix) && !currentSet.has(k.slice(prefix.length))) written.delete(k);
  if (rows.length === 0) return;

  await client.query(
    `
    INSERT INTO rt.alert (
      alert_id, source, source_alert_id, kind, kind_origin, status,
      cause, effect, severity_level, header_text, description_text,
      tts_header_text, tts_description_text, url, active_from, active_until,
      received_at, first_seen_at, last_seen_at, cleared_at,
      facility, needs_reroute, daily_window
    )
    SELECT t.alert_id, $13::text, t.source_alert_id, t.kind, 'feed', 'active',
           t.cause, t.effect, t.severity_level, t.header_text, t.description_text,
           t.tts_header_text, t.tts_description_text, t.url, t.active_from, t.active_until,
           now(), now(), now(), NULL,
           t.facility, t.needs_reroute, t.daily_window
    FROM UNNEST(
      $1::text[], $2::text[], $3::text[], $4::smallint[], $5::smallint[], $6::smallint[],
      $7::text[], $8::text[], $9::text[], $10::text[], $11::timestamptz[], $12::timestamptz[],
      $14::text[], $15::text[], $16::boolean[], $17::text[]
    ) AS t(alert_id, source_alert_id, kind, cause, effect, severity_level,
           header_text, description_text, tts_header_text, tts_description_text,
           active_from, active_until, url, facility, needs_reroute, daily_window)
    ON CONFLICT (alert_id) DO UPDATE SET
      kind = EXCLUDED.kind, status = 'active', cleared_at = NULL,
      cause = EXCLUDED.cause, effect = EXCLUDED.effect, severity_level = EXCLUDED.severity_level,
      header_text = EXCLUDED.header_text, description_text = EXCLUDED.description_text,
      tts_header_text = EXCLUDED.tts_header_text, tts_description_text = EXCLUDED.tts_description_text,
      url = EXCLUDED.url, active_from = EXCLUDED.active_from, active_until = EXCLUDED.active_until,
      facility = EXCLUDED.facility, needs_reroute = EXCLUDED.needs_reroute,
      daily_window = EXCLUDED.daily_window,
      received_at = now(), last_seen_at = now()
    `,
    [
      currentIds,
      rows.map((r) => r.source_alert_id ?? r.alert_id),
      norm.map((n) => n.kind),
      rows.map((r) => r.cause),
      rows.map((r) => r.effect),
      rows.map((r) => r.severity_level),
      norm.map((n) => n.header),
      norm.map((n) => n.description),
      rows.map((r) => r.tts_header_text),
      rows.map((r) => r.tts_description_text),
      norm.map((n) => n.active_from),
      norm.map((n) => n.active_until),
      source,
      rows.map((r) => r.url),
      norm.map((n) => n.facility),
      norm.map((n) => n.needs_reroute),
      norm.map((n) => n.daily_window),
    ],
  );

  await client.query(`DELETE FROM rt.alert_active_period WHERE alert_id = ANY($1::text[])`, [
    currentIds,
  ]);
  const periods = rows.flatMap((r) =>
    r.active_periods.map((p, i) => ({
      alert_id: r.alert_id,
      ordinal: i,
      start_at: p.start_at,
      end_at: p.end_at,
    })),
  );
  if (periods.length > 0) {
    await client.query(
      `INSERT INTO rt.alert_active_period (alert_id, ordinal, start_at, end_at)
       SELECT * FROM UNNEST($1::text[], $2::integer[], $3::timestamptz[], $4::timestamptz[])`,
      [
        periods.map((p) => p.alert_id),
        periods.map((p) => p.ordinal),
        periods.map((p) => p.start_at),
        periods.map((p) => p.end_at),
      ],
    );
  }

  await client.query(`DELETE FROM rt.alert_informed_entity WHERE alert_id = ANY($1::text[])`, [
    currentIds,
  ]);
  const entities = rows.flatMap((r) =>
    r.informed_entities.map((e, i) => ({ alert_id: r.alert_id, ordinal: i, ...e })),
  );
  if (entities.length > 0) {
    await client.query(
      `INSERT INTO rt.alert_informed_entity
         (alert_id, ordinal, source, agency_id, route_id, route_type, direction_id, trip_id, stop_id)
       SELECT t.alert_id, t.ordinal, $9::text, t.agency_id, t.route_id, t.route_type,
              t.direction_id, t.trip_id, t.stop_id
       FROM UNNEST($1::text[], $2::integer[], $3::text[], $4::text[],
                   $5::smallint[], $6::smallint[], $7::text[], $8::text[])
         AS t(alert_id, ordinal, agency_id, route_id, route_type, direction_id, trip_id, stop_id)
       ON CONFLICT DO NOTHING`,
      [
        entities.map((e) => e.alert_id),
        entities.map((e) => e.ordinal),
        entities.map((e) => e.agency_id),
        entities.map((e) => e.route_id),
        entities.map((e) => e.route_type),
        entities.map((e) => e.direction_id),
        entities.map((e) => e.trip_id),
        entities.map((e) => e.stop_id),
        source,
      ],
    );
  }

  // Derived impacts: failure here must never block raw ingestion, so isolate in a savepoint.
  await client.query('SAVEPOINT impacts');
  try {
    // Every alert yields at least one impact, so "no impact rows" means they were lost
    // (swept, cascaded, rolled back) and must be rewritten even if the hash is unchanged.
    const have = new Set(
      (
        await client.query<{ alert_id: string }>(
          `SELECT DISTINCT alert_id FROM rt.alert_impact WHERE alert_id = ANY($1::text[])`,
          [currentIds],
        )
      ).rows.map((r) => r.alert_id),
    );
    for (const n of norm) {
      const key = cacheKey(source, n.raw.alert_id);
      const h = hashOf(n);
      if (written.get(key) === h && have.has(n.raw.alert_id)) continue;
      await writeImpacts(client, source, n);
      written.set(key, h);
    }
    await client.query('RELEASE SAVEPOINT impacts');
  } catch (err) {
    await client.query('ROLLBACK TO SAVEPOINT impacts');
    for (const n of norm) written.delete(cacheKey(source, n.raw.alert_id)); // retry next cycle
    const msg = err instanceof Error ? err.message : String(err);
    if (log) log.warn({ err: msg, source }, 'alerts: impact write failed (raw alerts kept)');
    else console.warn('[alerts] impact write failed (raw alerts kept):', msg);
  }
}

async function writeImpacts(client: PoolClient, source: string, n: NormalizedAlert): Promise<void> {
  const alertId = n.raw.alert_id;
  const keys = n.impacts.map((i) => i.impact_key);
  await client.query(
    `DELETE FROM rt.alert_impact WHERE alert_id = $1 AND NOT (impact_key = ANY($2::text[]))`,
    [alertId, keys],
  );
  for (const i of n.impacts) {
    const res = await client.query<{ impact_id: string }>(
      `INSERT INTO rt.alert_impact (
         alert_id, impact_key, source, impact_type, routing_action, accessibility_only, scope,
         route_id, route_key, direction, facility_type, delay_s,
         valid_from, valid_to, end_is_real, daily_window,
         effect_raw, parse_status, confidence, parser_version,
         text_en, source_url, detail, updated_at)
       VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23::jsonb, now())
       ON CONFLICT (alert_id, impact_key) DO UPDATE SET
         impact_type=EXCLUDED.impact_type, routing_action=EXCLUDED.routing_action,
         accessibility_only=EXCLUDED.accessibility_only, scope=EXCLUDED.scope,
         route_id=EXCLUDED.route_id, route_key=EXCLUDED.route_key, direction=EXCLUDED.direction,
         facility_type=EXCLUDED.facility_type, delay_s=EXCLUDED.delay_s,
         valid_from=EXCLUDED.valid_from, valid_to=EXCLUDED.valid_to, end_is_real=EXCLUDED.end_is_real,
         daily_window=EXCLUDED.daily_window, effect_raw=EXCLUDED.effect_raw,
         parse_status=EXCLUDED.parse_status, confidence=EXCLUDED.confidence,
         parser_version=EXCLUDED.parser_version, text_en=EXCLUDED.text_en,
         source_url=EXCLUDED.source_url, detail=EXCLUDED.detail, updated_at=now()
       RETURNING impact_id`,
      [
        alertId, i.impact_key, source, i.impact_type, i.routing_action, i.accessibility_only, i.scope,
        i.route_id, i.route_key, i.direction, i.facility_type, i.delay_s,
        i.valid_from, i.valid_to, i.end_is_real, i.daily_window,
        i.effect_raw, i.parse_status, i.confidence, PARSER_VERSION,
        i.text_en, i.source_url, JSON.stringify(i.detail),
      ],
    );
    await writeStops(client, res.rows[0]!.impact_id, i);
  }
}

async function writeStops(client: PoolClient, impactId: string, i: Impact): Promise<void> {
  await client.query(`DELETE FROM rt.alert_impact_stop WHERE impact_id = $1`, [impactId]);
  if (i.stops.length === 0) return;
  await client.query(
    `INSERT INTO rt.alert_impact_stop (impact_id, stop_id, role, seq, resolution, confidence, raw_text)
     SELECT $1::bigint, t.stop_id, t.role, t.seq, t.resolution, t.confidence, t.raw_text
     FROM UNNEST($2::text[], $3::text[], $4::smallint[], $5::text[], $6::real[], $7::text[])
       AS t(stop_id, role, seq, resolution, confidence, raw_text)
     ON CONFLICT DO NOTHING`,
    [
      impactId,
      i.stops.map((s) => s.stop_id),
      i.stops.map((s) => s.role),
      i.stops.map((s) => s.seq),
      i.stops.map((s) => s.resolution),
      i.stops.map((s) => s.confidence),
      i.stops.map((s) => s.raw_text),
    ],
  );
}
