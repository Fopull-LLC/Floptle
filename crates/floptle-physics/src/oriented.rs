//! Oriented shape queries: a capsule between any two points and a box at any
//! rotation, swept along a direction or tested where they stand.
//!
//! The upright `capsulecast` and the XY-plane `boxcast` answer for a standing
//! character and a 2D body. A body lying prone, a crawl space, the room above
//! a ledge or a box turned with the craft it rides on is neither, and asking
//! those with an upright shape is the workaround these replace.
//!
//! Every collider answers a signed distance, so the question "how far is this
//! shape from that surface" is the least of the distance over the shape. A
//! capsule's axis is a segment: sampled no farther apart than its radius and
//! refined by golden section around the best sample, which is exact for a
//! convex surface and finds the nearest bump on a terrain. A box is found by
//! projection: from the best of its centre, corners and face centres, step to
//! the surface point nearest, back onto the box, and again, which converges
//! on the closest pair for a convex surface. A sweep marches the shape along
//! its direction by that distance, as `spherecast` marches a sphere.

use floptle_core::math::{Quat, Vec3};

use crate::{AnchoredCollider, BodyHull, ShapeHit};

/// A shape a query sweeps or tests, placed relative to the query's origin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum QueryShape {
    /// Every point within `radius` of the segment from `a` to `b`.
    Capsule { a: Vec3, b: Vec3, radius: f32 },
    /// A box of half-extents `half`, turned by `rot`, centred on the origin.
    Box { half: Vec3, rot: Quat },
}

/// The surface a shape is measured against: its signed distance, and its
/// outward normal.
struct Surface<'a> {
    distance: &'a dyn Fn(Vec3) -> f32,
    normal: &'a dyn Fn(Vec3) -> Vec3,
}

/// How a shape stands against a surface: the signed gap between them, the
/// point of the shape nearest the surface (deepest in it when they overlap),
/// and the surface's own distance at that point.
#[derive(Clone, Copy, Debug)]
struct Gap {
    d: f32,
    at: Vec3,
    raw: f32,
}

/// Most samples along a capsule's axis before refining: a capsule 32 radii
/// long is sampled at every radius, a longer one more sparsely.
const AXIS_SAMPLES: usize = 32;

impl QueryShape {
    /// The farthest the shape reaches from the origin: what a surface has to
    /// come within before the shape can touch it.
    pub fn reach(&self) -> f32 {
        match *self {
            QueryShape::Capsule { a, b, radius } => a.length().max(b.length()) + radius.max(0.0),
            QueryShape::Box { half, .. } => half.abs().length(),
        }
    }

    /// How far the shape reaches in from its surface at the thinnest: the
    /// most a sweep that starts against something lets it off.
    fn inradius(&self) -> f32 {
        match *self {
            QueryShape::Capsule { radius, .. } => radius.max(0.0),
            QueryShape::Box { half, .. } => half.abs().min_element(),
        }
    }

    fn gap(&self, at: Vec3, s: &Surface) -> Gap {
        match *self {
            QueryShape::Capsule { a, b, radius } => capsule_gap(at + a, at + b, radius.max(0.0), s),
            QueryShape::Box { half, rot } => box_gap(at, half.abs(), rot, s),
        }
    }
}

/// The gap between the capsule on segment `a`→`b` and a surface.
fn capsule_gap(a: Vec3, b: Vec3, radius: f32, s: &Surface) -> Gap {
    let f = s.distance;
    let len = a.distance(b);
    if len < 1e-6 {
        let raw = f(a);
        return Gap { d: raw - radius, at: a, raw };
    }
    let n = ((len / radius.max(1e-3)).ceil() as usize).clamp(1, AXIS_SAMPLES);
    let at = |t: f32| a.lerp(b, t);
    let mut best = (0.0f32, f(a));
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let d = f(at(t));
        if d < best.1 {
            best = (t, d);
        }
    }
    // Golden section between the best sample's neighbours.
    let step = 1.0 / n as f32;
    let (mut lo, mut hi) = ((best.0 - step).max(0.0), (best.0 + step).min(1.0));
    for _ in 0..10 {
        let m1 = lo + (hi - lo) * 0.382;
        let m2 = lo + (hi - lo) * 0.618;
        if f(at(m1)) < f(at(m2)) {
            hi = m2;
        } else {
            lo = m1;
        }
    }
    let t = 0.5 * (lo + hi);
    let raw = f(at(t));
    let (t, raw) = if raw < best.1 { (t, raw) } else { best };
    Gap { d: raw - radius, at: at(t), raw }
}

