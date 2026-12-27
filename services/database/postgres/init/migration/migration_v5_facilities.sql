-- migration_v5_facilities.sql: equipment registry + outage status, tied to pathways for routing
BEGIN;

CREATE TABLE rt.facility (
  facility_id         text PRIMARY KEY,                 -- ops.ns_with(prefix, source_facility_id)
  source              text NOT NULL REFERENCES ops.agency(source),
  source_facility_id  text NOT NULL,
  kind                text NOT NULL CHECK (kind IN ('elevator','escalator','moving_walkway','stairs','ramp','entrance','other')),
  station_id          text,                             -- namespaced parent station (ref.station_nodes.stop_id)
  stop_id             text,                             -- namespaced stop it serves, when known
  pathway_id          text,                             -- namespaced ref.pathway_edges.pathway_id; NULL = not mapped yet
  name                text,
  description         text,
  level_from          text,
  level_to            text,
  lat                 double precision,
  lon                 double precision,
  created_at          timestamptz NOT NULL DEFAULT now(),
  UNIQUE (source, source_facility_id)
);
CREATE INDEX rt_facility_station_idx ON rt.facility (station_id);
CREATE INDEX rt_facility_pathway_idx ON rt.facility (pathway_id) WHERE pathway_id IS NOT NULL;

CREATE TABLE rt.facility_status (
  facility_id      text PRIMARY KEY REFERENCES rt.facility(facility_id) ON DELETE CASCADE,
  status           text NOT NULL CHECK (status IN ('operational','out_of_service','limited','unknown')),
  alert_id         text REFERENCES rt.alert(alert_id) ON DELETE SET NULL,
  since            timestamptz,
  expected_return  timestamptz,
  updated_at       timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX rt_facility_status_idx ON rt.facility_status (status) WHERE status <> 'operational';

CREATE TABLE rt.facility_status_history (
  id           bigserial PRIMARY KEY,
  facility_id  text NOT NULL REFERENCES rt.facility(facility_id) ON DELETE CASCADE,
  status       text NOT NULL,
  alert_id     text,
  started_at   timestamptz NOT NULL,
  ended_at     timestamptz
);
CREATE INDEX rt_facility_history_idx ON rt.facility_status_history (facility_id, started_at DESC);

-- one row per broken or limited piece of equipment
CREATE VIEW rt.facility_outage AS
  SELECT f.facility_id, f.source, f.kind, f.station_id, f.stop_id, f.pathway_id, f.name,
         s.status, s.alert_id, s.since, s.expected_return
    FROM rt.facility f JOIN rt.facility_status s USING (facility_id)
   WHERE s.status IN ('out_of_service','limited');

-- the set routing should treat as blocked (an elevator is the only route for wheelchair users)
CREATE VIEW rt.blocked_pathway AS
  SELECT DISTINCT pathway_id FROM rt.facility_outage
   WHERE pathway_id IS NOT NULL AND status = 'out_of_service';

-- classifier: effect first, then shuttle, then English and French equipment words
CREATE OR REPLACE FUNCTION rt.classify_alert(p_effect smallint, p_header text, p_description text) RETURNS text
LANGUAGE sql IMMUTABLE AS $$
  SELECT CASE
    WHEN p_effect = 11 THEN 'facility_outage'
    WHEN coalesce(p_header,'') || ' ' || coalesce(p_description,'') ~* '\m(shuttle|navette)' THEN 'shuttle'
    WHEN coalesce(p_header,'') || ' ' || coalesce(p_description,'') ~* '\m(elevator|escalator|ascenseur|escalier m[ée]canique)' THEN 'facility_outage'
    WHEN p_effect = 4        THEN 'detour'
    WHEN p_effect IN (1, 2)  THEN 'disruption'
    WHEN p_effect = 3        THEN 'delay'
    WHEN p_effect IN (5,6,9) THEN 'service_change'
    ELSE 'info'
  END $$;

DO $$
DECLARE r text; t text;
BEGIN
  FOREACH r IN ARRAY ARRAY['projectt_app','projectt_router','projectt_rt','projectt_worker'] LOOP
    CONTINUE WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r);
    FOREACH t IN ARRAY ARRAY['rt.facility','rt.facility_status','rt.facility_outage','rt.blocked_pathway'] LOOP
      EXECUTE format('GRANT SELECT ON %s TO %I', t, r);
    END LOOP;
  END LOOP;
  FOREACH r IN ARRAY ARRAY['projectt_rt','projectt_worker'] LOOP
    CONTINUE WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r);
    EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON rt.facility, rt.facility_status, rt.facility_status_history TO %I', r);
    EXECUTE format('GRANT USAGE ON SEQUENCE rt.facility_status_history_id_seq TO %I', r);
  END LOOP;
END $$;

INSERT INTO ops.schema_version (version, note) VALUES ('v5_facilities', 'equipment registry, outage status, blocked pathways')
ON CONFLICT DO NOTHING;

COMMIT;
