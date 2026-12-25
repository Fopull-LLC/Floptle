//! The scene-facing simulation wrapper: builds bodies/colliders from the
//! ECS World's RigidBody nodes, steps physics, and writes transforms back
//! (origin-relative for the floating origin).

use floptle_core::math::{DVec3, EulerRot, Quat, Vec3};
use floptle_core::transform::Transform;
use floptle_core::{world_transform, BodyKind, Entity, RigidBody, World};
use floptle_field::ChunkField;

use crate::body::{Body, BodyShape};
use crate::compound::{Compound, CompoundShape, ShapeGeom};
use crate::gravity::GravityField;
use crate::shapes::{
    BoxShape, CapsuleShape, ChunkTerrain, PolyPrismShape, SphereShape, TriMeshCollider,
};
use crate::world::{BodyHull, PhysicsWorld, RayHit};

/// Drives a [`PhysicsWorld`] from the ECS each Play (Slice 3 bridge): builds bodies
/// from `RigidBody` entities + an SDF terrain collider, advances on a fixed-timestep
/// accumulator decoupled from render fps, and writes resolved positions back to the
/// entities' transforms.
/// One body's link back to its ECS entity, plus its rotation constraint state.
struct BodyLink {
    entity: Entity,
    body: usize,
    lock_rot: [bool; 3],
    /// Local rotation restored on locked axes each writeback: the authored one,
    /// re-captured when a rotation lock engages mid-play (freeze in place).
    rot0: Quat,
    /// Tilt the node so local +Y tracks the body's up (radial-gravity characters).
    align_up: bool,
    /// A script-driven capsule height (`node.height = …`), which outranks the
    /// authored `RigidBody::height` for as long as it is set. Without it the
    /// per-step component sync rebuilt the capsule from the authored height
    /// every step, so a controller writing any other height re-planted the feet
    /// against a shape that had already snapped back — a fixed push along `up`
    /// every frame, which is a character that slowly flies into the sky.
    height_set: Option<f32>,
}

/// One compound assembly's link back to its root entity. Shape ids inside the
/// compound are the part entities' indices (see `Sim::build`'s assembly pass).
struct CompoundLink {
    entity: Entity,
    compound: usize,
}

/// One scripted force held on a compound for the current tick (world frame).
struct HeldForce {
    eid: u32,
    force: Vec3,
    at: Option<DVec3>,
    torque: Vec3,
}

pub struct Sim {
    pub world: PhysicsWorld,
    map: Vec<BodyLink>,
    cmap: Vec<CompoundLink>,
    /// Each compound's (CoM pos, orient) at the start of the last gameplay
    /// tick — the interpolation anchor, like `tick_prev` for bodies.
    tick_prev_c: Vec<(Vec3, Quat)>,
    /// Seconds the frame about to be written back covers: how far the
    /// align-to-gravity tilt eases toward the body's up in one writeback
    /// ([`Self::set_writeback_dt`]). A sixtieth until a driver says.
    writeback_dt: f32,
    /// Scripted forces held on compounds for the current tick (re-armed each
    /// substep, cleared at tick end). World-frame; converted per substep.
    held: Vec<HeldForce>,
    /// Compounds the host's warp rails own this tick (root entity index):
    /// their position and velocity are set from a conic, so a held force
    /// would be discarded and only its torque would act. Neither does.
    coasting: std::collections::HashSet<u32>,
    /// What entered and left water, and when each node was last in it.
    crossings: crate::splash::Crossings,
    /// Body and assembly velocities as the tick began.
    tick_vel: Vec<Vec3>,
    tick_vel_c: Vec<(Vec3, Vec3)>,
    /// Each body of water's slam, by the water's entity.
    water_slam: std::collections::HashMap<u32, f32>,
    /// The simulation's clock a swell is read at, seconds: see
    /// [`Self::set_water_time`].
    water_t: f64,
    accum: f32,
    pub fixed_dt: f32,
    /// The project's resolved layer table (names → bit indices + collision
    /// matrix), captured at build so runtime spawns and live `node.layer`
    /// edits resolve against the same table physics filters with.
    layers: floptle_core::Layers,
    /// Rebase policy: when the focus (active camera) drifts past the
    /// threshold, the sim's local frame recenters on it between fixed steps.
    fo: floptle_core::FloatingOrigin,
    /// Each body's position at the start of the last gameplay tick (sim frame),
    /// aligned with `world.bodies` — [`Self::writeback_interpolated`] lerps
    /// `tick_prev → pos` so rendered motion spans the whole tick, not just the
    /// final physics substep. Empty until [`Self::step_tick`] first runs.
    tick_prev: Vec<Vec3>,
    /// Entity pairs touching as of the last tick (ordered `(min, max)` eids),
    /// with the most recent contact info — diffed each [`Self::step_tick`]
    /// into enter / stay / exit [`TouchEvent`]s.
    touching: std::collections::HashMap<(u32, u32), TouchInfo>,
    /// Events produced by the most recent tick(s), drained by the driver via
    /// [`Self::take_touch_events`] and dispatched to scripts.
    events: Vec<TouchEvent>,
    /// Every compound contact resolved during the last gameplay tick (the
    /// per-substep lists clear on each `world.step`; this accumulates them
    /// across the tick) — the raw material for per-part impact attribution.
    tick_cc: Vec<crate::compound::CompoundContact>,
    /// Static colliders of switched-off nodes, out of the solver and every
    /// query until their node comes back (see [`Self::sync_parked_colliders`]).
    parked: Vec<crate::AnchoredCollider>,
    /// A compound was added or removed since the joints were built, so the
    /// indices they hold may name another: [`Self::sync_joints`] rebuilds.
    joints_stale: bool,
}

/// The last known contact between a touching pair (world coordinates, so a
/// floating-origin rebase between ticks can't skew an exit event's point).
#[derive(Clone, Copy, Debug)]
struct TouchInfo {
    point: DVec3,
    normal: Vec3,
    sensor: bool,
}

/// Identity + filtering a static collider registers with: the source node's
/// layer bit, its entity index (what touch events name as the "other side"),
/// and whether it's a trigger (events only, no blocking).
#[derive(Clone, Copy, Debug)]
pub struct StaticTag {
    pub layer: u8,
    pub eid: u32,
    pub sensor: bool,
}

/// Which edge of a touch a [`TouchEvent`] reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    /// The pair started touching this tick.
    Enter,
    /// Still touching (reported every tick while the contact lasts).
    Stay,
    /// The pair separated this tick (point/normal are the last known contact).
    Exit,
}

/// One collision/trigger event between two scene nodes, produced by
/// [`Sim::step_tick`] and dispatched to both nodes' scripts as
/// `onCollisionEnter/Stay/Exit` (solid) or `onTriggerEnter/Stay/Exit`
/// (`sensor` = a trigger collider was involved).
#[derive(Clone, Copy, Debug)]
pub struct TouchEvent {
    /// Entity indices of the two nodes (order not meaningful).
    pub a: u32,
    pub b: u32,
    pub phase: TouchPhase,
    /// Contact point, absolute world coordinates.
    pub point: DVec3,
    /// Contact normal (unit), pointing out of the surface that was hit.
    pub normal: Vec3,
    /// A trigger (sensor) collider was involved — dispatch the trigger hooks.
    pub sensor: bool,
}

/// How far beyond a craft's parts `Sim::grip` still takes hold, in units.
pub const GRIP_REACH: f32 = 1.0;

/// One terrain volume handed to the sim build: the node's world placement
/// (anchor + rotation + uniform scale) around its node-local field, plus its
/// collision identity (layer bit, entity index for touch events).
pub struct TerrainVolume<'a> {
    pub anchor: DVec3,
    pub field: &'a ChunkField,
    pub layer: u8,
    pub eid: Option<u32>,
    pub rot: Quat,
    pub scale: f32,
    /// Collide with the drawn triangles (`ChunkTerrain::mesh_accurate`) rather
    /// than the field — `Matter::Terrain::collision`.
    pub drawn: bool,
}

impl<'a> TerrainVolume<'a> {
    /// Placement-free volume (identity rotation, unit scale, Default layer,
    /// colliding with the drawn surface).
    pub fn new(anchor: DVec3, field: &'a ChunkField) -> Self {
        Self { anchor, field, layer: 0, eid: None, rot: Quat::IDENTITY, scale: 1.0, drawn: true }
    }
}

/// One body's full dynamic state, in absolute world coordinates (f64 position,
/// floating-origin safe) — the serializable capture the netcode snapshots and
/// prediction rollback restore. See `docs/multiplayer.md` §2/§6.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodySnapshot {
    /// World-space position (absolute — not sim-frame/origin-relative).
    pub pos: DVec3,
    pub vel: Vec3,
    pub grounded: bool,
    /// Sleeping, and how long it has been settling. Part of
    /// the snapshot for the same reason `pos`/`vel` are: a rollback
    /// resimulation restores a body to exactly this state and then replays
    /// it forward, and if the sleep timer were left out, a replay would
    /// restart its settle count from zero instead of picking up where the
    /// live run's did — reaching `asleep` on a different tick than the peer
    /// it is supposed to agree with.
    pub asleep: bool,
    pub sleep_time: f32,
    /// What is left of a one-way drop-through (`Body::drop_through`), so a
    /// replay falls through the same ledge on the same tick.
    pub drop_through: f32,
    /// How a turning body is turned, and how fast: a replay of a crate that
    /// tipped must tip the same way.
    pub orient: Quat,
    pub ang_vel: Vec3,
}

/// What one dynamic body reports to the game each frame — see
/// [`Sim::body_states`].
#[derive(Clone, Copy, Debug)]
pub struct BodyReport {
    pub entity: Entity,
    pub vel: Vec3,
    /// −gravity at the body: Y under normal gravity, radial on a planet.
    pub up: Vec3,
    pub grounded: bool,
    /// Total standing height (a controller writes it to crouch).
    pub height: f32,
    /// The body's own position, absolute world coordinates (not the node's
    /// interpolated render transform).
    pub pos: DVec3,
    /// The floor it is standing on — `Some` exactly when `grounded`.
    pub ground_normal: Option<Vec3>,
    /// The steepest surface it is pressed against, when too steep to stand on.
    pub wall_normal: Option<Vec3>,
    /// The solver is skipping this body until something wakes it.
    pub asleep: bool,
    /// What last woke it or restarted its count toward sleep.
    pub wake: crate::body::WakeReason,
    /// Angular velocity, radians a second about each world axis.
    pub ang_vel: Vec3,
    /// How hard the surfaces it touches pressed on it over the last step,
    /// as a force (mass units times m/s²: kilonewtons with masses in
    /// tonnes): a resting body's weight, a landing's impact while it lasts,
    /// and on a wheel joint's wheel the load its tyre carries. Zero off the
    /// ground.
    pub contact_force: f32,
    /// What the capsule's feet moved the body along `up` in the last tick
    /// (`Body::snap_delta`), and whether that was a step
    /// (`Body::snap_step`).
    pub snap_delta: f32,
    pub snap_step: bool,
}

/// One row of [`Sim::compound_impacts`]: `(root entity index, part = shape_id,
/// sum normal impulse, peak normal speed, peak total speed, world contact point)`.
/// The two speeds let a damage model judge severity by the honest total (energy)
/// while keeping the normal component for square-on landing feel.
pub type CompoundImpact = (u32, u32, f32, f32, f32, DVec3);

/// What a part's hardest contact of the tick was against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImpactPeer {
    /// A node's body or assembly, by entity index: a walker, a crate, another
    /// craft, a static collider that is a node's.
    Node(u32),
    /// A terrain's ground.
    Terrain,
    /// Something with no node: the world's own static geometry.
    World,
}

/// One assembly root's script-visible body state, from [`Sim::compound_states`]:
/// `(root entity index, linear velocity, gravity-up, grounded, world centre of
/// mass, asleep)`.
pub type CompoundState = (u32, Vec3, Vec3, bool, DVec3, bool);

/// The local translation that puts `e` at `world_pos`.
///
/// A body is built from its node's world transform and its position comes
/// back as a world point — but `Transform::translation` is the node's
/// position in its parent's frame. Writing the world point straight into it
/// was right only for a node at the scene root; a body under a group node
/// was displaced by the group's whole transform every frame, so its model
/// (a child, drawn where the node says) stood beside and above the capsule
/// the collider was actually resolving — a character hovering over flat
/// ground by exactly its group's height, and walking into slopes by its
/// group's offset, while every collision measurement read zero.
fn local_translation_for(ecs: &World, e: Entity, world_pos: DVec3) -> DVec3 {
    match ecs.get::<floptle_core::Parent>(e) {
        Some(floptle_core::Parent(p)) => {
            let pw = world_transform(ecs, *p);
            pw.inv_mul(&Transform { translation: world_pos, ..Transform::IDENTITY }).translation
        }
        None => world_pos,
    }
}

/// The local translation and rotation that put `e` at `world_pos` facing
/// `world_rot` — see [`local_translation_for`].
fn local_pose_for(ecs: &World, e: Entity, world_pos: DVec3, world_rot: Quat) -> (DVec3, Quat) {
    match ecs.get::<floptle_core::Parent>(e) {
        Some(floptle_core::Parent(p)) => {
            let pw = world_transform(ecs, *p);
            let l = pw.inv_mul(&Transform {
                translation: world_pos,
                rotation: world_rot,
                ..Transform::IDENTITY
            });
            (l.translation, l.rotation)
        }
        None => (world_pos, world_rot),
    }
}

impl Sim {
    /// Build the sim from the ECS: every `RigidBody` entity becomes a dynamic sphere at
    /// its world position; each terrain volume in `terrains` — `(node world translation,
    /// node-local field)` — becomes its OWN anchored SDF collider, at the field's native
    /// resolution (no combined-grid resolution spread, and exact placement anywhere in
    /// the world). `gravity` is the scene's gravity field with `Point` centers already
    /// converted to the sim frame. `origin` is the world point the sim's local frame is
    /// centered on — pass the play-start focus (rounded to whole units) so the numbers
    /// physics differences stay small even when the scene content sits far out.
    pub fn build(
        ecs: &World,
        terrains: &[(DVec3, &ChunkField)],
        gravity: GravityField,
        origin: DVec3,
    ) -> Self {
        let t: Vec<TerrainVolume> =
            terrains.iter().map(|(a, t)| TerrainVolume::new(*a, t)).collect();
        Self::build_layered(ecs, &t, gravity, origin, floptle_core::Layers::default())
    }

    /// [`Self::build`] with the project's layer table: each terrain tuple
    /// carries its node's resolved layer bit + entity (so touch events can
    /// name the terrain node), every `RigidBody` body resolves its node's
    /// named layer through `layers`, and the collision matrix lands in the
    /// physics world — so body-vs-collider pairs the project excepted never
    /// resolve, and masked raycasts filter with the same bits.
    pub fn build_layered(
        ecs: &World,
        terrains: &[TerrainVolume],
        gravity: GravityField,
        origin: DVec3,
        layers: floptle_core::Layers,
    ) -> Self {
        let mut world = PhysicsWorld::new(gravity);
        world.origin = origin.round();
        world.matrix = layers.matrix;
        for tv in terrains {
            let mut terrain = ChunkTerrain::posed(tv.field.clone(), tv.rot, tv.scale);
            terrain.mesh_accurate = tv.drawn;
            world.add_collider_tagged(
                tv.anchor,
                Box::new(terrain),
                tv.layer,
                tv.eid,
                false,
            );
        }
        let mut map = Vec::new();
        // Collect first (immutable borrow of the ECS) then build the bodies. A Dynamic
        // or Kinematic `RigidBody` becomes a body; a static one becomes a baked
        // immovable collider in the body's shape — no body at all, zero per-tick cost.
        // If the node is *also* flagged `Collidable`/`MeshCollider`, that marker is
        // ignored here (and the editor skips adding a static collider for it), so a
        // body never fights a static shape sitting on top of it.
        // A switched-off node has no body — same rule the editor applies to its static
        // colliders, and it has to be applied here too or a disabled rigidbody keeps
        // falling, pushing and reporting collisions while drawing nothing.
        //
        // A switched-off *static* body is the exception: its collider is baked
        // now with the rest and parked (see `parked`) — the caller parks what is
        // off once it has added its own static colliders. Switching a streamed
        // room on is then a move from one list to the other, not a bake.
        let mut found: Vec<(Entity, RigidBody)> = Vec::new();
        let mut off_statics: Vec<(Entity, RigidBody)> = Vec::new();
        for (e, rb) in ecs.query::<RigidBody>() {
            if is_tilemap(ecs, e) {
                continue;
            }
            if !floptle_core::is_disabled(ecs, e) {
                found.push((e, *rb));
            } else if rb.mode == floptle_core::BodyMode::Static {
                off_statics.push((e, *rb));
            }
        }
        for (e, rb) in &off_statics {
            Self::add_static_body_collider(&mut world, ecs, *e, rb, &layers);
        }
        // Assembly pass first: a Dynamic RigidBody with `assembly` set roots a
        // Compound built from its RigidBody-bearing descendants — those part
        // nodes become the compound's shapes and are claimed out of the plain
        // body/static pass below (a part is not its own body).
        let mut cmap = Vec::new();
        let claimed = Self::build_assemblies(&mut world, ecs, &found, &layers, &mut cmap);
        for (e, rb) in found {
            if claimed.contains(&e.index()) {
                continue;
            }
            if rb.mode == floptle_core::BodyMode::Static {
                Self::add_static_body_collider(&mut world, ecs, e, &rb, &layers);
                continue;
            }
            let (mut b, rot0) = Self::body_from(ecs, e, &rb, world.origin, &layers);
            b.owner = e.index();
            map.push(BodyLink {
                entity: e,
                body: world.add_body(b),
                lock_rot: rb.locks_rot(),
                rot0,
                align_up: rb.align_up,
                height_set: None,
            });
        }
        let mut sim = Self {
            world,
            map,
            cmap,
            tick_prev_c: Vec::new(),
            writeback_dt: 1.0 / 60.0,
            held: Vec::new(),
            coasting: std::collections::HashSet::new(),
            crossings: Default::default(),
            tick_vel: Vec::new(),
            tick_vel_c: Vec::new(),
            water_slam: Default::default(),
            water_t: 0.0,
            accum: 0.0,
            fixed_dt: 1.0 / 120.0,
            layers,
            fo: floptle_core::FloatingOrigin::default(),
            tick_prev: Vec::new(),
            touching: std::collections::HashMap::new(),
            events: Vec::new(),
            tick_cc: Vec::new(),
            parked: Vec::new(),
            joints_stale: false,
        };
        sim.build_joints(ecs);
        if !off_statics.is_empty() {
            sim.park_switched_off(ecs);
        }
        sim
    }

    /// Make the simulation's joints from every node with a `Joint` and a
    /// body. Called once the bodies exist, and again when a body is added at
    /// runtime; a joint that has already broken stays broken.
    pub fn build_joints(&mut self, ecs: &World) {
        use floptle_core::joint::JointKind;
        let broken: Vec<u32> = self.world.joints.iter().filter(|j| j.broken).map(|j| j.owner).collect();
        let joined: Vec<(u32, u32)> = self
            .world
            .joints
            .iter()
            .filter(|j| !j.scripted)
            .filter_map(|j| j.b.map(|b| (self.link_owner(j.a), self.link_owner(b))))
            .collect();
        for (oa, ob) in joined {
            self.world.ignore_pair(oa, ob, Some(0.0));
        }
        // Grips a script made are not the components' to rebuild.
        let (scripted, before): (Vec<crate::joints::JointRt>, Vec<crate::joints::JointRt>) =
            self.world.joints.drain(..).partition(|j| j.scripted);
        self.joints_stale = false;
        let origin = self.world.origin;
        let mut out = Vec::new();
        for (e, jc) in ecs.query::<floptle_core::joint::Joint>() {
            let Some(a) = self.link_of(e) else { continue };
            // The other end: a body named `other`, or a node without one (held
            // where it stands), or nothing at all (the world).
            let other = match jc.other_id {
                Some(id) => ecs.query::<Transform>().find(|(o, _)| o.index() == id && *o != e).map(|(o, _)| o),
                None => (!jc.other.is_empty())
                    .then(|| {
                        ecs.query::<floptle_core::Name>()
                            .find(|(o, n)| n.0 == jc.other && *o != e)
                            .map(|(o, _)| o)
                    })
                    .flatten(),
            };
            let b = other.and_then(|o| self.link_of(o));
            // Two parts of one assembly are one rigid body already.
            if b == Some(a) {
                continue;
            }
            // A joint still between the same two bodies and made the same way
            // keeps what it was made with: where it found the other end, and
            // how the two were turned, are facts about the moment it was made.
            // Measured again at every rebuild (anything added or removed
            // anywhere asks for one), the sag of the moment became the rest,
            // and a parked rover's wheels crept up their mounts. Its settings
            // (motor, brake, limits) are read fresh every step regardless.
            let shape = crate::joints::JointShape::of(jc);
            if let Some(kept) = before.iter().find(|j| j.owner == e.index() && j.a == a && j.b == b && j.built_from == shape) {
                out.push(kept.clone());
                if let Some(bl) = b
                    && !jc.collide_connected
                {
                    let (oa, ob) = (self.link_owner(a), self.link_owner(bl));
                    self.world.ignore_pair(oa, ob, None);
                }
                continue;
            }
            let (pos_a, qa) = self.link_pose(a);
            // An anchor is in its node's space; a compound end keeps it in the
            // compound's own frame, which is not the part node's.
            let anchor_a = self.anchor_in(a, ecs, e, Vec3::from(jc.anchor));
            let pa = pos_a + qa * anchor_a;
            let mut anchor_b = Vec3::from(jc.other_anchor);
            // Left at zero, a pin, weld, slider or wheel joins the bodies where
            // they stand: the other end is the point of the other body under
            // this anchor when play starts. Otherwise a weld between two
            // crates set side by side pulled them into one place.
            if let Some(bl) = b {
                let (pos_b, qb) = self.link_pose(bl);
                if anchor_b == Vec3::ZERO
                    && matches!(
                        jc.kind,
                        JointKind::Hinge | JointKind::Fixed | JointKind::Slider | JointKind::Wheel | JointKind::Ball
                    )
                {
                    anchor_b = qb.inverse() * (pa - pos_b);
                } else if let Some(o) = other {
                    anchor_b = self.anchor_in(bl, ecs, o, anchor_b);
                }
            }
            let world = match (b, other) {
                (Some(_), _) => Vec3::ZERO,
                (None, Some(o)) => {
                    let t = world_transform(ecs, o);
                    (t.translation - origin).as_vec3() + t.rotation * (anchor_b * t.scale)
                }
                (None, None) => pa,
            };
            let pb = match b {
                Some(bl) => {
                    let (p, q) = self.link_pose(bl);
                    p + q * anchor_b
                }
                None => world,
            };
            let qb = b.map_or(Quat::IDENTITY, |bl| self.link_pose(bl).1);
            // The axis is in the other node's space, so it turns with that
            // node, and then into the other end's own frame: a compound's,
            // or a body's that does not turn the way its node is turned.
            let mut axis = Vec3::from(jc.axis).normalize_or(Vec3::Z);
            if let Some(o) = other {
                axis = (qb.inverse() * (world_transform(ecs, o).rotation * axis)).normalize_or(Vec3::Z);
            }
            let angular = jc.kind.turns();
            let to_rad = |v: f32| if angular { v.to_radians() } else { v };
            let length = if jc.length < 0.0 { (pb - pa).length() } else { jc.length };
            let hinge_limits = matches!(jc.kind, JointKind::Hinge | JointKind::Ball);
            out.push(crate::joints::JointRt {
                owner: e.index(),
                kind: jc.kind,
                a,
                b,
                anchor_a,
                anchor_b,
                world,
                axis,
                rel0: qa.inverse() * qb,
                length,
                limit: jc.limit,
                min: if hinge_limits { jc.min.to_radians() } else { jc.min },
                max: if hinge_limits { jc.max.to_radians() } else { jc.max },
                motor: jc.motor,
                motor_speed: to_rad(jc.motor_speed),
                max_force: jc.max_force,
                stiffness: jc.stiffness,
                damping: jc.damping,
                spring_rate: jc.spring_rate,
                damper_bump: jc.damper_bump,
                damper_rebound: jc.damper_rebound,
                break_force: jc.break_force,
                broken: jc.broken || broken.contains(&e.index()),
                reported: jc.broken,
                target: jc.target.map(|t| (DVec3::from(t) - origin).as_vec3()),
                force: 0.0,
                position: 0.0,
                speed: 0.0,
                settle_travel: f32::NAN,
                servo: jc.servo,
                goal: if hinge_limits { jc.goal.to_radians() } else { jc.goal },
                steer: jc.steer.to_radians(),
                scripted: false,
                on_collider: None,
                collider_eid: None,
                park: None,
                servo_sum: 0.0,
                built_from: crate::joints::JointShape::of(jc),
            });
            // A joined pair does not collide unless asked to: a hinged arm
            // sits inside the shoulder it hangs from.
            if let Some(bl) = b
                && !jc.collide_connected
            {
                let (oa, ob) = (self.link_owner(a), self.link_owner(bl));
                self.world.ignore_pair(oa, ob, None);
            }
        }
        out.extend(scripted);
        self.world.joints = out;
    }

