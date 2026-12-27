#!/bin/bash
TOKEN=$(grep '^INTERNAL_TOKEN=' ../.env | cut -d= -f2)
BASE="localhost:8081/debug/nearest"
H="X-Internal-Token: $TOKEN"

pass() { echo "  ✓ $1"; }
fail() { echo "  ✗ $1"; }

echo "═══ Correctness ═══"

W=$(curl -s -H "$H" "$BASE?lat=43.716438&lon=-79.281812&radius=300")
COUNT=$(echo "$W" | python3 -c "import sys,json; print(json.load(sys.stdin)['count'])")
IDS=$(echo "$W" | python3 -c "import sys,json; print(' '.join(r['stop_id'] for r in json.load(sys.stdin)['results']))")
[[ "$COUNT" == "6" ]] && pass "Warden count=6" || fail "Warden count=$COUNT (expected 6)"
for id in 8563 8564 8613; do
  echo "$IDS" | grep -q "$id" && pass "Warden includes $id" || fail "Warden missing $id"
done

U=$(curl -s -H "$H" "$BASE?lat=43.6453&lon=-79.3806&radius=200&limit=10")
UCOUNT=$(echo "$U" | python3 -c "import sys,json; print(json.load(sys.stdin)['count'])")
[[ "$UCOUNT" -ge 4 && "$UCOUNT" -le 15 ]] && pass "Union count in range ($UCOUNT)" || fail "Union count=$UCOUNT"

L=$(curl -s -H "$H" "$BASE?lat=43.50&lon=-79.30&radius=500")
LCOUNT=$(echo "$L" | python3 -c "import sys,json; print(json.load(sys.stdin)['count'])")
[[ "$LCOUNT" == "0" ]] && pass "Lake empty" || fail "Lake count=$LCOUNT"

S=$(curl -s -H "$H" "$BASE?lat=43.716262&lon=-79.282981&radius=5")
SCOUNT=$(echo "$S" | python3 -c "import sys,json; print(json.load(sys.stdin)['count'])")
[[ "$SCOUNT" == "1" ]] && pass "Exact coord (5m) → 1 stop" || fail "Exact coord → $SCOUNT"

echo ""
echo "═══ Performance (20× Warden, radius=300) ═══"
for i in {1..20}; do
  curl -s -H "$H" "$BASE?lat=43.716438&lon=-79.281812&radius=300" | python3 -c "import sys,json; print(json.load(sys.stdin)['elapsed_us'])"
done | python3 -c "
import sys
v = sorted(int(x) for x in sys.stdin.read().split())
print(f'  min={v[0]}µs  p50={v[len(v)//2]}µs  p95={v[int(len(v)*0.95)]}µs  max={v[-1]}µs')
"

echo ""
echo "═══ Varying radius ═══"
for r in 100 300 500 1000 3000 5000; do
  R=$(curl -s -H "$H" "$BASE?lat=43.716438&lon=-79.281812&radius=$r")
  C=$(echo "$R" | python3 -c "import sys,json; print(json.load(sys.stdin)['count'])")
  T=$(echo "$R" | python3 -c "import sys,json; print(json.load(sys.stdin)['elapsed_us'])")
  printf "  radius=%-5sm → count=%-3s elapsed=%sµs\n" "$r" "$C" "$T"
done

echo ""
echo "═══ Failure modes ═══"

C=$(curl -s -o /dev/null -w "%{http_code}" "$BASE?lat=43.7&lon=-79.3")
[[ "$C" == "401" ]] && pass "No token → 401" || fail "No token → $C"

C=$(curl -s -o /dev/null -w "%{http_code}" -H "X-Internal-Token: wrong" "$BASE?lat=43.7&lon=-79.3")
[[ "$C" == "401" ]] && pass "Bad token → 401" || fail "Bad token → $C"

C=$(curl -s -o /dev/null -w "%{http_code}" -H "$H" "$BASE?lat=43.7&lon=-79.3&radius=20000")
[[ "$C" == "400" ]] && pass "Radius>10k → 400" || fail "Radius>10k → $C"

C=$(curl -s -o /dev/null -w "%{http_code}" -H "$H" "$BASE?lat=43.7&lon=-79.3&radius=0")
[[ "$C" == "400" ]] && pass "Radius=0 → 400" || fail "Radius=0 → $C"

C=$(curl -s -o /dev/null -w "%{http_code}" -H "$H" "$BASE?lon=-79.3")
[[ "$C" == "400" ]] && pass "Missing lat → 400" || fail "Missing lat → $C"

echo ""
echo "═══ Cross-check vs Redis GEOSEARCH ═══"
REDIS_IDS=$(docker exec projectt-redis sh -c 'redis-cli --no-auth-warning -a "$REDISCLI_AUTH" GEOSEARCH geo:stops FROMLONLAT -79.281812 43.716438 BYRADIUS 300 M ASC WITHDIST COUNT 15' | awk 'NR%2==1' | sort | tr '\n' ' ')
MEM_IDS=$(echo "$IDS" | tr ' ' '\n' | sort | tr '\n' ' ')
echo "  In-memory stops: $MEM_IDS"
echo "  Redis stops:     $REDIS_IDS"
[[ "$MEM_IDS" == "$REDIS_IDS" ]] && pass "Identical stop sets" || echo "  ⚠ Differences above (may be expected if Redis was updated after last load)"