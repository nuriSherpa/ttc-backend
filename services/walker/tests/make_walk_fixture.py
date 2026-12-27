"""Write a synthetic T junction and stop list for the Rust interoperability test.
These are arbitrary UTM test coordinates, never a real street extract.
"""

import osmium
import sys
from pathlib import Path
import csv

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "vendor"))
import walk_graph as G

if len(sys.argv) != 2:
    raise SystemExit("usage: make_walk_fixture.py NEW_DIRECTORY")
root = Path(sys.argv[1])
root.mkdir(parents=True, exist_ok=False)
p = root / "sample.osm.pbf"


def proj(x, y):
    return G.PROJECT.transform(630000 + x, 4835000 + y, direction="INVERSE")


with osmium.SimpleWriter(str(p)) as writer:
    for i, (x, y) in enumerate(
        [
            (-4, -60),
            (-4, 0),
            (-4, 60),
            (4, 60),
            (4, 0),
            (4, -60),
            (70, 0),
            (100, 0),
            (101, 0),
            (101, 10),
            (100, 10),
            (110, 0),
            (120, 0),
        ],
        1,
    ):
        lon, lat = proj(x, y)
        writer.add_node(osmium.osm.mutable.Node(id=i, location=(lon, lat)))
    for i, ids, t in [
        (1, [1, 2, 3], dict(highway="primary", name="Victoria Park", oneway="yes")),
        (2, [4, 5, 6], dict(highway="primary", name="Victoria Park", oneway="yes")),
        (3, [5, 7], dict(highway="residential", name="Deanvar")),
        (4, [8, 9, 10, 11, 8], dict(building="yes")),
        (5, [12, 13], dict(highway="steps")),
    ]:
        writer.add_way(osmium.osm.mutable.Way(id=i, nodes=ids, tags=t))
with (root / "stops.txt").open("w") as f:
    wr = csv.writer(f)
    wr.writerow(["stop_id", "stop_lat", "stop_lon"])
    for i, (x, y) in enumerate([(-9.5, 20), (9.5, 20), (9.5, -20), (32, 6), (32, 1)]):
        lon, lat = proj(x, y)
        wr.writerow([i, lat, lon])
