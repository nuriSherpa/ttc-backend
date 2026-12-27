//! Departures grouped by (stop, service_date, pattern), so RAPTOR can jump to
//! the first catchable trip of every pattern instead of reading them all.
//! Group boundaries are precomputed and times are stored contiguously.
//! `departures_flat` is not reordered.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rustc_hash::FxHashMap;

use super::types::Departure;

/// 16 bytes: all a binary search needs, without touching `departures_flat`.
#[derive(Debug, Clone, Copy)]
pub struct PatternDep {
    pub departs_at: DateTime<Utc>,
    /// Index into `departures_flat`.
    pub dep: u32,
}

#[derive(Debug, Default)]
pub struct PatternIndex {
    /// (stop_idx, epoch_day) -> range in `groups`.
    buckets: FxHashMap<(u32, i32), (u32, u32)>,
    /// Ranges in `entries`, one per (pattern, stop_sequence).
    groups: Vec<(u32, u32)>,
    entries: Vec<PatternDep>,
}

impl PatternIndex {
    pub fn build(departures: &[Departure], ranges: &HashMap<(u32, i32), (u32, u32)>) -> Self {
        let mut index = PatternIndex::default();
        index.entries.reserve_exact(departures.len());

        // Walk buckets in storage order so neighbours stay close in memory.
        let mut ordered: Vec<_> = ranges.iter().map(|(&k, &r)| (r, k)).collect();
        ordered.sort_unstable();

        let mut ids: Vec<u32> = Vec::new();
        for ((start, len), key) in ordered {
            let group_of = |i: u32| {
                let d = &departures[i as usize];
                (d.pattern_idx, d.stop_sequence)
            };
            ids.clear();
            ids.extend(start..start + len);
            ids.sort_unstable_by_key(|&i| (group_of(i), departures[i as usize].departs_at, i));

            let first_group = index.groups.len() as u32;
            for group in ids.chunk_by(|&a, &b| group_of(a) == group_of(b)) {
                let from = index.entries.len() as u32;
                index.entries.extend(group.iter().map(|&i| PatternDep {
                    departs_at: departures[i as usize].departs_at,
                    dep: i,
                }));
                index.groups.push((from, index.entries.len() as u32));
            }
            index
                .buckets
                .insert(key, (first_group, index.groups.len() as u32));
        }
        index.groups.shrink_to_fit();
        index
    }

    /// The departure groups at one stop on one day, each sorted by time.
    pub fn groups_at(&self, stop_idx: u32, epoch_day: i32) -> impl Iterator<Item = &[PatternDep]> {
        let (a, b) = self.buckets.get(&(stop_idx, epoch_day)).copied().unwrap_or((0, 0));
        self.groups[a as usize..b as usize]
            .iter()
            .map(|&(s, e)| &self.entries[s as usize..e as usize])
    }
}
