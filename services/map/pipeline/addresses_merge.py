import datetime, hashlib, json, os
import duckdb

SRC = ['toronto', 'durham', 'york', 'brampton', 'milton']
MERGE_VERSION = 2
IN = '/map-out/addresses/'
OUTDIR = '/map-out/merged'
OUT = OUTDIR + '/addresses.parquet'
COLS = ('source, source_id, civic_no, civic_suffix, unit, street_name, street_type, street_dir, '
        'full_address, municipality, postal_code, lon, lat, point_kind, raw_version, point_precision, postal_source')


def main():
    con = duckdb.connect()
    con.execute("create macro k(n, sf, s, t, d) as lower(n) || coalesce(lower(sf), '') || '|' || lower(s) || '|' || coalesce(lower(t), '') || '|' || coalesce(lower(d), '')")
    con.execute("create macro sk(a, b) as regexp_replace(replace(lower(coalesce(a, '') || coalesce(b, '')), 'saint', 'st'), '[^a-z0-9]', '', 'g')")
    con.execute("create macro ss(x) as array_to_string(list_sort(string_split(x, '')), '')")

    parts = []
    for s in SRC:
        parts.append("select source, cast(source_id as varchar) as source_id, civic_no, civic_suffix, unit, street_name, "
                     "street_type, street_dir, full_address, municipality, postal_code, lon, lat, point_kind, raw_version "
                     "from read_parquet('" + IN + s + ".parquet')")
    con.execute("create table m as select row_number() over () as rid, *, 'building' as point_precision, "
                "k(civic_no, civic_suffix, street_name, street_type, street_dir) as kk, lower(municipality) as mm, "
                "sk(street_name, street_type) as sa from (" + ' union all '.join(parts) + ")")

    nar = "read_parquet('" + IN + "nar.parquet')"
    con.execute("create table n as select row_number() over () as nid, *, "
                "k(civic_no, civic_suffix, street_name, street_type, street_dir) as kk, lower(municipality) as mm, "
                "sk(street_name, street_type) as sb from ("
                "select any_value(source_id) as source_id, civic_no, civic_suffix, street_name, street_type, street_dir, "
                "municipality, lat, lon, point_precision, mode(postal_code) as postal_code, any_value(raw_version) as raw_version "
                "from " + nar + " group by civic_no, civic_suffix, street_name, street_type, street_dir, municipality, lat, lon, point_precision)")

    n0 = con.sql("select count(*) from m").fetchall()[0][0]
    con.execute("delete from m where civic_no = '0'")
    n1 = con.sql("select count(*) from m").fetchall()[0][0]
    part = ("partition by source, lower(civic_no), coalesce(lower(civic_suffix), ''), lower(street_name), "
            "coalesce(lower(street_type), ''), coalesce(lower(street_dir), ''), coalesce(lower(unit), ''), lower(municipality)")
    con.execute("create table dd as select rid from (select rid, "
                "row_number() over (" + part + " order by case point_kind when 'door' then 0 when 'entrance' then 1 else 2 end, source_id) as rn, "
                "sqrt(power((max(lat) over (" + part + ") - min(lat) over (" + part + ")) * 111000, 2) + "
                "power((max(lon) over (" + part + ") - min(lon) over (" + part + ")) * 80500, 2)) as spread "
                "from m) where rn > 1 and spread < 30")
    con.execute("delete from m where rid in (select rid from dd)")
    print('dropped civic_no 0:', n0 - n1, 'dropped repeats within 30 m:', n1 - con.sql("select count(*) from m").fetchall()[0][0])
    print('municipal rows:', con.sql("select count(*) from m").fetchall())
    print('nar rows raw, collapsed:', con.sql("select (select count(*) from " + nar + "), (select count(*) from n)").fetchall())

    dist = "sqrt(power((n.lat - m.lat) * 111000, 2) + power((n.lon - m.lon) * 80500, 2))"
    box = "abs(n.lat - m.lat) < 0.009 and abs(n.lon - m.lon) < 0.0125"
    con.execute("create table t1 as select rid, nid, np, d from ("
                "select m.rid, n.nid, n.postal_code as np, " + dist + " as d "
                "from m join n on n.kk = m.kk and n.mm = m.mm where " + box + ") where d < 1000")
    con.execute("create table t2 as select rid, nid, np, d from ("
                "select m.rid, n.nid, n.postal_code as np, n.point_precision as pp, m.sa, n.sb, " + dist + " as d "
                "from m join n on lower(n.civic_no) = lower(m.civic_no) "
                "and coalesce(lower(n.civic_suffix), '') = coalesce(lower(m.civic_suffix), '') and n.mm = m.mm "
                "where m.rid not in (select rid from t1) and " + box + ") "
                "where (sa = sb or ss(sa) = ss(sb) or jaro_winkler_similarity(sa, sb) >= 0.88) "
                "and ((pp = 'building' and d < 200) or (pp <> 'building' and d < 1000))")
    con.execute("create table pairs as select rid, nid, np, d from t1 union all select rid, nid, np, d from t2")
    con.execute("create table fill as select rid, arg_min(np, d) as np from pairs where np is not null group by rid")
    con.execute("create table cov as select distinct nid from pairs")

    print('municipal rows matched tier1, tier2:', con.sql("select (select count(distinct rid) from t1), (select count(distinct rid) from t2)").fetchall())
    print('nar buildings covered by a municipal row:', con.sql("select count(*) from cov").fetchall())

    con.execute("create table final as "
                "select m.source, m.source_id, m.civic_no, m.civic_suffix, m.unit, m.street_name, m.street_type, m.street_dir, "
                "m.full_address, m.municipality, coalesce(m.postal_code, f.np) as postal_code, m.lon, m.lat, m.point_kind, "
                "m.raw_version, m.point_precision, "
                "case when m.postal_code is not null then 'own' when f.np is not null then 'nar' end as postal_source "
                "from m left join fill f on f.rid = m.rid "
                "union all "
                "select 'nar', n.source_id, n.civic_no, n.civic_suffix, cast(null as varchar), n.street_name, n.street_type, n.street_dir, "
                "concat_ws(' ', n.civic_no || coalesce(n.civic_suffix, ''), n.street_name, n.street_type, n.street_dir), "
                "n.municipality, n.postal_code, n.lon, n.lat, 'door', n.raw_version, n.point_precision, "
                "case when n.postal_code is not null then 'own' end "
                "from n where n.nid not in (select nid from cov)")

    print('postal missing before to after, per municipal source:', con.sql(
        "select m.source, count(*) filter (where m.postal_code is null), "
        "count(*) filter (where m.postal_code is null and f.np is null) from m left join fill f on f.rid = m.rid group by 1 order by 1").fetchall())

    os.makedirs(OUTDIR, exist_ok=True)
    con.execute("copy (select " + COLS + " from final) to '" + OUT + "' (format parquet)")
    con.execute("create view o as select * from read_parquet('" + OUT + "')")

    print('final rows:', con.sql("select count(*) from o").fetchall())
    print('by source:', con.sql("select source, count(*) from o group by 1 order by 2 desc").fetchall())
    print('nar rows added by municipality:', con.sql("select municipality, count(*) c from o where source = 'nar' group by 1 order by c desc").fetchall())
    print('no_postal, postal_source:', con.sql("select count(*) filter (where postal_code is null) from o").fetchall(), con.sql("select postal_source, count(*) from o group by 1").fetchall())
    print('point_kind:', con.sql("select point_kind, count(*) from o group by 1").fetchall())
    print('sample nar added:', con.sql("select full_address, municipality, postal_code from (select * from o where source = 'nar') using sample 6 rows").fetchall())

    versions = {}
    for s in SRC + ['nar']:
        versions[s] = [r[0] for r in con.sql("select distinct raw_version from read_parquet('" + IN + s + ".parquet')").fetchall()]
    h = hashlib.sha1(json.dumps([versions, MERGE_VERSION], sort_keys=True).encode()).hexdigest()[:8]
    now = datetime.datetime.now(datetime.timezone.utc)
    manifest = {
        'build_id': now.strftime('%Y%m%d') + '-' + h,
        'built_at': now.isoformat(),
        'file': 'addresses.parquet',
        'rows': con.sql("select count(*) from o").fetchall()[0][0],
        'merge_version': MERGE_VERSION,
        'raw_versions': versions,
    }
    with open(OUTDIR + '/manifest.json', 'w') as f:
        json.dump(manifest, f, indent=2)
    print('manifest:', json.dumps(manifest))


if __name__ == '__main__':
    main()