    /// Weld the assembly rooted at `root_eid` to what is at world point `at`
    /// (`assembly.grip`): to `target` (a node with a body, any node of an
    /// assembly, or a node with static colliders such as a terrain) or, with
    /// none, to whatever static collider is nearest the point, else to the
    /// world there. The pair keeps the pose it has now, and a grip on a
    /// collider rides it when it moves (a planet on its rails). It lets go
    /// past `break_force` (0: never). Returns false when there is no such
    /// assembly, or the target is the assembly itself.
    pub fn grip(&mut self, root_eid: u32, at: DVec3, target: Option<u32>, break_force: f32) -> bool {
        use crate::joints::Link;
        let Some(ci) = self.cmap.iter().find(|l| l.entity.index() == root_eid).map(|l| l.compound) else {
            return false;
        };
        let a = Link::Compound(ci);
        let p = (at - self.world.origin).as_vec3();
        let (pos_a, qa) = self.link_pose(a);
        // A grip is made where the craft touches: a point well clear of every
        // part is a point worked out from somewhere the craft is not, and a
        // weld that far out tears the craft about its lever.
        if (p - pos_a).length() > self.world.compounds[ci].reach() + GRIP_REACH {
            return false;
        }
        let anchor_a = qa.inverse() * (p - pos_a);
        let other = target.and_then(|eid| {
            if let Some(l) = self.map.iter().find(|l| l.entity.index() == eid) {
                return Some(Link::Body(l.body));
            }
            if let Some(l) = self.cmap.iter().find(|l| l.entity.index() == eid) {
                return Some(Link::Compound(l.compound));
            }
            self.world.compounds.iter().position(|c| c.shapes.iter().any(|s| s.id == eid as u64)).map(Link::Compound)
        });
        if other == Some(a) {
            return false;
        }
        // No body to hold: the static collider of the target node, or the
        // nearest one to the point.
        let collider = if other.is_some() {
            None
        } else {
            let cols = &self.world.colliders;
            let near = |i: &usize| cols[*i].distance(p).abs();
            match target {
                Some(eid) => (0..cols.len()).filter(|&i| cols[i].eid == Some(eid)).min_by(|x, y| near(x).total_cmp(&near(y))),
                None => (0..cols.len()).filter(|&i| !cols[i].sensor && near(&i) < 1.0).min_by(|x, y| near(x).total_cmp(&near(y))),
            }
        };
        let (anchor_b, world, qb) = match other {
            Some(bl) => {
                let (pos_b, qb) = self.link_pose(bl);
                (qb.inverse() * (p - pos_b), Vec3::ZERO, qb)
            }
            None => match collider {
                Some(i) => (Vec3::ZERO, p - self.world.colliders[i].offset(), Quat::IDENTITY),
                None => (Vec3::ZERO, p, Quat::IDENTITY),
            },
        };
        self.world.joints.push(crate::joints::JointRt {
            owner: root_eid,
            kind: floptle_core::joint::JointKind::Fixed,
            a,
            b: other,
            anchor_a,
            anchor_b,
            world,
            axis: Vec3::Z,
            rel0: qa.inverse() * qb,
            length: 0.0,
            limit: false,
            min: 0.0,
            max: 0.0,
            motor: false,
            motor_speed: 0.0,
            max_force: 0.0,
            stiffness: 0.0,
            damping: 0.0,
            spring_rate: 0.0,
            damper_bump: 0.0,
            damper_rebound: 0.0,
            break_force,
            broken: false,
            reported: false,
            target: None,
            force: 0.0,
            position: 0.0,
            speed: 0.0,
            settle_travel: f32::NAN,
            servo: false,
            goal: 0.0,
            steer: 0.0,
            scripted: true,
            on_collider: collider,
            collider_eid: collider.and_then(|i| self.world.colliders[i].eid),
            park: None,
            servo_sum: 0.0,
            built_from: crate::joints::JointShape::of(&floptle_core::joint::Joint::default()),
        });
        if let Some(bl) = other {
            let ob = self.link_owner(bl);
            self.world.ignore_pair(root_eid, ob, None);
        }
        true
    }

    /// Let go of every grip the assembly rooted at `root_eid` holds.
    pub fn release_grips(&mut self, root_eid: u32) {
        let mut freed = Vec::new();
        self.world.joints.retain(|j| {
            let keep = !(j.scripted && j.owner == root_eid);
            if !keep && let Some(b) = j.b {
                freed.push(b);
            }
            keep
        });
        for b in freed {
            let ob = self.link_owner(b);
            self.world.ignore_pair(root_eid, ob, Some(0.0));
        }
    }

    /// Whether the assembly rooted at `root_eid` holds an unbroken grip.
    pub fn gripped(&self, root_eid: u32) -> bool {
        self.world.joints.iter().any(|j| j.scripted && j.owner == root_eid && !j.broken)
    }

    /// Point every grip on a collider back at it after the collider list
    /// changed (by the node it belongs to), so a streamed chunk does not
    /// leave a grip holding some other collider.
    fn refind_grip_colliders(&mut self) {
        for j in &mut self.world.joints {
            let (Some(i), Some(eid)) = (j.on_collider, j.collider_eid) else { continue };
            if self.world.colliders.get(i).is_some_and(|c| c.eid == Some(eid)) {
                continue;
            }
            j.on_collider = self.world.colliders.iter().position(|c| c.eid == Some(eid));
            // What it held has gone: it lets go.
            if j.on_collider.is_none() {
                j.broken = true;
            }
        }
    }

    /// What a joint on node `e` holds: its body, or the compound of the
    /// assembly it is the root or a part of.
    fn link_of(&self, e: Entity) -> Option<crate::joints::Link> {
        use crate::joints::Link;
        if let Some(l) = self.map.iter().find(|l| l.entity == e) {
            return Some(Link::Body(l.body));
        }
        if let Some(l) = self.cmap.iter().find(|l| l.entity == e) {
            return Some(Link::Compound(l.compound));
        }
        let id = e.index() as u64;
        self.world
            .compounds
            .iter()
            .position(|c| c.shapes.iter().any(|s| s.id == id))
            .map(Link::Compound)
    }

    /// A link's position and turn, sim frame: what its anchors hang from.
    fn link_pose(&self, l: crate::joints::Link) -> (Vec3, Quat) {
        match l {
            crate::joints::Link::Body(i) => (self.world.bodies[i].pos, self.world.bodies[i].orient),
            crate::joints::Link::Compound(i) => (self.world.compounds[i].pos, self.world.compounds[i].orient),
        }
    }

    /// The node a link belongs to, for the pair filter.
    fn link_owner(&self, l: crate::joints::Link) -> u32 {
        match l {
            crate::joints::Link::Body(i) => self.world.bodies[i].owner,
            crate::joints::Link::Compound(i) => self.world.compounds[i].owner,
        }
    }

    /// An anchor given in node `e`'s own space, in link `l`'s frame. Either
    /// way the point goes through the node's scale and turn first: a body's
    /// frame is its own turn, which is not its node's for one that does not
    /// turn, and a compound's is its centre of mass and turn.
    ///
    /// For a compound the point is taken against the assembly's root node,
    /// both read from the nodes, and only then into the compound's frame:
    /// the same rule `compound_from` lays the parts out by. A node is drawn
    /// where its body was partway through the last tick, and on a planet
    /// moving on its rails that is a tick's carry behind the body, so going
    /// straight from the node's world pose put the pivot of an arm hinged to
    /// its chassis half a metre from where the script asked for it.
    fn anchor_in(&self, l: crate::joints::Link, ecs: &World, e: Entity, local: Vec3) -> Vec3 {
        match l {
            // In the node's space, so scaled and turned with the node, and
            // then into the body's frame: a body that does not turn, or one
            // whose shape has no corners, need not be turned like its node.
            crate::joints::Link::Body(i) => {
                let wt = world_transform(ecs, e);
                self.world.bodies[i].orient.inverse() * (wt.rotation * (local * wt.scale))
            }
            crate::joints::Link::Compound(i) => {
                let c = &self.world.compounds[i];
                let wt = world_transform(ecs, e);
                if let Some(root) = self.cmap.iter().find(|l| l.compound == i).map(|l| l.entity) {
                    let rt = world_transform(ecs, root);
                    let world = wt.translation + (wt.rotation * (local * wt.scale)).as_dvec3();
                    let in_root = (rt.rotation.inverse() * (world - rt.translation).as_vec3())
                        / rt.scale.max(Vec3::splat(1e-6));
                    return in_root + c.local_origin;
                }
                let p = (wt.translation - self.world.origin).as_vec3() + wt.rotation * (local * wt.scale);
                c.orient.inverse() * (p - c.pos)
            }
        }
    }

    /// Keep each joint's settings in step with its component (an Inspector
    /// edit, a script turning a motor on or moving a target), and hand back
    /// what the physics learned: whether it broke, and the force it carried.
    pub fn sync_joints(&mut self, ecs: &mut World) {
        use floptle_core::joint::JointKind;
        self.refind_grip_colliders();
        // A joint added, removed or reshaped since the last build (a script's
        // `setJoint`, an Inspector edit while playing) rebuilds them all,
        // keeping whatever has broken broken.
        let wanted: Vec<(u32, crate::joints::JointShape)> = ecs
            .query::<floptle_core::joint::Joint>()
            .filter(|(e, _)| self.link_of(*e).is_some())
            .map(|(e, j)| (e.index(), crate::joints::JointShape::of(j)))
            .collect();
        let built: Vec<(u32, crate::joints::JointShape)> = self
            .world
            .joints
            .iter()
            .filter(|j| !j.scripted)
            .map(|j| (j.owner, j.built_from.clone()))
            .collect();
        if wanted != built || self.joints_stale {
            self.build_joints(ecs);
        }
        let origin = self.world.origin;
        for j in &mut self.world.joints {
            if j.scripted {
                continue;
            }
            let Some(e) = ecs.entity_with::<floptle_core::joint::Joint>(j.owner) else { continue };
            let Some(jc) = ecs.get_mut::<floptle_core::joint::Joint>(e) else { continue };
            let angular = j.kind.turns();
            j.motor = jc.motor;
            j.motor_speed = if angular { jc.motor_speed.to_radians() } else { jc.motor_speed };
            j.max_force = jc.max_force;
            j.stiffness = jc.stiffness;
            j.damping = jc.damping;
            j.spring_rate = jc.spring_rate;
            j.damper_bump = jc.damper_bump;
            j.damper_rebound = jc.damper_rebound;
            j.break_force = jc.break_force;
            j.limit = jc.limit;
            j.servo = jc.servo;
            j.goal = if j.kind == JointKind::Hinge { jc.goal.to_radians() } else { jc.goal };
            j.steer = jc.steer.to_radians();
            if matches!(j.kind, JointKind::Hinge | JointKind::Ball) {
                j.min = jc.min.to_radians();
                j.max = jc.max.to_radians();
            } else {
                j.min = jc.min;
                j.max = jc.max;
            }
            if jc.length >= 0.0 {
                j.length = jc.length;
            }
            j.target = jc.target.map(|t| (DVec3::from(t) - origin).as_vec3());
            // A break is reported once; a script that then clears `broken`
            // mends the joint.
            if j.broken {
                if j.reported && !jc.broken {
                    j.broken = false;
                    j.reported = false;
                } else {
                    jc.broken = true;
                    j.reported = true;
                }
            }
            jc.force = j.force;
            let angular = j.kind.turns();
            let shown = |v: f32| if angular { v.to_degrees() } else { v };
            jc.position = shown(j.position);
            jc.speed = shown(j.speed);
        }
    }

    /// Take the static colliders of switched-off nodes out of the world, and
    /// put back those whose node is on again. `off(eid)` says whether node
    /// `eid` is switched off. Returns whether anything moved.
    ///
    /// Switching a node off used to leave its colliders standing: the sim is
    /// built once, from the nodes that were on then, so a level turned off by
    /// a script kept its invisible floors and walls. Rebuilding the sim to
    /// drop them re-imports every collidable model, which is a hitch; parking
    /// costs one reindex of what is left.
    pub fn sync_parked_colliders(&mut self, off: impl Fn(u32) -> bool) -> bool {
        let is_off = |c: &crate::AnchoredCollider| c.eid.is_some_and(&off);
        let leaving = self.world.colliders.iter().any(is_off);
        let returning = self.parked.iter().any(|c| !is_off(c));
        if !leaving && !returning {
            return false;
        }
        let origin = self.world.origin;
        let mut live = Vec::with_capacity(self.world.colliders.len());
        let mut parked = Vec::with_capacity(self.parked.len());
        for c in std::mem::take(&mut self.world.colliders) {
            if is_off(&c) { parked.push(c) } else { live.push(c) }
        }
        for mut c in std::mem::take(&mut self.parked) {
            if is_off(&c) {
                parked.push(c);
            } else {
                // The world may have rebased while it was away.
                let anchor = c.anchor;
                c.re_anchor(anchor, origin);
                live.push(c);
            }
        }
        self.parked = parked;
        self.world.set_colliders(live);
        true
    }

    /// How many static colliders are parked for switched-off nodes.
    pub fn parked_colliders(&self) -> usize {
        self.parked.len()
    }

    /// Park every collider and switch off every body whose node is switched
    /// off in `ecs`, as of now: what a fresh build does once every static
    /// collider is in (one walk of the scene, at build time).
    pub fn park_switched_off(&mut self, ecs: &World) {
        let mut sw = floptle_core::SwitchIndex::new();
        sw.refresh(ecs);
        let off = |eid: u32| ecs.entity_with::<floptle_core::transform::Transform>(eid).is_some_and(|e| sw.is_off(e));
        self.sync_parked_colliders(off);
        self.sync_switched_off(off);
    }

    /// What the sim holds, for `perf.world()`: `(bodies, simulated, switched
    /// off, asleep, live static colliders, parked colliders)`. Bodies and
    /// assemblies together.
    pub fn census(&self) -> (u32, u32, u32, u32, u32, u32) {
        let (mut all, mut live, mut off, mut asleep) = (0u32, 0u32, 0u32, 0u32);
        for b in &self.world.bodies {
            all += 1;
            if b.off {
                off += 1;
            } else {
                live += 1;
                asleep += u32::from(b.asleep);
            }
        }
        for c in &self.world.compounds {
            all += 1;
            if c.off {
                off += 1;
            } else {
                live += 1;
                asleep += u32::from(c.asleep);
            }
        }
        (all, live, off, asleep, self.world.colliders.len() as u32, self.parked.len() as u32)
    }

    /// Build every compound assembly: for each Dynamic `RigidBody` with
    /// `assembly` set, gather the RigidBody-bearing descendant nodes (nearest
    /// assembly ancestor wins when they nest), turn each into an oriented
    /// [`CompoundShape`] at its offset from the root (shape id = the part
    /// entity's index), and register one [`Compound`] linked to the root.
    /// Returns every claimed entity index (roots and parts) so the caller's
    /// plain-body pass skips them. Roots with no shaped parts are skipped
    /// entirely (an empty vessel simulates as nothing, and stays claimed so
    /// it doesn't fall back to a stray sphere body).
    fn build_assemblies(
        world: &mut PhysicsWorld,
        ecs: &World,
        found: &[(Entity, RigidBody)],
        layers: &floptle_core::Layers,
        cmap: &mut Vec<CompoundLink>,
    ) -> std::collections::HashSet<u32> {
        use std::collections::HashSet;
        let mut claimed: HashSet<u32> = HashSet::new();
        let is_root = |e: Entity| {
            found.iter().any(|(fe, frb)| {
                *fe == e && frb.assembly && frb.mode == floptle_core::BodyMode::Dynamic
            })
        };
        let roots: Vec<(Entity, RigidBody)> =
            found.iter().filter(|(e, _)| is_root(*e)).copied().collect();
        if roots.is_empty() {
            return claimed;
        }
        for (root, _) in &roots {
            claimed.insert(root.index());
        }
        // Assign each non-root RigidBody node to its nearest assembly-root
        // ancestor (if any) by walking Parent links (bounded like
        // `world_transform`'s cycle guard).
        let mut parts: Vec<Vec<(Entity, RigidBody)>> = vec![Vec::new(); roots.len()];
        for (e, rb) in found {
            if is_root(*e) {
                continue;
            }
            let mut cur = *e;
            for _ in 0..64 {
                let Some(floptle_core::Parent(p)) = ecs.get::<floptle_core::Parent>(cur).copied()
                else {
                    break;
                };
                if let Some(ri) = roots.iter().position(|(r, _)| *r == p) {
                    parts[ri].push((*e, *rb));
                    claimed.insert(e.index());
                    break;
                }
                if is_root(p) {
                    break; // unreachable given the position() above; guard anyway
                }
                cur = p;
            }
        }
        for (ri, (root, root_rb)) in roots.iter().enumerate() {
            if parts[ri].is_empty() {
                continue;
            }
            let mut c = Self::compound_from(ecs, *root, root_rb, &parts[ri], world.origin, layers);
            c.owner = root.index();
            let idx = world.add_compound(c);
            cmap.push(CompoundLink { entity: *root, compound: idx });
        }
        claimed
    }

    /// Build one assembly's [`Compound`] from its root pose + part nodes. Each
    /// part contributes its RigidBody shape at its offset/orientation relative
    /// to the root, weighted by its `mass`; the shape id is the part entity's
    /// index (how contacts/splits name parts back to nodes).
    fn compound_from(
        ecs: &World,
        root: Entity,
        root_rb: &RigidBody,
        parts: &[(Entity, RigidBody)],
        origin: DVec3,
        layers: &floptle_core::Layers,
    ) -> Compound {
        let root_wt = world_transform(ecs, root);
        let root_pos = (root_wt.translation - origin).as_vec3();
        let inv_rot = root_wt.rotation.inverse();
        let shapes = parts
            .iter()
            .map(|(pe, prb)| {
                let wt = world_transform(ecs, *pe);
                // Part pose in the root's frame (f64 subtraction first).
                let offset = (inv_rot * (wt.translation - root_wt.translation).as_vec3())
                    / root_wt.scale.max(Vec3::splat(1e-6));
                let rot = (inv_rot * wt.rotation).normalize();
                // In the part's space, scaled with it, like its box.
                let r = prb.world_radius(wt.scale);
                let mut mesh_mid = Vec3::ZERO;
                let geom = match prb.kind {
                    BodyKind::Sphere => ShapeGeom::Sphere { radius: r },
                    BodyKind::Capsule => ShapeGeom::Capsule {
                        radius: r,
                        half_height: (prb.world_height(wt.scale) * 0.5 - r).max(0.0),
                    },
                    BodyKind::Box => {
                        let h = prb.half_extents;
                        let s = wt.scale;
                        ShapeGeom::Box { half: Vec3::new(h[0] * s.x, h[1] * s.y, h[2] * s.z) }
                    }
                    // A part of an assembly is a box around its outline: a
                    // compound tumbles in 3D, where an outline has no depth
                    // to turn through.
                    BodyKind::Polygon => {
                        let s = wt.scale;
                        let [hx, hy] = polygon_outline(ecs, *pe, prb).half_extents();
                        ShapeGeom::Box { half: Vec3::new(hx, hy, prb.half_extents[2] * s.z.abs()) }
                    }
                    // A mesh part is the box around its mesh: an assembly's
                    // parts are spheres, capsules and boxes.
                    BodyKind::Mesh => {
                        let (lo, hi) = mesh_hull(ecs, *pe)
                            .map(|h| h.bounds())
                            .unwrap_or_else(|| {
                                let h = Vec3::from(prb.half_extents) * wt.scale.abs();
                                (-h, h)
                            });
                        mesh_mid = (lo + hi) * 0.5;
                        ShapeGeom::Box { half: ((hi - lo) * 0.5).max(Vec3::splat(1e-3)) }
                    }
                };
                let offset = offset + (rot * mesh_mid) / root_wt.scale.max(Vec3::splat(1e-6));
                CompoundShape {
                    geom,
                    offset,
                    rot,
                    mass: prb.mass.max(1e-3),
                    id: pe.index() as u64,
                }
            })
            .collect();
        let mut c = Compound::new(root_pos, root_wt.rotation, shapes);
        c.restitution = root_rb.restitution;
        c.friction = root_rb.friction;
        c.use_gravity = root_rb.gravity;
        c.layer = layers.index_for(ecs, root);
        c
    }

    /// The layer table this sim resolves named layers with (the editor uses it
    /// to compute static colliders' layer bits with the same rules).
    pub fn layers(&self) -> &floptle_core::Layers {
        &self.layers
    }

    /// Build one `RigidBody` entity's dynamic body (sim frame) — shared by
    /// [`Self::build`] and runtime spawns ([`Self::add_body_for`]).
    fn body_from(
        ecs: &World,
        e: Entity,
        rb: &RigidBody,
        origin: DVec3,
        layers: &floptle_core::Layers,
    ) -> (Body, Quat) {
        let wt = world_transform(ecs, e);
        // Sim frame: subtract the origin in f64 first, then narrow — the residual
        // is small and exact no matter how far out the node sits.
        let pos = (wt.translation - origin).as_vec3();
        // A sphere's and a capsule's size are the node's, scaled with it, as
        // a box's half-extents are.
        let r = rb.world_radius(wt.scale);
        let mut b = match rb.kind {
            BodyKind::Sphere => Body::sphere(pos, r),
            BodyKind::Capsule => Body::capsule(pos, r, rb.world_height(wt.scale)),
            BodyKind::Box => {
                let s = wt.scale;
                let h = rb.half_extents;
                Body::boxx(pos, Vec3::new(h[0] * s.x, h[1] * s.y, h[2] * s.z))
            }
            BodyKind::Polygon => {
                let s = wt.scale;
                Body::polygon(pos, polygon_outline(ecs, e, rb), rb.half_extents[2] * s.z)
            }
            BodyKind::Mesh => match mesh_hull(ecs, e) {
                Some(h) => Body::hull(pos, h),
                None => {
                    let s = wt.scale.abs();
                    let h = rb.half_extents;
                    Body::boxx(pos, Vec3::new(h[0] * s.x, h[1] * s.y, h[2] * s.z))
                }
            },
        };
        // A shape with corners starts at the node's rotation, turning or not,
        // so what collides is what is drawn: a crate placed at 30° rests at
        // 30° instead of colliding square while it is drawn tilted.
        if has_corners(&b.shape) {
            b.orient = wt.rotation;
            b.prev_orient = wt.rotation;
        }
        b.restitution = rb.restitution;
        b.friction = rb.friction;
        b.slope_limit = rb.slope_limit.clamp(0.0, 90.0).to_radians();
        b.ground_snap = rb.ground_snap;
        b.use_gravity = rb.gravity;
        b.mass = rb.mass.max(1e-4);
        b.lock_pos = rb.locks_pos();
        b.layer = layers.index_for(ecs, e);
        b.kinematic = rb.mode == floptle_core::BodyMode::Kinematic;
        // A Trigger on a rigidbody node makes the body a sensor: it never
        // blocks or gets blocked, but overlap fires the trigger hooks —
        // moving pickups, projectiles that pass through, sweeping zones.
        b.sensor = ecs.get::<floptle_core::Trigger>(e).is_some();
        b.pushbox_only = rb.pushbox_only;
        b.lock_rot = rb.locks_rot();
        b.rotates = turns(rb);
        if b.rotates {
            // A turning body carries the node's whole rotation, so a crate
            // placed tilted collides tilted.
            b.orient = wt.rotation;
            b.prev_orient = wt.rotation;
        }
        let rot0 = ecs.get::<Transform>(e).map(|t| t.rotation).unwrap_or(Quat::IDENTITY);
        (b, rot0)
    }

    /// A static-mode `RigidBody`: bake an immovable collider in the body's
    /// shape (sphere / capsule / box, sized by its params) at the node's world
    /// pose — the cheapest way to make something solid. Touch events still
    /// name the node (`eid`); it just never simulates.
    fn add_static_body_collider(
        world: &mut PhysicsWorld,
        ecs: &World,
        e: Entity,
        rb: &RigidBody,
        layers: &floptle_core::Layers,
    ) {
        let wt = world_transform(ecs, e);
        let (layer, eid) = (layers.index_for(ecs, e), Some(e.index()));
        // A Trigger alongside a Static-mode rigidbody = a baked sensor in the
        // body's shape: never blocks, overlap fires the trigger hooks.
        let sensor = ecs.get::<floptle_core::Trigger>(e).is_some();
        let r = rb.world_radius(wt.scale);
        match rb.kind {
            BodyKind::Sphere => {
                world.add_collider_tagged(
                    wt.translation,
                    Box::new(SphereShape { center: Vec3::ZERO, radius: r }),
                    layer,
                    eid,
                    sensor,
                );
            }
            BodyKind::Capsule => {
                let u = (wt.rotation * Vec3::Y).try_normalize().unwrap_or(Vec3::Y);
                let half = (rb.world_height(wt.scale) * 0.5 - r).max(0.0);
                world.add_collider_tagged(
                    wt.translation,
                    Box::new(CapsuleShape { a: -u * half, b: u * half, radius: r }),
                    layer,
                    eid,
                    sensor,
                );
            }
            BodyKind::Box => {
                let s = wt.scale;
                let h = rb.half_extents;
                world.add_collider_tagged(
                    wt.translation,
                    Box::new(BoxShape::new(
                        Vec3::ZERO,
                        Vec3::new(h[0] * s.x, h[1] * s.y, h[2] * s.z),
                        wt.rotation,
                    )),
                    layer,
                    eid,
                    sensor,
                );
            }
            BodyKind::Polygon => {
                let pts: Vec<floptle_core::math::Vec2> = polygon_outline(ecs, e, rb)
                    .points()
                    .iter()
                    .map(|q| floptle_core::math::Vec2::new(q[0], q[1]))
                    .collect();
                let half_z = rb.half_extents[2] * wt.scale.z;
                if let Some(shape) = PolyPrismShape::new(Vec3::ZERO, &pts, half_z, wt.rotation) {
                    world.add_collider_tagged(wt.translation, Box::new(shape), layer, eid, sensor);
                }
            }
            // The exact triangles, turned and scaled with the node; a box
            // of the mesh's size when there is no geometry to read.
            BodyKind::Mesh => {
                let s = wt.scale;
                match ecs.get::<crate::hull::BodyGeometry>(e).filter(|g| g.indices.len() >= 3) {
                    Some(g) => {
                        let verts: Vec<Vec3> = g.verts.iter().map(|v| wt.rotation * (*v * s)).collect();
                        world.add_collider_tagged(
                            wt.translation,
                            Box::new(TriMeshCollider::labelled(&verts, &g.indices, &[], Vec::new())),
                            layer,
                            eid,
                            sensor,
                        );
                    }
                    None => {
                        let h = rb.half_extents;
                        world.add_collider_tagged(
                            wt.translation,
                            Box::new(BoxShape::new(Vec3::ZERO, Vec3::new(h[0] * s.x, h[1] * s.y, h[2] * s.z).abs(), wt.rotation)),
                            layer,
                            eid,
                            sensor,
                        );
                    }
                }
            }
        }
    }

