import json
import os

import duckdb

RAW = '/map-data/raw'
OUT_DIR = '/map-out/addresses'

TYPES = {
    'Ave': 'Avenue', 'Rd': 'Road', 'Dr': 'Drive', 'St': 'Street', 'Cres': 'Crescent',
    'Blvd': 'Boulevard', 'Crt': 'Court', 'Trl': 'Trail', 'Sq': 'Square', 'Pl': 'Place',
    'Lane': 'Lane', 'Crcl': 'Circle', 'Ter': 'Terrace', 'Gdns': 'Gardens', 'Way': 'Way',
    'Grv': 'Grove', 'Pkwy': 'Parkway', 'Mews': 'Mews', 'Gt': 'Gate', 'Ptwy': 'Pathway',
    'Path': 'Path', 'Hts': 'Heights', 'Crct': 'Circuit', 'Pk': 'Park', 'Hill': 'Hill',
    'Line': 'Line', 'Wood': 'Wood', 'Walk': 'Walk', 'Wds': 'Woods', 'Grn': 'Green',
    'Lwn': 'Lawn', 'View': 'View', 'Ramp': 'Ramp', 'Rdwy': 'Roadway',
}


def n(c):
    return f"NULLIF(NULLIF(TRIM({c}), ''), 'None')"


def main():
    manifest = json.load(open(f'{RAW}/toronto_addresses/manifest.json'))
    src = f"read_csv('{RAW}/toronto_addresses/{manifest['file']}', header = true, all_varchar = true)"
    os.makedirs(OUT_DIR, exist_ok=True)
    out = f'{OUT_DIR}/toronto.parquet'
    con = duckdb.connect()
    con.execute('CREATE TABLE types(abbr VARCHAR, full_name VARCHAR)')
    con.executemany('INSERT INTO types VALUES (?, ?)', list(TYPES.items()))
    con.execute(f"""
    COPY (
      WITH r AS (
        SELECT
          {n('ADDRESS_POINT_ID')} AS source_id,
          {n('LO_NUM')} AS civic_no,
          {n('LO_NUM_SUF')} AS civic_suffix,
          {n('LINEAR_NAME')} AS street_name,
          COALESCE(t.full_name, {n('LINEAR_NAME_TYPE')}) AS street_type,
          CASE UPPER({n('LINEAR_NAME_DIR')}) WHEN 'N' THEN 'North' WHEN 'S' THEN 'South'
               WHEN 'E' THEN 'East' WHEN 'W' THEN 'West' END AS street_dir,
          CASE WHEN MAINT_STAGE = 'RESERVED' THEN 'other'
               WHEN ADDRESS_CLASS_DESC LIKE '%Entrance' THEN 'entrance'
               ELSE 'door' END AS point_kind,
          CAST(json_extract(geometry, '$.coordinates[0][0]') AS DOUBLE) AS lon,
          CAST(json_extract(geometry, '$.coordinates[0][1]') AS DOUBLE) AS lat
        FROM {src}
        LEFT JOIN types t ON LINEAR_NAME_TYPE = t.abbr
      )
      SELECT
        'toronto' AS source,
        source_id,
        civic_no,
        civic_suffix,
        NULL::VARCHAR AS unit,
        street_name,
        street_type,
        street_dir,
        CONCAT_WS(' ', civic_no || COALESCE(civic_suffix, ''), street_name, street_type, street_dir) AS full_address,
        'Toronto' AS municipality,
        NULL::VARCHAR AS postal_code,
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
    print('point_kind', one(f"SELECT point_kind, COUNT(*) FROM '{out}' GROUP BY 1"))
    print('no_type', one(f"SELECT COUNT(*) FROM '{out}' WHERE street_type IS NULL")[0][0])
    print('lon_lat_range', one(f"SELECT MIN(lon), MAX(lon), MIN(lat), MAX(lat) FROM '{out}'")[0])
    print('unmapped_types', one(f"SELECT DISTINCT LINEAR_NAME_TYPE FROM {src} WHERE LINEAR_NAME_TYPE NOT IN ('None', '') AND LINEAR_NAME_TYPE NOT IN (SELECT abbr FROM types)"))
    print('suffix_samples', one(f"SELECT full_address FROM '{out}' WHERE civic_suffix IS NOT NULL LIMIT 4"))
    print('dir_samples', one(f"SELECT full_address FROM '{out}' WHERE street_dir IS NOT NULL LIMIT 4"))
    print('random', one(f"SELECT source_id, full_address, point_kind FROM '{out}' USING SAMPLE 5 ROWS"))


if __name__ == '__main__':
    main()
