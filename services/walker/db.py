"""Postgres writer for the walker. Owns ref.walk_pairs + ops.walk_build.

Reads stop coordinates from core.stops (all stops, incl. location_type=1
stations) — NOT ref.stop_points, which excludes stations by design.
"""
import json
import os
from typing import Iterable

import psycopg


def connect() -> psycopg.Connection:
    return psycopg.connect(
        host=os.environ.get("PGHOST", "postgres"),
        user=os.environ.get("PGUSER", "ttc_worker"),
        password=os.environ.get("PGPASSWORD"),
        dbname=os.environ.get("PGDATABASE", "ttc"),
        autocommit=False,
    )


def load_done_set(conn, feed_version: str, router_version: str) -> set[tuple[str, str]]:
    with conn.cursor() as cur:
        cur.execute(
            "SELECT from_stop_id, to_stop_id FROM ref.walk_pairs "
            "WHERE feed_version = %s AND router_version = %s",
            (feed_version, router_version),
        )
        return {(a, b) for a, b in cur.fetchall()}


def insert_transfer_pairs(conn, feed_version: str, df) -> tuple[int, int]:
    pairs = set()
    for _, row in df.iterrows():
        src = str(row["stop_id"])
        for tgt in str(row.get("transfer_to_stop_ids", "")).split("|"):
            tgt = tgt.strip()
            if not tgt or tgt == src:
                continue
            a, b = sorted((src, tgt))
            pairs.add((a, b))

    n_csv = len(pairs)
    if n_csv == 0:
        return 0, 0

    with conn.cursor() as cur:
        cur.execute("CREATE TEMP TABLE _tp (from_stop text, to_stop text) ON COMMIT DROP")
        cur.executemany("INSERT INTO _tp VALUES (%s, %s)", list(pairs))
        cur.execute("""
            INSERT INTO ref.transfer_pairs
                (feed_version, from_stop_id, to_stop_id, straight_m, source)
            SELECT %s, t.from_stop, t.to_stop,
                   2 * 6371000 * asin(LEAST(1, sqrt(
                     power(sin(radians(sp2.stop_lat - sp1.stop_lat) / 2), 2) +
                     cos(radians(sp1.stop_lat)) * cos(radians(sp2.stop_lat)) *
                     power(sin(radians(sp2.stop_lon - sp1.stop_lon) / 2), 2)))),
                   'hub_cluster'
            FROM _tp t
            JOIN core.stops sp1
              ON sp1.feed_version = %s AND sp1.stop_id = t.from_stop
             AND sp1.stop_lat IS NOT NULL AND sp1.stop_lon IS NOT NULL
            JOIN core.stops sp2
              ON sp2.feed_version = %s AND sp2.stop_id = t.to_stop
             AND sp2.stop_lat IS NOT NULL AND sp2.stop_lon IS NOT NULL
            WHERE sp1.stop_id <> sp2.stop_id
            ON CONFLICT (feed_version, from_stop_id, to_stop_id) DO NOTHING
        """, (feed_version, feed_version, feed_version))
        n_inserted = cur.rowcount
    conn.commit()
    return n_csv, n_inserted


def fetch_transfer_pairs(conn, feed_version: str) -> list[dict]:
    with conn.cursor() as cur:
        cur.execute("""
            SELECT tp.from_stop_id, tp.to_stop_id, tp.straight_m,
                   sp1.stop_lat, sp1.stop_lon, sp2.stop_lat, sp2.stop_lon
            FROM ref.transfer_pairs tp
            JOIN core.stops sp1
              ON sp1.feed_version = tp.feed_version AND sp1.stop_id = tp.from_stop_id
            JOIN core.stops sp2
              ON sp2.feed_version = tp.feed_version AND sp2.stop_id = tp.to_stop_id
            WHERE tp.feed_version = %s
        """, (feed_version,))
        rows = cur.fetchall()
    return [
        {"from_stop": r[0], "to_stop": r[1], "straight_m": r[2],
         "from_lat": r[3], "from_lon": r[4], "to_lat": r[5], "to_lon": r[6]}
        for r in rows
    ]