    /// Register a body for a runtime-spawned `RigidBody` node (`net.spawn`, or
    /// a replicated spawn arriving mid-play) — the live-session counterpart of
    /// [`Self::build`]'s pass. No-op (false) if the entity has no RigidBody or
    /// already has a body.
    pub fn add_body_for(&mut self, e: Entity, ecs: &World) -> bool {
        if self.map.iter().any(|l| l.entity == e) {
            return false;
        }
        let Some(rb) = ecs.get::<RigidBody>(e).copied() else { return false };
        if is_tilemap(ecs, e) {
            return false;
        }
        // Assembly roots register via `add_compound_for`, and a part node
        // under an assembly root is a compound shape, not its own body.
        if rb.assembly && rb.mode == floptle_core::BodyMode::Dynamic {
            return false;
        }
        {
            let mut cur = e;
            for _ in 0..64 {
                let Some(floptle_core::Parent(p)) = ecs.get::<floptle_core::Parent>(cur).copied()
                else {
                    break;
                };
                if ecs.get::<RigidBody>(p).is_some_and(|prb| {
                    prb.assembly && prb.mode == floptle_core::BodyMode::Dynamic
                }) {
                    return false;
                }
                cur = p;
            }
        }
        // A static-mode spawn (net.spawn of a wall/prop) bakes its collider
        // live instead of registering a body.
        if rb.mode == floptle_core::BodyMode::Static {
            if self.world.colliders.iter().any(|c| c.eid == Some(e.index())) {
                return false;
            }
            Self::add_static_body_collider(&mut self.world, ecs, e, &rb, &self.layers);
            return true;
        }
        let (mut b, rot0) = Self::body_from(ecs, e, &rb, self.world.origin, &self.layers);
        b.owner = e.index();
        let pos = b.pos;
        let bi = self.world.add_body(b);
        self.map.push(BodyLink {
            entity: e,
            body: bi,
            lock_rot: rb.locks_rot(),
            rot0,
            align_up: rb.align_up,
            height_set: None,
        });
        // Keep the render-interpolation anchors aligned mid-tick (they rebuild
        // from scratch at the next `step_tick` anyway).
        if self.tick_prev.len() == bi {
            self.tick_prev.push(pos);
        }
        true
    }

    /// Wake every sleeping body: the ground under them changed.
    pub fn wake_all(&mut self) {
        for bi in 0..self.world.bodies.len() {
            if self.world.bodies[bi].asleep {
                self.world.set_asleep(bi, false);
            }
        }
    }

    /// Give terrain node `tv.eid` the collider `tv` describes, in place of the
    /// one it had, or as a new one: a world arriving while the game runs.
    ///
    /// Nothing else is rebuilt. Rebuilding the whole sim for it copied every
    /// terrain's field, remade every body, assembly and static collider, and
    /// threw away the collision meshes every other terrain had made, so the
    /// first cast near the ground anywhere paid to mesh it again. Sleepers
    /// whose ground this changed wake. A volume with no entity is added.
    pub fn set_terrain(&mut self, tv: &TerrainVolume) -> &mut ChunkTerrain {
        let mut terrain = ChunkTerrain::posed(tv.field.clone(), tv.rot, tv.scale);
        terrain.mesh_accurate = tv.drawn;
        let i = match tv.eid {
            Some(eid) => self.world.replace_collider_of(eid, tv.anchor, Box::new(terrain), tv.layer),
            None => self.world.add_collider_tagged(tv.anchor, Box::new(terrain), tv.layer, None, false),
        };
        self.world.colliders[i].shape.chunk_terrain_mut().expect("the collider just put there is a terrain")
    }

    /// Remove every static collider entity `eid` baked, and nothing else: a
    /// static piece that moved is re-baked where it is now.
    pub fn remove_statics_of(&mut self, eid: u32) {
        self.world.colliders.retain(|c| c.eid != Some(eid));
        // A parked one goes too, or it comes back for a node that is gone.
        self.parked.retain(|c| c.eid != Some(eid));
        self.world.contacts.clear();
    }

    /// Remove a runtime-despawned entity's body. Swap-remove keeps the body
    /// array dense; the displaced (last) body's link is re-pointed. Also drops
    /// any static collider the entity baked (a static-mode body, or a spawned
    /// Collidable) — contacts referencing collider indices are transient
    /// (rebuilt every step), so the retain is safe between ticks.
    pub fn remove_body(&mut self, eid: u32) {
        self.world.colliders.retain(|c| c.eid != Some(eid));
        self.parked.retain(|c| c.eid != Some(eid));
        let Some(li) = self.map.iter().position(|l| l.entity.index() == eid) else { return };
        let bi = self.map[li].body;
        let last = self.world.bodies.len() - 1;
        self.world.bodies.swap_remove(bi);
        self.map.remove(li);
        for l in &mut self.map {
            if l.body == last {
                l.body = bi;
            }
        }
        // Joints follow the swap, as they do a compound's: one on the body that
        // went is dropped (a component joint comes back at the rebuild the
        // stale flag asks for, if both its ends still exist). Left alone, a
        // joint named the body by its old slot, and the next rebuild of the
        // joints read past the end of the list.
        use crate::joints::Link;
        let gone = |l: &Link| *l == Link::Body(bi);
        self.world.joints.retain(|j| !gone(&j.a) && !j.b.as_ref().is_some_and(gone));
        for j in &mut self.world.joints {
            for l in std::iter::once(&mut j.a).chain(j.b.as_mut()) {
                if *l == Link::Body(last) {
                    *l = Link::Body(bi);
                }
            }
        }
        self.joints_stale = true;
        // Both hold body indices from before the swap: contacts are transient
        // (rebuilt every step) and the interpolation anchors rebuild next tick
        // (writeback falls back to each body's own prev_pos meanwhile).
        self.world.contacts.clear();
        self.tick_prev.clear();
    }

    /// Register a static triangle-mesh collider — e.g. an imported map model the player
    /// can walk on. `anchor` is the mesh node's world translation (full `f64`); `verts`
    /// are baked relative to it, so a map placed a million units out collides exactly.
    /// `tag` carries the node's layer bit / entity / trigger flag ([`Self::tag_for`]).
    /// Call after [`build`](Self::build).
    pub fn add_static_mesh(
        &mut self,
        anchor: DVec3,
        verts: &[Vec3],
        indices: &[u32],
        tag: StaticTag,
    ) {
        self.add_static_mesh_labelled(anchor, verts, indices, &[], Vec::new(), tag);
    }

    /// The same, with one **surface label** per source triangle.
    ///
    /// `tri_label[i]` labels the triangle at `indices[i*3..]` and indexes
    /// `labels`. The strings are opaque to this crate (see
    /// [`CollisionShape::face_label`](crate::shapes::CollisionShape::face_label));
    /// the editor fills them with a map mesh's material-slot names, which is what
    /// lets a script ask what it is standing on rather than what node it is
    /// standing on.
    pub fn add_static_mesh_labelled(
        &mut self,
        anchor: DVec3,
        verts: &[Vec3],
        indices: &[u32],
        tri_label: &[u16],
        labels: Vec<String>,
        tag: StaticTag,
    ) {
        if indices.len() >= 3 && !verts.is_empty() {
            self.world.add_collider_tagged(
                anchor,
                Box::new(TriMeshCollider::labelled(verts, indices, tri_label, labels)),
                tag.layer,
                Some(tag.eid),
                tag.sensor,
            );
        }
    }

    /// Register a static oriented-box collider (the "collidable" switch on a Cube node).
    /// `center` is the node's world translation (full `f64`).
    /// How many static colliders the sim holds — the index the next one added
    /// will have, for [`Self::make_one_way`].
    pub fn static_count(&self) -> usize {
        self.world.colliders.len()
    }

    /// Make every static collider added since index `from` one-way: solid
    /// only to a body coming down onto it from the `up` side.
    pub fn make_one_way(&mut self, from: usize, up: Vec3) {
        let up = up.normalize_or_zero();
        if up == Vec3::ZERO {
            return;
        }
        for c in self.world.colliders.iter_mut().skip(from) {
            c.one_way = Some(up);
        }
    }

    pub fn add_static_box(&mut self, center: DVec3, half: Vec3, rot: Quat, tag: StaticTag) {
        self.world.add_collider_tagged(
            center,
            Box::new(BoxShape::new(Vec3::ZERO, half, rot)),
            tag.layer,
            Some(tag.eid),
            tag.sensor,
        );
    }

    /// Register a static extruded-polygon collider — a tile's hand-drawn
    /// outline, which is how a **slope** reaches the sim as real geometry rather
    /// than as the box around it ([`PolyPrismShape`]).
    ///
    /// `pts` are in the polygon's own XY plane, relative to `center`, and are
    /// extruded `half_z` each way along its local Z. Anything with fewer than
    /// three points registers nothing: a two-point outline is a line, and a line
    /// you can stand on from one side and fall through from the other is worse
    /// than no collider.
    pub fn add_static_poly(
        &mut self,
        center: DVec3,
        pts: &[floptle_core::math::Vec2],
        half_z: f32,
        rot: Quat,
        tag: StaticTag,
    ) {
        let Some(shape) = PolyPrismShape::new(Vec3::ZERO, pts, half_z, rot) else { return };
        self.world.add_collider_tagged(
            center,
            Box::new(shape),
            tag.layer,
            Some(tag.eid),
            tag.sensor,
        );
    }

    /// Register a static sphere collider (a collidable Sphere node).
    pub fn add_static_sphere(&mut self, center: DVec3, radius: f32, tag: StaticTag) {
        self.world.add_collider_tagged(
            center,
            Box::new(SphereShape { center: Vec3::ZERO, radius: radius.max(1e-3) }),
            tag.layer,
            Some(tag.eid),
            tag.sensor,
        );
    }

    /// Register a static capsule collider (a collidable Capsule node). `up` is the capsule
    /// axis (world space); `half_height` is center-to-endcap-center; `radius` its thickness.
    pub fn add_static_capsule(
        &mut self,
        center: DVec3,
        up: Vec3,
        half_height: f32,
        radius: f32,
        tag: StaticTag,
    ) {
        let u = up.try_normalize().unwrap_or(Vec3::Y);
        self.world.add_collider_tagged(
            center,
            Box::new(CapsuleShape { a: -u * half_height, b: u * half_height, radius: radius.max(1e-3) }),
            tag.layer,
            Some(tag.eid),
            tag.sensor,
        );
    }

    /// The identity a node's static collider registers with: its resolved
    /// layer bit, its entity (what touch events name), and whether it's a
    /// trigger (a `Trigger` component alongside `Collidable`).
    pub fn tag_for(&self, ecs: &World, e: Entity) -> StaticTag {
        StaticTag {
            layer: self.layers.index_for(ecs, e),
            eid: e.index(),
            sensor: ecs.get::<floptle_core::Trigger>(e).is_some(),
        }
    }

    /// The collision-layer bit a node resolves to under this sim's layer table
    /// (its named `Layer` component, else Default/0) — for the editor's static
    /// collider registration.
    pub fn layer_for(&self, ecs: &World, e: Entity) -> u8 {
        self.layers.index_for(ecs, e)
    }

    /// Cast a ray against the world's colliders (terrain + meshes) from a world-space
    /// origin; the hit point comes back in world space too. See [`PhysicsWorld::raycast`].
    pub fn raycast(&self, origin: DVec3, dir: Vec3, max_dist: f32) -> Option<RayHit> {
        let o = (origin - self.world.origin).as_vec3();
        self.world.raycast(o, dir, max_dist).map(|mut h| {
            let p = self.world.origin + DVec3::new(h.point[0] as f64, h.point[1] as f64, h.point[2] as f64);
            h.point = [p.x as f32, p.y as f32, p.z as f32];
            h
        })
    }

    /// [`PhysicsWorld::raycast_surface`] from a world-space origin. The hit
    /// comes back with its point in the sim frame's f32, so a caller far from
    /// the world origin rebuilds it in f64 as `origin + dir * distance` — the
    /// f32 world coordinate is only good to half a metre megametres out.
    pub fn raycast_surface(&self, origin: DVec3, dir: Vec3, max_dist: f32) -> Option<RayHit> {
        let o = (origin - self.world.origin).as_vec3();
        self.world.raycast_surface(o, dir, max_dist)
    }

    /// Cast a ray against the colliders on `mask`'s layers only. World-space
    /// origin, as [`Self::raycast`].
    ///
    /// Whether a point can be seen from another is a different question from
    /// whether something is in the way — a trigger volume, a water surface and
    /// a player's own capsule are all "in the way" and none of them is a wall.
    /// So the caller names the layers that count as opaque rather than getting
    /// an answer off every collider in the world.
    pub fn raycast_masked(
        &self,
        origin: DVec3,
        dir: Vec3,
        max_dist: f32,
        mask: u32,
    ) -> Option<RayHit> {
        let o = (origin - self.world.origin).as_vec3();
        crate::raycast_colliders(self.world.colliders(), o, dir, max_dist, mask).map(|mut h| {
            let p = self.world.origin
                + DVec3::new(h.point[0] as f64, h.point[1] as f64, h.point[2] as f64);
            h.point = [p.x as f32, p.y as f32, p.z as f32];
            h
        })
    }

    /// Advance by a (variable) real frame delta via a fixed-timestep accumulator, then
    /// write body positions back to the entities' local transform translations —
    /// interpolated by the accumulator's leftover fraction, so rendered motion is smooth
    /// at any frame rate. `focus` (the active camera, world space) drives the floating
    /// origin: drift past the threshold and the sim recenters on it between steps.
    /// (Physics bodies are treated as root nodes; parented dynamic bodies are later.)
    pub fn advance(&mut self, ecs: &mut World, real_dt: f32, focus: Option<DVec3>) {
        if let Some(f) = focus {
            let local = f - self.world.origin;
            if local.length_squared() >= self.fo.threshold * self.fo.threshold {
                // A whole-number shift is exact in f32. A frame that rides
                // its planet leaves the origin between whole numbers, so the
                // shift is rounded, not the origin.
                let new_origin = self.world.origin + local.round();
                self.fo.total_shift += self.world.origin - new_origin;
                self.world.rebase(new_origin);
            }
        }
        // A frame time that is not a number would leave the clock NaN for
        // good: no step would ever run again.
        self.accum += if real_dt.is_finite() { real_dt.clamp(0.0, 0.25) } else { 0.0 };
        let mut iters = 0;
        while self.accum >= self.fixed_dt && iters < 8 {
            self.swell_clock(self.water_t);
            self.world.step(self.fixed_dt);
            self.water_t += self.fixed_dt as f64;
            self.accum -= self.fixed_dt;
            iters += 1;
        }
        // How far into the next step real time has progressed (0..1): render that
        // fraction of the way from each body's previous step position to its current.
        let alpha = (self.accum / self.fixed_dt).clamp(0.0, 1.0);
        self.writeback_dt = if real_dt.is_finite() { real_dt.clamp(0.0, 0.25) } else { 0.0 };
        self.writeback_transforms(ecs, alpha);
    }

    /// Advance exactly one gameplay tick (`tick_dt`, e.g. 1/60): rebase the floating
    /// origin if the focus drifted, capture each body's tick-start position (the render
    /// interpolation anchor), then run the whole number of internal physics substeps
    /// that make up the tick (e.g. 2 × 1/120). no transform writeback — the caller runs
    /// every banked tick, then calls [`Self::writeback_interpolated`] once per frame.
    ///
    /// This is the netcode-era driver (`docs/multiplayer.md` §3): the gameplay tick
    /// is the deterministic unit scripts' `fixedUpdate`, input commands, snapshots, and
    /// prediction all share, so physics must advance in exact tick multiples.
    /// Override the floating-origin rebase distance (default 4096 world
    /// units). Mostly for tests — games rarely need to touch it.
    pub fn set_origin_threshold(&mut self, threshold: f64) {
        self.fo.threshold = threshold;
    }

    pub fn step_tick(&mut self, tick_dt: f32, focus: Option<DVec3>) {
        if let Some(f) = focus {
            let local = f - self.world.origin;
            if local.length_squared() >= self.fo.threshold * self.fo.threshold {
                // A whole-number shift is exact in f32. A frame that rides
                // its planet leaves the origin between whole numbers, so the
                // shift is rounded, not the origin.
                let new_origin = self.world.origin + local.round();
                self.fo.total_shift += self.world.origin - new_origin;
                self.world.rebase(new_origin);
            }
        }
        // Anchor after any rebase so tick_prev and pos share the same frame.
        self.tick_prev.clear();
        self.tick_prev.extend(self.world.bodies.iter().map(|b| b.pos));
        self.tick_prev_c.clear();
        self.tick_prev_c.extend(self.world.compounds.iter().map(|c| (c.pos, c.orient)));
        // As the tick began, for what crosses a water surface in it.
        if !self.world.water.is_empty() || self.crossings.any_wet() {
            self.tick_vel.clear();
            self.tick_vel.extend(self.world.bodies.iter().map(|b| b.vel));
            self.tick_vel_c.clear();
            self.tick_vel_c.extend(self.world.compounds.iter().map(|c| (c.vel, c.ang_vel)));
        }
        let n = tick_substeps(tick_dt, self.fixed_dt);
        // The water's clock moves on by the tick: by its substeps, for one
        // whose length is not a number, or the clock would be NaN for good.
        let tick_dt = if tick_dt.is_finite() { tick_dt } else { n as f32 * self.fixed_dt };
        // Accumulate contacts across the tick's substeps (each step clears its
        // own) so a one-substep graze still registers as a touch this tick.
        let mut tick_contacts: Vec<crate::body::Contact> = Vec::new();
        let mut tick_kin: Vec<(usize, u32, Vec3, Vec3)> = Vec::new();
        self.tick_cc.clear();
        let tick_began = self.water_t;
        // One tick, however many substeps: the feet report sums over them and
        // a one-tick snap skip lasts through them all.
        self.world.begin_tick();
        for i in 0..n {
            // Each substep floats things on the swell as it stands then.
            self.swell_clock(tick_began + i as f64 * self.fixed_dt as f64);
            // Held forces (scripted thrust/RCS/aero on compounds) act through
            // every substep of this tick — the accumulators clear per step, so
            // re-arm them each substep. World→sim conversion happens here,
            // after any rebase, so held entries survive an origin shift.
            for h in &self.held {
                // On the rails the conic is the motion: the push would be
                // thrown away next tick, and its torque alone would spin the
                // craft (a parachute's pendulum turned a pod until it broke).
                if self.coasting.contains(&h.eid) {
                    continue;
                }
                if let Some(link) = self.cmap.iter().find(|l| l.entity.index() == h.eid) {
                    let c = &mut self.world.compounds[link.compound];
                    match h.at {
                        Some(at) => {
                            let at_sim = (at - self.world.origin).as_vec3();
                            c.apply_force_at(h.force, at_sim);
                        }
                        None => c.apply_force(h.force),
                    }
                    c.apply_torque(h.torque);
                }
            }
            self.world.step(self.fixed_dt);
            tick_contacts.extend(self.world.contacts.iter().copied());
            tick_kin.extend(self.world.kin_contacts.iter().copied());
            self.tick_cc.extend(self.world.compound_contacts.iter().copied());
        }
        self.world.end_tick();
        self.held.clear();
        self.detect_touches(&tick_contacts, &tick_kin);
        // What crossed the surface crossed it where the tick left it.
        self.water_t = tick_began + tick_dt as f64;
        self.swell_clock(self.water_t);
        self.water_crossings(tick_dt);
    }

    /// The simulation's clock, in seconds, that a swell is read at as the
    /// next tick begins. A tick moves it on by its own length, so a sim left
    /// alone keeps time; a host that counts ticks sets it before each one
    /// (and before each body it replays), and then the same tick always
    /// floats things on the same surface.
    pub fn set_water_time(&mut self, t: f64) {
        self.water_t = t;
        self.swell_clock(t);
    }

    /// The clock [`Self::set_water_time`] set, moved on by the ticks since.
    pub fn water_time(&self) -> f64 {
        self.water_t
    }

    /// Read the water's swells at `t`. Still water has no clock to set.
    fn swell_clock(&mut self, t: f64) {
        if self.world.water.has_swell() {
            self.world.water.set_time(t);
        }
    }

    /// Ask every body and every part of an assembly about the water once
    /// this tick has stepped: record what entered or left it, and give what
    /// is going in fast its water's slam. See [`crate::splash`].
    fn water_crossings(&mut self, dt: f32) {
        if self.world.water.is_empty() && !self.crossings.any_wet() {
            self.crossings.tick(dt);
            return;
        }
        let mut probes = Vec::new();
        let mut owner = Vec::new();
        for l in &self.map {
            let b = &self.world.bodies[l.body];
            if !b.active || b.kinematic {
                continue;
            }
            let was_vel = self.tick_vel.get(l.body).copied().unwrap_or(b.vel);
            probes.push(crate::splash::Probe { node: l.entity.index(), pos: b.com(), radius: b.bounding_radius(), vel: b.vel, was_vel, mass: b.mass });
            owner.push((false, l.body, b.mass));
        }
        for l in &self.cmap {
            let c = &self.world.compounds[l.compound];
            if !c.active {
                continue;
            }
            for s in &c.shapes {
                let r = match s.geom {
                    crate::ShapeGeom::Sphere { radius } => radius,
                    crate::ShapeGeom::Capsule { radius, half_height } => radius + half_height,
                    crate::ShapeGeom::Box { half } => half.length(),
                };
                let p = c.pos + c.orient * s.offset;
                let v = c.vel + c.ang_vel.cross(p - c.pos);
                let (wv, wa) = self.tick_vel_c.get(l.compound).copied().unwrap_or((c.vel, c.ang_vel));
                let was_vel = wv + wa.cross(p - c.pos);
                probes.push(crate::splash::Probe { node: s.id as u32, pos: p, radius: r, vel: v, was_vel, mass: s.mass.max(1e-4) });
                owner.push((true, l.compound, s.mass.max(1e-4)));
            }
        }
        let slam = &self.water_slam;
        let dv = self.crossings.pass(&self.world.water, self.world.origin, &probes, dt, |e| slam.get(&e).copied().unwrap_or(0.0));
        for ((compound, i, share), dv) in owner.into_iter().zip(dv) {
            if dv == Vec3::ZERO {
                continue;
            }
            if compound {
                let c = &mut self.world.compounds[i];
                c.vel += dv * share / c.mass.max(1e-4);
            } else {
                self.world.bodies[i].vel += dv;
            }
        }
        // An assembly is wet while any part of it is.
        for l in &self.cmap {
            let c = &self.world.compounds[l.compound];
            if c.shapes.iter().any(|s| self.crossings.dry_for(s.id as u32) == Some(0.0)) {
                self.crossings.mark_wet(l.entity.index());
            }
        }
    }

    /// The water entries and exits since the last call, oldest first: at
    /// most [`crate::splash::SPLASH_RING`] of them.
    pub fn take_splashes(&mut self) -> Vec<crate::splash::Splash> {
        self.crossings.events.drain(..).collect()
    }

    /// Seconds since node `eid` (a body, an assembly or one of its parts)
    /// was last in water; `None` if it never was.
    pub fn dry_for(&self, eid: u32) -> Option<f64> {
        self.crossings.dry_for(eid)
    }

    /// The nodes in water this tick, and the clock.
    pub fn wet_now(&self) -> (f64, Vec<u32>) {
        self.crossings.wet_now()
    }

    /// The slam each body of water gives what enters it fast, by the water's
    /// entity (see [`crate::splash::Splash::water`]); 0 or missing is none.
    pub fn set_water_slam(&mut self, slam: std::collections::HashMap<u32, f32>) {
        self.water_slam = slam;
    }

    /// Does any body of water slam?
    pub fn has_water_slam(&self) -> bool {
        !self.water_slam.is_empty()
    }

    /// Hold a force on the compound rooted at `eid` for the next tick: `force`
    /// (sim-scale newtons, world axes) acting at world point `at` (`None` =
    /// through the CoM), plus an optional pure `torque`. Scripts re-arm this
    /// every tick they're thrusting; it applies through every substep and
    /// clears at tick end (a dropped call = thrust stops, no latching).
    /// The compounds (root entity indices) the host's warp rails carry this
    /// tick. Their held forces and torques are dropped whole while they are
    /// on the rails; see [`Self::hold_compound_force`].
    pub fn set_coasting(&mut self, eids: impl IntoIterator<Item = u32>) {
        self.coasting.clear();
        self.coasting.extend(eids);
    }

    /// Whether the warp rails carry compound `eid` this tick.
    pub fn is_coasting(&self, eid: u32) -> bool {
        self.coasting.contains(&eid)
    }

