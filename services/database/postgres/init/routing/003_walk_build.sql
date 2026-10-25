-- ============================================================================
-- routing/003_walk_build.sql
-- Build queue. Maintainer inserts 'pending'; walker processes; activation
-- waits for 'ok'.
-- ============================================================================

BEGIN;

CREATE TABLE ops.walk_build (
    feed_version   text         PRIMARY KEY,
    status         text         NOT NULL DEFAULT 'pending'
                   CHECK (status IN ('pending', 'running', 'ok', 'failed')),
    requested_at   timestamptz  NOT NULL DEFAULT now(),
    started_at     timestamptz,
    finished_at    timestamptz,
    n_pairs        integer,
    n_computed     integer,
    error          text,
    router_version text,
    CHECK (status = 'failed' OR error IS NULL)
);

CREATE INDEX walk_build_pending_idx
    ON ops.walk_build (requested_at) WHERE status = 'pending';

COMMENT ON TABLE ops.walk_build IS
    'Walk precompute queue. Maintainer inserts pending after loading a feed; '
    'walker polls, updates status, writes ref.walk_pairs. '
    'ops.activate_feed waits for status = ok.';

COMMENT ON COLUMN ops.walk_build.n_pairs IS
    'Total candidate pairs for this feed (ref.transfer_pairs count).';

COMMENT ON COLUMN ops.walk_build.n_computed IS
    'Pairs actually computed (excludes reused from previous feed).';

COMMIT;