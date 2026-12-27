"""Capture or compare ordered compact v2 options from the local Project T router."""
import argparse
import datetime as dt
import json
import os
from pathlib import Path
import sys
from urllib.request import Request, urlopen

UNION = (43.6453, -79.3806)
KIPLING = (43.6372, -79.5355)
TRIPS = {
    "union_scarborough_tc": (UNION, (43.7755, -79.2578)),
    "finch_kipling": ((43.7806, -79.4150), KIPLING),
    "danforth_kipling": ((43.6869, -79.3013), KIPLING),
    "markham_union": ((43.8561, -79.3370), UNION),
    "fusilier_union": ((43.7110, -79.2790), UNION),
    "short_walk": (UNION, (43.6470, -79.3790)),
}


def summarize(response):
    if response["recommended"] is None:
        raise ValueError("no recommendation for a known trip")
    options = [response["recommended"], *response["alternatives"]]
    result = []
    for option in options:
        if option.get("v") != 2:
            raise ValueError("enable ROUTER_COMPACT=1 on the router")
        journey = option["journey"]
        routes = [leg["route"] for leg in journey["legs"] if leg["k"] == "t"]
        if not isinstance(journey["arr"], int):
            raise ValueError("missing compact arrival time")
        result.append({"routes": routes, "arr": journey["arr"]})
    return result


def fetch(token, when, origin, dest):
    data = json.dumps({
        "depart_at": when,
        "origin": dict(zip(("lat", "lon"), origin)),
        "destination": dict(zip(("lat", "lon"), dest)),
    }).encode()
    req = Request("http://127.0.0.1:8081/plan", data=data,
                  headers={"Content-Type": "application/json", "X-Internal-Token": token})
    with urlopen(req, timeout=15) as response:
        return summarize(json.load(response))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--capture", type=Path, help="new baseline file")
    mode.add_argument("--compare", type=Path, help="read an existing baseline")
    parser.add_argument("--depart-at", help="ISO time with timezone, capture only")
    args = parser.parse_args()
    token = os.environ.get("INTERNAL_TOKEN")
    if not token:
        parser.error("set INTERNAL_TOKEN in the environment")
    if args.capture:
        when = args.depart_at or dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")
        if dt.datetime.fromisoformat(when.replace("Z", "+00:00")).tzinfo is None:
            parser.error("--depart-at needs a timezone")
        expected = None
    else:
        if args.depart_at:
            parser.error("--compare always reuses the captured departure")
        baseline = json.loads(args.compare.read_text())
        when, expected = baseline["depart_at"], baseline["trips"]
        if set(expected) != set(TRIPS):
            parser.error("baseline must include exactly the six known trips")
    actual = {}
    for name, (a, b) in TRIPS.items():
        actual[name] = fetch(token, when, a, b)
        print(name, actual[name])
        if expected is not None and actual[name] != expected[name]:
            print("  DIFFERENCE, previous options", expected[name])
    if args.capture:
        with args.capture.open("x") as f:
            json.dump({"depart_at": when, "trips": actual}, f, indent=2)
            f.write("\n")
    return int(expected is not None and actual != expected)


if __name__ == "__main__":
    sys.exit(main())
