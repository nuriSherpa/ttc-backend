-- ============================================================================
-- routing/005_pattern_shapes.sql
-- Transit shape polylines, one row per (feed_version, pattern_id).
-- Loaded by maintainer from GTFS shapes.txt. Consumed by /plan response
-- to draw the actual bus/subway route on the map.
-- ============================================================================

BEGIN;

CREATE TABLE ref.pattern_shapes (
    feed_version text  NOT NULL,
    pattern_id   text  NOT NULL,
    pts          jsonb NOT NULL,  -- [[lat, lon, dist_m], ...]
    PRIMARY KEY (feed_version, pattern_id)
);

CREATE INDEX pattern_shapes_feed_idx
    ON ref.pattern_shapes (feed_version);

COMMENT ON TABLE ref.pattern_shapes IS
    'Transit shape polylines per pattern. Populated from GTFS shapes.txt + '
    'trips.txt. One polyline per pattern (pick any trip using that pattern).';

COMMENT ON COLUMN ref.pattern_shapes.pts IS
    '[[lat, lon, dist_m], ...] where dist_m is cumulative along the shape. '
    'Used to slice shapes per transit leg (from_stop → to_stop).';

COMMIT;