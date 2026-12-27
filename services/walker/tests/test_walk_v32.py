"""Small metric fixtures for walk_graph, including a divided main road at a T."""

from pathlib import Path
import sys
import unittest
import tempfile
from shapely.geometry import LineString, box
import json
import osmium

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "vendor"))
import walk_graph as G
import walk_router as R
from export_walk_v32 import export


def way(i, h, xy, **t):
    return G.Way(i, LineString(xy), tuple(xy), dict(t, highway=h))


def path(i, xy, **t):
    return way(i, "footway", xy, **t)


def fixture():
    # Roads run in opposite directions. A short connecting road ends at
    # the east carriageway. No crossing of Victoria Park is marked here.
    return [
        way(
            1,
            "primary",
            [(-4, -60), (-4, 0), (-4, 60)],
            name="Victoria Park",
            oneway="yes",
        ),
        way(
            2,
            "primary",
            [(4, 60), (4, 0), (4, -60)],
            name="Victoria Park",
            oneway="yes",
        ),
        way(3, "residential", [(4, 0), (70, 0)], name="Deanvar"),
    ]


def run(ways, nodes=None, **kw):
    d = G.build(ways, nodes or {}, **kw)
    R.init(d)
    return d


def reach(a, b):
    def snap(pt):
        return R.snap_to_path(*R.INV.transform(*pt))

    s, t = snap(a), snap(b)
    return s is not None and t is not None and bool(R.solve_alternatives(s, t))


def lines(d):
    return [
        LineString(d["coords"][a:b])
        for a, b in zip(d["offsets"][:-1], d["offsets"][1:])
    ]


