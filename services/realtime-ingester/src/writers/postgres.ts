import type { Pool, PoolClient } from 'pg';
import type { Logger } from '../logger.js';
import type { ParsedVehicle, ParsedTrip, ParsedTripStop, ParsedAlert } from '../decode/types.js';
import { writeAlerts } from '../alerts/writer.js';
import { normalizeVehicle, type NormalizedVehicle } from '../normalize/vehicle.js';
import {
  tripStateOf,
  isCancelledState,
  stopKind,
  predictedOf,
  etaConfidence,
  PROPAGATED_CONFIDENCE,
} from '../normalize/trip.js';

export interface SourceBatch {
  vehicles: ParsedVehicle[] | null; // null = not polled / failed this cycle
  trips: ParsedTrip[] | null;
  alerts: ParsedAlert[] | null; // null = skip reconcile, keep stored alerts
}

const today = (tz: string) =>
  new Intl.DateTimeFormat('en-CA', {
    timeZone: tz,
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
  }).format(new Date());

const fmtDate = (d: string | null) =>
  d && /^\d{8}$/.test(d) ? `${d.slice(0, 4)}-${d.slice(4, 6)}-${d.slice(6, 8)}` : null;

export async function writeAll(
  pg: Pool,
  source: string,
  tz: string,
  batch: SourceBatch,
  log: Logger,
): Promise<void> {
  const client = await pg.connect();
  try {
    await client.query('BEGIN');
    await client.query('SET LOCAL synchronous_commit = off');

    if (batch.vehicles) {
      const vehicles = batch.vehicles.map((v) => normalizeVehicle(source, v));
      await writeVehicleLatest(client, source, vehicles);
      await writeVehicleProgress(client, source);
      await writeVehicleSamples(client, source, vehicles);
    }
    if (batch.trips) {
      const svc = await resolveServiceDates(client, source, batch.trips, tz);
      await writeTripStatus(client, source, batch.trips, svc);
      await writeStopEta(client, source, batch.trips, svc, log);
      await writeCancellations(client, source, batch.trips, svc);
    }
    if (batch.alerts) await writeAlerts(client, source, batch.alerts, log);

    await client.query('COMMIT');
  } catch (err) {
    await client.query('ROLLBACK');
    throw err;
  } finally {
    client.release();
  }
}

// ── vehicles ──────────────────────────────────────────────────────────────

