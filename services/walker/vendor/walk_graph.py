"""GTA pedestrian topology. All geometric tests use metres in EPSG:32617.

OSM node IDs define real connectivity. A virtual sidewalk may meet another
surface sidewalk at a physical intersection. It can never license a crossing
of a main road. The graph is undirected, so refuse restricted directions.
"""

from collections import Counter, defaultdict
from dataclasses import dataclass, replace
from itertools import pairwise
import math
import re
import time

import numpy as np
import osmium
from pyproj import Transformer, CRS
import shapely as sh
from shapely.geometry import LineString, Point
from shapely.ops import substring

K_REAL, K_VIRTUAL, K_SERVICE, K_CROSS, K_LINK, K_CUT, K_STATION, K_SKYWALK = range(8)
CRS_ID = 32617
PROJECT = Transformer.from_crs(4326, CRS_ID, always_xy=True)
LOCAL = {"residential", "living_street", "unclassified"}
MAIN = {"primary", "secondary", "tertiary"}
EXPRESS = {
    "motorway",
    "trunk",
    "motorway_link",
    "trunk_link",
    "primary_link",
    "secondary_link",
    "tertiary_link",
    "busway",
    "bus_guideway",
    "raceway",
}
ROAD = LOCAL | MAIN | EXPRESS | {"road", "construction"}
PED = {
    "footway",
    "path",
    "pedestrian",
    "steps",
    "corridor",
    "track",
    "bridleway",
    "cycleway",
    "service",
    "parking_aisle",
    "platform",
}
ALLOW = {"yes", "designated", "permissive", "official"}
BLOCK = {
    "wall",
    "retaining_wall",
    "fence",
    "hedge",
    "guard_rail",
    "jersey_barrier",
    "ditch",
    "city_wall",
    "handrail",
    "block",
    "chain",
    "median",
    "gate",
    "lift_gate",
    "swing_gate",
    "stile",
    "turnstile",
}
STEP = {"steps", "stairs"}
OFFSET = {
    "residential": 6.0,
    "unclassified": 6.0,
    "living_street": 4.5,
    "primary": 11.0,
    "secondary": 9.0,
    "tertiary": 7.5,
}
MULT = {"living_street": 0.98, "primary": 1.5, "secondary": 1.15, "tertiary": 1.05}
# At GTA intersections the local crossing can be set back from the node.
# The road itself must participate in the junction. A nearby unrelated
# intersection or driveway cannot grant permission.
CORNER_M = 13.0
# A side or grade is never inferred by searching around a user coordinate.
ON_PATH_M = 0.02
VIRTUAL_SHAPE_M = 0.20
REAL_COVER_M = 2.25
DIVIDED_M = 24.0
MIN_PIECE = 0.02
TAGS = set(
    """highway name ref service access foot footway sidewalk sidewalk:left
sidewalk:right sidewalk:both crossing crossing:signals crossing:markings crossing_ref
crossing:ref traffic_signals:pedestrian traffic_signals:sound railway oneway
oneway:foot foot:forward foot:backward bridge tunnel layer level indoor covered
width lanes dual_carriageway junction area motorroad expressway barrier building
amenity natural water waterway access:conditional foot:conditional construction
conveying public_transport""".split()
)


@dataclass(slots=True)
class Way:
    id: int
    line: object
    refs: tuple
    tags: dict

    @property
    def hw(self):
        return self.tags.get("highway", "")


@dataclass(slots=True, frozen=True)
class Label:
    kind: int
    highway: str
    name: str
    side: str = ""
    evidence: str = ""
    tier: int = 0
    mult: float = 1.0
    penalty: float = 0.0
    steps: bool = False
    surface: bool = True
    path_type: str = ""


@dataclass(slots=True)
class Edge:
    line: object
    label: Label
    a: object
    b: object
    sources: tuple


def ground(t):
    return (
        t.get("layer", "0") in ("0", "")
        and t.get("level", "0") in ("0", "")
        and t.get("bridge", "no") == "no"
        and t.get("tunnel", "no") == "no"
        and t.get("indoor", "no") == "no"
        and t.get("highway") != "corridor"
    )


def allowed(t):
    foot = t.get("foot")
    if foot is not None and foot not in ALLOW:
        return False
    if t.get("foot:conditional") or t.get("access:conditional"):
        return False
    if t.get("access", "yes") not in ALLOW and foot not in ALLOW:
        return False
    if t.get("oneway:foot", "no") not in ("no", "0", "false"):
        return False
    if any(t.get(k, "yes") not in ALLOW for k in ("foot:forward", "foot:backward")):
        return False
    if t.get("highway") in {"cycleway", "bridleway"} and foot not in ALLOW:
        return False
    return (
        t.get("area") != "yes"
        and t.get("service") not in ("drive-through", "drive_through")
        and not t.get("construction")
        and t.get("conveying", "no") in ("no", "reversible")
        and not freeway(t)
    )


def freeway(t):
    return (
        t.get("highway") in EXPRESS
        or t.get("motorroad") == "yes"
        or t.get("expressway") == "yes"
    )


def blocked_node(t):
    return (
        (t.get("barrier") in BLOCK and t.get("foot") not in ALLOW)
        or t.get("foot") in ("private", "no", "use_sidepath")
        or (t.get("access") in ("no", "private") and t.get("foot") not in ALLOW)
    )


def marked(t):
    if t.get("crossing") in ("no", "unmarked") or t.get("foot") in ("no", "private"):
        return ""
    if (
        t.get("crossing") == "zebra"
        or t.get("crossing_ref") == "zebra"
        or t.get("crossing:ref") == "zebra"
        or "zebra" in t.get("crossing:markings", "").split(";")
    ):
        return "zebra"
    if (
        t.get("crossing") == "traffic_signals"
        or t.get("crossing:signals") == "yes"
        or t.get("traffic_signals:pedestrian") == "yes"
    ):
        return "pedestrian_signal"
    return ""


