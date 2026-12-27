"""Run with unittest discovery in the walker image."""
import tempfile
import unittest
from pathlib import Path

import osmium
from test_walk_v32 import G, R, LineString, box, path, run, way


class Access(unittest.TestCase):
    x, y = 630000, 4835000

    def point(self, dx, dy):
        return R.INV.transform(self.x + dx, self.y + dy)

    def setUp(self):
        self.walk = path(1, [(self.x, self.y), (self.x + 100, self.y)], footway="sidewalk")
        self.plaza = box(self.x - 2, self.y - 2, self.x + 110, self.y + 30)

    def test_lateral_and_cost(self):
        run([self.walk])
        a, b = self.point(10, 1), self.point(60, 2)
        self.assertIsNotNone(R.snap_to_path(*a, role="gps"))
        self.assertIsNone(R.snap_to_path(*b, role="gps"))
        self.assertIsNone(R.snap_to_path(*self.point(-1, 0), role="stop"))
        rec = R.solve_pair(("pair", ("a", *a[::-1], "", []), ("b", *b[::-1], "", []), 50, False))
        self.assertAlmostEqual(rec["distance_m"], 53, places=1)
        self.assertEqual(len(rec["segments"]), 3)

    def test_obstacles_and_no_fallback(self):
        other = path(2, [(self.x, self.y+10), (self.x+100, self.y+10)])
        for obstacle in [LineString([(self.x, self.y+.5), (self.x+50, self.y+.5)]),
                         box(self.x+2, self.y+.5, self.x+12, self.y+3)]:
            run([self.walk, other], blocks=[obstacle], plazas=[self.plaza])
            self.assertIsNone(R.snap_to_path(*self.point(10, 1), role="gps"))
            self.assertIsNotNone(R.snap_to_path(*self.point(60, 1), role="gps"))

    def test_road_and_rail(self):
        for tags in [dict(highway="primary"), dict(highway="residential"),
                     dict(highway="motorway"), dict(railway="rail")]:
            r = way(2, tags.pop("highway", ""), [(self.x, self.y+4), (self.x+100, self.y+4)], **tags)
            run([self.walk, r], virtual=False, plazas=[self.plaza])
            self.assertIsNone(R.snap_to_path(*self.point(50, 8), role="gps"))

    def test_limits_require_public_area(self):
        run([self.walk])
        self.assertIsNone(R.snap_to_path(*self.point(10, 9), role="gps"))
        run([self.walk], plazas=[self.plaza], doors=[(self.x+50, self.y+11, 10),
                                                   (self.x+60, self.y+16, 15)])
        for role, limit in [("gps", 25), ("station", 10), ("building", 15), ("stop", 15)]:
            self.assertIsNotNone(R.snap_to_path(*self.point(20, limit-.1), role=role))
            self.assertIsNone(R.snap_to_path(*self.point(20, limit+.1), role=role))
        self.assertIsNone(R.snap_to_path(*self.point(50, 11), role="gps"))
        self.assertIsNone(R.snap_to_path(*self.point(60, 16), role="gps"))

    def test_osm_building_is_projected(self):
        with tempfile.TemporaryDirectory() as folder:
            p = str(Path(folder) / "building.osm.pbf")
            with osmium.SimpleWriter(p) as out:
                for i, (x, y) in enumerate([(0, 0), (10, 0), (10, 10), (0, 10)], 1):
                    out.add_node(osmium.osm.mutable.Node(id=i, location=self.point(x, y)))
                out.add_way(osmium.osm.mutable.Way(id=1, nodes=[1,2,3,4,1], tags={"building":"yes"}))
            reader = G.Reader()
            reader.apply_file(p, locations=True, idx="flex_mem")
            self.assertTrue(reader.blocks[0].covers(G.Point(self.x+5, self.y+5)))
