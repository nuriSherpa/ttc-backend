//! Compact response format (format version 2). Off unless ROUTER_COMPACT=1.
//!
//! The client rebuilds everything static from its own copy of the timetable:
//! stop names/coordinates (stop_id), route colours/names (route_id), transit
//! shapes and intermediate stops (pattern_id + seq), wait legs (gaps between
//! legs). The router only sends what it computed: times, ids, walk paths.

use serde_json::{json, Map, Value};
use std::sync::OnceLock;

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("ROUTER_COMPACT").as_deref(),
            Ok("1") | Ok("true")
        )
    })
}

/// `full`: recommended option (keeps per-stop time offsets and reasons).
pub fn option(v: Value, full: bool) -> Value {
    let Some(j) = v.get("journey") else { return v };
    let mut out = Map::new();
    out.insert("v".into(), json!(2));
    out.insert("journey".into(), journey(j, full));
    if let Some(s) = v.get("score") {
        out.insert("score".into(), s.clone());
    }
    if full {
        if let Some(Value::Array(rs)) = v.get("reasons") {
            let r: Vec<Value> = rs
                .iter()
                .map(|r| {
                    json!({
                        "d": r.get("dimension"),
                        "s": r.get("score").and_then(Value::as_f64).map(|x| (x * 10.0).round() / 10.0),
                        "r": r.get("reason"),
                    })
                })
                .collect();
            out.insert("reasons".into(), Value::Array(r));
        }
    }
    Value::Object(out)
}

fn secs(v: Option<&Value>) -> Option<i64> {
    let s = v?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp())
}

fn journey(j: &Value, full: bool) -> Value {
    let mut alerts: Vec<String> = Vec::new();
    let mut legs: Vec<Value> = Vec::new();
    let (mut acc_bad, mut acc_unknown, mut acc_legs) = (false, false, 0u32);

    if let Some(Value::Array(src)) = j.get("legs") {
        for leg in src {
            match leg.get("kind").and_then(Value::as_str) {
                // The client sees waits as the gap between two legs.
                Some("wait") | None => {}
                Some("walk") => legs.push(walk(leg)),
                Some("transit") => {
                    for p in [
                        "/from_stop/wheelchair_boarding",
                        "/to_stop/wheelchair_boarding",
                        "/wheelchair",
                    ] {
                        match leg.pointer(p).and_then(Value::as_i64) {
                            Some(1) => {}
                            Some(2) => acc_bad = true,
                            _ => acc_unknown = true,
                        }
                    }
                    acc_legs += 1;
                    legs.push(transit(leg, full, &mut alerts));
                }
                _ => legs.push(leg.clone()),
            }
        }
    }

    drop_inferable_walk_ends(&mut legs);
    let mut o = Map::new();
    o.insert("dep".into(), json!(secs(j.get("depart_at"))));
    o.insert("arr".into(), json!(secs(j.get("arrive_at"))));
    o.insert("sec".into(), j.get("total_seconds").cloned().unwrap_or(Value::Null));
    o.insert("walk_m".into(), json!(j.get("total_walk_m").and_then(Value::as_f64).map(|x| x.round())));
    o.insert("walk_s".into(), j.get("total_walk_seconds").cloned().unwrap_or(Value::Null));
    o.insert("ride_s".into(), j.get("total_transit_seconds").cloned().unwrap_or(Value::Null));
    o.insert("wait_s".into(), j.get("total_wait_seconds").cloned().unwrap_or(Value::Null));
    o.insert("xfers".into(), j.get("real_transfers").cloned().unwrap_or(Value::Null));
    if let Some(l) = j.get("lead_s") {
        o.insert("lead_s".into(), l.clone());
    }
    if let Some(w) = j.get("warnings") {
        o.insert("warnings".into(), w.clone());
    }
    if !alerts.is_empty() {
        o.insert("alerts".into(), json!(alerts));
    }
    if acc_legs > 0 {
        if acc_bad {
            o.insert("acc".into(), json!(2));
        } else if !acc_unknown {
            o.insert("acc".into(), json!(1));
        }
    }
    o.insert("legs".into(), Value::Array(legs));
    Value::Object(o)
}

fn endpoint(l: Option<&Value>) -> Value {
    let Some(l) = l else { return Value::Null };
    if let Some(id) = l.get("stop_id").and_then(Value::as_str) {
        return json!(id);
    }
    let q = |k: &str| l.get(k).and_then(Value::as_f64).map(|x| (x * 1e5).round() / 1e5);
    json!([q("lat"), q("lon")])
}

