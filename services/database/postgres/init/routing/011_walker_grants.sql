-- ============================================================================
-- routing/011_walker_grants.sql
--
-- Complete grant set for projectt_worker. 010_grants.sql covered the write
-- targets but missed three things walk_build.py actually needs:
--
--   USAGE ON SCHEMA core  — required to even reference core.stops
--   SELECT ON core.stops  — joined for stop coords (ALL stops, including
--                           location_type=1 stations; ref.stop_points
--                           excludes stations and silently dropped every
--                           hub-to-stop pair — 2,238 pairs on the first
--                           feed we tested)
--   SELECT ON ref.footpaths, ops.feed — read-side tables for verification
--
-- Idempotent. Safe to re-run.
-- ============================================================================

BEGIN;

-- Schema usage (belt + braces — 020_roles.sh already grants ops/ref/cur)
GRANT USAGE ON SCHEMA ops, ref, cur TO projectt_worker;
GRANT USAGE ON SCHEMA core TO projectt_worker;

-- Read targets
GRANT SELECT ON core.stops       TO projectt_worker;
GRANT SELECT ON ref.stop_points  TO projectt_worker;
GRANT SELECT ON ref.footpaths    TO projectt_worker;
GRANT SELECT ON ops.feed         TO projectt_worker;

-- Write targets (already in 010, repeated for standalone clarity)
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.transfer_pairs TO projectt_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.walk_pairs     TO projectt_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ops.walk_build     TO projectt_worker;

COMMIT;