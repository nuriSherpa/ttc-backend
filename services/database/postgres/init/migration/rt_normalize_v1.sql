-- rt_normalize_v1.sql — normalized realtime layer for vehicles, trip updates and alerts.
-- Additive and idempotent: no column is dropped or retyped, so the router keeps working.
-- Raw/normalized split mirrors alerts: stored facts are written by the ingester at ingest
-- time; anything that depends on "now" is computed in the views at the bottom.
BEGIN;

-- ── vehicles ────────────────────────────────────────────────────────────────
ALTER TABLE rt.vehicle_latest
  ADD COLUMN IF NOT EXISTS ts_age_s   integer,   -- received - vehicle_ts at ingest (s); NULL = no usable timestamp
  ADD COLUMN IF NOT EXISTS trip_state text,      -- normalized TripDescriptor.ScheduleRelationship
  ADD COLUMN IF NOT EXISTS quality    text;      -- ok | stale | no_trip | unmatched_trip | no_position
ALTER TABLE rt.vehicle_latest DROP CONSTRAINT IF EXISTS vehicle_latest_quality_check;
ALTER TABLE rt.vehicle_latest ADD CONSTRAINT vehicle_latest_quality_check
  CHECK (quality IS NULL OR quality IN ('ok','stale','no_trip','unmatched_trip','no_position'));
ALTER TABLE rt.vehicle_latest DROP CONSTRAINT IF EXISTS vehicle_latest_trip_state_check;
ALTER TABLE rt.vehicle_latest ADD CONSTRAINT vehicle_latest_trip_state_check
  CHECK (trip_state IS NULL OR trip_state IN ('scheduled','added','unscheduled','canceled','replacement','duplicated','deleted','new','unknown'));
CREATE INDEX IF NOT EXISTS vehicle_latest_quality_idx ON rt.vehicle_latest (source, quality);

