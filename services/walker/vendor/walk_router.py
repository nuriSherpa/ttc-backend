"""Project T walking router v33. Use walk_graph for conservative OSM topology."""
import walk_graph as topology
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
PBF = os.environ.get("PBF", "toronto-extract.osm.pbf")
if not os.path.isfile(PBF) and not os.environ.get("PBF") and os.path.isdir('/state/osm'):
    import glob
    extracts = glob.glob('/state/osm/*.osm.pbf')
    if len(extracts) == 1:
        PBF = extracts[0]
STOPS_FILE = "stops.txt"
DEBUG_PATHS_FILE = "debug_paths.cache.pkl"
TRANSFER_STOPS_FILE = "transfer_points.csv"

# ── v30 ── GTFS station internals ──────────────────────────────────────────────
PATHWAYS_FILE = "pathways.txt"
LEVELS_FILE = "levels.txt"
GTFS_DIR = os.environ.get("GTFS_DIR") or os.environ.get("WALK_STATION_DIR") or ("/state/cache/gtfs-station" if os.path.isdir("/state/cache/gtfs-station") else ".")

# location_type values from GTFS
LOC_STOP, LOC_STATION, LOC_ENTRANCE, LOC_GENERIC, LOC_BOARDING = "0", "1", "2", "3", "4"

BUILD_VERSION = 33
MODE = os.environ.get("WALK_VIRTUAL", "infer")
if MODE not in ("infer", "tagged", "off"):
    raise ValueError("WALK_VIRTUAL must be infer, tagged or off")



def _build_signature():
    digest = hashlib.sha256()
    for path in (__file__, topology.__file__):
        with open(path, "rb") as f:
            digest.update(f.read())
    digest.update(MODE.encode())
    return digest.hexdigest()[:10]


BUILD_SIG = _build_signature()
CACHE_DIR = os.environ.get("CACHE_DIR") or ("/state/cache" if os.path.isdir("/state/cache") else os.path.dirname(os.path.abspath(PBF)))
os.makedirs(CACHE_DIR, exist_ok=True)
CACHE = os.path.join(CACHE_DIR, f"{os.path.basename(PBF)}.v{BUILD_VERSION}.{BUILD_SIG}.cache.pkl")


def _gtfs_stamps():
    """Tuple of mtimes for GTFS files we depend on for the graph build."""
    out = []
    for f in (STOPS_FILE, PATHWAYS_FILE, LEVELS_FILE):
        p = os.path.join(GTFS_DIR, f)
        out.append(os.path.getmtime(p) if os.path.exists(p) else 0.0)
    return tuple(out)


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
LAMBDAS = (0.0, 0.5, 1.0, 2.0, 4.0, 8.0, 20.0)
MAX_ALTERNATIVES = 3
ALT_EXTRA_UNRELIABLE_M = 150.0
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

_TURN_FREE = math.radians(TURN_FREE_DEG)
_TURN_FULL = math.radians(TURN_FULL_DEG)
_TURN_COUNT = math.radians(TURN_COUNT_DEG)

