"""walk_build.py — process one ops.walk_build row (by snapshot_id) and exit.

Flow:
  claim snapshot -> member sources -> candidate pairs (SQL, ref.stop_points)
  -> compute missing pairs with walk_router -> upsert ref.walk_pairs
  -> mark ops.walk_build ok/failed.

ADAPTER NOTE: assumes walk_router.solve_pair(task) where
    task = (key, a, b, straight, subway)
    a, b = (stop_id, lat, lon, name, routes_list)
"""
import argparse
import csv
import io
import math
import multiprocessing as mp
import os
import sys
import traceback

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "vendor"))

# walk_router reads GTFS_DIR when it is imported, so point it at a WRITABLE dir
# that this script fills from the database (see export_station_files).
STATION_DIR = os.environ.get("WALK_STATION_DIR", "/state/cache/gtfs-station")
os.environ["GTFS_DIR"] = STATION_DIR

import db  # noqa: E402
import walk_router  # noqa: E402


def adapt(row):
    key = f"{row['from_stop']}|{row['to_stop']}"
    a = (row["from_stop"], row["from_lat"], row["from_lon"], "", [])
    b = (row["to_stop"],   row["to_lat"],   row["to_lon"],   "", [])
    return (key, a, b, row["straight_m"], False)


def to_walk_pair(rec, row):
    return {
        "from_stop": row["from_stop"],
        "to_stop":   row["to_stop"],
        "seconds":   rec["minutes"] * 60.0,
        "distance_m": rec["distance_m"],
        "unreliable_pct": rec.get("unreliable_pct", 0.0),
        "n_crossings": rec.get("crossings", 0),
        "n_turns":     rec.get("turns", 0),
        # Marker consumed internally by the Rust graph loader. Old cached
        # pairs can have valid-looking geometry from synthetic island links.
        "flags":       [*rec.get("flags", []), "walk_v33"],
        "from_lat": rec.get("from_lat", row["from_lat"]),
        "from_lon": rec.get("from_lon", row["from_lon"]),
        "to_lat":   rec.get("to_lat", row["to_lat"]),
        "to_lon":   rec.get("to_lon", row["to_lon"]),
        "segments": rec.get("segments", []),
    }


def process_one(row):
    """Never raises — returns (status, payload...)."""
    try:
        rec = walk_router.solve_pair(adapt(row))
        if rec is None:
            return ("fail", row["from_stop"], row["to_stop"], "no_path")
        return ("ok", to_walk_pair(rec, row))
    except Exception as e:
        return ("error", row["from_stop"], row["to_stop"],
                f"{type(e).__name__}: {e}"[:300])


MOVE_TOL_M = float(os.environ.get("WALK_MOVE_TOL_M", "5"))

STATION_COLS = {
    "stops": ["stop_id", "stop_code", "stop_name", "stop_lat", "stop_lon", "location_type",
              "parent_station", "wheelchair_boarding", "level_id", "platform_code"],
    "pathways": ["pathway_id", "from_stop_id", "to_stop_id", "pathway_mode",
                 "is_bidirectional", "length", "traversal_time", "stair_count"],
    "levels": ["level_id", "level_index", "level_name"],
}
# columns holding ids: prefixed with the agency so four agencies can share one file
STATION_ID_COLS = {
    "stops": {"stop_id", "parent_station", "level_id"},
    "pathways": {"pathway_id", "from_stop_id", "to_stop_id"},
    "levels": {"level_id"},
}


def _cell(v):
    if v is None:
        return ""
    if isinstance(v, bool):
        return "1" if v else "0"
    return str(v)


def _prefixed(source, v):
    s = _cell(v)
    if not s or s.startswith(source + ":"):
        return s
    return f"{source}:{s}"