    /// Hold `force` (at world point `at`, or through the centre of mass) and
    /// `torque` on the assembly rooted at `eid` through the next tick. A
    /// force, point or torque that is not a finite number is refused whole,
    /// and the log says so.
    pub fn hold_compound_force(&mut self, eid: u32, force: Vec3, at: Option<DVec3>, torque: Vec3) {
        if !self.usable(eid, "held force", force)
            || !self.usable(eid, "held torque", torque)
            || at.is_some_and(|p| !self.usable_point(eid, "held force's point", p))
        {
            return;
        }
        self.held.push(HeldForce { eid, force, at, torque });
    }

    /// Whether `v`, written to node `eid` as `what`, is finite; when it is
    /// not, the write is counted and logged (see [`crate::sane`]) and the
    /// caller drops it.
    fn usable(&mut self, eid: u32, what: &str, v: Vec3) -> bool {
        if v.is_finite() {
            return true;
        }
        self.world.sanity.refuse(eid, what, v);
        false
    }

    /// [`Self::usable`] for a world point: finite, and within
    /// [`crate::MAX_REACH`] of the floating origin once it is in the sim's
    /// frame.
    fn usable_point(&mut self, eid: u32, what: &str, p: DVec3) -> bool {
        if p.is_finite() && crate::sane::within((p - self.world.origin).as_vec3(), crate::MAX_REACH) {
            return true;
        }
        self.world.sanity.refuse(eid, what, p);
        false
    }

    /// [`Self::usable`] for a world-space move.
    fn usable_move(&mut self, eid: u32, what: &str, d: DVec3) -> bool {
        if d.is_finite() && crate::sane::within(d.as_vec3(), crate::MAX_REACH) {
            return true;
        }
        self.world.sanity.refuse(eid, what, d);
        false
    }

    /// Instantaneous impulse on the compound rooted at `eid` at world point
    /// `at`. One that is not a finite number is refused.
    pub fn compound_impulse(&mut self, eid: u32, imp: Vec3, at: DVec3) {
        if !self.usable(eid, "impulse", imp) || !self.usable_point(eid, "impulse's point", at) {
            return;
        }
        let origin = self.world.origin;
        if let Some(c) = self.compound_of_mut(eid) {
            let at_sim = (at - origin).as_vec3();
            c.apply_impulse_at(imp, at_sim);
        }
    }

    /// Every live assembly: (root entity index, its compound). The script
    /// layer mirrors these into `assembly.info(...)` each frame.
    pub fn assemblies(&self) -> impl Iterator<Item = (u32, &Compound)> {
        self.cmap.iter().map(|l| (l.entity.index(), &self.world.compounds[l.compound]))
    }

    /// Every compound's root entity index + absolute world CoM position (the
    /// rails carry pass — same contract as [`Self::body_positions`]).
    pub fn compound_positions(&self) -> Vec<(u32, DVec3)> {
        self.cmap
            .iter()
            .map(|l| {
                (
                    l.entity.index(),
                    self.world.compounds[l.compound].pos.as_dvec3() + self.world.origin,
                )
            })
            .collect()
    }

    /// Shift a compound by a world-space delta with no velocity change (the
    /// dominant-frame carry: ride the orbiting planet). The render anchor
    /// moves with it so the shift doesn't smear across interpolation.
    pub fn shift_compound(&mut self, eid: u32, delta: DVec3) {
        if !self.usable_move(eid, "carry", delta) {
            return;
        }
        for l in &self.cmap {
            if l.entity.index() == eid {
                let d = delta.as_vec3();
                let c = &mut self.world.compounds[l.compound];
                c.pos += d;
                c.prev_pos += d;
                if let Some(p) = self.tick_prev_c.get_mut(l.compound) {
                    p.0 += d;
                }
                return;
            }
        }
    }

    /// Overwrite a compound's linear velocity (SOI-seam frame handoffs).
    pub fn set_compound_velocity(&mut self, eid: u32, vel: Vec3) {
        if !self.usable(eid, "velocity", vel) {
            return;
        }
        if let Some(c) = self.compound_of_mut(eid) {
            if c.vel != vel {
                c.wake(crate::body::WakeReason::Script);
            }
            c.vel = vel;
        }
    }

    /// Anchor / release a compound (see [`Compound::anchored`]). Anchoring
    /// also zeroes its velocities so a later release starts from rest.
    pub fn set_compound_anchored(&mut self, eid: u32, on: bool) {
        if let Some(c) = self.compound_of_mut(eid) {
            c.anchored = on;
            if on {
                c.vel = Vec3::ZERO;
                c.ang_vel = Vec3::ZERO;
            }
        }
    }

    /// Set a compound's angular velocity (used to preserve spin across a sim
    /// rebuild — terrain streaming rebuilds the sim mid-flight and must not
    /// silently de-spin a tumbling stage).
    pub fn set_compound_angular_velocity(&mut self, eid: u32, ang: Vec3) {
        if !self.usable(eid, "angular velocity", ang) {
            return;
        }
        if let Some(c) = self.compound_of_mut(eid) {
            if c.ang_vel != ang {
                c.wake(crate::body::WakeReason::Script);
            }
            c.ang_vel = ang;
        }
    }

    /// Every compound root's runtime state that a sim rebuild must carry over:
    /// `(entity index, anchored, linear velocity, angular velocity)`. Unlike
    /// [`Self::compound_states`] this exposes the raw `anchored` flag (not merged
    /// with `grounded`) and the angular velocity, so `rebuild_sim` can restore a
    /// clamped, spinning vessel exactly instead of dropping it to a free, still
    /// body (which permanently disarmed launch-clamp damage on loaded saves).
    pub fn compound_runtime_states(&self) -> Vec<(u32, bool, Vec3, Vec3)> {
        self.cmap
            .iter()
            .map(|l| {
                let c = &self.world.compounds[l.compound];
                (l.entity.index(), c.anchored, c.vel, c.ang_vel)
            })
            .collect()
    }

    /// Drop any queued tick-held forces without applying them (a paused
    /// physics tick must not bank thrust for the unpause).
    pub fn clear_held_forces(&mut self) {
        self.held.clear();
    }

    /// Every compound root's script-visible body state ([`CompoundState`]). Merged into the same node-state
    /// mirror as single bodies, so `node.vx` / `node.up_x` / `node.grounded`
    /// read identically on a vessel root — cameras and controllers built for
    /// bodies work on assemblies unchanged.
    pub fn compound_states(&self) -> Vec<CompoundState> {
        self.cmap
            .iter()
            .map(|l| {
                let c = &self.world.compounds[l.compound];
                let g = self.world.gravity.accel_at(c.pos, &self.world.colliders);
                let up = if g.length_squared() > 1e-6 { -g.normalize() } else { Vec3::Y };
                // The root node's own tick place, in absolute world
                // coordinates: `node.tickPos` on a vessel root is where the
                // node is, as `assembly.info(root).origin` says, not its
                // centre of mass. The two differ by an offset that turns with
                // the craft, so a script mixing them drifted as it turned.
                let pos = c.origin().as_dvec3() + self.world.origin;
                (l.entity.index(), c.vel, up, self.compound_grounded(l.entity.index()) || c.anchored, pos, c.asleep)
            })
            .collect()
    }

    /// How many parts of the assembly rooted at `eid` touched something in
    /// the last stepped tick: the level, a body, another assembly. A craft
    /// asleep counts the parts it rests on. 0 for a node that roots none.
    ///
    /// With `compound_grounded` it tells a craft lying on the ground from
    /// one held off it: a craft that never sleeps while it reads 0 is not
    /// resting on anything the solver can see.
    pub fn compound_contact_parts(&self, eid: u32) -> u32 {
        let Some(ci) = self.cmap.iter().find(|l| l.entity.index() == eid).map(|l| l.compound) else {
            return 0;
        };
        let mut parts: Vec<u64> = self.tick_cc.iter().filter(|cc| cc.compound == ci).map(|cc| cc.shape_id).collect();
        parts.sort_unstable();
        parts.dedup();
        parts.len() as u32
    }

    /// Per-part impact attribution for the last stepped tick: one entry per
    /// (assembly root, part) that touched anything. The raw material for
    /// damage and stress systems: a lander's legs report a touchdown's impulse,
    /// a tank slammed into a cliff reports the slam.
    ///
    /// Every penetrating contact is reported, including a purely tangential
    /// scrape that carried no normal impulse (its normal speed reads ~0), so a
    /// body dragging along terrain still shows as in contact and a damage
    /// system can grind it down by its slide speed.
    ///
    /// Tuple: `(root entity index, part = shape_id, sum impulse, peak normal
    /// speed, peak total speed, world point of the hardest contact)`. Peak
    /// total speed is the energy metric; the normal component alone collapses
    /// on a glancing or curved-surface hit, so judge severity by the total and
    /// derive the grind speed as `sqrt(total² − normal²)`.
    pub fn compound_impacts(&self) -> Vec<CompoundImpact> {
        self.compound_impacts_with_peer().into_iter().map(|(i, _)| i).collect()
    }

    /// [`Self::compound_impacts`], each with what its part's hardest contact
    /// was against: a game's damage model telling a person leaning on a
    /// vehicle from a crash into a wall needs to know which it was.
    pub fn compound_impacts_with_peer(&self) -> Vec<(CompoundImpact, ImpactPeer)> {
        let origin = self.world.origin;
        let mut body_eid: Vec<Option<u32>> = vec![None; self.world.bodies.len()];
        for l in &self.map {
            if let Some(slot) = body_eid.get_mut(l.body) {
                *slot = Some(l.entity.index());
            }
        }
        let peer_of = |p: crate::compound::ContactPeer| match p {
            crate::compound::ContactPeer::Collider(ci) => match self.world.colliders.get(ci) {
                Some(c) if c.shape.chunk_terrain().is_some() => ImpactPeer::Terrain,
                Some(c) => c.eid.map_or(ImpactPeer::World, ImpactPeer::Node),
                None => ImpactPeer::World,
            },
            crate::compound::ContactPeer::Body(bi) => body_eid.get(bi).copied().flatten().map_or(ImpactPeer::World, ImpactPeer::Node),
            crate::compound::ContactPeer::Compound(ci) => self
                .cmap
                .iter()
                .find(|l| l.compound == ci)
                .map_or(ImpactPeer::World, |l| ImpactPeer::Node(l.entity.index())),
        };
        let mut peers: std::collections::HashMap<(u32, u32), ImpactPeer> = std::collections::HashMap::new();
        // Value = (sum_impulse, max_impulse, hardest_point, max_speed, max_speed_abs).
        type Agg = (f32, f32, Vec3, f32, f32);
        let mut agg: std::collections::HashMap<(u32, u32), Agg> = std::collections::HashMap::new();
        for cc in &self.tick_cc {
            let Some(l) = self.cmap.iter().find(|l| l.compound == cc.compound) else { continue };
            let e = agg
                .entry((l.entity.index(), cc.shape_id as u32))
                .or_insert((0.0, -1.0, cc.point, 0.0, 0.0));
            e.0 += cc.impulse;
            if cc.impulse > e.1 {
                e.1 = cc.impulse;
                e.2 = cc.point;
                peers.insert((l.entity.index(), cc.shape_id as u32), peer_of(cc.peer));
            }
            // Peak incoming speed across the tick's contacts on this part: the
            // first (hardest) contact carries the true approach velocity before
            // it's cancelled, so the max is the crash speed. Track both the
            // normal component and the total (energy) speed.
            if cc.speed > e.3 {
                e.3 = cc.speed;
            }
            if cc.speed_abs > e.4 {
                e.4 = cc.speed_abs;
            }
        }
        agg.into_iter()
            .map(|((root, part), (sum, _, p, spd, spd_abs))| {
                let peer = peers.get(&(root, part)).copied().unwrap_or(ImpactPeer::World);
                ((root, part, sum, spd, spd_abs, origin + p.as_dvec3()), peer)
            })
            .collect()
    }

    /// Teleport a compound so its assembly origin lands at an absolute world
    /// position, velocity untouched (pinning a clamped vessel to its pad).
    ///
    /// Everything jointed to the assembly goes with it, joint to joint, so a
    /// rover's tyres arrive on their mounts: left behind, the joints hauled
    /// them a kilometre in one step and the craft was flung apart. Returns
    /// the nodes it moved (the root first), for the caller to write back.
    pub fn set_compound_origin(&mut self, eid: u32, target: DVec3) -> Vec<u32> {
        use crate::joints::Link;
        if !self.usable_point(eid, "position", target) {
            return Vec::new();
        }
        let origin = self.world.origin;
        let Some(ci) = self.cmap.iter().find(|l| l.entity.index() == eid).map(|l| l.compound) else {
            return Vec::new();
        };
        let cur = self.world.compounds[ci].origin().as_dvec3() + origin;
        let d = (target - cur).as_vec3();
        let moving = self.joined(ci);
        for j in self.world.joints.iter_mut() {
            if moving.contains(&j.a) {
                // A parked wheel's spot is on the ground it left.
                j.park = None;
            }
        }
        let mut moved = Vec::new();
        for l in &moving {
            match *l {
                Link::Body(i) => {
                    let b = &mut self.world.bodies[i];
                    b.pos += d;
                    b.prev_pos += d;
                    b.wake_for(crate::body::WakeReason::Script);
                    if let Some(p) = self.tick_prev.get_mut(i) {
                        *p += d;
                    }
                    if let Some(link) = self.map.iter().find(|m| m.body == i) {
                        moved.push(link.entity.index());
                    }
                }
                Link::Compound(i) => {
                    let c = &mut self.world.compounds[i];
                    c.pos += d;
                    c.prev_pos += d;
                    // Set down somewhere else, it rests on whatever is there, if anything.
                    c.wake(crate::body::WakeReason::Script);
                    if let Some(p) = self.tick_prev_c.get_mut(i) {
                        p.0 += d;
                    }
                    if let Some(link) = self.cmap.iter().find(|m| m.compound == i) {
                        moved.push(link.entity.index());
                    }
                }
            }
        }
        moved
    }

    /// Compound `ci` and everything jointed to it, through every unbroken
    /// joint and on through what that is jointed to: the craft first.
    fn joined(&self, ci: usize) -> Vec<crate::joints::Link> {
        use crate::joints::Link;
        let mut out = vec![Link::Compound(ci)];
        let mut grew = true;
        while grew {
            grew = false;
            for j in self.world.joints.iter().filter(|j| !j.broken) {
                let Some(b) = j.b else { continue };
                for (from, to) in [(j.a, b), (b, j.a)] {
                    if out.contains(&from) && !out.contains(&to) {
                        out.push(to);
                        grew = true;
                    }
                }
            }
        }
        out
    }

    /// Whether the assembly rooted at `eid` is on the ground: touching it
    /// itself, or through anything jointed to it that is. A rover stands on
    /// its wheels, not its chassis, and read as airborne, so a parked rover
    /// could never time-warp.
    pub fn compound_grounded(&self, eid: u32) -> bool {
        use crate::joints::Link;
        let Some(ci) = self.cmap.iter().find(|l| l.entity.index() == eid).map(|l| l.compound) else {
            return false;
        };
        if self.world.compounds[ci].grounded {
            return true;
        }
        self.joined(ci).iter().any(|l| match *l {
            Link::Body(i) => self.world.bodies[i].grounded,
            Link::Compound(i) => self.world.compounds[i].grounded,
        })
    }

    /// How the dynamic body or assembly on node `eid` is moving this tick:
    /// `(centre of mass in the sim frame, velocity, spin)`. `None` for a node
    /// the solver does not move: no body, a kinematic one (its node is the
    /// authority), or one switched off. What water lying on a moving body
    /// takes as its own motion.
    pub fn carrier_motion(&self, eid: u32) -> Option<(Vec3, Vec3, Vec3)> {
        if let Some(l) = self.cmap.iter().find(|l| l.entity.index() == eid) {
            let c = &self.world.compounds[l.compound];
            return c.active.then_some((c.pos, c.vel, c.ang_vel));
        }
        let l = self.map.iter().find(|l| l.entity.index() == eid)?;
        let b = &self.world.bodies[l.body];
        (b.active && !b.kinematic).then_some((b.pos, b.vel, if b.rotates { b.ang_vel } else { Vec3::ZERO }))
    }

    /// Write the body on node `eid` to its node now, at its pose this tick:
    /// [`Self::write_compound_node`] for a single body.
    pub fn write_body_node(&self, eid: u32, ecs: &mut World) {
        let Some(link) = self.map.iter().find(|l| l.entity.index() == eid) else { return };
        let b = &self.world.bodies[link.body];
        if !b.active || b.kinematic {
            return;
        }
        self.write_one_transform(ecs, link, b.pos, 1.0);
    }

    /// Shift every baked static collider owned by entity `eid` by a world
    /// delta — surface structures riding their moving celestial's frame (the
    /// node itself follows through the transform hierarchy; this moves the
    /// collision blob with it).
    pub fn shift_statics_of(&mut self, eid: u32, delta: DVec3) {
        let origin = self.world.origin;
        for c in self.world.colliders.iter_mut().chain(self.parked.iter_mut()).filter(|c| c.eid == Some(eid)) {
            let a = c.anchor + delta;
            c.re_anchor(a, origin);
        }
    }

    /// [`Self::shift_statics_of`] for many owners at once, in one pass over
    /// the colliders rather than one per owner.
    pub fn shift_statics_by(&mut self, deltas: &std::collections::HashMap<u32, DVec3>) {
        if deltas.is_empty() {
            return;
        }
        let origin = self.world.origin;
        // Parked ones too: a switched-off room on a moving world is carried
        // with it, so it comes back where the world is, not where it was.
        for c in self.world.colliders.iter_mut().chain(self.parked.iter_mut()) {
            if let Some(d) = c.eid.and_then(|e| deltas.get(&e)) {
                let a = c.anchor + *d;
                c.re_anchor(a, origin);
            }
        }
    }

    /// Diff this tick's touching pairs against the last tick's into
    /// enter / stay / exit [`TouchEvent`]s. Four sources, all matrix-gated:
    /// the solver's resolved contacts (body vs solid collider), body-vs-sensor
    /// overlap (triggers — the solver never resolves those), body-vs-body
    /// hull contact, and the pair pass's compound contacts.
    /// Costs O(contacts + bodies×sensors + bodies²) per tick — trivial at
    /// gameplay body counts.
    fn detect_touches(
        &mut self,
        tick_contacts: &[crate::body::Contact],
        tick_kin: &[(usize, u32, Vec3, Vec3)],
    ) {
        let origin = self.world.origin;
        let to_world = |p: Vec3| origin + DVec3::new(p.x as f64, p.y as f64, p.z as f64);
        // Body slot → entity index (slots without a link never event).
        let mut body_eid: Vec<Option<u32>> = vec![None; self.world.bodies.len()];
        for l in &self.map {
            if let Some(slot) = body_eid.get_mut(l.body) {
                *slot = Some(l.entity.index());
            }
        }
        let mut now: std::collections::HashMap<(u32, u32), TouchInfo> =
            std::collections::HashMap::new();
        let mut record = |a: u32, b: u32, info: TouchInfo| {
            let key = (a.min(b), a.max(b));
            // A sensor overlap never downgrades a solid contact's info.
            now.entry(key).or_insert(info);
        };
        // 1. Solid contacts the solver resolved this tick.
        for c in tick_contacts {
            let (Some(Some(a)), Some(b)) =
                (body_eid.get(c.body), self.world.colliders.get(c.collider).and_then(|k| k.eid))
            else {
                continue;
            };
            record(*a, b, TouchInfo { point: to_world(c.point), normal: c.normal, sensor: false });
        }
        // 1b. Dynamic-vs-kinematic resolutions (a player standing on a moving
        // platform) — recorded by the solver's kinematic-hull pass.
        for (bi, kin_eid, point, normal) in tick_kin {
            let Some(Some(a)) = body_eid.get(*bi) else { continue };
            record(
                *a,
                *kin_eid,
                TouchInfo { point: to_world(*point), normal: *normal, sensor: false },
            );
        }
        // 2. Trigger (sensor) overlap — the solver skips these, so test here.
        //
        // **Reject by bound before touching the narrow phase.** This pass is
        // hand-rolled and so bypasses the solver's own broadphase: it used to
        // run body × sample-center × `col.distance` with nothing but a layer
        // mask in front of it. For a `TriMeshCollider` that is 125 spatial-hash
        // lookups per center per body per tick, at any distance — one trigger on
        // a 1,037-triangle mesh put a ~57 ms stall on 20% of frames while the
        // scene's other 29 mesh props were free. The mesh was
        // never the problem; the missing reject was.
        for col in self.world.colliders.iter().filter(|c| c.sensor) {
            let Some(b_eid) = col.eid else { continue };
            let col_bound = col.bounds();
            for (bi, body) in self.world.bodies.iter().enumerate() {
                let Some(Some(a_eid)) = body_eid.get(bi) else { continue };
                if !body.live()
                    || (self.world.matrix[body.layer as usize] >> col.layer) & 1 == 0
                {
                    continue;
                }
                // `None` = a shape with no useful bound (an infinite plane, a
                // terrain field): always a candidate, exactly as before.
                if let Some((bc, br)) = col_bound {
                    let (pc, pr) = body.bound_sphere();
                    if (bc - pc).length() > br + pr {
                        continue;
                    }
                }
                let (centers, n_c, radius) = body.sample_centers();
                for &c in &centers[..n_c] {
                    let d = col.distance(c);
                    if d < radius {
                        record(
                            *a_eid,
                            b_eid,
                            TouchInfo {
                                point: to_world(c),
                                normal: col.normal(c),
                                sensor: true,
                            },
                        );
                        break;
                    }
                }
            }
        }
        // 2b. A trigger body overlapping solid static geometry — the solver
        // skips sensors entirely (they never block), so a kinematic trigger
        // sweeping through a wall/terrain still gets its events here.
        for (bi, body) in self.world.bodies.iter().enumerate() {
            if !body.sensor || !body.live() {
                continue;
            }
            let Some(Some(a_eid)) = body_eid.get(bi) else { continue };
            let (pc, pr) = body.bound_sphere();
            for col in self.world.colliders.iter().filter(|c| !c.sensor) {
                let Some(b_eid) = col.eid else { continue };
                if (self.world.matrix[body.layer as usize] >> col.layer) & 1 == 0 {
                    continue;
                }
                // Same reject as §2, the other way round: one sensor body against
                // every static collider in the world.
                if let Some((bc, br)) = col.bounds()
                    && (bc - pc).length() > br + pr
                {
                    continue;
                }
                let (centers, n_c, radius) = body.sample_centers();
                for &c in &centers[..n_c] {
                    if col.distance(c) < radius {
                        record(
                            *a_eid,
                            b_eid,
                            TouchInfo { point: to_world(c), normal: col.normal(c), sensor: true },
                        );
                        break;
                    }
                }
            }
        }
        // 3. Body-vs-body contact. The pair pass has already pushed solid
        // bodies apart, so two at rest are touching, not overlapping: within
        // a skin of it counts.
        //
        // Swept along X by bounding sphere, as the pair pass is, and two
        // kinematic bodies are never a pair: neither pushes the other, and a
        // builder's thousand touching parts tested every one against every
        // other each tick, 58 ms of physics for parts that never move.
        const BODY_SKIN: f32 = 0.02;
        let mut live: Vec<(usize, Vec3, f32)> = (0..self.world.bodies.len())
            .filter(|&i| self.world.bodies[i].live() && matches!(body_eid.get(i), Some(Some(_))))
            .map(|i| {
                let (c, r) = self.world.bodies[i].bound_sphere();
                (i, c, r + BODY_SKIN)
            })
            .collect();
        live.sort_by(|p, q| (p.1.x - p.2).total_cmp(&(q.1.x - q.2)).then(p.0.cmp(&q.0)));
        let mut candidates: Vec<(usize, usize)> = Vec::new();
        for (k, &(i, ci, ri)) in live.iter().enumerate() {
            for &(j, cj, rj) in &live[k + 1..] {
                if cj.x - rj > ci.x + ri {
                    break;
                }
                let (a, b) = (&self.world.bodies[i], &self.world.bodies[j]);
                if (a.kinematic && b.kinematic) || (ci - cj).length_squared() > (ri + rj) * (ri + rj) {
                    continue;
                }
                candidates.push((i.min(j), i.max(j)));
            }
        }
        candidates.sort_unstable();
        for (i, j) in candidates {
            let Some(Some(a_eid)) = body_eid.get(i).copied() else { continue };
            let a = &self.world.bodies[i];
            {
                let Some(Some(b_eid)) = body_eid.get(j).copied() else { continue };
                let b = &self.world.bodies[j];
                if (self.world.matrix[a.layer as usize] >> b.layer) & 1 == 0 {
                    continue;
                }
                let hull = crate::world::BodyHull {
                    eid: b_eid,
                    owner: b_eid,
                    pos: b.pos,
                    radius: b.radius,
                    shape: b.shape,
                    up: b.up,
                    layer: b.layer,
                    orient: b.orient,
                };
                let (centers, n_c, radius) = a.sample_centers();
                for &c in &centers[..n_c] {
                    if hull.distance(c) < radius + BODY_SKIN {
                        record(
                            a_eid,
                            b_eid,
                            TouchInfo {
                                point: to_world(c),
                                normal: hull.normal(c),
                                // Either body being a trigger makes the pair a
                                // trigger event (player walks into a sensor
                                // pickup → onTriggerEnter, not onCollisionEnter).
                                sensor: a.sensor || b.sensor,
                            },
                        );
                        break;
                    }
                }
            }
        }
        // 4. Compounds against compounds and bodies, from the pair pass. Each
        // contact has a row per compound side; the pair key dedupes them.
        let compound_eid = |ci: usize| {
            self.cmap.iter().find(|l| l.compound == ci).map(|l| l.entity.index())
        };
        for cc in &self.tick_cc {
            let other = match cc.peer {
                crate::compound::ContactPeer::Collider(_) => continue,
                crate::compound::ContactPeer::Body(bi) => body_eid.get(bi).copied().flatten(),
                crate::compound::ContactPeer::Compound(ci) => compound_eid(ci),
            };
            let (Some(a), Some(b)) = (compound_eid(cc.compound), other) else { continue };
            record(a, b, TouchInfo { point: to_world(cc.point), normal: cc.normal, sensor: false });
        }
        // Diff → events.
        for (&(a, b), info) in &now {
            let phase =
                if self.touching.contains_key(&(a, b)) { TouchPhase::Stay } else { TouchPhase::Enter };
            self.events.push(TouchEvent {
                a,
                b,
                phase,
                point: info.point,
                normal: info.normal,
                sensor: info.sensor,
            });
        }
        for (&(a, b), info) in &self.touching {
            if !now.contains_key(&(a, b)) {
                self.events.push(TouchEvent {
                    a,
                    b,
                    phase: TouchPhase::Exit,
                    point: info.point,
                    normal: info.normal,
                    sensor: info.sensor,
                });
            }
        }
        self.touching = now;
    }

