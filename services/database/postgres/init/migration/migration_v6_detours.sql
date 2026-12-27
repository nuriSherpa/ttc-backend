-- migration_v6_detours.sql: schedules and segment detours for temporary routes, read model, guards, conformance checks
BEGIN;

-- A. per-agency settings
ALTER TABLE ops.agency ADD COLUMN IF NOT EXISTS bbox double precision[] CHECK (bbox IS NULL OR cardinality(bbox) = 4);
COMMENT ON COLUMN ops.agency.bbox IS 'Service area {min_lat,min_lon,max_lat,max_lon}. NULL = not set; conformance skips the coordinate check.';
ALTER TABLE ops.rt_feed ADD COLUMN IF NOT EXISTS config jsonb NOT NULL DEFAULT '{}'::jsonb;

-- B. detour_pattern: whole-pattern or segment scope
ALTER TABLE rt.detour_pattern
  ADD COLUMN scope text NOT NULL DEFAULT 'full' CHECK (scope IN ('full','segment')),
  ADD COLUMN segment_from_stop_id text,
  ADD COLUMN segment_to_stop_id text,
  ADD CONSTRAINT detour_pattern_segment_chk CHECK (scope = 'full' OR (segment_from_stop_id IS NOT NULL AND segment_to_stop_id IS NOT NULL));
COMMENT ON COLUMN rt.detour_pattern.scope IS 'full = a complete pattern (new service, or replaces replaces_pattern_id). segment = bypasses the stretch between the two anchor stops; its pattern_stop rows list only the stops strictly between them.';
COMMENT ON COLUMN rt.detour_pattern.replaces_pattern_id IS 'Exact only until the next feed activation (pattern ids are hashes). Match by route_id + direction_id when in doubt.';

-- C. when a temporary route runs (needed for routing); times are seconds after midnight and may exceed 86400
CREATE TABLE rt.detour_service (
  id         bigserial PRIMARY KEY,
  pattern_id text NOT NULL REFERENCES rt.detour_pattern(pattern_id) ON DELETE CASCADE,
  days       smallint[] NOT NULL DEFAULT '{1,2,3,4,5,6,7}',
  start_s    integer NOT NULL CHECK (start_s >= 0),
  end_s      integer NOT NULL,
  headway_s  integer NOT NULL CHECK (headway_s > 0),
  CHECK (end_s > start_s),
  CHECK (cardinality(days) > 0 AND days <@ ARRAY[1,2,3,4,5,6,7]::smallint[])
);
CREATE INDEX rt_detour_service_pattern_idx ON rt.detour_service (pattern_id);
COMMENT ON COLUMN rt.detour_service.days IS 'ISO weekdays, 1 = Monday .. 7 = Sunday.';

-- D. temporary ids: d<detour>s<n> stop, r route, p pattern; prefix applied per agency
CREATE FUNCTION rt.detour_ref(p_source text, p_detour_id bigint, p_kind text, p_n integer) RETURNS text
LANGUAGE sql STABLE AS $$ SELECT ops.ns(p_source, 'd' || p_detour_id || p_kind || p_n) $$;

-- E. read model: normal data plus active temporary data in one place
CREATE VIEW rt.replaced_pattern AS
  SELECT DISTINCT dp.replaces_pattern_id AS pattern_id
    FROM rt.detour_pattern dp JOIN rt.active_detour d ON d.detour_id = dp.detour_id
   WHERE dp.scope = 'full' AND dp.replaces_pattern_id IS NOT NULL;

CREATE VIEW rt.effective_route AS
  SELECT r.route_id, r.source, r.agency_id, r.short_name, r.long_name, r.route_type, r.color, r.text_color, r.sort_order,
         false AS is_temporary
    FROM ref.routes r
  UNION ALL
  SELECT dr.route_id, d.source, NULL, dr.short_name, dr.long_name, dr.route_type, dr.color, dr.text_color, NULL::integer,
         true
    FROM rt.detour_route dr JOIN rt.active_detour d ON d.detour_id = dr.detour_id;

