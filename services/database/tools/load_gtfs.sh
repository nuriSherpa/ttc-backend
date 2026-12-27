#!/usr/bin/env bash
# ============================================================================
#  load_gtfs.sh — load ONE agency's GTFS folder into core.*, rebuild ref.*
#
#  Usage:   ./load_gtfs.sh <source> <gtfs_dir> [feed_version]
#  Env:     DATABASE_URL      libpq DSN (default: "dbname=projectt")
#           SKIP_ACTIVATE     1 = load core.* + ops.units only, no ref.rebuild,
#                             no ops.feed flip. Caller (maintainer) runs
#                             ops.activate_feed() explicitly after walk compute.
#           HORIZON_DAYS      default 14, passed to ref.rebuild
#
#  Prerequisites:
#    * Migration v3 has been applied (ops.load_staged 4-arg, ops.ns, ops.feed_window).
#    * The source is registered in ops.agency.
#
#  Steps:
#    1. Register the feed_version (status=fetched) in ops.feed_version.
#    2. Create a per-run staging schema (stg_<run_id>) so concurrent loads
#       for different sources never collide.
#    3. COPY each .txt into stg_<run_id>.<table>.
#    4. In one transaction: DELETE this feed_version from core.*, then INSERT
#       typed rows via ops.load_staged(..., stg_<run_id>).
#    5. ops.detect_units(feed).
#    6. ops.activate_feed(source, feed, horizon) — OR defer to maintainer
#       when SKIP_ACTIVATE=1.
#    7. Bookkeeping: mark run ok, gc old feeds, ops.maintain().
#       (gc + maintain skipped when SKIP_ACTIVATE=1.)
#    8. Drop stg_<run_id>.
#
#  Idempotent: re-running the same (source, feed_version) deletes and reloads
#  core.* rows for that feed_version, then re-activates.
# ============================================================================
set -euo pipefail

SOURCE="${1:?Usage: $0 <source> <gtfs_dir> [feed_version]}"
DIR="${2:?Usage: $0 <source> <gtfs_dir> [feed_version]}"
FEED="${3:-${SOURCE}-$(date +%Y%m%d)}"
DSN="${DATABASE_URL:-dbname=projectt}"
DIR="$(cd "$DIR" && pwd)"
SKIP_ACTIVATE="${SKIP_ACTIVATE:-0}"
HORIZON="${HORIZON_DAYS:-14}"

psql_() { psql "$DSN" -X -q -v ON_ERROR_STOP=1 "$@"; }

# --- Validate source is registered -----------------------------------------
if [[ ! "$SOURCE" =~ ^[a-z][a-z0-9_]*$ ]]; then
  echo "invalid source: '$SOURCE' (must match ^[a-z][a-z0-9_]*\$)" >&2; exit 1
