-- ============================================================================
-- routing/006_router_permissions.sql
-- Grant necessary read permissions to the router user (projectt_router).
--
-- This is idempotent. It grants access to all existing tables/views/functions
-- across the schemas the router reads from, AND sets default privileges so
-- future tables created by projectt_admin or projectt_worker are automatically readable
-- by projectt_router.
--
-- Run after any new table creation if the default privileges weren't applied.
-- ============================================================================

BEGIN;

-- 1. Ensure the router role exists (no-op if already created by postgres init)
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = 'projectt_router') THEN
        CREATE ROLE projectt_router LOGIN;
    END IF;
END
$$;

-- 2. Grant USAGE on all schemas the router needs to see
GRANT USAGE ON SCHEMA cur, core, ops, ref, rt, stats TO projectt_router;

-- 3. Grant SELECT on all existing tables and views
GRANT SELECT ON ALL TABLES IN SCHEMA cur, core, ops, ref, rt, stats TO projectt_router;

-- 4. Grant EXECUTE on all functions (router calls ops.active_version(), ops.today(), etc.)
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA ops, ref, core TO projectt_router;

-- 5. Set DEFAULT PRIVILEGES for tables/functions created in the future
--    by the two roles that own schema objects (projectt_admin and projectt_worker).
--    This prevents the "permission denied" errors we hit with walk_pairs,
--    pattern_shapes, and cur.pattern_shapes.

-- 5a. Objects created by projectt_admin (maintainer / migrations)
ALTER DEFAULT PRIVILEGES FOR ROLE projectt_admin IN SCHEMA cur, core, ops, ref, rt, stats
    GRANT SELECT ON TABLES TO projectt_router;
ALTER DEFAULT PRIVILEGES FOR ROLE projectt_admin IN SCHEMA ops, ref, core
    GRANT EXECUTE ON FUNCTIONS TO projectt_router;

-- 5b. Objects created by projectt_worker (walker, writes ref.walk_pairs, ref.pattern_shapes, etc.)
ALTER DEFAULT PRIVILEGES FOR ROLE projectt_worker IN SCHEMA ref, core, ops
    GRANT SELECT ON TABLES TO projectt_router;
ALTER DEFAULT PRIVILEGES FOR ROLE projectt_worker IN SCHEMA ops, ref, core
    GRANT EXECUTE ON FUNCTIONS TO projectt_router;

-- 5c. Ensure projectt_app (frontend/consumer) gets read access to new tables too
ALTER DEFAULT PRIVILEGES FOR ROLE projectt_admin IN SCHEMA cur, ref
    GRANT SELECT ON TABLES TO projectt_app;
ALTER DEFAULT PRIVILEGES FOR ROLE projectt_worker IN SCHEMA ref
    GRANT SELECT ON TABLES TO projectt_app;

-- 6. Explicitly grant read to projectt_app on the tables we created this session
GRANT SELECT ON ALL TABLES IN SCHEMA ref, cur, core, ops TO projectt_app;

-- 7. Ensure projectt_worker can write to walker-owned tables (if it doesn't own them)
--    (If it already owns them, this is a no-op.)
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.walk_pairs TO projectt_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.pattern_shapes TO projectt_worker;

COMMIT;