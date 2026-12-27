use tracing::debug;

use super::raptor::Journey;

/// Filter to a diverse set of non-dominated journeys for the score sandwich.
///
/// Two-stage filter:
///   1. Pareto dominance — drop journeys beaten on arrival, real transfers,
///      walking, waiting, and non-rail travel time.
///   2. Near-duplicate — drop journeys within the time, walking, and non-rail
///      thresholds when their real transfer counts match.
///   3. Cap at max_candidates.
///
/// The result is meaningfully different alternatives that a scoring layer
/// (Layer 8) can rank against user preferences. A journey that is slower but
/// has fewer transfers, less waiting, or less non-rail travel can survive for
/// the scoring layer to evaluate.
pub fn filter(journeys: Vec<Journey>, max_candidates: usize) -> Vec<Journey> {
    if journeys.is_empty() {
        return journeys;
    }

    let before = journeys.len();

    // Sort by arrival, then prefer fewer real transfers and less walking.
    let mut sorted = journeys;
    sorted.sort_by(|a, b| {
        a.arrive_s
            .cmp(&b.arrive_s)
            .then(a.real_transfers.cmp(&b.real_transfers))
            .then(
                a.total_walk_m
                    .partial_cmp(&b.total_walk_m)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });

    let mut kept: Vec<Journey> = Vec::with_capacity(max_candidates);

    for j in sorted {
        // ── Stage 1: Pareto dominance ──
        // Drop if a kept journey is no worse on all five axes and strictly
        // better on at least one.
        let dominated = kept.iter().any(|p| {
            p.arrive_s <= j.arrive_s
                && p.real_transfers <= j.real_transfers
                && p.total_walk_m <= j.total_walk_m
                && p.wait_s <= j.wait_s
                && p.non_rail_s <= j.non_rail_s
                && (p.arrive_s < j.arrive_s
                    || p.real_transfers < j.real_transfers
                    || p.total_walk_m < j.total_walk_m
                    || p.wait_s < j.wait_s
                    || p.non_rail_s < j.non_rail_s)
        });
        if dominated {
            debug!(
                arrive_s = j.arrive_s,
                real_transfers = j.real_transfers,
                walk_m = j.total_walk_m,
                wait_s = j.wait_s,
                non_rail_s = j.non_rail_s,
                "pareto: dropped (dominated)"
            );
            continue;
        }

        // ── Stage 2: near-duplicate ──
        // Keep alternatives that differ meaningfully in time, transfer count,
        // walking, or non-rail travel time.
        let too_similar = kept.iter().any(|p| {
            (p.arrive_s as i64 - j.arrive_s as i64).abs() < 300
                && p.real_transfers == j.real_transfers
                && (p.total_walk_m - j.total_walk_m).abs() < 300.0
                && (p.non_rail_s as i64 - j.non_rail_s as i64).abs() < 300
                // Keep a slightly slower option that waits much less at stops.
                && (p.wait_s as i64 - j.wait_s as i64).abs() < 120
        });
        if too_similar {
            debug!(
                arrive_s = j.arrive_s,
                real_transfers = j.real_transfers,
                walk_m = j.total_walk_m,
                wait_s = j.wait_s,
                non_rail_s = j.non_rail_s,
                "pareto: dropped (near-duplicate)"
            );
            continue;
        }

        kept.push(j);
        if kept.len() >= max_candidates {
            break;
        }
    }

    debug!(
        before,
        after = kept.len(),
        max_candidates,
        "pareto: filter complete"
    );

    kept
}