async function writeVehicleLatest(client: PoolClient, source: string, rows: NormalizedVehicle[]) {
  if (rows.length === 0) return;
  await client.query(
    `
    INSERT INTO rt.vehicle_latest (
      source, vehicle_id, trip_id, route_id, direction_id, schedule_relationship,
      lat, lon, bearing, speed_mps,
      current_stop_id, current_stop_sequence, current_status, occupancy,
      vehicle_ts, vehicle_label, start_date, congestion_level,
      ts_age_s, trip_state, quality, received_at
    )
    SELECT
      $18::text, t.vehicle_id, t.trip_id, t.route_id, t.direction_id, t.schedule_relationship,
      t.lat, t.lon, t.bearing, t.speed_mps,
      t.current_stop_id, t.current_stop_sequence, t.current_status, t.occupancy,
      t.vehicle_ts, t.vehicle_label, t.start_date, t.congestion_level,
      t.ts_age_s, t.trip_state, NULL, now()
    FROM UNNEST(
      $1::text[], $2::text[], $3::text[], $4::smallint[], $5::smallint[],
      $6::double precision[], $7::double precision[], $8::real[], $9::real[],
      $10::text[], $11::integer[], $12::smallint[], $13::smallint[],
      $14::timestamptz[], $15::text[], $16::date[], $17::smallint[],
      $19::integer[], $20::text[]
    ) AS t(
      vehicle_id, trip_id, route_id, direction_id, schedule_relationship,
      lat, lon, bearing, speed_mps,
      current_stop_id, current_stop_sequence, current_status, occupancy,
      vehicle_ts, vehicle_label, start_date, congestion_level,
      ts_age_s, trip_state
    )
    ON CONFLICT (source, vehicle_id) DO UPDATE SET
      trip_id               = EXCLUDED.trip_id,
      route_id              = EXCLUDED.route_id,
      direction_id          = EXCLUDED.direction_id,
      schedule_relationship = EXCLUDED.schedule_relationship,
      lat                   = EXCLUDED.lat,
      lon                   = EXCLUDED.lon,
      bearing               = EXCLUDED.bearing,
      speed_mps             = EXCLUDED.speed_mps,
      current_stop_id       = EXCLUDED.current_stop_id,
      current_stop_sequence = EXCLUDED.current_stop_sequence,
      current_status        = EXCLUDED.current_status,
      occupancy             = EXCLUDED.occupancy,
      vehicle_ts            = EXCLUDED.vehicle_ts,
      vehicle_label         = EXCLUDED.vehicle_label,
      start_date            = EXCLUDED.start_date,
      congestion_level      = EXCLUDED.congestion_level,
      ts_age_s              = EXCLUDED.ts_age_s,
      trip_state            = EXCLUDED.trip_state,
      quality               = NULL,
      received_at           = now()
    `,
    [
      rows.map((r) => r.vehicle_id),
      rows.map((r) => r.trip_id),
      rows.map((r) => r.route_id),
      rows.map((r) => r.direction_id),
      rows.map((r) => r.schedule_relationship),
      rows.map((r) => r.lat),
      rows.map((r) => r.lon),
      rows.map((r) => r.bearing),
      rows.map((r) => r.speed_mps),
      rows.map((r) => r.current_stop_id),
      rows.map((r) => r.current_stop_sequence),
      rows.map((r) => r.current_status),
      rows.map((r) => r.occupancy),
      rows.map((r) => r.vehicle_ts),
      rows.map((r) => r.vehicle_label),
      rows.map((r) => fmtDate(r.start_date)),
      rows.map((r) => r.congestion_level),
      source,
      rows.map((r) => r.ts_age_s),
      rows.map((r) => r.trip_state),
    ],
  );
}

/** Max age of a vehicle's own timestamp for it to count as live. */
const VEHICLE_MAX_AGE_S = 120;

async function writeVehicleProgress(client: PoolClient, source: string) {
  await client.query(
    `
    WITH cur AS (
      SELECT v.vehicle_id, v.current_status,
             COALESCE(c.ordinal, by_stop.ordinal, by_eta.ordinal) AS cur_ord,
             (SELECT max(ts.ordinal) FROM ref.trip_stops ts
               WHERE ts.source = v.source AND ts.trip_id = v.trip_id) AS max_ord
        FROM rt.vehicle_latest v
        LEFT JOIN ref.trip_stops c
          ON c.source = v.source AND c.trip_id = v.trip_id
         AND c.stop_sequence = v.current_stop_sequence
        -- No sequence but a stop id (GO): find that stop on the trip. A loop trip can list it
        -- twice, so take the call scheduled closest to the vehicle's timestamp.
        LEFT JOIN LATERAL (
          SELECT s.ordinal
            FROM ref.trip_stops s
            LEFT JOIN ref.departures d
              ON d.service_date = ANY (ARRAY[ops.today() - 1, ops.today()])
             AND d.trip_id = s.trip_id AND d.ordinal = s.ordinal
           WHERE v.current_stop_sequence IS NULL
             AND s.source = v.source AND s.trip_id = v.trip_id AND s.stop_id = v.current_stop_id
           ORDER BY abs(EXTRACT(EPOCH FROM (d.departs_at - v.vehicle_ts))) NULLS LAST, s.ordinal
           LIMIT 1
        ) by_stop ON true
        -- Neither (MiWay): the next stop the trip update still predicts ahead of the vehicle.
        -- These are the predictions stored by the previous cycle.
        LEFT JOIN LATERAL (
          SELECT s.ordinal
            FROM rt.stop_eta e
            JOIN ref.trip_stops s ON s.trip_id = e.trip_id AND s.stop_sequence = e.stop_sequence
           WHERE v.current_stop_sequence IS NULL AND v.current_stop_id IS NULL
             AND e.source = v.source AND e.trip_id = v.trip_id
             AND e.delay_basis = 'feed' AND e.predicted_at >= v.vehicle_ts
             AND e.received_at > now() - interval '2 minutes'
           ORDER BY e.predicted_at, e.stop_sequence
           LIMIT 1
        ) by_eta ON true
       WHERE v.source = $1 AND v.received_at = now()
    )
    UPDATE rt.vehicle_latest v
       SET current_ordinal = cur.cur_ord,
           stops_remaining = cur.max_ord - cur.cur_ord,
           service_state = CASE
             WHEN cur.cur_ord IS NULL THEN 'unknown'
             WHEN cur.cur_ord = 1 THEN 'not_started'
             WHEN cur.cur_ord >= cur.max_ord AND cur.current_status = 1 THEN 'finished'
             ELSE 'in_service' END,
           quality = CASE
             WHEN v.lat IS NULL OR v.lon IS NULL THEN 'no_position'
             WHEN v.trip_id IS NULL THEN 'no_trip'
             WHEN cur.max_ord IS NULL THEN 'unmatched_trip'
             WHEN v.ts_age_s IS NULL OR v.ts_age_s > $2 THEN 'stale'
             ELSE 'ok' END
      FROM cur
     WHERE v.source = $1 AND v.vehicle_id = cur.vehicle_id
    `,
    [source, VEHICLE_MAX_AGE_S],
  );
}