def export_station_files(conn, snapshot_id, out_dir):
    """Write stops/pathways/levels .txt for every member feed of the snapshot.

    A file is rewritten ONLY when its content changed, so its mtime (part of
    walk_router's graph-cache key) stays put and the cache is not invalidated
    for nothing.
    """
    rows = {name: [] for name in STATION_COLS}
    for source, feed_version in db.snapshot_members(conn, snapshot_id):
        tables = db.station_tables(conn, feed_version)
        for name, cols in STATION_COLS.items():
            idc = STATION_ID_COLS[name]
            for r in tables[name]:
                rows[name].append([_prefixed(source, v) if c in idc else _cell(v)
                                   for c, v in zip(cols, r)])
    os.makedirs(out_dir, exist_ok=True)
    changed = []
    for name, cols in STATION_COLS.items():
        rows[name].sort()
        buf = io.StringIO()
        w = csv.writer(buf, lineterminator="\n")
        w.writerow(cols)
        w.writerows(rows[name])
        text = buf.getvalue()
        path = os.path.join(out_dir, f"{name}.txt")
        old = None
        if os.path.exists(path):
            with open(path, encoding="utf-8", newline="") as f:
                old = f.read()
        if old != text:
            with open(path, "w", encoding="utf-8", newline="") as f:
                f.write(text)
            changed.append(name)
    return {n: len(r) for n, r in rows.items()}, changed


