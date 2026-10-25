#!/usr/bin/env bash
set -euo pipefail

INTERVAL="${WALKER_POLL_INTERVAL_S:-15}"

echo "walker: polling every ${INTERVAL}s"
while true; do
  # Ask Postgres if there is a pending build. psql -tA prints just the value.
  FEED="$(psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" -tAc \
    "SELECT feed_version FROM ops.walk_build
     WHERE status = 'pending'
     ORDER BY requested_at LIMIT 1" 2>/dev/null || true)"

  if [[ -n "${FEED:-}" ]]; then
    echo "walker: picking up feed ${FEED}"
    if python3 /app/walk_build.py --feed "$FEED"; then
      echo "walker: feed ${FEED} done"
    else
      echo "walker: feed ${FEED} FAILED (walk_build.py logged reason)" >&2
    fi
  fi
  sleep "$INTERVAL"
done