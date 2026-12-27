import collections, datetime, json, os
import osmium
import pyarrow as pa
import pyarrow.parquet as pq
from pyproj import Transformer
from shapely.geometry import LineString

WALK_VERSION = 3
SRC = '/map-data/raw/osm_gta/'
TOL = 0.5
T = Transformer.from_crs(4326, 32617, always_xy=True)
WALK = {'footway', 'path', 'pedestrian', 'steps', 'cycleway', 'service', 'track', 'corridor'}
LOCAL = {'residential', 'living_street', 'unclassified'}
MAIN = {'primary', 'secondary', 'tertiary', 'primary_link', 'secondary_link', 'tertiary_link'}
RAMP = {'motorway_link', 'trunk_link'}
ALLOW = {'yes', 'designated', 'permissive', 'official'}
BLOCK = {'wall', 'retaining_wall', 'fence', 'hedge', 'guard_rail', 'jersey_barrier', 'ditch', 'city_wall',
         'handrail', 'block', 'chain', 'median', 'gate', 'lift_gate', 'swing_gate', 'stile', 'turnstile'}
KEEP = {'highway', 'footway', 'name', 'surface', 'covered', 'lit', 'service', 'layer', 'level', 'bridge', 'tunnel',
        'indoor', 'foot', 'access', 'foot:conditional', 'access:conditional', 'oneway:foot', 'foot:forward',
        'foot:backward', 'area', 'construction', 'crossing', 'crossing:markings', 'crossing:signals',
        'traffic_signals:pedestrian',
        'sidewalk', 'sidewalk:both', 'sidewalk:left', 'sidewalk:right'}
BOX = tuple(float(x) for x in os.environ['BBOX'].split(',')) if os.environ.get('BBOX') else None


def inb(lon, lat):
    return BOX is None or (BOX[0] <= lon <= BOX[2] and BOX[1] <= lat <= BOX[3])


def allowed(t):
    foot = t.get('foot')
    if foot is not None and foot not in ALLOW:
        return False
    if t.get('foot:conditional') or t.get('access:conditional'):
        return False
    if t.get('access', 'yes') not in ALLOW and foot not in ALLOW:
        return False
    if t.get('oneway:foot', 'no') not in ('no', '0', 'false'):
        return False
    if any(t.get(k, 'yes') not in ALLOW for k in ('foot:forward', 'foot:backward')):
        return False
    if t.get('highway') in ('cycleway', 'bridleway') and foot not in ALLOW:
        return False
    if t.get('service') in ('drive-through', 'drive_through', 'emergency_access') and foot not in ALLOW:
        return False
    return t.get('area') != 'yes' and not t.get('construction')


def at_grade(t):
    return (t.get('layer', '0') in ('0', '') and t.get('level', '0') in ('0', '') and t.get('bridge', 'no') == 'no'
            and t.get('tunnel', 'no') == 'no' and t.get('indoor', 'no') == 'no' and t.get('highway') != 'corridor')


def road_kind(t):
    if t['highway'] not in LOCAL:
        return None
    s = {t[k] for k in ('sidewalk', 'sidewalk:both', 'sidewalk:left', 'sidewalk:right') if k in t}
    if s & {'yes', 'both', 'left', 'right'}:
        return 'road_tagged_sidewalk'
    return None if s else 'road_no_info'


def blocked(t):
    if not t:
        return False
    return ((t.get('barrier') in BLOCK and t.get('foot') not in ALLOW) or t.get('foot') in ('private', 'no', 'use_sidepath')
            or (t.get('access') in ('no', 'private') and t.get('foot') not in ALLOW))


def evidence(t):
    c = t.get('crossing')
    if c == 'no' or t.get('foot') in ('no', 'private'):
        return None
    if c in ('traffic_signals', 'pedestrian_signals') or t.get('crossing:signals') == 'yes' or t.get('traffic_signals:pedestrian') == 'yes':
        return 'signal'
    if c in ('zebra', 'marked'):
        return 'marked'
    for x in t.get('crossing:markings', '').split(';'):
        if x.startswith(('lines', 'zebra', 'ladder')) or x in ('dashes', 'paired_dashes', 'yes', 'surface'):
            return 'marked'
    return ''


class H(osmium.SimpleHandler):
    def __init__(self):
        super().__init__()
        self.walk, self.roads, self.ntags = [], [], {}

    def node(self, n):
        if n.tags:
            t = {k: v for k, v in n.tags}
            if 'crossing' in t or 'barrier' in t or 'foot' in t or 'access' in t or t.get('highway') in ('crossing', 'traffic_signals'):
                self.ntags[n.id] = t

    def way(self, w):
        hw = w.tags.get('highway')
        if hw not in WALK and hw not in LOCAL and hw not in MAIN and hw not in RAMP:
            return
        try:
            pts = [(n.lon, n.lat, n.ref) for n in w.nodes]
        except osmium.InvalidLocationError:
            return
        if len(pts) < 2 or not any(inb(a, b) for a, b, _ in pts):
            return
        t = {k: v for k, v in w.tags if k in KEEP}
        (self.walk if hw in WALK else self.roads).append((w.id, t, pts))