def _moved(p, old, tol_m=MOVE_TOL_M):
    """True if either stop is further than tol_m from where the stored pair
    was computed (same stop_id, new coordinates in a newer feed)."""
    flat, flon, tlat, tlon = old

    def d(lat1, lon1, lat2, lon2):
        dy = (lat2 - lat1) * 111320.0
        dx = (lon2 - lon1) * 111320.0 * math.cos(math.radians(lat1))
        return math.hypot(dx, dy)

    return (d(flat, flon, p["from_lat"], p["from_lon"]) > tol_m
            or d(tlat, tlon, p["to_lat"], p["to_lon"]) > tol_m)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--snapshot", type=int, required=True)
    ap.add_argument("--workers", type=int,
                    default=int(os.environ.get("WALKER_WORKERS", "4")))
    ap.add_argument("--radius-m", type=float,
                    default=float(os.environ.get("WALK_RADIUS_M", "400")))
    ap.add_argument("--same-source-radius-m", type=float,
                    default=float(os.environ.get("WALK_SAME_SOURCE_RADIUS_M", "0")),
                    help="Also pair stops of the SAME agency within this radius "
                         "(0 = off, cross-agency only)")
    ap.add_argument("--station-radius-m", type=float,
                    default=float(os.environ.get("WALK_STATION_RADIUS_M", "0")),
                    help="Same-agency pairs where at least one stop is part of a "
                         "station (subway platform etc.) within this radius (0 = off)")
    ap.add_argument("--recompute-all", action="store_true",
                    default=os.environ.get("WALK_RECOMPUTE_ALL", "") == "1",
                    help="Ignore stored pairs and recompute every candidate "
                         "(use after an OSM / station-data / walk_router change)")
    ap.add_argument("--batch-size", type=int, default=500)
    ap.add_argument("--max-no-path-pct", type=float, default=float(os.environ.get("WALK_MAX_NO_PATH_PCT", "5")),
                    help="Coverage review threshold for this snapshot, between 0 and 100")
    args = ap.parse_args()
    if not 0 <= args.max_no_path_pct <= 100:
        ap.error("invalid --max-no-path-pct")
    sid = args.snapshot
    tag = f"snapshot {sid}"

    conn = db.connect()

    claimed = db.claim_build(conn, sid)
    if claimed is None:
        print(f"{tag}: not claimable (already running/done) — exiting")
        return
    router_version = claimed[0]
    print(f"{tag}: claimed (router_version={router_version})")

    try:
        sources = db.snapshot_sources(conn, sid)
        if not sources:
            raise RuntimeError("no ops.network_member rows for snapshot")
        print(f"{tag}: sources={sources} cross-agency radius={args.radius_m}m "
              f"same-agency radius={args.same_source_radius_m}m "
              f"station radius={args.station_radius_m}m")

        pairs = db.candidate_pairs(conn, sources, args.radius_m,
                                   args.same_source_radius_m,
                                   args.station_radius_m)
        if not pairs:
            raise RuntimeError("no candidate pairs generated from ref.stop_points")
        db.set_n_pairs(conn, sid, len(pairs))

        counts, changed = export_station_files(conn, sid, STATION_DIR)
        print(f"{tag}: station files {counts} changed={changed or 'none'} dir={STATION_DIR}")

        print(f"{tag}: walk_router.init()")
        walk_router.init()
        sig = getattr(walk_router, "BUILD_SIG", None)
        if sig and sig != router_version:
            print(f"{tag}: NOTE walk_router.BUILD_SIG={sig} != router_version="
                  f"{router_version}; keying ref.walk_pairs by router_version "
                  f"(bump the maintainer's walker version if walk_router changed)",
                  file=sys.stderr)

        # A previous version may contain a successful but invented walk.
        # Never carry those pairs forward just because the coordinates agree.
        done = db.load_done_set(conn, router_version)
        if sig != router_version and done and not args.recompute_all:
            print(f"{tag}: recomputing pairs because graph signatures differ")
            args.recompute_all = True
        todo, n_moved = [], 0
        for p in pairs:
            old = None if args.recompute_all else done.get((p["from_stop"], p["to_stop"]))
            if old is None:
                todo.append(p)
            elif _moved(p, old):
                todo.append(p)
                n_moved += 1
        print(f"{tag}: candidates={len(pairs)} unchanged={len(pairs) - len(todo)} "
              f"todo={len(todo)} (of which moved stops={n_moved}, "
              f"recompute_all={args.recompute_all})")

        if not todo:
            if any((p["to_stop"], p["from_stop"]) not in done for p in pairs):
                raise RuntimeError("Incomplete reverse transfer rows. Recompute in a fresh version.")
            db.mark_ok(conn, sid, len(pairs), len(pairs))
            print(f"{tag}: nothing to compute — ok")
            return

        failures = []
        n_ok = n_seen = 0
        ctx = mp.get_context("fork")
        with ctx.Pool(args.workers) as pool:
            batch = []
            for status, *payload in pool.imap_unordered(process_one, todo, chunksize=8):
                n_seen += 1
                if status == "ok":
                    batch.append(payload[0])
                    n_ok += 1
                    if len(batch) >= args.batch_size:
                        db.upsert_pairs(conn, batch, router_version)
                        batch.clear()
                elif status == "fail":
                    failures.append(tuple(payload))
                else:
                    raise RuntimeError(f"Routing worker error: {payload}")
                if n_seen % 1000 == 0:
                    print(f"{tag}: progress {n_seen}/{len(todo)} "
                          f"(ok={n_ok} fail={len(failures)})")
            if batch:
                db.upsert_pairs(conn, batch, router_version)

        # ─── Tolerate partial failures (Toronto-only PBF can't route to every
        # out-of-city stop). Failed pairs never enter ref.walk_pairs, so they
        # are always in `todo` and `failures` covers ALL failed candidates.
        if failures:
            fail_pct = len(failures) / len(pairs) * 100
            print(f"{tag}: WARNING — {len(failures)}/{len(pairs)} candidates failed "
                  f"({fail_pct:.2f}%); first 5: {failures[:5]}", file=sys.stderr)
            if fail_pct > args.max_no_path_pct:
                raise RuntimeError(
                    f"{len(failures)}/{len(pairs)} candidate pairs failed "
                    f"({fail_pct:.2f}% > {args.max_no_path_pct}% threshold); first 5: {failures[:5]}")

        # A pair that used to route but now fails must not keep its stale row.
        stale = [(f[0], f[1]) for f in failures if (f[0], f[1]) in done]
        if stale:
            db.delete_pairs(conn, router_version, stale)
            print(f"{tag}: removed {len(stale)} stale pairs that no longer route")

        # ─── Verify: 2 walk rows per successful candidate, counted only over
        # THIS snapshot's candidates (ref.walk_pairs also holds other snapshots').
        cand = {(p["from_stop"], p["to_stop"]) for p in pairs}
        done_after = db.load_done_set(conn, router_version)
        n_walk_rows = sum(1 for (a, b) in done_after
                          if (a, b) in cand or (b, a) in cand)
        expected = 2 * (len(pairs) - len(failures))
        if n_walk_rows != expected:
            raise RuntimeError(
                f"row count mismatch: candidates={len(pairs)}, "
                f"failures={len(failures)}, walk_rows={n_walk_rows}, "
                f"expected={expected}")

        computed = len(pairs) - len(failures)
        db.mark_ok(conn, sid, len(pairs), computed)
        print(f"{tag}: ok — {computed}/{len(pairs)} pairs → {n_walk_rows} walk rows "
              f"({len(failures)} skipped)")

    except Exception as e:
        tb = traceback.format_exc()
        print(f"{tag}: FAILED: {e}\n{tb}", file=sys.stderr)
        try:
            conn.rollback()
        except Exception:
            pass
        try:
            db.mark_failed(conn, sid, f"{type(e).__name__}: {e}\n{tb[-1500:]}")
        except Exception as mark_err:
            print(f"{tag}: could not mark failed: {mark_err}", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()