/// The gap between a box (centre `c`, half-extents `half`, turned by `rot`)
/// and a surface.
fn box_gap(c: Vec3, half: Vec3, rot: Quat, s: &Surface) -> Gap {
    let (f, normal) = (s.distance, s.normal);
    let inv = rot.inverse();
    let onto_box = |p: Vec3| c + rot * (inv * (p - c)).clamp(-half, half);
    // Seeds: the box point under the surface point nearest the centre, then
    // the centre, the corners and the face centres. A surface the box sits
    // in reads negative at one of them however it is turned.
    let fc = f(c);
    let mut best = Gap { d: fc, at: c, raw: fc };
    let try_point = |p: Vec3, best: &mut Gap| {
        let d = f(p);
        if d < best.d {
            *best = Gap { d, at: p, raw: d };
        }
    };
    if fc.is_finite() && fc > 0.0 {
        try_point(onto_box(c - normal(c) * fc), &mut best);
    }
    for i in 0..8 {
        let sign = Vec3::new(
            if i & 1 == 0 { -1.0 } else { 1.0 },
            if i & 2 == 0 { -1.0 } else { 1.0 },
            if i & 4 == 0 { -1.0 } else { 1.0 },
        );
        try_point(c + rot * (sign * half), &mut best);
    }
    for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
        for sign in [-1.0f32, 1.0] {
            try_point(c + rot * (axis * half * sign), &mut best);
        }
    }
    // Descent: downhill along the surface's falling direction, kept on the
    // box, with a line search along that path. Stepping by the gap alone
    // crawls when a curved surface is nearly tangent to a face; a line
    // search to the box's far side finds the low point in one go.
    let span = 2.0 * half.length();
    for _ in 0..8 {
        if best.d <= 0.0 || !best.d.is_finite() {
            break;
        }
        let from = best.at;
        let to = onto_box(from - normal(from) * span);
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        const PHI: f32 = 0.618_034;
        for _ in 0..12 {
            let m1 = hi - (hi - lo) * PHI;
            let m2 = lo + (hi - lo) * PHI;
            if f(from.lerp(to, m1)) < f(from.lerp(to, m2)) {
                hi = m2;
            } else {
                lo = m1;
            }
        }
        let before = best.d;
        for p in [from.lerp(to, 0.5 * (lo + hi)), to, onto_box(from - normal(from) * best.d)] {
            try_point(p, &mut best);
        }
        if best.d > before - 1e-5 {
            break;
        }
    }
    // Touching: a thin wall through the middle of the box leaves the
    // projection on the wall's face, which reads zero. A hair past it is
    // inside the wall if the wall goes through the box.
    if best.d >= 0.0 && best.d < 0.01 {
        let past = onto_box(best.at - normal(best.at) * (best.d + 0.01));
        let d = f(past);
        if d < best.d {
            best = Gap { d, at: past, raw: d };
        }
    }
    best
}

/// A collider or a body hull, as a query met it.
#[derive(Clone, Copy)]
enum Met<'a> {
    Collider(&'a AnchoredCollider),
    Hull(&'a BodyHull),
}

impl Met<'_> {
    fn distance(&self, p: Vec3) -> f32 {
        match self {
            Met::Collider(c) => c.distance(p),
            Met::Hull(h) => h.distance(p),
        }
    }
    fn normal(&self, p: Vec3) -> Vec3 {
        match self {
            Met::Collider(c) => c.normal(p),
            Met::Hull(h) => h.normal(p),
        }
    }
    fn eid(&self) -> Option<u32> {
        match self {
            Met::Collider(c) => c.eid,
            Met::Hull(h) => Some(h.eid),
        }
    }
    fn gap(&self, shape: &QueryShape, at: Vec3) -> Gap {
        let distance = |p: Vec3| self.distance(p);
        let normal = |p: Vec3| self.normal(p);
        shape.gap(at, &Surface { distance: &distance, normal: &normal })
    }
}

fn hull_skipped(h: &BodyHull, exclude: &[u32], mask: u32) -> bool {
    exclude.contains(&h.eid) || exclude.contains(&h.owner) || (mask >> h.layer) & 1 == 0
}