fn point(l: Option<&Value>) -> Option<(f64, f64)> {
    let l = l?;
    Some((l.get("lat")?.as_f64()?, l.get("lon")?.as_f64()?))
}

fn walk(leg: &Value) -> Value {
    if matches!(leg.get("walk_kind").and_then(Value::as_str),Some("origin" | "destination")) {
        let n = leg.get("shape").and_then(Value::as_array).map_or(0,Vec::len);
        tracing::info!(points=n, metres=?leg.get("distance_m"),
            side=?leg.get("walk_kind"), "WALK_ENDPOINT compact");
    }

    let kind = leg.get("walk_kind").and_then(Value::as_str).unwrap_or("");
    let mut o = Map::new();
    o.insert("k".into(), json!("w"));
    o.insert("wk".into(), json!(kind));
    o.insert("from".into(), endpoint(leg.get("from")));
    o.insert("to".into(), endpoint(leg.get("to")));
    o.insert("dep".into(), json!(secs(leg.get("depart_at"))));
    o.insert("arr".into(), json!(secs(leg.get("arrive_at"))));
    o.insert("m".into(), json!(leg.get("distance_m").and_then(Value::as_f64).map(|x| x.round())));

    if let Some(Value::Array(sh)) = leg.get("shape") {
        let mut pts: Vec<[f64; 2]> = sh
            .iter()
            .filter_map(|p| Some([p.get(0)?.as_f64()?, p.get(1)?.as_f64()?]))
            .collect();
        // Some walks arrive reversed (destination walks): orient from -> to.
        if let (Some(f), Some(t), Some(first), Some(last)) = (
            point(leg.get("from")),
            point(leg.get("to")),
            pts.first().copied(),
            pts.last().copied(),
        ) {
            let d = |a: (f64, f64), b: [f64; 2]| (a.0 - b[0]).powi(2) + (a.1 - b[1]).powi(2);
            if d(t, first) + d(f, last) < d(f, first) + d(t, last) {
                pts.reverse();
            }
        }
        pts.dedup_by(|a, b| {
            (a[0] * 1e5).round() == (b[0] * 1e5).round() && (a[1] * 1e5).round() == (b[1] * 1e5).round()
        });
        if pts.len() >= 2 {
            o.insert("poly".into(), json!(encode(&pts)));
        }
    }
    if !o.contains_key("poly") { o.insert("geometry_missing".into(), json!(true)); }
    for k in ["flags", "unreliable_pct"] {
        if let Some(v) = leg.get(k) {
            o.insert(k.into(), v.clone());
        }
    }
    Value::Object(o)
}

