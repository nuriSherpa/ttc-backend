import collections, datetime, hashlib, json, os
import osmium
import pyarrow.parquet as pq
from pipeline.walk_ways import SRC, WALK, WALK_VERSION

OUT = '/map-out/walker/'
NODE_KEYS = ('entrance', 'crossing', 'highway', 'barrier', 'railway', 'foot', 'crossing:signals', 'crossing:markings', 'access')
RAIL = ('rail', 'light_rail', 'tram', 'narrow_gauge', 'platform')


def obstacle(t):
    return (t.get('amenity') == 'parking' or t.get('building', 'no') != 'no' or t.get('access') in ('private', 'no')
            or t.get('foot') in ('private', 'no') or t.get('natural') == 'water' or 'water' in t)


def main():
    m = json.load(open(SRC + 'manifest.json'))
    src = SRC + m['file']
    edges = '/map-out/walk/%s-w%d/edges.parquet' % (m['version'], WALK_VERSION)
    t = pq.read_table(edges, columns=['way_id', 'kind']).to_pydict()
    kept = {w for w, k in zip(t['way_id'], t['kind']) if k == 'crossing'}
    version = '%s-w%d' % (m['version'], WALK_VERSION)
    rel = 'versions/%s/walker.osm.pbf' % version
    os.makedirs(os.path.dirname(OUT + rel), exist_ok=True)
    tmp = OUT + 'versions/%s/tmp.osm.pbf' % version
    st = collections.Counter()
    with osmium.BackReferenceWriter(tmp, ref_src=src, overwrite=True, remove_tags=False) as writer:
        for o in osmium.FileProcessor(src):
            g = o.tags
            if o.is_node():
                if any(k in g for k in NODE_KEYS):
                    writer.add(o)
                    st['tagged_nodes'] += 1
            elif o.is_way():
                if g.get('footway') == 'crossing' and g.get('highway') in WALK and o.id not in kept:
                    st['crossings_removed'] += 1
                    continue
                if ('highway' in g or 'barrier' in g or g.get('public_transport') == 'platform' or g.get('railway') in RAIL
                        or g.get('waterway') in ('river', 'canal', 'stream') or obstacle(g)):
                    writer.add(o)
                    st['ways'] += 1
            elif o.is_relation():
                if g.get('type') in ('multipolygon', 'boundary') and (
                        obstacle(g) or g.get('highway') in ('footway', 'pedestrian', 'platform')):
                    writer.add(o)
                    st['relations'] += 1
    for o in osmium.FileProcessor(tmp).with_locations():
        if o.is_way():
            st['ways_checked'] += 1
            if not all(n.location.valid() for n in o.nodes):
                st['ways_missing_nodes'] += 1
    os.replace(tmp, OUT + rel)
    h = hashlib.sha256()
    with open(OUT + rel, 'rb') as f:
        for block in iter(lambda: f.read(1 << 20), b''):
            h.update(block)
    manifest = {'dataset': 'walker_osm', 'version': version, 'file': rel, 'sha256': h.hexdigest(),
                'bytes': os.path.getsize(OUT + rel), 'downloaded_at': datetime.datetime.now(datetime.timezone.utc).isoformat(),
                'source_version': m['version'], 'walk_version': WALK_VERSION, 'stats': dict(st)}
    with open(OUT + 'manifest.tmp', 'w') as f:
        json.dump(manifest, f, indent=2)
    os.replace(OUT + 'manifest.tmp', OUT + 'manifest.json')
    print(json.dumps(manifest, indent=2))


if __name__ == '__main__':
    main()
