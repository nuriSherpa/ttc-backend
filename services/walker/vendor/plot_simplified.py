#!/usr/bin/env python3
"""
Plots simplified shapes, stations, and intelligently detects transfer stops.

UPDATED: 
- Identifies Platforms (Eastbound/Westbound) and Generic Stations as "Hubs".
- Clusters Hubs together (Generic + Platforms).
- Links all Bus Bays to ALL Hubs in the cluster.
- Prevents Platforms from linking to each other.
"""

import argparse
import json
import os
import webbrowser
import math
import itertools
from collections import defaultdict
import pandas as pd
import numpy as np
from scipy.spatial import cKDTree
from shapely.geometry import LineString, Point


def load_routes(path):
    df = pd.read_csv(path, dtype=str).fillna("")
    out = {}
    for _, r in df.iterrows():
        rid = r["route_id"]
        sn = r.get("route_short_name", "").strip()
        ln = r.get("route_long_name", "").strip()
        display = sn if sn else (ln if ln else rid)
        color = r.get("route_color", "")
        if not color:
            rt = r.get("route_type", "3")
            color = {"1": "D5C82B", "0": "FF8000", "3": "ED1C24"}.get(rt, "888888")
        if not color.startswith("#"):
            color = "#" + color
        out[rid] = {
            "short_name": display,
            "long_name": ln if ln != display else "",
            "color": color,
        }
    return out


def load_trips(path):
    df = pd.read_csv(path, dtype=str).dropna(subset=["shape_id"]).fillna("")
    return dict(zip(df["shape_id"], df["route_id"]))


def load_shapes(path):
    if not os.path.exists(path):
        return {}
    df = pd.read_csv(path, dtype=str).fillna("")
    for c in ("shape_pt_lat", "shape_pt_lon", "shape_pt_sequence"):
        df[c] = pd.to_numeric(df[c], errors="coerce")
    df = df.dropna(subset=["shape_pt_lat", "shape_pt_lon", "shape_pt_sequence"])
    df["shape_pt_sequence"] = df["shape_pt_sequence"].astype(int)
    df = df.sort_values(["shape_id", "shape_pt_sequence"])
    out = {}
    for sid, grp in df.groupby("shape_id", sort=False):
        out[sid] = list(zip(grp["shape_pt_lon"].astype(float),
                            grp["shape_pt_lat"].astype(float)))
    return out


def load_stops(path):
    df = pd.read_csv(path, dtype=str).dropna(subset=["stop_lat", "stop_lon"]).fillna("")
    df["stop_lat"] = pd.to_numeric(df["stop_lat"], errors="coerce")
    df["stop_lon"] = pd.to_numeric(df["stop_lon"], errors="coerce")
    df = df.dropna(subset=["stop_lat", "stop_lon"])
    out = {}
    for _, r in df.iterrows():
        out[r["stop_id"]] = {
            "stop_id": r["stop_id"],
            "stop_name": r.get("stop_name", ""),
            "lat": float(r["stop_lat"]),
            "lon": float(r["stop_lon"]),
            "is_station": str(r.get("location_type", "0")).strip() == "1",
        }
    return out


def get_bearing(line, pt):
    d = line.project(pt)
    p1 = line.interpolate(max(0, d - 10))
    p2 = line.interpolate(min(line.length, d + 10))
    if p1.distance(p2) < 1e-7:
        return 0
    return math.atan2(p2.y - p1.y, p2.x - p1.x)


