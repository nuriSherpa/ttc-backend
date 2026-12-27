import json
import os

import duckdb

RAW = '/map-data/raw'
OUT_DIR = '/map-out/addresses'

TYPES = {
    'DR': 'Drive', 'CRES': 'Crescent', 'RD': 'Road', 'ST': 'Street', 'CRT': 'Court',
    'AVE': 'Avenue', 'CIR': 'Circle', 'BLVD': 'Boulevard', 'TRAIL': 'Trail', 'WAY': 'Way',
    'PL': 'Place', 'LANE': 'Lane', 'SQ': 'Square', 'GATE': 'Gate', 'PKY': 'Parkway',
    'CLOSE': 'Close', 'TERR': 'Terrace', 'GROVE': 'Grove', 'HTS': 'Heights',
    'HOLLOW': 'Hollow', 'RIDGE': 'Ridge', 'CROSS': 'Cross', 'PATH': 'Path',
    'LANDNG': 'Landing', 'GDNS': 'Gardens', 'RUN': 'Run', 'MANOR': 'Manor', 'WALK': 'Walk',
    'HILL': 'Hill', 'MEWS': 'Mews', 'ROW': 'Row', 'END': 'End', 'COVE': 'Cove',
    'LKOUT': 'Lookout', 'WOOD': 'Wood', 'VALE': 'Vale', 'PT': 'Point',
}


def tc(c):
    return f"array_to_string(list_transform(string_split(lower(TRIM({c})), ' '), lambda w: upper(substr(w, 1, 1)) || substr(w, 2)), ' ')"


def main():
    manifest = json.load(open(f'{RAW}/brampton_addresses/manifest.json'))
    src = f"read_json('{RAW}/brampton_addresses/{manifest['file']}', format = 'newline_delimited')"
    os.makedirs(OUT_DIR, exist_ok=True)
    out = f'{OUT_DIR}/brampton.parquet'
    con = duckdb.connect()
    con.execute('INSTALL spatial; LOAD spatial;')
    con.execute('CREATE TABLE types(abbr VARCHAR, full_name VARCHAR)')
    con.executemany('INSERT INTO types VALUES (?, ?)', list(TYPES.items()))
    con.execute(f"""
    COPY (
      WITH r AS (
        SELECT
          CAST(OBJECTID AS VARCHAR) AS source_id,
          NULLIF(TRIM(CAST(CIVIC_NUMBER AS VARCHAR)), '') AS civic_no,
          NULLIF(TRIM(CAST(UNIT_NO AS VARCHAR)), '') AS unit,
          NULLIF({tc('STREET_NAME')}, '') AS street_name,
          COALESCE(t.full_name, NULLIF({tc("COALESCE(STREET_TYPE, '')")}, '')) AS street_type,
          CASE UPPER(TRIM(STREET_DIRECTION)) WHEN 'N' THEN 'North' WHEN 'S' THEN 'South'
               WHEN 'E' THEN 'East' WHEN 'W' THEN 'West' END AS street_dir,
          NULLIF({tc("COALESCE(CITY, '')")}, '') AS municipality,
          REPLACE(UPPER(COALESCE(CAST(POSTAL_CODE AS VARCHAR), '')), ' ', '') AS pc,
          CASE ADDRESS_TYPE WHEN 'FRONTDOOR' THEN 'entrance' WHEN 'SECONDARY' THEN 'other' ELSE 'door' END AS point_kind,
          ST_X(geometry) AS lon,
          ST_Y(geometry) AS lat
        FROM {src}
        LEFT JOIN types t ON UPPER(TRIM(STREET_TYPE)) = t.abbr
      )
      SELECT
        'brampton' AS source,
        source_id,
        civic_no,
        NULL::VARCHAR AS civic_suffix,
        unit,
        street_name,
        street_type,
        street_dir,
        CONCAT_WS(' ', civic_no, street_name, street_type, street_dir)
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
    print('unmapped_types', one(f"SELECT DISTINCT STREET_TYPE FROM {src} WHERE STREET_TYPE IS NOT NULL AND UPPER(TRIM(STREET_TYPE)) NOT IN (SELECT abbr FROM types)"))
    print('dropped_no_civic_samples', one(f"SELECT FULL_ADDRESS, UNIT_NO, ADDRESS_TYPE, STREET_NAME FROM {src} WHERE CIVIC_NUMBER IS NULL OR TRIM(CIVIC_NUMBER) = '' LIMIT 8"))
    for row in one(f"SELECT source_id, full_address, municipality, postal_code, point_kind FROM '{out}' USING SAMPLE 6 ROWS"):
        print(row)


if __name__ == '__main__':
    main()
