-- migration_v4_walk_rt.sql: pair-keyed walking, multi-agency realtime, normalized alerts, detour overlay
BEGIN;

DO $$
DECLARE t text; n bigint;
BEGIN
  FOREACH t IN ARRAY ARRAY['rt.alert','rt.vehicle_latest','rt.vehicle_samples','rt.trip_status','rt.stop_eta','ref.walk_pairs'] LOOP
    EXECUTE format('SELECT count(*) FROM %s', t) INTO n;
    IF n > 0 THEN RAISE EXCEPTION 'v4 expects % to be empty (% rows): run it before loading data', t, n; END IF;
  END LOOP;
END $$;

-- ============================ A. WALKING ============================
DROP VIEW  IF EXISTS ref.footpaths;
DROP TABLE IF EXISTS ref.transfer_pairs;
DROP TABLE IF EXISTS ops.walk_build;
DROP TABLE IF EXISTS ref.walk_pairs;

-- Keyed by the stop pair, not the feed: a walk between two fixed points does not change when a feed updates.
CREATE TABLE ref.walk_pairs (
  router_version  text NOT NULL,
  from_stop_id    text NOT NULL,
  to_stop_id      text NOT NULL,
  seconds         double precision NOT NULL CHECK (seconds > 0),
  distance_m      double precision NOT NULL CHECK (distance_m > 0),
  unreliable_pct  double precision NOT NULL DEFAULT 0 CHECK (unreliable_pct BETWEEN 0 AND 100),
  n_crossings     integer NOT NULL DEFAULT 0,
  n_turns         integer NOT NULL DEFAULT 0,
  flags           text[]  NOT NULL DEFAULT '{}',
  from_lat double precision NOT NULL, from_lon double precision NOT NULL,
  to_lat   double precision NOT NULL, to_lon   double precision NOT NULL,
  geometry        jsonb,
  computed_at     timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (router_version, from_stop_id, to_stop_id),
  CHECK (from_stop_id <> to_stop_id)
);
CREATE INDEX ref_walk_pairs_to_idx ON ref.walk_pairs (router_version, to_stop_id);
COMMENT ON TABLE ref.walk_pairs IS 'Directed walking times between namespaced stop ids, per walker build signature. Independent of feed versions.';

CREATE INDEX IF NOT EXISTS ref_stop_points_lat_idx ON ref.stop_points (stop_lat);

CREATE FUNCTION ref.haversine_m(lat1 double precision, lon1 double precision, lat2 double precision, lon2 double precision)
RETURNS double precision LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
  SELECT 2 * 6371000 * asin(least(1, sqrt(
           sin(radians(lat2 - lat1) / 2) ^ 2
         + cos(radians(lat1)) * cos(radians(lat2)) * sin(radians(lon2 - lon1) / 2) ^ 2))) $$;

-- Every pair worth pre-computing: stops within p_radius_m (nearest p_max_per_stop per stop, any agency),
-- plus every transfer declared in a feed (ref.transfers) or by hand (net.transfer) within p_declared_max_m.
-- Stops that share a parent station are skipped (pathways cover those).
CREATE FUNCTION ref.walk_candidates(
  p_radius_m double precision DEFAULT 400,
  p_max_per_stop integer DEFAULT 25,
  p_declared_max_m double precision DEFAULT 1500)
RETURNS TABLE (from_stop_id text, to_stop_id text,
               from_lat double precision, from_lon double precision,
               to_lat double precision, to_lon double precision,
               straight_m double precision)