def side_allowed(t, side, mapped_only):
    if (
        not allowed(t)
        or not ground(t)
        or t.get("junction") in ("roundabout", "circular")
    ):
        return False
    value = t.get("sidewalk:" + side, t.get("sidewalk:both", t.get("sidewalk", "")))
    if value in ("both", "yes", side):
        return True
    return not value and not mapped_only


def offset(w):
    t = w.tags
    try:
        width = float(t.get("width", "").removesuffix(" m"))
    except ValueError:
        try:
            width = 3.25 * int(t.get("lanes", ""))
        except ValueError:
            width = 0
    if 2 <= width <= 50:
        return width / 2 + 1.8
    if t.get("oneway") in ("yes", "1", "-1") and w.hw in MAIN:
        return 5.5
    return OFFSET[w.hw]


class Reader(osmium.SimpleHandler):
    """Read tagged points as well as ways. Network-only extracts lose signals."""

    def __init__(self):
        super().__init__()
        self.ways, self.nodes, self.blocks, self.lots = [], {}, [], []
        self.plazas, self.doors = [], []
        self.factory = osmium.geom.WKBFactory()
        self.bad_ways = set()
        self.bad_relations = set()
        self.area_stats = Counter()

    def node(self, n):
        if not n.tags:
            return
        if n.location.valid() and (n.tags.get("entrance") not in (None, "no")
                                   or n.tags.get("railway") == "subway_entrance"):
            x, y = PROJECT.transform(n.location.lon, n.location.lat)
            self.doors.append((x, y, 10 if n.tags.get("railway") == "subway_entrance" else 15))
        if any(
            k in n.tags
            for k in (
                "crossing",
                "highway",
                "barrier",
                "railway",
                "foot",
                "crossing:signals",
                "crossing:markings",
                "access",
            )
        ):
            t = {k: v for k, v in n.tags if k in TAGS}
            if blocked_node(t) and n.location.valid():
                self.blocks.append(
                    Point(PROJECT.transform(n.location.lon, n.location.lat)).buffer(
                        0.15
                    )
                )
            if (
                blocked_node(t)
                or marked(t)
                or t.get("crossing")
                or t.get("railway")
                or t.get("barrier")
                or t.get("highway") in ("crossing", "traffic_signals")
            ):
                self.nodes[n.id] = t

    def way(self, w):
        hw = w.tags.get("highway")
        barrier = w.tags.get("barrier") in BLOCK
        rail = w.tags.get("railway") in ("rail", "light_rail", "tram", "narrow_gauge")
        if not (
            barrier
            or rail
            or hw in PED
            or hw in ROAD
            or w.tags.get("waterway") in ("river", "canal", "stream")
        ):
            return
        t = {k: v for k, v in w.tags if k in TAGS}
        if len(w.nodes) < 2:
            return
        # Refuse clipped input with missing way nodes instead of drawing chords.
        coords = [(n.lon, n.lat) for n in w.nodes]
        if not all(math.isfinite(x) and math.isfinite(y) for x, y in coords):
            raise ValueError(f"Incomplete geometry for OSM way {w.id}")
        line = LineString(np.column_stack(PROJECT.transform(*zip(*coords))))
        if line.length < MIN_PIECE:
            return
        if barrier or t.get("waterway") in ("river", "canal", "stream"):
            if ground(t):
                self.blocks.append(line)
        elif hw in ROAD or hw in PED or rail:
            self.ways.append(Way(w.id, line, tuple(n.ref for n in w.nodes), t))

    def area(self, area):
        t = area.tags
        lot = t.get("amenity") == "parking"
        building = t.get("building", "no") not in (
            "no",
            "roof",
            "canopy",
            "carport",
            "bridge",
        )
        tags = dict(t)
        plaza = (tags.get("highway") in ("footway", "pedestrian", "platform")
                 and tags.get("area") == "yes" and ground(tags)
                 and allowed(dict(tags, area="no")))
        restricted = tags.get("access") in ("private", "no") or tags.get("foot") in ("private", "no")
        if not (plaza or restricted or lot or building or t.get("natural") == "water" or "water" in t):
            return
        barrier = restricted or building or t.get("natural") == "water" or "water" in t
        try:
            # libosmium may emit a zero-ring area. Conversion then fails
            # before Shapely has a geometry on which to call make_valid.
            geom = sh.from_wkb(self.factory.create_multipolygon(area))
            # libosmium WKB is lon/lat. All policy trees use UTM metres.
            geom = sh.transform(geom, lambda xy: np.column_stack(
                PROJECT.transform(xy[:, 0], xy[:, 1])))
            if not geom.is_valid:
                geom = sh.make_valid(geom)
                self.area_stats["areas_repaired"] += 1
            if geom.is_empty or geom.area <= 0:
                raise ValueError("empty area")
        except (RuntimeError, sh.errors.GEOSException, ValueError) as exc:
            self.area_stats["invalid_areas"] += 1
            if barrier:
                target = self.bad_ways if area.from_way() else self.bad_relations
                target.add(area.orig_id())
            else:
                # Parking is only used for cost classification.
                self.area_stats["parking_only_skipped"] += 1
            if self.area_stats["invalid_areas"] <= 10:
                print(
                    f"WALK_INVALID_AREA id={area.id} source={area.orig_id()} "
                    f"barrier={barrier} error={exc}",
                    flush=True,
                )
            return
        if plaza and not barrier:
            self.plazas.append(geom)
        if lot:
            self.lots.append(geom)
        if barrier:
            self.blocks.append(geom)

    def recover_barriers(self, path):
        """Read only affected IDs into Python. No second all-node location index."""
        if not (self.bad_ways or self.bad_relations):
            return

        def selected(kind, ids):
            if ids:
                yield from osmium.FileProcessor(path, kind).with_filter(
                    osmium.filter.IdFilter(list(ids))
                )

        # One hull per source area. This can conservatively block a courtyard,
        # but never opens a shortcut by silently losing an obstacle.
        groups = {(True, wid): {wid} for wid in self.bad_ways}
        for rel in selected(osmium.osm.RELATION, self.bad_relations):
            members = {
                m.ref for m in rel.members if m.type == "w" and m.role != "inner"
            }
            if not members:
                raise ValueError(f"Missing outer ways for blocked relation {rel.id}")
            groups[False, rel.id] = members
        if len(groups) != len(self.bad_ways) + len(self.bad_relations):
            raise ValueError("Missing source relation for an invalid barrier")
        wanted = set().union(*groups.values())
        refs = {
            w.id: tuple(n.ref for n in w.nodes)
            for w in selected(osmium.osm.WAY, wanted)
        }
        missing = wanted - refs.keys()
        if missing:
            raise ValueError(
                f"Missing source ways for blocked areas: {sorted(missing)[:10]}"
            )
        node_ids = set().union(*refs.values())
        xy = {
            n.id: PROJECT.transform(n.location.lon, n.location.lat)
            for n in selected(osmium.osm.NODE, node_ids)
            if n.location.valid()
        }
        absent = node_ids - xy.keys()
        if absent:
            raise ValueError(
                f"Missing barrier nodes: {sorted(absent)[:10]}. Use a complete extract."
            )
        for source, members in groups.items():
            pts = [xy[n] for way in members for n in refs[way]]
            if not pts or not np.isfinite(pts).all():
                raise ValueError(f"Unlocated barrier {source}")
            hull = sh.MultiPoint(pts).convex_hull
            if hull.area == 0:
                hull = hull.buffer(0.15)
            self.blocks.append(hull)
            self.area_stats["barriers_recovered"] += 1
            self.area_stats["largest_recovered_m2"] = max(
                self.area_stats["largest_recovered_m2"], round(hull.area, 1)
            )


