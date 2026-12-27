"""Run from Project_T on the Docker Compose host with Python 3.9+."""

import collections
import concurrent.futures
import csv
import datetime
import http.client
import json
import math
import os
from pathlib import Path
import random
import re
import shlex
import subprocess
import threading
import time

DC = ["docker", "compose"]
FIXED = [
    [43.6453, -79.3806, 43.7755, -79.2578],
    [43.7806, -79.4150, 43.6372, -79.5355],
    [43.6869, -79.3013, 43.6372, -79.5355],
    [43.8561, -79.3370, 43.6453, -79.3806],
    [43.7110, -79.2790, 43.6453, -79.3806],
    [43.6453, -79.3806, 43.6470, -79.3790],
]


def run(*cmd):
    print("+", shlex.join(cmd), flush=True)
    subprocess.run(cmd, check=True)


def capture(*cmd):
    return subprocess.check_output(cmd, text=True).strip()


def compose_files():
    # Respect the current Compose project, including stacked -f files.
    if os.getenv("COMPOSE_FILE"):
        return os.environ["COMPOSE_FILE"].split(
            os.getenv("COMPOSE_PATH_SEPARATOR", os.pathsep)
        )
    cid = capture(*DC, "ps", "-q", "router").splitlines()
    if cid:
        listed = capture(
            "docker",
            "inspect",
            "--format",
            '{{index .Config.Labels "com.docker.compose.project.config_files"}}',
            cid[0],
        )
        paths = [
            x
            for x in listed.split(",")
            if x and not Path(x).name.startswith("projectt-walk-run-")
        ]
        if paths and all(Path(f).is_file() for f in paths):
            return paths
    names = ["compose", "docker-compose"]
    base = next(
        (
            f"{n}.{ext}"
            for n in names
            for ext in ("yaml", "yml")
            if Path(f"{n}.{ext}").is_file()
        ),
        None,
    )
    if not base:
        raise SystemExit("Run from Project_T with your usual COMPOSE_FILE set.")
    override = next(
        (
            f"{n}.override.{ext}"
            for n in names
            for ext in ("yaml", "yml")
            if Path(f"{n}.override.{ext}").is_file()
        ),
        None,
    )
    return [base] + ([override] if override else [])


def wait_router(dc):
    for _ in range(150):
        probe = subprocess.run(
            dc
            + [
                "exec",
                "-T",
                "router",
                "curl",
                "-fsS",
                "--max-time",
                "3",
                "http://127.0.0.1:8081/health",
            ],
            capture_output=True,
            text=True,
        )
        if probe.returncode == 0:
            print("Router healthy", probe.stdout, flush=True)
            return
        time.sleep(2)
    raise SystemExit(
        "Router failed to become healthy. Check docker compose logs --tail 100 router."
    )


def stop_pairs(rng):
    path = Path(os.getenv("WALK_STOPS_CSV", "/tmp/stops.csv"))
    if not path.is_file():
        return []
    coords = []
    with path.open(encoding="utf-8-sig") as f:
        for r in csv.reader(f):
            for i in range(len(r) - 1):
                try:
                    a, b = map(float, r[i : i + 2])
                except ValueError:
                    continue
                if 42 < a < 45 and -81 < b < -77:
                    coords.append([a, b])
                    break
    if len(coords) < 2:
        return []
    pairs = []
    for _ in range(25000):
        a, b = rng.sample(coords, 2)
        pairs.append(a + b)
    return pairs


def cpu_usage(dc):
    """Router CPU counter, optional on hosts without cgroup v2."""
    proc = subprocess.run(
        dc + ["exec", "-T", "router", "cat", "/sys/fs/cgroup/cpu.stat"],
        capture_output=True,
        text=True,
    )
    match = re.search(r"^usage_usec (\d+)$", proc.stdout, re.M)
    return int(match.group(1)) if match else None


