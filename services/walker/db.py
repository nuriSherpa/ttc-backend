"""Postgres writer for the walker. Owns ref.walk_pairs + ops.walk_build.

Snapshot-keyed design:
  * ops.walk_build is keyed by snapshot_id (one row per snapshot).
  * ref.walk_pairs is keyed by (router_version, from_stop_id, to_stop_id) and
    shared across snapshots, so a new snapshot only computes NEW pairs.
  * Candidate pairs are generated in SQL from ref.stop_points (prefixed ids
    like 'ttc:1234'), restricted to the sources that are members of the snapshot.
"""
import json
import os
from typing import Iterable

import psycopg


def connect() -> psycopg.Connection:
    return psycopg.connect(
        host=os.environ.get("PGHOST", "postgres"),
        user=os.environ.get("PGUSER", "projectt_worker"),
        password=os.environ.get("PGPASSWORD"),
        dbname=os.environ.get("PGDATABASE", "projectt"),
        autocommit=False,
    )


# ── build bookkeeping ───────────────────────────────────────────────
def claim_build(conn, snapshot_id: int):
    """Claim THIS snapshot's pending row. Returns (router_version, n_pairs) or None."""
    with conn.cursor() as cur:
        cur.execute(
            """
            UPDATE ops.walk_build
               SET status = 'running', started_at = now(),
                   finished_at = NULL, error = NULL
             WHERE snapshot_id = (
                   SELECT snapshot_id FROM ops.walk_build
                    WHERE snapshot_id = %s AND status = 'pending'
                    FOR UPDATE SKIP LOCKED)
            RETURNING router_version, n_pairs
            """,
            (snapshot_id,),
        )
        row = cur.fetchone()
    conn.commit()
    return row


def set_n_pairs(conn, snapshot_id: int, n_pairs: int):
    with conn.cursor() as cur:
        cur.execute(
            "UPDATE ops.walk_build SET n_pairs = %s WHERE snapshot_id = %s",
            (n_pairs, snapshot_id),
        )
    conn.commit()


def mark_ok(conn, snapshot_id: int, n_pairs: int, n_computed: int):
    with conn.cursor() as cur:
        cur.execute(
            """
            UPDATE ops.walk_build
               SET status = 'ok', finished_at = now(),
                   n_pairs = %s, n_computed = %s, error = NULL
             WHERE snapshot_id = %s
            """,
            (n_pairs, n_computed, snapshot_id),
        )
        # No trigger does this, and the maintainer waits for 'ready'/'active'.
        cur.execute(
            """
            UPDATE ops.network_snapshot
               SET status = 'ready', built_at = now(), error = NULL
             WHERE snapshot_id = %s AND status = 'building'
            """,
            (snapshot_id,),
        )
    conn.commit()


def mark_failed(conn, snapshot_id: int, error: str):
    with conn.cursor() as cur:
        cur.execute(
            """
            UPDATE ops.walk_build
               SET status = 'failed', finished_at = now(), error = %s
             WHERE snapshot_id = %s
            """,
            (error[:2000], snapshot_id),
        )
        # begin_snapshot() resets 'failed' -> 'building' on the next attempt.
        cur.execute(
            """
            UPDATE ops.network_snapshot
               SET status = 'failed', error = %s
             WHERE snapshot_id = %s AND status = 'building'
            """,
            (error[:2000], snapshot_id),
        )
    conn.commit()


# ── candidates ──────────────────────────────────────────────────────
def snapshot_sources(conn, snapshot_id: int) -> list[str]:
    with conn.cursor() as cur:
        cur.execute(
            "SELECT source FROM ops.network_member WHERE snapshot_id = %s ORDER BY source",
            (snapshot_id,),
        )
        return [r[0] for r in cur.fetchall()]