/// Sweep `shape`, placed at `origin`, along `dir`; the first thing it
/// touches within `max_dist`, or `None`.
///
/// The same conventions as [`crate::spherecast`]: sensors are passed
/// through, `exclude` and `mask` mean what they mean for a ray, and
/// `skip_start` lets off what the shape starts against (a collider it starts
/// touching is met only once the shape moves into it; a body it starts
/// against is passed through). The hit's `point` is on the surface met, its
/// `normal` that surface's, its `distance` how far the shape travelled.
#[allow(clippy::too_many_arguments)]
pub fn shape_cast(
    colliders: &[AnchoredCollider],
    hulls: &[BodyHull],
    origin: Vec3,
    shape: QueryShape,
    dir: Vec3,
    max_dist: f32,
    exclude: &[u32],
    mask: u32,
    skip_start: bool,
) -> Option<ShapeHit> {
    const SLACK: f32 = 0.05;
    const CLEAR: f32 = 0.03;
    const STEP_MAX: f32 = 1.0;
    const HIT: f32 = 0.02;
    let rd = dir.try_normalize()?;
    let max_dist = max_dist.max(0.0);
    let reach = shape.reach();
    let near: Vec<&AnchoredCollider> = colliders
        .iter()
        .filter(|c| (mask >> c.layer) & 1 == 1 && !c.sensor && !c.eid.is_some_and(|e| exclude.contains(&e)))
        .filter(|c| match c.aabb().map(Ok).or_else(|| c.bounds().map(Err)) {
            Some(Ok((lo, hi))) => {
                let grow = Vec3::splat(reach + SLACK);
                crate::ray_box_span(origin, rd, lo - grow, hi + grow, max_dist).is_some()
            }
            Some(Err((centre, cr))) => {
                let r = cr + reach + SLACK;
                let tc = (centre - origin).dot(rd).clamp(0.0, max_dist);
                (origin + rd * tc - centre).length_squared() <= r * r
            }
            None => true,
        })
        .collect();
    // What each collider lets the shape off, when it starts against it.
    let let_off: Vec<f32> = near
        .iter()
        .map(|c| {
            if !skip_start {
                return 0.0;
            }
            let d0 = Met::Collider(c).gap(&shape, origin).d;
            if d0 < CLEAR { (CLEAR - d0).min(shape.inradius()) } else { 0.0 }
        })
        .collect();
    let live: Vec<&BodyHull> = hulls
        .iter()
        .filter(|h| !hull_skipped(h, exclude, mask))
        .filter(|h| {
            let Some(r) = h.bounding_radius() else { return true };
            let tc = (h.pos - origin).dot(rd).clamp(0.0, max_dist);
            (origin + rd * tc).distance(h.pos) - r - reach <= STEP_MAX * 1.01 + SLACK
        })
        .filter(|h| !(skip_start && Met::Hull(h).gap(&shape, origin).d < CLEAR))
        .collect();
    let mut t = 0.0f32;
    for _ in 0..512 {
        if t > max_dist {
            return None;
        }
        let p = origin + rd * t;
        let mut dmin = f32::MAX;
        let mut best: Option<(Met, Gap)> = None;
        let candidates = near
            .iter()
            .zip(&let_off)
            .map(|(c, off)| (Met::Collider(c), *off))
            .chain(live.iter().map(|h| (Met::Hull(h), 0.0)));
        for (m, off) in candidates {
            // The centre's distance less the reach never overstates the
            // shape's: far off, that is the whole question.
            let lb = m.distance(p) - reach + off;
            if lb.is_nan() || lb >= dmin {
                continue;
            }
            if lb > STEP_MAX {
                dmin = lb;
                best = None;
                continue;
            }
            let g = m.gap(&shape, p);
            let d = g.d + off;
            if d < dmin {
                dmin = d;
                best = Some((m, g));
            }
        }
        if dmin == f32::MAX {
            return None; // nothing testable in range at all
        }
        if dmin < HIT
            && let Some((m, g)) = best
        {
            let n = m.normal(g.at);
            return Some(ShapeHit {
                eid: m.eid(),
                point: (g.at - n * g.raw).into(),
                normal: n.into(),
                distance: t,
            });
        }
        t += dmin.clamp(HIT, STEP_MAX);
    }
    None
}

