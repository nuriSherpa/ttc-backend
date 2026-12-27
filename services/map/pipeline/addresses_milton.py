import json
import os

import duckdb

RAW = '/map-data/raw'
OUT_DIR = '/map-out/addresses'


def tc(c):
    return f"array_to_string(list_transform(string_split(lower(TRIM({c})), ' '), lambda w: upper(substr(w, 1, 1)) || substr(w, 2)), ' ')"


def main():
    manifest = json.load(open(f'{RAW}/milton_addresses/manifest.json'))
    src = f"read_json('{RAW}/milton_addresses/{manifest['file']}', format = 'newline_delimited')"
    os.makedirs(OUT_DIR, exist_ok=True)
    out = f'{OUT_DIR}/milton.parquet'
    con = duckdb.connect()
    con.execute('INSTALL spatial; LOAD spatial;')
    con.execute(f"""
    COPY (
      WITH r AS (
        SELECT
          CAST(Address_ID AS VARCHAR) AS source_id,
          NULLIF(TRIM(CAST(ADDRESS_NUM AS VARCHAR)), '') AS civic_no,
          NULLIF(TRIM(CAST(UNIT_NUMBER AS VARCHAR)), '') AS unit,
          NULLIF({tc("COALESCE(GEOSTNAME, '')")}, '') AS street_name,
          NULLIF({tc("COALESCE(STREET_TYPE, '')")}, '') AS street_type,
          CASE UPPER(TRIM(ST_DIR_SUFFIX)) WHEN 'N' THEN 'North' WHEN 'S' THEN 'South'
               WHEN 'E' THEN 'East' WHEN 'W' THEN 'West' END AS street_dir,
          ST_X(geometry) AS lon,
          ST_Y(geometry) AS lat
        FROM {src}
      )
      SELECT
        'milton' AS source,
        source_id,
        civic_no,
        NULL::VARCHAR AS civic_suffix,
        unit,
        street_name,
        street_type,
        street_dir,
        CONCAT_WS(' ', civic_no, street_name, street_type, street_dir)
          || COALESCE(', Unit ' || unit, '') AS full_address,
        'Milton' AS municipality,
        NULL::VARCHAR AS postal_code,
        lon,
        lat,
        'door' AS point_kind,
        '{manifest['version']}' AS raw_version
      FROM r
      WHERE civic_no IS NOT NULL AND street_name IS NOT NULL AND lon IS NOT NULL AND lat IS NOT NULL
    ) TO '{out}' (FORMAT PARQUET)
    """)
    one = lambda sql: con.execute(sql).fetchall()
    print('rows', one(f"SELECT COUNT(*) FROM '{out}'")[0][0])
    print('with_unit', one(f"SELECT COUNT(*) FROM '{out}' WHERE unit IS NOT NULL")[0][0])
    print('lon_lat_range', one(f"SELECT MIN(lon), MAX(lon), MIN(lat), MAX(lat) FROM '{out}'")[0])
    for row in one(f"SELECT source_id, full_address, municipality FROM '{out}' WHERE street_name LIKE 'No %' OR street_dir IS NOT NULL OR unit IS NOT NULL USING SAMPLE 8 ROWS"):
        print(row)


if __name__ == '__main__':
    main()