def find_transfer_stops(gtfs, simp_shapes, shape_to_route, routes, stops):
    print("Finding smart transfer stops...")

    trips_path = os.path.join(gtfs, "trips.txt")
    st_path = os.path.join(gtfs, "stop_times.txt")
    if not os.path.exists(trips_path) or not os.path.exists(st_path):
        print("  Missing trips.txt or stop_times.txt - cannot find transfers.")
        return {}, {}

    trips_df = pd.read_csv(trips_path, dtype=str)
    trip_to_route = dict(zip(trips_df["trip_id"], trips_df["route_id"]))

    st_df = pd.read_csv(st_path, dtype=str)
    route_to_stops = defaultdict(set)
    stop_to_routes = defaultdict(set)
    for tid, sid in zip(st_df["trip_id"], st_df["stop_id"]):
        rid = trip_to_route.get(tid)
        if rid in routes:
            route_to_stops[rid].add(sid)
            stop_to_routes[sid].add(rid)

    transfer_data = defaultdict(set)
    transfer_pairs = defaultdict(set)

    # --- 1. LINK SUBWAY / LRT HUBS (250m Radius with Clustering) ---
    print("  Linking subway/station hubs to nearby stops (250m)...")
    
    hub_stops = set()
    for sid, s in stops.items():
        name_lower = s["stop_name"].lower()
        # Identify all hubs: Generic stations, Eastbound platforms, Westbound platforms, etc.
        if s["is_station"] or "platform" in name_lower or "bound" in name_lower:
            # Exclude bus bays from hubs, they should be treated as regular stops to link TO the hubs
            if "bus bay" not in name_lower and "temporary" not in name_lower:
                hub_stops.add(sid)

    if hub_stops:
        stop_list = list(stops.values())
        ids = [s["stop_id"] for s in stop_list]
        sid_to_idx = {sid: i for i, sid in enumerate(ids)}
        lats = np.radians([s["lat"] for s in stop_list])
        lons = np.radians([s["lon"] for s in stop_list])
        
        x = np.cos(lats) * np.cos(lons)
        y = np.cos(lats) * np.sin(lons)
        z = np.sin(lats)
        tree = cKDTree(np.column_stack([x, y, z]))

        # 1a. Cluster hubs that are within 250m of each other
        hubs_valid = [sid for sid in hub_stops if sid in stops]
        clusters = []
        if hubs_valid:
            h_indices = [sid_to_idx[sid] for sid in hubs_valid]
            h_xyz = np.column_stack([x[h_indices], y[h_indices], z[h_indices]])
            h_tree = cKDTree(h_xyz)

            visited = set()
            for i in range(len(hubs_valid)):
                if i in visited: continue
                cluster = set()
                queue = [i]
                visited.add(i)
                while queue:
                    curr = queue.pop(0)
                    cluster.add(hubs_valid[curr])
                    neighbors = h_tree.query_ball_point(h_xyz[curr], r=250 / 6371000.0)
                    for n in neighbors:
                        if n not in visited:
                            visited.add(n)
                            queue.append(n)
                clusters.append(cluster)

        # 1b. Link all non-hub stops (Bus Bays) to ALL hubs in the cluster
        hub_links = 0
        for cluster in clusters:
            cluster_indices = [sid_to_idx[sid] for sid in cluster]
            for hub_idx in cluster_indices:
                neighbors = tree.query_ball_point([x[hub_idx], y[hub_idx], z[hub_idx]], r=250 / 6371000.0)
                for n_idx in neighbors:
                    n_sid = ids[n_idx]
                    
                    # Do not link hubs to each other (keeps East and West separate)
                    if n_sid in hub_stops:
                        continue
                        
                    for h_sid in cluster:
                        transfer_pairs[n_sid].add(h_sid)
                        transfer_pairs[h_sid].add(n_sid)
                        transfer_data[h_sid].update(stop_to_routes.get(n_sid, set()))
                        transfer_data[n_sid].update(stop_to_routes.get(h_sid, set()))
                        hub_links += 1
        print(f"    -> Added {hub_links} hub-to-stop links.")

    # --- 2. LINK CROSSING BUS ROUTES (Intersection logic) ---
    print("  Linking intersecting bus routes...")
    route_to_geoms = defaultdict(list)
    for sid, pts in simp_shapes.items():
        rid = shape_to_route.get(sid)
        if rid in routes and len(pts) >= 2:
            route_to_geoms[rid].append(LineString(pts))

    valid_rids = [r for r in route_to_geoms if len(route_to_geoms[r]) > 0]

    MAX_STOP_DIST_TO_INTERSECTION = 0.0015 

    for r1, r2 in itertools.combinations(valid_rids, 2):
        for geom1 in route_to_geoms[r1]:
            for geom2 in route_to_geoms[r2]:
                if not geom1.intersects(geom2):
                    continue
                
                inter = geom1.intersection(geom2)
                if inter.is_empty:
                    continue

                pts = []
                if inter.geom_type == "Point":
                    pts.append(inter)
                elif inter.geom_type == "MultiPoint":
                    pts.extend(inter.geoms)
                elif inter.geom_type in ("LineString", "MultiLineString"):
                    pts.append(inter.centroid)

                for pt in pts:
                    a1 = get_bearing(geom1, pt)
                    a2 = get_bearing(geom2, pt)
                    if abs(a1 - a2) % math.pi < math.radians(20):
                        continue

                    stops1_near = []
                    for sid in route_to_stops.get(r1, []):
                        if sid in stops:
                            s = stops[sid]
                            d = math.hypot(s["lon"] - pt.x, s["lat"] - pt.y)
                            if d <= MAX_STOP_DIST_TO_INTERSECTION:
                                stops1_near.append(sid)

                    stops2_near = []
                    for sid in route_to_stops.get(r2, []):
                        if sid in stops:
                            s = stops[sid]
                            d = math.hypot(s["lon"] - pt.x, s["lat"] - pt.y)
                            if d <= MAX_STOP_DIST_TO_INTERSECTION:
                                stops2_near.append(sid)

                    if not stops1_near or not stops2_near:
                        continue

                    for s1 in stops1_near:
                        for s2 in stops2_near:
                            if s1 != s2:
                                transfer_pairs[s1].add(s2)
                                transfer_pairs[s2].add(s1)
                                transfer_data[s1].update((r1, r2))
                                transfer_data[s2].update((r1, r2))

    n_pairs = sum(len(v) for v in transfer_pairs.values()) // 2
    print(f"  Found {len(transfer_data)} smart transfer stops "
          f"({n_pairs} transfer pairs)!")
    return transfer_data, transfer_pairs


