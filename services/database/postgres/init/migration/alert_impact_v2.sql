-- alert_impact_v3.sql — normalized routing impacts derived from rt.alert.
-- Raw tables (rt.alert, rt.alert_informed_entity, rt.alert_active_period) are unchanged
-- and remain the source of truth. Everything below is derived and re-creatable.
--
-- One alert -> 0..n impacts. An impact is one concrete effect on routing.

-- v2 was never deployed; recreate cleanly.
DROP TABLE IF EXISTS rt.detour, rt.alert_impact_stop, rt.alert_impact CASCADE;

CREATE TABLE rt.alert_impact (
  impact_id          bigserial PRIMARY KEY,
  impact_key         text NOT NULL,              -- stable id of this impact within its alert
  alert_id           text NOT NULL REFERENCES rt.alert(alert_id) ON DELETE CASCADE,
  source             text NOT NULL,              -- ttc | go | yrt | miway

  impact_type        text NOT NULL CHECK (impact_type IN (
    'stop_closed',      -- stop out of service (platform, temporary closure)
    'stop_moved',       -- stop relocated; replacement given
    'segment_closed',   -- rail/bus section closed between two points
    'route_suspended',  -- whole route/line down
    'detour',           -- route leaves its path and rejoins; stops skipped
    'route_change',     -- long-running re-routing (e.g. TTC 88, Ontario Line)
    'facility_out',     -- elevator / escalator out of service
    'delay',            -- delays on a route or section
    'schedule_change',  -- timing change, no spatial effect
    'info')),           -- everything else (parking, station access, ...)

  -- What the router should do with it.
  routing_action     text NOT NULL CHECK (routing_action IN
    ('block','reroute','avoid','warn','none')),
  accessibility_only boolean NOT NULL DEFAULT false,   -- only matters in wheelchair mode
  scope              text NOT NULL CHECK (scope IN ('route','stop','station','segment','network')),

  -- Who/where. route_key is stable across static-GTFS releases (GO route ids
  -- carry a release prefix, e.g. 11260127-LW -> go:LW); route_id keeps the raw id.
  route_id           text,
  route_key          text,
  direction          text CHECK (direction IN ('N','S','E','W','both')),  -- parsed from text

  facility_type      text CHECK (facility_type IN ('elevator','escalator')),
  delay_s            integer,                    -- only when the text states minutes

  -- When. Real periods win; end_is_real=false means a placeholder end
  -- (open-ended, GO's synthetic end, year-2027 filler).
  valid_from         timestamptz,
  valid_to           timestamptz,
  end_is_real        boolean NOT NULL DEFAULT true,
  daily_window       text,                       -- "23:59-06:00", Toronto time, may wrap midnight

  -- Provenance and trust.
  effect_raw         smallint,                   -- GTFS-RT effect as sent (not trusted for GO/MiWay)
  parse_status       text NOT NULL CHECK (parse_status IN
    ('structured',      -- from feed fields only
     'parsed',          -- text parsed, all needed parts found
     'partial',         -- text parsed, some parts missing -> warn only
     'unparsed')),      -- nothing understood -> warn only
  confidence         real NOT NULL DEFAULT 0.5,
  parser_version     text NOT NULL,

  -- Presentation.
  lang               text NOT NULL DEFAULT 'en',
  text_en            text,                       -- cleaned (markup stripped, whitespace fixed)
  source_url         text,
  detail             jsonb NOT NULL DEFAULT '{}'::jsonb,   -- via streets, raw fragments, notes

  updated_at         timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX alert_impact_uq ON rt.alert_impact (alert_id, impact_key);
CREATE INDEX alert_impact_route_idx ON rt.alert_impact (route_key);
CREATE INDEX alert_impact_active_idx ON rt.alert_impact (valid_from, valid_to);

-- Stops an impact refers to, with how each reference was resolved.
CREATE TABLE rt.alert_impact_stop (
  impact_id   bigint NOT NULL REFERENCES rt.alert_impact ON DELETE CASCADE,
  stop_id     text,                              -- NULL while unresolved
  role        text NOT NULL CHECK (role IN (
    'affected',        -- stop named by the feed entity (meaning set by impact_type)
    'closed','skipped','replacement',
    'segment_from','segment_to','leave','rejoin','facility')),
  seq         smallint NOT NULL DEFAULT 0,
  resolution  text NOT NULL CHECK (resolution IN
    ('feed_entity',    -- stop id came from informed_entity
     'stop_code',      -- matched by stop number in text (YRT "Stop 4723")
     'name',           -- matched by street/stop name (GO) -- check confidence
     'unresolved')),
  confidence  real NOT NULL DEFAULT 1.0,
  raw_text    text,                              -- the words the stop was parsed from
  PRIMARY KEY (impact_id, role, seq)
);
CREATE INDEX alert_impact_stop_idx ON rt.alert_impact_stop (stop_id);

-- Owned by the future detour service. One row per detour impact.
CREATE TABLE rt.detour (
  detour_id         bigserial PRIMARY KEY,
  impact_id         bigint NOT NULL UNIQUE REFERENCES rt.alert_impact ON DELETE CASCADE,
  route_key         text NOT NULL,
  direction         text,
  status            text NOT NULL DEFAULT 'pending' CHECK (status IN
    ('pending','resolved','needs_review','failed','expired')),
  leave_stop_id     text,
  rejoin_stop_id    text,
  skipped_stop_ids  text[] NOT NULL DEFAULT '{}',
  temp_stop_ids     text[] NOT NULL DEFAULT '{}',   -- ordered stops of the temporary pattern
  temp_shape        jsonb,                          -- [[lat,lon],...]
  verified_at       timestamptz,
  verified_by       text,                           -- 'auto' | 'trip_updates' | 'manual'
  valid_from        timestamptz,
  valid_to          timestamptz
);