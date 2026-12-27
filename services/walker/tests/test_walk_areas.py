"""Regression for libosmium's empty multipolygon output, using invented coordinates."""

from pathlib import Path
import tempfile
import sys
import unittest

import osmium
import shapely as sh

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "vendor"))
import walk_graph as G


class MalformedArea(unittest.TestCase):
    def test_bad_area(self):
        with tempfile.TemporaryDirectory() as folder:
            p = str(Path(folder) / "bad.osm.pbf")
            with osmium.SimpleWriter(p) as out:
                for i, (x, y) in enumerate(
                    [(0, 0), (10, 0), (20, 0), (0, 20), (20, 20), (30, 30), (45, 40)], 1
                ):
                    out.add_node(
                        osmium.osm.mutable.Node(
                            id=i, location=(-79.4 + x * 0.00001, 43.65 + y * 0.00001)
                        )
                    )
                for i, (refs, tags) in enumerate(
                    [
                        ([1, 2, 3, 1], {"building": "yes"}),
                        ([1, 5, 4, 3, 1], {"natural": "water"}),
                        ([1, 2, 1, 2, 1], {"amenity": "parking"}),
                        ([1, 4, 3, 1], {"building": "yes"}),
                        ([6, 7], {"highway": "footway"}),
                    ]
                ):
                    out.add_way(
                        osmium.osm.mutable.Way(id=817080331 + i, nodes=refs, tags=tags)
                    )
                out.add_relation(
                    osmium.osm.mutable.Relation(
                        id=70,
                        members=[("w", 817080332, "outer")],
                        tags={"type": "multipolygon", "building": "yes"},
                    )
                )
            reader = G.Reader()
            reader.apply_file(p, locations=True, idx="flex_mem")
            self.assertIn(817080331, reader.bad_ways)
            reader.bad_relations.add(70)
            reader.recover_barriers(p)
            self.assertGreaterEqual(reader.area_stats["barriers_recovered"], 2)
            self.assertEqual(reader.area_stats["parking_only_skipped"], 1)
            self.assertTrue(all(x.is_valid and x.area > 0 for x in reader.blocks))
            test = sh.Point(G.PROJECT.transform(-79.39981, 43.65018))
            self.assertTrue(any(g.covers(test) for g in reader.blocks))
            data = G.read(p, None, None, 1.35, "infer")
            self.assertEqual(len(data["u"]), 1)
            self.assertGreaterEqual(data["stats"]["barriers_recovered"], 1)

    def test_missing_source_stops_build(self):
        with tempfile.TemporaryDirectory() as folder:
            path = str(Path(folder) / "empty.osm.pbf")
            with osmium.SimpleWriter(path):
                pass
            reader = G.Reader()
            reader.bad_ways.add(1)
            with self.assertRaisesRegex(ValueError, "Missing source ways"):
                reader.recover_barriers(path)


if __name__ == "__main__":
    unittest.main()
