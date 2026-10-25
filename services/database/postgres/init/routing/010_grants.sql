-- ============================================================================
-- routing/010_grants.sql
-- Mirror the walk/ pattern: ttc_app reads, ttc_rt reads, ttc_worker writes.
-- ============================================================================

BEGIN;

-- App reads (frontend "how far is the transfer?" UI)
GRANT SELECT ON ref.transfer_pairs TO ttc_app;
GRANT SELECT ON ref.walk_pairs     TO ttc_app;
GRANT SELECT ON ref.footpaths      TO ttc_app;

-- RAPTOR reads footpaths
GRANT SELECT ON ref.footpaths TO ttc_rt;

-- Walker owns the pipeline
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.transfer_pairs TO ttc_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.walk_pairs     TO ttc_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ops.walk_build     TO ttc_worker;

-- Realtime should NOT see transfer_pairs (internal), but harmless if it does
GRANT SELECT ON ref.transfer_pairs TO ttc_rt;


-- ttc_worker: pipeline owner
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.transfer_pairs TO ttc_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.walk_pairs     TO ttc_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ops.walk_build     TO ttc_worker;

-- ttc_worker: read-side
GRANT SELECT ON core.stops      TO ttc_worker;   -- ← new
GRANT SELECT ON ref.stop_points TO ttc_worker;   -- ← new
GRANT SELECT ON ref.footpaths   TO ttc_worker;   -- ← new
GRANT SELECT ON ops.feed        TO ttc_worker;   -- ← new

COMMIT;