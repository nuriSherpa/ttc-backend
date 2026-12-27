#!/usr/bin/env bash
set -euo pipefail

INTERVAL="${WALKER_POLL_INTERVAL_S:-15}"
CACHE_DIR="${CACHE_DIR:-/state/cache}"
WALKGRAPH_DIR="${WALKGRAPH_DIR:-/data/walkgraph}"
STAMP_FILE="${WALKGRAPH_DIR}/.export-stamp"
# ─── PATCHED: how long a 'running' row may sit before we assume the walker
# was killed mid-run and reap it to 'failed'. Healthy builds finish in
# 3-5 min; 30 min is a safe floor. Override via env if needed.
STALE_THRESHOLD_MIN="${WALKER_STALE_THRESHOLD_MIN:-30}"

echo "walker: polling every ${INTERVAL}s"
echo "walker: cache=${CACHE_DIR}  walkgraph=${WALKGRAPH_DIR}"
echo "walker: stale-run threshold=${STALE_THRESHOLD_MIN}m"

# ------------------------------------------------------------------
# THE EXPORT FUNCTION
# ------------------------------------------------------------------
maybe_export() {
  # Find the newest .pkl cache file in the cache directory
  local cache_pkl
  cache_pkl="$(ls -t "${CACHE_DIR}"/*.cache.pkl 2>/dev/null | head -1 || true)"

  if [[ -z "${cache_pkl:-}" ]]; then
    echo "walker: no graph cache found — skipping export (nothing to export)"
    return 0
  fi

  # Check file modification times
  local cache_mtime stamp_mtime
  cache_mtime="$(stat -c %Y "$cache_pkl" 2>/dev/null || stat -f %m "$cache_pkl" 2>/dev/null || echo 0)"
  stamp_mtime="$(stat -c %Y "$STAMP_FILE" 2>/dev/null || stat -f %m "$STAMP_FILE" 2>/dev/null || echo 0)"

  # If the stamp is newer than the cache, we already exported this graph.
  if [[ "$cache_mtime" -le "$stamp_mtime" ]]; then
    echo "walker: walkgraph is up to date (skipping export)"
    return 0
  fi

  # Otherwise, run the export!
  mkdir -p "$WALKGRAPH_DIR"
  echo "walker: NEW GRAPH DETECTED. Exporting walkgraph..."
  
  if python3 /app/scripts/export_graph.py "$WALKGRAPH_DIR"; then
    touch "$STAMP_FILE" # Update the timestamp so we don't export again
    echo "walker: walkgraph exported successfully."
  else
    echo "walker: walkgraph export FAILED" >&2
    return 1
  fi
}

# ------------------------------------------------------------------
# 1. TRIGGER AT STARTUP (Safety net for container restarts)
# ------------------------------------------------------------------
# If the walker container restarts, the router might need the .bin files.
# This runs once at boot. If the files already exist, it exits in 1ms.
maybe_export || true

# ------------------------------------------------------------------
# 2. THE POLLING LOOP
# ------------------------------------------------------------------
while true; do
  # ─── PATCHED: reap orphaned 'running' rows ────────────────────────
  # If the walker is killed mid-run (docker restart, OOM, crash before
  # mark_failed), the row stays at status='running' forever, and the
  # 'pending' query below never matches it again. Self-heal after
  # ${STALE_THRESHOLD_MIN} minutes. On next merge, the maintainer's
  # waitForWalkBuild will time out and trigger a fresh attempt, which
  # this reap makes possible instead of leaving the row silently stuck.
  #
  # 2>/dev/null || true: never fail the loop on a transient DB hiccup.
  psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" -tAc \
    "UPDATE ops.walk_build
     SET status='failed',
         finished_at=now(),
         error=COALESCE(error, 'reaped: stale running (walker restarted mid-run)')
     WHERE status='running'
       AND started_at < now() - interval '${STALE_THRESHOLD_MIN} minutes'" \
    2>/dev/null || true
  # ──────────────────────────────────────────────────────────────────

  # Ask Postgres if there is a pending build
  FEED="$(psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" -tAc \
    "SELECT feed_version FROM ops.walk_build
     WHERE status = 'pending'
     ORDER BY requested_at LIMIT 1" 2>/dev/null || true)"

  if ! SNAP="$(psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" -tAc \
    "SELECT snapshot_id FROM ops.walk_build
     WHERE status = 'pending'
     ORDER BY requested_at LIMIT 1" 2>&1)"; then
    echo "walker: poll query failed: ${SNAP}" >&2
    SNAP=""
  fi

  if [[ -n "${SNAP:-}" ]]; then
    echo "walker: picking up snapshot ${SNAP}"
    if python3 /app/walk_build.py --snapshot "$SNAP"; then
      echo "walker: snapshot ${SNAP} done"
      maybe_export || true
    else
      echo "walker: snapshot ${SNAP} FAILED (walk_build.py logged reason)" >&2
    fi
  fi
  
  sleep "$INTERVAL"
done