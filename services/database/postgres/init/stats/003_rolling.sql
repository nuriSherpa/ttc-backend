-- ============================================================================
-- stats/003_rolling.sql
-- Rolling average of daily snapshots. Writes to stats.route_reliability.
-- Includes the composite score (0-100).
-- ============================================================================

BEGIN;

CREATE OR REPLACE FUNCTION stats.refresh_rolling_reliability(p_window_days int DEFAULT 90)
RETURNS integer LANGUAGE plpgsql AS $$
DECLARE
  v_count int;
BEGIN
  INSERT INTO stats.route_reliability (
    route_id, direction_id, day_type, hour_bucket,
    sample_count, window_days, confidence,
    on_time_pct, mean_delay_s, p50_delay_s, p90_delay_s,
    score, computed_at
  )
  WITH agg AS (
    SELECT
      route_id, direction_id, day_type, hour_bucket,
      sum(sample_count)::int AS total_samples,
      count(DISTINCT observed_date)::int AS n_days,
      round(sum(on_time_pct * sample_count) / sum(sample_count), 2) AS on_time,
      round(sum(mean_delay_s::numeric * sample_count) / sum(sample_count))::int AS mean_d,
      round(sum(p50_delay_s::numeric * sample_count) / sum(sample_count))::int AS p50_d,
      round(sum(p90_delay_s::numeric * sample_count) / sum(sample_count))::int AS p90_d
    FROM stats.route_reliability_daily
    WHERE observed_date >= ops.today() - p_window_days
    GROUP BY route_id, direction_id, day_type, hour_bucket
  ),
  scored AS (
    SELECT
      *,
      -- Composite score: on-time is 50%, p90 is 30%, mean is 20%
      round(
          0.50 * on_time
        + 0.30 * GREATEST(0, 100 - LEAST(100, p90_d::numeric / 6.0))
        + 0.20 * GREATEST(0, 100 - LEAST(100, mean_d::numeric / 4.0)),
        2
      ) AS score
    FROM agg
  )
  SELECT
    route_id, direction_id, day_type, hour_bucket,
    total_samples, n_days,
    round(LEAST(1.0, n_days::numeric / 30), 2),
    on_time, mean_d, p50_d, p90_d,
    score, now()
  FROM scored
  ON CONFLICT (route_id, direction_id, day_type, hour_bucket) DO UPDATE SET
    sample_count = EXCLUDED.sample_count,
    window_days  = EXCLUDED.window_days,
    confidence   = EXCLUDED.confidence,
    on_time_pct  = EXCLUDED.on_time_pct,
    mean_delay_s = EXCLUDED.mean_delay_s,
    p50_delay_s  = EXCLUDED.p50_delay_s,
    p90_delay_s  = EXCLUDED.p90_delay_s,
    score        = EXCLUDED.score,
    computed_at  = EXCLUDED.computed_at;

  GET DIAGNOSTICS v_count = ROW_COUNT;

  -- Drop rolling rows that no longer have any daily snapshots in the window
  DELETE FROM stats.route_reliability r
   WHERE NOT EXISTS (
     SELECT 1 FROM stats.route_reliability_daily d
      WHERE d.route_id = r.route_id
        AND d.direction_id = r.direction_id
        AND d.day_type = r.day_type
        AND d.hour_bucket = r.hour_bucket
        AND d.observed_date >= ops.today() - p_window_days
   );

  RETURN v_count;
END $$;

REVOKE ALL ON FUNCTION stats.refresh_rolling_reliability(int) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION stats.refresh_rolling_reliability(int) TO projectt_worker;

-- UI-friendly view: band and message derived from score
CREATE OR REPLACE VIEW stats.route_reliability_ui AS
SELECT
  route_id, direction_id, day_type, hour_bucket,
  score, sample_count, window_days, confidence,
  on_time_pct, p50_delay_s, p90_delay_s, mean_delay_s,
  CASE
    WHEN score >= 85 THEN 'excellent'
    WHEN score >= 70 THEN 'good'
    WHEN score >= 55 THEN 'fair'
    WHEN score >= 40 THEN 'poor'
    ELSE 'bad'
  END AS band,
  CASE
    WHEN score >= 85 THEN 'Usually on time'
    WHEN score >= 70 THEN 'Generally reliable'
    WHEN score >= 55 THEN 'Sometimes late'
    WHEN score >= 40 THEN 'Often late'
    ELSE 'Very unreliable'
  END AS message
FROM stats.route_reliability;

GRANT SELECT ON stats.route_reliability_ui TO projectt_app, projectt_worker;

INSERT INTO ops.schema_version (version, note)
VALUES ('043', 'rolling reliability + score')
ON CONFLICT DO NOTHING;

COMMIT;