// History is only worth a row when the vehicle actually moved or reported anew. Feeds repeat
// the same position for minutes (GO, YRT), which would otherwise be re-stored every poll.
const lastSample = new Map<string, string>(); // "source|vehicle_id" -> signature

function changedSamples(source: string, rows: NormalizedVehicle[]): NormalizedVehicle[] {
  const out: NormalizedVehicle[] = [];
  const seen = new Set<string>();
  for (const r of rows) {
    const key = `${source}|${r.vehicle_id}`;
    seen.add(key);
    const sig = `${r.vehicle_ts?.getTime() ?? ''}|${r.lat}|${r.lon}`;
    if (lastSample.get(key) === sig) continue;
    lastSample.set(key, sig);
    out.push(r);
  }
  const prefix = `${source}|`;
  for (const k of lastSample.keys()) if (k.startsWith(prefix) && !seen.has(k)) lastSample.delete(k);
  return out;
}

async function writeVehicleSamples(client: PoolClient, source: string, all: NormalizedVehicle[]) {
  const rows = changedSamples(
    source,
    all.filter((r) => r.lat != null && r.lon != null), // a sample without a position is not history
  );
  if (rows.length === 0) return;
  await client.query(
    `
    INSERT INTO rt.vehicle_samples (
      source, vehicle_id, trip_id, route_id, direction_id,
      lat, lon, bearing, speed_mps,
      current_stop_id, current_stop_sequence, current_status, occupancy, vehicle_ts
    )
    SELECT $14::text, t.vehicle_id, t.trip_id, t.route_id, t.direction_id,
           t.lat, t.lon, t.bearing, t.speed_mps,
           t.current_stop_id, t.current_stop_sequence, t.current_status, t.occupancy, t.vehicle_ts
    FROM UNNEST(
      $1::text[], $2::text[], $3::text[], $4::smallint[],
      $5::double precision[], $6::double precision[], $7::real[], $8::real[],
      $9::text[], $10::integer[], $11::smallint[], $12::smallint[], $13::timestamptz[]
    ) AS t(vehicle_id, trip_id, route_id, direction_id, lat, lon, bearing, speed_mps,
           current_stop_id, current_stop_sequence, current_status, occupancy, vehicle_ts)
    `,
    [
      rows.map((r) => r.vehicle_id),
      rows.map((r) => r.trip_id),
      rows.map((r) => r.route_id),
      rows.map((r) => r.direction_id),
      rows.map((r) => r.lat),
      rows.map((r) => r.lon),
      rows.map((r) => r.bearing),
      rows.map((r) => r.speed_mps),
      rows.map((r) => r.current_stop_id),
      rows.map((r) => r.current_stop_sequence),
      rows.map((r) => r.current_status),
      rows.map((r) => r.occupancy),
      rows.map((r) => r.vehicle_ts),
      source,
    ],
  );
}

