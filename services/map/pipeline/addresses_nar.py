import glob, json, os, shutil, zipfile
import duckdb

RAW = '/map-data/raw/statcan_nar'
OUT = '/map-out/addresses/nar.parquet'
TMP = '/tmp/nar'

GTA = ['Toronto', 'Ajax', 'Brock', 'Clarington', 'Oshawa', 'Pickering', 'Scugog', 'Uxbridge', 'Whitby',
       'Aurora', 'East Gwillimbury', 'Georgina', 'King', 'Markham', 'Newmarket', 'Richmond Hill', 'Vaughan',
       'Whitchurch-Stouffville', 'Brampton', 'Caledon', 'Mississauga', 'Burlington', 'Halton Hills',
       'Milton', 'Oakville']

TYPES = {
    'AVE': 'Avenue', 'AV': 'Avenue', 'ST': 'Street', 'DR': 'Drive', 'RD': 'Road', 'CRES': 'Crescent',
    'CRT': 'Court', 'BLVD': 'Boulevard', 'WAY': 'Way', 'PL': 'Place', 'LANE': 'Lane', 'CIR': 'Circle',
    'TRAIL': 'Trail', 'SQ': 'Square', 'TERR': 'Terrace', 'LINE': 'Line', 'GATE': 'Gate', 'PKY': 'Parkway',
    'HWY': 'Highway', 'GDNS': 'Gardens', 'QUAY': 'Quay', 'MEWS': 'Mews', 'GROVE': 'Grove',
    'SIDERD': 'Side Road', 'HTS': 'Heights', 'PATH': 'Path', 'COMMON': 'Common', 'CIRCT': 'Circuit',
    'PTWAY': 'Pathway', 'CLOSE': 'Close', 'RIDGE': 'Ridge', 'LANEWY': 'Laneway', 'HILL': 'Hill',
    'LANDNG': 'Landing', 'WALK': 'Walk', 'CRSSNG': 'Crossing', 'RUN': 'Run', 'HOLLOW': 'Hollow',
    'PRMNDE': 'Promenade', 'PT': 'Point', 'WHARF': 'Wharf', 'CHASE': 'Chase', 'MANOR': 'Manor',
    'VISTA': 'Vista', 'PK': 'Park', 'DRVWAY': 'Driveway', 'CONC': 'Concession', 'ROW': 'Row',
    'GRNWAY': 'Greenway', 'WOOD': 'Wood', 'WOODS': 'Woods', 'BEND': 'Bend', 'LOOP': 'Loop',
    'COVE': 'Cove', 'TLINE': 'Townline', 'GREEN': 'Green', 'GLEN': 'Glen', 'PSSGE': 'Passage',
    'CREST': 'Crest', 'PROM': 'Promenade', 'WLKWAY': 'Walkway', 'HARBR': 'Harbour', 'CRNRS': 'Corners',
    'LKOUT': 'Lookout', 'GTEWAY': 'Gateway', 'TRNABT': 'Turnabout', 'ORCH': 'Orchard',
}
DIRS = {'N': 'North', 'S': 'South', 'E': 'East', 'W': 'West'}