K_REAL, K_VIRTUAL, K_SERVICE, K_CROSS, K_LINK, K_CUT, K_STATION, K_SKYWALK = range(8)
SNAP_QUERY_KINDS = (K_REAL, K_VIRTUAL, K_SERVICE)
TRANSFERS_FILE = "transfers-" + BUILD_SIG + ".jsonl"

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
                is_bi = row.get("is_bidirectional") == "1"
                rec = {
                    "from": row["from_stop_id"], "to": row["to_stop_id"], "reversible": is_bi,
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


def load():
    if not os.path.isfile(PBF):
        raise FileNotFoundError("Set PBF to the mounted .osm.pbf file inside the walker container")
    stamp = (os.path.realpath(PBF), os.stat(PBF).st_mtime_ns, os.path.getsize(PBF))
    gtfs = (os.path.realpath(GTFS_DIR), _gtfs_stamps())
    if os.path.exists(CACHE):
        with open(CACHE, "rb") as f:
            c = pickle.load(f)
        if (c.get("stamp"), c.get("version"), c.get("gtfs_stamps")) == (stamp, BUILD_VERSION, gtfs):
            print("Loaded cached graph.", c["stats"])
            return c
        del c
    data = topology.read(PBF, load_gtfs_station_data(GTFS_DIR), pathway_seconds, WALK_SPEED_MPS, MODE)
    data.update(stamp=stamp, version=BUILD_VERSION, gtfs_stamps=gtfs)
    tmp = f"{CACHE}.{os.getpid()}.tmp"
    try:
        with open(tmp, "wb") as f:
            pickle.dump(data, f, protocol=pickle.HIGHEST_PROTOCOL)
        os.replace(tmp, CACHE)
    finally:
        if os.path.exists(tmp):
            os.remove(tmp)
    return data


def init(data=None):
    global g, comp, giant, STEPS, LABELS, STATS
    global NX, NY, U, V, LENGTH, W, BASE_MULT, BASE_PEN, KIND, SAFE, TIER, COORDS, OFFSETS
    global FWD, INV, ALL_IDS, ALL_TREE, MAIN_IDS, MAIN_TREE
    global SAFE_MAIN_IDS, SAFE_MAIN_TREE

    load_stops()
    load_debug_paths()

    D = data if data is not None else load()
    init_access(D["access"])
    STEPS, LABELS, STATS = D["steps"], D["labels"], D["stats"]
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
    # All disconnected components remain usable on their own. No reassignment
    # to the biggest component. Retain MAIN_IDS for the Rust exporter.
    snappable = np.isin(KIND, SNAP_QUERY_KINDS) & D["surface"] & (counts >= 2)
    ids = np.flatnonzero(snappable)
    ALL_IDS = MAIN_IDS = ids
    ALL_TREE = MAIN_TREE = None
    if len(ids):
        mask = np.repeat(snappable, counts)
        lines = shapely.linestrings(COORDS[mask], indices=np.repeat(np.arange(len(ids)), counts[ids]))
        ALL_TREE = MAIN_TREE = shapely.STRtree(lines)
    SAFE_MAIN_IDS = ids[SAFE[ids]]
    SAFE_MAIN_TREE = None
    print(f"WALK_READY signature={BUILD_SIG} components={len(np.unique(comp))} query_edges={len(ids)}")
    init_risk()


def _arr(x, code):
    a = array(code)
    a.frombytes(np.ascontiguousarray(x, dtype=np.float64 if code == "d" else np.int64).tobytes())
    return a


def init_risk():
    global RISK_WL, NXL, NYL, H_TO, H_DEP, H_ARR, ADJ_PTR, ADJ_H
    global ISX
    extra = TIER_EXTRA[TIER]
    RISK_WL = [_arr(LENGTH * BASE_MULT * (1.0 + extra * lam) + BASE_PEN, "d")
               for lam in LAMBDAS]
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


def init_access(data):
    global ACCESS, BARRIERS, DOORS
    ACCESS = data
    offsets = data["offsets"]
    print(f"WALK_ACCESS indexing {len(data['kind']):,} features", flush=True)
    items = np.empty(len(data["kind"]), dtype=object)
    for i in range(0, len(items), 50000):
        end = min(i + 50000, len(items))
        lines = shapely.linestrings(data["xy"][offsets[i]:offsets[end]],
            indices=np.repeat(np.arange(end - i), np.diff(offsets[i:end + 1])))
        mask = np.isin(data["kind"][i:end], [1, 2])
        if mask.any():
            rings = lines[mask]
            ids = np.repeat(np.arange(len(rings)), shapely.get_num_coordinates(rings))
            lines[mask] = shapely.polygons(shapely.linearrings(
                shapely.get_coordinates(rings), indices=ids))
        items[i:end] = lines
    BARRIERS = shapely.STRtree(items)
    DOORS = shapely.STRtree(shapely.points(data["doors"][:, :2]))


def snap_to_path(lon, lat, main_only=False, *, role="exact"):
    x, y = FWD.transform(lon, lat)
    if ALL_TREE is None or not (math.isfinite(x) and math.isfinite(y)):
        return None
    point = shapely.Point(x, y)
    limit = {"gps": 25., "stop": 15., "building": 15., "station": 10.,
             "exact": topology.ON_PATH_M}[role]
    for i in DOORS.query(point, predicate="dwithin", distance=0.25):
        limit = min(limit, ACCESS["doors"][i, 2])
    # Do not try a farther component when the closest projection is blocked.
    hits = ALL_TREE.query_nearest(point, max_distance=limit)
    if not len(hits):
        return None
    s = _snap_edge(min(int(ALL_IDS[h]) for h in hits), x, y)
    d = s["dist"]
    if d <= topology.ON_PATH_M:
        return s
    if d > limit:
        return None
    leg = shapely.LineString([(x, y), s["pt"]])
    # Short lateral offsets model sidewalk width and GTFS pole placement.
    # Longer legs need a mapped public pedestrian surface covering the leg.
    lateral = (ACCESS["lateral"][s["e"]] and 0 < s["pos"] < len(s["seg"]) - 1
               and d <= (2.5 if role == "stop" else 1.5))
    plaza = False
    for i in BARRIERS.query(leg, predicate="dwithin", distance=1.0):
        shape = BARRIERS.geometries[i]
        kind = ACCESS["kind"][i]
        if kind == 2:
            plaza |= shape.contains_properly(leg)
        elif kind == 3 or shape.distance(leg) <= 0.02:
            return None
    if lateral or plaza:
        return s
    return None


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
    ctx["dev"] = _Deviation(ax, ay, bx-ax, by-ay, direct)
    return ctx


class _Deviation:
    """Keep only visited edge factors, shared across the lambda sweep."""
    def __init__(self, ax, ay, dx, dy, direct):
        self.ax, self.ay, self.dx, self.dy = ax, ay, dx, dy
        self.l2 = direct * direct
        self.tol = max(DEV_TOL_M, DEV_TOL_FRAC * direct)
        self.span = max(DEV_SPAN_MIN_M, DEV_SPAN_FRAC * direct)
        self.factors = {}

    def distance(self, n):
        x, y = NXL[n] - self.ax, NYL[n] - self.ay
        u = min(1., max(0., (x*self.dx + y*self.dy)/self.l2))
        return math.hypot(x - u*self.dx, y - u*self.dy)

    def factor(self, e):
        f = self.factors.get(e)
        if f is None:
            dist = .5*(self.distance(U[e]) + self.distance(V[e]))
            x = min(DEV_CAP, max(0., (dist-self.tol)/self.span))
            f = self.factors[e] = 1. + DEV_W*x*x
        return f


class _Weights:
    def __init__(self, base, dev):
        self.base, self.dev = base, dev

    def __getitem__(self, e):
        return self.base[e] * self.dev.factor(e)


def _weights(ctx, wi):
    if ctx is None or ctx["dev"] is None:
        return RISK_WL[wi]
    if wi not in ctx["w"]:
        ctx["w"][wi] = _Weights(RISK_WL[wi], ctx["dev"])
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
    line = c["line"]  # Do not round route geometry through a barrier.
    lon, lat = INV.transform(line[:, 0], line[:, 1])
    return {
        "tags": c["tags"], "distance": c["distance"], "minutes": round(c["minutes"], 1), "delta_min": round(c.get("delta_min", 0.0), 1),
        "score": round(c.get("score", _score(c)), 1),
        "turns": c["turns"], "crossings": c.get("crossings", 0), "unreliable_m": round(c["unreliable_m"]),
        "unreliable_pct": round(100 * c["unreliable_m"] / c["distance"]) if c["distance"] else 0,
        "summary": (f"{c['minutes']:.0f} min, {c['distance']:.0f} m, {c['turns']} turns, {c['unreliable_m']:.0f} m less reliable"),
        "coordinates": np.column_stack((lon, lat)).tolist(), "segments": c["segments"],
    }


def _routes_for(start_lat, start_lon, end_lat, end_lon, smooth_route, role="gps"):
    s = snap_to_path(start_lon, start_lat, role=role)
    t = snap_to_path(end_lon, end_lat, role=role)
    if s is None or t is None:
        return {"error": "Origin or destination is off the walkable network."}
    cands = solve_alternatives(s, t)
    if not cands:
        return {"error": "No connected walking path."}
    slon, slat = INV.transform(s["pt"][0], s["pt"][1])
    elon, elat = INV.transform(t["pt"][0], t["pt"][1])
    for c in cands:
        for snap, ll, first in ((s, [start_lon, start_lat], True), (t, [end_lon, end_lat], False)):
            dist = snap["dist"]
            if dist <= topology.ON_PATH_M:
                continue
            xy = FWD.transform(*ll)
            c["distance"] += dist
            c["unreliable_m"] += dist
            c["minutes"] += dist / WALK_SPEED_MPS / 60
            c.pop("score", None)
            seg = {"reliable": False, "distance": dist}
            if first:
                c["line"] = np.vstack((xy, c["line"]))
                seg["coordinates"] = [ll, [slon, slat]]
                c["segments"].insert(0, seg)
            else:
                c["line"] = np.vstack((c["line"], xy))
                seg["coordinates"] = [[elon, elat], ll]
                c["segments"].append(seg)
    out = {"snap_start": [float(slon), float(slat)], "snap_end": [float(elon), float(elat)], "routes": [_public(c, smooth_route) for c in cands[:MAX_ALTERNATIVES]]}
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

    res = _routes_for(alat, alon, blat, blon, False, role="stop")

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
    if dist > 2.5 * straight + 50: flags.append("detour")
    if pct_unrel >= 50: flags.append("mostly_unreliable")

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

    tp_df = pd.read_csv(tp_file, dtype=str, keep_default_na=False)
    pairs = {}

    for _, row in tp_df.iterrows():
        sid = str(row["stop_id"])
        targets = str(row.get("transfer_to_stop_ids", ""))
        if not targets or pd.isna(targets):
            continue

        for tid in targets.split("|"):
            tid = tid.strip()
            if not tid or tid == sid or tid not in info or sid not in info:
                continue

            a, b = sorted((sid, tid))
            d = _hav(info[a][1], info[a][2], info[b][1], info[b][2])

            if (a, b) not in pairs or d < pairs[(a, b)][0]:
                pairs[(a, b)] = (d, False)

    print(f"{len(pairs):,} transfer pairs found in CSV.")

    done = set()
    if os.path.exists(args.out):
        if BUILD_SIG not in os.path.basename(args.out):
            raise RuntimeError("Use a fresh --out file for a changed graph")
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
    if not rows:
        print("No connected transfer pairs found.")
        return
    df = pd.DataFrame(rows)
    csv = os.path.splitext(path)[0] + "_summary.csv"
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