// ── trip updates ──────────────────────────────────────────────────────────

/**
 * Service date per trip. Feeds that send start_date (GO, YRT, MiWay) are trusted. TTC sends none,
 * and "today" is wrong for trips of the previous service day after midnight (and for a trip id
 * that runs every day), so the date is chosen as the one whose scheduled departure is closest
 * to the predicted time of the trip's first timed stop.
 */
async function resolveServiceDates(
  client: PoolClient,
  source: string,
  trips: ParsedTrip[],
  tz: string,
): Promise<Map<string, string>> {
  const out = new Map<string, string>();
  const fallback = today(tz);
  const need: Array<{ trip_id: string; stop_sequence: number; at: Date }> = [];
  for (const t of trips) {
    const fixed = fmtDate(t.start_date);
    if (fixed) {
      out.set(t.trip_id, fixed);
      continue;
    }
    out.set(t.trip_id, fallback);
    const s = t.stops.find((x) => stopKind(x) === 'timed' && x.stop_sequence > 0);
    if (s) need.push({ trip_id: t.trip_id, stop_sequence: s.stop_sequence, at: predictedOf(s)! });
  }
  if (need.length === 0) return out;

  const { rows } = await client.query<{ trip_id: string; service_date: string }>(
    `
    SELECT DISTINCT ON (q.trip_id) q.trip_id, d.service_date::text AS service_date
      FROM UNNEST($1::text[], $2::integer[], $3::timestamptz[]) AS q(trip_id, stop_sequence, at)
      JOIN ref.trip_stops s ON s.trip_id = q.trip_id AND s.stop_sequence = q.stop_sequence AND s.source = $4
      JOIN ref.departures d
        ON d.service_date = ANY (ARRAY[ops.today() - 1, ops.today(), ops.today() + 1])
       AND d.trip_id = q.trip_id AND d.ordinal = s.ordinal
     ORDER BY q.trip_id, abs(EXTRACT(EPOCH FROM (d.departs_at - q.at)))
    `,
    [need.map((n) => n.trip_id), need.map((n) => n.stop_sequence), need.map((n) => n.at), source],
  );
  for (const r of rows) out.set(r.trip_id, r.service_date);
  return out;
}

async function writeTripStatus(
  client: PoolClient,
  source: string,
  rows: ParsedTrip[],
  svc: Map<string, string>,
) {
  if (rows.length === 0) return;
  await client.query(
    `
    INSERT INTO rt.trip_status (
      source, trip_id, service_date, route_id, direction_id, vehicle_id,
      schedule_relationship, trip_state, feed_ts, n_stop_updates,
      in_static, eta_status, n_eta_rows, received_at, is_active
    )
    SELECT $10::text, t.trip_id, t.service_date::date, t.route_id, t.direction_id, t.vehicle_id,
           t.schedule_relationship, t.trip_state, t.feed_ts, t.n_stop_updates,
           NULL, NULL, NULL, now(), true
    FROM UNNEST(
      $1::text[], $2::text[], $3::text[], $4::smallint[], $5::text[], $6::smallint[],
      $7::text[], $8::timestamptz[], $9::integer[]
    ) AS t(trip_id, service_date, route_id, direction_id, vehicle_id, schedule_relationship,
           trip_state, feed_ts, n_stop_updates)
    ON CONFLICT (trip_id, service_date) DO UPDATE SET
      source                = EXCLUDED.source,
      route_id              = EXCLUDED.route_id,
      direction_id          = EXCLUDED.direction_id,
      vehicle_id            = EXCLUDED.vehicle_id,
      schedule_relationship = EXCLUDED.schedule_relationship,
      trip_state            = EXCLUDED.trip_state,
      feed_ts               = EXCLUDED.feed_ts,
      n_stop_updates        = EXCLUDED.n_stop_updates,
      in_static             = NULL,
      eta_status            = NULL,
      n_eta_rows            = NULL,
      received_at           = now(),
      is_active             = true
    `,
    [
      rows.map((r) => r.trip_id),
      rows.map((r) => svc.get(r.trip_id)!),
      rows.map((r) => r.route_id),
      rows.map((r) => r.direction_id),
      rows.map((r) => r.vehicle_id),
      rows.map((r) => r.schedule_relationship),
      rows.map((r) => tripStateOf(r.schedule_relationship)),
      rows.map((r) => r.timestamp),
      rows.map((r) => r.stops.length),
      source,
    ],
  );
}