LANGUAGE sql STABLE AS $$
  WITH near AS (
    SELECT a.stop_id AS f, b.stop_id AS t,
           row_number() OVER (PARTITION BY a.stop_id
                              ORDER BY ref.haversine_m(a.stop_lat, a.stop_lon, b.stop_lat, b.stop_lon), b.stop_id) AS rn
      FROM ref.stop_points a
      JOIN ref.stop_points b
        ON b.stop_id <> a.stop_id
       AND b.stop_lat BETWEEN a.stop_lat - p_radius_m / 111000.0 AND a.stop_lat + p_radius_m / 111000.0
       AND b.stop_lon BETWEEN a.stop_lon - p_radius_m / (111000.0 * cos(radians(a.stop_lat)))
                          AND a.stop_lon + p_radius_m / (111000.0 * cos(radians(a.stop_lat)))
     WHERE ref.haversine_m(a.stop_lat, a.stop_lon, b.stop_lat, b.stop_lon) <= p_radius_m
       AND NOT (a.parent_station IS NOT NULL AND a.parent_station = b.parent_station)
  ), declared AS (
    SELECT x.f, x.t
      FROM (SELECT tr.from_stop_id AS f, tr.to_stop_id AS t FROM ref.transfers tr WHERE tr.from_stop_id <> tr.to_stop_id
            UNION
            SELECT nt.from_stop_id, nt.to_stop_id FROM net.transfer nt WHERE nt.enabled) x
      JOIN ref.stop_points a ON a.stop_id = x.f
      JOIN ref.stop_points b ON b.stop_id = x.t
     WHERE ref.haversine_m(a.stop_lat, a.stop_lon, b.stop_lat, b.stop_lon) <= p_declared_max_m
  ), pairs AS (
    SELECT n.f, n.t FROM near n WHERE n.rn <= p_max_per_stop
    UNION
    SELECT d.f, d.t FROM declared d
  )
  SELECT p.f, p.t, a.stop_lat, a.stop_lon, b.stop_lat, b.stop_lon,
         ref.haversine_m(a.stop_lat, a.stop_lon, b.stop_lat, b.stop_lon)
    FROM pairs p
    JOIN ref.stop_points a ON a.stop_id = p.f
    JOIN ref.stop_points b ON b.stop_id = p.t
$$;

-- What the walker still has to compute for a router version (new pairs, or pairs whose stop moved > ~5 m).
CREATE FUNCTION ref.walk_missing(
  p_router_version text,
  p_radius_m double precision DEFAULT 400,
  p_max_per_stop integer DEFAULT 25,
  p_declared_max_m double precision DEFAULT 1500)
RETURNS TABLE (from_stop_id text, to_stop_id text,
               from_lat double precision, from_lon double precision,
               to_lat double precision, to_lon double precision,
               straight_m double precision)
LANGUAGE sql STABLE AS $$
  SELECT c.from_stop_id, c.to_stop_id, c.from_lat, c.from_lon, c.to_lat, c.to_lon, c.straight_m
    FROM ref.walk_candidates(p_radius_m, p_max_per_stop, p_declared_max_m) c
    LEFT JOIN ref.walk_pairs w
      ON w.router_version = p_router_version
     AND w.from_stop_id = c.from_stop_id AND w.to_stop_id = c.to_stop_id
   WHERE w.from_stop_id IS NULL
      OR abs(w.from_lat - c.from_lat) > 0.00005 OR abs(w.from_lon - c.from_lon) > 0.00005
      OR abs(w.to_lat   - c.to_lat)   > 0.00005 OR abs(w.to_lon   - c.to_lon)   > 0.00005
$$;

-- Build queue, one row per snapshot
CREATE TABLE ops.walk_build (
  snapshot_id    bigint PRIMARY KEY REFERENCES ops.network_snapshot(snapshot_id) ON DELETE CASCADE,
  router_version text NOT NULL,
  status         text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','running','ok','failed')),
  requested_at   timestamptz NOT NULL DEFAULT now(),
  started_at     timestamptz,
  finished_at    timestamptz,
  n_pairs        integer,
  n_computed     integer,
  error          text
);

CREATE FUNCTION ops.request_walk_build(p_snapshot_id bigint) RETURNS void LANGUAGE sql AS $$
  INSERT INTO ops.walk_build (snapshot_id, router_version)
  SELECT s.snapshot_id, s.router_version FROM ops.network_snapshot s WHERE s.snapshot_id = p_snapshot_id
  ON CONFLICT (snapshot_id) DO UPDATE
     SET status = 'pending', requested_at = now(), started_at = NULL, finished_at = NULL, error = NULL
   WHERE ops.walk_build.status IN ('failed','ok')
