"""
Walking router for Toronto / the GTA (v31)

What changed in v31 (skywalk / PATH / indoor corridor fix):
* New edge kind K_SKYWALK. Ways that are sheltered (highway=corridor, covered=yes,
  indoor=*, tunnel=building_passage, or named skywalk/skybridge/pedway) are NOT
  tiered by distance-to-road any more. They are forced to T_SIDEWALK, so they are
  never "unreliable", never trail-penalised, and the lambda sweep can't punish them.
* Skywalks are elevated / indoor, so they must not be joined to street-level lines
  just because their 2-D geometry crosses them: node_crossings() ignores pairs where
  exactly one side is sheltered (K_SKYWALK / K_STATION).
* Skywalks no longer delete the virtual sidewalks beneath them (trim_overlap).
* Skywalk loose ends are linked to the network without the "link crosses a building"
  rejection (their ends are INSIDE buildings by definition) and those links are
  treated as reliable.
* Skywalks are not click/snap targets (a street-level point under a skywalk must not
  snap onto it) but they ARE routable once the graph is connected.
* The kind array is exported unchanged, so the Rust router detects sheltered edges
  from kind in (K_STATION, K_SKYWALK).

What changed in v30:
* GTFS station internals: pathways.txt + levels.txt are parsed.
  Platforms (location_type=0) and entrances (location_type=2) are added as
  graph nodes and every pathway is a weighted K_STATION edge.
  Entrances are the ONLY bridge between a station's internal graph and the OSM
  walk graph, so a bus bay can no longer route directly to a bound — it must
  go bay -> pathway -> entrance -> OSM. Isolated platforms get a synthetic
  pathway to the nearest entrance so they remain routable.
* The same code path already supports subway interiors once they exist in
  pathways.txt — nothing extra to add later.
* Cache key now also depends on the mtime of stops.txt / pathways.txt /
  levels.txt, so editing station data invalidates the built graph.

What changed in v29:
* Precompute logic reads `transfer_points.csv`.
* Filtered out virtual sidewalk creation for major roads (primary, secondary, trunk).
* Restored `_init_worker` to fix multiprocessing.
"""
import argparse
import hashlib
import heapq
import json
import math
import multiprocessing as mp
import os
import pickle
import sys
import time
from array import array
from collections import defaultdict

import igraph as ig
import numpy as np
import pandas as pd
import shapely
import uvicorn
from fastapi import FastAPI
from fastapi.middleware.cors import CORSMiddleware
from pyproj import CRS, Transformer
from scipy.sparse import coo_matrix
from scipy.sparse.csgraph import connected_components
from scipy.spatial import cKDTree

PBF = os.environ.get("PBF", "toronto-extract.osm.pbf")
STOPS_FILE = "stops.txt"
DEBUG_PATHS_FILE = "debug_paths.cache.pkl"
TRANSFERS_FILE = "transfers.jsonl"
TRANSFER_STOPS_FILE = "transfer_points.csv"

# ── v30 ── GTFS station internals ──────────────────────────────────────────────
PATHWAYS_FILE = "pathways.txt"
LEVELS_FILE = "levels.txt"
GTFS_DIR = os.environ.get("GTFS_DIR", ".")

# location_type values from GTFS
LOC_STOP, LOC_STATION, LOC_ENTRANCE, LOC_GENERIC, LOC_BOARDING = "0", "1", "2", "3", "4"

BUILD_VERSION = 31


def _build_signature():
    try:
        with open(__file__, encoding="utf-8") as fh:
            src = fh.read()
        return hashlib.sha1(src[: src.index("def init(data=None)")].encode()).hexdigest()[:10]
    except Exception:
        return "nosig"


BUILD_SIG = _build_signature()
CACHE_DIR = os.environ.get("CACHE_DIR") or os.path.dirname(os.path.abspath(PBF))
os.makedirs(CACHE_DIR, exist_ok=True)
CACHE = os.path.join(CACHE_DIR, f"{os.path.basename(PBF)}.v{BUILD_VERSION}.{BUILD_SIG}.cache.pkl")


def _gtfs_stamps():
    """Tuple of mtimes for GTFS files we depend on for the graph build."""
    out = []
    for f in (STOPS_FILE, PATHWAYS_FILE, LEVELS_FILE):
        p = os.path.join(GTFS_DIR, f)
        out.append(os.path.getmtime(p) if os.path.exists(p) else 0.0)
    return tuple(out)


# ── geometry tuning (metres) ─────────────────────────────────────────────────────────
ROAD_SIMPLIFY = 2.0
SIDEWALK_SIMPLIFY = 0.6
REAL_SIMPLIFY = 0.8
OVERLAP_BUF = 5.0
END_SNAP = 35.0
LINK_MAX = 300.0
LINK_RADII = (LINK_MAX, 500.0)
MAX_SNAP_M = 5000
SMOOTH_RADIUS = 4.0

LINK_CANDIDATES = 5
VERTEX_SNAP_M = 3.0
VERTEX_BONUS_M = 2.0
SERVICE_TARGET_PEN_M = 2.0
BUILDING_SHRINK_M = 1.5
BUILDING_TOL_M = 0.5
ROAD_CROSS_LINK_PEN_M = 60.0
LINK_ROUTE_ROAD_PEN_M = 20.0
MIN_BUILDING_AREA_M2 = 4.0
NON_BLOCKING_BUILDINGS = {
    "roof", "carport", "canopy", "construction", "ruins", "no", "proposed",
    "bridge", "pergola", "gazebo", "pavilion", "stable_of_greenhouse",
}

ROAD_ADJACENT_M = 14.0
SAFE_SNAP_RADIUS_M = 25.0
SAFE_LINK_MAX_M = 35.0
LONG_LINK_MULT = 2.0
LONG_LINK_PENALTY_M = 2.0
ROAD_ADJACENT_REAL_MULT = 1.0
OFFROAD_PATH_MULT = 1.0
STEP_PATH_MULT = 2.5
VIRTUAL_SAFE_HIGHWAYS = {
    "residential", "living_street", "unclassified", "road",
    "tertiary", "secondary", "primary", "trunk",
}
SAFE_CROSSING_HIGHWAYS = {
    "residential", "living_street", "unclassified", "road", "tertiary"
}
SAFE_PED_HW = {"footway", "pedestrian", "corridor"}
TRAIL_HW = {"steps", "track", "bridleway"}

WALK_SPEED_MPS = 1.35
MIN_SAVE_MIN = 2.0
RISK_MIN_PER_100M = 1.0
RELIABLE_TOL_MIN = 4.0
RELIABLE_TOL_FRAC = 0.5
RELIABLE_TOL_MAX_MIN = 8.0
RELIABLE_BUCKET_M = 25.0

TIER_EXTRA = np.array([0.0, 0.10, 0.60, 1.40])
TIER_NAMES = ["Sidewalk", "Beside a road", "Off-road path", "Trail or parking-lot path"]
T_SIDEWALK, T_ROADSIDE, T_OFFROAD, T_TRAIL = 0, 1, 2, 3
RELIABLE_MAX_TIER = T_ROADSIDE
SIDEWALK_NEAR_M = 6.0
TRAIL_FAR_M = 40.0
PARKING_FRACTION = 0.5
TRAIL_HW_TIER3 = {"path", "track", "bridleway", "steps"}
LAMBDAS = (0.0, 0.5, 1.0, 2.0, 4.0, 8.0, 20.0)
MAX_ALTERNATIVES = 3
ALT_EXTRA_UNRELIABLE_M = 150.0
RISK_W = []
RISK_WL = []

TURN_FREE_DEG = 25.0
TURN_FULL_DEG = 100.0
TURN_PEN_M = 14.0
TURN_COUNT_DEG = 45.0
TURN_MIN = 0.1
CORRIDOR_MULT = 3.0
CORRIDOR_EXTRA_M = 700.0
ALT_PENALTY = 1.6
ALT_ROUNDS = 3
ALT_BASES_PER_ROUND = 4
ALT_MAX_EXTRA_MIN = 5.0
ALT_MAX_OVERLAP = 0.85
SHORT_UNRELIABLE_M = 12.0

CROSS_TURN_MULT = 2.5
DEV_TOL_M = 25.0
DEV_TOL_FRAC = 0.05
DEV_SPAN_MIN_M = 80.0
DEV_SPAN_FRAC = 0.12
DEV_W = 1.0
DEV_CAP = 3.0
WIGGLE_MIN_PER_100M = 0.4
CROSS_MIN = 0.15

STRAND_MAX_BEND_DEG = 35.0
EXT_EXTRA_M = 1.0
SPUR_MAX_M = 3.0

ZEBRA_CLASSES = {"residential", "living_street", "unclassified", "road"}
ZEBRA_SETBACKS_M = (2.5, 8.0)
ZEBRA_REACH_M = 6.0
CROSS_ATTACH_M = 10.0

SHOULDER_MULT = 1.15
SHOULDER_SAFE_HIGHWAYS = {"residential", "living_street", "unclassified", "road"}

# ── v31 ── sheltered ways (skywalk / PATH / indoor corridors)
SHELTER_HW = ["corridor", "footway", "pedestrian", "path"]
SHELTER_INDOOR_VALUES = ["yes", "corridor", "room", "area"]
SHELTER_NAME_RE = r"sky\s?walk|sky\s?bridge|pedway"
SHELTER_ELEVATED_MIN_LAYER = 1   # footway bridge with layer>=1 counts as an elevated connection

_TURN_FREE = math.radians(TURN_FREE_DEG)
_TURN_FULL = math.radians(TURN_FULL_DEG)
_TURN_COUNT = math.radians(TURN_COUNT_DEG)

ROAD = {
    "residential":   (6.0, 1.00, 1.0, 4.0, True),
    "living_street": (4.5, 0.98, 1.0, 3.0, True),
    "unclassified":  (6.0, 1.00, 1.0, 4.0, True),
    "road":          (6.0, 1.00, 1.0, 4.0, True),
    "tertiary":      (7.5, 1.05, 1.3, 10.0, True),
    "secondary":     (9.0, 1.15, 1.6, 20.0, False),
    "primary":       (11.0, 1.50, 2.2, 40.0, False),
    "trunk":         (13.0, 2.20, 3.0, 80.0, False),
}
PED = {"footway", "path", "pedestrian", "steps", "track", "bridleway", "cycleway", "corridor"}
EXCLUDED = {
    "motorway", "motorway_link", "proposed", "construction", "abandoned",
    "raceway", "bus_guideway", "platform", "escape",
    "primary_link", "secondary_link", "tertiary_link", "trunk_link",
}

# ── v30 ── K_STATION added; v31 ── K_SKYWALK added
K_REAL, K_VIRTUAL, K_SERVICE, K_CROSS, K_LINK, K_CUT, K_STATION, K_SKYWALK = 0, 1, 2, 3, 4, 5, 6, 7
# kinds the graph builder may attach loose ends / island links to
SNAPPABLE = (K_REAL, K_VIRTUAL, K_SERVICE, K_STATION, K_SKYWALK)
# kinds a user click / stop may snap onto at query time (skywalks are elevated:
# a street-level point must never snap onto one)
SNAP_QUERY_KINDS = (K_REAL, K_VIRTUAL, K_SERVICE, K_STATION)
SHELTERED_KINDS = (K_STATION, K_SKYWALK)

EMPTY = shapely.from_wkt("LINESTRING EMPTY")

stops_geojson = {"type": "FeatureCollection", "features": []}
debug_paths_geojson = {"type": "FeatureCollection", "features": []}


def load_stops():
    global stops_geojson
    if not os.path.exists(STOPS_FILE): return
    try:
        df = pd.read_csv(STOPS_FILE, dtype=str).dropna(subset=['stop_lat', 'stop_lon'])
        features = []
        for _, row in df.iterrows():
            try: lat, lon = float(row['stop_lat']), float(row['stop_lon'])
            except ValueError: continue
            loc_type = str(row.get('location_type', '0')).strip()
            features.append({
                "type": "Feature",
                "geometry": {"type": "Point", "coordinates": [lon, lat]},
                "properties": {"stop_id": str(row.get('stop_id', '')), "stop_name": str(row.get('stop_name', '')), "is_station": loc_type == '1'}
            })
        stops_geojson = {"type": "FeatureCollection", "features": features}
    except Exception: pass


def load_debug_paths():
    global debug_paths_geojson
    if os.path.exists(DEBUG_PATHS_FILE):
        with open(DEBUG_PATHS_FILE, "rb") as f: debug_paths_geojson = pickle.load(f)


# ── v30 ── GTFS station helpers ────────────────────────────────────────────────
def _f(v):
    if v is None or v == "": return None
    try: return float(v)
    except (ValueError, TypeError): return None


def _i(v):
    if v is None or v == "": return None
    try: return int(v)
    except (ValueError, TypeError): return None


def pathway_seconds(rec):
    """Estimated traversal time for one pathway edge, in seconds."""
    if rec.get("traversal_time"):
        return float(rec["traversal_time"])
    mode = str(rec.get("pathway_mode", "1"))
    length = rec.get("length")
    stairs = rec.get("stair_count")
    if mode == "1":                             # walkway
        return (float(length) if length else 10.0) / WALK_SPEED_MPS
    if mode == "2":                             # stairs
        return 10.0 + (int(stairs) if stairs else 20) * 0.5
    if mode == "3":                             # moving sidewalk
        return (float(length) if length else 30.0) / (WALK_SPEED_MPS * 1.5)
    if mode == "4":                             # escalator
        return 5.0 + (float(length) if length else 15.0) / (WALK_SPEED_MPS * 1.2)
    if mode == "5":                             # elevator
        return 30.0
    if mode in ("6", "7"):                      # fare gate / exit gate
        return 3.0
    return (float(length) if length else 10.0) / WALK_SPEED_MPS


