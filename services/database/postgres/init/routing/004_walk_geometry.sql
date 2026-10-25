-- ============================================================================
-- routing/004_walk_geometry.sql
-- Adds geometry column to ref.walk_pairs for OSM path polylines.
-- Populated by walk_router.py. Consumed by /plan response (per-leg shape).
-- ============================================================================

BEGIN;

ALTER TABLE ref.walk_pairs ADD COLUMN geometry jsonb;

CREATE INDEX walk_pairs_geom_idx
    ON ref.walk_pairs (feed_version)
    WHERE geometry IS NOT NULL;

COMMENT ON COLUMN ref.walk_pairs.geometry IS
    'OSM path polyline: [[lat, lon], ...]. NULL for rows computed before '
    'geometry was added — re-run walk_router.py to populate.';

COMMIT;