CREATE VIEW rt.effective_stop AS
  SELECT sp.stop_id, sp.source, sp.stop_name, sp.stop_lat, sp.stop_lon, sp.parent_station, sp.wheelchair_boarding,
         false AS is_temporary
    FROM ref.stop_points sp
  UNION ALL
  SELECT ds.stop_id, d.source, ds.name, ds.lat, ds.lon, NULL, NULL::smallint, true
    FROM rt.detour_stop ds JOIN rt.active_detour d ON d.detour_id = ds.detour_id;

CREATE VIEW rt.effective_pattern AS
  SELECT p.pattern_id, p.source, p.route_id, p.direction_id, p.headsign, p.n_stops, p.trip_count, false AS is_temporary
    FROM ref.patterns p
   WHERE NOT EXISTS (SELECT 1 FROM rt.replaced_pattern rp WHERE rp.pattern_id = p.pattern_id)
  UNION ALL
  SELECT dp.pattern_id, d.source, dp.route_id, dp.direction_id, dp.headsign,
         (SELECT count(*)::integer FROM rt.detour_pattern_stop s WHERE s.pattern_id = dp.pattern_id),
         NULL::integer, true
    FROM rt.detour_pattern dp JOIN rt.active_detour d ON d.detour_id = dp.detour_id
   WHERE dp.scope = 'full';

CREATE VIEW rt.effective_pattern_stop AS
  SELECT ps.pattern_id, ps.source, ps.ordinal, ps.stop_id, ps.dist_m, false AS is_temporary
    FROM ref.pattern_stops ps
   WHERE NOT EXISTS (SELECT 1 FROM rt.replaced_pattern rp WHERE rp.pattern_id = ps.pattern_id)
  UNION ALL
  SELECT s.pattern_id, d.source, s.ordinal, s.stop_id, s.dist_m, true
    FROM rt.detour_pattern_stop s
    JOIN rt.detour_pattern dp ON dp.pattern_id = s.pattern_id
    JOIN rt.active_detour d ON d.detour_id = dp.detour_id
   WHERE dp.scope = 'full';

CREATE VIEW rt.effective_pattern_shape AS
  SELECT ps.pattern_id, ps.source, ps.shape_id, ps.pts, false AS is_temporary
    FROM ref.pattern_shapes ps
   WHERE NOT EXISTS (SELECT 1 FROM rt.replaced_pattern rp WHERE rp.pattern_id = ps.pattern_id)
  UNION ALL
  SELECT dp.pattern_id, d.source, NULL::text, dp.shape_pts, true
    FROM rt.detour_pattern dp JOIN rt.active_detour d ON d.detour_id = dp.detour_id
   WHERE dp.scope = 'full' AND dp.shape_pts IS NOT NULL;

-- segment detours and closed stops are overlays the consumer applies to the normal pattern
CREATE VIEW rt.active_segment_detour AS
  SELECT dp.pattern_id, d.detour_id, d.source, dp.route_id, dp.direction_id,
         dp.segment_from_stop_id, dp.segment_to_stop_id, dp.shape_pts
    FROM rt.detour_pattern dp JOIN rt.active_detour d ON d.detour_id = dp.detour_id
   WHERE dp.scope = 'segment';

CREATE VIEW rt.closed_stop_now AS
  SELECT d.source, c.stop_id, c.replacement_stop_id, d.detour_id
    FROM rt.detour_closed_stop c JOIN rt.active_detour d ON d.detour_id = c.detour_id;