def main():
    with open(RAW + '/manifest.json') as f:
        version = json.load(f)['version']
    zpath = glob.glob(RAW + '/versions/' + version + '/*.zip')[0]
    print('zip:', zpath, 'version:', version)

    shutil.rmtree(TMP, ignore_errors=True)
    with zipfile.ZipFile(zpath) as zf:
        for n in zf.namelist():
            if 'Address_35_part' in n or 'Location_35_part' in n:
                zf.extract(n, TMP)

    con = duckdb.connect()
    con.execute("create table tmap(a varchar, f varchar)")
    con.executemany("insert into tmap values (?, ?)", list(TYPES.items()))
    con.execute("create table dmap(a varchar, f varchar)")
    con.executemany("insert into dmap values (?, ?)", list(DIRS.items()))
    con.execute("create macro nz(x) as nullif(trim(x), '')")
    con.execute("create macro initcap(x) as upper(substr(x, 1, 1)) || lower(substr(x, 2))")
    con.execute("create view a as select * from read_csv('" + TMP + "/Addresses/Address_35_part_*.csv', all_varchar=true)")
    con.execute("create view l as select * from read_csv('" + TMP + "/Locations/Location_35_part_*.csv', all_varchar=true)")

    inlist = ','.join("'" + x + "'" for x in GTA)
    con.execute("""
        create table s as
        select
            a.ADDR_GUID as source_id,
            nz(a.CIVIC_NO) as civic_no,
            nz(a.CIVIC_NO_SUFFIX) as civic_suffix,
            nz(a.APT_NO_LABEL) as unit,
            nz(a.OFFICIAL_STREET_NAME) as street_name,
            upper(nz(a.OFFICIAL_STREET_TYPE)) as t_raw,
            upper(nz(a.OFFICIAL_STREET_DIR)) as d_raw,
            a.CSD_ENG_NAME as municipality,
            upper(replace(nz(a.MAIL_POSTAL_CODE), ' ', '')) as p,
            coalesce(try_cast(l.BG_LONGITUDE as double), try_cast(l.BF_REPPOINT_LONGITUDE as double)) as lon,
            coalesce(try_cast(l.BG_LATITUDE as double), try_cast(l.BF_REPPOINT_LATITUDE as double)) as lat,
            case when try_cast(l.BG_LATITUDE as double) is not null and try_cast(l.BG_LONGITUDE as double) is not null
                 then 'building' else 'blockface' end as point_precision
        from a left join l on a.LOC_GUID = l.LOC_GUID
        where a.CSD_ENG_NAME in (""" + inlist + ")")

    con.execute("""
        create table built as
        select
            'nar' as source,
            s.source_id,
            s.civic_no,
            s.civic_suffix,
            s.unit,
            s.street_name,
            coalesce(t.f, case when s.t_raw is null then null else initcap(lower(s.t_raw)) end) as street_type,
            coalesce(d.f, case when s.d_raw is null then null else initcap(lower(s.d_raw)) end) as street_dir,
            concat_ws(' ', s.civic_no || coalesce(s.civic_suffix, ''), s.street_name,
                      coalesce(t.f, initcap(lower(s.t_raw))), coalesce(d.f, initcap(lower(s.d_raw))))
                || coalesce(', Unit ' || s.unit, '') as full_address,
            s.municipality,
            case when regexp_matches(s.p, '^[A-Z][0-9][A-Z][0-9][A-Z][0-9]$')
                 then substr(s.p, 1, 3) || ' ' || substr(s.p, 4, 3) end as postal_code,
            s.lon, s.lat,
            'door' as point_kind,
            '""" + version + """' as raw_version,
            s.point_precision,
            s.t_raw
        from s
        left join tmap t on t.a = s.t_raw
        left join dmap d on d.a = s.d_raw
    """)

    box = "lon between -80.3 and -78.3 and lat between 43.2 and 44.7"
    print('built rows:', con.sql("select count(*) from built").fetchall())
    print('no point:', con.sql("select count(*) from built where lon is null or lat is null").fetchall())
    print('point outside GTA box:', con.sql("select count(*) from built where lon is not null and lat is not null and not (" + box + ")").fetchall())
    print('unmapped types:', con.sql("select t_raw, count(*) from built where t_raw is not null and t_raw not in (select a from tmap) group by 1 order by 2 desc").fetchall())

    os.makedirs('/map-out/addresses', exist_ok=True)
    con.execute("""copy (
        select source, source_id, civic_no, civic_suffix, unit, street_name, street_type, street_dir,
               full_address, municipality, postal_code, lon, lat, point_kind, raw_version, point_precision
        from built where lon is not null and lat is not null and """ + box + """
    ) to '""" + OUT + "' (format parquet)")

    con.execute("create view o as select * from read_parquet('" + OUT + "')")
    print('written:', con.sql("select count(*) from o").fetchall())
    print('precision:', con.sql("select point_precision, count(*) from o group by 1").fetchall())
    print('no_postal:', con.sql("select count(*) from o where postal_code is null").fetchall())
    print('with_unit:', con.sql("select count(*) from o where unit is not null").fetchall())
    print('no_type:', con.sql("select count(*) from o where street_type is null").fetchall())
    print('upper-case street names:', con.sql("select count(*) from o where street_name = upper(street_name) and street_name ~ '[A-Z]{3}'").fetchall())
    print('range:', con.sql("select min(lon), max(lon), min(lat), max(lat) from o").fetchall())
    print('per municipality:', con.sql("select municipality, count(*) c from o group by 1 order by c desc").fetchall())
    print('sample:', con.sql("select full_address, municipality, postal_code, point_precision from o using sample 8 rows").fetchall())
    shutil.rmtree(TMP, ignore_errors=True)


if __name__ == '__main__':
    main()
