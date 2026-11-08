#!/usr/bin/env bash
set -euo pipefail

INTERVAL="${WALKER_POLL_INTERVAL_S:-15}"
CACHE_DIR="${CACHE_DIR:-/state/cache}"
WALKGRAPH_DIR="${WALKGRAPH_DIR:-/data/walkgraph}"
STAMP_FILE="${WALKGRAPH_DIR}/.export-stamp"

echo "walker: polling every ${INTERVAL}s"
echo "walker: cache=${CACHE_DIR}  walkgraph=${WALKGRAPH_DIR}"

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
  # Ask Postgres if there is a pending build
  FEED="$(psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" -tAc \
    "SELECT feed_version FROM ops.walk_build
     WHERE status = 'pending'
     ORDER BY requested_at LIMIT 1" 2>/dev/null || true)"

  if [[ -n "${FEED:-}" ]]; then
    echo "walker: picking up feed ${FEED}"
    
    # Run the heavy Python precompute
    if python3 /app/walk_build.py --feed "$FEED"; then
      echo "walker: feed ${FEED} done"
      
      # ------------------------------------------------------------------
      # 3. TRIGGER AFTER A BUILD (The real trigger you want)
      # ------------------------------------------------------------------
      # walk_build.py just updated the .pkl cache, so the mtime changed.
      # maybe_export will detect this and run the export.
      maybe_export || true
      
    else
      echo "walker: feed ${FEED} FAILED (walk_build.py logged reason)" >&2
    fi
  fi
  
  sleep "$INTERVAL"
done