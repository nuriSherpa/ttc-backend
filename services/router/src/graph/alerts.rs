//! Layer 11 — service alerts.
//! TTC sends effect=UNKNOWN for everything, so alerts are classified from text.
//! Hard constraints only for subway/LRT closures and bypasses; detours and all
//! other route-scoped alerts are warnings (plus a score dimension for detours).
//! `shuttles` is reserved for shuttle buses (routed as estimated replacement
//! legs in raptor/round.rs).
//!
//! Time handling: an alert is active at time `t` only if `t` is inside one of
//! its real periods (rt.alert_active_period) or its collapsed from/until, AND
//! inside its daily window (Toronto local time) when it has one. Nightly
//! closures therefore do not apply during the day.

use anyhow::Context;
use chrono::{DateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::America::Toronto;
use redis::aio::ConnectionManager;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use tracing::{info, warn};

use super::types::{PatternStop, Route};
use super::Graph;

pub const SNAPSHOT_KEY: &str = "router:alerts";
const SNAPSHOT_VERSION: u32 = 1;
/// Alerts older than this are not applied: the ingester or Redis has stopped.
const MAX_INDEX_AGE_S: i64 = 900;

const SUBWAY: i16 = 1;
const LIGHT_RAIL: i16 = 0;

/// A bypass with no end time is assumed over after this long. After that it
/// stops blocking the stop and is shown as a "may be outdated" warning.
const MAX_BYPASS_AGE_S: i64 = 3 * 3600;
const MAX_BYPASS_HIDE_S: i64 = 12 * 3600;

/// TTC nightly closures ("starting 11:59 p.m., nightly") give no end time.
/// Assumed: normal service resumes at this local hour.
const NIGHTLY_RESUME_HOUR: u32 = 6;

/// Closure with no end time: blocks trips up to this long after now (or after
/// its start, if later). Later trips only get a warning.
const OPEN_ENDED_BLOCK_S: i64 = 3 * 3600;
/// false = old behaviour (no end time blocks forever).
const WARN_LATER_OPEN_ENDED: bool = true;

#[derive(Debug, Clone)]
pub struct ShuttleLink {
    pub alert_id: String,
    pub from_stop: u32,
    pub to_stop: u32,
    pub travel_s: u32,
    pub headway_s: u32,
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub alert_id: String,
    pub text: String,
    /// Routes this notice applies to (numeric `graph.routes[i].id` indices).
    /// Empty means the notice applies to every journey. Used by
    /// `notices_for` to prevent subway-wide notices from leaking into
    /// unrelated bus trips.
    pub routes: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    N,
    S,
    E,
    W,
}

#[derive(Debug, Clone)]
enum Kind {
    /// (pattern, stop) pairs. `board_alight`: can't board/alight. `no_leave`: can't ride on from this stop.
    Closure {
        board_alight: Vec<(u32, u32)>,
        no_leave: Vec<(u32, u32)>,
        shuttle: Option<ShuttleLink>,
    },
    Bypass { board_alight: Vec<(u32, u32)> },
    LineDown { routes: Vec<u32> },
    Detour { routes: Vec<u32> },
    /// Warning-only: rideable, but surface a notice on these routes.
    Notice { routes: Vec<u32> },
}

#[derive(Debug, Clone)]
struct Entry {
    alert_id: String,
    text: String,
    from: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    /// Real periods from rt.alert_active_period (empty = use from/until).
    periods: Vec<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)>,
    /// Local (Toronto) time-of-day window; may wrap past midnight.
    daily: Option<(NaiveTime, NaiveTime)>,
    first_seen: Option<DateTime<Utc>>,
    kind: Kind,
}

