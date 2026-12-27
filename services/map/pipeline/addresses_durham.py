import json
import os

import duckdb

RAW = '/map-data/raw'
OUT_DIR = '/map-out/addresses'


def main():
    manifest = json.load(open(f'{RAW}/durham_addresses/manifest.json'))
    src = f"{RAW}/durham_addresses/{manifest['file']}"
    os.makedirs(OUT_DIR, exist_ok=True)
    out = f'{OUT_DIR}/durham.parquet'
    con = duckdb.connect()
    con.execute('INSTALL spatial; LOAD spatial;')
    con.execute(f"""
    COPY (
      WITH r AS (
        SELECT
          CAST(REGION_ID AS VARCHAR) AS source_id,
          NULLIF(TRIM(CAST(CIVIC_NUM AS VARCHAR)), '') AS civic_no,
          NULLIF(TRIM(CAST(CIVIC_SFX AS VARCHAR)), '') AS civic_suffix,
          NULLIF(TRIM(COALESCE(CAST(UNIT_NUM AS VARCHAR), CAST(UNIT_RANGE AS VARCHAR))), '') AS unit,
          NULLIF(TRIM(CAST(ROAD_NAME AS VARCHAR)), '') AS street_name,
          NULLIF(TRIM(CAST(ROAD_TYPE AS VARCHAR)), '') AS street_type,
          NULLIF(TRIM(CAST(ROAD_DIR AS VARCHAR)), '') AS street_dir,
          NULLIF(TRIM(CAST(MUNICIPALITY AS VARCHAR)), '') AS municipality,
          REPLACE(UPPER(COALESCE(CAST(POSTAL_CODE AS VARCHAR), '')), ' ', '') AS pc,
          ST_X(geometry) AS lon,
          ST_Y(geometry) AS lat
        FROM read_json('{src}', format = 'newline_delimited')
      )
      SELECT
        'durham' AS source,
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
        'door' AS point_kind,
        '{manifest['version']}' AS raw_version
      FROM r
      WHERE civic_no IS NOT NULL AND street_name IS NOT NULL AND lon IS NOT NULL AND lat IS NOT NULL
    ) TO '{out}' (FORMAT PARQUET)
    """)
    print('rows', con.execute(f"SELECT COUNT(*) FROM '{out}'").fetchone()[0])
    print('no_postal', con.execute(f"SELECT COUNT(*) FROM '{out}' WHERE postal_code IS NULL").fetchone()[0])
    print('with_unit', con.execute(f"SELECT COUNT(*) FROM '{out}' WHERE unit IS NOT NULL").fetchone()[0])
    print('lon_range', con.execute(f"SELECT MIN(lon), MAX(lon), MIN(lat), MAX(lat) FROM '{out}'").fetchone())
    for row in con.execute(f"SELECT source_id, full_address, municipality, postal_code, lon, lat FROM '{out}' USING SAMPLE 6 ROWS").fetchall():
        print(row)


if __name__ == '__main__':
    main()
