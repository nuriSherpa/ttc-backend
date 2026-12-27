-- ============================================================================
-- routing/010_grants.sql
-- Mirror the walk/ pattern: projectt_app reads, projectt_rt reads, projectt_worker writes.
-- ============================================================================

BEGIN;

-- App reads (frontend "how far is the transfer?" UI)
GRANT SELECT ON ref.transfer_pairs TO projectt_app;
GRANT SELECT ON ref.walk_pairs     TO projectt_app;
GRANT SELECT ON ref.footpaths      TO projectt_app;

-- RAPTOR reads footpaths
GRANT SELECT ON ref.footpaths TO projectt_rt;

-- Walker owns the pipeline
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.transfer_pairs TO projectt_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.walk_pairs     TO projectt_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ops.walk_build     TO projectt_worker;

-- Realtime should NOT see transfer_pairs (internal), but harmless if it does
GRANT SELECT ON ref.transfer_pairs TO projectt_rt;


-- projectt_worker: pipeline owner
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.transfer_pairs TO projectt_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.walk_pairs     TO projectt_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ops.walk_build     TO projectt_worker;

-- projectt_worker: read-side
GRANT SELECT ON core.stops      TO projectt_worker;   -- ← new
GRANT SELECT ON ref.stop_points TO projectt_worker;   -- ← new
GRANT SELECT ON ref.footpaths   TO projectt_worker;   -- ← new
GRANT SELECT ON ops.feed        TO projectt_worker;   -- ← new

COMMIT;