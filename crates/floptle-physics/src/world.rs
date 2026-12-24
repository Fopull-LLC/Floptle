//! The collision world: anchored (large-world-safe) static colliders, the
//! dynamic body set, fixed-step advance, and raycasts.

use floptle_core::math::{DVec3, Quat, Vec3};

use crate::body::{axis, set_axis, Body, BodyShape, Contact};
use crate::compound::{Compound, CompoundContact};
use crate::gravity::{GravityField, GravitySource};
use crate::shapes::CollisionShape;

/// Sleeping. Below this speed and grounded, consecutively,
/// for [`SLEEP_SETTLE_TIME`] and a body stops integrating.
///
/// 0.05 m/s: slow enough that nothing that reads as "moving" ever crosses it
/// (a walking character clears 1 m/s; this is a fifth of a slow drift), fast
/// enough that genuine settling — the last wobble of a dropped mug — clears
/// it well before the settle timer would anyway.
pub const SLEEP_LINEAR_SPEED: f32 = 0.05;
/// How long a body must stay below [`SLEEP_LINEAR_SPEED`] and grounded before
/// it sleeps. Long enough that a body bouncing to a stop (several taps, each
/// separated by a near-zero crossing) does not sleep mid-bounce; short enough
/// that a room of settling debris goes quiet almost as soon as it looks like
/// it has.
pub const SLEEP_SETTLE_TIME: f32 = 0.5;
/// How far a wheel's suspension may travel over a craft's count toward sleep,
/// metres: a swing larger than this leaves the craft awake to finish it.
const SUSPENSION_REACH: f32 = 0.002;
/// How far a held tyre's carcass gives, as a share of its radius: the
/// ground falling away under it by up to this much leaves it on the ground
/// (a road tyre gives about a centimetre under its load).
const TYRE_FLEX: f32 = 0.03;
/// How often `PhysicsWorld::step` re-validates every sleeping body's cached
/// support against the current colliders — the safety net for geometry that
/// changes in place (terrain sculpting, a map edit) rather than through
/// `set_colliders`'s wholesale replacement. Not gameplay-latency-sensitive
/// (nothing is waiting on this to feel instant, unlike waking on contact),
/// so it can be coarser than [`SLEEP_SETTLE_TIME`]. A sleeping assembly is
/// re-checked a slice of its parts a step, all of them once per interval.
pub const SLEEP_REVALIDATE_INTERVAL: f32 = 1.0;

/// A collider plus the world-space frame its geometry is expressed in.
///
/// The sim runs **origin-relative**: bodies and queries use small coordinates near
/// `world.origin`, never absolute world positions. Each collider's data is baked in
/// its own frame (`anchor`, full `f64`); `offset = anchor − world.origin` is cached
/// as `f32` and recomputed *from the `f64` anchor* on every rebase — so precision
/// near the action never depends on how far the content sits from the world origin,
/// and repeated rebases accumulate zero error into the geometry.
pub struct AnchoredCollider {
    pub shape: Box<dyn CollisionShape>,
    /// World-space anchor of the frame `shape`'s data is expressed in.
    pub anchor: DVec3,
    /// Collision-layer bit index (resolved from the node's named layer). Bodies
    /// only resolve against this collider when `matrix[body.layer]` has this
    /// bit set; masked raycasts skip it the same way.
    pub layer: u8,
    /// The ECS entity index of the node this collider came from (`None` for
    /// anonymous test colliders) — what collision events name as the "other".
    pub eid: Option<u32>,
    /// A trigger: the solver never pushes bodies out of it (they pass
    /// through), but overlap still reports touch events (`onTriggerEnter`…).
    pub sensor: bool,
    /// A one-way platform: solid only to a body coming down onto it from the
    /// side this points to (its "up"). From below or the side, and while a
    /// body is rising, it is passed through, so a character jumps up through
    /// a ledge and lands on top of it. `None` is an ordinary solid.
    pub one_way: Option<Vec3>,
    /// Cached `(anchor − world.origin)` as f32; queries subtract it from the probe.
    offset: Vec3,
}

impl AnchoredCollider {
    /// A collider whose data is in absolute world coordinates (anchor = 0) — the
    /// right frame for data that's already near the world origin, and for tests.
    pub fn world(shape: Box<dyn CollisionShape>) -> Self {
        Self { shape, anchor: DVec3::ZERO, layer: 0, eid: None, sensor: false, one_way: None, offset: Vec3::ZERO }
    }

    /// The collider's bounding sphere in the SIM frame, if its shape has one.
    /// `None` = no useful bound, so the broadphase always
    /// offers it and the narrow phase decides, exactly as before.
    pub fn bounds(&self) -> Option<(Vec3, f32)> {
        self.shape.bounds().map(|(c, r)| (c + self.offset, r))
    }

    /// The shape's box in the SIM frame, if it has one — see
    /// [`CollisionShape::aabb`].
    pub fn aabb(&self) -> Option<(Vec3, Vec3)> {
        self.shape.aabb().map(|(lo, hi)| (lo + self.offset, hi + self.offset))
    }

    /// Can anything inside the box `(lo, hi)` be within `reach` of this
    /// collider? Judged by its box, or by its bounding sphere where it has
    /// no box (a box, sphere or capsule collider gives only the sphere), and
    /// `true` when it has neither; a hair of slack on top of `reach` so
    /// rounding can only ever keep a collider, never drop one.
    ///
    /// Judged by the box alone, every collider with only a sphere was in
    /// reach of everything: a stage falling over a base of 256 crates and
    /// walls swept each of its 72 samples against all 256 every tick, 11 ms
    /// of physics a frame.
    pub(crate) fn may_reach(&self, lo: Vec3, hi: Vec3, reach: f32) -> bool {
        let slack = reach * 1.001 + 1e-3;
        match (self.aabb(), self.bounds()) {
            (Some((clo, chi)), _) => {
                let gap = (clo - hi).max(lo - chi).max(Vec3::ZERO);
                gap.length_squared() <= slack * slack
            }
            (None, Some((c, r))) => (lo - c).max(c - hi).max(Vec3::ZERO).length() <= r + slack,
            (None, None) => true,
        }
    }

    /// The anchor in the sim frame: where the collider's own origin is now.
    pub fn offset(&self) -> Vec3 {
        self.offset
    }

    /// Signed distance from sim-frame point `p` to the surface.
    pub fn distance(&self, p: Vec3) -> f32 {
        self.shape.distance(p - self.offset)
    }

    /// [`Self::distance`] where it is under `r`, and some value at least `r`
    /// elsewhere — see [`CollisionShape::distance_within`].
    pub fn distance_within(&self, p: Vec3, r: f32) -> f32 {
        self.shape.distance_within(p - self.offset, r)
    }

    /// Whether the distance is at least `r` everywhere in the sim-frame box
    /// `lo ..= hi` — see [`CollisionShape::clear_of`].
    pub fn clear_of(&self, lo: Vec3, hi: Vec3, r: f32) -> bool {
        self.shape.clear_of(lo - self.offset, hi - self.offset, r)
    }

    /// Outward unit surface normal at sim-frame point `p`.
    pub fn normal(&self, p: Vec3) -> Vec3 {
        self.shape.normal(p - self.offset)
    }

    /// [`CollisionShape::ray_cast`] from sim-frame `o`.
    pub fn ray_cast(&self, o: Vec3, rd: Vec3, tmax: f32) -> crate::RayAnswer {
        self.shape.ray_cast(o - self.offset, rd, tmax)
    }

    /// Whether the collider is terrain (see [`CollisionShape::is_terrain`]).
    pub fn is_terrain(&self) -> bool {
        self.shape.is_terrain()
    }

    /// [`CollisionShape::ground_cast`] from sim-frame `o`.
    pub fn ground_cast(&self, o: Vec3, rd: Vec3, tmax: f32) -> crate::RayAnswer {
        self.shape.ground_cast(o - self.offset, rd, tmax)
    }

    /// The normal a ray travelling along unit `rd` reports where it stopped,
    /// at sim-frame `p` — see [`CollisionShape::ray_normal`].
    pub fn ray_normal(&self, p: Vec3, rd: Vec3) -> Vec3 {
        self.shape.ray_normal(p - self.offset, rd)
    }

    /// The surface label of the face nearest sim-frame `p`, if this collider
    /// carries any — see [`CollisionShape::face_label`]. Costs a closest-point
    /// search, so nothing on the query path calls it.
    pub fn face_label(&self, p: Vec3) -> Option<&str> {
        self.shape.face_label(p - self.offset)
    }

    /// The outward normal only where the field resolves one (`None` deep inside
    /// a saturated SDF interior — see [`CollisionShape::normal_reliable`]).
    pub fn normal_reliable(&self, p: Vec3) -> Option<Vec3> {
        self.shape.normal_reliable(p - self.offset)
    }

    /// Move the collider: a body on rails (an orbiting planet) re-anchors its
    /// terrain every tick. `origin` must be the owning world's current origin.
    pub fn re_anchor(&mut self, anchor: DVec3, origin: DVec3) {
        self.anchor = anchor;
        self.offset = (anchor - origin).as_vec3();
    }
}

#[cfg(test)]
thread_local! {
    /// How many times the broadphase was actually rebuilt — the guard on the
    /// input hash in `reindex_colliders`. Test-only.
    pub(crate) static REINDEXES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// (sample, collider) pairs the compound contact pass tested. Test-only.
    pub(crate) static CONTACT_TESTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Sweep every hull the filters let through, near the path or not: the
    /// reference the narrowed sweep is compared with. Test-only.
    pub(crate) static REFERENCE_SWEEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Hulls a sphere cast kept to march against. Test-only.
    pub(crate) static SWEPT_HULLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Sweep every sample of a compound once any of them moves further than
    /// half the craft's thinnest part, as the sweep chose before each sample
    /// was judged by its own part: the reference it is compared with.
    /// Test-only.
    pub(crate) static SWEEP_WHOLE_CRAFT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Samples the compound sweep marched. Test-only.
    pub(crate) static SWEPT_SAMPLES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Distances the compound rest probe asked for. Test-only.
    pub(crate) static REST_PROBES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Run the compound contact pass and rest probe the way they ran before
    /// they were narrowed: every part against everything in the craft's
    /// sphere, every distance asked in full. The reference the narrowed
    /// passes are compared with, bit for bit. Test-only.
    pub(crate) static REFERENCE_CONTACT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Let a compound fall asleep only on its velocity, as it did before its
    /// motion counted: the reference the sleep guards compare with.
    /// Test-only.
    pub(crate) static REFERENCE_SLEEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Judge sleep, sleeping joints and sleeping pairs, and mesh the ground,
    /// the way the step did before sleep was judged on the whole step: no
    /// `settle`, no resting joints, no kept pairs, nothing meshed ahead. The reference the settle guards compare
    /// with, bit for bit, up to the first sleep. Test-only.
    pub(crate) static REFERENCE_SETTLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether [`REFERENCE_SETTLE`] is on: never outside tests.
#[inline]
pub(crate) fn reference_settle() -> bool {
    #[cfg(test)]
    {
        REFERENCE_SETTLE.with(|r| r.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// How far a sample may move during a compound contact pass before the list
/// of what it can touch is made again where it stands — see `step_compound`.
/// Small, so a part in open air beside a wall is not offered the wall; a
/// pass that moves the craft further pays for lists made again.
const CONTACT_NEAR_TRAVEL: f32 = 0.1;

/// How far clear of the static world a sleeping compound's samples are
/// told: a sample further than this reads as this far. Well past the 0.01 a
/// re-check allows either way, so a resting sample that comes clear is still
/// seen to, and anything coming this near a sleeper still wakes it before it
/// touches; how far beyond that the ground is changes nothing.
const REST_CLEAR: f32 = 0.05;

/// The root of `k`'s set in a union-find over `root`, halving the path.
fn find_root(root: &mut [usize], mut k: usize) -> usize {
    while root[k] != k {
        root[k] = root[root[k]];
        k = root[k];
    }
    k
}

/// How many recent level edits [`PhysicsWorld::level_edit_log`] keeps.
pub const LEVEL_EDIT_LOG: usize = 512;

/// The collision world for one scene: a gravity field, a set of colliders, and the
/// dynamic bodies, advanced together on a fixed timestep.
///
/// Everything in here is **origin-relative**: body positions, contact
/// points, gravity centers and ray origins are all expressed relative to `origin`,
/// a `f64` world point. Near the origin (the default), the two frames coincide.
pub struct PhysicsWorld {
    pub gravity: GravityField,
    /// The scene's bodies of water. Rebuilt from the scene's
    /// WaterVolume nodes every frame, exactly like `gravity` —
    /// **static only *within* one step**, which is what keeps
    /// `Sim::step_body_tick` bit-for-bit exact. That is a claim about the field
    /// not moving *while a tick is running*, not about being built once per
    /// session: a pool spawned, moved, resized or destroyed while the game is
    /// running is in this field the same frame it is in the renderer's gather.
    pub water: crate::water::WaterField,
    /// A wheel joint's wheel takes friction from its tyre grip alone, not
    /// also from its contact with the ground. Off is how every wheel gripped
    /// before the choice, with about twice its friction: a project from then
    /// keeps the vehicles it tuned. See `PhysicsWorld::tyre_grip`.
    pub single_wheel_friction: bool,
    /// The length of the last step, seconds: what turns a body's `pressed`
    /// (the momentum its contacts took in a step) into a force. Zero before
    /// the first step.
    pub last_dt: f32,
    /// A tick driver ([`crate::Sim::step_tick`]) has opened a tick that
    /// several steps make up: the bodies' per-tick feet report sums over
    /// them, and a one-tick snap skip lasts through all of them. Closed, each
    /// [`Self::step`] is a tick of its own.
    pub in_tick: bool,
    /// How slippery each node's surface is (`floptle_core::SurfaceFriction`),
    /// by the node's entity index: what touches one of its colliders grips by
    /// its own friction times this. A node not here grips by 1. Set by the
    /// driver from the scene, every step it changes.
    pub surface_friction: std::collections::HashMap<u32, f32>,
    /// How slippery each terrain palette slot is (`terrain.setSlotFriction`),
    /// by the slot a voxel is painted: a terrain contact grips by the slot at
    /// the point it touches in place of its node's surface friction. A slot
    /// not here keeps the node's. See [`Self::set_slot_friction`].
    slot_friction: Vec<(u8, f32)>,
    pub colliders: Vec<AnchoredCollider>,
    pub bodies: Vec<Body>,
    /// Contacts resolved on the most recent `step` (cleared each step), sim frame.
    pub contacts: Vec<Contact>,
    /// World-space location of the sim's local origin. `world = origin + local`.
    pub origin: DVec3,
    /// The collision matrix: bit `j` of `matrix[i]` = a body on layer `i`
    /// resolves against colliders on layer `j`. Defaults to all-collide
    /// (`!0` everywhere); the sim overwrites it from the project's
    /// `floptle_core::Layers` each Play.
    pub matrix: [u32; 32],
    /// Hulls of the kinematic bodies (refreshed by the sim each tick, sim
    /// frame). Dynamic bodies depenetrate from these like moving colliders —
    /// platforms/elevators push what stands on them. Only kinematic bodies
    /// appear here, and kinematic bodies skip the step, so nothing
    /// self-collides.
    pub kin_hulls: Vec<BodyHull>,
    /// Contacts a dynamic body resolved against a kinematic hull this step:
    /// `(body index, kinematic entity, point, normal)` — cleared each step,
    /// consumed by the sim's touch-event diff.
    pub kin_contacts: Vec<(usize, u32, Vec3, Vec3)>,
    /// Broadphase over the colliders, rebuilt at the top of every `step`.
    ///
    /// Rebuilt rather than cached-and-invalidated on purpose: `colliders` is a
    /// public Vec that the sim rewrites wholesale, terrain edits mutate in place,
    /// and `rebase` moves every offset at once. A per-step rebuild is O(colliders)
    /// against a pass that is bodies x colliders x 2, so it pays for itself at two
    /// bodies — and it cannot go stale, which no invalidation scheme can promise.
    collider_index: floptle_core::spatial::Grid,
    /// Scratch candidate list, reused so the broadphase allocates nothing per body.
    cand: Vec<u32>,
    /// Per shape of the compound being stepped, the candidates its own samples
    /// can reach this pass, as places in `cand`:
    /// `shape_cand[shape_cand_at[si]..shape_cand_at[si + 1]]`; one shape's list
    /// made again mid-pass; and each shape's lever about the centre of mass.
    /// Scratch, like `cand` — see `step_compound`.
    shape_cand: Vec<u32>,
    shape_cand_at: Vec<u32>,
    shape_cand_fresh: Vec<u32>,
    shape_lever: Vec<f32>,
    /// The candidates a capsule's feet could reach this pass — see `step_body`.
    cand_feet: Vec<u32>,
    /// Each compound's settle timer as the step began, and each joined
    /// body's: what [`Self::settle`] carries on from. Scratch.
    settle_was: Vec<f32>,
    settle_was_bodies: Vec<f32>,
    /// Where each joined compound and body stood, and how it was turned,
    /// when its group's count toward sleep began, by node as in
    /// [`Self::settle_group`] (NaN for none yet).
    settle_from: Vec<(Vec3, Quat)>,
    /// Where each body stood, and how it was turned, when its own count
    /// toward sleep began (NaN for none yet): see `step_rigid`.
    rest_from: Vec<(Vec3, Quat)>,
    /// Sleepers touching each other, and what they reported touching: see
    /// `resolve_pairs`.
    pub(crate) sleeping_pairs: std::collections::HashMap<crate::pairs::PairKey, crate::pairs::SleepingPair>,
    /// True while `step` has already rebuilt the index for this tick.
    ///
    /// `step_body` is also reachable directly (the rollback driver steps bodies
    /// one at a time), and an index left over from another collider set would
    /// drop contacts — a body falling through the floor. So `step_body` rebuilds
    /// unless `step` just did, which costs the driven path what it cost before
    /// and never risks a stale answer.
    pub(crate) index_fresh: bool,
    /// A hash of exactly what the broadphase was last built from — every
    /// collider's `(centre, radius)`, in order. The grid is a pure function of
    /// that sequence, so an equal hash means an equal grid and the rebuild is
    /// skipped. See `reindex_colliders`.
    indexed_hash: u64,
    /// Bumped by every hand-out of a collider's shape for an in-place edit (a
    /// terrain dig). What [`Self::level_revision`] folds in for the changes a
    /// collider's bounds cannot show.
    pub level_edits: u64,
    /// Where the latest in-place edits landed, as `(level_edits after the
    /// edit, world-space bounding sphere)`; `None` for an edit that could be
    /// anywhere in its collider. Lets a reader that rests things on the level
    /// (particles) wake only what lies near a re-meshed chunk. Holds the last
    /// [`LEVEL_EDIT_LOG`] edits; a reader that falls further behind than that
    /// treats the level as changed everywhere.
    pub level_edit_log: std::collections::VecDeque<(u64, Option<(DVec3, f64)>)>,
    /// Compound rigid bodies (multi-shape 6-DOF assemblies — see `compound.rs`),
    /// stepped alongside `bodies` with the same collider set and layer matrix.
    pub compounds: Vec<Compound>,
    /// Contacts compounds resolved on the most recent step, attributed to the
    /// shape that took them (cleared each step, sim frame).
    pub compound_contacts: Vec<CompoundContact>,
    /// What each sleeping body (by index, parallel to `bodies`) is resting
    /// on: `(collider index, contact point, normal)` per touching collider,
    /// cached the moment it fell asleep — see `Self::report_resting_contacts`.
    /// A separate parallel Vec rather than a field on
    /// `Body` because `Body` is `Copy` throughout this crate and a `Vec`
    /// field would end that. Empty for every awake body.
    resting: Vec<Vec<(usize, Vec3, Vec3)>>,
    /// Seconds since the last periodic re-check of every sleeping body's
    /// support. `Self::set_colliders` already catches a
    /// collider list replacement (a streamed chunk unloading); this is the
    /// safety net for geometry that changes in place instead — terrain
    /// sculpting mutates a `ChunkField` a collider already points at, a map
    /// edit rewrites mesh data the same way, and neither is a call this
    /// struct has a hook for in general. Cheap and infrequent: only
    /// Sleeping bodies are checked, and only every
    /// [`SLEEP_REVALIDATE_INTERVAL`].
    resting_check_elapsed: f32,
    /// `self.colliders.len()` as of the last call to [`Self::set_colliders`]
    /// that actually triggered a revalidation, rather than `usize::MAX`
    /// meaning "never checked, so don't skip." See [`Self::set_colliders`]
    /// for why this exists — only that call site consults it.
    last_revalidated_collider_count: usize,
    /// Body/assembly pairs that pass through each other, by owner; see
    /// [`Self::ignore_pair`].
    pub ignored_pairs: Vec<IgnoredPair>,
    /// Hinges, welds, ropes, springs, sliders and wheels between bodies,
    /// solved after every body has moved. See [`crate::joints`].
    pub joints: Vec<crate::joints::JointRt>,
    /// Where the steps' time went, while somebody asks: `None` (the default)
    /// times nothing, so a step costs one branch per stage for it. See
    /// [`Self::time_steps`].
    timing: Option<Box<StepTiming>>,
    /// What was refused at the door and stopped in the step for a state the
    /// step cannot work from; see [`crate::sane`].
    pub sanity: crate::sane::Sanity,
}

/// Where the time of every step since the last [`PhysicsWorld::take_timing`]
/// went, by stage and by owner.
///
/// "physics" alone does not say whether a slow tick was the level (bodies and
/// assemblies resting on and sliding over colliders), a fast mover's sweeps,
/// a chain of joints or a pile of movers pushing each other; these are the
/// stages a step runs, in order, and the owners whose own moves cost the most.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepTiming {
    /// Steps folded in.
    pub steps: u32,
    /// Rebuilding the index over the colliders.
    pub broadphase_ms: f32,
    /// Bodies and assemblies moving against the static world: gravity,
    /// water, contacts with colliders and kinematic hulls. Sweeps excluded.
    pub static_ms: f32,
    /// Fast movers swept along their move so they stop at first touch.
    pub sweeps_ms: f32,
    /// Hinges, welds, ropes, springs, sliders and wheels.
    pub joints_ms: f32,
    /// Assemblies and bodies against each other.
    pub pairs_ms: f32,
    /// The periodic re-check of what sleepers rest on.
    pub sleep_ms: f32,
    /// Each owner's own move (a body's node, an assembly's root, by entity
    /// index), sweeps included: `(owner, ms)`, unordered.
    pub owners: Vec<(u32, f32)>,
}

impl StepTiming {
    fn charge(&mut self, owner: u32, ms: f32) {
        match self.owners.iter_mut().find(|(o, _)| *o == owner) {
            Some((_, v)) => *v += ms,
            None => self.owners.push((owner, ms)),
        }
    }
}

/// Two owners (a body's node or an assembly's root, by entity index) the pair
/// pass leaves alone, for `left` more seconds (`f32::INFINITY` for good).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IgnoredPair {
    pub a: u32,
    pub b: u32,
    pub left: f32,
}

impl Default for PhysicsWorld {
    fn default() -> Self {
        Self {
            gravity: GravityField::default(),
            water: crate::water::WaterField::default(),
            single_wheel_friction: false,
            last_dt: 0.0,
            in_tick: false,
            surface_friction: std::collections::HashMap::new(),
            slot_friction: Vec::new(),
            colliders: Vec::new(),
            bodies: Vec::new(),
            contacts: Vec::new(),
            origin: DVec3::ZERO,
            matrix: [!0u32; 32],
            ignored_pairs: Vec::new(),
            joints: Vec::new(),
            timing: None,
            kin_hulls: Vec::new(),
            kin_contacts: Vec::new(),
            compounds: Vec::new(),
            compound_contacts: Vec::new(),
            collider_index: Default::default(),
            cand: Vec::new(),
            shape_cand: Vec::new(),
            shape_cand_at: Vec::new(),
            shape_cand_fresh: Vec::new(),
            shape_lever: Vec::new(),
            cand_feet: Vec::new(),
            settle_was: Vec::new(),
            settle_was_bodies: Vec::new(),
            settle_from: Vec::new(),
            rest_from: Vec::new(),
            sleeping_pairs: std::collections::HashMap::new(),
            index_fresh: false,
            indexed_hash: 0,
            level_edits: 0,
            level_edit_log: std::collections::VecDeque::new(),
            resting: Vec::new(),
            resting_check_elapsed: 0.0,
            last_revalidated_collider_count: usize::MAX,
            sanity: crate::sane::Sanity::default(),
        }
    }
}

/// A raycast result: the world hit point, the surface normal there, the distance
/// the ray travelled, and what it hit.
#[derive(Clone, Copy, Debug)]
pub struct RayHit {
    pub point: [f32; 3],
    pub normal: [f32; 3],
    pub distance: f32,
    /// ECS entity index of the node the ray hit (`None` for an anonymous test
    /// collider).
    ///
    /// The march has this in hand, and the shape queries carry it through as
    /// [`ShapeHit::eid`], so `raycast` and `spherecast` name the node they hit
    /// alike, as the scripting docs describe. The collider is in hand one
    /// line before the hit is built; nothing about this was unavailable.
    pub eid: Option<u32>,
}

/// Every face of the static colliders on the layers in `mask` that may cross
/// the sim-frame box `(lo, hi)`, in the sim frame: what a projected decal is
/// laid on. Sensors are skipped, as a ray skips them. The second value counts
/// the colliders in reach that have no faces to give (a sphere, a capsule, a
/// baked SDF), which a decal therefore cannot land on.
pub fn triangles_in_box(colliders: &[AnchoredCollider], lo: Vec3, hi: Vec3, mask: u32) -> (Vec<crate::FaceTri>, usize) {
    let mut out = Vec::new();
    let mut faceless = 0;
    // A box that is not a number holds no faces, and walking one is endless.
    if !(lo.is_finite() && hi.is_finite()) {
        return (out, faceless);
    }
    for c in colliders {
        if (mask >> c.layer) & 1 == 0 || c.sensor || !c.may_reach(lo, hi, 0.0) {
            continue;
        }
        let from = out.len();
        if !c.shape.triangles_in(lo - c.offset, hi - c.offset, &mut out) {
            faceless += 1;
            continue;
        }
        for t in &mut out[from..] {
            for p in &mut t.p {
                *p += c.offset;
            }
        }
    }
    (out, faceless)
}

/// The terrain chunks [`triangles_in_box`] would mesh on the spot for the
/// same box and layers, by the terrain node's entity index: none once their
/// collision meshes are in, so a caller that hands these to a worker first
/// lays its decal without meshing anything on its own thread.
pub fn unmeshed_ground_in_box(colliders: &[AnchoredCollider], lo: Vec3, hi: Vec3, mask: u32) -> Vec<(Option<u32>, [i32; 3])> {
    let mut out = Vec::new();
    if !(lo.is_finite() && hi.is_finite()) {
        return out;
    }
    for c in colliders {
        if (mask >> c.layer) & 1 == 0 || c.sensor || !c.may_reach(lo, hi, 0.0) {
            continue;
        }
        if let Some(t) = c.shape.chunk_terrain() {
            out.extend(t.unmeshed_in_box(lo - c.offset, hi - c.offset).into_iter().map(|ch| (c.eid, ch)));
        }
    }
    out
}

/// The first surface a ray meets among `colliders`, within `max_dist`.
///
/// Only colliders whose box (or bounding sphere) the ray crosses are asked at
/// all. A shape with an exact ray test (a triangle mesh walks its own cell
/// grid) answers directly; the rest, terrain fields and analytic shapes, are
/// sphere-traced together over the stretch of ray their boxes cover. The step
/// is capped at one unit so an unsigned mesh distance cannot overshoot, and
/// the march is bounded by its iteration budget (~512 units).
///
/// It used to march over EVERY collider at every step: a 3 m ground check on a
/// level of a hundred models cost ~20 µs, a 50 m miss ~40 µs.
///
/// `mask` filters by collision layer: bit `i` set = colliders on layer `i` are
/// testable (`!0` = everything, the no-filter default).
/// Is collider `c` one a query was told to pass through (its node named in
/// `exclude`)? A collider with no node is level geometry and never is.
fn excluded(c: &AnchoredCollider, exclude: &[u32]) -> bool {
    c.eid.is_some_and(|e| exclude.contains(&e))
}

pub fn raycast_colliders(
    colliders: &[AnchoredCollider],
    origin: Vec3,
    dir: Vec3,
    max_dist: f32,
    mask: u32,
) -> Option<RayHit> {
    cast_colliders(colliders, origin, dir, max_dist, mask, &[], false, &|_| true)
}

/// [`raycast_colliders`], passing through every collider whose node is in
/// `exclude`: what a script's `ignore` names, static ground and walls
/// included, not only bodies.
pub fn raycast_colliders_excluding(
    colliders: &[AnchoredCollider],
    origin: Vec3,
    dir: Vec3,
    max_dist: f32,
    mask: u32,
    exclude: &[u32],
) -> Option<RayHit> {
    cast_colliders(colliders, origin, dir, max_dist, mask, exclude, false, &|_| true)
}

/// [`raycast_colliders`], asking each collider its
/// [`ground_cast`](crate::CollisionShape::ground_cast) answer: the ray a
/// scatter prop is dropped onto the ground with.
pub fn raycast_ground_colliders(colliders: &[AnchoredCollider], origin: Vec3, dir: Vec3, max_dist: f32) -> Option<RayHit> {
    cast_colliders(colliders, origin, dir, max_dist, !0, &[], true, &|_| true)
}

/// [`raycast_ground_colliders`] over only the colliders `keep` accepts: the
/// rest are passed through as if they were not there. `keep` is asked only
/// of colliders the ray's path crosses, so a costly answer is paid for a
/// handful of colliders, not the level.
pub fn raycast_ground_colliders_where(
    colliders: &[AnchoredCollider],
    origin: Vec3,
    dir: Vec3,
    max_dist: f32,
    keep: &dyn Fn(&AnchoredCollider) -> bool,
) -> Option<RayHit> {
    cast_colliders(colliders, origin, dir, max_dist, !0, &[], true, keep)
}

#[allow(clippy::too_many_arguments)]
fn cast_colliders(
    colliders: &[AnchoredCollider],
    origin: Vec3,
    dir: Vec3,
    max_dist: f32,
    mask: u32,
    exclude: &[u32],
    ground: bool,
    keep: &dyn Fn(&AnchoredCollider) -> bool,
) -> Option<RayHit> {
    // A march stops within 0.02 of a surface, so a box grazed by that much
    // must still be marched.
    const SLACK: f32 = 0.05;
    let rd = dir.try_normalize()?;
    let mut best: Option<RayHit> = None;
    let mut marched: Vec<usize> = Vec::new();
    let (mut m_lo, mut m_hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for (i, c) in colliders.iter().enumerate() {
        // Sensors don't block rays either (a camera ray must pass through
        // a portal trigger exactly like the player does).
        if (mask >> c.layer) & 1 == 0 || c.sensor || excluded(c, exclude) {
            continue;
        }
        let span = match c.aabb().map(Ok).or_else(|| c.bounds().map(Err)) {
            Some(Ok((lo, hi))) => {
                crate::ray_box_span(origin, rd, lo - Vec3::splat(SLACK), hi + Vec3::splat(SLACK), max_dist)
            }
            Some(Err((centre, r))) => {
                let r = r + SLACK;
                let tc = (centre - origin).dot(rd);
                let d2 = (origin + rd * tc - centre).length_squared();
                (d2 <= r * r).then(|| {
                    let h = (r * r - d2).sqrt();
                    ((tc - h).max(0.0), (tc + h).min(max_dist))
                })
                .filter(|(a, b)| a <= b)
            }
            None => Some((0.0, max_dist)),
        };
        let Some((t0, t1)) = span else { continue };
        if !keep(c) {
            continue;
        }
        let answer = if ground { c.ground_cast(origin, rd, max_dist) } else { c.ray_cast(origin, rd, max_dist) };
        match answer {
            crate::RayAnswer::March => {
                marched.push(i);
                m_lo = m_lo.min(t0);
                m_hi = m_hi.max(t1);
            }
            crate::RayAnswer::Miss => {}
            crate::RayAnswer::Hit(t, n) => {
                if best.as_ref().is_none_or(|b| t < b.distance) {
                    best = Some(RayHit { point: (origin + rd * t).into(), normal: n.into(), distance: t, eid: c.eid });
                }
            }
        }
    }
    if marched.is_empty() {
        return best;
    }
    let stop = best.as_ref().map_or(max_dist, |b| b.distance).min(m_hi);
    let mut t = m_lo;
    for _ in 0..512 {
        if t > stop {
            break;
        }
        let p = origin + rd * t;
        let mut dmin = f32::MAX;
        let mut hit = 0usize;
        for &i in &marched {
            let d = colliders[i].distance(p);
            if d < dmin {
                dmin = d;
                hit = i;
            }
        }
        if !dmin.is_finite() {
            t += 1.0;
            continue;
        }
        if dmin < 0.02 {
            let c = &colliders[hit];
            let n = c.ray_normal(p, rd);
            return Some(RayHit { point: p.into(), normal: n.into(), distance: t, eid: c.eid });
        }
        t += dmin.clamp(0.02, 1.0); // cap so an unsigned mesh distance can't overshoot
    }
    best
}

/// How far outside a collider's box [`PhysicsWorld::raycast_surface`] still
/// asks it.
const SURFACE_SLACK: f32 = 0.05;

/// The march behind [`PhysicsWorld::raycast_surface`], over the candidate
/// colliders `cand` only.
///
/// A marched surface counts as hit inside `EPS`, and the crossing is bisected
/// back to where the distance first fell under it. Steps near a surface are
/// never shorter than `MIN_STEP`, so a grazing ray cannot spend the budget
/// creeping along it; the bisection is what takes back a step that went in.
fn surface_hit(colliders: &[AnchoredCollider], cand: &[u32], origin: Vec3, rd: Vec3, max_dist: f32) -> Option<RayHit> {
    const EPS: f32 = 0.002;
    const MIN_STEP: f32 = 0.004;
    let mut best: Option<RayHit> = None;
    let mut marched: Vec<usize> = Vec::new();
    let (mut m_lo, mut m_hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for &ci in cand {
        let i = ci as usize;
        let Some(c) = colliders.get(i) else { continue };
        if c.sensor {
            continue;
        }
        let span = match c.aabb().map(Ok).or_else(|| c.bounds().map(Err)) {
            Some(Ok((lo, hi))) => crate::ray_box_span(
                origin,
                rd,
                lo - Vec3::splat(SURFACE_SLACK),
                hi + Vec3::splat(SURFACE_SLACK),
                max_dist,
            ),
            Some(Err((centre, r))) => {
                let r = r + SURFACE_SLACK;
                let tc = (centre - origin).dot(rd);
                let d2 = (origin + rd * tc - centre).length_squared();
                (d2 <= r * r)
                    .then(|| {
                        let h = (r * r - d2).sqrt();
                        ((tc - h).max(0.0), (tc + h).min(max_dist))
                    })
                    .filter(|(a, b)| a <= b)
            }
            None => Some((0.0, max_dist)),
        };
        let Some((t0, t1)) = span else { continue };
        match c.ray_cast(origin, rd, max_dist) {
            crate::RayAnswer::March => {
                marched.push(i);
                m_lo = m_lo.min(t0);
                m_hi = m_hi.max(t1);
            }
            crate::RayAnswer::Miss => {}
            crate::RayAnswer::Hit(t, n) => {
                if best.as_ref().is_none_or(|b| t < b.distance) {
                    best = Some(RayHit { point: (origin + rd * t).into(), normal: n.into(), distance: t, eid: c.eid });
                }
            }
        }
    }
    if marched.is_empty() {
        return best;
    }
    let nearest = |t: f32| {
        let p = origin + rd * t;
        let mut dmin = f32::MAX;
        let mut hit = 0usize;
        for &i in &marched {
            let d = colliders[i].distance(p);
            if d < dmin {
                dmin = d;
                hit = i;
            }
        }
        (dmin, hit)
    };
    let stop = best.as_ref().map_or(max_dist, |b| b.distance).min(m_hi);
    let mut t = m_lo;
    let mut prev = t;
    for _ in 0..512 {
        if t > stop {
            break;
        }
        let (dmin, hit) = nearest(t);
        if !dmin.is_finite() {
            prev = t;
            t += 1.0;
            continue;
        }
        if dmin < EPS {
            let (mut out, mut inn, mut c) = (prev, t, hit);
            if inn > out {
                for _ in 0..10 {
                    let mid = 0.5 * (out + inn);
                    let (d, h) = nearest(mid);
                    if d < EPS {
                        inn = mid;
                        c = h;
                    } else {
                        out = mid;
                    }
                }
            }
            let p = origin + rd * inn;
            let col = &colliders[c];
            return Some(RayHit { point: p.into(), normal: col.ray_normal(p, rd).into(), distance: inn, eid: col.eid });
        }
        prev = t;
        t += if dmin < 0.02 { dmin.max(MIN_STEP) } else { dmin.min(1.0) };
    }
    best
}

/// A raycastable snapshot of a dynamic body, in the sim frame. Lent to the
/// script layer alongside the colliders so rays can hit players/crates and
/// identify which node they hit — and the thing `net.rewind` re-poses for
/// lag-compensated combat queries (`docs/multiplayer.md` §7): rewinding
/// moves these copies, never the bodies themselves.
#[derive(Clone, Copy, Debug)]
pub struct BodyHull {
    /// ECS entity index of the body's node.
    pub eid: u32,
    /// What it answers to when a query is told to pass through a node: its
    /// own node for a body, the assembly's root for one part of a craft, so
    /// a craft's ray that ignores the craft ignores every part of it.
    pub owner: u32,
    /// Body center, sim frame.
    pub pos: Vec3,
    pub radius: f32,
    pub shape: BodyShape,
    /// Capsule axis (kept along −gravity by the solver).
    pub up: Vec3,
    /// The body's collision-layer bit index, so masked raycasts filter dynamic
    /// bodies with the same bits as static geometry.
    pub layer: u8,
    /// How the body's box or outline is turned (identity when it does not
    /// rotate).
    pub orient: Quat,
}

impl BodyHull {
    /// How far the surface reaches from `pos`, for the shapes whose distance
    /// outside is exact, so that `distance(p) >= |p - pos| - reach`. `None`
    /// for a mesh hull, whose distance outside is the farthest face plane
    /// and can read less than that.
    pub fn bounding_radius(&self) -> Option<f32> {
        match self.shape {
            BodyShape::Sphere => Some(self.radius),
            BodyShape::Capsule { half_height } => Some(half_height + self.radius),
            BodyShape::Box { half } => Some(half.length()),
            BodyShape::Polygon { outline, half_depth } => Some(outline.reach().hypot(half_depth)),
            BodyShape::Hull(_) => None,
        }
    }

    /// Signed distance from sim-frame `p` to the hull surface.
    pub fn distance(&self, p: Vec3) -> f32 {
        let d = p - self.pos;
        // Box and outline are tested in the body's own axes.
        let local = self.orient.inverse() * d;
        match self.shape {
            BodyShape::Sphere => d.length() - self.radius,
            BodyShape::Capsule { half_height } => {
                let t = d.dot(self.up).clamp(-half_height, half_height);
                (d - self.up * t).length() - self.radius
            }
            BodyShape::Box { half } => {
                let q = local.abs() - half;
                q.max(Vec3::ZERO).length() + q.max_element().min(0.0)
            }
            BodyShape::Polygon { outline, half_depth } => {
                extrude(outline.distance(local.x, local.y), local.z, half_depth)
            }
            BodyShape::Hull(h) => h.distance(local),
        }
    }

    /// Outward unit normal at sim-frame `p` (central differences — rays only
    /// need it at the hit point).
    pub fn normal(&self, p: Vec3) -> Vec3 {
        const E: f32 = 1e-3;
        let n = Vec3::new(
            self.distance(p + Vec3::X * E) - self.distance(p - Vec3::X * E),
            self.distance(p + Vec3::Y * E) - self.distance(p - Vec3::Y * E),
            self.distance(p + Vec3::Z * E) - self.distance(p - Vec3::Z * E),
        );
        if n.length_squared() > 1e-12 {
            n.normalize()
        } else {
            Vec3::Y
        }
    }
}

/// Signed distance to an outline extruded `half_depth` either side of its
/// plane, from the 2D distance `d` and the depth `z`: outside is the length of
/// the positive parts, inside the larger of the two.
pub(crate) fn extrude(d: f32, z: f32, half_depth: f32) -> f32 {
    let dz = z.abs() - half_depth;
    d.max(0.0).hypot(dz.max(0.0)) + d.max(dz).min(0.0)
}

/// Sphere-trace a ray against a set of body hulls; the first surface within
/// `max_dist` as `(entity index, hit)`, or None. `exclude` lists entities the
/// ray passes through — the caster's own body (a swing traced from a
/// character's center must not hit the character), plus any explicit ignores
/// (a camera ray skipping the character it orbits). `mask` filters by collision
/// layer, same bits as [`raycast_colliders`] (`!0` = everything). Hull
/// distances are exact analytic SDFs, so the march takes full-distance steps.
pub fn raycast_hulls(
    hulls: &[BodyHull],
    origin: Vec3,
    dir: Vec3,
    max_dist: f32,
    exclude: &[u32],
    mask: u32,
) -> Option<(u32, RayHit)> {
    let rd = dir.try_normalize()?;
    // Who the ray can hit, decided once rather than again at every step: a
    // ray past a thousand-part craft it ignores walked the whole craft each
    // step to skip it.
    let hulls: Vec<&BodyHull> = hulls
        .iter()
        .filter(|h| !(exclude.contains(&h.eid) || exclude.contains(&h.owner)) && (mask >> h.layer) & 1 == 1)
        .collect();
    let mut t = 0.0f32;
    for _ in 0..512 {
        if t > max_dist {
            return None;
        }
        let p = origin + rd * t;
        let mut dmin = f32::MAX;
        let mut hit: Option<&BodyHull> = None;
        for &h in &hulls {
            let d = h.distance(p);
            if d < dmin {
                dmin = d;
                hit = Some(h);
            }
        }
        let h = hit?; // no (testable) hulls at all
        if dmin < 0.02 {
            return Some((
                h.eid,
                RayHit {
                    point: p.into(),
                    normal: h.normal(p).into(),
                    distance: t,
                    eid: Some(h.eid),
                },
            ));
        }
        t += dmin.max(0.02);
    }
    None
}

/// One thing a shape query found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeHit {
    /// The body or collider's ECS entity index (`None` for anonymous colliders).
    pub eid: Option<u32>,
    /// The closest point on the queried shape's surface to the thing it found.
    pub point: [f32; 3],
    /// Outward normal at `point`, pointing away from what was hit.
    pub normal: [f32; 3],
    /// Overlap depth for an overlap query; travel distance for a cast.
    pub distance: f32,
}

/// Everything a sphere of `radius` at `center` intersects.
///
/// Cheap by construction and exactly in this engine's idiom: every collider
/// already answers a signed distance, so "does this overlap" is
/// `distance(center) < radius` — no separate broadphase, no new geometry
/// kernels. Sensors are included (a hitbox wants to know it swept a trigger
/// volume); the ray queries skip them because a camera ray must pass through a
/// portal trigger, which is a different question.
pub fn overlap_sphere_colliders(
    colliders: &[AnchoredCollider],
    center: Vec3,
    radius: f32,
    mask: u32,
    exclude: &[u32],
) -> Vec<ShapeHit> {
    let mut out = Vec::new();
    for c in colliders {
        // A collider whose box is farther than the radius cannot be touched.
        if (mask >> c.layer) & 1 == 0 || excluded(c, exclude) || !c.may_reach(center, center, radius.max(0.0)) {
            continue;
        }
        let d = c.distance(center);
        if d < radius {
            let n = c.normal(center);
            out.push(ShapeHit {
                eid: c.eid,
                point: (center - n * d).into(),
                normal: n.into(),
                distance: radius - d,
            });
        }
    }
    out
}

/// Everything a sphere of `radius` at `center` intersects among body hulls.
///
/// This is the half a melee hitbox cares about, and the half lag compensation
/// moves: inside `net.rewind` the hulls handed in are the rewound ones, so an
/// overlap sees the world as the attacker saw it — the promise the netcode
/// design made for shape queries and only raycast had kept.
pub fn overlap_sphere_hulls(
    hulls: &[BodyHull],
    center: Vec3,
    radius: f32,
    exclude: &[u32],
    mask: u32,
) -> Vec<ShapeHit> {
    let mut out = Vec::new();
    for h in hulls {
        if exclude.contains(&h.eid) || exclude.contains(&h.owner) || (mask >> h.layer) & 1 == 0 {
            continue;
        }
        let d = h.distance(center);
        if d < radius {
            let n = h.normal(center);
            out.push(ShapeHit {
                eid: Some(h.eid),
                point: (center - n * d).into(),
                normal: n.into(),
                distance: radius - d,
            });
        }
    }
    out
}

/// Sweep a sphere of `radius` along a ray; the first thing it touches.
///
/// The same march `raycast_colliders` runs, with the radius subtracted from
/// every distance — which is what makes a swept sphere free here: an SDF's
/// `d - r` is the sphere's distance field. `exclude` and `mask` behave exactly
/// as they do for a ray, so `{layers = …}` means the same thing for both.
///
/// Only colliders whose box the swept sphere crosses are marched, the same
/// broadphase the ray has.
///
/// `skip_start`: a sphere that starts against a surface (a body resting on a
/// floor, casting along it) answers distance 0 at once, which blocks every
/// move. With it set, only what the sphere starts touching is let off: a
/// collider it starts against is met by a sphere shrunk to just inside it
/// (so a floor it slides along is not a hit, and a rise in that floor
/// ahead still is), and a body it starts against or inside is passed
/// through. Everything else is met at the full radius. Shrinking the whole
/// sweep to clear the nearest thing turned every cast near anything into a
/// thin one.
#[allow(clippy::too_many_arguments)]
pub fn spherecast(
    colliders: &[AnchoredCollider],
    hulls: &[BodyHull],
    origin: Vec3,
    dir: Vec3,
    radius: f32,
    max_dist: f32,
    exclude: &[u32],
    mask: u32,
    skip_start: bool,
) -> Option<ShapeHit> {
    // A march stops within 0.02 of a surface, so a box grazed by that much
    // must still be marched.
    const SLACK: f32 = 0.05;
    // A gap wider than the march's stop distance.
    const CLEAR: f32 = 0.03;
    // The longest step the march takes.
    const STEP_MAX: f32 = 1.0;
    let rd = dir.try_normalize()?;
    let r = radius.max(0.0);
    let near: Vec<&AnchoredCollider> = colliders
        .iter()
        .filter(|c| (mask >> c.layer) & 1 == 1 && !c.sensor && !excluded(c, exclude))
        .filter(|c| match c.aabb().map(Ok).or_else(|| c.bounds().map(Err)) {
            Some(Ok((lo, hi))) => {
                let grow = Vec3::splat(r + SLACK);
                crate::ray_box_span(origin, rd, lo - grow, hi + grow, max_dist).is_some()
            }
            Some(Err((centre, cr))) => {
                let reach = cr + r + SLACK;
                let tc = (centre - origin).dot(rd).clamp(0.0, max_dist);
                (origin + rd * tc - centre).length_squared() <= reach * reach
            }
            None => true,
        })
        .collect();
    // The radius each collider is met with, and the bodies passed through.
    let near_r: Vec<f32> = near
        .iter()
        .map(|c| {
            let d0 = if skip_start { c.distance(origin) } else { f32::INFINITY };
            if d0 - r < CLEAR { (d0 - CLEAR).max(0.0) } else { r }
        })
        .collect();
    // A hull farther from the whole path than a step can ever be long is
    // never the nearest thing that limits a step or stops the sweep: each
    // step is at most a unit, so dropping it changes no step. That is what
    // keeps a cast beside a thousand-part craft from asking every part its
    // distance at every step. Only the shapes whose distance is exact
    // outside are dropped by their sphere; a mesh hull's understates.
    let far_from_path = |h: &BodyHull| {
        #[cfg(test)]
        if REFERENCE_SWEEP.with(|r| r.get()) {
            return false;
        }
        let Some(reach) = h.bounding_radius() else { return false };
        let tc = (h.pos - origin).dot(rd).clamp(0.0, max_dist.max(0.0));
        let gap = (origin + rd * tc).distance(h.pos) - reach - r;
        gap > STEP_MAX * 1.01 + SLACK
    };
    let live = |h: &&BodyHull| {
        !(exclude.contains(&h.eid) || exclude.contains(&h.owner))
            && (mask >> h.layer) & 1 == 1
            && !far_from_path(h)
            && !(skip_start && h.distance(origin) - r < CLEAR)
    };
    let hulls: Vec<&BodyHull> = hulls.iter().filter(live).collect();
    #[cfg(test)]
    SWEPT_HULLS.with(|n| n.set(n.get() + hulls.len() as u64));
    let mut t = 0.0f32;
    for _ in 0..512 {
        if t > max_dist {
            return None;
        }
        let p = origin + rd * t;
        let mut dmin = f32::MAX;
        let mut best: Option<(Result<&AnchoredCollider, &BodyHull>, f32)> = None;
        for (k, &c) in near.iter().enumerate() {
            let d = c.distance(p) - near_r[k];
            if d < dmin {
                dmin = d;
                best = Some((Ok(c), near_r[k]));
            }
        }
        for &h in &hulls {
            let d = h.distance(p) - r;
            if d < dmin {
                dmin = d;
                best = Some((Err(h), r));
            }
        }
        let (best, r) = best?; // nothing testable in range at all
        if dmin < 0.02 {
            // A sphere's centre stops a radius off the surface, where the
            // closest point gives a real direction. A zero radius is a ray,
            // which stops on the surface.
            let (eid, n) = match best {
                Ok(c) if r > 0.0 => (c.eid, c.normal(p)),
                Ok(c) => (c.eid, c.ray_normal(p, rd)),
                Err(h) => (Some(h.eid), h.normal(p)),
            };
            // The contact is on the swept sphere's surface, not its centre.
            return Some(ShapeHit {
                eid,
                point: (p - n * r).into(),
                normal: n.into(),
                distance: t,
            });
        }
        // Same floor as the ray march: an SDF that reports a huge sentinel far
        // from any surface must not let the sweep step over thin geometry.
        t += dmin.clamp(0.02, STEP_MAX);
    }
    None
}

/// Sweep a vertical capsule (the shape a character actually is) along a ray.
///
/// Approximated as spheres at the two cap centres, which is exact for the caps
/// and conservative along the barrel — and matches how the solver treats a
/// capsule body, so a cast agrees with the movement it is predicting.
#[allow(clippy::too_many_arguments)]
pub fn capsulecast(
    colliders: &[AnchoredCollider],
    hulls: &[BodyHull],
    origin: Vec3,
    dir: Vec3,
    radius: f32,
    half_height: f32,
    up: Vec3,
    max_dist: f32,
    exclude: &[u32],
    mask: u32,
    skip_start: bool,
) -> Option<ShapeHit> {
    let u = up.try_normalize().unwrap_or(Vec3::Y);
    let h = (half_height - radius).max(0.0);
    let a = spherecast(colliders, hulls, origin + u * h, dir, radius, max_dist, exclude, mask, skip_start);
    let b = spherecast(colliders, hulls, origin - u * h, dir, radius, max_dist, exclude, mask, skip_start);
    match (a, b) {
        (Some(a), Some(b)) => Some(if a.distance <= b.distance { a } else { b }),
        (Some(a), None) => Some(a),
        (None, b) => b,
    }
}

/// Most points a 2D box cast puts along a side: a quarter unit apart, the
/// sides of a box 256 units across. Past that they spread out, rather than a
/// box of endless size asking for endless points.
const BOX_CAST_POINTS: usize = 1024;

/// Points along the edges of a box in the XY plane, no more than `step` apart,
/// pulled `inset` in from each side.
fn box_edge_points(centre: Vec3, half: [f32; 2], inset: f32, step: f32) -> Vec<Vec3> {
    let (hx, hy) = ((half[0] - inset).max(0.0), (half[1] - inset).max(0.0));
    let along = |len: f32| ((2.0 * len / step).ceil() as usize).clamp(1, BOX_CAST_POINTS);
    let mut out = Vec::new();
    let nx = along(hx);
    for i in 0..=nx {
        let x = -hx + 2.0 * hx * i as f32 / nx as f32;
        out.push(centre + Vec3::new(x, hy, 0.0));
        out.push(centre + Vec3::new(x, -hy, 0.0));
    }
    let ny = along(hy);
    for j in 1..ny {
        let y = -hy + 2.0 * hy * j as f32 / ny as f32;
        out.push(centre + Vec3::new(hx, y, 0.0));
        out.push(centre + Vec3::new(-hx, y, 0.0));
    }
    out
}

/// Sweep a box held in the XY plane — a 2D body's shape — along `dir`, and
/// report the first thing it would touch.
///
/// Cast from points round the box's edge, a quarter unit apart at most, each
/// a thin sphere just inside the edge. A level of one-unit tiles cannot hide a
/// ledge between two of them, and the box's own edge is where a 2D body
/// actually meets the world, so the answer agrees with how it would move.
#[allow(clippy::too_many_arguments)]
pub fn boxcast(
    colliders: &[AnchoredCollider],
    hulls: &[BodyHull],
    origin: Vec3,
    dir: Vec3,
    half: [f32; 2],
    max_dist: f32,
    exclude: &[u32],
    mask: u32,
    skip_start: bool,
) -> Option<ShapeHit> {
    // Samples sit a little inside the edge and are a little smaller than
    // that, so a box resting on a floor is not touching it with every sample
    // before it has moved: sliding along the ground is not a hit.
    const INSET: f32 = 0.06;
    const RADIUS: f32 = 0.03;
    let mut best: Option<ShapeHit> = None;
    for p in box_edge_points(origin, half, INSET, 0.25) {
        if let Some(h) = spherecast(colliders, hulls, p, dir, RADIUS, max_dist, exclude, mask, skip_start)
            && best.is_none_or(|b| h.distance < b.distance)
        {
            best = Some(h);
        }
    }
    best
}

/// Everything a box held in the XY plane overlaps, deepest first: static
/// colliders and body hulls, each once.
pub fn overlap_box_2d(
    colliders: &[AnchoredCollider],
    hulls: &[BodyHull],
    centre: Vec3,
    half: [f32; 2],
    exclude: &[u32],
    mask: u32,
) -> Vec<ShapeHit> {
    let mut points = box_edge_points(centre, half, 0.0, 0.25);
    // …and the inside, so a box wholly within something still overlaps it.
    let across = |h: f32| ((2.0 * h / 0.25).ceil() as usize).clamp(1, BOX_CAST_POINTS);
    let (nx, ny) = (across(half[0]), across(half[1]));
    for i in 1..nx {
        for j in 1..ny {
            let x = -half[0] + 2.0 * half[0] * i as f32 / nx as f32;
            let y = -half[1] + 2.0 * half[1] * j as f32 / ny as f32;
            points.push(centre + Vec3::new(x, y, 0.0));
        }
    }
    let deepest = |dist: &dyn Fn(Vec3) -> f32| {
        points.iter().map(|p| (dist(*p), *p)).fold((f32::INFINITY, centre), |a, b| if b.0 < a.0 { b } else { a })
    };
    let mut out = Vec::new();
    // Only a collider whose box reaches the query's can hold one of its
    // points: without this every point was asked of every collider in the
    // world, 20-odd mesh distances each for a 2D level's hundreds of room
    // meshes, and a melee hitbox cost a tenth of a millisecond.
    let (lo, hi) = (centre - Vec3::new(half[0], half[1], 0.0), centre + Vec3::new(half[0], half[1], 0.0));
    for c in colliders {
        if (mask >> c.layer) & 1 == 0 || c.sensor || excluded(c, exclude) || !c.may_reach(lo, hi, 0.0) {
            continue;
        }
        let (d, p) = deepest(&|q| c.distance(q));
        if d < 0.0 {
            let n = c.normal(p);
            out.push(ShapeHit { eid: c.eid, point: p.into(), normal: n.into(), distance: -d });
        }
    }
    for h in hulls {
        if exclude.contains(&h.eid) || exclude.contains(&h.owner) || (mask >> h.layer) & 1 == 0 {
            continue;
        }
        let (d, p) = deepest(&|q| h.distance(q));
        if d < 0.0 {
            let n = h.normal(p);
            out.push(ShapeHit { eid: Some(h.eid), point: p.into(), normal: n.into(), distance: -d });
        }
    }
    out.sort_by(|a, b| b.distance.total_cmp(&a.distance));
    out
}

/// How far a body may move in one substep, as a fraction of its radius,
/// before the move is swept rather than taken whole ([`PhysicsWorld::swept_move`]).
/// Half a radius is 21 m/s for a 0.35 m capsule at 120 Hz.
pub const SWEEP_FRACTION: f32 = 0.5;

/// The surface a swept move stopped at.
#[derive(Clone, Copy, Debug)]
struct SweptHit {
    collider: usize,
    point: Vec3,
    normal: Vec3,
    /// The speed taken out of the move, summed over every stop.
    dv: f32,
}

impl PhysicsWorld {
    pub fn new(gravity: GravityField) -> Self {
        Self { gravity, ..Default::default() }
    }

    /// Add a collider whose data is in absolute world coordinates (anchor = 0).
    pub fn add_collider(&mut self, shape: Box<dyn CollisionShape>) -> usize {
        self.add_collider_at(DVec3::ZERO, shape)
    }

    /// Add a collider whose data is expressed relative to `anchor` (a world point,
    /// full `f64`). Bake geometry near its own anchor and pass the anchor here —
    /// that's what keeps collision exact for content placed far from the world origin.
    pub fn add_collider_at(&mut self, anchor: DVec3, shape: Box<dyn CollisionShape>) -> usize {
        self.add_collider_on(anchor, shape, 0)
    }

    /// [`Self::add_collider_at`], on a specific collision layer (bit index).
    pub fn add_collider_on(
        &mut self,
        anchor: DVec3,
        shape: Box<dyn CollisionShape>,
        layer: u8,
    ) -> usize {
        self.add_collider_tagged(anchor, shape, layer, None, false)
    }

    /// The full-fat registration: layer bit + source entity (what collision
    /// events name) + the sensor flag (a trigger — events without blocking).
    pub fn add_collider_tagged(
        &mut self,
        anchor: DVec3,
        shape: Box<dyn CollisionShape>,
        layer: u8,
        eid: Option<u32>,
        sensor: bool,
    ) -> usize {
        let offset = (anchor - self.origin).as_vec3();
        self.colliders.push(AnchoredCollider { shape, anchor, layer, eid, sensor, one_way: None, offset });
        self.colliders.len() - 1
    }

    /// Put `shape` in place of node `eid`'s collider, at the same index, or
    /// add it when the node has none: the level changes where that one
    /// collider is and nowhere else. Contacts are dropped, as removing a
    /// collider drops them, and every sleeper is checked against its ground
    /// again, as when the collider set is replaced.
    pub fn replace_collider_of(&mut self, eid: u32, anchor: DVec3, shape: Box<dyn CollisionShape>, layer: u8) -> usize {
        let offset = (anchor - self.origin).as_vec3();
        let at = match self.colliders.iter().position(|c| c.eid == Some(eid)) {
            Some(i) => {
                self.colliders[i] = AnchoredCollider { shape, anchor, layer, eid: Some(eid), sensor: false, one_way: None, offset };
                // Anything else the node baked goes: a terrain node has one collider.
                let mut k = 0;
                self.colliders.retain(|c| {
                    k += 1;
                    k - 1 == i || c.eid != Some(eid)
                });
                i
            }
            None => self.add_collider_tagged(anchor, shape, layer, Some(eid), false),
        };
        self.contacts.clear();
        self.note_level_edit(&[None]);
        self.index_fresh = false;
        self.revalidate_sleeping_bodies();
        self.revalidate_sleeping_compounds();
        at
    }

    /// Recenter the sim's local frame on `new_origin` (a world point; pass a
    /// whole-number position so the shift is exact in f32). Bodies, contacts and
    /// gravity centers shift by the delta; collider offsets are recomputed from
    /// their `f64` anchors. World-space positions are unchanged — a rebase is
    /// invisible outside the sim.
    pub fn rebase(&mut self, new_origin: DVec3) {
        let delta = (self.origin - new_origin).as_vec3(); // added to local positions
        if delta == Vec3::ZERO {
            return;
        }
        for b in &mut self.bodies {
            b.pos += delta;
            b.prev_pos += delta;
            b.home += delta;
        }
        for c in &mut self.compounds {
            c.pos += delta;
            c.prev_pos += delta;
        }
        for (p, _) in self.settle_from.iter_mut().chain(&mut self.rest_from) {
            *p += delta;
        }
        for cc in &mut self.compound_contacts {
            cc.point += delta;
        }
        for c in &mut self.contacts {
            c.point += delta;
        }
        for h in &mut self.kin_hulls {
            h.pos += delta;
        }
        for j in &mut self.joints {
            // A grip on a collider is relative to it, and the collider moved.
            if j.on_collider.is_none() {
                j.world += delta;
            }
            if let Some(t) = &mut j.target {
                *t += delta;
            }
        }
        for (_, _, p, _) in &mut self.kin_contacts {
            *p += delta;
        }
        // Every source with a centre moves with the frame. A planet's pull
        // left behind pointed at where the planet had been in the old frame,
        // kilometres off, for the tick until the rails rebuilt the field: up
        // swung by as much as 88° on every recentre.
        for s in &mut self.gravity.sources {
            match s {
                GravitySource::Point { center, .. } | GravitySource::InvSq { center, .. } => *center += delta,
                _ => {}
            }
        }
        // Water too, or it sat a recentre away from its basin for the tick.
        for v in &mut self.water.volumes {
            match &mut v.shape {
                crate::WaterShape::Sphere { center, .. } | crate::WaterShape::Box { center, .. } => *center += delta,
                crate::WaterShape::Declared { origin, .. } => *origin = new_origin,
            }
            v.carry.about += delta;
        }
        self.origin = new_origin;
        for c in &mut self.colliders {
            c.offset = (c.anchor - new_origin).as_vec3();
        }
    }

    /// Carry the sim's whole frame by `delta` through the world, exactly: a
    /// planet on rails moving everything on it. The origin moves by `delta`
    /// and nothing in the sim frame moves at all, so what rides is carried
    /// with no rounding. Shifting each body and re-anchoring its ground
    /// rounds both, by up to half an `f32` step at their distance from the
    /// origin, a different way every tick: kilometres out that is a few
    /// tenths of a millimetre a tick, which the contact pass answers with
    /// a few cm/s of push, and nothing on the moving ground ever slept.
    ///
    /// Colliders `rides` picks keep their sim-frame offset and move their
    /// anchor by `delta`. The rest stay where they are in the world, so they
    /// move by `-delta` in the sim frame. Every body, assembly, contact, joint
    /// anchor, gravity source and water volume rides. A caller with something
    /// that does not (a body in another frame, a field that stays put)
    /// shifts it back itself, as it would any other move.
    pub fn ride(&mut self, delta: DVec3, rides: impl Fn(&AnchoredCollider) -> bool) {
        if delta == DVec3::ZERO {
            return;
        }
        self.origin += delta;
        for c in &mut self.colliders {
            if rides(c) {
                c.anchor += delta;
            } else {
                c.offset = (c.anchor - self.origin).as_vec3();
            }
        }
    }

    /// The live collider set, for a caller that needs to run its own query
    /// shape over it (a masked line-of-sight test, say).
    pub fn colliders(&self) -> &[AnchoredCollider] {
        &self.colliders
    }

    /// Cast a ray against every collider; the first surface hit within `max_dist`, else
    /// None. See [`raycast_colliders`].
    pub fn raycast(&self, origin: Vec3, dir: Vec3, max_dist: f32) -> Option<RayHit> {
        raycast_colliders(&self.colliders, origin, dir, max_dist, !0)
    }

    /// [`Self::raycast`] for dropping a prop onto the ground: the same hit,
    /// found without doing lasting work for it (see
    /// [`CollisionShape::ground_cast`]).
    pub fn raycast_ground(&self, origin: Vec3, dir: Vec3, max_dist: f32) -> Option<RayHit> {
        raycast_ground_colliders(&self.colliders, origin, dir, max_dist)
    }

    /// [`Self::raycast_ground`] over only the colliders `keep` accepts (see
    /// [`raycast_ground_colliders_where`]).
    pub fn raycast_ground_where(
        &self,
        origin: Vec3,
        dir: Vec3,
        max_dist: f32,
        keep: &dyn Fn(&AnchoredCollider) -> bool,
    ) -> Option<RayHit> {
        raycast_ground_colliders_where(&self.colliders, origin, dir, max_dist, keep)
    }

    /// Bring the collider broadphase up to date for queries made between
    /// steps. Cheap when nothing changed: the grid is rebuilt only when the
    /// hash of what it is built from moved.
    pub fn index_colliders(&mut self) {
        self.reindex_colliders();
    }

    /// [`Self::raycast`] for a point that comes to rest on what it hits (a
    /// particle): only the colliders the broadphase puts near the segment are
    /// asked, and a marched surface is found to within a couple of millimetres
    /// instead of [`raycast_colliders`]' two centimetres — so a point held a
    /// centimetre off a floor does not count as touching it at the start of
    /// every step. Triggers never block it. Call [`Self::index_colliders`]
    /// first, after any change to the collider set.
    pub fn raycast_surface(&self, origin: Vec3, dir: Vec3, max_dist: f32) -> Option<RayHit> {
        let rd = dir.try_normalize()?;
        let mut cand = Vec::new();
        if self.indexed_hash == 0 {
            // Never indexed: an empty grid would offer nothing at all.
            cand.extend(0..self.colliders.len() as u32);
        } else {
            self.collider_index.segment(origin, origin + rd * max_dist, SURFACE_SLACK, &mut cand);
            cand.sort_unstable();
            cand.dedup();
        }
        surface_hit(&self.colliders, &cand, origin, rd, max_dist)
    }

    /// Record one in-place edit of the level and where it reached: each
    /// region a world-space bounding sphere, `None` for "somewhere in the
    /// collider". Bumps [`Self::level_edits`] once however many regions it names.
    pub fn note_level_edit(&mut self, regions: &[Option<(DVec3, f64)>]) {
        self.level_edits += 1;
        let seq = self.level_edits;
        if regions.is_empty() {
            self.level_edit_log.push_back((seq, None));
        }
        for r in regions {
            self.level_edit_log.push_back((seq, *r));
        }
        while self.level_edit_log.len() > LEVEL_EDIT_LOG {
            self.level_edit_log.pop_front();
        }
    }

    /// A number that changes when the level changes shape: a collider added,
    /// removed or resized, or edited in place. Not when the level only moves —
    /// a world on rails re-anchors its colliders every tick, and what rests on
    /// it is carried with it.
    pub fn level_revision(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        self.level_edits.hash(&mut h);
        self.colliders.len().hash(&mut h);
        for c in &self.colliders {
            c.eid.hash(&mut h);
            if let Some((centre, r)) = c.shape.bounds() {
                centre.x.to_bits().hash(&mut h);
                centre.y.to_bits().hash(&mut h);
                centre.z.to_bits().hash(&mut h);
                r.to_bits().hash(&mut h);
            }
        }
        h.finish()
    }

    pub fn add_body(&mut self, body: Body) -> usize {
        self.bodies.push(body);
        self.resting.push(Vec::new());
        self.bodies.len() - 1
    }

    /// Advance the simulation by `dt` seconds. Call on a fixed timestep (e.g. 1/120 s
    /// via an accumulator) for stability, not the variable render delta. Field-indexed
    /// throughout so the per-body collider/gravity/contact accesses stay borrow-clean.
    /// Rebuild the collider broadphase from the current collider set.
    pub(crate) fn reindex_colliders(&mut self) {
        // A collider with no bound (a plane, a terrain field) is handed in with
        // an infinite radius, which the grid files as oversized and therefore
        // offers to every query. That is what makes this a pure narrowing:
        // nothing the scan tested can stop being tested. (Meshes carry a real
        // bound now — a level of a couple of hundred of them was being offered
        // whole to every body every tick.)
        let items = self.colliders.iter().map(|c| match c.bounds() {
            Some((centre, r)) => (centre, r),
            None => (Vec3::ZERO, f32::INFINITY),
        });
        // Called every tick, because the driver lends the collider list to the
        // script host and hands it back every frame, and nothing here can tell
        // a returned list from a replaced one. The grid does not need to: it is
        // a pure function of the `(centre, radius)` sequence, so the sequence
        // is hashed and an equal hash is an equal grid. Hashing what the index
        // is built from — rather than, say, the list's pointer — is what makes
        // this safe: a replaced list that happens to land on the same address
        // would fool a pointer, and a rebase (which moves every centre) or a
        // shape edit that changed a bound cannot fool this.
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        for (c, r) in items.clone() {
            c.x.to_bits().hash(&mut h);
            c.y.to_bits().hash(&mut h);
            c.z.to_bits().hash(&mut h);
            r.to_bits().hash(&mut h);
        }
        let hash = h.finish().max(1); // 0 is "never built"
        if hash != self.indexed_hash {
            self.collider_index.rebuild(items);
            self.indexed_hash = hash;
            #[cfg(test)]
            REINDEXES.with(|c| c.set(c.get() + 1));
        }
        self.index_fresh = true;
    }

    /// Replace the static collider set — a scene reload, or a chunk streaming
    /// in or out — and wake any sleeping body whose ground this may have
    /// pulled out from under it.
    ///
    /// A chunk unloading its colliders out from under a sleeping mug must not
    /// leave the mug floating in stale-rest state forever, so this errs
    /// toward waking: a body with nothing at all nearby afterwards wakes,
    /// however far off it was resting versus merely near something — a false
    /// wake costs one ordinary step; a missed one costs a floating prop
    /// nobody notices until they walk past it.
    pub fn set_colliders(&mut self, colliders: Vec<AnchoredCollider>) {
        // Called once per real frame whether or not anything streamed: the
        // caller hands back the list the script host held for raycasts, which
        // is the same list unless a chunk loaded or unloaded this frame.
        // Without this check every sleeping body would pay a full reindex and
        // broadphase query every frame. A length mismatch is a cheap,
        // conservative sign that the list was replaced; it misses a
        // same-length swap, which `Self::step`'s periodic call to
        // `revalidate_sleeping_bodies` catches on a bounded delay.
        let replaced = colliders.len() != self.last_revalidated_collider_count;
        self.colliders = colliders;
        self.index_fresh = false;
        if replaced {
            self.last_revalidated_collider_count = self.colliders.len();
            self.revalidate_sleeping_bodies();
            self.revalidate_sleeping_compounds();
        }
    }

    /// Re-derive every sleeping body's `resting` cache against the current
    /// collider set, waking any body that finds nothing there any more.
    ///
    /// Errs toward waking: a false wake costs one ordinary step, a missed one
    /// costs a floating prop nobody notices until they walk past it. A no-op
    /// when nobody is asleep.
    ///
    /// Called for the two ways a body's ground can change: from
    /// `Self::set_colliders` when the collider list is replaced (a streamed
    /// chunk), and from `Self::step`'s periodic safety net when geometry
    /// changes in place (terrain sculpting, a map edit).
    ///
    /// Non-driven bodies only. A driven (rollback-owned) body is stepped
    /// through `PhysicsWorld::step_body` alone, the one per-tick point a live
    /// tick and its resimulation both call; neither of this function's callers
    /// runs during a resimulation, so `step_body` re-derives a driven body's
    /// resting cache itself, every asleep tick.
    fn revalidate_sleeping_bodies(&mut self) {
        if !self.bodies.iter().any(|b| b.asleep && !b.driven) {
            return; // the common case: nobody (non-driven) is asleep
        }
        self.reindex_colliders();
        for bi in 0..self.bodies.len() {
            if !self.bodies[bi].asleep || self.bodies[bi].driven {
                continue;
            }
            let fresh = self.find_resting_contacts(bi);
            // A body gravity does not pull (a flyer, a hovering prop) cannot
            // fall off anything, so nothing under it going away is a reason to
            // wake it: slept in mid-air, it stays where it was put. Waking it
            // put every dozing flyer of a level back into the solver at the
            // next check, a body step each per tick for nothing.
            if fresh.is_empty() && self.bodies[bi].use_gravity && !self.held_by_a_joint(crate::joints::Link::Body(bi)) {
                self.bodies[bi].wake_for(crate::body::WakeReason::Ground);
            } else {
                self.resting[bi] = fresh;
            }
        }
    }

    /// Start or stop timing the steps by stage and by owner
    /// ([`StepTiming`]). Off by default; stopping drops what was collected.
    pub fn time_steps(&mut self, on: bool) {
        match (on, self.timing.is_some()) {
            (true, false) => self.timing = Some(Box::default()),
            (false, true) => self.timing = None,
            _ => {}
        }
    }

    /// What the steps since the last call cost, and start again; `None`
    /// while timing is off.
    pub fn take_timing(&mut self) -> Option<StepTiming> {
        self.timing.as_mut().map(|t| std::mem::take(&mut **t))
    }

    /// Milliseconds since `t`, when timing.
    fn lap(t: Option<floptle_core::time::Instant>) -> f32 {
        t.map(|t| t.elapsed().as_secs_f32() * 1000.0).unwrap_or(0.0)
    }

    /// Open a tick made of several [`Self::step`]s: each body's feet report
    /// starts again from nothing, and sums over the steps until
    /// [`Self::end_tick`]. A driver-stepped body is left to its driver.
    pub fn begin_tick(&mut self) {
        self.in_tick = true;
        for b in self.bodies.iter_mut().filter(|b| !b.driven) {
            b.begin_tick();
        }
    }

    /// Close the tick [`Self::begin_tick`] opened: a one-tick snap skip is
    /// spent.
    pub fn end_tick(&mut self) {
        self.in_tick = false;
        for b in self.bodies.iter_mut().filter(|b| !b.driven) {
            b.end_tick();
        }
    }

    pub fn step(&mut self, dt: f32) {
        // Called on its own, a step is a whole tick.
        let own_tick = !self.in_tick;
        if own_tick {
            self.begin_tick();
        }
        self.step_inner(dt);
        if own_tick {
            self.end_tick();
        }
    }

    fn step_inner(&mut self, dt: f32) {
        let dt = sane_dt(dt); // guard against a huge stalled frame
        self.last_dt = dt;
        let timed = self.timing.is_some();
        let clock = || timed.then(floptle_core::time::Instant::now);
        let t = clock();
        // Before anything is asked about where the bodies are going: a state
        // the step cannot work from is stopped here, not walked.
        self.quarantine_all();
        self.reindex_colliders();
        self.mesh_ground_ahead();
        self.release_far_ground();
        let broadphase = Self::lap(t);
        self.contacts.clear();
        self.kin_contacts.clear();
        self.compound_contacts.clear();
        let sweeps0 = self.timing.as_ref().map(|t| t.sweeps_ms).unwrap_or(0.0);
        let mut was = std::mem::take(&mut self.settle_was_bodies);
        was.clear();
        if !self.joints.is_empty() {
            was.extend(self.bodies.iter().map(|b| if b.asleep { SLEEP_SETTLE_TIME } else { b.sleep_time }));
        }
        self.settle_was_bodies = was;
        if self.single_wheel_friction {
            self.mark_tyres();
        }
        let t_moves = clock();
        for bi in 0..self.bodies.len() {
            // Driver-stepped bodies advance through `Sim::step_body_tick`
            // instead — see `Body::driven`.
            if !self.bodies[bi].driven {
                let t = clock();
                self.step_body(bi, dt);
                if let Some(tm) = self.timing.as_mut() {
                    tm.charge(self.bodies[bi].owner, Self::lap(t));
                }
            }
        }
        // Where each settle timer stood before the step: see `Self::settle`.
        let mut was = std::mem::take(&mut self.settle_was);
        was.clear();
        was.extend(self.compounds.iter().map(|c| if c.asleep { SLEEP_SETTLE_TIME } else { c.sleep_time }));
        self.settle_was = was;
        for ci in 0..self.compounds.len() {
            let t = clock();
            self.step_compound(ci, dt);
            if let Some(tm) = self.timing.as_mut() {
                tm.charge(self.compounds[ci].owner, Self::lap(t));
            }
        }
        let moves = Self::lap(t_moves);
        // Joints after the bodies have moved and before they are pushed apart,
        // so a hinged arm is held to its shoulder and still kept out of a wall.
        let t = clock();
        self.solve_joints(dt);
        let joints = Self::lap(t);
        // Compounds against each other and against bodies, once everything
        // has made its own move. Never moves a driven body; see `pairs.rs`.
        let t = clock();
        self.resolve_pairs();
        let pairs = Self::lap(t);
        self.age_ignored_pairs(dt);
        // Safety net for geometry that changed in place under a sleeping
        // body — terrain sculpting, a map edit — which `set_colliders`
        // cannot see because nothing replaced the collider list.
        // Only sleeping bodies are checked, at most once
        // per `SLEEP_REVALIDATE_INTERVAL`.
        let t = clock();
        self.resting_check_elapsed += dt;
        if self.resting_check_elapsed >= SLEEP_REVALIDATE_INTERVAL {
            self.resting_check_elapsed = 0.0;
            self.revalidate_sleeping_bodies();
        }
        self.settle(dt);
        self.recheck_sleeping_compounds(dt);
        // And after: what the joints and the pairs made of the moves is what
        // the writeback hands the game.
        self.quarantine_all();
        let sleep = Self::lap(t);
        self.index_fresh = false;
        if let Some(tm) = self.timing.as_mut() {
            tm.steps += 1;
            tm.broadphase_ms += broadphase;
            tm.static_ms += (moves - (tm.sweeps_ms - sweeps0)).max(0.0);
            tm.joints_ms += joints;
            tm.pairs_ms += pairs;
            tm.sleep_ms += sleep;
        }
    }

    /// Every body (but those a rollback driver steps, which
    /// [`Self::step_body`] checks itself) and every assembly, through
    /// [`Self::quarantine_body`] and [`Self::quarantine_compound`].
    fn quarantine_all(&mut self) {
        for bi in 0..self.bodies.len() {
            if !self.bodies[bi].driven {
                self.quarantine_body(bi);
            }
        }
        for ci in 0..self.compounds.len() {
            self.quarantine_compound(ci);
        }
    }

    /// Stop body `bi` if its state is one the step cannot work from: a
    /// position, orientation, velocity or spin that is not finite, or past
    /// [`crate::MAX_REACH`], [`crate::MAX_SPEED`] or [`crate::MAX_SPIN`]. It
    /// goes back to its last pose that was (where its step began, or where
    /// it is if that pose is still good), at rest and asleep, and the log
    /// names it. With no such pose to go back to, it is switched off at the
    /// origin. Deterministic, from the state alone, so a replay stops it on
    /// the same step. A body whose state is good is not written at all.
    /// Returns whether it was stopped.
    pub fn quarantine_body(&mut self, bi: usize) -> bool {
        #[cfg(test)]
        if crate::sane::CHECKS_OFF.with(|o| o.get()) {
            return false;
        }
        let b = &self.bodies[bi];
        if !b.live() {
            return false;
        }
        let Some(why) = crate::sane::fault(b.pos, b.orient, b.vel, b.ang_vel, b.hold.is_finite()) else {
            return false;
        };
        let owner = b.owner;
        let b = &mut self.bodies[bi];
        let back = if crate::sane::pose_ok(b.pos, b.orient) {
            true
        } else if crate::sane::pose_ok(b.prev_pos, b.prev_orient) {
            b.pos = b.prev_pos;
            b.orient = b.prev_orient;
            true
        } else {
            false
        };
        b.vel = Vec3::ZERO;
        b.ang_vel = Vec3::ZERO;
        b.hold = Vec3::ZERO;
        b.owed_load = 0.0;
        if !b.up.is_finite() || b.rotates && b.shape_is_capsule() {
            b.up = if b.rotates { b.orient * Vec3::Y } else { Vec3::Y };
        }
        if !back {
            b.pos = Vec3::ZERO;
            b.orient = Quat::IDENTITY;
            b.active = false;
        }
        b.prev_pos = b.pos;
        b.prev_orient = b.orient;
        let how = if !back {
            "switched off: it had no finite pose to go back to"
        } else if b.kinematic {
            "stopped where it last was finite"
        } else {
            self.bodies[bi].asleep = false;
            self.set_asleep(bi, true);
            "stopped where it last was finite and put to sleep"
        };
        self.sanity.quarantine(owner, &why, how);
        true
    }

    /// [`Self::quarantine_body`], for assembly `ci`: its held force and
    /// torque must be finite too.
    pub fn quarantine_compound(&mut self, ci: usize) -> bool {
        #[cfg(test)]
        if crate::sane::CHECKS_OFF.with(|o| o.get()) {
            return false;
        }
        let c = &self.compounds[ci];
        if !c.live() {
            return false;
        }
        let pushes = c.force.is_finite() && c.torque.is_finite();
        let Some(why) = crate::sane::fault(c.pos, c.orient, c.vel, c.ang_vel, pushes) else {
            return false;
        };
        let owner = c.owner;
        let c = &mut self.compounds[ci];
        let back = if crate::sane::pose_ok(c.pos, c.orient) {
            true
        } else if crate::sane::pose_ok(c.prev_pos, c.prev_orient) {
            c.pos = c.prev_pos;
            c.orient = c.prev_orient;
            true
        } else {
            false
        };
        c.vel = Vec3::ZERO;
        c.ang_vel = Vec3::ZERO;
        c.force = Vec3::ZERO;
        c.torque = Vec3::ZERO;
        if !back {
            c.pos = Vec3::ZERO;
            c.orient = Quat::IDENTITY;
            c.active = false;
        }
        c.prev_pos = c.pos;
        c.prev_orient = c.orient;
        let how = if !back {
            "switched off: it had no finite pose to go back to"
        } else if c.anchored {
            "stopped where it last was finite"
        } else {
            self.reindex_colliders();
            self.put_compound_to_sleep(ci);
            "stopped where it last was finite and put to sleep"
        };
        self.sanity.quarantine(owner, &why, how);
        true
    }

    /// Let two owners pass through each other, a body or an assembly on each
    /// side, named by the entity index in `Body::owner` / `Compound::owner`.
    /// `seconds` of `None` holds until it is lifted; `Some(0.0)` or less lifts
    /// it now. Asking again for the same pair replaces the time left.
    ///
    /// Only the pair pass consults it: a body or an assembly still meets the
    /// static world and every other mover.
    pub fn ignore_pair(&mut self, a: u32, b: u32, seconds: Option<f32>) {
        let (a, b) = (a.min(b), a.max(b));
        self.ignored_pairs.retain(|p| !(p.a == a && p.b == b));
        let left = seconds.unwrap_or(f32::INFINITY);
        if a != b && left > 0.0 {
            self.ignored_pairs.push(IgnoredPair { a, b, left });
        }
    }

    /// Whether the pair pass leaves these two owners alone.
    pub fn pair_ignored(&self, a: u32, b: u32) -> bool {
        let (a, b) = (a.min(b), a.max(b));
        self.ignored_pairs.iter().any(|p| p.a == a && p.b == b)
    }

    fn age_ignored_pairs(&mut self, dt: f32) {
        if self.ignored_pairs.is_empty() {
            return;
        }
        for p in &mut self.ignored_pairs {
            p.left -= dt;
        }
        self.ignored_pairs.retain(|p| p.left > 0.0);
    }

    /// Put body `bi` to sleep now (stopped where it is, resting on whatever it
    /// is touching), or wake it.
    pub fn set_asleep(&mut self, bi: usize, asleep: bool) {
        if bi >= self.bodies.len() || self.bodies[bi].asleep == asleep {
            return;
        }
        if asleep {
            self.reindex_colliders();
            self.bodies[bi].asleep = true;
            self.bodies[bi].wake = crate::body::WakeReason::Settling;
            self.bodies[bi].vel = Vec3::ZERO;
            self.resting[bi] = self.find_resting_contacts(bi);
        } else {
            crate::body::note_wake(crate::body::WakeReason::Script);
            self.bodies[bi].asleep = false;
            self.bodies[bi].wake = crate::body::WakeReason::Script;
        }
        self.bodies[bi].sleep_time = 0.0;
    }

    pub fn add_compound(&mut self, c: Compound) -> usize {
        self.compounds.push(c);
        self.compounds.len() - 1
    }

    /// Buoyancy and drag on one compound, shape by shape.
    ///
    /// Each shape's push is applied at the shape's own world position, so the
    /// lever arm about the centre of mass is real and a lopsided hull rights
    /// itself. Angular drag is applied once, to the whole body, scaled by how
    /// much of it is wet, so a craft half out of the water is not damped like
    /// a submarine.
    fn apply_water_to_compound(&mut self, ci: usize, dt: f32) {
        let (com, orient, mass, n) = {
            let c = &self.compounds[ci];
            (c.pos, c.orient, c.mass, c.shapes.len())
        };
        if n == 0 {
            return;
        }
        let g = self.gravity.accel_at(com, &self.colliders);
        let mut wet_shapes = 0usize;
        for si in 0..n {
            let (offset, radius, share) = {
                let s = &self.compounds[ci].shapes[si];
                let r = match s.geom {
                    crate::ShapeGeom::Sphere { radius } => radius,
                    crate::ShapeGeom::Capsule { radius, half_height } => radius + half_height,
                    crate::ShapeGeom::Box { half } => half.length(),
                };
                // The shape's share of the body's mass decides whether it
                // floats — a heavy engine block low in a hull should pull that
                // end down even when the light nose is buoyant.
                (s.offset, r, s.mass.max(1e-4))
            };
            let p = com + orient * offset;
            // The shape's own velocity, not the body's: a spinning craft's
            // submerged end is moving through the water even when the centre
            // of mass is not, and that is what damps the spin.
            let c = &self.compounds[ci];
            let v = c.vel + c.ang_vel.cross(p - com);
            let Some(a) = crate::water::buoyancy_accel(&self.water, p, radius, share, v, g, dt)
            else {
                continue;
            };
            wet_shapes += 1;
            // `a` is per-shape-mass; turn it back into a force so the whole
            // body's response is the sum, applied at the shape's position.
            let force = a * share;
            let c = &mut self.compounds[ci];
            c.vel += force / mass * dt;
            let torque = (p - com).cross(force);
            let ang_acc = c.world_inv_inertia() * torque;
            c.ang_vel += ang_acc * dt;
        }
        if wet_shapes == 0 {
            return;
        }
        // Angular drag, once, proportional to how much of the craft is under.
        // Exponential rather than subtractive so it can never flip the spin.
        let wet = wet_shapes as f32 / n as f32;
        let k = self
            .water
            .volumes
            .iter()
            .find(|v| !v.frozen)
            .map(|v| v.angular_drag)
            .unwrap_or(0.0);
        if k > 0.0 {
            let c = &mut self.compounds[ci];
            c.ang_vel *= 1.0 / (1.0 + k * wet * dt);
        }
    }

    /// Step one compound by `dt` against the static world. What it hits that
    /// moves (other compounds, bodies) is resolved afterwards by
    /// `resolve_pairs`, in [`Self::step`]. Does not clear
    /// `compound_contacts`; the frame driver owns that.
    ///
    /// Semi-implicit Euler for linear and angular state (force and torque
    /// accumulators plus gravity through the centre of mass), then two
    /// relaxation passes where every penetrating shape sample applies a
    /// positional correction and a velocity impulse through the generalised
    /// inverse mass `1/m + ((I⁻¹(r×n))×r)·n`, so an off-centre contact torques
    /// the body.
    pub fn step_compound(&mut self, ci: usize, dt: f32) {
        let dt = sane_dt(dt);
        self.quarantine_compound(ci);
        self.step_compound_move(ci, dt);
        self.quarantine_compound(ci);
    }

    /// [`Self::step_compound`]'s move, between the checks either side of it.
    fn step_compound_move(&mut self, ci: usize, dt: f32) {
        if !self.index_fresh {
            // Reached directly, so nothing has built the broadphase yet.
            self.reindex_colliders();
            self.index_fresh = false;
        }
        if !self.compounds[ci].live() {
            return;
        }
        if self.compounds[ci].anchored {
            // Pinned in place (launch clamps, docking latches): the pose holds,
            // accumulated forces drop, and velocities stay zero so release
            // resumes from rest — no impulse builds up while clamped.
            let c = &mut self.compounds[ci];
            c.prev_pos = c.pos;
            c.prev_orient = c.orient;
            c.vel = Vec3::ZERO;
            c.ang_vel = Vec3::ZERO;
            c.force = Vec3::ZERO;
            c.torque = Vec3::ZERO;
            c.grounded = true;
            return;
        }
        if self.compounds[ci].asleep {
            // Sleeping: no gravity, no integration and none of the per-sample
            // collider work, which is the whole cost of a parked craft. A held
            // force, an impulse or a velocity write wakes it; so does a
            // velocity left on it some other way (a public field), as for a
            // body: one that is moving is not asleep, whatever the flag says.
            let c = &mut self.compounds[ci];
            let moving = c.vel.length_squared() > SLEEP_LINEAR_SPEED * SLEEP_LINEAR_SPEED
                || c.ang_vel.length_squared() > SLEEP_LINEAR_SPEED * SLEEP_LINEAR_SPEED;
            // What is held on it now against what it fell asleep under: the
            // same push is one its support already carries.
            let differs = |now: Vec3, rest: Vec3, give: f32| (now - rest).length() > 0.01 * rest.length() + give + 1e-6;
            let pushed = differs(c.force, c.rest_push.0, c.rest_give.0) || differs(c.torque, c.rest_push.1, c.rest_give.1);
            if !moving && !pushed {
                c.force = Vec3::ZERO;
                c.torque = Vec3::ZERO;
                c.prev_pos = c.pos;
                c.prev_orient = c.orient;
                c.vel = Vec3::ZERO;
                c.ang_vel = Vec3::ZERO;
                // Still touching what it rests on, for touches and impacts.
                let n = self.colliders.len();
                for k in 0..self.compounds[ci].resting.len() {
                    let mut cc = self.compounds[ci].resting[k];
                    if matches!(cc.peer, crate::compound::ContactPeer::Collider(i) if i >= n) {
                        continue;
                    }
                    cc.compound = ci;
                    self.compound_contacts.push(cc);
                }
                return;
            }
            c.wake(if pushed { crate::body::WakeReason::Force } else { crate::body::WakeReason::Script });
        }
        {
            let c = &mut self.compounds[ci];
            c.prev_pos = c.pos;
            c.prev_orient = c.orient;
            let g = if c.use_gravity {
                self.gravity.accel_at(c.pos, &self.colliders)
            } else {
                Vec3::ZERO
            };
            c.vel += (g + c.force / c.mass) * dt;
            let ang_acc = c.world_inv_inertia() * c.torque;
            c.ang_vel += ang_acc * dt;
            c.last_push = (c.force, c.torque);
            c.force = Vec3::ZERO;
            c.torque = Vec3::ZERO;
        }
        // Water, per shape. A hull that lands flat floats; the same hull
        // nose-down sinks its nose and rights itself — and that difference is
        // entirely about where the displaced volume is, so each shape's push is
        // applied at its own position and the inertia tensor turns the
        // asymmetry into torque. One force at the centre of mass gives a craft
        // that bobs but never rights itself, which reads as a trampoline.
        if !self.water.is_empty() {
            self.apply_water_to_compound(ci, dt);
        }
        // A move longer than half the thinnest part is swept against the
        // static world and stops at first touch, as a body's is: a fast
        // craft otherwise arrives a metre or more inside the ground, past
        // where the field has a usable normal, and is thrown back out.
        // Spin counts: a corner of a tumbling craft travels as surely as its
        // centre does.
        let t = self.timing.is_some().then(floptle_core::time::Instant::now);
        let f = self.sweep_compound(ci, dt);
        if let Some(tm) = self.timing.as_mut() {
            tm.sweeps_ms += Self::lap(t);
        }
        {
            let c = &mut self.compounds[ci];

            c.pos += c.vel * (dt * f);
            if c.ang_vel.length_squared() > 1e-12 {
                c.orient = (Quat::from_scaled_axis(c.ang_vel * (dt * f)) * c.orient).normalize();
            }
            c.grounded = false;
        }

        let row = self.matrix[self.compounds[ci].layer as usize];
        let g_dir = {
            let g = self.gravity.accel_at(self.compounds[ci].pos, &self.colliders);
            if g.length_squared() > 1e-6 { Some(-g.normalize()) } else { None }
        };
        // Per-step correction budget across all of this compound's contacts:
        // the per-resolve caps bound each sample, but a many-part assembly
        // deep inside geometry touches dozens of samples × two passes — the
        // sum ejected buried vessels at astronautical speed. Once the budget
        // is spent, remaining penetrations wait for the next step (an
        // un-burying assembly climbs out at a bounded, sane rate).
        let mut push_budget = 0.35f32;
        let mut rot_budget = 0.12f32;
        for _pass in 0..2 {
            // Only the colliders the craft can reach this pass: a sphere round
            // every sample, grown by the most the pass's pushes can move it.
            // Every collider for every sample was most of the physics a frame
            // for a craft near anything at all.
            let cand = {
                let c = &self.compounds[ci];
                let mut cand = std::mem::take(&mut self.cand);
                cand.clear();
                self.collider_index.sphere(c.pos, c.reach() + push_budget + 0.01, &mut cand);
                cand.retain(|&i| {
                    let col = &self.colliders[i as usize];
                    (row >> col.layer) & 1 == 1 && !col.sensor
                });
                cand
            };
            // Then, per shape, only the candidates that shape's own samples can
            // reach. The whole craft's sphere offered every part everything
            // near any part, which was most of the physics of a big assembly
            // near a base or over terrain.
            //
            // A sample moves during the pass only by the pushes and turns the
            // budgets allow: what `push_budget` has spent along, plus what
            // `rot_budget` has spent in radians about the centre of mass,
            // which carries a sample at lever `l` at most that times `l`. So a
            // list made at the start of the pass, for samples that may move
            // `CONTACT_NEAR_TRAVEL`, holds for a shape until what has been spent could
            // have moved it further; from then that shape's list is made
            // again where it stands, for everything the budgets still allow.
            // Either way a collider is dropped only when it cannot touch the
            // sample, so no contact changes, and the ones kept are tested in
            // the order they always were.
            #[cfg(test)]
            let reference = REFERENCE_CONTACT.with(|r| r.get());
            #[cfg(not(test))]
            let reference = false;
            let (push0, rot0) = (push_budget, rot_budget);
            let mut lists = std::mem::take(&mut self.shape_cand);
            let mut at = std::mem::take(&mut self.shape_cand_at);
            let mut fresh = std::mem::take(&mut self.shape_cand_fresh);
            let mut levers = std::mem::take(&mut self.shape_lever);
            lists.clear();
            at.clear();
            levers.clear();
            at.push(0);
            for si in 0..self.compounds[ci].shapes.len() {
                levers.push(self.reachable_near(ci, si, &cand, reference, &mut lists));
                at.push(lists.len() as u32);
            }
            // Whether what the pass has spent so far could have carried a
            // sample at `lever` past `CONTACT_NEAR_TRAVEL`, with a rounding allowance.
            let moved_far = |push_budget: f32, rot_budget: f32, lever: f32| {
                let moved = (push0 - push_budget) + (rot0 - rot_budget) * lever;
                !reference && moved * 1.001 + 1e-5 >= CONTACT_NEAR_TRAVEL
            };
            // Explicit indices throughout: each resolve moves the body, so the
            // sample position is recomputed fresh for every (shape, sample,
            // collider) triple — a corrected corner must not be re-pushed from
            // its stale pre-correction position.
            for si in 0..self.compounds[ci].shapes.len() {
                let n_samples = self.compounds[ci].shape_samples(si).1;
                let lever = levers[si];
                let mine = at[si] as usize..at[si + 1] as usize;
                let mut own = false;
                if moved_far(push_budget, rot_budget, lever) {
                    fresh.clear();
                    let (pb, rb) = (push_budget, rot_budget);
                    self.reachable(ci, si, &cand, move |l| pb + rb * l + 0.01, reference, &mut fresh);
                    own = true;
                }
                // The samples are a function of the pose alone, so they are
                // posed again only after a resolve may have moved it.
                let mut posed = self.compounds[ci].shape_samples(si);
                let mut stale = false;
                for k in 0..n_samples {
                    let mut next = 0;
                    loop {
                        let list = if own { &fresh[..] } else { &lists[mine.clone()] };
                        let Some(&slot) = list.get(next) else { break };
                        next += 1;
                        let coli = cand[slot as usize] as usize;
                        if stale {
                            posed = self.compounds[ci].shape_samples(si);
                            stale = false;
                        }
                        #[cfg(test)]
                        CONTACT_TESTS.with(|t| t.set(t.get() + 1));
                        let (centers, _, radius) = posed;
                        let p = centers[k];
                        // Bounded: past the sample's radius nothing about the
                        // distance matters here, and a mesh stops looking there.
                        let d = if reference {
                            self.colliders[coli].distance(p)
                        } else {
                            self.colliders[coli].distance_within(p, radius)
                        };
                        let pen = radius - d;
                        #[allow(clippy::neg_cmp_op_on_partial_ord)]
                        if !(pen > 0.0) {
                            continue;
                        }
                        // A reliable surface normal where the field resolves one;
                        // deep in a saturated SDF interior (a fast ram that
                        // tunnelled past the narrow band) the gradient is zero, so
                        // fall back to the body's own travel direction at this
                        // point. That makes the contact report the true closing
                        // speed (and shove it back the way it came) instead of the
                        // bogus straight-up normal that read a lithobrake as ~0 m/s.
                        let n = match self.colliders[coli].normal_reliable(p) {
                            Some(n) => n,
                            None => {
                                let cc = &self.compounds[ci];
                                let vp = cc.vel + cc.ang_vel.cross(p - cc.pos);
                                (-vp).try_normalize().unwrap_or(Vec3::Y)
                            }
                        };
                        let c = &mut self.compounds[ci];
                        stale = true;
                        let contact_pt = p - n * radius;
                        let r = contact_pt - c.pos;
                        let inv_i = c.world_inv_inertia();
                        let ang = inv_i * r.cross(n);
                        let w = 1.0 / c.mass + ang.cross(r).dot(n);
                        // Also rejects NaN (a degenerate collider normal).
                        if !(w.is_finite() && w > 1e-9) {
                            continue;
                        }
                        // Positional: push the contact point out along n. The
                        // per-resolve correction is capped (translation and
                        // rotation) so a deeply-spawned assembly un-buries over
                        // a few steps instead of catapulting — uncapped, a
                        // meters-deep corner sample yields a huge λ, the
                        // rotation correction flips the body, the next sample
                        // reads even deeper, and the assembly explodes off
                        // into the sky ("cloud of scattered parts").
                        let lambda = pen / w;
                        let push = (lambda / c.mass).clamp(0.0, push_budget.max(0.0));
                        push_budget = (push_budget - push).max(0.0);
                        c.pos += n * push;
                        let rot_corr = crate::pairs::spend(inv_i * r.cross(n * lambda), &mut rot_budget);
                        if rot_corr.length_squared() > 1e-14 {
                            c.orient = (Quat::from_scaled_axis(rot_corr) * c.orient).normalize();
                        }
                        // Velocity: normal impulse (restitution) + friction.
                        let v_p = c.vel + c.ang_vel.cross(r);
                        let vn = v_p.dot(n);
                        // Incoming closing speed, captured before the impulse is
                        // applied (negative vn = approaching). Not subject to the
                        // depenetration budget, so it reports true crash speed.
                        let speed = (-vn).max(0.0);
                        // Total contact-point speed (normal + tangential): the
                        // energy the hit actually carries, independent of how the
                        // surface happens to be angled. A crash model wants this,
                        // not the normal component that a curved planet guts.
                        let speed_abs = v_p.length();
                        let mut j = 0.0;
                        if vn < 0.0 {
                            j = -(1.0 + c.restitution) * vn / w;
                            c.vel += n * (j / c.mass);
                            c.ang_vel += inv_i * r.cross(n * j);
                            // Coulomb-clamped tangential impulse.
                            let v_p = c.vel + c.ang_vel.cross(r);
                            let vt = v_p - n * v_p.dot(n);
                            let vt_len = vt.length();
                            if vt_len > 1e-6 {
                                let t = vt / vt_len;
                                let ang_t = inv_i * r.cross(t);
                                let wt = 1.0 / c.mass + ang_t.cross(r).dot(t);
                                let jt = (vt_len / wt).min(c.friction * j);
                                c.vel -= t * (jt / c.mass);
                                c.ang_vel -= inv_i * r.cross(t * jt);
                            }
                        }
                        if let Some(up) = g_dir
                            && n.dot(up) > 0.5
                        {
                            c.grounded = true;
                        }
                        let shape_id = c.shapes[si].id;
                        self.compound_contacts.push(CompoundContact {
                            compound: ci,
                            shape: si,
                            shape_id,
                            peer: crate::compound::ContactPeer::Collider(coli),
                            point: contact_pt,
                            normal: n,
                            impulse: j,
                            speed,
                            speed_abs,
                        });
                        // This resolve spent budget. Once that could have
                        // carried this shape past the list made for it, the
                        // rest of its tests come from one made where it is
                        // now, carried on after the collider just tested.
                        if !own && moved_far(push_budget, rot_budget, lever) {
                            fresh.clear();
                            let (pb, rb) = (push_budget, rot_budget);
                            self.reachable(ci, si, &cand, move |l| pb + rb * l + 0.01, reference, &mut fresh);
                            own = true;
                            next = fresh.partition_point(|&q| q <= slot);
                        }
                    }
                }
            }
            self.cand = cand;
            self.shape_cand = lists;
            self.shape_cand_at = at;
            self.shape_cand_fresh = fresh;
            self.shape_lever = levers;
        }

        // Rest threshold: a grounded compound whose residual motion is below
        // perceptibility comes fully to rest. Without this, corner-contact
        // micro-impulses make a parked assembly creep ~cm/s forever. Gravity
        // re-adds ~g·dt (≈0.08 at 120 Hz) each step before contacts resolve,
        // so anything genuinely sliding (a slope, ice) stays above the
        // threshold and keeps sliding — only true rest gets clamped.
        let c = &mut self.compounds[ci];
        let slow = c.grounded && c.vel.length() < 0.05 && c.ang_vel.length() < 0.05;
        if slow {
            c.vel = Vec3::ZERO;
            c.ang_vel = Vec3::ZERO;
        }
        // At rest, consecutively, for as long as a body waits: asleep. At
        // rest is slow by the threshold above, or barely moved this step,
        // pushes included. A wide craft lying flat needs the second: the
        // contact pass ends each step with the craft rising at a few cm/s
        // and its pushes holding it where it is, so the velocity reads around
        // the threshold, step after step, while the craft does not move.
        if slow || Self::compound_barely_moved(c, dt) {
            c.sleep_time += dt;
            c.wake = c.wake.counting();
            if c.sleep_time >= SLEEP_SETTLE_TIME && !self.joined(crate::joints::Link::Compound(ci)) {
                self.put_compound_to_sleep(ci);
            }
        } else {
            c.wake = c.wake.or_own(c.grounded, c.sleep_time > 0.0);
            c.sleep_time = 0.0;
        }
    }

    /// Whether compound `c`, on the ground, moved and turned this step by
    /// less than [`SLEEP_LINEAR_SPEED`] carries it in `dt`: the motion
    /// itself, where its velocity is what the contact pass left on it.
    fn compound_barely_moved(c: &Compound, dt: f32) -> bool {
        #[cfg(test)]
        if REFERENCE_SLEEP.with(|r| r.get()) {
            return false;
        }
        let still = SLEEP_LINEAR_SPEED * dt;
        let turned = (c.orient * c.prev_orient.inverse()).normalize();
        // The angle of the turn; `w` near 1 is a turn near zero.
        let angle = 2.0 * turned.xyz().length().atan2(turned.w.abs());
        c.grounded && c.pos.distance(c.prev_pos) < still && angle < still
    }

    /// [`Self::reachable`] for samples that may move [`CONTACT_NEAR_TRAVEL`]:
    /// the list a contact pass starts each shape with.
    fn reachable_near(&self, ci: usize, si: usize, cand: &[u32], everything: bool, out: &mut Vec<u32>) -> f32 {
        self.reachable(ci, si, cand, |_| CONTACT_NEAR_TRAVEL, everything, out)
    }

    /// The places in `cand` of the colliders shape `si` of compound `ci` can
    /// touch while each of its samples moves at most `travel(lever)` from
    /// where it is now, appended to `out` in `cand`'s order; and the shape's
    /// lever, its samples' farthest distance from the centre of mass.
    /// `everything` keeps every candidate (the reference the narrowing is
    /// tested against).
    fn reachable(
        &self,
        ci: usize,
        si: usize,
        cand: &[u32],
        travel: impl Fn(f32) -> f32,
        everything: bool,
        out: &mut Vec<u32>,
    ) -> f32 {
        let c = &self.compounds[ci];
        let (centres, n, radius) = c.shape_samples(si);
        let (mut lo, mut hi) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
        let mut lever = 0.0f32;
        for p in &centres[..n] {
            lo = lo.min(*p);
            hi = hi.max(*p);
            lever = lever.max(p.distance(c.pos));
        }
        let travel = travel(lever);
        let reach = radius + travel;
        let (swept_lo, swept_hi) = (lo - Vec3::splat(travel), hi + Vec3::splat(travel));
        for (slot, &coli) in cand.iter().enumerate() {
            let col = &self.colliders[coli as usize];
            let near_sphere = col.bounds().is_none_or(|(centre, r)| {
                let gap = (lo - centre).max(centre - hi).max(Vec3::ZERO).length();
                gap <= r + reach * 1.001 + 1e-3
            });
            if everything
                || (near_sphere && col.may_reach(lo, hi, reach) && !col.clear_of(swept_lo, swept_hi, radius))
            {
                out.push(slot as u32);
            }
        }
        lever
    }

    /// How much of this step's move compound `ci` can make before one of its
    /// shape samples first touches the static world, as a fraction of the
    /// step: 1 when nothing is in the way or the move is short, else the
    /// fraction that leaves the first sample to touch a hair inside the
    /// surface, so the contact pass resolves the hit (restitution and
    /// friction) this same step.
    ///
    /// Each sample moves where the step's translation and rotation carry it,
    /// and sphere-traces along that line against the colliders whose box the
    /// swept samples can reach. A sample already touching something only
    /// counts as hitting when it goes deeper than it started, so a craft
    /// sliding fast along the ground it rests on is not stopped by it.
    ///
    /// A sample is swept when its move is longer than [`SWEEP_FRACTION`] of
    /// its own part's thinness ([`ShapeGeom::thinness`]), the most it could end the step inside
    /// something unswept. Judged by the thinnest part of the whole craft, one
    /// thin plate (a fender, a chain, an aerial) had every sample of every
    /// part marched at walking pace, so a craft creeping or rocking on the
    /// ground paid more for its sweep than for its contacts. A craft fast
    /// enough to carry every part past half its thickness is swept whole, as
    /// it always was.
    fn sweep_compound(&self, ci: usize, dt: f32) -> f32 {
        // How far inside the first touch is left: enough for the contact
        // pass to see it.
        const SKIN: f32 = 0.005;
        // How much deeper a sample that starts in contact may go before it
        // counts as hitting.
        const MARGIN: f32 = 0.01;
        let c = &self.compounds[ci];
        let end_orient = if c.ang_vel.length_squared() > 1e-12 {
            (Quat::from_scaled_axis(c.ang_vel * dt) * c.orient).normalize()
        } else {
            c.orient
        };
        let end_pos = c.pos + c.vel * dt;
        let to_end = end_orient * c.orient.inverse();
        // (start, move, radius) per sample.
        let mut samples: Vec<(Vec3, Vec3, f32)> = Vec::new();
        #[cfg(test)]
        let whole = SWEEP_WHOLE_CRAFT.with(|r| r.get()).then(|| SWEEP_FRACTION * c.thinnest());
        for si in 0..c.shapes.len() {
            let (centers, n, radius) = c.shape_samples(si);
            let far = SWEEP_FRACTION * c.shapes[si].geom.thinness();
            #[cfg(test)]
            let far = whole.unwrap_or(far);
            for &p in &centers[..n] {
                let d = end_pos + to_end * (p - c.pos) - p;
                if d.length() > far {
                    samples.push((p, d, radius));
                }
            }
        }
        if samples.is_empty() {
            return 1.0;
        }
        #[cfg(test)]
        SWEPT_SAMPLES.with(|n| n.set(n.get() + samples.len() as u64));
        let row = self.matrix[c.layer as usize];
        let (mut lo, mut hi) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
        let mut reach = 0.0f32;
        for &(p, d, r) in &samples {
            lo = lo.min(p).min(p + d);
            hi = hi.max(p).max(p + d);
            reach = reach.max(r);
        }
        // A collider certainly clear of the whole swept box, by the widest
        // sample and the skin, cannot be touched by any sample this step,
        // and is not marched against. A terrain answers that from its chunks
        // in open air: a craft flying over it marched every sample along
        // its whole move a band at a time, the distance a terrain reports
        // in open air, about ten times what the same craft cost with no
        // terrain under it.
        let cands: Vec<usize> = (0..self.colliders.len())
            .filter(|&i| {
                let col = &self.colliders[i];
                (row >> col.layer) & 1 == 1
                    && !col.sensor
                    && col.may_reach(lo, hi, reach + SKIN)
                    && !col.clear_of(lo, hi, reach + SKIN)
            })
            .collect();
        if cands.is_empty() {
            return 1.0;
        }
        // The nearest distance where it is under `within`, and some value at
        // least `within` where it is not: each question below says how far it
        // needs to see, and a mesh stops looking there. See
        // `CollisionShape::distance_within`.
        #[cfg(test)]
        let reference = REFERENCE_CONTACT.with(|r| r.get());
        #[cfg(not(test))]
        let reference = false;
        let dist = |p: Vec3, within: f32| {
            let one = |i: usize| match reference {
                true => self.colliders[i].distance(p),
                false => self.colliders[i].distance_within(p, within),
            };
            cands.iter().map(|&i| one(i)).fold(f32::INFINITY, f32::min)
        };
        // A hair past a limit, so a distance that rounds onto it is still seen.
        let past = |v: f32| v + 1e-3 + v.abs() * 1e-4;
        // The fraction of the step every sample can make, found along each
        // sample's own line.
        let mut stop = 1.0f32;
        for &(p, d, r) in &samples {
            let len = d.length();
            if len.is_nan() || len <= 1e-6 {
                continue;
            }
            // Only the threshold below reads it, and past `r - SKIN + MARGIN`
            // the threshold is `r - SKIN` whatever it is.
            let near = past(r - SKIN + MARGIN);
            let s0 = dist(p, near);
            if !s0.is_finite() {
                continue;
            }
            // Under what was asked, it is the distance itself, and the
            // march's first question, at the same point, has its answer.
            let mut known = (!reference && s0 < near).then_some(s0);
            let thr = (r - SKIN).min(s0 - MARGIN);
            // March in fractions of the step: each step as long as the
            // distance field allows, with a floor so a sample gliding just
            // above a surface still crosses the move in a bounded number of
            // steps.
            let floor = 1.0 / 32.0;
            let (mut clear, mut t) = (0.0f32, 0.0f32);
            let mut hit = None;
            for _ in 0..40 {
                // Far enough that the next step reaches `stop` is all this
                // step needs to know: any distance past it steps to `stop`.
                let s = match known.take() {
                    Some(s) => s,
                    None => dist(p + d * t, past(thr + len * (stop - t).max(0.0))),
                };
                if s <= thr {
                    hit = Some(t);
                    break;
                }
                if t >= stop {
                    break;
                }
                clear = t;
                t = (t + ((s - thr) / len).max(floor)).min(stop);
            }
            let Some(mut inside) = hit else { continue };
            if inside <= 0.0 {
                return 0.0;
            }
            // Narrow down where it crosses.
            for _ in 0..10 {
                let mid = 0.5 * (clear + inside);
                if dist(p + d * mid, past(thr)) <= thr {
                    inside = mid;
                } else {
                    clear = mid;
                }
            }
            stop = stop.min(inside);
        }
        stop
    }

    /// Have the terrain mesh, off this thread, the ground each fast mover is
    /// heading for in the next half second, so the step that reaches it
    /// finds its triangles made rather than making them itself: see
    /// [`ChunkTerrain::mesh_ahead`]. Every terrain is told once a step, with
    /// no boxes when nothing is moving.
    fn mesh_ground_ahead(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            const AHEAD: f32 = 0.5;
            // Slower than this, a mover reaches new ground seldom enough that
            // meshing it on the step is the lesser cost.
            const FAST: f32 = 2.0;
            if reference_settle() || !self.colliders.iter().any(|c| c.shape.chunk_terrain().is_some()) {
                return;
            }
            let mut boxes: Vec<(Vec3, Vec3)> = Vec::new();
            let mut add = |pos: Vec3, vel: Vec3, reach: f32| {
                let to = pos + vel * AHEAD;
                boxes.push((pos.min(to) - Vec3::splat(reach), pos.max(to) + Vec3::splat(reach)));
            };
            for c in &self.compounds {
                if c.asleep || !c.live() || c.anchored || c.shapes.is_empty() || c.vel.length_squared() < FAST * FAST {
                    continue;
                }
                add(c.pos, c.vel, c.reach());
            }
            for b in &self.bodies {
                if b.asleep || !b.live() || b.kinematic || b.vel.length_squared() < FAST * FAST {
                    continue;
                }
                add(b.pos, b.vel, b.bounding_radius());
            }
            for col in &self.colliders {
                if let Some(t) = col.shape.chunk_terrain() {
                    let off = col.offset();
                    let local: Vec<(Vec3, Vec3)> = boxes.iter().map(|&(lo, hi)| (lo - off, hi - off)).collect();
                    t.mesh_ahead(&local);
                }
            }
        }
    }

    /// About once a second, let each terrain go of the collision triangles of
    /// ground no body is near (see [`ChunkTerrain::release_far`]). Every body
    /// counts, asleep or not, so a parked craft keeps the ground it stands
    /// on, and a fast one keeps a second's travel ahead of it, where its
    /// ground is meshed before it arrives.
    fn release_far_ground(&mut self) {
        // Ground this far from every body goes; a second of travel is added.
        const KEEP: f32 = 64.0;
        if reference_settle() {
            return;
        }
        let mut near: Option<Vec<(Vec3, f32)>> = None;
        for col in &self.colliders {
            let Some(t) = col.shape.chunk_terrain() else { continue };
            if !t.release_due() {
                continue;
            }
            let near = near.get_or_insert_with(|| {
                let mut v: Vec<(Vec3, f32)> = Vec::new();
                for c in self.compounds.iter().filter(|c| c.live() && !c.shapes.is_empty()) {
                    v.push((c.pos, KEEP + c.reach() + c.vel.length()));
                }
                for b in self.bodies.iter().filter(|b| b.live()) {
                    v.push((b.pos, KEEP + b.bounding_radius() + b.vel.length()));
                }
                v
            });
            let off = col.offset();
            let local: Vec<(Vec3, f32)> = near.iter().map(|&(p, k)| (p - off, k)).collect();
            t.release_far(&local);
        }
    }

    /// Whether a joint holds `l`: a sleeper resting on nothing but its
    /// joints (a rover's chassis on its wheels) has not lost its ground.
    fn held_by_a_joint(&self, l: crate::joints::Link) -> bool {
        !reference_settle() && self.joints.iter().any(|j| !j.broken && (j.a == l || j.b == Some(l)))
    }

    /// Falling asleep, judged on the whole step: after the joints have held
    /// things together and the pair pass has pushed them apart, not on a
    /// mover's own move alone.
    ///
    /// An assembly leaning on another moves into it every step and is pushed
    /// back out by the pair pass after its own step has judged it, so judged
    /// there it never looked still, and two pieces of a broken-up craft lying
    /// against each other stayed awake for good. Judged here, it is still by
    /// the same measure: moved and turned by less than [`SLEEP_LINEAR_SPEED`]
    /// carries it in `dt`, on the ground or on something it rests on.
    ///
    /// Things joined by joints (a rover's chassis and its wheels) settle
    /// together: each is judged by its own motion this step, the group is
    /// held up by any of them on the ground (or by a joint to the world), and
    /// they fall asleep together once all of them have been still for
    /// [`SLEEP_SETTLE_TIME`]. None of them sleeps alone, since the joints
    /// would wake it on the next step and start its count again. See
    /// `PhysicsWorld::solve_joints` for how a sleeping group's joints rest.
    ///
    /// Only the moment of falling asleep changes: nothing here moves a
    /// thing that is awake, so up to then every motion is what it was. A
    /// compound alone that nothing touched or held moved only by its own
    /// step, which already judged it the same way, so for it nothing changes
    /// at all.
    fn settle(&mut self, dt: f32) {
        if reference_settle() {
            return;
        }
        let nc = self.compounds.len();
        let nb = self.bodies.len();
        // Joined groups, by joint: compounds are nodes `0..nc`, bodies after.
        let joined = !self.joints.is_empty() && self.settle_was_bodies.len() == nb;
        let mut root: Vec<usize> = Vec::new();
        if joined {
            root.extend(0..nc + nb);
            let node = |l: crate::joints::Link| match l {
                crate::joints::Link::Compound(i) if i < nc => Some(i),
                crate::joints::Link::Body(i) if i < nb => Some(nc + i),
                _ => None,
            };
            for j in &self.joints {
                if j.broken {
                    continue;
                }
                if let (Some(a), Some(b)) = (node(j.a), j.b.and_then(node)) {
                    let (ra, rb) = (find_root(&mut root, a), find_root(&mut root, b));
                    if ra != rb {
                        root[ra.max(rb)] = ra.min(rb);
                    }
                }
            }
        }
        // How many nodes share each root: a node is joined when its group
        // has two or more.
        let mut size = vec![0u32; root.len()];
        for k in 0..root.len() {
            let r = find_root(&mut root, k);
            root[k] = r;
            size[r] += 1;
        }
        let in_group = |root: &[usize], k: usize| -> bool { joined && size[root[k]] >= 2 };
        // Compounds a joint moves of its own accord.
        let mut driven = vec![false; if joined { nc } else { 0 }];
        for j in self.joints.iter().filter(|j| !j.broken && j.drives()) {
            if let crate::joints::Link::Compound(i) = j.a
                && i < driven.len()
            {
                driven[i] = true;
            }
        }
        // On its own: still by the whole step, on what it stands on.
        for ci in 0..nc {
            let c = &self.compounds[ci];
            if c.asleep || !c.live() || c.anchored || c.shapes.is_empty() || (joined && in_group(&root, ci)) {
                continue;
            }
            if driven.get(ci).copied().unwrap_or(false) {
                // Held by something that moves it: it sleeps on its own count
                // or not at all, as it always did.
                continue;
            }
            // Woken during this step (it was asleep as the step began), it
            // starts its count again.
            let was = self.settle_was.get(ci).copied().filter(|&t| t < SLEEP_SETTLE_TIME).unwrap_or(0.0);
            if Self::compound_barely_moved(c, dt) {
                let c = &mut self.compounds[ci];
                c.sleep_time = c.sleep_time.max(was + dt);
                c.wake = c.wake.counting();
                if c.sleep_time >= SLEEP_SETTLE_TIME {
                    self.put_compound_to_sleep(ci);
                }
            }
        }
        if !joined {
            return;
        }
        // Joined: each group together. Groups by root, in node order.
        let mut groups: Vec<(usize, usize)> = (0..nc + nb).filter(|&k| in_group(&root, k)).map(|k| (root[k], k)).collect();
        groups.sort_unstable();
        let mut start = 0;
        while start < groups.len() {
            let r = groups[start].0;
            let end = start + groups[start..].iter().take_while(|g| g.0 == r).count();
            let members: Vec<usize> = groups[start..end].iter().map(|g| g.1).collect();
            start = end;
            self.settle_group(&members, &root, dt);
        }
    }

    /// [`Self::settle`] for one joined group, by node (compounds first,
    /// then bodies offset by the compound count).
    fn settle_group(&mut self, members: &[usize], root: &[usize], dt: f32) {
        let nc = self.compounds.len();
        let mut supported = false;
        let mut any_awake = false;
        let mut t = f32::INFINITY;
        let mut movers = 0;
        // The awake members that move, and how far a turn of each carries its
        // farthest point (none for a wheel, see below; a compound's turn is
        // judged as it is).
        let mut awake: Vec<(usize, Option<f32>)> = Vec::new();
        for &k in members {
            if k < nc {
                let c = &self.compounds[k];
                if !c.live() {
                    return;
                }
                if c.anchored {
                    // Pinned: holds the rest up, and is not itself asleep or awake.
                    supported = true;
                    continue;
                }
                movers += 1;
                supported |= c.grounded || c.asleep;
                // Asleep as the step began and woken during it: counting
                // again from nothing.
                let was = self.settle_was.get(k).copied().unwrap_or(0.0);
                t = t.min(if was >= SLEEP_SETTLE_TIME && !c.asleep { 0.0 } else { was });
                if c.asleep && self.settle_was.get(k) == Some(&SLEEP_SETTLE_TIME) {
                    continue;
                }
                any_awake = true;
                awake.push((k, Some(1.0)));
            } else {
                let bi = k - nc;
                let b = &self.bodies[bi];
                if !b.live() || b.driven || b.pushbox_only || b.sensor {
                    // A rollback-driven body decides its own sleep, alone.
                    return;
                }
                if b.kinematic {
                    supported = true;
                    continue;
                }
                movers += 1;
                supported |= b.grounded || b.asleep;
                let was = self.settle_was_bodies[bi];
                t = t.min(if was >= SLEEP_SETTLE_TIME && !b.asleep { 0.0 } else { was });
                if b.asleep && self.settle_was_bodies[bi] == SLEEP_SETTLE_TIME {
                    continue;
                }
                any_awake = true;
                // A ball on a wheel joint is the same ball however it is
                // turned: what it touches, and what holds it, are where its
                // centre is. Braked on a slope, the grip and the brake leave
                // one turning in place by a few tenths of a radian a second
                // that never moves it, which judged by its turn kept a
                // parked rover awake for good.
                let wheel = matches!(b.shape, crate::body::BodyShape::Sphere)
                    && self.joints.iter().any(|j| j.kind == floptle_core::joint::JointKind::Wheel && j.a == crate::joints::Link::Body(bi));
                // A turn as the farthest point of it moves.
                awake.push((k, (b.rotates && !wheel).then(|| b.bounding_radius())));
            }
        }
        if movers == 0 || !any_awake {
            return;
        }
        // Something in it moves it of its own accord.
        let in_this = |l: crate::joints::Link| match l {
            crate::joints::Link::Compound(i) => i < nc && root[i] == root[members[0]],
            crate::joints::Link::Body(i) => nc + i < root.len() && root[nc + i] == root[members[0]],
        };
        if self.joints.iter().any(|j| !j.broken && j.drives() && in_this(j.a)) {
            self.mark_awake(members, |_| crate::body::WakeReason::Joint);
            return;
        }
        // Held up by a joint to the world.
        supported |= self.joints.iter().any(|j| !j.broken && j.b.is_none() && in_this(j.a));
        // A suspension still swinging is not at rest, though the frame on it
        // stays within a sleeper's reach: a braked bike fell asleep with its
        // frame a centimetre into its last bounce, frozen there, its tyres
        // reading 90% of its weight between them. Judged like the members,
        // by the whole count: each wheel's travel within a couple of
        // millimetres of where it was when the count began, so a hair of
        // jitter a step does not keep a parked rover awake.
        let mut swinging = false;
        for jt in self.joints.iter_mut().filter(|jt| !jt.broken && jt.kind == floptle_core::joint::JointKind::Wheel && in_this(jt.a)) {
            if t == 0.0 || jt.settle_travel.is_nan() {
                jt.settle_travel = jt.position;
            }
            swinging |= (jt.position - jt.settle_travel).abs() > SUSPENSION_REACH;
        }
        // Still by the whole count, not by each step: every member within
        // what a sleeper may move over the count of where it was when the
        // count began. A rover on light tyres and stiff springs rocked a
        // fraction of a millimetre one step and back the next, more than a
        // step allows and nothing at all over a tick, so judged step by step
        // it never slept. Moving steadily, a member leaves this as soon as it
        // would have failed the step: the most a step lets through, kept up
        // for the whole count, is this far.
        let ball = SLEEP_LINEAR_SPEED * SLEEP_SETTLE_TIME;
        if self.settle_from.len() != nc + self.bodies.len() {
            self.settle_from.clear();
            self.settle_from.resize(nc + self.bodies.len(), (Vec3::NAN, Quat::IDENTITY));
        }
        let mut all_still = true;
        for &(k, lever) in &awake {
            let (pos, orient, prev_pos, prev_orient) = if k < nc {
                let c = &self.compounds[k];
                (c.pos, c.orient, c.prev_pos, c.prev_orient)
            } else {
                let b = &self.bodies[k - nc];
                (b.pos, b.orient, b.prev_pos, b.prev_orient)
            };
            // Counting from nothing, it counts from where this step began.
            if t == 0.0 || self.settle_from[k].0.is_nan() {
                self.settle_from[k] = (prev_pos, prev_orient);
            }
            let (from, turned_from) = self.settle_from[k];
            let angle = lever.map_or(0.0, |l| {
                let turned = (orient * turned_from.inverse()).normalize();
                2.0 * turned.xyz().length().atan2(turned.w.abs()) * l
            });
            all_still &= pos.distance(from) < ball && angle < ball;
        }
        if !(all_still && supported && !swinging) {
            self.mark_awake(members, |was| was.or_own(supported, t > 0.0));
            for jt in self.joints.iter_mut().filter(|jt| in_this(jt.a)) {
                jt.settle_travel = f32::NAN;
            }
            // Its count starts again, from where it is now.
            for &(k, _) in &awake {
                self.settle_from[k].0 = Vec3::NAN;
                if k < nc {
                    self.compounds[k].sleep_time = 0.0;
                } else {
                    self.bodies[k - nc].sleep_time = 0.0;
                }
            }
            return;
        }
        self.mark_awake(members, crate::body::WakeReason::counting);
        let t = t + dt;
        for &k in members {
            if k < nc {
                let c = &mut self.compounds[k];
                if c.anchored || (c.asleep && self.settle_was.get(k) == Some(&SLEEP_SETTLE_TIME)) {
                    continue;
                }
                if t >= SLEEP_SETTLE_TIME {
                    if !c.asleep {
                        self.put_compound_to_sleep(k);
                    }
                } else {
                    // Not alone: fell asleep on its own count this step,
                    // while the group has not.
                    c.asleep = false;
                    c.sleep_time = t;
                }
            } else {
                let bi = k - nc;
                let b = &mut self.bodies[bi];
                if b.kinematic || (b.asleep && self.settle_was_bodies[bi] == SLEEP_SETTLE_TIME) {
                    continue;
                }
                if t >= SLEEP_SETTLE_TIME {
                    if !b.asleep {
                        self.set_asleep(bi, true);
                        self.bodies[bi].ang_vel = Vec3::ZERO;
                    }
                } else {
                    b.asleep = false;
                    b.sleep_time = t;
                    self.resting[bi].clear();
                }
            }
        }
    }

    /// Say why the awake members of a joined group (nodes as in
    /// [`Self::settle_group`]) are awake: `why` of what each said before.
    fn mark_awake(&mut self, members: &[usize], why: impl Fn(crate::body::WakeReason) -> crate::body::WakeReason) {
        let nc = self.compounds.len();
        for &k in members {
            if k < nc {
                let c = &mut self.compounds[k];
                if !c.asleep {
                    c.wake = why(c.wake);
                }
            } else if let Some(b) = self.bodies.get_mut(k - nc)
                && !b.asleep
            {
                b.wake = why(b.wake);
            }
        }
    }

    /// Put compound `ci` to sleep where it stands, caching what it rests on
    /// and how deep each sample sits (see [`Self::compound_rest_probe`]).
    pub fn put_compound_to_sleep(&mut self, ci: usize) {
        let Some(c) = self.compounds.get(ci) else { return };
        if !c.live() {
            return;
        }
        let (pens, resting) = self.compound_rest_probe(ci);
        let weight = {
            let c = &self.compounds[ci];
            let g = if c.use_gravity { self.gravity.accel_at(c.pos, &self.colliders).length() } else { 0.0 };
            c.mass * g
        };
        let reach = self.compounds[ci].reach();
        let c = &mut self.compounds[ci];
        c.asleep = true;
        c.wake = crate::body::WakeReason::Settling;
        c.rest_push = c.last_push;
        c.rest_give = (0.2 * weight, 0.2 * weight * reach);
        c.sleep_time = 0.0;
        c.recheck_next = 0;
        c.recheck_time = 0.0;
        c.vel = Vec3::ZERO;
        c.ang_vel = Vec3::ZERO;
        c.rest_pens = pens;
        c.resting = resting;
    }

    /// How deep each of compound `ci`'s shape samples sits in the static
    /// world (the deepest over the colliders it collides with; negative is
    /// clear by that much, told only as far as [`REST_CLEAR`]), in sample
    /// order, and the contacts within a hair of the surface, as the step
    /// would report them at rest. What falling asleep and each re-check cost.
    fn compound_rest_probe(&self, ci: usize) -> (Vec<f32>, Vec<CompoundContact>) {
        let (mut pens, mut resting) = (Vec::new(), Vec::new());
        self.compound_rest_probe_shapes(ci, 0..self.compounds[ci].shapes.len(), &mut pens, &mut resting);
        (pens, resting)
    }

    /// [`Self::compound_rest_probe`] for the shapes in `shapes` alone,
    /// appended to `pens` and `resting`.
    fn compound_rest_probe_shapes(
        &self,
        ci: usize,
        shapes: std::ops::Range<usize>,
        pens: &mut Vec<f32>,
        resting: &mut Vec<CompoundContact>,
    ) {
        let c = &self.compounds[ci];
        let row = self.matrix[c.layer as usize];
        #[cfg(test)]
        let reference = REFERENCE_CONTACT.with(|r| r.get());
        #[cfg(not(test))]
        let reference = false;
        let mut near: Vec<usize> = Vec::new();
        for si in shapes {
            let (centers, n_samples, radius) = c.shape_samples(si);
            // Every distance is told up to here and no further, so a collider
            // that cannot come this near any of the shape's samples, by its
            // box or by the terrain's open air, changes no answer and is not
            // asked: a part lying on the ground is asked about the ground,
            // not about every shed of the base beside it.
            let within = radius + REST_CLEAR;
            let (mut lo, mut hi) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
            for p in &centers[..n_samples] {
                lo = lo.min(*p);
                hi = hi.max(*p);
            }
            near.clear();
            for (coli, col) in self.colliders.iter().enumerate() {
                if (row >> col.layer) & 1 == 0 || col.sensor {
                    continue;
                }
                if reference || (col.may_reach(lo, hi, within) && !col.clear_of(lo, hi, within)) {
                    near.push(coli);
                }
            }
            for &p in &centers[..n_samples] {
                // Clear by `REST_CLEAR` until a collider says nearer: a
                // distance told as `within` or more reads no deeper than this.
                let mut deepest = radius - within;
                // The nearest distance told so far. A collider whose box or
                // sphere alone puts it farther than that, and farther than a
                // resting touch, can be neither the deepest nor resting: it is
                // skipped without its distance, which changes no answer here.
                let mut nearest = f32::INFINITY;
                for &coli in &near {
                    let col = &self.colliders[coli];
                    let floor = {
                        let by_box = col.aabb().map_or(0.0, |(lo, hi)| (lo - p).max(p - hi).max(Vec3::ZERO).length());
                        let by_sphere = col.bounds().map_or(0.0, |(c, r)| p.distance(c) - r);
                        by_box.max(by_sphere)
                    };
                    if !reference && floor * 0.999 - 1e-4 > nearest.max(radius + 0.011) {
                        continue;
                    }
                    #[cfg(test)]
                    REST_PROBES.with(|n| n.set(n.get() + 1));
                    let d = if reference { col.distance(p) } else { col.distance_within(p, within) };
                    nearest = nearest.min(d);
                    let pen = radius - d;
                    if !pen.is_finite() {
                        continue;
                    }
                    deepest = deepest.max(pen);
                    // The same hair of slack a resting body's cache allows:
                    // the step just resolved it to the surface.
                    if pen > -0.01 {
                        let n = col.normal(p);
                        resting.push(CompoundContact {
                            compound: ci,
                            shape: si,
                            shape_id: c.shapes[si].id,
                            peer: crate::compound::ContactPeer::Collider(coli),
                            point: p - n * radius,
                            normal: n,
                            impulse: 0.0,
                            speed: 0.0,
                            speed_abs: 0.0,
                        });
                    }
                }
                pens.push(deepest);
            }
        }
    }

    /// Re-check every sleeping compound against the static world as it is
    /// now, waking any whose ground changed: a sample that was resting is
    /// now clear of it (a dig, a chunk unloading) or one is pressed deeper
    /// (a sculpt pushing up). Errs toward waking, like the bodies' re-check.
    fn revalidate_sleeping_compounds(&mut self) {
        // The same slack falling asleep allows, both ways.
        const MOVED: f32 = 0.01;
        for ci in 0..self.compounds.len() {
            if !self.compounds[ci].asleep || !self.compounds[ci].live() {
                continue;
            }
            let (pens, resting) = self.compound_rest_probe(ci);
            let held = self.held_by_a_joint(crate::joints::Link::Compound(ci));
            let c = &mut self.compounds[ci];
            let changed = pens.len() != c.rest_pens.len()
                || (resting.is_empty() && !held)
                || pens.iter().zip(&c.rest_pens).any(|(&now, &was)| {
                    // A sample that was touching and has come clear, or one
                    // pressed deeper than it slept.
                    (was > -MOVED && now < was - MOVED) || now > was + MOVED
                });
            if changed {
                c.wake(crate::body::WakeReason::Ground);
            } else {
                c.resting = resting;
            }
        }
    }

    /// The periodic re-check of sleeping compounds, a slice of each one's
    /// shapes a step, in proportion to the time gone by: every shape is
    /// checked once each [`SLEEP_REVALIDATE_INTERVAL`], as the whole craft was
    /// at once, with the same test. All at once, a thousand-part craft lying
    /// on the ground cost a 35 ms step every second; a slice costs about a
    /// hundredth of that every step.
    fn recheck_sleeping_compounds(&mut self, dt: f32) {
        const MOVED: f32 = 0.01;
        let (mut pens, mut resting) = (Vec::new(), Vec::new());
        for ci in 0..self.compounds.len() {
            if !self.compounds[ci].asleep || !self.compounds[ci].live() {
                continue;
            }
            let c = &mut self.compounds[ci];
            let n = c.shapes.len();
            // Up to where the interval so far has come, in shapes.
            c.recheck_time += dt;
            let a = c.recheck_next.min(n);
            let b = ((n as f32 * c.recheck_time / SLEEP_REVALIDATE_INTERVAL) as usize).clamp(a, n);
            if a == b {
                continue;
            }
            let c = &self.compounds[ci];
            let first: usize = (0..a).map(|si| c.sample_count(si)).sum();
            let total = first + (a..n).map(|si| c.sample_count(si)).sum::<usize>();
            pens.clear();
            resting.clear();
            self.compound_rest_probe_shapes(ci, a..b, &mut pens, &mut resting);
            let c = &mut self.compounds[ci];
            let changed = total != c.rest_pens.len()
                || pens.iter().zip(&c.rest_pens[first..]).any(|(&now, &was)| {
                    (was > -MOVED && now < was - MOVED) || now > was + MOVED
                });
            if changed {
                c.wake(crate::body::WakeReason::Ground);
                continue;
            }
            // What the slice's shapes rest on now, in place of what they did:
            // the cache is in shape order, so theirs is one run of it.
            let lo = c.resting.partition_point(|t| t.shape < a);
            let hi = c.resting.partition_point(|t| t.shape < b);
            c.resting.splice(lo..hi, resting.drain(..));
            if c.resting.is_empty() && !self.held_by_a_joint(crate::joints::Link::Compound(ci)) {
                self.compounds[ci].wake(crate::body::WakeReason::Ground);
                continue;
            }
            let c = &mut self.compounds[ci];
            c.recheck_next = b;
            if b >= n {
                c.recheck_next = 0;
                c.recheck_time = (c.recheck_time - SLEEP_REVALIDATE_INTERVAL).max(0.0);
            }
        }
    }

    /// Where body `bi` is tested against collider `ci`: its sample centres,
    /// how many, and the sphere radius at each.
    ///
    /// A sphere and a box are their [`Body::sample_centers`]. A capsule is a
    /// sphere swept along a segment, and its two end spheres alone leave the
    /// length between them untested: a face steep enough to reach the shins
    /// would put a character's legs inside the hill. So the third sample is
    /// the point of the segment closest to this collider, found by sampling
    /// the axis and refining around the best, and only when it is strictly
    /// between the ends. Sample 0 stays the bottom sphere, the feet's; see
    /// [`Self::foot_probe`].
    fn contact_samples(&self, bi: usize, ci: usize) -> ([Vec3; crate::body::MAX_SAMPLES], usize, f32) {
        let c = &self.colliders[ci];
        self.samples_against(bi, |p| c.distance(p))
    }

    /// [`Self::contact_samples`] against any surface given by its distance:
    /// a kinematic body's hull as well as a collider. Without the middle
    /// sample a post narrower than the gap between a capsule's end spheres
    /// went through the capsule's middle.
    fn samples_against(&self, bi: usize, distance: impl Fn(Vec3) -> f32) -> ([Vec3; crate::body::MAX_SAMPLES], usize, f32) {
        let b = &self.bodies[bi];
        let BodyShape::Capsule { half_height } = b.shape else { return b.sample_centers() };
        let (mut centers, n_c, radius) = b.sample_centers();
        if half_height <= 1e-4 {
            return (centers, n_c, radius);
        }
        let (lo, hi) = (centers[0], centers[1]);
        let d_at = |s: f32| distance(lo.lerp(hi, s));
        // Coarse: the interior quarter points; refine by golden-section
        // between the neighbours of the best. Five samples put the answer
        // within a few percent of the axis, which is well under the radius.
        let mut best = (0.25f32, d_at(0.25));
        for s in [0.5f32, 0.75] {
            let d = d_at(s);
            if d < best.1 {
                best = (s, d);
            }
        }
        let (mut a, mut z) = (best.0 - 0.25, best.0 + 0.25);
        for _ in 0..5 {
            let m1 = a + (z - a) * 0.382;
            let m2 = a + (z - a) * 0.618;
            if d_at(m1) < d_at(m2) {
                z = m2;
            } else {
                a = m1;
            }
        }
        let s = 0.5 * (a + z);
        let d = d_at(s);
        // Only worth a contact when it beats both ends — otherwise the end
        // sphere already covers it and a duplicate push would double-count.
        if d < distance(lo) && d < distance(hi) && s > 1e-3 && s < 1.0 - 1e-3 {
            centers[2] = lo.lerp(hi, s);
            return (centers, 3, radius);
        }
        (centers, n_c, radius)
    }

    /// The walkable ground straight beneath a capsule's bottom sphere, if the
    /// body has [feet](Body::feet) and there is any within reach: how far
    /// below the sphere's centre it is, its normal there, and which collider
    /// it belongs to.
    ///
    /// A sphere-trace down the body's `up` axis from the bottom sphere's
    /// centre, against the same candidate colliders the contacts use and with
    /// their own signed distances, so on a terrain it lands on the drawn
    /// triangles exactly where the sphere contacts do. It looks twice the
    /// radius down: far enough to pull a body onto the far side of a crest or
    /// down a stair step, not far enough to find a floor a body-height below a
    /// ledge and drag it off.
    ///
    /// Kinematic hulls (moving platforms) are surfaces too, or a lift standing
    /// a little above the ground would have the feet pulling the body down
    /// through it while the hull pushed it back out. A hull hit answers with no
    /// collider index; the kinematic pass records its own contact for it.
    ///
    /// `None`, leaving everything to the rounded bottom, when the body has no
    /// feet, the centre is already inside something (only the sphere push-out
    /// recovers that), nothing is within reach, or what is there is too steep
    /// to stand on.
    /// Whether one-way collider `ci` holds body `bi` at contact sample `c`
    /// with surface normal `n`. It holds a body landing on its top face, and
    /// nothing else: the surface has to face its up, the body must not be
    /// rising, and the sample must have been at or above the surface before
    /// this step's move, so a body that has partly come up through it from
    /// below is not suddenly shoved out of the top.
    fn one_way_holds(&self, bi: usize, ci: usize, c: Vec3, n: Vec3, up: Vec3) -> bool {
        let b = &self.bodies[bi];
        if b.drop_through > 0.0 || n.dot(up) < 0.7 || b.vel.dot(up) > 0.05 {
            return false;
        }
        let before = c - (b.pos - b.prev_pos);
        // A little inside counts as above: a body resting on the top sinks a
        // hair into it each step before it is pushed back out.
        self.colliders[ci].distance(before) > -0.05 && self.clear_of_one_way(bi, ci)
    }

    /// No part of the body was inside this one-way collider last step. A body
    /// that has started through one keeps going, so a drop-through finishes
    /// once begun and a jump that does not clear a ledge falls back down
    /// instead of snapping onto its top.
    ///
    /// Tested on the sample spheres rather than on points under them: a point
    /// exactly on the platform's underside is as far outside it as one on its
    /// top, and a body one tile tall in a level of one-tile ledges puts its
    /// lowest points on those faces all the time.
    fn clear_of_one_way(&self, bi: usize, ci: usize) -> bool {
        let b = &self.bodies[bi];
        let delta = b.pos - b.prev_pos;
        let (centres, n, r) = b.sample_centers();
        centres[..n].iter().all(|c| self.colliders[ci].distance(*c - delta) > r - 0.05)
    }

    /// Add one step's feet move to body `bi`'s report for the tick
    /// (`Body::snap_delta`), and decide whether it was a step.
    ///
    /// A body that stood on the ground at the start of the step and stands
    /// on it at the end has risen or fallen by however much the ground under
    /// it did. Ground that is only being followed changes by what its slope
    /// rises or falls over the distance the body moved across it; a stair
    /// riser or a kerb changes by its whole height however little the body
    /// moved, and that is a step. A tenth of the radius is the slack, so the
    /// facets of a terrain and the push that holds a body against gravity do
    /// not read as steps. A landing is never one: nothing stood on the ground
    /// before it.
    fn note_feet(&mut self, bi: usize, moved: f32, was_grounded: bool, floor: Option<Vec3>, prev_floor: Option<Vec3>) {
        let b = &mut self.bodies[bi];
        b.snap_delta += moved;
        if !was_grounded {
            return;
        }
        let up = b.up;
        let tan_of = |n: Vec3| {
            let c = n.dot(up).clamp(1e-3, 1.0);
            (1.0 - c * c).max(0.0).sqrt() / c
        };
        let slope = floor.map_or(0.0, tan_of).max(prev_floor.map_or(0.0, tan_of));
        let travel = b.pos - b.prev_pos;
        let across = (travel - up * travel.dot(up)).length();
        let slack = (0.1 * b.radius).max(0.01);
        if travel.dot(up).abs() > across * slope + slack {
            b.snap_step = true;
        }
    }

    fn foot_probe(
        &self,
        bi: usize,
        cand: &[u32],
        row: u32,
    ) -> Option<(f32, Vec3, Option<usize>)> {
        let b = &self.bodies[bi];
        let BodyShape::Capsule { half_height } = b.shape else { return None };
        if !b.feet {
            return None;
        }
        let up = b.up;
        // Rising or dropping through, a one-way platform is not ground.
        let rising = b.vel.dot(up) > 0.05 || b.drop_through > 0.0;
        let centre = b.pos - up * half_height;
        let reach = 2.0 * b.radius;
        let cos_walk = b.slope_limit.clamp(0.0, std::f32::consts::FRAC_PI_2).cos();
        // (distance, static collider index, kinematic hull index)
        let nearest = |p: Vec3| -> (f32, Option<usize>, Option<usize>) {
            let mut best = (f32::INFINITY, None, None);
            for &ci in cand {
                let ci = ci as usize;
                let c = &self.colliders[ci];
                if (row >> c.layer) & 1 == 0
                    || c.sensor
                    || c.one_way.is_some() && (rising || !self.clear_of_one_way(bi, ci))
                {
                    continue;
                }
                let d = c.distance(p);
                if d < best.0 {
                    best = (d, Some(ci), None);
                }
            }
            for (hi, hull) in self.kin_hulls.iter().enumerate() {
                if (row >> hull.layer) & 1 == 0 || self.hull_ignored(bi, hull) {
                    continue;
                }
                let d = hull.distance(p);
                if d < best.0 {
                    best = (d, None, Some(hi));
                }
            }
            best
        };
        // Inside something already: not the feet's problem.
        let (d0, _, _) = nearest(centre);
        let outside = d0 >= 0.0 && d0.is_finite();
        if !outside {
            return None;
        }
        let mut t = 0.0f32;
        for _ in 0..24 {
            let p = centre - up * t;
            let (d, ci, hi) = nearest(p);
            if !d.is_finite() {
                return None;
            }
            if d <= 2e-3 {
                let n = match (ci, hi) {
                    // A straight march down stops on a flat floor, which is
                    // a ray's question.
                    (Some(ci), _) => self.colliders[ci].ray_normal(p, -up),
                    (None, Some(hi)) => self.kin_hulls[hi].normal(p),
                    (None, None) => return None,
                };
                // `!(a > b)` on purpose: a NaN normal is not walkable either.
                let walkable = n.dot(up) > cos_walk;
                if !walkable {
                    return None;
                }
                return Some((t, n, ci));
            }
            t += d.max(2e-3);
            if t > reach {
                return None;
            }
        }
        None
    }

    /// Record one resolved contact on a body: the telegraph normal, whether it
    /// counts as ground, and the step's two extremes — the most floor-like
    /// surface (`ground_normal`) and the steepest one (`wall_normal`).
    ///
    /// Extremes rather than "the last one seen", because a character standing
    /// at the foot of a cliff touches both, and which arrived last is just
    /// collider order. Both use the same 0.5 (60°) cut that decides `grounded`,
    /// so "grounded" and "has a ground normal" are one fact, and a surface is
    /// never reported as both floor and wall.
    fn note_body_contact(&mut self, bi: usize, n: Vec3) {
        self.bodies[bi].contact = Some(n);
        let gd = self.gravity.accel_at(self.bodies[bi].pos, &self.colliders);
        if gd.length_squared() <= 1e-6 {
            return;
        }
        let up = -gd.normalize();
        let d = n.dot(up);
        // The body's own slope limit decides what counts as ground (60° by
        // default).
        if d > self.bodies[bi].slope_limit.clamp(0.0, std::f32::consts::FRAC_PI_2).cos() {
            self.bodies[bi].grounded = true;
            if self.bodies[bi].ground_normal.is_none_or(|g| g.dot(up) < d) {
                self.bodies[bi].ground_normal = Some(n);
            }
        } else if self.bodies[bi].wall_normal.is_none_or(|w| w.dot(up) > d) {
            self.bodies[bi].wall_normal = Some(n);
        }
    }

    /// Spend a Coulomb friction budget on body `bi`, sideways along the
    /// surface `n`.
    ///
    /// `budget` is the load the surface is carrying this step, expressed as a
    /// speed (an impulse per unit mass): the weight it holds up, or the impact
    /// it just absorbed. Friction removes at most `friction × budget` of
    /// tangential speed and never more than there is, so "does this ramp hold"
    /// has an answer: `tan(angle) ≤ friction`.
    ///
    /// It opposes motion rather than clamping it: a body shoved across a floor
    /// travels and then stops.
    fn rub(&mut self, bi: usize, budget: f32, n: Vec3) {
        // No upper clamp: a coefficient above 1 is an ordinary grippy surface
        // (rubber on rubber is about 1.5), and it is the only way to say "you
        // can stand on this 50° ramp" — 1.0 holds exactly 45°. Times how
        // slippery the surface underfoot is.
        let mu = self.bodies[bi].friction.max(0.0) * self.bodies[bi].surface_grip;
        #[allow(clippy::neg_cmp_op_on_partial_ord)]
        if mu <= 0.0 || !(budget > 0.0) {
            return;
        }
        let vel = self.bodies[bi].vel;
        let vn = vel.dot(n);
        let vt = vel - n * vn;
        let len = vt.length();
        if len <= 1e-6 {
            return;
        }
        let dv = (mu * budget).min(len);
        self.bodies[bi].vel = vt * ((len - dv) / len) + n * vn;
    }

    /// Step one body by `dt`. Because the solver has no body-vs-body pass
    /// (bodies collide only with static colliders), a single body's step is
    /// exactly the trajectory it takes inside a full [`Self::step`] — the
    /// property prediction replay depends on (`docs/multiplayer.md` §6:
    /// replay touches only the predicted body, and it's exact, not
    /// approximate). Does not clear `contacts`; the frame driver owns that.
    /// Move body `bi` by `delta`, stopping at the first surface in the way
    /// when the move is long enough to carry a sample sphere through one.
    ///
    /// The push-out after the move finds the nearest surface and pushes away
    /// from it. A triangle mesh has no inside, so once a substep carries a
    /// sphere's centre past a face, the nearest surface is on the far side and
    /// the push finishes the crossing: past a radius of travel per substep
    /// (42 m/s for a 0.35 m capsule at 120 Hz), a fast body could end up behind
    /// the wall it ran into. So a move longer than [`SWEEP_FRACTION`] of the
    /// radius is marched first, each sphere along the whole move, and the body
    /// stops where the first one touches. Only the speed into that surface
    /// goes; what is left of the move carries on along it.
    ///
    /// A sphere starting against a surface (the floor under a running
    /// character) marches with its radius cut to just inside that gap, so the
    /// floor it slides along never stops it and the wall ahead still does.
    /// A shorter move is exactly the plain one, so everything at ordinary
    /// speeds steps as it always has.
    /// A fast box or outline's move, marched so it cannot jump a wall: each
    /// stride is the distance from its nearest corner or edge point to the
    /// nearest surface ahead, which nothing can be closer than, and it stops
    /// on touching one, for the contacts to resolve. A surface it is already
    /// sliding along does not count as ahead, so a crate skidding fast over a
    /// floor is not held back by it. One-way platforms are left to the
    /// contacts, which know which side the body came from.
    fn march_flat(&mut self, bi: usize, delta: Vec3) {
        let mut len = delta.length();
        let mut dir = delta / len;
        // Whether the move has already been turned along a surface it met.
        let mut slid = false;
        let row = self.matrix[self.bodies[bi].layer as usize];
        let (centres, n_c, _) = self.bodies[bi].sample_centers();
        let pos = self.bodies[bi].pos;
        let reach = centres[..n_c].iter().map(|c| c.distance(pos)).fold(0.0f32, f32::max);
        let mut cand = std::mem::take(&mut self.cand);
        cand.clear();
        self.collider_index.segment(pos, pos + delta, reach + 0.01, &mut cand);
        let mut moved = 0.0f32;
        for _ in 0..64 {
            let left = len - moved;
            if left <= 1e-5 {
                break;
            }
            let (centres, n_c, r) = self.bodies[bi].sample_centers();
            let mut ahead = f32::MAX;
            let mut facing = Vec3::ZERO;
            for &ci in &cand {
                let c = &self.colliders[ci as usize];
                if (row >> c.layer) & 1 == 0 || c.sensor || c.one_way.is_some() {
                    continue;
                }
                for &p in &centres[..n_c] {
                    let d = c.distance(p) - r;
                    let n = c.normal(p);
                    if d < 0.05 && n.dot(dir) > -0.2 {
                        continue;
                    }
                    if d < ahead {
                        (ahead, facing) = (d, n);
                    }
                }
            }
            if ahead < 0.005 {
                // At the surface: close the gap along its normal, so the
                // samples just touch it and the contact pass meets it, and
                // carry on along it with the rest of the move. Stepping the
                // last of the gap along a move that only grazes the surface
                // (a wheel landing at speed: mostly forward, a little down)
                // closed almost none of it, and the rest of the move was
                // thrown away: the wheel hovered off the ground out of reach of
                // every contact, its forward travel lost, its fall never
                // stopped, while the frame came down onto its spring.
                self.bodies[bi].pos -= facing * (ahead + 0.002).max(0.0);
                let rest = dir * left;
                let along = rest - facing * rest.dot(facing).min(0.0);
                let l = along.length();
                if slid || l <= 1e-5 {
                    break;
                }
                // Once: a second surface is a corner, and the contact pass
                // sorts out a corner.
                slid = true;
                (dir, len, moved) = (along / l, l, 0.0);
                continue;
            }
            let stride = ahead.min(left);
            self.bodies[bi].pos += dir * stride;
            moved += stride;
        }
        self.cand = cand;
    }

    fn swept_move(&mut self, bi: usize, delta: Vec3) -> Option<SweptHit> {
        let radius = self.bodies[bi].radius;
        let len0 = delta.length();
        let skin = self.bodies[bi].corner_skin();
        if matches!(self.bodies[bi].shape, BodyShape::Box { .. } | BodyShape::Polygon { .. } | BodyShape::Hull(_))
            && !self.bodies[bi].sensor
            && len0.is_finite()
            && (len0 > radius * SWEEP_FRACTION || (skin > 0.0 && len0 > (skin * 0.5).max(0.002)))
        {
            self.march_flat(bi, delta);
            return None;
        }
        if self.bodies[bi].sensor
            || radius <= 0.0
            || matches!(self.bodies[bi].shape, BodyShape::Box { .. } | BodyShape::Polygon { .. } | BodyShape::Hull(_))
            || !len0.is_finite()
            || len0 <= radius * SWEEP_FRACTION
        {
            self.bodies[bi].pos += delta;
            return None;
        }
        let row = self.matrix[self.bodies[bi].layer as usize];
        let mut hit: Option<SweptHit> = None;
        let mut left = delta;
        for _ in 0..3 {
            let len = left.length();
            if !len.is_finite() || len <= radius * SWEEP_FRACTION {
                self.bodies[bi].pos += left;
                break;
            }
            let dir = left / len;
            let (centres, n_c, r) = self.bodies[bi].sample_centers();
            let pos = self.bodies[bi].pos;
            let reach = centres[..n_c].iter().map(|c| c.distance(pos)).fold(0.0f32, f32::max);
            let mut cand = std::mem::take(&mut self.cand);
            cand.clear();
            self.collider_index.segment(pos, pos + left, reach + r + 0.01, &mut cand);
            cand.sort_unstable();
            let dropping = self.bodies[bi].drop_through > 0.0;
            cand.retain(|&ci| {
                let c = &self.colliders[ci as usize];
                // A one-way platform only stops a body moving down onto it,
                // and not one dropping through it.
                (row >> c.layer) & 1 == 1
                    && !c.sensor
                    && c.one_way.is_none_or(|u| {
                        !dropping && dir.dot(u) < 0.0 && self.clear_of_one_way(bi, ci as usize)
                    })
            });
            let nearest = |p: Vec3| {
                let mut best = (f32::INFINITY, usize::MAX);
                for &ci in &cand {
                    let d = self.colliders[ci as usize].distance(p);
                    if d < best.0 {
                        best = (d, ci as usize);
                    }
                }
                best
            };
            // The earliest touch over every sphere: (travel, collider, centre).
            let mut first: Option<(f32, usize, Vec3)> = None;
            for &c0 in &centres[..n_c] {
                let (d0, _) = nearest(c0);
                if !d0.is_finite() {
                    continue;
                }
                let margin = (r * 0.25).min(0.05);
                let reff = r.min(d0 - margin);
                if reff <= 0.0 {
                    continue; // buried already: the push-out's to resolve
                }
                let stop = first.map_or(len, |f| f.0);
                let mut t = 0.0f32;
                for _ in 0..128 {
                    let p = c0 + dir * t;
                    let (d, ci) = nearest(p);
                    if !d.is_finite() {
                        break;
                    }
                    let gap = d - reff;
                    if gap < 0.005 {
                        if t > 0.0 {
                            first = Some((t, ci, p));
                        }
                        break;
                    }
                    // Capped so an unsigned mesh distance cannot step over a face.
                    t += gap.clamp(0.005, 1.0);
                    if t >= stop {
                        break;
                    }
                }
            }
            self.cand = cand;
            let Some((t, ci, c)) = first else {
                self.bodies[bi].pos += left;
                break;
            };
            self.bodies[bi].pos += dir * (t - 1e-3).max(0.0);
            let n = self.colliders[ci].normal(c);
            let b = &mut self.bodies[bi];
            let vn = b.vel.dot(n);
            let mut dv = 0.0;
            if vn < 0.0 {
                let vt = b.vel - n * vn;
                b.vel = vt - n * vn * b.restitution;
                dv = -vn * (1.0 + b.restitution);
            }
            let dv = dv + hit.as_ref().map_or(0.0, |h| h.dv);
            hit = Some(SweptHit { collider: ci, point: c - n * r, normal: n, dv });
            // What is left of the move, less its part into the surface.
            let rest = left - dir * t;
            left = rest - n * rest.dot(n).min(0.0);
        }
        hit
    }

    /// One step of a body that rotates: gravity, then the move and the turn,
    /// then every sample that has sunk into a collider pushed out with an
    /// impulse at that point, so a contact off the centre of mass turns it.
    /// The solver assemblies use, on a single shape, with the body's own
    /// restitution, friction, locks, one-way platforms and sleep.
    ///
    /// A long move is cut into substeps no longer than half the body's
    /// smallest size, each with its own contacts, so a fast crate or a thrown
    /// rock meets a thin wall instead of jumping it.
    fn step_rigid(&mut self, bi: usize, dt: f32) {
        {
            let b = &mut self.bodies[bi];
            b.prev_pos = b.pos;
            b.prev_orient = b.orient;
            b.drop_through = (b.drop_through - dt).max(0.0);
        }
        let g = if self.bodies[bi].use_gravity {
            self.gravity.accel_at(self.bodies[bi].pos, &self.colliders)
        } else {
            Vec3::ZERO
        };
        self.bodies[bi].vel += g * dt;
        if !self.water.is_empty() {
            let b = &self.bodies[bi];
            let (p, r) = b.water_sphere();
            if let Some(a) = crate::water::buoyancy_accel(&self.water, p, r, b.mass, b.vel, g, dt) {
                self.bodies[bi].vel += a * dt;
            }
        }
        // Standing on another body is only known after this step, from the
        // pair pass, so last step's answer stands in for it when deciding
        // whether the body has come to rest.
        let was_grounded = self.bodies[bi].grounded;
        {
            let b = &mut self.bodies[bi];
            b.ang_vel = b.free_spin(b.ang_vel);
            b.grounded = false;
            b.contact = None;
            b.ground_normal = None;
            b.wall_normal = None;
            // Gathered afresh by this step's contacts (`rigid_impulse`).
            b.pressed = 0.0;
            b.surface_grip = 1.0;
        }
        let size = {
            let b = &self.bodies[bi];
            match b.shape {
                BodyShape::Sphere => b.radius,
                BodyShape::Capsule { .. } => b.radius,
                BodyShape::Box { half } => half.min_element(),
                BodyShape::Polygon { outline, .. } => {
                    let [hx, hy] = outline.half_extents();
                    hx.min(hy)
                }
                BodyShape::Hull(h) => h.inner_radius(),
            }
            .max(0.02)
        };
        let hold = std::mem::take(&mut self.bodies[bi].hold);
        let travel = self.bodies[bi].vel.length() * dt
            + self.bodies[bi].ang_vel.length() * dt * self.bodies[bi].bounding_radius();
        // A turn is not marched the way a move is, so a corner swung through
        // more than its skin in one substep can land past a mesh's face,
        // where nothing pushes it back; the turn is cut finer than that.
        let skin = self.bodies[bi].corner_skin();
        let swing = self.bodies[bi].ang_vel.length() * dt * self.bodies[bi].bounding_radius();
        let swing_steps = if skin > 0.0 { (swing / (skin * 0.75)).ceil() as usize } else { 1 };
        let steps = ((travel / (size * 0.5)).ceil() as usize).max(swing_steps).clamp(1, 16);
        let h = dt / steps as f32;
        let row = self.matrix[self.bodies[bi].layer as usize];
        for _ in 0..steps {
            {
                // Marched past a few centimetres: a substep can still be
                // longer than the thinnest wall. A shape with corners is
                // marched past half its skin, because a mesh's distance has
                // no inside: a corner that steps clean past the skin into a
                // floor is not touching it, and nothing pushes it out.
                let mv = self.bodies[bi].vel * h;
                let skin = self.bodies[bi].corner_skin();
                if mv.length() > if skin > 0.0 { (skin * 0.5).max(0.002) } else { 0.05 } {
                    self.march_flat(bi, mv);
                } else {
                    self.bodies[bi].pos += mv;
                }
                let b = &mut self.bodies[bi];
                let spin = b.ang_vel * h;
                b.turn(spin);
                if b.shape_is_capsule() {
                    b.up = b.orient * Vec3::Y;
                }
            }
            self.rigid_contacts(bi, row);
        }
        // A held wheel, its move made, follows the ground as far as its
        // spring would carry it in the step (`Body::hold`): marched straight
        // at the ground, which stops it there. After the move and not before
        // it, or over a crest its own speed carried it off again; on its own
        // and not in the move, or a move mostly along the ground marched past
        // the ground as a surface it was not heading into.
        //
        // And it takes the spring's push as speed, which went only to the
        // frame while the ground was there to take it back: moved and not
        // sped, a tyre over a crest kept the speed it climbed the last rise
        // with, and put back on the ground below (or kept on it by its
        // carcass) went on moving away from it, gripping on a ground it was
        // leaving. Back on the ground, the contact takes what of the push
        // runs into it.
        if hold.length_squared() > 1e-10 && !self.bodies[bi].grounded {
            let b = &mut self.bodies[bi];
            b.vel += hold / dt;
            b.owed_load += b.mass * hold.length() / dt;
            self.march_flat(bi, hold);
            self.rigid_contacts(bi, row);
            // A tyre pressed into the ground gives a little, so the ground
            // dropping away a few millimetres under it over a crest leaves
            // its carcass still on it: a rigid one cleared every kink in the
            // ground for a tick, its grip gone and a driven wheel spinning up
            // in the air, and at 24 m/s a bike fell off a flattened strip.
            if !self.bodies[bi].grounded {
                let flex = self.bodies[bi].radius * TYRE_FLEX;
                if let Some(gap) = self.gap_within(bi, flex, row) {
                    self.march_flat(bi, hold.normalize() * (gap + 1e-4));
                    self.rigid_contacts(bi, row);
                }
            }
        }
        // What the contacts take of that speed back, now or when the tyre
        // lands, is the push the step it was given already counted as the
        // tyre's load, not more of it: read twice, a tyre over ripple
        // reported up to a third more load than the bike weighs.
        {
            let b = &mut self.bodies[bi];
            let paid = b.owed_load.min(b.pressed);
            b.pressed -= paid;
            b.owed_load -= paid;
        }
        let b = &mut self.bodies[bi];
        for i in 0..3 {
            if b.lock_pos[i] {
                let home = axis(b.home, i);
                set_axis(&mut b.pos, i, home);
                set_axis(&mut b.vel, i, 0.0);
            }
        }
        // At rest: below what anyone can see, a resting body's corner
        // micro-impulses would otherwise creep it along forever.
        let slow = b.vel.length() < 0.05 && b.ang_vel.length() < 0.05;
        // Or still by the whole count: within what a sleeper may move over
        // the count of where it was when the count began, its turn as its
        // farthest point moves, as a joined group is judged (see
        // `settle_group`). A light crate on the ground rocked one step and
        // back the next, spinning a tenth of a radian a second one way and
        // then the other while it went nowhere, so judged by its speed alone
        // it never slept.
        if (b.grounded || was_grounded) && (slow || self.rests_by_its_count(bi)) && self.rests_on_a_face(bi, g) {
            let b = &mut self.bodies[bi];
            if slow {
                b.vel = Vec3::ZERO;
                b.ang_vel = Vec3::ZERO;
            }
            b.sleep_time += dt;
            b.wake = b.wake.counting();
            if b.sleep_time >= SLEEP_SETTLE_TIME && !self.joined(crate::joints::Link::Body(bi)) {
                // Stopped where it is: still by its count, it may end the
                // step with a speed, and a sleeper with one wakes.
                let b = &mut self.bodies[bi];
                b.asleep = true;
                b.vel = Vec3::ZERO;
                b.ang_vel = Vec3::ZERO;
                b.wake = crate::body::WakeReason::Settling;
                self.resting[bi] = self.find_resting_contacts(bi);
            }
        } else {
            if let Some(from) = self.rest_from.get_mut(bi) {
                from.0 = Vec3::NAN;
            }
            let b = &mut self.bodies[bi];
            b.wake = b.wake.or_own(b.grounded || was_grounded, b.sleep_time > 0.0);
            b.sleep_time = 0.0;
        }
    }

    /// Whether `l` is held by a joint to another body or assembly: then it
    /// falls asleep with the rest of its group (`settle_group`), never on
    /// its own count.
    fn joined(&self, l: crate::joints::Link) -> bool {
        self.joints.iter().any(|j| !j.broken && j.b.is_some() && (j.a == l || j.b == Some(l)))
    }

    /// Whether body `bi` is within what a sleeper may move over the count of
    /// where it was when its count began, its turn as its farthest point
    /// moves; counting from nothing, it counts from where this step began.
    fn rests_by_its_count(&mut self, bi: usize) -> bool {
        #[cfg(test)]
        if REFERENCE_SLEEP.with(|r| r.get()) {
            return false;
        }
        if self.rest_from.len() != self.bodies.len() {
            self.rest_from.resize(self.bodies.len(), (Vec3::NAN, Quat::IDENTITY));
        }
        let b = &self.bodies[bi];
        if b.sleep_time == 0.0 || self.rest_from[bi].0.is_nan() {
            self.rest_from[bi] = (b.prev_pos, b.prev_orient);
        }
        let (from, turned_from) = self.rest_from[bi];
        let ball = SLEEP_LINEAR_SPEED * SLEEP_SETTLE_TIME;
        let turned = (b.orient * turned_from.inverse()).normalize();
        let angle = if b.rotates { 2.0 * turned.xyz().length().atan2(turned.w.abs()) } else { 0.0 };
        b.pos.distance(from) < ball && angle * b.bounding_radius() < ball
    }

    /// Whether a slow body that turns may be stopped: one with corners,
    /// turning freely, is stopped only once its centre of mass stands over
    /// the floor it touches. Balanced on an edge or a corner, each step's
    /// tip is too slow to count as moving, so stopping it there froze a
    /// crate on its corner for good. Supported by another body rather than
    /// the level, it is left to the old test.
    fn rests_on_a_face(&self, bi: usize, g: Vec3) -> bool {
        let b = &self.bodies[bi];
        if !matches!(b.shape, BodyShape::Box { .. } | BodyShape::Polygon { .. } | BodyShape::Hull(_))
            || b.lock_rot.iter().any(|&l| l)
            || b.lock_pos.iter().any(|&l| l)
        {
            return true;
        }
        let touching = self.find_resting_contacts(bi);
        if touching.is_empty() {
            return true;
        }
        let pts: Vec<Vec3> = touching.iter().map(|t| t.1).collect();
        crate::hull::over_support(&pts, b.com(), g, 0.002)
    }

    /// How far body `bi` is from the nearest solid static collider it may
    /// touch, if that is within `within` of it.
    fn gap_within(&mut self, bi: usize, within: f32, row: u32) -> Option<f32> {
        let (centres, n_c, radius) = self.bodies[bi].sample_centers();
        let pos = self.bodies[bi].pos;
        let reach = centres[..n_c].iter().map(|c| c.distance(pos)).fold(0.0f32, f32::max);
        let mut cand = std::mem::take(&mut self.cand);
        cand.clear();
        self.collider_index.sphere(pos, reach + radius + within, &mut cand);
        let mut gap = f32::MAX;
        for &ci in &cand {
            let c = &self.colliders[ci as usize];
            if (row >> c.layer) & 1 == 0 || c.sensor || c.one_way.is_some() {
                continue;
            }
            for &p in &centres[..n_c] {
                gap = gap.min(c.distance_within(p, radius + within) - radius);
            }
        }
        self.cand = cand;
        (gap > 0.0 && gap <= within).then_some(gap)
    }

    /// Two passes of contact against the static world and the kinematic
    /// hulls, for a body that rotates.
    fn rigid_contacts(&mut self, bi: usize, row: u32) {
        let mut push_budget = 0.35f32;
        let mut rot_budget = 0.12f32;
        for _pass in 0..2 {
            let cand = {
                let (centres, n_c, radius) = self.bodies[bi].sample_centers();
                let pos = self.bodies[bi].pos;
                let reach = centres[..n_c].iter().map(|c| c.distance(pos)).fold(0.0f32, f32::max);
                let mut cand = std::mem::take(&mut self.cand);
                cand.clear();
                self.collider_index.sphere(pos, reach + radius + 0.01, &mut cand);
                cand
            };
            for &ci in &cand {
                let ci = ci as usize;
                if (row >> self.colliders[ci].layer) & 1 == 0 || self.colliders[ci].sensor {
                    continue;
                }
                // Every point inside this collider, then one impulse per face:
                // the points that share a normal are one contact, pushed at
                // their middle by the deepest of them. One impulse per point,
                // one after another, gave the first corner of a face all of
                // the push, and a crate hitting a wall square on spun.
                let (centres, n_c, radius) = self.contact_samples(bi, ci);
                let mut hits: Vec<(Vec3, Vec3, f32)> = Vec::new();
                for &p in &centres[..n_c] {
                    // Bounded at the radius: see `CollisionShape::distance_within`.
                    let pen = radius - self.colliders[ci].distance_within(p, radius);
                    #[allow(clippy::neg_cmp_op_on_partial_ord)]
                    if !(pen > 0.0) {
                        continue;
                    }
                    let n = match self.colliders[ci].normal_reliable(p) {
                        Some(n) => n,
                        None => self.colliders[ci].normal(p),
                    };
                    if let Some(up) = self.colliders[ci].one_way
                        && !self.one_way_holds(bi, ci, p, n, up)
                    {
                        continue;
                    }
                    // A normal that is not a number faces no way at all: it
                    // can push nothing, and the grouping below could never
                    // take it off the list.
                    if !n.is_finite() {
                        continue;
                    }
                    hits.push((p - n * radius, n, pen));
                }
                while let Some(&(_, n0, _)) = hits.first() {
                    let (face, rest): (Vec<_>, Vec<_>) = hits.iter().partition(|h| h.1.dot(n0) > 0.95);
                    // A first hit whose normal does not face its own way (one
                    // of no length) joins no face; it goes, so every pass
                    // shortens the list, or this never ends.
                    if face.is_empty() {
                        hits.remove(0);
                        continue;
                    }
                    hits = rest;
                    let k = face.len() as f32;
                    let cp = face.iter().fold(Vec3::ZERO, |a, h| a + h.0) / k;
                    let n = (face.iter().fold(Vec3::ZERO, |a, h| a + h.1)).normalize_or(n0);
                    let pen = face.iter().map(|h| h.2).fold(0.0f32, f32::max);
                    let grip = self.grip_of(ci, cp, n);
                    self.rigid_impulse(bi, grip, cp, n, pen, &mut push_budget, &mut rot_budget);
                    self.note_body_contact(bi, n);
                    self.contacts.push(Contact { body: bi, collider: ci, point: cp, normal: n });
                }
            }
            self.cand = cand;
            for hi in 0..self.kin_hulls.len() {
                let hull = self.kin_hulls[hi];
                if (row >> hull.layer) & 1 == 0 || self.hull_ignored(bi, &hull) {
                    continue;
                }
                let (_, n_c, _) = self.samples_against(bi, |p| hull.distance(p));
                for k in 0..n_c {
                    let (centres, n_now, radius) = self.samples_against(bi, |p| hull.distance(p));
                    if k >= n_now {
                        continue;
                    }
                    let p = centres[k];
                    let pen = radius - hull.distance(p);
                    #[allow(clippy::neg_cmp_op_on_partial_ord)]
                    if !(pen > 0.0) {
                        continue;
                    }
                    let n = hull.normal(p);
                    let cp = p - n * radius;
                    let grip = self.surface_of(Some(hull.eid));
                    self.rigid_impulse(bi, grip, cp, n, pen, &mut push_budget, &mut rot_budget);
                    self.note_body_contact(bi, n);
                    self.kin_contacts.push((bi, hull.eid, cp, n));
                }
            }
        }
    }

    /// Set how slippery terrain palette slots are: `(slot, friction)` pairs,
    /// the slot as voxels are painted with it (1-based), the friction 0 or
    /// more (0.1 is ice, 1 ordinary). Slots left out keep their terrain's.
    pub fn set_slot_friction(&mut self, slots: &[(u8, f32)]) {
        if self.slot_friction != slots {
            self.slot_friction = slots.to_vec();
        }
    }

    /// The slot frictions [`Self::set_slot_friction`] last set.
    pub fn slot_friction(&self) -> &[(u8, f32)] {
        &self.slot_friction
    }

    /// How slippery collider `ci` is where a contact at `cp` (sim frame)
    /// presses along `n`: on terrain, the friction of the palette slot
    /// painted just under the point, where one is set; anywhere else, and on
    /// a slot with none, its node's ([`Self::surface_of`]).
    fn grip_of(&self, ci: usize, cp: Vec3, n: Vec3) -> f32 {
        let Some(c) = self.colliders.get(ci) else { return 1.0 };
        let node = self.surface_of(c.eid);
        if self.slot_friction.is_empty() {
            return node;
        }
        let Some(t) = c.shape.chunk_terrain() else { return node };
        let slot = t.slot_at(cp - c.offset, n);
        self.slot_friction.iter().find(|s| s.0 == slot).map_or(node, |s| s.1.max(0.0))
    }

    /// How slippery the surface of node `eid` is: its `SurfaceFriction`, or 1.
    fn surface_of(&self, eid: Option<u32>) -> f32 {
        if self.surface_friction.is_empty() {
            return 1.0;
        }
        eid.and_then(|e| self.surface_friction.get(&e)).copied().unwrap_or(1.0).max(0.0)
    }

    /// Push body `bi` out of a surface at `cp` along `n` by `pen`, and take
    /// the speed into the surface out of the point there: restitution along
    /// the normal, Coulomb friction across it, both through the body's mass
    /// and inertia so an off-centre contact turns it.
    /// `grip` is how slippery the surface is (see `surface_of`).
    #[allow(clippy::too_many_arguments)]
    fn rigid_impulse(&mut self, bi: usize, grip: f32, cp: Vec3, n: Vec3, pen: f32, push_budget: &mut f32, rot_budget: &mut f32) {
        let b = &mut self.bodies[bi];
        let inv_m = 1.0 / b.mass.max(1e-4);
        let inv_i = b.world_inv_inertia();
        let r = cp - b.com();
        let w = inv_m + (inv_i * r.cross(n)).cross(r).dot(n);
        if !(w.is_finite() && w > 1e-9) {
            return;
        }
        let lambda = pen / w;
        let push = (lambda * inv_m).clamp(0.0, push_budget.max(0.0));
        *push_budget = (*push_budget - push).max(0.0);
        b.pos += n * push;
        let turn = crate::pairs::spend(inv_i * r.cross(n * lambda), rot_budget);
        b.turn(turn);
        let r = cp - b.com();
        let vp = b.vel + b.ang_vel.cross(r);
        let vn = vp.dot(n);
        if vn < 0.0 {
            let j = -(1.0 + b.restitution) * vn / w;
            b.pressed += j;
            b.surface_grip = b.surface_grip.min(grip);
            b.vel += n * (j * inv_m);
            b.ang_vel += b.free_spin(inv_i * r.cross(n * j));
            // A tyre's friction is its joint's grip, sized from this same
            // load: spending it here as well gave every wheel about twice its
            // friction.
            if b.tyre {
                return;
            }
            let vp = b.vel + b.ang_vel.cross(r);
            let vt = vp - n * vp.dot(n);
            let vt_len = vt.length();
            if vt_len > 1e-6 {
                let t = vt / vt_len;
                let wt = inv_m + (inv_i * r.cross(t)).cross(r).dot(t);
                if wt.is_finite() && wt > 1e-9 {
                    let jt = (vt_len / wt).min(b.friction.max(0.0) * grip * j);
                    b.vel -= t * (jt * inv_m);
                    b.ang_vel -= b.free_spin(inv_i * r.cross(t * jt));
                }
            }
        }
    }


    pub fn step_body(&mut self, bi: usize, dt: f32) {
        let dt = sane_dt(dt);
        // Checked either side of the move, inside the per-body step, so a
        // rollback replay (which steps a body alone) stops it on exactly the
        // step the live run did.
        self.quarantine_body(bi);
        self.step_body_move(bi, dt);
        self.quarantine_body(bi);
    }

    /// [`Self::step_body`]'s move, between the checks either side of it.
    fn step_body_move(&mut self, bi: usize, dt: f32) {
        if !self.index_fresh {
            // Reached directly (the rollback driver), so nothing has built the
            // broadphase for this tick yet.
            self.reindex_colliders();
            self.index_fresh = false; // one body only; the next one rebuilds too
        }
        if !self.bodies[bi].live() {
            return; // snapshot-driven or switched off; (networked authority on a client)
        }
        if self.bodies[bi].kinematic {
            // Transform-driven: no gravity, no depenetration, no locks — the
            // sim just tracks the node (poses arrive via the kinematic sync).
            // That's the compute saving: a kinematic body costs ~nothing.
            self.bodies[bi].prev_pos = self.bodies[bi].pos;
            return;
        }
        if self.bodies[bi].asleep {
            // Sleeping: skip gravity, depenetration and ground detection
            // against the level's static colliders, the expensive part and
            // the part that cannot change under a body whose ground has not.
            //
            // Still tested against `kin_hulls` (moving platforms, a grabbed
            // prop, a player capsule): they are the one thing that can touch a
            // sleeping body without the body changing first, and they are
            // externally driven inputs rather than another body's simulated
            // state, so a single body's step stays exactly its trajectory in a
            // full step.
            //
            // Also self-wakes on velocity: `Body::vel` is a public field, so
            // an Inspector or test write can hand a sleeping body a real
            // velocity without the wake-aware setters. A body that is not slow
            // is not asleep, whatever the flag says.
            self.bodies[bi].prev_pos = self.bodies[bi].pos;
            self.bodies[bi].prev_orient = self.bodies[bi].orient;
            let has_velocity = self.bodies[bi].vel.length_squared()
                > SLEEP_LINEAR_SPEED * SLEEP_LINEAR_SPEED
                || self.bodies[bi].ang_vel.length_squared() > SLEEP_LINEAR_SPEED * SLEEP_LINEAR_SPEED;
            if !has_velocity && !self.touches_a_kinematic_hull(bi) {
                if self.bodies[bi].driven {
                    // A rollback resimulation calls only `Sim::step_body_tick`
                    // and so this function, never the frame-pass code that
                    // keeps `resting[bi]` fresh for everyone else. So a driven
                    // body re-derives it here, every asleep tick: the one call
                    // a live tick and its resimulation both make identically.
                    // The reindex above already runs for a direct `step_body`
                    // call, so this adds one bounded broadphase query, cheap
                    // because driven bodies are few.
                    let fresh = self.find_resting_contacts(bi);
                    if fresh.is_empty() && self.bodies[bi].use_gravity {
                        self.bodies[bi].wake_for(crate::body::WakeReason::Ground);
                        // Falls through to the ordinary step below, same as
                        // the has_velocity/kin_hull wake path just below.
                    } else {
                        self.resting[bi] = fresh;
                        self.report_resting_contacts(bi);
                        return;
                    }
                } else {
                    // Still asleep. Re-report what it is resting on — a
                    // candidate-bounded query, same cost shape as the
                    // kinematic check above, not the O(scene) the ordinary
                    // step would pay — so `PhysicsWorld::contacts` and,
                    // downstream, touch/stay events keep seeing a resting
                    // body as touching exactly what it was touching, the way
                    // they would if it had run the full step and landed on
                    // the same floor again.
                    self.report_resting_contacts(bi);
                    return;
                }
            }
            self.bodies[bi].wake_for(if has_velocity { crate::body::WakeReason::Script } else { crate::body::WakeReason::Contact });
            // Falls through to the ordinary step below, which resolves the
            // contact that woke it this same tick — a platform sliding under
            // a sleeping mug does not wait a frame to start carrying it.
        }
        if self.bodies[bi].pushbox_only {
            // Integrate the velocity, and stop. Everything below this line —
            // gravity, the depenetration relaxation, ground detection, the
            // position locks — is exactly the machinery a rollback session
            // cannot rely on to agree in the last bit on two different
            // machines, and exactly the machinery a fighting game replaces with
            // integer frame data anyway (`docs/multiplayer.md` §3).
            //
            // Not `kinematic`: this body still moves under its own velocity, so
            // the controller's whole existing velocity channel keeps working.
            // It just moves without being negotiated with.
            let b = &mut self.bodies[bi];
            b.prev_pos = b.pos;
            b.pos += b.vel * dt;
            b.contact = None;
            return;
        }
        if self.bodies[bi].rotates {
            self.step_rigid(bi, dt);
            return;
        }
        {
            self.bodies[bi].prev_pos = self.bodies[bi].pos; // interpolation anchor
            let b = &mut self.bodies[bi];
            b.drop_through = (b.drop_through - dt).max(0.0);
            // Semi-implicit Euler: orient up to −gravity, integrate gravity, then move.
            // A body with `use_gravity = false` isn't pulled (and keeps its up vector).
            let g = if self.bodies[bi].use_gravity {
                self.gravity.accel_at(self.bodies[bi].pos, &self.colliders)
            } else {
                Vec3::ZERO
            };
            if g.length_squared() > 1e-10 {
                self.bodies[bi].up = (-g).normalize();
            }
            self.bodies[bi].vel += g * dt;
            // Water. Applied as an acceleration alongside gravity, from the
            // same static field, so a body in a sea is still one body against
            // the world — nothing here reads another body, and the rollback
            // contract holds. A single-shape body gets one sample at its
            // centre; the per-shape treatment that lets a hull right itself is
            // the compound path's, because a capsule has no orientation worth
            // torquing.
            if !self.water.is_empty() {
                let b = &self.bodies[bi];
                let (p, r) = b.water_sphere();
                if let Some(a) = crate::water::buoyancy_accel(
                    &self.water,
                    p,
                    r,
                    b.mass,
                    b.vel,
                    g,
                    dt,
                ) {
                    self.bodies[bi].vel += a * dt;
                }
            }
            // ---- friction, part one: the weight the floor is holding up -----
            //
            // before the move, against the floor found last step. A body parked
            // on a ramp gains `g_t · dt` of downhill speed from the gravity line
            // above; removing it here means the body never travels that
            // distance. Doing it after the move instead leaves `g_t · dt²` of
            // creep per step — a few centimetres a minute, which is precisely
            // the "everything slides downhill eventually" complaint, and it
            // survives any amount of friction because it is a position error,
            // not a velocity one.
            if let Some(n) = self.bodies[bi].ground_normal {
                self.rub(bi, (-g.dot(n)).max(0.0) * dt, n);
            }
            let v = self.bodies[bi].vel;
            // What the feet move the body along up this step, over every
            // pass, and the steepest ground they stood it on.
            let mut feet_moved = 0.0f32;
            let mut feet_floor: Option<Vec3> = None;
            let t = self.timing.is_some().then(floptle_core::time::Instant::now);
            let swept = self.swept_move(bi, v * dt);
            if let Some(tm) = self.timing.as_mut() {
                tm.sweeps_ms += Self::lap(t);
            }
            // Whether it stood on something last step, and on what — what
            // lets the feet pull a body down onto ground it is walking over
            // rather than only pushing it up out of ground it is walking into.
            let was_grounded = self.bodies[bi].grounded;
            let prev_ground = self.bodies[bi].ground_normal;
            self.bodies[bi].grounded = false;
            self.bodies[bi].contact = None;
            self.bodies[bi].ground_normal = None;
            self.bodies[bi].wall_normal = None;

            // Resolve penetration against every collider (relaxation passes), sampling
            // each of the body's collision spheres (2 for a capsule). The collision
            // matrix filters pairs: a body on layer i skips colliders whose layer bit
            // isn't set in matrix[i] (all-collide by default). A sensor body skips
            // resolution entirely — it passes through everything (overlap is detected
            // separately for the trigger hooks), so it only integrates above.
            let row = self.matrix[self.bodies[bi].layer as usize];
            let passes = if self.bodies[bi].sensor { 0 } else { 2 };
            // The normal impulse this step, as a speed (per unit mass): how much
            // into-surface velocity the contacts had to remove. Friction is
            // Coulomb — bounded by the load the surface is actually carrying —
            // so this is what a hard landing has that a gentle touchdown does
            // not, and it is why you skid when you land fast and stick when you
            // don't. Accumulated here and spent once below.
            let mut impact_dv = 0.0f32;
            // The most slippery surface pressing on the body this step: what
            // its friction is scaled by (`Body::surface_grip`).
            let mut grip_now = 1.0f32;
            // A surface the move stopped at is a contact like any the push-out
            // finds: it grounds the body, and its load feeds friction.
            if let Some(h) = swept {
                impact_dv += h.dv;
                grip_now = grip_now.min(self.grip_of(h.collider, h.point, h.normal));
                self.note_body_contact(bi, h.normal);
                self.contacts.push(Contact { body: bi, collider: h.collider, point: h.point, normal: h.normal });
            }
            for _ in 0..passes {
                // Broadphase: ask the index which colliders can
                // possibly reach this body, instead of walking all of them. The
                // query sphere covers every sample centre plus the body radius,
                // and a collider outside it cannot produce `radius - d > 0` — so
                // this narrows what is tested and cannot change what is found.
                //
                // Re-queried each pass because depenetration moves the body, and
                // in ascending index order — the same order the full scan visited
                // them, which is what keeps a rollback re-simulation bit-exact.
                let cand = {
                    let (centres, n_c, radius) = self.bodies[bi].sample_centers();
                    let pos = self.bodies[bi].pos;
                    let reach = centres[..n_c]
                        .iter()
                        .map(|c| c.distance(pos))
                        .fold(0.0f32, f32::max);
                    let mut cand = std::mem::take(&mut self.cand);
                    cand.clear();
                    self.collider_index.sphere(pos, reach + radius + 0.01, &mut cand);
                    cand
                };
                // Feet: the walkable ground straight under a capsule's bottom
                // sphere, when there is any. Found once per pass, before the
                // sphere contacts, because it decides which of them to leave
                // alone: a walkable surface the rounded bottom is touching is
                // the feet's to resolve, or the two would fight — the sphere
                // pushing out along the slope's normal, the feet pulling back
                // down, and the body creeping sideways by the difference every
                // substep.
                // Only the colliders whose box comes within the probe's reach of
                // the capsule can ever be the nearest thing under the feet — or,
                // if one is the nearest, the march steps past its reach on it
                // and answers "nothing" either way — so the probe asks those
                // alone and gets the same answer. The probe runs from the
                // bottom sphere's centre down twice the radius, and a surface
                // counts once it is within that reach of a probe point: four
                // radii around the capsule's own box covers every case.
                let foot = {
                    let (centres, n_c, radius) = self.bodies[bi].sample_centers();
                    let (lo, hi) = centres_box(&centres[..n_c]);
                    let mut feet = std::mem::take(&mut self.cand_feet);
                    feet.clear();
                    feet.extend(cand.iter().copied().filter(|&ci| {
                        !prefilter_on() || self.colliders[ci as usize].may_reach(lo, hi, 4.0 * radius)
                    }));
                    let foot = self.foot_probe(bi, &feet, row);
                    self.cand_feet = feet;
                    // Snap off, for good or this tick: ground below the reach
                    // of the bottom sphere is not the feet's, so they neither
                    // pull the body down to it nor catch a body falling onto
                    // it. They still stand it out of ground it has sunk into.
                    let b = &self.bodies[bi];
                    foot.filter(|&(t, _, _)| (b.ground_snap && !b.skip_snap) || t < b.radius)
                };
                let cos_walk = self.bodies[bi]
                    .slope_limit
                    .clamp(0.0, std::f32::consts::FRAC_PI_2)
                    .cos();
                for &ci in &cand {
                    let ci = ci as usize;
                    if (row >> self.colliders[ci].layer) & 1 == 0 {
                        continue;
                    }
                    // Sensors never block — overlap is detected separately
                    // (touch events), the body passes straight through.
                    if self.colliders[ci].sensor {
                        continue;
                    }
                    // Every contact sample lies on the capsule's axis (or is a
                    // sphere's centre), and a push needs one within `radius`
                    // of the surface. A collider whose box is farther than that
                    // from the axis' box has no contact to give, so the dozen
                    // distance queries `contact_samples` would spend on it are
                    // skipped. Checked against where the body is NOW: an earlier
                    // collider in this pass may already have pushed it.
                    //
                    // Then one query at the middle of that box: a distance
                    // changes by at most how far you move, so a surface farther
                    // than `radius` plus the box's half-diagonal from its middle
                    // is out of reach of every sample, however the capsule
                    // search below would have placed them. A body inside a big
                    // building's box but nowhere near its walls stops paying
                    // for that building here. Only for a shape with a box: its
                    // distance is the true one, which is what makes the
                    // argument hold.
                    if prefilter_on() {
                        let (centres, n_c, radius) = self.bodies[bi].sample_centers();
                        let (lo, hi) = centres_box(&centres[..n_c]);
                        let c = &self.colliders[ci];
                        if !c.may_reach(lo, hi, radius) {
                            continue;
                        }
                        if c.aabb().is_some() {
                            let mid = (lo + hi) * 0.5;
                            let half = (hi - lo).length() * 0.5;
                            if c.distance(mid) - half > radius * 1.001 + 1e-3 {
                                continue;
                            }
                        }
                    }
                    let (centers, n_c, radius) = self.contact_samples(bi, ci);
                    // Where the body was when its samples were taken: each
                    // push moves the body and every sample with it, so a
                    // sample is tested where it is now. Tested where it was,
                    // a box sunk evenly into the floor pushed itself out once
                    // per bottom sample and hopped clear of the ground, which
                    // a script driving it down at a steady speed saw as never
                    // being grounded.
                    let sampled_at = self.bodies[bi].pos;
                    for (si, &c0) in centers[..n_c].iter().enumerate() {
                        let c = c0 + (self.bodies[bi].pos - sampled_at);
                        let pen = radius - self.colliders[ci].distance_within(c, radius);
                        // `!(pen > 0.0)` also rejects NaN/Inf (a degenerate collider),
                        // so a bad distance can never push the body to a non-finite pos.
                        #[allow(clippy::neg_cmp_op_on_partial_ord)]
                        if !(pen > 0.0) {
                            continue;
                        }
                        let n = self.colliders[ci].normal(c);
                        if let Some(up) = self.colliders[ci].one_way
                            && !self.one_way_holds(bi, ci, c, n, up)
                        {
                            continue;
                        }
                        // The bottom sphere's contact with walkable ground
                        // belongs to the feet (above). A wall, a cliff face,
                        // a slope past the limit — anything the body cannot
                        // stand on — still pushes the sphere exactly as it
                        // always has.
                        if si == 0 && foot.is_some() && n.dot(self.bodies[bi].up) > cos_walk {
                            continue;
                        }
                        self.bodies[bi].pos += n * pen; // push out to the surface
                        let vn = self.bodies[bi].vel.dot(n);
                        if vn < 0.0 {
                            // Reflect the normal part by restitution and bank
                            // the load; the tangential part is left alone here
                            // and answered once, after every contact is in.
                            let rest = self.bodies[bi].restitution;
                            let vt = self.bodies[bi].vel - n * vn;
                            self.bodies[bi].vel = vt - n * vn * rest;
                            impact_dv += -vn * (1.0 + rest);
                            grip_now = grip_now.min(self.grip_of(ci, c - n * radius, n));
                        }
                        self.note_body_contact(bi, n);
                        self.contacts.push(Contact {
                            body: bi,
                            collider: ci,
                            point: c - n * radius,
                            normal: n,
                        });
                    }
                }
                // Feet, resolved: stand the centre line on the ground the
                // probe found. Up out of it always; down onto it only when the
                // body was standing last step and is not leaving that floor —
                // moving away from it along its normal, which is what a jump
                // is. Not "moving up": a character walking up a slope has an
                // upward velocity by construction (its controller aims it
                // along the ground), and gating on that switched the feet off
                // at every uphill crest, where they matter most. Measured on a
                // real hill: with the up-gate the hops stayed; with this one
                // the body is followed down onto the far side instead.
                if let Some((t, n, ci)) = foot {
                    let (up, radius) = (self.bodies[bi].up, self.bodies[bi].radius);
                    let pen = radius - t;
                    let vel = self.bodies[bi].vel;
                    // A jump is both: away from the floor it stood on, along
                    // that floor's normal, and upward. Either alone is
                    // ordinary walking — up a slope the velocity rises but
                    // stays in the floor; coasting over a crest it is level
                    // but leaves the new, steeper floor beneath.
                    let floor = prev_ground.unwrap_or(up);
                    let leaving = vel.dot(floor) > 0.1 && vel.dot(up) > 0.1;
                    // The pull down is the body's to switch off, for good
                    // (`ground_snap`) or for this tick (`skip_snap`): a
                    // controller smoothing its own descent, or one that wants
                    // the body to leave the ground on its own. The push up out
                    // of the ground stays, or the body would sink.
                    let b = &self.bodies[bi];
                    let snap = was_grounded && !leaving && b.ground_snap && !b.skip_snap;
                    if pen > 0.0 || snap {
                        self.bodies[bi].pos += up * pen;
                        feet_moved += pen;
                        if feet_floor.is_none_or(|f| n.dot(up) < f.dot(up)) {
                            feet_floor = Some(n);
                        }
                    }
                    let vn = vel.dot(n);
                    if let Some(ci) = ci {
                        let under = self.bodies[bi].pos - up * radius;
                        grip_now = grip_now.min(self.grip_of(ci, under, n));
                    }
                    if vn < 0.0 {
                        let rest = self.bodies[bi].restitution;
                        let vt = vel - n * vn;
                        self.bodies[bi].vel = vt - n * vn * rest;
                        impact_dv += -vn * (1.0 + rest);
                    } else if snap {
                        // Kept on the ground, so it moves along the ground:
                        // the component away from the new floor goes, or a
                        // body carried up a ramp would leave the top of it at
                        // the ramp's angle and land some way off.
                        self.bodies[bi].vel = vel - n * vn;
                    }
                    self.note_body_contact(bi, n);
                    if let Some(ci) = ci {
                        let BodyShape::Capsule { half_height } = self.bodies[bi].shape else {
                            unreachable!("the foot probe only answers for a capsule")
                        };
                        self.contacts.push(Contact {
                            body: bi,
                            collider: ci,
                            point: self.bodies[bi].pos - up * (half_height + radius),
                            normal: n,
                        });
                    }
                }
                // Hand the buffer back so the next pass (and the next body)
                // reuses its allocation.
                self.cand = cand;
                // …and against the kinematic bodies' hulls — moving platforms
                // and elevators push dynamic bodies exactly like static
                // geometry would (only kinematic bodies live in `kin_hulls`,
                // and kinematic bodies skip the step, so nothing self-hits).
                for hi in 0..self.kin_hulls.len() {
                    let hull = self.kin_hulls[hi];
                    if (row >> hull.layer) & 1 == 0 || self.hull_ignored(bi, &hull) {
                        continue;
                    }
                    let (centers, n_c, radius) = self.samples_against(bi, |p| hull.distance(p));
                    for &c in &centers[..n_c] {
                        let pen = radius - hull.distance(c);
                        #[allow(clippy::neg_cmp_op_on_partial_ord)]
                        if !(pen > 0.0) {
                            continue;
                        }
                        let n = hull.normal(c);
                        self.bodies[bi].pos += n * pen;
                        let vn = self.bodies[bi].vel.dot(n);
                        if vn < 0.0 {
                            let rest = self.bodies[bi].restitution;
                            let vt = self.bodies[bi].vel - n * vn;
                            self.bodies[bi].vel = vt - n * vn * rest;
                            impact_dv += -vn * (1.0 + rest);
                            grip_now = grip_now.min(self.surface_of(Some(hull.eid)));
                        }
                        // A moving platform is ground exactly like static
                        // geometry is, so it goes through the same classifier —
                        // the body's slope limit, its floor and wall normals,
                        // and therefore its friction.
                        self.note_body_contact(bi, n);
                        self.kin_contacts.push((bi, hull.eid, c - n * radius, n));
                    }
                }
            }

            if feet_moved != 0.0 {
                self.note_feet(bi, feet_moved, was_grounded, feet_floor, prev_ground);
            }

            // Resting on the ground without pressing into it — the speed a
            // script owns is level, or this tick it had nothing left to push
            // with — is still standing on it. Without this, a body whose
            // gravity a script applies once a frame was grounded on every
            // other tick.
            if !self.bodies[bi].grounded && !self.bodies[bi].sensor {
                self.touch_ground(bi, row);
            }

            // What the contacts took out, as momentum: next step's tyre grip
            // for a wheel joint's wheel (see `tyre_grip`).
            self.bodies[bi].pressed = impact_dv * self.bodies[bi].mass.max(1e-4);
            self.bodies[bi].surface_grip = grip_now;

            // ---- friction, part two: what the contacts just absorbed --------
            //
            // Spent once, on the surface actually underfoot, however many
            // colliders the body turned out to be touching. This is the part
            // that makes a fast landing skid and a gentle one stick, and the
            // reason a wall does not slow a body sliding down it: a wall you are
            // not pushing into absorbs nothing, so there is nothing to spend.
            let surface = self.bodies[bi].ground_normal.or(self.bodies[bi].contact);
            if let Some(n) = surface {
                // Minus the weight, which part one already spent: a body resting
                // on a slope pushes into it by `g·n · dt` every step and the
                // contact dutifully cancels that, so counting it here too would
                // charge the same load twice and make every surface exactly
                // twice as grippy as its number says.
                let already = (-g.dot(n)).max(0.0) * dt;
                self.rub(bi, impact_dv - already, n);
            }

            // Constraints: freeze the chosen world translation axes.
            for i in 0..3 {
                if self.bodies[bi].lock_pos[i] {
                    let home = axis(self.bodies[bi].home, i);
                    set_axis(&mut self.bodies[bi].pos, i, home);
                    set_axis(&mut self.bodies[bi].vel, i, 0.0);
                }
            }

            // Sleeping, part two: settle detection. Grounded
            // and below `SLEEP_LINEAR_SPEED`, consecutively, for
            // `SLEEP_SETTLE_TIME` — a pure function of this body's own state
            // this step, nothing else's, so a resimulation that replays only
            // this body reaches the identical decision on the identical tick.
            if self.bodies[bi].grounded
                && self.bodies[bi].vel.length_squared()
                    < SLEEP_LINEAR_SPEED * SLEEP_LINEAR_SPEED
            {
                self.bodies[bi].sleep_time += dt;
                self.bodies[bi].wake = self.bodies[bi].wake.counting();
                if self.bodies[bi].sleep_time >= SLEEP_SETTLE_TIME {
                    self.bodies[bi].asleep = true;
                    self.bodies[bi].wake = crate::body::WakeReason::Settling;
                    // Stop exactly here rather than let a whisper of
                    // sub-threshold creep survive into a woken body's first
                    // moment awake.
                    self.bodies[bi].vel = Vec3::ZERO;
                    // Cache what it is resting on now, while a real query is
                    // still cheap to justify (this tick already paid for the
                    // full step) — every subsequent asleep tick re-pushes
                    // this instead of asking the broadphase again.
                    self.resting[bi] = self.find_resting_contacts(bi);
                }
            } else {
                let b = &mut self.bodies[bi];
                b.wake = b.wake.or_own(b.grounded, b.sleep_time > 0.0);
                b.sleep_time = 0.0;
            }
        }
    }

    /// Ground within a skin under body `bi` that it is not pressing into:
    /// a walkable surface (by its slope limit) a bottom sample sits on, or a
    /// one-way top it is standing on (not rising through it, not dropping).
    /// Counts as a contact for `grounded` and `ground_normal`, and pushes
    /// nothing.
    fn touch_ground(&mut self, bi: usize, row: u32) {
        const SKIN: f32 = 0.02;
        let g = self.gravity.accel_at(self.bodies[bi].pos, &self.colliders);
        let Some(up) = (-g).try_normalize() else { return };
        if self.bodies[bi].vel.dot(up) > 0.05 {
            return; // leaving the ground, not standing on it
        }
        let cos_walk = self.bodies[bi].slope_limit.clamp(0.0, std::f32::consts::FRAC_PI_2).cos();
        let (centres, n_c, radius) = self.bodies[bi].sample_centers();
        let pos = self.bodies[bi].pos;
        let reach = centres[..n_c].iter().map(|c| c.distance(pos)).fold(0.0f32, f32::max);
        let mut cand = std::mem::take(&mut self.cand);
        cand.clear();
        self.collider_index.sphere(pos, reach + radius + SKIN, &mut cand);
        let mut found = None;
        'colliders: for &ci in &cand {
            let ci = ci as usize;
            let c = &self.colliders[ci];
            if (row >> c.layer) & 1 == 0 || c.sensor {
                continue;
            }
            for &p in &centres[..n_c] {
                let d = c.distance(p) - radius;
                if !(-SKIN..SKIN).contains(&d) {
                    continue;
                }
                let n = c.normal(p);
                if n.dot(up) <= cos_walk {
                    continue;
                }
                if c.one_way.is_some()
                    && (self.bodies[bi].drop_through > 0.0 || !self.clear_of_one_way(bi, ci))
                {
                    continue;
                }
                found = Some(n);
                break 'colliders;
            }
        }
        self.cand = cand;
        if let Some(n) = found {
            self.note_body_contact(bi, n);
        }
    }

    /// Does a kinematic hull (a moving platform, a grabbed prop, a player
    /// capsule) touch body `bi` right now? Read-only — no push, no state
    /// change — for [`Self::step_body`]'s sleeping branch to decide whether
    /// to wake it. Same distance test the real kinematic pass below uses,
    /// against the same `kin_hulls`, so "would the ordinary step have found
    /// a contact" and "does this say so" cannot disagree.
    fn touches_a_kinematic_hull(&self, bi: usize) -> bool {
        let row = self.matrix[self.bodies[bi].layer as usize];
        let (centers, n_c, radius) = self.bodies[bi].sample_centers();
        self.kin_hulls.iter().any(|hull| {
            (row >> hull.layer) & 1 != 0
                && !self.hull_ignored(bi, hull)
                && centers[..n_c].iter().any(|&c| hull.distance(c) < radius)
        })
    }

    /// Whether body `bi` and a kinematic body's hull were told to pass
    /// through each other with `ignore_pair`. Kinematic bodies are no pair in
    /// the pair pass: they push dynamic ones from here, as moving geometry,
    /// so the pair they make has to be asked about here too.
    fn hull_ignored(&self, bi: usize, hull: &BodyHull) -> bool {
        !self.ignored_pairs.is_empty() && self.pair_ignored(self.bodies[bi].owner, hull.owner)
    }

    /// What [`Self::step_body`]'s sleeping branch calls instead of the
    /// depenetration passes: no position push, no velocity reflection, no
    /// friction, since a body that is asleep has nothing to correct.
    /// `note_body_contact` does the same grounded/wall classification the
    /// ordinary path does, so a sleeping body's `grounded`, `ground_normal`,
    /// `wall_normal` and `PhysicsWorld::contacts` read as they did the moment
    /// before it fell asleep, every step, until something wakes it.
    ///
    /// No query: it replays `Body::resting`, cached the moment the body fell
    /// asleep or last refreshed by `Self::set_colliders`, so the broadphase is
    /// paid once per nap rather than every asleep tick.
    fn report_resting_contacts(&mut self, bi: usize) {
        self.bodies[bi].contact = None;
        self.bodies[bi].ground_normal = None;
        self.bodies[bi].wall_normal = None;
        self.bodies[bi].grounded = false;
        for i in 0..self.resting[bi].len() {
            let (ci, point, n) = self.resting[bi][i];
            // The cache only claims to be valid against the collider set it
            // was taken from; `set_colliders` is what keeps it that way for
            // a body that stays asleep across a replacement. A stale index
            // is simply dropped here rather than trusted.
            if ci >= self.colliders.len() {
                continue;
            }
            self.note_body_contact(bi, n);
            self.contacts.push(Contact { body: bi, collider: ci, point, normal: n });
        }
    }

    /// The query-based version: what a sleeping body is actually resting on
    /// right now, freshly asked of the broadphase. Read-only. Used exactly
    /// twice — caching `Body::resting` the moment a body falls asleep (this
    /// tick already paid for the real step, so one more query is free by
    /// comparison), and refreshing it in `Self::set_colliders` for a body
    /// that stays asleep across a collider-set replacement, which is the
    /// only way the cache can go stale. Never called once per asleep tick —
    /// that cost is exactly what `Self::report_resting_contacts` exists to
    /// avoid.
    fn find_resting_contacts(&self, bi: usize) -> Vec<(usize, Vec3, Vec3)> {
        let row = self.matrix[self.bodies[bi].layer as usize];
        let (centers, n_c, radius) = self.bodies[bi].sample_centers();
        let pos = self.bodies[bi].pos;
        let reach = centers[..n_c].iter().map(|c| c.distance(pos)).fold(0.0f32, f32::max);
        let mut cand = Vec::new();
        self.collider_index.sphere(pos, reach + radius + 0.01, &mut cand);
        let mut out = Vec::new();
        for &ci in &cand {
            let ci = ci as usize;
            if (row >> self.colliders[ci].layer) & 1 == 0 || self.colliders[ci].sensor {
                continue;
            }
            for &c in &centers[..n_c] {
                // A small tolerance, not the strict `pen > 0.0` the real
                // depenetration pass uses: this runs right after that pass
                // already resolved the body to the surface (pen ≈ 0 by
                // construction), so a hair of floating-point slack on the
                // "clear" side of zero must still read as resting, or a body
                // that settled exactly onto a surface finds nothing here and
                // wakes up floorless the instant `report_resting_contacts`
                // asks. Bounded a hair past that slack: beyond it nothing is
                // resting, however far the nearest face is.
                let pen = radius - self.colliders[ci].distance_within(c, radius + 0.011);
                #[allow(clippy::neg_cmp_op_on_partial_ord)]
                if !(pen > -0.01) {
                    continue;
                }
                let n = self.colliders[ci].normal(c);
                out.push((ci, c - n * radius, n));
            }
        }
        out
    }
}

#[cfg(test)]
thread_local! {
    /// Off turns the per-body collider prefilters in `step_body` off, so a test
    /// can prove they change nothing.
    static PREFILTER: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

#[inline]
/// A step's length the step can work from: clamped to a tenth of a second
/// (a huge stalled frame), and none at all for one that is not a number.
fn sane_dt(dt: f32) -> f32 {
    if dt.is_finite() { dt.clamp(0.0, 0.1) } else { 0.0 }
}

fn prefilter_on() -> bool {
    #[cfg(test)]
    {
        PREFILTER.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        true
    }
}

/// The box around a body's sample centres.
fn centres_box(centres: &[Vec3]) -> (Vec3, Vec3) {
    centres.iter().fold(
        (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
        |(lo, hi), c| (lo.min(*c), hi.max(*c)),
    )
}

#[cfg(test)]
mod step_body_tests {
    use super::*;
    use crate::gravity::GravityField;
    use crate::shapes::Plane;

    #[test]
    fn single_body_step_matches_full_step() {
        // The prediction-replay contract: stepping body 0 alone must land it
        // bit-identically to where a full-world step puts it (no body-vs-body
        // coupling exists to break this).
        let build = || {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            w.add_collider(Box::new(Plane::ground(0.0)));
            w.add_body(Body::sphere(Vec3::new(0.0, 3.0, 0.0), 0.5));
            w.add_body(Body::sphere(Vec3::new(5.0, 3.0, 0.0), 0.5));
            w
        };
        let (mut full, mut solo) = (build(), build());
        for _ in 0..240 {
            full.step(1.0 / 120.0);
            solo.step_body(0, 1.0 / 120.0); // only body 0 advances
        }
        assert_eq!(full.bodies[0].pos, solo.bodies[0].pos, "solo step must be exact");
        assert_eq!(full.bodies[0].vel, solo.bodies[0].vel);
        assert_eq!(full.bodies[0].grounded, solo.bodies[0].grounded);
        // ...and body 1 was genuinely untouched in the solo world.
        assert_eq!(solo.bodies[1].pos, Vec3::new(5.0, 3.0, 0.0));
    }

    /// A body that falls asleep during a full `step()` run falls asleep on the
    /// exact same tick when replayed solo through `step_body`, the path a
    /// rollback resimulation uses: the contract
    /// `single_body_step_matches_full_step` pins for position, velocity and
    /// grounded, for sleep state too. Otherwise two rollback peers could
    /// integrate a different number of ticks over something standing still
    /// and desync without an error on either side.
    #[test]
    fn falling_asleep_replays_bit_identically_solo() {
        let build = || {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            w.add_collider(Box::new(Plane::ground(0.0)));
            // Resting on the floor from tick 0 — no fall to wait out.
            w.add_body(Body::sphere(Vec3::new(0.0, 0.5, 0.0), 0.5));
            w
        };
        let (mut full, mut solo) = (build(), build());
        let dt = 1.0 / 120.0;
        let mut slept_full = None;
        let mut slept_solo = None;
        for tick in 0..300 {
            full.step(dt);
            solo.step_body(0, dt);
            if slept_full.is_none() && full.bodies[0].asleep {
                slept_full = Some(tick);
            }
            if slept_solo.is_none() && solo.bodies[0].asleep {
                slept_solo = Some(tick);
            }
            assert_eq!(
                full.bodies[0].sleep_time, solo.bodies[0].sleep_time,
                "sleep timer diverged at tick {tick}"
            );
            assert_eq!(full.bodies[0].pos, solo.bodies[0].pos, "position diverged at tick {tick}");
        }
        let (Some(sf), Some(ss)) = (slept_full, slept_solo) else {
            panic!("the body never fell asleep in {} ticks — fixture is wrong, not the property", 300);
        };
        assert_eq!(sf, ss, "the two paths must fall asleep on the exact same tick");
    }

    /// **Skipping far meshes changes nothing, and is where a mesh level's
    /// physics time went.** Fifty walking capsules on a subdivided floor among
    /// a hundred building meshes, the shape of a real level: every body
    /// overlaps several buildings' bounding spheres while touching none of
    /// their walls. Stepped twice, with the per-body prefilters and without:
    /// every position and velocity must match bit for bit on every tick, and
    /// the filtered run must be clearly cheaper, measured in the same run so
    /// machine speed cancels.
    #[test]
    fn the_collider_prefilter_is_exact_and_pays_for_itself() {
        let build = || {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            let (mut verts, mut idx) = (Vec::new(), Vec::<u32>::new());
            const HALF: i32 = 40;
            for xi in -HALF..HALF {
                for zi in -HALF..HALF {
                    let (x, z) = (xi as f32, zi as f32);
                    let base = verts.len() as u32;
                    verts.extend([
                        Vec3::new(x, 0.0, z),
                        Vec3::new(x + 1.0, 0.0, z),
                        Vec3::new(x + 1.0, 0.0, z + 1.0),
                        Vec3::new(x, 0.0, z + 1.0),
                    ]);
                    idx.extend([base, base + 2, base + 1, base, base + 3, base + 2]);
                }
            }
            w.add_collider(Box::new(crate::shapes::TriMeshCollider::new(&verts, &idx)));
            // A hundred closed box buildings, 3–8 m across and
            // up to 30 m tall, on a jittered grid.
            for i in 0..100 {
                let (gx, gz) = ((i % 10) as f32 * 8.0 - 38.0, (i / 10) as f32 * 8.0 - 38.0);
                let a = i as f32 * 0.618_034;
                let (sx, sz, sy) = (1.5 + a.fract() * 2.5, 1.5 + (a * 1.7).fract() * 2.5, 6.0 + (a * 2.3).fract() * 24.0);
                let c = Vec3::new(gx + (a * 3.1).fract() * 2.0, 0.0, gz + (a * 4.3).fract() * 2.0);
                let v: Vec<Vec3> = (0..8)
                    .map(|k| c + Vec3::new(if k & 1 == 0 { -sx } else { sx }, if k & 2 == 0 { 0.0 } else { sy }, if k & 4 == 0 { -sz } else { sz }))
                    .collect();
                let f: [u32; 36] = [
                    0, 1, 3, 0, 3, 2, 4, 6, 7, 4, 7, 5, 0, 4, 5, 0, 5, 1, 2, 3, 7, 2, 7, 6, 0, 2, 6, 0,
                    6, 4, 1, 5, 7, 1, 7, 3,
                ];
                w.add_collider(Box::new(crate::shapes::TriMeshCollider::new(&v, &f)));
            }
            for i in 0..50 {
                let a = i as f32 * 0.618_034;
                let pos = Vec3::new((a.fract() - 0.5) * 70.0 + 4.0, 1.0, ((a * 1.37).fract() - 0.5) * 70.0 + 4.0);
                let mut b = Body::capsule(pos, 0.4, 1.8);
                b.feet = true;
                w.add_body(b);
            }
            w
        };
        let run = |filtered: bool| {
            PREFILTER.with(|p| p.set(filtered));
            let mut w = build();
            let mut trace = Vec::new();
            let t0 = std::time::Instant::now();
            for tick in 0..240 {
                for (bi, b) in w.bodies.iter_mut().enumerate() {
                    // Everybody keeps walking, turning slowly, so nobody sleeps.
                    let ang = tick as f32 * 0.02 + bi as f32;
                    b.vel = Vec3::new(ang.cos() * 3.0, b.vel.y, ang.sin() * 3.0);
                }
                w.step(1.0 / 120.0);
                trace.extend(w.bodies.iter().map(|b| (b.pos.to_array().map(f32::to_bits), b.vel.to_array().map(f32::to_bits), b.grounded)));
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            PREFILTER.with(|p| p.set(true));
            (trace, ms)
        };
        let (plain, plain_ms) = run(false);
        let (fast, fast_ms) = run(true);
        assert!(plain.iter().filter(|t| t.2).count() > plain.len() / 2, "the bodies were not walking on the floor");
        assert!(plain == fast, "the prefilter changed where a body went");
        assert!(plain_ms > fast_ms * 1.5, "the prefilter saved too little: {plain_ms:.1} ms without, {fast_ms:.1} ms with");
    }

    /// A body standing on a mesh floor costs about what a body standing on a
    /// box floor costs.
    ///
    /// `TriMeshCollider::nearest_tri` searches a ±2-cell block, 125
    /// spatial-hash lookups, for every `distance()`, and a depenetration pass
    /// asks that of every candidate collider at every sample centre. A ratio
    /// against the same scene built out of a box, so the two sides move
    /// together on a slow machine: meshes are not in a different complexity
    /// class from boxes for the commonest thing a game does with them.
    ///
    /// Fails at 26.1× without the narrowings in `nearest_tri`; 4.4–4.7× with
    /// them, against the 8× bound here.
    #[test]
    fn resting_on_a_mesh_floor_is_not_far_dearer_than_resting_on_a_box() {
        const BODIES: usize = 20;
        const HALF: f32 = 20.0; // a 40×40 floor either way
        // Bodies in the same places over either floor, awake throughout: the
        // window is shorter than SLEEP_SETTLE_TIME, so nobody sleeps through
        // the measurement and the query cost is what is being timed.
        let place = |w: &mut PhysicsWorld| {
            for i in 0..BODIES {
                let a = i as f32 * 0.618_034;
                let x = (a.fract() - 0.5) * HALF;
                let z = ((a * 1.37).fract() - 0.5) * HALF;
                w.add_body(Body::sphere(Vec3::new(x, 0.5, z), 0.5));
            }
        };
        let mut boxed = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        boxed.add_collider(Box::new(crate::shapes::BoxShape::new(
            Vec3::new(0.0, -0.5, 0.0),
            Vec3::new(HALF, 0.5, HALF),
            Quat::IDENTITY,
        )));
        place(&mut boxed);

        // The same floor as a triangle mesh: 1 m tiles, two triangles each.
        let mut verts = Vec::new();
        let mut idx: Vec<u32> = Vec::new();
        let n = (HALF * 2.0) as i32;
        for xi in 0..n {
            for zi in 0..n {
                let (x, z) = (xi as f32 - HALF, zi as f32 - HALF);
                let base = verts.len() as u32;
                verts.push(Vec3::new(x, 0.0, z));
                verts.push(Vec3::new(x + 1.0, 0.0, z));
                verts.push(Vec3::new(x + 1.0, 0.0, z + 1.0));
                verts.push(Vec3::new(x, 0.0, z + 1.0));
                idx.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
            }
        }
        let mut meshed = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        meshed.add_collider(Box::new(crate::shapes::TriMeshCollider::new(&verts, &idx)));
        place(&mut meshed);

        let dt = 1.0 / 120.0;
        let time_n = |w: &mut PhysicsWorld, n: usize| {
            let t0 = std::time::Instant::now();
            for _ in 0..n {
                w.step(dt);
            }
            t0.elapsed().as_secs_f64()
        };
        // Warm both (the first step builds each index), then measure.
        let _ = (time_n(&mut boxed, 4), time_n(&mut meshed, 4));
        assert!(
            meshed.bodies.iter().all(|b| !b.asleep) && boxed.bodies.iter().all(|b| !b.asleep),
            "the fixture is wrong, not the property: a body slept through the window"
        );
        let (mut b_ms, mut m_ms) = (f64::MAX, f64::MAX);
        // Interleaved, keeping each side's fastest: interference on a shared
        // machine only ever adds time, and one interrupted sample in a sum
        // read 15x where the floor itself costs a few times a box.
        for _ in 0..8 {
            b_ms = b_ms.min(time_n(&mut boxed, 5));
            m_ms = m_ms.min(time_n(&mut meshed, 5));
        }
        let ratio = m_ms / b_ms.max(1e-12);
        assert!(
            ratio < 8.0,
            "a body on a mesh floor costs {ratio:.1}x one on a box floor \
             ({m_ms:.4}s vs {b_ms:.4}s) — nearest_tri is scanning cells it does not need"
        );
    }


    /// Criterion 4, as a `spawn_scaling.rs`-style ratio guard: a room of
    /// resting Dynamic props costs approximately what the same props cost
    /// once they have settled and gone to sleep — the property this whole
    /// card is about, measured rather than assumed. `SLEEP_SETTLE_TIME` at
    /// 120 Hz is 60 ticks, so ticks 0..59 are the "still deciding" window
    /// (every body pays the full step) and ticks well past it are the
    /// "asleep" steady state (skipped almost entirely).
    #[test]
    fn resting_bodies_cost_falls_once_they_settle() {
        const BODIES: usize = 200;
        const GRID: i32 = 20; // (2*20+1)^2 = 1681 static colliders — the count a shipped level had
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        for x in -GRID..=GRID {
            for z in -GRID..=GRID {
                w.add_collider(Box::new(crate::shapes::BoxShape::new(
                    Vec3::new(x as f32 * 1.0, 0.0, z as f32 * 1.0),
                    Vec3::new(0.5, 0.5, 0.5),
                    Quat::IDENTITY,
                )));
            }
        }
        for i in 0..BODIES {
            let a = i as f32 * 0.618_034; // spread them across the floor (golden-ratio scatter)
            let x = (a.fract() - 0.5) * (GRID as f32 * 1.6);
            let z = ((a * 1.37).fract() - 0.5) * (GRID as f32 * 1.6);
            // Resting exactly on a box top from tick 0 — settling starts
            // immediately, the same as furniture that was placed at rest.
            w.add_body(Body::sphere(Vec3::new(x, 1.0, z), 0.5));
        }
        let dt = 1.0 / 120.0;
        let time_n = |w: &mut PhysicsWorld, n: usize| {
            let t0 = std::time::Instant::now();
            for _ in 0..n {
                w.step(dt);
            }
            t0.elapsed()
        };
        // Ticks 0..59: still inside SLEEP_SETTLE_TIME (0.5s @ 120Hz), every
        // body pays the full step.
        let settling = time_n(&mut w, 59);
        // A few more ticks to cross the threshold.
        let _ = time_n(&mut w, 5);
        assert!(
            w.bodies.iter().all(|b| b.asleep),
            "the fixture is wrong, not the property: not every resting body is asleep yet"
        );
        // Steady state: everyone asleep, nothing moving.
        let asleep = time_n(&mut w, 64);
        let ratio = settling.as_secs_f64() / asleep.as_secs_f64().max(1e-12);
        // Measured on this machine: ~0.9x before the fix (bodies never
        // sleep, so "settling" and "asleep" cost the same, within noise) —
        // ~4-9x after, release or debug. The bound is set well under either
        // measured "after" figure and far above the "before" one, so it
        // stays a real guard rather than a coin flip on a shared runner.
        assert!(
            ratio > 4.0,
            "{BODIES} resting bodies over {} static colliders: settling window {settling:?}, \
             asleep steady state {asleep:?} — only {ratio:.1}x apart. Sleeping should make the \
             asleep window cost close to nothing by comparison.",
            (2 * GRID + 1) * (2 * GRID + 1)
        );
    }

    /// Criterion 2: a moving kinematic hull (a walked-into player, a pushed
    /// platform) wakes a sleeping body — the one physical way in this engine
    /// a "moving body" can actually touch a Dynamic one at all (there is no
    /// body-vs-body pass; see this file's `step_body` doc comment).
    #[test]
    fn a_moving_kinematic_hull_wakes_a_sleeping_body() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(Plane::ground(0.0)));
        let bi = w.add_body(Body::sphere(Vec3::new(0.0, 0.5, 0.0), 0.5));
        let dt = 1.0 / 120.0;
        for _ in 0..90 {
            w.step(dt);
        }
        assert!(w.bodies[bi].asleep, "fixture: the body should have settled by now");

        // A kinematic hull sweeps in from the side, on a collision course.
        w.kin_hulls.push(BodyHull {
            eid: 999,
            owner: 999,
            pos: Vec3::new(-0.3, 0.5, 0.0),
            radius: 0.5,
            shape: BodyShape::Sphere,
            up: Vec3::Y,
            layer: 0,
            orient: Quat::IDENTITY,
        });
        w.step(dt);
        assert!(!w.bodies[bi].asleep, "a touching kinematic hull must wake the sleeping body");
    }

    /// Criterion 2: a Lua-style velocity write must actually take effect
    /// next step, not be silently discarded because the body was still
    /// marked asleep.
    #[test]
    fn a_velocity_write_wakes_a_sleeping_body() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(Plane::ground(0.0)));
        let bi = w.add_body(Body::sphere(Vec3::new(0.0, 0.5, 0.0), 0.5));
        let dt = 1.0 / 120.0;
        for _ in 0..90 {
            w.step(dt);
        }
        assert!(w.bodies[bi].asleep, "fixture: the body should have settled by now");

        w.bodies[bi].vel = Vec3::new(3.0, 0.0, 0.0);
        w.bodies[bi].asleep = false; // what Sim::set_body_velocity now also does
        w.bodies[bi].sleep_time = 0.0;
        let before = w.bodies[bi].pos;
        w.step(dt);
        assert_ne!(w.bodies[bi].pos, before, "a woken body with a real velocity must actually move");
    }

    /// **A script can put a moving body to sleep, and a velocity wakes it.**
    /// Asleep it stops where it is — no gravity, no creep — and still reports
    /// what it rests on; `set_asleep(false)` or a velocity write brings it back.
    #[test]
    fn a_body_put_to_sleep_stops_until_woken() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(Plane::ground(0.0)));
        let bi = w.add_body(Body::sphere(Vec3::new(0.0, 0.5, 0.0), 0.5));
        let dt = 1.0 / 120.0;
        w.bodies[bi].vel = Vec3::new(2.0, 0.0, 0.0);
        w.step(dt);
        assert!(!w.bodies[bi].asleep);
        w.set_asleep(bi, true);
        let at = w.bodies[bi].pos;
        for _ in 0..30 {
            w.step(dt);
        }
        assert!(w.bodies[bi].asleep, "it woke with nothing waking it");
        assert_eq!(w.bodies[bi].pos, at, "asleep, it moved");
        assert!(!w.contacts.is_empty(), "asleep, it stopped reporting the floor it rests on");
        w.set_asleep(bi, false);
        w.bodies[bi].vel = Vec3::new(2.0, 0.0, 0.0);
        w.step(dt);
        assert!(w.bodies[bi].pos.x > at.x, "woken, it did not move");
    }

    /// **A body gravity does not pull stays asleep in mid-air.** It cannot
    /// fall, so having nothing under it is no reason to wake it: a dozing
    /// flyer put to sleep stays out of the solver through every ground check.
    /// A body gravity does pull, slept in the same place, wakes and falls.
    #[test]
    fn a_floating_body_slept_in_mid_air_stays_asleep() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(Plane::ground(0.0)));
        let flyer = w.add_body(Body::sphere(Vec3::new(0.0, 5.0, 0.0), 0.5));
        w.bodies[flyer].use_gravity = false;
        let rock = w.add_body(Body::sphere(Vec3::new(3.0, 5.0, 0.0), 0.5));
        let dt = 1.0 / 120.0;
        w.step(dt);
        w.set_asleep(flyer, true);
        w.set_asleep(rock, true);
        let at = w.bodies[flyer].pos;
        for _ in 0..(3.0 * SLEEP_REVALIDATE_INTERVAL / dt) as usize {
            w.step(dt);
        }
        assert!(w.bodies[flyer].asleep, "a floating body woke with nothing under it: {:?}", w.bodies[flyer].wake);
        assert_eq!(w.bodies[flyer].pos, at, "asleep, the flyer moved");
        assert!(w.bodies[rock].pos.y < 1.0, "a falling body slept in mid-air must wake and fall to the floor: at {:?}", w.bodies[rock].pos);
    }

    /// Criterion 2: a chunk's colliders unloading out from under a sleeping
    /// body must not leave it floating in stale-rest state.
    #[test]
    fn losing_its_ground_wakes_a_sleeping_body() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(Plane::ground(0.0)));
        let bi = w.add_body(Body::sphere(Vec3::new(0.0, 0.5, 0.0), 0.5));
        let dt = 1.0 / 120.0;
        for _ in 0..90 {
            w.step(dt);
        }
        assert!(w.bodies[bi].asleep, "fixture: the body should have settled by now");

        // The chunk holding the floor unloads.
        w.set_colliders(Vec::new());
        assert!(!w.bodies[bi].asleep, "losing its ground must wake the body, not leave it floating");
    }
}

#[cfg(test)]
mod hull_tests {
    use super::*;

    fn capsule_at(eid: u32, x: f32) -> BodyHull {
        BodyHull {
            eid,
            owner: eid,
            pos: Vec3::new(x, 1.0, 0.0),
            radius: 0.4,
            shape: BodyShape::Capsule { half_height: 0.6 },
            up: Vec3::Y,
            layer: 0,
            orient: Quat::IDENTITY,
        }
    }

    #[test]
    fn ray_hits_the_nearest_hull_and_identifies_it() {
        let hulls = [capsule_at(7, 5.0), capsule_at(9, 10.0)];
        let (eid, hit) =
            raycast_hulls(&hulls, Vec3::new(0.0, 1.0, 0.0), Vec3::X, 50.0, &[], !0).expect("hit");
        assert_eq!(eid, 7, "the nearer capsule wins");
        assert!((hit.distance - 4.6).abs() < 0.05, "surface at x = 5 − 0.4, got {}", hit.distance);
        assert!(hit.normal[0] < -0.9, "normal faces the ray");
    }

    #[test]
    fn exclusion_skips_the_caster_own_body() {
        // The ray starts inside hull 7 (a swing from the character's center).
        let hulls = [capsule_at(7, 0.0), capsule_at(9, 10.0)];
        let (eid, _) = raycast_hulls(&hulls, Vec3::new(0.0, 1.0, 0.0), Vec3::X, 50.0, &[7], !0)
            .expect("must hit the other hull");
        assert_eq!(eid, 9);
        // Without exclusion it self-hits immediately.
        let (eid, hit) =
            raycast_hulls(&hulls, Vec3::new(0.0, 1.0, 0.0), Vec3::X, 50.0, &[], !0).unwrap();
        assert_eq!(eid, 7);
        assert_eq!(hit.distance, 0.0);
    }

    #[test]
    fn layer_mask_filters_hulls_like_exclusion() {
        // Hull 7 sits on layer 2; a mask without bit 2 rays straight through it.
        let mut near = capsule_at(7, 5.0);
        near.layer = 2;
        let hulls = [near, capsule_at(9, 10.0)];
        let (eid, _) =
            raycast_hulls(&hulls, Vec3::new(0.0, 1.0, 0.0), Vec3::X, 50.0, &[], !(1 << 2))
                .expect("must hit the layer-0 hull behind");
        assert_eq!(eid, 9);
        // With the bit set, the nearer hull wins again.
        let (eid, _) =
            raycast_hulls(&hulls, Vec3::new(0.0, 1.0, 0.0), Vec3::X, 50.0, &[], !0).unwrap();
        assert_eq!(eid, 7);
    }

    #[test]
    fn capsule_side_and_cap_distances() {
        let h = capsule_at(1, 0.0);
        // Side: radial distance minus radius.
        assert!((h.distance(Vec3::new(2.0, 1.0, 0.0)) - 1.6).abs() < 1e-5);
        // Above the top cap: center + half_height + radius = y 2.0.
        assert!(h.distance(Vec3::new(0.0, 2.0, 0.0)).abs() < 1e-5);
        // Inside is negative.
        assert!(h.distance(Vec3::new(0.0, 1.0, 0.0)) < 0.0);
    }

    #[test]
    fn ray_misses_within_range_returns_none() {
        let hulls = [capsule_at(1, 5.0)];
        assert!(raycast_hulls(&hulls, Vec3::ZERO, Vec3::Y, 100.0, &[], !0).is_none());
        assert!(raycast_hulls(&hulls, Vec3::new(0.0, 1.0, 0.0), Vec3::X, 2.0, &[], !0).is_none());
    }
}

#[cfg(test)]
mod shape_query_tests {
    use super::*;
    use crate::BodyShape;

    fn hull(eid: u32, at: Vec3, radius: f32) -> BodyHull {
        BodyHull { eid, owner: eid, pos: at, radius, shape: BodyShape::Sphere, up: Vec3::Y, layer: 0, orient: Quat::IDENTITY }
    }

    /// The question `raycast` could not answer: what is inside this volume. A
    /// fan of rays misses anything thinner than the fan and cannot report depth.
    #[test]
    fn overlap_sphere_finds_every_body_inside_it_and_nothing_outside() {
        let hulls = [
            hull(1, Vec3::new(0.0, 0.0, 0.0), 0.5), // dead centre
            hull(2, Vec3::new(1.8, 0.0, 0.0), 0.5), // just inside the rim
            hull(3, Vec3::new(6.0, 0.0, 0.0), 0.5), // well outside
        ];
        let hits = overlap_sphere_hulls(&hulls, Vec3::ZERO, 2.0, &[], !0);
        let mut ids: Vec<u32> = hits.iter().filter_map(|h| h.eid).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
        // Depth is reported, and the centred body is deeper than the rim one.
        let d1 = hits.iter().find(|h| h.eid == Some(1)).unwrap().distance;
        let d2 = hits.iter().find(|h| h.eid == Some(2)).unwrap().distance;
        assert!(d1 > d2, "the body at the centre overlaps more deeply ({d1} vs {d2})");
    }

    /// `exclude` and the layer mask mean exactly what they do for a ray, because
    /// a hitbox centred on you must not report you.
    #[test]
    fn overlap_honours_exclude_and_the_layer_mask() {
        let mut a = hull(1, Vec3::ZERO, 0.5);
        a.layer = 2;
        let b = hull(2, Vec3::new(0.5, 0.0, 0.0), 0.5); // layer 0
        let hulls = [a, b];
        assert_eq!(overlap_sphere_hulls(&hulls, Vec3::ZERO, 2.0, &[1], !0).len(), 1);
        // Only layer 2.
        let only2 = overlap_sphere_hulls(&hulls, Vec3::ZERO, 2.0, &[], 1 << 2);
        assert_eq!(only2.len(), 1);
        assert_eq!(only2[0].eid, Some(1));
    }

    /// **The lag-compensation property.** The design promised rewound overlaps
    /// and only `raycast` kept it. These take the hull set as an argument, so
    /// inside `net.rewind` — which hands over rewound hulls — an overlap sees
    /// the world as the attacker saw it. Same query, two worlds, two answers.
    #[test]
    fn an_overlap_sees_whatever_world_it_is_handed() {
        let live = [hull(7, Vec3::new(5.0, 0.0, 0.0), 0.5)]; // has since run away
        let rewound = [hull(7, Vec3::new(0.4, 0.0, 0.0), 0.5)]; // where it was
        let swing = Vec3::ZERO;
        assert!(
            overlap_sphere_hulls(&live, swing, 1.5, &[], !0).is_empty(),
            "against the live world the swing misses"
        );
        assert_eq!(
            overlap_sphere_hulls(&rewound, swing, 1.5, &[], !0)
                .first()
                .and_then(|h| h.eid),
            Some(7),
            "against the rewound world it connects — which is what the attacker saw"
        );
    }

    /// A swept sphere hits things a ray down the same line passes beside — the
    /// whole reason a thrown object is not a ray.
    #[test]
    fn a_swept_sphere_catches_what_a_ray_squeaks_past() {
        // Offset from the ray line by more than the body's radius…
        let hulls = [hull(1, Vec3::new(5.0, 0.9, 0.0), 0.5)];
        let (o, d) = (Vec3::ZERO, Vec3::X);
        assert!(
            raycast_hulls(&hulls, o, d, 20.0, &[], !0).is_none(),
            "a bare ray misses it"
        );
        let hit = spherecast(&[], &hulls, o, d, 0.6, 20.0, &[], !0, false)
            .expect("a sphere of radius 0.6 does not");
        assert_eq!(hit.eid, Some(1));
        assert!(hit.distance > 0.0 && hit.distance < 6.0, "and stops at it: {}", hit.distance);
    }

    /// A cast that starts pointing at nothing reports nothing, rather than
    /// marching to the horizon and inventing a hit.
    #[test]
    fn a_cast_into_empty_space_misses() {
        let hulls = [hull(1, Vec3::new(0.0, 0.0, 40.0), 0.5)];
        assert!(spherecast(&[], &hulls, Vec3::ZERO, Vec3::X, 0.5, 10.0, &[], !0, false).is_none());
        assert!(spherecast(&[], &[], Vec3::ZERO, Vec3::X, 0.5, 10.0, &[], !0, false).is_none());
    }

    /// A capsule sweep catches what its ends meet, not just its middle — the
    /// difference between "can I walk there" and "is my navel clear".
    #[test]
    fn a_capsule_sweep_catches_what_only_its_head_meets() {
        // A body at head height only; a sphere cast from the centre misses it.
        let hulls = [hull(1, Vec3::new(4.0, 1.6, 0.0), 0.5)];
        let (o, d) = (Vec3::ZERO, Vec3::X);
        assert!(spherecast(&[], &hulls, o, d, 0.4, 10.0, &[], !0, false).is_none());
        let hit = capsulecast(&[], &hulls, o, d, 0.4, 1.8, Vec3::Y, 10.0, &[], !0, false)
            .expect("the capsule's top cap reaches it");
        assert_eq!(hit.eid, Some(1));
    }

    /// The broadphase must not change the answer.
    ///
    /// This is the only property that makes an index safe to drop under a solver:
    /// a candidate list that misses a collider is a body falling through the
    /// floor, and the failure appears at whatever scene size first spreads the
    /// geometry out. So the same fall is simulated against two worlds — one whose
    /// colliders all report bounds, one where they are all unbounded (and are
    /// therefore always candidates, i.e. the old full scan) — and the resting
    /// position has to match exactly.
    #[test]
    fn the_broadphase_finds_exactly_what_the_full_scan_found() {
        /// A box that refuses to say how big it is, so the index has to offer it
        /// to every query — the old behaviour, reproduced on purpose.
        use crate::shapes::BoxShape;
        struct Unbounded(BoxShape);
        impl crate::shapes::CollisionShape for Unbounded {
            fn distance(&self, p: Vec3) -> f32 {
                self.0.distance(p)
            }
            fn normal(&self, p: Vec3) -> Vec3 {
                self.0.normal(p)
            }
            // bounds() left at the default None.
        }

        // A floor built from many tiles, so a body only ever touches a few — the
        // case where an index either narrows correctly or breaks.
        let tiles: Vec<(Vec3, Vec3)> = (-6..=6)
            .flat_map(|x| {
                (-6..=6).map(move |z| {
                    (Vec3::new(x as f32 * 4.0, 0.0, z as f32 * 4.0), Vec3::new(2.0, 0.5, 2.0))
                })
            })
            .collect();

        let run = |bounded: bool| -> (Vec3, usize) {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            for (c, half) in &tiles {
                let b = BoxShape::new(*c, *half, Quat::IDENTITY);
                if bounded {
                    w.add_collider(Box::new(b));
                } else {
                    w.add_collider(Box::new(Unbounded(b)));
                }
            }
            let bi = w.add_body(Body::sphere(Vec3::new(3.0, 6.0, -5.0), 0.5));
            for _ in 0..240 {
                w.step(1.0 / 60.0);
            }
            (w.bodies[bi].pos, w.contacts.len())
        };

        let (with_index, n_index) = run(true);
        let (full_scan, n_scan) = run(false);
        assert_eq!(
            with_index, full_scan,
            "the indexed run rested at {with_index:?} and the full scan at {full_scan:?} — a broadphase that changes the simulation is not a broadphase"
        );
        assert_eq!(n_index, n_scan, "…and it found the same number of contacts");
        assert!(with_index.y > 0.0, "the body should be resting ON the floor, not through it");
    }

    /// A body stepped one at a time (the rollback driver's path) must land in the
    /// same place as one stepped by the whole world.
    ///
    /// `step_body` bypasses `step`, so it also bypasses the index rebuild that
    /// lives there. If it used a stale or empty index the body would fall through
    /// — and the rollback acceptance test is that live and replayed ticks agree
    /// bit for bit.
    #[test]
    fn a_body_stepped_on_its_own_gets_the_same_broadphase() {
        use crate::shapes::BoxShape;
        let build = || {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            for x in -4..=4 {
                w.add_collider(Box::new(BoxShape::new(
                    Vec3::new(x as f32 * 3.0, 0.0, 0.0),
                    Vec3::new(1.5, 0.5, 8.0),
                    Quat::IDENTITY,
                )));
            }
            let bi = w.add_body(Body::sphere(Vec3::new(0.0, 5.0, 0.0), 0.5));
            (w, bi)
        };
        let (mut whole, bi) = build();
        for _ in 0..180 {
            whole.step(1.0 / 60.0);
        }
        let (mut one, bj) = build();
        for _ in 0..180 {
            one.step_body(bj, 1.0 / 60.0);
        }
        assert_eq!(
            whole.bodies[bi].pos, one.bodies[bj].pos,
            "stepping a body directly must not lose the broadphase"
        );
        assert!(whole.bodies[bi].pos.y > 0.0, "and it must still land on the floor");
    }
}

#[cfg(test)]
mod ray_identity_tests {
    use super::*;
    use crate::shapes::{BoxShape, TriMeshCollider};

    fn tagged(shape: Box<dyn crate::shapes::CollisionShape>, eid: u32) -> AnchoredCollider {
        let mut c = AnchoredCollider::world(shape);
        c.eid = Some(eid);
        c
    }

    /// A ray that hits the level says which node it hit.
    ///
    /// The march picks a collider and asks it for a normal; the collider it
    /// picked is the answer, and `raycast` must give it the way `spherecast`
    /// does, since both are documented as returning the same fields. It is one line
    /// before the hit was built.
    #[test]
    fn a_ray_reports_the_node_whose_geometry_it_hit() {
        let cols = vec![tagged(
            Box::new(BoxShape::new(Vec3::ZERO, Vec3::new(4.0, 0.5, 4.0), Quat::IDENTITY)),
            42,
        )];
        let h = raycast_colliders(&cols, Vec3::new(0.0, 5.0, 0.0), -Vec3::Y, 20.0, !0)
            .expect("the ray hits the box");
        assert_eq!(h.eid, Some(42), "the ray hit a node and would not say which");
    }

    /// A ground ray told to pass a collider by goes through it to what is
    /// below, whether that is answered exactly (a box) or marched (terrain);
    /// told to keep everything, it stops where the plain ground ray does.
    #[test]
    fn a_ground_ray_passes_through_the_colliders_it_is_told_to() {
        let t = floptle_field::Terrain::flat([24, 12, 24], [0.0, 0.0, 0.0], [12.0, 6.0, 12.0], 0.0, [0.5; 3]);
        let terrain = tagged(Box::new(crate::ChunkTerrain::new(floptle_field::ChunkField::from_dense(&t.baked, 0.5))), 1);
        assert!(terrain.is_terrain(), "a terrain field is terrain");
        let roof = tagged(Box::new(BoxShape::new(Vec3::new(0.0, 3.0, 0.0), Vec3::new(2.0, 0.5, 2.0), Quat::IDENTITY)), 2);
        assert!(!roof.is_terrain(), "a box is not terrain");
        let cols = vec![terrain, roof];
        let (o, d) = (Vec3::new(0.3, 5.0, 0.2), -Vec3::Y);
        let plain = raycast_ground_colliders(&cols, o, d, 20.0).expect("the ray lands");
        let all = raycast_ground_colliders_where(&cols, o, d, 20.0, &|_| true).expect("the ray lands");
        assert_eq!((plain.eid, plain.distance), (all.eid, all.distance), "keeping everything changed the answer");
        assert_eq!(plain.eid, Some(2), "the roof is the first thing under the ray");
        let ground = raycast_ground_colliders_where(&cols, o, d, 20.0, &|c| c.is_terrain()).expect("the terrain is below");
        assert_eq!(ground.eid, Some(1), "the ray stopped at a collider it was told to pass");
        assert!((ground.distance - 5.0).abs() < 0.1, "landed {} below, not on the ground 5 below", ground.distance);
        assert!(raycast_ground_colliders_where(&cols, o, d, 20.0, &|_| false).is_none(), "passing everything still hit");
    }

    /// An anonymous collider — a test fixture, anything registered without a
    /// node — answers `None` rather than an entity index that means nothing.
    #[test]
    fn an_anonymous_collider_reports_no_node() {
        let cols = vec![AnchoredCollider::world(Box::new(BoxShape::new(
            Vec3::ZERO,
            Vec3::new(4.0, 0.5, 4.0),
            Quat::IDENTITY,
        )))];
        let h = raycast_colliders(&cols, Vec3::new(0.0, 5.0, 0.0), -Vec3::Y, 20.0, !0)
            .expect("the ray still hits it");
        assert_eq!(h.eid, None);
    }

    /// A ray hits a labelled map mesh, names the node, and the collider it
    /// named can then be asked what the surface at that point is made of.
    ///
    /// The lookup is not part of the hit — it costs a
    /// closest-point search of its own, and a line-of-sight ray that never asks
    /// must not pay for it.
    #[test]
    fn the_node_a_ray_names_can_be_asked_what_its_surface_is() {
        // Two floor quads meeting at x = 0, different materials.
        let verts = [
            Vec3::new(-4.0, 0.0, -4.0),
            Vec3::new(0.0, 0.0, -4.0),
            Vec3::new(0.0, 0.0, 4.0),
            Vec3::new(-4.0, 0.0, 4.0),
            Vec3::new(4.0, 0.0, -4.0),
            Vec3::new(4.0, 0.0, 4.0),
        ];
        let indices = [0, 1, 2, 0, 2, 3, 1, 4, 5, 1, 5, 2];
        let cols = vec![tagged(
            Box::new(TriMeshCollider::labelled(
                &verts,
                &indices,
                &[0, 0, 1, 1],
                vec!["Grass".into(), "Boards".into()],
            )),
            7,
        )];
        for (x, want) in [(-2.0f32, "Grass"), (2.0, "Boards")] {
            let h = raycast_colliders(&cols, Vec3::new(x, 5.0, 0.0), -Vec3::Y, 20.0, !0)
                .expect("the ray hits the floor");
            assert_eq!(h.eid, Some(7));
            let c = cols.iter().find(|c| c.eid == h.eid).expect("the node it named");
            assert_eq!(
                c.face_label(Vec3::from(h.point)),
                Some(want),
                "standing at x={x} the floor is {want}"
            );
        }
    }
}

#[cfg(test)]
mod reindex_tests {
    use super::*;

    /// The broadphase is rebuilt when its input changes, and only then. The
    /// driver hands the same collider list back every frame, and on a level
    /// of two hundred meshes, each with a real bound, a rebuild every tick is
    /// the expensive part of the tick. Without the hash check: ten steps, ten
    /// rebuilds.
    #[test]
    fn an_unchanged_collider_set_is_not_reindexed_and_a_changed_one_is() {
        let mut w = PhysicsWorld::default();
        let mut cols = Vec::new();
        for i in 0..8 {
            let mut c = AnchoredCollider::world(Box::new(crate::shapes::SphereShape {
                center: Vec3::ZERO,
                radius: 0.5,
            }));
            c.re_anchor(DVec3::new(i as f64 * 3.0, 0.0, 0.0), DVec3::ZERO);
            cols.push(c);
        }
        w.set_colliders(cols);
        REINDEXES.with(|c| c.set(0));
        for _ in 0..10 {
            w.step(1.0 / 120.0);
            // The driver's round trip: the same list, handed back.
            let lent = std::mem::take(&mut w.colliders);
            w.set_colliders(lent);
        }
        assert_eq!(REINDEXES.with(|c| c.get()), 1, "an unchanged set must be indexed once");

        // A rebase moves every centre: the grid is in origin-relative space and
        // must be rebuilt.
        w.rebase(DVec3::new(100.0, 0.0, 0.0));
        w.step(1.0 / 120.0);
        assert_eq!(REINDEXES.with(|c| c.get()), 2, "a rebase changes every centre");

        // And a genuinely different list rebuilds too.
        let mut cols = std::mem::take(&mut w.colliders);
        cols.pop();
        w.set_colliders(cols);
        w.step(1.0 / 120.0);
        assert_eq!(REINDEXES.with(|c| c.get()), 3, "a changed set must rebuild");
    }
}


/// The feet of a capsule body (`Body::feet`): a character stands on the ground
/// straight beneath its centre line, not wherever its rounded bottom first
/// touches. Every guard here runs the same scene twice — feet on, feet off —
/// because the point is the difference: a control that reads the same either
/// way would be a guard that could not see the thing it guards.
#[cfg(test)]
mod feet {
    use super::*;
    use crate::shapes::{BoxShape, Plane};

    const R: f32 = 0.35;
    const H: f32 = 2.4;
    const DT: f32 = 1.0 / 120.0;

    fn world() -> PhysicsWorld {
        PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)))
    }

    /// A capsule that will not slide off anything a test puts it on.
    fn capsule(pos: Vec3, feet: bool) -> Body {
        let mut b = Body::capsule(pos, R, H);
        b.friction = 2.0;
        b.feet = feet;
        b
    }

    /// The lowest point of the capsule — where a character's feet are drawn.
    fn feet_of(b: &Body) -> Vec3 {
        let BodyShape::Capsule { half_height } = b.shape else { unreachable!() };
        b.pos - b.up * (half_height + b.radius)
    }

    fn settle(w: &mut PhysicsWorld, seconds: f32) {
        for _ in 0..(seconds / DT) as usize {
            w.step(DT);
        }
    }

    /// 30° up to the right: solid below `y = -x·tan30`.
    fn slope() -> Plane {
        Plane { point: Vec3::ZERO, normal: Vec3::new(0.5, 0.866_025_4, 0.0) }
    }

    #[test]
    fn feet_stand_on_the_slope_beneath_the_centre() {
        let rest = |feet: bool| {
            let mut w = world();
            w.add_collider(Box::new(slope()));
            w.add_body(capsule(Vec3::new(0.0, 3.0, 0.0), feet));
            settle(&mut w, 3.0);
            let b = &w.bodies[0];
            assert!(b.grounded, "feet={feet}: must be standing on the slope");
            slope().distance(feet_of(b))
        };
        // Feet: the point under the centre is on the drawn surface.
        let with = rest(true);
        assert!(with.abs() < 5e-3, "with feet the feet sit on the slope, got {with}");
        // Rounded bottom: a sphere touches a 30° slope off to one side, so the
        // point under the centre hangs r·(1 − cos 30°) = 0.047 above it.
        let without = rest(false);
        assert!(
            (0.03..0.07).contains(&without),
            "the rounded bottom hovers r(1-cos30) over a 30° slope, got {without}"
        );
    }

    #[test]
    fn feet_reach_the_bottom_of_a_crease() {
        let rest = |feet: bool| {
            let mut w = world();
            w.add_collider(Box::new(slope()));
            w.add_collider(Box::new(Plane {
                point: Vec3::ZERO,
                normal: Vec3::new(-0.5, 0.866_025_4, 0.0),
            }));
            w.add_body(capsule(Vec3::new(0.0, 3.0, 0.0), feet));
            settle(&mut w, 3.0);
            assert!(w.bodies[0].grounded, "feet={feet}: must be standing in the crease");
            let f = feet_of(&w.bodies[0]);
            // Signed distance to the V (solid where either side is): the
            // nearer face. Zero means the feet are on the drawn ground.
            let on_ground = w.colliders.iter().map(|c| c.distance(f)).fold(f32::MAX, f32::min);
            (f.y, on_ground)
        };
        // The crease's bottom is the line y = 0. The feet settle a hair to one
        // side of it (the two faces' velocity projections trade the last
        // millimetres), so: on a face, and within a couple of centimetres of
        // the bottom.
        let (with_y, with_d) = rest(true);
        assert!(with_d.abs() < 5e-3, "with feet the feet are on the ground, got {with_d}");
        assert!(with_y < 0.02, "with feet the feet reach the crease bottom, got {with_y}");
        // The rounded bottom never gets there: grippy enough to hold a 30°
        // face, it stops on whichever face it lands on, r(1 − cos 30°) = 0.047
        // off it and well above the bottom.
        let (without_y, without_d) = rest(false);
        assert!(
            without_y > 0.03 && (0.03..0.07).contains(&without_d),
            "the rounded bottom hovers off a face, got {without_y} / {without_d}"
        );
    }

    #[test]
    fn flat_ground_reads_the_same_either_way() {
        let rest = |feet: bool| {
            let mut w = world();
            w.add_collider(Box::new(Plane::ground(0.0)));
            w.add_body(capsule(Vec3::new(0.0, 3.0, 0.0), feet));
            settle(&mut w, 3.0);
            feet_of(&w.bodies[0]).y
        };
        let (with, without) = (rest(true), rest(false));
        assert!(with.abs() < 5e-3 && (with - without).abs() < 1e-3, "{with} vs {without}");
    }

    #[test]
    fn a_jump_is_not_snapped_back_down() {
        let mut w = world();
        w.add_collider(Box::new(Plane::ground(0.0)));
        w.add_body(capsule(Vec3::new(0.0, 3.0, 0.0), true));
        settle(&mut w, 3.0);
        assert!(w.bodies[0].grounded);
        let start = w.bodies[0].pos.y;
        w.bodies[0].vel = Vec3::new(0.0, 4.0, 0.0);
        w.step(DT);
        let rose = w.bodies[0].pos.y - start;
        // One tick at 4 m/s (less the tick's gravity): the feet were within
        // reach of the ground and must not have pulled it back.
        assert!(rose > 0.025, "a jumping body must leave the ground, rose {rose}");
    }

    #[test]
    fn a_ledge_is_left_to_the_rounded_bottom() {
        // A block whose top is y = 0 for x ≤ 0; the capsule's centre is 0.2
        // past the edge, hanging by its rim — a classic "toes over the drop"
        // stance that a probe straight down from the centre must not turn into
        // a fall (there is a floor 2 units below).
        let rest = |feet: bool| {
            let mut w = world();
            w.add_collider(Box::new(BoxShape::new(
                Vec3::new(-2.0, -1.0, 0.0),
                Vec3::new(2.0, 1.0, 2.0),
                Quat::IDENTITY,
            )));
            w.add_collider(Box::new(Plane::ground(-2.0)));
            w.add_body(capsule(Vec3::new(0.2, 2.0, 0.0), feet));
            settle(&mut w, 3.0);
            let b = &w.bodies[0];
            assert!(b.grounded, "feet={feet}: hanging on the rim counts as ground");
            feet_of(b).y
        };
        let (with, without) = (rest(true), rest(false));
        // Hanging on the rim: the bottom sphere's centre is √(r² − 0.2²)
        // above the top, so the lowest point is that minus r: −0.063.
        assert!((with - without).abs() < 1e-3, "feet must not change a rim hang: {with} vs {without}");
        assert!((-0.1..-0.03).contains(&with), "still hanging by the rim, feet at {with}");
    }

    #[test]
    fn a_capsule_follows_the_ground_over_a_crest() {
        // Flat ground for x ≤ 0, then a 30° drop. Without feet a body crossing
        // the edge at speed leaves the ground ballistically and lands some way
        // down the far slope; with feet it is pulled onto the slope every tick.
        let run = |feet: bool| {
            let mut w = world();
            w.add_collider(Box::new(BoxShape::new(
                Vec3::new(-5.0, -0.5, 0.0),
                Vec3::new(5.0, 0.5, 5.0),
                Quat::IDENTITY,
            )));
            // A slab whose top face descends from (0, 0) at 30°.
            let rot = Quat::from_rotation_z(-30f32.to_radians());
            let along = rot * Vec3::X;
            let normal = rot * Vec3::Y;
            let centre = along * 5.0 - normal * 0.5;
            let slab = BoxShape::new(centre, Vec3::new(5.0, 0.5, 5.0), rot);
            w.add_collider(Box::new(slab));
            let mut b = capsule(Vec3::new(-0.5, 3.0, 0.0), feet);
            b.friction = 0.0; // keep its speed across the edge
            w.add_body(b);
            settle(&mut w, 2.0);
            w.bodies[0].vel = Vec3::new(6.0, 0.0, 0.0);
            settle(&mut w, 0.3);
            let b = &w.bodies[0];
            assert!(b.pos.x > 0.8, "feet={feet}: must have crossed the edge, x = {}", b.pos.x);
            // Height of the feet above the far slope's face.
            let f = feet_of(b);
            (f - Vec3::ZERO).dot(normal)
        };
        let with = run(true);
        assert!(with.abs() < 0.02, "with feet the body is on the far slope, gap {with}");
        let without = run(false);
        assert!(without > 0.3, "without feet the body hops off the crest, gap {without}");
    }

    #[test]
    fn a_ramp_does_not_launch_a_walking_body() {
        // A 30° ramp rising to a flat top at (0, 0). A body carried up it —
        // velocity along the ramp, as every walking controller aims it — has
        // an upward velocity when it reaches the top, and without feet leaves
        // the ramp at the ramp's angle. That is ordinary walking, not a jump: the
        // feet keep it on the flat and turn its velocity along the flat.
        let run = |feet: bool| {
            let mut w = world();
            let rot = Quat::from_rotation_z(30f32.to_radians());
            let along = rot * Vec3::X;
            let normal = rot * Vec3::Y;
            let ramp = BoxShape::new(-along * 5.0 - normal * 0.5, Vec3::new(5.0, 0.5, 5.0), rot);
            w.add_collider(Box::new(ramp));
            w.add_collider(Box::new(BoxShape::new(
                Vec3::new(5.0, -0.5, 0.0),
                Vec3::new(5.0, 0.5, 5.0),
                Quat::IDENTITY,
            )));
            // Dropped straight down onto the ramp 2.5 along from its top;
            // grippy while it settles, ice once it is sent up.
            let start = -along * 2.5 + Vec3::Y * 3.0;
            w.add_body(capsule(start, feet));
            settle(&mut w, 2.0);
            assert!(w.bodies[0].grounded, "feet={feet}: on the ramp first");
            w.bodies[0].friction = 0.0;
            w.bodies[0].vel = along * 8.0;
            settle(&mut w, 0.6);
            let b = &w.bodies[0];
            assert!(b.pos.x > 0.8, "feet={feet}: must have reached the flat, x = {}", b.pos.x);
            feet_of(b).y
        };
        let with = run(true);
        assert!(with.abs() < 0.02, "with feet the body walks onto the flat, feet at {with}");
        let without = run(false);
        assert!(without > 0.2, "without feet the ramp launches it, feet at {without}");
    }

    #[test]
    fn the_capsules_length_collides_not_only_its_ends() {
        // A thin wall whose height spans only the middle of a standing
        // capsule: settled feet at −1.2 put the centre at 0, the bottom
        // sphere's top at −0.5 and the top sphere's bottom at +0.5. The wall
        // spans y −0.2..0.2 and starts at x = 0.2, so the capsule's middle
        // (reaching x = 0.35) is 0.15 inside it while both end spheres clear
        // it — two-sphere collision leaves the body exactly where it is.
        let mut w = world();
        w.add_collider(Box::new(Plane::ground(-1.2)));
        w.add_collider(Box::new(BoxShape::new(
            Vec3::new(5.2, 0.0, 0.0),
            Vec3::new(5.0, 0.2, 5.0),
            Quat::IDENTITY,
        )));
        w.add_body(capsule(Vec3::new(0.0, 0.0, 0.0), true));
        settle(&mut w, 1.0);
        let x = w.bodies[0].pos.x;
        assert!(
            (x + 0.15).abs() < 1e-2,
            "the capsule's middle must be pushed out of the wall, centre x = {x}"
        );
    }

    /// A flight of stairs going down in +x from a landing whose top is y = 0:
    /// treads `TREAD` deep, each `RISER` below the last.
    const TREAD: f32 = 0.6;
    const RISER: f32 = 0.2;
    fn stairs(w: &mut PhysicsWorld) {
        w.add_collider(Box::new(BoxShape::new(Vec3::new(-5.0, -2.5, 0.0), Vec3::new(5.0, 2.5, 3.0), Quat::IDENTITY)));
        for i in 1..8 {
            let top = -RISER * i as f32;
            let x0 = TREAD * (i - 1) as f32;
            w.add_collider(Box::new(BoxShape::new(
                Vec3::new(x0 + TREAD * 0.5, top - 2.5, 0.0),
                Vec3::new(TREAD * 0.5, 2.5, 3.0),
                Quat::IDENTITY,
            )));
        }
    }

    /// Walk a capsule from the landing down the stairs at a held 1.5 m/s,
    /// one step a tick, and keep each tick's `(snap_delta, snap_step,
    /// grounded, how far the body dropped)`.
    fn walk_down(snap: bool) -> Vec<(f32, bool, bool, f32)> {
        let mut w = world();
        stairs(&mut w);
        let mut b = capsule(Vec3::new(-0.6, 2.0, 0.0), true);
        b.ground_snap = snap;
        w.add_body(b);
        settle(&mut w, 1.5);
        assert!(w.bodies[0].grounded, "snap={snap}: standing on the landing first");
        w.bodies[0].friction = 0.0;
        let mut out = Vec::new();
        for _ in 0..(1.6 / DT) as usize {
            let v = w.bodies[0].vel;
            w.bodies[0].vel = Vec3::new(1.5, v.y, 0.0);
            let y = w.bodies[0].pos.y;
            w.step(DT);
            let b = &w.bodies[0];
            out.push((b.snap_delta, b.snap_step, b.grounded, y - b.pos.y));
        }
        assert!(feet_of(&w.bodies[0]).y < -2.0 * RISER, "snap={snap}: must have gone down the stairs");
        out
    }

    #[test]
    fn snap_delta_reports_each_stair_riser_as_a_step() {
        let ticks = walk_down(true);
        let steps: Vec<f32> = ticks.iter().filter(|t| t.1).map(|t| t.0).collect();
        // The pull down each riser is the riser, less the hair of gravity
        // the same tick's push gives back.
        assert!(steps.len() >= 2, "walking down several risers reports several steps: {ticks:?}");
        for d in &steps {
            assert!((d + RISER).abs() < 0.03, "a step's snapDelta is the riser's drop, got {d}: {steps:?}");
        }
        // Walking the flat of a tread is no step. The feet move the body by
        // the push that holds it against gravity, and by a couple of
        // centimetres the tick the bottom sphere's back leaves the riser's
        // corner above (which pushes it up, the feet holding it down); never
        // by anything like a riser.
        let flat: Vec<f32> = ticks.iter().filter(|t| !t.1).map(|t| t.0).collect();
        assert!(flat.len() > steps.len() * 5, "most ticks are treads: {ticks:?}");
        for d in &flat {
            assert!(d.abs() < RISER * 0.2, "a tread tick moved the feet {d}: {ticks:?}");
        }
        assert!(ticks.iter().all(|t| t.2), "snapped, the body stands on a tread every tick");
    }

    #[test]
    fn ground_snap_off_leaves_a_body_to_fall_down_the_stairs() {
        let ticks = walk_down(false);
        // Never pulled down: the feet only ever push.
        let pulled = ticks.iter().map(|t| t.0).fold(0.0f32, f32::min);
        assert!(pulled > -1e-4, "snap off, the feet pulled the body down {pulled}");
        // So it goes down each riser on its own, sliding off the rim and
        // falling, over many ticks; snapped, it drops a whole riser in one.
        let most = ticks.iter().map(|t| t.3).fold(0.0f32, f32::max);
        assert!(most < RISER * 0.5, "snap off, no tick drops the body more than a fall does: {most}");
        let snapped = walk_down(true).iter().map(|t| t.3).fold(0.0f32, f32::max);
        assert!(snapped > RISER * 0.75, "snap on, a tick drops the body the riser: {snapped}");
        // …and a landing is not a step: nothing stood on the ground before it.
        assert!(ticks.iter().all(|t| !t.1), "a landing reported as a step: {ticks:?}");
    }

    #[test]
    fn following_a_ramp_down_is_not_a_step() {
        // The crest of `a_capsule_follows_the_ground_over_a_crest`, run
        // down at a steady 10 m/s: the feet pull the body down every tick, by
        // what the slope drops over the tick's travel, and none of it is a
        // step. At that speed each tick's drop (about 5 cm) is more than the
        // slack, so it is the slope that has to account for it.
        let mut w = world();
        w.add_collider(Box::new(BoxShape::new(Vec3::new(-5.0, -0.5, 0.0), Vec3::new(5.0, 0.5, 5.0), Quat::IDENTITY)));
        let rot = Quat::from_rotation_z(-30f32.to_radians());
        let slab = BoxShape::new(rot * Vec3::X * 5.0 - rot * Vec3::Y * 0.5, Vec3::new(5.0, 0.5, 5.0), rot);
        w.add_collider(Box::new(slab));
        w.add_body(capsule(Vec3::new(-0.5, 3.0, 0.0), true));
        settle(&mut w, 2.0);
        w.bodies[0].friction = 0.0;
        let mut pulled = 0.0f32;
        for _ in 0..(0.6 / DT) as usize {
            w.bodies[0].vel = Vec3::new(10.0, 0.0, 0.0);
            w.step(DT);
            let b = &w.bodies[0];
            assert!(b.grounded, "on the ramp every tick");
            assert!(!b.snap_step, "following the ramp is not a step: delta {}", b.snap_delta);
            pulled = pulled.min(b.snap_delta);
        }
        assert!(w.bodies[0].pos.x > 1.0, "down the ramp, x = {}", w.bodies[0].pos.x);
        assert!(pulled < -0.04, "the feet held the body to the ramp, pulling it down {pulled} at most");
    }

    #[test]
    fn a_snap_skip_lasts_exactly_one_tick_of_substeps() {
        // Standing on a floor, then lifted 15 mm: within the skin that still
        // counts as standing, so the next substep's feet pull it back down.
        // A tick is two substeps here. Skipped, neither substep pulls; the
        // tick after, the first one does.
        let run = |skip: bool| {
            let mut w = world();
            w.add_collider(Box::new(Plane::ground(0.0)));
            w.add_body(capsule(Vec3::new(0.0, 2.0, 0.0), true));
            settle(&mut w, 1.5);
            assert!(w.bodies[0].grounded);
            w.bodies[0].pos.y += 0.015;
            w.bodies[0].vel = Vec3::ZERO;
            w.bodies[0].wake_for(crate::body::WakeReason::Script);
            let tick = |w: &mut PhysicsWorld| {
                w.begin_tick();
                w.step(DT);
                w.step(DT);
                w.end_tick();
                (w.bodies[0].snap_delta, w.bodies[0].skip_snap)
            };
            w.bodies[0].skip_snap = skip;
            let first = tick(&mut w);
            let second = tick(&mut w);
            (first, second)
        };
        let ((d0, left0), (d1, _)) = run(true);
        assert!(!left0, "the skip is spent when its tick ends");
        assert!(d0.abs() < 1e-6, "neither substep of the skipped tick pulled the body down: moved {d0}");
        assert!(d1 < -0.01, "the next tick snaps again: moved {d1}");
        let ((n0, _), _) = run(false);
        assert!(n0 < -0.01, "unskipped, the same tick pulls the body back down: moved {n0}");
    }

    #[test]
    fn snap_off_keeps_a_slow_rise_the_snap_would_take() {
        // A body standing on a floor is nudged up slower than a jump: not
        // leaving the ground, so the snap keeps it on the floor by taking
        // the rise out of its speed. Snap off, nothing holds it down: the
        // rise is the body's own.
        let rise = |snap: bool| {
            let mut w = world();
            w.add_collider(Box::new(Plane::ground(0.0)));
            let mut b = capsule(Vec3::new(0.0, 2.0, 0.0), true);
            b.ground_snap = snap;
            w.add_body(b);
            settle(&mut w, 1.5);
            assert!(w.bodies[0].grounded, "snap={snap}: standing first");
            w.bodies[0].pos.y -= 0.01; // sunk a hair, as a body pressed into the floor is
            w.bodies[0].vel = Vec3::new(0.0, 0.09, 0.0);
            w.bodies[0].wake_for(crate::body::WakeReason::Script);
            w.step(DT);
            w.bodies[0].vel.y
        };
        let (on, off) = (rise(true), rise(false));
        assert!(on.abs() < 1e-4, "snapped, the rise is taken out: {on}");
        assert!(off > 0.004, "snap off, the body keeps rising: {off}");
    }

    #[test]
    fn a_skip_set_before_a_bare_step_is_that_steps_alone() {
        let mut w = world();
        w.add_collider(Box::new(Plane::ground(0.0)));
        w.add_body(capsule(Vec3::new(0.0, 2.0, 0.0), true));
        settle(&mut w, 1.5);
        w.bodies[0].pos.y += 0.015;
        w.bodies[0].vel = Vec3::ZERO;
        w.bodies[0].wake_for(crate::body::WakeReason::Script);
        w.bodies[0].skip_snap = true;
        w.step(DT);
        assert!(w.bodies[0].snap_delta.abs() < 1e-6, "skipped: {}", w.bodies[0].snap_delta);
        assert!(!w.bodies[0].skip_snap, "a bare step is a tick of its own, and spends the skip");
        w.step(DT);
        assert!(w.bodies[0].snap_delta < -0.01, "then the snap is back: {}", w.bodies[0].snap_delta);
    }

    #[test]
    fn a_platform_above_low_ground_is_the_floor() {
        // A moving platform standing 0.3 above a static floor. The probe must
        // find the platform: were it blind to kinematic hulls it would find
        // the floor beneath, pull the body down through the platform, and the
        // platform would push it back out — every tick.
        let mut w = world();
        w.add_collider(Box::new(Plane::ground(0.0)));
        w.kin_hulls.push(BodyHull {
            eid: 7,
            owner: 7,
            pos: Vec3::new(0.0, -0.2, 0.0),
            radius: 0.5,
            shape: BodyShape::Box { half: Vec3::new(2.0, 0.5, 2.0) },
            up: Vec3::Y,
            layer: 0,
            orient: Quat::IDENTITY,
        });
        w.add_body(capsule(Vec3::new(0.0, 3.0, 0.0), true));
        settle(&mut w, 3.0);
        let a = feet_of(&w.bodies[0]).y;
        w.step(DT);
        let b = feet_of(&w.bodies[0]).y;
        assert!((a - 0.3).abs() < 5e-3, "standing on the platform's top at 0.3, feet at {a}");
        assert!((a - b).abs() < 1e-4, "and holding still there, not fighting: {a} -> {b}");
    }
}

#[cfg(test)]
mod feet_default {
    use super::*;

    /// The feet are not a knob: every capsule has them, and only a capsule —
    /// a ball rolls on its curve. (`Sim` builds every RigidBody capsule
    /// through `Body::capsule`.)
    #[test]
    fn a_capsule_has_feet_and_a_ball_does_not() {
        assert!(Body::capsule(Vec3::ZERO, 0.35, 2.4).feet);
        assert!(!Body::sphere(Vec3::ZERO, 0.35).feet);
        assert!(!Body::boxx(Vec3::ZERO, Vec3::ONE).feet);
    }
}

#[cfg(test)]
mod mesh_ray_normal_tests {
    use super::*;
    use crate::shapes::TriMeshCollider;

    const C: Vec3 = Vec3::new(3.3, 1.7, -2.9);
    const H: Vec3 = Vec3::new(0.85, 0.6, 1.3);

    /// A box built from twelve triangles, at coordinates that are not round —
    /// a march that lands on a face at (0, 5, 0) lands on it exactly, and an
    /// exactly-zero `p - q` fell back to `+Y` and read as right.
    fn box_mesh() -> Vec<AnchoredCollider> {
        let (mut verts, mut indices) = (Vec::new(), Vec::new());
        for a in 0..3 {
            for s in [-1.0f32, 1.0] {
                let (b, c) = ((a + 1) % 3, (a + 2) % 3);
                let base = verts.len() as u32;
                for (u, v) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                    let mut p = C;
                    p[a] += s * H[a];
                    p[b] += u * H[b];
                    p[c] += v * H[c];
                    verts.push(p);
                }
                indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
            }
        }
        vec![AnchoredCollider::world(Box::new(TriMeshCollider::new(&verts, &indices)))]
    }

    /// Every face of the box: its outward normal and some points on it, none
    /// of them on an edge.
    fn faces() -> Vec<(Vec3, Vec3)> {
        let mut out = Vec::new();
        for a in 0..3 {
            for s in [-1.0f32, 1.0] {
                let (b, c) = ((a + 1) % 3, (a + 2) % 3);
                let mut n = Vec3::ZERO;
                n[a] = s;
                for (u, v) in [(0.0, 0.0), (-0.63, 0.17), (0.41, -0.58), (0.29, 0.71)] {
                    let mut p = C;
                    p[a] += s * H[a];
                    p[b] += u * H[b];
                    p[c] += v * H[c];
                    out.push((n, p));
                }
            }
        }
        out
    }

    fn cast(cols: &[AnchoredCollider], origin: Vec3, dir: Vec3) -> Vec3 {
        let h = raycast_colliders(cols, origin, dir, 20.0, !0).expect("the ray hits the box");
        Vec3::from(h.normal)
    }

    /// A ray fired straight at a face reports that face, from outside and from
    /// inside, and faces back at whoever fired it.
    ///
    /// A head-on march steps exactly onto the triangle, so the old normal was
    /// the direction of a vector a few ulps long.
    #[test]
    fn a_head_on_ray_reports_the_face_it_struck() {
        let cols = box_mesh();
        let mut wrong = Vec::new();
        for (n, p) in faces() {
            let outside = cast(&cols, p + n * 2.37, -n);
            let inside = cast(&cols, p - n * 0.23, n);
            if outside.dot(n) < 0.99 || inside.dot(-n) < 0.99 {
                wrong.push((n, p, outside, inside));
            }
        }
        assert!(wrong.is_empty(), "{} of 24 faces read wrong: {wrong:?}", wrong.len());
    }

    /// The same faces, struck 30° off head-on.
    #[test]
    fn an_angled_ray_reports_the_face_it_struck() {
        let cols = box_mesh();
        let (s, c) = 30f32.to_radians().sin_cos();
        for (n, p) in faces() {
            let side = n.any_orthonormal_vector();
            let dir = -n * c + side * s;
            let got = cast(&cols, p - dir * 2.37, dir);
            assert!(got.dot(n) > 0.99, "face {n:?} at {p:?} read {got:?}");
        }
    }

    /// A zero-radius sweep is a ray, and lands on the face exactly as one does.
    #[test]
    fn a_zero_radius_spherecast_reports_the_face_it_struck() {
        let cols = box_mesh();
        for (n, p) in faces() {
            let h = spherecast(&cols, &[], p + n * 2.37, -n, 0.0, 20.0, &[], !0, false)
                .expect("the sweep hits the box");
            let got = Vec3::from(h.normal);
            assert!(got.dot(n) > 0.99, "face {n:?} at {p:?} read {got:?}");
        }
    }

    /// Straight down onto the top edge: the side face is parallel to the ray
    /// and was never struck, so the answer is the top.
    #[test]
    fn a_ray_down_onto_an_edge_reports_the_top() {
        let cols = box_mesh();
        for (x, z) in [(H.x, 0.37f32), (-H.x, -0.83), (0.29, H.z), (-0.61, -H.z)] {
            let edge = C + Vec3::new(x, H.y, z);
            let got = cast(&cols, edge + Vec3::Y * 2.37, -Vec3::Y);
            assert!(got.y > 0.99, "edge at {edge:?} read {got:?}");
        }
    }

    /// At an edge or a corner the ray may be answered by any face it touches,
    /// but never by one that faces away from it.
    #[test]
    fn an_edge_or_corner_hit_faces_the_ray() {
        let cols = box_mesh();
        let targets = [
            (C + Vec3::new(H.x, H.y, 0.37), Vec3::new(-1.0, -1.0, 0.0)),
            (C + Vec3::new(-H.x, 0.21, H.z), Vec3::new(1.0, 0.0, -1.0)),
            (C + H, Vec3::new(-1.0, -1.0, -1.0)),
            (C - H, Vec3::new(1.0, 1.0, 1.0)),
            (C + Vec3::new(H.x, -H.y, -H.z), Vec3::new(-1.0, 0.8, 1.3)),
        ];
        for (at, dir) in targets {
            let dir = dir.normalize();
            let got = cast(&cols, at - dir * 2.37, dir);
            assert!(got.dot(dir) < -0.5, "hit at {at:?} along {dir:?} read {got:?}");
            assert!(
                [got.x, got.y, got.z].iter().any(|v| v.abs() > 0.99),
                "a box face normal is an axis, read {got:?}"
            );
        }
    }

    /// Asked on the face itself, with no ray to say which side it came from,
    /// the mesh answers the face's axis rather than rounding, and says the
    /// side is not reliable.
    #[test]
    fn a_point_on_a_face_reads_the_faces_axis() {
        let cols = box_mesh();
        for (n, p) in faces() {
            let got = cols[0].normal(p);
            assert!(got.dot(n).abs() > 0.99, "face {n:?} at {p:?} read {got:?}");
            assert_eq!(cols[0].normal_reliable(p), None, "face {n:?} at {p:?}");
        }
    }

    /// A capsule's feet march straight down onto a mesh floor, and stopped on
    /// it exactly as a head-on ray does, so a flat floor could read too steep
    /// to stand on.
    #[test]
    fn the_feet_read_a_mesh_floor_as_flat() {
        let mut bad = Vec::new();
        for (y, x, z) in [(0.37f32, 0.13f32, -0.71f32), (1.13, 2.9, 3.3), (-2.61, -1.7, 0.47)] {
            let v = [
                Vec3::new(x - 5.0, y, z - 5.0),
                Vec3::new(x + 5.0, y, z - 5.0),
                Vec3::new(x + 5.0, y, z + 5.0),
                Vec3::new(x - 5.0, y, z + 5.0),
            ];
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            w.add_collider(Box::new(TriMeshCollider::new(&v, &[0, 1, 2, 0, 2, 3])));
            for (dx, dz) in [(0.0f32, 0.0f32), (0.31, -1.07), (-2.23, 1.61)] {
                let bi = w.add_body(Body::capsule(Vec3::new(x + dx, y + 0.913, z + dz), 0.4, 1.8));
                match w.foot_probe(bi, &[0], !0) {
                    Some((_, n, _)) if n.y > 0.99 => {}
                    other => bad.push((y, dx, dz, other.map(|(_, n, _)| n))),
                }
            }
        }
        assert!(bad.is_empty(), "the feet did not stand on a flat mesh floor: {bad:?}");
    }
}

#[cfg(test)]
mod exact_ray_tests {
    use super::*;
    use crate::shapes::TriMeshCollider;

    /// A bumpy grid of triangles: a terrain-like mesh with many cells.
    fn bumpy(ox: f32, oz: f32) -> (Vec<Vec3>, Vec<u32>) {
        let n = 24;
        let mut verts = Vec::new();
        for z in 0..=n {
            for x in 0..=n {
                let (fx, fz) = (x as f32 * 0.7 + ox, z as f32 * 0.7 + oz);
                verts.push(Vec3::new(fx, (fx * 0.9).sin() * 0.6 + (fz * 1.3).cos() * 0.4, fz));
            }
        }
        let mut idx = Vec::new();
        for z in 0..n {
            for x in 0..n {
                let i = z * (n + 1) + x;
                idx.extend([i, i + n + 1, i + 1, i + 1, i + n + 1, i + n + 2]);
            }
        }
        (verts, idx)
    }

    fn brute(verts: &[Vec3], idx: &[u32], o: Vec3, rd: Vec3, tmax: f32) -> Option<f32> {
        idx.chunks(3)
            .filter_map(|t| {
                let (a, b, c) = (verts[t[0] as usize], verts[t[1] as usize], verts[t[2] as usize]);
                let (e1, e2) = (b - a, c - a);
                let h = rd.cross(e2);
                let det = e1.dot(h);
                if det.abs() < 1e-9 {
                    return None;
                }
                let s = o - a;
                let u = s.dot(h) / det;
                let q = s.cross(e1);
                let v = rd.dot(q) / det;
                let t = e2.dot(q) / det;
                (u >= 0.0 && v >= 0.0 && u + v <= 1.0 && (0.0..=tmax).contains(&t)).then_some(t)
            })
            .min_by(|a, b| a.total_cmp(b))
    }

    /// **The mesh answers a ray exactly.** Its cell walk finds the same first
    /// triangle a test of every triangle does, from above, below, at a slant
    /// and along the ground.
    #[test]
    fn a_mesh_ray_finds_the_triangle_a_brute_force_test_finds() {
        let (verts, idx) = bumpy(-3.1, -2.7);
        let cols = vec![AnchoredCollider::world(Box::new(TriMeshCollider::new(&verts, &idx)))];
        let mut seed = 0x9e37_79b9u32;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as f32 / u32::MAX as f32
        };
        let (mut hits, mut misses) = (0, 0);
        for _ in 0..400 {
            let o = Vec3::new(rnd() * 20.0 - 4.0, rnd() * 6.0 - 3.0, rnd() * 20.0 - 4.0);
            let d = Vec3::new(rnd() - 0.5, rnd() - 0.5, rnd() - 0.5).normalize();
            let want = brute(&verts, &idx, o, d, 30.0);
            let got = raycast_colliders(&cols, o, d, 30.0, !0);
            match (want, got) {
                (Some(w), Some(g)) => {
                    hits += 1;
                    assert!((w - g.distance).abs() < 1e-3, "from {o} along {d}: brute {w}, ray {}", g.distance);
                    assert!(Vec3::from(g.normal).dot(d) <= 0.0, "the normal faces back along the ray");
                }
                (None, None) => misses += 1,
                (w, g) => {
                    // Tolerance at a triangle edge: accept only a hit that is ON an edge.
                    let t = w.or(g.map(|g| g.distance)).unwrap();
                    let p = o + d * t;
                    let near_edge = brute(&verts, &idx, p - d * 1e-3, d, 2e-3).is_some()
                        != brute(&verts, &idx, p - d * 1e-3 + Vec3::splat(2e-3), d, 2e-3).is_some();
                    assert!(near_edge, "from {o} along {d}: brute {w:?}, ray {:?}", g.map(|g| g.distance));
                }
            }
        }
        assert!(hits > 100 && misses > 50, "the fixture must test both: {hits} hits, {misses} misses");
    }

    /// **A ray asks only the colliders on its path.** A collider off to the
    /// side of the ray is never queried, however many there are; the old march
    /// asked every collider in the level at every step, which is what made a
    /// 3 m ground check cost ~20 µs on a level of a hundred models.
    #[test]
    fn a_ray_never_asks_a_collider_off_its_path() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        struct Aside;
        impl crate::CollisionShape for Aside {
            fn distance(&self, p: Vec3) -> f32 {
                ASKED.fetch_add(1, Ordering::Relaxed);
                (p - Vec3::new(50.0, 0.0, 0.0)).length() - 1.0
            }
            fn normal(&self, _p: Vec3) -> Vec3 {
                Vec3::Y
            }
            fn aabb(&self) -> Option<(Vec3, Vec3)> {
                Some((Vec3::new(49.0, -1.0, -1.0), Vec3::new(51.0, 1.0, 1.0)))
            }
            fn ray_cast(&self, _o: Vec3, _rd: Vec3, _t: f32) -> crate::RayAnswer {
                ASKED.fetch_add(1, Ordering::Relaxed);
                crate::RayAnswer::March
            }
        }
        let (v, i) = bumpy(0.0, 0.0);
        let mut cols = vec![AnchoredCollider::world(Box::new(TriMeshCollider::new(&v, &i)))];
        cols.push(AnchoredCollider::world(Box::new(crate::SphereShape { center: Vec3::new(8.0, 0.0, 8.0), radius: 0.5 })));
        for _ in 0..50 {
            cols.push(AnchoredCollider::world(Box::new(Aside)));
        }
        let down = raycast_colliders(&cols, Vec3::new(5.0, 3.0, 5.0), Vec3::NEG_Y, 10.0, !0);
        let up = raycast_colliders(&cols, Vec3::new(5.0, 1.0, 5.0), Vec3::Y, 50.0, !0);
        let ball = raycast_colliders(&cols, Vec3::new(8.0, 3.0, 8.0), Vec3::NEG_Y, 10.0, !0);
        assert!(down.is_some() && up.is_none(), "the fixture: down hits the ground, up misses");
        assert!(ball.is_some_and(|h| (h.distance - 2.5).abs() < 0.03), "a marched shape still answers: {ball:?}");
        assert_eq!(ASKED.load(Ordering::Relaxed), 0, "a collider nowhere near the ray was asked");
    }
}

#[cfg(test)]
mod swept_tests {
    use super::*;
    use crate::shapes::TriMeshCollider;

    /// A mesh floor at y = 0 and, at x = 5, a mesh wall: one plane of
    /// triangles, as thin as a mesh wall gets, the kind with nothing inside
    /// it for a push-out to find.
    fn level() -> PhysicsWorld {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        let quad = |a: Vec3, b: Vec3, c: Vec3, d: Vec3| TriMeshCollider::new(&[a, b, c, d], &[0, 1, 2, 0, 2, 3]);
        w.add_collider(Box::new(quad(
            Vec3::new(-40.0, 0.0, -40.0),
            Vec3::new(-40.0, 0.0, 40.0),
            Vec3::new(40.0, 0.0, 40.0),
            Vec3::new(40.0, 0.0, -40.0),
        )));
        w.add_collider(Box::new(quad(
            Vec3::new(5.0, -1.0, -40.0),
            Vec3::new(5.0, 20.0, -40.0),
            Vec3::new(5.0, 20.0, 40.0),
            Vec3::new(5.0, -1.0, 40.0),
        )));
        w
    }

    /// **A fast body never ends up behind the wall it ran into.** A capsule
    /// running along the floor and one flying at head height, at 40 to 90 m/s,
    /// head-on and at an angle: each stops on the near side of a mesh wall,
    /// and one meeting it at an angle keeps its speed along it.
    #[test]
    fn a_fast_capsule_stops_at_a_mesh_wall_instead_of_passing_through() {
        for speed in [40.0f32, 45.0, 60.0, 70.0, 90.0] {
            for (y, grounded) in [(0.9f32, true), (4.0, false)] {
                for angle in [0.0f32, 0.5, 1.0] {
                    let mut w = level();
                    let mut b = Body::capsule(Vec3::new(0.0, y, 0.0), 0.35, 1.8);
                    b.feet = true;
                    b.use_gravity = grounded;
                    // Frictionless, so the speed along the wall is the move's
                    // alone: a wall's friction takes its share of a fast hit
                    // the same as of a slow one.
                    b.friction = 0.0;
                    b.vel = Vec3::new(angle.cos(), 0.0, angle.sin()) * speed;
                    let bi = w.add_body(b);
                    for tick in 0..60 {
                        w.step(1.0 / 120.0);
                        let p = w.bodies[bi].pos;
                        assert!(
                            p.x < 5.0 - 0.3,
                            "{speed} m/s at {angle} rad, y {y}: tick {tick} put the capsule at x = {} behind the wall",
                            p.x
                        );
                    }
                    let v = w.bodies[bi].vel;
                    assert!(v.x < 0.05, "{speed} m/s: still moving into the wall at {}", v.x);
                    if angle > 0.0 && !grounded {
                        assert!(v.z > speed * angle.sin() * 0.5, "{speed} m/s at {angle}: lost its speed along the wall ({})", v.z);
                    }
                }
            }
        }
    }

    /// **The floor a body slides along never stops it.** At 60 m/s along a
    /// mesh floor, the capsule covers the whole distance a plain move would.
    #[test]
    fn a_fast_capsule_slides_along_the_floor_it_stands_on() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(TriMeshCollider::new(
            &[
                Vec3::new(-100.0, 0.0, -10.0),
                Vec3::new(-100.0, 0.0, 10.0),
                Vec3::new(100.0, 0.0, 10.0),
                Vec3::new(100.0, 0.0, -10.0),
            ],
            &[0, 1, 2, 0, 2, 3],
        )));
        let mut b = Body::capsule(Vec3::new(-50.0, 0.9, 0.0), 0.35, 1.8);
        b.feet = true;
        b.friction = 0.0;
        b.vel = Vec3::new(60.0, 0.0, 0.0);
        let bi = w.add_body(b);
        for _ in 0..120 {
            w.step(1.0 / 120.0);
        }
        let p = w.bodies[bi].pos;
        assert!((p.x - 10.0).abs() < 0.5, "a second at 60 m/s from x = -50 should end near 10, got {}", p.x);
        assert!((p.y - 0.9).abs() < 0.05, "and on the floor, got y = {}", p.y);
    }

    /// **A body slides further on ice.** A ball shoved at 5 m/s across a floor
    /// stops in about two and a half metres; across the same floor with a
    /// surface friction of 0.1 it is still sliding two seconds later, well
    /// past three times as far. A node without the setting grips as before.
    #[test]
    fn a_body_slides_further_on_a_slippery_surface() {
        let slide = |surface: Option<f32>| {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            w.add_collider(Box::new(crate::shapes::BoxShape::new(Vec3::new(0.0, -0.5, 0.0), Vec3::new(100.0, 0.5, 10.0), floptle_core::math::Quat::IDENTITY)));
            w.colliders.last_mut().unwrap().eid = Some(7);
            if let Some(f) = surface {
                w.surface_friction.insert(7, f);
            }
            let mut b = Body::sphere(Vec3::new(0.0, 0.5, 0.0), 0.5);
            b.friction = 0.5;
            let bi = w.add_body(b);
            for _ in 0..30 {
                w.step(1.0 / 60.0);
            }
            let x0 = w.bodies[bi].pos.x;
            w.bodies[bi].vel = Vec3::new(5.0, 0.0, 0.0);
            for _ in 0..120 {
                w.step(1.0 / 60.0);
            }
            w.bodies[bi].pos.x - x0
        };
        let rock = slide(None);
        let ice = slide(Some(0.1));
        assert!(rock > 1.5 && rock < 4.0, "on an ordinary floor it slid {rock} m; friction 0.5 stops it in about 2.5");
        assert!(ice > 3.0 * rock, "on ice it slid {ice} m against {rock}");
    }

    /// **Ground grips by the slot it is painted with.** One terrain, rock
    /// (slot 3) to the west and ice (slot 4, friction 0.1) to the east, the
    /// terrain's own surface friction 0.8: the same shove slides a ball
    /// nearly as far across the ice as it would with no friction at all, and
    /// well past twice as far as across the rock; a body at
    /// rest on the ice is held by the ice's grip, which is what a wheel's tyre
    /// grip is scaled by, and one on the rock by the terrain's, its slot
    /// having none of its own. With no slot set, both grip as the terrain.
    #[test]
    fn ground_grips_by_the_slot_it_is_painted_with() {
        let world = |slots: &[(u8, f32)]| {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            let mut field = floptle_field::ChunkField::new(0.5);
            field.fill_with_rgba(
                Vec3::new(-40.0, -3.0, -6.0),
                Vec3::new(40.0, 3.0, 6.0),
                |p| p.y,
                |p| if p.x >= 0.0 { [210, 225, 255, 4] } else { [110, 100, 90, 3] },
            );
            w.add_collider(Box::new(crate::ChunkTerrain::new(field)));
            w.colliders.last_mut().unwrap().eid = Some(7);
            w.surface_friction.insert(7, 0.8);
            w.set_slot_friction(slots);
            w
        };
        // A ball settled at `x`, then shoved at 5 m/s away from the border:
        // how far it slid, and the grip it was held by at rest.
        let slide = |slots: &[(u8, f32)], x: f32| {
            let mut w = world(slots);
            let mut b = Body::sphere(Vec3::new(x, 0.5, 0.0), 0.5);
            b.friction = 0.5;
            let bi = w.add_body(b);
            for _ in 0..30 {
                w.step(1.0 / 60.0);
            }
            let grip = w.bodies[bi].surface_grip;
            let x0 = w.bodies[bi].pos.x;
            w.bodies[bi].vel = Vec3::new(5.0 * x.signum(), 0.0, 0.0);
            for _ in 0..120 {
                w.step(1.0 / 60.0);
            }
            ((w.bodies[bi].pos.x - x0).abs(), grip)
        };
        let ice_slot = [(4u8, 0.1f32)];
        let (rock, rock_grip) = slide(&ice_slot, -6.0);
        let (ice, ice_grip) = slide(&ice_slot, 6.0);
        assert!(rock > 1.0 && rock < 5.0, "on the rock it slid {rock} m");
        assert!(ice > 2.5 * rock && ice > 8.5, "on the ice it slid {ice} m (10 is no friction at all) against {rock} on the rock");
        assert!((ice_grip - 0.1).abs() < 1e-5, "a body on the ice is held by {ice_grip}, not the ice's 0.1");
        assert!((rock_grip - 0.8).abs() < 1e-5, "a body on the rock is held by {rock_grip}, not the terrain's 0.8");
        let (plain_east, plain_grip) = slide(&[], 6.0);
        assert!((plain_grip - 0.8).abs() < 1e-5 && (plain_east - rock).abs() < 0.3, "with no slot set the east grips as the terrain: {plain_east} m, {plain_grip}");
    }

    /// **A sweep can start against the floor.** A sphere resting on a floor
    /// and cast along it answers distance 0 at once, which is what stopped a
    /// game's slide jumps; with `skip_start` the floor it sits on does not
    /// count and the wall ahead does, where it is. One the cast starts
    /// against and moves into still stops it.
    #[test]
    fn a_cast_that_skips_its_start_passes_the_floor_and_meets_the_wall() {
        let w = level();
        let from = Vec3::new(0.0, 0.35, 0.0);
        let plain = spherecast(&w.colliders, &[], from, Vec3::X, 0.35, 20.0, &[], !0, false).unwrap();
        assert!(plain.distance < 0.05, "the fixture: a plain cast stops at once ({})", plain.distance);
        let hit = spherecast(&w.colliders, &[], from, Vec3::X, 0.35, 20.0, &[], !0, true).expect("hit the wall");
        assert!((hit.distance - (5.0 - 0.35)).abs() < 0.1, "stopped at {} instead of the wall", hit.distance);
        assert!(hit.normal[0] < -0.9, "on the wall, facing back: {:?}", hit.normal);
        let into = spherecast(&w.colliders, &[], from, Vec3::new(1.0, -1.0, 0.0), 0.35, 20.0, &[], !0, true)
            .expect("a cast into the floor it starts on still meets it");
        assert!(into.distance < 0.2, "into the floor: {}", into.distance);
        let cap = capsulecast(&w.colliders, &[], Vec3::new(0.0, 0.9, 0.0), Vec3::X, 0.35, 0.9, Vec3::Y, 20.0, &[], !0, true)
            .expect("the capsule meets the wall");
        assert!((cap.distance - (5.0 - 0.35)).abs() < 0.1, "capsule stopped at {}", cap.distance);
    }

    /// **A sweep asks only the colliders on its path.** Fifty colliders off to
    /// the side are never queried.
    #[test]
    fn a_cast_never_asks_a_collider_off_its_path() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        struct Aside;
        impl crate::CollisionShape for Aside {
            fn distance(&self, p: Vec3) -> f32 {
                ASKED.fetch_add(1, Ordering::Relaxed);
                (p - Vec3::new(0.0, 0.0, 50.0)).length() - 1.0
            }
            fn normal(&self, _p: Vec3) -> Vec3 {
                Vec3::Y
            }
            fn aabb(&self) -> Option<(Vec3, Vec3)> {
                Some((Vec3::new(-1.0, -1.0, 49.0), Vec3::new(1.0, 1.0, 51.0)))
            }
        }
        let mut w = level();
        for _ in 0..50 {
            w.add_collider(Box::new(Aside));
        }
        let hit = spherecast(&w.colliders, &[], Vec3::new(0.0, 2.0, 0.0), Vec3::X, 0.35, 20.0, &[], !0, false);
        assert!(hit.is_some_and(|h| (h.distance - 4.65).abs() < 0.1), "the wall is still found: {hit:?}");
        assert_eq!(ASKED.load(Ordering::Relaxed), 0, "a collider nowhere near the sweep was asked");
    }
}

#[cfg(test)]
mod boxcast_tests {
    use super::*;
    use crate::shapes::BoxShape;

    fn solid(center: Vec3, half: Vec3) -> AnchoredCollider {
        AnchoredCollider::world(Box::new(BoxShape::new(center, half, floptle_core::math::Quat::IDENTITY)))
    }

    /// A box resting on a floor, swept towards a step lower than its middle:
    /// a ray from its centre passes over the step, the box does not, and the
    /// floor it slides along is not a hit.
    #[test]
    fn a_box_sweep_meets_a_low_step_and_not_the_floor_under_it() {
        let world = [
            solid(Vec3::new(0.0, -0.5, 0.0), Vec3::new(20.0, 0.5, 0.5)),
            solid(Vec3::new(5.0, 0.2, 0.0), Vec3::new(0.5, 0.2, 0.5)),
        ];
        let from = Vec3::new(0.0, 0.5, 0.0);
        assert!(spherecast(&world, &[], from, Vec3::X, 0.0, 10.0, &[], !0, false).is_none(), "a ray from the middle clears the step");
        let hit = boxcast(&world, &[], from, Vec3::X, [0.5, 0.5], 10.0, &[], !0, false).expect("the box meets the step");
        assert!((hit.distance - 4.0).abs() < 0.1, "the box's front meets the step's side 4 units on: {}", hit.distance);
        assert!(hit.normal[0] < -0.9, "it is the step's side that is hit: {:?}", hit.normal);
        // Straight down onto the floor from a unit up: the box's bottom lands.
        let down = boxcast(&world, &[], Vec3::new(-3.0, 1.5, 0.0), Vec3::NEG_Y, [0.5, 0.5], 10.0, &[], !0, false).unwrap();
        assert!((down.distance - 1.0).abs() < 0.1, "falls a unit to the floor: {}", down.distance);
    }

    #[test]
    fn an_overlapping_box_finds_what_it_is_in() {
        let world = [solid(Vec3::new(0.0, -0.5, 0.0), Vec3::new(20.0, 0.5, 0.5))];
        assert_eq!(overlap_box_2d(&world, &[], Vec3::new(0.0, 0.3, 0.0), [0.5, 0.5], &[], !0).len(), 1);
        assert!(overlap_box_2d(&world, &[], Vec3::new(0.0, 0.6, 0.0), [0.5, 0.5], &[], !0).is_empty());
    }
}

#[cfg(test)]
mod polygon_hull_tests {
    use super::*;

    /// A ray meets a polygon body on its slanted face, where the box round it
    /// would have stopped it short.
    #[test]
    fn a_ray_hits_a_polygon_body_on_its_outline() {
        let outline = floptle_core::outline::Outline::convex(&[[-1.0, -1.0], [1.0, -1.0], [-1.0, 1.0]]);
        let hull = BodyHull {
            eid: 7,
            owner: 7,
            pos: Vec3::ZERO,
            radius: 0.5,
            shape: BodyShape::Polygon { outline, half_depth: 0.5 },
            up: Vec3::Y,
            layer: 0,
            orient: Quat::IDENTITY,
        };
        // Down the diagonal from the upper right: the slanted edge is at
        // x + y = 0, so the hit is at the origin, √2·3 along.
        let from = Vec3::new(3.0, 3.0, 0.0);
        let (eid, hit) = raycast_hulls(&[hull], from, -from, 10.0, &[], !0).unwrap();
        assert_eq!(eid, 7);
        assert!((hit.distance - 3.0 * std::f32::consts::SQRT_2).abs() < 0.03, "{}", hit.distance);
        let n = Vec3::from(hit.normal);
        assert!(n.dot(Vec3::new(1.0, 1.0, 0.0).normalize()) > 0.99, "{n:?}");
        // Past its depth, nothing.
        assert!(raycast_hulls(&[hull], Vec3::new(3.0, 3.0, 1.0), Vec3::new(-1.0, -1.0, 0.0), 10.0, &[], !0).is_none());
    }
}

#[cfg(test)]
mod narrowed_contact_tests {
    //! The compound contact pass tests each part against only what that part
    //! can reach, and asks a mesh only whether it is within the sample's
    //! radius. Both are narrowings: every guard here runs the same world the
    //! way the pass ran before (`REFERENCE_CONTACT`) and the way it runs now,
    //! and the answers must agree to the bit while the work does not.
    use super::*;
    use crate::compound::{Compound, CompoundShape, ShapeGeom};
    use crate::gravity::GravityField;
    use crate::shapes::{BoxShape, ChunkTerrain, TriMeshCollider};
    use floptle_core::math::Quat;

    fn part(geom: ShapeGeom, offset: Vec3, rot: Quat, mass: f32, id: u64) -> CompoundShape {
        CompoundShape { geom, offset, rot, mass, id }
    }

    /// Ground of drawn terrain with bumps, a warped mesh ramp and a ring of
    /// boxes: every kind of static the contact pass narrows differently.
    fn grounds(w: &mut PhysicsWorld) {
        let mut field = floptle_field::ChunkField::new(0.5);
        field.fill_slab(Vec3::new(-24.0, -4.0, -24.0), Vec3::new(24.0, 0.0, 24.0), 0.0, [0.5; 3]);
        for k in 0..12 {
            let a = k as f32 * 0.9;
            field.sculpt(
                floptle_field::Brush::Raise,
                Vec3::new(a.cos() * 3.0, 0.0, a.sin() * 3.0),
                1.5,
                1.0,
                floptle_field::BrushProfile::default(),
            );
        }
        w.add_collider(Box::new(ChunkTerrain::new(field)));
        let (mut verts, mut idx) = (Vec::new(), Vec::new());
        let n = 24u32;
        for z in 0..=n {
            for x in 0..=n {
                let (fx, fz) = (x as f32 * 0.5 + 4.0, z as f32 * 0.5 - 6.0);
                verts.push(Vec3::new(fx, 0.3 * (fx - 4.0) + 0.1 * (fz * 0.9).sin(), fz));
            }
        }
        for z in 0..n {
            for x in 0..n {
                let a = z * (n + 1) + x;
                idx.extend([a, a + n + 1, a + 1, a + 1, a + n + 1, a + n + 2]);
            }
        }
        w.add_collider(Box::new(TriMeshCollider::new(&verts, &idx)));
        for k in 0..16 {
            let a = k as f32 / 16.0 * std::f32::consts::TAU;
            w.add_collider(Box::new(BoxShape::new(
                Vec3::new(a.cos() * 9.0, 0.8, a.sin() * 9.0),
                Vec3::new(0.6, 0.8 + (k % 3) as f32 * 0.5, 0.6),
                Quat::from_rotation_y(a),
            )));
        }
    }

    /// A tumbling cluster of boxes, balls and rods, thrown across all of it.
    fn tumbling(at: Vec3, vel: Vec3) -> Compound {
        let mut s = Vec::new();
        for k in 0..36u64 {
            let (x, y, z) = ((k % 4) as f32 * 0.7, (k / 16) as f32 * 0.7, ((k / 4) % 4) as f32 * 0.7);
            let o = Vec3::new(x, y, z);
            let rot = Quat::from_rotation_y(k as f32 * 0.4) * Quat::from_rotation_x(k as f32 * 0.25);
            let geom = match k % 3 {
                0 => ShapeGeom::Box { half: Vec3::new(0.3, 0.2, 0.35) },
                1 => ShapeGeom::Sphere { radius: 0.3 },
                _ => ShapeGeom::Capsule { radius: 0.15, half_height: 0.3 },
            };
            s.push(part(geom, o, rot, 1.0 + (k % 5) as f32, k + 1));
        }
        let mut c = Compound::new(at, Quat::from_rotation_z(0.3), s);
        c.vel = vel;
        c.ang_vel = Vec3::new(0.7, 1.9, -1.1);
        c
    }

    fn world() -> PhysicsWorld {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        grounds(&mut w);
        // Onto the bumps, onto the ramp, and into a box.
        w.add_compound(tumbling(Vec3::new(-6.0, 3.0, -1.0), Vec3::new(2.0, -2.0, 0.6)));
        w.add_compound(tumbling(Vec3::new(8.0, 5.0, 0.0), Vec3::new(1.0, -1.0, -0.5)));
        w.add_compound(tumbling(Vec3::new(-1.0, 1.5, 4.5), Vec3::new(0.0, 0.0, 7.0)));
        w
    }

    type Pose = ([u32; 3], [u32; 4], [u32; 3], [u32; 3]);
    type Poses = Vec<Pose>;
    type Touch = (usize, u64, [u32; 3], [u32; 3], u32);

    fn pose(c: &Compound) -> Pose {
        let b = |v: Vec3| v.to_array().map(f32::to_bits);
        (b(c.pos), c.orient.to_array().map(f32::to_bits), b(c.vel), b(c.ang_vel))
    }

    fn touches(w: &PhysicsWorld) -> Vec<Touch> {
        let b = |v: Vec3| v.to_array().map(f32::to_bits);
        w.compound_contacts
            .iter()
            .map(|t| {
                let peer = match t.peer {
                    crate::compound::ContactPeer::Collider(i) => i,
                    _ => usize::MAX,
                };
                (peer, t.compound as u64 * 1000 + t.shape_id, b(t.point), b(t.normal), t.impulse.to_bits())
            })
            .collect()
    }

    /// Steps, poses and touches, with the pass narrowed or not.
    fn run(reference: bool, steps: usize) -> (Vec<Poses>, Vec<Vec<Touch>>, u64) {
        REFERENCE_CONTACT.with(|r| r.set(reference));
        CONTACT_TESTS.with(|t| t.set(0));
        let mut w = world();
        let (mut poses, mut all) = (Vec::new(), Vec::new());
        for _ in 0..steps {
            w.step(1.0 / 120.0);
            poses.push(w.compounds.iter().map(pose).collect());
            all.push(touches(&w));
        }
        REFERENCE_CONTACT.with(|r| r.set(false));
        (poses, all, CONTACT_TESTS.with(|t| t.get()))
    }

    /// Over terrain, a mesh and boxes, a spinning cluster lands, bounces and
    /// rolls through the same poses and the same contacts, to the bit,
    /// whether each part is tested against everything in the craft's reach
    /// with every distance asked in full, or against its own reach with the
    /// mesh asked only about the sample's radius.
    #[test]
    fn narrowed_contacts_land_exactly_where_the_full_search_does() {
        let (ref_poses, ref_touches, ref_tests) = run(true, 360);
        let (poses, touches, tests) = run(false, 360);
        let touched: usize = ref_touches.iter().map(Vec::len).sum();
        let peers: std::collections::HashSet<usize> = ref_touches.iter().flatten().map(|t| t.0).collect();
        assert!(touched > 300 && peers.len() >= 3, "{touched} touches on {} colliders: the cluster has to hit terrain, mesh and boxes", peers.len());
        for (k, (a, b)) in ref_poses.iter().zip(&poses).enumerate() {
            assert_eq!(a, b, "step {k}: the narrowed pass put the cluster somewhere else");
            assert_eq!(ref_touches[k], touches[k], "step {k}: the narrowed pass touched differently");
        }
        assert!(tests * 2 < ref_tests, "the narrowed pass tested {tests} pairs against {ref_tests}");
    }

    /// Falling asleep caches what each sample rests on and how deep, and the
    /// probe that does it skips colliders whose box alone puts them out of
    /// it: the cache is the same, and the distances asked are fewer.
    #[test]
    fn a_compound_falls_asleep_on_the_same_contacts_either_way() {
        let settle = |reference: bool| {
            REFERENCE_CONTACT.with(|r| r.set(reference));
            let mut w = world();
            for _ in 0..240 {
                w.step(1.0 / 120.0);
            }
            REST_PROBES.with(|n| n.set(0));
            w.put_compound_to_sleep(0);
            REFERENCE_CONTACT.with(|r| r.set(false));
            let c = &w.compounds[0];
            let pens: Vec<u32> = c.rest_pens.iter().map(|p| p.to_bits()).collect();
            let resting: Vec<(usize, [u32; 3])> = c
                .resting
                .iter()
                .map(|t| {
                    let i = match t.peer {
                        crate::compound::ContactPeer::Collider(i) => i,
                        _ => usize::MAX,
                    };
                    (i, t.normal.to_array().map(f32::to_bits))
                })
                .collect();
            (pens, resting, REST_PROBES.with(|n| n.get()))
        };
        let (ref_pens, ref_resting, ref_asked) = settle(true);
        let (pens, resting, asked) = settle(false);
        assert_eq!(ref_pens, pens, "the cached depths differ");
        assert_eq!(ref_resting, resting, "the cached contacts differ");
        assert!(!resting.is_empty(), "nothing to rest on: the comparison proves nothing");
        assert!(asked * 3 < ref_asked, "the probe asked {asked} distances against {ref_asked}");
    }

    /// A push early in a pass can carry a later part into something its
    /// list, made at the start of the pass, left out: a buried ball is shoved
    /// up its full budget, which lifts a light ball beside it into a knob a
    /// quarter metre over it. The later part's list is made again once the
    /// push could have carried it that far, so it meets the knob in the same
    /// pass, as the full search does.
    #[test]
    fn a_part_pushed_into_a_knob_meets_it_in_the_same_pass() {
        let run = |reference: bool| {
            REFERENCE_CONTACT.with(|r| r.set(reference));
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            w.add_collider(Box::new(BoxShape::new(Vec3::new(0.0, -1.0, 0.0), Vec3::new(10.0, 1.0, 10.0), Quat::IDENTITY)));
            // A knob whose underside is 0.25 over the light ball's top: a
            // sphere, whose bound is exact, so the start-of-pass list leaves
            // it out.
            w.add_collider(Box::new(crate::shapes::SphereShape { center: Vec3::new(2.0, 0.45 + 0.2, 0.0), radius: 0.2 }));
            let shapes = vec![
                part(ShapeGeom::Sphere { radius: 0.5 }, Vec3::new(0.0, 0.1, 0.0), Quat::IDENTITY, 100.0, 1),
                part(ShapeGeom::Sphere { radius: 0.1 }, Vec3::new(2.0, 0.1, 0.0), Quat::IDENTITY, 0.01, 2),
            ];
            w.add_compound(Compound::new(Vec3::ZERO, Quat::IDENTITY, shapes));
            w.step(1.0 / 120.0);
            REFERENCE_CONTACT.with(|r| r.set(false));
            (pose(&w.compounds[0]), touches(&w))
        };
        let (ref_pose, ref_touches) = run(true);
        let (pose, touches) = run(false);
        assert!(ref_touches.iter().any(|t| t.0 == 1), "the full search did not meet the knob: the setup proves nothing");
        assert_eq!(ref_touches, touches, "the light ball met the knob differently");
        assert_eq!(ref_pose, pose, "the pair landed somewhere else");
    }

    /// A raft of 1,000 boxes on the ground split in two: the halves meet
    /// along one seam, and the pair pass compares the parts near it rather
    /// than every part of one half with every part of the other, landing
    /// both halves to the bit where comparing them all does.
    #[test]
    fn two_halves_of_a_split_raft_compare_only_the_parts_along_the_seam() {
        let run = |reference: bool| {
            crate::pairs::REFERENCE_PAIRS.with(|r| r.set(reference));
            crate::pairs::PAIR_SOLID_TESTS.with(|n| n.set(0));
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            w.add_collider(Box::new(BoxShape::new(Vec3::new(0.0, -1.0, 0.0), Vec3::new(40.0, 1.0, 40.0), Quat::IDENTITY)));
            let shapes: Vec<CompoundShape> = (0..1000u64)
                .map(|k| {
                    let o = Vec3::new((k % 32) as f32 * 1.0 - 16.0, 0.26, (k / 32) as f32 * 1.0 - 16.0);
                    part(ShapeGeom::Box { half: Vec3::new(0.5, 0.25, 0.5) }, o, Quat::IDENTITY, 5.0, k + 1)
                })
                .collect();
            let raft = w.add_compound(Compound::new(Vec3::ZERO, Quat::IDENTITY, shapes));
            let half: Vec<u64> = (1..=500).collect();
            let other = w.compounds[raft].split(&half).expect("split");
            let other = w.add_compound(other);
            // Pressed together, so the seam is a contact.
            w.compounds[raft].vel = Vec3::new(0.0, 0.0, -0.5);
            w.compounds[other].vel = Vec3::new(0.0, 0.0, 0.5);
            let mut poses = Vec::new();
            let mut all = Vec::new();
            for _ in 0..6 {
                w.step(1.0 / 120.0);
                poses.push(w.compounds.iter().map(pose).collect::<Vec<_>>());
                all.push(touches(&w));
            }
            crate::pairs::REFERENCE_PAIRS.with(|r| r.set(false));
            let between = all.iter().flatten().filter(|t| t.0 == usize::MAX).count();
            (poses, all, between, crate::pairs::PAIR_SOLID_TESTS.with(|n| n.get()))
        };
        let (ref_poses, ref_touches, between, ref_tests) = run(true);
        let (poses, touches, _, tests) = run(false);
        assert!(between > 0, "the halves never touched: the comparison proves nothing");
        assert_eq!(ref_touches, touches, "the halves touched differently");
        assert_eq!(ref_poses, poses, "the halves landed somewhere else");
        eprintln!("part pairs compared: {tests} culled, {ref_tests} in full");
        assert!(tests * 50 < ref_tests, "the pair pass compared {tests} part pairs against {ref_tests}");
    }

    /// Random poses of the cluster in among the boxes, ramp and terrain.
    fn poses(n: usize) -> Vec<(Vec3, Quat)> {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / (1u64 << 24) as f32
        };
        (0..n)
            .map(|k| {
                // Half of them pressed against a box's foot, the rest anywhere.
                let a = (k % 16) as f32 / 16.0 * std::f32::consts::TAU;
                let at = if k % 2 == 0 {
                    Vec3::new(a.cos() * 7.6, 0.3 + rnd() * 0.6, a.sin() * 7.6)
                } else {
                    Vec3::new(rnd() * 20.0 - 10.0, rnd() * 1.5, rnd() * 20.0 - 10.0)
                };
                let q = Quat::from_scaled_axis(Vec3::new(rnd() - 0.5, rnd() - 0.5, rnd() - 0.5) * 6.0);
                (at, q)
            })
            .collect()
    }

    /// Every collider a shape's list leaves out is out of reach of each of
    /// that shape's samples moved as far as the list allows: nowhere within
    /// `NEAR_TRAVEL` of a sample is it within the sample's radius.
    #[test]
    fn a_shape_leaves_out_only_what_its_samples_cannot_reach() {
        let mut w = world();
        w.reindex_colliders();
        let mut seed = 99u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / (1u64 << 24) as f32
        };
        let travel = CONTACT_NEAR_TRAVEL;
        let mut dropped_near = 0;
        for (at, q) in poses(3000) {
            w.compounds[0].pos = at;
            w.compounds[0].orient = q;
            let cand: Vec<u32> = (0..w.colliders.len() as u32).collect();
            for si in 0..w.compounds[0].shapes.len() {
                let mut kept = Vec::new();
                w.reachable_near(0, si, &cand, false, &mut kept);
                let (centres, n, radius) = w.compounds[0].shape_samples(si);
                for slot in 0..cand.len() as u32 {
                    if kept.contains(&slot) {
                        continue;
                    }
                    let col = &w.colliders[slot as usize];
                    for p in &centres[..n] {
                        let d0 = col.distance(*p);
                        assert!(d0 >= radius, "collider {slot} was left out of shape {si} while touching it");
                        if d0 >= radius + 2.0 * travel {
                            continue;
                        }
                        dropped_near += 1;
                        for _ in 0..16 {
                            let dir = Vec3::new(rnd() - 0.5, rnd() - 0.5, rnd() - 0.5).normalize_or_zero();
                            let moved = *p + dir * travel * rnd().sqrt();
                            let d = col.distance(moved);
                            assert!(d >= radius, "collider {slot} was left out of shape {si}, yet a sample moved to {moved} is {d} from it, inside its radius {radius}");
                        }
                    }
                }
            }
        }
        // Left out while within twice the travel of a sample: the close calls
        // that make this test mean something.
        eprintln!("{dropped_near} close calls left out");
        assert!(dropped_near > 20, "only {dropped_near} close calls were left out: the poses proved little");
    }

    /// The rest probe skips colliders by their bounds and caches what it
    /// would have: over poses wedged against the boxes' feet, where a sample
    /// touches two things at once, and anywhere else.
    #[test]
    fn the_rest_probe_caches_what_it_always_did_wherever_the_craft_sits() {
        let mut w = world();
        let (mut both, mut asked, mut ref_asked) = (0, 0, 0);
        for (at, q) in poses(160) {
            w.compounds[0].pos = at;
            w.compounds[0].orient = q;
            let probe = |w: &PhysicsWorld, reference: bool| {
                REFERENCE_CONTACT.with(|r| r.set(reference));
                REST_PROBES.with(|n| n.set(0));
                let (pens, resting) = w.compound_rest_probe(0);
                REFERENCE_CONTACT.with(|r| r.set(false));
                let pens: Vec<u32> = pens.iter().map(|p| p.to_bits()).collect();
                let resting: Vec<(usize, usize, [u32; 3])> = resting
                    .iter()
                    .map(|t| {
                        let i = match t.peer {
                            crate::compound::ContactPeer::Collider(i) => i,
                            _ => usize::MAX,
                        };
                        (t.shape, i, t.normal.to_array().map(f32::to_bits))
                    })
                    .collect();
                (pens, resting, REST_PROBES.with(|n| n.get()))
            };
            let (ref_pens, ref_resting, n_ref) = probe(&w, true);
            let (pens, resting, n) = probe(&w, false);
            assert_eq!(ref_pens, pens, "at {at}: the cached depths differ");
            assert_eq!(ref_resting, resting, "at {at}: the cached contacts differ");
            let mut per_shape: std::collections::HashMap<usize, std::collections::HashSet<usize>> = Default::default();
            for (shape, i, _) in &resting {
                per_shape.entry(*shape).or_default().insert(*i);
            }
            both += per_shape.values().filter(|s| s.len() > 1).count();
            asked += n;
            ref_asked += n_ref;
        }
        assert!(both > 10, "only {both} shapes rested on two colliders at once: the case the slack is for went untested");
        assert!(asked * 3 < ref_asked, "the probe asked {asked} distances against {ref_asked}");
    }

    /// A 40-tank spine ringed with fins, 1,002 parts, released over terrain
    /// beside a base: each part is tested against what its own samples can
    /// reach, so the parts in open air test nothing and the base costs only
    /// the parts beside it. Against the craft's sphere every part was offered
    /// the whole base and the ground.
    #[test]
    fn a_thousand_part_craft_tests_each_part_against_only_what_it_can_reach() {
        let build = || {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            let mut field = floptle_field::ChunkField::new(0.75);
            field.fill_slab(Vec3::new(-20.0, -6.0, -20.0), Vec3::new(20.0, 0.0, 20.0), 0.0, [0.5; 3]);
            w.add_collider(Box::new(ChunkTerrain::new(field)));
            for k in 0..60 {
                let a = k as f32 / 60.0 * std::f32::consts::TAU;
                let r = 8.0 + (k % 5) as f32 * 7.0;
                let h = 1.0 + (k % 7) as f32 * 2.0;
                w.add_collider(Box::new(BoxShape::new(Vec3::new(a.cos() * r, h, a.sin() * r), Vec3::new(1.5, h, 1.5), Quat::IDENTITY)));
            }
            let mut s = Vec::new();
            let mut id = 0;
            for t in 0..40 {
                let y = 1.26 + t as f32 * 2.5;
                id += 1;
                s.push(part(ShapeGeom::Capsule { radius: 1.2, half_height: 0.05 }, Vec3::new(0.0, y, 0.0), Quat::IDENTITY, 50.0, id));
                for f in 0..24 {
                    let a = f as f32 / 24.0 * std::f32::consts::TAU;
                    id += 1;
                    let o = Vec3::new(a.cos() * 1.45, y, a.sin() * 1.45);
                    s.push(part(ShapeGeom::Box { half: Vec3::new(0.25, 1.0, 0.04) }, o, Quat::from_rotation_y(-a), 1.0, id));
                }
            }
            for k in 0..2 {
                id += 1;
                s.push(part(ShapeGeom::Sphere { radius: 0.6 }, Vec3::new(k as f32 * 1.6 - 0.8, 0.61, 0.0), Quat::IDENTITY, 20.0, id));
            }
            assert_eq!(s.len(), 1002);
            w.add_compound(Compound::new(Vec3::ZERO, Quat::IDENTITY, s));
            w
        };
        let tested = |reference: bool| {
            REFERENCE_CONTACT.with(|r| r.set(reference));
            let mut w = build();
            CONTACT_TESTS.with(|t| t.set(0));
            for _ in 0..4 {
                w.step(1.0 / 120.0);
            }
            REFERENCE_CONTACT.with(|r| r.set(false));
            (CONTACT_TESTS.with(|t| t.get()) / 4, pose(&w.compounds[0]))
        };
        let (ref_tests, ref_pose) = tested(true);
        let (tests, pose) = tested(false);
        assert_eq!(ref_pose, pose, "the narrowed pass moved the craft differently");
        eprintln!("pairs tested a step: {tests} narrowed, {ref_tests} against the craft's sphere");
        assert!(
            tests * 20 < ref_tests,
            "each step tested {tests} (sample, collider) pairs against {ref_tests} for the whole \
             craft's sphere: the per-part narrowing is no longer narrowing"
        );
    }

    /// A 15-part plane rolling at 40 m/s on a 20,000-triangle runway: its box
    /// corners have no radius and never ask the mesh, and its wheels ask only
    /// about the few triangles within a wheel's radius.
    #[test]
    fn a_plane_rolling_on_a_big_mesh_asks_it_about_a_few_triangles() {
        let (mut verts, mut idx) = (Vec::new(), Vec::new());
        let n = 100u32;
        for z in 0..=n {
            for x in 0..=n {
                let (px, pz) = (x as f32 * 4.0 - 200.0, z as f32 * 4.0 - 200.0);
                verts.push(Vec3::new(px, 0.05 * (px * 0.11).sin() * (pz * 0.07).cos(), pz));
            }
        }
        for z in 0..n {
            for x in 0..n {
                let a = z * (n + 1) + x;
                idx.extend([a, a + n + 1, a + 1, a + 1, a + n + 1, a + n + 2]);
            }
        }
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(TriMeshCollider::new(&verts, &idx)));
        let b = |h: [f32; 3]| ShapeGeom::Box { half: Vec3::from(h) };
        let mut s = vec![
            part(b([0.5, 0.5, 3.0]), Vec3::new(0.0, 1.2, 0.0), Quat::IDENTITY, 400.0, 1),
            part(b([0.4, 0.4, 1.0]), Vec3::new(0.0, 1.2, 3.8), Quat::IDENTITY, 100.0, 2),
            part(b([0.3, 0.3, 1.0]), Vec3::new(0.0, 1.3, -3.8), Quat::IDENTITY, 80.0, 3),
            part(b([3.0, 0.08, 0.8]), Vec3::new(3.5, 1.3, 0.3), Quat::IDENTITY, 60.0, 4),
            part(b([3.0, 0.08, 0.8]), Vec3::new(-3.5, 1.3, 0.3), Quat::IDENTITY, 60.0, 5),
            part(b([1.2, 0.06, 0.4]), Vec3::new(1.4, 1.5, -4.4), Quat::IDENTITY, 20.0, 6),
            part(b([1.2, 0.06, 0.4]), Vec3::new(-1.4, 1.5, -4.4), Quat::IDENTITY, 20.0, 7),
            part(b([0.06, 0.8, 0.5]), Vec3::new(0.0, 2.2, -4.4), Quat::IDENTITY, 15.0, 8),
            part(b([0.3, 0.3, 0.6]), Vec3::new(2.0, 1.0, 0.8), Quat::IDENTITY, 30.0, 9),
            part(b([0.3, 0.3, 0.6]), Vec3::new(-2.0, 1.0, 0.8), Quat::IDENTITY, 30.0, 10),
            part(b([0.1, 0.4, 0.1]), Vec3::new(0.0, 0.6, 3.5), Quat::IDENTITY, 10.0, 11),
            part(b([0.1, 0.4, 0.1]), Vec3::new(1.5, 0.6, -0.5), Quat::IDENTITY, 10.0, 12),
        ];
        s.push(part(ShapeGeom::Sphere { radius: 0.3 }, Vec3::new(0.0, 0.3, 3.5), Quat::IDENTITY, 15.0, 13));
        s.push(part(ShapeGeom::Sphere { radius: 0.35 }, Vec3::new(1.5, 0.35, -0.5), Quat::IDENTITY, 15.0, 14));
        s.push(part(ShapeGeom::Sphere { radius: 0.35 }, Vec3::new(-1.5, 0.35, -0.5), Quat::IDENTITY, 15.0, 15));
        let ci = w.add_compound(Compound::new(Vec3::new(0.0, 0.02, -150.0), Quat::IDENTITY, s));
        for _ in 0..60 {
            w.step(1.0 / 120.0);
        }
        crate::shapes::MESH_BOUNDED.with(|n| n.set(0));
        crate::shapes::MESH_TRIS.with(|n| n.set(0));
        let steps = 120u64;
        let mut touched = 0u64;
        for _ in 0..steps {
            let v = w.compounds[ci].vel;
            w.compounds[ci].vel = Vec3::new(v.x, v.y, 40.0);
            w.step(1.0 / 120.0);
            touched += w.compound_contacts.len() as u64;
        }
        let asked = crate::shapes::MESH_BOUNDED.with(|n| n.get()) / steps;
        let tris = crate::shapes::MESH_TRIS.with(|n| n.get()) / steps;
        eprintln!("a step: {asked} bounded mesh searches, {tris} triangles tested, {touched} touches in all");
        assert!(touched >= steps, "the plane is not rolling on the mesh ({touched} touches)");
        // The wheels in the contact pass, and the sweep's march along the
        // ground, each asked only as far as it needs to see: measured at
        // under 700. Asked in full, the sweep alone tested over 3,800.
        assert!(asked > 0, "no bounded mesh search ran: the count proves nothing");
        assert!(tris <= 1200, "{tris} triangles tested a step for a plane rolling on a 4 m grid");
    }
}

#[cfg(test)]
mod narrowed_sweep_tests {
    //! A sphere cast beside a big assembly marches only the parts near its
    //! path, and one that ignores the assembly marches none of them; either
    //! way it stops where it always did.
    use super::*;
    use crate::shapes::Plane;

    /// A 1,000-part spine, as the hulls a craft's parts lend the queries:
    /// each part named by its own node and owned by the craft's root.
    fn craft(root: u32) -> Vec<BodyHull> {
        (0..1000u32)
            .map(|k| {
                let (ring, slot) = (k / 25, k % 25);
                let a = slot as f32 / 25.0 * std::f32::consts::TAU;
                let shape = match k % 3 {
                    0 => BodyShape::Box { half: Vec3::new(0.25, 0.5, 0.05) },
                    1 => BodyShape::Sphere,
                    _ => BodyShape::Capsule { half_height: 0.3 },
                };
                BodyHull {
                    eid: 100 + k,
                    owner: root,
                    pos: Vec3::new(a.cos() * 1.5, 1.0 + ring as f32 * 2.5, a.sin() * 1.5),
                    radius: 0.2,
                    shape,
                    up: Vec3::Y,
                    layer: 0,
                    orient: Quat::from_rotation_y(-a),
                }
            })
            .collect()
    }

    /// Twenty chase-camera casts: from round the craft, toward its middle,
    /// some stopping short and some reaching it.
    fn casts() -> Vec<(Vec3, Vec3, f32)> {
        (0..20)
            .map(|k| {
                let a = k as f32 * 0.7;
                let from = Vec3::new(a.cos() * 12.0, 3.0 + k as f32 * 4.0, a.sin() * 12.0);
                let to = Vec3::new(0.0, 2.0 + k as f32 * 4.5, 0.0);
                let reach = if k % 2 == 0 { 14.0 } else { 6.0 };
                (from, to - from, reach)
            })
            .collect()
    }

    fn sweep_all(hulls: &[BodyHull], exclude: &[u32], reference: bool) -> (Vec<Option<[u32; 7]>>, u64) {
        let ground = vec![AnchoredCollider::world(Box::new(Plane::ground(0.0)))];
        REFERENCE_SWEEP.with(|r| r.set(reference));
        SWEPT_HULLS.with(|n| n.set(0));
        let hits = casts()
            .into_iter()
            .map(|(o, d, max)| {
                spherecast(&ground, hulls, o, d, 0.25, max, exclude, !0, false).map(|h| {
                    let mut b = [0u32; 7];
                    for i in 0..3 {
                        b[i] = h.point[i].to_bits();
                        b[3 + i] = h.normal[i].to_bits();
                    }
                    b[6] = h.distance.to_bits();
                    b
                })
            })
            .collect();
        REFERENCE_SWEEP.with(|r| r.set(false));
        (hits, SWEPT_HULLS.with(|n| n.get()))
    }

    #[test]
    fn a_cast_past_a_big_craft_marches_only_the_parts_near_its_path() {
        let hulls = craft(7);
        let best = |reference: bool, exclude: &[u32]| {
            (0..5)
                .map(|_| {
                    let t = std::time::Instant::now();
                    sweep_all(&hulls, exclude, reference);
                    t.elapsed().as_secs_f64() * 1e3
                })
                .fold(f64::MAX, f64::min)
        };
        eprintln!(
            "20 casts: {:.3} ms in full, {:.3} ms narrowed, {:.3} ms ignoring the craft",
            best(true, &[]),
            best(false, &[]),
            best(false, &[7])
        );
        let (ref_hits, ref_kept) = sweep_all(&hulls, &[], true);
        let (hits, kept) = sweep_all(&hulls, &[], false);
        assert_eq!(ref_hits, hits, "a cast stopped somewhere else");
        let landed = hits.iter().filter(|h| h.is_some()).count();
        assert!(landed >= 5 && landed < hits.len(), "{landed} of {} casts hit: some must reach the craft", hits.len());
        eprintln!("hulls marched over 20 casts: {kept} narrowed, {ref_kept} in full");
        assert!(kept * 10 < ref_kept, "the casts marched {kept} hulls against {ref_kept}");
        // Ignoring the craft by its root leaves nothing of it to march.
        let (ignored, kept) = sweep_all(&hulls, &[7], false);
        assert_eq!(kept, 0, "an ignored craft still had {kept} parts marched");
        assert!(ignored.iter().all(Option::is_none), "a cast that ignores the craft hit something");
    }
}

#[cfg(test)]
mod part_sweep_tests {
    //! A compound's sweep marches the samples of the parts that move far
    //! enough to need it, each judged by its own thickness: a slow craft
    //! with one thin part pays for that part, and a fast one is swept whole
    //! and stops where it always did.
    use super::*;
    use crate::compound::{Compound, CompoundShape, ShapeGeom};
    use crate::gravity::GravityField;
    use crate::shapes::BoxShape;
    use floptle_core::math::Quat;

    /// A thick hull with a thin plate and a ball on it: 9 + 9 + 1 samples.
    fn craft(at: Vec3, vel: Vec3) -> Compound {
        let part = |geom, offset, id| CompoundShape { geom, offset, rot: Quat::IDENTITY, mass: 10.0, id };
        let mut c = Compound::new(
            at,
            Quat::from_rotation_z(0.3),
            vec![
                part(ShapeGeom::Box { half: Vec3::new(0.5, 0.25, 1.0) }, Vec3::ZERO, 1),
                part(ShapeGeom::Box { half: Vec3::new(0.5, 0.01, 0.5) }, Vec3::new(0.0, 0.4, 0.0), 2),
                part(ShapeGeom::Sphere { radius: 0.3 }, Vec3::new(0.0, -0.3, 0.8), 3),
            ],
        );
        c.vel = vel;
        c
    }

    /// A floor 30 cm thick, its top at `y = 0`, and nothing under it.
    fn world() -> PhysicsWorld {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(BoxShape::new(Vec3::new(0.0, -0.15, 0.0), Vec3::new(30.0, 0.15, 30.0), Quat::IDENTITY)));
        w
    }

    type Pose = ([u32; 3], [u32; 4], [u32; 3]);

    /// Dropped at 80 m/s, 67 cm a step, onto a floor 30 cm thick, tumbling:
    /// each step's pose, how many samples its sweep marched, and the lowest
    /// its centre came.
    fn fall(whole: bool) -> (Vec<Pose>, Vec<u64>, f32) {
        SWEEP_WHOLE_CRAFT.with(|r| r.set(whole));
        let mut w = world();
        let mut c = craft(Vec3::new(0.0, 12.0, 0.0), Vec3::new(3.0, -80.0, 0.0));
        c.ang_vel = Vec3::new(1.0, 0.0, 2.0);
        let ci = w.add_compound(c);
        let (mut poses, mut swept) = (Vec::new(), Vec::new());
        let mut lowest = f32::INFINITY;
        for _ in 0..120 {
            SWEPT_SAMPLES.with(|n| n.set(0));
            w.step(1.0 / 120.0);
            swept.push(SWEPT_SAMPLES.with(|n| n.get()));
            let c = &w.compounds[ci];
            lowest = lowest.min(c.pos.y);
            poses.push((c.pos.to_array().map(f32::to_bits), c.orient.to_array().map(f32::to_bits), c.vel.to_array().map(f32::to_bits)));
        }
        SWEEP_WHOLE_CRAFT.with(|r| r.set(false));
        (poses, swept, lowest)
    }

    /// **A fast craft does not pass through a thin floor, and is swept
    /// exactly as it was when the whole craft was judged by its thinnest
    /// part.** While every part moves further than half its own thickness
    /// every sample is marched, and every step lands on the same bits: the
    /// fall, the hit and the first of the bounce.
    #[test]
    fn a_fast_craft_stops_at_a_thin_floor_as_it_always_did() {
        let (reference, _, _) = fall(true);
        let (now, swept, lowest) = fall(false);
        assert!(lowest > 0.0, "the craft went through the floor: its centre reached y = {lowest}");
        // The steps it is fast for: until one marches fewer than all 19.
        let fast = swept.iter().position(|&n| n != 19).unwrap_or(swept.len());
        let hit = now.iter().position(|p| f32::from_bits(p.2[1]) > -40.0).expect("it never hit the floor");
        assert!(fast > hit, "the craft was only swept whole for {fast} steps and hit at step {hit}: the fixture proves nothing");
        let first = reference[..fast].iter().zip(&now[..fast]).position(|(a, b)| a != b);
        assert_eq!(first, None, "a fast craft's steps differ from the whole-craft sweep's from step {first:?} (hit at {hit})");
    }

    /// **A slow craft sweeps only the parts thin enough to need it.** Sliding
    /// at 1.5 m/s, 12 mm a step: further than half the plate's 10 mm, far
    /// short of half the hull's 25 cm or the ball's 30. The plate's nine
    /// samples are marched and the other ten are not; judged by the thinnest
    /// part of the craft, all nineteen were, every step.
    #[test]
    fn a_slow_craft_sweeps_only_its_thin_parts() {
        let run = |whole: bool| {
            SWEEP_WHOLE_CRAFT.with(|r| r.set(whole));
            let mut w = world();
            let mut c = craft(Vec3::new(0.0, 3.0, 0.0), Vec3::ZERO);
            c.use_gravity = false;
            let ci = w.add_compound(c);
            SWEPT_SAMPLES.with(|n| n.set(0));
            let steps = 60;
            for _ in 0..steps {
                w.compounds[ci].vel = Vec3::new(1.5, 0.0, 0.0);
                w.compounds[ci].ang_vel = Vec3::ZERO;
                w.step(1.0 / 120.0);
            }
            SWEEP_WHOLE_CRAFT.with(|r| r.set(false));
            SWEPT_SAMPLES.with(|n| n.get()) / steps
        };
        assert_eq!(run(true), 19, "judged by its thinnest part the whole craft is swept: the fixture proves nothing");
        assert_eq!(run(false), 9, "a slow craft marched more than its thin plate's samples");
    }

    /// **A sample that starts touching marches from the distance it started
    /// at, and stops where it did when it asked again.** A box resting on the
    /// floor is thrown at a kerb 3 cm thick and too low for anything but its
    /// bottom corners to meet, half a centimetre ahead of them: their first
    /// question, how near the floor is, is also the march's first, and a
    /// march that took a longer first stride on a wrong answer steps clean
    /// over the kerb. Every step lands on the
    /// bits the march lands on with every distance asked afresh and in full.
    #[test]
    fn a_touching_sample_marches_from_the_distance_it_started_at() {
        let run = |reference: bool| {
            REFERENCE_CONTACT.with(|r| r.set(reference));
            let mut w = world();
            w.add_collider(Box::new(BoxShape::new(Vec3::new(0.52, 0.0, 0.0), Vec3::new(0.015, 0.1, 5.0), Quat::IDENTITY)));
            let part = CompoundShape { geom: ShapeGeom::Box { half: Vec3::new(0.5, 0.25, 0.5) }, offset: Vec3::ZERO, rot: Quat::IDENTITY, mass: 10.0, id: 1 };
            let mut c = Compound::new(Vec3::new(0.0, 0.25, 0.0), Quat::IDENTITY, vec![part]);
            c.vel = Vec3::new(30.0, 0.0, 0.0);
            let ci = w.add_compound(c);
            let mut poses: Vec<Pose> = Vec::new();
            for _ in 0..30 {
                w.step(1.0 / 120.0);
                let c = &w.compounds[ci];
                poses.push((c.pos.to_array().map(f32::to_bits), c.orient.to_array().map(f32::to_bits), c.vel.to_array().map(f32::to_bits)));
            }
            REFERENCE_CONTACT.with(|r| r.set(false));
            let first_x = f32::from_bits(poses[0].0[0]);
            (poses, first_x)
        };
        let (reference, ref_x) = run(true);
        let (now, _) = run(false);
        assert!(ref_x < 0.1, "the first step carried the box to x = {ref_x}, past the kerb: the fixture proves nothing");
        let first = reference.iter().zip(&now).position(|(a, b)| a != b);
        assert_eq!(first, None, "the march differs from the one that asks every distance afresh, from step {first:?}");
    }

    /// A craft with no part moving half its own thickness is not swept at
    /// all, and one whose thin plate alone is swept still stops on the floor
    /// it falls to rather than in it.
    #[test]
    fn a_thin_plate_falling_slowly_is_still_caught() {
        let mut w = world();
        let ci = w.add_compound(craft(Vec3::new(0.0, 1.2, 0.0), Vec3::ZERO));
        SWEPT_SAMPLES.with(|n| n.set(0));
        w.step(1.0 / 120.0);
        assert_eq!(SWEPT_SAMPLES.with(|n| n.get()), 0, "a craft barely moving was swept");
        let mut lowest = f32::INFINITY;
        for _ in 0..240 {
            w.step(1.0 / 120.0);
            let c = &w.compounds[ci];
            for si in 0..c.shapes.len() {
                let (pts, n, r) = c.shape_samples(si);
                for p in &pts[..n] {
                    lowest = lowest.min(p.y - r);
                }
            }
        }
        assert!(SWEPT_SAMPLES.with(|n| n.get()) > 0, "falling at a few m/s, the plate was never swept");
        assert!(lowest > -0.05, "a sample ended {lowest} m under the floor's top");
    }
}

#[cfg(test)]
mod step_timing_tests {
    use super::*;
    use crate::shapes::SphereShape;

    /// **A step names its stages and its costliest owner, and costs nothing
    /// while nobody asks.** One body sits in a heap of 400 overlapping
    /// spheres, another falls through empty space far away; the heap's body
    /// is the costliest owner by a wide margin, and every stage is reported
    /// for every step. Off, there is nothing to take.
    ///
    /// Compared with each other rather than against a time, so a loaded
    /// machine slows both alike.
    #[test]
    fn a_step_names_its_stages_and_its_costliest_owner() {
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        for i in 0..400 {
            let a = i as f32 * 0.37;
            w.add_collider(Box::new(SphereShape { center: Vec3::new(a.cos() * 0.4, a.sin() * 0.4, (i % 7) as f32 * 0.1), radius: 1.0 }));
        }
        let mut heavy = Body::sphere(Vec3::ZERO, 0.5);
        heavy.owner = 7;
        let mut light = Body::sphere(Vec3::new(5000.0, 0.0, 0.0), 0.5);
        light.owner = 9;
        w.add_body(heavy);
        w.add_body(light);
        w.step(1.0 / 120.0);
        assert_eq!(w.take_timing(), None, "timing while nobody asked for it");
        w.time_steps(true);
        for _ in 0..20 {
            w.step(1.0 / 120.0);
        }
        let t = w.take_timing().expect("timing is on");
        assert_eq!(t.steps, 20);
        let ms = |o: u32| t.owners.iter().find(|(x, _)| *x == o).map(|(_, ms)| *ms).unwrap_or(0.0);
        assert!(ms(7) > 0.0 && ms(9) > 0.0, "both owners are charged: {:?}", t.owners);
        assert!(ms(7) > ms(9) * 5.0, "the body in the heap ({}) should cost far more than the one alone ({})", ms(7), ms(9));
        assert!(t.static_ms >= ms(7) * 0.5, "the static stage holds the heap's contacts: {t:?}");
        assert!(t.broadphase_ms >= 0.0 && t.joints_ms >= 0.0 && t.pairs_ms >= 0.0);
        // A take empties it; the next step starts again.
        assert_eq!(w.take_timing().map(|t| t.steps), Some(0));
        w.time_steps(false);
        assert_eq!(w.take_timing(), None);
    }
}

#[cfg(test)]
mod compound_sleep_tests {
    //! A compound falls asleep once it has stopped moving, whatever its
    //! velocity reads, and asleep it pays for its re-check a slice a step.
    use super::*;
    use crate::compound::{Compound, CompoundShape, ShapeGeom};
    use crate::gravity::GravityField;
    use crate::shapes::{BoxShape, ChunkTerrain};
    use floptle_core::math::Quat;

    /// A raft of 100 boxes a centimetre over flat terrain. Lying flat, the
    /// contact pass leaves it rising at 2 to 6 cm/s at the end of every step
    /// while its pushes hold it where it is: the velocity never stays under
    /// the threshold for long, and it never fell asleep.
    fn raft(w: &mut PhysicsWorld) -> usize {
        let shapes: Vec<CompoundShape> = (0..100u64)
            .map(|k| CompoundShape {
                geom: ShapeGeom::Box { half: Vec3::new(0.5, 0.25, 0.5) },
                offset: Vec3::new((k % 10) as f32 * 1.02 - 5.0, 0.26, (k / 10) as f32 * 1.02 - 5.0),
                rot: Quat::IDENTITY,
                mass: 5.0,
                id: k + 1,
            })
            .collect();
        w.add_compound(Compound::new(Vec3::ZERO, Quat::IDENTITY, shapes))
    }

    fn on_terrain() -> (PhysicsWorld, usize) {
        let mut field = floptle_field::ChunkField::new(0.75);
        field.fill_slab(Vec3::new(-12.0, -6.0, -12.0), Vec3::new(12.0, 0.0, 12.0), 0.0, [0.5; 3]);
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(ChunkTerrain::new(field)));
        let ci = raft(&mut w);
        (w, ci)
    }

    type Pose = ([u32; 3], [u32; 4]);

    fn pose(c: &Compound) -> Pose {
        (c.pos.to_array().map(f32::to_bits), c.orient.to_array().map(f32::to_bits))
    }

    /// Asleep within a second, on the very pose the step had it at: every
    /// step until then is the step it always was, bit for bit, and after it
    /// the raft stays exactly there. Judged on velocity alone, it is still
    /// awake two seconds in.
    #[test]
    fn a_raft_lying_flat_falls_asleep_where_it_lies() {
        let run = |reference: bool| {
            REFERENCE_SLEEP.with(|r| r.set(reference));
            let (mut w, ci) = on_terrain();
            let mut poses = Vec::new();
            let mut slept = None;
            for tick in 0..240 {
                w.step(1.0 / 120.0);
                poses.push(pose(&w.compounds[ci]));
                if slept.is_none() && w.compounds[ci].asleep {
                    slept = Some(tick);
                }
            }
            REFERENCE_SLEEP.with(|r| r.set(false));
            (poses, slept)
        };
        let (ref_poses, ref_slept) = run(true);
        let (poses, slept) = run(false);
        assert_eq!(ref_slept, None, "on velocity alone it fell asleep at tick {ref_slept:?}: the fixture proves nothing");
        let slept = slept.expect("the raft lying still never fell asleep");
        assert!(slept < 120, "the raft took {slept} ticks to fall asleep");
        assert_eq!(ref_poses[..=slept], poses[..=slept], "it moved differently before it fell asleep");
        assert!(poses[slept..].iter().all(|p| *p == poses[slept]), "asleep, it moved");
    }

    /// Asleep, a craft re-checks what it rests on a slice of its shapes a
    /// step: no step asks more than a tenth of what checking it whole does,
    /// and a second of steps asks about all of it.
    #[test]
    fn a_sleeping_raft_rechecks_its_ground_a_slice_a_step() {
        let (mut w, ci) = on_terrain();
        for _ in 0..240 {
            w.step(1.0 / 120.0);
        }
        assert!(w.compounds[ci].asleep, "fixture: the raft should be asleep by now");
        REST_PROBES.with(|n| n.set(0));
        let _ = w.compound_rest_probe(ci);
        let whole = REST_PROBES.with(|n| n.get());
        let (mut most, mut all) = (0, 0);
        for _ in 0..120 {
            REST_PROBES.with(|n| n.set(0));
            w.step(1.0 / 120.0);
            let n = REST_PROBES.with(|n| n.get());
            most = most.max(n);
            all += n;
        }
        assert!(w.compounds[ci].asleep, "nothing changed under it");
        assert!(whole > 100, "checking it whole asked only {whole} distances: the fixture proves nothing");
        assert!(most * 10 <= whole, "one step asked {most} distances, checking it whole {whole}");
        assert!(all >= whole, "a second of steps asked {all} distances, short of the {whole} checking it whole asks");
    }

    /// Ground that drops away or rises in place, with nothing replacing the
    /// collider list, still wakes the sleeping raft within the re-check's
    /// interval: dropped, nothing is under it; risen, every part is pressed
    /// deeper than it slept.
    #[test]
    fn a_sleeping_raft_wakes_when_its_ground_moves_in_place() {
        for dy in [-0.2, 0.05] {
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            w.add_collider(Box::new(BoxShape::new(Vec3::new(0.0, -1.0, 0.0), Vec3::new(12.0, 1.0, 12.0), Quat::IDENTITY)));
            let ci = raft(&mut w);
            for _ in 0..240 {
                w.step(1.0 / 120.0);
            }
            assert!(w.compounds[ci].asleep, "fixture: the raft should be asleep by now");
            let (anchor, origin) = (w.colliders()[0].anchor, w.origin);
            w.colliders[0].re_anchor(anchor + floptle_core::math::DVec3::new(0.0, dy, 0.0), origin);
            let mut woke = false;
            for _ in 0..=(SLEEP_REVALIDATE_INTERVAL * 120.0) as usize {
                w.step(1.0 / 120.0);
                if !w.compounds[ci].asleep {
                    woke = true;
                    break;
                }
            }
            assert!(woke, "the ground moved {dy} m and the raft slept on");
        }
    }
}

#[cfg(test)]
mod settle_tests {
    //! Falling asleep judged on the whole step: assemblies lying against each
    //! other, and things held together by joints, sleep once they are still,
    //! and every step until something sleeps is the step it always was.
    use super::*;
    use crate::compound::{Compound, CompoundShape, ShapeGeom};
    use crate::gravity::GravityField;
    use crate::shapes::ChunkTerrain;
    use floptle_core::math::Quat;

    fn boxes(halves: &[(Vec3, Vec3)], first_id: u64) -> Vec<CompoundShape> {
        halves
            .iter()
            .enumerate()
            .map(|(k, &(offset, half))| CompoundShape { geom: ShapeGeom::Box { half }, offset, rot: Quat::IDENTITY, mass: 5.0, id: first_id + k as u64 })
            .collect()
    }

    /// A wall of boxes two metres high on flat terrain, and a plank of four
    /// boxes leaning on it with its foot on the ground: two assemblies, each
    /// with its own root, one resting on the other.
    fn leaning() -> (PhysicsWorld, [usize; 2]) {
        let mut field = floptle_field::ChunkField::new(0.75);
        field.fill_slab(Vec3::new(-12.0, -6.0, -12.0), Vec3::new(12.0, 0.0, 12.0), 0.0, [0.5; 3]);
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(ChunkTerrain::new(field)));
        let wall: Vec<(Vec3, Vec3)> = (0..12)
            .map(|k| (Vec3::new(0.0, 0.26 + (k / 3) as f32 * 0.51, (k % 3) as f32 * 1.02 - 1.02), Vec3::new(0.25, 0.25, 0.5)))
            .collect();
        let mut a = Compound::new(Vec3::ZERO, Quat::IDENTITY, boxes(&wall, 1));
        a.owner = 7;
        // Four boxes end to end along the plank, tipped 60 degrees off the
        // ground toward the wall, foot on the ground a metre out.
        let plank: Vec<(Vec3, Vec3)> = (0..4).map(|k| (Vec3::new(0.0, k as f32 * 0.5 - 0.75, 0.0), Vec3::new(0.05, 0.25, 0.4))).collect();
        let mut plank = boxes(&plank, 101);
        // As heavy as the wall it leans on: what presses on a sleeper is
        // its weight, as against the sleeper's.
        for s in &mut plank {
            s.mass = 15.0;
        }
        let mut b = Compound::new(Vec3::ZERO, Quat::IDENTITY, plank);
        b.orient = Quat::from_rotation_z(-30f32.to_radians());
        b.pos = Vec3::new(-0.3 - 0.06 - 1.0 * 30f32.to_radians().sin(), 1.0 * 30f32.to_radians().cos() + 0.02, 0.0);
        b.prev_pos = b.pos;
        b.prev_orient = b.orient;
        b.owner = 8;
        let ia = w.add_compound(a);
        let ib = w.add_compound(b);
        (w, [ia, ib])
    }

    type State = [u32; 13];

    fn state(c: &Compound) -> State {
        let mut s = [0; 13];
        for (k, v) in c.pos.to_array().into_iter().chain(c.orient.to_array()).chain(c.vel.to_array()).chain(c.ang_vel.to_array()).enumerate() {
            s[k] = v.to_bits();
        }
        s
    }

    /// Every step before `first` the same in both runs, positions,
    /// orientations and velocities, bit for bit; and, when `first` is one
    /// step, on step `first`, where something fell asleep (its velocity set
    /// to nothing), every pose. A sim tick is two steps, and the second may
    /// already differ.
    fn same_until_asleep(reference: &[Vec<State>], now: &[Vec<State>], first: usize, one_step: bool) {
        let differs = (0..first).find(|&k| reference[k] != now[k]);
        assert_eq!(differs, None, "it moved differently before anything slept (at step {first})");
        if one_step {
            let poses = |s: &Vec<State>| s.iter().map(|s| s[..7].to_vec()).collect::<Vec<_>>();
            assert_eq!(poses(&reference[first]), poses(&now[first]), "it fell asleep somewhere else than it was");
        }
    }

    /// Run `steps` of a fixture's world, the reference way or not: every
    /// compound's state each step, the first step anything was asleep after,
    /// and the step all were.
    fn run(reference: bool, steps: usize, fixture: fn() -> (PhysicsWorld, [usize; 2])) -> (Vec<Vec<State>>, Option<usize>, Option<usize>, PhysicsWorld) {
        REFERENCE_SETTLE.with(|r| r.set(reference));
        let (mut w, _) = fixture();
        let (mut states, mut first, mut all) = (Vec::new(), None, None);
        for tick in 0..steps {
            w.step(1.0 / 120.0);
            states.push(w.compounds.iter().map(state).collect());
            if first.is_none() && w.compounds.iter().any(|c| c.asleep) {
                first = Some(tick);
            }
            if all.is_none() && w.compounds.iter().all(|c| c.asleep) {
                all = Some(tick);
            }
        }
        REFERENCE_SETTLE.with(|r| r.set(false));
        (states, first, all, w)
    }

    /// A plank leaning on a wall: it slides down the wall to a low lean,
    /// and once it is still the two are asleep within two seconds; every step
    /// until the first of them slept is the step it always was, bit for bit.
    /// Judged on each one's own move, the plank pressed into the wall every
    /// step and was pushed back out after it, so it never looked still, and
    /// its press woke the wall: twelve seconds in, neither had both asleep.
    #[test]
    fn a_plank_leaning_on_a_wall_falls_asleep_with_it() {
        let (ref_states, ref_first, ref_all, _) = run(true, 1440, leaning);
        let (states, first, all, _) = run(false, 1440, leaning);
        assert_eq!(ref_all, None, "the reference had both asleep at step {ref_all:?}: the fixture proves nothing");
        let first = first.expect("neither ever fell asleep");
        let all = all.expect("never both asleep");
        assert!(all < first + 240, "the first slept at step {first}, both only at step {all}");
        assert!(all < 720, "both asleep only at step {all}");
        let first = first.min(ref_first.unwrap_or(usize::MAX));
        same_until_asleep(&ref_states, &states, first, true);
        // Still asleep at the end, where they were.
        assert!(states[all..].iter().all(|s| *s == states[all]), "asleep, they moved");
    }

    /// Asleep, the plank and the wall report what the pair pass finds
    /// between them, step after step, and the pass compares none of their
    /// parts to find it: what it found the first time it saw them both
    /// asleep, and found again whenever it is asked afresh.
    #[test]
    fn sleepers_touching_are_not_compared_again() {
        let (mut w, [ia, ib]) = leaning();
        let rows = |w: &PhysicsWorld| {
            let mut r: Vec<(usize, u64, [u32; 3], [u32; 3])> = w
                .compound_contacts
                .iter()
                .filter(|c| matches!(c.peer, crate::compound::ContactPeer::Compound(_)))
                .map(|c| (c.compound, c.shape_id, c.point.to_array().map(f32::to_bits), c.normal.to_array().map(f32::to_bits)))
                .collect();
            r.sort();
            r
        };
        for _ in 0..1440 {
            w.step(1.0 / 120.0);
            if w.compounds[ia].asleep && w.compounds[ib].asleep {
                break;
            }
        }
        assert!(w.compounds[ia].asleep && w.compounds[ib].asleep, "fixture: both should fall asleep");
        // Asked afresh: the pass compares their parts.
        w.sleeping_pairs.clear();
        crate::pairs::PAIR_SOLID_TESTS.with(|n| n.set(0));
        w.step(1.0 / 120.0);
        let fresh = rows(&w);
        let compared = crate::pairs::PAIR_SOLID_TESTS.with(|n| n.get());
        assert!(compared > 0, "asked afresh, the pass compared nothing: the fixture proves nothing");
        crate::pairs::PAIR_SOLID_TESTS.with(|n| n.set(0));
        for _ in 0..240 {
            w.step(1.0 / 120.0);
            assert_eq!(rows(&w), fresh, "asleep, what they report changed");
        }
        assert!(w.compounds[ia].asleep && w.compounds[ib].asleep, "they woke with nothing waking them");
        let compared = crate::pairs::PAIR_SOLID_TESTS.with(|n| n.get());
        assert_eq!(compared, 0, "two seconds asleep compared {compared} pairs of parts");
    }

    /// A six-wheeled rover braked on a 20 degree slope of terrain: a
    /// chassis assembly on six wheel bodies held by wheel joints. On a slope
    /// that steep the grip and the brakes leave each wheel turning in place.
    fn rover(braked: bool) -> (crate::sim::Sim, floptle_core::World, floptle_core::Entity, Vec<floptle_core::Entity>) {
        use floptle_core::joint::{Joint, JointKind};
        use floptle_core::math::DVec3;
        use floptle_core::{Name, Parent, RigidBody, Transform, World};
        let tilt = Quat::from_rotation_z(20f32.to_radians());
        let up = tilt * Vec3::Y;
        let along = tilt * Vec3::X;
        let mut field = floptle_field::ChunkField::new(0.75);
        field.fill_with(Vec3::new(-20.0, -10.0, -10.0), Vec3::new(20.0, 8.0, 10.0), |p| p.dot(up), |_| [0.5; 3]);
        let mut ecs = World::default();
        let centre = up * 1.1;
        let chassis = ecs.spawn();
        ecs.insert(chassis, Transform { translation: centre.as_dvec3(), rotation: tilt, scale: Vec3::ONE });
        ecs.insert(chassis, Name("Chassis".into()));
        ecs.insert(chassis, RigidBody { assembly: true, ..Default::default() });
        let part = ecs.spawn();
        ecs.insert(part, Transform::default());
        ecs.insert(part, Parent(chassis));
        ecs.insert(part, RigidBody { kind: floptle_core::BodyKind::Box, half_extents: [1.6, 0.25, 0.9], mass: 300.0, ..Default::default() });
        let mut wheels = Vec::new();
        for (dx, dz) in [(-1.3f32, -1.15f32), (0.0, -1.15), (1.3, -1.15), (-1.3, 1.15), (0.0, 1.15), (1.3, 1.15)] {
            let wh = ecs.spawn();
            let at = centre + along * dx + tilt * Vec3::new(0.0, -0.6, dz);
            ecs.insert(wh, Transform { translation: at.as_dvec3(), rotation: tilt, scale: Vec3::ONE });
            ecs.insert(wh, RigidBody { radius: 0.45, mass: 20.0, friction: 1.0, rotates: true, ..Default::default() });
            ecs.insert(
                wh,
                Joint {
                    kind: JointKind::Wheel,
                    other: "Chassis".into(),
                    axis: [0.0, 1.0, 0.0],
                    stiffness: 3.0,
                    damping: 0.8,
                    motor: braked,
                    motor_speed: 0.0,
                    max_force: 800.0,
                    ..Default::default()
                },
            );
            wheels.push(wh);
        }
        let sim = crate::sim::Sim::build_layered(
            &ecs,
            &[crate::sim::TerrainVolume::new(DVec3::ZERO, &field)],
            GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)),
            DVec3::ZERO,
            floptle_core::Layers::default(),
        );
        (sim, ecs, chassis, wheels)
    }

    /// Every body's and compound's state in a sim.
    fn sim_state(sim: &crate::sim::Sim) -> Vec<State> {
        let body = |b: &crate::body::Body| {
            let mut s = [0; 13];
            for (k, v) in b.pos.to_array().into_iter().chain(b.orient.to_array()).chain(b.vel.to_array()).chain(b.ang_vel.to_array()).enumerate() {
                s[k] = v.to_bits();
            }
            s
        };
        sim.world.compounds.iter().map(state).chain(sim.world.bodies.iter().map(body)).collect()
    }

    /// A rover parked on its brakes: the chassis and all six wheels asleep
    /// together within two seconds, and asleep they stay where they are, the
    /// joints between them left at rest; every tick until then the tick it
    /// always was. Each judged alone, the wheels' grip and the suspension
    /// moved every one a hair each step and the chassis never touched the
    /// ground, so none of them ever slept. Then the motors turn, and the
    /// rover wakes and drives.
    #[test]
    fn a_parked_rover_falls_asleep_wheels_and_all() {
        let run = |reference: bool, ticks: usize| {
            REFERENCE_SETTLE.with(|r| r.set(reference));
            let (mut sim, mut ecs, chassis, wheels) = rover(true);
            let (mut states, mut first, mut all) = (Vec::new(), None, None);
            for tick in 0..ticks {
                sim.sync_joints(&mut ecs);
                sim.step_tick(1.0 / 60.0, None);
                states.push(sim_state(&sim));
                let asleep = sim.world.compounds.iter().map(|c| c.asleep).chain(sim.world.bodies.iter().map(|b| b.asleep));
                let n = asleep.filter(|a| *a).count();
                if first.is_none() && n > 0 {
                    first = Some(tick);
                }
                if all.is_none() && n == 7 {
                    all = Some(tick);
                }
            }
            REFERENCE_SETTLE.with(|r| r.set(false));
            (states, first, all, sim, ecs, chassis, wheels)
        };
        // A minute parked.
        let (ref_states, ref_first, ref_all, ..) = run(true, 360);
        let (states, first, all, mut sim, mut ecs, chassis, wheels) = run(false, 3600);
        assert_eq!(ref_all, None, "the reference had the rover asleep at tick {ref_all:?}: the fixture proves nothing");
        let all = all.expect("the parked rover never fell asleep");
        assert!(all < 120, "the rover was asleep only at tick {all}");
        let first = first.unwrap().min(ref_first.unwrap_or(usize::MAX));
        same_until_asleep(&ref_states, &states, first, false);
        assert!(states[all..].iter().all(|s| *s == states[all]), "asleep, the rover moved");
        // Driven, it wakes and goes.
        for &wh in &wheels {
            ecs.get_mut::<floptle_core::joint::Joint>(wh).unwrap().motor_speed = -120.0;
        }
        let start = sim.compound_of(chassis.index()).unwrap().pos;
        for _ in 0..60 {
            sim.sync_joints(&mut ecs);
            sim.step_tick(1.0 / 60.0, None);
        }
        let c = sim.compound_of(chassis.index()).unwrap();
        assert!(!c.asleep, "its motors turning, the rover slept on");
        assert!(c.pos.distance(start) > 0.5, "its motors turning, the rover went {} m in a second", c.pos.distance(start));
    }

    /// Woken again and again by the same thing, a craft says so while it
    /// counts toward sleep: a contact that wakes it each half second reads
    /// `Contact` from wake to wake, not `Settling`, which named nothing.
    /// Asleep, it reads `Settling` again.
    #[test]
    fn a_craft_woken_again_says_what_woke_it_while_it_counts() {
        use crate::body::WakeReason;
        // The wall of the leaning fixture, its plank taken away.
        let (mut w, [ci, ib]) = leaning();
        w.compounds[ib].active = false;
        for _ in 0..240 {
            w.step(1.0 / 120.0);
        }
        assert!(w.compounds[ci].asleep, "fixture: the craft should be asleep");
        assert_eq!(w.compounds[ci].wake, WakeReason::Settling, "asleep, it named a reason");
        for round in 0..4 {
            w.compounds[ci].wake(WakeReason::Contact);
            let mut counted = 0;
            while !w.compounds[ci].asleep && counted < 240 {
                w.step(1.0 / 120.0);
                counted += 1;
                if !w.compounds[ci].asleep {
                    assert_eq!(w.compounds[ci].wake, WakeReason::Contact, "round {round}, step {counted}: counting, it read {:?}", w.compounds[ci].wake);
                }
            }
            assert!(w.compounds[ci].asleep, "round {round}: woken, it never slept again");
            assert!(counted > 10, "round {round}: woken, it slept again after {counted} steps");
            assert_eq!(w.compounds[ci].wake, WakeReason::Settling, "round {round}: asleep, it still named a reason");
        }
    }

    /// Woken by a contact, counting toward sleep, and then moving on its own,
    /// a craft says it is moving: the most recent cause, not the first. A rover woken by a joint
    /// once and kept awake by its own rocking read `joint` for good.
    #[test]
    fn a_craft_moving_after_a_wake_says_it_is_moving() {
        use crate::body::WakeReason;
        let (mut w, [ci, ib]) = leaning();
        w.compounds[ib].active = false;
        for _ in 0..240 {
            w.step(1.0 / 120.0);
        }
        assert!(w.compounds[ci].asleep, "fixture: the craft should be asleep");
        // Woken, and counting toward sleep again: the contact is still what
        // it is awake for.
        w.compounds[ci].wake(WakeReason::Contact);
        for _ in 0..5 {
            w.step(1.0 / 120.0);
        }
        assert_eq!(w.compounds[ci].wake, WakeReason::Contact, "counting after a contact, it read {:?}", w.compounds[ci].wake);
        w.compounds[ci].vel = Vec3::new(2.0, 0.0, 0.0);
        w.step(1.0 / 120.0);
        assert!(!w.compounds[ci].asleep, "fixture: set moving, the craft slept");
        assert_eq!(w.compounds[ci].wake, WakeReason::Moving, "moving on its own after a contact, it read {:?}", w.compounds[ci].wake);
    }

    /// Woken during a step, a craft that was asleep counts its half second
    /// again before it sleeps, alone or joined: a nudge too small to move it
    /// far wakes it for that long, not for one step. The nudge here is a
    /// speed written straight into it, which the step itself wakes on.
    #[test]
    fn a_woken_craft_counts_its_rest_again() {
        // Alone: the wall of the leaning fixture, its plank taken away.
        let (mut w, [ia, ib]) = leaning();
        w.compounds[ib].active = false;
        for _ in 0..240 {
            w.step(1.0 / 120.0);
        }
        assert!(w.compounds[ia].asleep, "fixture: the wall should be asleep");
        w.compounds[ia].vel = Vec3::new(0.0, 0.051, 0.0);
        let mut awake = 0;
        for _ in 0..240 {
            w.step(1.0 / 120.0);
            if w.compounds[ia].asleep {
                break;
            }
            awake += 1;
        }
        assert!(awake + 1 >= (SLEEP_SETTLE_TIME * 120.0) as usize, "woken, the wall slept again after {awake} steps");
        // Joined: the parked rover, woken by one wheel.
        let (mut sim, mut ecs, chassis, wheels) = rover(true);
        for _ in 0..180 {
            sim.sync_joints(&mut ecs);
            sim.step_tick(1.0 / 60.0, None);
        }
        assert!(sim.compound_of(chassis.index()).unwrap().asleep, "fixture: the rover should be asleep");
        let wheel = sim.world.bodies.iter().position(|b| b.owner == wheels[0].index()).expect("a wheel body");
        sim.world.bodies[wheel].vel = Vec3::new(0.06, 0.0, 0.0);
        let mut awake = 0;
        for _ in 0..120 {
            sim.sync_joints(&mut ecs);
            sim.step_tick(1.0 / 60.0, None);
            if sim.compound_of(chassis.index()).unwrap().asleep {
                break;
            }
            awake += 1;
        }
        assert!(awake + 1 >= (SLEEP_SETTLE_TIME * 60.0) as usize, "woken, the rover slept again after {awake} ticks");
    }

    /// A sled sliding at 30 m/s across terrain finds the ground it reaches
    /// meshed ahead of it: past its first few steps no query meshes a chunk
    /// on the step, and it slides exactly as it does meshing its own.
    #[test]
    fn a_fast_craft_finds_its_ground_meshed_ahead() {
        let run = |reference: bool| {
            REFERENCE_SETTLE.with(|r| r.set(reference));
            let mut field = floptle_field::ChunkField::new(0.75);
            field.fill_slab(Vec3::new(-20.0, -6.0, -20.0), Vec3::new(20.0, 0.0, 200.0), 0.0, [0.5; 3]);
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
            w.add_collider(Box::new(ChunkTerrain::new(field)));
            let sled = boxes(&[(Vec3::new(0.0, 0.26, 0.0), Vec3::new(1.0, 0.25, 2.0)), (Vec3::new(0.0, 0.26, 2.5), Vec3::new(1.0, 0.25, 0.5))], 1);
            let c = Compound::new(Vec3::new(0.0, 0.01, -10.0), Quat::IDENTITY, sled);
            let ci = w.add_compound(c);
            let terrain = |w: &PhysicsWorld| w.colliders[0].shape.chunk_terrain().map(|t| (t.meshed_by_queries(), t.meshed_ahead())).unwrap();
            let mut states = Vec::new();
            let mut early = (0, 0);
            for tick in 0..480 {
                // Held at its speed, as a craft under power is.
                let v = w.compounds[ci].vel;
                w.compounds[ci].vel = Vec3::new(0.0, v.y, 30.0);
                w.step(1.0 / 120.0);
                states.push(state(&w.compounds[ci]));
                if tick == 30 {
                    early = terrain(&w);
                }
            }
            REFERENCE_SETTLE.with(|r| r.set(false));
            (states, early, terrain(&w), w.compounds[ci].pos)
        };
        let (ref_states, _, (ref_queries, _), ref_end) = run(true);
        let (states, (early_queries, _), (queries, ahead), end) = run(false);
        assert!(ref_end.z > 100.0, "fixture: the sled should cover 100 m, it went to {ref_end:?}");
        assert!(ref_queries >= early_queries + 4, "the reference meshed {ref_queries} chunks on the step: the fixture proves nothing");
        assert_eq!(queries, early_queries, "after its first steps the sled meshed {} chunks on the step", queries - early_queries);
        assert!(ahead >= 4, "only {ahead} chunks were meshed ahead");
        assert_eq!(ref_states, states, "meshed ahead, the sled slid differently");
        assert_eq!(ref_end, end);
    }

    /// How far a planet on rails at 347 m/s carries what stands on it in a
    /// 60 Hz tick: 5.79 m.
    const RAILS_TICK: DVec3 = DVec3::new(4.1, 0.6, -4.05);

    /// The terrain's entity, so a carry can name it.
    const RAILS_GROUND: u32 = 77;

    /// How the ground moves in [`rover_on_rails`] and [`raft_on_rails`].
    #[derive(Clone, Copy, PartialEq)]
    enum Rails {
        /// It stands still.
        Still,
        /// It is carried, the sim's frame riding it (`Sim::ride_frame`).
        Ride,
        /// It is carried the way the rails carried it before: re-anchored
        /// at its new place, and every body and assembly shifted after it.
        /// The floating origin stays where it was.
        Shift,
    }

    /// The braked rover on its 20 degree slope for `ticks` 60 Hz ticks, its
    /// ground moving as `rails` says, starting `origin` from the floating
    /// origin, the craft the origin's focus: every tick's state, the first
    /// tick all of it was asleep, and where the chassis ended up on its
    /// ground.
    fn rover_on_rails(rails: Rails, ticks: usize, origin: DVec3) -> (Vec<Vec<State>>, Option<usize>, Vec3) {
        let (mut sim, mut ecs, chassis, _) = rover(true);
        sim.world.colliders[0].eid = Some(RAILS_GROUND);
        sim.world.rebase(origin);
        let (mut states, mut all) = (Vec::new(), None);
        for tick in 0..ticks {
            sim.sync_joints(&mut ecs);
            let focus = match rails {
                Rails::Still => Some(sim.compound_positions()[0].1),
                Rails::Ride => {
                    sim.ride_frame(RAILS_TICK, &[RAILS_GROUND]);
                    Some(sim.compound_positions()[0].1)
                }
                Rails::Shift => {
                    let anchor = sim.world.colliders[0].anchor + RAILS_TICK;
                    sim.set_collider_anchor(RAILS_GROUND, anchor);
                    for (eid, _) in sim.body_positions() {
                        sim.shift_body(eid, RAILS_TICK);
                    }
                    sim.shift_compound(chassis.index(), RAILS_TICK);
                    None
                }
            };
            sim.step_tick(1.0 / 60.0, focus);
            states.push(sim_state(&sim));
            if all.is_none() && sim.world.compounds.iter().all(|c| c.asleep) && sim.world.bodies.iter().all(|b| b.asleep) {
                all = Some(tick);
            }
        }
        let on_ground = sim.compound_of(chassis.index()).unwrap().pos - sim.world.colliders[0].offset();
        (states, all, on_ground)
    }

    /// A raft of 1,000 boxes lying on terrain for `steps` 120 Hz steps, its
    /// ground moving as `rails` says a 60 Hz tick: every step's state, the
    /// first step it was asleep, and where it ended up on its ground.
    fn raft_on_rails(rails: Rails, steps: usize) -> (Vec<State>, Option<usize>, Vec3) {
        let mut field = floptle_field::ChunkField::new(0.75);
        field.fill_slab(Vec3::new(-24.0, -6.0, -24.0), Vec3::new(24.0, 0.0, 24.0), 0.0, [0.5; 3]);
        let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.81, 0.0)));
        w.add_collider(Box::new(ChunkTerrain::new(field)));
        let shapes: Vec<CompoundShape> = (0..1000u64)
            .map(|k| CompoundShape {
                geom: ShapeGeom::Box { half: Vec3::new(0.3, 0.2, 0.3) },
                offset: Vec3::new((k % 32) as f32 * 0.62 - 10.0, 0.21, (k / 32) as f32 * 0.62 - 10.0),
                rot: Quat::IDENTITY,
                mass: 2.0,
                id: k + 1,
            })
            .collect();
        let ci = w.add_compound(Compound::new(Vec3::ZERO, Quat::IDENTITY, shapes));
        let (mut states, mut slept) = (Vec::new(), None);
        for k in 0..steps {
            if k % 2 == 0 {
                match rails {
                    Rails::Still => {}
                    Rails::Ride => w.ride(RAILS_TICK, |_| true),
                    Rails::Shift => {
                        let (anchor, origin) = (w.colliders[0].anchor + RAILS_TICK, w.origin);
                        w.colliders[0].re_anchor(anchor, origin);
                        let c = &mut w.compounds[ci];
                        c.pos += RAILS_TICK.as_vec3();
                        c.prev_pos += RAILS_TICK.as_vec3();
                    }
                }
            }
            w.step(1.0 / 120.0);
            states.push(state(&w.compounds[ci]));
            if slept.is_none() && w.compounds[ci].asleep {
                slept = Some(k);
            }
        }
        let on_ground = w.compounds[ci].pos - w.colliders[0].offset();
        (states, slept, on_ground)
    }

    /// A braked rover and a 1,000-part raft resting on the terrain of a
    /// planet carried on rails at 347 m/s do exactly what they do on ground
    /// that stands still: every tick the same, bit for bit, asleep within
    /// three seconds and asleep for a minute, on the very spot.
    ///
    /// Carried by shifting each body after its ground, the rover kilometres
    /// from the floating origin, as a craft is while its planet carries it
    /// away from where the origin was set, never sleeps; and a sleeper
    /// carried that way creeps over its ground, its place rounded afresh
    /// every tick.
    #[test]
    fn a_rover_and_a_raft_on_a_world_on_rails_sleep_as_on_still_ground() {
        let near = DVec3::ZERO;
        let (still, still_all, still_at) = rover_on_rails(Rails::Still, 3600, near);
        let (ride, ride_all, ride_at) = rover_on_rails(Rails::Ride, 3600, near);
        let all = still_all.expect("fixture: the rover on still ground never fell asleep");
        assert!(all < 180, "fixture: on still ground the rover slept only at tick {all}");
        assert_eq!(ride_all, Some(all), "carried on rails, the rover fell asleep at tick {ride_all:?}, on still ground at {all}");
        let differs = (0..still.len()).find(|&k| still[k] != ride[k]);
        assert_eq!(differs, None, "carried on rails, the rover moved differently from tick {differs:?}");
        assert!(ride[all..].iter().all(|s| *s == ride[all]), "asleep on rails, the rover moved");
        assert_eq!(ride_at, still_at, "carried on rails, the rover ended somewhere else on its ground");
        // The old carry, kilometres out.
        let far = DVec3::new(-2600.0, -300.0, 1800.0);
        let (_, shift_all, _) = rover_on_rails(Rails::Shift, 600, far);
        assert_eq!(shift_all, None, "shifted after its ground 3 km out, the rover slept at tick {shift_all:?}: the fixture proves nothing");

        let (still, still_slept, still_at) = raft_on_rails(Rails::Still, 7200);
        let (ride, ride_slept, ride_at) = raft_on_rails(Rails::Ride, 7200);
        let slept = still_slept.expect("fixture: the raft on still ground never fell asleep");
        assert!(slept < 360, "fixture: on still ground the raft slept only at step {slept}");
        assert_eq!(ride_slept, Some(slept), "carried on rails, the raft fell asleep at step {ride_slept:?}, on still ground at {slept}");
        let differs = (0..still.len()).find(|&k| still[k] != ride[k]);
        assert_eq!(differs, None, "carried on rails, the raft moved differently from step {differs:?}");
        assert_eq!(ride_at, still_at, "carried on rails, the raft ended somewhere else on its ground");
        let (_, _, shift_at) = raft_on_rails(Rails::Shift, 7200);
        let crept = shift_at.distance(still_at);
        assert!(crept > 1e-3, "shifted after its ground, the raft crept only {crept} m in a minute: the fixture proves nothing");
    }

    /// A six-wheeled rover on light tyres and stiff springs, braked on flat
    /// terrain, as Solar's is: a 0.59 chassis on 0.072 tyres, the springs
    /// tuned to the tyre. Parked, it rocks a fraction of a millimetre one
    /// step and back the next.
    fn light_rover() -> (crate::sim::Sim, floptle_core::World) {
        use floptle_core::joint::{Joint, JointKind};
        use floptle_core::math::DVec3;
        use floptle_core::{Name, Parent, RigidBody, Transform, World};
        let mut field = floptle_field::ChunkField::new(0.75);
        field.fill_slab(Vec3::new(-20.0, -10.0, -10.0), Vec3::new(20.0, 0.0, 10.0), 0.0, [0.5; 3]);
        let mut ecs = World::default();
        let centre = Vec3::new(0.0, 0.82, 0.0);
        let chassis = ecs.spawn();
        ecs.insert(chassis, Transform { translation: centre.as_dvec3(), ..Default::default() });
        ecs.insert(chassis, Name("Chassis".into()));
        ecs.insert(chassis, RigidBody { assembly: true, ..Default::default() });
        let part = ecs.spawn();
        ecs.insert(part, Transform::default());
        ecs.insert(part, Parent(chassis));
        ecs.insert(part, RigidBody { kind: floptle_core::BodyKind::Box, half_extents: [0.8, 0.15, 0.5], mass: 0.592, ..Default::default() });
        for (dx, dz) in [(-0.66f32, -0.77f32), (0.0, -0.77), (0.66, -0.77), (-0.66, 0.77), (0.0, 0.77), (0.66, 0.77)] {
            let wh = ecs.spawn();
            ecs.insert(wh, Transform { translation: (centre + Vec3::new(dx, -0.42, dz)).as_dvec3(), ..Default::default() });
            ecs.insert(wh, RigidBody { radius: 0.4, mass: 0.072, friction: 0.7, rotates: true, ..Default::default() });
            ecs.insert(
                wh,
                Joint {
                    kind: JointKind::Wheel,
                    other: "Chassis".into(),
                    axis: [0.0, 1.0, 0.0],
                    other_anchor: [dx, -0.40, dz],
                    stiffness: 8.669,
                    damping: 0.7,
                    motor: true,
                    motor_speed: 0.0,
                    max_force: 3.5637,
                    ..Default::default()
                },
            );
        }
        let sim = crate::sim::Sim::build_layered(
            &ecs,
            &[crate::sim::TerrainVolume::new(DVec3::ZERO, &field)],
            GravityField::uniform(Vec3::new(0.0, -9.71, 0.0)),
            DVec3::ZERO,
            floptle_core::Layers::default(),
        );
        (sim, ecs)
    }

    /// The light rover parked on its brakes falls asleep within three
    /// seconds and stays where it fell asleep. Judged step by step it never
    /// slept: each step the chassis turned more than a step allows and the
    /// next turned it back, so over a tick it moved a hundredth of a
    /// millimetre.
    #[test]
    fn a_rover_rocking_in_place_on_light_tyres_falls_asleep() {
        let (mut sim, mut ecs) = light_rover();
        let (mut all, mut rocked) = (None, 0.0f32);
        let mut asleep_at = Vec::new();
        for tick in 0..600 {
            sim.sync_joints(&mut ecs);
            sim.step_tick(1.0 / 60.0, None);
            let c = &sim.world.compounds[0];
            if tick == 60 {
                let turned = (c.orient * c.prev_orient.inverse()).normalize();
                rocked = 2.0 * turned.xyz().length().atan2(turned.w.abs());
            }
            if all.is_none() && sim.world.compounds.iter().all(|c| c.asleep) && sim.world.bodies.iter().all(|b| b.asleep) {
                all = Some(tick);
                asleep_at = sim_state(&sim);
            }
        }
        assert!(rocked > SLEEP_LINEAR_SPEED / 120.0, "fixture: a second in, the chassis turned only {rocked} rad in a step");
        let all = all.expect("the rover rocking in place never fell asleep");
        assert!(all < 180, "the rover rocking in place slept only at tick {all}");
        assert_eq!(sim_state(&sim), asleep_at, "asleep, the rover moved");
    }

    /// A light crate, a 0.3 m box of 0.14, set down on rough terrain:
    /// asleep within three seconds where it lands, and asleep it stays, not
    /// woken again by the speed it fell asleep with. Judged by its speed
    /// alone, as the reference is, it never slept: each step it ended
    /// spinning a tenth of a radian a second one way or the other, rocking
    /// in place.
    #[test]
    fn a_light_crate_rocking_in_place_falls_asleep_and_stays_asleep() {
        let run = |reference: bool| {
            REFERENCE_SLEEP.with(|r| r.set(reference));
            let mut field = floptle_field::ChunkField::new(0.75);
            field.fill_with(Vec3::new(-8.0, -6.0, -8.0), Vec3::new(8.0, 4.0, 8.0), |p| p.y - 0.3 * (p.x * 0.7).sin() * (p.z * 0.5).cos(), |_| [0.5; 3]);
            let mut w = PhysicsWorld::new(GravityField::uniform(Vec3::new(0.0, -9.71, 0.0)));
            w.add_collider(Box::new(ChunkTerrain::new(field)));
            let mut b = crate::body::Body::boxx(Vec3::new(0.5, 1.0, 0.3), Vec3::new(0.150, 0.136, 0.139));
            b.mass = 0.14;
            b.friction = 0.8;
            b.rotates = true;
            let bi = w.add_body(b);
            let (mut slept, mut woke) = (None, 0);
            for k in 0..1200 {
                w.step(1.0 / 120.0);
                match (slept, w.bodies[bi].asleep) {
                    (None, true) => slept = Some(k),
                    (Some(_), false) => woke += 1,
                    _ => {}
                }
            }
            REFERENCE_SLEEP.with(|r| r.set(false));
            (slept, woke, w.bodies[bi].pos)
        };
        let (ref_slept, ..) = run(true);
        assert_eq!(ref_slept, None, "judged by its speed alone the crate slept at step {ref_slept:?}: the fixture proves nothing");
        let (slept, woke, _) = run(false);
        let slept = slept.expect("the crate rocking in place never fell asleep");
        assert!(slept < 360, "the crate rocking in place slept only at step {slept}");
        assert_eq!(woke, 0, "asleep, the crate was awake again for {woke} steps");
    }
}

/// What floats, and that turning has no say in it: a body that does not
/// rotate displaces the water one that does displaces.
#[cfg(test)]
mod water_float_tests {
    use super::*;
    use crate::gravity::GravityField;
    use crate::water::{WaterShape, WaterVolume};

    const G: Vec3 = Vec3::new(0.0, -9.81, 0.0);
    const DT: f32 = 1.0 / 60.0;

    /// A sea 100 m deep with its surface at y = 0, and nothing else.
    fn sea() -> PhysicsWorld {
        let mut w = PhysicsWorld::new(GravityField::uniform(G));
        w.water.volumes.push(WaterVolume {
            shape: WaterShape::Box { center: Vec3::new(0.0, -50.0, 0.0), half: Vec3::new(100.0, 50.0, 100.0), rot: Quat::IDENTITY },
            density: 1000.0,
            drag: 1.0,
            angular_drag: 1.0,
            frozen: false,
            entity: 7,
            carry: Default::default(),
            swell: None,
        });
        w
    }

    /// One body of each shape, each half as dense as the water against the
    /// sphere that stands in for it, so each should float about half sunk.
    /// The hull and the polygon are lopsided on purpose: their centres of
    /// mass are not their nodes.
    fn shapes() -> Vec<(&'static str, Body)> {
        let wedge = crate::hull::Hull::from_points(&[
            Vec3::new(-0.2, -0.3, -0.4),
            Vec3::new(1.0, -0.3, -0.4),
            Vec3::new(-0.2, -0.3, 0.6),
            Vec3::new(1.0, -0.3, 0.6),
            Vec3::new(-0.2, 0.7, -0.4),
            Vec3::new(-0.2, 0.7, 0.6),
        ])
        .expect("a wedge is a hull");
        let outline = floptle_core::outline::Outline::convex(&[[-0.3, -0.3], [0.9, -0.3], [-0.3, 0.9]]);
        let mut all = vec![
            ("sphere", Body::sphere(Vec3::ZERO, 0.5)),
            ("capsule", Body::capsule(Vec3::ZERO, 0.4, 1.8)),
            ("box", Body::boxx(Vec3::ZERO, Vec3::new(0.5, 0.4, 0.6))),
            ("polygon", Body::polygon(Vec3::ZERO, outline, 0.25)),
            ("hull", Body::hull(Vec3::ZERO, wedge)),
        ];
        for (name, b) in &mut all {
            b.feet = false;
            // A capsule that does not rotate is sized by its own radius (see
            // `Body::water_sphere`), and is made to float as that.
            let r = if *name == "capsule" { b.radius } else { b.bounding_radius() };
            b.mass = 500.0 * 4.0 / 3.0 * core::f32::consts::PI * r * r * r;
        }
        all
    }

    /// Drops `body` from 2 m above the sea and returns its height each tick
    /// for twenty seconds.
    fn drop_in(mut body: Body, rotates: bool) -> Vec<f32> {
        let mut w = sea();
        body.pos = Vec3::new(0.0, 2.0, 0.0);
        body.prev_pos = body.pos;
        body.rotates = rotates;
        let bi = w.add_body(body);
        (0..1200)
            .map(|_| {
                w.step(DT);
                w.bodies[bi].pos.y
            })
            .collect()
    }

    /// Where a body floats: its height over the last two seconds of a drop,
    /// the middle of what is left of its bobbing.
    fn draft(ys: &[f32]) -> f32 {
        let last = &ys[ys.len() - 120..];
        last.iter().sum::<f32>() / last.len() as f32
    }

    /// **A box that does not rotate floats where one that does floats.** Its
    /// buoyancy was sized from the two-centimetre skin its corners carry for
    /// collision, a sphere displacing a few grams, and it sank at full
    /// gravity. Same draft once settled, and the same path down to it, which
    /// is the drag.
    #[test]
    fn a_box_that_does_not_rotate_floats_at_the_draft_of_one_that_does() {
        let (_, body) = shapes().into_iter().find(|(n, _)| *n == "box").unwrap();
        let still = drop_in(body, false);
        let turning = drop_in(body, true);
        let (a, b) = (draft(&still), draft(&turning));
        assert!(b.abs() < 0.2, "fixture: the rotating box floats at y {b}");
        assert!((a - b).abs() < 0.01, "the box that does not rotate floats at y {a}, the one that does at y {b}");
        let apart = still.iter().zip(&turning).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(apart < 0.02, "on the way down the two boxes were {apart} m apart: not the same drag");
    }

    /// **Every shape floats without rotating.** Each is half the water's
    /// density, so each comes to rest at the surface. A sphere, a box and a
    /// hull rest where their rotating twins rest. Two differ from their
    /// twins, as they always have, and are held to that here:
    ///
    /// - a polygon is centred on its node where a rotating one is centred on
    ///   its centre of mass, so a lopsided outline floats higher or lower by
    ///   the distance between the two;
    /// - a capsule is a character, sized by its own radius where a tumbling
    ///   one is sized by its length, and is only asked to float.
    #[test]
    fn every_shape_floats_without_rotating() {
        for (name, body) in shapes() {
            let reach = body.bounding_radius();
            let y = draft(&drop_in(body, false));
            assert!(y > -reach && y < reach, "the {name} that does not rotate ended at y {y}: it is not at the surface");
            if name == "capsule" {
                continue;
            }
            let off_centre = if name == "polygon" { body.com_local().y } else { 0.0 };
            let t = draft(&drop_in(body, true)) + off_centre;
            assert!((y - t).abs() < 0.01, "the {name} that does not rotate floats at y {y}, the one that does at y {t}");
        }
    }

    /// **The water a rotating body feels is its bounding sphere at its
    /// centre of mass**, to the bit, every tick of a drop into a sea: the
    /// speed it ends a step with is the speed it began with, plus gravity,
    /// plus the push and drag of that sphere, and nothing else.
    #[test]
    fn a_rotating_body_feels_the_water_of_its_bounding_sphere_to_the_bit() {
        for (name, mut body) in shapes() {
            let mut w = sea();
            body.pos = Vec3::new(0.0, 2.0, 0.0);
            body.prev_pos = body.pos;
            body.rotates = true;
            let bi = w.add_body(body);
            let mut wet = 0;
            for tick in 0..240 {
                let b = &w.bodies[bi];
                let fell = b.vel + G * DT;
                let push = crate::water::buoyancy_accel(&w.water, b.com(), b.bounding_radius(), b.mass, fell, G, DT);
                wet += push.is_some() as usize;
                let want = fell + push.unwrap_or(Vec3::ZERO) * DT;
                w.step(DT);
                let got = w.bodies[bi].vel;
                assert_eq!(got.to_array().map(f32::to_bits), want.to_array().map(f32::to_bits), "the rotating {name}, tick {tick}: {got} against {want}");
            }
            assert!(wet > 100, "fixture: the {name} was in the water for only {wet} ticks");
        }
    }
}