def load_gtfs_station_data(gtfs_dir=GTFS_DIR):
    """Parse stops.txt, pathways.txt, levels.txt into a station index.

    Returns dict with keys: stops, children, pathways, levels.
    Returns None if stops.txt is missing.
    """
    sp = os.path.join(gtfs_dir, STOPS_FILE)
    if not os.path.exists(sp):
        return None

    stops_df = pd.read_csv(sp, dtype=str, keep_default_na=False)
    stops = {}
    for _, row in stops_df.iterrows():
        sid = row["stop_id"]
        try:
            lat, lon = float(row["stop_lat"]), float(row["stop_lon"])
        except (ValueError, KeyError):
            lat, lon = None, None
        stops[sid] = {
            "id": sid,
            "name": row.get("stop_name", ""),
            "lat": lat, "lon": lon,
            "location_type": row.get("location_type") or LOC_STOP,
            "parent": row.get("parent_station") or "",
            "level_id": row.get("level_id") or "",
        }

    children = defaultdict(list)
    for sid, info in stops.items():
        if info["parent"]:
            children[info["parent"]].append(sid)

    pathways = defaultdict(list)
    pp = os.path.join(gtfs_dir, PATHWAYS_FILE)
    if os.path.exists(pp):
        pw = pd.read_csv(pp, dtype=str, keep_default_na=False)
        for _, row in pw.iterrows():
            try:
                is_bi = (row.get("is_bidirectional") or "1") == "1"
                rec = {
                    "from": row["from_stop_id"], "to": row["to_stop_id"],
                    "pathway_mode": row.get("pathway_mode", "1") or "1",
                    "length": _f(row.get("length")),
                    "traversal_time": _f(row.get("traversal_time")),
                    "stair_count": _i(row.get("stair_count")),
                }
            except (ValueError, KeyError):
                continue
            pathways[rec["from"]].append(rec)
            if is_bi:
                pathways[rec["to"]].append({**rec, "from": rec["to"], "to": rec["from"]})

    levels = {}
    lp = os.path.join(gtfs_dir, LEVELS_FILE)
    if os.path.exists(lp):
        lv = pd.read_csv(lp, dtype=str, keep_default_na=False)
        for _, row in lv.iterrows():
            levels[row["level_id"]] = {
                "index": _f(row.get("level_index")) or 0.0,
                "name": row.get("level_name", ""),
            }

    return {"stops": stops, "children": dict(children),
            "pathways": dict(pathways), "levels": levels}


def snap_entrances(L, entrance_pts, maxd):
    """Snap entrance points to the OSM walk graph (K_REAL / K_VIRTUAL / K_SERVICE),
    splitting target lines so the connection is a real node. This is the ONLY
    bridge between the station subgraph and the walk graph."""
    sn = np.flatnonzero(np.isin(L.kind, (K_REAL, K_VIRTUAL, K_SERVICE)))
    if len(entrance_pts) == 0 or len(sn) == 0:
        return 0
    tree = shapely.STRtree(L.g[sn])
    pp = shapely.points(entrance_pts)
    qi, ti = tree.query(pp, predicate="dwithin", distance=maxd)
    if len(qi) == 0:
        return 0
    tl = sn[ti]
    d = np.asarray(shapely.distance(pp[qi], L.g[tl]), dtype=float)
    pick = argmin_by(qi, d)
    qi, tl, d = qi[pick], tl[pick], d[pick]

    along = np.asarray(shapely.line_locate_point(L.g[tl], pp[qi]), dtype=float)
    length = np.asarray(shapely.length(L.g[tl]), dtype=float)
    sa, sb = endpoints(L.g[tl])
    vtol = np.minimum(VERTEX_SNAP_M, 0.5 * length)
    to_start = along <= vtol
    to_end = ((length - along) <= vtol) & ~to_start
    near = shapely.get_coordinates(shapely.line_interpolate_point(L.g[tl], along))
    land = near.copy()
    land[to_start] = sa[to_start]
    land[to_end] = sb[to_end]

    reqs, targets = {}, []
    for r in range(len(qi)):
        if to_start[r]:
            targets.append(("xy", sa[r]))
        elif to_end[r]:
            targets.append(("xy", sb[r]))
        else:
            reqs.setdefault(int(tl[r]), []).append((float(along[r]), r))
            targets.append(("req", r))
    coord_of = L.split(reqs)

    conn = []
    for r, q in enumerate(qi):
        kind, val = targets[r]
        tgt = val if kind == "xy" else coord_of[val]
        conn.append(shapely.linestrings([entrance_pts[q], tgt]))
    if conn:
        L.add(conn, K_LINK, 1.0, 0.0, tier=T_SIDEWALK)
    return len(conn)


def snap_platforms(L, station_data, platform_ids, platform_pts,
                   entrance_ids, entrance_pts):
    """For every platform with zero pathways, add a synthetic pathway to the
    nearest entrance so the platform is still routable."""
    if not platform_ids or not entrance_ids:
        return
    pw = station_data["pathways"]
    ep = np.asarray(entrance_pts, dtype=float)
    tree = cKDTree(ep)
    added = 0
    for pid, pxy in zip(platform_ids, platform_pts):
        if pw.get(pid):
            continue
        d, j = tree.query(pxy)
        if d > 250.0:
            continue
        secs = d / WALK_SPEED_MPS + 15.0
        geom = shapely.linestrings([pxy, ep[j]])
        L.add([geom], K_STATION, 1.0, max(0.0, secs * WALK_SPEED_MPS - d),
              tier=T_SIDEWALK)
        added += 1
    if added:
        print(f"  synthetic pathways for isolated platforms: {added:,}")


def build_station_subgraph(L, station_data, crs, max_entrance_snap=40.0):
    """Add GTFS station-internal edges (K_STATION) to L, create synthetic
    pathways for isolated platforms, and snap entrances to the OSM walk graph.
    Platforms stay isolated from OSM — they are only reachable via pathways
    (real or synthetic) which in turn route through entrances."""
    if station_data is None:
        print("  (no GTFS station data — skipping station subgraph)")
        return
    stops = station_data["stops"]
    pw = station_data["pathways"]
    children = station_data["children"]

    fwd = Transformer.from_crs(4326, crs, always_xy=True)

    stop_xy = {}
    for sid, info in stops.items():
        if info["lat"] is not None and info["lon"] is not None:
            x, y = fwd.transform(info["lon"], info["lat"])
            stop_xy[sid] = (x, y)

    def subtree(station_id, depth=0):
        if depth > 3:
            return []
        out = []
        for c in children.get(station_id, []):
            out.append(c)
            if stops[c]["location_type"] == LOC_STATION:
                out.extend(subtree(c, depth + 1))
        return out

    entrance_pts, entrance_ids = [], []
    platform_pts, platform_ids = [], []
    n_pathways = 0

    for station_id, info in stops.items():
        if info["location_type"] != LOC_STATION:
            continue
        members = set(subtree(station_id)) | {station_id}
        if not members:
            continue

        for sid in members:
            if sid not in stop_xy:
                continue
            x1, y1 = stop_xy[sid]
            for edge in pw.get(sid, []):
                tgt = edge["to"]
                if tgt not in members or tgt not in stop_xy:
                    continue
                x2, y2 = stop_xy[tgt]
                straight = math.hypot(x2 - x1, y2 - y1)
                if straight > 500.0:
                    continue
                secs = pathway_seconds(edge)
                if not (0.0 < secs < 900.0):
                    continue
                equiv = secs * WALK_SPEED_MPS
                extra = max(0.0, equiv - max(straight, 1.0))
                geom = shapely.linestrings([[x1, y1], [x2, y2]])
                L.add([geom], K_STATION, 1.0, extra, tier=T_SIDEWALK)
                n_pathways += 1

        for sid in members:
            if sid not in stop_xy:
                continue
            lt = stops[sid]["location_type"]
            if lt == LOC_ENTRANCE:
                entrance_pts.append(stop_xy[sid]); entrance_ids.append(sid)
            elif lt == LOC_STOP:
                platform_pts.append(stop_xy[sid]); platform_ids.append(sid)

    print(f"  station pathways: {n_pathways:,} edges, "
          f"{len(entrance_pts)} entrances, {len(platform_pts)} platforms")

    snap_platforms(L, station_data, platform_ids, platform_pts,
                   entrance_ids, entrance_pts)

    if entrance_pts:
        n = snap_entrances(L, np.asarray(entrance_pts, dtype=float),
                           max_entrance_snap)
        print(f"  station entrances snapped to OSM: {n:,}")


# ── Geometry & Graph Building Helpers ───────────────────────────────────────────────
def node_keys(xy):
    q = np.round(np.asarray(xy, dtype=float) * 100).astype(np.int64)
    return q[:, 0] * (1 << 32) + q[:, 1]


def endpoints(geoms):
    geoms = np.asarray(geoms, dtype=object)
    a = np.full((len(geoms), 2), np.nan, dtype=float)
    b = np.full((len(geoms), 2), np.nan, dtype=float)
    valid = ~shapely.is_empty(geoms)
    if valid.any():
        a[valid] = shapely.get_coordinates(shapely.get_point(geoms[valid], 0))
        b[valid] = shapely.get_coordinates(shapely.get_point(geoms[valid], -1))
    return a, b


def sampled_distance_to_roads(lines, roads):
    lines = np.asarray(lines, dtype=object)
    roads = np.asarray(roads, dtype=object)
    if len(lines) == 0: return np.empty(0, dtype=float)
    if len(roads) == 0: return np.full(len(lines), np.inf, dtype=float)
    tree = shapely.STRtree(roads)
    fractions = (0.25, 0.50, 0.75)
    samples = np.concatenate([shapely.line_interpolate_point(lines, f, normalized=True) for f in fractions])
    pairs, distances = tree.query_nearest(samples, all_matches=False, return_distance=True)
    sample_dist = np.full(len(samples), np.inf, dtype=float)
    sample_dist[pairs[0]] = distances
    return np.quantile(sample_dist.reshape(len(fractions), len(lines)), 0.75, axis=0)


def clean_lines(arr):
    out = np.empty(len(arr), dtype=object)
    for i, g in enumerate(arr):
        if g is None or g.is_empty: out[i] = EMPTY
        elif g.geom_type == "LineString": out[i] = g
        elif g.geom_type == "MultiLineString": out[i] = max(g.geoms, key=lambda x: x.length)
        else: out[i] = EMPTY
    return out


def argmin_by(key, val):
    o = np.lexsort((val, key))
    k = key[o]
    first = np.r_[True, k[1:] != k[:-1]]
    return o[first]


def classify(edges):
    n = len(edges)
    def col(name): return edges[name].fillna("").astype(str).to_numpy() if name in edges.columns else np.full(n, "", dtype=object)
    hw, foot, access = col("highway"), col("foot"), col("access")
    footway, service, sidewalk = col("footway"), col("service"), col("sidewalk")
    keep = ~np.isin(hw, list(EXCLUDED)) & (foot != "no")
    is_private = np.isin(access, ["private", "no"])
    is_walkable = np.isin(foot, ["yes", "designated", "permissive"])
    private = is_private & ~is_walkable
    cls = np.full(n, "other", dtype=object)
    cls[np.isin(hw, list(ROAD))] = "road"
    cls[hw == "service"] = "service"
    cls[hw == "parking_aisle"] = "service"
    cls[np.isin(hw, list(PED))] = "ped"
    cls[(cls == "ped") & (footway == "crossing")] = "cross"
    keep &= cls != "other"
    keep &= ~((cls == "service") & (service == "drive-through"))
    keep &= ~(private & (cls == "road"))
    private_soft = private & np.isin(cls, ["service", "ped", "cross"])
    return cls, hw, service, sidewalk, keep, private_soft, footway


def shelter_mask(edges, hw):
    """v31: True for ways that are sheltered / elevated pedestrian connections
    (skywalk, PATH, indoor corridor, building passage). Full-length array (pre-keep)."""
    n = len(edges)
    def col(name):
        if name in edges.columns:
            return edges[name].fillna("").astype(str).str.lower().to_numpy()
        return np.full(n, "", dtype=object)
    covered, indoor, tunnel, name = col("covered"), col("indoor"), col("tunnel"), col("name")
    bridge, layer = col("bridge"), col("layer")
    hw = np.asarray(hw, dtype=object)
    by_name = pd.Series(name).str.contains(SHELTER_NAME_RE, regex=True, na=False).to_numpy()
    lay = pd.to_numeric(pd.Series(layer), errors="coerce").fillna(0).to_numpy()
    # elevated pedestrian connection: footway bridge on layer >= 1 (skywalk, rail-corridor bridge)
    elevated = (~np.isin(bridge, ["", "no"])) & (lay >= SHELTER_ELEVATED_MIN_LAYER)
    s = ((hw == "corridor") | (covered == "yes") | np.isin(indoor, SHELTER_INDOOR_VALUES)
         | (tunnel == "building_passage") | by_name | elevated)
    s &= np.isin(hw, SHELTER_HW)
    return s


