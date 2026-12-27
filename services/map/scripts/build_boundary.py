#!/usr/bin/env python3
"""Build a service-area boundary from StatCan census divisions, driven by config/boundary.json.

  python scripts/build_boundary.py --list                  # show Ontario region codes
  python scripts/build_boundary.py                         # build from config
  python scripts/build_boundary.py --stops stops.csv       # also report stop coverage
  python scripts/build_boundary.py --input saved.geojson   # offline: use a saved query result
"""
import argparse, csv, json, ssl, sys, urllib.parse, urllib.request
from pathlib import Path

import numpy as np
import shapely
from pyproj import Transformer
from shapely.geometry import Point, mapping, shape
from shapely.ops import unary_union
from shapely.prepared import prep
from shapely.validation import make_valid

ROOT = Path(__file__).resolve().parent.parent
TO_M = Transformer.from_crs(4326, 32617, always_xy=True)   # UTM 17N, meters
TO_LL = Transformer.from_crs(32617, 4326, always_xy=True)


def ssl_context():
    try:
        import truststore
        return truststore.SSLContext(ssl.PROTOCOL_TLS_CLIENT)   # macOS keychain
    except ImportError:
        return ssl.create_default_context()


def reproject(geom, tr):
    return shapely.transform(geom, lambda c: np.column_stack(tr.transform(c[:, 0], c[:, 1])))


def query(src, where, with_geometry):
    p = {"where": where, "outFields": f"{src['id_field']},{src['name_field']}", "f": "geojson"}
    if with_geometry:
        p.update(outSR=4326, geometryPrecision=5)
    else:
        p["returnGeometry"] = "false"
    url = f"{src['query_url']}?{urllib.parse.urlencode(p)}"
    with urllib.request.urlopen(url, timeout=120, context=ssl_context()) as r:
        data = json.load(r)
    if "error" in data:
        sys.exit(f"service error: {data['error']}")
    return data


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--config", default=str(ROOT / "config/boundary.json"))
    ap.add_argument("--list", action="store_true", help="list Ontario census divisions and exit")
    ap.add_argument("--input", help="saved GeoJSON query result instead of calling the service")
    ap.add_argument("--stops", help="CSV with lon,lat columns for a coverage report")
    a = ap.parse_args()

    cfg = json.loads(Path(a.config).read_text())
    src, regions = cfg["source"], cfg["regions"]
    idf, namef = src["id_field"], src["name_field"]

    if a.list:
        data = query(src, f"{idf} LIKE '35%'", with_geometry=False)
        for f in sorted(data["features"], key=lambda f: f["properties"][idf]):
            print(f["properties"][idf], f["properties"][namef])
        return

    if a.input:
        data = json.loads(Path(a.input).read_text())
    else:
        where = f"{idf} IN ({','.join(repr(c) for c in regions)})"
        data = query(src, where, with_geometry=True)

    feats = [f for f in data["features"] if str(f["properties"][idf]) in regions]
    found = {str(f["properties"][idf]): f["properties"][namef] for f in feats}
    print("found:", found)
    missing = set(regions) - set(found)
    if missing:
        sys.exit(f"missing codes {sorted(missing)}; nothing written")
    for code, name in found.items():          # guards against a mistyped code
        if name.strip().lower() != regions[code].strip().lower():
            sys.exit(f"code {code} is '{name}', config says '{regions[code]}'; nothing written")

    geoms = [make_valid(shape(f["geometry"])) for f in feats]
    area = unary_union([reproject(g, TO_M) for g in geoms])
    if cfg.get("buffer_m", 0):
        area = area.buffer(cfg["buffer_m"])
    if cfg.get("simplify_m", 0):
        area = area.simplify(cfg["simplify_m"])
    area = make_valid(area)
    km2 = area.area / 1e6
    if km2 < 1000:
        sys.exit(f"area is only {km2:.0f} km2, which looks wrong; nothing written")
    ll = reproject(area, TO_LL)
    print(f"area: {km2:.0f} km2, bounds: {tuple(round(x, 4) for x in ll.bounds)}")

    out = ROOT / cfg["output"]
    out.write_text(json.dumps({"type": "FeatureCollection", "features": [{
        "type": "Feature",
        "properties": {"name": cfg["name"], "regions": sorted(found.values()),
                       "buffer_m": cfg.get("buffer_m", 0), "source": src["attribution"]},
        "geometry": mapping(ll)}]}))
    print("wrote", out)

    if a.stops:
        ready, inside, outside = prep(ll), 0, 0
        for r in csv.DictReader(open(a.stops)):
            try:
                pt = Point(float(r["lon"]), float(r["lat"]))
            except (ValueError, KeyError):
                continue
            if ready.contains(pt):
                inside += 1
            else:
                outside += 1
        print(f"stops inside: {inside}, outside: {outside}")


if __name__ == "__main__":
    main()