/** Canceled and DELETED trips cannot be boarded; both are listed so the router can skip them. */
async function writeCancellations(
  client: PoolClient,
  source: string,
  trips: ParsedTrip[],
  svc: Map<string, string>,
) {
  const cancelled = trips
    .map((t) => ({ t, state: tripStateOf(t.schedule_relationship) }))
    .filter((x): x is { t: ParsedTrip; state: 'canceled' | 'deleted' } =>
      isCancelledState(x.state),
    );
  const ids = cancelled.map((c) => c.t.trip_id);
  // trips feed is a full dataset: cancellations no longer present are un-cancelled
  await client.query(
    `DELETE FROM rt.trip_cancellations WHERE source = $1 AND NOT (trip_id = ANY($2::text[]))`,
    [source, ids],
  );
  if (cancelled.length === 0) return;
  await client.query(
    `
    INSERT INTO rt.trip_cancellations (source, trip_id, service_date, trip_state, received_at)
    SELECT $4::text, t.trip_id, t.service_date::date, t.trip_state, now()
    FROM UNNEST($1::text[], $2::text[], $3::text[]) AS t(trip_id, service_date, trip_state)
    ON CONFLICT (trip_id, service_date) DO UPDATE
      SET received_at = now(), source = EXCLUDED.source, trip_state = EXCLUDED.trip_state
    `,
    [ids, cancelled.map((c) => svc.get(c.t.trip_id)!), cancelled.map((c) => c.state), source],
  );
}

type EtaRow = {
  trip_id: string;
  service_date: string;
  ordinal: number;
  stop_sequence: number;
  stop_id: string;
  predicted_at: Date | null;
  arrival_at: Date | null;
  departure_at: Date | null;
  is_skipped: boolean;
  basis: 'feed' | 'propagated' | 'skipped';
  confidence: number;
};
type EtaStatus = 'mapped' | 'past_only' | 'no_anchor' | 'no_stops' | 'unmatched_trip' | 'cancelled';

