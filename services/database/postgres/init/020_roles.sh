#!/bin/bash
: "${APP_DB_PASSWORD:?}" "${RT_DB_PASSWORD:?}" "${WORKER_DB_PASSWORD:?}"

psql -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" \
     -v app_pw="$APP_DB_PASSWORD" \
     -v rt_pw="$RT_DB_PASSWORD" \
     -v worker_pw="$WORKER_DB_PASSWORD" <<'SQL'
CREATE ROLE projectt_app    LOGIN PASSWORD :'app_pw';
CREATE ROLE projectt_rt     LOGIN PASSWORD :'rt_pw';
CREATE ROLE projectt_worker LOGIN PASSWORD :'worker_pw';

-- projectt_app / projectt_rt: unchanged from before.
GRANT USAGE ON SCHEMA ops, ref, cur, rt TO projectt_app, projectt_rt;
GRANT SELECT ON ops.feed TO projectt_app, projectt_rt;

GRANT SELECT ON ALL TABLES IN SCHEMA ref, cur, rt TO projectt_app;

GRANT SELECT ON ALL TABLES IN SCHEMA ref TO projectt_rt;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA rt TO projectt_rt;
GRANT USAGE ON ALL SEQUENCES IN SCHEMA rt TO projectt_rt;

ALTER DEFAULT PRIVILEGES IN SCHEMA rt GRANT SELECT ON TABLES TO projectt_app;
ALTER DEFAULT PRIVILEGES IN SCHEMA rt
    GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO projectt_rt;
ALTER DEFAULT PRIVILEGES IN SCHEMA rt GRANT USAGE ON SEQUENCES TO projectt_rt;

-- projectt_worker: minimal, schema-level only.
-- Table-level grants live in init/routing/010_grants.sql + init/walk/000_walk_observation.sql,
-- which run after this script and grant only what the walker needs.
GRANT USAGE ON SCHEMA ops, ref, cur TO projectt_worker;
GRANT SELECT ON ops.feed TO projectt_worker;
SQL