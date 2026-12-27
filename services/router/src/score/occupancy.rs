use crate::journey::types::{JourneyResponse, ResponseLeg};

pub fn score(j: &JourneyResponse) -> Option<(f64, String)> {
    let levels: Vec<f64> = j.legs.iter().filter_map(|l| match l {
        ResponseLeg::Transit(t) => t.occupancy.as_ref().map(|o| o.level as f64),
        _ => None,
    }).collect();
    if levels.is_empty() { return None; }
    let avg = levels.iter().sum::<f64>() / levels.len() as f64;
    Some((100.0 - avg * 20.0, format!("avg crowding {:.1}/5", avg)))
}