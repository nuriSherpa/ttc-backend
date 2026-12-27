use crate::context::loader::UserPrefs;
use crate::graph::Graph;
use crate::graph::transfer_table::effective_seconds;

/// Footpaths out of `stop_idx` as (target stop, arrival). Lazy: no allocation,
/// and no copy of the arrival array. The caller keeps the ones that improve.
pub fn same_station_transfers<'a>(
    graph: &'a Graph,
    stop_idx: u32,
    arrival_s: u32,
    user: &'a UserPrefs,
    weather_multiplier: f32,
) -> impl Iterator<Item = (u32, u32)> + 'a {
    graph.transfer_table.from[stop_idx as usize]
        .iter()
        .filter_map(move |entry| {
            // Wheelchair users can't transfer onto a stop marked not accessible
            // (GTFS wheelchair_boarding = 2). Unknown (0/None) is allowed.
            if user.wheelchair_mode
                && graph.stops[entry.to as usize].wheelchair_boarding == Some(2)
            {
                return None;
            }
            // None when the transfer is too long or has no usable path.
            let walk_s = effective_seconds(entry, user, weather_multiplier)?;
            Some((entry.to, arrival_s + walk_s))
        })
}