#!/usr/bin/env python3
"""
Applies the loader.rs / alerts.rs / pareto.rs fixes.

Usage (from your project root, the folder that contains src/):
    python3 apply_patches.py            # or: python3 apply_patches.py /path/to/project

Every replacement must match EXACTLY ONCE, otherwise nothing is written.
Originals are saved next to each file as *.bak.
"""
import sys, os, shutil

root = sys.argv[1] if len(sys.argv) > 1 else "."

FILES = {
    "pareto": "src/raptor/pareto.rs",
    "loader": "src/context/loader.rs",
    "alerts": "src/graph/alerts.rs",
}

PATCHES = {
"pareto": [
(r'''                && (p.non_rail_s as i64 - j.non_rail_s as i64).abs() < 300
''',
r'''                && (p.non_rail_s as i64 - j.non_rail_s as i64).abs() < 300
                // Keep a slightly slower option that waits much less at stops.
                && (p.wait_s as i64 - j.wait_s as i64).abs() < 120
'''),
],

"loader": [
# field + serde default so old cached prefs in Redis still deserialize
(r'''    pub min_connection_s: i64,
''',
r'''    pub min_connection_s: i64,
    /// Rank journeys that wait less at stops higher. On by default.
    #[serde(default = "default_true")]
    pub minimize_wait: bool,
'''),
(r'''    /// the user is already at the stop (0s origin walk). Guards against
''',
r'''    /// transfers only (the origin stop uses a fixed buffer in raptor.rs). Guards against
'''),
(r'''pub struct CtxLoader {''',
r'''fn default_true() -> bool {
    true
}

pub struct CtxLoader {'''),
# Default impl
(r'''            min_connection_s: 60,
        }
''',
r'''            min_connection_s: 60,
            minimize_wait: true,
        }
'''),
# DB-loaded literal
(r'''            min_connection_s: 60,
        };''',
r'''            min_connection_s: 60,
            minimize_wait: true,
        };'''),
# log instead of silently dropping accessibility settings
(r'''            self.load_user_prefs(uid).await.unwrap_or_default()''',
r'''            match self.load_user_prefs(uid).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(
                        %uid,
                        error = %e,
                        "prefs load failed; using defaults (saved accessibility settings NOT applied)"
                    );
                    UserPrefs::default()
                }
            }'''),
# preset -> minimize_wait
(r'''        // ── Explicit filter overrides (highest priority) ──''',
r'''        // less_wait / fastest imply minimising waiting at stops.
        if matches!(filters.preset.as_deref(), Some("less_wait") | Some("fastest")) {
            user.minimize_wait = true;
        }

        // ── Explicit filter overrides (highest priority) ──'''),
(r'''        if let Some(v) = filters.avoid_stairs { user.avoid_stairs = v; }''',
r'''        if let Some(v) = filters.avoid_stairs { user.avoid_stairs = v; }
        if let Some(v) = filters.minimize_wait { user.minimize_wait = v; }'''),
(r'''            user.min_connection_s = v.max(0);''',
r'''            user.min_connection_s = v.clamp(0, 600);'''),
# missing Redis key is not an error
(r'''        if let Ok(cached) = r.get::<_, String>(&cache_key).await {''',
r'''        if let Ok(Some(cached)) = r.get::<_, Option<String>>(&cache_key).await {'''),
],

"alerts": [
(r'''//! buses (parsed, not routed yet).''',
r'''//! buses (routed as estimated replacement legs in raptor/round.rs).'''),
# unresolved closure: still show the alert text
(r'''            warn!(alert_id, a, b, "rail closure: could not resolve stations (NOT applied)");
            return None;''',
r'''            warn!(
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
            };'''),
# unresolved bypass: still show the alert text
(r'''            warn!(alert_id, name, "subway bypass: could not resolve station (NOT applied)");
            return None;''',
r'''            warn!(
                alert_id,
                name,
                "subway bypass: could not resolve station (routing NOT constrained; warning only)"
            );
            let routes = routes_from_ids(graph, route_ids);
            return if routes.is_empty() {
                None
            } else {
                Some(Kind::Notice { routes })
            };'''),
# whole line down: use route INDEX (not .id) and include light rail
(r'''    // Whole line down.
    if t.contains("no subway service") {''',
r'''    // Whole line down (subway or light rail).
    if t.contains("no subway service") || (line.is_some() && t.contains("no service")) {'''),
(r'''                .filter(|r| r.route_type == SUBWAY && line_matches(r, n))
                .map(|r| r.id)''',
r'''                .enumerate()
                .filter(|(_, r)| {
                    (r.route_type == SUBWAY || r.route_type == LIGHT_RAIL) && line_matches(r, n)
                })
                .map(|(i, _)| i as u32)'''),
],
}

new_contents = {}
for key, rel in FILES.items():
    path = os.path.join(root, rel)
    if not os.path.isfile(path):
        sys.exit(f"ERROR: {path} not found. Run from the project root (folder containing src/).")
    s = open(path, encoding="utf-8").read()
    for n, (old, new) in enumerate(PATCHES[key], 1):
        c = s.count(old)
        if c != 1:
            first = old.strip().splitlines()[0]
            sys.exit(f"ERROR: {rel} patch #{n} matched {c} times (need exactly 1).\n"
                     f"       looking for: {first}\n       Nothing was written.")
        s = s.replace(old, new)
    new_contents[path] = s

for path, s in new_contents.items():
    shutil.copyfile(path, path + ".bak")
    open(path, "w", encoding="utf-8").write(s)
    print("patched", path, "(backup:", path + ".bak)")
print("done")