def candidate_pairs(conn, sources: list[str], radius_m: float,
                    same_source_radius_m: float = 0.0,
                    station_radius_m: float = 0.0) -> list[dict]:
    """Stop pairs in canonical order (from_stop < to_stop).

    * cross-agency pairs within radius_m
    * same-agency pairs within same_source_radius_m (0 = off). This includes
      stops that share a parent_station: the router keeps using pathway times
      for those, but the walk pair supplies the drawn geometry.
    * same-agency pairs where at least one stop belongs to a station
      (parent_station set, e.g. a subway platform) within station_radius_m
      (0 = off): platform <-> street stop is usually farther than bus <-> bus.
    """
    max_r = max(float(radius_m), float(same_source_radius_m), float(station_radius_m))
    sql = """
        SELECT from_stop, to_stop, straight_m, from_lat, from_lon, to_lat, to_lon
        FROM (
            SELECT a.stop_id AS from_stop, b.stop_id AS to_stop,
                   a.stop_lat AS from_lat, a.stop_lon AS from_lon,
                   b.stop_lat AS to_lat,   b.stop_lon AS to_lon,
                   (a.source = b.source) AS same_source,
                   (a.parent_station IS NOT NULL OR b.parent_station IS NOT NULL) AS has_parent,
                   2 * 6371000 * asin(LEAST(1, sqrt(
                       power(sin(radians(b.stop_lat - a.stop_lat) / 2), 2) +
                       cos(radians(a.stop_lat)) * cos(radians(b.stop_lat)) *
                       power(sin(radians(b.stop_lon - a.stop_lon) / 2), 2)))) AS straight_m
              FROM ref.stop_points a
              JOIN ref.stop_points b
                ON a.stop_id < b.stop_id
               AND b.stop_lat BETWEEN a.stop_lat - %(mr)s / 111320.0
                                  AND a.stop_lat + %(mr)s / 111320.0
               AND b.stop_lon BETWEEN a.stop_lon - %(mr)s / (111320.0 * cos(radians(a.stop_lat)))
                                  AND a.stop_lon + %(mr)s / (111320.0 * cos(radians(a.stop_lat)))
             WHERE a.source = ANY(%(src)s) AND b.source = ANY(%(src)s)
        ) t
        WHERE straight_m > 0
          AND ((NOT same_source AND straight_m <= %(r)s)
               OR (same_source AND straight_m <= %(rs)s)
               OR (same_source AND has_parent AND straight_m <= %(rst)s))
        ORDER BY from_stop, to_stop
    """
    with conn.cursor() as cur:
        cur.execute(sql, {"r": float(radius_m), "rs": float(same_source_radius_m),
                          "rst": float(station_radius_m),
                          "mr": max_r, "src": sources})
        rows = cur.fetchall()
    conn.commit()
    return [
        {"from_stop": r[0], "to_stop": r[1], "straight_m": r[2],
         "from_lat": r[3], "from_lon": r[4], "to_lat": r[5], "to_lon": r[6]}
        for r in rows
    ]


def load_done_set(conn, router_version: str) -> dict:
    """{(from, to): (from_lat, from_lon, to_lat, to_lon)} as stored, so the
    caller can tell whether a stop has MOVED since the pair was computed."""
    with conn.cursor() as cur:
        cur.execute(
            "SELECT from_stop_id, to_stop_id, from_lat, from_lon, to_lat, to_lon "
            "FROM ref.walk_pairs WHERE router_version = %s",
            (router_version,),
        )
        done = {(a, b): (fla, flo, tla, tlo) for a, b, fla, flo, tla, tlo in cur.fetchall()}
    conn.commit()
    return done


def delete_pairs(conn, router_version: str, keys) -> int:
    """Delete both directions of each (a, b). Needs DELETE on ref.walk_pairs."""
    rows = []
    for a, b in keys:
        rows.append((router_version, a, b))
        rows.append((router_version, b, a))
    with conn.cursor() as cur:
        cur.executemany(
            "DELETE FROM ref.walk_pairs "
            "WHERE router_version = %s AND from_stop_id = %s AND to_stop_id = %s",
            rows,
        )
    conn.commit()
    return len(rows)


