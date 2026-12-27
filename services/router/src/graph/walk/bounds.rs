//! Lower bounds in physical metres, independent of the search cost function.
//! Each coordinate is feasible if its change across every edge is at most
//! that edge's stored length. The triangle inequality then holds on any path,
//! including paths with turns, stairs, shelters and non-geometric shortcuts.
use super::{Snap, WalkGraph};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

const UNITS: f64 = 10.0; // decimetres, rounded down on every edge
const AXES: usize = 4; // east, north and the two diagonals

impl WalkGraph {
    pub(super) fn build_bounds(&self) -> Vec<[i32; AXES]> {
        if self.length.iter().any(|x| !x.is_finite() || *x < 0.0) {
            return Vec::new();
        }
        let mut labels: Vec<_> = self
            .nxy
            .iter()
            .map(|&[x, y]| {
                let diag = std::f64::consts::FRAC_1_SQRT_2;
                [x, y, (x + y) * diag, (x - y) * diag].map(|v| (v * UNITS) as i32)
            })
            .collect();

        // Repair only violated constraints. A plain geographic chord is
        // unsafe on, for example, a short edge between station platforms.
        let mut heap = BinaryHeap::new();
        for axis in 0..AXES {
            for (e, &len) in self.length.iter().enumerate() {
                let u = self.u[e] as usize;
                let v = self.v[e] as usize;
                let (a, b) = if labels[u][axis] <= labels[v][axis] {
                    (u, v)
                } else {
                    (v, u)
                };
                let cost = (len as f64 * UNITS) as i32;
                let bound = labels[a][axis].saturating_add(cost);
                if bound < labels[b][axis] {
                    labels[b][axis] = bound;
                    heap.push(Reverse((bound, b)));
                }
            }
            while let Some(Reverse((d, u))) = heap.pop() {
                if d != labels[u][axis] {
                    continue;
                }
                for i in self.adj_ptr[u]..self.adj_ptr[u + 1] {
                    let (v, e) = self.adj[i as usize];
                    let bound = d.saturating_add((self.length[e as usize] as f64 * UNITS) as i32);
                    let value = &mut labels[v as usize][axis];
                    if bound < *value {
                        *value = bound;
                        heap.push(Reverse((bound, v as usize)));
                    }
                }
            }
        }
        labels
    }

    pub(super) fn lower_metres(&self, a: Snap, b: Snap) -> f64 {
        if self.bounds.is_empty()
            || !(0.0..=1.0).contains(&a.frac)
            || !(0.0..=1.0).contains(&b.frac)
        {
            return 0.0;
        }
        let ends = |s: Snap| {
            let e = s.edge as usize;
            let len = self.length[e] as f64;
            [(self.u[e], s.frac * len), (self.v[e], (1.0 - s.frac) * len)]
        };
        // The same-edge path may reach neither endpoint.
        let mut best = if a.edge == b.edge {
            (a.frac - b.frac).abs() * self.length[a.edge as usize] as f64
        } else {
            f64::INFINITY
        };
        for (u, from) in ends(a) {
            for (v, to) in ends(b) {
                let x = self.bounds[u as usize];
                let y = self.bounds[v as usize];
                let delta = (0..AXES).map(|k| x[k].abs_diff(y[k])).max().unwrap_or(0);
                best = best.min(from + delta as f64 / UNITS + to);
            }
        }
        // Leave a metre for roundoff at partial edges, summation and detour
        // conversion. Non-finite inputs never justify pruning.
        let metres = best + a.dist + b.dist;
        if metres.is_finite() {
            (metres - 1.0).max(0.0)
        } else {
            0.0
        }
    }
}
