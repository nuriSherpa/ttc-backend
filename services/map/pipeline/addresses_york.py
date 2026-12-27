import json
import os

import duckdb

RAW = '/map-data/raw'
OUT_DIR = '/map-out/addresses'


def main():
    manifest = json.load(open(f'{RAW}/york_addresses/manifest.json'))
    src = f"{RAW}/york_addresses/{manifest['file']}"
    os.makedirs(OUT_DIR, exist_ok=True)
    out = f'{OUT_DIR}/york.parquet'
    con = duckdb.connect()
    con.execute('INSTALL spatial; LOAD spatial;')
    con.execute(f"""
    COPY (
      WITH r AS (
        SELECT
          CAST(PNT_GIS_ID AS VARCHAR) AS source_id,
          NULLIF(TRIM(CAST(ADDRESS_NUMBER AS VARCHAR)), '') AS civic_no,
          NULLIF(TRIM(CAST(ADD_NUM_SUFFIX AS VARCHAR)), '') AS civic_suffix,
          NULLIF(TRIM(CAST(SUITE_NUMBER AS VARCHAR)), '') AS unit,
          NULLIF(CONCAT_WS(' ', NULLIF(TRIM(PREFIX_DIRECTION), ''), NULLIF(TRIM(PREFIX_TYPE), ''), NULLIF(TRIM(STREET_NAME), '')), '') AS street_name,
          NULLIF(TRIM(STREET_TYPE), '') AS street_type,
          NULLIF(TRIM(SUFFIX_DIRECTION), '') AS street_dir,
          NULLIF(TRIM(MUNICIPALITY), '') AS municipality,
          REPLACE(UPPER(COALESCE(CAST(MAIL_POSTAL_CODE AS VARCHAR), '')), ' ', '') AS pc,
          CASE WHEN ADDRS_PNT_TYPE IN ('Parcel', 'Park', 'Building', 'Utility', 'Transit') THEN 'other' ELSE 'door' END AS point_kind,
          ST_X(geometry) AS lon,
          ST_Y(geometry) AS lat
        FROM read_json('{src}', format = 'newline_delimited')
      )
      SELECT
        'york' AS source,
        source_id,
        civic_no,
        civic_suffix,
        unit,
        street_name,
        street_type,
        street_dir,
        CONCAT_WS(' ', civic_no || COALESCE(civic_suffix, ''), street_name, street_type, street_dir)
          || COALESCE(', Unit ' || unit, '') AS full_address,
        municipality,
        CASE WHEN REGEXP_MATCHES(pc, '^[A-Z][0-9][A-Z][0-9][A-Z][0-9]$')
             THEN SUBSTR(pc, 1, 3) || ' ' || SUBSTR(pc, 4, 3) END AS postal_code,
        lon,
        lat,
        point_kind,
        '{manifest['version']}' AS raw_version
      FROM r
      WHERE civic_no IS NOT NULL AND street_name IS NOT NULL AND lon IS NOT NULL AND lat IS NOT NULL
    ) TO '{out}' (FORMAT PARQUET)
    """)
    one = lambda sql: con.execute(sql).fetchall()
    print('rows', one(f"SELECT COUNT(*) FROM '{out}'")[0][0])
    print('no_postal', one(f"SELECT COUNT(*) FROM '{out}' WHERE postal_code IS NULL")[0][0])
    print('with_unit', one(f"SELECT COUNT(*) FROM '{out}' WHERE unit IS NOT NULL")[0][0])
    print('point_kind', one(f"SELECT point_kind, COUNT(*) FROM '{out}' GROUP BY 1"))
    print('lon_lat_range', one(f"SELECT MIN(lon), MAX(lon), MIN(lat), MAX(lat) FROM '{out}'")[0])
    for row in one(f"SELECT source_id, full_address, municipality, postal_code, point_kind FROM '{out}' WHERE street_name LIKE 'Highway%' OR street_name LIKE 'South %' OR unit IS NOT NULL USING SAMPLE 6 ROWS"):
        print(row)


if __name__ == '__main__':
    main()