def bench(name, pairs, clients, seconds, depart, dc):
    # Include every completion. Keep no-recommendation latency separate.
    barrier = threading.Barrier(clients + 1)

    def worker(index):
        conn = http.client.HTTPConnection("127.0.0.1", 3000, timeout=15)
        rows = []
        barrier.wait()
        while time.monotonic() < end:
            a, b, c, d = pairs[index % len(pairs)]
            index += clients
            body = json.dumps(
                {
                    "origin": {"lat": a, "lon": b},
                    "destination": {"lat": c, "lon": d},
                    "depart_at": depart,
                }
            )
            t = time.monotonic()
            try:
                conn.request(
                    "POST", "/plan", body, {"Content-Type": "application/json"}
                )
                response = conn.getresponse()
                raw = response.read()
                if response.status != 200:
                    result = "http_" + str(response.status)
                else:
                    data = json.loads(raw)
                    if isinstance(data, dict) and isinstance(data.get("data"), dict):
                        data = data["data"]
                    if not isinstance(data, dict) or "recommended" not in data:
                        result = "unknown_schema"
                    elif data["recommended"]:
                        result = "recommended"
                    else:
                        result = "norec"
            except (OSError, http.client.HTTPException, ValueError) as exc:
                result = type(exc).__name__
                conn.close()
            rows.append((result, 1000 * (time.monotonic() - t)))
            if (
                result not in ("recommended", "norec")
                and len(rows) >= 3
                and all(x[0] == result for x in rows[-3:])
            ):
                break
        conn.close()
        return rows

    cpu0 = cpu_usage(dc)
    with concurrent.futures.ThreadPoolExecutor(max_workers=clients) as pool:
        futures = [pool.submit(worker, i) for i in range(clients)]
        start = time.monotonic()
        end = start + seconds
        barrier.wait()
        rows = [r for f in futures for r in f.result()]
    elapsed = time.monotonic() - start
    cpu1 = cpu_usage(dc)
    counts = collections.Counter(kind for kind, ms in rows)
    lat = sorted(ms for kind, ms in rows if kind == "recommended")

    def q(p):
        return round(lat[math.ceil(p * len(lat)) - 1], 1) if lat else None

    rec = len(lat)
    record = dict(
        mix=name,
        clients=clients,
        requests=len(rows),
        rps=round(len(rows) / elapsed, 1),
        rec_rps=round(rec / elapsed, 1),
        router_cpu_ms_per_request=round((cpu1 - cpu0) / 1000 / len(rows), 2)
        if rows and cpu0 is not None and cpu1 is not None and cpu1 >= cpu0
        else None,
        recommended=rec,
        norec=counts["norec"],
        err=len(rows) - rec - counts["norec"],
        p50_ms=q(0.5),
        p95_ms=q(0.95),
        p99_ms=q(0.99),
        all_p95_ms=round(
            sorted(ms for _, ms in rows)[math.ceil(0.95 * len(rows)) - 1], 1
        )
        if rows
        else None,
        outcomes=dict(counts),
    )
    print(json.dumps(record), flush=True)
    if rec + counts["norec"] == 0:
        raise SystemExit(
            "No recognized /plan responses. Check gateway port 3000 and the response schema."
        )
    return record