def pieces(g):
    if g.is_empty:
        return
    if g.geom_type == "LineString":
        if g.length >= MIN_PIECE:
            yield g
    elif hasattr(g, "geoms"):
        for part in g.geoms:
            yield from pieces(part)


def points(g):
    if g.geom_type == "Point" and not g.is_empty:
        yield g
    elif hasattr(g, "geoms"):
        for part in g.geoms:
            yield from points(part)


def xykey(pt):
    return tuple(round(x, 5) for x in pt)


def oriented(line, p):
    m = line.project(p)
    a = line.interpolate(max(0.0, m - 2))
    b = line.interpolate(min(line.length, m + 2))
    d = max(a.distance(b), 0.000001)
    return (b.x - a.x) / d, (b.y - a.y) / d


def parallel(a, b, p):
    ax, ay = oriented(a, p)
    bx, by = oriented(b, p)
    return abs(ax * bx + ay * by) >= 0.92


def road_class(w):
    if freeway(w.tags):
        return "highway"
    if w.hw in LOCAL:
        return "local"
    if w.hw in MAIN or w.hw == "road":
        return "main"
    if w.tags.get("railway"):
        return "rail"
    return "closed"


class Policy:
    def __init__(self, ways, nodes, blocks=(), lots=(), mapped_only=False):
        self.nodes = nodes
        self.stats = Counter()
        self.mapped_only = mapped_only
        self.roads = [
            w
            for w in ways
            if (w.hw in ROAD or w.tags.get("railway")) and ground(w.tags)
        ]
        self.road_tree = sh.STRtree([w.line for w in self.roads])
        self.block_tree = sh.STRtree(blocks)
        self.lot_tree = sh.STRtree(lots)
        self.corners = defaultdict(list)
        # Use incident road arms, not angular proximity or number of OSM ways.
        arms = defaultdict(set)
        for w in self.roads:
            if w.hw in LOCAL | MAIN and not freeway(w.tags):
                for a, b in pairwise(w.refs):
                    arms[a].add(b)
                    arms[b].add(a)
        for i, w in enumerate(self.roads):
            if w.hw in LOCAL:
                for j, ref in enumerate(w.refs):
                    if (
                        len(arms[ref]) >= 3
                        and nodes.get(ref, {}).get("crossing") != "no"
                    ):
                        self.corners[i].append(Point(w.line.coords[j]))
        del arms
        self.divided = self.divided_sides()
        # Small local centreline links inside a divided road are not streets
        # on which we want to draw an extra sidewalk.
        self.median_links = set()
        dual_nodes = defaultdict(set)
        for i, side in self.divided:
            for ref in self.roads[i].refs:
                dual_nodes[ref].add(i)
        for i, w in enumerate(self.roads):
            if (
                w.hw in LOCAL
                and w.line.length < DIVIDED_M * 1.5
                and w.refs[0] in dual_nodes
                and w.refs[-1] in dual_nodes
                and any(
                    a != b
                    and self.roads[a].tags.get("name") == self.roads[b].tags.get("name")
                    for a in dual_nodes[w.refs[0]]
                    for b in dual_nodes[w.refs[-1]]
                )
            ):
                self.median_links.add(i)
        self.stats["median_links_suppressed"] = len(self.median_links)

    def divided_sides(self):
        # A divided corridor has two outside sidewalks. Suppress the side
        # looking into the median. Keep each road as an independent barrier.
        inside = set()
        for i, w in enumerate(self.roads):
            if w.hw not in MAIN:
                continue
            for j in self.road_tree.query(
                w.line, predicate="dwithin", distance=DIVIDED_M
            ):
                if j <= i:
                    continue
                other = self.roads[j]
                if (
                    other.hw not in MAIN
                    or other.tags.get("name") != w.tags.get("name")
                    or not (
                        w.tags.get("oneway") in ("yes", "1", "-1")
                        and other.tags.get("oneway") in ("yes", "1", "-1")
                        or w.tags.get("dual_carriageway") == "yes"
                    )
                ):
                    continue
                # Require parallel overlap, not merely consecutive pieces.
                for x, y, idx in ((w, other, i), (other, w, j)):
                    for f in (0.25, 0.5, 0.75):
                        p = x.line.interpolate(f, normalized=True)
                        m = y.line.project(p)
                        if not 0.01 < m < y.line.length - 0.01:
                            continue
                        q = y.line.interpolate(m)
                        if not 1.0 < p.distance(q) <= DIVIDED_M or not parallel(
                            x.line, y.line, p
                        ):
                            continue
                        dx, dy = oriented(x.line, p)
                        side = (
                            "left"
                            if dx * (q.y - p.y) - dy * (q.x - p.x) > 0
                            else "right"
                        )
                        inside.add((idx, side))
                        break
        self.stats["median_sides_suppressed"] = len(inside)
        return inside

    def crossing(self, line, tags, refs, virtual=False):
        """Check each road hit, including a touch at either end of a split way."""
        evidence = set()
        for i in self.road_tree.query(line, predicate="intersects"):
            road = self.roads[i]
            role = road_class(road)
            hit = road.line.intersection(line)
            if hit.length > 0 or role in ("highway", "closed"):
                return None
            for p in points(hit):
                node = {}
                for idx, ref in enumerate(road.refs):
                    if (
                        ref in self.nodes
                        and Point(road.line.coords[idx]).distance(p) < 0.002
                    ):
                        tag = self.nodes[ref]
                        if tag.get("crossing") == "no" or blocked_node(tag):
                            return None
                        if not virtual and ref in refs:
                            node = tag
                        break
                if (
                    node.get("crossing") == "no"
                    or tags.get("crossing") == "no"
                    or blocked_node(node)
                ):
                    return None
                if role == "local":
                    if not any(
                        p.distance(q) <= CORNER_M
                        and abs(road.line.project(p) - road.line.project(q)) <= CORNER_M
                        for q in self.corners[i]
                    ):
                        return None
                    evidence.add("local_junction")
                elif role == "rail":
                    if node.get("railway") not in ("crossing", "level_crossing"):
                        return None
                    evidence.add("rail_crossing")
                else:
                    if virtual or "unmarked" in (
                        node.get("crossing"),
                        tags.get("crossing"),
                    ):
                        return None
                    proof = marked(node) or (
                        marked(tags) if tags.get("footway") == "crossing" else ""
                    )
                    if not proof:
                        return None
                    evidence.add(proof)
        return "+".join(sorted(evidence))

    def obstructed(self, line):
        for i in self.block_tree.query(line, predicate="intersects"):
            b = self.block_tree.geometries[i]
            if b.geom_type in ("Polygon", "MultiPolygon") and line.touches(b):
                continue
            return True
        return False

    def real_edges(self, ways):
        walk = [
            w
            for w in ways
            if w.hw in PED and allowed(w.tags) and not w.tags.get("railway")
        ]
        counts = Counter(ref for w in walk for ref in w.refs)
        raw = []
        for w in walk:
            t = w.tags
            coords = list(w.line.coords)
            keys = (
                [0]
                + [k for k in range(1, len(coords) - 1) if counts[w.refs[k]] > 1]
                + [len(coords) - 1]
            )
            if len(keys) == 2 and w.refs[0] == w.refs[-1]:
                keys.insert(1, len(coords) // 2)
            work = list(reversed(list(pairwise(keys))))
            while work:
                a, b = work.pop()
                line = sh.remove_repeated_points(LineString(coords[a : b + 1]))
                if line.length < MIN_PIECE:
                    continue
                refs = w.refs[a : b + 1]
                if any(blocked_node(self.nodes[r]) for r in refs if r in self.nodes):
                    if b - a > 1:
                        work.extend(((k, k + 1) for k in range(b - 1, a - 1, -1)))
                        continue
                    self.stats["blocked_node"] += 1
                    continue
                surface = ground(t)
                proof = ""
                if t.get("bridge", "no") == "no" and t.get("tunnel", "no") == "no":
                    proof = self.crossing(line, t, refs)
                    if proof is None:
                        if b - a > 1:
                            work.extend(((k, k + 1) for k in range(b - 1, a - 1, -1)))
                            continue
                        self.stats["rejected_road_hits"] += 1
                        continue
                if surface and self.obstructed(line):
                    if b - a > 1:
                        work.extend(((k, k + 1) for k in range(b - 1, a - 1, -1)))
                        continue
                    self.stats["obstructed_real"] += 1
                    continue
                kind = K_REAL
                h = w.hw
                if h in ("service", "parking_aisle"):
                    kind = K_SERVICE
                if (
                    not surface
                    or t.get("covered") == "yes"
                    or h == "corridor"
                    or re.search(
                        r"sky\s?walk|sky\s?bridge|pedway", t.get("name", ""), re.I
                    )
                ):
                    kind = K_SKYWALK
                if proof or t.get("footway") == "crossing":
                    kind = K_CROSS
                # A way named "crossing" alone is never crossing permission.
                typ = t.get("footway", t.get("service", ""))
                label = Label(
                    kind,
                    h,
                    t.get("name", ""),
                    evidence=proof,
                    steps=h in STEP,
                    surface=surface,
                    path_type=typ,
                )
                raw.append(Edge(line, label, refs[0], refs[-1], (w.id,)))
        # Batch nearest-road queries for cost classification only. This never
        # creates a node or a link and cannot move the geometry.
        for start in range(0, len(raw), 25000):
            sub = raw[start : start + 25000]
            lines = np.array([e.line for e in sub], dtype=object)
            samples = np.concatenate(
                [
                    sh.line_interpolate_point(lines, f, normalized=True)
                    for f in (0.25, 0.5, 0.75)
                ]
            )
            distances = np.full(len(samples), 1e9)
            if len(self.roads):
                ids, d = self.road_tree.query_nearest(
                    samples, return_distance=True, all_matches=False
                )
                distances[ids[0]] = d
            dist = np.quantile(distances.reshape(3, -1), 0.75, axis=0)
            parking = set(
                self.lot_tree.query(
                    samples[len(sub) : 2 * len(sub)], predicate="intersects"
                )[0]
            )
            for j, e in enumerate(sub):
                l = e.label
                tier = 0 if dist[j] <= 6 else 1 if dist[j] <= 14 else 2
                mult = (
                    2.5
                    if l.steps
                    else 1.15
                    if l.highway == "track"
                    or (l.highway == "cycleway" and dist[j] <= 14)
                    else 1.0
                )
                if (j in parking and dist[j] > 6) or (
                    l.highway in ("steps", "track", "path", "bridleway")
                    and dist[j] > 40
                ):
                    tier = 3
                if l.kind == K_SERVICE:
                    tier = (
                        3
                        if j in parking
                        or l.path_type == "parking_aisle"
                        or l.highway == "parking_aisle"
                        else 2
                    )
                    mult = 1.2 if l.path_type in ("driveway", "parking_aisle") else 1.5
                if l.kind in (K_CROSS, K_SKYWALK) or l.path_type == "sidewalk":
                    tier = 0
                e.label = replace(
                    l, tier=tier, mult=mult, penalty=3.0 if l.kind == K_CROSS else 0.0
                )
        return raw

    def strands(self):
        """Continue offsets through real, nearly straight shared road nodes.
        Match direction and both side permissions. Never extend a centreline."""
        groups = defaultdict(list)
        for i, w in enumerate(self.roads):
            if w.hw not in OFFSET or i in self.median_links:
                continue
            sides = tuple(
                side
                for side in ("left", "right")
                if (i, side) not in self.divided
                and side_allowed(w.tags, side, self.mapped_only)
            )
            if sides:
                groups[(w.hw, w.tags.get("name", ""), offset(w), sides)].append(w)
        for (hw, name, d, sides), roads in groups.items():
            starts, ends = defaultdict(list), defaultdict(list)
            for w in roads:
                starts[w.refs[0]].append(w)
                ends[w.refs[-1]].append(w)
            used = set()
            for w in roads:
                if w.id in used:
                    continue
                used.add(w.id)
                coords = list(w.line.coords)
                sources = [w.id]
                start, end = w.refs[0], w.refs[-1]
                for reverse in (False, True):
                    if reverse:
                        coords.reverse()
                        start, end = end, start
                    while len(sources) < 32 and len(starts[end]) == len(ends[end]) == 1:
                        other = (ends if reverse else starts)[end][0]
                        if other.id in used:
                            break
                        c = list(other.line.coords)
                        if reverse:
                            c.reverse()
                        a, b = coords[-2:]
                        z = c[1]
                        dot = (b[0] - a[0]) * (z[0] - b[0]) + (b[1] - a[1]) * (
                            z[1] - b[1]
                        )
                        if dot <= 0.94 * math.dist(a, b) * math.dist(b, z):
                            break
                        coords.extend(c[1:])
                        sources.append(other.id)
                        used.add(other.id)
                        end = other.refs[0] if reverse else other.refs[-1]
                    if reverse:
                        coords.reverse()
                yield (
                    (w.line if len(sources) == 1 else LineString(coords)),
                    hw,
                    name,
                    d,
                    sides,
                    tuple(sources),
                )

    def virtual_edges(self, real):
        # Infer only parallel sidewalks. Do not extend past an intersection,
        # wrap around a dead end or draw a transverse line over a main road.
        tree = sh.STRtree([e.line for e in real])
        result = []
        for strand, hw, name, width, sides, sources in self.strands():
            for side in sides:
                sign = 1 if side == "left" else -1
                line = sh.offset_curve(
                    strand, width * sign, join_style="mitre", mitre_limit=2.0
                )
                label = Label(
                    K_VIRTUAL,
                    hw,
                    name,
                    side,
                    mult=MULT.get(hw, 1.0),
                    path_type="sidewalk",
                )
                for section in pieces(line):
                    if section.length < 1.0:
                        continue
                    # Cut virtual lines at walls and roads BEFORE adding
                    # junctions. The two cut ends must never share a node.
                    remove, seams = [], defaultdict(set)
                    for k in self.block_tree.query(section, predicate="intersects"):
                        remove.append(self.block_tree.geometries[k].buffer(0.10))
                    for j in self.road_tree.query(section, predicate="intersects"):
                        road = self.roads[j]
                        if (
                            road_class(road) == "local"
                            and self.crossing(
                                section.intersection(road.line.buffer(0.05)),
                                {},
                                (),
                                True,
                            )
                            is not None
                        ):
                            continue
                        remove.append(road.line.buffer(0.35))
                    # Remove only parallel, same-side coverage. A transverse
                    # path or an elevated span must not erase the sidewalk.
                    for j in tree.query(
                        section, predicate="dwithin", distance=REAL_COVER_M
                    ):
                        other = real[j]
                        if (
                            not other.label.surface
                            or other.label.kind != K_REAL
                            or other.label.steps
                            or other.label.highway
                            not in ("path", "footway", "pedestrian")
                        ):
                            continue
                        cover = other.line.buffer(REAL_COVER_M, cap_style="flat")
                        for overlap in pieces(section.intersection(cover)):
                            p = overlap.interpolate(0.5, normalized=True)
                            if not parallel(other.line, section, p):
                                continue
                            q = other.line.interpolate(other.line.project(p))
                            if p.distance(q) > 0.001:
                                seam = LineString([p, q])
                                if self.obstructed(seam) or len(
                                    self.road_tree.query(seam, predicate="intersects")
                                ):
                                    continue
                            # Continue an overlapping, explicitly mapped sidewalk.
                            # Only adjust the inferred alignment at a real end cap.
                            # This is not a nearest-path search or a new connector.
                            if (
                                other.label.path_type == "sidewalk"
                                and overlap.length >= 3
                            ):
                                for end in (overlap.coords[0], overlap.coords[-1]):
                                    for tip in (
                                        other.line.coords[0],
                                        other.line.coords[-1],
                                    ):
                                        if math.dist(end, tip) <= 1.50:
                                            seams[xykey(end)].add(tip)
                            remove.append(cover)
                            self.stats["real_priority"] += 1
                            break
                    clipped = (
                        section.difference(sh.union_all(remove)) if remove else section
                    )
                    for part in pieces(clipped):
                        if part.length < 0.25:
                            continue
                        # Taper over several metres along the same side.
                        for reverse in (False, True):
                            if part.length < 4:
                                break
                            c = list(part.coords)
                            if reverse:
                                c.reverse()
                            options = seams.get(xykey(c[0]), ())
                            if len(options) != 1 or c[0] in options:
                                continue
                            (tip,) = options
                            tail = substring(
                                LineString(c), min(6.0, part.length * 0.75), part.length
                            )
                            transition = LineString([tip, tail.coords[0]])
                            swept = sh.convex_hull(
                                LineString([c[0], tip, tail.coords[0]])
                            )
                            if (
                                self.obstructed(swept)
                                or len(
                                    self.road_tree.query(swept, predicate="intersects")
                                )
                                or transition.length < 1.0
                            ):
                                continue
                            adjusted = [tip, *tail.coords]
                            part = LineString(adjusted[::-1] if reverse else adjusted)
                            self.stats["aligned_real_ends"] += 1
                        if self.obstructed(part):
                            continue
                        proof = self.crossing(part, {}, (), True)
                        if proof is None:
                            self.stats["rejected_virtual"] += 1
                            continue
                        # Preserve the whole bend if simplification would change
                        # a crossing or bring the sidewalk through an obstacle.
                        if not proof and len(part.coords) > 2:
                            simple = part.simplify(VIRTUAL_SHAPE_M)
                            if (
                                not self.obstructed(simple)
                                and self.crossing(simple, {}, (), True) == ""
                                and simple.hausdorff_distance(part) <= VIRTUAL_SHAPE_M
                            ):
                                part = simple
                        result.append(
                            Edge(
                                part,
                                replace(label, evidence=proof),
                                ("v", xykey(part.coords[0])),
                                ("v", xykey(part.coords[-1])),
                                sources,
                            )
                        )
        return result

    def node_virtual(self, real, virtual):
        # Only physical contacts. Real-real paths already use OSM node IDs.
        edges = real + virtual
        tree = sh.STRtree([e.line for e in edges])
        cuts = defaultdict(dict)
        joints = {}
        ambiguous = set()
        for i in range(len(real), len(edges)):
            e = edges[i]
            for j in tree.query(e.line, predicate="intersects"):
                if j >= i:
                    continue
                other = edges[j]
                if not other.label.surface or other.label.kind in (
                    K_SKYWALK,
                    K_STATION,
                ):
                    continue
                hit = e.line.intersection(other.line)
                pts = list(points(hit))
                for common in pieces(hit):
                    pts.extend([Point(common.coords[0]), Point(common.coords[-1])])
                for p in pts:
                    key = ("v", xykey(p.coords[0]))
                    if j < len(real):
                        # Prefer a real node over a virtual node at a contact.
                        # Never fuse distinct coincident OSM identities.
                        d = other.line.project(p)
                        token = (
                            other.a
                            if d < 1e-5
                            else other.b
                            if other.line.length - d < 1e-5
                            else ("mid", int(j), key)
                        )
                        if joints.setdefault(key, token) != token:
                            ambiguous.add(key)
                    cuts[i][e.line.project(p)] = key
                    cuts[j][other.line.project(p)] = key
        for key in ambiguous:
            del joints[key]
        out = []
        for i, e in enumerate(edges):
            if i not in cuts:
                out.append(e)
                continue
            measures = {0.0: e.a, e.line.length: e.b}
            for d, key in cuts[i].items():
                if key in ambiguous:
                    continue
                if d < 0.00001:
                    d = 0.0
                elif e.line.length - d < 0.00001:
                    d = e.line.length
                measures[d] = joints.get(key, key)
            for (a, u), (b, v) in pairwise(sorted(measures.items())):
                if b - a < MIN_PIECE:
                    continue
                line = substring(e.line, a, b)
                label = e.label
                if label.kind == K_VIRTUAL and label.evidence:
                    proof = self.crossing(line, {}, (), True)
                    if proof is None:
                        continue
                    label = replace(label, evidence=proof)
                    # Count a short local crossing between two corners just
                    # once. Keep inferred provenance distinct from a zebra.
                    if proof == "local_junction" and line.length <= 2 * CORNER_M:
                        label = replace(
                            label,
                            kind=K_CROSS,
                            penalty=4.0,
                            path_type="inferred_local_crossing",
                        )
                out.append(Edge(line, label, u, v, e.sources))
        # Trim the inside tail of a local offset at a T after it has met
        # the outer sidewalk. Nothing is extended to find such a junction.
        degree = Counter(k for e in out for k in (e.a, e.b))

        def tail(e):
            if (
                e.label.kind != K_VIRTUAL
                or e.label.highway not in LOCAL
                or e.line.length > 15
            ):
                return False
            for node, other, coord in (
                (e.a, e.b, e.line.coords[0]),
                (e.b, e.a, e.line.coords[-1]),
            ):
                if (
                    degree[node] == 1
                    and degree[other] >= 2
                    and any(
                        road_class(self.roads[j]) in ("main", "highway")
                        for j in self.road_tree.query(
                            Point(coord), predicate="dwithin", distance=0.40
                        )
                    )
                ):
                    self.stats["curb_tails_removed"] += 1
                    return True
            return False

        return [e for e in out if not tail(e)]


def add_station(edges, station, seconds, speed, stats, policy):
    """Only listed, reversible pathways. Entrances can share a street node
    at the same position. No links to a nearby entrance or platform."""
    if not station:
        return
    surface = {}
    for e in edges:
        if e.label.surface and e.label.kind in (K_REAL, K_VIRTUAL, K_SERVICE):
            for coord, key in ((e.line.coords[0], e.a), (e.line.coords[-1], e.b)):
                q = xykey(coord)
                if surface.setdefault(q, key) != key:
                    surface[q] = None
    xy, keys = {}, {}
    for sid, s in station["stops"].items():
        if s["lon"] is None or s["lat"] is None:
            continue
        p = PROJECT.transform(s["lon"], s["lat"])
        if not all(map(math.isfinite, p)):
            continue
        xy[sid] = p
        token = surface.get(xykey(p)) if s["location_type"] == "2" else None
        keys[sid] = token if token is not None else ("station", sid)
    for sid, paths in station["pathways"].items():
        for edge in paths:
            target = edge["to"]
            if (
                not edge.get("reversible")
                or sid >= target
                or sid not in xy
                or target not in xy
            ):
                continue
            line = LineString([xy[sid], xy[target]])
            s = seconds(edge)
            if not MIN_PIECE <= line.length <= 500 or not 0 < s < 900:
                continue
            # A pathway chord has no detailed shape. Never use it as a
            # shortcut through an unapproved street or rail crossing.
            if len(policy.road_tree.query(line, predicate="intersects")):
                stats["station_road_conflict"] += 1
                continue
            steps = (
                edge["pathway_mode"] in ("2", "4") or (edge.get("stair_count") or 0) > 0
            )
            label = Label(
                K_STATION,
                "station",
                "",
                evidence="gtfs_pathway",
                penalty=max(0.0, s * speed - line.length),
                steps=steps,
                surface=False,
            )
            edges.append(Edge(line, label, keys[sid], keys[target], ()))
            stats["station_edges"] += 1


def compact(edges, stats):
    """Deduplicate, then contract degree-two chains without changing geometry.
    Never merge a branch, crossing, step, different grade, cost or road label.
    Retain two vertices on closed loops, even if the whole loop has degree 2.
    """
    seen = set()
    clean = []
    for e in edges:
        if e.a == e.b:
            if e.line.length > 2 * MIN_PIECE:
                m = e.line.length / 2
                key = ("loop", len(clean))
                clean.extend(
                    (
                        replace(e, line=substring(e.line, 0, m), b=key),
                        replace(e, line=substring(e.line, m, e.line.length), a=key),
                    )
                )
            continue
        k = (
            e.label.surface,
            e.label.kind == K_STATION,
            e.label.steps,
            sh.normalize(e.line).wkb,
        )
        if k in seen:
            stats["duplicates_removed"] += 1
            continue
        seen.add(k)
        clean.append(e)
    del seen
    neighbors = defaultdict(list)
    for i, e in enumerate(clean):
        neighbors[e.a].append(i)
        neighbors[e.b].append(i)
    used = set()
    out = []
    for i, e in enumerate(clean):
        if i in used:
            continue
        used.add(i)
        if (
            e.label.kind in (K_CROSS, K_STATION)
            or e.label.evidence
            or e.label.steps
            or e.label.penalty
        ):
            out.append(e)
            continue
        # Limit the size of the per-edge polyline scanned during projection.
        a, b = e.a, e.b
        coords, src = list(e.line.coords), set(e.sources)
        for _ in range(2):
            while len(neighbors[b]) == 2 and len(coords) < 128:
                js = [j for j in neighbors[b] if j not in used]
                if len(js) != 1:
                    break
                j = js[0]
                o = clean[j]
                if o.label != e.label:
                    break
                nxt = o.b if o.a == b else o.a
                c = list(o.line.coords)
                if o.a != b:
                    c.reverse()
                if nxt == a or math.dist(coords[-1], c[0]) > 0.00002:
                    break
                # Keep corners as turn decisions, even where degree is two.
                x, y = coords[-2], coords[-1]
                z = c[1]
                dot = (y[0] - x[0]) * (z[0] - y[0]) + (y[1] - x[1]) * (z[1] - y[1])
                if dot < 0.985 * math.dist(x, y) * math.dist(y, z):
                    break
                used.add(j)
                coords.extend(c[1:])
                src.update(o.sources)
                b = nxt
                stats["contracted"] += 1
            a, b = b, a
            coords.reverse()
        out.append(Edge(LineString(coords), e.label, a, b, tuple(sorted(src))))
    return out


def arrays(edges, stats):
    if not edges:
        raise ValueError(
            "No eligible walking edges. Check extract and pedestrian tags."
        )
    ids = {}
    endpoints = []

    def node(key, xy):
        if key not in ids:
            ids[key] = len(endpoints)
            endpoints.append(xy)
        idx = ids[key]
        if math.dist(xy, endpoints[idx]) > 0.0001:
            raise ValueError("Inconsistent endpoint geometry")
        return idx

    u = np.array([node(e.a, e.line.coords[0]) for e in edges], dtype=np.int64)
    v = np.array([node(e.b, e.line.coords[-1]) for e in edges], dtype=np.int64)
    nx, ny = np.asarray(endpoints).T
    lines = np.array([e.line for e in edges], dtype=object)
    coords = sh.get_coordinates(lines)
    lengths = sh.length(lines)
    offsets = np.r_[0, np.cumsum(sh.get_num_coordinates(lines))]
    mult = np.array([e.label.mult for e in edges], float)
    penalty = np.array([e.label.penalty for e in edges], float)
    kind = np.array([e.label.kind for e in edges], np.uint8)
    tier = np.array([e.label.tier for e in edges], np.uint8)
    steps = np.array([e.label.steps for e in edges], bool)
    surface = np.array([e.label.surface for e in edges], bool)
    stats.update(
        nodes=len(nx),
        edges=len(edges),
        geometry_points=len(coords),
        inferred=sum(bool(e.label.side) for e in edges),
        crossing_edges=int((kind == K_CROSS).sum()),
    )
    if (
        np.any(u == v)
        or not np.isfinite(coords).all()
        or np.any(lengths <= 0)
        or len(coords) >= 2**32
        or 2 * len(u) >= 2**32
    ):
        raise ValueError("Invalid graph or binary size limit exceeded")
    return dict(
        nx=nx,
        ny=ny,
        u=u,
        v=v,
        length=lengths,
        w=lengths * mult + penalty,
        mult=mult,
        penalty=penalty,
        kind=kind,
        tier=tier,
        safe=tier <= 1,
        steps=steps,
        surface=surface,
        coords=coords,
        offsets=offsets,
        crs=CRS.from_epsg(CRS_ID).to_wkt(),
        labels=[
            (
                e.label.highway,
                e.label.name,
                e.label.side,
                e.label.evidence,
                e.label.path_type,
                e.sources,
            )
            for e in edges
        ],
        stats=dict(stats),
    )


def access_index(blocks, roads, plazas, doors, station):
    # Separate layer for terminal legs only. Never join graph components.
    # 0 line obstacle, 1 filled obstacle, 2 public surface, 3 road/rail.
    chunks, counts, kinds = [], [], []

    def pack(items, k):
        if not len(items):
            return
        coords, ids = sh.get_coordinates(items, return_index=True)
        chunks.append(coords)
        counts.append(np.bincount(ids, minlength=len(items)))
        kinds.append(np.full(len(items), k, dtype="u1"))

    def parts(items, public=False):
        items = np.asarray(items, dtype=object)
        if not len(items):
            return
        types = sh.get_type_id(items)
        if not public:
            pack(items[(types == 1) | (types == 2)], 0)
        polygons = items[types == 3]
        if public:
            polygons = polygons[sh.get_num_interior_rings(polygons) == 0]
        # Filling holes in blocked polygons is conservative. Never fill a
        # courtyard or hole when granting permission to cross a plaza.
        pack(sh.get_exterior_ring(polygons), 2 if public else 1)
        multi = items[types >= 4]
        if len(multi):
            parts(sh.get_parts(multi), public)

    for i in range(0, len(blocks), 50000):
        parts(blocks[i:i + 50000])
    parts(plazas, True)
    pack([r.line for r in roads], 3)
    entrances = list(doors)
    if station:
        for s in station["stops"].values():
            if s["location_type"] == "2" and None not in (s["lon"], s["lat"]):
                entrances.append((*PROJECT.transform(s["lon"], s["lat"]), 10))
    offsets = np.cumsum(np.concatenate([np.array([0], dtype=np.int64), *counts]))
    if offsets[-1] >= 2**32 or np.any(np.diff(offsets) < 2):
        raise ValueError("Invalid access geometry")
    return dict(xy=np.concatenate([np.empty((0, 2)), *chunks]),
                offsets=offsets.astype("<u4"), kind=np.concatenate([np.empty(0, "u1"), *kinds]),
                doors=np.asarray(entrances, dtype="<f8").reshape(-1, 3))


def build(
    ways,
    nodes,
    blocks=(),
    lots=(),
    station=None,
    seconds=None,
    speed=1.35,
    mapped_only=False,
    virtual=True,
    plazas=(), doors=(),
):
    start = time.perf_counter()
    policy = Policy(ways, nodes, blocks, lots, mapped_only)
    stats = policy.stats
    stats["ways"] = len(ways)
    stats["road_barriers"] = len(policy.roads)
    stats["junctions"] = len(
        {xykey(p.coords[0]) for pts in policy.corners.values() for p in pts}
    )
    real = policy.real_edges(ways)
    sides = policy.virtual_edges(real) if virtual else []
    edges = policy.node_virtual(real, sides) if sides else real
    del real, sides
    add_station(edges, station, seconds, speed, stats, policy)
    access = access_index(blocks, policy.roads, plazas, doors, station)
    del policy
    stats["before_compaction"] = len(edges)
    edges = compact(edges, stats)
    data = arrays(edges, stats)
    access["lateral"] = np.asarray([
        not e.label.steps and (e.label.kind == K_VIRTUAL or
        (e.label.kind == K_REAL and e.label.highway in ("footway", "pedestrian", "platform")))
        for e in edges], dtype="u1")
    data["access"] = access
    data["stats"]["build_seconds"] = round(time.perf_counter() - start, 3)
    print("WALK_GRAPH", data["stats"], flush=True)
    return data


def read(path, station, seconds, speed, mode):
    reader = Reader()
    reader.apply_file(path, locations=True, idx="flex_mem")
    reader.recover_barriers(path)
    print("WALK_AREA_STATS", dict(reader.area_stats), flush=True)
    print(
        f"OSM ways={len(reader.ways)} obstacles={len(reader.blocks)} lots={len(reader.lots)}",
        flush=True,
    )
    result = build(
        reader.ways,
        reader.nodes,
        reader.blocks,
        reader.lots,
        station,
        seconds,
        speed,
        mapped_only=mode == "tagged",
        virtual=mode != "off",
        plazas=reader.plazas, doors=reader.doors,
    )
    result["stats"].update(reader.area_stats)
    return result