-- F. a detour cannot go live while it is incomplete
CREATE FUNCTION rt.detour_problems(p_detour_id bigint) RETURNS TABLE (problem text)
LANGUAGE sql STABLE AS $$
  SELECT 'pattern ' || p.pattern_id || ' has no stops'
    FROM rt.detour_pattern p
   WHERE p.detour_id = p_detour_id AND p.scope = 'full'
     AND NOT EXISTS (SELECT 1 FROM rt.detour_pattern_stop s WHERE s.pattern_id = p.pattern_id)
  UNION ALL
  SELECT 'pattern ' || s.pattern_id || ' uses unknown stop ' || s.stop_id
    FROM rt.detour_pattern p JOIN rt.detour_pattern_stop s ON s.pattern_id = p.pattern_id
   WHERE p.detour_id = p_detour_id
     AND NOT EXISTS (SELECT 1 FROM ref.stop_points sp WHERE sp.stop_id = s.stop_id)
     AND NOT EXISTS (SELECT 1 FROM rt.detour_stop ds WHERE ds.stop_id = s.stop_id)
  UNION ALL
  SELECT 'closed stop ' || c.stop_id || ' is not a known stop'
    FROM rt.detour_closed_stop c
   WHERE c.detour_id = p_detour_id
     AND NOT EXISTS (SELECT 1 FROM ref.stop_points sp WHERE sp.stop_id = c.stop_id)
  UNION ALL
  SELECT 'pattern ' || p.pattern_id || ' has no usable shape'
    FROM rt.detour_pattern p
   WHERE p.detour_id = p_detour_id
     AND CASE WHEN jsonb_typeof(p.shape_pts) = 'array' THEN jsonb_array_length(p.shape_pts) ELSE 0 END < 2
  UNION ALL
  SELECT 'new-service pattern ' || p.pattern_id || ' has no rt.detour_service rows'
    FROM rt.detour_pattern p
   WHERE p.detour_id = p_detour_id AND p.scope = 'full' AND p.replaces_pattern_id IS NULL
     AND NOT EXISTS (SELECT 1 FROM rt.detour_service v WHERE v.pattern_id = p.pattern_id)
  UNION ALL
  SELECT 'pattern ' || p.pattern_id || ' replaces ' || p.replaces_pattern_id || ' which is not in ref.patterns'
    FROM rt.detour_pattern p
   WHERE p.detour_id = p_detour_id AND p.replaces_pattern_id IS NOT NULL
     AND NOT EXISTS (SELECT 1 FROM ref.patterns rp WHERE rp.pattern_id = p.replaces_pattern_id)
  UNION ALL
  SELECT 'pattern ' || p.pattern_id || ' has an unknown segment anchor stop'
    FROM rt.detour_pattern p
   WHERE p.detour_id = p_detour_id AND p.scope = 'segment'
     AND (NOT EXISTS (SELECT 1 FROM ref.stop_points sp WHERE sp.stop_id = p.segment_from_stop_id)
       OR NOT EXISTS (SELECT 1 FROM ref.stop_points sp WHERE sp.stop_id = p.segment_to_stop_id))
$$;

CREATE FUNCTION rt.detour_guard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE n integer; msg text;
BEGIN
  IF TG_OP = 'INSERT' AND NEW.status = 'active' THEN
    RAISE EXCEPTION 'insert the detour as draft, add its patterns and stops, then set status = active';
  END IF;
  IF TG_OP = 'UPDATE' AND NEW.status = 'active' AND OLD.status IS DISTINCT FROM 'active' THEN
    SELECT count(*), string_agg(problem, '; ') INTO n, msg FROM rt.detour_problems(NEW.detour_id);
    IF n > 0 THEN RAISE EXCEPTION 'detour % cannot be activated: %', NEW.detour_id, msg; END IF;
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER detour_guard BEFORE INSERT OR UPDATE OF status ON rt.detour
  FOR EACH ROW EXECUTE FUNCTION rt.detour_guard();