    /// Every body whose centre is in water, with the volume it is in and how
    /// many times denser the water is than the body: `(body entity, volume
    /// entity index, water density, body mass, ratio)`. Sized the way the water step
    /// sizes them, so the ratio is the one buoyancy actually applies.
    pub fn water_density_ratios(&self) -> Vec<(Entity, u32, f32, f32, f32)> {
        if self.world.water.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for link in &self.map {
            let b = &self.world.bodies[link.body];
            let (p, r) = b.water_sphere();
            if let Some((v, d, ratio)) = crate::water::density_ratio(&self.world.water, p, r, b.mass) {
                out.push((link.entity, v, d, b.mass, ratio));
            }
        }
        for link in &self.cmap {
            let c = &self.world.compounds[link.compound];
            // The spheres the per-shape water step displaces, summed into one.
            let displaced: f32 = c
                .shapes
                .iter()
                .map(|s| match s.geom {
                    crate::ShapeGeom::Sphere { radius } => radius,
                    crate::ShapeGeom::Capsule { radius, half_height } => radius + half_height,
                    crate::ShapeGeom::Box { half } => half.length(),
                })
                .map(|r| r * r * r)
                .sum();
            if displaced > 0.0
                && let Some((v, d, ratio)) =
                    crate::water::density_ratio(&self.world.water, c.pos, displaced.cbrt(), c.mass)
            {
                out.push((link.entity, v, d, c.mass, ratio));
            }
        }
        out
    }

    /// Drain the collision/trigger events produced since the last drain (the
    /// driver dispatches them to both nodes' scripts after each tick).
    pub fn take_touch_events(&mut self) -> Vec<TouchEvent> {
        std::mem::take(&mut self.events)
    }

