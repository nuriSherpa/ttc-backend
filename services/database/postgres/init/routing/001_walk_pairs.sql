-- ============================================================================
-- routing/001_walk_pairs.sql
-- Computed walk paths between transfer pairs. Populated by walk_router.py.
-- Consumed by RAPTOR as footpaths and by /transfers/stop API.
-- ============================================================================

BEGIN;

CREATE TABLE ref.walk_pairs (
    feed_version    text             NOT NULL,
    from_stop_id    text             NOT NULL,
    to_stop_id      text             NOT NULL,
    seconds         double precision NOT NULL CHECK (seconds > 0),
    distance_m      double precision NOT NULL CHECK (distance_m > 0),
    unreliable_pct  double precision NOT NULL DEFAULT 0
                    CHECK (unreliable_pct BETWEEN 0 AND 100),
    n_crossings     integer          NOT NULL DEFAULT 0 CHECK (n_crossings >= 0),
    n_turns         integer          NOT NULL DEFAULT 0 CHECK (n_turns >= 0),
    flags           text[]           NOT NULL DEFAULT '{}',
    router_version  text             NOT NULL,
    -- Endpoint coords at compute time. New feed = reuse if coords unchanged.
    from_lat        double precision NOT NULL,
    from_lon        double precision NOT NULL,
    to_lat          double precision NOT NULL,
    to_lon          double precision NOT NULL,
    computed_at     timestamptz      NOT NULL DEFAULT now(),
    PRIMARY KEY (feed_version, from_stop_id, to_stop_id),
    CHECK (from_stop_id <> to_stop_id)
);

CREATE INDEX walk_pairs_to_idx     ON ref.walk_pairs (feed_version, to_stop_id);
CREATE INDEX walk_pairs_router_idx ON ref.walk_pairs (feed_version, router_version);

COMMENT ON TABLE ref.walk_pairs IS
    'Computed walk paths between transfer candidate pairs. Both directions '
    'stored explicitly (walk is bidirectional, same time both ways). '
    'Populated by walk_router.py; read by RAPTOR and /transfers/stop.';

COMMENT ON COLUMN ref.walk_pairs.flags IS
    'far_snap, detour, mostly_unreliable, disconnected_fallback.';

COMMENT ON COLUMN ref.walk_pairs.router_version IS
    'BUILD_SIG from walk_router.py. Bump to force full recompute.';

COMMENT ON COLUMN ref.walk_pairs.from_lat IS
    'Cached coords. On feed rotation, if from/to coords unchanged, reuse '
    'the row without calling the walker again.';

COMMIT;