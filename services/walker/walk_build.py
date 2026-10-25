"""walk_build.py — process one ops.walk_build row and exit.

ADAPTER NOTE
------------
Assumes walk_router.solve_pair(task) where:
    task = (key, a, b, straight, subway)
    a, b = (stop_id, lat, lon, name, routes_list)
"""
import argparse
import multiprocessing as mp
import os
import subprocess
import sys
import traceback

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "vendor"))

import pandas as pd  # noqa: E402

import db  # noqa: E402
import walk_router  # noqa: E402


def adapt(row):
    key = f"{row['from_stop']}|{row['to_stop']}"
    a = (row["from_stop"], row["from_lat"], row["from_lon"], "", [])
    b = (row["to_stop"],   row["to_lat"],   row["to_lon"],   "", [])
    return (key, a, b, row["straight_m"], False)


def to_walk_pair(rec):
    return {
        "from_stop": rec["from_stop"],
        "to_stop":   rec["to_stop"],
        "seconds":   rec["minutes"] * 60.0,
        "distance_m": rec["distance_m"],
        "unreliable_pct": rec.get("unreliable_pct", 0.0),
        "n_crossings": rec.get("crossings", 0),
        "n_turns":     rec.get("turns", 0),
        "flags":       rec.get("flags", []),
        "from_lat": rec["from_lat"], "from_lon": rec["from_lon"],
        "to_lat":   rec["to_lat"],   "to_lon":   rec["to_lon"],

        # ── NEW — shape from walker, passed through to db.upsert_pairs() ──
        "segments": rec.get("segments", []),
    }

def process_one(row):
    """Never raises — returns (status, payload)."""
    try:
        rec = walk_router.solve_pair(adapt(row))
        if rec is None:
            return ("fail", row["from_stop"], row["to_stop"], "no_path")
        return ("ok", to_walk_pair(rec))
    except Exception as e:
        return ("error", row["from_stop"], row["to_stop"], f"{type(e).__name__}: {e}"[:300])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--feed", required=True)
    ap.add_argument("--workers", type=int,
                    default=int(os.environ.get("WALKER_WORKERS", "4")))
    ap.add_argument("--gtfs-dir", default=None,
                    help="Default: /state/gtfs/<feed> if exists, else /state/gtfs")
    ap.add_argument("--batch-size", type=int, default=500)
    args = ap.parse_args()

    if args.gtfs_dir is None:
        versioned = f"/state/gtfs/{args.feed}"
        args.gtfs_dir = versioned if os.path.isdir(versioned) else "/state/gtfs"
    if not os.path.isdir(args.gtfs_dir):
        raise SystemExit(f"GTFS dir not found: {args.gtfs_dir}")

    conn = db.connect()

    claimed = db.claim_pending_build(conn)
    if claimed is None:
        print(f"feed {args.feed}: not claimable (already running/done) — exiting")
        return
    print(f"feed {args.feed}: claimed (n_pairs={claimed[1]})")

    try:
        # 1. plot_simplified.py
        print(f"feed {args.feed}: running plot_simplified.py")
        subprocess.run(
            [sys.executable, os.path.join(HERE, "vendor", "plot_simplified.py"),
             "--gtfs", args.gtfs_dir,
             "--simplified", os.path.join(args.gtfs_dir, "shapes.txt"),
             "--out", "/tmp/plot.html",
             "--no-open"],
            cwd="/tmp", check=True,
        )

        # 2. Insert transfer_pairs (now with station-inclusive join)
        df = pd.read_csv("/tmp/transfer_points.csv")
        n_csv, n_inserted = db.insert_transfer_pairs(conn, args.feed, df)

        # Distinguish "already existed" (normal) from "filtered out by join" (bug)
        with conn.cursor() as cur:
            cur.execute(
                "SELECT count(*) FROM ref.transfer_pairs WHERE feed_version = %s",
                (args.feed,),
            )
            n_total = cur.fetchone()[0]

        print(f"feed {args.feed}: transfer_pairs csv={n_csv} new={n_inserted} total={n_total}")
        if n_total < n_csv:
            print(
                f"feed {args.feed}: WARNING — only {n_total}/{n_csv} pairs in DB "
                f"(check core.stops coverage for feed {args.feed})",
                file=sys.stderr,
            )

        # n_pairs = total candidate pairs for this feed, not just the new ones
        with conn.cursor() as cur:
            cur.execute(
                "UPDATE ops.walk_build SET n_pairs=%s WHERE feed_version=%s",
                (n_total, args.feed),
            )
        conn.commit()

        # 4. Load walk graph
        print(f"feed {args.feed}: walk_router.init()")
        walk_router.init()

        # 5. Diff
        router_version = walk_router.BUILD_SIG
        done = db.load_done_set(conn, args.feed, router_version)
        pairs = db.fetch_transfer_pairs(conn, args.feed)
        todo = [p for p in pairs if (p["from_stop"], p["to_stop"]) not in done]
        print(f"feed {args.feed}: total={len(pairs)} done={len(done)} todo={len(todo)}")

        if not todo:
            db.mark_ok(conn, args.feed, len(pairs), router_version)
            print(f"feed {args.feed}: nothing to compute — ok")
            return

        # 6. Compute
        failures = []
        n_ok = 0
        n_seen = 0
        ctx = mp.get_context("fork")
        with ctx.Pool(args.workers) as pool:
            batch = []
            for status, *payload in pool.imap_unordered(process_one, todo, chunksize=8):
                n_seen += 1
                if status == "ok":
                    batch.append(payload[0])
                    n_ok += 1
                    if len(batch) >= args.batch_size:
                        db.upsert_pairs(conn, args.feed, batch, router_version)
                        batch.clear()
                else:
                    failures.append(tuple(payload))
                if n_seen % 1000 == 0:
                    print(f"feed {args.feed}: progress {n_seen}/{len(todo)} "
                          f"(ok={n_ok} fail={len(failures)})")
            if batch:
                db.upsert_pairs(conn, args.feed, batch, router_version)

        # 7. Fail-fast on any pair failure
        if failures:
            msg = f"{len(failures)} pairs failed; first 5: {failures[:5]}"
            raise RuntimeError(msg)

        # 8. Verify: every pair must have exactly 2 walk rows (fwd + rev)
        with conn.cursor() as cur:
            cur.execute(
                "SELECT count(*) FROM ref.transfer_pairs WHERE feed_version = %s",
                (args.feed,),
            )
            n_pair_rows = cur.fetchone()[0]
            cur.execute(
                "SELECT count(*) FROM ref.walk_pairs WHERE feed_version = %s",
                (args.feed,),
            )
            n_walk_rows = cur.fetchone()[0]

        if n_walk_rows != 2 * n_pair_rows:
            raise RuntimeError(
                f"row count mismatch: transfer_pairs={n_pair_rows}, "
                f"walk_pairs={n_walk_rows}, expected walk_pairs={2 * n_pair_rows}"
            )

        db.mark_ok(conn, args.feed, n_pair_rows, router_version)
        print(f"feed {args.feed}: ok — {n_pair_rows} pairs → {n_walk_rows} walk rows")

    except Exception as e:
        tb = traceback.format_exc()
        print(f"feed {args.feed}: FAILED: {e}\n{tb}", file=sys.stderr)
        try:
            conn.rollback()
        except Exception:
            pass
        try:
            db.mark_failed(conn, args.feed, f"{type(e).__name__}: {e}\n{tb[-1500:]}")
        except Exception as mark_err:
            print(f"feed {args.feed}: could not mark failed: {mark_err}",
                  file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()