    /// The nodes [`Self::writeback_interpolated`] places: every body and
    /// compound whose drawn pose is blended between two ticks, so it moves on
    /// the simulation's clock rather than the frame's.
    pub fn interpolated_nodes(&self) -> impl Iterator<Item = u32> + '_ {
        let bodies = self.map.iter().filter(|l| {
            let b = &self.world.bodies[l.body];
            b.active && !b.kinematic
        });
        let compounds = self.cmap.iter().filter(|l| self.world.compounds[l.compound].active);
        bodies.map(|l| l.entity.index()).chain(compounds.map(|l| l.entity.index()))
    }

    /// Seconds the next [`Self::writeback_interpolated`] covers: the frame's
    /// length. What eases between frames (an align-to-gravity body's tilt)
    /// eases by time, not by frame, so it settles as fast at 144 fps as at
    /// 30. Not a number, or below zero, is a frame that took no time.
    pub fn set_writeback_dt(&mut self, dt: f32) {
        self.writeback_dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
    }

    /// The nodes of switched-off bodies whose pose the writeback still writes
    /// (it carries them with their planet): built bodies only, so a region
    /// never switched on names none.
    pub fn switched_off_written(&self) -> impl Iterator<Item = Entity> + '_ {
        self.map.iter().filter_map(|link| {
            let b = &self.world.bodies[link.body];
            (b.off && b.active && !b.kinematic).then_some(link.entity)
        })
    }

    /// Write interpolated body transforms to the ECS: `alpha` in `[0,1)` is how far
    /// render time has progressed into the current gameplay tick, so each body renders
    /// `lerp(tick_start, tick_end, alpha)`. Pair with [`Self::step_tick`]; frames where
    /// no tick ran keep interpolating along the same span (alpha keeps growing).
    pub fn writeback_interpolated(&self, ecs: &mut World, alpha: f32) {
        let alpha = alpha.clamp(0.0, 1.0);
        for link in &self.map {
            let b = &self.world.bodies[link.body];
            // A switched-off body is still written: it stands where it
            // stopped, but rides its planet's carry, and its node (and what
            // hangs under it) has to ride along rather than stay behind.
            if !b.active || b.kinematic {
                // Snapshot-driven / kinematic: the transform is authoritative
                // (interp or scripts own it) — never write the body pose back.
                continue;
            }
            let from = self.tick_prev.get(link.body).copied().unwrap_or(b.prev_pos);
            let p = from.lerp(b.pos, alpha);
            self.write_one_transform(ecs, link, p, alpha);
        }
        self.writeback_compounds(ecs, alpha, true);
    }

    /// Write every compound's interpolated pose to its root entity: the node
    /// gets the assembly origin's position (`Compound::origin`, not the CoM)
    /// and the body orientation, so part children ride at their authored
    /// offsets. `ticked` picks the tick-start anchors; the frame-driver path
    /// (`writeback_transforms`) uses per-step `prev_*`.
    fn writeback_compounds(&self, ecs: &mut World, alpha: f32, ticked: bool) {
        for link in &self.cmap {
            let c = &self.world.compounds[link.compound];
            // Switched off, as for a body: still carried, so still written.
            if !c.active {
                continue;
            }
            let (from_pos, from_rot) = if ticked {
                self.tick_prev_c.get(link.compound).copied().unwrap_or((c.prev_pos, c.prev_orient))
            } else {
                (c.prev_pos, c.prev_orient)
            };
            let rot = from_rot.slerp(c.orient, alpha).normalize();
            let com = from_pos.lerp(c.pos, alpha);
            let p = com + rot * c.local_origin;
            let world_pos = self.world.origin + DVec3::new(p.x as f64, p.y as f64, p.z as f64);
            let (local, local_rot) = local_pose_for(ecs, link.entity, world_pos, rot);
            if let Some(t) = ecs.get_mut::<Transform>(link.entity) {
                t.translation = local;
                t.rotation = local_rot;
            }
        }
    }

    /// Write the assembly rooted at `eid` to its root node now, at its pose
    /// this tick, rather than at the next writeback. For a craft a script has
    /// just moved: until the frame's writeback the node read where the craft
    /// used to be, and everything a later tick of the same frame worked out
    /// from it (a ray cast from a claw's tip) was worked out from there.
    pub fn write_compound_node(&self, eid: u32, ecs: &mut World) {
        let Some(c) = self.compound_of(eid) else { return };
        let Some(root) = self.cmap.iter().find(|l| l.entity.index() == eid).map(|l| l.entity) else { return };
        let p = c.origin();
        let world_pos = self.world.origin + DVec3::new(p.x as f64, p.y as f64, p.z as f64);
        let (local, local_rot) = local_pose_for(ecs, root, world_pos, c.orient);
        if let Some(t) = ecs.get_mut::<Transform>(root) {
            t.translation = local;
            t.rotation = local_rot;
        }
    }

    /// The compound rooted at entity `eid`, if any.
    pub fn compound_of(&self, eid: u32) -> Option<&Compound> {
        let link = self.cmap.iter().find(|l| l.entity.index() == eid)?;
        self.world.compounds.get(link.compound)
    }

    /// Mutable access to the compound rooted at `eid` — scripts push thrust /
    /// RCS / aero through this ([`Compound::apply_force_at`] and friends take
    /// Sim-frame points; convert world → sim by subtracting `world.origin`).
    pub fn compound_of_mut(&mut self, eid: u32) -> Option<&mut Compound> {
        let link = self.cmap.iter().find(|l| l.entity.index() == eid)?;
        self.world.compounds.get_mut(link.compound)
    }

    /// Split parts (by their entity indices) out of the compound rooted at
    /// `root_eid`, binding the detached half to `new_root` (a node the caller
    /// just spawned; its transform is written immediately so the caller can
    /// re-parent the detached part nodes under it without a one-frame pop).
    /// Returns false if there's no such compound or the split is degenerate.
    pub fn split_compound(
        &mut self,
        root_eid: u32,
        part_eids: &[u32],
        new_root: Entity,
        ecs: &mut World,
    ) -> bool {
        let Some(link_idx) = self.cmap.iter().position(|l| l.entity.index() == root_eid) else {
            return false;
        };
        let ci = self.cmap[link_idx].compound;
        let ids: Vec<u64> = part_eids.iter().map(|&e| e as u64).collect();
        let Some(detached) = self.world.compounds[ci].split(&ids) else {
            return false;
        };
        // Write the new root's transform at the detached origin (its CoM).
        let p = detached.origin();
        let world_pos = self.world.origin + DVec3::new(p.x as f64, p.y as f64, p.z as f64);
        let (local, local_rot) = local_pose_for(ecs, new_root, world_pos, detached.orient);
        if let Some(t) = ecs.get_mut::<Transform>(new_root) {
            t.translation = local;
            t.rotation = local_rot;
        }
        let mut detached = detached;
        detached.owner = new_root.index();
        let idx = self.world.add_compound(detached);
        self.cmap.push(CompoundLink { entity: new_root, compound: idx });
        if self.tick_prev_c.len() == idx {
            let c = &self.world.compounds[idx];
            self.tick_prev_c.push((c.pos, c.orient));
        }
        true
    }

    /// Merge the assembly rooted at `other_eid` into the one rooted at
    /// `root_eid` — the inverse of [`Self::split_compound`], and the physics
    /// half of a docking latch: the two compounds become one rigid body with
    /// their combined momentum ([`Compound::merge`]), and `other_eid`'s
    /// compound is retired. The caller re-parents the absorbed part nodes under
    /// the surviving root and disposes of the old one (their shape ids are
    /// unchanged, so contact attribution keeps working across the join).
    /// Returns false if either root has no compound, or they're the same one.
    pub fn merge_compound(&mut self, root_eid: u32, other_eid: u32) -> bool {
        if root_eid == other_eid {
            return false;
        }
        let Some(ai) = self.cmap.iter().position(|l| l.entity.index() == root_eid) else {
            return false;
        };
        let Some(bi) = self.cmap.iter().position(|l| l.entity.index() == other_eid) else {
            return false;
        };
        let (a, b) = (self.cmap[ai].compound, self.cmap[bi].compound);
        if a == b {
            return false;
        }
        let other = self.world.compounds[b].clone();
        self.world.compounds[a].merge(&other);
        // Retire the absorbed compound (swap-remove + link fixups + the same
        // transient clears a despawn does).
        self.remove_compound(other_eid);
        true
    }

    /// Register a compound for a runtime-spawned assembly root (prefab spawn
    /// of a whole vessel) — the assembly counterpart of [`Self::add_body_for`].
    /// Gathers the root's RigidBody-bearing descendants exactly like build.
    /// No-op (false) without an assembly-flagged Dynamic RigidBody or with no
    /// shaped parts.
    pub fn add_compound_for(&mut self, root: Entity, ecs: &World) -> bool {
        if self.cmap.iter().any(|l| l.entity == root) {
            return false;
        }
        let Some(rb) = ecs.get::<RigidBody>(root).copied() else { return false };
        if !rb.assembly || rb.mode != floptle_core::BodyMode::Dynamic {
            return false;
        }
        // Collect descendants with RigidBody by walking every candidate's
        // parent chain toward `root` (same rule as build's assembly pass).
        let parts: Vec<(Entity, RigidBody)> = ecs
            .query::<RigidBody>()
            .filter(|(e, _)| *e != root)
            .filter(|(e, _)| {
                let mut cur = *e;
                for _ in 0..64 {
                    let Some(floptle_core::Parent(p)) =
                        ecs.get::<floptle_core::Parent>(cur).copied()
                    else {
                        return false;
                    };
                    if p == root {
                        return true;
                    }
                    // Stop at a nearer assembly root: that one owns the part.
                    if ecs.get::<RigidBody>(p).is_some_and(|prb| prb.assembly) {
                        return false;
                    }
                    cur = p;
                }
                false
            })
            .map(|(e, prb)| (e, *prb))
            .collect();
        if parts.is_empty() {
            return false;
        }
        let mut c = Self::compound_from(ecs, root, &rb, &parts, self.world.origin, &self.layers);
        c.owner = root.index();
        let idx = self.world.add_compound(c);
        self.cmap.push(CompoundLink { entity: root, compound: idx });
        // A joint waiting on this assembly can be built now.
        self.joints_stale = true;
        if self.tick_prev_c.len() == idx {
            let c = &self.world.compounds[idx];
            self.tick_prev_c.push((c.pos, c.orient));
        }
        true
    }

    /// Re-pose an assembly's collision shapes to match the current pose of its
    /// part nodes — the runtime counterpart to how `compound_from` baked them at
    /// build. For articulated parts (a folding landing leg): call this when the
    /// visual joints move so the collider follows, and the ship rests on its
    /// feet deployed / tucks its footprint retracted. Mass properties are left
    /// frozen (see [`Compound::resync_shape_geometry`]). No-op for an unknown
    /// root. Cheap: one descendant walk + per-shape offset, no tensor rebuild.
    pub fn resync_compound_shapes(&mut self, root_eid: u32, ecs: &World) {
        let Some(li) = self.cmap.iter().position(|l| l.entity.index() == root_eid) else {
            return;
        };
        let root = self.cmap[li].entity;
        let ci = self.cmap[li].compound;
        let root_wt = world_transform(ecs, root);
        let inv_rot = root_wt.rotation.inverse();
        let inv_scale = 1.0 / root_wt.scale.max(Vec3::splat(1e-6));
        // Recompute each part's offset (about the assembly origin = the root's
        // pose) + orientation from its live world transform — identical math to
        // `compound_from`, so a re-synced shape matches a freshly-baked one.
        let mut updates: Vec<(u64, Vec3, Quat)> = Vec::new();
        for (e, _) in ecs.query::<RigidBody>() {
            if e == root {
                continue;
            }
            // Same descendant rule as build/add_compound_for: nearest assembly
            // ancestor must be this root.
            let mut cur = e;
            let mut belongs = false;
            for _ in 0..64 {
                let Some(floptle_core::Parent(p)) = ecs.get::<floptle_core::Parent>(cur).copied()
                else {
                    break;
                };
                if p == root {
                    belongs = true;
                    break;
                }
                if ecs.get::<RigidBody>(p).is_some_and(|prb| prb.assembly) {
                    break;
                }
                cur = p;
            }
            if !belongs {
                continue;
            }
            let wt = world_transform(ecs, e);
            let offset = (inv_rot * (wt.translation - root_wt.translation).as_vec3()) * inv_scale;
            let rot = (inv_rot * wt.rotation).normalize();
            updates.push((e.index() as u64, offset, rot));
        }
        self.world.compounds[ci].resync_shape_geometry(&updates);
    }

    /// Remove a despawned assembly root's compound (swap-remove; the displaced
    /// link is re-pointed, transient contacts/anchors clear like bodies').
    pub fn remove_compound(&mut self, eid: u32) {
        let Some(li) = self.cmap.iter().position(|l| l.entity.index() == eid) else { return };
        let ci = self.cmap[li].compound;
        let last = self.world.compounds.len() - 1;
        self.world.compounds.swap_remove(ci);
        self.cmap.remove(li);
        for l in &mut self.cmap {
            if l.compound == last {
                l.compound = ci;
            }
        }
        // Joints follow the swap; one on the compound that went is dropped
        // (a component joint comes back at the rebuild the stale flag asks
        // for, if its ends still exist).
        use crate::joints::Link;
        let gone = |l: &Link| *l == Link::Compound(ci);
        self.world.joints.retain(|j| !gone(&j.a) && !j.b.as_ref().is_some_and(gone));
        for j in &mut self.world.joints {
            for l in std::iter::once(&mut j.a).chain(j.b.as_mut()) {
                if *l == Link::Compound(last) {
                    *l = Link::Compound(ci);
                }
            }
        }
        self.joints_stale = true;
        self.world.compound_contacts.clear();
        self.tick_prev_c.clear();
    }

    /// A gameplay tick that runs no physics (`physics.pause`): every render
    /// anchor catches up to its body's pose. Left on the last stepped tick,
    /// a paused body drew partway back along that tick's travel, and one a
    /// script moved while paused drew where the move had never happened.
    pub fn hold_tick(&mut self) {
        self.tick_prev.clear();
        self.tick_prev.extend(self.world.bodies.iter().map(|b| b.pos));
        self.tick_prev_c.clear();
        self.tick_prev_c.extend(self.world.compounds.iter().map(|c| (c.pos, c.orient)));
        for b in &mut self.world.bodies {
            b.prev_pos = b.pos;
            b.prev_orient = b.orient;
        }
        for c in &mut self.world.compounds {
            c.prev_pos = c.pos;
            c.prev_orient = c.orient;
        }
    }

    /// Advance one body by one gameplay tick (the prediction-replay driver,
    /// `docs/multiplayer.md` §6): runs the tick's physics substeps for just
    /// that body — exact for a driven body, which the pair pass never moves,
    /// and for any body touching nothing that moves. A predicted body pushed
    /// by a compound in the live step is not pushed in its replay, so that
    /// contact corrects like any other misprediction. No
    /// floating-origin rebase, no transform writeback. The render anchor
    /// (`tick_prev`) advances with each replayed tick: [`Self::restore_body`]
    /// parked it at the (rtt-old) server pose, and leaving it there would make
    /// [`Self::writeback_interpolated`] render the whole replay span backwards
    /// for a frame after every correction — a visible blip scaled by rtt.
    /// Capturing the pre-step pose per replayed tick leaves the anchor exactly
    /// one tick behind the final state, same as a normal [`Self::step_tick`].
    pub fn step_body_tick(&mut self, eid: u32, tick_dt: f32) {
        let Some(bi) = self.map.iter().find(|l| l.entity.index() == eid).map(|l| l.body) else {
            return;
        };
        if let Some(tp) = self.tick_prev.get_mut(bi) {
            *tp = self.world.bodies[bi].pos;
        }
        let n = tick_substeps(tick_dt, self.fixed_dt);
        self.world.bodies[bi].begin_tick();
        for i in 0..n {
            self.swell_clock(self.water_t + i as f64 * self.fixed_dt as f64);
            self.world.step_body(bi, self.fixed_dt);
        }
        self.world.bodies[bi].end_tick();
        // The next body replayed in this tick begins where this one did.
        self.swell_clock(self.water_t);
    }

    /// Hand these bodies (by entity index) over to an external per-tick driver:
    /// [`Self::step_tick`] stops stepping them and [`Self::step_body_tick`]
    /// becomes the only thing that advances them. Bodies not named here are
    /// handed back.
    ///
    /// This is what lets the rollback driver run the same integration live and
    /// during a re-simulation (`docs/multiplayer.md` §7 P3). If the
    /// live tick used the whole-world step and the replay used per-body steps,
    /// the two would have to agree by coincidence rather than by construction —
    /// and the acceptance test for the whole feature is that they agree bit for
    /// bit. Pass an empty set on Stop / when the session ends.
    pub fn set_driven_bodies(&mut self, eids: &std::collections::HashSet<u32>) {
        for l in &self.map {
            self.world.bodies[l.body].driven = eids.contains(&l.entity.index());
        }
    }

    /// Capture a body's full dynamic state by entity index, in absolute world
    /// coordinates — the serializable unit netcode snapshots (`docs/multiplayer.md`).
    /// Where every dynamic body and every assembly is, in world space, asleep
    /// or not: the ground under each must be whole for it to land or wake on,
    /// wherever the camera and the terrain's detail are.
    pub fn moving_body_positions(&self) -> Vec<DVec3> {
        let at = |p: Vec3| self.world.origin + p.as_dvec3();
        self.world
            .bodies
            .iter()
            .filter(|b| !b.off && !b.kinematic && !b.sensor)
            .map(|b| at(b.pos))
            .chain(self.world.compounds.iter().map(|c| at(c.pos)))
            .collect()
    }

    pub fn body_snapshot(&self, eid: u32) -> Option<BodySnapshot> {
        self.map.iter().find(|l| l.entity.index() == eid).map(|l| {
            let b = &self.world.bodies[l.body];
            BodySnapshot {
                pos: self.world.origin
                    + DVec3::new(b.pos.x as f64, b.pos.y as f64, b.pos.z as f64),
                vel: b.vel,
                grounded: b.grounded,
                asleep: b.asleep,
                sleep_time: b.sleep_time,
                drop_through: b.drop_through,
                orient: b.orient,
                ang_vel: b.ang_vel,
            }
        })
    }

    /// Restore a body's dynamic state from a snapshot (prediction rollback / netcode
    /// apply). Converts the absolute position back into the sim frame and resets the
    /// interpolation anchors too, so a rollback never smears across the correction.
    pub fn restore_body(&mut self, eid: u32, s: &BodySnapshot) {
        if !self.usable_point(eid, "restored position", s.pos)
            || !self.usable(eid, "restored velocity", s.vel)
            || !self.usable(eid, "restored spin", s.ang_vel)
        {
            return;
        }
        if !s.orient.is_finite() {
            self.world.sanity.refuse(eid, "restored orientation", s.orient);
            return;
        }
        for l in &self.map {
            if l.entity.index() == eid {
                let p = (s.pos - self.world.origin).as_vec3();
                let b = &mut self.world.bodies[l.body];
                b.pos = p;
                b.prev_pos = p;
                b.vel = s.vel;
                b.grounded = s.grounded;
                b.asleep = s.asleep;
                b.sleep_time = s.sleep_time;
                b.drop_through = s.drop_through;
                b.orient = s.orient;
                b.prev_orient = s.orient;
                b.ang_vel = s.ang_vel;
                if let Some(tp) = self.tick_prev.get_mut(l.body) {
                    *tp = p;
                }
                return;
            }
        }
    }

    /// Per body: everything a controller script reads about its own body.
    /// `up` is −gravity, for surface-relative movement on planets; `height` is
    /// the capsule height a controller reads or animates for crouching; the
    /// two normals say what it is standing on and what it is pressed against.
    ///
    /// The position is the body's own, in absolute world coordinates, not the
    /// node's transform, which between ticks holds the interpolated render
    /// pose. A render-pose read inside `fixedUpdate` depends on the frame rate
    /// and no replay can reproduce it; `node.tickX/tickY/tickZ/tickPos` come
    /// from here instead.
    pub fn body_states(
        &self,
    ) -> impl Iterator<Item = BodyReport> + '_ {
        self.map.iter().map(move |l| {
            let b = &self.world.bodies[l.body];
            let pos = self.world.origin + DVec3::new(b.pos.x as f64, b.pos.y as f64, b.pos.z as f64);
            BodyReport {
                entity: l.entity,
                vel: b.vel,
                up: b.up,
                grounded: b.grounded,
                height: b.height(),
                pos,
                ground_normal: b.ground_normal,
                wall_normal: b.wall_normal,
                asleep: b.asleep,
                wake: b.wake,
                ang_vel: b.ang_vel,
                contact_force: if self.world.last_dt > 0.0 { b.pressed / self.world.last_dt } else { 0.0 },
                snap_delta: b.snap_delta,
                snap_step: b.snap_step,
            }
        })
    }

    /// Raycastable hulls for every dynamic body, sim frame — lend to the script
    /// host alongside the colliders so `raycast(...)` can hit players/crates.
    /// Active bodies report the body's own position; inactive bodies (networked
    /// authority nodes on a client — snapshots drive their transforms, the body
    /// is frozen) report the entity's interpolated transform instead, so rays
    /// hit them where the player actually sees them.
    pub fn body_hulls(&self, ecs: &World) -> Vec<BodyHull> {
        self.map
            .iter()
            // Sensor (trigger) bodies are invisible to rays, exactly like
            // static trigger colliders — a ray through a pickup zone hits
            // what's behind it.
            .filter(|l| !self.world.bodies[l.body].sensor && !self.world.bodies[l.body].off)
            .map(|l| {
                let b = &self.world.bodies[l.body];
                let pos = if b.active {
                    b.pos
                } else {
                    ecs.get::<Transform>(l.entity)
                        .map(|t| (t.translation - self.world.origin).as_vec3())
                        .unwrap_or(b.pos)
                };
                BodyHull {
                    eid: l.entity.index(),
                    owner: l.entity.index(),
                    pos,
                    radius: b.radius,
                    shape: b.shape,
                    up: b.up,
                    layer: b.layer,
                    orient: b.orient,
                }
            })
            .chain(self.part_hulls())
            .collect()
    }

    /// Every part of every live assembly as a hull, so a ray, a sphere cast
    /// or an overlap finds the part it touches, named by the part's node and
    /// owned by the craft's root. A craft's parts were invisible to every
    /// query, so a chase camera went through the craft it followed.
    fn part_hulls(&self) -> impl Iterator<Item = BodyHull> + '_ {
        use crate::compound::ShapeGeom;
        self.cmap.iter().filter(|l| self.world.compounds[l.compound].live()).flat_map(move |l| {
            let c = &self.world.compounds[l.compound];
            (0..c.shapes.len()).map(move |si| {
                let s = &c.shapes[si];
                let orient = (c.orient * s.rot).normalize();
                let (radius, shape) = match s.geom {
                    ShapeGeom::Sphere { radius } => (radius, BodyShape::Sphere),
                    ShapeGeom::Capsule { radius, half_height } => (radius, BodyShape::Capsule { half_height }),
                    ShapeGeom::Box { half } => (half.min_element(), BodyShape::Box { half }),
                };
                BodyHull {
                    eid: s.id as u32,
                    owner: l.entity.index(),
                    pos: c.shape_center(si),
                    radius,
                    shape,
                    up: orient * Vec3::Y,
                    layer: c.layer,
                    orient,
                }
            })
        })
    }

    /// Activate/deactivate a body by entity index. Inactive bodies neither
    /// step nor write back transforms — a networked client deactivates
    /// server-authoritative bodies so snapshots own their transforms.
    /// Let two nodes pass through each other: each a dynamic body's node, an
    /// assembly's root, or any part of an assembly (which stands for the
    /// whole assembly). `seconds` as in [`PhysicsWorld::ignore_pair`]. Returns
    /// false, changing nothing, when either node is neither a body nor in an
    /// assembly.
    pub fn ignore_pair(&mut self, a: u32, b: u32, seconds: Option<f32>) -> bool {
        let (Some(a), Some(b)) = (self.pair_owner_of(a), self.pair_owner_of(b)) else {
            return false;
        };
        self.world.ignore_pair(a, b, seconds);
        true
    }

    /// The pair-pass owner a node answers to: its own body, or the assembly it
    /// is the root or a part of.
    fn pair_owner_of(&self, eid: u32) -> Option<u32> {
        if self.map.iter().any(|l| l.entity.index() == eid) {
            return Some(eid);
        }
        self.world
            .compounds
            .iter()
            .find(|c| c.owner == eid || c.shapes.iter().any(|s| s.id == eid as u64))
            .map(|c| c.owner)
    }

    /// Switch bodies and assemblies off or on with their nodes. `off` answers
    /// for a node by entity index; an assembly follows its root. Returns
    /// whether anything changed. Called when a script toggles `enabled`,
    /// alongside [`Self::sync_parked_colliders`].
    pub fn sync_switched_off(&mut self, off: impl Fn(u32) -> bool) -> bool {
        let mut changed = false;
        for l in &self.map {
            let b = &mut self.world.bodies[l.body];
            let now = off(l.entity.index());
            if b.off != now {
                b.off = now;
                b.wake_for(crate::body::WakeReason::Script);
                changed = true;
            }
        }
        for l in &self.cmap {
            let c = &mut self.world.compounds[l.compound];
            let now = off(l.entity.index());
            if c.off != now {
                c.off = now;
                changed = true;
            }
        }
        if changed {
            self.world.contacts.clear();
            self.world.compound_contacts.clear();
        }
        changed
    }

    /// Give a body to every switched-on Dynamic or Kinematic node that has
    /// none: one that started the scene switched off is left out of the build,
    /// so switching it on is the first time it is simulated. Static nodes are
    /// not touched; their colliders come back through
    /// [`Self::sync_parked_colliders`].
    pub fn adopt_switched_on(&mut self, ecs: &World) {
        self.adopt_switched_on_where(ecs, |e| floptle_core::is_disabled(ecs, e));
    }

    /// [`Self::adopt_switched_on`] with the caller's answer to "is this node
    /// switched off" (an index it keeps, rather than a walk up every
    /// candidate's parents).
    pub fn adopt_switched_on_where(&mut self, ecs: &World, off: impl Fn(Entity) -> bool) {
        let have: std::collections::HashSet<Entity> =
            self.map.iter().map(|l| l.entity).chain(self.cmap.iter().map(|l| l.entity)).collect();
        let late: Vec<Entity> = ecs
            .query::<RigidBody>()
            .filter(|(e, rb)| {
                rb.mode != floptle_core::BodyMode::Static && !have.contains(e) && !off(*e)
            })
            .map(|(e, _)| e)
            .collect();
        for e in late {
            if !self.add_body_for(e, ecs) {
                self.add_compound_for(e, ecs);
            }
        }
    }

    pub fn set_body_active(&mut self, eid: u32, active: bool) {
        for l in &self.map {
            if l.entity.index() == eid {
                self.world.bodies[l.body].active = active;
                return;
            }
        }
    }

    /// Set a body's velocity by its entity index (scripts write velocity each frame).
    /// Mutable access to a terrain collider's chunk field by its node's entity index —
    /// the runtime terrain API (`terrain.sculpt`/`dig` from Lua) applies each edit to
    /// the sim's copy through this, keeping collision in lockstep with the authority
    /// field the editor applies the same op to.
    /// The dominant-frame carry, done exactly: the whole sim rides `delta`
    /// through the world (see [`PhysicsWorld::ride`]), and of the colliders
    /// only those owned by an entity in `riders` (the planet's terrain, what
    /// stands on it) ride with it. Bodies and assemblies in another frame are
    /// then shifted by the difference, those in none by `-delta`.
    pub fn ride_frame(&mut self, delta: DVec3, riders: &[u32]) {
        if !self.usable_move(u32::MAX, "frame carry", delta) {
            return;
        }
        // A set: a planet's base can be thousands of pieces, each asked about.
        let riders: std::collections::HashSet<u32> = riders.iter().copied().collect();
        self.world.ride(delta, |c| c.eid.is_some_and(|e| riders.contains(&e)));
        // A switched-off node's colliders ride with it while they are away,
        // or they come back where the frame was (see `parked`).
        for c in &mut self.parked {
            if c.eid.is_some_and(|e| riders.contains(&e)) {
                c.anchor += delta;
            }
        }
    }

    /// Re-anchor a tagged collider (an on-rails planet's terrain moved this tick).
    pub fn set_collider_anchor(&mut self, eid: u32, anchor: DVec3) {
        let origin = self.world.origin;
        if let Some(c) = self.world.colliders.iter_mut().find(|c| c.eid == Some(eid)) {
            c.re_anchor(anchor, origin);
        }
    }

    /// Translate one body by `delta` without touching its velocity — the
    /// dominant-frame carry: when an on-rails moon moves, everything inside its
    /// sphere of influence moves with it (patched conics: you're simulated in
    /// the dominant body's frame). The render anchor shifts too, so the carry
    /// never smears interpolation.
    pub fn shift_body(&mut self, eid: u32, delta: DVec3) {
        if !self.usable_move(eid, "carry", delta) {
            return;
        }
        for l in &self.map {
            if l.entity.index() == eid {
                let d = delta.as_vec3();
                self.world.bodies[l.body].pos += d;
                if let Some(p) = self.tick_prev.get_mut(l.body) {
                    *p += d;
                }
                return;
            }
        }
    }

    /// Teleport a body to an absolute world position (a script wrote the node's
    /// position): velocity is preserved, the render anchor moves with it so the
    /// jump doesn't smear across interpolation.
    pub fn set_body_position(&mut self, eid: u32, pos: DVec3) {
        if !self.usable_point(eid, "position", pos) {
            return;
        }
        for l in &self.map {
            if l.entity.index() == eid {
                let local = (pos - self.world.origin).as_vec3();
                self.world.bodies[l.body].pos = local;
                // Both anchors: before the first tick there is no tick one,
                // and the writeback falls back to the step's.
                self.world.bodies[l.body].prev_pos = local;
                if let Some(p) = self.tick_prev.get_mut(l.body) {
                    *p = local;
                }
                // A teleport moves the body out from under whatever it was
                // resting on — asleep or not, the ground underneath it is
                // now a question the solver has not asked yet.
                self.world.bodies[l.body].wake_for(crate::body::WakeReason::Script);
                return;
            }
        }
        // An assembly root: its origin goes there, and what is jointed to it
        // goes along. `node.tickPos = p` on a vessel root did nothing at all.
        if self.cmap.iter().any(|l| l.entity.index() == eid) {
            self.set_compound_origin(eid, pos);
        }
    }

    /// Every dynamic body's entity index + absolute world position (carry pass).
    pub fn body_positions(&self) -> Vec<(u32, DVec3)> {
        self.map
            .iter()
            .map(|l| {
                (l.entity.index(), self.world.bodies[l.body].pos.as_dvec3() + self.world.origin)
            })
            .collect()
    }

    /// The sim's own copy of a terrain field, for writing — `terrain.sculpt`,
    /// `terrain.dig`, a streamed chunk landing.
    ///
    /// **Drops the collider's cached surface on the way out.** The caller gets
    /// the whole field and may write anywhere in it, and every cached triangle
    /// is a claim about voxels that are about to change; a stale one would hold
    /// a dug tunnel shut, which is the exact bug the mesh-accurate collider was
    /// added to avoid the mirror image of. Done here rather than at each call
    /// site because this is the only way the field is handed out.
    pub fn terrain_field_mut(&mut self, eid: u32) -> Option<&mut floptle_field::ChunkField> {
        self.world.note_level_edit(&[None]);
        self.world
            .colliders
            .iter_mut()
            .find(|c| c.eid == Some(eid))
            .and_then(|c| c.shape.chunk_terrain_mut())
            .map(|t| {
                t.invalidate_surface();
                &mut t.field
            })
    }

    /// [`Self::terrain_field_mut`] for a write that knows which chunks it
    /// changes: the collider forgets only the triangles those chunks could
    /// have given it, rather than every chunk it had meshed.
    pub fn terrain_chunks_mut(&mut self, eid: u32, written: &[[i32; 3]]) -> Option<&mut floptle_field::ChunkField> {
        self.note_terrain_chunks(eid, written);
        self.world
            .colliders
            .iter_mut()
            .find(|c| c.eid == Some(eid))
            .and_then(|c| c.shape.chunk_terrain_mut())
            .map(|t| {
                t.invalidate_chunks(written);
                &mut t.field
            })
    }

    /// The terrain collider on node `eid`, for an edit that will hand it new
    /// collision meshes itself ([`ChunkTerrain::adopt_mesh`]): nothing cached
    /// is forgotten, so until those land the old triangles stand.
    pub fn terrain_collider_mut(&mut self, eid: u32) -> Option<&mut ChunkTerrain> {
        self.world.note_level_edit(&[None]);
        self.world.colliders.iter_mut().find(|c| c.eid == Some(eid)).and_then(|c| c.shape.chunk_terrain_mut())
    }

    /// [`Self::terrain_collider_mut`] for an edit or a re-mesh that knows
    /// which chunks it changes: the edit is recorded as those chunks' bounds,
    /// so what rests on the level elsewhere is not disturbed by it.
    pub fn terrain_collider_mut_at(&mut self, eid: u32, chunks: &[[i32; 3]]) -> Option<&mut ChunkTerrain> {
        self.note_terrain_chunks(eid, chunks);
        self.world.colliders.iter_mut().find(|c| c.eid == Some(eid)).and_then(|c| c.shape.chunk_terrain_mut())
    }

    /// Record an edit of `chunks` of node `eid`'s terrain, each as its
    /// world-space sphere ([`ChunkTerrain::chunk_sphere`]). No such terrain,
    /// or no chunks named, is an edit that could be anywhere.
    fn note_terrain_chunks(&mut self, eid: u32, chunks: &[[i32; 3]]) {
        let origin = self.world.origin;
        let regions: Vec<Option<(DVec3, f64)>> = match self
            .world
            .colliders
            .iter_mut()
            .find(|c| c.eid == Some(eid))
            .and_then(|c| {
                let offset = (c.anchor - origin).as_vec3();
                c.shape.chunk_terrain_mut().map(|t| (t, offset))
            }) {
            Some((t, offset)) if !chunks.is_empty() => chunks
                .iter()
                .map(|&k| {
                    let (centre, r) = t.chunk_sphere(k);
                    Some((origin + (centre + offset).as_dvec3(), r as f64))
                })
                .collect(),
            _ => vec![None],
        };
        self.world.note_level_edit(&regions);
    }

    /// Skip body `eid`'s ground snap for its next tick (`Body::skip_snap`):
    /// its feet push it up out of the ground as ever, but do not pull it
    /// down onto ground it is walking over. One call is one tick.
    pub fn skip_body_ground_snap(&mut self, eid: u32) {
        if let Some(l) = self.map.iter().find(|l| l.entity.index() == eid) {
            self.world.bodies[l.body].skip_snap = true;
        }
    }

    /// Put the body on node `eid` to sleep now, or wake it.
    ///
    /// Asleep, the solver skips it — no gravity, no contacts against the
    /// level — until something wakes it: a velocity write, a moving platform,
    /// or its ground going away (a body put to sleep in the air wakes and falls
    /// at the next check). Better than making it kinematic, which changes how
    /// it behaves rather than whether it is simulated.
    /// Let the body fall through one-way platforms for `seconds`, and wake it
    /// so a player standing still on a ledge drops at once.
    pub fn set_body_drop_through(&mut self, eid: u32, seconds: f32) {
        let Some(bi) = self.map.iter().find(|l| l.entity.index() == eid).map(|l| l.body) else { return };
        self.world.bodies[bi].drop_through = seconds.max(0.0);
        if seconds > 0.0 {
            self.world.set_asleep(bi, false);
        }
    }

    /// Set a turning body's spin about Z, radians a second (`node.spin`). A
    /// body that does not turn, or whose Z turn is frozen, ignores it.
    pub fn set_body_spin(&mut self, eid: u32, spin: f32) {
        if !spin.is_finite() {
            self.world.sanity.refuse(eid, "spin", spin);
            return;
        }
        let Some(bi) = self.map.iter().find(|l| l.entity.index() == eid).map(|l| l.body) else { return };
        let b = &mut self.world.bodies[bi];
        if b.rotates && !b.lock_rot[2] {
            b.ang_vel.z = spin;
            self.world.set_asleep(bi, false);
        }
    }

    /// `node.asleep = …` on a body, or on an assembly root for its compound.
    pub fn set_body_asleep(&mut self, eid: u32, asleep: bool) {
        if let Some(bi) = self.map.iter().find(|l| l.entity.index() == eid).map(|l| l.body) {
            self.world.set_asleep(bi, asleep);
            return;
        }
        let Some(ci) = self.cmap.iter().find(|l| l.entity.index() == eid).map(|l| l.compound) else {
            return;
        };
        if asleep {
            self.world.reindex_colliders();
            self.world.put_compound_to_sleep(ci);
        } else {
            self.world.compounds[ci].wake(crate::body::WakeReason::Script);
        }
    }

    pub fn set_body_velocity(&mut self, eid: u32, vel: Vec3) {
        if !self.usable(eid, "velocity", vel) {
            return;
        }
        for l in &self.map {
            if l.entity.index() == eid {
                // A sleeping body handed a velocity too slow to keep it awake
                // (a script stopping it before it dozes, `node.vel = vec3(0,
                // 0, 0)`) stays asleep: waking it for nothing put it back in
                // the solver until it settled again, every time.
                let still = vel.length_squared() <= crate::world::SLEEP_LINEAR_SPEED * crate::world::SLEEP_LINEAR_SPEED;
                if self.world.bodies[l.body].asleep && still {
                    self.world.bodies[l.body].vel = Vec3::ZERO;
                    return;
                }
                self.world.bodies[l.body].vel = vel;
                // A script that just handed a sleeping body a velocity means
                // it, and the next step must actually integrate it rather
                // than silently discard the write until something else wakes
                // the body.
                self.world.bodies[l.body].wake_for(crate::body::WakeReason::Script);
                return;
            }
        }
        // An assembly root takes it as the craft's velocity, and wakes for it
        // as a body does. `node.vel = v` on a vessel root did nothing at all.
        if let Some(c) = self.compound_of_mut(eid) {
            c.vel = vel;
            c.wake(crate::body::WakeReason::Script);
        }
    }

    /// The scene's surface frictions, by node (`floptle_core::SurfaceFriction`,
    /// read by `PhysicsWorld::surface_friction`). Each step, so a script that
    /// freezes a lake or salts a road changes the grip on the step it does.
    pub fn sync_surface_friction(&mut self, ecs: &World) {
        let map = &mut self.world.surface_friction;
        map.clear();
        for (e, f) in ecs.query::<floptle_core::SurfaceFriction>() {
            map.insert(e.index(), f.0.max(0.0));
        }
    }

    /// Re-read each dynamic body's tunable RigidBody params from the ECS (shape/size,
    /// friction, restitution, gravity on/off, position/rotation locks), without resetting
    /// position or velocity. Lets the Inspector edit these live while playing — including
    /// dragging the radius/height/half-extents or switching shapes — with no teleport/reset.
    /// A lock that turns on here freezes the body where it is: the restored position/
    /// rotation re-captures from the current state, so toggling a lock mid-play (Inspector
    /// or a script's `rig.lock_y = true`) never teleports the body back to its spawn.
    pub fn sync_dynamic_params(&mut self, ecs: &World) {
        for i in 0..self.map.len() {
            let (ent, bidx) = (self.map[i].entity, self.map[i].body);
            if let Some(rb) = ecs.get::<RigidBody>(ent) {
                // Letting go of align_up hands the turn back to the locks,
                // which hold the angle they captured: from where the body
                // stands now, not where it stood at spawn.
                let newly_rot_locked = (0..3).any(|a| rb.locks_rot()[a] && !self.map[i].lock_rot[a])
                    || (self.map[i].align_up && !rb.align_up && rb.locks_rot().iter().any(|&l| l));
                if newly_rot_locked && let Some(t) = ecs.get::<Transform>(ent) {
                    // Locked axes were held at rot0 anyway, so a full re-capture keeps
                    // them while adopting the current angle on the newly-locked ones.
                    self.map[i].rot0 = t.rotation;
                }
                self.map[i].lock_rot = rb.locks_rot();
                self.map[i].align_up = rb.align_up;
                let height_set = self.map[i].height_set;
                // Live layer switches: `node.layer = "Ghost"` (or an Inspector
                // edit) re-resolves against the play-start layer table.
                let layer = self.layers.index_for(ecs, ent);
                // Live Dynamic ↔ Kinematic switches (`rig.kinematic = true` /
                // the Inspector's mode dropdown). Static is structural — the
                // editor rebuilds the sim for it.
                let kinematic = rb.mode == floptle_core::BodyMode::Kinematic;
                // Kinematic bodies follow their node's transform (scripts and
                // animation move the node; the sim just tracks it) — origin-
                // relative in f64 so far-out platforms stay exact. On clients,
                // snapshots drive the transform, so this also keeps a
                // replicated platform's hull where players see it.
                let kin_pos = kinematic.then(|| {
                    (world_transform(ecs, ent).translation - self.world.origin).as_vec3()
                });
                let b = &mut self.world.bodies[bidx];
                b.layer = layer;
                // Live trigger toggles (the Inspector checkbox while playing).
                b.sensor = ecs.get::<floptle_core::Trigger>(ent).is_some();
                // Live toggles from the Inspector / `rig.pushboxOnly`.
                b.pushbox_only = rb.pushbox_only;
                if b.kinematic && !kinematic {
                    // Waking up into Dynamic: start from rest at the tracked
                    // pose, and genuinely awake — `rig.kinematic = 0` (the
                    // documented live switch a grabbed prop uses on release)
                    // must not hand back a body the solver still thinks is
                    // asleep from before it was ever picked up.
                    b.vel = Vec3::ZERO;
                    b.wake_for(crate::body::WakeReason::Script);
                }
                b.kinematic = kinematic;
                if let Some(p) = kin_pos {
                    b.prev_pos = b.pos;
                    b.pos = p;
                }
                b.lock_rot = rb.locks_rot();
                let rotates = turns(rb);
                if rotates != b.rotates || (kinematic && (rotates || has_corners(&b.shape))) {
                    // Switched on (or carried by its node while kinematic):
                    // take the node's rotation. Switched off: upright again,
                    // as a body that does not turn always is.
                    let r = if rotates || has_corners(&b.shape) {
                        world_transform(ecs, ent).rotation
                    } else {
                        Quat::IDENTITY
                    };
                    b.orient = r;
                    b.prev_orient = r;
                    b.ang_vel = Vec3::ZERO;
                }
                b.rotates = rotates;
                for a in 0..3 {
                    if rb.locks_pos()[a] && !b.lock_pos[a] {
                        crate::body::set_axis(&mut b.home, a, crate::body::axis(b.pos, a));
                    }
                }
                b.restitution = rb.restitution;
                b.friction = rb.friction;
                b.slope_limit = rb.slope_limit.clamp(0.0, 90.0).to_radians();
                b.ground_snap = rb.ground_snap;
                b.use_gravity = rb.gravity;
                b.mass = rb.mass.max(1e-4);
                b.lock_pos = rb.locks_pos();
                let scale = world_transform(ecs, ent).scale;
                b.radius = match rb.kind {
                    BodyKind::Sphere | BodyKind::Capsule => rb.world_radius(scale),
                    _ => rb.radius.max(0.01),
                };
                b.shape = match rb.kind {
                    BodyKind::Sphere => BodyShape::Sphere,
                    BodyKind::Capsule => {
                        // A script-set height (crouch, or simply a controller
                        // with its own stand height) outranks the authored one
                        // — otherwise this rebuild undid it every step. It is
                        // the body's own height, in world units, already.
                        let h = height_set.unwrap_or(rb.world_height(scale));
                        let half = (h.max(2.0 * b.radius) * 0.5 - b.radius).max(0.0);
                        BodyShape::Capsule { half_height: half }
                    }
                    BodyKind::Box => {
                        let s = world_transform(ecs, ent).scale;
                        let h = rb.half_extents;
                        BodyShape::Box { half: Vec3::new(h[0] * s.x, h[1] * s.y, h[2] * s.z) }
                    }
                    BodyKind::Polygon => {
                        let s = world_transform(ecs, ent).scale;
                        BodyShape::Polygon {
                            outline: polygon_outline(ecs, ent, rb),
                            half_depth: (rb.half_extents[2] * s.z).abs().max(1e-3),
                        }
                    }
                    // The hull is built once, from the mesh, when the body
                    // is; rebuilding it every tick would cost a hull a tick.
                    BodyKind::Mesh => match b.shape {
                        BodyShape::Hull(h) => BodyShape::Hull(h),
                        _ => match mesh_hull(ecs, ent) {
                            Some(h) => BodyShape::Hull(h),
                            None => {
                                let s = world_transform(ecs, ent).scale.abs();
                                let h = rb.half_extents;
                                BodyShape::Box { half: Vec3::new(h[0] * s.x, h[1] * s.y, h[2] * s.z).max(Vec3::splat(1e-3)) }
                            }
                        },
                    },
                };
                if let BodyShape::Hull(h) = b.shape {
                    b.radius = h.inner_radius().max(1e-3);
                }
            }
        }
        self.sync_compound_masses(ecs);
        // Refresh the kinematic hulls dynamic bodies collide against (poses
        // were just synced above). Cheap: kinematic bodies are few. A sensor
        // (trigger) kinematic never pushes anything, so it stays out.
        // Each body's entity through one walk of the links: looked up per
        // body, a thousand kinematic parts cost a million comparisons a frame.
        let mut eid_of: Vec<Option<u32>> = vec![None; self.world.bodies.len()];
        for l in &self.map {
            if let Some(slot) = eid_of.get_mut(l.body) {
                *slot = Some(l.entity.index());
            }
        }
        self.world.kin_hulls = self
            .world
            .bodies
            .iter()
            .enumerate()
            .filter(|(_, b)| b.kinematic && !b.sensor && !b.off)
            .filter_map(|(bi, b)| {
                let eid = eid_of[bi]?;
                Some(BodyHull {
                    eid,
                    owner: eid,
                    pos: b.pos,
                    radius: b.radius,
                    shape: b.shape,
                    up: b.up,
                    layer: b.layer,
                    orient: b.orient,
                })
            })
            .collect();
    }

    /// Re-read each assembly part's RigidBody `mass` into its compound: a
    /// changed part re-derives the compound's mass, centre of mass and inertia
    /// in place ([`Compound::set_shape_masses`]), so a tank that burns off or a
    /// hold that fills weighs what the game says, every tick, with no rebuild.
    /// The render anchor moves with the centre of mass so the change never
    /// shows as a jump. Unchanged masses cost one lookup per part.
    fn sync_compound_masses(&mut self, ecs: &World) {
        let mut masses: Vec<(u64, f32)> = Vec::new();
        for li in 0..self.cmap.len() {
            let ci = self.cmap[li].compound;
            masses.clear();
            for s in &self.world.compounds[ci].shapes {
                let Some(rb) = ecs
                    .entity_with::<RigidBody>(s.id as u32)
                    .and_then(|e| ecs.get::<RigidBody>(e))
                else {
                    continue;
                };
                // The same floor `compound_from` bakes with.
                let m = rb.mass.max(1e-3);
                if m != s.mass {
                    masses.push((s.id, m));
                }
            }
            if masses.is_empty() {
                continue;
            }
            let c = &mut self.world.compounds[ci];
            let before = c.pos;
            if c.set_shape_masses(&masses) {
                let d = c.pos - before;
                if let Some(p) = self.tick_prev_c.get_mut(ci) {
                    p.0 += d;
                }
            }
        }
    }

    /// Re-gather the compound rooted at `root_eid` from its current part nodes
    /// (`assembly.rebuild`), carrying its motion over: the new centre of mass
    /// takes the velocity that point of the old body had and the spin is kept,
    /// so a moving vessel that gains or loses parts flies on instead of
    /// stopping dead. The anchor and the switched-off flag carry over too.
    ///
    /// The parts are gathered from the nodes, but the pose comes from the old
    /// body: a node shows the pose interpolated between the last two ticks,
    /// so building from it set a moving craft back by up to a tick's travel
    /// (2 m at 130 m/s), and measured the centre of mass's shift from a point
    /// the craft had already left (10 m/s of false velocity at 5 rad/s).
    /// Returns whether a compound exists afterwards.
    pub fn rebuild_compound(&mut self, root_eid: u32, ecs: &World) -> bool {
        let old = self.compound_of(root_eid).map(|c| {
            let prev_origin = c.prev_pos + c.prev_orient * c.local_origin;
            (c.pos, c.vel, c.ang_vel, c.anchored, c.off, c.origin(), c.orient, prev_origin, c.prev_orient)
        });
        // Its grips, with their anchors as world points, to put back on the
        // new compound (removing it drops them).
        let ci = self.cmap.iter().find(|l| l.entity.index() == root_eid).map(|l| l.compound);
        // Each with its anchor as a world point, the turn it holds the other
        // end at, and the other end's owner (its slot may move).
        let grips: Vec<(crate::joints::JointRt, Vec3, Quat, Option<u32>)> = match ci {
            Some(ci) => {
                let c = &self.world.compounds[ci];
                self.world
                    .joints
                    .iter()
                    .filter(|j| j.scripted && j.a == crate::joints::Link::Compound(ci))
                    .map(|j| (j.clone(), c.pos + c.orient * j.anchor_a, c.orient * j.rel0, j.b.map(|b| self.link_owner(b))))
                    .collect()
            }
            None => Vec::new(),
        };
        self.remove_compound(root_eid);
        let Some(root) = ecs.entity_with::<RigidBody>(root_eid) else { return false };
        if !self.add_compound_for(root, ecs) {
            return false;
        }
        if let Some((pos, vel, ang_vel, anchored, off, origin, orient, prev_origin, prev_orient)) = old
            && let Some(c) = self.compound_of_mut(root_eid)
        {
            // The assembly origin stays where the old body had it; the new
            // centre of mass sits at its own offset from there.
            c.orient = orient;
            c.pos = origin - orient * c.local_origin;
            c.prev_orient = prev_orient;
            c.prev_pos = prev_origin - prev_orient * c.local_origin;
            c.vel = vel + ang_vel.cross(c.pos - pos);
            c.ang_vel = ang_vel;
            c.anchored = anchored;
            c.off = off;
            if anchored {
                c.vel = Vec3::ZERO;
                c.ang_vel = Vec3::ZERO;
            }
        }
        if let Some(ni) = self.cmap.iter().find(|l| l.entity.index() == root_eid).map(|l| l.compound) {
            let c = &self.world.compounds[ni];
            let (pos, orient) = (c.pos, c.orient);
            for (mut j, p, held, other) in grips {
                if let (Some(crate::joints::Link::Compound(_)), Some(o)) = (j.b, other) {
                    match self.cmap.iter().find(|l| l.entity.index() == o) {
                        Some(l) => j.b = Some(crate::joints::Link::Compound(l.compound)),
                        None => continue,
                    }
                }
                j.a = crate::joints::Link::Compound(ni);
                j.anchor_a = orient.inverse() * (p - pos);
                j.rel0 = orient.inverse() * held;
                self.world.joints.push(j);
            }
        }
        true
    }

    /// Set a capsule body's total standing height (for crouch). The feet stay planted —
    /// the body shrinks/grows from the top, so the center (and a camera at it) lowers
    /// when crouching. No-op on a sphere body or when the height is unchanged.
    ///
    /// The height is remembered on the link, so the per-step component sync
    /// (which otherwise rebuilds the capsule from the authored `RigidBody`
    /// height) leaves it alone. Re-planting the feet against a shape that had
    /// silently snapped back was a constant push along `up` every frame.
    pub fn set_body_height(&mut self, eid: u32, height: f32) {
        if !height.is_finite() {
            self.world.sanity.refuse(eid, "height", height);
            return;
        }
        for l in &mut self.map {
            if l.entity.index() == eid {
                let b = &mut self.world.bodies[l.body];
                if let BodyShape::Capsule { half_height } = b.shape {
                    let r = b.radius;
                    let new_half = (height.max(2.0 * r) * 0.5 - r).max(0.0);
                    l.height_set = Some(height);
                    if new_half != half_height {
                        b.pos += b.up * (new_half - half_height); // keep feet planted
                        b.prev_pos += b.up * (new_half - half_height); // don't smear the resize
                        b.shape = BodyShape::Capsule { half_height: new_half };
                    }
                }
                return;
            }
        }
    }

    fn writeback_transforms(&self, ecs: &mut World, alpha: f32) {
        for link in &self.map {
            let b = &self.world.bodies[link.body];
            if !b.active || b.kinematic {
                continue;
            }
            let p = b.prev_pos.lerp(b.pos, alpha);
            self.write_one_transform(ecs, link, p, alpha);
        }
        self.writeback_compounds(ecs, alpha, false);
    }

    /// Write one body's (interpolated) sim-frame position to its entity's transform,
    /// honoring the rotation-axis locks.
    fn write_one_transform(&self, ecs: &mut World, link: &BodyLink, p: Vec3, alpha: f32) {
        let world_pos = self.world.origin + DVec3::new(p.x as f64, p.y as f64, p.z as f64);
        let local = local_translation_for(ecs, link.entity, world_pos);
        let b = &self.world.bodies[link.body];
        if b.rotates {
            // The solver's turn is the node's world rotation, written in its
            // parent's frame.
            let world = b.prev_orient.slerp(b.orient, alpha).normalize();
            let parent = ecs
                .get::<floptle_core::Parent>(link.entity)
                .map(|p| world_transform(ecs, p.0).rotation)
                .unwrap_or(Quat::IDENTITY);
            if let Some(t) = ecs.get_mut::<Transform>(link.entity) {
                t.translation = local;
                t.rotation = (parent.inverse() * world).normalize();
            }
            return;
        }
        if let Some(t) = ecs.get_mut::<Transform>(link.entity) {
            t.translation = local;
            // Align-to-gravity: tilt the node so local +Y tracks the body's up
            // (kept along −gravity by the step) — a planet-walker stands on the
            // planet visually, and its children (camera, held items) inherit the
            // tilt. Shortest-arc + slerp smoothing preserves the node's own
            // heading (yaw about up) untouched. Takes priority over lock_rot.
            if link.align_up {
                let up = self.world.bodies[link.body].up;
                let cur = (t.rotation * Vec3::Y).normalize_or_zero();
                if cur != Vec3::ZERO && cur.dot(up) < 0.99995 {
                    let target = Quat::from_rotation_arc(cur, up) * t.rotation;
                    t.rotation = t.rotation.slerp(target, align_up_ease(self.writeback_dt)).normalize();
                }
                return;
            }
            // Rotation constraints: keep the authored angle on each locked axis.
            if link.lock_rot.iter().any(|&l| l) {
                let (ay, ax, az) = t.rotation.to_euler(EulerRot::YXZ);
                let (by, bx, bz) = link.rot0.to_euler(EulerRot::YXZ);
                t.rotation = Quat::from_euler(
                    EulerRot::YXZ,
                    if link.lock_rot[1] { by } else { ay }, // Y axis
                    if link.lock_rot[0] { bx } else { ax }, // X axis
                    if link.lock_rot[2] { bz } else { az }, // Z axis
                );
            }
        }
    }
}