-- G. the same rules for every agency, checkable after any load
CREATE FUNCTION ops.check_conformance(p_source text)
RETURNS TABLE (check_name text, bad_rows bigint, note text)
LANGUAGE plpgsql STABLE AS $$
DECLARE v_prefix text; v_bbox double precision[];
BEGIN
  SELECT a.id_prefix, a.bbox INTO v_prefix, v_bbox FROM ops.agency a WHERE a.source = p_source;
  IF NOT FOUND THEN RAISE EXCEPTION 'unknown source %', p_source; END IF;

  RETURN QUERY SELECT 'ref.trips ids carry the agency prefix'::text, count(*),
    CASE WHEN v_prefix = '' THEN 'unprefixed agency: ids must not contain a colon' ELSE 'ids must start with ' || v_prefix END
    FROM ref.trips t WHERE t.source = p_source
     AND CASE WHEN v_prefix = '' THEN position(':' in t.trip_id) > 0 ELSE NOT starts_with(t.trip_id, v_prefix) END;

  RETURN QUERY SELECT 'ref.stop_points ids carry the agency prefix'::text, count(*), ''::text
    FROM ref.stop_points s WHERE s.source = p_source
     AND CASE WHEN v_prefix = '' THEN position(':' in s.stop_id) > 0 ELSE NOT starts_with(s.stop_id, v_prefix) END;

  RETURN QUERY SELECT 'ref.routes ids carry the agency prefix'::text, count(*), ''::text
    FROM ref.routes r WHERE r.source = p_source
     AND CASE WHEN v_prefix = '' THEN position(':' in r.route_id) > 0 ELSE NOT starts_with(r.route_id, v_prefix) END;

  RETURN QUERY SELECT 'trips pointing at an unknown route'::text, count(*), ''::text
    FROM ref.trips t WHERE t.source = p_source
     AND NOT EXISTS (SELECT 1 FROM ref.routes r WHERE r.route_id = t.route_id);

  RETURN QUERY SELECT 'trip stops pointing at an unknown stop'::text, count(*), 'stops without coordinates are not kept in ref.stop_points'::text
    FROM ref.trip_stops ts WHERE ts.source = p_source
     AND NOT EXISTS (SELECT 1 FROM ref.stop_points sp WHERE sp.stop_id = ts.stop_id);

  RETURN QUERY SELECT 'trips with fewer than 2 stops'::text, count(*), ''::text
    FROM ref.trips t WHERE t.source = p_source AND t.n_stops < 2;

  RETURN QUERY SELECT 'patterns without a shape'::text, count(*), 'informational: such patterns draw as straight lines'::text
    FROM ref.patterns p WHERE p.source = p_source
     AND NOT EXISTS (SELECT 1 FROM ref.pattern_shapes s WHERE s.pattern_id = p.pattern_id);

  RETURN QUERY SELECT 'service dates with no departures'::text, count(DISTINCT sd.service_date), ''::text
    FROM ref.service_days sd WHERE sd.source = p_source
     AND NOT EXISTS (SELECT 1 FROM ref.departures d WHERE d.source = p_source AND d.service_date = sd.service_date);

  RETURN QUERY SELECT 'ref.state matches the active feed pointer'::text,
    CASE WHEN (SELECT s.feed_version FROM ref.state s WHERE s.source = p_source)
              IS NOT DISTINCT FROM (SELECT f.feed_version FROM ops.feed f WHERE f.source = p_source) THEN 0 ELSE 1 END::bigint,
    ''::text;

  IF v_bbox IS NULL THEN
    RETURN QUERY SELECT 'stops inside the agency bbox'::text, 0::bigint, 'skipped: ops.agency.bbox is not set'::text;
  ELSE
    RETURN QUERY SELECT 'stops inside the agency bbox'::text, count(*), ''::text
      FROM ref.stop_points sp WHERE sp.source = p_source
       AND NOT (sp.stop_lat BETWEEN v_bbox[1] AND v_bbox[3] AND sp.stop_lon BETWEEN v_bbox[2] AND v_bbox[4]);
  END IF;
END $$;

CREATE FUNCTION ops.check_conformance_all()
RETURNS TABLE (source text, check_name text, bad_rows bigint, note text)
LANGUAGE sql STABLE AS $$
  SELECT a.source, c.check_name, c.bad_rows, c.note
    FROM ops.agency a CROSS JOIN LATERAL ops.check_conformance(a.source) c
   WHERE a.enabled
$$;

-- H. grants
DO $$
DECLARE r text; t text;
BEGIN
  FOREACH r IN ARRAY ARRAY['projectt_app','projectt_router','projectt_rt','projectt_worker'] LOOP
    CONTINUE WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r);
    FOREACH t IN ARRAY ARRAY['rt.detour_service','rt.replaced_pattern','rt.effective_route','rt.effective_stop',
                             'rt.effective_pattern','rt.effective_pattern_stop','rt.effective_pattern_shape',
                             'rt.active_segment_detour','rt.closed_stop_now'] LOOP
      EXECUTE format('GRANT SELECT ON %s TO %I', t, r);
    END LOOP;
  END LOOP;
  FOREACH r IN ARRAY ARRAY['projectt_rt','projectt_worker'] LOOP
    CONTINUE WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r);
    EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON rt.detour_service TO %I', r);
    EXECUTE format('GRANT USAGE ON SEQUENCE rt.detour_service_id_seq TO %I', r);
  END LOOP;
END $$;

INSERT INTO ops.schema_version (version, note) VALUES ('v6_detours', 'detour schedules, segment detours, effective views, activation guard, conformance checks')
ON CONFLICT DO NOTHING;

COMMIT;
