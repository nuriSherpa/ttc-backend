-- ============================================================================
-- routing/000_transfer_pairs.sql
-- Candidate transfer pairs from plot_simplified.py.
-- Populated per feed. Input to the walk path compute stage.
-- ============================================================================

BEGIN;

CREATE TABLE ref.transfer_pairs (
    feed_version  text             NOT NULL,
    from_stop_id  text             NOT NULL,
    to_stop_id    text             NOT NULL,
    straight_m    double precision NOT NULL CHECK (straight_m >= 0),
    source        text             NOT NULL,
    created_at    timestamptz      NOT NULL DEFAULT now(),
    PRIMARY KEY (feed_version, from_stop_id, to_stop_id),
    CHECK (from_stop_id <> to_stop_id),
    CHECK (source IN ('hub_cluster', 'route_cross'))
);

CREATE INDEX transfer_pairs_to_idx
    ON ref.transfer_pairs (feed_version, to_stop_id);

COMMENT ON TABLE ref.transfer_pairs IS
    'Candidate stop-to-stop transfers from plot_simplified.py. One row per '
    'unordered pair per feed. Input to the walk path compute stage.';

COMMENT ON COLUMN ref.transfer_pairs.straight_m IS
    'Haversine between stop coords. Diagnostics only; never used as walk time.';

COMMENT ON COLUMN ref.transfer_pairs.source IS
    'hub_cluster = linked by station hub; route_cross = route shapes intersect.';

COMMIT;