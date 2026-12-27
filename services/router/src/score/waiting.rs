//! Waiting dimension — minimize time spent standing at stops.
//!
//! Two terms, and the lower one wins:
//!   relative = 100 * (1 - wait_pct * 2)      -> 0 when half the journey is waiting
//!   absolute = 100 - wait_minutes * 4        -> 0 at 25 minutes of waiting
//! The absolute term matters because a 10-minute wait on a 90-minute trip is
//! only 11% of the journey, so the relative term alone barely penalises it.

pub fn score(wait_s: u32, total_s: u32) -> (f64, String) {
    if total_s == 0 {
        return (100.0, "instant".to_string());
    }
    let pct = wait_s as f64 / total_s as f64;
    let relative = 100.0 * (1.0 - pct * 2.0);
    let absolute = 100.0 - (wait_s as f64 / 60.0) * 4.0;
    let s = relative.min(absolute).clamp(0.0, 100.0);
    let reason = if wait_s < 60 {
        "under 1 min waiting".to_string()
    } else {
        format!("{} min waiting of {} min total", wait_s / 60, total_s / 60)
    };
    (s, reason)
}