def split_at_junctions(geoms):
    co, gi = shapely.get_coordinates(geoms, return_index=True)
    key = node_keys(co)
    pairs = pd.DataFrame({"k": key, "g": gi}).drop_duplicates()
    nways = pairs.groupby("k").size()
    junction = pd.Series(key).map(nways).to_numpy() >= 2
    first = np.r_[True, gi[1:] != gi[:-1]]
    last = np.r_[gi[1:] != gi[:-1], True]
    cut = junction & ~first & ~last
    rep = np.where(cut, 2, 1)
    idx = np.repeat(np.arange(len(co)), rep)
    newco = co[idx]
    second = np.zeros(len(idx), dtype=bool)
    second[np.cumsum(rep)[cut] - 1] = True
    start = first[idx] | second
    piece = np.cumsum(start) - 1
    way = gi[idx][start]
    lines = shapely.linestrings(newco, indices=piece)
    ok = shapely.length(lines) > 0.05
    return lines[ok], way[ok]


def junction_table(geoms, hw):
    a, b = endpoints(geoms)
    keys = node_keys(np.vstack([a, b]))
    ids, uniq = pd.factorize(keys)
    off = np.array([ROAD[h][0] for h in hw], dtype=float)
    offs = np.r_[off, off]
    deg = np.bincount(ids, minlength=len(uniq))
    o = np.lexsort((-offs, ids))
    sid = ids[o]
    first = np.flatnonzero(np.r_[True, sid[1:] != sid[:-1]])
    top1 = offs[o][first]
    nxt = np.minimum(first + 1, len(o) - 1)
    top2 = np.where((first + 1 < len(o)) & (sid[nxt] == sid[first]), offs[o][nxt], 0.0)
    order = np.argsort(uniq)
    return dict(keys=np.asarray(uniq)[order], deg=deg[order], top1=top1[order], top2=top2[order])


def lookup_nodes(table, xy):
    k = node_keys(xy)
    pos = np.clip(np.searchsorted(table["keys"], k), 0, len(table["keys"]) - 1)
    return pos, table["keys"][pos] == k


