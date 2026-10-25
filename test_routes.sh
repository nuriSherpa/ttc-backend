#!/bin/bash
setopt interactive_comments 2>/dev/null || true

TOKEN=$(grep '^INTERNAL_TOKEN=' .env | cut -d= -f2)
BASE="localhost:8081/debug/raptor"

route() {
  local name="$1" olat="$2" olon="$3" dlat="$4" dlon="$5"
  echo ""
  echo "═══════════════════════════════════════════════════════════"
  echo "  $name"
  echo "═══════════════════════════════════════════════════════════"
  curl -s -H "X-Internal-Token: $TOKEN" \
    "$BASE?origin_lat=$olat&origin_lon=$olon&dest_lat=$dlat&dest_lon=$dlon&radius=500" \
    | python3 -c "
import sys, json
d = json.load(sys.stdin)
s = d['stats']
print(f'Journeys: {s[\"journeys_found\"]}  time: {s[\"elapsed_us\"]}us')
for i, j in enumerate(d['journeys']):
    print(f'  J{i+1}: {j[\"total_seconds\"]//60}m {j[\"total_seconds\"]%60}s, {j[\"num_transfers\"]}tx, {j[\"total_walk_m\"]:.0f}m')
    for leg in j['legs']:
        trip = f'[route {leg[\"trip\"][\"short_name\"]}]' if leg['trip'] else ''
        print(f'    {leg[\"kind\"]:<14} {leg[\"from\"][:35]:<35} -> {leg[\"to\"][:35]:<35} {leg[\"duration_s\"]:>4}s {trip}')
"
}

# Test 1 — cross-town with transfer (hardest)
route "1. Warden & Fairfax → Union Station" \
  43.716438 -79.281812  43.6453 -79.3806

# Test 2 — straight subway, no bus
route "2. Finch Station → Union Station" \
  43.7807 -79.4152  43.6453 -79.3806

# Test 3 — Line 2 end-to-end
route "3. Kipling → Kennedy" \
  43.6376 -79.5357  43.7325 -79.2635

# Test 4 — cross-line forced transfer
route "4. Kipling → Finch" \
  43.6376 -79.5357  43.7807 -79.4152

# Test 5 — short local bus
route "5. Warden & Fairfax → Scarborough Town Centre" \
  43.716438 -79.281812  43.7764 -79.2578

# Test 6 — reverse direction of test 1
route "6. Union Station → Warden & Fairfax" \
  43.6453 -79.3806  43.716438 -79.281812

# Test 7 — St George transfer
route "7. Dundas West → Broadview" \
  43.6602 -79.4518  43.6767 -79.3582