def export_transfers_to_csv(transfer_data, transfer_pairs, stops_dict, routes,
                            out_path="transfer_points.csv"):
    rows = []
    for sid, rids in transfer_data.items():
        s = stops_dict[sid]
        paired_ids = sorted(transfer_pairs.get(sid, ()))
        paired_names = [stops_dict[p]["stop_name"] for p in paired_ids if p in stops_dict]
        rows.append({
            "stop_id": sid,
            "stop_name": s["stop_name"],
            "lat": s["lat"],
            "lon": s["lon"],
            "transfer_routes": ", ".join(sorted(routes[r]["short_name"] for r in rids)),
            "transfer_to_stop_ids": "|".join(paired_ids),
            "transfer_to_stop_names": "|".join(paired_names),
        })
    pd.DataFrame(rows).to_csv(out_path, index=False)
    print(f"Saved {len(rows)} transfer points to {out_path}")


def build_geojson(simp_shapes, stops_dict, shape_to_route, routes, transfer_data):
    features = []

    for sid, pts in simp_shapes.items():
        if len(pts) < 2:
            continue
        rid = shape_to_route.get(sid, "")
        if rid not in routes:
            continue
        meta = routes[rid]
        features.append({
            "type": "Feature",
            "properties": {
                "kind": "simplified",
                "shape_id": sid,
                "route_id": rid,
                "route_short_name": meta["short_name"],
                "route_long_name": meta["long_name"],
                "color": meta["color"],
                "points": len(pts),
            },
            "geometry": {"type": "LineString", "coordinates": pts},
        })

    for sid, s in stops_dict.items():
        if s["is_station"]:
            kind = "station"
        elif sid in transfer_data:
            kind = "transfer"
        else:
            kind = "stop"

        features.append({
            "type": "Feature",
            "properties": {
                "kind": kind,
                "stop_id": sid,
                "stop_name": s["stop_name"],
                "transfer_routes": ", ".join(sorted(
                    routes[r]["short_name"] for r in transfer_data.get(sid, [])
                )),
            },
            "geometry": {"type": "Point", "coordinates": [s["lon"], s["lat"]]},
        })

    return {"type": "FeatureCollection", "features": features}


