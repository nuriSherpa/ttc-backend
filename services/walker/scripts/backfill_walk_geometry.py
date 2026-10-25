"""One-off: populate ref.walk_pairs.geometry for a feed already in the DB.

Runs walk_router.solve_pair() for every pair whose geometry is NULL, extracts
segments, flattens to [[lat,lon],...], updates both directions. Idempotent:
re-running only touches rows with geometry IS NULL.

Usage:
    docker compose exec -T walker python3 scripts/backfill_walk_geometry.py \
        --feed S1000542 --workers 4

Env: PGHOST/PGUSER/PGPASSWORD/PGDATABASE — inherited from container.
"""
import argparse
import json
import math
import multiprocessing as mp
import os
import sys
import time
import traceback

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))          # parent (walker root)
sys.path.insert(0, os.path.join(os.path.dirname(HERE), "vendor"))

import db          # noqa: E402  (same module walk_build.py imports)
import walk_router # noqa: E402


def _hav_m(lat1, lon1, lat2, lon2):
    p = math.pi / 180.0
    a = (
        math.sin((lat2 - lat1) * p / 2) ** 2
        + math.cos(lat1 * p) * math.cos(lat2 * p)
        * math.sin((lon2 - lon1) * p / 2) ** 2
    )
    return 12742000.0 * math.asin(math.sqrt(a))


def _flatten_segments(segments):
    """Walker `segments` ([[lon,lat],...] per segment) → [[lat,lon],...].

    Segments share a boundary point — skip the duplicate first coord on
    every segment after the first.
    """
    if not segments:
        return None
    flat = []
    for i, seg in enumerate(segments):
        coords = seg.get("coordinates") or []
        start = 0 if i == 0 else 1
        for c in coords[start:]:
            flat.append([float(c[1]), float(c[0])])  # [lon,lat] → [lat,lon]
    return flat if len(flat) >= 2 else None


def _process_one(task):
    """Worker. Never raises."""
    try:
        from_stop, from_lat, from_lon, to_stop, to_lat, to_lon = task
        straight = _hav_m(from_lat, from_lon, to_lat, to_lon)
        key = f"{from_stop}|{to_stop}"
        a = (from_stop, from_lat, from_lon, "", [])
        b = (to_stop,   to_lat,   to_lon,   "", [])
        rec = walk_router.solve_pair((key, a, b, straight, False))
        if rec is None:
            return ("skip", from_stop, to_stop, "no_path")
        geom = _flatten_segments(rec.get("segments"))
        if geom is None:
            return ("skip", from_stop, to_stop, "no_segments")
        return ("ok", from_stop, to_stop, geom)
    except Exception as e:
        return ("error", task[0], task[3], f"{type(e).__name__}: {e}"[:300])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--feed", required=True)
    ap.add_argument("--workers", type=int,
                    default=int(os.environ.get("WALKER_WORKERS", "4")))
    ap.add_argument("--batch-size", type=int, default=500)
    args = ap.parse_args()

    print(f"[{args.feed}] loading walk graph (walk_router.init())")
    walk_router.init()   # fork pool inherits this

    conn = db.connect()

    # One row per unordered pair: from_stop_id < to_stop_id filters out
    # the reverse. We'll update both directions per row.
    with conn.cursor() as cur:
        cur.execute(
            """SELECT from_stop_id, from_lat, from_lon,
                      to_stop_id,   to_lat,   to_lon
               FROM ref.walk_pairs
               WHERE feed_version = %s
                 AND geometry IS NULL
                 AND from_stop_id < to_stop_id""",
            (args.feed,),
        )
        todo = cur.fetchall()

    print(f"[{args.feed}] {len(todo):,} pairs missing geometry")
    if not todo:
        print(f"[{args.feed}] nothing to backfill")
        return

    _UPDATE_SQL = """
        UPDATE ref.walk_pairs
        SET geometry = %s::jsonb
        WHERE feed_version = %s
          AND from_stop_id = %s
          AND to_stop_id   = %s
    """

    n_ok = n_skip = n_err = n_seen = 0
    failures = []
    batch = []           # list of (geom_json_fwd, geom_json_rev, from, to)
    t0 = time.time()

    def _flush():
        if not batch:
            return
        with conn.cursor() as cur:
            for geom_fwd, geom_rev, f, t in batch:
                cur.execute(_UPDATE_SQL, (geom_fwd, args.feed, f, t))
                cur.execute(_UPDATE_SQL, (geom_rev, args.feed, t, f))
        conn.commit()
        batch.clear()

    ctx = mp.get_context("fork")
    with ctx.Pool(args.workers) as pool:
        for status, f, t, payload in pool.imap_unordered(
            _process_one, todo, chunksize=8
        ):
            n_seen += 1
            if status == "ok":
                batch.append((
                    json.dumps(payload),
                    json.dumps(payload[::-1]),
                    f, t,
                ))
                n_ok += 1
                if len(batch) >= args.batch_size:
                    _flush()
            elif status == "skip":
                n_skip += 1
            else:
                n_err += 1
                failures.append((f, t, payload))
                if len(failures) <= 5:
                    print(f"  ERR {f}→{t}: {payload}", file=sys.stderr)

            if n_seen % 500 == 0 or n_seen == len(todo):
                _flush()
                elapsed = max(time.time() - t0, 1e-6)
                rate = n_seen / elapsed
                eta = (len(todo) - n_seen) / rate if rate > 0 else 0
                print(
                    f"  {n_seen:,}/{len(todo):,}  ok={n_ok} skip={n_skip} "
                    f"err={n_err}  {rate:.1f}/s  ETA {eta/60:.1f} min"
                )

    _flush()

    with conn.cursor() as cur:
        cur.execute(
            "SELECT count(*) FROM ref.walk_pairs "
            "WHERE feed_version = %s AND geometry IS NULL",
            (args.feed,),
        )
        remaining = cur.fetchone()[0]

    elapsed = time.time() - t0
    print(f"[{args.feed}] done in {elapsed/60:.1f} min")
    print(f"  updated: {n_ok:,}  skipped: {n_skip:,}  errors: {n_err:,}")
    print(f"  rows still NULL: {remaining:,}")

    if failures:
        print(f"  first failures: {failures[:5]}", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        traceback.print_exc()
        sys.exit(1)