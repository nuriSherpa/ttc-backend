-- =============================================================================
-- migration_v3_core.sql  —  multi-agency storage (replaces v1 and v2; run neither)
--
-- WHAT THIS DOES
--   * ops.agency / ops.feed_version : registry (one row per agency / per downloaded feed)
--   * ops.feed                      : stays the per-source "active feed" pointer (now FK'd)
--   * ref.*                         : every row carries `source`; ids namespaced via the agency's id_prefix
--                                     (TTC '' = unchanged, GO 'go:' = what the merger already produced)
--   * cur.*                         : views span ALL active feeds (ops.feed), not just 'ttc'
--   * ops.network_snapshot          : coordinates walk compute / RAPTOR reload across agencies
--   * net.*                         : global station layer + cross-agency link candidates (never auto-merged)
--
-- CUTOVER NOTE
--   ref.* is derived data. This migration TRUNCATEs it (the old rows came from the merged
--   network and cannot be attributed to an agency reliably). After COMMIT you must run
--   ops.activate_feed() once per agency (see the end of this file).
--   Routing is unavailable between COMMIT and the end of those rebuilds. Take a pg_dump first.
--   The existing ref.walk_pairs / ref.transfer_pairs are NOT touched here.
--
-- Everything is one transaction: any error rolls the whole thing back.
-- =============================================================================
BEGIN;

-- ============================================================================
-- A. REGISTRY
-- ============================================================================
CREATE TABLE ops.agency (
  source                      text PRIMARY KEY CHECK (source ~ '^[a-z][a-z0-9_]*$'),
  name                        text NOT NULL,
  -- '' for exactly one agency (the legacy, unprefixed one = TTC); otherwise '<source>:'.
  -- Tying the prefix to the source rules out overlapping prefixes by construction.
  id_prefix                   text NOT NULL,
  timezone                    text NOT NULL,
  resolver                    jsonb NOT NULL CHECK (resolver ? 'type'),
  activate_days_before_start  int  NOT NULL DEFAULT 0 CHECK (activate_days_before_start >= 0),
  has_realtime                boolean NOT NULL DEFAULT false,
  enabled                     boolean NOT NULL DEFAULT true,
  created_at                  timestamptz NOT NULL DEFAULT now(),
  CONSTRAINT agency_prefix_chk CHECK (id_prefix = '' OR id_prefix = source || ':')
);
CREATE UNIQUE INDEX agency_one_unprefixed_uq ON ops.agency ((true)) WHERE id_prefix = '';

COMMENT ON TABLE ops.agency IS
  'Source of truth for agencies. feeds.json only seeds this. id_prefix is applied to every raw GTFS id in ref.*; the unprefixed agency (TTC) keeps raw ids so existing rt/data/app rows stay valid. Raw ids of the unprefixed agency must not contain '':''.';

INSERT INTO ops.agency (source, name, id_prefix, timezone, resolver, has_realtime) VALUES
 ('ttc','Toronto Transit Commission','', 'America/Toronto',
  '{"type":"ckan","baseUrl":"https://ckan0.cf.opendata.inter.prod-toronto.ca","package":"merged-gtfs-ttc-routes-and-schedules"}', true),
 ('go','GO Transit','go:','America/Toronto',
  '{"type":"url","url":"https://assets.metrolinx.com/raw/upload/Documents/Metrolinx/Open%20Data/GO-GTFS.zip"}', false);

CREATE TABLE ops.feed_version (
  feed_version          text PRIMARY KEY,                 -- globally unique, e.g. 'ttc_2026-11-01_ab12cd'
  source                text NOT NULL REFERENCES ops.agency(source),
  sha256                text NOT NULL,                    -- of the zip; identical zip is never reloaded
  source_last_modified  text,
  status                text NOT NULL DEFAULT 'fetched'
                        CHECK (status IN ('fetched','loaded','built','active','rejected','superseded')),
  service_start         date,
  service_end           date,
  row_counts            jsonb,
  error                 text,
  fetched_at            timestamptz NOT NULL DEFAULT now(),
  loaded_at             timestamptz,
  activated_at          timestamptz,
  UNIQUE (source, sha256)
);
CREATE INDEX feed_version_source_status_idx ON ops.feed_version (source, status);

-- The feed currently in ops.feed is the legacy MERGED network (TTC + GO). Register it as a
-- legacy TTC version only so the FK below holds; it is superseded by the first real TTC activation.
INSERT INTO ops.feed_version (feed_version, source, sha256, status, service_start, service_end, loaded_at, activated_at)
SELECT f.feed_version, f.source, 'legacy-merged:' || f.feed_version, 'active', i.start_date, i.end_date, now(), f.activated_at
  FROM ops.feed f LEFT JOIN core.feed_info i ON i.feed_version = f.feed_version
 WHERE f.source IN (SELECT source FROM ops.agency);

ALTER TABLE ops.feed ADD CONSTRAINT feed_source_fk  FOREIGN KEY (source)       REFERENCES ops.agency(source);
ALTER TABLE ops.feed ADD CONSTRAINT feed_version_fk FOREIGN KEY (feed_version) REFERENCES ops.feed_version(feed_version);

CREATE VIEW ops.active_feed AS
  SELECT f.source, f.feed_version
    FROM ops.feed f JOIN ops.agency a ON a.source = f.source
   WHERE a.enabled;

-- ============================================================================
-- B. cur.* VIEWS: all active feeds.   (Order matters: views first, then drop the old function.)
-- ============================================================================
DROP VIEW IF EXISTS cur.pattern_shapes;            -- depends on cur.shapes + ref.trips; recreated in section C

DO $$
DECLARE v text;
BEGIN
  FOREACH v IN ARRAY ARRAY['agency','calendar','calendar_dates','feed_info','frequencies',
                           'levels','pathways','routes','stops','transfers','trips'] LOOP
    EXECUTE format(
      'CREATE OR REPLACE VIEW cur.%I AS SELECT t.* FROM core.%I t
        WHERE t.feed_version IN (SELECT feed_version FROM ops.active_feed)', v, v);
  END LOOP;
END $$;

CREATE OR REPLACE VIEW cur.shapes AS
  SELECT s.feed_version, s.shape_id, s.shape_pt_sequence, s.shape_pt_lat, s.shape_pt_lon,
         s.shape_dist_traveled * u.shape_scale AS shape_dist_traveled
    FROM core.shapes s LEFT JOIN ops.units u ON u.feed_version = s.feed_version
   WHERE s.feed_version IN (SELECT feed_version FROM ops.active_feed);

CREATE OR REPLACE VIEW cur.stop_times AS
  SELECT st.feed_version, st.trip_id, st.stop_sequence, st.stop_id, st.arrival_time, st.departure_time,
         st.stop_headsign, st.pickup_type, st.drop_off_type,
         st.shape_dist_traveled * u.stop_scale AS shape_dist_traveled, st.timepoint
    FROM core.stop_times st LEFT JOIN ops.units u ON u.feed_version = st.feed_version
   WHERE st.feed_version IN (SELECT feed_version FROM ops.active_feed);

-- No cur.* view uses ops.active_version() any more, so the 'ttc' default can go.
DROP FUNCTION ops.active_version(text);
CREATE FUNCTION ops.active_version(p_source text) RETURNS text
LANGUAGE sql STABLE AS $$ SELECT feed_version FROM ops.feed WHERE source = p_source $$;

-- ============================================================================
-- C. ref.* : per source, namespaced
-- ============================================================================
TRUNCATE ref.departures, ref.service_days, ref.pattern_stops, ref.patterns, ref.stop_routes,
         ref.stop_points, ref.trip_stops, ref.trips, ref.station_nodes, ref.pathway_edges,
         ref.transfers, ref.frequency_trips, ref.state;

DO $$
DECLARE t text;
BEGIN
  FOREACH t IN ARRAY ARRAY['trips','trip_stops','stop_points','stop_routes','patterns','pattern_stops',
                           'station_nodes','pathway_edges','transfers','frequency_trips','service_days','departures'] LOOP
    EXECUTE format('ALTER TABLE ref.%I ADD COLUMN source text NOT NULL', t);   -- tables are empty
    EXECUTE format('CREATE INDEX %I ON ref.%I (source)', 'ref_' || t || '_source_idx', t);
    -- deliberately NO foreign key to ops.agency: it would add a check per inserted row on 16M-row tables
  END LOOP;
END $$;
-- NOT EXISTS / trim queries in roll_forward are (source, service_date)
CREATE INDEX ref_departures_source_date_idx ON ref.departures (source, service_date);

ALTER TABLE ref.trips ADD COLUMN shape_id text,                       -- namespaced; geometry reference
                      ADD COLUMN wheelchair_accessible smallint;

CREATE TABLE ref.routes (
  route_id    text PRIMARY KEY,               -- namespaced, globally unique
  source      text NOT NULL,
  agency_id   text,                           -- raw GTFS agency_id
  short_name  text,
  long_name   text,
  route_type  smallint NOT NULL,
  color       text,
  text_color  text,
  sort_order  integer
);
CREATE INDEX ref_routes_source_idx ON ref.routes (source);
COMMENT ON TABLE ref.routes IS 'Namespaced routes, built by ref.rebuild(). Exporters/API read this, never core.routes.';

DROP TABLE IF EXISTS ref.pattern_shapes;
CREATE TABLE ref.pattern_shapes (
  pattern_id  text PRIMARY KEY,
  source      text NOT NULL,
  shape_id    text,                           -- namespaced; key for the future geometry manifest
  pts         jsonb NOT NULL                  -- [[lat, lon, dist_m], ...]
);
CREATE INDEX ref_pattern_shapes_source_idx ON ref.pattern_shapes (source);
COMMENT ON TABLE ref.pattern_shapes IS 'Materialised by ref.rebuild(); replaces the per-request join cur.pattern_shapes used to do.';

CREATE VIEW cur.pattern_shapes AS
  SELECT f.feed_version, ps.pattern_id, ps.pts
    FROM ref.pattern_shapes ps JOIN ops.active_feed f ON f.source = ps.source;

-- ref.state: singleton -> one row per source
ALTER TABLE ref.state DROP CONSTRAINT state_singleton_check;
ALTER TABLE ref.state DROP CONSTRAINT state_pkey;
ALTER TABLE ref.state DROP COLUMN singleton;
ALTER TABLE ref.state ADD COLUMN source text NOT NULL;
ALTER TABLE ref.state ADD PRIMARY KEY (source);

-- ============================================================================
-- D. FUNCTIONS
-- ============================================================================
-- D1. id helpers ('' is preserved: core.transfers uses '' for "any route/trip")
CREATE FUNCTION ops.ns_with(p_prefix text, p_raw text) RETURNS text
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
  SELECT CASE WHEN p_raw IS NULL THEN NULL WHEN p_raw = '' THEN '' ELSE p_prefix || p_raw END $$;

CREATE FUNCTION ops.id_prefix(p_source text) RETURNS text
LANGUAGE sql STABLE AS $$ SELECT id_prefix FROM ops.agency WHERE source = p_source $$;

CREATE FUNCTION ops.ns(p_source text, p_raw text) RETURNS text
LANGUAGE sql STABLE AS $$ SELECT ops.ns_with(ops.id_prefix(p_source), p_raw) $$;

CREATE FUNCTION ops.strip_ns(p_source text, p_id text) RETURNS text
LANGUAGE sql STABLE AS $$
  SELECT CASE WHEN a.id_prefix = '' THEN p_id ELSE substr(p_id, length(a.id_prefix) + 1) END
    FROM ops.agency a WHERE a.source = p_source $$;

-- Which agency owns a namespaced id? Prefixed agencies first, the unprefixed one is the fallback.
CREATE FUNCTION ops.source_of(p_id text) RETURNS text
LANGUAGE sql STABLE AS $$
  SELECT a.source FROM ops.agency a
   WHERE a.id_prefix = '' OR starts_with(p_id, a.id_prefix)
   ORDER BY (a.id_prefix = ''), length(a.id_prefix) DESC
   LIMIT 1 $$;

-- D2. feed validity window; feed_info is optional in GTFS so fall back to the calendars
CREATE FUNCTION ops.feed_window(p_feed text) RETURNS TABLE (start_date date, end_date date)
LANGUAGE sql STABLE AS $$
  SELECT COALESCE(fi.start_date, d.mn), COALESCE(fi.end_date, d.mx)
    FROM (SELECT min(x) AS mn, max(y) AS mx FROM (
            SELECT c.start_date AS x, c.end_date AS y FROM core.calendar c WHERE c.feed_version = p_feed
            UNION ALL
            SELECT cd.service_date, cd.service_date FROM core.calendar_dates cd
             WHERE cd.feed_version = p_feed AND cd.exception_type = 1) q) d
    LEFT JOIN core.feed_info fi ON fi.feed_version = p_feed $$;

-- D3. ref.rebuild — ONE source only
DROP FUNCTION ref.rebuild(text, integer);
DROP FUNCTION ref.roll_forward(integer);

CREATE FUNCTION ref.rebuild(p_source text, p_feed text, p_horizon_days integer DEFAULT 14)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
  v_prefix      text;
  v_feed_source text;
  v_stop_scale  double precision;
  v_shape_scale double precision;
  v_start       date;
  v_tmp         text;
BEGIN
  SELECT id_prefix INTO v_prefix FROM ops.agency WHERE source = p_source;
  IF NOT FOUND THEN RAISE EXCEPTION 'unknown source %', p_source; END IF;

  SELECT source INTO v_feed_source FROM ops.feed_version WHERE feed_version = p_feed;
  IF v_feed_source IS DISTINCT FROM p_source THEN
    RAISE EXCEPTION 'feed % is not registered in ops.feed_version for source % (found: %)',
                    p_feed, p_source, v_feed_source;
  END IF;

  PERFORM pg_advisory_xact_lock(hashtext('ttc.ref.refresh'), hashtext(p_source));

  FOREACH v_tmp IN ARRAY ARRAY['_ts','_trip_pattern','_pat','_served'] LOOP
    IF to_regclass('pg_temp.' || v_tmp) IS NOT NULL THEN
      EXECUTE format('DROP TABLE pg_temp.%I', v_tmp);
    END IF;
  END LOOP;

  SELECT start_date INTO v_start FROM ops.feed_window(p_feed);
  IF v_start IS NULL THEN
    RAISE EXCEPTION 'feed % has neither feed_info nor calendar rows', p_feed;
  END IF;

  SELECT shape_scale, stop_scale INTO v_shape_scale, v_stop_scale FROM ops.units WHERE feed_version = p_feed;
  IF v_stop_scale IS NULL THEN
    RAISE EXCEPTION 'no ops.units row for feed %: detect units before rebuilding (refusing to guess a scale of 1)', p_feed;
  END IF;
  v_shape_scale := COALESCE(v_shape_scale, 1);

  -- 0. per-trip stop list with ordinals and interpolated times (RAW ids; namespaced on insert)
  CREATE TEMP TABLE _ts ON COMMIT DROP AS
  WITH raw AS (
    SELECT st.trip_id,
           ROW_NUMBER() OVER (PARTITION BY st.trip_id ORDER BY st.stop_sequence)::integer AS ordinal,
           COUNT(*) OVER (PARTITION BY st.trip_id)::integer AS n_stops,
           st.stop_sequence, st.stop_id, st.stop_headsign, st.pickup_type, st.shape_dist_traveled,
           COALESCE(core.parse_service_second(st.departure_time),
                    core.parse_service_second(st.arrival_time)) AS t_s
      FROM core.stop_times st WHERE st.feed_version = p_feed
  ), g AS (
    SELECT raw.*,
           COUNT(t_s) OVER (PARTITION BY trip_id ORDER BY ordinal)      AS g_prev,
           COUNT(t_s) OVER (PARTITION BY trip_id ORDER BY ordinal DESC) AS g_next
      FROM raw
  ), m AS (
    SELECT g.*,
           first_value(t_s)     OVER (PARTITION BY trip_id, g_prev ORDER BY ordinal)      AS prev_s,
           first_value(ordinal) OVER (PARTITION BY trip_id, g_prev ORDER BY ordinal)      AS prev_o,
           first_value(t_s)     OVER (PARTITION BY trip_id, g_next ORDER BY ordinal DESC) AS next_s,
           first_value(ordinal) OVER (PARTITION BY trip_id, g_next ORDER BY ordinal DESC) AS next_o
      FROM g
  )
  SELECT trip_id, ordinal, n_stops, stop_sequence, stop_id, stop_headsign, pickup_type, shape_dist_traveled,
         CASE WHEN t_s IS NOT NULL THEN t_s
              WHEN prev_s IS NOT NULL AND next_s IS NOT NULL
                THEN round(prev_s + (next_s - prev_s)::numeric * (ordinal - prev_o) / (next_o - prev_o))::integer
         END AS departure_s,
         (t_s IS NULL AND prev_s IS NOT NULL AND next_s IS NOT NULL) AS interpolated
    FROM m;
  ALTER TABLE pg_temp._ts ADD PRIMARY KEY (trip_id, ordinal);
  ANALYZE pg_temp._ts;

  -- pattern_id embeds the source, so identical raw ids in two agencies can never merge two patterns.
  CREATE TEMP TABLE _trip_pattern ON COMMIT DROP AS
  SELECT x.trip_id,
         md5(p_source || '|' || x.stops || '|' || t.route_id || '|' || COALESCE(t.direction_id, 0)::text) AS pattern_id,
         x.n_stops, t.shape_id, t.wheelchair_accessible
    FROM (SELECT trip_id, string_agg(stop_id, ',' ORDER BY ordinal) AS stops, max(n_stops) AS n_stops
            FROM pg_temp._ts GROUP BY trip_id) x
    JOIN core.trips t ON t.feed_version = p_feed AND t.trip_id = x.trip_id;
  ALTER TABLE pg_temp._trip_pattern ADD PRIMARY KEY (trip_id);

  CREATE TEMP TABLE _pat ON COMMIT DROP AS
  SELECT pattern_id, MIN(trip_id) AS sample_trip_id, COUNT(*)::int AS trip_count
    FROM pg_temp._trip_pattern GROUP BY pattern_id;
  ALTER TABLE pg_temp._pat ADD PRIMARY KEY (pattern_id);

  CREATE TEMP TABLE _served ON COMMIT DROP AS
  SELECT DISTINCT ts.stop_id FROM pg_temp._ts ts JOIN pg_temp._trip_pattern tp USING (trip_id);
  ALTER TABLE pg_temp._served ADD PRIMARY KEY (stop_id);

  -- clear THIS source only (DELETE, not TRUNCATE, so readers are never blocked)
  DELETE FROM ref.departures      WHERE source = p_source;
  DELETE FROM ref.service_days    WHERE source = p_source;
  DELETE FROM ref.pattern_shapes  WHERE source = p_source;
  DELETE FROM ref.pattern_stops   WHERE source = p_source;
  DELETE FROM ref.patterns        WHERE source = p_source;
  DELETE FROM ref.stop_routes     WHERE source = p_source;
  DELETE FROM ref.stop_points     WHERE source = p_source;
  DELETE FROM ref.trip_stops      WHERE source = p_source;
  DELETE FROM ref.trips           WHERE source = p_source;
  DELETE FROM ref.routes          WHERE source = p_source;
  DELETE FROM ref.station_nodes   WHERE source = p_source;
  DELETE FROM ref.pathway_edges   WHERE source = p_source;
  DELETE FROM ref.transfers       WHERE source = p_source;
  DELETE FROM ref.frequency_trips WHERE source = p_source;

  -- routes
  INSERT INTO ref.routes (route_id, source, agency_id, short_name, long_name, route_type, color, text_color, sort_order)
  SELECT ops.ns_with(v_prefix, r.route_id), p_source, r.agency_id, r.route_short_name, r.route_long_name,
         r.route_type, r.route_color, r.route_text_color, r.route_sort_order
    FROM core.routes r WHERE r.feed_version = p_feed;

  -- trips + trip_stops
  INSERT INTO ref.trips (source, trip_id, route_id, service_id, direction_id, headsign, pattern_id, n_stops,
                         shape_id, wheelchair_accessible)
  SELECT p_source, ops.ns_with(v_prefix, t.trip_id), ops.ns_with(v_prefix, t.route_id),
         ops.ns_with(v_prefix, t.service_id), COALESCE(t.direction_id, 0)::smallint, t.trip_headsign,
         tp.pattern_id, tp.n_stops, ops.ns_with(v_prefix, tp.shape_id), tp.wheelchair_accessible
    FROM core.trips t JOIN pg_temp._trip_pattern tp ON tp.trip_id = t.trip_id
   WHERE t.feed_version = p_feed;

  INSERT INTO ref.trip_stops (source, trip_id, ordinal, stop_sequence, stop_id, stop_headsign,
                              departure_s, interpolated, boardable)
  SELECT p_source, ops.ns_with(v_prefix, ts.trip_id), ts.ordinal, ts.stop_sequence,
         ops.ns_with(v_prefix, ts.stop_id), ts.stop_headsign, ts.departure_s, ts.interpolated,
         COALESCE(ts.pickup_type, 0) <> 1 AND ts.ordinal < ts.n_stops
    FROM pg_temp._ts ts JOIN pg_temp._trip_pattern tp USING (trip_id);

  -- stop_points + stop_routes
  INSERT INTO ref.stop_points (source, stop_id, stop_code, stop_name, stop_lat, stop_lon,
                               wheelchair_boarding, parent_station, station_name)
  SELECT p_source, ops.ns_with(v_prefix, s.stop_id), s.stop_code, COALESCE(s.stop_name, s.stop_id),
         s.stop_lat, s.stop_lon, s.wheelchair_boarding, ops.ns_with(v_prefix, s.parent_station), ps.stop_name
    FROM core.stops s
    LEFT JOIN core.stops ps ON ps.feed_version = s.feed_version AND ps.stop_id = s.parent_station
   WHERE s.feed_version = p_feed AND s.location_type = 0
     AND s.stop_lat IS NOT NULL AND s.stop_lon IS NOT NULL
     AND s.stop_id IN (SELECT stop_id FROM pg_temp._served);

  INSERT INTO ref.stop_routes (source, stop_id, route_id)
  SELECT DISTINCT p_source, ts.stop_id, t.route_id
    FROM ref.trip_stops ts
    JOIN ref.trips t ON t.trip_id = ts.trip_id
    JOIN ref.stop_points sp ON sp.stop_id = ts.stop_id
   WHERE ts.source = p_source AND t.source = p_source;

  -- patterns + pattern_stops + materialised shapes
  INSERT INTO ref.patterns (source, pattern_id, route_id, direction_id, headsign, n_stops, trip_count)
  SELECT p_source, p.pattern_id, t.route_id, t.direction_id, t.headsign, t.n_stops, p.trip_count
    FROM pg_temp._pat p
    JOIN ref.trips t ON t.source = p_source AND t.trip_id = ops.ns_with(v_prefix, p.sample_trip_id);

  INSERT INTO ref.pattern_stops (source, pattern_id, ordinal, stop_id, dist_m)
  SELECT p_source, p.pattern_id, ts.ordinal, ops.ns_with(v_prefix, ts.stop_id), ts.shape_dist_traveled * v_stop_scale
    FROM pg_temp._pat p JOIN pg_temp._ts ts ON ts.trip_id = p.sample_trip_id;

  INSERT INTO ref.pattern_shapes (pattern_id, source, shape_id, pts)
  SELECT p.pattern_id, p_source, ops.ns_with(v_prefix, sp.shape_id),
         jsonb_agg(jsonb_build_array(s.shape_pt_lat, s.shape_pt_lon, s.shape_dist_traveled * v_shape_scale)
                   ORDER BY s.shape_pt_sequence)
    FROM pg_temp._pat p
    JOIN pg_temp._trip_pattern sp ON sp.trip_id = p.sample_trip_id AND sp.shape_id IS NOT NULL
    JOIN core.shapes s ON s.feed_version = p_feed AND s.shape_id = sp.shape_id
   GROUP BY p.pattern_id, sp.shape_id
  HAVING count(*) >= 2;

  -- station internals
  INSERT INTO ref.station_nodes (source, stop_id, stop_name, location_type, station_id, level_id, level_index,
                                 level_name, wheelchair_boarding, stop_lat, stop_lon)
  SELECT p_source, ops.ns_with(v_prefix, s.stop_id), COALESCE(s.stop_name, s.stop_id), s.location_type,
         ops.ns_with(v_prefix, COALESCE(s.parent_station, CASE WHEN s.location_type = 1 THEN s.stop_id END)),
         ops.ns_with(v_prefix, s.level_id), l.level_index, l.level_name, s.wheelchair_boarding, s.stop_lat, s.stop_lon
    FROM core.stops s
    LEFT JOIN core.levels l ON l.feed_version = p_feed AND l.level_id = s.level_id
   WHERE s.feed_version = p_feed AND (s.parent_station IS NOT NULL OR s.location_type = 1);

  INSERT INTO ref.pathway_edges (source, pathway_id, from_id, to_id, mode, traversal_s, length_m, stair_count, sign)
  SELECT p_source, ops.ns_with(v_prefix, pathway_id), ops.ns_with(v_prefix, from_stop_id), ops.ns_with(v_prefix, to_stop_id),
         pathway_mode, traversal_time, length, stair_count, signposted_as
    FROM core.pathways
   WHERE feed_version = p_feed AND from_stop_id IS NOT NULL AND to_stop_id IS NOT NULL
  UNION ALL
  SELECT p_source, ops.ns_with(v_prefix, pathway_id), ops.ns_with(v_prefix, to_stop_id), ops.ns_with(v_prefix, from_stop_id),
         pathway_mode, traversal_time, length, stair_count, reversed_signposted_as
    FROM core.pathways
   WHERE feed_version = p_feed AND is_bidirectional = 1 AND from_stop_id IS NOT NULL AND to_stop_id IS NOT NULL;

  -- transfers / frequencies ('' = any is preserved by ns_with)
  INSERT INTO ref.transfers (source, from_stop_id, to_stop_id, from_route_id, to_route_id, from_trip_id, to_trip_id,
                             min_seconds, type)
  SELECT p_source, ops.ns_with(v_prefix, from_stop_id), ops.ns_with(v_prefix, to_stop_id),
         ops.ns_with(v_prefix, from_route_id), ops.ns_with(v_prefix, to_route_id),
         ops.ns_with(v_prefix, from_trip_id),  ops.ns_with(v_prefix, to_trip_id),
         COALESCE(min_transfer_time, CASE transfer_type WHEN 1 THEN 0 ELSE 120 END), COALESCE(transfer_type, 0)
    FROM core.transfers
   WHERE feed_version = p_feed AND COALESCE(transfer_type, 0) <> 3;

  INSERT INTO ref.frequency_trips (source, trip_id, start_s, end_s, headway_s, exact_times)
  SELECT p_source, ops.ns_with(v_prefix, trip_id), core.parse_service_second(start_time),
         core.parse_service_second(end_time), headway_secs, exact_times
    FROM core.frequencies WHERE feed_version = p_feed;

  INSERT INTO ref.state (source, feed_version, horizon_days, built_at, rolled_at)
  VALUES (p_source, p_feed, p_horizon_days, now(), NULL)
  ON CONFLICT (source) DO UPDATE
    SET feed_version = EXCLUDED.feed_version, horizon_days = EXCLUDED.horizon_days,
        built_at = EXCLUDED.built_at, rolled_at = NULL;

  PERFORM ref.roll_forward(p_source, p_horizon_days);

  ANALYZE ref.trips; ANALYZE ref.trip_stops; ANALYZE ref.stop_points; ANALYZE ref.stop_routes;
  ANALYZE ref.patterns; ANALYZE ref.pattern_stops; ANALYZE ref.pattern_shapes; ANALYZE ref.routes;
  ANALYZE ref.station_nodes; ANALYZE ref.pathway_edges; ANALYZE ref.transfers;
END $$;

COMMENT ON FUNCTION ref.rebuild(text, text, integer) IS
  'Rebuild ref.* for ONE source from one registered core feed. Other sources are untouched. Atomic with the caller''s transaction.';

-- D4. ref.roll_forward — ONE source only
CREATE FUNCTION ref.roll_forward(p_source text, p_horizon_days integer DEFAULT NULL)
RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE
  v_prefix text; v_feed text; v_horizon integer;
  v_feed_start date; v_feed_end date; v_start date; v_end date; v_inserted bigint;
BEGIN
  SELECT id_prefix INTO v_prefix FROM ops.agency WHERE source = p_source;
  IF NOT FOUND THEN RAISE EXCEPTION 'unknown source %', p_source; END IF;

  PERFORM pg_advisory_xact_lock(hashtext('ttc.ref.refresh'), hashtext(p_source));

  SELECT feed_version, horizon_days INTO v_feed, v_horizon FROM ref.state WHERE source = p_source;
  IF v_feed IS NULL THEN
    RAISE EXCEPTION 'ref.state has no row for source %: run ref.rebuild() first', p_source;
  END IF;
  IF p_horizon_days IS NOT NULL THEN
    v_horizon := p_horizon_days;
    UPDATE ref.state SET horizon_days = v_horizon WHERE source = p_source;
  END IF;

  SELECT start_date, end_date INTO v_feed_start, v_feed_end FROM ops.feed_window(v_feed);
  IF v_feed_start IS NULL THEN
    RAISE EXCEPTION 'feed % (source %) has no service dates', v_feed, p_source;
  END IF;

  -- include yesterday so after-midnight trips of yesterday's service day are present
  v_start := GREATEST(v_feed_start, ops.today() - 1);
  v_end   := LEAST(v_feed_end, v_start + v_horizon - 1);
  IF v_end < v_start THEN
    RAISE EXCEPTION 'source % feed % has no service in the window (feed ends %, today %): load a newer feed',
                    p_source, v_feed, v_feed_end, ops.today();
  END IF;

  DELETE FROM ref.service_days WHERE source = p_source;
  INSERT INTO ref.service_days (source, service_date, service_id)
  WITH days AS (
    SELECT g::date AS d FROM generate_series(v_start::timestamp, v_end::timestamp, interval '1 day') g
  )
  SELECT p_source, d.d, ops.ns_with(v_prefix, c.service_id)
    FROM days d
    JOIN core.calendar c
      ON c.feed_version = v_feed AND d.d BETWEEN c.start_date AND c.end_date
     AND CASE EXTRACT(DOW FROM d.d)
           WHEN 0 THEN c.sunday WHEN 1 THEN c.monday WHEN 2 THEN c.tuesday WHEN 3 THEN c.wednesday
           WHEN 4 THEN c.thursday WHEN 5 THEN c.friday WHEN 6 THEN c.saturday END
   WHERE NOT EXISTS (SELECT 1 FROM core.calendar_dates cd
                      WHERE cd.feed_version = v_feed AND cd.service_id = c.service_id
                        AND cd.service_date = d.d AND cd.exception_type = 2)
  UNION
  SELECT p_source, cd.service_date, ops.ns_with(v_prefix, cd.service_id)
    FROM core.calendar_dates cd
   WHERE cd.feed_version = v_feed AND cd.exception_type = 1 AND cd.service_date BETWEEN v_start AND v_end;

  DELETE FROM ref.departures WHERE source = p_source AND (service_date < v_start OR service_date > v_end);

  INSERT INTO ref.departures (source, service_date, trip_id, ordinal, stop_sequence, stop_id, departs_at,
                              departure_s, route_id, headsign, direction_id, pattern_id, boardable)
  SELECT p_source, sd.service_date, ts.trip_id, ts.ordinal, ts.stop_sequence, ts.stop_id,
         core.resolve_departure(sd.service_date, ts.departure_s), ts.departure_s,
         t.route_id, COALESCE(ts.stop_headsign, t.headsign), t.direction_id, t.pattern_id, ts.boardable
    FROM ref.service_days sd
    JOIN ref.trips t       ON t.source = p_source AND t.service_id = sd.service_id
    JOIN ref.trip_stops ts ON ts.trip_id = t.trip_id
   WHERE sd.source = p_source AND ts.departure_s IS NOT NULL
     AND NOT EXISTS (SELECT 1 FROM ref.departures d
                      WHERE d.source = p_source AND d.service_date = sd.service_date);
  GET DIAGNOSTICS v_inserted = ROW_COUNT;

  UPDATE ref.state SET rolled_at = now() WHERE source = p_source;
  ANALYZE ref.service_days;
  ANALYZE ref.departures;
  RETURN v_inserted;
END $$;

-- D5. snapshots (defined before gc_old_feeds, which protects snapshot members)
CREATE TABLE ops.network_snapshot (
  snapshot_id     bigserial PRIMARY KEY,
  network_version text NOT NULL UNIQUE,     -- 'N' + hash(members + router_version); keys walk compute
  status          text NOT NULL DEFAULT 'building'
                  CHECK (status IN ('building','ready','active','failed','superseded')),
  router_version  text NOT NULL,
  components      jsonb NOT NULL,           -- {"ttc":"<feed_version>","go":"<feed_version>"}
  created_at      timestamptz NOT NULL DEFAULT now(),
  built_at        timestamptz,
  activated_at    timestamptz,
  error           text
);
CREATE TABLE ops.network_member (
  snapshot_id  bigint NOT NULL REFERENCES ops.network_snapshot(snapshot_id) ON DELETE CASCADE,
  source       text   NOT NULL REFERENCES ops.agency(source),
  feed_version text   NOT NULL REFERENCES ops.feed_version(feed_version),
  PRIMARY KEY (snapshot_id, source)
);
CREATE INDEX network_member_feed_idx ON ops.network_member (feed_version);
CREATE TABLE ops.active_snapshot (
  singleton    boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  snapshot_id  bigint REFERENCES ops.network_snapshot(snapshot_id),
  activated_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO ops.active_snapshot (singleton) VALUES (true);

COMMENT ON TABLE ops.network_snapshot IS
  'A set of per-agency feed versions treated as one routable network. ref.* is rebuilt in place per agency (atomic per agency); '
  'the snapshot is what coordinates walk compute and tells RAPTOR when to reload. It does not version ref.* rows.';

-- begin: snapshot of whatever is currently active. Idempotent per (members, router_version).
CREATE FUNCTION ops.begin_snapshot(p_router_version text) RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE v_components jsonb; v_nv text; v_id bigint;
BEGIN
  SELECT COALESCE(jsonb_object_agg(source, feed_version), '{}'::jsonb) INTO v_components FROM ops.active_feed;
  v_nv := 'N' || substr(md5(v_components::text || '|' || p_router_version), 1, 12);

  SELECT snapshot_id INTO v_id FROM ops.network_snapshot WHERE network_version = v_nv;
  IF FOUND THEN RETURN v_id; END IF;

  INSERT INTO ops.network_snapshot (network_version, router_version, components)
  VALUES (v_nv, p_router_version, v_components) RETURNING snapshot_id INTO v_id;
  INSERT INTO ops.network_member (snapshot_id, source, feed_version)
  SELECT v_id, source, feed_version FROM ops.active_feed;
  RETURN v_id;
END $$;

CREATE FUNCTION ops.mark_snapshot_ready(p_snapshot_id bigint) RETURNS void
LANGUAGE sql AS $$
  UPDATE ops.network_snapshot SET status = 'ready', built_at = now(), error = NULL
   WHERE snapshot_id = p_snapshot_id AND status IN ('building','ready') $$;

CREATE FUNCTION ops.fail_snapshot(p_snapshot_id bigint, p_error text) RETURNS void
LANGUAGE sql AS $$
  UPDATE ops.network_snapshot SET status = 'failed', error = p_error
   WHERE snapshot_id = p_snapshot_id AND status IN ('building','ready') $$;

-- publish: only a READY snapshot can go live; the previous one is superseded; one atomic pointer flip.
CREATE FUNCTION ops.activate_snapshot(p_snapshot_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE v_status text;
BEGIN
  SELECT status INTO v_status FROM ops.network_snapshot WHERE snapshot_id = p_snapshot_id FOR UPDATE;
  IF v_status IS NULL THEN RAISE EXCEPTION 'snapshot % not found', p_snapshot_id; END IF;
  IF v_status NOT IN ('ready','active') THEN
    RAISE EXCEPTION 'snapshot % is % (must be ready to activate)', p_snapshot_id, v_status;
  END IF;
  UPDATE ops.network_snapshot SET status = 'superseded'
   WHERE status = 'active' AND snapshot_id <> p_snapshot_id;
  UPDATE ops.network_snapshot SET status = 'active', activated_at = now() WHERE snapshot_id = p_snapshot_id;
  UPDATE ops.active_snapshot SET snapshot_id = p_snapshot_id, activated_at = now() WHERE singleton;
END $$;

-- D6. activate / maintain / gc
CREATE OR REPLACE FUNCTION ops.activate_feed(p_source text, p_feed text, p_horizon_days integer DEFAULT 14)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
  PERFORM ref.rebuild(p_source, p_feed, p_horizon_days);

  INSERT INTO ops.feed (source, feed_version, activated_at) VALUES (p_source, p_feed, now())
  ON CONFLICT (source) DO UPDATE SET feed_version = EXCLUDED.feed_version, activated_at = EXCLUDED.activated_at;

  UPDATE ops.feed_version SET status = 'active', activated_at = now(), loaded_at = COALESCE(loaded_at, now())
   WHERE feed_version = p_feed;
  UPDATE ops.feed_version SET status = 'superseded'
   WHERE source = p_source AND feed_version <> p_feed AND status IN ('active','built','loaded');
END $$;
COMMENT ON FUNCTION ops.activate_feed(text, text, integer) IS
  'ref.rebuild for ONE source + flip that source''s ops.feed pointer, in one transaction. Call as a single statement. Does not touch other agencies.';

CREATE OR REPLACE FUNCTION ops.maintain() RETURNS jsonb LANGUAGE plpgsql AS $$
DECLARE
  v_today date := ops.today(); v_dropped int; v_swept jsonb;
  v_rolled jsonb := '{}'::jsonb; v_errors jsonb := '[]'::jsonb; r record;
BEGIN
  FOR i IN 0..3 LOOP PERFORM rt.ensure_partition(v_today + i); END LOOP;
  v_dropped := rt.drop_old_partitions(2);
  v_swept   := rt.sweep_stale();

  -- one agency's expired/broken feed must not stop the others rolling
  FOR r IN SELECT s.source FROM ref.state s JOIN ops.agency a USING (source) WHERE a.enabled ORDER BY s.source LOOP
    BEGIN
      v_rolled := v_rolled || jsonb_build_object(r.source, ref.roll_forward(r.source));
    EXCEPTION WHEN OTHERS THEN
      v_errors := v_errors || jsonb_build_array(jsonb_build_object('source', r.source, 'error', SQLERRM));
      RAISE WARNING 'ops.maintain: roll_forward(%) failed: %', r.source, SQLERRM;
    END;
  END LOOP;

  RETURN jsonb_build_object(
    'today', v_today, 'partitions_dropped', v_dropped, 'swept', v_swept,
    'departures_added', v_rolled,
    'errors', v_errors,                                   -- the caller must alert when this is not []
    'default_rows', (SELECT count(*) FROM rt.vehicle_samples_default),
    'feed_days_remaining', COALESCE((SELECT jsonb_object_agg(f.source, w.end_date - v_today)
                                       FROM ops.active_feed f CROSS JOIN LATERAL ops.feed_window(f.feed_version) w),
                                    '{}'::jsonb));
END $$;

CREATE OR REPLACE FUNCTION ops.gc_old_feeds(p_source text DEFAULT 'ttc', p_keep integer DEFAULT 2)
RETURNS bigint LANGUAGE plpgsql AS $_$
DECLARE v_keep text[]; v_old text[]; r record; n bigint; total bigint := 0;
BEGIN
  PERFORM pg_advisory_xact_lock(hashtext('ttc.ref.refresh'), hashtext(p_source));

  v_keep := ARRAY(
    SELECT feed_version FROM (
      SELECT feed_version FROM ops.run
       WHERE source = p_source AND status = 'ok' AND feed_version IS NOT NULL
       GROUP BY feed_version ORDER BY max(finished_at) DESC NULLS LAST LIMIT p_keep) last_ok
    UNION SELECT feed_version FROM ops.run
           WHERE source = p_source AND status = 'running' AND feed_version IS NOT NULL
             AND started_at > now() - interval '6 hours'
    UNION SELECT feed_version FROM ops.feed      WHERE source = p_source
    UNION SELECT feed_version FROM ref.state     WHERE source = p_source
    UNION SELECT m.feed_version FROM ops.network_member m
            JOIN ops.network_snapshot s USING (snapshot_id)
           WHERE m.source = p_source AND s.status IN ('building','ready','active'));

  IF cardinality(v_keep) = 0 THEN RETURN 0; END IF;     -- never delete everything

  -- only THIS source's registered feeds can ever be deleted
  v_old := ARRAY(SELECT feed_version FROM ops.feed_version
                  WHERE source = p_source AND feed_version <> ALL (v_keep));
  IF cardinality(v_old) = 0 THEN RETURN 0; END IF;

  FOR r IN SELECT c.relname FROM pg_class c JOIN pg_namespace ns ON ns.oid = c.relnamespace
            WHERE ns.nspname = 'core' AND c.relkind IN ('r','p') LOOP
    EXECUTE format('DELETE FROM core.%I WHERE feed_version = ANY($1)', r.relname) USING v_old;
    GET DIAGNOSTICS n = ROW_COUNT;
    total := total + n;
  END LOOP;
  DELETE FROM ops.units WHERE feed_version = ANY (v_old);
  UPDATE ops.feed_version SET status = 'superseded' WHERE feed_version = ANY (v_old) AND status NOT IN ('rejected');
  RETURN total;
END $_$;

-- D7. per-run staging schema. The old 3-arg overload MUST go: load_gtfs.sh re-creates it on every run
--     (remove that block from the script) or calls become ambiguous.
DROP FUNCTION ops.load_staged(text, text, jsonb);
CREATE FUNCTION ops.load_staged(p_table text, p_feed text, p_map jsonb DEFAULT '{}'::jsonb,
                                p_stg_schema text DEFAULT 'stg')
RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE r record; src text; expr text; v_cols text[] := '{}'; v_sel text[] := '{}'; n bigint;
BEGIN
  FOR r IN SELECT c.column_name, c.data_type, c.is_nullable, c.column_default
             FROM information_schema.columns c
            WHERE c.table_schema = 'core' AND c.table_name = p_table AND c.column_name <> 'feed_version'
            ORDER BY c.ordinal_position LOOP
    src := COALESCE(p_map->>r.column_name, r.column_name);
    IF NOT EXISTS (SELECT 1 FROM information_schema.columns s
                    WHERE s.table_schema = p_stg_schema AND s.table_name = p_table AND s.column_name = src) THEN
      CONTINUE;
    END IF;
    expr := format('NULLIF(btrim(s.%I), '''')::%s', src, r.data_type);
    IF r.is_nullable = 'NO' AND r.column_default IS NOT NULL THEN
      expr := format('COALESCE(%s, %s)', expr, r.column_default);
    END IF;
    v_cols := v_cols || format('%I', r.column_name);
    v_sel  := v_sel  || expr;
  END LOOP;
  IF cardinality(v_cols) = 0 THEN RETURN 0; END IF;
  EXECUTE format('INSERT INTO core.%I (feed_version, %s) SELECT %L, %s FROM %I.%I s',
                 p_table, array_to_string(v_cols, ', '), p_feed, array_to_string(v_sel, ', '), p_stg_schema, p_table);
  GET DIAGNOSTICS n = ROW_COUNT;
  RETURN n;
END $$;

-- ============================================================================
-- E. GLOBAL STATION LAYER  (net.*)   — links are proposed, never auto-merged
-- ============================================================================
CREATE SCHEMA net;
COMMENT ON SCHEMA net IS 'Cross-agency identity: physical stations, stop->station links, link candidates, manual transfers.';

CREATE TABLE net.station (
  station_id      bigserial PRIMARY KEY,
  name            text NOT NULL,
  lat             double precision NOT NULL,
  lon             double precision NOT NULL,
  origin_stop_id  text UNIQUE,              -- namespaced GTFS parent station this was created from (NULL = manual)
  merged_into     bigint REFERENCES net.station(station_id),
  created_at      timestamptz NOT NULL DEFAULT now(),
  CHECK (merged_into IS NULL OR merged_into <> station_id)
);

CREATE TABLE net.stop_link (
  stop_id     text PRIMARY KEY,             -- namespaced stop id
  source      text NOT NULL REFERENCES ops.agency(source),
  station_id  bigint NOT NULL REFERENCES net.station(station_id),
  role        text NOT NULL DEFAULT 'platform' CHECK (role IN ('station','platform','entrance','bus_bay','stop')),
  status      text NOT NULL DEFAULT 'active'   CHECK (status IN ('active','orphaned')),
  link_source text NOT NULL CHECK (link_source IN ('gtfs_parent','manual','approved_auto')),
  created_at  timestamptz NOT NULL DEFAULT now(),
  updated_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX net_stop_link_station_idx ON net.stop_link (station_id);
CREATE INDEX net_stop_link_source_idx  ON net.stop_link (source);

CREATE TABLE net.link_candidate (
  id               bigserial PRIMARY KEY,
  stop_a           text NOT NULL,
  stop_b           text NOT NULL,
  distance_m       double precision NOT NULL,
  name_similarity  real NOT NULL,
  status           text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','approved','rejected')),
  decided_by       text,
  decided_at       timestamptz,
  created_at       timestamptz NOT NULL DEFAULT now(),
  CHECK (stop_a < stop_b),
  UNIQUE (stop_a, stop_b)
);
CREATE INDEX net_link_candidate_status_idx ON net.link_candidate (status);

CREATE TABLE net.transfer (
  from_stop_id  text NOT NULL,
  to_stop_id    text NOT NULL,
  min_seconds   int  NOT NULL CHECK (min_seconds >= 0),
  transfer_type smallint NOT NULL DEFAULT 0 CHECK (transfer_type BETWEEN 0 AND 5),
  restriction   text,                       -- free text / code for fare or access restrictions
  origin        text NOT NULL DEFAULT 'manual' CHECK (origin IN ('gtfs','manual','walk_pair')),
  enabled       boolean NOT NULL DEFAULT true,
  note          text,
  PRIMARY KEY (from_stop_id, to_stop_id),
  CHECK (from_stop_id <> to_stop_id)
);

-- stop -> canonical station
CREATE VIEW net.stop_station AS
  SELECT l.stop_id, l.source, COALESCE(s.merged_into, s.station_id) AS station_id, l.role, l.status
    FROM net.stop_link l JOIN net.station s USING (station_id);

-- Create stations from a source's GTFS parent stations and link their child stops.
-- Call after ref.rebuild(source). Manual / approved links are never overwritten.
CREATE FUNCTION net.sync_stations(p_source text) RETURNS jsonb
LANGUAGE plpgsql AS $$
DECLARE v_new int; v_linked int; v_orphaned int;
BEGIN
  INSERT INTO net.station (name, lat, lon, origin_stop_id)
  SELECT sn.stop_name, sn.stop_lat, sn.stop_lon, sn.stop_id
    FROM ref.station_nodes sn
   WHERE sn.source = p_source AND sn.location_type = 1 AND sn.stop_lat IS NOT NULL AND sn.stop_lon IS NOT NULL
  ON CONFLICT (origin_stop_id) DO UPDATE SET name = EXCLUDED.name, lat = EXCLUDED.lat, lon = EXCLUDED.lon;
  GET DIAGNOSTICS v_new = ROW_COUNT;

  INSERT INTO net.stop_link (stop_id, source, station_id, role, link_source)
  SELECT sp.stop_id, p_source, COALESCE(st.merged_into, st.station_id), 'platform', 'gtfs_parent'
    FROM ref.stop_points sp JOIN net.station st ON st.origin_stop_id = sp.parent_station
   WHERE sp.source = p_source
  ON CONFLICT (stop_id) DO UPDATE
     SET status = 'active', updated_at = now(), station_id = EXCLUDED.station_id
   WHERE net.stop_link.link_source = 'gtfs_parent';
  GET DIAGNOSTICS v_linked = ROW_COUNT;

  -- stops that vanished from the feed keep their row (and any manual decision) but are flagged
  UPDATE net.stop_link l SET status = 'orphaned', updated_at = now()
   WHERE l.source = p_source AND l.status = 'active'
     AND NOT EXISTS (SELECT 1 FROM ref.stop_points sp WHERE sp.stop_id = l.stop_id);
  GET DIAGNOSTICS v_orphaned = ROW_COUNT;

  RETURN jsonb_build_object('stations_upserted', v_new, 'links_upserted', v_linked, 'links_orphaned', v_orphaned);
END $$;

-- Propose (never apply) links between stops of DIFFERENT agencies: near each other AND similarly named.
CREATE FUNCTION net.suggest_links(p_radius_m double precision DEFAULT 250, p_min_similarity real DEFAULT 0.4)
RETURNS integer LANGUAGE plpgsql AS $$
DECLARE n integer;
BEGIN
  INSERT INTO net.link_candidate (stop_a, stop_b, distance_m, name_similarity)
  SELECT LEAST(a.stop_id, b.stop_id), GREATEST(a.stop_id, b.stop_id), c.dist, c.sim
    FROM ref.stop_points a
    JOIN ref.stop_points b
      ON a.source < b.source
     AND b.stop_lat BETWEEN a.stop_lat - p_radius_m / 111000.0 AND a.stop_lat + p_radius_m / 111000.0   -- cheap latitude band
    CROSS JOIN LATERAL (SELECT 2 * 6371000 * asin(sqrt(
              sin(radians(b.stop_lat - a.stop_lat) / 2) ^ 2
            + cos(radians(a.stop_lat)) * cos(radians(b.stop_lat)) * sin(radians(b.stop_lon - a.stop_lon) / 2) ^ 2)) AS dist,
            public.similarity(a.stop_name, b.stop_name) AS sim) c
   WHERE c.dist <= p_radius_m AND c.sim >= p_min_similarity
     AND NOT EXISTS (SELECT 1 FROM net.stop_station x JOIN net.stop_station y USING (station_id)
                      WHERE x.stop_id = a.stop_id AND y.stop_id = b.stop_id)
  ON CONFLICT (stop_a, stop_b) DO NOTHING;
  GET DIAGNOSTICS n = ROW_COUNT;
  RETURN n;
END $$;

-- A human (or a rule YOU control) approves a candidate. This is the only place stations get merged.
CREATE FUNCTION net.approve_candidate(p_id bigint, p_by text DEFAULT NULL) RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE c net.link_candidate; sa bigint; sb bigint; target bigint; other bigint;
BEGIN
  SELECT * INTO c FROM net.link_candidate WHERE id = p_id FOR UPDATE;
  IF NOT FOUND THEN RAISE EXCEPTION 'candidate % not found', p_id; END IF;
  IF c.status <> 'pending' THEN RAISE EXCEPTION 'candidate % is already %', p_id, c.status; END IF;

  SELECT station_id INTO sa FROM net.stop_station WHERE stop_id = c.stop_a;
  SELECT station_id INTO sb FROM net.stop_station WHERE stop_id = c.stop_b;

  IF sa IS NULL AND sb IS NULL THEN
    INSERT INTO net.station (name, lat, lon)
    SELECT stop_name, stop_lat, stop_lon FROM ref.stop_points WHERE stop_id = c.stop_a
    RETURNING station_id INTO target;
  ELSIF sa IS NULL THEN target := sb;
  ELSIF sb IS NULL THEN target := sa;
  ELSE
    target := LEAST(sa, sb); other := GREATEST(sa, sb);
    IF sa <> sb THEN
      UPDATE net.stop_link SET station_id = target, updated_at = now() WHERE station_id = other;
      UPDATE net.station SET merged_into = target WHERE station_id = other OR merged_into = other;
    END IF;
  END IF;

  INSERT INTO net.stop_link (stop_id, source, station_id, role, link_source)
  SELECT sp.stop_id, sp.source, target, 'stop', 'approved_auto'
    FROM ref.stop_points sp WHERE sp.stop_id IN (c.stop_a, c.stop_b)
  ON CONFLICT (stop_id) DO UPDATE
     SET station_id = EXCLUDED.station_id, link_source = 'approved_auto', status = 'active', updated_at = now();

  UPDATE net.link_candidate SET status = 'approved', decided_by = p_by, decided_at = now() WHERE id = p_id;
  RETURN target;
END $$;

-- ============================================================================
-- F. TRANSITIONAL CONSTRAINTS: accept the new value without breaking the old writers
--    (drop on the PARENT: partitions inherit; dropping on a partition is an error)
-- ============================================================================
ALTER TABLE app.trip DROP CONSTRAINT trip_detected_via_check;
ALTER TABLE app.trip ADD CONSTRAINT trip_detected_via_check
  CHECK (detected_via = ANY (ARRAY['ttc_feed','agency_feed','gps','manual']));

ALTER TABLE data.delay_observation DROP CONSTRAINT delay_observation_sample_source_check;
ALTER TABLE data.delay_observation ADD CONSTRAINT delay_observation_sample_source_check
  CHECK (sample_source = ANY (ARRAY['ttc_feed','agency_feed','user_gps']));

ALTER TABLE data.segment_observation DROP CONSTRAINT segment_observation_sample_source_check;
ALTER TABLE data.segment_observation ADD CONSTRAINT segment_observation_sample_source_check
  CHECK (sample_source = ANY (ARRAY['ttc_feed','agency_feed','user_gps']));

ALTER TABLE data.segment_observation_staging DROP CONSTRAINT segment_observation_staging_sample_source_check;
ALTER TABLE data.segment_observation_staging ADD CONSTRAINT segment_observation_staging_sample_source_check
  CHECK (sample_source = ANY (ARRAY['ttc_feed','agency_feed','user_gps']));

-- ============================================================================
-- G. GRANTS  (new objects get no privileges by default; the dump shows per-table grants)
--    Adjust the role used for "writer" to whichever role your maintainer connects as.
-- ============================================================================
DO $$
DECLARE
  reader text; writer text; t text;
BEGIN
  FOREACH reader IN ARRAY ARRAY['projectt_app','projectt_rt','projectt_router'] LOOP
    CONTINUE WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = reader);
    EXECUTE format('GRANT USAGE ON SCHEMA net TO %I', reader);
    FOREACH t IN ARRAY ARRAY['ops.agency','ops.feed_version','ops.active_feed','ops.network_snapshot','ops.network_member',
                             'ops.active_snapshot','ref.routes','ref.pattern_shapes','net.station','net.stop_link',
                             'net.link_candidate','net.transfer','net.stop_station'] LOOP
      EXECUTE format('GRANT SELECT ON %s TO %I', t, reader);
    END LOOP;
  END LOOP;
  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'projectt_router') THEN
    GRANT SELECT ON cur.pattern_shapes TO projectt_router;          -- same as before
  END IF;
  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'projectt_app') THEN
    GRANT SELECT ON cur.pattern_shapes TO projectt_app;
  END IF;
  writer := 'projectt_worker';
  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = writer) THEN
    GRANT USAGE ON SCHEMA net TO projectt_worker;
    FOREACH t IN ARRAY ARRAY['ops.agency','ops.feed_version','ops.network_snapshot','ops.network_member',
                             'ops.active_snapshot','ref.routes','ref.pattern_shapes','net.station','net.stop_link',
                             'net.link_candidate','net.transfer'] LOOP
      EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON %s TO %I', t, writer);
    END LOOP;
    GRANT SELECT ON ops.active_feed, net.stop_station TO projectt_worker;
    GRANT USAGE ON ALL SEQUENCES IN SCHEMA net TO projectt_worker;
    GRANT USAGE ON SEQUENCE ops.network_snapshot_snapshot_id_seq TO projectt_worker;
  END IF;
END $$;

COMMIT;

-- =============================================================================
-- AFTER COMMIT (cutover, maintenance window):
--   1. Load each agency separately, registered first:
--        INSERT INTO ops.feed_version (feed_version, source, sha256, status) VALUES (...,'fetched');
--        -- load into core.* under that feed_version, then ops.detect_units(feed_version)
--   2. SELECT ops.activate_feed('ttc', '<ttc feed_version>', 14);
--      SELECT ops.activate_feed('go',  '<go  feed_version>', 14);
--   3. SELECT net.sync_stations('ttc'); SELECT net.sync_stations('go'); SELECT net.suggest_links();
--   4. snapshot: sid := ops.begin_snapshot('<walker BUILD_SIG>'); ... walk compute ...;
--                ops.mark_snapshot_ready(sid); ops.activate_snapshot(sid);
-- =============================================================================