async function writeStopEta(
  client: PoolClient,
  source: string,
  trips: ParsedTrip[],
  svc: Map<string, string>,
  log: Logger,
) {
  await client.query(
    `DELETE FROM rt.stop_eta WHERE source = $1 AND predicted_at < now() - interval '1 minute'`,
    [source],
  );
  await client.query(
    `DELETE FROM rt.stop_eta WHERE source = $1 AND received_at < now() - interval '2 minutes'`,
    [source],
  );
  if (trips.length === 0) return;

  const tripIds = trips.map((t) => t.trip_id);
  const tripDates = trips.map((t) => svc.get(t.trip_id)!);

  // Vehicle currently serving each (trip, service date), if one is reporting.
  const { rows: vehRows } = await client.query<{
    trip_id: string;
    current_stop_sequence: number | null;
    current_status: number | null;
    has_live_vehicle: boolean;
  }>(
    `
    SELECT q.trip_id, v.current_stop_sequence, v.current_status,
           (v.vehicle_id IS NOT NULL) AS has_live_vehicle
      FROM UNNEST($1::text[], $2::date[]) AS q(trip_id, service_date)
      JOIN rt.trip_status ts ON ts.trip_id = q.trip_id AND ts.service_date = q.service_date
      LEFT JOIN rt.vehicle_latest v
        ON v.source = ts.source AND v.vehicle_id = ts.vehicle_id AND v.trip_id = ts.trip_id
       AND v.received_at > now() - interval '3 minutes'
    `,
    [tripIds, tripDates],
  );
  const vehMap = new Map(vehRows.map((r) => [r.trip_id, r]));

  const { rows: stopRows } = await client.query<{
    trip_id: string;
    ordinal: number;
    stop_sequence: number;
    stop_id: string;
  }>(
    `SELECT trip_id, ordinal, stop_sequence, stop_id
       FROM ref.trip_stops
      WHERE source = $2 AND trip_id = ANY($1::text[])
      ORDER BY trip_id, ordinal`,
    [tripIds, source],
  );

  type Stop = { ordinal: number; stop_sequence: number; stop_id: string };
  const stopsByTrip = new Map<string, Stop[]>();
  for (const r of stopRows) {
    let arr = stopsByTrip.get(r.trip_id);
    if (!arr) stopsByTrip.set(r.trip_id, (arr = []));
    arr.push({ ordinal: r.ordinal, stop_sequence: r.stop_sequence, stop_id: r.stop_id });
  }

  const flat = new Map<string, EtaRow>(); // key: trip|date|stop_sequence (an upsert cannot hit a row twice)
  const status = new Map<string, EtaStatus>();
  const cutoff = Date.now() - 30_000;
  const stats = {
    by_seq: 0,
    by_pos: 0,
    by_stop_id: 0,
    seq_rejected: 0,
    no_anchor: 0,
    past_dropped: 0,
  };

  for (const t of trips) {
    const date = svc.get(t.trip_id)!;
    const schedule = stopsByTrip.get(t.trip_id);
    if (isCancelledState(tripStateOf(t.schedule_relationship))) {
      status.set(t.trip_id, 'cancelled');
      continue;
    }
    if (!schedule) {
      status.set(t.trip_id, 'unmatched_trip');
      continue;
    }
    if (t.stops.length === 0) {
      status.set(t.trip_id, 'no_stops');
      continue;
    }
    const veh = vehMap.get(t.trip_id);
    const hasVeh = veh?.has_live_vehicle ?? false;
    const curOrd =
      veh?.current_stop_sequence != null
        ? schedule.find((s) => s.stop_sequence === veh.current_stop_sequence)?.ordinal
        : undefined;

    // Timed stops already behind the vehicle are dropped. Skipped and NO_DATA stops carry no time
    // (MiWay skips arrive without one), so they must be kept: dropping them hid every MiWay skip.
    const live = t.stops.filter((s) => {
      if (stopKind(s) !== 'timed') return true;
      if (predictedOf(s)!.getTime() < cutoff) {
        stats.past_dropped++;
        return false;
      }
      return true;
    });
    if (live.length === 0) {
      status.set(t.trip_id, 'past_only');
      continue;
    }

    const emit = (u: ParsedTripStop, ours: Stop) => {
      const kind = stopKind(u);
      flat.set(`${t.trip_id}|${date}|${ours.stop_sequence}`, {
        trip_id: t.trip_id,
        service_date: date,
        ordinal: ours.ordinal,
        stop_sequence: ours.stop_sequence,
        stop_id: ours.stop_id,
        predicted_at: kind === 'no_data' ? null : predictedOf(u),
        arrival_at: u.arrival_time,
        departure_at: u.departure_time,
        is_skipped: kind === 'skipped',
        basis: kind === 'skipped' ? 'skipped' : kind === 'no_data' ? 'propagated' : 'feed',
        confidence:
          kind === 'skipped'
            ? 1
            : kind === 'no_data'
              ? PROPAGATED_CONFIDENCE
              : etaConfidence(hasVeh),
      });
    };

    const bySeq = new Map(schedule.map((s) => [s.stop_sequence, s]));
    const matched = live.filter((s) => bySeq.has(s.stop_sequence));
    let useSeq = matched.length > 0 && matched.length >= Math.ceil(live.length * 0.9);

    if (useSeq && curOrd != null) {
      const firstOrd = bySeq.get(matched[0]!.stop_sequence)!.ordinal;
      if (Math.abs(firstOrd - curOrd) > 3) {
        useSeq = false;
        stats.seq_rejected++;
      }
    }

    if (useSeq) {
      stats.by_seq++;
      for (const u of matched) emit(u, bySeq.get(u.stop_sequence)!);
      continue;
    }

    if (curOrd == null) {
      // No usable sequence or vehicle position (GO sends neither): match by stop_id,
      // as an ordered subsequence of the static stops so loop routes resolve correctly.
      const prefix = `${source}:`;
      const norm = (id: string) => (id.startsWith(prefix) ? id.slice(prefix.length) : id);
      const ids = schedule.map((s) => norm(s.stop_id));
      let p = 0;
      const hits: Array<{ u: (typeof live)[number]; ours: Stop }> = [];
      for (const u of live) {
        if (u.stop_id == null) continue;
        const i = ids.indexOf(norm(String(u.stop_id)), p);
        if (i >= 0) {
          hits.push({ u, ours: schedule[i]! });
          p = i + 1;
        }
      }
      if (hits.length > 0 && hits.length >= Math.ceil(live.length * 0.9)) {
        stats.by_stop_id++;
        for (const { u, ours } of hits) emit(u, ours);
      } else {
        stats.no_anchor++;
      }
      continue;
    }

    const stoppedAt = veh?.current_status === 1;
    const rest =
      stoppedAt && live[0]!.stop_sequence === veh?.current_stop_sequence ? live.slice(1) : live;
    const upcoming = schedule.filter((s) => s.ordinal >= (stoppedAt ? curOrd + 1 : curOrd));
    const limit = Math.min(rest.length, upcoming.length);
    stats.by_pos++;
    for (let i = 0; i < limit; i++) emit(rest[i]!, upcoming[i]!);
  }

  log.debug({ trips: trips.length, rows: flat.size, ...stats }, 'eta mapping');

  await client.query(`DELETE FROM rt.stop_eta WHERE source = $2 AND trip_id = ANY($1::text[])`, [
    tripIds,
    source,
  ]);

  const rows = [...flat.values()];
  if (rows.length > 0) {
    await client.query(
      `
      INSERT INTO rt.stop_eta (
        source, trip_id, service_date, stop_sequence, stop_id,
        scheduled_at, predicted_at, arrival_at, departure_at, delay_s,
        is_skipped, delay_basis, confidence, received_at
      )
      SELECT $12::text, t.trip_id, t.service_date::date, t.stop_sequence, t.stop_id,
             d.departs_at, t.predicted_at, t.arrival_at, t.departure_at,
             CASE WHEN t.predicted_at IS NOT NULL AND d.departs_at IS NOT NULL
                  THEN EXTRACT(EPOCH FROM (t.predicted_at - d.departs_at))::int END,
             t.is_skipped, t.basis, t.confidence, now()
      FROM UNNEST(
        $1::text[], $2::text[], $3::integer[], $4::text[], $5::integer[],
        $6::timestamptz[], $7::timestamptz[], $8::timestamptz[], $9::boolean[], $10::text[], $11::real[]
      ) AS t(trip_id, service_date, ordinal, stop_id, stop_sequence,
             predicted_at, arrival_at, departure_at, is_skipped, basis, confidence)
      LEFT JOIN LATERAL (
        SELECT d2.departs_at
          FROM ref.departures d2
         WHERE d2.service_date = t.service_date::date AND d2.trip_id = t.trip_id AND d2.ordinal = t.ordinal
         LIMIT 1
      ) d ON true
      ON CONFLICT (trip_id, service_date, stop_sequence) DO UPDATE SET
        source       = EXCLUDED.source,
        stop_id      = EXCLUDED.stop_id,
        scheduled_at = EXCLUDED.scheduled_at,
        predicted_at = EXCLUDED.predicted_at,
        arrival_at   = EXCLUDED.arrival_at,
        departure_at = EXCLUDED.departure_at,
        delay_s      = EXCLUDED.delay_s,
        is_skipped   = EXCLUDED.is_skipped,
        delay_basis  = EXCLUDED.delay_basis,
        confidence   = EXCLUDED.confidence,
        received_at  = now()
      `,
      [
        rows.map((r) => r.trip_id),
        rows.map((r) => r.service_date),
        rows.map((r) => r.ordinal),
        rows.map((r) => r.stop_id),
        rows.map((r) => r.stop_sequence),
        rows.map((r) => r.predicted_at),
        rows.map((r) => r.arrival_at),
        rows.map((r) => r.departure_at),
        rows.map((r) => r.is_skipped),
        rows.map((r) => r.basis),
        rows.map((r) => r.confidence),
        source,
      ],
    );

    // NO_DATA stops: carry the delay of the nearest earlier real prediction forward (the GTFS-RT
    // rule), applied to the scheduled time. A NO_DATA stop with nothing before it has no basis
    // and is removed rather than guessed.
    await client.query(
      `
      UPDATE rt.stop_eta e
         SET delay_s      = x.d,
             predicted_at = e.scheduled_at + x.d * interval '1 second',
             delay_basis  = 'propagated'
        FROM (
          SELECT n.trip_id, n.service_date, n.stop_sequence,
                 (SELECT p.delay_s FROM rt.stop_eta p
                   WHERE p.trip_id = n.trip_id AND p.service_date = n.service_date
                     AND p.stop_sequence < n.stop_sequence
                     AND p.delay_basis = 'feed' AND p.delay_s IS NOT NULL
                   ORDER BY p.stop_sequence DESC LIMIT 1) AS d
            FROM rt.stop_eta n
           WHERE n.source = $1 AND n.trip_id = ANY($2::text[])
             AND n.predicted_at IS NULL AND NOT n.is_skipped AND n.scheduled_at IS NOT NULL
        ) x
       WHERE e.trip_id = x.trip_id AND e.service_date = x.service_date
         AND e.stop_sequence = x.stop_sequence AND x.d IS NOT NULL
      `,
      [source, tripIds],
    );
    await client.query(
      `DELETE FROM rt.stop_eta
        WHERE source = $1 AND trip_id = ANY($2::text[]) AND predicted_at IS NULL AND NOT is_skipped`,
      [source, tripIds],
    );
  }

  // Record, per trip, what the mapping achieved (rows are counted after propagation/cleanup).
  const { rows: counts } = await client.query<{ trip_id: string; n: number }>(
    `SELECT trip_id, count(*)::int AS n FROM rt.stop_eta
      WHERE source = $1 AND trip_id = ANY($2::text[]) GROUP BY trip_id`,
    [source, tripIds],
  );
  const nBy = new Map(counts.map((c) => [c.trip_id, c.n]));
  await client.query(
    `
    UPDATE rt.trip_status ts
       SET in_static = q.in_static, eta_status = q.eta_status, n_eta_rows = q.n
      FROM UNNEST($1::text[], $2::date[], $3::boolean[], $4::text[], $5::integer[])
           AS q(trip_id, service_date, in_static, eta_status, n)
     WHERE ts.trip_id = q.trip_id AND ts.service_date = q.service_date
    `,
    [
      tripIds,
      tripDates,
      tripIds.map((id) => stopsByTrip.has(id)),
      tripIds.map((id) => {
        const st = status.get(id);
        if (st) return st;
        return (nBy.get(id) ?? 0) > 0 ? 'mapped' : 'no_anchor';
      }),
      tripIds.map((id) => nBy.get(id) ?? 0),
    ],
  );
}