/// A tilemap is never a body. Its collision is its solid tiles, which the
/// editor adds as static colliders, and a RigidBody on one is read as "these
/// tiles are solid". Built as a body, it became one default-sized box at the
/// map's middle in place of every tile, so a level that looked solid was a
/// single unit cube.
fn is_tilemap(ecs: &World, e: Entity) -> bool {
    matches!(ecs.get::<floptle_core::Matter>(e), Some(floptle_core::Matter::Tilemap { .. }))
}

/// How fast an align-to-gravity body's tilt closes on its up, per second:
/// `1 - exp(-k dt)` of the gap goes in a frame of `dt`. Chosen so a 60 fps
/// frame closes 35% of it, which is what every frame closed when the ease
/// was counted in frames, so a game at 60 fps looks as it always did.
/// `-ln(0.65) * 60`.
const ALIGN_UP_RATE: f32 = 25.846_975;

/// The fraction of the tilt gap one writeback of `dt` seconds closes.
fn align_up_ease(dt: f32) -> f32 {
    1.0 - (-ALIGN_UP_RATE * dt.max(0.0)).exp()
}

/// Most substeps one tick runs: a 1/120 s substep under a whole second's
/// tick is 120, so this is never reached by a tick a game asks for, only by
/// one whose length is endless or absurd, which would otherwise run billions.
const MAX_TICK_SUBSTEPS: u32 = 1024;

/// How many `fixed_dt` substeps make up a tick of `tick_dt`: at least one, at
/// most [`MAX_TICK_SUBSTEPS`], and one for a tick that is not a number.
fn tick_substeps(tick_dt: f32, fixed_dt: f32) -> u32 {
    let n = (tick_dt / fixed_dt).round();
    if n.is_nan() { 1 } else { (n.max(1.0) as u32).min(MAX_TICK_SUBSTEPS) }
}

#[cfg(test)]
mod runtime_body_tests {
    use super::*;

    /// A distant body costs a mesh trigger's narrow phase nothing.
    ///
    /// The sensor pass is hand-rolled and bypasses the solver's broadphase, so
    /// without its own reject it runs body × sample centre × `col.distance`
    /// behind nothing but a layer mask, and a `TriMeshCollider::distance` is
    /// 125 spatial-hash lookups at any range: one trigger on a 1,037-triangle
    /// mesh is a ~57 ms stall on a fifth of all frames.
    ///
    /// Asserted by counting `distance` calls, not by timing: the property is
    /// exact, and a duration would be a ratio against runner speed.
    #[test]
    fn a_distant_body_never_reaches_a_triggers_narrow_phase() {
        use crate::shapes::{BoxShape, CollisionShape};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// A box that reports its bound honestly and counts every exact query,
        /// standing in for the trimesh whose `distance` is 125 hash lookups.
        struct Counting(BoxShape, Arc<AtomicUsize>);
        impl CollisionShape for Counting {
            fn distance(&self, p: Vec3) -> f32 {
                self.1.fetch_add(1, Ordering::Relaxed);
                self.0.distance(p)
            }
            fn normal(&self, p: Vec3) -> Vec3 {
                self.0.normal(p)
            }
            fn bounds(&self) -> Option<(Vec3, f32)> {
                self.0.bounds()
            }
        }

        // The real thing, first: the trimesh must actually offer a bound, or
        // every reject below is dead code in production.
        let tri = crate::shapes::TriMeshCollider::new(
            &[Vec3::ZERO, Vec3::X, Vec3::Z],
            &[0, 1, 2],
        );
        assert!(
            tri.bounds().is_some(),
            "a TriMeshCollider owns a fixed triangle list, so its extent is known at build time — leaving it unbounded is what made it an always-candidate"
        );

        // 64 bodies parked together, and a 1-unit trigger at the origin.
        fn bodies_at(body_at: DVec3) -> World {
            let mut ecs = World::default();
            for i in 0..64 {
                let e = ecs.spawn();
                ecs.insert(e, Transform::from_translation(body_at + DVec3::new(i as f64, 0.0, 0.0)));
                ecs.insert(e, RigidBody { gravity: false, ..Default::default() });
            }
            ecs
        }

        let count_for = |body_at: DVec3| -> usize {
            let ecs = bodies_at(body_at);
            let mut sim = Sim::build(&ecs, &[], GravityField::uniform(Vec3::ZERO), DVec3::ZERO);
            let hits = Arc::new(AtomicUsize::new(0));
            let shape = Counting(
                BoxShape::new(Vec3::ZERO, Vec3::splat(1.0), Quat::IDENTITY),
                hits.clone(),
            );
            sim.world.add_collider_tagged(
                DVec3::ZERO,
                Box::new(shape),
                0,
                Some(9_999),
                true, // a TRIGGER — this is the whole subject
            );
            sim.step_tick(1.0 / 60.0, None);
            hits.load(Ordering::Relaxed)
        };

        // 64 bodies 200 units from a 1-unit trigger: not one exact query.
        assert_eq!(
            count_for(DVec3::new(200.0, 0.0, 0.0)),
            0,
            "a body outside the trigger's bound must be rejected before the narrow \
             phase — this is the 57 ms"
        );

        // …and the fixture can tell the difference. Without this the assert
        // above passes just as well on a sensor pass that was deleted.
        assert!(
            count_for(DVec3::new(0.0, 0.0, 0.0)) > 0,
            "a body ON the trigger must still be tested exactly, or the reject has \
             simply switched triggers off"
        );
    }

    fn world_with_bodies(n: usize) -> (World, Vec<Entity>) {
        let mut w = World::default();
        let mut ents = Vec::new();
        for i in 0..n {
            let e = w.spawn();
            w.insert(
                e,
                Transform::from_translation(DVec3::new(10.0 * i as f64, 5.0, 0.0)),
            );
            w.insert(e, RigidBody { gravity: true, ..Default::default() });
            ents.push(e);
        }
        (w, ents)
    }

