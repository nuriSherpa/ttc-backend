#!/usr/bin/env python3
"""List matching datasets on ArcGIS Hub open data portals (via their /data.json catalogue).

  python scripts/discover_sources.py
  python scripts/discover_sources.py --portal halton=https://example.org --match "address|sidewalk"
"""
import argparse, json, re, ssl, urllib.request

PORTALS = {
    "peel": "https://opendata.peelregion.ca",
    "brampton": "https://geohub.brampton.ca",
    "mississauga": "https://data.mississauga.ca",
    "york": "https://insights-york.opendata.arcgis.com",
    "markham": "https://data-markham.opendata.arcgis.com",
    "oakville": "https://data.oakville.ca",
}


def ctx():
    try:
        import truststore
        return truststore.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    except ImportError:
        return ssl.create_default_context()


def fetch(url):
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0 (compatible; projectt-discovery/0.1)"})
    with urllib.request.urlopen(req, timeout=90, context=ctx()) as r:
        return json.load(r)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--portal", action="append", default=[], help="name=https://base-url (repeatable)")
    ap.add_argument("--match", default=r"address|civic|sidewalk|centreline|road|building|trail")
    a = ap.parse_args()
    portals = dict(PORTALS)
    portals.update(dict(p.split("=", 1) for p in a.portal))
    rx = re.compile(a.match, re.I)

    for name, base in portals.items():
        print(f"\n===== {name}  {base}")
        try:
            data = fetch(base.rstrip("/") + "/data.json")
        except Exception as e:
            print(f"  FAILED: {type(e).__name__}: {e}")
            continue
        items = data.get("dataset", [])
        hits = [d for d in items if rx.search(d.get("title", "") + " " + " ".join(d.get("keyword", []) or []))]
        print(f"  {len(items)} datasets, {len(hits)} match")
        for d in hits:
            print(f"  - {d.get('title')}")
            print(f"      modified: {d.get('modified')}   license: {d.get('license')}")
            print(f"      page: {d.get('landingPage')}")
            for x in d.get("distribution", []) or []:
                url = x.get("downloadURL") or x.get("accessURL")
                print(f"      {str(x.get('format') or x.get('mediaType')):<10} {url}")


if __name__ == "__main__":
    main()
