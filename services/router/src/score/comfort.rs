use crate::journey::types::{JourneyResponse, ResponseLeg};

/// Time-weighted vehicle comfort: subway/rail > streetcar > bus.
pub fn score(j: &JourneyResponse) -> Option<(f64, String)> {
    let (mut total, mut weighted, mut rail_s) = (0.0, 0.0, 0.0);
    for leg in &j.legs {
        if let ResponseLeg::Transit(t) = leg {
            let d = t.duration_s as f64;
            let m = match t.route.route_type { 1 | 2 => 100.0, 0 => 70.0, _ => 40.0 };
            if matches!(t.route.route_type, 1 | 2) { rail_s += d; }
            total += d;
            weighted += d * m;
        }
    }
    if total <= 0.0 { return None; }
    Some((weighted / total, format!("{:.0}% of ride time on subway/rail", rail_s / total * 100.0)))
}