fn transit(leg: &Value, full: bool, alerts: &mut Vec<String>) -> Value {
    let route_id = leg.pointer("/route/route_id").and_then(Value::as_str).unwrap_or("");
    let mut o = Map::new();
    o.insert("k".into(), json!("t"));
    o.insert("route".into(), json!(route_id));
    o.insert("pat".into(), leg.get("pattern_id").cloned().unwrap_or(Value::Null));
    o.insert("trip".into(), leg.get("trip_id").cloned().unwrap_or(Value::Null));
    o.insert("hs".into(), leg.get("headsign").cloned().unwrap_or(Value::Null));
    o.insert("from".into(), leg.pointer("/from_stop/stop_id").cloned().unwrap_or(Value::Null));
    o.insert("to".into(), leg.pointer("/to_stop/stop_id").cloned().unwrap_or(Value::Null));
    let dep = secs(leg.get("depart_at"));
    o.insert("dep".into(), json!(dep));
    o.insert("arr".into(), json!(secs(leg.get("arrive_at"))));

    // Synthetic legs (shuttles) are not in the static timetable.
    if route_id == "SHUTTLE" {
        o.insert("route_info".into(), leg.get("route").cloned().unwrap_or(Value::Null));
        o.insert("from_info".into(), leg.get("from_stop").cloned().unwrap_or(Value::Null));
        o.insert("to_info".into(), leg.get("to_stop").cloned().unwrap_or(Value::Null));
        if let Some(s) = leg.get("shape") {
            o.insert("shape".into(), s.clone());
        }
    }

    if let Some(Value::Array(is)) = leg.get("intermediate_stops") {
        let seqs: Vec<i64> = is.iter().filter_map(|s| s.get("stop_sequence")?.as_i64()).collect();
        if let (Some(a), Some(b)) = (seqs.first(), seqs.last()) {
            o.insert("seq".into(), json!([a - 1, b + 1]));
        }
        if full && !is.is_empty() {
            if let Some(d0) = dep {
                let t: Vec<Value> = is
                    .iter()
                    .map(|s| json!(secs(s.get("arrive_at")).map(|x| x - d0)))
                    .collect();
                o.insert("t".into(), Value::Array(t));
            }
        }
    }

    if let Some(Value::Array(al)) = leg.get("alerts") {
        let idx: Vec<usize> = al
            .iter()
            .filter_map(Value::as_str)
            .map(|s| match alerts.iter().position(|a| a == s) {
                Some(i) => i,
                None => {
                    alerts.push(s.to_string());
                    alerts.len() - 1
                }
            })
            .collect();
        if !idx.is_empty() {
            o.insert("al".into(), json!(idx));
        }
    }
    if let Some(Value::Array(nx)) = leg.get("next") {
        let alt: Vec<Value> = nx
            .iter()
            .map(|x| {
                json!([
                    secs(x.get("depart_at")),
                    secs(x.get("arrive_at")),
                    x.get("trip_id"),
                    x.get("live").and_then(Value::as_bool).map(|b| b as i32).unwrap_or(0),
                ])
            })
            .collect();
        if !alt.is_empty() {
            o.insert("alt".into(), Value::Array(alt));
        }
    }
    if let Some(oc) = leg.get("occupancy") {
        o.insert("occ".into(), json!({"status": oc.get("status"), "level": oc.get("level")}));
    }
    // Anything else the router adds later passes through untouched.
    if let Value::Object(m) = leg {
        const HANDLED: &[&str] = &[
            "kind", "route", "trip_id", "headsign", "from_stop", "to_stop", "depart_at",
            "arrive_at", "duration_s", "intermediate_stops", "shape", "occupancy", "alerts",
            "pattern_id", "next",
        ];
        for (k, v) in m {
            if !HANDLED.contains(&k.as_str()) {
                o.insert(k.clone(), v.clone());
            }
        }
    }
    // Live data: rt = 1 and dl = live minus scheduled seconds.
    o.remove("wheelchair");
    o.remove("live");
    o.remove("delay_s");
    if leg.get("live").and_then(Value::as_bool).unwrap_or(false) {
        o.insert("rt".into(), json!(1));
        o.insert("dl".into(), json!(leg.get("delay_s").and_then(Value::as_i64).unwrap_or(0)));
    }
    Value::Object(o)
}

/// A walk's start is the previous transit stop (or the request origin) and its
/// end is the next transit stop (or the request destination). The client knows
/// both, so only a walk that does not follow that rule keeps its endpoints.
fn drop_inferable_walk_ends(legs: &mut Vec<Value>) {
    let n = legs.len();
    let mut drop_from = vec![false; n];
    let mut drop_to = vec![false; n];
    for i in 0..n {
        if legs[i].get("k").and_then(Value::as_str) != Some("w") {
            continue;
        }
        let from = legs[i].get("from");
        let to = legs[i].get("to");
        drop_from[i] = if i == 0 {
            from.map_or(false, Value::is_array)
        } else {
            legs[i - 1].get("k").and_then(Value::as_str) == Some("t")
                && from.is_some()
                && legs[i - 1].get("to") == from
        };
        drop_to[i] = if i + 1 == n {
            to.map_or(false, Value::is_array)
        } else {
            legs[i + 1].get("k").and_then(Value::as_str) == Some("t")
                && to.is_some()
                && legs[i + 1].get("from") == to
        };
    }
    for i in 0..n {
        if let Value::Object(m) = &mut legs[i] {
            if drop_from[i] {
                m.remove("from");
            }
            if drop_to[i] {
                m.remove("to");
            }
        }
    }
}

/// Google polyline format, 5 decimals.
pub fn encode(points: &[[f64; 2]]) -> String {
    fn put(mut v: i64, out: &mut String) {
        v = if v < 0 { !(v << 1) } else { v << 1 };
        while v >= 0x20 {
            out.push(((0x20 | (v & 0x1f)) as u8 + 63) as char);
            v >>= 5;
        }
        out.push((v as u8 + 63) as char);
    }
    let (mut la, mut lo) = (0i64, 0i64);
    let mut s = String::with_capacity(points.len() * 6);
    for p in points {
        let (a, b) = ((p[0] * 1e5).round() as i64, (p[1] * 1e5).round() as i64);
        put(a - la, &mut s);
        put(b - lo, &mut s);
        la = a;
        lo = b;
    }
    s
}