# ── walk_pairs writer ───────────────────────────────────────────────
# walker emits segments[].coordinates as [[lon,lat],...]; we flatten across
# segments and swap to [[lat,lon],...] (what the Rust loader expects).
def _flatten_segments_to_geometry(segments):
    if not segments:
        return None
    flat = []
    for i, seg in enumerate(segments):
        coords = seg.get("coordinates") or []
        start = 0 if i == 0 else 1  # segments share a boundary point
        for c in coords[start:]:
            flat.append([float(c[1]), float(c[0])])
    return flat if len(flat) >= 2 else None


_UPSERT_SQL = """
    INSERT INTO ref.walk_pairs (
        router_version, from_stop_id, to_stop_id,
        seconds, distance_m, unreliable_pct,
        n_crossings, n_turns, flags,
        from_lat, from_lon, to_lat, to_lon,
        geometry
    ) VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s::jsonb)
    ON CONFLICT (router_version, from_stop_id, to_stop_id) DO UPDATE SET
        seconds        = EXCLUDED.seconds,
        distance_m     = EXCLUDED.distance_m,
        unreliable_pct = EXCLUDED.unreliable_pct,
        n_crossings    = EXCLUDED.n_crossings,
        n_turns        = EXCLUDED.n_turns,
        flags          = EXCLUDED.flags,
        from_lat       = EXCLUDED.from_lat,
        from_lon       = EXCLUDED.from_lon,
        to_lat         = EXCLUDED.to_lat,
        to_lon         = EXCLUDED.to_lon,
        geometry       = EXCLUDED.geometry,
        computed_at    = now()
"""


def upsert_pairs(conn, pairs: Iterable[dict], router_version: str) -> int:
    """Write both directions. Returns pair count (each counted once)."""
    rows = []
    n = 0
    for p in pairs:
        sec = max(1.0, float(p["seconds"]))
        dist = max(1.0, float(p["distance_m"]))
        pct = min(100.0, max(0.0, float(p["unreliable_pct"])))
        flags = list(p.get("flags") or [])

        geom = p.get("geometry")
        if geom is None:
            geom = _flatten_segments_to_geometry(p.get("segments"))
        geom_json = json.dumps(geom) if geom else None
        geom_json_rev = json.dumps(geom[::-1]) if geom else None

        rows.append((router_version, p["from_stop"], p["to_stop"],
                     sec, dist, pct, p["n_crossings"], p["n_turns"], flags,
                     p["from_lat"], p["from_lon"], p["to_lat"], p["to_lon"],
                     geom_json))
        rows.append((router_version, p["to_stop"], p["from_stop"],
                     sec, dist, pct, p["n_crossings"], p["n_turns"], flags,
                     p["to_lat"], p["to_lon"], p["from_lat"], p["from_lon"],
                     geom_json_rev))
        n += 1
    with conn.cursor() as cur:
        cur.executemany(_UPSERT_SQL, rows)
    conn.commit()
    return n


# ── station data (replaces the manually exported stops/pathways/levels files)
_STATION_SQL = {
    "stops": "SELECT stop_id, stop_code, stop_name, stop_lat, stop_lon, location_type, "
             "parent_station, wheelchair_boarding, level_id, platform_code "
             "FROM core.stops WHERE feed_version = %s",
    "pathways": "SELECT pathway_id, from_stop_id, to_stop_id, pathway_mode, is_bidirectional, "
                "length, traversal_time, stair_count "
                "FROM core.pathways WHERE feed_version = %s",
    "levels": "SELECT level_id, level_index, level_name "
              "FROM core.levels WHERE feed_version = %s",
}


def snapshot_members(conn, snapshot_id: int) -> list[tuple[str, str]]:
    with conn.cursor() as cur:
        cur.execute(
            "SELECT source, feed_version FROM ops.network_member "
            "WHERE snapshot_id = %s ORDER BY source",
            (snapshot_id,),
        )
        rows = cur.fetchall()
    conn.commit()
    return [(r[0], r[1]) for r in rows]


def station_tables(conn, feed_version: str) -> dict:
    out = {}
    with conn.cursor() as cur:
        for name, sql in _STATION_SQL.items():
            cur.execute(sql, (feed_version,))
            out[name] = cur.fetchall()
    conn.commit()
    return out