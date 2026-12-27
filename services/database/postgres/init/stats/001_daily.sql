-- ============================================================================
-- stats/001_daily.sql
-- Daily reliability snapshots. Feeds the rolling average.
-- ============================================================================

BEGIN;

-- Add rolling-average metadata to the existing table
ALTER TABLE stats.route_reliability
  ADD COLUMN IF NOT EXISTS window_days smallint,
  ADD COLUMN IF NOT EXISTS confidence  numeric(3,2),
  ADD COLUMN IF NOT EXISTS score       numeric(5,2);

-- One row per (route, direction, day_type, hour, date)
CREATE TABLE IF NOT EXISTS stats.route_reliability_daily (
  route_id        text     NOT NULL,
  direction_id    smallint NOT NULL,
  day_type        text     NOT NULL CHECK (day_type IN ('weekday','sat','sun')),
  hour_bucket     smallint NOT NULL CHECK (hour_bucket BETWEEN 0 AND 23),
  observed_date   date     NOT NULL,

  sample_count    integer  NOT NULL,
  on_time_pct     numeric(5,2),
  mean_delay_s    integer,
  p50_delay_s     integer,
  p90_delay_s     integer,

  computed_at     timestamptz NOT NULL DEFAULT now(),

  PRIMARY KEY (route_id, direction_id, day_type, hour_bucket, observed_date)
);

CREATE INDEX IF NOT EXISTS stats_reliability_daily_date_idx
  ON stats.route_reliability_daily (observed_date);

GRANT SELECT ON stats.route_reliability_daily TO projectt_app, projectt_worker;

INSERT INTO ops.schema_version (version, note)
VALUES ('041', 'daily reliability snapshot table')
ON CONFLICT DO NOTHING;

COMMIT;