-- ── trip updates ────────────────────────────────────────────────────────────
ALTER TABLE rt.trip_status
  ADD COLUMN IF NOT EXISTS trip_state      text,        -- normalized schedule relationship
  ADD COLUMN IF NOT EXISTS in_static       boolean,     -- trip exists in ref.trip_stops
  ADD COLUMN IF NOT EXISTS eta_status      text,        -- what happened when mapping this trip's stop updates
  ADD COLUMN IF NOT EXISTS feed_ts         timestamptz, -- TripUpdate.timestamp (agency's own clock)
  ADD COLUMN IF NOT EXISTS n_stop_updates  integer,     -- stop updates in the feed
  ADD COLUMN IF NOT EXISTS n_eta_rows      integer;     -- rows written to rt.stop_eta
ALTER TABLE rt.trip_status DROP CONSTRAINT IF EXISTS trip_status_trip_state_check;
ALTER TABLE rt.trip_status ADD CONSTRAINT trip_status_trip_state_check
  CHECK (trip_state IS NULL OR trip_state IN ('scheduled','added','unscheduled','canceled','replacement','duplicated','deleted','new','unknown'));
ALTER TABLE rt.trip_status DROP CONSTRAINT IF EXISTS trip_status_eta_status_check;
ALTER TABLE rt.trip_status ADD CONSTRAINT trip_status_eta_status_check
  CHECK (eta_status IS NULL OR eta_status IN ('mapped','past_only','no_anchor','no_stops','unmatched_trip','cancelled'));
COMMENT ON COLUMN rt.trip_status.schedule_relationship IS
  'GTFS-RT TripDescriptor.ScheduleRelationship as sent: 0 SCHEDULED, 1 ADDED, 2 UNSCHEDULED, 3 CANCELED, 5 REPLACEMENT, 6 DUPLICATED, 7 DELETED, 8 NEW. Use trip_state for the normalized text.';

ALTER TABLE rt.stop_eta
  ADD COLUMN IF NOT EXISTS arrival_at   timestamptz,    -- as sent by the feed
  ADD COLUMN IF NOT EXISTS departure_at timestamptz,    -- as sent by the feed
  ADD COLUMN IF NOT EXISTS delay_basis  text,           -- feed | propagated | skipped
  ADD COLUMN IF NOT EXISTS confidence   real;           -- 0..1
ALTER TABLE rt.stop_eta DROP CONSTRAINT IF EXISTS stop_eta_delay_basis_check;
ALTER TABLE rt.stop_eta ADD CONSTRAINT stop_eta_delay_basis_check
  CHECK (delay_basis IS NULL OR delay_basis IN ('feed','propagated','skipped'));
COMMENT ON COLUMN rt.stop_eta.predicted_at IS
  'Departure time when the feed gives one, else arrival time (so it compares with ref.departures.departs_at). NULL only for skipped stops.';

ALTER TABLE rt.trip_cancellations
  ADD COLUMN IF NOT EXISTS trip_state text NOT NULL DEFAULT 'canceled';  -- canceled | deleted
ALTER TABLE rt.trip_cancellations DROP CONSTRAINT IF EXISTS trip_cancellations_state_check;
ALTER TABLE rt.trip_cancellations ADD CONSTRAINT trip_cancellations_state_check
  CHECK (trip_state IN ('canceled','deleted'));

-- ── helpers ─────────────────────────────────────────────────────────────────
-- "HH:MM-HH:MM" in Toronto time; the window may wrap midnight. NULL window = always.
CREATE OR REPLACE FUNCTION rt.in_daily_window(win text, at timestamptz)
RETURNS boolean LANGUAGE sql STABLE AS $$
  SELECT CASE
    WHEN win IS NULL OR win !~ '^\d{1,2}:\d{2}-\d{1,2}:\d{2}$' THEN true
    ELSE (SELECT CASE WHEN p.s < p.e THEN p.t >= p.s AND p.t < p.e ELSE p.t >= p.s OR p.t < p.e END
            FROM (SELECT split_part(win,'-',1)::time AS s, split_part(win,'-',2)::time AS e,
                         (at AT TIME ZONE 'America/Toronto')::time AS t) p)
  END
$$;

-- Alert impacts in force at `at` (default now), with their stops collected by role.
CREATE OR REPLACE FUNCTION rt.alert_impacts_at(at timestamptz DEFAULT now(), lookahead interval DEFAULT interval '0')
RETURNS TABLE (
  impact_id bigint, alert_id text, source text, impact_type text, routing_action text,
  accessibility_only boolean, scope text, route_id text, route_key text, direction text,
  facility_type text, delay_s integer, valid_from timestamptz, valid_to timestamptz,
  end_is_real boolean, daily_window text, parse_status text, confidence real, text_en text,
  stop_ids text[], closed_stop_ids text[], skipped_stop_ids text[], replacement_stop_ids text[], facility_stop_ids text[]
) LANGUAGE sql STABLE AS $$
  SELECT i.impact_id, i.alert_id, i.source, i.impact_type, i.routing_action,
         i.accessibility_only, i.scope, i.route_id, i.route_key, i.direction,
         i.facility_type, i.delay_s, i.valid_from, i.valid_to,
         i.end_is_real, i.daily_window, i.parse_status, i.confidence, i.text_en,
         COALESCE(array_agg(DISTINCT s.stop_id) FILTER (WHERE s.stop_id IS NOT NULL), '{}'),
         COALESCE(array_agg(DISTINCT s.stop_id) FILTER (WHERE s.role = 'closed'      AND s.stop_id IS NOT NULL), '{}'),
         COALESCE(array_agg(DISTINCT s.stop_id) FILTER (WHERE s.role = 'skipped'     AND s.stop_id IS NOT NULL), '{}'),
         COALESCE(array_agg(DISTINCT s.stop_id) FILTER (WHERE s.role = 'replacement' AND s.stop_id IS NOT NULL), '{}'),
         COALESCE(array_agg(DISTINCT s.stop_id) FILTER (WHERE s.role = 'facility'    AND s.stop_id IS NOT NULL), '{}')
    FROM rt.alert_impact i
    JOIN rt.alert a ON a.alert_id = i.alert_id AND a.status = 'active'
    LEFT JOIN rt.alert_impact_stop s ON s.impact_id = i.impact_id
   WHERE (i.valid_from IS NULL OR i.valid_from <= at + lookahead)
     AND (i.valid_to   IS NULL OR i.valid_to   >  at)
     AND rt.in_daily_window(i.daily_window, at)
   GROUP BY i.impact_id
$$;

-- ── router-facing views (all "now"-relative logic lives here) ────────────────
CREATE OR REPLACE VIEW rt.v_vehicle_live AS
SELECT source, vehicle_id, trip_id, route_id, direction_id, trip_state,
       lat, lon, bearing, speed_mps, current_stop_id, current_stop_sequence, current_status,
       occupancy, current_ordinal, stops_remaining, service_state, vehicle_ts, received_at,
       EXTRACT(EPOCH FROM now() - vehicle_ts)::int AS age_s
  FROM rt.vehicle_latest
 WHERE quality = 'ok'
   AND received_at > now() - interval '2 minutes'
   AND vehicle_ts  > now() - interval '2 minutes';

CREATE OR REPLACE VIEW rt.v_stop_eta_live AS
SELECT e.source, e.trip_id, e.service_date, e.stop_sequence, e.stop_id,
       e.scheduled_at, e.predicted_at, e.arrival_at, e.departure_at, e.delay_s,
       e.is_skipped, e.delay_basis, e.confidence, e.received_at
  FROM rt.stop_eta e
 WHERE e.received_at > now() - interval '2 minutes';

CREATE OR REPLACE VIEW rt.v_trip_cancelled AS
SELECT source, trip_id, service_date, trip_state, received_at
  FROM rt.trip_cancellations
 WHERE received_at > now() - interval '2 hours';

CREATE OR REPLACE VIEW rt.v_alert_impact_active AS
SELECT * FROM rt.alert_impacts_at(now());

-- One place to see whether each feed is healthy and usable.
CREATE OR REPLACE VIEW rt.v_ingest_health AS
SELECT source, 'vehicle_quality'::text AS metric, COALESCE(quality,'(unset)') AS value, count(*) AS n
  FROM rt.vehicle_latest WHERE received_at > now() - interval '5 minutes' GROUP BY 1,3
UNION ALL
SELECT source, 'trip_state', COALESCE(trip_state,'(unset)'), count(*)
  FROM rt.trip_status WHERE received_at > now() - interval '5 minutes' GROUP BY 1,3
UNION ALL
SELECT source, 'eta_status', COALESCE(eta_status,'(unset)'), count(*)
  FROM rt.trip_status WHERE received_at > now() - interval '5 minutes' GROUP BY 1,3
UNION ALL
SELECT source, 'eta_basis', COALESCE(delay_basis,'(unset)'), count(*)
  FROM rt.stop_eta WHERE received_at > now() - interval '5 minutes' GROUP BY 1,3
UNION ALL
SELECT source, 'impact_action', routing_action, count(*)
  FROM rt.alert_impact GROUP BY 1,3;

COMMIT;