    /// Runtime digs must reach collision, not just the drawn surface: carve the
    /// floor out from under a resting body through `terrain_field_mut` (the
    /// exact mirror path `terrain.dig` takes) and the body must fall into the
    /// hole — "standing on the invisible old surface" is the shipped bug this
    /// pins down (a Solar playtest).
    #[test]
    fn digging_under_a_body_updates_collision() {
        use floptle_field::{Brush, BrushProfile, ChunkField};
        let mut field = ChunkField::new(0.75);
        field.fill_slab(
            Vec3::new(-24.0, -6.0, -24.0),
            Vec3::new(24.0, 0.0, 24.0),
            0.0,
            [0.5; 3],
        );
        let (ecs, ents) = world_with_bodies(1);
        let e = ents[0];
        let mut sim = Sim::build_layered(
            &ecs,
            &[TerrainVolume { eid: Some(e.index() + 100), ..TerrainVolume::new(DVec3::ZERO, &field) }],
            GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)),
            DVec3::ZERO,
            floptle_core::Layers::default(),
        );
        let step = 1.0 / 60.0;
        for _ in 0..240 {
            sim.step_tick(step, None);
        }
        let rest = sim.body_snapshot(e.index()).unwrap();
        assert!(
            rest.pos.y > -1.5 && rest.pos.y < 2.5,
            "body must come to rest ON the slab first (y = {})",
            rest.pos.y
        );
        // Dig straight down through the mirror path — same dabs the Lua tool lands.
        let f = sim.terrain_field_mut(e.index() + 100).expect("terrain collider by eid");
        for i in 0..8 {
            f.sculpt(
                Brush::Lower,
                Vec3::new(rest.pos.x as f32, -0.5 * i as f32, rest.pos.z as f32),
                2.5,
                1.0,
                BrushProfile::default(),
            );
        }
        for _ in 0..240 {
            sim.step_tick(step, None);
        }
        let after = sim.body_snapshot(e.index()).unwrap();
        assert!(
            after.pos.y < rest.pos.y - 1.0,
            "the body must FALL into the freshly dug hole (rested at y = {}, now y = {})",
            rest.pos.y,
            after.pos.y
        );
    }

    /// A terrain node's rotation + uniform scale must apply to collision: a slab
    /// built at local y∈[-6,0], scaled 2× and pitched 30°, must catch a falling
    /// body at the transformed surface height — not at the untransformed one.
    #[test]
    fn terrain_rotation_and_scale_apply_to_collision() {
        use floptle_field::ChunkField;
        let mut field = ChunkField::new(0.75);
        field.fill_slab(
            Vec3::new(-20.0, -6.0, -20.0),
            Vec3::new(20.0, 0.0, 20.0),
            0.0,
            [0.5; 3],
        );
        let rot = Quat::from_rotation_x(30f32.to_radians());
        let scale = 2.0f32;
        // Drop a body above x=0, z=4: the rotated+scaled surface under it sits at
        // world y = (rot * (local_surface * s)).y for the local point the world
        // vertical maps to — sample it through the same math the collider uses.
        let mut ecs = World::default();
        let e = ecs.spawn();
        ecs.insert(e, Transform::from_translation(DVec3::new(0.0, 30.0, 4.0)));
        // Enough grip to stand on a 30° pitch: friction is Coulomb, so a ramp
        // holds while `tan(angle) ≤ friction` and tan(30°) ≈ 0.58. The default
        // 0.3 slides off it, correctly — and this test is about where the
        // surface is, not about whether the body stays on it.
        ecs.insert(e, RigidBody { gravity: true, friction: 0.8, ..Default::default() });
        let mut sim = Sim::build_layered(
            &ecs,
            &[TerrainVolume { rot, scale, ..TerrainVolume::new(DVec3::ZERO, &field) }],
            GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)),
            DVec3::ZERO,
            floptle_core::Layers::default(),
        );
        for _ in 0..600 {
            sim.step_tick(1.0 / 60.0, None);
        }
        let rest = sim.body_snapshot(e.index()).unwrap();
        // The unrotated, unscaled slab top is y = 0. Pitched 30° about X, the
        // surface under z = 4 rises/falls by tan(30°)·z·…; just assert the body
        // rests above the untransformed surface and on the transformed one:
        // distance-to-surface through the collider ≈ its capsule radius.
        let d = {
            let f = sim.terrain_field_mut(u32::MAX);
            assert!(f.is_none(), "untagged volume must not resolve by eid");
            let local = (rot.inverse()
                * Vec3::new(rest.pos.x as f32, rest.pos.y as f32, rest.pos.z as f32))
                / scale;
            field.d(local) * scale
        };
        assert!(
            d > 0.05 && d < 1.5,
            "body must rest just off the TRANSFORMED surface (collider-frame d = {d}, \
             pos = {:?})",
            rest.pos
        );
        assert!(
            rest.pos.y < 30.0 - 5.0,
            "body must have fallen onto the slab, not floated (y = {})",
            rest.pos.y
        );
    }

    /// A body coasting in a circular orbit under `InvSq` gravity must stay
    /// bound and near-circular for many orbits at the 60 Hz tick — the report
    /// ("perfect orbit… then it just ends up escaping") is exactly what secular
    /// energy injection by the integrator would look like.
    #[test]
    fn invsq_orbit_stays_bound_for_many_orbits() {
        let mu = 882_000.0f32; // the demo planet
        let r0 = 340.0f32;
        let v0 = (mu / r0).sqrt(); // circular speed ≈ 50.9
        let mut ecs = World::default();
        let e = ecs.spawn();
        ecs.insert(e, Transform::from_translation(DVec3::new(r0 as f64, 0.0, 0.0)));
        ecs.insert(e, RigidBody { gravity: true, ..Default::default() });
        let mut sim = Sim::build(
            &ecs,
            &[],
            GravityField {
                sources: vec![crate::gravity::GravitySource::InvSq {
                    center: Vec3::ZERO,
                    mu,
                    soi: 0.0,     // infinite (root body)
                    body_r: 0.0, // point mass: the orbit never enters a surface
                }],
            },
            DVec3::ZERO,
        );
        sim.set_body_velocity(e.index(), Vec3::new(0.0, 0.0, v0));
        let period = std::f32::consts::TAU * r0 / v0; // ≈ 42 s
        let ticks = (period * 20.0 * 60.0) as usize; // 20 orbits at 60 Hz
        let (mut rmin, mut rmax) = (f64::MAX, 0.0f64);
        for _ in 0..ticks {
            sim.step_tick(1.0 / 60.0, None);
            let r = sim.body_snapshot(e.index()).unwrap().pos.length();
            rmin = rmin.min(r);
            rmax = rmax.max(r);
        }
        assert!(
            rmax < r0 as f64 * 1.10 && rmin > r0 as f64 * 0.90,
            "circular orbit drifted out of [±10%] over 20 orbits: r ∈ [{rmin:.1}, {rmax:.1}] \
             (started {r0}) — the integrator is injecting/removing energy"
        );

        // The ship script's cycle: every tick it reads the velocity and writes
        // it back (+ zero thrust) through set_body_velocity before the step —
        // that loop must be exactly lossless or orbits decay/escape in game
        // while the bare sim stays clean.
        for _ in 0..ticks {
            let v = sim.body_snapshot(e.index()).unwrap().vel;
            sim.set_body_velocity(e.index(), v);
            sim.step_tick(1.0 / 60.0, None);
            let r = sim.body_snapshot(e.index()).unwrap().pos.length();
            rmin = rmin.min(r);
            rmax = rmax.max(r);
        }
        assert!(
            rmax < r0 as f64 * 1.10 && rmin > r0 as f64 * 0.90,
            "the script read→write velocity cycle perturbs the orbit: r ∈ [{rmin:.1}, {rmax:.1}]"
        );
    }

    #[test]
    fn runtime_spawn_gets_a_live_body_and_despawn_removes_it() {
        let (mut ecs, ents) = world_with_bodies(2);
        let mut sim = Sim::build(&ecs, &[], GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)), DVec3::ZERO);
        sim.step_tick(1.0 / 60.0, None);

        // A node spawns mid-play (net.spawn): its body registers live.
        let spawned = ecs.spawn();
        ecs.insert(spawned, Transform::from_translation(DVec3::new(100.0, 5.0, 0.0)));
        ecs.insert(spawned, RigidBody { gravity: true, ..Default::default() });
        assert!(sim.add_body_for(spawned, &ecs), "spawned body must register");
        assert!(!sim.add_body_for(spawned, &ecs), "double-register is a no-op");
        let y0 = sim.body_snapshot(spawned.index()).unwrap().pos.y;
        for _ in 0..30 {
            sim.step_tick(1.0 / 60.0, None);
        }
        let after = sim.body_snapshot(spawned.index()).unwrap();
        assert!(after.pos.y < y0, "the spawned body must FALL (it simulates)");

        // Despawn the first body: the swap-remove must not corrupt the others.
        let survivor_before = sim.body_snapshot(ents[1].index()).unwrap();
        sim.remove_body(ents[0].index());
        assert!(sim.body_snapshot(ents[0].index()).is_none(), "removed body is gone");
        let survivor = sim.body_snapshot(ents[1].index()).unwrap();
        assert_eq!(survivor.pos, survivor_before.pos, "survivor keeps ITS state after the swap");
        assert!(sim.body_snapshot(spawned.index()).is_some(), "the spawned one survives too");
        sim.step_tick(1.0 / 60.0, None); // and stepping after removal is sound
        sim.writeback_interpolated(&mut ecs, 0.5);
    }

    /// A reconcile correction restores the body to the (old) server pose and
    /// replays forward with `step_body_tick`. The render anchor must follow
    /// the replay: if it stays at the restored pose, the next frame renders
    /// the whole replay span backwards — the joiner-side while-moving jitter.
    #[test]
    fn replay_advances_the_render_anchor() {
        let (mut ecs, ents) = world_with_bodies(1);
        let e = ents[0];
        let step = 1.0 / 60.0;
        let mut sim =
            Sim::build(&ecs, &[], GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)), DVec3::ZERO);
        for _ in 0..5 {
            sim.step_tick(step, None);
        }
        // Correction: rewind to a server pose FAR behind, then replay 6 ticks
        // (a realistic rtt span) with a big horizontal velocity.
        let server = BodySnapshot {
            pos: DVec3::new(0.0, 5.0, 0.0),
            vel: Vec3::new(30.0, 0.0, 0.0),
            grounded: false,
            asleep: false,
            sleep_time: 0.0,
            drop_through: 0.0,
            orient: Quat::IDENTITY,
            ang_vel: Vec3::ZERO,
        };
        sim.restore_body(e.index(), &server);
        for _ in 0..6 {
            sim.step_body_tick(e.index(), step);
        }
        let end = sim.body_snapshot(e.index()).unwrap().pos;
        // Render at alpha 0 = the anchor itself. It must sit within one tick
        // of travel behind the final pose, not back at the restored pose
        // (6 ticks × 30 m/s = 3 m behind — the blip this guards against).
        sim.writeback_interpolated(&mut ecs, 0.0);
        let rendered = ecs.get::<Transform>(e).unwrap().translation;
        let lag = (end - rendered).length();
        assert!(
            lag <= 30.0 * step as f64 + 1e-3,
            "render anchor must trail by at most one tick after replay, lagged {lag} m"
        );
        assert!(
            (rendered - server.pos).length() > 1.0,
            "render anchor must have LEFT the restored server pose"
        );
    }

    /// **Stopping a sleeping body does not wake it; moving it does.** A
    /// script that zeroes a body's velocity as it puts it to sleep (a dozing
    /// enemy) must leave it asleep; a real velocity still wakes it.
    #[test]
    fn a_still_velocity_write_leaves_a_sleeping_body_asleep() {
        let (ecs, ents) = world_with_bodies(1);
        let e = ents[0];
        let mut sim =
            Sim::build(&ecs, &[], GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)), DVec3::ZERO);
        let bi = sim.map.iter().find(|l| l.entity == e).map(|l| l.body).expect("body mapped");
        sim.world.bodies[bi].asleep = true;
        sim.set_body_velocity(e.index(), Vec3::ZERO);
        assert!(sim.world.bodies[bi].asleep, "a zero velocity woke a sleeping body");
        sim.set_body_velocity(e.index(), Vec3::new(0.01, 0.0, 0.0));
        assert!(sim.world.bodies[bi].asleep, "a velocity under the sleep threshold woke it");
        sim.set_body_velocity(e.index(), Vec3::new(2.0, 0.0, 0.0));
        assert!(!sim.world.bodies[bi].asleep, "a real velocity must wake it");
        assert_eq!(sim.world.bodies[bi].vel, Vec3::new(2.0, 0.0, 0.0));
    }

    /// the rollback checkpoint (`rollback.rs`'s `SavedTick`)
    /// is built entirely out of `body_snapshot`/`restore_body` — this is the
    /// one place that has to carry sleep state through, or every rollback
    /// node in the game silently loses it on the first correction.
    #[test]
    fn a_bodys_sleep_state_round_trips_through_a_snapshot() {
        let (ecs, ents) = world_with_bodies(1);
        let e = ents[0];
        let mut sim =
            Sim::build(&ecs, &[], GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)), DVec3::ZERO);
        let Some(bi) = sim.map.iter().find(|l| l.entity == e).map(|l| l.body) else {
            panic!("body not mapped");
        };
        sim.world.bodies[bi].asleep = true;
        sim.world.bodies[bi].sleep_time = 0.37;
        let snap = sim.body_snapshot(e.index()).expect("mapped body");
        assert!(snap.asleep, "the snapshot must carry the sleeping flag");
        assert_eq!(snap.sleep_time, 0.37);

        // A fresh sim (a resimulation restoring from a saved tick) starts
        // awake — restoring must actually set the sleep state, not merely
        // agree with it by coincidence.
        let mut fresh =
            Sim::build(&ecs, &[], GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)), DVec3::ZERO);
        let fbi = fresh.map.iter().find(|l| l.entity == e).map(|l| l.body).unwrap();
        assert!(!fresh.world.bodies[fbi].asleep, "fixture: a fresh body starts awake");
        fresh.restore_body(e.index(), &snap);
        assert!(fresh.world.bodies[fbi].asleep, "restore_body must set the sleeping flag");
        assert_eq!(fresh.world.bodies[fbi].sleep_time, 0.37);
    }

    /// The collision matrix end-to-end: a "Ghosts"-layer body falls straight
    /// through a "Walls"-layer box the project excepted, while a Default-layer
    /// body standing on the same box stays put — and a masked ray skips the
    /// box exactly like the solver does.
    #[test]
    fn excepted_layers_pass_through_each_other() {
        let layers = floptle_core::Layers::resolve(
            vec!["Default".into(), "Ghosts".into(), "Walls".into()],
            &[("Ghosts".into(), "Walls".into())],
        );
        let mut ecs = World::default();
        let mk = |ecs: &mut World, x: f64, layer: Option<&str>| {
            let e = ecs.spawn();
            ecs.insert(e, Transform::from_translation(DVec3::new(x, 5.0, 0.0)));
            ecs.insert(e, RigidBody { gravity: true, ..Default::default() });
            if let Some(l) = layer {
                ecs.insert(e, floptle_core::Layer(l.to_string()));
            }
            e
        };
        let ghost = mk(&mut ecs, 0.0, Some("Ghosts"));
        let walker = mk(&mut ecs, 1.0, None);
        let mut sim = Sim::build_layered(
            &ecs,
            &[],
            GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)),
            DVec3::ZERO,
            layers,
        );
        let wall_layer = sim.layers().index_of("Walls").unwrap();
        sim.add_static_box(DVec3::new(0.0, 2.0, 0.0), Vec3::new(50.0, 0.5, 50.0), Quat::IDENTITY, StaticTag { layer: wall_layer, eid: 999, sensor: false });
        for _ in 0..180 {
            sim.step_tick(1.0 / 60.0, None);
        }
        let g = sim.body_snapshot(ghost.index()).unwrap();
        let w = sim.body_snapshot(walker.index()).unwrap();
        assert!(g.pos.y < 0.0, "the Ghosts body must fall THROUGH the Walls box, y = {}", g.pos.y);
        assert!((w.pos.y - 3.0).abs() < 0.1, "the Default body rests ON it, y = {}", w.pos.y);
        // Masked raycast: exclude the Walls bit and the ray passes through too.
        let down = Vec3::new(0.0, -1.0, 0.0);
        let from = Vec3::new(1.0, 5.0, 0.0);
        let all = crate::raycast_colliders(&sim.world.colliders, from, down, 20.0, !0);
        assert!(all.is_some(), "unmasked ray hits the box");
        let masked = crate::raycast_colliders(
            &sim.world.colliders,
            from,
            down,
            20.0,
            !(1u32 << wall_layer),
        );
        assert!(masked.is_none(), "masking out Walls makes the ray pass through");
    }

    /// Body modes end-to-end: a static rigidbody becomes a baked collider
    /// (no body at all — a dynamic ball rests on it), and a kinematic body
    /// never falls, follows its transform, and carries a dynamic body resting
    /// on it (the moving-platform contract).
    #[test]
    fn static_and_kinematic_modes_work() {
        use floptle_core::BodyMode;
        let mut ecs = World::default();
        // A static box floor at y = 0 (mode = Static — collider, not a body).
        let floor = ecs.spawn();
        ecs.insert(floor, Transform::from_translation(DVec3::new(0.0, 0.0, 0.0)));
        ecs.insert(
            floor,
            RigidBody {
                kind: BodyKind::Box,
                mode: BodyMode::Static,
                half_extents: [50.0, 0.5, 50.0],
                ..Default::default()
            },
        );
        // A dynamic ball dropped onto it.
        let ball = ecs.spawn();
        ecs.insert(ball, Transform::from_translation(DVec3::new(0.0, 3.0, 0.0)));
        ecs.insert(ball, RigidBody { gravity: true, ..Default::default() });
        // A kinematic platform out at x = 20, with a second ball on top.
        let platform = ecs.spawn();
        ecs.insert(platform, Transform::from_translation(DVec3::new(20.0, 2.0, 0.0)));
        ecs.insert(
            platform,
            RigidBody {
                kind: BodyKind::Box,
                mode: BodyMode::Kinematic,
                half_extents: [2.0, 0.25, 2.0],
                ..Default::default()
            },
        );
        let rider = ecs.spawn();
        ecs.insert(rider, Transform::from_translation(DVec3::new(20.0, 3.5, 0.0)));
        ecs.insert(rider, RigidBody { gravity: true, ..Default::default() });

        let mut sim = Sim::build_layered(
            &ecs,
            &[],
            GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)),
            DVec3::ZERO,
            floptle_core::Layers::default(),
        );
        // Static mode: no body registered (that's the compute saving)…
        assert!(sim.body_snapshot(floor.index()).is_none(), "static mode must not be a body");
        // …but its collider exists and names the node.
        assert!(sim.world.colliders.iter().any(|c| c.eid == Some(floor.index())));

        // Run 2 s: the ball must come to rest on the static box (y ≈ 1.0),
        // the platform must not fall, and the rider must rest on the platform.
        for _ in 0..120 {
            sim.sync_dynamic_params(&ecs);
            sim.step_tick(1.0 / 60.0, None);
            sim.writeback_interpolated(&mut ecs, 1.0);
        }
        let ball_y = sim.body_snapshot(ball.index()).unwrap().pos.y;
        assert!((ball_y - 1.0).abs() < 0.1, "ball rests on the static box, y = {ball_y}");
        let plat_y = ecs.get::<Transform>(platform).unwrap().translation.y;
        assert!((plat_y - 2.0).abs() < 1e-6, "kinematic never falls, y = {plat_y}");
        let rider_y = sim.body_snapshot(rider.index()).unwrap().pos.y;
        assert!((rider_y - 2.75).abs() < 0.1, "rider rests ON the platform, y = {rider_y}");

        // Move the platform up via its transform (script-style): the sim
        // follows, and the rider is carried up with it.
        for _ in 0..120 {
            if let Some(t) = ecs.get_mut::<Transform>(platform) {
                t.translation.y += 2.0 / 120.0; // +2 units over 2 s
            }
            sim.sync_dynamic_params(&ecs);
            sim.step_tick(1.0 / 60.0, None);
            sim.writeback_interpolated(&mut ecs, 1.0);
        }
        let rider_y = sim.body_snapshot(rider.index()).unwrap().pos.y;
        assert!(
            (rider_y - 4.75).abs() < 0.2,
            "the platform must CARRY the rider up (expected ≈ 4.75, got {rider_y})"
        );
        let plat_y = ecs.get::<Transform>(platform).unwrap().translation.y;
        assert!((plat_y - 4.0).abs() < 1e-4, "the transform stayed authoritative, y = {plat_y}");
    }

    /// The touch-event pipeline end-to-end: a body dropped onto a solid box
    /// fires Enter (then Stay) against the box's node; a body passing through
    /// a trigger fires sensor Enter → Exit without ever being blocked; and
    /// two bodies crossing paths fire a body-vs-body Enter.
    #[test]
    fn touch_events_fire_enter_stay_and_exit() {
        let mut ecs = World::default();
        let faller = ecs.spawn();
        ecs.insert(faller, Transform::from_translation(DVec3::new(0.0, 3.0, 0.0)));
        ecs.insert(faller, RigidBody { gravity: true, ..Default::default() });
        let mut sim = Sim::build_layered(
            &ecs,
            &[],
            GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)),
            DVec3::ZERO,
            floptle_core::Layers::default(),
        );
        // A solid floor box (node #100) and a trigger box (node #200) hanging
        // in the fall path at y ≈ 2 — the body must pass through the trigger.
        sim.add_static_box(
            DVec3::new(0.0, 0.0, 0.0),
            Vec3::new(50.0, 0.5, 50.0),
            Quat::IDENTITY,
            StaticTag { layer: 0, eid: 100, sensor: false },
        );
        sim.add_static_box(
            DVec3::new(0.0, 2.0, 0.0),
            Vec3::new(1.0, 0.2, 1.0),
            Quat::IDENTITY,
            StaticTag { layer: 0, eid: 200, sensor: true },
        );
        let feid = faller.index();
        let mut trigger_enter = false;
        let mut trigger_exit = false;
        let mut floor_enter = false;
        let mut floor_stays = 0;
        for _ in 0..120 {
            sim.step_tick(1.0 / 60.0, None);
            for ev in sim.take_touch_events() {
                let pair = (ev.a.min(ev.b), ev.a.max(ev.b));
                if pair == (feid.min(200), feid.max(200)) {
                    assert!(ev.sensor, "the trigger pair must report as a sensor event");
                    match ev.phase {
                        TouchPhase::Enter => trigger_enter = true,
                        TouchPhase::Exit => trigger_exit = true,
                        TouchPhase::Stay => {}
                    }
                }
                if pair == (feid.min(100), feid.max(100)) {
                    assert!(!ev.sensor);
                    match ev.phase {
                        TouchPhase::Enter => floor_enter = true,
                        TouchPhase::Stay => floor_stays += 1,
                        TouchPhase::Exit => {}
                    }
                }
            }
        }
        assert!(trigger_enter, "falling through the trigger must fire onTriggerEnter");
        assert!(trigger_exit, "leaving the trigger must fire onTriggerExit");
        assert!(floor_enter, "landing on the floor must fire onCollisionEnter");
        assert!(floor_stays > 10, "resting on the floor keeps reporting Stay, got {floor_stays}");
        let rest = sim.body_snapshot(feid).unwrap().pos.y;
        assert!(rest < 2.0, "the trigger must NOT have blocked the fall, rested at y = {rest}");

        // Body-vs-body: drop a second body onto the resting one.
        let bomber = ecs.spawn();
        ecs.insert(bomber, Transform::from_translation(DVec3::new(0.0, 4.0, 0.0)));
        ecs.insert(bomber, RigidBody { gravity: true, ..Default::default() });
        assert!(sim.add_body_for(bomber, &ecs));
        let mut body_pair = false;
        for _ in 0..120 {
            sim.step_tick(1.0 / 60.0, None);
            for ev in sim.take_touch_events() {
                let pair = (ev.a.min(ev.b), ev.a.max(ev.b));
                if pair == (feid.min(bomber.index()), feid.max(bomber.index()))
                    && ev.phase == TouchPhase::Enter
                {
                    body_pair = true;
                }
            }
        }
        assert!(body_pair, "two bodies meeting must fire a body-vs-body Enter");
    }

    /// A `Trigger` on a rigidbody node makes the body a sensor: a kinematic
    /// trigger never blocks the player but their overlap fires trigger
    /// events, and a dynamic trigger falls straight through solid geometry
    /// while still firing trigger events against it.
    #[test]
    fn trigger_rigidbodies_are_sensors() {
        let mut ecs = World::default();
        // The player: a plain dynamic body that falls onto the floor.
        let player = ecs.spawn();
        ecs.insert(player, Transform::from_translation(DVec3::new(0.0, 3.0, 0.0)));
        ecs.insert(player, RigidBody { gravity: true, ..Default::default() });
        // A pickup: kinematic rigidbody + Trigger, hanging where the player lands.
        let coin = ecs.spawn();
        ecs.insert(coin, Transform::from_translation(DVec3::new(0.0, 1.0, 0.0)));
        ecs.insert(
            coin,
            RigidBody { mode: floptle_core::BodyMode::Kinematic, ..Default::default() },
        );
        ecs.insert(coin, floptle_core::Trigger);
        // A ghost: dynamic rigidbody + Trigger — must fall through the floor.
        let ghost = ecs.spawn();
        ecs.insert(ghost, Transform::from_translation(DVec3::new(5.0, 3.0, 0.0)));
        ecs.insert(ghost, RigidBody { gravity: true, ..Default::default() });
        ecs.insert(ghost, floptle_core::Trigger);
        let mut sim = Sim::build_layered(
            &ecs,
            &[],
            GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)),
            DVec3::ZERO,
            floptle_core::Layers::default(),
        );
        sim.add_static_box(
            DVec3::new(0.0, 0.0, 0.0),
            Vec3::new(50.0, 0.5, 50.0),
            Quat::IDENTITY,
            StaticTag { layer: 0, eid: 100, sensor: false },
        );
        // Sensor bodies are invisible to script raycasts, like static triggers —
        // only the player's hull remains (coin and ghost are both triggers).
        assert_eq!(sim.body_hulls(&ecs).len(), 1, "trigger bodies must not be raycastable");
        assert!(
            sim.world.kin_hulls.is_empty(),
            "a kinematic TRIGGER must never push dynamic bodies"
        );
        let (mut coin_touch, mut ghost_floor) = (false, false);
        for _ in 0..180 {
            sim.sync_dynamic_params(&ecs);
            sim.step_tick(1.0 / 60.0, None);
            assert!(sim.world.kin_hulls.is_empty());
            for ev in sim.take_touch_events() {
                let pair = (ev.a.min(ev.b), ev.a.max(ev.b));
                let key = |x: u32, y: u32| (x.min(y), x.max(y));
                if pair == key(player.index(), coin.index()) {
                    assert!(ev.sensor, "player-vs-coin must be a TRIGGER event");
                    coin_touch = true;
                }
                if pair == key(ghost.index(), 100) {
                    assert!(ev.sensor, "trigger body vs solid floor must be a TRIGGER event");
                    ghost_floor = true;
                }
            }
        }
        assert!(coin_touch, "overlapping the kinematic trigger must fire the hooks");
        assert!(ghost_floor, "the dynamic trigger must event against the floor it crosses");
        let player_y = sim.body_snapshot(player.index()).unwrap().pos.y;
        assert!(
            (0.9..1.2).contains(&player_y),
            "the coin must not block the player off the floor (rested at y = {player_y})"
        );
        let ghost_y = sim.body_snapshot(ghost.index()).unwrap().pos.y;
        assert!(ghost_y < -5.0, "the dynamic trigger must fall THROUGH the floor, at y = {ghost_y}");
        let coin_y = sim.body_snapshot(coin.index()).unwrap().pos.y;
        assert!((coin_y - 1.0).abs() < 1e-3, "the kinematic trigger stays put, at y = {coin_y}");
    }

    /// The floating-origin rebase must be invisible to rendering: a body
    /// cruising past the threshold renders at exactly `velocity × dt`
    /// increments straight through the rebase tick — never a snap. (The
    /// "world moves around the player" feature: a threshold rebase onto
    /// whole-number origins is exact in f32 — bodies, anchors, and the
    /// interpolation span all shift together, and the ECS stays absolute
    /// f64. This guards that contract.)
    #[test]
    fn origin_rebase_never_snaps_the_rendered_motion() {
        let (mut ecs, ents) = world_with_bodies(1);
        let e = ents[0];
        let step = 1.0 / 60.0;
        // Zero gravity: the body cruises +x at a constant 30 m/s.
        let mut sim = Sim::build(&ecs, &[], GravityField::uniform(Vec3::ZERO), DVec3::ZERO);
        sim.set_origin_threshold(50.0);
        sim.set_body_velocity(e.index(), Vec3::new(30.0, 0.0, 0.0));

        let mut last_x: Option<f64> = None;
        let mut origins = std::collections::HashSet::new();
        // 8 s → 240 m of travel → several rebases at the 50 m threshold.
        for _ in 0..480 {
            let focus = sim.body_snapshot(e.index()).unwrap().pos;
            sim.step_tick(step, Some(focus));
            origins.insert(format!("{:?}", sim.world.origin));
            // Two render samples per tick, like frames landing mid-tick.
            for alpha in [0.25f32, 0.75] {
                sim.writeback_interpolated(&mut ecs, alpha);
                let x = ecs.get::<Transform>(e).unwrap().translation.x;
                if let Some(prev) = last_x {
                    let d = x - prev;
                    assert!(
                        (-1e-3..=30.0 * step as f64 + 1e-3).contains(&d),
                        "rendered motion must be smooth across rebases: stepped {d} m \
                         (one tick of travel is {} m)",
                        30.0 * step as f64
                    );
                }
                last_x = Some(x);
            }
        }
        assert!(origins.len() >= 3, "the rebase must actually have fired: {origins:?}");
    }

    /// **A script turns `align_up` on and off, and the body keeps the angle it
    /// has.** A tilted body with its rotation locked stands up along gravity
    /// while `align_up` is on; turned off, the locks hold where it stands now,
    /// not the tilt it spawned with.
    #[test]
    fn align_up_turned_off_keeps_the_angle_the_body_has() {
        let mut ecs = World::default();
        let tilt = Quat::from_rotation_x(0.6);
        let body = ecs.spawn();
        ecs.insert(body, Transform { rotation: tilt, ..Transform::from_translation(DVec3::new(0.0, 3.0, 0.0)) });
        ecs.insert(
            body,
            RigidBody { gravity: false, align_up: true, lock_rot: [true; 3], ..Default::default() },
        );
        let mut sim = Sim::build_layered(
            &ecs,
            &[],
            GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)),
            DVec3::ZERO,
            floptle_core::Layers::default(),
        );
        let run = |sim: &mut Sim, ecs: &mut World, n: usize| {
            for _ in 0..n {
                sim.sync_dynamic_params(ecs);
                sim.step_tick(1.0 / 60.0, None);
                sim.writeback_interpolated(ecs, 1.0);
            }
        };
        let up = |ecs: &World| (ecs.get::<Transform>(body).unwrap().rotation * Vec3::Y).y;
        run(&mut sim, &mut ecs, 60);
        assert!(up(&ecs) > 0.999, "align_up stands it up: its +Y is {:.3} up", up(&ecs));
        ecs.get_mut::<RigidBody>(body).unwrap().align_up = false;
        run(&mut sim, &mut ecs, 30);
        assert!(up(&ecs) > 0.999, "turned off, it went back toward its spawn tilt: its +Y is {:.3} up", up(&ecs));
    }

    /// **An align-to-gravity body stands up as fast at any frame rate.** The
    /// tilt eases toward the body's up a fraction a writeback; counted per
    /// frame, a 144 fps game stood up 2.4 times faster than a 60 fps one and
    /// a 30 fps one half as fast. Eased by time, a tenth of a second leaves
    /// the same tilt whatever the frames it was drawn over, and at 60 fps the
    /// frame closes the 35% of the gap it always did.
    #[test]
    fn align_up_eases_by_time_not_by_frame() {
        assert!((align_up_ease(1.0 / 60.0) - 0.35).abs() < 1e-5, "60 fps keeps its 0.35 a frame");
        let tilt_after = |fps: u32| -> f32 {
            let mut ecs = World::default();
            let body = ecs.spawn();
            ecs.insert(body, Transform { rotation: Quat::from_rotation_x(0.6), ..Transform::from_translation(DVec3::new(0.0, 3.0, 0.0)) });
            ecs.insert(body, RigidBody { gravity: false, align_up: true, ..Default::default() });
            let mut sim = Sim::build_layered(
                &ecs,
                &[],
                GravityField::uniform(Vec3::new(0.0, -10.0, 0.0)),
                DVec3::ZERO,
                floptle_core::Layers::default(),
            );
            sim.step_tick(1.0 / 60.0, None);
            // A tenth of a second of frames, writeback only: the tilt is the
            // writeback's alone.
            sim.set_writeback_dt(1.0 / fps as f32);
            for _ in 0..(fps / 10) {
                sim.writeback_interpolated(&mut ecs, 1.0);
            }
            (ecs.get::<Transform>(body).unwrap().rotation * Vec3::Y).y.clamp(-1.0, 1.0).acos()
        };
        let (at30, at60, at150) = (tilt_after(30), tilt_after(60), tilt_after(150));
        assert!(at60 > 0.01 && at60 < 0.6, "a tenth of a second leaves some tilt to close: {at60}");
        for (fps, t) in [(30, at30), (150, at150)] {
            assert!(
                (t - at60).abs() < 1e-3,
                "at {fps} fps a tenth of a second left {t:.4} rad of tilt, at 60 fps {at60:.4}: the ease counts frames"
            );
        }
    }
}

#[cfg(test)]
mod parented_bodies {
    use super::*;
    use floptle_core::Parent;

    /// A body under a group node lands where its world position says, not
    /// where that position would put it if it were the node's local one.
    /// Broken (world written into the local translation) the node stands the
    /// group's whole transform away from its own body: on KnightFight, a
    /// PlayerGroup 0.61 up and two units aside made the knight hover exactly
    /// 0.61 over ground the collider had it standing on.
    #[test]
    fn a_parented_body_is_written_back_in_its_parents_frame() {
        let mut ecs = World::default();
        let group = ecs.spawn();
        let group_t = Transform {
            translation: DVec3::new(-1.23, 0.61, 1.57),
            rotation: Quat::from_rotation_y(0.7),
            scale: Vec3::splat(2.0),
        };
        ecs.insert(group, group_t);
        let player = ecs.spawn();
        ecs.insert(player, Parent(group));
        // Authored 4 units above the group, in the group's frame.
        ecs.insert(player, Transform::from_translation(DVec3::new(0.0, 4.0, 0.0)));
        ecs.insert(player, RigidBody { gravity: true, ..Default::default() });
        let start_world = world_transform(&ecs, player).translation;

        let mut sim = Sim::build(&ecs, &[], GravityField::uniform(Vec3::ZERO), DVec3::ZERO);
        // Nothing moves (no gravity): every writeback must leave the node
        // exactly where it was, in world space.
        for _ in 0..5 {
            sim.step_tick(1.0 / 60.0, None);
            sim.writeback_interpolated(&mut ecs, 1.0);
        }
        let after = world_transform(&ecs, player).translation;
        assert!(
            (after - start_world).length() < 1e-4,
            "a still body must not move its node: {start_world:?} -> {after:?}"
        );
        // And a moved body lands at its world position, through the parent.
        sim.set_body_velocity(player.index(), Vec3::new(0.0, -6.0, 0.0));
        sim.step_tick(1.0 / 60.0, None);
        sim.writeback_interpolated(&mut ecs, 1.0);
        let body = sim.body_snapshot(player.index()).unwrap().pos;
        let node = world_transform(&ecs, player).translation;
        assert!(
            (node - body).length() < 1e-4,
            "the node's WORLD position is the body's: node {node:?}, body {body:?}"
        );
    }
}

/// A polygon body's outline in the sim: at the node's world scale, and
/// mirrored with its sprite when the sprite is flipped, so the body is the
/// shape the picture shows.
///
/// A flip mirrors the outline across the node's origin when the sprite's
/// pivot is on that axis's middle (the default, and a character's feet), and
/// across the outline's own middle otherwise, since where an off-centre
/// picture lands when flipped depends on its frame size, which only the
/// renderer knows. A body ticked Polygon with no outline yet is the rectangle
/// of its half-extents, so it collides as the box it was before the switch.
pub fn polygon_outline(ecs: &World, e: Entity, rb: &RigidBody) -> floptle_core::outline::Outline {
    let o = if rb.outline.is_empty() {
        floptle_core::outline::Outline::rect(rb.half_extents[0], rb.half_extents[1])
    } else {
        rb.outline
    };
    let o = match ecs.get::<floptle_core::Matter>(e) {
        Some(&floptle_core::Matter::Sprite { flip_x, flip_y, pivot, .. }) if flip_x || flip_y => {
            let pts = o.points();
            let mid = |axis: usize| {
                let lo = pts.iter().map(|q| q[axis]).fold(f32::MAX, f32::min);
                let hi = pts.iter().map(|q| q[axis]).fold(f32::MIN, f32::max);
                if pivot[axis] == 0.5 { 0.0 } else { (lo + hi) * 0.5 }
            };
            o.mirrored(flip_x.then(|| mid(0)), flip_y.then(|| mid(1)))
        }
        _ => o,
    };
    let s = world_transform(ecs, e).scale;
    o.scaled(s.x, s.y)
}

/// The convex hull of node `e`'s [`crate::hull::BodyGeometry`], scaled by the
/// node's world scale, in its own axes about its origin: the shape a Mesh
/// body collides with. `None` when the node carries no geometry.
pub fn mesh_hull(ecs: &World, e: Entity) -> Option<crate::hull::Hull> {
    let g = ecs.get::<crate::hull::BodyGeometry>(e)?;
    let s = world_transform(ecs, e).scale;
    let pts: Vec<Vec3> = g.verts.iter().map(|v| *v * s).collect();
    crate::hull::Hull::from_points(&pts)
}

/// A shape that has corners, so its orientation is part of where it
/// collides. Spheres have none, and a capsule is held along −gravity.
fn has_corners(shape: &BodyShape) -> bool {
    matches!(shape, BodyShape::Box { .. } | BodyShape::Polygon { .. } | BodyShape::Hull(_))
}

/// Whether a body is turned by the solver: asked for, and simulated. A
/// kinematic body's rotation is its node's, and a pushbox-only body is not
/// negotiated with at all.
fn turns(rb: &RigidBody) -> bool {
    rb.rotates && rb.mode != floptle_core::BodyMode::Static && !rb.pushbox_only
}

