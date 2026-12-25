//! Contacts between moving things: compounds and dynamic bodies, any pair of
//! them. Run once per step, after every body and compound has taken its own
//! step against the static world. Crates stack, a character pushes a crate,
//! and two enemies shoulder each other aside; a layer matrix row that leaves
//! the other layer out, or `ignore_pair`, lets a pair pass through.
//!
//! **Each side is pushed only if it resolves against the other.** A side is
//! pushed when it can move and its layer-matrix row includes the other's layer.
//! A driven body (the rollback driver steps it one tick at a time) and an
//! anchored compound never move here. Their trajectories stay exactly what
//! stepping them alone produces, which is what rollback replays depend on. The
//! other side still gets pushed off them. See ADR-0026.
//!
//! Shapes meet the way the static solver meets a collider: each side's sample
//! spheres are tested against the other side's exact signed distance, and each
//! penetrating sample gets a positional correction and an impulse through both
//! sides' inverse mass and inertia, so an off-centre hit spins both.

use floptle_core::math::{Mat3, Quat, Vec3};

use crate::body::BodyShape;
use crate::compound::{CompoundContact, ContactPeer, ShapeGeom};
use crate::world::PhysicsWorld;

#[cfg(test)]
thread_local! {
    /// (part, part) pairs the pair pass compared. Test-only.
    pub(crate) static PAIR_SOLID_TESTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Compare every part of one side with every part of the other, as the
    /// pass did before it culled: the reference it is tested against.
    /// Test-only.
    pub(crate) static REFERENCE_PAIRS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Keep only the parts of `mine` whose bounding sphere reaches the box round
/// every part of `other`, in their order. A rounding allowance keeps any
/// part whose sphere might touch one in `other`.
fn cull_to_reach(mine: &mut Vec<(usize, Solid)>, other: &[(usize, Solid)]) {
    #[cfg(test)]
    if REFERENCE_PAIRS.with(|r| r.get()) {
        return;
    }
    if mine.len() < 2 && other.len() < 2 {
        return;
    }
    let (mut lo, mut hi) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
    for (_, s) in other {
        let (c, r) = s.bound();
        lo = lo.min(c - Vec3::splat(r));
        hi = hi.max(c + Vec3::splat(r));
    }
    mine.retain(|(_, s)| {
        let (c, r) = s.bound();
        let gap = (lo - c).max(c - hi).max(Vec3::ZERO).length();
        // NaN bounds keep the part, as the loop's own test would decide it.
        #[allow(clippy::neg_cmp_op_on_partial_ord)]
        let keep = !(gap > r * 1.001 + 1e-3);
        keep
    });
}

/// Scale a correction down to what is left of `budget`, and take its length off
/// the budget.
///
/// The budget never goes below zero. Scaling a correction to the budget and
/// subtracting its length can land a hair under zero from rounding, and a
/// negative budget turns the next correction round: `d * budget / |d|` points
/// backwards, its deficit doubles the budget's, and a few contacts later one
/// step has flipped a vessel or thrown it metres.
pub(crate) fn spend(d: Vec3, budget: &mut f32) -> Vec3 {
    let have = budget.max(0.0);
    let len = d.length();
    let d = if len > have { d * (have / len.max(1e-9)) } else { d };
    *budget = (have - d.length()).max(0.0);
    d
}

/// One shape in world space, with an exact signed distance.
#[allow(clippy::large_enum_variant)] // a hull is a value, like its body's shape
#[derive(Clone, Copy, Debug)]
enum Solid {
    Sphere { c: Vec3, r: f32 },
    Capsule { a: Vec3, b: Vec3, r: f32 },
    Box { c: Vec3, rot: Quat, half: Vec3 },
    Poly { c: Vec3, rot: Quat, outline: floptle_core::outline::Outline, half_depth: f32 },
    /// A hull about `c` (its body's origin), turned by `rot`.
    Hull { c: Vec3, rot: Quat, hull: crate::hull::Hull },
}

impl Solid {
    fn distance(&self, p: Vec3) -> f32 {
        match *self {
            Solid::Sphere { c, r } => (p - c).length() - r,
            Solid::Capsule { a, b, r } => {
                let ab = b - a;
                let t = ((p - a).dot(ab) / ab.length_squared().max(1e-12)).clamp(0.0, 1.0);
                (p - (a + ab * t)).length() - r
            }
            Solid::Box { c, rot, half } => {
                let q = (rot.conjugate() * (p - c)).abs() - half;
                q.max(Vec3::ZERO).length() + q.max_element().min(0.0)
            }
            Solid::Poly { c, rot, outline, half_depth } => {
                let d = rot.conjugate() * (p - c);
                crate::world::extrude(outline.distance(d.x, d.y), d.z, half_depth)
            }
            Solid::Hull { c, rot, ref hull } => hull.distance(rot.conjugate() * (p - c)),
        }
    }

    /// Outward normal at `p`, by central differences, or `None` where the
    /// field is flat (the exact centre of a sphere).
    fn normal(&self, p: Vec3) -> Option<Vec3> {
        const E: f32 = 1e-3;
        let n = Vec3::new(
            self.distance(p + Vec3::X * E) - self.distance(p - Vec3::X * E),
            self.distance(p + Vec3::Y * E) - self.distance(p - Vec3::Y * E),
            self.distance(p + Vec3::Z * E) - self.distance(p - Vec3::Z * E),
        );
        n.try_normalize()
    }

    /// The corners in the XY plane, counter-clockwise, of a box or outline
    /// turned only about Z: what two 2D bodies meet with.
    fn flat_corners(&self) -> Option<Vec<[f32; 2]>> {
        let flat = |rot: Quat| (rot * Vec3::Z).z > 0.9999;
        match *self {
            Solid::Box { c, rot, half } if flat(rot) => Some(
                [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
                    .iter()
                    .map(|&(sx, sy)| {
                        let p = c + rot * Vec3::new(sx * half.x, sy * half.y, 0.0);
                        [p.x, p.y]
                    })
                    .collect(),
            ),
            Solid::Poly { c, rot, outline, .. } if flat(rot) => Some(
                outline
                    .points()
                    .iter()
                    .map(|q| {
                        let p = c + rot * Vec3::new(q[0], q[1], 0.0);
                        [p.x, p.y]
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    fn centre(&self) -> Vec3 {
        match *self {
            Solid::Sphere { c, .. } | Solid::Box { c, .. } | Solid::Poly { c, .. } => c,
            Solid::Capsule { a, b, .. } => (a + b) * 0.5,
            Solid::Hull { c, rot, ref hull } => c + rot * hull.centroid(),
        }
    }

    fn bound(&self) -> (Vec3, f32) {
        match *self {
            Solid::Sphere { c, r } => (c, r),
            Solid::Capsule { a, b, r } => ((a + b) * 0.5, (b - a).length() * 0.5 + r),
            Solid::Box { c, half, .. } => (c, half.length()),
            Solid::Poly { c, outline, half_depth, .. } => (c, outline.reach().hypot(half_depth)),
            Solid::Hull { c, ref hull, .. } => (c, hull.reach_from(Vec3::ZERO)),
        }
    }

    /// Sample centres tested against `other`, how many, and the radius around
    /// each. A sphere is its centre and a capsule its two end centres plus the
    /// point of its axis nearest `other`, so two capsules crossing mid-length
    /// still meet. A box is its 3×3×3 lattice: corners, edge midpoints, face
    /// centres and centre. Corners alone are what the static solver uses, and
    /// they miss two equal boxes meeting face to face: every corner then sits
    /// exactly on the other box's edge, at distance zero.
    fn samples(&self, other: &Solid) -> ([Vec3; 27], usize, f32) {
        let mut out = [self.centre(); 27];
        match *self {
            Solid::Sphere { c, r } => {
                out[0] = c;
                (out, 1, r)
            }
            Solid::Capsule { a, b, r } => {
                out[0] = a;
                out[1] = b;
                let d_at = |t: f32| other.distance(a.lerp(b, t));
                let mut best = (0.0f32, d_at(0.0));
                for i in 1..=8 {
                    let t = i as f32 / 8.0;
                    let d = d_at(t);
                    if d < best.1 {
                        best = (t, d);
                    }
                }
                if best.0 > 0.0 && best.0 < 1.0 {
                    out[2] = a.lerp(b, best.0);
                    (out, 3, r)
                } else {
                    (out, 2, r)
                }
            }
            Solid::Box { c, rot, half } => {
                let mut n = 0;
                for &sx in &[-1.0f32, 0.0, 1.0] {
                    for &sy in &[-1.0f32, 0.0, 1.0] {
                        for &sz in &[-1.0f32, 0.0, 1.0] {
                            out[n] = c + rot * Vec3::new(sx * half.x, sy * half.y, sz * half.z);
                            n += 1;
                        }
                    }
                }
                (out, 27, 0.0)
            }
            // Corners, edge midpoints and centre, in its plane: what the
            // static solver samples, which is enough for an outline because
            // nothing it meets here is thinner than its depth.
            Solid::Poly { c, rot, outline, .. } => {
                let pts = outline.points();
                let n = pts.len();
                for (i, q) in pts.iter().enumerate() {
                    let next = pts[(i + 1) % n];
                    out[2 * i] = c + rot * Vec3::new(q[0], q[1], 0.0);
                    out[2 * i + 1] = c + rot * Vec3::new((q[0] + next[0]) * 0.5, (q[1] + next[1]) * 0.5, 0.0);
                }
                out[2 * n] = c;
                (out, 2 * n + 1, 0.0)
            }
            // Its corners, its centroid, and where the centroid falls on each
            // face while the room lasts: corners alone miss two hulls meeting
            // face to face, like two boxes'.
            Solid::Hull { c, rot, ref hull } => {
                let mut n = 0;
                for v in hull.verts() {
                    out[n] = c + rot * *v;
                    n += 1;
                }
                let mid = hull.centroid();
                out[n] = c + rot * mid;
                n += 1;
                for (nrm, off) in hull.planes() {
                    if n == out.len() {
                        break;
                    }
                    let foot = mid - nrm * (nrm.dot(mid) - off);
                    if hull.planes().all(|(m, o)| m.dot(foot) - o < 1e-4) {
                        out[n] = c + rot * foot;
                        n += 1;
                    }
                }
                (out, n, 0.0)
            }
        }
    }
}

/// Where two convex outlines in the XY plane overlap: contact points, the
/// normal from B towards A, and how deep each point is along it.
///
/// One normal for the pair, the axis along which they overlap least
/// (separating axes), and every corner of either inside the other pushed out
/// along it. Testing each corner against the nearest face instead gave a box
/// resting square on an equal box a sideways push from any corner that had
/// drifted a hair past the edge below, and a tower of three shook itself down
/// within seconds.
fn flat_contacts(a: &[[f32; 2]], b: &[[f32; 2]], z: f32) -> Vec<(Vec3, Vec3, f32)> {
    let axes = |p: &[[f32; 2]]| -> Vec<[f32; 2]> {
        (0..p.len())
            .filter_map(|i| {
                let (q, r) = (p[i], p[(i + 1) % p.len()]);
                let (ex, ey) = (r[0] - q[0], r[1] - q[1]);
                let len = ex.hypot(ey);
                (len > 1e-9).then_some([ey / len, -ex / len])
            })
            .collect()
    };
    let span = |p: &[[f32; 2]], n: [f32; 2]| {
        p.iter().map(|q| q[0] * n[0] + q[1] * n[1]).fold((f32::MAX, f32::MIN), |(lo, hi), d| (lo.min(d), hi.max(d)))
    };
    let mut best: Option<([f32; 2], f32)> = None;
    for n in axes(a).into_iter().chain(axes(b)) {
        let (a_lo, a_hi) = span(a, n);
        let (b_lo, b_hi) = span(b, n);
        let overlap = (a_hi - b_lo).min(b_hi - a_lo);
        if overlap <= 0.0 {
            return Vec::new();
        }
        if best.is_none_or(|(_, o)| overlap < o) {
            // Pointing from B towards A.
            let ca = (a_lo + a_hi) * 0.5;
            let cb = (b_lo + b_hi) * 0.5;
            let n = if ca >= cb { n } else { [-n[0], -n[1]] };
            best = Some((n, overlap));
        }
    }
    let Some((n, overlap)) = best else { return Vec::new() };
    let (_, b_top) = span(b, n);
    let (a_bottom, _) = span(a, n);
    let inside = |p: [f32; 2], poly: &[[f32; 2]]| {
        (0..poly.len()).all(|i| {
            let (q, r) = (poly[i], poly[(i + 1) % poly.len()]);
            (r[0] - q[0]) * (p[1] - q[1]) - (r[1] - q[1]) * (p[0] - q[0]) >= -1e-4
        })
    };
    let nv = Vec3::new(n[0], n[1], 0.0);
    let mut out = Vec::new();
    for &v in a {
        if inside(v, b) {
            let depth = (b_top - (v[0] * n[0] + v[1] * n[1])).clamp(0.0, overlap);
            out.push((Vec3::new(v[0], v[1], z), nv, depth));
        }
    }
    for &v in b {
        if inside(v, a) {
            let depth = ((v[0] * n[0] + v[1] * n[1]) - a_bottom).clamp(0.0, overlap);
            out.push((Vec3::new(v[0], v[1], z), nv, depth));
        }
    }
    out
}

/// A participant in the pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Body(usize),
    Compound(usize),
}

/// What two sleepers touching each other reported, kept while both sleep:
/// see `PhysicsWorld::resolve_pairs`. Points are relative to the first
/// side's position, so a rebase carries them.
#[derive(Clone, Debug)]
pub(crate) struct SleepingPair {
    owners: (u32, u32),
    rows: Vec<CompoundContact>,
    seen: bool,
}

/// A pair of sides, as a key: `(kind, index)` each, a body 0 and a
/// compound 1.
pub(crate) type PairKey = ((u8, usize), (u8, usize));

impl Side {
    fn key(self) -> (u8, usize) {
        match self {
            Side::Body(i) => (0, i),
            Side::Compound(i) => (1, i),
        }
    }

    fn peer(self) -> ContactPeer {
        match self {
            Side::Body(i) => ContactPeer::Body(i),
            Side::Compound(i) => ContactPeer::Compound(i),
        }
    }
}

/// How far one step may move a participant to separate it, in total, and how
/// far it may turn one. The same budgets the static pass gives a compound: a
/// deep overlap (two craft spawned inside each other) comes apart over a few
/// steps instead of launching both.
const PUSH_BUDGET: f32 = 0.35;
const ROT_BUDGET: f32 = 0.12;

/// Mass properties of one side at the moment of a contact.
struct Inertial {
    inv_mass: f32,
    /// Zero for a plain body: it does not rotate.
    inv_inertia: Mat3,
    pos: Vec3,
    vel: Vec3,
    ang_vel: Vec3,
    restitution: f32,
    friction: f32,
}

impl Inertial {
    fn point_vel(&self, p: Vec3) -> Vec3 {
        self.vel + self.ang_vel.cross(p - self.pos)
    }
    /// Generalised inverse mass along `n` at `p`: `1/m + ((I⁻¹(r×n))×r)·n`.
    fn w(&self, p: Vec3, n: Vec3) -> f32 {
        let r = p - self.pos;
        self.inv_mass + (self.inv_inertia * r.cross(n)).cross(r).dot(n)
    }
}

impl PhysicsWorld {
    /// A side that lives in the XY plane: a 2D body.
    fn pair_flat(&self, s: Side) -> bool {
        match s {
            Side::Body(i) => self.bodies[i].lock_pos[2],
            Side::Compound(_) => false,
        }
    }

    fn pair_side_can_move(&self, s: Side) -> bool {
        match s {
            Side::Body(i) => !self.bodies[i].driven,
            Side::Compound(i) => !self.compounds[i].anchored,
        }
    }

    fn side_asleep(&self, s: Side) -> bool {
        match s {
            Side::Body(i) => self.bodies[i].asleep,
            Side::Compound(i) => self.compounds[i].asleep,
        }
    }

    fn side_pos(&self, s: Side) -> Vec3 {
        match s {
            Side::Body(i) => self.bodies[i].pos,
            Side::Compound(i) => self.compounds[i].pos,
        }
    }

    fn pair_owner(&self, s: Side) -> u32 {
        match s {
            Side::Body(i) => self.bodies[i].owner,
            Side::Compound(i) => self.compounds[i].owner,
        }
    }

    fn pair_layer(&self, s: Side) -> u8 {
        match s {
            Side::Body(i) => self.bodies[i].layer,
            Side::Compound(i) => self.compounds[i].layer,
        }
    }

    /// World-space solids of one side, current pose. A compound's carry the
    /// index of the shape they came from.
    fn pair_solids(&self, s: Side, out: &mut Vec<(usize, Solid)>) {
        out.clear();
        match s {
            Side::Body(i) => {
                let b = &self.bodies[i];
                let solid = match b.shape {
                    BodyShape::Sphere => Solid::Sphere { c: b.pos, r: b.radius },
                    BodyShape::Capsule { half_height } => Solid::Capsule {
                        a: b.pos - b.up * half_height,
                        b: b.pos + b.up * half_height,
                        r: b.radius,
                    },
                    BodyShape::Box { half } => Solid::Box { c: b.pos, rot: b.orient, half },
                    BodyShape::Polygon { outline, half_depth } => {
                        Solid::Poly { c: b.pos, rot: b.orient, outline, half_depth }
                    }
                    BodyShape::Hull(hull) => Solid::Hull { c: b.pos, rot: b.orient, hull },
                };
                out.push((0, solid));
            }
            Side::Compound(ci) => {
                let c = &self.compounds[ci];
                for (si, s) in c.shapes.iter().enumerate() {
                    let centre = c.shape_center(si);
                    let rot = c.orient * s.rot;
                    let solid = match s.geom {
                        ShapeGeom::Sphere { radius } => Solid::Sphere { c: centre, r: radius },
                        ShapeGeom::Capsule { radius, half_height } => {
                            let axis = rot * Vec3::Y;
                            Solid::Capsule {
                                a: centre - axis * half_height,
                                b: centre + axis * half_height,
                                r: radius,
                            }
                        }
                        ShapeGeom::Box { half } => Solid::Box { c: centre, rot, half },
                    };
                    out.push((si, solid));
                }
            }
        }
    }

    /// A sphere around everything the side could touch.
    fn pair_bound(&self, s: Side, scratch: &mut Vec<(usize, Solid)>) -> (Vec3, f32) {
        self.pair_solids(s, scratch);
        let centre = match s {
            Side::Body(i) => self.bodies[i].pos,
            Side::Compound(i) => self.compounds[i].pos,
        };
        let reach = scratch
            .iter()
            .map(|(_, sol)| {
                let (c, r) = sol.bound();
                (c - centre).length() + r
            })
            .fold(0.0f32, f32::max);
        (centre, reach)
    }

    fn pair_inertial(&self, s: Side, moves: bool) -> Inertial {
        match s {
            Side::Body(i) => {
                let b = &self.bodies[i];
                Inertial {
                    inv_mass: if moves { 1.0 / b.mass.max(1e-4) } else { 0.0 },
                    // Zero for a body that does not rotate: it is pushed,
                    // never spun.
                    inv_inertia: if moves { b.world_inv_inertia() } else { Mat3::ZERO },
                    pos: b.com(),
                    vel: b.vel,
                    ang_vel: b.ang_vel,
                    restitution: b.restitution,
                    friction: b.friction,
                }
            }
            Side::Compound(i) => {
                let c = &self.compounds[i];
                Inertial {
                    inv_mass: if moves { 1.0 / c.mass.max(1e-4) } else { 0.0 },
                    inv_inertia: if moves { c.world_inv_inertia() } else { Mat3::ZERO },
                    pos: c.pos,
                    vel: c.vel,
                    ang_vel: c.ang_vel,
                    restitution: c.restitution,
                    friction: c.friction,
                }
            }
        }
    }

    /// Move one side by a positional correction and a velocity impulse, both
    /// applied at `p`. `budget` is what is left of this step's push and turn.
    fn pair_apply(
        &mut self,
        s: Side,
        p: Vec3,
        shift: Vec3,
        impulse: Vec3,
        budget: &mut (f32, f32),
    ) {
        match s {
            Side::Body(i) => {
                let b = &mut self.bodies[i];
                let inv_m = 1.0 / b.mass.max(1e-4);
                let mut d = spend(shift * inv_m, &mut budget.0);
                let mut dv = impulse * inv_m;
                for (axis, locked) in b.lock_pos.into_iter().enumerate() {
                    if locked {
                        crate::body::set_axis(&mut d, axis, 0.0);
                        crate::body::set_axis(&mut dv, axis, 0.0);
                    }
                }
                b.pos += d;
                b.vel += dv;
                // The push out moves a body without turning it; only the
                // impulse spins it. Turning on the push as well made a box
                // resting on two corners tilt a hair toward whichever was
                // resolved first, every step, and a stack walked sideways.
                if b.rotates {
                    let inv_i = b.world_inv_inertia();
                    let r = p - b.com();
                    b.ang_vel += b.free_spin(inv_i * r.cross(impulse));
                }
                if (d.length_squared() > 1e-12 || dv.length_squared() > 1e-12) && b.asleep {
                    b.wake_for(crate::body::WakeReason::Contact);
                }
            }
            Side::Compound(i) => {
                let c = &mut self.compounds[i];
                let inv_m = 1.0 / c.mass.max(1e-4);
                let inv_i = c.world_inv_inertia();
                let r = p - c.pos;
                if c.asleep {
                    // A sleeping craft holds still under what merely rests on
                    // it (a crate on its deck presses a little every step);
                    // a blow that would really move it wakes it.
                    let dv = impulse * inv_m + (inv_i * r.cross(impulse)).cross(r);
                    if dv.length_squared() < crate::SLEEP_LINEAR_SPEED * crate::SLEEP_LINEAR_SPEED {
                        return;
                    }
                    c.wake(crate::body::WakeReason::Contact);
                }
                let d = spend(shift * inv_m, &mut budget.0);
                c.pos += d;
                let rot = spend(inv_i * r.cross(shift), &mut budget.1);
                if rot.length_squared() > 1e-14 {
                    c.orient = (Quat::from_scaled_axis(rot) * c.orient).normalize();
                }
                c.vel += impulse * inv_m;
                c.ang_vel += inv_i * r.cross(impulse);
            }
        }
    }

    fn pair_mark_grounded(&mut self, s: Side, n: Vec3) {
        let pos = match s {
            Side::Body(i) => self.bodies[i].pos,
            Side::Compound(i) => self.compounds[i].pos,
        };
        let g = self.gravity.accel_at(pos, &self.colliders);
        let Some(up) = (-g).try_normalize() else { return };
        if n.dot(up) <= 0.5 {
            return;
        }
        match s {
            Side::Body(i) => {
                let b = &mut self.bodies[i];
                b.grounded = true;
                b.ground_normal = Some(n);
            }
            Side::Compound(i) => self.compounds[i].grounded = true,
        }
    }

    /// Resolve every compound-vs-compound and compound-vs-body overlap left
    /// after this step's solo moves. Contacts are reported through
    /// `compound_contacts`, one row per compound side, naming the other side
    /// as its peer.
    pub(crate) fn resolve_pairs(&mut self) {
        let mut sides: Vec<Side> = Vec::new();
        for (ci, c) in self.compounds.iter().enumerate() {
            if c.live() && !c.shapes.is_empty() {
                sides.push(Side::Compound(ci));
            }
        }
        for (bi, b) in self.bodies.iter().enumerate() {
            if b.live() && !b.sensor && !b.kinematic && !b.pushbox_only {
                sides.push(Side::Body(bi));
            }
        }
        if sides.len() < 2 {
            self.sleeping_pairs.clear();
            return;
        }
        let mut scratch = Vec::new();
        let bounds: Vec<(Vec3, f32)> = sides.iter().map(|&s| self.pair_bound(s, &mut scratch)).collect();
        // Sort and sweep along X: a side is only tested against those whose
        // span along X overlaps its own, so a level of a hundred crates and
        // enemies costs about what its neighbourhoods do, not the square of
        // its size.
        let mut order: Vec<usize> = (0..sides.len()).collect();
        order.sort_by(|&a, &b| (bounds[a].0.x - bounds[a].1).total_cmp(&(bounds[b].0.x - bounds[b].1)));
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for (k, &i) in order.iter().enumerate() {
            let (ci, ri) = bounds[i];
            let right = ci.x + ri;
            for &j in &order[k + 1..] {
                let (cj, rj) = bounds[j];
                if cj.x - rj > right {
                    break;
                }
                if (ci - cj).length_squared() > (ri + rj) * (ri + rj) {
                    continue;
                }
                // Both ends rollback-driven: neither may be moved here, and
                // their own step already keeps them apart as the game wants.
                if !self.pair_side_can_move(sides[i]) && !self.pair_side_can_move(sides[j]) {
                    continue;
                }
                if !self.ignored_pairs.is_empty()
                    && self.pair_ignored(self.pair_owner(sides[i]), self.pair_owner(sides[j]))
                {
                    continue;
                }
                // Deterministic order whatever the sort did with ties.
                pairs.push((i.min(j), i.max(j)));
            }
        }
        pairs.sort_unstable();
        if pairs.is_empty() {
            self.sleeping_pairs.clear();
            return;
        }
        let mut budgets: Vec<(f32, f32)> = vec![(PUSH_BUDGET, ROT_BUDGET); sides.len()];
        let mut sa = Vec::new();
        let mut sb = Vec::new();
        for _pass in 0..2 {
            for &(i, j) in &pairs {
                let (a, b) = (sides[i], sides[j]);
                let (la, lb) = (self.pair_layer(a), self.pair_layer(b));
                let a_moves = self.pair_side_can_move(a) && (self.matrix[la as usize] >> lb) & 1 == 1;
                let b_moves = self.pair_side_can_move(b) && (self.matrix[lb as usize] >> la) & 1 == 1;
                if !a_moves && !b_moves {
                    continue;
                }
                // Two sleepers touching: neither moves, so what they report
                // touching is what it was when they were first seen asleep
                // together, given again without the geometry.
                let key = (a.key(), b.key());
                let owners = (self.pair_owner(a), self.pair_owner(b));
                let cacheable = !crate::world::reference_settle()
                    && self.side_asleep(a) && self.side_asleep(b) && owners.0 != u32::MAX && owners.1 != u32::MAX;
                let base = self.side_pos(a);
                if cacheable
                    && let Some(e) = self.sleeping_pairs.get_mut(&key)
                    && e.owners == owners
                {
                    e.seen = true;
                    for row in &e.rows {
                        self.compound_contacts.push(CompoundContact { point: row.point + base, ..*row });
                    }
                    continue;
                }
                let first_row = self.compound_contacts.len();
                self.pair_solids(a, &mut sa);
                self.pair_solids(b, &mut sb);
                // Each side's parts that reach the box round the other's: a
                // part whose sphere misses that box misses every sphere in
                // it, so it meets nothing on the other side and the loop
                // below would skip all of its pairs. Two big assemblies side
                // by side meet along a seam, and testing every part of one
                // against every part of the other was most of the step.
                cull_to_reach(&mut sa, &sb);
                cull_to_reach(&mut sb, &sa);
                #[cfg(test)]
                PAIR_SOLID_TESTS.with(|n| n.set(n.get() + (sa.len() * sb.len()) as u64));
                for &(shape_a, solid_a) in &sa {
                    let (ca, ra) = solid_a.bound();
                    for &(shape_b, solid_b) in &sb {
                        let (cb, rb) = solid_b.bound();
                        if (ca - cb).length_squared() > (ra + rb) * (ra + rb) {
                            continue;
                        }
                        // Two flat boxes or outlines in the same plane meet
                        // along one axis, found for the pair as a whole.
                        if self.pair_flat(a) && self.pair_flat(b)
                            && let (Some(pa), Some(pb)) = (solid_a.flat_corners(), solid_b.flat_corners())
                        {
                            // The overlap is one gap to close, shared by the
                            // points: each pushing all of it threw a stacked
                            // pair apart by several times the gap.
                            let contacts = flat_contacts(&pa, &pb, ca.z);
                            let share = 1.0 / contacts.len().max(1) as f32;
                            for (cp, n, pen) in contacts {
                                self.pair_resolve((a, shape_a, a_moves, i), (b, shape_b, b_moves, j), cp, n, pen * share, &mut budgets);
                            }
                            continue;
                        }
                        // A's samples into B, then B's into A. `n` always
                        // points from B towards A.
                        let (pa, na, rad_a) = solid_a.samples(&solid_b);
                        for &p in &pa[..na] {
                            let pen = rad_a - solid_b.distance(p);
                            if pen > 0.0
                                && let Some(n) = solid_b.normal(p)
                            {
                                let cp = p - n * rad_a;
                                self.pair_resolve((a, shape_a, a_moves, i), (b, shape_b, b_moves, j), cp, n, pen, &mut budgets);
                            }
                        }
                        let (pb, nb, rad_b) = solid_b.samples(&solid_a);
                        for &p in &pb[..nb] {
                            let pen = rad_b - solid_a.distance(p);
                            if pen > 0.0
                                && let Some(n) = solid_a.normal(p)
                            {
                                let cp = p - n * rad_b;
                                self.pair_resolve((a, shape_a, a_moves, i), (b, shape_b, b_moves, j), cp, -n, pen, &mut budgets);
                            }
                        }
                    }
                }
                // Asleep before this pair was solved and asleep after: kept.
                if cacheable && self.side_asleep(a) && self.side_asleep(b) {
                    let rows = self.compound_contacts[first_row..]
                        .iter()
                        .map(|r| CompoundContact { point: r.point - base, ..*r })
                        .collect();
                    self.sleeping_pairs.insert(key, SleepingPair { owners, rows, seen: true });
                }
            }
        }
        self.sleeping_pairs.retain(|_, e| std::mem::take(&mut e.seen));
    }

    /// One contact between A and B at `cp`, with `n` pointing from B towards
    /// A and `pen` the overlap along it. Each side tuple is `(side, shape
    /// index, moves, slot in the budget list)`.
    fn pair_resolve(
        &mut self,
        (a, shape_a, a_moves, ia): (Side, usize, bool, usize),
        (b, shape_b, b_moves, ib): (Side, usize, bool, usize),
        cp: Vec3,
        n: Vec3,
        pen: f32,
        budgets: &mut [(f32, f32)],
    ) {
        let ma = self.pair_inertial(a, a_moves);
        let mb = self.pair_inertial(b, b_moves);
        let w = ma.w(cp, n) + mb.w(cp, n);
        if !(w.is_finite() && w > 1e-9) {
            return;
        }
        let v_rel = ma.point_vel(cp) - mb.point_vel(cp);
        let vn = v_rel.dot(n);
        let speed = (-vn).max(0.0);
        let speed_abs = v_rel.length();
        let lambda = pen / w;
        let mut j = 0.0;
        let mut impulse = Vec3::ZERO;
        if vn < 0.0 {
            let e = ma.restitution.max(mb.restitution);
            j = -(1.0 + e) * vn / w;
            impulse = n * j;
            // Friction against what is left of the sliding speed once the
            // normal impulse has landed.
            let va = ma.point_vel(cp) + n * (j * ma.inv_mass);
            let vb = mb.point_vel(cp) - n * (j * mb.inv_mass);
            let vr = va - vb;
            let vt = vr - n * vr.dot(n);
            let vt_len = vt.length();
            if vt_len > 1e-6 {
                let t = vt / vt_len;
                let wt = ma.w(cp, t) + mb.w(cp, t);
                if wt.is_finite() && wt > 1e-9 {
                    let mu = (ma.friction * mb.friction).max(0.0).sqrt();
                    let jt = (vt_len / wt).min(mu * j);
                    impulse -= t * jt;
                }
            }
        }
        if a_moves {
            let mut bud = budgets[ia];
            self.pair_apply(a, cp, n * lambda, impulse, &mut bud);
            budgets[ia] = bud;
            self.pair_mark_grounded(a, n);
        }
        if b_moves {
            let mut bud = budgets[ib];
            self.pair_apply(b, cp, -n * lambda, -impulse, &mut bud);
            budgets[ib] = bud;
            self.pair_mark_grounded(b, -n);
        }
        // One row per compound side, each naming the other as its peer, with
        // the normal pointing into that side.
        for (me, shape, other, normal) in [(a, shape_a, b, n), (b, shape_b, a, -n)] {
            if let Side::Compound(ci) = me {
                let shape_id = self.compounds[ci].shapes[shape].id;
                self.compound_contacts.push(CompoundContact {
                    compound: ci,
                    shape,
                    shape_id,
                    peer: other.peer(),
                    point: cp,
                    normal,
                    impulse: j,
                    speed,
                    speed_abs,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::Body;
    use crate::compound::{Compound, CompoundShape};
    use crate::gravity::GravityField;

    fn boxs(offset: Vec3, half: Vec3, mass: f32, id: u64) -> CompoundShape {
        CompoundShape { geom: ShapeGeom::Box { half }, offset, rot: Quat::IDENTITY, mass, id }
    }

    fn space() -> PhysicsWorld {
        PhysicsWorld::new(GravityField::uniform(Vec3::ZERO))
    }

    fn crate_at(pos: Vec3, half: f32, mass: f32, id: u64) -> Compound {
        let mut c = Compound::new(pos, Quat::IDENTITY, vec![boxs(Vec3::ZERO, Vec3::splat(half), mass, id)]);
        c.use_gravity = false;
        c
    }

    fn run(w: &mut PhysicsWorld, secs: f32) {
        let dt = 1.0 / 120.0;
        for _ in 0..(secs / dt) as usize {
            w.step(dt);
        }
    }

    #[test]
    fn two_compounds_meeting_head_on_stop_each_other_and_keep_their_momentum() {
        // Unequal masses and speeds, so a solver that pushed both sides
        // equally, or only one, would give a different momentum.
        let mut w = space();
        let a = w.add_compound(crate_at(Vec3::new(-3.0, 0.0, 0.0), 0.5, 2.0, 1));
        let b = w.add_compound(crate_at(Vec3::new(3.0, 0.0, 0.0), 0.5, 6.0, 2));
        w.compounds[a].vel = Vec3::new(4.0, 0.0, 0.0);
        w.compounds[b].vel = Vec3::new(-1.0, 0.0, 0.0);
        let before = w.compounds[a].vel * 2.0 + w.compounds[b].vel * 6.0;
        run(&mut w, 3.0);
        let (ca, cb) = (&w.compounds[a], &w.compounds[b]);
        assert!(ca.pos.x < cb.pos.x, "passed through: a at {}, b at {}", ca.pos.x, cb.pos.x);
        assert!(cb.pos.x - ca.pos.x > 0.95, "still overlapping by {}", 1.0 - (cb.pos.x - ca.pos.x));
        let after = ca.vel * 2.0 + cb.vel * 6.0;
        assert!((after - before).length() < 0.05, "momentum {before:?} became {after:?}");
        // Compounds default to no restitution, so the two leave together at
        // the shared velocity (2·4 − 6·1) / 8 = 0.25.
        assert!((ca.vel.x - 0.25).abs() < 0.02, "light crate at {:?}, expected 0.25", ca.vel);
        assert!((cb.vel.x - 0.25).abs() < 0.02, "heavy crate at {:?}, expected 0.25", cb.vel);
    }

    #[test]
    fn an_off_centre_hit_spins_both_about_the_same_axis() {
        let mut w = space();
        let a = w.add_compound(crate_at(Vec3::new(-3.0, 0.0, 0.6), 0.5, 3.0, 1));
        let b = w.add_compound(crate_at(Vec3::new(0.0, 0.0, 0.0), 0.5, 3.0, 2));
        w.compounds[a].vel = Vec3::new(5.0, 0.0, 0.0);
        run(&mut w, 1.0);
        let (wa, wb) = (w.compounds[a].ang_vel.y, w.compounds[b].ang_vel.y);
        // A moving +x strikes B's +z half. B takes +x at r = (−0.5, 0, +z), a
        // torque of +y; A takes −x at r = (+0.5, 0, −z), also +y. Opposite
        // forces at opposite arms turn both the same way, as the +y angular
        // momentum A brought in says they must.
        assert!(wb > 0.05, "the struck crate should spin +y, ang_vel.y {wb}");
        assert!(wa > 0.05, "the striking crate should spin +y, ang_vel.y {wa}");
    }

    #[test]
    fn a_body_does_not_pass_through_a_parked_compound() {
        let mut w = space();
        let mut ship = crate_at(Vec3::ZERO, 1.0, 50.0, 1);
        ship.anchored = true;
        let ci = w.add_compound(ship);
        let mut ball = Body::sphere(Vec3::new(-4.0, 0.0, 0.0), 0.3);
        ball.use_gravity = false;
        ball.vel = Vec3::new(6.0, 0.0, 0.0);
        let bi = w.add_body(ball);
        run(&mut w, 2.0);
        let b = &w.bodies[bi];
        assert!(b.pos.x < -1.0 + 0.3 + 1e-3 + 0.02, "the ball went into the ship: x {}", b.pos.x);
        assert!(b.vel.x <= 0.0, "the ball is still driving into the ship: {:?}", b.vel);
        assert_eq!(w.compounds[ci].pos, Vec3::ZERO, "an anchored ship moved");
    }

    #[test]
    fn a_body_stands_on_a_compound_deck() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        let mut deck = Compound::new(
            Vec3::ZERO,
            Quat::IDENTITY,
            vec![boxs(Vec3::ZERO, Vec3::new(3.0, 0.5, 3.0), 100.0, 1)],
        );
        deck.anchored = true;
        w.add_compound(deck);
        let bi = w.add_body(Body::capsule(Vec3::new(0.0, 3.0, 0.0), 0.3, 1.8));
        run(&mut w, 3.0);
        let b = &w.bodies[bi];
        let feet = b.pos.y - b.height() * 0.5;
        assert!((feet - 0.5).abs() < 0.05, "feet at {feet}, deck top at 0.5");
        assert!(b.grounded, "standing on the deck should read as grounded");
    }

    #[test]
    fn a_light_body_moves_a_heavy_compound_only_a_little() {
        let mut w = space();
        let ci = w.add_compound(crate_at(Vec3::ZERO, 1.0, 100.0, 1));
        let mut ball = Body::sphere(Vec3::new(-3.0, 0.0, 0.0), 0.3);
        ball.use_gravity = false;
        ball.mass = 1.0;
        ball.vel = Vec3::new(5.0, 0.0, 0.0);
        w.add_body(ball);
        run(&mut w, 1.0);
        let v = w.compounds[ci].vel.x;
        // A perfectly inelastic 1 kg at 5 m/s into 100 kg gives ~0.05 m/s.
        assert!(v > 0.02 && v < 0.12, "the ship took {v} m/s from a 1 kg ball");
    }

    #[test]
    fn a_blow_near_the_end_of_a_rod_turns_it_rather_than_shoving_it() {
        // One point contact, so the impulse has a closed form. A 1 kg ball at
        // 4 m/s strikes a free 1 kg rod 1.8 m from its middle. With no
        // restitution the ball leaves at the speed of the point it struck:
        //   w = 1/m_ball + 1/m_rod + (r×n)·I⁻¹(r×n) = 1 + 1 + 1.8²/I_y
        //   I_y = (0.2² + 4²)/12, so w ≈ 4.42 and the ball keeps 4·(1 − 1/w) ≈ 3.10.
        // A solver that ignored the rod's rotation would use w = 2 and leave
        // the ball at 2.0, as if it had hit the rod's middle.
        let mut w = space();
        let mut rod = Compound::new(Vec3::ZERO, Quat::IDENTITY, vec![boxs(Vec3::ZERO, Vec3::new(0.1, 0.1, 2.0), 1.0, 1)]);
        rod.use_gravity = false;
        let ci = w.add_compound(rod);
        let mut ball = Body::sphere(Vec3::new(-2.0, 0.0, 1.8), 0.2);
        ball.use_gravity = false;
        ball.mass = 1.0;
        ball.vel = Vec3::new(4.0, 0.0, 0.0);
        let bi = w.add_body(ball);
        run(&mut w, 0.6);
        let v = w.bodies[bi].vel.x;
        assert!((v - 3.10).abs() < 0.2, "the ball kept {v} m/s, expected about 3.10");
        assert!(w.compounds[ci].ang_vel.y > 0.5, "the rod should turn +y, ang_vel {:?}", w.compounds[ci].ang_vel);
    }

    #[test]
    fn a_body_sliding_on_a_deck_is_slowed_by_friction() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        let mut deck = Compound::new(Vec3::ZERO, Quat::IDENTITY, vec![boxs(Vec3::ZERO, Vec3::new(4.0, 0.5, 4.0), 100.0, 1)]);
        deck.anchored = true;
        w.add_compound(deck);
        let mut crate_ = Body::boxx(Vec3::new(-2.0, 0.8, 0.0), Vec3::splat(0.3));
        crate_.vel = Vec3::new(3.0, 0.0, 0.0);
        let bi = w.add_body(crate_);
        run(&mut w, 2.0);
        // μ = √(0.3 · 0.4) ≈ 0.35 stops 3 m/s in under a second.
        let v = w.bodies[bi].vel.x;
        assert!(v.abs() < 0.2, "the crate is still sliding at {v} m/s");
        assert!(w.bodies[bi].pos.x > -1.5, "the crate never slid at all");
    }

    #[test]
    fn a_driven_body_is_never_moved_by_a_compound() {
        // The ADR-0026 certification case: a compound rams a driven body.
        // The driven body must land exactly where stepping it alone puts it,
        // and the compound must be the one that gives way.
        let make = |with_ship: bool| {
            let mut w = space();
            let mut fighter = Body::sphere(Vec3::ZERO, 0.5);
            fighter.use_gravity = false;
            fighter.driven = true;
            fighter.vel = Vec3::new(-0.5, 0.0, 0.0);
            let bi = w.add_body(fighter);
            let ci = with_ship.then(|| {
                let mut ship = crate_at(Vec3::new(-3.0, 0.0, 0.0), 0.5, 1.0, 1);
                ship.vel = Vec3::new(5.0, 0.0, 0.0);
                w.add_compound(ship)
            });
            (w, bi, ci)
        };
        let (mut alone, bi_alone, _) = make(false);
        let (mut rammed, bi, ci) = make(true);
        let dt = 1.0 / 120.0;
        let mut touched = false;
        for _ in 0..240 {
            alone.step_body(bi_alone, dt);
            rammed.step_body(bi, dt);
            rammed.step(dt);
            touched |= !rammed.compound_contacts.is_empty();
            assert_eq!(rammed.bodies[bi].pos, alone.bodies[bi_alone].pos, "the ship moved a driven body");
            assert_eq!(rammed.bodies[bi].vel, alone.bodies[bi_alone].vel, "the ship changed a driven body's velocity");
        }
        assert!(touched, "the ship never reached the fighter, so this proved nothing");
        let ship = &rammed.compounds[ci.unwrap()];
        assert!(ship.vel.x < 0.0, "the ship should rebound off the fighter, vel {:?}", ship.vel);
        assert!(ship.pos.x < rammed.bodies[bi].pos.x - 0.99, "the ship is inside the fighter");
    }

    #[test]
    fn the_layer_matrix_decides_who_is_pushed() {
        let setup = |a_row_has_b: bool, b_row_has_a: bool| {
            let mut w = space();
            let mut a = crate_at(Vec3::new(-2.0, 0.0, 0.0), 0.5, 2.0, 1);
            a.layer = 1;
            a.vel = Vec3::new(3.0, 0.0, 0.0);
            let mut b = crate_at(Vec3::ZERO, 0.5, 2.0, 2);
            b.layer = 2;
            let (ai, bi) = (w.add_compound(a), w.add_compound(b));
            w.matrix[1] = if a_row_has_b { !0 } else { !(1 << 2) };
            w.matrix[2] = if b_row_has_a { !0 } else { !(1 << 1) };
            run(&mut w, 1.5);
            (w.compounds[ai].pos.x, w.compounds[bi].pos.x)
        };
        let (a, b) = setup(false, false);
        assert!(a > b, "masked off both ways, they should pass through: a {a}, b {b}");
        let (a, b) = setup(true, false);
        assert!(b.abs() < 1e-6, "only A resolves against B, so B must not move: b {b}");
        assert!(a < b, "A resolves against B and should stop short of it: a {a}");
        let (a, b) = setup(false, true);
        assert!(b > 0.1, "only B resolves against A, so B is the one shoved: b {b}");
        assert!(a < b, "B should be pushed ahead of A: a {a}, b {b}");
    }

    #[test]
    fn contacts_name_the_part_that_was_hit_and_what_hit_it() {
        let mut w = space();
        // A two-part craft: the nose (id 10) leads, the tail (id 11) trails.
        let mut craft = Compound::new(
            Vec3::new(-4.0, 0.0, 0.0),
            Quat::IDENTITY,
            vec![
                boxs(Vec3::new(0.6, 0.0, 0.0), Vec3::splat(0.3), 1.0, 10),
                boxs(Vec3::new(-0.6, 0.0, 0.0), Vec3::splat(0.3), 1.0, 11),
            ],
        );
        craft.use_gravity = false;
        craft.vel = Vec3::new(4.0, 0.0, 0.0);
        let craft = w.add_compound(craft);
        let mut wall = crate_at(Vec3::ZERO, 0.5, 10.0, 20);
        wall.anchored = true;
        let wall = w.add_compound(wall);
        let mut rows = Vec::new();
        for _ in 0..240 {
            w.step(1.0 / 120.0);
            rows.extend(w.compound_contacts.iter().copied());
        }
        let on_craft: Vec<_> = rows.iter().filter(|r| r.compound == craft).collect();
        let on_wall: Vec<_> = rows.iter().filter(|r| r.compound == wall).collect();
        assert!(!on_craft.is_empty() && !on_wall.is_empty(), "both sides should report the hit");
        assert!(on_craft.iter().all(|r| r.shape_id == 10), "only the nose hit the wall");
        assert!(on_craft.iter().all(|r| r.peer == ContactPeer::Compound(wall)));
        assert!(on_wall.iter().all(|r| r.peer == ContactPeer::Compound(craft)));
        assert!(on_craft.iter().any(|r| r.speed > 3.0), "the hit should report its closing speed");
        // Each row's normal points into its own side.
        assert!(on_craft.iter().all(|r| r.normal.x < -0.9), "craft normals should face -x");
        assert!(on_wall.iter().all(|r| r.normal.x > 0.9), "wall normals should face +x");
    }

    #[test]
    fn far_apart_compounds_do_no_shape_work() {
        // Parked craft far apart must cost a sphere test each, not their
        // shape counts squared: nothing should be reported and nothing moved.
        let mut w = space();
        let parts: Vec<_> = (0..40).map(|i| boxs(Vec3::new(i as f32 * 0.5, 0.0, 0.0), Vec3::splat(0.2), 1.0, i)).collect();
        let mut rocket = Compound::new(Vec3::ZERO, Quat::IDENTITY, parts.clone());
        rocket.use_gravity = false;
        let mut other = Compound::new(Vec3::new(0.0, 100.0, 0.0), Quat::IDENTITY, parts);
        other.use_gravity = false;
        w.add_compound(rocket);
        w.add_compound(other);
        let before: Vec<_> = w.compounds.iter().map(|c| c.pos).collect();
        run(&mut w, 0.5);
        assert!(w.compound_contacts.is_empty());
        let after: Vec<_> = w.compounds.iter().map(|c| c.pos).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn a_budget_rounded_below_zero_spends_nothing_rather_than_pushing_backwards() {
        let mut budget = -1e-9;
        let d = spend(Vec3::new(0.25, 0.0, 0.0), &mut budget);
        assert_eq!(d, Vec3::ZERO, "a spent budget pushed {d:?}");
        assert_eq!(budget, 0.0);
        // A second contact on the same exhausted budget is still nothing, not
        // a correction twice the size of the deficit.
        let d = spend(Vec3::new(0.0, 0.0, -0.5), &mut budget);
        assert_eq!(d, Vec3::ZERO, "the second contact pushed {d:?}");
    }

    #[test]
    fn a_partly_spent_budget_scales_the_correction_and_lands_on_zero() {
        let mut budget = 0.1;
        let d = spend(Vec3::new(0.3, 0.4, 0.0), &mut budget);
        assert!((d.length() - 0.1).abs() < 1e-6, "pushed {}", d.length());
        assert!(d.x > 0.0 && d.y > 0.0, "the push turned round: {d:?}");
        assert!(budget >= 0.0, "budget left at {budget}");
    }

    #[test]
    fn a_body_held_inside_an_assembly_never_moves_it_past_a_steps_limits() {
        // A seated pilot: a heavy, fat capsule put back inside a four-part
        // stack every step, deep enough that its contacts drain the budget
        // and round it below zero. Before the clamp this moved the stack
        // 0.86 m in one step and overshot on 27 steps of the 100. Each
        // step may move the stack at most the push budget and turn it at most
        // the rotation budget, however many contacts there are.
        let mut w = space();
        let shapes = vec![
            boxs(Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.9, 0.6, 0.9), 400.0, 1),
            boxs(Vec3::new(0.0, -1.4, 0.0), Vec3::new(0.8, 0.8, 0.8), 600.0, 2),
            boxs(Vec3::new(0.0, -2.8, 0.0), Vec3::new(0.7, 0.6, 0.7), 500.0, 3),
            boxs(Vec3::new(0.0, 1.0, 0.0), Vec3::new(0.4, 0.4, 0.4), 50.0, 4),
        ];
        let mut stack = Compound::new(Vec3::ZERO, Quat::IDENTITY, shapes);
        stack.use_gravity = false;
        let ci = w.add_compound(stack);
        let mut pilot = Body::capsule(Vec3::ZERO, 0.8, 2.0);
        pilot.use_gravity = false;
        pilot.mass = 50_000.0;
        let bi = w.add_body(pilot);
        let dt = 1.0 / 60.0;
        for step in 0..100 {
            let c = &mut w.compounds[ci];
            c.vel = Vec3::ZERO;
            c.ang_vel = Vec3::ZERO;
            let (pos, orient) = (c.pos, c.orient);
            // Back in the seat, off-centre so the contacts are uneven.
            let seat = pos + orient * Vec3::new(0.2, -0.3, 0.1);
            w.bodies[bi].pos = seat;
            w.bodies[bi].vel = Vec3::ZERO;
            w.step(dt);
            let c = &w.compounds[ci];
            let moved = (c.pos - pos).length();
            let turned = (c.orient * orient.inverse()).to_axis_angle().1;
            let turned = turned.min(std::f32::consts::TAU - turned);
            assert!(moved <= PUSH_BUDGET + 1e-4, "step {step} moved the stack {moved} m");
            assert!(turned <= ROT_BUDGET + 1e-4, "step {step} turned the stack {turned} rad");
        }
    }
}
