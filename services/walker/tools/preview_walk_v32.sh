#!/bin/sh
# Run from Project_T. Use one-off containers, with the walker poller bypassed.
# The export directory must be new. The running services stay on their old graphs.
set -eu
stamp=$(date +%Y%m%d-%H%M%S)
stage="/data/walkgraph/v32-$stamp"
mode=${WALK_VIRTUAL:-infer}
docker compose build walker
docker compose run --rm --no-deps --entrypoint python3 walker /app/scripts/test_walk_v32.py
set -- docker compose run --rm --no-deps --entrypoint python3 -e "WALK_VIRTUAL=$mode" -e CACHE_DIR=/state/cache
if [ -n "${WALK_PBF_IN_CONTAINER:-}" ]; then
    set -- "$@" -e "PBF=$WALK_PBF_IN_CONTAINER"
fi
set -- "$@" walker /app/scripts/export_walk_v32.py "$stage"
if [ -n "${WALK_STOPS_IN_CONTAINER:-}" ]; then
    set -- "$@" --stops "$WALK_STOPS_IN_CONTAINER"
fi
if [ "${WALK_REVIEW_GEOJSON:-0}" = 1 ]; then
    set -- "$@" --geojson
fi
"$@"
printf '\nStaging graph written to %s inside the walker volume.\n' "$stage"
printf 'Review coverage and crossings before using it. Running services were not restarted.\n'