impl Entry {
    /// True if this has no end time and `at` is too far ahead to block on it.
    /// Alerts with a daily window (nightly closures) keep blocking.
    fn open_ended_beyond(&self, at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        if !WARN_LATER_OPEN_ENDED || self.daily.is_some() {
            return false;
        }
        let start = if self.periods.is_empty() {
            if self.until.is_some() {
                return false;
            }
            self.from
        } else {
            let mut start = None;
            for &(s, e) in &self.periods {
                if s.map_or(true, |s| at >= s) && e.map_or(true, |e| at <= e) {
                    if e.is_some() {
                        return false;
                    }
                    start = start.max(s);
                }
            }
            start
        };
        let base = start.map_or(now, |s| s.max(now));
        (at - base).num_seconds() > OPEN_ENDED_BLOCK_S
    }

    fn active_at(&self, t: DateTime<Utc>) -> bool {
        let in_range = if self.periods.is_empty() {
            self.from.map_or(true, |s| t >= s) && self.until.map_or(true, |e| t <= e)
        } else {
            self.periods
                .iter()
                .any(|(s, e)| s.map_or(true, |s| t >= s) && e.map_or(true, |e| t <= e))
        };
        if !in_range {
            return false;
        }
        match self.daily {
            None => true,
            Some((a, b)) => {
                let l = t.with_timezone(&Toronto).time();
                if a <= b {
                    l >= a && l < b
                } else {
                    l >= a || l < b
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct AlertIndex {
    pub feed_version: String,
    pub graph_loaded_at: DateTime<Utc>,
    pub loaded_at: DateTime<Utc>,
    entries: Vec<Entry>,
}

/// Per-request view. Hot loop does only set lookups.
#[derive(Debug, Default)]
pub struct ActiveAlerts {
    pub blocked_routes: FxHashSet<u32>,
    /// (pattern_idx, stop_idx): can't board or alight (can still ride through)
    pub no_board_alight: FxHashSet<(u32, u32)>,
    /// (pattern_idx, stop_idx): can't ride on from this stop to the next
    pub no_leave: FxHashSet<(u32, u32)>,
    pub detour_routes: FxHashMap<u32, Vec<Notice>>,
    /// Route IDs (string, e.g. "ttc:501") affected by a detour, for out-of-band use.
    pub detour_route_ids: FxHashSet<String>,
    /// Warning-only notices keyed by route (several alerts per route are kept).
    pub notice_routes: FxHashMap<u32, Vec<Notice>>,
    pub hard_notices: Vec<Notice>,
    pub shuttles: Vec<ShuttleLink>,
}

impl ActiveAlerts {
    #[inline]
    pub fn can_board_alight(&self, pattern: u32, stop: u32) -> bool {
        self.no_board_alight.is_empty() || !self.no_board_alight.contains(&(pattern, stop))
    }
    #[inline]
    pub fn can_leave(&self, pattern: u32, stop: u32) -> bool {
        self.no_leave.is_empty() || !self.no_leave.contains(&(pattern, stop))
    }
    /// Warnings for a journey: hard notices scoped to its routes, plus
    /// detours/notices keyed on the routes it actually uses.
    ///
    /// `hard_notices` entries with an empty `routes` list still surface for
    /// every journey (that's the "network-wide alert" case). Route-scoped
    /// ones only appear when the journey's route set intersects them, which
    /// is what prevents a Line 2 bypass from polluting a Cosburn bus trip.
    pub fn notices_for(&self, routes: impl Iterator<Item = u32>) -> Vec<String> {
        let route_set: FxHashSet<u32> = routes.collect();

        let mut out: Vec<String> = self
            .hard_notices
            .iter()
            .filter(|n| n.routes.is_empty() || n.routes.iter().any(|r| route_set.contains(r)))
            .map(|n| n.text.clone())
            .collect();

        let mut seen: FxHashSet<String> = FxHashSet::default();
        for r in &route_set {
            for n in self
                .detour_routes
                .get(r)
                .into_iter()
                .chain(self.notice_routes.get(r))
                .flatten()
            {
                if seen.insert(n.alert_id.clone()) {
                    out.push(n.text.clone());
                }
            }
        }
        out
    }
}

/// Collect the unique `route_idx` values covered by a set of (pattern, stop)
/// pairs. Used to tag `hard_notices` with the routes they actually affect.
fn routes_of_patterns(graph: &Graph, pairs: &[(u32, u32)]) -> Vec<u32> {
    let mut v: Vec<u32> = pairs
        .iter()
        .map(|(p, _)| graph.patterns[*p as usize].route_idx)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

impl AlertIndex {
    pub fn empty() -> Self {
        Self { graph_loaded_at: DateTime::<Utc>::MIN_UTC, feed_version: String::new(), loaded_at: Utc::now(), entries: vec![] }
    }

    /// Notices for one route at one moment (used per leg, at the leg's own time).
    pub fn notices_at(&self, graph: &Graph, route_idx: u32, at: DateTime<Utc>) -> Vec<String> {
        self.snapshot_for(graph, at).notices_for(std::iter::once(route_idx))
    }

    /// Empty snapshot if the index was built against a different graph, or
    /// if the snapshot we loaded is older than `MAX_INDEX_AGE_S`.
    pub fn unavailable(&self, graph: &Graph) -> bool {
        self.feed_version.is_empty()
            || self.graph_loaded_at != graph.loaded_at
            || (Utc::now() - self.loaded_at).num_seconds() > MAX_INDEX_AGE_S
    }

    pub fn snapshot_for(&self, graph: &Graph, at: DateTime<Utc>) -> ActiveAlerts {
        if self.unavailable(graph) {
            return ActiveAlerts::default();
        }
        let mut a = ActiveAlerts::default();
        for e in self.entries.iter().filter(|e| e.active_at(at)) {
            let age_s = e.first_seen.map(|f| (at - f).num_seconds()).unwrap_or(0);
            let base = Notice {
                alert_id: e.alert_id.clone(),
                text: e.text.clone(),
                routes: Vec::new(),
            };
            let rail_block = match &e.kind {
                Kind::Closure { board_alight, no_leave, .. } => {
                    let mut r = routes_of_patterns(graph, board_alight);
                    r.extend(routes_of_patterns(graph, no_leave));
                    r.sort_unstable();
                    r.dedup();
                    Some(r)
                }
                Kind::LineDown { routes } => Some(routes.clone()),
                _ => None,
            };
            if let Some(routes) = rail_block {
                if e.open_ended_beyond(at, Utc::now()) {
                    let text = format!("{} (no end time given; check before you travel)", e.text);
                    a.hard_notices.push(Notice { routes, text, ..base });
                    continue;
                }
            }
            match &e.kind {
                Kind::Closure { board_alight, no_leave, shuttle } => {
                    a.no_board_alight.extend(board_alight.iter().copied());
                    a.no_leave.extend(no_leave.iter().copied());
                    if let Some(s) = shuttle {
                        a.shuttles.push(s.clone());
                    }

                    let mut routes = routes_of_patterns(graph, board_alight);
                    routes.extend(routes_of_patterns(graph, no_leave));
                    routes.sort_unstable();
                    routes.dedup();

                    a.hard_notices.push(Notice { routes, ..base });
                }
                Kind::Bypass { board_alight } => {
                    if age_s > MAX_BYPASS_HIDE_S {
                        // Stale: hide the alert entirely.
                        continue;
                    }
                    let routes = routes_of_patterns(graph, board_alight);
                    if age_s > MAX_BYPASS_AGE_S {
                        // Probably stale: stop blocking the stop, keep the text visible.
                        a.hard_notices.push(Notice {
                            routes,
                            text: format!(
                                "{} (reported {}h ago, may be outdated)",
                                e.text,
                                age_s / 3600
                            ),
                            ..base
                        });
                    } else {
                        a.no_board_alight.extend(board_alight.iter().copied());
                        a.hard_notices.push(Notice { routes, ..base });
                    }
                }
                Kind::LineDown { routes } => {
                    a.blocked_routes.extend(routes.iter().copied());
                    a.hard_notices.push(Notice { routes: routes.clone(), ..base });
                }
                Kind::Detour { routes } => {
                    for &r in routes {
                        let n = Notice { routes: vec![r], ..base.clone() };
                        a.detour_routes.entry(r).or_default().push(n);
                        a.detour_route_ids.insert(graph.routes[r as usize].route_id.clone());
                    }
                }
                Kind::Notice { routes } => {
                    for &r in routes {
                        let n = Notice { routes: vec![r], ..base.clone() };
                        a.notice_routes.entry(r).or_default().push(n);
                    }
                }
            }
        }
        a
    }
}

// ───────────────────────── text parsing ─────────────────────────

fn parse_line(t: &str) -> Option<String> {
    let i = t.find("line ")?;
    let d: String = t[i + 5..].chars().take_while(|c| c.is_ascii_digit()).collect();
    if d.is_empty() { None } else { Some(d) }
}

fn cut_name(rest: &str) -> String {
    let end = rest
        .find(" station")
        .or_else(|| rest.find(" due"))
        .or_else(|| rest.find('.'))
        .unwrap_or(rest.len());
    rest[..end].trim().to_string()
}

/// "... between victoria park and kennedy stations ..." -> (a, b)
fn parse_between(t: &str) -> Option<(String, String)> {
    let i = t.find("between ")?;
    let name = cut_name(&t[i + 8..]);
    let (a, b) = name.split_once(" and ")?;
    Some((a.trim().to_string(), b.trim().to_string()))
}

fn strip_dir(s: &str) -> (Option<Dir>, &str) {
    for (w, d) in [
        ("eastbound", Dir::E),
        ("westbound", Dir::W),
        ("northbound", Dir::N),
        ("southbound", Dir::S),
    ] {
        if let Some(r) = s.strip_prefix(w) {
            return (Some(d), r.trim_start());
        }
    }
    (None, s)
}

/// "... bypass eastbound at broadview station ..." -> (Some(E), "broadview")
fn parse_bypass(t: &str) -> Option<(Option<Dir>, String)> {
    let i = t.find("bypass ")?;
    let (dir, rest) = strip_dir(t[i + 7..].trim_start());
    let rest = rest.strip_prefix("at ")?;
    Some((dir, cut_name(rest)))
}

/// "23:30-05:30" -> (23:30, 05:30). Written by the ingester's `daily_window`.
fn parse_daily(s: &str) -> Option<(NaiveTime, NaiveTime)> {
    let (a, b) = s.split_once('-')?;
    Some((
        NaiveTime::parse_from_str(a.trim(), "%H:%M").ok()?,
        NaiveTime::parse_from_str(b.trim(), "%H:%M").ok()?,
    ))
}

/// "11:59 p.m." -> 23:59 (input is lower-cased).
fn parse_clock(s: &str) -> Option<NaiveTime> {
    let s = s.trim_start();
    let h: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    let rest = s[h.len()..].strip_prefix(':')?;
    let m: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let rest = rest[m.len()..].trim_start();
    let mut h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    if rest.starts_with('p') && h < 12 {
        h += 12;
    } else if rest.starts_with('a') && h == 12 {
        h = 0;
    }
    NaiveTime::from_hms_opt(h, m, 0)
}

/// TTC text like "starting 11:59 p.m., nightly ..." has no end time.
fn nightly_window(t: &str) -> Option<(NaiveTime, NaiveTime)> {
    if !t.contains("nightly") {
        return None;
    }
    let i = t.find("starting ")?;
    let start = parse_clock(&t[i + 9..])?;
    Some((start, NaiveTime::from_hms_opt(NIGHTLY_RESUME_HOUR, 0, 0)?))
}

// ───────────────────────── graph helpers ─────────────────────────

fn norm(name: &str) -> String {
    let mut s = name.to_lowercase();
    for cut in [" station", " - ", " ("] {
        if let Some(i) = s.find(cut) {
            s.truncate(i);
        }
    }
    s.trim().to_string()
}

fn pattern_stops(graph: &Graph, p: u32) -> &[PatternStop] {
    let (s, l) = graph.pattern_stops_range[p as usize]; // (start, len)
    &graph.pattern_stops_flat[s as usize..(s + l) as usize]
}

fn find_pos(graph: &Graph, stops: &[PatternStop], q: &str) -> Option<usize> {
    let q = norm(q);
    stops
        .iter()
        .position(|ps| norm(&graph.stops[ps.stop_idx as usize].name) == q)
        .or_else(|| {
            stops
                .iter()
                .position(|ps| norm(&graph.stops[ps.stop_idx as usize].name).contains(&q))
        })
}

fn line_matches(r: &Route, n: &str) -> bool {
    r.short_name.as_deref() == Some(n)
        || r.long_name
            .as_deref()
            .map_or(false, |l| l.to_lowercase().contains(&format!("line {n}")))
}

/// Rail patterns. A named "Line N" may be subway (type 1) or light rail
/// (type 0, e.g. Line 5 Eglinton); an unnamed alert only matches subway.
fn subway_patterns(graph: &Graph, line: Option<&str>) -> Vec<u32> {
    graph
        .patterns
        .iter()
        .filter(|p| {
            let r = &graph.routes[p.route_idx as usize];
            match line {
                Some(n) => (r.route_type == SUBWAY || r.route_type == LIGHT_RAIL) && line_matches(r, n),
                None => r.route_type == SUBWAY,
            }
        })
        .map(|p| p.id)
        .collect()
}

fn heading(graph: &Graph, a: u32, b: u32) -> Dir {
    let (sa, sb) = (&graph.stops[a as usize], &graph.stops[b as usize]);
    let dlat = sb.lat - sa.lat;
    let dlon = (sb.lon - sa.lon) * 0.723; // cos(43.7°) at Toronto
    if dlon.abs() >= dlat.abs() {
        if dlon >= 0.0 { Dir::E } else { Dir::W }
    } else if dlat >= 0.0 {
        Dir::N
    } else {
        Dir::S
    }
}

/// Line-filtered patterns; if the line name doesn't match any route, retry unfiltered.
fn patterns_for(graph: &Graph, line: Option<&str>) -> Vec<u32> {
    let p = subway_patterns(graph, line);
    if p.is_empty() && line.is_some() {
        subway_patterns(graph, None)
    } else {
        p
    }
}

/// Alert entity route ids are agency-prefixed ("ttc:1", "miway:1",
/// "go:...-LW") and `graph.route_idx_by_id` is keyed the same way, so this
/// lookup cannot cross agencies.
fn routes_from_ids(graph: &Graph, route_ids: &[String]) -> Vec<u32> {
    route_ids
        .iter()
        .filter_map(|r| graph.route_idx_by_id.get(r).copied())
        .collect()
}

fn classify(
    graph: &Graph,
    alert_id: &str,
    header: &str,
    desc: &str,
    route_ids: &[String],
) -> Option<Kind> {
    let t = format!("{} {}", header, desc).to_lowercase();
    if t.contains("elevator") {
        return None; // accessibility: handled by the facility logic, not route notices
    }
    // Alert that only announces the end of a disruption.
    if t.contains("has resumed")
        || t.contains("have resumed")
        || t.contains("regular service has resumed")
    {
        return None;
    }
    let line = parse_line(&t);

    // Closure between two stations (subway or light rail).
    if let Some((a, b)) =
        parse_between(&t).filter(|_| t.contains("no subway service") || t.contains("no service"))
    {
        let (mut ba, mut nl) = (vec![], vec![]);
        let mut shuttle = None;
        for p in patterns_for(graph, line.as_deref()) {
            let stops = pattern_stops(graph, p);
            let (Some(i), Some(j)) = (find_pos(graph, stops, &a), find_pos(graph, stops, &b))
            else {
                continue;
            };
            let (lo, hi) = (i.min(j), i.max(j));
            for k in lo..hi {
                nl.push((p, stops[k].stop_idx));
            }
            for k in lo + 1..hi {
                ba.push((p, stops[k].stop_idx));
            }
            if shuttle.is_none() && t.contains("shuttle") {
                shuttle = Some(ShuttleLink {
                    alert_id: alert_id.to_string(),
                    from_stop: stops[lo].stop_idx,
                    to_stop: stops[hi].stop_idx,
                    travel_s: ((hi - lo) as u32) * 150, // placeholder until shuttles are modelled
                    headway_s: 600,
                });
            }
        }
        if nl.is_empty() {
            warn!(
                alert_id,
                a,
                b,
                "rail closure: could not resolve stations (routing NOT constrained; warning only)"
            );
            let routes = routes_from_ids(graph, route_ids);
            return if routes.is_empty() {
                None
            } else {
                Some(Kind::Notice { routes })
            };
        }
        return Some(Kind::Closure { board_alight: ba, no_leave: nl, shuttle });
    }

    // Bus-stop bypass / "not stopping" / localized "no service near ..." —
    // warning only, no routing effect. The `!station && !line` guard keeps
    // this from stealing subway-bypass alerts that the parser below can route.
    if t.contains("not stopping")
        || t.contains("no service near")
        || t.contains("no service at")
        || (t.contains("bypass") && !t.contains("station") && !t.contains("line "))
    {
        let routes = routes_from_ids(graph, route_ids);
        if !routes.is_empty() {
            return Some(Kind::Notice { routes });
        }
        return None;
    }

    // Subway bypass at one station (direction-aware).
    if let Some((dir, name)) = parse_bypass(&t) {
        let mut ba = vec![];
        for p in patterns_for(graph, line.as_deref()) {
            let stops = pattern_stops(graph, p);
            let Some(i) = find_pos(graph, stops, &name) else { continue };
            if i + 1 >= stops.len() {
                continue; // terminal: no outgoing heading
            }
            let h = heading(graph, stops[i].stop_idx, stops[i + 1].stop_idx);
            if dir.map_or(true, |d| d == h) {
                ba.push((p, stops[i].stop_idx));
            }
        }
        if ba.is_empty() {
            warn!(
                alert_id,
                name,
                "subway bypass: could not resolve station (routing NOT constrained; warning only)"
            );
            let routes = routes_from_ids(graph, route_ids);
            return if routes.is_empty() {
                None
            } else {
                Some(Kind::Notice { routes })
            };
        }
        return Some(Kind::Bypass { board_alight: ba });
    }

    // Whole line down (subway or light rail).
    if t.contains("no subway service") || (line.is_some() && t.contains("no service")) {
        if let Some(n) = line.as_deref() {
            let routes: Vec<u32> = graph
                .routes
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    (r.route_type == SUBWAY || r.route_type == LIGHT_RAIL) && line_matches(r, n)
                })
                .map(|(i, _)| i as u32)
                .collect();
            if !routes.is_empty() {
                return Some(Kind::LineDown { routes });
            }
        }
    }

    // Bus / streetcar detour (street names only, so warning + score).
    if t.contains("detour") {
        let routes = routes_from_ids(graph, route_ids);
        if !routes.is_empty() {
            return Some(Kind::Detour { routes });
        }
    }

    // Facility outages (escalators etc.) are not route notices.
    if t.contains("escalator") {
        return None;
    }

    // Anything else that names routes (stop closures, service changes,
    // planned work from MiWay / YRT / GO): show it as a notice on those routes.
    let routes = routes_from_ids(graph, route_ids);
    if routes.is_empty() {
        if !route_ids.is_empty() {
            warn!(alert_id, ?route_ids, "alert route_ids did not match any graph route");
        }
        None
    } else {
        Some(Kind::Notice { routes })
    }
}

// ───────────────────────── loading ─────────────────────────

#[derive(Deserialize)]
struct Snapshot {
    v: u32,
    at: i64,
    alerts: Vec<SnapAlert>,
}

#[derive(Deserialize)]
struct SnapAlert {
    id: String,
    header: Option<String>,
    descr: Option<String>,
    active_from: Option<i64>,
    active_until: Option<i64>,
    first_seen: Option<i64>,
    daily: Option<String>,
    routes: Vec<String>,
    periods: Vec<(Option<i64>, Option<i64>)>,
}

fn from_ms(ms: Option<i64>) -> Option<DateTime<Utc>> {
    ms.and_then(|m| Utc.timestamp_millis_opt(m).single())
}

type Acc = (
    String,
    String,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Vec<String>,
    Option<String>, // daily_window
);

pub async fn load(redis: &ConnectionManager, graph: &Graph) -> anyhow::Result<AlertIndex> {
    let snap: Snapshot = crate::db::redis::get_json(redis, SNAPSHOT_KEY)
        .await
        .context("reading router:alerts")?
        .context("router:alerts is missing (is the ingester publishing?)")?;
    anyhow::ensure!(snap.v == SNAPSHOT_VERSION, "router:alerts has version {}", snap.v);
    let loaded_at = from_ms(Some(snap.at)).context("router:alerts has a bad timestamp")?;

    let mut by_id: FxHashMap<String, Acc> = FxHashMap::default();
    let mut periods: FxHashMap<String, Vec<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)>> =
        FxHashMap::default();
    for a in snap.alerts {
        if !a.periods.is_empty() {
            periods.insert(
                a.id.clone(),
                a.periods.iter().map(|&(s, e)| (from_ms(s), from_ms(e))).collect(),
            );
        }
        by_id.insert(
            a.id,
            (
                a.header.unwrap_or_default(),
                a.descr.unwrap_or_default(),
                from_ms(a.active_from),
                from_ms(a.active_until),
                from_ms(a.first_seen),
                a.routes,
                a.daily,
            ),
        );
    }

    let mut entries = Vec::new();
    for (id, (header, desc, from, until, first_seen, routes, daily_s)) in by_id {
        match classify(graph, &id, &header, &desc, &routes) {
            Some(kind) => {
                let label = match &kind {
                    Kind::Closure { .. } => "closure",
                    Kind::Bypass { .. } => "bypass",
                    Kind::LineDown { .. } => "line_down",
                    Kind::Detour { .. } => "detour",
                    Kind::Notice { .. } => "notice",
                };
                let daily = daily_s.as_deref().and_then(parse_daily).or_else(|| {
                    nightly_window(&format!("{} {}", header, desc).to_lowercase())
                });
                info!(alert_id = %id, kind = label, windowed = daily.is_some(), "alert classified");
                let text = if desc.is_empty() { header } else { desc };
                entries.push(Entry {
                    periods: periods.remove(&id).unwrap_or_default(),
                    alert_id: id,
                    text,
                    from,
                    until,
                    daily,
                    first_seen,
                    kind,
                });
            }
            None => {
                let h: String = header.chars().take(60).collect();
                tracing::debug!(alert_id = %id, header = %h, "alert ignored (no routing effect)");
            }
        }
    }
    info!(applied = entries.len(), "alerts loaded");
    Ok(AlertIndex { graph_loaded_at: graph.loaded_at, feed_version: graph.feed_version.clone(), loaded_at, entries })
}

#[cfg(test)]
mod open_ended_tests {
    use super::*;
    use chrono::Duration;

    fn entry(until: Option<DateTime<Utc>>, from: DateTime<Utc>) -> Entry {
        Entry {
            alert_id: String::new(),
            text: String::new(),
            from: Some(from),
            until,
            periods: vec![],
            daily: None,
            first_seen: None,
            kind: Kind::LineDown { routes: vec![] },
        }
    }

    #[test]
    fn open_ended_blocks_only_near_now() {
        let now = Utc::now();
        let e = entry(None, now - Duration::hours(1));
        assert!(!e.open_ended_beyond(now + Duration::hours(2), now));
        assert!(e.open_ended_beyond(now + Duration::hours(12), now));
    }

    #[test]
    fn real_end_time_still_blocks() {
        let now = Utc::now();
        let e = entry(Some(now + Duration::hours(24)), now);
        assert!(!e.open_ended_beyond(now + Duration::hours(12), now));
    }

    #[test]
    fn future_start_counts_from_start() {
        let now = Utc::now();
        let e = entry(None, now + Duration::hours(10));
        assert!(!e.open_ended_beyond(now + Duration::hours(11), now));
    }
}