# ────────────────────────────────────────────────────────────────────
# Shape helpers — walker emits segments[].coordinates as [[lon,lat],...];
# we flatten across segments and swap to [[lat,lon],...].
# ────────────────────────────────────────────────────────────────────
def _flatten_segments_to_geometry(segments):
    if not segments:
        return None
    flat = []
    for i, seg in enumerate(segments):
        coords = seg.get("coordinates") or []
        start = 0 if i == 0 else 1  # segments share a boundary point
        for c in coords[start:]:
            flat.append([float(c[1]), float(c[0])])  # [lon,lat] → [lat,lon]
    return flat if len(flat) >= 2 else None


_UPSERT_SQL = """
    INSERT INTO ref.walk_pairs (
        feed_version, from_stop_id, to_stop_id,
        seconds, distance_m, unreliable_pct,
        n_crossings, n_turns, flags, router_version,
        from_lat, from_lon, to_lat, to_lon,
        geometry
    ) VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s::jsonb)
    ON CONFLICT (feed_version, from_stop_id, to_stop_id) DO UPDATE SET
        seconds        = EXCLUDED.seconds,
        distance_m     = EXCLUDED.distance_m,
        unreliable_pct = EXCLUDED.unreliable_pct,
        n_crossings    = EXCLUDED.n_crossings,
        n_turns        = EXCLUDED.n_turns,
        flags          = EXCLUDED.flags,
        router_version = EXCLUDED.router_version,
        from_lat       = EXCLUDED.from_lat,
        from_lon       = EXCLUDED.from_lon,
        to_lat         = EXCLUDED.to_lat,
        to_lon         = EXCLUDED.to_lon,
        geometry       = EXCLUDED.geometry,
        computed_at    = now()
"""


def upsert_pairs(conn, feed_version: str, pairs: Iterable[dict], router_version: str) -> int:
    """Write both directions. Returns pair count (each counted once)."""
    rows = []
    n = 0
    for p in pairs:
        sec = max(1.0, float(p["seconds"]))
        dist = max(1.0, float(p["distance_m"]))
        pct = min(100.0, max(0.0, float(p["unreliable_pct"])))
        flags = list(p.get("flags") or [])

        # Geometry: prefer pre-flattened (caller passed "geometry"),
        # else flatten walker's "segments".
        geom = p.get("geometry")
        if geom is None:
            geom = _flatten_segments_to_geometry(p.get("segments"))

        geom_json     = json.dumps(geom)       if geom else None
        geom_json_rev = json.dumps(geom[::-1]) if geom else None

        rows.append((feed_version, p["from_stop"], p["to_stop"],
                     sec, dist, pct, p["n_crossings"], p["n_turns"], flags,
                     router_version,
                     p["from_lat"], p["from_lon"], p["to_lat"], p["to_lon"],
                     geom_json))
        rows.append((feed_version, p["to_stop"], p["from_stop"],
                     sec, dist, pct, p["n_crossings"], p["n_turns"], flags,
                     router_version,
                     p["to_lat"], p["to_lon"], p["from_lat"], p["from_lon"],
                     geom_json_rev))
        n += 1
    with conn.cursor() as cur:
        cur.executemany(_UPSERT_SQL, rows)
    conn.commit()
    return n


def claim_pending_build(conn):
    with conn.cursor() as cur:
        cur.execute("""
            UPDATE ops.walk_build
            SET status = 'running', started_at = now()
            WHERE feed_version = (
                SELECT feed_version FROM ops.walk_build
                WHERE status = 'pending'
                ORDER BY requested_at
                LIMIT 1
                FOR UPDATE SKIP LOCKED
            )
            RETURNING feed_version, n_pairs
        """)
        row = cur.fetchone()
    conn.commit()
    return row


def mark_ok(conn, feed_version: str, n_computed: int, router_version: str):
    with conn.cursor() as cur:
        cur.execute("""
            UPDATE ops.walk_build
            SET status = 'ok', finished_at = now(),
                n_computed = %s, router_version = %s
            WHERE feed_version = %s
        """, (n_computed, router_version, feed_version))
    conn.commit()


def mark_failed(conn, feed_version: str, error: str):
    with conn.cursor() as cur:
        cur.execute("""
            UPDATE ops.walk_build
            SET status = 'failed', finished_at = now(), error = %s
            WHERE feed_version = %s
        """, (error[:2000], feed_version))
    conn.commit()