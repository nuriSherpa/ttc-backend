-- ============================================================================
-- routing/002_footpaths_view.sql
-- Semantic alias for RAPTOR. Same columns walk_pairs already has, but named
-- a/b so consumers don't have to think about direction.
-- ============================================================================

BEGIN;

CREATE OR REPLACE VIEW ref.footpaths AS
SELECT
    feed_version,
    from_stop_id AS a,
    to_stop_id   AS b,
    seconds,
    unreliable_pct
FROM ref.walk_pairs;

COMMENT ON VIEW ref.footpaths IS
    'RAPTOR footpaths. Filter by feed_version = ops.active_version().';

COMMIT;