/// Everything `shape`, placed at `centre`, overlaps: static colliders and
/// body hulls, each once, deepest first.
///
/// A hit's `point` is on the surface overlapped, nearest the part of the
/// shape deepest in it; `normal` is that surface's; `distance` is how deep
/// the shape is in it. `sensors` says whether trigger colliders count.
pub fn shape_overlap(
    colliders: &[AnchoredCollider],
    hulls: &[BodyHull],
    centre: Vec3,
    shape: QueryShape,
    exclude: &[u32],
    mask: u32,
    sensors: bool,
) -> Vec<ShapeHit> {
    let reach = shape.reach();
    let mut out = Vec::new();
    let mut test = |m: Met| {
        // A surface farther from the centre than the shape reaches is not
        // touched, and nor is one whose distance is not a number.
        let lb = m.distance(centre) - reach;
        if lb.is_nan() || lb >= 0.0 {
            return;
        }
        let g = m.gap(&shape, centre);
        if g.d < 0.0 {
            let n = m.normal(g.at);
            out.push(ShapeHit { eid: m.eid(), point: (g.at - n * g.raw).into(), normal: n.into(), distance: -g.d });
        }
    };
    // A collider whose box is farther from the centre than the shape reaches
    // is not touched: skipped before it is asked a distance.
    let reach_box = if reach.is_finite() { Some(reach.max(0.0)) } else { None };
    for c in colliders {
        if (mask >> c.layer) & 1 == 0 || (c.sensor && !sensors) || c.eid.is_some_and(|e| exclude.contains(&e)) {
            continue;
        }
        if let Some(r) = reach_box
            && !c.may_reach(centre, centre, r)
        {
            continue;
        }
        test(Met::Collider(c));
    }
    for h in hulls {
        if !hull_skipped(h, exclude, mask) {
            test(Met::Hull(h));
        }
    }
    out.sort_by(|a, b| b.distance.total_cmp(&a.distance));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::BodyShape;
    use crate::shapes::{BoxShape, CollisionShape, Plane};

    fn floor(y: f32) -> AnchoredCollider {
        AnchoredCollider::world(Box::new(Plane::ground(y)))
    }

    fn block(c: Vec3, half: Vec3) -> AnchoredCollider {
        AnchoredCollider::world(Box::new(BoxShape::new(c, half, Quat::IDENTITY)))
    }

    /// Two boxes as one collider: concave, the way a terrain field or a
    /// mesh is, so its distance along a line can dip twice.
    struct Pair(BoxShape, BoxShape);

    impl CollisionShape for Pair {
        fn distance(&self, p: Vec3) -> f32 {
            self.0.distance(p).min(self.1.distance(p))
        }
        fn normal(&self, p: Vec3) -> Vec3 {
            if self.0.distance(p) < self.1.distance(p) { self.0.normal(p) } else { self.1.normal(p) }
        }
    }

    /// A capsule lying along X is as long as it is: a ledge beyond either
    /// end of an upright capsule's footprint stops it, where the two caps of
    /// an upright cast would sail past.
    #[test]
    fn a_lying_capsule_meets_what_its_length_reaches() {
        // A post at x = 0.8, a little off the line the capsule falls along.
        let cols = vec![block(Vec3::new(0.8, 0.0, 0.0), Vec3::new(0.05, 0.05, 1.0))];
        let shape = QueryShape::Capsule { a: Vec3::new(-1.0, 0.0, 0.0), b: Vec3::new(1.0, 0.0, 0.0), radius: 0.2 };
        let hit = shape_cast(&cols, &[], Vec3::new(0.0, 2.0, 0.0), shape, Vec3::NEG_Y, 5.0, &[], !0, false)
            .expect("the capsule's length lands on the post");
        // Its underside meets the post's top (y = 0.05) after 2 - 0.2 - 0.05.
        assert!((hit.distance - 1.75).abs() < 0.03, "met at {}", hit.distance);
        assert!(hit.normal[1] > 0.9, "on the post's top: {:?}", hit.normal);
        // Upright, the same cast misses: the post is not under its middle.
        let upright = QueryShape::Capsule { a: Vec3::new(0.0, -1.0, 0.0), b: Vec3::new(0.0, 1.0, 0.0), radius: 0.2 };
        let miss = shape_cast(&cols, &[], Vec3::new(0.0, 2.0, 0.0), upright, Vec3::NEG_Y, 5.0, &[], !0, false);
        assert!(miss.is_none(), "upright, nothing is under it: {miss:?}");
    }

    /// The barrel of a long capsule is solid, not two spheres with a gap:
    /// a thin rail under its middle stops it.
    #[test]
    fn a_rail_under_the_middle_of_a_long_capsule_stops_it() {
        let cols = vec![block(Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.02, 0.02, 1.0))];
        let shape = QueryShape::Capsule { a: Vec3::new(-1.5, 0.0, 0.0), b: Vec3::new(1.5, 0.0, 0.0), radius: 0.1 };
        let hit = shape_cast(&cols, &[], Vec3::new(0.0, 1.0, 0.0), shape, Vec3::NEG_Y, 5.0, &[], !0, false)
            .expect("the rail is under the barrel");
        assert!((hit.distance - 0.88).abs() < 0.03, "met at {}", hit.distance);
    }

    #[test]
    fn a_turned_box_sweeps_with_its_corner_first() {
        // A unit box turned 45° about Z falls corner first: its lowest point
        // is √2/2 below its centre rather than 1/2.
        let cols = vec![floor(0.0)];
        let rot = Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
        let shape = QueryShape::Box { half: Vec3::splat(0.5), rot };
        let hit = shape_cast(&cols, &[], Vec3::new(0.0, 3.0, 0.0), shape, Vec3::NEG_Y, 10.0, &[], !0, false)
            .expect("the box lands");
        let want = 3.0 - std::f32::consts::FRAC_1_SQRT_2;
        assert!((hit.distance - want).abs() < 0.03, "corner first: {} vs {want}", hit.distance);
        let square = QueryShape::Box { half: Vec3::splat(0.5), rot: Quat::IDENTITY };
        let flat = shape_cast(&cols, &[], Vec3::new(0.0, 3.0, 0.0), square, Vec3::NEG_Y, 10.0, &[], !0, false)
            .expect("the square box lands");
        assert!((flat.distance - 2.5).abs() < 0.03, "face first: {}", flat.distance);
    }

    #[test]
    fn a_box_resting_on_a_floor_can_slide_along_it_with_ignore_start() {
        let cols = vec![floor(0.0), block(Vec3::new(3.0, 0.5, 0.0), Vec3::new(0.5, 0.5, 2.0))];
        let shape = QueryShape::Box { half: Vec3::new(0.4, 0.3, 0.4), rot: Quat::IDENTITY };
        let at = Vec3::new(0.0, 0.3, 0.0);
        let stuck = shape_cast(&cols, &[], at, shape, Vec3::X, 5.0, &[], !0, false).expect("touching at once");
        assert!(stuck.distance < 0.03, "without ignoreStart the floor stops it at once: {}", stuck.distance);
        let hit = shape_cast(&cols, &[], at, shape, Vec3::X, 5.0, &[], !0, true).expect("meets the wall");
        assert!((hit.distance - 2.1).abs() < 0.04, "slides to the wall: {}", hit.distance);
        assert!(hit.normal[0] < -0.9, "the wall's face: {:?}", hit.normal);
    }

    #[test]
    fn overlaps_report_what_the_shape_is_in_and_not_what_it_clears() {
        let cols = vec![floor(0.0)];
        let lying = QueryShape::Capsule { a: Vec3::new(-1.0, 0.0, 0.0), b: Vec3::new(1.0, 0.0, 0.0), radius: 0.3 };
        let hits = shape_overlap(&cols, &[], Vec3::new(0.0, 0.2, 0.0), lying, &[], !0, true);
        assert_eq!(hits.len(), 1, "a capsule lying 0.1 into the floor overlaps it");
        assert!((hits[0].distance - 0.1).abs() < 0.01, "0.1 deep: {}", hits[0].distance);
        assert!(shape_overlap(&cols, &[], Vec3::new(0.0, 0.35, 0.0), lying, &[], !0, true).is_empty());
        // A box turned 45°: its corner reaches 0.707 below its centre.
        let rot = Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
        let turned = QueryShape::Box { half: Vec3::splat(0.5), rot };
        let deep = shape_overlap(&cols, &[], Vec3::new(0.0, 0.6, 0.0), turned, &[], !0, true);
        assert_eq!(deep.len(), 1, "the corner is in the floor");
        assert!((deep[0].distance - 0.107).abs() < 0.01, "by its corner: {}", deep[0].distance);
        let square = QueryShape::Box { half: Vec3::splat(0.5), rot: Quat::IDENTITY };
        assert!(shape_overlap(&cols, &[], Vec3::new(0.0, 0.6, 0.0), square, &[], !0, true).is_empty());
    }

    #[test]
    fn a_thin_wall_through_a_box_is_an_overlap() {
        // A wall 6 cm thick through a metre box, between its centre and a
        // face: no corner, face centre or centre of the box is inside it,
        // and the box point nearest the centre's nearest wall point is on
        // the wall's face exactly (the numbers are exact in binary), which
        // reads zero: touching. It goes through, so it overlaps.
        let cols = vec![block(Vec3::new(0.28125, 0.0, 0.0), Vec3::new(0.03125, 2.0, 2.0))];
        let shape = QueryShape::Box { half: Vec3::splat(0.5), rot: Quat::IDENTITY };
        let hits = shape_overlap(&cols, &[], Vec3::ZERO, shape, &[], !0, true);
        assert_eq!(hits.len(), 1, "the wall goes through the box");
        // A box resting on a floor touches it the same way, and that is not
        // an overlap: there is nothing to go through.
        let resting = shape_overlap(&[floor(0.0)], &[], Vec3::new(0.0, 0.5, 0.0), shape, &[], !0, true);
        assert!(resting.is_empty(), "resting on the floor is not in it: {resting:?}");
    }

    #[test]
    fn the_box_point_nearest_a_round_obstacle_off_its_face_is_found() {
        // A ball of radius 2 off the box's +X face, level with a point
        // part-way to its +Z edge: the box point nearest it is (0.5, 0, 0.4),
        // inside the face. It reaches 2 cm into the box there; from every
        // corner, face centre and the point under the centre's nearest it
        // reads clear, so only the descent finds it.
        let ball = BodyHull {
            eid: 3,
            owner: 3,
            pos: Vec3::new(2.48, 0.0, 0.4),
            radius: 2.0,
            shape: BodyShape::Sphere,
            up: Vec3::Y,
            layer: 0,
            orient: Quat::IDENTITY,
        };
        let shape = QueryShape::Box { half: Vec3::splat(0.5), rot: Quat::IDENTITY };
        let hits = shape_overlap(&[], &[ball], Vec3::ZERO, shape, &[], !0, true);
        assert_eq!(hits.len(), 1, "the ball reaches into the box");
        let want = 0.02;
        assert!((hits[0].distance - want).abs() < 2e-3, "{} deep, want {want}", hits[0].distance);
    }

    #[test]
    fn a_long_capsule_meets_a_narrow_post_away_from_its_ends() {
        // One concave collider: a wide low block under one half of a lying
        // capsule and a narrow tall post under the other, away from both
        // ends. The axis is nearer the block over most of its length, so a
        // search that only refines toward the lower of a few far-apart
        // readings settles on the block and sinks the capsule through the
        // post onto it.
        let cols = vec![AnchoredCollider::world(Box::new(Pair(
            BoxShape::new(Vec3::new(0.5, 0.15, 0.0), Vec3::new(0.3, 0.15, 1.0), Quat::IDENTITY),
            BoxShape::new(Vec3::new(-0.75, 0.25, 0.0), Vec3::new(0.02, 0.25, 1.0), Quat::IDENTITY),
        )))];
        let shape = QueryShape::Capsule { a: Vec3::new(-1.0, 0.0, 0.0), b: Vec3::new(1.0, 0.0, 0.0), radius: 0.2 };
        let hit = shape_cast(&cols, &[], Vec3::new(0.0, 2.0, 0.0), shape, Vec3::NEG_Y, 5.0, &[], !0, false)
            .expect("lands on the post");
        assert!((hit.distance - 1.3).abs() < 0.03, "on the post's top at 0.5: met at {}", hit.distance);
    }

    #[test]
    fn hulls_are_met_and_ignored_by_owner() {
        let hull = BodyHull {
            eid: 5,
            owner: 9,
            pos: Vec3::new(0.0, 0.0, 0.0),
            radius: 0.5,
            shape: BodyShape::Sphere,
            up: Vec3::Y,
            layer: 0,
            orient: Quat::IDENTITY,
        };
        let shape = QueryShape::Capsule { a: Vec3::new(-0.5, 0.0, 0.0), b: Vec3::new(0.5, 0.0, 0.0), radius: 0.2 };
        let hit = shape_cast(&[], &[hull], Vec3::new(0.0, 3.0, 0.0), shape, Vec3::NEG_Y, 5.0, &[], !0, false)
            .expect("meets the ball");
        assert_eq!(hit.eid, Some(5));
        assert!((hit.distance - 2.3).abs() < 0.03, "met at {}", hit.distance);
        assert!(shape_cast(&[], &[hull], Vec3::new(0.0, 3.0, 0.0), shape, Vec3::NEG_Y, 5.0, &[9], !0, false).is_none());
        assert_eq!(shape_overlap(&[], &[hull], Vec3::ZERO, shape, &[], !0, true).len(), 1);
        assert!(shape_overlap(&[], &[hull], Vec3::ZERO, shape, &[5], !0, true).is_empty());
    }
}