def strand_merge(geoms, hw, sidewalk):
    n = len(geoms)
    if n == 0: return geoms, hw, sidewalk
    a, b = endpoints(geoms)
    here = np.vstack([a, b])
    ids, _ = pd.factorize(node_keys(here))
    allg = np.concatenate([geoms, geoms])
    length = shapely.length(allg)
    at_end = np.r_[np.zeros(n, dtype=bool), np.ones(n, dtype=bool)]
    step = np.minimum(10.0, 0.5 * length)
    probe = shapely.get_coordinates(shapely.line_interpolate_point(allg, np.where(at_end, length - step, step)))
    dirs = probe - here
    dirs = dirs / np.maximum(np.hypot(*dirs.T), 1e-9)[:, None]
    order = np.argsort(ids, kind="stable")
    sid = ids[order]
    starts = np.r_[0, np.flatnonzero(sid[1:] != sid[:-1]) + 1]
    sizes = np.diff(np.r_[starts, len(sid)])
    dot_max = -math.cos(math.radians(STRAND_MAX_BEND_DEG))
    link = {}
    for st, sz in zip(starts.tolist(), sizes.tolist()):
        if sz < 2: continue
        legs = order[st:st + sz].tolist()
        if sz == 2:
            x, y = legs
            px, py = x % n, y % n
            if px != py and hw[px] == hw[py] and sidewalk[px] == sidewalk[py]: link[x], link[y] = y, x
            continue
        cand = []
        for i in range(sz):
            for j in range(i + 1, sz):
                x, y = legs[i], legs[j]
                px, py = x % n, y % n
                if px == py or hw[px] != hw[py] or sidewalk[px] != sidewalk[py]: continue
                dot = float(dirs[x] @ dirs[y])
                if dot <= dot_max: cand.append((dot, x, y))
        cand.sort()
        used = set()
        for dot, x, y in cand:
            if x in used or y in used: continue
            used.add(x); used.add(y)
            link[x], link[y] = y, x
    coords = [shapely.get_coordinates(g) for g in geoms]
    visited = np.zeros(n, dtype=bool)
    def walk(p, end):
        seq, e = [], p + end * n
        while e in link:
            f = link[e]
            if visited[f % n]: break
            visited[f % n] = True
            seq.append(f)
            e = (f + n) % (2 * n)
        return seq
    out_g, out_h, out_sidewalk = [], [], []
    for p in range(n):
        if visited[p]: continue
        visited[p] = True
        back, fwd = walk(p, 0), walk(p, 1)
        parts = []
        for f in reversed(back):
            c = coords[f % n]
            parts.append(c[::-1] if f // n == 0 else c)
        parts.append(coords[p])
        for f in fwd:
            c = coords[f % n]
            parts.append(c if f // n == 0 else c[::-1])
        chain = np.vstack([parts[0]] + [x[1:] for x in parts[1:]])
        out_g.append(shapely.linestrings(chain))
        out_h.append(hw[p])
        out_sidewalk.append(sidewalk[p])
    return (np.array(out_g, dtype=object), np.array(out_h, dtype=object), np.array(out_sidewalk, dtype=object))


def rd(h): return ROAD[h.split("#")[0]]


def strand_sidewalks(strands, tags, table):
    n = len(strands)
    off = np.array([rd(h)[0] for h in tags], dtype=float)
    ea, eb = endpoints(strands)
    pa, fa = lookup_nodes(table, ea)
    pb, fb = lookup_nodes(table, eb)
    deg_a = np.where(fa, table["deg"][pa], 0)
    deg_b = np.where(fb, table["deg"][pb], 0)
    other_a = np.where(off >= table["top1"][pa] - 1e-6, table["top2"][pa], table["top1"][pa])
    other_b = np.where(off >= table["top1"][pb] - 1e-6, table["top2"][pb], table["top1"][pb])
    ext_g = strands.copy()
    for i in np.flatnonzero((deg_a >= 3) | (deg_b >= 3)).tolist():
        c = shapely.get_coordinates(strands[i])
        if deg_a[i] >= 3 and len(c) >= 2:
            d = c[0] - c[1]
            ln = float(np.hypot(*d))
            if ln > 1e-6: c = np.vstack([c[0] + d / ln * (other_a[i] + EXT_EXTRA_M), c])
        if deg_b[i] >= 3 and len(c) >= 2:
            d = c[-1] - c[-2]
            ln = float(np.hypot(*d))
            if ln > 1e-6: c = np.vstack([c, c[-1] + d / ln * (other_b[i] + EXT_EXTRA_M)])
        ext_g[i] = shapely.linestrings(c)
    kw = dict(quad_segs=2, join_style="mitre", mitre_limit=2.0)
    Lg = shapely.simplify(clean_lines(shapely.offset_curve(ext_g, off, **kw)), SIDEWALK_SIMPLIFY)
    Rg = shapely.simplify(clean_lines(shapely.offset_curve(ext_g, -off, **kw)), SIDEWALK_SIMPLIFY)
    O = np.concatenate([Lg, Rg])
    valid = shapely.length(O) > 1.0
    O[~valid] = EMPTY
    oa, ob = endpoints(O)
    both = valid[:n] & valid[n:]
    cap_g, cap_h = [], []
    for i in np.flatnonzero(both & ((deg_a == 1) | (deg_b == 1))).tolist():
        c = shapely.get_coordinates(strands[i])
        if len(c) < 2: continue
        for at_end, deg in ((False, deg_a[i]), (True, deg_b[i])):
            if deg != 1: continue
            if at_end: tip, d, p, q = c[-1], c[-1] - c[-2], ob[i], ob[n + i]
            else: tip, d, p, q = c[0], c[0] - c[1], oa[i], oa[n + i]
            ln = float(np.hypot(*d))
            if ln < 1e-6: continue
            cap_g.append(shapely.linestrings([p, tip + d / ln * off[i] * 0.8, q]))
            cap_h.append(tags[i])
    side_g = np.concatenate([O[valid], np.array(cap_g, dtype=object)])
    side_h = np.concatenate([np.concatenate([tags, tags])[valid], np.array(cap_h, dtype=object)])
    return side_g, side_h


def trim_overlap(V, H, real):
    if len(V) == 0 or len(real) == 0: return V, H
    qi, ti = shapely.STRtree(real).query(V, predicate="dwithin", distance=OVERLAP_BUF)
    hit = defaultdict(list)
    for q, t in zip(qi.tolist(), ti.tolist()): hit[q].append(t)
    out_g, out_h = [], []
    for i, g in enumerate(V):
        if i not in hit:
            out_g.append(g)
            out_h.append(H[i])
            continue
        cover = shapely.buffer(shapely.union_all(real[hit[i]]), OVERLAP_BUF, quad_segs=2)
        for part in shapely.get_parts(shapely.difference(g, cover)):
            if part.geom_type == "LineString" and part.length >= 3.0:
                out_g.append(part)
                out_h.append(H[i])
    return np.array(out_g, dtype=object), np.array(out_h, dtype=object)


def junction_rays(rg, rhw):
    if len(rg) == 0: return np.array([], dtype=object), np.array([], dtype=object)
    a, b = endpoints(rg)
    ids, _ = pd.factorize(node_keys(np.vstack([a, b])))
    n = len(rg)
    leg_chain = np.r_[np.arange(n), np.arange(n)]
    leg_at_end = np.r_[np.zeros(n, dtype=bool), np.ones(n, dtype=bool)]
    order = np.argsort(ids, kind="stable")
    sid = ids[order]
    starts = np.r_[0, np.flatnonzero(sid[1:] != sid[:-1]) + 1]
    sizes = np.diff(np.r_[starts, len(sid)])
    base = np.array([str(h).split("#")[0] for h in rhw], dtype=object)
    offs = np.array([ROAD[h][0] if h in ROAD else 6.0 for h in base], dtype=float)
    clens = np.asarray(shapely.length(rg), dtype=float)
    ray_g, ray_h = [], []
    for st, sz in zip(starts.tolist(), sizes.tolist()):
        if sz < 3: continue
        legs = order[st:st + sz].tolist()
        rmax = float(max(offs[leg_chain[leg]] for leg in legs))
        for leg in legs:
            ci = leg_chain[leg]
            if base[ci] not in ZEBRA_CLASSES: continue
            clen = clens[ci]
            for sb in ZEBRA_SETBACKS_M:
                d = rmax + sb
                if clen < d + 4.0: continue
                pos = clen - d if leg_at_end[leg] else d
                c0 = shapely.get_coordinates(shapely.line_interpolate_point(rg[ci], pos))
                ca = shapely.get_coordinates(shapely.line_interpolate_point(rg[ci], max(0.0, pos - 1.0)))
                cb = shapely.get_coordinates(shapely.line_interpolate_point(rg[ci], min(clen, pos + 1.0)))
                tan = (cb - ca)[0]
                ln = float(np.hypot(*tan))
                if ln < 1e-6: continue
                tan = tan / ln
                nrm = np.array([-tan[1], tan[0]])
                reach = float(offs[ci] + ZEBRA_REACH_M)
                p1 = c0[0] - nrm * reach
                p2 = c0[0] + nrm * reach
                ray_g.append(shapely.linestrings([p1, p2]))
                ray_h.append(rhw[ci])
    if not ray_g: return np.array([], dtype=object), np.array([], dtype=object)
    return np.array(ray_g, dtype=object), np.array(ray_h, dtype=object)


def prep_buildings(gdf, crs):
    empty = np.array([], dtype=object)
    if gdf is None or len(gdf) == 0: return empty
    try:
        gdf = gdf.to_crs(crs)
        if "building" in gdf.columns:
            gdf = gdf[~gdf["building"].fillna("").astype(str).str.lower().isin(NON_BLOCKING_BUILDINGS)]
        geoms = gdf.geometry.to_numpy()
        geoms = geoms[~shapely.is_missing(geoms)]
        geoms = shapely.make_valid(geoms)
        geoms = shapely.get_parts(geoms)
        geoms = geoms[shapely.get_type_id(geoms) == 3]
        geoms = geoms[shapely.area(geoms) >= MIN_BUILDING_AREA_M2]
        geoms = shapely.buffer(geoms, -BUILDING_SHRINK_M, quad_segs=2)
        geoms = geoms[~shapely.is_empty(geoms)]
        geoms = shapely.get_parts(geoms)
        geoms = geoms[shapely.get_type_id(geoms) == 3]
        return geoms.astype(object)
    except Exception: return empty


def prep_areas(gdf, crs):
    empty = np.array([], dtype=object)
    if gdf is None or len(gdf) == 0: return empty
    try:
        gdf = gdf.to_crs(crs)
        geoms = gdf.geometry.to_numpy()
        geoms = geoms[~shapely.is_missing(geoms)]
        geoms = shapely.make_valid(geoms)
        geoms = shapely.get_parts(geoms)
        geoms = geoms[shapely.get_type_id(geoms) == 3]
        return geoms[~shapely.is_empty(geoms)].astype(object)
    except Exception: return empty


def area_fraction(lines, areas):
    lines = np.asarray(lines, dtype=object)
    out = np.zeros(len(lines), dtype=float)
    if len(lines) == 0 or len(areas) == 0: return out
    length = np.maximum(np.asarray(shapely.length(lines), dtype=float), 1e-6)
    qi, ti = shapely.STRtree(areas).query(lines, predicate="intersects")
    if len(qi) == 0: return out
    inter = np.asarray(shapely.length(shapely.intersection(lines[qi], areas[ti])), dtype=float)
    np.add.at(out, qi, inter)
    return np.clip(out / length, 0.0, 1.0)


class Obstacles:
    def __init__(self, buildings, roads):
        self.b = np.asarray(buildings, dtype=object)
        self.r = np.asarray(roads, dtype=object)
        self.bt = shapely.STRtree(self.b) if len(self.b) else None
        self.rt = shapely.STRtree(self.r) if len(self.r) else None

    def building_len(self, links):
        out = np.zeros(len(links), dtype=float)
        if self.bt is None or len(links) == 0: return out
        idx = np.flatnonzero(np.asarray(shapely.length(links)) > 0.05)
        if len(idx) == 0: return out
        qi, ti = self.bt.query(links[idx], predicate="intersects")
        if len(qi):
            inter = shapely.intersection(links[idx][qi], self.b[ti])
            np.add.at(out, idx[qi], np.asarray(shapely.length(inter), dtype=float))
        return out

    def road_dist(self, links):
        out = np.full(len(links), np.inf, dtype=float)
        if self.rt is None or len(links) == 0: return out
        mid = shapely.line_interpolate_point(np.asarray(links, dtype=object), 0.5, normalized=True)
        pairs, dist = self.rt.query_nearest(mid, all_matches=False, return_distance=True)
        out[pairs[0]] = dist
        return out

    def road_hits(self, links):
        out = np.zeros(len(links), dtype=int)
        if self.rt is None or len(links) == 0: return out
        idx = np.flatnonzero(np.asarray(shapely.length(links)) > 0.05)
        if len(idx) == 0: return out
        qi, _ = self.rt.query(links[idx], predicate="crosses")
        if len(qi): np.add.at(out, idx[qi], 1)
        return out


class Lines:
    def __init__(self, geoms, kind, mult, pen):
        self.g = np.asarray(geoms, dtype=object)
        self.kind = np.asarray(kind, dtype=np.int8)
        self.mult = np.asarray(mult, dtype=float)
        self.pen = np.asarray(pen, dtype=float)
        self.safe = np.asarray([], dtype=bool)
        self.tier = np.asarray([], dtype=np.int8)

    def nodes(self):
        a, b = endpoints(self.g)
        ids, _ = pd.factorize(node_keys(np.vstack([a, b])))
        return a, b, ids[: len(self.g)], ids[len(self.g):], ids.max() + 1 if len(ids) else 0

    def components(self):
        a, b, u, v, nn = self.nodes()
        mat = coo_matrix((np.ones(len(u)), (u, v)), shape=(nn, nn))
        _, lab = connected_components(mat, directed=False)
        return lab, u, v

    def add(self, geoms, kind, mult, pen, safe=None, tier=None):
        k = len(geoms)
        if k == 0: return
        geoms = np.asarray(geoms, dtype=object)
        def expand(value, dtype=float):
            arr = np.asarray(value, dtype=dtype)
            if arr.ndim == 0: return np.full(k, arr.item(), dtype=dtype)
            arr = arr.reshape(-1)
            if len(arr) != k: raise ValueError(f"Expected {k}, got {len(arr)}")
            return arr
        lengths = np.asarray(shapely.length(geoms), dtype=float)
        if safe is None:
            if kind == K_LINK: safe_values = lengths <= SAFE_LINK_MAX_M
            elif kind in (K_VIRTUAL, K_CROSS, K_CUT): safe_values = np.ones(k, dtype=bool)
            else: safe_values = np.zeros(k, dtype=bool)
        else: safe_values = expand(safe, bool)
        if tier is None: tier_values = np.where(safe_values, T_SIDEWALK, T_OFFROAD).astype(np.int8)
        else:
            tier_values = expand(tier, int).astype(np.int8)
            safe_values = tier_values <= RELIABLE_MAX_TIER
        self.tier = np.concatenate([self.tier, tier_values])
        self.g = np.concatenate([self.g, geoms])
        self.kind = np.concatenate([self.kind, np.full(k, kind, dtype=np.int8)])
        self.mult = np.concatenate([self.mult, expand(mult, float)])
        self.pen = np.concatenate([self.pen, expand(pen, float)])
        self.safe = np.concatenate([self.safe, safe_values])

    def drop(self, mask):
        keep = ~np.asarray(mask, dtype=bool)
        self.g, self.kind, self.mult = self.g[keep], self.kind[keep], self.mult[keep]
        self.pen, self.safe = self.pen[keep], self.safe[keep]
        self.tier = self.tier[keep]

    def split(self, reqs):
        coord_of = {}
        if not reqs: return coord_of
        keep = np.ones(len(self.g), dtype=bool)
        ng, nk, nm, npn, nsafe, ntier = [], [], [], [], [], []
        for li, lst in reqs.items():
            keep[li] = False
            c = shapely.get_coordinates(self.g[li])
            cum = np.r_[0.0, np.cumsum(np.hypot(*np.diff(c, axis=0).T))]
            length = cum[-1]
            cuts = []
            for d, rid in sorted(lst):
                if cuts and d - cuts[-1][0] < 0.1: coord_of[rid] = cuts[-1][1]; continue
                xy = np.array([np.interp(d, cum, c[:, 0]), np.interp(d, cum, c[:, 1])])
                cuts.append((d, xy)); coord_of[rid] = xy
            prev_d, prev_xy = 0.0, c[0]
            for d, xy in cuts + [(length, c[-1])]:
                mid = c[(cum > prev_d + 1e-6) & (cum < d - 1e-6)]
                ng.append(shapely.linestrings(np.vstack([prev_xy, mid, xy])))
                nk.append(self.kind[li]); nm.append(self.mult[li]); npn.append(self.pen[li]); nsafe.append(self.safe[li]); ntier.append(self.tier[li])
                prev_d, prev_xy = d, xy
        self.g = np.concatenate([self.g[keep], np.array(ng, dtype=object)])
        self.kind = np.concatenate([self.kind[keep], np.array(nk, dtype=np.int8)])
        self.mult = np.concatenate([self.mult[keep], np.array(nm)])
        self.pen = np.concatenate([self.pen[keep], np.array(npn)])
        self.safe = np.concatenate([self.safe[keep], np.array(nsafe, dtype=bool)])
        self.tier = np.concatenate([self.tier[keep], np.array(ntier, dtype=np.int8)])
        return coord_of


LINK_STATS = {"building_rejected": 0}


def connect(L, pts, own_line, own_comp, line_comp, maxd, per, obs=None, target_comp=None, free_pts=None):
    """free_pts (v31): bool per point. True = the point belongs to a sheltered line
    (skywalk). Its link may cross building footprints (it starts inside one) and the
    link is treated as reliable."""
    sn = np.flatnonzero(np.isin(L.kind, SNAPPABLE))
    if len(pts) == 0 or len(sn) == 0: return 0
    tree = shapely.STRtree(L.g[sn])
    pp = shapely.points(pts)
    qi, ti = tree.query(pp, predicate="dwithin", distance=maxd)
    tl = sn[ti]
    ok = np.ones(len(qi), dtype=bool)
    if own_line is not None: ok &= tl != own_line[qi]
    if own_comp is not None: ok &= line_comp[tl] != own_comp[qi]
    if target_comp is not None: ok &= line_comp[tl] == target_comp
    qi, tl = qi[ok], tl[ok]
    if len(qi) == 0: return 0

    d = np.asarray(shapely.distance(pp[qi], L.g[tl]), dtype=float)
    o = np.lexsort((d, qi))
    qi, tl, d = qi[o], tl[o], d[o]
    first = np.r_[0, np.flatnonzero(qi[1:] != qi[:-1]) + 1]
    run_len = np.diff(np.r_[first, len(qi)])
    rank = np.arange(len(qi)) - np.repeat(first, run_len)
    sel = rank < LINK_CANDIDATES
    qi, tl, d = qi[sel], tl[sel], d[sel]

    tgt_geom = L.g[tl]
    along = np.asarray(shapely.line_locate_point(tgt_geom, pp[qi]), dtype=float)
    length = np.asarray(shapely.length(tgt_geom), dtype=float)
    sa, sb = endpoints(tgt_geom)
    near_pt = shapely.get_coordinates(shapely.line_interpolate_point(tgt_geom, along))
    vtol = np.minimum(VERTEX_SNAP_M, 0.5 * length)
    to_start = along <= vtol
    to_end = ((length - along) <= vtol) & ~to_start
    land = near_pt.copy()
    land[to_start] = sa[to_start]
    land[to_end] = sb[to_end]

    cand = shapely.linestrings(np.stack([pts[qi], land], axis=1))
    llen = np.asarray(shapely.length(cand), dtype=float)
    if obs is not None:
        blen = obs.building_len(cand)
        rhit = obs.road_hits(cand)
    else:
        blen = np.zeros(len(cand))
        rhit = np.zeros(len(cand), dtype=int)
    if free_pts is not None:
        blen = np.where(free_pts[qi], 0.0, blen)

    score = (llen + ROAD_CROSS_LINK_PEN_M * rhit + np.where(L.kind[tl] == K_SERVICE, SERVICE_TARGET_PEN_M, 0.0)
             - np.where(to_start | to_end, VERTEX_BONUS_M, 0.0))
    LINK_STATS["building_rejected"] += int(np.count_nonzero(blen > BUILDING_TOL_M))
    score[blen > BUILDING_TOL_M] = np.inf
    fin = np.flatnonzero(np.isfinite(score))
    if len(fin) == 0: return 0

    key = qi if per == "point" else own_comp[qi]
    pick = fin[argmin_by(key[fin], score[fin])]

    qi, tl = qi[pick], tl[pick]
    along, rhit = along[pick], rhit[pick]
    to_start, to_end = to_start[pick], to_end[pick]
    sa, sb = sa[pick], sb[pick]
    sky = free_pts[qi] if free_pts is not None else np.zeros(len(qi), dtype=bool)

    reqs, targets = {}, []
    for r in range(len(qi)):
        if to_start[r]: targets.append(("xy", sa[r]))
        elif to_end[r]: targets.append(("xy", sb[r]))
        else:
            reqs.setdefault(int(tl[r]), []).append((float(along[r]), r))
            targets.append(("req", r))
    coord_of = L.split(reqs)

    conn = []
    for r, q in enumerate(qi):
        kind, val = targets[r]
        tgt = val if kind == "xy" else coord_of[val]
        conn.append(shapely.linestrings([pts[q], tgt]))
    conn = np.asarray(conn, dtype=object)

    link_lengths = np.asarray(shapely.length(conn), dtype=float)
    long_link = link_lengths > SAFE_LINK_MAX_M
    crosses_road = rhit > 0
    far_from_road = obs.road_dist(conn) > ROAD_ADJACENT_M if obs is not None else np.zeros(len(conn), dtype=bool)
    unreliable = (long_link | crosses_road | far_from_road) & ~sky
    link_mult = np.where(unreliable, LONG_LINK_MULT, 1.0)
    link_pen = (np.where(unreliable, LONG_LINK_PENALTY_M, 0.0) + LINK_ROUTE_ROAD_PEN_M * rhit)
    link_tier = np.where(far_from_road, T_TRAIL, np.where(long_link | crosses_road, T_OFFROAD, T_ROADSIDE))
    link_tier = np.where(sky, T_SIDEWALK, link_tier)
    L.add(conn, K_LINK, link_mult, link_pen, tier=link_tier)
    return len(conn)


def attach_points(L, pts, maxd):
    out = np.full((len(pts), 2), np.nan)
    sn = np.flatnonzero(np.isin(L.kind, (K_REAL, K_VIRTUAL)))
    if len(pts) == 0 or len(sn) == 0: return out
    tree = shapely.STRtree(L.g[sn])
    pp = shapely.points(pts)
    qi, ti = tree.query(pp, predicate="dwithin", distance=maxd)
    if len(qi) == 0: return out
    tl = sn[ti]
    d = shapely.distance(pp[qi], L.g[tl]) + np.where(L.safe[tl], 0.0, 6.0)
    pick = argmin_by(qi, d)
    qi, tl = qi[pick], tl[pick]
    along = shapely.line_locate_point(L.g[tl], pp[qi])
    length = shapely.length(L.g[tl])
    sa, sb = endpoints(L.g[tl])
    reqs, tgt = {}, []
    for r, (dd, ln) in enumerate(zip(along, length)):
        if dd < 0.05: tgt.append(("xy", sa[r]))
        elif dd > ln - 0.05: tgt.append(("xy", sb[r]))
        else:
            reqs.setdefault(int(tl[r]), []).append((float(dd), r))
            tgt.append(("req", r))
    coord_of = L.split(reqs)
    for r, q in enumerate(qi):
        kind, val = tgt[r]
        out[q] = val if kind == "xy" else coord_of[val]
    return out


def attach_crossings(L, geoms, hws):
    n = len(geoms)
    if n == 0: return None
    a, b = endpoints(geoms)
    snapped = attach_points(L, np.vstack([a, b]), CROSS_ATTACH_M)
    pa, pb = snapped[:n], snapped[n:]
    d = np.hypot(*(pa - pb).T)
    ok = ~np.isnan(d) & (d >= 1.5) & (d <= 60.0)
    if not ok.any(): return None
    pa, pb, hws = pa[ok], pb[ok], np.asarray(hws, dtype=object)[ok]
    ka, kb = node_keys(pa), node_keys(pb)
    pairs = np.stack([np.minimum(ka, kb), np.maximum(ka, kb)], axis=1)
    _, first = np.unique(pairs, axis=0, return_index=True)
    first = np.sort(first)
    pa, pb, hws = pa[first], pb[first], hws[first]
    return shapely.linestrings(np.stack([pa, pb], axis=1)), hws


def zebra_from_rays(L, rays, hws):
    n = len(rays)
    sn = np.flatnonzero(np.isin(L.kind, (K_REAL, K_VIRTUAL)))
    if n == 0 or len(sn) == 0: return None
    side = L.g[sn]
    ri, si = shapely.STRtree(side).query(rays, predicate="intersects")
    if len(ri) == 0: return None
    co, gi = shapely.get_coordinates(shapely.intersection(rays[ri], side[si]), return_index=True)
    if len(co) == 0: return None
    r = ri[gi]
    a, b = endpoints(rays)
    c = 0.5 * (a + b)
    nrm = (b - a) / np.maximum(np.hypot(*(b - a).T), 1e-9)[:, None]
    u = ((co - c[r]) * nrm[r]).sum(axis=1)
    pa = np.full((n, 2), np.nan)
    pb = np.full((n, 2), np.nan)
    for sign, out in ((1.0, pa), (-1.0, pb)):
        idx = np.flatnonzero(sign * u >= 0.5)
        if len(idx) == 0: continue
        pick = idx[argmin_by(r[idx], sign * u[idx])]
        out[r[pick]] = co[pick]
    d = np.hypot(*(pa - pb).T)
    ok = ~np.isnan(d) & (d >= 3.0) & (d <= 60.0)
    if not ok.any(): return None
    return (shapely.linestrings(np.stack([pa[ok], pb[ok]], axis=1)), np.asarray(hws, dtype=object)[ok])


def node_crossings(L):
    tree = shapely.STRtree(L.g)
    qi, ti = tree.query(L.g, predicate="intersects")
    keep = qi < ti
    qi, ti = qi[keep], ti[keep]
    # v31: sheltered lines (skywalk / station pathways) are elevated or indoor.
    # Their 2-D geometry crossing a street-level line is NOT a junction.
    sh = np.isin(L.kind, SHELTERED_KINDS)
    same_level = sh[qi] == sh[ti]
    qi, ti = qi[same_level], ti[same_level]
    if len(qi) == 0: return 0
    co, gi = shapely.get_coordinates(shapely.intersection(L.g[qi], L.g[ti]), return_index=True)
    if len(co) == 0: return 0
    pts = shapely.points(co)
    reqs, rid = {}, 0
    for line in (qi[gi], ti[gi]):
        d = shapely.line_locate_point(L.g[line], pts)
        ln = shapely.length(L.g[line])
        ok = (d > 0.05) & (d < ln - 0.05)
        for li, dd in zip(line[ok].tolist(), d[ok].tolist()):
            reqs.setdefault(li, []).append((dd, rid))
            rid += 1
    L.split(reqs)
    return len(reqs)


def classify_crossings(L, roads, tags):
    vi = np.flatnonzero(L.kind == K_VIRTUAL)
    if len(vi) == 0 or len(roads) == 0: return 0
    base = np.array([str(t).split("#")[0] for t in tags], dtype=object)
    ei, ri = shapely.STRtree(roads).query(L.g[vi], predicate="intersects")
    if len(ei) == 0: return 0
    n = len(vi)
    mult, pen, safe, hit = np.ones(n), np.zeros(n), np.ones(n, dtype=bool), np.zeros(n, dtype=bool)
    hit[ei] = True
    np.maximum.at(mult, ei, np.array([ROAD[b][2] for b in base[ri]]))
    np.add.at(pen, ei, np.array([ROAD[b][3] for b in base[ri]]))
    np.logical_and.at(safe, ei, np.isin(base[ri], list(SAFE_CROSSING_HIGHWAYS)))
    sel = vi[hit]
    L.kind[sel] = K_CROSS
    L.mult[sel] = mult[hit]
    L.pen[sel] = pen[hit]
    L.safe[sel] = safe[hit]
    L.tier[sel] = np.where(safe[hit], T_SIDEWALK, T_OFFROAD)
    return len(sel)


def prune_spurs(L):
    total = 0
    for _ in range(3):
        a, b, u, v, nn = L.nodes()
        deg = np.bincount(np.r_[u, v], minlength=nn)
        dead = ((L.kind == K_VIRTUAL) & (shapely.length(L.g) <= SPUR_MAX_M) & ((deg[u] == 1) | (deg[v] == 1)))
        if not dead.any(): break
        L.drop(dead)
        total += int(dead.sum())
    return total


def noding(L, obs=None):
    a, b, u, v, nn = L.nodes()
    deg = np.bincount(np.r_[u, v], minlength=nn)
    ends_pts, ends_line = [], []
    for ends, ids in ((a, u), (b, v)):
        m = deg[ids] == 1
        ends_pts.append(ends[m])
        ends_line.append(np.flatnonzero(m))
    pts = np.vstack(ends_pts)
    own = np.concatenate(ends_line)
    free = L.kind[own] == K_SKYWALK

    n1 = connect(L, pts, own, None, None, END_SNAP, "point", obs, free_pts=free)
    print(f"  loose ends joined: {n1:,}")

    for radius in LINK_RADII:
        for rnd in range(8):
            lab, u, v = L.components()
            sizes = np.bincount(lab[u])
            giant = sizes.argmax()
            a, b, _, _, _ = L.nodes()
            ln = np.flatnonzero(lab[u] != giant)
            if len(ln) == 0: break
            pts = np.vstack([a[ln], b[ln]])
            pcomp = np.concatenate([lab[u][ln], lab[v][ln]])
            line_comp = lab[u]
            free = np.tile(L.kind[ln] == K_SKYWALK, 2)
            done = connect(L, pts, None, pcomp, line_comp, radius, "comp", obs, target_comp=giant, free_pts=free)
            if done == 0: done = connect(L, pts, None, pcomp, line_comp, radius, "comp", obs, free_pts=free)
            print(f"  island links r={radius:.0f}m round {rnd + 1}: {done:,}")
            if done == 0: break

    lab, u, v = L.components()
    left = len(np.unique(lab[u])) - 1
    print(f"  links rejected for crossing a building: {LINK_STATS['building_rejected']:,}")
    print(f"  islands left unconnected: {left:,}")
    return L


def finalize(L, crs):
    a, b, u, v, nn = L.nodes()
    keep = u != v
    u, v = u[keep], v[keep]
    g = L.g[keep]
    allxy = np.vstack([a, b])
    ida = pd.factorize(node_keys(np.vstack([a, b])))[0]
    _, first = np.unique(ida, return_index=True)
    nxy = allxy[first]
    length = shapely.length(g)
    coords, gi = shapely.get_coordinates(g, return_index=True)
    offsets = np.r_[0, np.cumsum(np.bincount(gi, minlength=len(g)))]
    return dict(
        nx=nxy[:, 0], ny=nxy[:, 1], u=u, v=v, length=length,
        w=length * L.mult[keep] + L.pen[keep],
        mult=L.mult[keep], penalty=L.pen[keep], kind=L.kind[keep], safe=L.safe[keep], tier=L.tier[keep],
        coords=coords, offsets=offsets, crs=CRS.from_user_input(crs).to_wkt(),
    )


def build_network(edges, buildings=None, parking=None):
    t0 = time.time()
    def lap(msg): print(f"[{time.time() - t0:6.1f}s] {msg}")
    crs = edges.estimate_utm_crs() if edges.crs.is_geographic else edges.crs
    m = edges.to_crs(crs)
    cls, hw, service, sidewalk, keep, private, footway = classify(m)
    shelter = shelter_mask(m, hw)                      # v31
    geoms = m.geometry.to_numpy()[keep]
    cls, hw, service, sidewalk = cls[keep], hw[keep], service[keep], sidewalk[keep]
    private, footway = private[keep], footway[keep]
    shelter = shelter[keep]
    lap(f"{len(geoms):,} ways kept")

    pieces, way = split_at_junctions(geoms)
    pcls, phw, psv, psidewalk = cls[way], hw[way], service[way], sidewalk[way]
    pprivate, pfootway = private[way], footway[way]
    pshelter = shelter[way]

    ped = pcls == "ped"
    real_g = shapely.simplify(pieces[ped], REAL_SIMPLIFY)
    real_hw = phw[ped]
    real_private = pprivate[ped]
    real_footway = pfootway[ped]
    real_shelter = pshelter[ped]
    cross = pcls == "cross"
    cross_g = shapely.simplify(pieces[cross], REAL_SIMPLIFY)
    sv = pcls == "service"
    sv_g = shapely.simplify(pieces[sv], REAL_SIMPLIFY)
    sv_private = pprivate[sv]
    sv_kind = psv[sv]
    sv_mult = np.array([1.2 if s in ("driveway", "parking_aisle") else 1.5 for s in psv[sv]])

    road = pcls == "road"
    rg, rhw, rsw = pieces[road], phw[road], psidewalk[road]
    table = junction_table(rg, rhw)
    strands, shw, ssw = strand_merge(rg, rhw, rsw)
    strands = shapely.simplify(strands, ROAD_SIMPLIFY)
    okc = shapely.length(strands) >= 6.0
    strands, shw, ssw = strands[okc], shw[okc], ssw[okc]
    lap(f"{len(strands):,} road strands")

    bld = prep_buildings(buildings, crs)
    obs = Obstacles(bld, strands)
    lap(f"{len(bld):,} building footprints loaded")

    lots = prep_areas(parking, crs)
    lap(f"{len(lots):,} parking-lot polygons loaded")

    road_dist = sampled_distance_to_roads(real_g, strands)
    near_road = road_dist <= ROAD_ADJACENT_M
    real_in_lot = area_fraction(real_g, lots) >= PARKING_FRACTION
    is_trail_type = np.isin(real_hw, list(TRAIL_HW_TIER3))

    real_tier = np.full(len(real_g), T_OFFROAD, dtype=np.int8)
    real_tier[is_trail_type & (road_dist > TRAIL_FAR_M)] = T_TRAIL
    real_tier[near_road] = T_ROADSIDE
    real_tier[road_dist <= SIDEWALK_NEAR_M] = T_SIDEWALK
    real_tier[np.char.lower(real_footway.astype(str)) == "sidewalk"] = T_SIDEWALK
    real_tier[real_in_lot & (road_dist > SIDEWALK_NEAR_M)] = T_TRAIL
    real_tier[real_private] = T_TRAIL
    # v31: sheltered ways are always reliable, regardless of distance-to-road / lots / access tags
    real_tier[real_shelter] = T_SIDEWALK
    real_safe = real_tier <= RELIABLE_MAX_TIER
    near_road = near_road | (real_tier == T_SIDEWALK)

    real_mult = np.full(len(real_g), OFFROAD_PATH_MULT, dtype=float)
    real_mult[real_safe] = ROAD_ADJACENT_REAL_MULT
    real_mult[real_hw == "steps"] = STEP_PATH_MULT
    real_mult[real_hw == "cycleway"] = np.where(near_road[real_hw == "cycleway"], 1.15, OFFROAD_PATH_MULT)
    real_mult[real_hw == "track"] = OFFROAD_PATH_MULT * 1.15
    for t in range(4):
        lap(f"  pedestrian ways tier {t} ({TIER_NAMES[t]}): {int(np.count_nonzero(real_tier == t)):,}")
    lap(f"  sheltered ways (skywalk/indoor/covered): {int(np.count_nonzero(real_shelter)):,}")

    no_sidewalk = np.isin(np.char.lower(ssw.astype(str)), ["no", "none", "separate"])
    tags = np.array([f"{h}#s" if ns else h for h, ns in zip(shw, no_sidewalk)], dtype=object)

    side_g, side_h = strand_sidewalks(strands, tags, table)
    lap(f"{len(side_g):,} virtual sidewalk lines")

    MAJOR_ROADS = {"primary", "secondary", "trunk"}
    keep_virtual = np.array([str(h).split("#")[0] not in MAJOR_ROADS for h in side_h], dtype=bool)
    side_g = side_g[keep_virtual]
    side_h = side_h[keep_virtual]
    lap(f"{len(side_g):,} virtual sidewalks after removing major roads")

    # v31: a skywalk over a street must not delete the street's virtual sidewalks
    side_g, side_h = trim_overlap(side_g, side_h, real_g[real_safe & ~real_shelter])
    lap(f"virtual pieces after trim: {len(side_g):,}")

    L = Lines([], [], [], [])
    L.add(real_g[~real_shelter], K_REAL, real_mult[~real_shelter], 0.0, tier=real_tier[~real_shelter])
    L.add(real_g[real_shelter], K_SKYWALK, 1.0, 0.0, tier=T_SIDEWALK)

    sv_dist = sampled_distance_to_roads(sv_g, strands)
    sv_in_lot = area_fraction(sv_g, lots) >= PARKING_FRACTION
    sv_tier = np.full(len(sv_g), T_OFFROAD, dtype=np.int8)
    sv_tier[sv_dist <= ROAD_ADJACENT_M] = T_ROADSIDE
    sv_tier[(sv_kind == "parking_aisle") | sv_in_lot] = T_TRAIL
    sv_tier[sv_private] = T_TRAIL
    L.add(sv_g, K_SERVICE, sv_mult, 0.0, tier=sv_tier)

    side_shoulder = np.array([str(h).endswith("#s") for h in side_h], dtype=bool)
    side_base = np.array([str(h).split("#")[0] for h in side_h], dtype=object)
    side_mult = np.array([ROAD[h][1] for h in side_base], dtype=float)
    side_mult[side_shoulder] *= SHOULDER_MULT
    side_tier = np.where(side_shoulder, np.where(np.isin(side_base, list(SHOULDER_SAFE_HIGHWAYS)), T_ROADSIDE, T_OFFROAD), T_SIDEWALK)
    L.add(side_g, K_VIRTUAL, side_mult, 0.0, tier=side_tier)
    L.add(cross_g, K_CROSS, 1.0, 3.0, tier=T_SIDEWALK)

    zebra_rays = junction_rays(rg, rhw)
    if len(zebra_rays[0]) > 0:
        zebra = zebra_from_rays(L, *zebra_rays)
        if zebra is not None:
            attached = attach_crossings(L, *zebra)
            if attached is not None:
                zg, zh = attached
                zbase = np.array([str(h).split("#")[0] for h in zh], dtype=object)
                L.add(zg, K_CROSS, np.array([ROAD[h][2] for h in zbase]), np.array([ROAD[h][3] for h in zbase]), safe=np.isin(zbase, list(SAFE_CROSSING_HIGHWAYS)))
                lap(f"zebra crossings added: {len(zg):,}")

    # ── v30 ── station internals ─────────────────────────────────────────────
    station_data = load_gtfs_station_data(GTFS_DIR)
    build_station_subgraph(L, station_data, crs)
    lap("station subgraph done")

    n_cut = node_crossings(L)
    n_cross = classify_crossings(L, strands, tags)
    n_spur = prune_spurs(L)
    lap(f"noded {n_cut:,} lines; {n_cross:,} road crossings; {n_spur:,} stubs pruned")
    lap(f"{len(L.g):,} lines assembled; noding...")

    L = noding(L, obs)
    lap("noding done")
    data = finalize(L, crs)
    lap(f"graph: {len(data['nx']):,} nodes, {len(data['u']):,} edges")
    return data


def load():
    stamp = os.path.getmtime(PBF)
    gtfs = _gtfs_stamps()
    if os.path.exists(CACHE):
        with open(CACHE, "rb") as f:
            c = pickle.load(f)
        if (c.get("stamp") == stamp
                and c.get("version") == BUILD_VERSION
                and c.get("gtfs_stamps") == gtfs):
            print("Loaded cached graph.")
            return c
    import pyrosm
    print(f"Reading {PBF}...")
    osm = pyrosm.OSM(PBF)
    edges = osm.get_network(
        network_type="all",
        extra_attributes=["foot", "access", "footway", "service", "sidewalk",
                          "covered", "indoor", "tunnel", "name", "bridge", "layer"],   # v31: shelter tags
    )
    buildings = None
    try: buildings = osm.get_buildings()
    except Exception: pass
    parking = None
    try:
        parking = osm.get_data_by_custom_criteria(
            custom_filter={"amenity": ["parking"]}, filter_type="keep",
            keep_nodes=False, keep_ways=True, keep_relations=True)
    except Exception as exc:
        print(f"  (parking lots not loaded: {exc})")
    data = build_network(edges, buildings, parking)
    data["stamp"], data["version"], data["gtfs_stamps"] = stamp, BUILD_VERSION, gtfs
    with open(CACHE, "wb") as f: pickle.dump(data, f, protocol=pickle.HIGHEST_PROTOCOL)
    return data


# ── Routing Engine ──────────────────────────────────────────────────────────────────
def init(data=None):
    global g, comp, giant
    global NX, NY, U, V, LENGTH, W, BASE_MULT, BASE_PEN, KIND, SAFE, TIER, COORDS, OFFSETS
    global FWD, INV, ALL_IDS, ALL_TREE, MAIN_IDS, MAIN_TREE
    global SAFE_MAIN_IDS, SAFE_MAIN_TREE

    load_stops()
    load_debug_paths()

    D = data if data is not None else load()
    NX, NY, U, V = D["nx"], D["ny"], D["u"], D["v"]
    LENGTH = np.asarray(D["length"], dtype=float)
    KIND = np.asarray(D["kind"], dtype=np.int8)
    BASE_MULT = np.asarray(D.get("mult", np.ones(len(LENGTH))), dtype=float)
    BASE_PEN = np.asarray(D.get("penalty", np.zeros(len(LENGTH))), dtype=float)
    SAFE = np.asarray(D.get("safe", np.isin(KIND, [K_VIRTUAL, K_CROSS, K_CUT])), dtype=bool)
    TIER = np.asarray(D["tier"], dtype=np.int8) if "tier" in D else np.where(SAFE, T_SIDEWALK, T_OFFROAD).astype(np.int8)
    SAFE = TIER <= RELIABLE_MAX_TIER
    W = LENGTH * BASE_MULT * (1.0 + TIER_EXTRA[TIER]) + BASE_PEN
    COORDS, OFFSETS = D["coords"], D["offsets"]
    crs = CRS.from_wkt(D["crs"])
    FWD = Transformer.from_crs(4326, crs, always_xy=True)
    INV = Transformer.from_crs(crs, 4326, always_xy=True)
    print("Building routing graph...")
    g = ig.Graph(n=len(NX), edges=np.column_stack((U, V)).tolist(), directed=False)
    g.es["w"] = W.tolist()
    comp = np.asarray(g.connected_components().membership)
    deg = np.asarray(g.degree())
    giant = int(np.bincount(comp[deg > 0]).argmax()) if np.any(deg > 0) else 0
    counts = np.diff(OFFSETS)
    # v31: skywalks are routable but never snap targets (see SNAP_QUERY_KINDS)
    snappable = np.isin(KIND, SNAP_QUERY_KINDS) & (counts >= 2)
    ids = np.flatnonzero(snappable)
    gi = np.repeat(np.arange(len(U)), counts)
    mask = snappable[gi]
    lines = shapely.linestrings(COORDS[mask], indices=np.repeat(np.arange(len(ids)), counts[ids]))
    in_main = comp[U[ids]] == giant
    ALL_IDS, ALL_TREE = ids, shapely.STRtree(lines) if len(ids) else None
    MAIN_IDS = ids[in_main]
    MAIN_TREE = shapely.STRtree(lines[in_main]) if np.any(in_main) else None
    safe_edges = np.column_stack((U[SAFE], V[SAFE])).tolist()
    g_safe = ig.Graph(n=len(NX), edges=safe_edges, directed=False)
    safe_comp = np.asarray(g_safe.connected_components().membership)
    safe_deg = np.asarray(g_safe.degree())
    safe_giant = int(np.bincount(safe_comp[safe_deg > 0]).argmax()) if np.any(safe_deg > 0) else 0
    del g_safe
    safe_snappable = SAFE[ids]
    safe_ids = ids[safe_snappable]
    safe_lines = lines[safe_snappable]
    in_safe_main = safe_comp[U[safe_ids]] == safe_giant if len(safe_ids) else np.zeros(0, dtype=bool)
    SAFE_MAIN_IDS = safe_ids[in_safe_main]
    SAFE_MAIN_TREE = shapely.STRtree(safe_lines[in_safe_main]) if np.any(in_safe_main) else None
    sky = KIND == K_SKYWALK
    if sky.any():
        print(f"Skywalk edges: {int(sky.sum()):,} "
              f"({int((comp[U[sky]] == giant).sum()):,} in main network)")
    print(f"Ready. {len(ids):,} clickable segments ({len(MAIN_IDS):,} main).")
    init_risk()


def _arr(x, code):
    a = array(code)
    a.frombytes(np.ascontiguousarray(x, dtype=np.float64 if code == "d" else np.int64).tobytes())
    return a


def init_risk():
    global RISK_WL, NXL, NYL, H_TO, H_DEP, H_ARR, ADJ_PTR, ADJ_H
    global ISX, EUX, EUY, EVX, EVY
    RISK_W.clear()
    extra = TIER_EXTRA[TIER]
    for lam in LAMBDAS:
        RISK_W.append(LENGTH * BASE_MULT * (1.0 + extra * lam) + BASE_PEN)
    RISK_WL = [_arr(w, "d") for w in RISK_W]
    NXL, NYL = _arr(NX, "d"), _arr(NY, "d")
    ne = len(U)
    starts, ends = OFFSETS[:-1], OFFSETS[1:]
    last = len(COORDS) - 1
    p0, p1 = COORDS[starts], COORDS[np.minimum(starts + 1, last)]
    q1, q0 = COORDS[np.maximum(ends - 2, 0)], COORDS[ends - 1]
    b_start = np.arctan2(p1[:, 1] - p0[:, 1], p1[:, 0] - p0[:, 0])
    b_end = np.arctan2(q0[:, 1] - q1[:, 1], q0[:, 0] - q1[:, 0])
    dep, arr = np.empty(2 * ne), np.empty(2 * ne)
    dep[0::2], arr[0::2] = b_start, b_end
    dep[1::2], arr[1::2] = b_end + np.pi, b_start + np.pi
    h_from = np.empty(2 * ne, dtype=np.int64)
    h_to = np.empty(2 * ne, dtype=np.int64)
    h_from[0::2], h_to[0::2] = U, V
    h_from[1::2], h_to[1::2] = V, U
    order = np.argsort(h_from, kind="stable")
    ADJ_H = _arr(order, "q")
    ADJ_PTR = _arr(np.r_[0, np.cumsum(np.bincount(h_from, minlength=len(NX)))], "q")
    H_TO, H_DEP, H_ARR = _arr(h_to, "q"), _arr(dep, "d"), _arr(arr, "d")
    ISX = bytes((KIND == K_CROSS).astype(np.uint8))
    EUX, EUY, EVX, EVY = NX[U], NY[U], NX[V], NY[V]


def _snap_edge(e, px, py):
    p = np.array([px, py], dtype=float)
    seg = COORDS[OFFSETS[e]:OFFSETS[e + 1]]
    a, b = seg[:-1], seg[1:]
    ab = b - a
    l2 = (ab ** 2).sum(1)
    t = np.clip(((p - a) * ab).sum(1) / np.where(l2 > 0, l2, 1.0), 0.0, 1.0)
    proj = a + ab * t[:, None]
    dist = np.hypot(proj[:, 0] - px, proj[:, 1] - py)
    i = int(dist.argmin())
    seglen = np.sqrt(l2)
    cum = np.concatenate(([0.0], np.cumsum(seglen)))
    frac = float((cum[i] + t[i] * seglen[i]) / cum[-1]) if cum[-1] > 0 else 0.0
    pt = proj[i]
    to_start = np.vstack((pt, seg[: i + 1][::-1]))
    to_end = np.vstack((pt, seg[i + 1:]))
    return {
        "e": e, "pt": pt, "dist": float(dist[i]), "pos": i + float(t[i]), "i": i,
        "frac": frac, "seg": seg,
        "opts": [
            (int(U[e]), frac * float(W[e]), frac * float(LENGTH[e]), to_start),
            (int(V[e]), (1 - frac) * float(W[e]), (1 - frac) * float(LENGTH[e]), to_end),
        ],
    }


def _nearest_snap(tree, ids, px, py):
    if tree is None or len(ids) == 0: return None
    local_idx = int(tree.nearest(shapely.points(px, py)))
    return _snap_edge(int(ids[local_idx]), px, py)


def snap_to_path(lon, lat, main_only=False):
    px, py = FWD.transform(lon, lat)
    tree, ids = (MAIN_TREE, MAIN_IDS) if main_only else (ALL_TREE, ALL_IDS)
    nearest = _nearest_snap(tree, ids, px, py)
    if nearest is None: raise RuntimeError("No clickable paths.")
    if nearest["dist"] <= 3.0: return nearest
    safe = _nearest_snap(SAFE_MAIN_TREE, SAFE_MAIN_IDS, px, py)
    if safe is not None and safe["dist"] <= SAFE_SNAP_RADIUS_M and safe["dist"] < nearest["dist"] + 10.0: return safe
    return nearest


def smooth(xy, radius=SMOOTH_RADIUS):
    keep = np.r_[True, np.hypot(*np.diff(xy, axis=0).T) > 1e-6]
    p = xy[keep]
    if len(p) < 3: return p
    out = [p[0]]
    for i in range(1, len(p) - 1):
        a, b, c = p[i - 1], p[i], p[i + 1]
        v1, v2 = a - b, c - b
        l1, l2 = float(np.hypot(*v1)), float(np.hypot(*v2))
        cosang = float(np.clip(v1 @ v2 / (l1 * l2), -1, 1))
        if math.pi - math.acos(cosang) < math.radians(8): out.append(b); continue
        r = min(radius, 0.45 * l1, 0.45 * l2)
        s, e = b + v1 / l1 * r, b + v2 / l2 * r
        for tt in (0.0, 0.25, 0.5, 0.75, 1.0): out.append((1 - tt) ** 2 * s + 2 * (1 - tt) * tt * b + tt ** 2 * e)
    out.append(p[-1])
    return np.array(out)


def _same_edge_route(s, t):
    seg, (a, b) = s["seg"], sorted((s, t), key=lambda x: x["pos"])
    line = np.vstack((a["pt"], seg[a["i"] + 1: b["i"] + 1], b["pt"]))
    if s["pos"] > t["pos"]: line = line[::-1]
    return line, abs(s["frac"] - t["frac"]) * float(LENGTH[s["e"]])


def _turn_angle(a_in, a_out): return abs((a_out - a_in + math.pi) % (2 * math.pi) - math.pi)
def _turn_pen(a_in, a_out):
    d = _turn_angle(a_in, a_out)
    if d <= _TURN_FREE: return 0.0
    return TURN_PEN_M * min(1.0, (d - _TURN_FREE) / (_TURN_FULL - _TURN_FREE))


def _heading_of(xy):
    for k in range(len(xy) - 1, 0, -1):
        dx, dy = xy[k][0] - xy[k - 1][0], xy[k][1] - xy[k - 1][1]
        if dx * dx + dy * dy > 1e-6: return math.atan2(dy, dx)
    return None


def _make_ctx(s, t):
    ax, ay = float(s["pt"][0]), float(s["pt"][1])
    bx, by = float(t["pt"][0]), float(t["pt"][1])
    dx, dy = bx - ax, by - ay
    direct = math.hypot(dx, dy)
    ctx = {"ab": (ax, ay, bx, by), "dev": None, "w": {}}
    if direct < 50.0: return ctx
    def dist(x, y):
        u = np.clip(((x - ax) * dx + (y - ay) * dy) / (direct * direct), 0.0, 1.0)
        return np.hypot(x - (ax + u * dx), y - (ay + u * dy))
    d = 0.5 * (dist(EUX, EUY) + dist(EVX, EVY))
    tol = max(DEV_TOL_M, DEV_TOL_FRAC * direct)
    span = max(DEV_SPAN_MIN_M, DEV_SPAN_FRAC * direct)
    x = np.minimum(np.maximum(d - tol, 0.0) / span, DEV_CAP)
    ctx["dev"] = 1.0 + DEV_W * x * x
    return ctx


def _weights(ctx, wi):
    if ctx is None or ctx.get("dev") is None: return RISK_WL[wi]
    if wi not in ctx["w"]: ctx["w"][wi] = _arr(RISK_W[wi] * ctx["dev"], "d")
    return ctx["w"][wi]


def _wiggle(line, ab):
    ax, ay, bx, by = ab
    dx, dy = bx - ax, by - ay
    l2 = dx * dx + dy * dy
    if l2 < 1.0: return 0.0
    u = np.clip(((line[:, 0] - ax) * dx + (line[:, 1] - ay) * dy) / l2, 0.0, 1.0)
    return float(np.hypot(line[:, 0] - (ax + u * dx), line[:, 1] - (ay + u * dy)).mean())


def _search(s, t, wi, penal, limit_on, ctx=None):
    w = _weights(ctx, wi)
    se, te = s["e"], t["e"]
    sx, sy = float(s["pt"][0]), float(s["pt"][1])
    tx, ty = float(t["pt"][0]), float(t["pt"][1])
    direct = math.hypot(tx - sx, ty - sy)
    limit = max(direct * CORRIDOR_MULT, direct + CORRIDOR_EXTRA_M) if limit_on else float("inf")
    c2 = [(t["frac"] if k == 0 else 1 - t["frac"]) * w[te] for k in (0, 1)]
    tnodes = {o[0]: k for k, o in enumerate(t["opts"])}
    inf, HF = float("inf"), 0.95
    hypot, push, pop = math.hypot, heapq.heappush, heapq.heappop
    heap, best_g, parent, cnt, zero = [], {}, {}, 0, None
    for k1, (n1, _, d1, co1) in enumerate(s["opts"]):
        c1 = (s["frac"] if k1 == 0 else 1 - s["frac"]) * w[se]
        if n1 in tnodes:
            tot = c1 + c2[tnodes[n1]]
            if zero is None or tot < zero[0]: zero = (tot, k1, tnodes[n1], [], [])
        hd = _heading_of(co1)
        for j in range(ADJ_PTR[n1], ADJ_PTR[n1 + 1]):
            hh = ADJ_H[j]
            e = hh >> 1
            if e == se or e == te: continue
            nxt = H_TO[hh]
            if hypot(NXL[nxt] - sx, NYL[nxt] - sy) + hypot(NXL[nxt] - tx, NYL[nxt] - ty) > limit: continue
            we = w[e]
            if penal and e in penal: we *= penal[e]
            g0 = c1 + ((_turn_pen(hd, H_DEP[hh]) * (CROSS_TURN_MULT if ISX[e] else 1.0)) if hd is not None else 0.0) + we
            if g0 < best_g.get(hh, inf):
                best_g[hh] = g0
                parent[hh] = -(k1 + 1)
                cnt += 1
                push(heap, (g0 + HF * hypot(NXL[nxt] - tx, NYL[nxt] - ty), cnt, g0, hh, -1))
    found = None
    while heap:
        f, _, g0, hh, k2 = pop(heap)
        if k2 >= 0:
            chain, x = [], hh
            while True:
                chain.append(x)
                pv = parent[x]
                if pv < 0:
                    k1 = -pv - 1
                    break
                x = pv
            chain.reverse()
            found = (g0, k1, k2, [h >> 1 for h in chain], chain)
            break
        if g0 > best_g.get(hh, inf): continue
        v = H_TO[hh]
        if v in tnodes:
            k = tnodes[v]
            cnt += 1
            push(heap, (g0 + c2[k], cnt, g0 + c2[k], hh, k))
        a_in, rev = H_ARR[hh], hh ^ 1
        for j in range(ADJ_PTR[v], ADJ_PTR[v + 1]):
            h2 = ADJ_H[j]
            if h2 == rev: continue
            e2 = h2 >> 1
            if e2 == se or e2 == te: continue
            n2 = H_TO[h2]
            if hypot(NXL[n2] - sx, NYL[n2] - sy) + hypot(NXL[n2] - tx, NYL[n2] - ty) > limit: continue
            we = w[e2]
            if penal and e2 in penal: we *= penal[e2]
            ng = g0 + _turn_pen(a_in, H_DEP[h2]) * (CROSS_TURN_MULT if ISX[e2] else 1.0) + we
            if ng < best_g.get(h2, inf):
                best_g[h2] = ng
                parent[h2] = hh
                cnt += 1
                push(heap, (ng + HF * hypot(NXL[n2] - tx, NYL[n2] - ty), cnt, ng, h2, -1))
    if zero is not None and (found is None or zero[0] <= found[0]): return zero
    return found


def _candidate(s, t, wi, penal=None, ctx=None):
    res = _search(s, t, wi, penal, True, ctx) or _search(s, t, wi, penal, False, ctx)
    if res is None: return None
    _, k1, k2, edges, hchain = res
    n1, _, d1, co1 = s["opts"][k1]
    _, _, d2, co2 = t["opts"][k2]
    ep = np.asarray(edges, dtype=int)
    pieces = [(not SAFE[s["e"]], co1, d1)]
    cur = n1
    for e in ep:
        seg = COORDS[OFFSETS[e]:OFFSETS[e + 1]]
        if int(U[e]) == cur:
            cur = int(V[e])
        else:
            seg = seg[::-1]
            cur = int(U[e])
        pieces.append((not SAFE[e], seg[1:], float(LENGTH[e])))
    pieces.append((not SAFE[t["e"]], co2[::-1][1:], d2))
    runs = []
    for risky, xy, m in pieces:
        if len(xy) == 0: continue
        if runs and runs[-1]["risky"] == risky:
            runs[-1]["xy"].append(xy)
            runs[-1]["m"] += m
        else:
            runs.append({"risky": risky, "xy": [xy], "m": m})
    for r in runs:
        if r["risky"] and r["m"] < SHORT_UNRELIABLE_M: r["risky"] = False
    merged = []
    for r in runs:
        if merged and merged[-1]["risky"] == r["risky"]:
            merged[-1]["xy"].extend(r["xy"])
            merged[-1]["m"] += r["m"]
        else:
            merged.append(r)
    runs = merged
    segments, full, prev_end = [], [], None
    for r in runs:
        xy = np.vstack(r["xy"])
        if prev_end is not None: xy = np.vstack([prev_end, xy])
        prev_end = xy[-1]
        full.append(xy if not full else xy[1:])
        lon, lat = INV.transform(xy[:, 0], xy[:, 1])
        segments.append({"reliable": not r["risky"], "distance": float(r["m"]), "coordinates": np.column_stack((lon, lat)).tolist()})
    line = np.vstack(full)
    dist = float(sum(r["m"] for r in runs))
    risky_m = float(sum(r["m"] for r in runs if r["risky"]))
    turns = sum(1 for a, b in zip(hchain, hchain[1:]) if _turn_angle(H_ARR[a], H_DEP[b]) >= _TURN_COUNT)
    return {
        "key": tuple(edges), "edge_set": frozenset(edges), "edge_len": float(LENGTH[ep].sum()) if len(ep) else 0.0,
        "line": line, "segments": segments, "wi": wi, "turns": turns, "distance": dist, "unreliable_m": risky_m,
        "minutes": dist / WALK_SPEED_MPS / 60.0,
        "crossings": int(np.count_nonzero((KIND[ep] == K_CROSS) | ((KIND[ep] == K_CUT) & (BASE_PEN[ep] > 0)))),
        "wiggle": _wiggle(line, ctx["ab"]) if ctx else 0.0,
    }


def _same_edge_candidate(s, t):
    line, dist = _same_edge_route(s, t)
    risky = not SAFE[s["e"]]
    lon, lat = INV.transform(line[:, 0], line[:, 1])
    return [{
        "key": ("same", s["e"]), "edge_set": frozenset(), "edge_len": 0.0, "line": line,
        "wi": 0, "turns": 0, "distance": dist, "unreliable_m": dist if risky else 0.0, "minutes": dist / WALK_SPEED_MPS / 60.0,
        "crossings": 0, "wiggle": 0.0,
        "segments": [{"reliable": not risky, "distance": dist, "coordinates": np.column_stack((lon, lat)).tolist()}],
    }]


def _score(c):
    return (c["minutes"] + RISK_MIN_PER_100M * c["unreliable_m"] / 100.0 + TURN_MIN * c["turns"] + CROSS_MIN * c.get("crossings", 0) + WIGGLE_MIN_PER_100M * c.get("wiggle", 0.0) / 100.0)


def _reliable_tolerance(fastest_min):
    return min(RELIABLE_TOL_MAX_MIN, max(RELIABLE_TOL_MIN, RELIABLE_TOL_FRAC * fastest_min))


def _pick(cands):
    fastest = min(cands, key=lambda c: c["minutes"])
    tol = _reliable_tolerance(fastest["minutes"])
    eligible = [c for c in cands if c["minutes"] - fastest["minutes"] <= tol]
    key = lambda c: (round(c["unreliable_m"] / RELIABLE_BUCKET_M), _score(c))
    rec = min(eligible, key=key)
    reliable = min(cands, key=lambda c: (round(c["unreliable_m"] / RELIABLE_BUCKET_M), c["minutes"]))
    return rec, fastest, reliable


def _overlap(a, b):
    shared = a["edge_set"] & b["edge_set"]
    if not shared: return 0.0
    sl = float(LENGTH[np.fromiter(shared, dtype=int)].sum())
    return sl / max(1.0, min(a["edge_len"], b["edge_len"]))


def solve_alternatives(s, t):
    if s["e"] == t["e"]:
        cands = _same_edge_candidate(s, t)
    else:
        if comp[U[s["e"]]] != comp[U[t["e"]]]: return None
        ctx = _make_ctx(s, t)
        cands, seen = [], set()
        def add(c):
            if c is not None and c["key"] not in seen:
                seen.add(c["key"])
                cands.append(c)
                return True
            return False

        for i in range(len(LAMBDAS)):
            add(_candidate(s, t, i, None, ctx))
        if not cands: return None

        frontier = list(cands)
        for _ in range(ALT_ROUNDS):
            fastest_min = min(c["minutes"] for c in cands)
            usable = [c for c in frontier if c["minutes"] - fastest_min <= ALT_MAX_EXTRA_MIN]
            usable.sort(key=_score)
            new = []
            for base in usable[:ALT_BASES_PER_ROUND]:
                pen = dict.fromkeys(base["edge_set"], ALT_PENALTY)
                c = _candidate(s, t, base["wi"], pen, ctx)
                if add(c): new.append(c)
            if not new: break
            frontier = new

    rec, fast, rel = _pick(cands)
    rkey = lambda c: (round(c["unreliable_m"] / RELIABLE_BUCKET_M), _score(c))

    show_fast = fast is not rec and (rec["minutes"] - fast["minutes"]) >= MIN_SAVE_MIN

    window = [c for c in cands
              if c is not rec and not (show_fast and c is fast)
              and c["minutes"] - fast["minutes"] <= ALT_MAX_EXTRA_MIN
              and c["unreliable_m"] <= rec["unreliable_m"] + ALT_EXTRA_UNRELIABLE_M]
    window.sort(key=rkey)
    alt = None
    for c in window:
        if _overlap(c, rec) > ALT_MAX_OVERLAP: continue
        if show_fast and _overlap(c, fast) > ALT_MAX_OVERLAP: continue
        alt = c
        break

    chosen = [rec]
    if alt is not None: chosen.append(alt)
    if show_fast: chosen.append(fast)

    for c in chosen:
        tags = []
        if c is rec: tags.append("recommended")
        if c is fast: tags.append("fastest")
        if show_fast and c is fast: tags.append("not_recommended")
        c["tags"] = list(dict.fromkeys(tags)) or ["alternative"]
        c["delta_min"] = c["minutes"] - rec["minutes"]
        c["score"] = _score(c)
    return chosen


def _public(c, smooth_on):
    line = smooth(c["line"]) if smooth_on else c["line"]
    lon, lat = INV.transform(line[:, 0], line[:, 1])
    return {
        "tags": c["tags"], "distance": c["distance"], "minutes": round(c["minutes"], 1), "delta_min": round(c.get("delta_min", 0.0), 1),
        "score": round(c.get("score", _score(c)), 1),
        "turns": c["turns"], "crossings": c.get("crossings", 0), "unreliable_m": round(c["unreliable_m"]),
        "unreliable_pct": round(100 * c["unreliable_m"] / c["distance"]) if c["distance"] else 0,
        "summary": (f"{c['minutes']:.0f} min, {c['distance']:.0f} m, {c['turns']} turns, {c['unreliable_m']:.0f} m less reliable"),
        "coordinates": np.column_stack((lon, lat)).tolist(), "segments": c["segments"],
    }


def _routes_for(start_lat, start_lon, end_lat, end_lon, smooth_route):
    s = snap_to_path(start_lon, start_lat)
    t = snap_to_path(end_lon, end_lat)
    if MAX_SNAP_M is not None and max(s["dist"], t["dist"]) > MAX_SNAP_M:
        return {"error": f"A point is {max(s['dist'], t['dist']):.0f} m from the nearest walkable path."}
    cands = solve_alternatives(s, t)
    note = None
    if cands is None:
        if comp[U[s["e"]]] != giant: s = snap_to_path(start_lon, start_lat, main_only=True)
        if comp[U[t["e"]]] != giant: t = snap_to_path(end_lon, end_lat, main_only=True)
        cands = solve_alternatives(s, t)
        note = "A point was disconnected from the main network; used the nearest connected path."
    if cands is None: return {"error": "No path found between these points."}
    slon, slat = INV.transform(s["pt"][0], s["pt"][1])
    elon, elat = INV.transform(t["pt"][0], t["pt"][1])
    out = {"snap_start": [float(slon), float(slat)], "snap_end": [float(elon), float(elat)], "routes": [_public(c, smooth_route) for c in cands[:MAX_ALTERNATIVES]]}
    if note: out["note"] = note
    return out


# ── FastAPI App Setup ───────────────────────────────────────────────────────────────
app = FastAPI()
app.add_middleware(CORSMiddleware, allow_origins=["*"], allow_methods=["*"])


@app.get("/routes")
def get_routes(start_lat: float, start_lon: float, end_lat: float, end_lon: float, smooth_route: int = 0):
    try: return _routes_for(start_lat, start_lon, end_lat, end_lon, bool(smooth_route))
    except Exception as e: return {"error": str(e)}


@app.get("/route")
def get_route(start_lat: float, start_lon: float, end_lat: float, end_lon: float, smooth_route: int = 0):
    res = get_routes(start_lat, start_lon, end_lat, end_lon, smooth_route)
    if "error" in res: return res
    r = res["routes"][0]
    out = {"coordinates": r["coordinates"], "segments": r["segments"], "snap_start": res["snap_start"], "snap_end": res["snap_end"], "distance": r["distance"], "minutes": r["minutes"], "unreliable_m": r["unreliable_m"], "route_tier": ",".join(r["tags"])}
    if "note" in res: out["note"] = res["note"]
    return out


@app.get("/transfer_stops")
def get_transfer_stops():
    if not os.path.exists(TRANSFER_STOPS_FILE):
        return {"type": "FeatureCollection", "features": []}
    df = pd.read_csv(TRANSFER_STOPS_FILE)
    features = []
    for _, row in df.iterrows():
        features.append({
            "type": "Feature",
            "geometry": {"type": "Point", "coordinates": [float(row["lon"]), float(row["lat"])]},
            "properties": {
                "stop_id": str(row["stop_id"]),
                "stop_name": str(row["stop_name"]),
                "is_station": "station" in str(row["stop_name"]).lower()
            }
        })
    return {"type": "FeatureCollection", "features": features}


@app.get("/debug-paths")
def get_debug_paths(): return debug_paths_geojson


def _reverse(rec):
    r = dict(rec)
    swap = [("from_stop", "to_stop"), ("from_name", "to_name"), ("from_lat", "to_lat"), ("from_lon", "to_lon"), ("routes_from", "routes_to"), ("snap_from_m", "snap_to_m")]
    for a, b in swap:
        if a in rec or b in rec: r[a], r[b] = rec.get(b), rec.get(a)
    def rev(segs): return [{**s, "coordinates": s["coordinates"][::-1]} for s in reversed(segs)]
    if "segments" in rec: r["segments"] = rev(rec["segments"])
    return r


@app.get("/transfers/stop")
def transfers_at_stop(stop_id: str):
    out = []
    if not os.path.exists(TRANSFERS_FILE):
        return {"transfers": []}

    with open(TRANSFERS_FILE, "r", encoding="utf-8") as f:
        for line in f:
            if not line.strip(): continue
            rec = json.loads(line)
            if rec["from_stop"] == stop_id or rec["to_stop"] == stop_id:
                is_from = rec["from_stop"] == stop_id
                if not is_from:
                    rec = _reverse(rec)

                all_coords = []
                for seg in rec.get("segments", []):
                    all_coords.extend(seg["coordinates"])

                formatted = {
                    "tags": ["Transfer"],
                    "distance": rec.get("distance_m", 0),
                    "minutes": rec.get("minutes", 0),
                    "turns": rec.get("turns", 0),
                    "crossings": rec.get("crossings", 0),
                    "unreliable_m": rec.get("unreliable_m", 0),
                    "unreliable_pct": rec.get("unreliable_pct", 0),
                    "coordinates": all_coords,
                    "segments": rec.get("segments", []),
                    "to_stop": rec.get("to_stop", ""),
                    "to_name": rec.get("to_name", ""),
                    "from_lat": rec.get("from_lat"),
                    "from_lon": rec.get("from_lon"),
                    "to_lat": rec.get("to_lat"),
                    "to_lon": rec.get("to_lon")
                }
                out.append(formatted)
    return {"transfers": out}


def _hav(lat1, lon1, lat2, lon2):
    p = math.pi / 180
    a = (math.sin((lat2 - lat1) * p / 2) ** 2 + math.cos(lat1 * p) * math.cos(lat2 * p) * math.sin((lon2 - lon1) * p / 2) ** 2)
    return 12742000 * math.asin(math.sqrt(a))


def _segments(route):
    return [{"reliable": bool(s["reliable"]), "distance": round(float(s["distance"]), 1), "coordinates": [[round(x, 6), round(y, 6)] for x, y in s["coordinates"]]} for s in route["segments"]]


def solve_pair(task):
    key, a, b, straight, subway = task
    (aid, alat, alon, aname, aroutes) = a
    (bid, blat, blon, bname, broutes) = b

    res = _routes_for(alat, alon, blat, blon, False)

    if "error" in res or not res.get("routes"):
        return None

    routes = res["routes"]
    best = routes[0]
    s_lon, s_lat = res["snap_start"]
    e_lon, e_lat = res["snap_end"]
    snap_a = _hav(alat, alon, s_lat, s_lon)
    snap_b = _hav(blat, blon, e_lat, e_lon)
    dist = float(best["distance"])
    pct_unrel = best["unreliable_pct"]

    flags = []
    if max(snap_a, snap_b) > 40: flags.append("far_snap")
    if dist > 2.5 * straight + 50: flags.append("detour")
    if pct_unrel >= 50: flags.append("mostly_unreliable")
    if "note" in res: flags.append("disconnected_fallback")

    rec = {"key": key, "from_stop": aid, "to_stop": bid, "from_name": aname, "to_name": bname, "from_lat": alat, "from_lon": alon, "to_lat": blat, "to_lon": blon, "routes_from": aroutes, "routes_to": broutes, "straight_m": round(straight, 1), "subway": bool(subway)}
    rec.update({
        "distance_m": round(dist, 1), "minutes": best["minutes"], "unreliable_m": best["unreliable_m"], "unreliable_pct": pct_unrel,
        "turns": best["turns"], "crossings": best["crossings"], "snap_from_m": round(snap_a, 1), "snap_to_m": round(snap_b, 1),
        "flags": flags, "segments": _segments(best), "alternatives": []
    })
    return rec


def _init_worker():
    init()


def run_precompute(args):
    init()
    xy_of = FWD.transform

    stops = pd.read_csv(os.path.join(args.gtfs, "stops.txt"), dtype=str).dropna(subset=["stop_lat", "stop_lon"])
    stops = stops[pd.to_numeric(stops["stop_lat"], errors="coerce").notna()].set_index("stop_id")

    if os.path.exists(os.path.join(args.gtfs, "stop_times.txt")):
        trips = pd.read_csv(os.path.join(args.gtfs, "trips.txt"), dtype=str)
        trip_to_route = dict(zip(trips["trip_id"], trips["route_id"]))
        st_df = pd.read_csv(os.path.join(args.gtfs, "stop_times.txt"), dtype=str)
        stop_to_routes = defaultdict(set)
        for tid, sid in zip(st_df["trip_id"], st_df["stop_id"]):
            rid = trip_to_route.get(tid)
            if rid: stop_to_routes[sid].add(rid)
    else:
        stop_to_routes = {}

    info = {}
    for sid, row in stops.iterrows():
        info[sid] = (sid, float(row["stop_lat"]), float(row["stop_lon"]), row.get("stop_name", ""), sorted(stop_to_routes.get(sid, [])))

    print("Loading transfer pairs from transfer_points.csv...")
    tp_file = "transfer_points.csv"
    if not os.path.exists(tp_file):
        sys.exit(f"Missing {tp_file}. Run plot_simplified.py first!")

    tp_df = pd.read_csv(tp_file)
    pairs = {}

    for _, row in tp_df.iterrows():
        sid = str(row["stop_id"])
        targets = str(row.get("transfer_to_stop_ids", ""))
        if not targets or pd.isna(targets):
            continue

        for tid in targets.split("|"):
            tid = tid.strip()
            if not tid or tid == sid or tid not in info:
                continue

            a, b = sorted((sid, tid))
            d = _hav(info[a][1], info[a][2], info[b][1], info[b][2])

            if (a, b) not in pairs or d < pairs[(a, b)][0]:
                pairs[(a, b)] = (d, False)

    print(f"{len(pairs):,} transfer pairs found in CSV.")

    done = set()
    if os.path.exists(args.out):
        with open(args.out, encoding="utf-8") as f:
            for line in f:
                try: done.add(json.loads(line)["key"])
                except Exception: pass
        print(f"{len(done):,} already computed (resuming)")

    tasks = []
    for (a, b), (d, sub) in sorted(pairs.items()):
        key = f"{a}|{b}"
        if key not in done:
            tasks.append((key, info[a], info[b], d, sub))

    if args.limit:
        tasks = tasks[: args.limit]

    print(f"{len(tasks):,} to compute")
    if not tasks:
        return finish(args.out)

    t0 = time.time()
    n = 0
    with open(args.out, "a", encoding="utf-8") as out:
        if args.workers > 1:
            ctx = mp.get_context("spawn")
            with ctx.Pool(args.workers, initializer=_init_worker) as pool:
                it = pool.imap_unordered(solve_pair, tasks, chunksize=32)
                for rec in it:
                    if rec is not None:
                        out.write(json.dumps(rec, separators=(",", ":")) + "\n")
                    n += 1
                    _progress(n, len(tasks), t0, out)
        else:
            for t in tasks:
                rec = solve_pair(t)
                if rec is not None:
                    out.write(json.dumps(rec, separators=(",", ":")) + "\n")
                n += 1
                _progress(n, len(tasks), t0, out)
    finish(args.out)


def _progress(n, total, t0, out):
    if n % 200 == 0 or n == total:
        out.flush()
        rate = n / max(time.time() - t0, 1e-6)
        eta = (total - n) / max(rate, 1e-6)
        print(f"  {n:,}/{total:,}  {rate:.1f} pairs/s  ETA {eta / 60:.1f} min")


def finish(path):
    if not os.path.exists(path):
        print(f"Warning: {path} was not created (no valid transfers found).")
        return
    rows = []
    with open(path, encoding="utf-8") as f:
        for line in f:
            r = json.loads(line)
            rows.append({"from_stop": r["from_stop"], "to_stop": r["to_stop"], "routes_from": "/".join(r["routes_from"]), "routes_to": "/".join(r["routes_to"]), "subway": r.get("subway", False), "straight_m": r["straight_m"], "distance_m": r.get("distance_m"), "minutes": r.get("minutes"), "unreliable_pct": r.get("unreliable_pct"), "flags": ";".join(r.get("flags", [])), "error": r.get("error", "")})
    df = pd.DataFrame(rows)
    csv = os.path.splitext(path)[0].replace("transfers", "transfers_summary") + ".csv"
    df.to_csv(csv, index=False)
    bad = df["error"].astype(str).ne("").sum()
    flagged = df["flags"].astype(str).ne("").sum()
    print(f"\nWrote {len(df):,} transfers -> {path}  (summary: {csv})")
    print(f"  {bad:,} with no path, {flagged:,} flagged")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--precompute", action="store_true", help="Run transfer precomputation")
    parser.add_argument("--gtfs", default=".", help="folder with routes.txt, etc.")
    parser.add_argument("--out", default=TRANSFERS_FILE)
    parser.add_argument("--workers", type=int, default=1)
    parser.add_argument("--limit", type=int, default=0, help="first N pairs")
    parser.add_argument("--port", type=int, default=8000, help="port for the web server")
    parser.add_argument("--shape-match", type=float, default=30.0)
    parser.add_argument("--route-types", default="", help="comma list of route_type")
    parser.add_argument("--radius", type=float, default=250.0)
    parser.add_argument("--subway-radius", type=float, default=400.0)
    args = parser.parse_args()

    if args.precompute:
        run_precompute(args)
    else:
        if os.environ.get("ROUTER_NO_INIT") != "1": init()
        uvicorn.run(app, host="127.0.0.1", port=args.port)