$$;

CREATE FUNCTION ops.claim_walk_build() RETURNS TABLE (snapshot_id bigint, router_version text) LANGUAGE sql AS $$
  UPDATE ops.walk_build w SET status = 'running', started_at = now()
   WHERE w.snapshot_id = (SELECT b.snapshot_id FROM ops.walk_build b
                           WHERE b.status = 'pending' ORDER BY b.requested_at LIMIT 1 FOR UPDATE SKIP LOCKED)
  RETURNING w.snapshot_id, w.router_version
$$;

CREATE FUNCTION ops.finish_walk_build(p_snapshot_id bigint, p_n_pairs integer, p_n_computed integer)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
  UPDATE ops.walk_build SET status = 'ok', finished_at = now(), n_pairs = p_n_pairs, n_computed = p_n_computed, error = NULL
   WHERE snapshot_id = p_snapshot_id;
  PERFORM ops.mark_snapshot_ready(p_snapshot_id);
END $$;

CREATE FUNCTION ops.fail_walk_build(p_snapshot_id bigint, p_error text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
  UPDATE ops.walk_build SET status = 'failed', finished_at = now(), error = left(p_error, 2000)
   WHERE snapshot_id = p_snapshot_id;
  PERFORM ops.fail_snapshot(p_snapshot_id, left(p_error, 2000));
END $$;

CREATE FUNCTION ops.reap_walk_builds(p_minutes integer DEFAULT 30) RETURNS integer LANGUAGE plpgsql AS $$
DECLARE r record; n integer := 0;
BEGIN
  FOR r IN SELECT w.snapshot_id FROM ops.walk_build w
            WHERE w.status = 'running' AND w.started_at < now() - make_interval(mins => p_minutes) LOOP
    PERFORM ops.fail_walk_build(r.snapshot_id, 'reaped: walker stopped mid-run');
    n := n + 1;
  END LOOP;
  RETURN n;
END $$;

-- Drop walks whose router version no snapshot needs any more (never deletes everything)
CREATE FUNCTION ops.gc_walk_pairs() RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE v_keep text[]; n bigint;
BEGIN
  v_keep := ARRAY(SELECT DISTINCT s.router_version FROM ops.network_snapshot s
                   WHERE s.status IN ('building','ready','active')
                      OR (s.status = 'failed' AND s.created_at > now() - interval '7 days'));
  IF cardinality(v_keep) = 0 THEN RETURN 0; END IF;
  DELETE FROM ref.walk_pairs WHERE router_version <> ALL (v_keep);
  GET DIAGNOSTICS n = ROW_COUNT;
  RETURN n;
END $$;

-- v3's begin_snapshot returned a failed/superseded snapshot unchanged, so one failed build blocked it forever.
CREATE OR REPLACE FUNCTION ops.begin_snapshot(p_router_version text) RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE v_components jsonb; v_nv text; v_id bigint; v_status text;
BEGIN
  SELECT COALESCE(jsonb_object_agg(source, feed_version), '{}'::jsonb) INTO v_components FROM ops.active_feed;
  v_nv := 'N' || substr(md5(v_components::text || '|' || p_router_version), 1, 12);

  SELECT snapshot_id, status INTO v_id, v_status FROM ops.network_snapshot WHERE network_version = v_nv;
  IF FOUND THEN
    IF v_status IN ('failed','superseded') THEN
      UPDATE ops.network_snapshot SET status = 'building', error = NULL WHERE snapshot_id = v_id;
    END IF;
    RETURN v_id;
  END IF;

  INSERT INTO ops.network_snapshot (network_version, router_version, components)
  VALUES (v_nv, p_router_version, v_components) RETURNING snapshot_id INTO v_id;
  INSERT INTO ops.network_member (snapshot_id, source, feed_version)
  SELECT v_id, source, feed_version FROM ops.active_feed;
  RETURN v_id;
END $$;

-- Walks for the ACTIVE snapshot's router version
CREATE VIEW ref.footpaths AS
  SELECT w.from_stop_id AS a, w.to_stop_id AS b, w.seconds, w.unreliable_pct
    FROM ref.walk_pairs w
    JOIN ops.active_snapshot act ON act.singleton
    JOIN ops.network_snapshot s ON s.snapshot_id = act.snapshot_id
   WHERE w.router_version = s.router_version;

-- ============================ B. REALTIME FEED REGISTRY ============================
CREATE TABLE ops.rt_feed (
  source        text NOT NULL REFERENCES ops.agency(source),
  kind          text NOT NULL CHECK (kind IN ('vehicles','trip_updates','alerts','facilities')),
  adapter       text NOT NULL,
  url           text NOT NULL,
  poll_seconds  integer NOT NULL DEFAULT 15 CHECK (poll_seconds > 0),
  secret_ref    text,
  enabled       boolean NOT NULL DEFAULT true,
  last_ok_at    timestamptz,
  last_error    text,
  PRIMARY KEY (source, kind, url)
);
COMMENT ON COLUMN ops.rt_feed.secret_ref IS 'Name of the env var that holds the API key. Never the key itself.';
INSERT INTO ops.rt_feed (source, kind, adapter, url, poll_seconds) VALUES
 ('ttc','vehicles',     'gtfs_rt_pb','https://gtfsrt.ttc.ca/vehicles/position?format=binary', 15),
 ('ttc','trip_updates', 'gtfs_rt_pb','https://gtfsrt.ttc.ca/trips/update?format=binary',     15),
 ('ttc','alerts',       'gtfs_rt_pb','https://gtfsrt.ttc.ca/alerts/all?format=binary',       60);

-- ============================ C. VEHICLES / TRIP STATE: add source ============================
-- vehicle_id is not a GTFS id, so it is only unique per agency.
DO $$
DECLARE c text;
BEGIN
  SELECT conname INTO c FROM pg_constraint WHERE conrelid = 'rt.vehicle_latest'::regclass AND contype = 'p';
  IF c IS NOT NULL THEN EXECUTE format('ALTER TABLE rt.vehicle_latest DROP CONSTRAINT %I', c); END IF;
END $$;
ALTER TABLE rt.vehicle_latest ADD COLUMN source text NOT NULL;
ALTER TABLE rt.vehicle_latest ADD PRIMARY KEY (source, vehicle_id);
CREATE INDEX rt_vehicle_latest_route_idx ON rt.vehicle_latest (source, route_id);

ALTER TABLE rt.vehicle_samples ADD COLUMN source text NOT NULL;
CREATE INDEX rt_vehicle_samples_source_idx ON rt.vehicle_samples (source, vehicle_id, received_at);

-- trip ids are namespaced, so the keys stay unique; source is for filtering
ALTER TABLE rt.trip_status ADD COLUMN source text NOT NULL;
CREATE INDEX rt_trip_status_source_idx ON rt.trip_status (source);
ALTER TABLE rt.stop_eta ADD COLUMN source text NOT NULL;
CREATE INDEX rt_stop_eta_source_idx ON rt.stop_eta (source);

-- ============================ D. ALERTS: normalized, classified, lifecycle ============================
-- Existing columns are kept (header_text/description_text = default-language text), so current readers keep working.
ALTER TABLE rt.alert
  ADD COLUMN source          text NOT NULL REFERENCES ops.agency(source),
  ADD COLUMN source_alert_id text NOT NULL,
  ADD COLUMN kind            text NOT NULL,
  ADD COLUMN kind_origin     text NOT NULL DEFAULT 'rule',
  ADD COLUMN status          text NOT NULL DEFAULT 'active',
  ADD COLUMN first_seen_at   timestamptz NOT NULL DEFAULT now(),
  ADD COLUMN last_seen_at    timestamptz NOT NULL DEFAULT now(),
  ADD COLUMN cleared_at      timestamptz,
  ADD COLUMN text_i18n       jsonb NOT NULL DEFAULT '{}'::jsonb,
  ADD COLUMN raw             jsonb;
ALTER TABLE rt.alert
  ADD CONSTRAINT rt_alert_source_uq UNIQUE (source, source_alert_id),
  ADD CONSTRAINT rt_alert_kind_chk CHECK (kind IN
    ('detour','disruption','delay','shuttle','facility_outage','service_change','planned_work','info')),
  ADD CONSTRAINT rt_alert_kind_origin_chk CHECK (kind_origin IN ('feed','rule','manual')),
  ADD CONSTRAINT rt_alert_status_chk CHECK (status IN ('active','cleared','expired'));
CREATE INDEX rt_alert_active_idx ON rt.alert (source, kind) WHERE status = 'active';
CREATE INDEX IF NOT EXISTS rt_alert_entity_route_idx ON rt.alert_informed_entity (route_id);
CREATE INDEX IF NOT EXISTS rt_alert_entity_stop_idx  ON rt.alert_informed_entity (stop_id);

-- GTFS-rt Effect: 1 NO_SERVICE, 2 REDUCED, 3 SIGNIFICANT_DELAYS, 4 DETOUR, 5 ADDITIONAL, 6 MODIFIED,
-- 9 STOP_MOVED, 11 ACCESSIBILITY_ISSUE. Shuttles have no enum value, so text decides first.
CREATE FUNCTION rt.classify_alert(p_effect smallint, p_header text, p_description text) RETURNS text
LANGUAGE sql IMMUTABLE AS $$
  SELECT CASE
    WHEN coalesce(p_header,'') || ' ' || coalesce(p_description,'') ~* '\mshuttle'              THEN 'shuttle'
    WHEN coalesce(p_header,'') || ' ' || coalesce(p_description,'') ~* '\m(elevator|escalator)' THEN 'facility_outage'
    WHEN p_effect = 4        THEN 'detour'
    WHEN p_effect = 11       THEN 'facility_outage'
    WHEN p_effect IN (1, 2)  THEN 'disruption'
    WHEN p_effect = 3        THEN 'delay'
    WHEN p_effect IN (5,6,9) THEN 'service_change'
    ELSE 'info'
  END $$;

CREATE OR REPLACE VIEW rt.active_alerts AS
  SELECT alert_id, cause, effect, severity_level, header_text, description_text,
         tts_header_text, tts_description_text, url, active_from, active_until, received_at,
         source, kind, status, text_i18n
    FROM rt.alert
   WHERE status = 'active'
     AND (active_from IS NULL OR active_from <= now())
     AND (active_until IS NULL OR active_until > now());

-- ============================ E. DETOURS / TEMPORARY ROUTES, SHAPES, STOPS ============================
-- An overlay, never written into ref.* (ref is rebuilt on every feed activation).
-- Temporary ids: generate like 'd12s1' (detour 12, stop 1) and pass through ops.ns_with(prefix, id).
CREATE TABLE rt.detour (
  detour_id   bigserial PRIMARY KEY,
  source      text NOT NULL REFERENCES ops.agency(source),
  alert_id    text REFERENCES rt.alert(alert_id) ON DELETE SET NULL,
  kind        text NOT NULL CHECK (kind IN ('detour','shuttle','stop_closure','stop_relocation','temporary_route')),
  origin      text NOT NULL CHECK (origin IN ('feed','derived','manual')),
  status      text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','active','ended','cancelled')),
  valid_from  timestamptz NOT NULL,
  valid_until timestamptz,
  title       text,
  note        text,
  created_by  text,
  created_at  timestamptz NOT NULL DEFAULT now(),
  CHECK (valid_until IS NULL OR valid_until > valid_from)
);
CREATE INDEX rt_detour_source_status_idx ON rt.detour (source, status);
CREATE INDEX rt_detour_alert_idx ON rt.detour (alert_id);

CREATE TABLE rt.detour_stop (
  stop_id          text PRIMARY KEY,
  detour_id        bigint NOT NULL REFERENCES rt.detour(detour_id) ON DELETE CASCADE,
  name             text NOT NULL,
  lat              double precision NOT NULL,
  lon              double precision NOT NULL,
  replaces_stop_id text
);
CREATE INDEX rt_detour_stop_detour_idx ON rt.detour_stop (detour_id);

CREATE TABLE rt.detour_route (
  route_id    text PRIMARY KEY,
  detour_id   bigint NOT NULL REFERENCES rt.detour(detour_id) ON DELETE CASCADE,
  short_name  text,
  long_name   text,
  route_type  smallint NOT NULL DEFAULT 3,
  color       text,
  text_color  text
);

CREATE TABLE rt.detour_pattern (
  pattern_id           text PRIMARY KEY,
  detour_id            bigint NOT NULL REFERENCES rt.detour(detour_id) ON DELETE CASCADE,
  route_id             text NOT NULL,
  direction_id         smallint,
  replaces_pattern_id  text,
  headsign             text,
  shape_pts            jsonb
);
CREATE INDEX rt_detour_pattern_route_idx ON rt.detour_pattern (route_id);
CREATE INDEX rt_detour_pattern_detour_idx ON rt.detour_pattern (detour_id);

CREATE TABLE rt.detour_pattern_stop (
  pattern_id text NOT NULL REFERENCES rt.detour_pattern(pattern_id) ON DELETE CASCADE,
  ordinal    integer NOT NULL,
  stop_id    text NOT NULL,
  dist_m     double precision,
  PRIMARY KEY (pattern_id, ordinal)
);

CREATE TABLE rt.detour_closed_stop (
  detour_id           bigint NOT NULL REFERENCES rt.detour(detour_id) ON DELETE CASCADE,
  stop_id             text NOT NULL,
  replacement_stop_id text,
  PRIMARY KEY (detour_id, stop_id)
);
CREATE INDEX rt_detour_closed_stop_idx ON rt.detour_closed_stop (stop_id);

CREATE VIEW rt.active_detour AS
  SELECT * FROM rt.detour
   WHERE status = 'active' AND valid_from <= now() AND (valid_until IS NULL OR valid_until > now());

-- ============================ F. SMALL INTEGRITY FIX ============================
ALTER TABLE ops.run ADD CONSTRAINT run_source_fk FOREIGN KEY (source) REFERENCES ops.agency(source);

-- ============================ G. GRANTS ============================
DO $$
DECLARE r text; t text;
BEGIN
  FOREACH r IN ARRAY ARRAY['projectt_app','projectt_router','projectt_rt'] LOOP
    CONTINUE WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r);
    FOREACH t IN ARRAY ARRAY['ref.walk_pairs','ref.footpaths','rt.detour','rt.detour_stop','rt.detour_route',
                             'rt.detour_pattern','rt.detour_pattern_stop','rt.detour_closed_stop','rt.active_detour'] LOOP
      EXECUTE format('GRANT SELECT ON %s TO %I', t, r);
    END LOOP;
  END LOOP;

  FOREACH r IN ARRAY ARRAY['projectt_worker','projectt_rt'] LOOP
    CONTINUE WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r);
    FOREACH t IN ARRAY ARRAY['rt.detour','rt.detour_stop','rt.detour_route','rt.detour_pattern',
                             'rt.detour_pattern_stop','rt.detour_closed_stop'] LOOP
      EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON %s TO %I', t, r);
    END LOOP;
    EXECUTE format('GRANT USAGE ON SEQUENCE rt.detour_detour_id_seq TO %I', r);
  END LOOP;

  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'projectt_worker') THEN
    GRANT SELECT, INSERT, UPDATE, DELETE ON ref.walk_pairs, ops.walk_build, ops.rt_feed TO projectt_worker;
    GRANT SELECT ON ref.stop_points, ref.transfers, ref.station_nodes, net.transfer TO projectt_worker;
  END IF;
  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'projectt_rt') THEN
    GRANT SELECT, UPDATE ON ops.rt_feed TO projectt_rt;
  END IF;
END $$;

INSERT INTO ops.schema_version (version, note) VALUES ('v4_walk_rt', 'pair-keyed walking, rt source columns, normalized alerts, detour overlay')
ON CONFLICT DO NOTHING;

COMMIT;