HTML_TEMPLATE = r"""<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8" />
<title>Smart Transfers & Stations</title>
<link rel="stylesheet" href="https://unpkg.com/leaflet@1.9.4/dist/leaflet.css" />
<style>
  html, body { margin: 0; height: 100%; background: #f4f4f4; font-family: monospace; }
  #map { height: 100%; background: #fff; }
  #sidebar {
    position: absolute; top: 0; left: 0; width: 260px; height: 100%;
    background: white; box-shadow: 2px 0 5px rgba(0,0,0,.1); z-index: 1000;
    display: flex; flex-direction: column;
  }
  #sidebar-header { padding: 10px; border-bottom: 1px solid #ccc; }
  #route-list { flex: 1; overflow-y: auto; padding: 5px; }
  .route-item {
    display: flex; align-items: center; padding: 4px 6px; cursor: pointer;
    border-radius: 3px; margin-bottom: 2px; user-select: none;
  }
  .route-item:hover { background: #eee; }
  .route-item.active { background: #e0f7fa; font-weight: bold; }
  .legend-swatch { width: 14px; height: 14px; border-radius: 2px; margin-right: 8px; flex-shrink: 0; }
  .route-name { flex: 1; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  input[type="checkbox"] { margin-right: 8px; }
  .leaflet-tooltip {
    background: rgba(255, 255, 255, 0.95);
    border: 1px solid #ccc;
    box-shadow: 0 1px 4px rgba(0,0,0,0.2);
    font-family: monospace;
    font-size: 13px;
    padding: 6px 10px;
    border-radius: 4px;
  }
  .leaflet-tooltip::before { display: none; }
</style>
</head>
<body>

<div id="sidebar">
  <div id="sidebar-header">
    <b>Routes</b>
    <div style="font-size: 11px; color: #666; margin-top: 4px;">
      Hover for name. Click to highlight.<br/>
      Uncheck to hide.
    </div>
    <hr style="margin: 8px 0; border: 0; border-top: 1px solid #eee;"/>
    <div style="font-size: 11px; color: #555; margin-bottom: 8px; line-height: 1.4;">
      <b style="color:#ff7800;">Click any stop</b> to highlight every stop
      it can transfer to (green dots + dashed blue lines).
    </div>
    <label style="cursor: pointer; font-weight: bold; margin-bottom: 4px; display: block;">
      <input type="checkbox" id="only_transfers" />
      Show Only Transfer Stops
    </label>
    <label style="cursor: pointer; font-weight: bold; display: block;">
      <input type="checkbox" id="show_stations" checked />
      Show Stations
    </label>
  </div>
  <div id="route-list"></div>
</div>

<div id="map"></div>

<script src="https://unpkg.com/leaflet@1.9.4/dist/leaflet.js"></script>
<script>
const DATA = __GEOJSON__;
const RELATIONS = __RELATIONS__;

const map = L.map('map', { zoomControl: false }).setView([43.6532, -79.3832], 11);
L.control.zoom({ position: 'bottomright' }).addTo(map);

const canvas = L.canvas({ padding: 0.5 });
const routeLayers = {};
const routeMeta = {};
const stopLayers = {
  normal: L.layerGroup().addTo(map),
  transfer: L.layerGroup().addTo(map),
  station: L.layerGroup().addTo(map),
};
const markerMap = {};
const transferHighlight = L.layerGroup().addTo(map);
let activeRoute = null;

let bounds = null;
function expandBounds(lat, lon) {
  if (!bounds) bounds = L.latLngBounds([lat, lon], [lat, lon]);
  else bounds.extend([lat, lon]);
}

for (const feat of DATA.features) {
  const p = feat.properties;
  const geom = feat.geometry;

  if (p.kind === 'simplified') {
    if (!routeLayers[p.route_id]) {
      routeLayers[p.route_id] = L.layerGroup().addTo(map);
      routeMeta[p.route_id] = { name: p.route_short_name, color: p.color, elements: [] };
    }
    let tooltipHtml = `<b>Route ${p.route_short_name}</b>`;
    if (p.route_long_name && p.route_long_name !== p.route_short_name) {
      tooltipHtml += `<br/>${p.route_long_name}`;
    }
    const layer = L.geoJSON(feat, {
      renderer: canvas,
      style: { color: p.color, weight: 3, opacity: 0.8 },
      onEachFeature: (f, lyr) => {
        lyr.bindTooltip(tooltipHtml, { sticky: true });
        lyr.on('mouseover', function () {
          if (activeRoute !== p.route_id) this.setStyle({ weight: 5, opacity: 1.0 });
        });
        lyr.on('mouseout', function () {
          if (activeRoute !== p.route_id) this.setStyle({ weight: 3, opacity: 0.8 });
        });
        lyr.on('click', (e) => {
          L.DomEvent.stopPropagation(e);
          highlightRoute(p.route_id);
        });
      },
    }).addTo(routeLayers[p.route_id]);
    routeMeta[p.route_id].elements.push(layer);
    for (const [lon, lat] of geom.coordinates) expandBounds(lat, lon);

  } else if (p.kind === 'stop' || p.kind === 'transfer' || p.kind === 'station') {
    let radius = 2.5, color = '#333', fillColor = '#fff', weight = 1;
    let layerGroup = stopLayers.normal;

    if (p.kind === 'station') {
      radius = 8; color = '#000'; fillColor = '#ffcc00'; weight = 2.5;
      layerGroup = stopLayers.station;
    } else if (p.kind === 'transfer') {
      radius = 6; color = '#000'; fillColor = '#ff7800'; weight = 2;
      layerGroup = stopLayers.transfer;
    }

    let popupHtml = '<b>' + p.stop_name + '</b><br/>ID: ' + p.stop_id;
    if (p.kind === 'transfer') {
      popupHtml += '<br/><b style="color:#ff7800;">Transfer to: ' + p.transfer_routes + '</b>';
    } else if (p.kind === 'station') {
      popupHtml += '<br/><b style="color:#d4ac0d;">Transit Station (Transfer to: ' + p.transfer_routes + ')</b>';
    }

    const lat = geom.coordinates[1];
    const lon = geom.coordinates[0];
    const marker = L.circleMarker([lat, lon], {
      renderer: canvas, radius: radius, color: color,
      fillColor: fillColor, fillOpacity: 1, weight: weight,
    }).bindPopup(popupHtml).addTo(layerGroup);

    markerMap[p.stop_id] = {
      marker: marker,
      layerGroup: layerGroup,
      origStyle: { radius: radius, color: color, fillColor: fillColor, weight: weight },
      latlng: [lat, lon],
    };

    marker.on('click', (e) => {
      L.DomEvent.stopPropagation(e);
      showTransfers(p.stop_id);
    });

    expandBounds(lat, lon);
  }
}

if (bounds) map.fitBounds(bounds, { padding: [20, 20] });

function showTransfers(stopId) {
  transferHighlight.clearLayers();

  for (const id in markerMap) {
    markerMap[id].marker.setStyle(markerMap[id].origStyle);
  }

  const clicked = markerMap[stopId];
  if (!clicked) return;

  clicked.marker.setStyle({ fillColor: '#007bff', radius: 9, weight: 3 });
  clicked.marker.bringToFront();

  const pairs = RELATIONS[stopId] || [];
  if (pairs.length === 0) return;

  const clickLatLng = clicked.marker.getLatLng();

  for (const pid of pairs) {
    const pm = markerMap[pid];
    if (!pm) continue;

    if (map.hasLayer(pm.layerGroup)) {
      pm.marker.setStyle({ fillColor: '#28a745', radius: 7, weight: 2.5 });
      pm.marker.bringToFront();
    } else {
      L.circleMarker(pm.latlng, {
        radius: 7, color: '#000', fillColor: '#28a745',
        fillOpacity: 1, weight: 2.5,
      }).addTo(transferHighlight);
    }

    L.polyline([clickLatLng, pm.latlng], {
      color: '#007bff', weight: 2, dashArray: '5, 5', opacity: 0.85,
    }).addTo(transferHighlight);
  }
}

document.getElementById('only_transfers').onchange = (e) => {
  if (e.target.checked) map.removeLayer(stopLayers.normal);
  else map.addLayer(stopLayers.normal);
};
document.getElementById('show_stations').onchange = (e) => {
  if (e.target.checked) map.addLayer(stopLayers.station);
  else map.removeLayer(stopLayers.station);
};

const listEl = document.getElementById('route-list');
const routeIds = Object.keys(routeMeta).sort((a, b) => {
  const ai = parseInt(a, 10), bi = parseInt(b, 10);
  if (!isNaN(ai) && !isNaN(bi) && ai !== bi) return ai - bi;
  return a.localeCompare(b);
});

for (const rid of routeIds) {
  const meta = routeMeta[rid];
  const row = document.createElement('div');
  row.className = 'route-item';
  row.dataset.rid = rid;

  const cb = document.createElement('input');
  cb.type = 'checkbox';
  cb.checked = true;
  cb.onchange = (e) => {
    e.stopPropagation();
    if (cb.checked) map.addLayer(routeLayers[rid]);
    else {
      map.removeLayer(routeLayers[rid]);
      if (activeRoute === rid) highlightRoute(null);
    }
  };

  const swatch = document.createElement('div');
  swatch.className = 'legend-swatch';
  swatch.style.background = meta.color;

  const name = document.createElement('div');
  name.className = 'route-name';
  name.textContent = meta.name;

  row.appendChild(cb); row.appendChild(swatch); row.appendChild(name);
  row.onclick = () => {
    if (!cb.checked) { cb.checked = true; map.addLayer(routeLayers[rid]); }
    highlightRoute(rid);
  };
  listEl.appendChild(row);
}

function highlightRoute(rid) {
  if (activeRoute && routeMeta[activeRoute]) {
    for (const lyr of routeMeta[activeRoute].elements) lyr.setStyle({ weight: 3, opacity: 0.8 });
    const prevRow = document.querySelector(`.route-item[data-rid="${activeRoute}"]`);
    if (prevRow) prevRow.classList.remove('active');
  }
  activeRoute = rid;

  if (rid) {
    for (const [otherId, meta] of Object.entries(routeMeta)) {
      for (const lyr of meta.elements) {
        if (otherId === rid) { lyr.setStyle({ weight: 5, opacity: 1.0 }); lyr.bringToFront(); }
        else lyr.setStyle({ weight: 2, opacity: 0.15 });
      }
    }
    const row = document.querySelector(`.route-item[data-rid="${rid}"]`);
    if (row) row.classList.add('active');
  } else {
    for (const meta of Object.values(routeMeta)) {
      for (const lyr of meta.elements) lyr.setStyle({ weight: 3, opacity: 0.8 });
    }
  }
}

map.on('click', () => {
  highlightRoute(null);
  transferHighlight.clearLayers();
  for (const id in markerMap) {
    markerMap[id].marker.setStyle(markerMap[id].origStyle);
  }
});
</script>
</body>
</html>
"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--gtfs", default=".")
    ap.add_argument("--simplified", default="shapes.txt")
    ap.add_argument("--out", default="plot_simplified.html")
    ap.add_argument("--no-open", action="store_true")
    args = ap.parse_args()

    print("Loading data...")
    simp_shapes = load_shapes(args.simplified)
    stops_dict = load_stops(os.path.join(args.gtfs, "stops.txt"))
    routes = load_routes(os.path.join(args.gtfs, "routes.txt"))
    shape_to_route = load_trips(os.path.join(args.gtfs, "trips.txt"))

    transfer_data, transfer_pairs = find_transfer_stops(
        args.gtfs, simp_shapes, shape_to_route, routes, stops_dict
    )

    export_transfers_to_csv(
        transfer_data, transfer_pairs, stops_dict, routes, "transfer_points.csv"
    )

    fc = build_geojson(simp_shapes, stops_dict, shape_to_route, routes, transfer_data)
    pairs_json = {k: sorted(v) for k, v in transfer_pairs.items()}

    html = HTML_TEMPLATE.replace("__GEOJSON__", json.dumps(fc, separators=(",", ":")))
    html = html.replace("__RELATIONS__", json.dumps(pairs_json, separators=(",", ":")))

    with open(args.out, "w", encoding="utf-8") as f:
        f.write(html)

    print(f"Wrote {args.out} ({os.path.getsize(args.out) / 1e6:.1f} MB)")

    if not args.no_open:
        try:
            webbrowser.open(f"file://{os.path.abspath(args.out)}")
        except Exception:
            pass


if __name__ == "__main__":
    main()