def main():
    m = json.load(open(SRC + 'manifest.json'))
    h = H()
    h.apply_file(SRC + m['file'], locations=True, idx='flex_mem')
    road_cls = {}
    for _, t, pts in h.roads:
        c = 'main' if t['highway'] in MAIN or t['highway'] in RAMP else 'local'
        for _, _, ref in pts:
            if road_cls.get(ref) != 'main':
                road_cls[ref] = c
    ntags = h.ntags
    svc_nodes = {r for _, t, pts in h.walk if t['highway'] == 'service' for _, _, r in pts}
    rcnt = collections.Counter(ref for _, _, pts in h.roads for _, _, ref in pts)
    h.walk += [r for r in h.roads if road_kind(r[1])]
    cnt = collections.Counter(ref for _, _, pts in h.walk for _, _, ref in pts)
    st = collections.Counter()
    cols = collections.defaultdict(list)
    nodes = {}
    for wid, t, pts in h.walk:
        if not allowed(t):
            st['dropped_access'] += 1
            continue
        hw = t['highway']
        if hw in LOCAL:
            kind = road_kind(t)
        elif t.get('footway') == 'crossing':
            kind = 'crossing'
        elif hw == 'steps':
            kind = 'steps'
        elif hw == 'service':
            kind = 'service'
        elif hw == 'corridor':
            kind = 'indoor'
        elif t.get('footway') == 'sidewalk':
            kind = 'sidewalk'
        elif hw in ('footway', 'pedestrian'):
            kind = 'footway'
        else:
            kind = 'path'
        refs = [p[2] for p in pts]
        idx = [0] + [i for i in range(1, len(pts) - 1) if cnt[refs[i]] > 1 or refs[i] in ntags or (rcnt[refs[i]] > 1 if kind.startswith('road_') else refs[i] in road_cls)] + [len(pts) - 1]
        if len(idx) == 2 and refs[0] == refs[-1] and len(pts) > 3:
            idx.insert(1, len(pts) // 2)
        xy = [T.transform(a, b) for a, b, _ in pts]
        way_ev = None
        if kind == 'crossing':
            wroads = [r for r in refs if r in road_cls]
            svc = [r for r in refs if r in svc_nodes]
            if not wroads and not svc:
                st['crossing_ways_dropped_no_road_node'] += 1
                continue
            wrole = 'main' if any(road_cls[r] == 'main' for r in wroads) else 'local' if wroads else 'service'
            wfound = [evidence(x) for x in [t] + [ntags.get(r, {}) for r in wroads or svc]]
            if any(e is None for e in wfound):
                st['crossing_ways_dropped_crossing_no'] += 1
                continue
            wgood = [e for e in wfound if e]
            if wrole == 'main' and not wgood:
                st['crossing_ways_dropped_main_no_evidence'] += 1
                continue
            way_ev = 'signal' if 'signal' in wgood else wgood[0] if wgood else wrole + '_mapped'
            st['crossing_ways_kept_' + wrole + '_' + way_ev] += 1
        for a, b in zip(idx, idx[1:]):
            sref = refs[a:b + 1]
            if any(blocked(ntags.get(r)) for r in sref):
                st['dropped_blocked_node'] += 1
                continue
            ev = way_ev or ''
            line = LineString(xy[a:b + 1])
            if line.length < 0.02:
                continue
            seg = line if kind == 'crossing' else line.simplify(TOL, preserve_topology=True)
            back = dict(zip(xy[a:b + 1], pts[a:b + 1]))
            keep = [back[c] for c in seg.coords]
            st['vertices_before'] += len(line.coords)
            st['vertices_after'] += len(keep)
            u, v = sref[0], sref[-1]
            nodes[u] = (pts[a][0], pts[a][1])
            nodes[v] = (pts[b][0], pts[b][1])
            cols['edge_id'].append(len(cols['edge_id']))
            cols['way_id'].append(wid)
            cols['u'].append(u)
            cols['v'].append(v)
            cols['kind'].append(kind)
            cols['highway'].append(hw)
            cols['name'].append(t.get('name'))
            cols['surface'].append(t.get('surface'))
            cols['covered'].append(t.get('covered') == 'yes')
            cols['lit'].append(t.get('lit'))
            cols['service'].append(t.get('service'))
            cols['steps'].append(kind == 'steps')
            cols['at_grade'].append(at_grade(t))
            cols['crossing_evidence'].append(ev or None)
            cols['source'].append('osm')
            cols['length_m'].append(round(seg.length, 2))
            cols['lons'].append([c[0] for c in keep])
            cols['lats'].append([c[1] for c in keep])
            st['kind_' + kind] += 1
    build = m['version'] + '-w' + str(WALK_VERSION) + ('-sample' if BOX else '')
    out = '/map-out/' + ('walk_test/' if BOX else 'walk/') + build + '/'
    os.makedirs(out, exist_ok=True)
    pq.write_table(pa.table(dict(cols)), out + 'edges.parquet')
    ids = sorted(nodes)
    pq.write_table(pa.table({'node_id': ids, 'lon': [nodes[i][0] for i in ids], 'lat': [nodes[i][1] for i in ids]}), out + 'nodes.parquet')
    manifest = {'build_id': build, 'built_at': datetime.datetime.now(datetime.timezone.utc).isoformat(), 'walk_version': WALK_VERSION,
                'osm_version': m['version'], 'osm_sha256': m['sha256'], 'simplify_tolerance_m': TOL, 'bbox': BOX,
                'edges': len(cols['edge_id']), 'nodes': len(ids), 'stats': dict(st)}
    json.dump(manifest, open(out + 'manifest.json', 'w'), indent=2)
    print('out:', out)
    print('edges, nodes:', len(cols['edge_id']), len(ids))
    print('stats:', json.dumps(dict(st), sort_keys=True))


if __name__ == '__main__':
    main()