fi
if [[ "$(psql_ -At -v s="$SOURCE" <<'SQL'
SELECT count(*) FROM ops.agency WHERE source = :'s';
SQL
)" != "1" ]]; then
  echo "source '$SOURCE' is not registered in ops.agency." >&2
  echo "Register it first: INSERT INTO ops.agency (source, name, id_prefix, timezone, resolver) VALUES (...);" >&2
  exit 1
fi

# --- Validate required GTFS files ------------------------------------------
for f in agency stops routes trips stop_times; do
  [[ -f "$DIR/$f.txt" ]] || { echo "missing required file: $DIR/$f.txt" >&2; exit 1; }
done
[[ -f "$DIR/calendar.txt" || -f "$DIR/calendar_dates.txt" ]] \
  || { echo "need calendar.txt or calendar_dates.txt" >&2; exit 1; }

echo "==> source:        $SOURCE"
echo "==> feed_version:  $FEED"
echo "==> source dir:    $DIR"
echo "==> skip_activate: $SKIP_ACTIVATE"

# --- Register feed_version --------------------------------------------------
# sha256 of the concatenation of per-file sha256s — stable content hash.
SHA256=$(find "$DIR" -maxdepth 1 -type f -name '*.txt' -print0 \
         | sort -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)
echo "==> sha256:        $SHA256"

psql_ -v feed="$FEED" -v source="$SOURCE" -v sha="$SHA256" <<'SQL'
INSERT INTO ops.feed_version (feed_version, source, sha256, status)
VALUES (:'feed', :'source', :'sha', 'fetched')
ON CONFLICT (feed_version) DO NOTHING;
SQL

# --- ops.run row (gives us the per-run staging schema name) -----------------
RUN_ID=$(psql_ -At -v source="$SOURCE" -v feed="$FEED" <<'SQL'
INSERT INTO ops.run (source, feed_version) VALUES (:'source', :'feed') RETURNING id;
SQL
)
STG="stg_${RUN_ID}"
echo "==> run_id:        $RUN_ID (staging: $STG)"

mark_failed() {
  psql "$DSN" -X -q -v run_id="$RUN_ID" >/dev/null 2>&1 <<'SQL' || true
UPDATE ops.run SET status = 'failed', finished_at = now(),
       error = 'load_gtfs.sh failed (see terminal output)' WHERE id = :'run_id';
SQL
}
trap mark_failed ERR

# --- Stage every file as text into the per-run schema ----------------------
psql_ -c "CREATE SCHEMA $STG"

stage() {
  local t="$1" f="$DIR/$1.txt" hdr cols
  if [[ ! -f "$f" ]]; then
    psql_ -c "DROP TABLE IF EXISTS $STG.$t; CREATE UNLOGGED TABLE $STG.$t ()"
    echo "    $t: (absent, skipped)"
    return
  fi
  hdr=$(head -n1 "$f" | tr -d '\r' | LC_ALL=C sed $'s/^\xef\xbb\xbf//' | tr 'A-Z' 'a-z' | tr -d '[:space:]\042')
  cols=$(printf '%s' "$hdr" | sed 's/,/ text, /g; s/$/ text/')
  psql_ -c "DROP TABLE IF EXISTS $STG.$t; CREATE UNLOGGED TABLE $STG.$t ($cols)"
  psql_ -c "\\copy $STG.$t FROM '$f' WITH (FORMAT csv, HEADER true)"
  echo "    $t: $(psql_ -At -c "SELECT count(*) FROM $STG.$t") rows staged"
}

echo "==> staging"
for t in agency stops routes trips stop_times shapes calendar calendar_dates \
         levels pathways transfers frequencies feed_info; do
  stage "$t"
done

psql_ -v stg="$STG" <<'SQL'
ALTER TABLE :"stg".agency ADD COLUMN IF NOT EXISTS agency_id text;
UPDATE :"stg".agency SET agency_id = COALESCE(NULLIF(btrim(agency_id), ''), 'default');
ALTER TABLE :"stg".feed_info ADD COLUMN IF NOT EXISTS feed_publisher_name text,
                                 ADD COLUMN IF NOT EXISTS feed_publisher_url  text,
                                 ADD COLUMN IF NOT EXISTS feed_lang           text,
                                 ADD COLUMN IF NOT EXISTS feed_start_date     text,
                                 ADD COLUMN IF NOT EXISTS feed_end_date       text;
SQL

# --- Load into core.* (one transaction) ------------------------------------
echo "==> loading core.* (single transaction)"
psql_ -v feed="$FEED" -v stg="$STG" <<'SQL'
BEGIN;

DELETE FROM core.feed_info      WHERE feed_version = :'feed';
DELETE FROM core.agency         WHERE feed_version = :'feed';
DELETE FROM core.stops          WHERE feed_version = :'feed';
DELETE FROM core.routes         WHERE feed_version = :'feed';
DELETE FROM core.trips          WHERE feed_version = :'feed';
DELETE FROM core.stop_times     WHERE feed_version = :'feed';
DELETE FROM core.shapes         WHERE feed_version = :'feed';
DELETE FROM core.calendar       WHERE feed_version = :'feed';
DELETE FROM core.calendar_dates WHERE feed_version = :'feed';
DELETE FROM core.levels         WHERE feed_version = :'feed';
DELETE FROM core.pathways       WHERE feed_version = :'feed';
DELETE FROM core.transfers      WHERE feed_version = :'feed';
DELETE FROM core.frequencies    WHERE feed_version = :'feed';

SELECT 'agency'         AS tbl, ops.load_staged('agency', :'feed',
  '{"name":"agency_name","url":"agency_url","timezone":"agency_timezone","lang":"agency_lang","phone":"agency_phone","email":"agency_email","fare_url":"agency_fare_url"}', :'stg') AS rows
UNION ALL SELECT 'stops',          ops.load_staged('stops',          :'feed', '{}', :'stg')
UNION ALL SELECT 'routes',         ops.load_staged('routes',         :'feed', '{}', :'stg')
UNION ALL SELECT 'trips',          ops.load_staged('trips',          :'feed', '{}', :'stg')
UNION ALL SELECT 'stop_times',     ops.load_staged('stop_times',     :'feed', '{}', :'stg')
UNION ALL SELECT 'shapes',         ops.load_staged('shapes',         :'feed', '{}', :'stg')
UNION ALL SELECT 'calendar',       ops.load_staged('calendar',       :'feed', '{}', :'stg')
UNION ALL SELECT 'calendar_dates', ops.load_staged('calendar_dates', :'feed', '{"service_date":"date"}', :'stg')
UNION ALL SELECT 'levels',         ops.load_staged('levels',         :'feed', '{}', :'stg')
UNION ALL SELECT 'pathways',       ops.load_staged('pathways',       :'feed', '{}', :'stg')
UNION ALL SELECT 'transfers',      ops.load_staged('transfers',      :'feed', '{}', :'stg')
UNION ALL SELECT 'frequencies',    ops.load_staged('frequencies',    :'feed', '{}', :'stg');

-- feed_info: use the file when it has dates, otherwise derive from calendar.
INSERT INTO core.feed_info (feed_version, publisher_name, publisher_url, lang, start_date, end_date)
SELECT :'feed',
       (SELECT NULLIF(btrim(feed_publisher_name), '') FROM :"stg".feed_info LIMIT 1)
         , NULL, NULL,
       COALESCE((SELECT NULLIF(btrim(feed_start_date), '')::date FROM :"stg".feed_info LIMIT 1), d.s),
       COALESCE((SELECT NULLIF(btrim(feed_end_date),   '')::date FROM :"stg".feed_info LIMIT 1), d.e)
FROM (SELECT min(x) AS s, max(y) AS e FROM (
        SELECT start_date AS x, end_date AS y FROM core.calendar WHERE feed_version = :'feed'
        UNION ALL
        SELECT service_date, service_date FROM core.calendar_dates WHERE feed_version = :'feed'
      ) q) d;

COMMIT;
SQL

# The feed_info insert above references a placeholder name — fix it now
# (kept in a separate small statement so the big block above stays readable).
psql_ -v feed="$FEED" -v stg="$STG" <<'SQL'
UPDATE core.feed_info fi
   SET publisher_name = (SELECT NULLIF(btrim(feed_publisher_name), '') FROM :"stg".feed_info LIMIT 1),
       publisher_url  = (SELECT NULLIF(btrim(feed_publisher_url),  '') FROM :"stg".feed_info LIMIT 1),
       lang           = (SELECT NULLIF(btrim(feed_lang),           '') FROM :"stg".feed_info LIMIT 1)
 WHERE fi.feed_version = :'feed';
SQL

# --- Units -----------------------------------------------------------------
echo "==> detecting units"
psql_ -v feed="$FEED" <<'SQL'
SELECT ops.detect_units(:'feed');
SQL

# --- Mark feed loaded ------------------------------------------------------
psql_ -v feed="$FEED" <<'SQL'
UPDATE ops.feed_version SET status = 'loaded', loaded_at = now()
 WHERE feed_version = :'feed';
SQL

# --- Activate (or defer) --------------------------------------------------
if [[ "$SKIP_ACTIVATE" == "1" ]]; then
  echo "==> SKIP_ACTIVATE=1: core.* loaded, activation deferred to maintainer"
else
  echo "==> activating $SOURCE ($FEED) — rebuilding ref.* for THIS source only"
  psql_ -v source="$SOURCE" -v feed="$FEED" -v horizon="$HORIZON" <<'SQL'
\timing on
SET work_mem = '256MB';
SET maintenance_work_mem = '1GB';
SELECT ops.activate_feed(:'source', :'feed', :'horizon'::int);
SQL
fi

# --- Bookkeeping ----------------------------------------------------------
if [[ "$SKIP_ACTIVATE" == "1" ]]; then
  psql_ -v feed="$FEED" -v run_id="$RUN_ID" <<'SQL'
UPDATE ops.run SET status='ok', finished_at=now(),
  rows = jsonb_build_object(
    'stops',      (SELECT count(*) FROM core.stops      WHERE feed_version = :'feed'),
    'trips',      (SELECT count(*) FROM core.trips      WHERE feed_version = :'feed'),
    'stop_times', (SELECT count(*) FROM core.stop_times WHERE feed_version = :'feed'),
    'departures', 0)
WHERE id = :'run_id';
SQL
else
  psql_ -v source="$SOURCE" -v feed="$FEED" -v run_id="$RUN_ID" <<'SQL'
UPDATE ops.run SET status='ok', finished_at=now(),
  rows = jsonb_build_object(
    'stops',      (SELECT count(*) FROM core.stops      WHERE feed_version = :'feed'),
    'trips',      (SELECT count(*) FROM core.trips      WHERE feed_version = :'feed'),
    'stop_times', (SELECT count(*) FROM core.stop_times WHERE feed_version = :'feed'),
    'departures', (SELECT count(*) FROM ref.departures WHERE source = :'source'))
WHERE id = :'run_id';
SELECT ops.gc_old_feeds(:'source', 2) AS core_rows_gced;
SELECT jsonb_pretty(ops.maintain())   AS maintain;
SQL
fi

# --- Drop staging ---------------------------------------------------------
psql_ -c "DROP SCHEMA $STG CASCADE"

if [[ "$SKIP_ACTIVATE" == "1" ]]; then
  echo "==> done: $SOURCE / $FEED loaded to core.* (activation deferred)"
else
  echo "==> done: $SOURCE / $FEED is active"
fi