class Topology(unittest.TestCase):
    def test_partial_sidewalk_on_split_bend(self):
        d = run(
            [
                way(1, "primary", [(0, 0), (0, 50)], name="A", sidewalk="right"),
                way(2, "primary", [(0, 50), (5, 100)], name="A", sidewalk="right"),
            ]
        )
        self.assertEqual(len(d["u"]), 1)
        self.assertEqual(len(d["coords"]), 3)
        self.assertEqual(set(d["labels"][0][-1]), {1, 2})

    def test_conditional_and_sidewalk_separate(self):
        d = run(
            [
                way(1, "primary", [(0, 0), (100, 0)], sidewalk="separate"),
                way(
                    2,
                    "residential",
                    [(0, 50), (100, 50)],
                    **{"sidewalk:left": "no", "sidewalk:right": "yes"},
                ),
                path(3, [(1, 3), (99, 3)], **{"foot:conditional": "no @ (Mo-Fr)"}),
            ]
        )
        self.assertEqual(len(d["u"]), 1)
        self.assertEqual(d["labels"][0][2], "right")

    def test_offset_overlap_has_same_side_continuity(self):
        d = run(
            [
                way(1, "primary", [(0, 0), (100, 0)]),
                path(2, [(20, 11.8), (75, 11.8)], footway="sidewalk"),
            ]
        )
        self.assertEqual(d["stats"].get("aligned_real_ends"), 2)
        self.assertTrue(reach((3, 11), (92, 11)))
        self.assertFalse(reach((3, 11), (92, -11)))

    def test_no_join_through_fence(self):
        run(
            [
                way(1, "primary", [(0, 0), (100, 0)]),
                path(2, [(20, 11.8), (75, 11.8)], footway="sidewalk"),
            ],
            blocks=[LineString([(0, 11.4), (80, 11.4)])],
        )
        self.assertFalse(reach((3, 11), (65, 11.8)))

    def test_road_cut_retains_both_long_approaches(self):
        d = run(
            [
                way(1, "primary", [(0, -100), (0, 100)], sidewalk="no"),
                path(2, [(-40, 0), (-15, 0), (0, 0), (15, 0), (40, 0)]),
            ]
        )
        self.assertEqual(sum(d["length"]), 50)
        self.assertFalse(reach((-22, 0), (30, 0)))

    def test_on_path_click_and_stop_only(self):
        w = path(1, [(630000, 4835000), (630100, 4835000)])
        run([w])
        p, q, r = [
            R.INV.transform(*a)
            for a in [(630005, 4835000), (630055, 4835000), (630056, 4835003)]
        ]
        self.assertAlmostEqual(
            R.get_route(*p[::-1], *q[::-1])["distance"], 50, places=4
        )
        self.assertIn("error", R.get_route(*p[::-1], *r[::-1]))
        key = ("demo", ("a", *p[::-1], "", []), ("b", *r[::-1], "", []), 50.0, False)
        self.assertIsNone(R.solve_pair(key))

    def test_median_road_link_removed(self):
        d = run(fixture() + [way(4, "residential", [(-4, 0), (4, 0)])])
        self.assertEqual(d["stats"]["median_links_suppressed"], 1)
        self.assertFalse(any(g.intersects(box(-4, -55, 4, 55)) for g in lines(d)))
        self.assertFalse(reach((-9.5, 30), (9.5, 30)))

    def test_branch_survives_contraction(self):
        d = run([path(0, [(0, 1), (10, 1), (20, 1)]), path(1, [(10, 1), (10, 15)])])
        self.assertEqual(len(d["u"]), 3)
        self.assertTrue(reach((2, 1), (10, 14)))

    def test_long_route_cost_and_curve(self):
        d = run(
            [
                path(1, [(630000, 4835000), (630010, 4835000)]),
                path(2, [(630010, 4835000), (630040, 4835060), (630080, 4835000)]),
                path(3, [(630080, 4835000), (630100, 4835000)]),
            ]
        )
        a = R.INV.transform(630001, 4835000)
        b = R.INV.transform(630095, 4835000)
        ans = R.get_route(*a[::-1], *b[::-1], 1)
        self.assertAlmostEqual(ans["distance"], sum(d["length"]) - 6, places=4)
        self.assertGreater(len(ans["coordinates"]), 3)

    def test_station_no_synthetic_platforms(self):
        p = G.PROJECT.transform(630000, 4835000, direction="INVERSE")
        station = dict(
            stops={
                str(i): dict(
                    lat=p[1], lon=p[0] + i * 0.00001, location_type="0" if i else "2"
                )
                for i in range(3)
            },
            pathways={
                "0": [
                    {"to": "1", "reversible": True, "pathway_mode": "2"},
                    {"to": "2", "reversible": False, "pathway_mode": "1"},
                ]
            },
        )
        d = run(
            [path(1, [(630000, 4835000), (630100, 4835000)])],
            station=station,
            seconds=lambda _: 12,
        )
        self.assertEqual(list(d["kind"]), [0, 6])
        self.assertEqual(list(d["steps"]), [False, True])

    def test_divided_t(self):
        d = run(fixture())
        self.assertEqual(d["stats"]["median_sides_suppressed"], 2)
        self.assertFalse(reach((-9.5, 20), (9.5, 20)))
        self.assertTrue(reach((9.5, 20), (9.5, -20)))
        self.assertTrue(reach((9.5, 20), (42, 6)))
        self.assertFalse(any(g.intersects(box(-4, -55, 4, 55)) for g in lines(d)))
        self.assertTrue(any(l[3] == "local_junction" for l in d["labels"]))
        self.assertEqual(d["stats"]["crossing_edges"], 1)

    def test_each_carriageway_needs_evidence(self):
        roads = fixture()
        for w in roads[:2]:
            x = w.line.coords[0][0]
            coords = (
                [w.line.coords[0], (x, 25), *list(w.line.coords)[1:]]
                if x > 0
                else [*list(w.line.coords)[:2], (x, 25), w.line.coords[-1]]
            )
            w.line, w.refs = LineString(coords), tuple(coords)
        roads.append(
            path(4, [(-9.5, 25), (-4, 25), (4, 25), (9.5, 25)], footway="crossing")
        )
        nodes = {(-4, 25): {"crossing:markings": "zebra"}}
        run(roads, nodes)
        self.assertFalse(reach((-9.5, 40), (9.5, 40)))
        nodes[(4, 25)] = {"crossing": "traffic_signals"}
        run(roads, nodes)
        self.assertTrue(reach((-9.5, 40), (9.5, 40)))

    def test_unmarked_and_vehicle_signal_are_not_proof(self):
        for t in (
            {},
            {"highway": "traffic_signals"},
            {"crossing": "unmarked"},
            {"crossing": "marked"},
        ):
            run(
                [
                    way(1, "secondary", [(0, -20), (0, 0), (0, 20)]),
                    path(2, [(-9, 0), (0, 0), (9, 0)], footway="crossing"),
                ],
                {(0, 0): t},
            )
            self.assertFalse(reach((-9, 10), (9, 10)))

    def test_split_path_touch_cannot_bypass_rule(self):
        d = run(
            [
                way(1, "primary", [(0, -20), (0, 0), (0, 20)]),
                path(2, [(-11, 0), (0, 0)]),
                path(3, [(0, 0), (11, 0)]),
            ]
        )
        self.assertFalse(reach((-11, 15), (11, 15)))
        self.assertEqual(d["stats"]["rejected_road_hits"], 2)

    def test_midblock_local_rejected(self):
        run(
            [
                way(1, "residential", [(0, -50), (0, 50)]),
                path(2, [(-6, 0), (6, 0)], footway="crossing", crossing="zebra"),
            ]
        )
        self.assertFalse(reach((-6, 10), (6, 10)))

    def test_highway_and_restrictions(self):
        ways = [
            way(0, "motorway", [(0, -10), (0, 10)]),
            way(1, "trunk", [(10, -10), (10, 10)]),
            path(3, [(-4, 0), (17, 0)], crossing="zebra", footway="crossing"),
            path(4, [(20, 0), (30, 0)], access="private"),
            way(5, "cycleway", [(20, 1), (30, 1)]),
            way(6, "service", [(20, 2), (30, 2)], service="parking_aisle"),
            way(7, "residential", [(20, 3), (30, 3)], sidewalk="no"),
        ]
        d = run(ways)
        self.assertEqual(list(d["kind"]), [G.K_SERVICE])
        self.assertEqual(int(d["tier"][0]), 3)

    def test_no_jump_no_island_merge(self):
        run(
            [path(1, [(0, 0), (10, 0)]), path(2, [(11, 0), (30, 0)])],
            blocks=[box(10.2, -5, 10.7, 5)],
        )
        self.assertTrue(reach((12, 0), (24, 0)))
        self.assertFalse(reach((0, 0), (12, 0)))
        self.assertFalse(reach((0, 0.5), (4, 0)))
        self.assertEqual(len(R.MAIN_IDS), 2)
        self.assertEqual(len(set(R.comp)), 2)

    def test_wall_cuts_inferred_path(self):
        d = run(
            [way(1, "residential", [(0, 0), (80, 0)], sidewalk="left")],
            blocks=[LineString([(40, 4), (40, 8)])],
        )
        self.assertFalse(reach((35, 6), (45, 6)))
        self.assertEqual(len(d["u"]), 2)

    def test_bridge_not_street_junction(self):
        d = run(
            [
                path(0, [(0, 0), (50, 0)]),
                path(1, [(20, -20), (20, 20)], bridge="yes", layer="1"),
            ]
        )
        self.assertEqual(len(set(R.comp)), 2)
        self.assertEqual(len(R.MAIN_IDS), 1)
        self.assertEqual(list(d["kind"]), [0, 7])

    def test_no_duplicate_real_and_virtual(self):
        ways = [
            way(1, "secondary", [(0, 0), (90, 0)]),
            path(2, [(20, 9), (60, 9)], footway="sidewalk"),
            path(3, [(60, 9), (20, 9)], footway="sidewalk"),
        ]
        d = run(ways)
        self.assertTrue(reach((2, 9), (88, 9)))
        self.assertAlmostEqual(sum(d["length"]), 180)
        self.assertEqual(d["stats"]["duplicates_removed"], 1)

    def test_contract_keep_bend(self):
        points = [(0, 0), (10, 0.5), (20, 0.8), (30, 1.1), (40, 1.0)]
        d = run([path(i, [a, b]) for i, (a, b) in enumerate(zip(points, points[1:]))])
        self.assertEqual(len(d["nx"]), 2)
        self.assertEqual(len(d["coords"]), 5)
        self.assertAlmostEqual(d["length"][0], LineString(points).length)

    def test_no_surface_connection_for_different_ids(self):
        a = path(1, [(0, 0), (1, 1)])
        b = path(2, [(1, 1), (2, 2)])
        a.refs = (55, 56)
        b.refs = (57, 58)
        run([a, b])
        self.assertFalse(reach((0, 0), (2, 2)))

    def test_opaque_rail_and_overpass(self):
        d = run(
            [
                way(1, "", [(0, -10), (0, 10)], railway="rail"),
                path(2, [(-20, 0), (20, 0)]),
                path(3, [(-10, 5), (10, 5)], bridge="yes"),
            ]
        )
        self.assertEqual(list(d["kind"]), [G.K_SKYWALK])

    def test_modes(self):
        ways = [
            way(1, "primary", [(0, -20), (0, 10)], sidewalk="right"),
            way(2, "residential", [(100, -20), (100, 10)]),
            path(3, [(200, 0), (210, 0)]),
        ]
        self.assertEqual(run(ways, mapped_only=True)["stats"]["inferred"], 1)
        self.assertEqual(run(ways, virtual=False)["stats"]["inferred"], 0)

    def test_export(self):
        with tempfile.TemporaryDirectory() as tmp:
            run([path(1, [(0, 0), (20, 0)]), way(2, "steps", [(20, 0), (30, 0)])])
            out = Path(tmp) / "graph"
            export(out, geojson=True)
            self.assertEqual((out / "steps.bin").read_bytes(), bytes([0, 1]))
            self.assertEqual(
                len(json.loads((out / "walk.geojson").read_text())["features"]), 2
            )
            with self.assertRaises(FileExistsError):
                export(out)

    def test_osm_pbf_read(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "demo.osm.pbf"
            with osmium.SimpleWriter(str(p)) as writer:
                for i, (x, y) in enumerate(
                    [(0, -40), (0, 0), (0, 40), (-20, 0), (20, 0)], 1
                ):
                    lon, lat = (
                        R.INV.transform(630000 + x, 4835000 + y)
                        if hasattr(R, "INV")
                        else G.PROJECT.transform(
                            630000 + x, 4835000 + y, direction="INVERSE"
                        )
                    )
                    writer.add_node(
                        osmium.osm.mutable.Node(
                            id=i,
                            location=(lon, lat),
                            tags={"crossing": "zebra"} if i == 2 else {},
                        )
                    )
                writer.add_way(
                    osmium.osm.mutable.Way(
                        id=7, nodes=[1, 2, 3], tags={"highway": "primary"}
                    )
                )
                writer.add_way(
                    osmium.osm.mutable.Way(
                        id=8,
                        nodes=[4, 2, 5],
                        tags={"highway": "footway", "footway": "crossing"},
                    )
                )
            data = G.read(str(p), None, None, 1.35, "infer")
            self.assertTrue(any(l[3] == "zebra" for l in data["labels"]))


if __name__ == "__main__":
    unittest.main()
