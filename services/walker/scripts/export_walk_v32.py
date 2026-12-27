"""Export one previously unpublished graph directory. Never overwrite a live graph."""

import argparse
import csv
import json
import os
from pathlib import Path
import sys
import tempfile
import shutil
import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "vendor"))
os.environ.setdefault(
    "GTFS_DIR", os.environ.get("WALK_STATION_DIR", "/state/cache/gtfs-station")
)
import walk_router as R


def coverage(stops):
    """Count boardable stop coordinates with an accepted walking connection."""
    total = on = 0
    with open(stops, encoding="utf-8-sig", newline="") as f:
        for row in csv.DictReader(f):
            if row.get("location_type", "") not in ("", "0", "4"):
                continue
            total += 1
            try:
                lon, lat = float(row["stop_lon"]), float(row["stop_lat"])
            except (ValueError, KeyError, TypeError):
                continue
            on += R.snap_to_path(lon, lat, role="stop") is not None
    return dict(stops=total, connected=on, rejected=total - on)


def samples():
    """Sample different edges in the same component, without changing any live snaps."""
    ids = R.MAIN_IDS
    if len(ids) < 2:
        return []
    rng = np.random.default_rng(32)
    ids = rng.choice(ids, min(len(ids), 60000), replace=False)
    # A midpoint of a real polyline segment, never a chord through a bend.
    idx = (R.OFFSETS[ids] + R.OFFSETS[ids + 1] - 1) // 2
    pts = (R.COORDS[idx] + R.COORDS[idx + 1]) / 2
    lon, lat = R.INV.transform(pts[:, 0], pts[:, 1])
    comps = R.comp[R.U[ids]]
    bins = {}
    pairs = []
    for i, (x, y) in enumerate(pts):
        key = (int(comps[i]), int(x // 900), int(y // 900))
        bucket = bins.setdefault(key, [])
        for j in reversed(bucket[-6:]):
            if 120**2 <= (x - pts[j, 0]) ** 2 + (y - pts[j, 1]) ** 2 <= 1000**2:
                pairs.append(
                    [float(lat[i]), float(lon[i]), float(lat[j]), float(lon[j])]
                )
                break
        bucket.append(i)
        if len(pairs) >= 25000:
            break
    return pairs


def export(out, stops=None, geojson=False, benchmark=False):
    out = Path(out)
    out.parent.mkdir(parents=True, exist_ok=True)
    if out.exists():
        raise FileExistsError(f"Choose a new staging directory: {out}")
    if not len(R.MAIN_IDS):
        raise ValueError("No eligible street-level edges")
    report = dict(
        R.STATS,
        signature=R.BUILD_SIG,
        version=R.BUILD_VERSION,
        virtual_mode=R.MODE,
        crs=R.FWD.target_crs.to_epsg(),
        components=len(np.unique(R.comp)),
        query_edges=len(R.MAIN_IDS),
    )
    if stops:
        report["coverage"] = coverage(stops)
    if report["crs"] != 32617 or np.any(R.TIER[np.isin(R.KIND, [6, 7])] != 0):
        raise ValueError("Invalid graph projection or sheltered edge tier")
    tmp = Path(tempfile.mkdtemp(dir=out.parent, prefix=".walk-stage-"))
    try:
        for key, arr, dtype in [
            ("access_xy", R.ACCESS["xy"], "<f8"),
            ("access_offsets", R.ACCESS["offsets"], "<u4"),
            ("access_kind", R.ACCESS["kind"], "u1"),
            ("access_doors", R.ACCESS["doors"], "<f8"),
            ("access_lateral", R.ACCESS["lateral"], "u1"),
            ("nx", R.NX, "<f8"),
            ("ny", R.NY, "<f8"),
            ("u", R.U, "<u4"),
            ("v", R.V, "<u4"),
            ("length", R.LENGTH, "<f4"),
            ("w", R.W, "<f4"),
            ("mult", R.BASE_MULT, "<f4"),
            ("pen", R.BASE_PEN, "<f4"),
            ("tier", R.TIER, "u1"),
            ("steps", R.STEPS, "u1"),
            ("kind", R.KIND, "u1"),
            ("coords", R.COORDS, "<f8"),
            ("offsets", R.OFFSETS, "<u4"),
            ("main_ids", R.MAIN_IDS, "<u4"),
            ("safe_main_ids", R.SAFE_MAIN_IDS, "<u4"),
        ]:
            data = np.ascontiguousarray(arr, dtype=dtype)
            if not np.isfinite(data).all():
                raise ValueError(key)
            data.tofile(tmp / (key + ".bin"))
        with (tmp / "edges.csv").open("w", encoding="utf-8", newline="") as stream:
            writer = csv.writer(stream)
            writer.writerow(
                [
                    "edge",
                    "kind",
                    "highway",
                    "name",
                    "side",
                    "crossing_evidence",
                    "type",
                    "source_way_ids",
                    "length_m",
                    "steps",
                ]
            )
            for i, (hw, name, side, proof, typ, src) in enumerate(R.LABELS):
                writer.writerow(
                    [
                        i,
                        R.KIND[i],
                        hw,
                        name,
                        side,
                        proof,
                        typ,
                        "|".join(map(str, src)),
                        round(R.LENGTH[i], 3),
                        int(R.STEPS[i]),
                    ]
                )
        if geojson:
            with (tmp / "walk.geojson").open("w", encoding="utf-8") as f:
                f.write('{"type":"FeatureCollection","features":[')
                for i, (hw, name, side, proof, typ, src) in enumerate(R.LABELS):
                    xy = R.COORDS[R.OFFSETS[i] : R.OFFSETS[i + 1]]
                    lon, lat = R.INV.transform(xy[:, 0], xy[:, 1])
                    props = dict(
                        edge=i,
                        kind=int(R.KIND[i]),
                        highway=hw,
                        name=name,
                        side=side,
                        evidence=proof,
                        path_type=typ,
                        osm_way_ids=src,
                        inferred=bool(side),
                    )
                    if i:
                        f.write(",")
                    json.dump(
                        dict(
                            type="Feature",
                            properties=props,
                            geometry=dict(
                                type="LineString",
                                coordinates=np.column_stack((lon, lat)).tolist(),
                            ),
                        ),
                        f,
                        separators=(",", ":"),
                    )
                f.write("]}")
        if benchmark:
            pairs = samples()
            report["benchmark_pairs"] = len(pairs)
            (tmp / "walk-samples.json").write_text(json.dumps(pairs))
        (tmp / "walk-v32.json").write_text(json.dumps(report, indent=2) + "\n")
        tmp.chmod(0o755)
        tmp.rename(out)
    except BaseException:
        shutil.rmtree(tmp, ignore_errors=True)
        raise
    print(json.dumps(report, indent=2))
    if not stops:
        print(
            "Stop coverage unavailable. Supply --stops with a stop_lat,stop_lon CSV before rollout."
        )
    return report


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("out")
    ap.add_argument("--stops", help="GTFS stops.txt or CSV with stop_lat and stop_lon")
    ap.add_argument(
        "--geojson",
        action="store_true",
        help="For map review, preferably on a small extract",
    )
    ap.add_argument("--benchmark", action="store_true")
    args = ap.parse_args()
    R.init()
    stops = Path(R.GTFS_DIR) / "stops.txt"
    export(
        args.out,
        args.stops or (stops if stops.is_file() else None),
        args.geojson,
        args.benchmark,
    )
