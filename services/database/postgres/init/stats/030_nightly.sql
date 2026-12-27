-- ============================================================================
-- ops/030_nightly.sql
-- Nightly aggregation. Called by the maintainer at 03:00 local.
-- ============================================================================

BEGIN;

CREATE OR REPLACE FUNCTION ops.run_nightly()
RETURNS jsonb LANGUAGE plpgsql AS $$
DECLARE
  v_yesterday date := ops.today() - 1;
  v_snap      int := 0;
  v_roll      int := 0;
  v_purged    int := 0;
  v_deleted   int := 0;
BEGIN
  -- 1. Snapshot yesterday's reliability per route/hour
  v_snap := stats.snapshot_daily_reliability(v_yesterday);

  -- 2. Recompute the rolling average from all daily snapshots in the window
  v_roll := stats.refresh_rolling_reliability(90);

  -- 3. Purge daily snapshots older than 90 days
  DELETE FROM stats.route_reliability_daily
   WHERE observed_date < ops.today() - 90;
  GET DIAGNOSTICS v_purged = ROW_COUNT;

  -- 4. Purge delay observations older than 24 months
  DELETE FROM data.delay_observation
   WHERE observed_date < ops.today() - 730;
  GET DIAGNOSTICS v_deleted = ROW_COUNT;

  RETURN jsonb_build_object(
    'snapshot_date',        v_yesterday,
    'daily_rows_written',   v_snap,
    'rolling_rows_updated', v_roll,
    'daily_rows_purged',    v_purged,
    'observations_purged',  v_deleted,
    'completed_at',         now()
  );
END $$;

REVOKE ALL ON FUNCTION ops.run_nightly() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION ops.run_nightly() TO projectt_worker;

INSERT INTO ops.schema_version (version, note)
VALUES ('044', 'ops.run_nightly orchestrator')
ON CONFLICT DO NOTHING;

COMMIT;