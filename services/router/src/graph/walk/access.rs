// Terminal access only. These legs never become links between components.
use super::*;
type Pt = [f64; 2];

struct Feature {
    envelope: AABB<Pt>,
    id: usize,
}
impl RTreeObject for Feature {
    type Envelope = AABB<Pt>;
    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

pub(super) struct Index {
    tree: RTree<Feature>,
    doors: RTree<Feature>,
    limits: Vec<f64>,
    xy: Vec<Pt>,
    offsets: Vec<u32>,
    kind: Vec<u8>,
    #[allow(dead_code)]
    lateral: Vec<u8>,
}

fn cross(a: Pt, b: Pt, p: Pt) -> f64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

fn touches(a: Pt, b: Pt, p: Pt, q: Pt, margin: f64) -> bool {
    if cross(a, b, p) * cross(a, b, q) < 0. && cross(p, q, a) * cross(p, q, b) < 0. {
        return true;
    }
    let d = margin * margin;
    proj(a, b, p).1 <= d || proj(a, b, q).1 <= d || proj(p, q, a).1 <= d || proj(p, q, b).1 <= d
}

fn inside(ring: &[Pt], p: Pt) -> bool {
    let mut odd = false;
    for e in ring.windows(2) {
        let (a, b) = (e[0], e[1]);
        if (a[1] > p[1]) != (b[1] > p[1])
            && p[0] < a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1])
        {
            odd = !odd;
        }
    }
    odd
}

impl Index {
    pub(super) fn load(d: &Path, edges: usize) -> Option<Self> {
        if !d.join("access_offsets.bin").is_file() {
            tracing::warn!("WALK_ACCESS no barrier index, exact paths only");
            return None;
        }
        let offsets = u32s(d, "access_offsets");
        let kind = raw(d, "access_kind");
        let lateral = raw(d, "access_lateral");
        let mut xy = Vec::new();
        let coords = f64s(d, "access_xy");
        assert!(coords.len() % 2 == 0 && coords.iter().all(|v| v.is_finite()));
        xy.extend(coords.chunks_exact(2).map(|p| [p[0], p[1]]));
        drop(coords);
        assert_eq!(offsets.len(), kind.len() + 1);
        assert_eq!(lateral.len(), edges);
        assert_eq!(offsets[0], 0);
        assert_eq!(*offsets.last().unwrap() as usize, xy.len());
        let tree = RTree::bulk_load(
            offsets
                .windows(2)
                .enumerate()
                .map(|(id, w)| {
                    let pts = &xy[w[0] as usize..w[1] as usize];
                    assert!(pts.len() >= 2 && kind[id] <= 5);
                    if matches!(kind[id], 1 | 2 | 4) {
                        assert!(pts.len() >= 4 && pts.first() == pts.last());
                    }
                    let mut lo = pts[0];
                    let mut hi = lo;
                    for p in pts {
                        for i in 0..2 {
                            lo[i] = lo[i].min(p[i]);
                            hi[i] = hi[i].max(p[i]);
                        }
                    }
                    Feature {
                        id,
                        envelope: AABB::from_corners(lo, hi),
                    }
                })
                .collect(),
        );
        let data = f64s(d, "access_doors");
        assert!(data.len() % 3 == 0 && data.iter().all(|x| x.is_finite()));
        let mut limits = Vec::new();
        let doors = RTree::bulk_load(
            data.chunks_exact(3)
                .enumerate()
                .map(|(id, p)| {
                    limits.push(p[2]);
                    Feature {
                        id,
                        envelope: AABB::from_point([p[0], p[1]]),
                    }
                })
                .collect(),
        );
        Some(Self {
            tree,
            doors,
            limits,
            xy,
            offsets,
            kind,
            lateral,
        })
    }

    pub(super) fn public_walk(&self, p: Pt, q: Pt) -> bool {
        let area = AABB::from_corners(
            [p[0].min(q[0])-1., p[1].min(q[1])-1.],
            [p[0].max(q[0])+1., p[1].max(q[1])+1.]);
        let mut public = false;
        for f in self.tree.locate_in_envelope_intersecting(&area) {
            let i = f.id;
            let k = self.kind[i];
            let pts = &self.xy[self.offsets[i] as usize..self.offsets[i+1] as usize];
            let margin = if matches!(k,3|5) { 1. } else { 0.02 };
            let hit = pts.windows(2).any(|e| touches(p,q,e[0],e[1],margin));
            if k == 2 {
                public |= !hit && inside(pts,p) && inside(pts,q);
            } else if hit || (matches!(k,1|4) && (inside(pts,p) || inside(pts,q))) {
                return false;
            }
        }
        public
    }

