#!/usr/bin/env python3
"""Export the Python walk graph to binary files for the Rust router."""
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))         # /app/scripts
APP_DIR = os.path.dirname(HERE)                            # /app
VENDOR_DIR = os.path.join(APP_DIR, "vendor")               # /app/vendor
sys.path.insert(0, APP_DIR)
sys.path.insert(0, VENDOR_DIR)

import numpy as np
import walk_router as R

OUT = sys.argv[1] if len(sys.argv) > 1 else "/data/walkgraph"


def dump(name, arr, dt):
    np.ascontiguousarray(arr, dtype=dt).tofile(f"{OUT}/{name}.bin")


os.makedirs(OUT, exist_ok=True)

print("Initialising walk router graph...")
R.init()

# ── sanity checks: the Rust router derives "sheltered" from kind (6 = station, 7 = skywalk) ──
sky = R.KIND == R.K_SKYWALK
sta = R.KIND == R.K_STATION
print(f"skywalk edges: {int(sky.sum()):,} "
      f"(in main network: {int((R.comp[R.U[sky]] == R.giant).sum()):,})")
print(f"station edges: {int(sta.sum()):,}")
if sky.any():
    tiers = np.bincount(R.TIER[sky], minlength=4)
    print(f"skywalk tiers [sidewalk, roadside, offroad, trail]: {tiers.tolist()}  (expect only the first)")
    assert tiers[1:].sum() == 0, "skywalk edges must all be tier 0"
else:
    print("WARNING: no skywalk edges in graph — check OSM tags (corridor/covered/indoor) "
          "and that the cache was rebuilt (delete *.cache.pkl).")

print(f"Exporting walkgraph to {OUT}/...")
dump("nx", R.NX, "<f8");            dump("ny", R.NY, "<f8")
dump("u", R.U, "<u4");              dump("v", R.V, "<u4")
dump("length", R.LENGTH, "<f4");    dump("w", R.W, "<f4")
dump("mult", R.BASE_MULT, "<f4");   dump("pen", R.BASE_PEN, "<f4")
dump("kind", R.KIND, "u1");         dump("tier", R.TIER, "u1")
dump("coords", R.COORDS, "<f8");    dump("offsets", R.OFFSETS, "<u4")
dump("main_ids", R.MAIN_IDS, "<u4")
dump("safe_main_ids", R.SAFE_MAIN_IDS, "<u4")

print(f"CRS: {R.FWD.target_crs}")
print(f"Exported {len(R.U):,} edges, {len(R.NX):,} nodes")