def main():
    seconds = int(os.getenv("WALK_TEST_SECONDS", "15"))
    if not 1 <= seconds <= 300:
        raise SystemExit("WALK_TEST_SECONDS must be 1..300")
    files = compose_files()
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    target = "/data/walkgraph/run-" + stamp
    folder = Path.home() / "projectt-walk-results" / stamp
    folder.mkdir(parents=True, exist_ok=False)
    overlay = folder / ("projectt-walk-run-" + stamp + ".json")
    mode = os.getenv("WALK_VIRTUAL", "infer")
    walker_env = {"WALK_VIRTUAL": mode, "CACHE_DIR": "/state/cache"}
    if os.getenv("WALK_PBF_IN_CONTAINER"):
        walker_env["PBF"] = os.environ["WALK_PBF_IN_CONTAINER"]
    overlay.write_text(
        json.dumps(
            {
                "services": {
                    "walker": {"environment": walker_env},
                    "router": {
                        "environment": {
                            "WALKGRAPH_DIR": target,
                            "WALK_PROFILE_MS": "",
                            "PLAN_TIMING": "1",
                        }
                    },
                }
            },
            indent=2,
        )
    )
    dc = DC.copy()
    for f in files + [str(overlay)]:
        dc.extend(["-f", f])
    base = json.loads(capture(*DC, "config", "--format", "json"))
    cfg = json.loads(capture(*dc, "config", "--format", "json"))
    if cfg.get("name") != base.get("name") or set(base["services"]) != set(
        cfg["services"]
    ):
        raise SystemExit(
            "Compose configuration mismatch. Set COMPOSE_FILE to the active project configuration."
        )
    print("Results:", folder, flush=True)
    print("Compose command for this graph:", shlex.join(dc), flush=True)
    (folder / "compose-command.txt").write_text(shlex.join(dc) + "\n")
    run(*dc, "build", "walker", "router")
    job = dc + [
        "run",
        "--rm",
        "--no-deps",
        "-T",
        "--entrypoint",
        "python3",
        "walker",
        "-u",
        "/app/scripts/export_walk_v32.py",
        target,
        "--benchmark",
    ]
    if os.getenv("WALK_STOPS_IN_CONTAINER"):
        job.extend(["--stops", os.environ["WALK_STOPS_IN_CONTAINER"]])
    start = time.monotonic()
    run(*job)
    print("Export wall seconds:", round(time.monotonic() - start, 1), flush=True)
    # Confirm the router can read the newly built files before replacing containers.
    manifest = capture(
        *dc,
        "run",
        "--rm",
        "--no-deps",
        "-T",
        "--entrypoint",
        "cat",
        "router",
        target + "/walk-v32.json",
    )
    graph = json.loads(manifest)
    if graph["version"] != 33 or not graph["query_edges"]:
        raise SystemExit("Invalid graph manifest")
    (folder / "graph.json").write_text(manifest)
    run(*dc, "up", "-d", "--no-deps", "--force-recreate", "walker", "router")
    wait_router(dc)
    run(*dc, "ps", "walker", "router")
    boot = capture(*dc, "logs", "--no-color", "--tail", "2000", "router")
    lines = [
        line
        for line in boot.splitlines()
        if any(
            field in line
            for field in (
                "loaded precomputed footpaths",
                "loading OSM walk graph",
                "OSM walk graph loaded",
                "WALK_BOUNDS",
                "WALK_ACCESS",
                "router ready",
            )
        )
    ]
    (folder / "startup.log").write_text("\n".join(lines) + "\n")
    print("\n".join(lines), flush=True)
    print(
        "This measures the active database snapshot. Check the footpath count before comparing transfer coverage.",
        flush=True,
    )
    if capture(*dc, "exec", "-T", "router", "printenv", "WALKGRAPH_DIR") != target:
        raise SystemExit("Router graph path mismatch")
    samples = json.loads(
        capture(*dc, "exec", "-T", "router", "cat", target + "/walk-samples.json")
    )
    rng = random.Random(32)
    random_gta = [
        [
            rng.uniform(43.58, 43.90),
            rng.uniform(-79.65, -79.12),
            rng.uniform(43.58, 43.90),
            rng.uniform(-79.65, -79.12),
        ]
        for _ in range(25000)
    ]
    mixes = [
        ("fixed", FIXED, [1, 4, 8, 16]),
        ("stops", stop_pairs(rng), [1, 4, 8, 16]),
        ("random", random_gta, [1, 4]),
        ("on_path", samples, [1, 4, 8, 16]),
    ]
    depart = datetime.datetime.now().astimezone().replace(microsecond=0).isoformat()
    print(
        "Gateway http://127.0.0.1:3000/plan",
        depart,
        seconds,
        "seconds per level. p50/p95/p99 cover recommendations only.",
        flush=True,
    )
    try:
        with (folder / "load.jsonl").open("w") as log:
            for name, pairs, levels in mixes:
                if not pairs:
                    print(
                        "Skipped", name, "because no inputs were available", flush=True
                    )
                    continue
                for level, n in enumerate(levels):
                    batch = pairs[level :: len(levels)] if len(pairs) >= 4000 else pairs
                    row = bench(name, batch, n, seconds, depart, dc)
                    log.write(json.dumps(row) + "\n")
                    log.flush()
    finally:
        logs = capture(*dc, "logs", "--no-color", "--tail", "100000", "router")
        traces = [
            s
            for s in logs.splitlines()
            if re.search(
                "loaded precomputed footpaths|loading OSM walk graph|WALK_BOUNDS|OSM walk graph loaded|router ready|LATENCY|SLOW_PLAN|PLAN_TIMING|window_s=",
                s,
            )
        ]
        (folder / "timing.log").write_text("\n".join(traces) + "\n")
        print("\n".join(traces[-5:]))
        print("Results:", folder, flush=True)


if __name__ == "__main__":
    main()