    pub(super) fn crosses_hard(&self, p: Pt, q: Pt) -> bool {
        let area = AABB::from_corners(
            [p[0].min(q[0]) - 1., p[1].min(q[1]) - 1.],
            [p[0].max(q[0]) + 1., p[1].max(q[1]) + 1.],
        );
        self.tree.locate_in_envelope_intersecting(&area).any(|f| {
            let i = f.id;
            self.kind[i] == 3 && self.xy[self.offsets[i] as usize..self.offsets[i + 1] as usize]
                .windows(2).any(|e| touches(p, q, e[0], e[1], 1.))
        })
    }

    pub(super) fn terminal(&self, p: Pt, s: Snap, stop: bool) -> Result<bool, &'static str> {
        let mut limit = WalkGraph::snap_limit(stop);
        let near = AABB::from_corners([p[0] - 0.25, p[1] - 0.25], [p[0] + 0.25, p[1] + 0.25]);
        for f in self.doors.locate_in_envelope_intersecting(&near) {
            let x = f.envelope.lower();
            if (x[0] - p[0]).hypot(x[1] - p[1]) <= 0.25 {
                limit = limit.min(self.limits[f.id]);
            }
        }
        if s.dist > limit {
            return Err("distance");
        }
        let q = s.pt;
        let area = AABB::from_corners(
            [p[0].min(q[0]) - 1., p[1].min(q[1]) - 1.],
            [p[0].max(q[0]) + 1., p[1].max(q[1]) + 1.],
        );
        let mut address = false;
        for f in self.tree.locate_in_envelope_intersecting(&area) {
            let i = f.id;
            let k = self.kind[i];
            if k == 2 { continue; }
            let pts = &self.xy[self.offsets[i] as usize..self.offsets[i + 1] as usize];
            let margin = if matches!(k, 3 | 5) { 1. } else { 0.02 };
            let hit = pts.windows(2).any(|e| touches(p, q, e[0], e[1], margin));
            // A map pin on an ordinary street centreline may be placed on
            // a nearby path. Never turn the street into a graph crossing.
            if k == 5 && hit && s.dist <= (if stop { 8. } else { 18. }) && self.lateral[s.edge as usize] != 0
                && !pts.windows(2).any(|e| {
                    let side = |a: Pt, b: Pt, c: Pt| (b[0]-a[0])*(c[1]-a[1]) - (b[1]-a[1])*(c[0]-a[0]);
                    side(e[0],e[1],p) * side(e[0],e[1],q) < 0.
                        && side(p,q,e[0]) * side(p,q,e[1]) <= 0.
                        && proj(e[0],e[1],p).1 > 1.
                })
            {
                address = true;
                continue;
            }
            if k == 4 && !stop && inside(pts, p) && !inside(pts, q) {
                address = true;
                continue;
            }
            if hit || ((k == 1 || k == 4) && inside(pts, p)) {
                return Err("barrier");
            }
        }
        Ok(address)
    }
}

// Cached geometry only covers the path. Each request has its own access legs.
pub(super) fn geometry(core: &[[f64; 2]], a: Pt, da: f64, b: Pt, db: f64) -> Vec<Pt> {
    let mut out = Vec::with_capacity(core.len() + 2);
    if da > ON_PATH_M {
        out.push(latlon17(a[0], a[1]));
    }
    out.extend_from_slice(core);
    if db > ON_PATH_M {
        out.push(latlon17(b[0], b[1]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn walls_and_interiors() {
        assert!(touches([0., 0.], [2., 0.], [1., -1.], [1., 1.], 0.02));
        assert!(touches([0., 0.], [2., 0.], [2., 0.], [5., 0.], 0.02));
        assert!(!touches([0., 0.], [2., 0.], [0., 1.], [2., 1.], 0.02));
        let ring = [[0., 0.], [2., 0.], [2., 2.], [0., 2.], [0., 0.]];
        assert!(inside(&ring, [1., 1.]));
        assert!(!inside(&ring, [3., 1.]));
    }
}

#[cfg(test)]
#[test]
fn retry_only_with_clear_access() {
    let mut g = super::tests::grid(16);
    let a = [630000., 4835000.5];
    let b = [630010., 4835000.5];
    g.access = Some(Index {
        tree: RTree::bulk_load(vec![Feature { id: 0, envelope: AABB::from_corners(a,b) }]),
        doors: RTree::new(),
        limits: vec![],
        xy: vec![a,b],
        offsets: vec![0,2],
        kind: vec![0],
        lateral: vec![1; g.kind.len()],
    });
    // Horizontal way blocked by wall. Vertical sidewalk is on our side.
    let q = g.resolve([630001.25,4835001.], false).unwrap();
    assert_eq!(q.pt, [630000.,4835001.]);
    assert!(g.resolve([630004.,4835001.], false).is_err());
    assert!(g.resolve([630002.,4835001.], true).is_ok());
}
