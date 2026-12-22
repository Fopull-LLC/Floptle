//! Editor-side particle glue: the `.vfx.ron` effect registry, doc → runtime
//! compilation, live play-mode instances, and per-frame billboard packing.
//!
//! The pure runtime lives in `floptle-vfx`; the serializable assets in
//! `floptle-scene::vfx`. This module connects them to the live editor world —
//! the same layering as [`crate::anim`]. Phase 1 (see the proposal §8): effects
//! play on nodes during Play mode; the timeline editor tab arrives in phase 2.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use floptle_core::math::{DVec3, Mat4, Vec3};
use floptle_core::{Entity, ParticleSystem, World};
use floptle_render::particles::{ParticleBatch, ParticleGlobals};
use floptle_render::{ParticleInstance, RenderCamera, TexId};
use floptle_scene::{
    VfxBlendDoc, VfxCurveDoc, VfxEffectDoc, VfxForceDoc, VfxInterpDoc, VfxLaneTargetDoc,
    VfxFlipModeDoc, VfxFlipbookDoc, VfxOrientDoc, VfxPlaybackDoc, VfxPropDoc, VfxRenderDoc,
    VfxShapeDoc, VfxTrailDoc, VfxValueDoc, VFX_EXT,
};
use floptle_vfx::{
    BillboardOrient, Blend, Clip, CompiledEffect, Curve, EffectInstance, Emit, EmitShape,
    EndBehavior, Extrapolate, FlipMode, Flipbook, Force, Interp, Key, Lane, LaneTarget, Look,
    ParticleEffect, Playback, RenderMode, Space, Track, Trail, Value, ValueOrCurve,
    collect_beams, collect_billboards, collect_trails,
};

use crate::anim::asset_key;

/// The gravity particles feel in phase 1 — the default scene "Down" volume's
/// pull. Per-instance sampling of the real gravity field comes with the GPU
/// backend phase (where the field is a texture fetch anyway).
/// How full a particle budget is kept: under it by a margin, so the bursts
/// that land between one frame's thinning and the next fit without cutting
/// lives short.
const BUDGET_AIM: f32 = 0.9;

pub(crate) const VFX_GRAVITY: Vec3 = Vec3::new(0.0, -10.0, 0.0);

/// The live scene gravity field, handed to `advance` so `GravityMode::Field` effects
/// (debris, dust, embers near a planet) fall toward the ground beneath them instead of
/// world −Y. Sampled at each emitter's world position via the same field the
/// rigidbodies use (radial volumes + celestial µ/r²). `WorldDown` effects ignore it.
pub struct VfxGravity<'a> {
    pub field: &'a floptle_physics::GravityField,
    pub colliders: &'a [floptle_physics::AnchoredCollider],
    /// Sim-frame origin: field source centers are sim-local, so a world
    /// emitter position converts by `world - origin` before sampling.
    pub origin: DVec3,
}

/// One registered effect asset: the editable doc + its compiled runtime form.
pub struct VfxAsset {
    pub doc: VfxEffectDoc,
    pub compiled: Arc<CompiledEffect>,
}

impl VfxAsset {
    fn build(doc: VfxEffectDoc) -> Self {
        let compiled = Arc::new(effect_from_doc(&doc).compile());
        Self { doc, compiled }
    }
}

/// One texture a track wears: which effect, which track, and the path as
/// written in the effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureRef {
    pub effect: String,
    pub track: String,
    pub path: String,
}

/// The Particles tab's live preview: a deterministic instance driven by the
/// tab's playhead, anchored to a scene node carrying the edited effect (or the
/// world origin when none does).
pub struct VfxPreview {
    pub key: String,
    pub inst: EffectInstance,
    pub anchor: Option<Entity>,
    /// The emitter transform the instance was last stepped with: the anchor node's,
    /// or the tab's sweep path from it. The draw and the emitter gizmo both use
    /// this, so the picture agrees with the sim.
    pub emitter: floptle_core::transform::Transform,
}

/// A fire-and-forget one-shot effect spawned from code (`spawnEffect(...)`), not
/// bound to any node: it plays once at a fixed world point and drops itself when done.
pub struct DetachedEffect {
    pub inst: EffectInstance,
    /// The emit point in the world as of the last advance.
    pub pos: DVec3,
    /// The emitter's turn and size in the world: its +Y is the effect's up
    /// (`spawnEffect`'s `normal`).
    pub rot: floptle_core::math::Quat,
    pub scale: f32,
    /// What it rides, if anything: a planet on rails, a ship. Its emit point is
    /// kept in that frame, and its World-track particles move with it.
    pub frame: Option<FrameLink>,
    /// Emitter world velocity at spawn (m/s), passed by `spawnEffect`'s optional
    /// velocity args. Newborns on World tracks with `inherit_velocity > 0` keep a
    /// fraction of it, so a puff off a fast vessel rides its momentum instead of being
    /// stranded in world space. The point also drifts by this each frame so a streaming
    /// effect keeps emitting from where the emitter now is.
    pub vel: Vec3,
}

impl DetachedEffect {
    /// The emitter's world transform as of the last advance.
    pub fn emitter(&self) -> floptle_core::transform::Transform {
        floptle_core::transform::Transform { translation: self.pos, rotation: self.rot, scale: Vec3::splat(self.scale) }
    }
}

/// A detached effect's place on the node it rides.
pub struct FrameLink {
    pub entity: Entity,
    /// The emitter in the frame's own space.
    pub local: floptle_core::transform::Transform,
    /// The frame's world pose at the last advance.
    pub last: floptle_core::transform::Transform,
}

/// How a one-shot is placed: the emitter's world pose, the frame it rides
/// (with the frame's pose at the moment the emitter was placed against it),
/// and its look.
pub struct DetachedSpawn {
    pub emitter: floptle_core::transform::Transform,
    pub vel: Vec3,
    pub frame: Option<(Entity, floptle_core::transform::Transform)>,
    pub intensity: Option<f32>,
    /// How big the space it fills is (see [`EffectInstance::volume`]).
    pub volume: Option<f32>,
    pub tint: Option<[f32; 4]>,
    pub up: Option<Vec3>,
}

/// A world point in node `e`'s effect space: its rotation and scale undone,
/// so a beam aimed at it keeps reaching it as the node moves.
fn effect_local(world: &World, e: Entity, p: [f64; 3]) -> Vec3 {
    let tr = floptle_core::world_transform(world, e);
    let rel = (DVec3::from_array(p) - tr.translation).as_vec3();
    let unrotated = tr.rotation.inverse() * rel;
    let safe = |v: f32| if v.abs() > 1e-6 { v } else { 1.0 };
    Vec3::new(unrotated.x / safe(tr.scale.x), unrotated.y / safe(tr.scale.y), unrotated.z / safe(tr.scale.z))
}

/// How a one-shot effect is turned: its +Y along `up`, and its +Z along
/// `forward` made square to `up`, so a non-round shape (an Edge, a Box, a
/// leaning cone) lies the way it was asked across a lip or a seam.
///
/// No `up` is world +Y. No `forward`, or one along `up` (nothing is left of
/// it once squared), keeps the shortest turn from +Y to `up`: what an effect
/// with only a normal has always done.
pub(crate) fn effect_rotation(up: Option<Vec3>, forward: Option<Vec3>) -> floptle_core::math::Quat {
    use floptle_core::math::{Mat3, Quat};
    let arc = |u: Option<Vec3>| u.map_or(Quat::IDENTITY, |u| Quat::from_rotation_arc(Vec3::Y, u));
    let Some(f) = forward else { return arc(up) };
    let y = up.and_then(|u| u.try_normalize()).unwrap_or(Vec3::Y);
    let square = f - y * f.dot(y);
    // What is left of a forward along `up` once squared is rounding, not a
    // direction.
    if f.length_squared() < 1e-12 || square.length() <= 1e-3 * f.length() {
        return arc(up);
    }
    let z = square.normalize();
    Quat::from_mat3(&Mat3::from_cols(y.cross(z), y, z)).normalize()
}

/// The world's own up where an effect plays, if anything defines one:
/// against the field gravity there.
fn up_against(g: Vec3) -> Option<Vec3> {
    (g.length_squared() > 1e-6).then(|| -g.normalize())
}

/// The nearest celestial body at or above `e`: the world a node on it is on.
fn celestial_ancestor(world: &World, e: Entity) -> Option<Entity> {
    let mut cur = e;
    for _ in 0..64 {
        if world.get::<floptle_core::CelestialBody>(cur).is_some() {
            return Some(cur);
        }
        cur = world.get::<floptle_core::Parent>(cur)?.0;
    }
    None
}

/// The scene's lamps, for lighting particles: the same sixteen the sprites
/// and meshes beside them are lit by this frame.
///
/// A lit particle took the ambient and the key light only, so dust in a
/// lamp-lit scene glowed the same in a dark corner as beside a torch. Each
/// lit particle now sums the point lights reaching it (their colour, range
/// and falloff), and in a flat scene the 2D lights that reach its emitter's
/// sorting layer. No shadows: a particle is a speck, and a march per particle
/// per light is not worth what it shows.
pub(crate) struct ParticleLamps<'a> {
    /// The 3D lights and the 2D ones, as the frame chose them.
    pub(crate) lights: Option<(LampSlots<'a>, LampSlots<'a>)>,
    /// The 2D lighting rank of an emitter node, `None` when it is not on the
    /// 2D path.
    pub(crate) rank_of: &'a dyn Fn(Entity) -> Option<u32>,
    /// The rank a particle with no emitter node (a `spawnEffect` one-shot)
    /// takes in a flat scene: the default sorting layer's.
    pub(crate) default_rank: Option<u32>,
}

/// One side of the frame's lights, as the light uniform holds them: up to
/// sixteen, camera-relative position with range in `w`, colour × intensity,
/// and for 2D the sorting ranks reached and the falloff shape.
#[derive(Clone, Copy)]
pub(crate) struct LampSlots<'a> {
    pub(crate) count: usize,
    pub(crate) pos: &'a [[f32; 4]; 16],
    pub(crate) color: &'a [[f32; 4]; 16],
    pub(crate) mask: &'a [[u32; 4]; 16],
    pub(crate) falloff: &'a [[f32; 4]; 16],
    /// 3D only: each lamp's orientation and cone, as surfaces take them
    /// (`shading::LightSlots::rot`, `cone`).
    pub(crate) rot: &'a [[f32; 4]; 16],
    pub(crate) cone: &'a [[f32; 4]; 16],
}

/// How much of an aimed lamp's light reaches `at` from `lamp`: 1 inside its
/// inner cone, 0 outside its outer one, and the surfaces' ramp between
/// (`spot_atten` in field.wgsl). `cone[0]` at -1 is no cone: all of it.
fn spot_share(lamp: Vec3, rot: [f32; 4], cone: [f32; 4], at: Vec3) -> f32 {
    if cone[0] < -0.999 {
        return 1.0;
    }
    let aim = floptle_core::math::Quat::from_xyzw(rot[0], rot[1], rot[2], rot[3]).normalize() * Vec3::NEG_Z;
    let c = aim.dot((at - lamp).normalize_or_zero());
    let t = ((c - cone[0]) / (cone[1] - cone[0]).max(1e-4)).clamp(0.0, 1.0);
    t * t
}

impl ParticleLamps<'_> {
    /// No lamps: lit particles keep the ambient and key light alone.
    #[cfg(test)]
    pub(crate) fn none() -> ParticleLamps<'static> {
        ParticleLamps { lights: None, rank_of: &|_| None, default_rank: None }
    }

    /// Add each lamp's light to every lit particle in `out`, into params.yzw.
    ///
    /// `params.y` arrives holding the particle's lamp response less one (a
    /// lane left at zero is a response of one) and leaves holding light:
    /// it is taken first, lamps or not, so no response is ever drawn as one.
    fn light(&self, out: &mut [ParticleInstance], rank: Option<u32>) {
        let responses: Vec<f32> = out.iter_mut().map(|p| 1.0 + std::mem::take(&mut p.params[1])).collect();
        let Some((d3, d2)) = self.lights else { return };
        for (p, response) in out.iter_mut().zip(responses).filter(|(p, _)| p.light[3] > 0.0) {
            let at = Vec3::new(p.pos_rot[0], p.pos_rot[1], p.pos_rot[2]);
            let mut sum = Vec3::ZERO;
            for i in 0..d3.count.min(16) {
                let range = d3.pos[i][3].max(1e-4);
                let lamp = Vec3::new(d3.pos[i][0], d3.pos[i][1], d3.pos[i][2]);
                let x = (1.0 - (lamp - at).length() / range).clamp(0.0, 1.0);
                // An aimed lamp lights what its cone reaches, as on a surface:
                // without the cone a bike's headlight lit every puff of its
                // dust within range at full strength, beside and behind it too.
                let cone = spot_share(lamp, d3.rot[i], d3.cone[i], at);
                sum += Vec3::new(d3.color[i][0], d3.color[i][1], d3.color[i][2]) * (x * x * cone);
            }
            if let Some(r) = rank {
                for i in 0..d2.count.min(16) {
                    let word = (r >> 5) as usize;
                    if word >= 4 || d2.mask[i][word] & (1 << (r & 31)) == 0 {
                        continue;
                    }
                    let c = Vec3::new(d2.color[i][0], d2.color[i][1], d2.color[i][2]);
                    if d2.pos[i][3] < 0.0 {
                        sum += c; // a sun: everything it reaches, at full strength
                        continue;
                    }
                    // The 2D ramp: full out to the inner radius, to zero at the range.
                    let range = d2.pos[i][3].max(1e-4);
                    let inner = d2.falloff[i][0].clamp(0.0, range * 0.999);
                    let d = Vec3::new(d2.pos[i][0] - at.x, d2.pos[i][1] - at.y, 0.0).length();
                    let x = ((range - d) / (range - inner)).clamp(0.0, 1.0);
                    let e = d2.falloff[i][1].max(0.01);
                    sum += c * if e == 2.0 { x * x } else { x.powf(e) };
                }
            }
            let sum = sum * response;
            p.params[1] += sum.x;
            p.params[2] += sum.y;
            p.params[3] += sum.z;
        }
    }
}


/// Everything particles the editor owns. One field on `Editor`.
///
/// `Default` is written out rather than derived: `max_detached` deriving to 0
/// would silently refuse every one-shot in the engine, and a ceiling whose
/// default is "none allowed" is a worse bug than the missing ceiling was.
pub struct VfxSystem {
    /// `*.vfx.ron` effect assets: (key, doc + compiled), sorted by key.
    pub effects: Vec<(String, VfxAsset)>,
    /// Live play-mode instances per emitter entity, with the asset key each was
    /// spawned from (an asset swap mid-play rebuilds the instance).
    pub instances: HashMap<Entity, (String, EffectInstance)>,
    /// Fire-and-forget one-shots from `spawnEffect(...)` — ticked + reaped each frame.
    ///
    /// A deque rather than a `Vec` so reaching [`Self::max_detached`] can drop the
    /// Oldest in O(1). A `Vec::remove(0)` would memmove the whole pool on every
    /// over-budget spawn, which is precisely the frame that could least afford it.
    pub detached: std::collections::VecDeque<DetachedEffect>,
    /// The ceiling on live one-shots.
    ///
    /// `spawnEffect` had none, so the live particle count was `spawn rate ×
    /// lifetime × particles per effect` — entirely the caller's to decide, with
    /// no way to ask what it currently costs. The reported case is the shape
    /// that makes this dangerous rather than merely unbounded: a per-frame spawn
    /// budget fires 60·N/s on one machine and 144·N/s on another, so the same
    /// game costs 2.4× more on a better monitor and the engine absorbs it
    /// silently until the frame time moves.
    ///
    /// 256 because the reported workload sat at ~265 and that was already a
    /// visible problem. Public, so a game that genuinely wants more says so.
    pub max_detached: usize,
    /// The most live particles every effect together may hold
    /// (`particles.setMax`); `None` for no budget. See [`Self::advance`].
    pub max_particles: Option<usize>,
    /// Particles the budget took back last frame, before their time. Small
    /// once births are thinned to fit; the thinning is what keeps effects
    /// living their whole lives rather than being cut short.
    pub budget_retired: usize,
    /// The share of their births every effect is allowed under the budget,
    /// carried from frame to frame: it shrinks while the scene holds more
    /// than [`BUDGET_AIM`] of the budget and grows back while it holds less,
    /// so births settle at what keeps the budget full and lives whole.
    budget_thin: f32,
    /// One-shots refused this frame because the pool was full. Reported through
    /// `perf.counts().effectsDropped` — a cap that silently eats the look is the
    /// failure shape this engine keeps paying for.
    detached_dropped: usize,
    /// Monotonic spawn counter — the detached seed ordinal, so repeats at a fixed
    /// point don't march in lockstep (the live pool length would collide as it reaps).
    detached_seq: u32,
    /// The game's wind (`weather.*`) and the time it blows at, refreshed each
    /// Play frame: what a track's `Wind` force carries its particles on.
    pub wind: (floptle_core::weather::WindField, f64),
    /// The Particles tab's edit-mode preview (drawn only outside Play).
    pub preview: Option<VfxPreview>,
    /// Each node instance's frame and the frame's pose at its last advance,
    /// so its World-track particles ride the world it is on.
    node_frames: HashMap<Entity, (Entity, floptle_core::transform::Transform)>,
    /// Each node instance's emit point at its last advance: how fast the node
    /// moves over the world it rides, which its World tracks' newborns inherit.
    node_last: HashMap<Entity, DVec3>,
    /// Each node's `setTint`, given to every instance it plays.
    node_tints: HashMap<Entity, [f32; 4]>,
    /// Each node's `setVolume`, given to every instance it plays.
    node_volumes: HashMap<Entity, f32>,
    /// The level's shape as particles resting on it last saw it — see
    /// [`Self::note_level`].
    level: LevelWatch,
}

/// One collider as a resting particle cares about it: which node it is, and
/// its shape's own bound. The bound is the shape's, not where it stands, so a
/// planet on rails re-anchoring its terrain every tick changes nothing here.
#[derive(Clone, Copy, PartialEq)]
struct LevelSig {
    eid: Option<u32>,
    bound: Option<([u32; 3], u32)>,
    /// Where it stands in the world, for waking what rests near it.
    at: Option<(floptle_core::math::DVec3, f64)>,
}

/// What changed in the level since the last frame, as resting particles
/// need to hear it.
#[derive(Debug, PartialEq)]
pub enum LevelChange {
    Nothing,
    /// Something without a bound changed (a terrain field was edited), or the
    /// level was replaced: every resting particle asks again.
    Everywhere,
    /// Colliders arrived, left or were rebuilt here: `(world centre, radius)`.
    Near(Vec<(floptle_core::math::DVec3, f64)>),
}

impl LevelChange {
    /// Wake what rests where the level changed.
    pub fn wake(&self, inst: &mut floptle_vfx::EffectInstance) {
        match self {
            LevelChange::Nothing => {}
            LevelChange::Everywhere => inst.wake_resting(),
            // A particle rests on a surface, which is within a skin of the
            // changed bound; a metre of slack covers the skin and the f32
            // rounding of a bound far from the origin. (A terrain chunk's
            // bound already carries a voxel of its own.)
            LevelChange::Near(regions) => {
                for (c, r) in regions {
                    inst.wake_resting_near(*c, r + 1.0);
                }
            }
        }
    }
}

/// The level as particles last saw it, so a frame can say where it changed.
///
/// A level revision woke every resting particle in the scene whenever
/// anything anywhere changed. A game whose world never holds still — a
/// statue rebuilt as it turns, a node with a collider streamed in a kilometre
/// away — woke them every tick, and landed debris cost a ray a particle a
/// frame forever. Now the change is placed, and only what rests near it wakes.
#[derive(Default)]
pub struct LevelWatch {
    sigs: Vec<LevelSig>,
    edits: Option<u64>,
}

impl LevelWatch {
    /// Compare the level with last frame's.
    pub fn changes(&mut self, world: &floptle_physics::PhysicsWorld) -> LevelChange {
        let bits = |v: floptle_core::math::Vec3| [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()];
        let now: Vec<LevelSig> = world
            .colliders
            .iter()
            .map(|c| LevelSig {
                eid: c.eid,
                bound: c.shape.bounds().map(|(centre, r)| (bits(centre), r.to_bits())),
                at: c.bounds().map(|(centre, r)| (world.origin + centre.as_dvec3(), r as f64)),
            })
            .collect();
        let Some(since) = self.edits.replace(world.level_edits) else {
            self.sigs = now;
            return LevelChange::Nothing;
        };
        let prev = std::mem::replace(&mut self.sigs, now);
        // In-place edits first: a terrain re-mesh says which chunks it was, so
        // only what rests on those wakes. An edit that names no place, or one
        // the log no longer holds, could be anywhere.
        let mut near = Vec::new();
        if world.level_edits != since {
            let log = &world.level_edit_log;
            if log.front().is_none_or(|(seq, _)| *seq > since + 1) {
                return LevelChange::Everywhere;
            }
            for (_, region) in log.iter().filter(|(seq, _)| *seq > since) {
                match region {
                    Some(r) => near.push(*r),
                    None => return LevelChange::Everywhere,
                }
            }
        }
        let same = |a: &LevelSig, b: &LevelSig| a.eid == b.eid && a.bound == b.bound;
        if prev.len() == self.sigs.len() && prev.iter().zip(&self.sigs).all(|(a, b)| same(a, b)) {
            return if near.is_empty() { LevelChange::Nothing } else { LevelChange::Near(near) };
        }
        // What is in one list and not the other, either way, counted so two
        // colliders of one node are two.
        type Key = (Option<u32>, Option<([u32; 3], u32)>);
        let mut count: HashMap<Key, i32> = HashMap::new();
        for s in &prev {
            *count.entry((s.eid, s.bound)).or_default() += 1;
        }
        for s in &self.sigs {
            *count.entry((s.eid, s.bound)).or_default() -= 1;
        }
        // Positive: in last frame's list and gone now. Negative: new.
        for (s, side) in prev.iter().map(|s| (s, 1)).chain(self.sigs.iter().map(|s| (s, -1))) {
            let n = count.get_mut(&(s.eid, s.bound)).expect("counted");
            if *n * side <= 0 {
                continue;
            }
            *n -= side;
            match s.at {
                Some(region) => near.push(region),
                None => return LevelChange::Everywhere,
            }
        }
        if near.is_empty() { LevelChange::Nothing } else { LevelChange::Near(near) }
    }
}

impl Default for VfxSystem {
    fn default() -> Self {
        Self {
            effects: Vec::new(),
            instances: HashMap::new(),
            detached: std::collections::VecDeque::new(),
            max_detached: 256,
            max_particles: None,
            budget_retired: 0,
            budget_thin: 1.0,
            detached_dropped: 0,
            detached_seq: 0,
            wind: Default::default(),
            preview: None,
            node_frames: HashMap::new(),
            node_last: HashMap::new(),
            node_tints: HashMap::new(),
            node_volumes: HashMap::new(),
            level: LevelWatch::default(),
        }
    }
}

/// The effect's name as shown in the editor: the file stem of its key.
pub(crate) fn effect_stem(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

impl VfxSystem {
    /// Tell the particles what shape the level is in this frame. Where it
    /// changed, the particles resting there wake and ask it again: the ground
    /// under a pile of debris may have been dug out or streamed away. Resting
    /// particles anywhere else stay as they are.
    pub fn note_level(&mut self, world: Option<&floptle_physics::PhysicsWorld>) {
        let change = match world {
            Some(w) => self.level.changes(w),
            None => {
                self.level = LevelWatch::default();
                LevelChange::Nothing
            }
        };
        for (_, inst) in self.instances.values_mut() {
            change.wake(inst);
        }
        for d in &mut self.detached {
            change.wake(&mut d.inst);
        }
    }

    /// Re-scan `assets/` for particle effects (compiling curves to LUTs).
    pub fn rescan(&mut self, project_root: &Path) {
        self.effects.clear();
        let root = project_root.to_path_buf();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = floptle_vfs::read_dir(&dir) else { continue };
            for entry in rd {
                let p = entry.path();
                if entry.is_dir() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if !name.starts_with('.') && name != "target" {
                        stack.push(p);
                    }
                    continue;
                }
                let Some(fname) = p.file_name().and_then(|s| s.to_str()) else { continue };
                if fname.ends_with(VFX_EXT)
                    && let Ok(mut doc) = floptle_scene::load_vfx_effect(&p)
                {
                    let key = asset_key(&p, &root, VFX_EXT);
                    // An effect is named by its file, so renaming the file
                    // renames the effect everywhere it is shown.
                    doc.name = effect_stem(&key).to_string();
                    self.effects.push((key, VfxAsset::build(doc)));
                }
            }
        }
        self.effects.sort_by(|a, b| a.0.cmp(&b.0));
    }

    /// The registry key `key` resolves to: exact, else a unique file-stem match
    /// (the anim-registry discipline: moving a file degrades gracefully).
    fn resolve_key(&self, key: &str) -> Option<usize> {
        if let Some(i) = self.effects.iter().position(|(k, _)| k == key) {
            return Some(i);
        }
        let stem = key.rsplit('/').next()?;
        let mut hits = self
            .effects
            .iter()
            .enumerate()
            .filter(|(_, (k, _))| k.rsplit('/').next() == Some(stem));
        let first = hits.next()?;
        if hits.next().is_some() {
            return None; // ambiguous — require the full key
        }
        Some(first.0)
    }

    /// Look up a compiled effect by key (with stem fallback).
    pub fn effect(&self, key: &str) -> Option<Arc<CompiledEffect>> {
        self.resolve_key(key).map(|i| Arc::clone(&self.effects[i].1.compiled))
    }

    /// Look up an editable doc by key (with stem fallback).
    pub fn doc(&self, key: &str) -> Option<&VfxEffectDoc> {
        self.resolve_key(key).map(|i| &self.effects[i].1.doc)
    }

    /// Save a doc back to disk + refresh the registry entry in place, and
    /// re-spawn any live play-mode instances of it so edits land immediately.
    pub fn save(&mut self, project_root: &Path, key: &str, doc: &VfxEffectDoc) {
        let path = project_root.join(format!("{key}{VFX_EXT}"));
        let doc = &VfxEffectDoc { name: effect_stem(key).to_string(), ..doc.clone() };
        if let Err(e) = floptle_scene::save_vfx_effect(doc, &path) {
            floptle_say::say_err!("  save effect {key} failed: {e}");
            return;
        }
        match self.effects.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = VfxAsset::build(doc.clone()),
            None => {
                self.effects.push((key.to_string(), VfxAsset::build(doc.clone())));
                self.effects.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        let respawn: Vec<Entity> = self
            .instances
            .iter()
            .filter(|(_, (k, _))| k == key)
            .map(|(e, _)| *e)
            .collect();
        for e in respawn {
            self.spawn(e, key);
        }
    }

    /// Drop the instances on nodes that are leaving (`scene.unload`); every
    /// other effect keeps playing.
    pub fn forget_entities(&mut self, gone: &std::collections::HashSet<Entity>) {
        self.instances.retain(|e, _| !gone.contains(e));
    }

    /// Drop every live instance + detached one-shot (Play start/stop, scene load).
    pub fn clear_instances(&mut self) {
        self.instances.clear();
        self.detached.clear();
        self.node_tints.clear();
        self.node_volumes.clear();
    }

    /// Fire a one-shot effect (`spawnEffect`): it plays once and is reaped when
    /// it finishes, no node needed. The emitter can be turned and sized, ride
    /// a frame, and carry an intensity and a tint.
    pub fn spawn_detached_with(&mut self, key: &str, spawn: DetachedSpawn) {
        let DetachedSpawn { emitter, vel, frame, intensity, volume, tint, up } = spawn;
        let pos = emitter.translation;
        if let Some(fx) = self.effect(key) {
            // Fire-and-forget contract: coerce to a self-destructing one-shot even if
            // the asset was authored Looping/Persist, so is_done() reaps it in advance()
            // — otherwise a looping detached instance never drains and the pool grows
            // for the whole play session.
            let fx = if fx.playback == Playback::OneShot && fx.end == EndBehavior::Destroy {
                fx
            } else {
                let mut once = (*fx).clone();
                once.playback = Playback::OneShot;
                once.end = EndBehavior::Destroy;
                Arc::new(once)
            };
            // Seed from a monotonic counter (not the reaping pool length) + a full-64-bit
            // fold of the position, so whole-number coords still vary the seed.
            let bits = |b: f64| -> u32 {
                let u = b.to_bits();
                (u >> 32) as u32 ^ u as u32
            };
            self.detached_seq = self.detached_seq.wrapping_add(1);
            let seed = self.detached_seq.wrapping_add(
                bits(pos.x) ^ bits(pos.y).rotate_left(11) ^ bits(pos.z).rotate_left(22),
            );
            // The ceiling. Drop the oldest rather than refuse
            // the newest: the effect just asked for is the one the player is
            // looking at — the impact they caused, the shot they fired — and the
            // one at the front of the queue is already most of the way through
            // fading out. Refusing the new one would make a busy fight look
            // frozen while stale puffs finished.
            while self.detached.len() >= self.max_detached.max(1) {
                self.detached.pop_front();
                self.detached_dropped = self.detached_dropped.saturating_add(1);
            }
            let mut inst = EffectInstance::new(fx, seed);
            if let Some(i) = intensity {
                inst.set_intensity(i);
            }
            if let Some(v) = volume {
                inst.set_volume(v);
            }
            if let Some(t) = tint {
                inst.tint = t;
            }
            inst.up = up.unwrap_or(emitter.rotation * Vec3::Y);
            let frame = frame.map(|(entity, at)| FrameLink { entity, local: at.inv_mul(&emitter), last: at });
            self.detached.push_back(DetachedEffect {
                inst,
                pos,
                rot: emitter.rotation,
                scale: emitter.scale.x,
                frame,
                vel,
            });
        }
    }

    /// Live one-shot effects, and how many have been dropped at the ceiling
    /// since the counter was last taken.
    pub fn detached_counts(&mut self) -> (usize, usize) {
        (self.detached.len(), std::mem::take(&mut self.detached_dropped))
    }

    /// Spawn instances for every `play_on_start` particle system in the scene.
    pub fn start_play(&mut self, world: &World) {
        self.clear_instances();
        let systems: Vec<(Entity, ParticleSystem)> =
            world.query::<ParticleSystem>().map(|(e, p)| (e, p.clone())).collect();
        for (e, ps) in systems {
            if ps.play_on_start {
                self.spawn(e, &ps.asset);
            }
        }
    }

    /// Spawn instances for the `play_on_start` particle systems among `ents`
    /// (an additive layer's nodes), leaving every effect already playing as
    /// it is: a level streamed in under a campfire does not start the fire
    /// again or put out the sparks in the air.
    pub fn start_entities(&mut self, world: &World, ents: &[Entity]) {
        for &e in ents {
            if let Some(ps) = world.get::<ParticleSystem>(e).filter(|ps| ps.play_on_start) {
                let asset = ps.asset.clone();
                self.spawn(e, &asset);
            }
        }
    }

    /// Spawn (or replace) the instance on `entity` from the effect at `key`.
    /// Seeded by the entity index so two campfires don't march in lockstep.
    pub fn spawn(&mut self, entity: Entity, key: &str) {
        if let Some(fx) = self.effect(key) {
            let mut inst = EffectInstance::new(fx, entity.index().wrapping_add(1));
            // A fresh start has no motion to inherit yet: it may have moved
            // anywhere since its last instance.
            self.node_last.remove(&entity);
            if let Some(t) = self.node_tints.get(&entity) {
                inst.tint = *t;
            }
            if let Some(v) = self.node_volumes.get(&entity) {
                inst.set_volume(*v);
            }
            self.instances.insert(entity, (key.to_string(), inst));
        }
    }

    /// Advance every live instance one play frame. Instances whose node lost its
    /// component or swapped its asset are dropped (a swap re-spawns below — the
    /// physics live-sync discipline). Finished one-shots stay as inert entries so
    /// the re-spawn scan can't resurrect them into a loop.
    ///
    /// `frame_at` names the moving world (a celestial on rails) a point is in,
    /// if any: a node's World-track particles and a one-shot with no frame of
    /// its own ride it.
    pub fn advance(
        &mut self,
        world: &World,
        dt: f32,
        grav: Option<VfxGravity<'_>>,
        frame_at: &dyn Fn(DVec3) -> Option<Entity>,
        level: Option<floptle_vfx::LevelHit<'_>>,
    ) {
        // The gravity vector an effect feels at a world point, honoring its gravity mode.
        let grav_at = |world_pos: DVec3, mode: floptle_vfx::GravityMode| -> Vec3 {
            match (mode, &grav) {
                (floptle_vfx::GravityMode::Field, Some(g)) => {
                    g.field.accel_at((world_pos - g.origin).as_vec3(), g.colliders)
                }
                _ => VFX_GRAVITY,
            }
        };
        self.instances.retain(|e, (key, _)| {
            world.get::<ParticleSystem>(*e).is_some_and(|ps| ps.asset == *key)
        });
        self.node_frames.retain(|e, _| self.instances.contains_key(e));
        self.node_last.retain(|e, _| self.instances.contains_key(e));
        // Under a particle budget every effect is born at the share of its
        // rate the budget leaves, alike: the same share for the dust, the
        // rain and the sparks, so none of them is the one that goes out.
        let thin = match self.max_particles {
            Some(max) => {
                let live = self.live_particles().max(1) as f32;
                let aim = max as f32 * BUDGET_AIM;
                self.budget_thin = (self.budget_thin * (aim / live).clamp(0.5, 1.05)).clamp(0.001, 1.0);
                self.budget_thin
            }
            None => {
                self.budget_thin = 1.0;
                1.0
            }
        };
        for (_, inst) in self.instances.values_mut() {
            inst.thin = thin;
        }
        for d in &mut self.detached {
            d.inst.thin = thin;
        }
        for (e, (_, inst)) in self.instances.iter_mut() {
            // Feed the emitter's world transform so World-space tracks anchor correctly.
            let emitter = floptle_core::world_transform(world, *e);
            let g = grav_at(emitter.translation, inst.gravity_mode());
            // The world it is on: a celestial it hangs under, or the one whose
            // sphere of influence it is in. Its World-track particles ride it.
            let frame = celestial_ancestor(world, *e).or_else(|| frame_at(emitter.translation));
            // Where last frame's emit point is now, if it had stayed put on the
            // world it rides: what the node moved beyond that is its own
            // motion, the velocity its newborns inherit. A node that has just
            // started, or crossed from one world to another, has none yet.
            let last = self.node_last.insert(*e, emitter.translation);
            let mut held = None;
            match frame {
                Some(f) => {
                    let now = floptle_core::world_transform(world, f);
                    if let Some((was, from)) = self.node_frames.get(e)
                        && *was == f
                    {
                        inst.carry(from, &now);
                        held = last.map(|p| {
                            let turn = (now.rotation * from.rotation.inverse()).normalize();
                            now.translation + turn.as_dquat() * (p - from.translation)
                        });
                    }
                    inst.frame = Some(now);
                    self.node_frames.insert(*e, (f, now));
                }
                None => {
                    held = if self.node_frames.remove(e).is_some() { None } else { last };
                    inst.frame = None;
                }
            }
            let vel = match held {
                Some(p) if dt > 0.0 => ((emitter.translation - p) / dt as f64).as_vec3(),
                _ => Vec3::ZERO,
            };
            inst.up = match inst.gravity_mode() {
                floptle_vfx::GravityMode::Field => up_against(g),
                _ => None,
            }
            .unwrap_or(emitter.rotation * Vec3::Y);
            inst.wind = wind_at(&self.wind, emitter.translation);
            inst.advance_moving_in_level(dt, g, emitter, vel, level);
        }
        // Spawn for play-on-start systems without an instance: an asset swapped
        // mid-play, or a component attached mid-play.
        let missing: Vec<(Entity, String)> = world
            .query::<ParticleSystem>()
            .filter(|(e, ps)| ps.play_on_start && !self.instances.contains_key(e))
            .map(|(e, ps)| (e, ps.asset.clone()))
            .collect();
        for (e, key) in missing {
            self.spawn(e, &key);
        }
        // Detached one-shots: tick at their (drifting) world point with inherited
        // emitter velocity, then reap the finished.
        for d in &mut self.detached {
            // Riding a frame: the emitter is where its place on the frame is now,
            // and the World-track particles move with the frame. A frame that
            // has gone leaves the effect where it was.
            if let Some(link) = &d.frame
                && !world.is_alive(link.entity)
            {
                d.frame = None;
            }
            // The emit point moves on with the inherited motion before the
            // step, so a still-emitting effect keeps pace with the vessel it
            // was fired from. In a frame the velocity is relative to it, so the
            // point moves in the frame.
            let step = d.vel * dt;
            let emitter = match &mut d.frame {
                Some(link) => {
                    let now = floptle_core::world_transform(world, link.entity);
                    d.inst.carry(&link.last, &now);
                    link.last = now;
                    link.local.translation += (now.rotation.inverse() * step).as_dvec3();
                    now.mul_transform(&link.local)
                }
                None => {
                    d.inst.frame = None;
                    d.pos += step.as_dvec3();
                    floptle_core::transform::Transform {
                        translation: d.pos,
                        rotation: d.rot,
                        scale: Vec3::splat(d.scale),
                    }
                }
            };
            d.pos = emitter.translation;
            d.rot = emitter.rotation;
            d.scale = emitter.scale.x;
            // The Local tracks' particles live on the emit point. Its motion is
            // theirs from birth, as their own, so drag and wind slow it; the
            // ones already born stay where they are as the point moves on.
            let s = emitter.scale.max(Vec3::splat(1e-4));
            let local = |v: Vec3| (emitter.rotation.inverse() * v) / s;
            d.inst.drift = local(d.vel);
            d.inst.drift_emitter(local(step));
            let g = grav_at(d.pos, d.inst.gravity_mode());
            d.inst.wind = wind_at(&self.wind, emitter.translation);
            d.inst.advance_moving_in_level(dt, g, emitter, d.vel, level);
        }
        self.detached.retain(|d| !d.inst.is_done());
        self.hold_to_budget();
    }

    /// What the scene holds over the particle budget, given back by every
    /// effect in proportion to what it has, the particles nearest the end of
    /// their lives first: thinning births brings the count down over a few
    /// frames, and this keeps it under the budget on the frame a burst lands.
    fn hold_to_budget(&mut self) {
        self.budget_retired = 0;
        let Some(max) = self.max_particles else { return };
        let live = self.live_particles();
        if live <= max {
            return;
        }
        let over = live - max;
        let mut left = over;
        let share = |alive: usize| (over * alive).div_ceil(live);
        for (_, inst) in self.instances.values_mut() {
            let k = share(inst.alive()).min(left);
            left -= inst.retire_oldest(k);
        }
        for d in &mut self.detached {
            let k = share(d.inst.alive()).min(left);
            left -= d.inst.retire_oldest(k);
        }
        self.budget_retired = over - left;
    }

    /// The per-node particle state scripts read via `node:particles()`: one entry per
    /// ParticleSystem node — `playing`/`alive` from its live instance (if any) plus the
    /// effect asset key. Fed to the script host before each Play-mode script frame.
    /// Live particles across every effect, attached and detached.
    ///
    /// One number for the frame readout. Per-effect counts are already reachable
    /// as `node:particles():alive()`; this is the one a game checks against a
    /// budget without knowing which effect went wrong.
    pub fn live_particles(&self) -> usize {
        self.instances.values().map(|(_, i)| i.alive()).sum::<usize>()
            + self.detached.iter().map(|d| d.inst.alive()).sum::<usize>()
    }

    pub fn script_info(&self, world: &World) -> HashMap<u32, floptle_script::VfxInfo> {
        let mut out = HashMap::new();
        for (e, ps) in world.query::<ParticleSystem>() {
            let inst = self.instances.get(&e);
            out.insert(
                e.index(),
                floptle_script::VfxInfo {
                    playing: inst.is_some(),
                    alive: inst.map(|(_, i)| i.alive() as u32).unwrap_or(0),
                    asset: ps.asset.clone(),
                },
            );
        }
        out
    }

    /// Apply the particle commands scripts queued this frame (`node:particles():play()`
    /// / `:stop()` / `:restart()`) to the live instances, before they advance — so a
    /// script that starts an effect this frame sees it emit this frame.
    pub fn apply_script_commands(&mut self, world: &World, cmds: Vec<(u32, floptle_script::VfxCmd)>) {
        for (eid, cmd) in cmds {
            // Resolve the entity (with generation) + its effect asset from the index.
            let Some((e, key)) = world
                .entity_with::<ParticleSystem>(eid)
                .and_then(|e| world.get::<ParticleSystem>(e).map(|ps| (e, ps.asset.clone())))
            else {
                continue;
            };
            match cmd {
                // Play only if idle; Restart always re-spawns a fresh instance at t=0.
                floptle_script::VfxCmd::Play => {
                    if !self.instances.contains_key(&e) {
                        self.spawn(e, &key);
                    }
                }
                floptle_script::VfxCmd::Restart => self.spawn(e, &key),
                floptle_script::VfxCmd::Stop => {
                    self.instances.remove(&e);
                }
                floptle_script::VfxCmd::Intensity(i) => {
                    if let Some((_, inst)) = self.instances.get_mut(&e) {
                        inst.set_intensity(i);
                    }
                }
                floptle_script::VfxCmd::Tint(t) => {
                    self.node_tints.insert(e, t);
                    if let Some((_, inst)) = self.instances.get_mut(&e) {
                        inst.tint = t;
                    }
                }
                // Aim every Beam track at a world point: convert to effect-local
                // (undo the emitter's rotation/scale) so the beam keeps tracking the
                // target as the node moves — the sim/draw side only knows local.
                floptle_script::VfxCmd::SetBeamEnd(p) => {
                    if let Some((_, inst)) = self.instances.get_mut(&e) {
                        inst.set_beam_end(effect_local(world, e, p));
                    }
                }
                floptle_script::VfxCmd::SetBeamControl(p) => {
                    if let Some((_, inst)) = self.instances.get_mut(&e) {
                        inst.set_beam_control(p.map(|p| effect_local(world, e, p)));
                    }
                }
                floptle_script::VfxCmd::Volume(v) => {
                    self.node_volumes.insert(e, v);
                    if let Some((_, inst)) = self.instances.get_mut(&e) {
                        inst.set_volume(v);
                    }
                }
            }
        }
    }

    /// Pack this frame's billboards — every live play instance plus (when
    /// `include_preview`, i.e. outside Play) the Particles tab's preview —
    /// resolving track texture paths through the editor's registered-texture map.
    #[allow(clippy::too_many_arguments)] // the frame's inputs and its two outputs, each used once
    pub fn collect(
        &self,
        world: &World,
        cam: &RenderCamera,
        textures: &HashMap<String, TexId>,
        include_preview: bool,
        nudge: &HashMap<Entity, floptle_core::math::DVec3>,
        lamps: &ParticleLamps,
        out_instances: &mut Vec<ParticleInstance>,
        out_batches: &mut Vec<ParticleBatch>,
        out_grids: &mut Vec<[u32; 2]>,
    ) {
        let fwd = cam.rotation * Vec3::NEG_Z;
        let cam_right = cam.rotation * Vec3::X;
        let cam_up = cam.rotation * Vec3::Y;
        // `local_xf` maps the effect's emitter space to camera-relative space (a node's
        // render matrix, a detached one-shot's world point, or the origin for a preview).
        let mut pack = |inst: &EffectInstance, local_xf: Mat4, shift: Mat4, rank: Option<u32>| {
            // World-space tracks live at the instance's world anchor (camera-relative).
            let world_xf = shift * Mat4::from_translation((inst.anchor() - cam.world_position).as_vec3());
            let local_xf = shift * local_xf;
            let mut draws = Vec::new();
            let first = out_instances.len();
            collect_billboards(
                inst, local_xf, world_xf, fwd, cam_right, cam_up, out_instances, &mut draws,
            );
            // Trails + beams fold into the same instance/batch stream — the render
            // pass draws ribbons as ordinary oriented quads, no extra pipeline.
            collect_trails(inst, local_xf, world_xf, cam_right, out_instances, &mut draws);
            collect_beams(inst, local_xf, world_xf, cam_right, out_instances, &mut draws);
            lamps.light(&mut out_instances[first..], rank.or(lamps.default_rank));
            for d in draws {
                out_grids.push(d.grid);
                out_batches.push(ParticleBatch {
                    texture: d.texture.as_deref().and_then(|p| textures.get(p).copied()),
                    blend: d.blend,
                    range: d.range,
                });
            }
        };
        let node_xf =
            |e: Entity| floptle_core::world_transform(world, e).render_matrix(cam.world_position);
        // An emitter on a sorting layer draws its particles at that layer's
        // depth, the same nudge a sprite there gets, so dust kicked up behind
        // a character stays behind it. Nothing moves the simulation.
        for (e, (_, inst)) in &self.instances {
            let shift = nudge.get(e).map(|v| Mat4::from_translation(v.as_vec3())).unwrap_or(Mat4::IDENTITY);
            pack(inst, node_xf(*e), shift, (lamps.rank_of)(*e));
        }
        for d in &self.detached {
            pack(&d.inst, d.emitter().render_matrix(cam.world_position), Mat4::IDENTITY, None);
        }
        if include_preview
            && let Some(p) = &self.preview
        {
            pack(&p.inst, p.emitter.render_matrix(cam.world_position), Mat4::IDENTITY, None);
        }
    }

    /// Every texture any registered effect's billboard / beam / trail tracks
    /// wear, with the effect and the track that name it: for the editor's
    /// texture pre-warm, and what a texture that will not load is reported
    /// against. Includes the live preview's tracks so a just-picked (unsaved)
    /// texture resolves next frame.
    pub fn texture_refs(&self) -> Vec<TextureRef> {
        let mut out: Vec<TextureRef> = Vec::new();
        let mut scan = |key: &str, fx: &CompiledEffect| {
            for track in &fx.tracks {
                let mut push = |p: &String| {
                    out.push(TextureRef { effect: key.to_string(), track: track.name.clone(), path: p.clone() });
                };
                match &track.look.render {
                    RenderMode::Billboard { texture: Some(p) } => push(p),
                    RenderMode::Beam { texture: Some(p) } => push(p),
                    _ => {}
                }
                if let Some(Trail { texture: Some(p), .. }) = &track.trail {
                    push(p);
                }
            }
        };
        for (key, asset) in &self.effects {
            scan(key, &asset.compiled);
        }
        if let Some(p) = &self.preview {
            scan(&p.key, &p.inst.effect);
        }
        out.retain(|r| !r.path.is_empty());
        out
    }

    /// Every model path any mesh-render track references — so the editor can
    /// import (GPU-load) them before drawing mesh particles.
    pub fn mesh_paths(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut scan = |fx: &CompiledEffect| {
            for track in &fx.tracks {
                if let RenderMode::Mesh { asset_path } = &track.look.render
                    && !asset_path.is_empty()
                    && !out.contains(asset_path)
                {
                    out.push(asset_path.clone());
                }
            }
        };
        for (_, asset) in &self.effects {
            scan(&asset.compiled);
        }
        if let Some(p) = &self.preview {
            scan(&p.inst.effect);
        }
        out
    }

    /// Collect every live mesh-particle track (play instances + preview) as
    /// camera-relative model matrices + tints; the caller resolves `asset_path`
    /// to GPU mesh(es) and appends them to the raster pass.
    pub fn collect_mesh_draws(
        &self,
        world: &World,
        cam: &RenderCamera,
        include_preview: bool,
    ) -> Vec<floptle_vfx::MeshDraw> {
        let mut out = Vec::new();
        let mut pack = |inst: &EffectInstance, local_xf: Mat4| {
            let world_xf = Mat4::from_translation((inst.anchor() - cam.world_position).as_vec3());
            floptle_vfx::collect_mesh_particles(inst, local_xf, world_xf, &mut out);
        };
        let node_xf =
            |e: Entity| floptle_core::world_transform(world, e).render_matrix(cam.world_position);
        for (e, (_, inst)) in &self.instances {
            pack(inst, node_xf(*e));
        }
        for d in &self.detached {
            pack(&d.inst, d.emitter().render_matrix(cam.world_position));
        }
        if include_preview
            && let Some(p) = &self.preview
        {
            pack(&p.inst, p.emitter.render_matrix(cam.world_position));
        }
        out
    }
}

/// The light lit particles take: the key light (the way to the sun, or the
/// brightest star's camera-relative position), its colour, and the ambient.
#[derive(Clone, Copy, Debug, Default)]
pub struct ParticleLight {
    pub dir: [f32; 4],
    pub color: [f32; 4],
    pub ambient: [f32; 4],
}


/// The particle pass's frame globals for `cam` (billboard basis from its rotation),
/// plus the scene's depth-fog uniforms so distant particles fade into the fog, and
/// the light lit particles take.
pub fn particle_globals(
    cam: &RenderCamera,
    aspect: f32,
    fog_color: [f32; 4],
    fog_params: [f32; 4],
    light: ParticleLight,
) -> ParticleGlobals {
    let (r, u) = (cam.rotation * Vec3::X, cam.rotation * Vec3::Y);
    ParticleGlobals {
        view_proj: cam.view_proj(aspect).to_cols_array_2d(),
        cam_right: [r.x, r.y, r.z, 0.0],
        cam_up: [u.x, u.y, u.z, 0.0],
        fog_color,
        fog_params,
        proj_z: ParticleGlobals::proj_z(&cam.proj_matrix(aspect), cam.projection.is_ortho()),
        light_dir: light.dir,
        light_color: light.color,
        ambient: light.ambient,
    }
}

/// Reserved keys + display labels for the built-in primitive meshes offered in the VFX
/// mesh-render picker, so a mesh track isn't limited to user `.glb` assets. Registered
/// into `mesh_registry` at startup (main.rs `resumed`); they then resolve by key exactly
/// like an imported model, and `ensure_vfx_assets`' disk-import for a `builtin://…` key is
/// a no-op because the key is already present. This slice is the single source of truth
/// for which built-ins exist — both the registration and the picker read it.
pub(crate) const BUILTIN_PARTICLE_MESHES: &[(&str, &str)] = &[
    ("builtin://sphere", "● Sphere"),
    ("builtin://cube", "■ Cube"),
    ("builtin://capsule", "▮ Capsule"),
    ("builtin://pyramid", "▲ Pyramid"),
    ("builtin://cone", "◣ Cone"),
    ("builtin://cylinder", "▯ Cylinder"),
];

/// Geometry for a built-in particle-mesh key (see [`BUILTIN_PARTICLE_MESHES`]). Sized to
/// roughly a unit extent so a particle `size` of 1.0 ≈ one world unit; `None` for any key
/// not in the table.
pub(crate) fn builtin_particle_mesh_data(key: &str) -> Option<floptle_render::MeshData> {
    use floptle_render::{capsule, cone, cube, cylinder, pyramid, uv_sphere};
    Some(match key {
        "builtin://sphere" => uv_sphere(0.5, 24, 36),
        "builtin://cube" => cube(0.5),
        "builtin://capsule" => capsule(0.35, 0.4, 16, 24),
        "builtin://pyramid" => pyramid(0.5, 1.0),
        "builtin://cone" => cone(0.5, 1.0, 32),
        "builtin://cylinder" => cylinder(0.5, 0.5, 32),
        _ => return None,
    })
}

/// The picker label for a built-in mesh key, or `None` for a user asset path.
pub(crate) fn builtin_particle_mesh_label(key: &str) -> Option<&'static str> {
    BUILTIN_PARTICLE_MESHES.iter().find(|(k, _)| *k == key).map(|(_, l)| *l)
}

/// A starter effect for "Add Component › Particle System (new)": a small looping
/// fountain so the node visibly emits the moment Play starts.
pub fn starter_effect_doc(name: &str) -> VfxEffectDoc {
    let tracks = vec![floptle_scene::VfxTrackDoc {
        name: "Fountain".into(),
        enabled: true,
        render: VfxRenderDoc::Billboard { texture: None },
        blend: VfxBlendDoc::Additive,
        orient: VfxOrientDoc::FaceCamera,
        aspect: 1.0,
        stretch: 1.0,
        speed_stretch: 0.0,
        flipbook: None,
        trail: None,
        segments: 12,
        beam_end: [0.0, 5.0, 0.0],
        beam_control: None,
        wave_amplitude: 0.0,
        wave_frequency: 2.0,
        scroll: 0.0,
        jitter: 0.0,
        jitter_rate: 0.0,
        jitter_seed: 0,
        lit: false,
        translucency: 0.0,
        lamp_response: 1.0,
        soft: floptle_scene::vfx::DEFAULT_SOFT,
        cast_shadows: false,
        distortion: 0.015,
        space: floptle_scene::VfxSpaceDoc::Local,
        // A continuous stream over the whole 1 s loop; each particle lives the clip's
        // length (1 s), so it loops seamlessly. Deprecated track-level fields stay at
        // their defaults (not serialized).
        clips: vec![floptle_scene::VfxClipDoc {
            start: 0.0,
            end: 1.0,
            lifetime_jitter: 0.4,
            emit: Some(floptle_scene::VfxEmitDoc::Rate { rate: 40.0 }),
        }],
        automation: Vec::new(),
        shape: VfxShapeDoc::Cone { angle: 25.0, radius: 0.1 },
        max_alive: None,
        bursts: Vec::new(),
        rate: 10.0,
        particle_lifetime: 1.0,
        lifetime_jitter: 0.0,
        velocity: VfxPropDoc::Const(VfxValueDoc::Vec3([0.0, 3.0, 0.0])),
        squash: VfxPropDoc::Const(VfxValueDoc::F32(1.0)),
        size: VfxPropDoc::Curve(VfxCurveDoc {
            keys: vec![
                key_doc(0.0, VfxValueDoc::F32(0.12)),
                key_doc(1.0, VfxValueDoc::F32(0.0)),
            ],
            extrapolate: Default::default(),
        }),
        rotation: VfxPropDoc::Const(VfxValueDoc::Vec3([0.0, 0.0, 0.0])),
        angular_velocity: VfxPropDoc::Const(VfxValueDoc::Vec3([0.0, 0.0, 0.0])),
        color: VfxPropDoc::Curve(VfxCurveDoc {
            keys: vec![
                key_doc(0.0, VfxValueDoc::Rgba([1.0, 0.9, 0.5, 1.0])),
                key_doc(1.0, VfxValueDoc::Rgba([0.9, 0.3, 0.1, 0.0])),
            ],
            extrapolate: Default::default(),
        }),
        gravity: 0.6,
        drag: 0.0,
        inherit_velocity: 0.0,
        forces: Vec::new(),
        collide: None,
    }];
    VfxEffectDoc {
        name: name.into(),
        // Loop length matches the clip so the continuous fountain wraps seamlessly.
        lifetime: 1.0,
        playback: VfxPlaybackDoc::Looping,
        end: Default::default(),
        tracks,
        seed: 1,
        gravity_mode: Default::default(),
        lifetime_scale_mode: Default::default(),
    }
}

fn key_doc(t: f32, v: VfxValueDoc) -> floptle_scene::VfxKeyDoc {
    floptle_scene::VfxKeyDoc { t, v, interp: VfxInterpDoc::Linear, in_tan: 0.0, out_tan: 0.0 }
}

// ---- doc → runtime conversion ------------------------------------------------

fn value_from_doc(v: &VfxValueDoc) -> Value {
    match v {
        VfxValueDoc::F32(x) => Value::F32(*x),
        VfxValueDoc::Vec3(x) => Value::Vec3(Vec3::from_array(*x)),
        VfxValueDoc::Rgba(x) => Value::Rgba(*x),
    }
}

pub(crate) fn curve_from_doc(c: &VfxCurveDoc) -> Curve {
    Curve {
        keys: c
            .keys
            .iter()
            .map(|k| Key {
                t: k.t,
                v: value_from_doc(&k.v),
                interp: match k.interp {
                    VfxInterpDoc::Constant => Interp::Constant,
                    VfxInterpDoc::Linear => Interp::Linear,
                    VfxInterpDoc::Bezier => Interp::Bezier,
                },
                in_tan: k.in_tan,
                out_tan: k.out_tan,
            })
            .collect(),
        extrapolate: match c.extrapolate {
            floptle_scene::VfxExtrapolateDoc::Clamp => Extrapolate::Clamp,
            floptle_scene::VfxExtrapolateDoc::Repeat => Extrapolate::Repeat,
        },
    }
}

/// A clip's emission mode from its doc form; `fallback_rate` covers an unmigrated legacy
/// clip (`emit == None`) — normally `migrate_clips` has already filled it on load.
fn emit_from_doc(e: Option<floptle_scene::VfxEmitDoc>, fallback_rate: f32) -> Emit {
    match e {
        Some(floptle_scene::VfxEmitDoc::Rate { rate }) => Emit::Rate { rate },
        Some(floptle_scene::VfxEmitDoc::Burst { count, count_jitter, pulses, interval, interval_jitter }) => {
            Emit::Burst { count, count_jitter, pulses, interval, interval_jitter }
        }
        None => Emit::Rate { rate: fallback_rate },
    }
}

/// Build the runtime clips for a track. Also folds any legacy `bursts` still on the doc
/// into single-pulse burst clips (defensive — `migrate_clips` normally does this on load).
fn clips_from_doc(t: &floptle_scene::VfxTrackDoc) -> Vec<Clip> {
    let mut clips: Vec<Clip> = t
        .clips
        .iter()
        .map(|c| Clip {
            start: c.start,
            end: c.end,
            lifetime_jitter: c.lifetime_jitter,
            emit: emit_from_doc(c.emit, t.rate),
        })
        .collect();
    for b in &t.bursts {
        clips.push(Clip {
            start: b.t,
            end: b.t + t.particle_lifetime.max(1e-3),
            lifetime_jitter: t.lifetime_jitter,
            emit: Emit::Burst { count: b.count, count_jitter: 0.0, pulses: 1, interval: 0.0, interval_jitter: 0.0 },
        });
    }
    clips
}

fn prop_from_doc(p: &VfxPropDoc) -> ValueOrCurve {
    match p {
        VfxPropDoc::Const(v) => ValueOrCurve::Const(value_from_doc(v)),
        VfxPropDoc::Range(a, b) => ValueOrCurve::Range(value_from_doc(a), value_from_doc(b)),
        VfxPropDoc::Curve(c) => ValueOrCurve::Curve(curve_from_doc(c)),
        VfxPropDoc::CurveRange(a, b) => ValueOrCurve::CurveRange(curve_from_doc(a), curve_from_doc(b)),
    }
}

/// Build the authoring-model effect from its RON doc (compile separately).
pub fn effect_from_doc(doc: &VfxEffectDoc) -> ParticleEffect {
    ParticleEffect {
        name: doc.name.clone(),
        lifetime: doc.lifetime,
        playback: match doc.playback {
            VfxPlaybackDoc::Looping => Playback::Looping,
            VfxPlaybackDoc::OneShot => Playback::OneShot,
        },
        end: match doc.end {
            floptle_scene::VfxEndDoc::Destroy => EndBehavior::Destroy,
            floptle_scene::VfxEndDoc::Persist => EndBehavior::Persist,
        },
        seed: doc.seed,
        tracks: doc
            .tracks
            .iter()
            .map(|t| Track {
                name: t.name.clone(),
                enabled: t.enabled,
                look: Look {
                    render: match &t.render {
                        VfxRenderDoc::Billboard { texture } => {
                            RenderMode::Billboard { texture: texture.clone() }
                        }
                        VfxRenderDoc::Mesh { asset_path } => {
                            RenderMode::Mesh { asset_path: asset_path.clone() }
                        }
                        VfxRenderDoc::Beam { texture } => {
                            RenderMode::Beam { texture: texture.clone() }
                        }
                    },
                    blend: match t.blend {
                        VfxBlendDoc::Alpha => Blend::Alpha,
                        VfxBlendDoc::Additive => Blend::Additive,
                        VfxBlendDoc::Premultiplied => Blend::Premultiplied,
                        VfxBlendDoc::Screen => Blend::Screen,
                        VfxBlendDoc::Multiply => Blend::Multiply,
                        VfxBlendDoc::Distortion => Blend::Distortion,
                    },
                    orient: match t.orient {
                        VfxOrientDoc::FaceCamera => BillboardOrient::FaceCamera,
                        VfxOrientDoc::Velocity => BillboardOrient::Velocity,
                        VfxOrientDoc::Vertical => BillboardOrient::Vertical,
                        VfxOrientDoc::Horizontal => BillboardOrient::Horizontal,
                        VfxOrientDoc::WorldFixed => BillboardOrient::WorldFixed,
                    },
                    aspect: t.aspect,
                    stretch: t.stretch,
                    speed_stretch: t.speed_stretch,
                    flipbook: t.flipbook.as_ref().map(flipbook_from_doc),
                    lit: t.lit,
                    translucency: t.translucency.clamp(0.0, 1.0),
                    lamp_response: t.lamp_response.clamp(0.0, 4.0),
                    soft: t.soft,
                    cast_shadows: t.cast_shadows,
                    distortion: t.distortion,
                },
                space: match t.space {
                    floptle_scene::VfxSpaceDoc::Local => Space::Local,
                    floptle_scene::VfxSpaceDoc::World => Space::World,
                },
                clips: clips_from_doc(t),
                automation: t
                    .automation
                    .iter()
                    .map(|l| Lane {
                        target: match l.target {
                            VfxLaneTargetDoc::Rate => LaneTarget::Rate,
                            VfxLaneTargetDoc::Count => LaneTarget::Count,
                            VfxLaneTargetDoc::Speed => LaneTarget::Speed,
                            VfxLaneTargetDoc::Size => LaneTarget::Size,
                            VfxLaneTargetDoc::Tint => LaneTarget::Tint,
                            VfxLaneTargetDoc::ShapeScale => LaneTarget::ShapeScale,
                            VfxLaneTargetDoc::Aspect => LaneTarget::Aspect,
                        },
                        curve: curve_from_doc(&l.curve),
                    })
                    .collect(),
                shape: match t.shape {
                    VfxShapeDoc::Point => EmitShape::Point,
                    VfxShapeDoc::Cone { angle, radius } => EmitShape::Cone { angle, radius },
                    VfxShapeDoc::Sphere { radius, shell } => EmitShape::Sphere { radius, shell },
                    VfxShapeDoc::Edge { length } => EmitShape::Edge { length },
                    VfxShapeDoc::Ring { radius } => EmitShape::Ring { radius },
                    VfxShapeDoc::Box { size } => EmitShape::Box { size: Vec3::from_array(size) },
                },
                max_alive: t.max_alive,
                velocity: prop_from_doc(&t.velocity),
                size: prop_from_doc(&t.size),
                squash: prop_from_doc(&t.squash),
                rotation: prop_from_doc(&t.rotation),
                angular_velocity: prop_from_doc(&t.angular_velocity),
                color: prop_from_doc(&t.color),
                gravity: t.gravity,
                drag: t.drag,
                inherit_velocity: t.inherit_velocity,
                forces: t.forces.iter().map(force_from_doc).collect(),
                trail: t.trail.as_ref().map(trail_from_doc),
                collide: t.collide.map(|c| floptle_vfx::Collide {
                    bounce: c.bounce,
                    friction: c.friction,
                    die: c.die,
                }),
                segments: t.segments,
                beam_end: Vec3::from_array(t.beam_end),
                beam_control: t.beam_control.map(Vec3::from_array),
                wave_amplitude: t.wave_amplitude,
                wave_frequency: t.wave_frequency,
                scroll: t.scroll,
                jitter: t.jitter,
                jitter_rate: t.jitter_rate,
                jitter_seed: t.jitter_seed,
            })
            .collect(),
        gravity_mode: match doc.gravity_mode {
            floptle_scene::VfxGravityDoc::WorldDown => floptle_vfx::GravityMode::WorldDown,
            floptle_scene::VfxGravityDoc::Field => floptle_vfx::GravityMode::Field,
        },
    }
}

fn trail_from_doc(t: &VfxTrailDoc) -> Trail {
    Trail {
        time: t.time,
        width: t.width,
        fade: t.fade,
        texture: t.texture.clone(),
        min_distance: t.min_distance,
        emitter_path: t.emitter_path,
    }
}

fn flipbook_from_doc(f: &VfxFlipbookDoc) -> Flipbook {
    Flipbook {
        cols: f.cols,
        rows: f.rows,
        mode: match f.mode {
            VfxFlipModeDoc::OverLife => FlipMode::OverLife,
            VfxFlipModeDoc::LoopFps => FlipMode::LoopFps,
        },
        fps: f.fps,
        blend: f.blend,
    }
}

/// The wind at an effect's emitter: one sample per effect per frame, since an
/// effect is small beside the eddies and cells a wind is made of.
fn wind_at(wind: &(floptle_core::weather::WindField, f64), p: DVec3) -> Vec3 {
    if wind.0.is_empty() { Vec3::ZERO } else { wind.0.at(p, wind.1) }
}

fn force_from_doc(f: &VfxForceDoc) -> Force {
    match *f {
        VfxForceDoc::Directional { dir, strength } => {
            Force::Directional { dir: Vec3::from_array(dir), strength }
        }
        VfxForceDoc::Point { center, strength } => {
            Force::Point { center: Vec3::from_array(center), strength }
        }
        VfxForceDoc::Vortex { center, axis, strength } => Force::Vortex {
            center: Vec3::from_array(center),
            axis: Vec3::from_array(axis),
            strength,
        },
        VfxForceDoc::Turbulence { frequency, strength } => Force::Turbulence { frequency, strength },
        VfxForceDoc::Wind { coupling } => Force::Wind { coupling },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_effect_round_trips_and_emits() {
        let dir = std::env::temp_dir().join(format!("floptle-vfx-starter-{}", std::process::id()));
        let path = dir.join("Starter.vfx.ron");
        let doc = starter_effect_doc("Starter");
        floptle_scene::save_vfx_effect(&doc, &path).unwrap();
        let back = floptle_scene::load_vfx_effect(&path).unwrap();
        assert_eq!(doc, back, "starter effect must RON round-trip exactly");

        let fx = Arc::new(effect_from_doc(&back).compile());
        let mut inst = EffectInstance::new(fx, 1);
        inst.simulate_to(0.5, VFX_GRAVITY);
        assert!(inst.alive() > 5, "starter fountain must emit (got {})", inst.alive());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeline_authored_lane_shapes_the_rate_over_seconds() {
        // The DAW timeline authors automation keys in seconds spanning [0, dur]; the
        // bake normalizes that onto the LUT (domain = lifetime). A Rate lane 1→3 over
        // a 2 s effect must therefore read 2× at the mid-timeline. Guards that whole
        // second-domain path from the editor doc through compile.
        use floptle_scene::{
            VfxCurveDoc, VfxExtrapolateDoc, VfxInterpDoc, VfxKeyDoc, VfxLaneDoc, VfxLaneTargetDoc,
            VfxValueDoc,
        };
        let mut doc = starter_effect_doc("Ramp");
        doc.lifetime = 2.0;
        let key = |t, v| VfxKeyDoc {
            t,
            v: VfxValueDoc::F32(v),
            interp: VfxInterpDoc::Linear,
            in_tan: 0.0,
            out_tan: 0.0,
        };
        doc.tracks[0].automation.push(VfxLaneDoc {
            target: VfxLaneTargetDoc::Rate,
            curve: VfxCurveDoc {
                keys: vec![key(0.0, 1.0), key(2.0, 3.0)],
                extrapolate: VfxExtrapolateDoc::Clamp,
            },
        });
        let fx = effect_from_doc(&doc).compile();
        let m = fx.tracks[0].lane_rate.sample(0.5);
        assert!((m - 2.0).abs() < 0.05, "rate ×{m} at mid-timeline; expected ≈2");
    }

    /// **A particle budget holds every effect under it, and puts none out.**
    /// Three dense dust plumes and a thin spark stream, about 1,900 live
    /// particles with no budget; with `particles.setMax(500)` the scene
    /// never holds more than 500 once a burst of births has settled, and the
    /// spark stream, an effect a tenth the size, still has particles. Births
    /// are thinned to fit rather than lives cut short.
    #[test]
    fn a_particle_budget_holds_every_effect_under_it_and_puts_none_out() {
        let dir = std::env::temp_dir().join(format!("floptle-vfx-budget-{}", std::process::id()));
        let mut dust = starter_effect_doc("Dust");
        dust.tracks[0].clips[0].emit = Some(floptle_scene::VfxEmitDoc::Rate { rate: 600.0 });
        let mut spark = starter_effect_doc("Spark");
        spark.tracks[0].clips[0].emit = Some(floptle_scene::VfxEmitDoc::Rate { rate: 60.0 });
        floptle_scene::save_vfx_effect(&dust, &dir.join("vfx").join("Dust.vfx.ron")).unwrap();
        floptle_scene::save_vfx_effect(&spark, &dir.join("vfx").join("Spark.vfx.ron")).unwrap();
        let mut world = World::default();
        let mut node = |asset: &str| {
            let e = world.spawn();
            world.insert(e, floptle_core::Transform::IDENTITY);
            world.insert(e, ParticleSystem { asset: asset.into(), play_on_start: true });
            e
        };
        let plumes: Vec<Entity> = (0..3).map(|_| node("vfx/Dust")).collect();
        let sparks = node("vfx/Spark");
        let run = |max: Option<usize>| -> (usize, usize, VfxSystem) {
            let mut sys = VfxSystem::default();
            sys.rescan(&dir);
            sys.max_particles = max;
            let (mut most_after_settling, mut retired) = (0, 0);
            for f in 0..180 {
                sys.advance(&world, 1.0 / 60.0, None, &|_| None, None);
                if f >= 60 {
                    most_after_settling = most_after_settling.max(sys.live_particles());
                    retired += sys.budget_retired;
                }
            }
            (retired, most_after_settling, sys)
        };
        let (_, free, _) = run(None);
        assert!(free > 1500, "the fixture: {free} particles with no budget");
        let (retired, most, sys) = run(Some(500));
        // Births thinned to fit, so the budget cuts few lives short: under a
        // particle a frame on average, where trimming alone cut twenty.
        assert!(retired < 120, "the budget cut {retired} particles short over two seconds: births are not thinned");
        assert!(most <= 500, "the scene held {most} particles under a budget of 500");
        assert!(most > 350, "the budget left the scene at {most} of 500: it thinned far past what it had to");
        for e in plumes.iter().chain([&sparks]) {
            let alive = sys.instances.get(e).map_or(0, |(_, i)| i.alive());
            assert!(alive > 0, "an effect went out under the budget");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescan_registers_effects_with_stem_fallback() {
        let dir = std::env::temp_dir().join(format!("floptle-vfx-rescan-{}", std::process::id()));
        floptle_scene::save_vfx_effect(
            &starter_effect_doc("Spark"),
            &dir.join("vfx").join("Spark.vfx.ron"),
        )
        .unwrap();
        let mut sys = VfxSystem::default();
        sys.rescan(&dir);
        assert_eq!(sys.effects.len(), 1);
        assert!(sys.effect("vfx/Spark").is_some(), "exact key");
        assert!(sys.effect("Spark").is_some(), "stem fallback (moved-file grace)");
        assert!(sys.effect("vfx/Nope").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Localizes the "texture never applies" bug: proves the editor-side resolve
    // path (preview → texture_refs → collect → batch.texture) is correct, so any
    // remaining failure is registration/GPU, not this logic.
    #[test]
    fn preview_texture_resolves_through_registry() {
        const P: &str = "assets/textures/Grass.png";
        let mut doc = starter_effect_doc("T");
        if let VfxRenderDoc::Billboard { texture } = &mut doc.tracks[0].render {
            *texture = Some(P.into());
        }
        let fx = Arc::new(effect_from_doc(&doc).compile());
        let mut inst = EffectInstance::new(fx, 1);
        inst.simulate_to(0.5, VFX_GRAVITY);
        assert!(inst.alive() > 0, "must emit");

        let sys = VfxSystem {
            preview: Some(VfxPreview {
                key: "T".into(),
                inst,
                anchor: None,
                emitter: floptle_core::transform::Transform::IDENTITY,
            }),
            ..Default::default()
        };
        let paths: Vec<String> = sys.texture_refs().into_iter().map(|r| r.path).collect();
        assert_eq!(paths, vec![P.to_string()], "prewarm sees the preview texture");

        let mut registry = HashMap::new();
        registry.insert(P.to_string(), TexId(7));
        let cam = RenderCamera::new(
            floptle_core::math::DVec3::ZERO,
            floptle_core::math::Quat::IDENTITY,
            floptle_render::Projection::Perspective { fov_y: 1.0, near: 0.1, far: 100.0 },
        );
        let world = World::new();
        let (mut instances, mut batches) = (Vec::new(), Vec::new());
        sys.collect(&world, &cam, &registry, true, &HashMap::new(), &ParticleLamps::none(), &mut instances, &mut batches, &mut Vec::new());
        assert!(!batches.is_empty(), "preview must produce a batch");
        assert_eq!(batches[0].texture, Some(TexId(7)), "path must resolve to the registered id");
    }

    /// An emitter on a 2D sorting layer draws its particles at that layer's
    /// depth: the nudge a sprite on the layer gets moves every particle the
    /// same, and an emitter with none is drawn exactly where it was.
    #[test]
    fn particles_take_their_emitters_sorting_depth() {
        let doc = starter_effect_doc("T");
        let fx = Arc::new(effect_from_doc(&doc).compile());
        let mut inst = EffectInstance::new(fx, 1);
        inst.simulate_to(0.5, VFX_GRAVITY);
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform::IDENTITY);
        let mut sys = VfxSystem::default();
        sys.instances.insert(e, ("T".into(), inst));
        let cam = RenderCamera::new(
            floptle_core::math::DVec3::new(0.0, 0.0, 10.0),
            floptle_core::math::Quat::IDENTITY,
            floptle_render::Projection::Perspective { fov_y: 1.0, near: 0.1, far: 100.0 },
        );
        let run = |nudge: &HashMap<Entity, floptle_core::math::DVec3>| {
            let (mut i, mut b) = (Vec::new(), Vec::new());
            sys.collect(&world, &cam, &HashMap::new(), false, nudge, &ParticleLamps::none(), &mut i, &mut b, &mut Vec::new());
            i
        };
        let plain = run(&HashMap::new());
        assert!(!plain.is_empty(), "the effect must emit");
        let nudged = run(&HashMap::from([(e, floptle_core::math::DVec3::new(0.0, 0.0, 0.25))]));
        for (a, b) in plain.iter().zip(&nudged) {
            assert!((b.pos_rot[2] - a.pos_rot[2] - 0.25).abs() < 1e-4, "{:?} vs {:?}", a.pos_rot, b.pos_rot);
            assert_eq!((a.pos_rot[0], a.pos_rot[1]), (b.pos_rot[0], b.pos_rot[1]));
        }
    }

    // Regression guard for the solar demo's ship VFX: the real Flame + Explosion
    // effects must resolve out of the project registry and actually emit. If this
    // ever fails, the plume/explosion "disappeared" bug is in load/registration —
    // if it passes (as it does), a runtime absence is scene/script/anchor, not data.
    #[test]
    fn solar_demo_ship_effects_resolve_and_emit() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../solar");
        if !root.join("vfx").join("Flame.vfx.ron").exists() {
            return; // demo project not present in this checkout — skip
        }
        let mut sys = VfxSystem::default();
        sys.rescan(&root);
        for (key, tag) in [("vfx/Flame", "throttle plume"), ("Explosion", "crash burst")] {
            let fx = sys.effect(key).unwrap_or_else(|| panic!("{tag}: '{key}' must resolve"));
            let mut inst = EffectInstance::new(fx, 1);
            inst.simulate_to(0.4, VFX_GRAVITY);
            assert!(inst.alive() > 0, "{tag}: '{key}' resolved but emitted nothing");
        }
    }
}

// ---------------------------------------------------------------------------
// What an effect costs
// ---------------------------------------------------------------------------

/// How many particles an effect has alive over its own lifetime, and where it
/// ran out of pool.
///
/// Every surface in the Particles tab showed what you authored and none showed
/// what it does — which is the whole of "it's hard to tell how my change is
/// going to affect it". The one quantity that varies over time is how many
/// particles exist, and the timeline's axis is already time, so plotting it is
/// the answer the tab was built for and never used.
///
/// The sim is deterministic given `(effect.seed, instance_seed, step sizes)`, so
/// this profile is what the game will get and not an estimate. It is measured on
/// its own instance rather than the live preview, which is scrubbable and can be
/// mid-re-simulation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VfxProfile {
    /// Total particles alive at each sample, from `t = 0` across `span`.
    pub alive: Vec<u32>,
    /// The same, per track.
    pub per_track: Vec<Vec<u32>>,
    /// The seconds the samples cover.
    pub span: f32,
    /// The most alive at any one moment, in total and per track.
    pub peak: u32,
    pub peak_per_track: Vec<u32>,
    /// Pool size per track — what `peak_per_track` is measured against.
    pub capacity: Vec<u32>,
    /// Births each track could not have because its pool was full. Non-zero
    /// means the effect on screen is not the effect that was authored.
    pub dropped: Vec<u32>,
}

impl VfxProfile {
    /// Whether any track was asked for more than it can hold.
    pub fn over_capacity(&self) -> bool {
        self.dropped.iter().any(|&d| d > 0)
    }

    /// Alive at a normalized position through the span, for drawing.
    pub fn at(&self, u: f32) -> u32 {
        if self.alive.is_empty() {
            return 0;
        }
        let i = ((u.clamp(0.0, 1.0) * (self.alive.len() - 1) as f32).round() as usize)
            .min(self.alive.len() - 1);
        self.alive[i]
    }
}

/// How many samples a profile takes across the span. Enough to draw a strip a
/// few hundred pixels wide without aliasing a burst into nothing, and few enough
/// that re-profiling on every edit is not felt.
const PROFILE_SAMPLES: usize = 240;

/// Simulate `effect` from zero over its lifetime (plus the tail a one-shot's
/// last particles need) and record what it costs.
pub fn profile_effect(effect: &ParticleEffect) -> VfxProfile {
    let compiled = std::sync::Arc::new(effect.compile());
    let n_tracks = compiled.tracks.len();
    let capacity: Vec<u32> = compiled.tracks.iter().map(|t| t.capacity).collect();
    // A one-shot keeps drawing after it stops emitting: its last particles live
    // out the longest clip. Profiling only to `lifetime` would report a peak
    // that is real and a tail that is missing.
    let tail = compiled
        .tracks
        .iter()
        .flat_map(|t| t.clips.iter().map(|c| c.lifetime()))
        .fold(0.0f32, f32::max);
    let span = (effect.lifetime + tail).max(0.05);
    let mut inst = floptle_vfx::EffectInstance::new(compiled, 0);
    let dt = span / PROFILE_SAMPLES as f32;

    let mut alive = Vec::with_capacity(PROFILE_SAMPLES + 1);
    let mut per_track = vec![Vec::with_capacity(PROFILE_SAMPLES + 1); n_tracks];
    let mut peak_per_track = vec![0u32; n_tracks];
    let mut peak = 0u32;
    for _ in 0..=PROFILE_SAMPLES {
        let total = inst.alive() as u32;
        alive.push(total);
        peak = peak.max(total);
        for (i, row) in per_track.iter_mut().enumerate() {
            let n = inst.track_alive(i) as u32;
            row.push(n);
            peak_per_track[i] = peak_per_track[i].max(n);
        }
        inst.advance(dt, VFX_GRAVITY);
    }
    let dropped = (0..n_tracks).map(|i| inst.track_dropped(i)).collect();
    VfxProfile { alive, per_track, span, peak, peak_per_track, capacity, dropped }
}

#[cfg(test)]
mod profile_tests {
    use super::*;
    use floptle_vfx::{Clip, Emit, ParticleEffect, Track};

    fn burst_effect(count: u32, max_alive: Option<u32>) -> ParticleEffect {
        let mut t = Track { max_alive, ..Track::default() };
        t.clips = vec![Clip {
            start: 0.0,
            end: 1.0,
            lifetime_jitter: 0.0,
            emit: Emit::Burst {
                count,
                count_jitter: 0.0,
                pulses: 1,
                interval: 0.1,
                interval_jitter: 0.0,
            },
        }];
        ParticleEffect { lifetime: 1.0, tracks: vec![t], ..ParticleEffect::default() }
    }

    /// The profile is measured, not estimated: a 40-particle burst peaks at 40.
    #[test]
    fn the_profile_counts_what_the_effect_actually_emits() {
        let p = profile_effect(&burst_effect(40, None));
        assert_eq!(p.peak, 40, "a 40 burst peaks at 40");
        assert_eq!(p.peak_per_track, vec![40]);
        assert!(!p.over_capacity(), "a pool sized from the clips is not over it");
        assert!(p.span >= 1.0, "the span covers the tail, not only the lifetime");
    }

    /// Asking a track for more than its pool holds is reported. It used to be
    /// dropped in silence, which is how an effect comes out thinner than it was
    /// authored with nothing to point at.
    #[test]
    fn asking_for_more_than_the_pool_holds_is_reported() {
        let p = profile_effect(&burst_effect(500, Some(50)));
        assert_eq!(p.capacity, vec![50]);
        assert!(p.peak <= 50, "the pool is the ceiling, got {}", p.peak);
        assert!(p.over_capacity(), "and going over it must be visible");
        assert_eq!(p.dropped[0], 450, "every birth it could not have is counted");
    }

    /// The strip has something to draw across the whole span, and reading past
    /// either end is clamped rather than panicking.
    #[test]
    fn the_density_can_be_sampled_anywhere() {
        let p = profile_effect(&burst_effect(30, None));
        assert!(!p.alive.is_empty());
        assert_eq!(p.at(-1.0), p.alive[0]);
        assert_eq!(p.at(2.0), *p.alive.last().unwrap());
        assert!(p.alive.iter().any(|&n| n > 0), "a burst is visible somewhere in it");
    }

    /// An effect with no tracks profiles to nothing rather than dividing by zero
    /// somewhere in the drawing.
    #[test]
    fn an_empty_effect_costs_nothing() {
        let p = profile_effect(&ParticleEffect::default());
        assert_eq!(p.peak, 0);
        assert!(!p.over_capacity());
        assert_eq!(p.at(0.5), 0);
    }

    /// One side of a frame's lights, as the light uniform lays them out. Its
    /// own type rather than the renderer's, because the `vfx_shot` example
    /// builds this file without the rest of the editor.
    struct Lamps {
        count: usize,
        pos: [[f32; 4]; 16],
        color: [[f32; 4]; 16],
        mask: [[u32; 4]; 16],
        falloff: [[f32; 4]; 16],
        rot: [[f32; 4]; 16],
        cone: [[f32; 4]; 16],
    }

    impl Default for Lamps {
        fn default() -> Self {
            Self { count: 0, pos: [[0.0; 4]; 16], color: [[0.0; 4]; 16], mask: [[0; 4]; 16], falloff: [[0.0; 4]; 16], rot: [[0.0, 0.0, 0.0, 1.0]; 16], cone: [[-1.0, -1.0, 0.0, 0.0]; 16] }
        }
    }

    #[derive(Default)]
    struct Split {
        three_d: Lamps,
        two_d: Lamps,
    }

    fn slots(l: &Lamps) -> LampSlots<'_> {
        LampSlots { count: l.count, pos: &l.pos, color: &l.color, mask: &l.mask, falloff: &l.falloff, rot: &l.rot, cone: &l.cone }
    }

    fn particle_at(x: f32, lit: f32) -> ParticleInstance {
        ParticleInstance {
            pos_rot: [x, 0.0, -5.0, 0.0],
            size: [1.0; 4],
            color: [1.0; 4],
            basis_right: [1.0, 0.0, 0.0, 0.0],
            basis_up: [0.0, 1.0, 0.0, 0.0],
            params: [0.0; 4],
            light: [0.0, 0.0, 0.0, lit],
            extra: [0.0; 4],
        }
    }

    /// A lit particle beside a warm point light takes its colour and gets
    /// brighter; one out of its range, and one that is not lit, get nothing.
    /// Lit particles used to take the ambient and the key light only.
    #[test]
    fn a_lit_particle_takes_the_lamps_near_it() {
        let mut split = Split::default();
        split.three_d.count = 1;
        split.three_d.pos[0] = [0.0, 0.0, -5.0, 4.0];
        split.three_d.color[0] = [2.0, 1.0, 0.2, 0.0];
        let lamps = ParticleLamps { lights: Some((slots(&split.three_d), slots(&split.two_d))), rank_of: &|_| None, default_rank: None };
        let mut ps = vec![particle_at(1.0, 1.0), particle_at(10.0, 1.0), particle_at(1.0, 0.0)];
        lamps.light(&mut ps, None);
        let near = &ps[0].params;
        assert!(near[1] > 0.5 && near[1] > near[2] && near[2] > near[3], "warm and bright: {near:?}");
        assert_eq!(ps[1].params[1..], [0.0; 3], "out of range");
        assert_eq!(ps[2].params[1..], [0.0; 3], "an unlit particle keeps its look");
    }

    /// **An aimed lamp lights only what its cone reaches.** A spot at the
    /// origin aimed down -Z with a 20° cone: a puff in the beam takes its
    /// light, one as near beside it takes none. Lit particles took a lamp's
    /// light by distance alone, so a bike's headlight burned every puff of
    /// its dust trail white, beside the bike as much as ahead of it.
    #[test]
    fn a_spot_lights_only_the_particles_in_its_cone() {
        let mut split = Split::default();
        split.three_d.count = 1;
        split.three_d.pos[0] = [0.0, 0.0, 0.0, 12.0];
        split.three_d.color[0] = [4.0, 4.0, 4.0, 0.0];
        split.three_d.cone[0] = [20f32.to_radians().cos(), 15f32.to_radians().cos(), 0.0, 0.0];
        let lamps = ParticleLamps { lights: Some((slots(&split.three_d), slots(&split.two_d))), rank_of: &|_| None, default_rank: None };
        // Both 5 m from the lamp: one straight ahead, one off to the side.
        let mut ahead = particle_at(0.0, 1.0);
        let mut beside = particle_at(5.0, 1.0);
        beside.pos_rot[2] = 0.0;
        let mut ps = vec![ahead, beside];
        lamps.light(&mut ps, None);
        (ahead, beside) = (ps[0], ps[1]);
        assert!(ahead.params[1] > 1.0, "the puff in the beam is lit: {:?}", ahead.params);
        assert_eq!(beside.params[1..], [0.0; 3], "the puff beside the lamp is outside its cone");
    }

    /// **A track's lamp response scales the lamps' light.** The same puff by
    /// the same lamp takes a fifth of the light at a response of 0.2, and all
    /// of it at the default; the response never reaches the screen as light,
    /// lamps or none.
    #[test]
    fn a_tracks_lamp_response_scales_the_lamps_light() {
        let mut split = Split::default();
        split.three_d.count = 1;
        split.three_d.pos[0] = [0.0, 0.0, -5.0, 6.0];
        split.three_d.color[0] = [4.0, 4.0, 4.0, 0.0];
        let lamps = ParticleLamps { lights: Some((slots(&split.three_d), slots(&split.two_d))), rank_of: &|_| None, default_rank: None };
        let mut dim = particle_at(1.0, 1.0);
        dim.params[1] = 0.2 - 1.0;
        let mut ps = vec![particle_at(1.0, 1.0), dim];
        lamps.light(&mut ps, None);
        let (full, part) = (ps[0].params[1], ps[1].params[1]);
        assert!(full > 1.0, "the fixture: the puff is lit: {full}");
        assert!((part - full * 0.2).abs() < 1e-4, "at a response of 0.2 it took {part} of {full}");
        let mut none = vec![dim];
        ParticleLamps::none().light(&mut none, None);
        assert_eq!(none[0].params[1], 0.0, "with no lamps the response must not be drawn as light");
    }

    /// In a flat scene a 2D light lights only the particles on the layers it
    /// reaches.
    #[test]
    fn a_2d_light_lights_the_particles_on_its_layers() {
        let mut split = Split::default();
        split.two_d.count = 1;
        split.two_d.pos[0] = [0.0, 0.0, -5.0, 4.0];
        split.two_d.color[0] = [1.0, 1.0, 1.0, 0.0];
        split.two_d.falloff[0] = [0.0, 2.0, 0.0, 0.0];
        split.two_d.mask[0] = [1 << 2, 0, 0, 0]; // rank 2 only
        let lamps = ParticleLamps { lights: Some((slots(&split.three_d), slots(&split.two_d))), rank_of: &|_| None, default_rank: None };
        let mut on = vec![particle_at(1.0, 1.0)];
        lamps.light(&mut on, Some(2));
        let mut off = vec![particle_at(1.0, 1.0)];
        lamps.light(&mut off, Some(1));
        assert!(on[0].params[1] > 0.4, "{:?}", on[0].params);
        assert_eq!(off[0].params[1], 0.0, "a layer the light does not reach");
    }
}

#[cfg(test)]
mod level_watch_tests {
    use super::*;
    use floptle_physics::{PhysicsWorld, Plane, SphereShape};

    fn ball(w: &mut PhysicsWorld, eid: u32, at: DVec3) {
        w.add_collider_tagged(at, Box::new(SphereShape { center: Vec3::ZERO, radius: 2.0 }), 0, Some(eid), false);
    }

    /// **A level that only moves, or rebuilds a piece unchanged, wakes
    /// nothing; a piece that changes wakes only around itself.** A planet on
    /// rails re-anchors its colliders every tick, and a turning static node
    /// is rebuilt every tick; either used to read as "the level changed" and
    /// wake every resting particle in the scene, every tick.
    #[test]
    fn the_level_says_where_it_changed() {
        let mut w = PhysicsWorld::default();
        ball(&mut w, 1, DVec3::new(0.0, 0.0, 0.0));
        ball(&mut w, 2, DVec3::new(1000.0, 0.0, 0.0));
        let mut watch = LevelWatch::default();
        assert_eq!(watch.changes(&w), LevelChange::Nothing, "the first look is a baseline");
        assert_eq!(watch.changes(&w), LevelChange::Nothing);

        // On rails: everything moves 1.45 m.
        for c in &mut w.colliders {
            let a = c.anchor + DVec3::new(1.45, 0.0, 0.0);
            c.re_anchor(a, DVec3::ZERO);
        }
        assert_eq!(watch.changes(&w), LevelChange::Nothing, "moving on rails is not a change of shape");

        // A turned static, rebuilt as it was: out of the list and back in at the end.
        let c = w.colliders.remove(0);
        w.colliders.push(c);
        assert_eq!(watch.changes(&w), LevelChange::Nothing, "a rebuild that changed nothing");

        // A collider arrives a kilometre out: only there.
        ball(&mut w, 3, DVec3::new(0.0, 0.0, 1000.0));
        match watch.changes(&w) {
            LevelChange::Near(r) => {
                assert_eq!(r.len(), 1, "{r:?}");
                assert!((r[0].0 - DVec3::new(0.0, 0.0, 1000.0)).length() < 1e-3 && (r[0].1 - 2.0).abs() < 1e-6);
            }
            other => panic!("a new collider far away should wake only near it, not {other:?}"),
        }
        // …and leaves.
        w.colliders.pop();
        assert!(matches!(watch.changes(&w), LevelChange::Near(r) if r.len() == 1));

        // A field edit that names no place, or anything without a bound, is
        // everywhere.
        w.level_edits += 1;
        assert_eq!(watch.changes(&w), LevelChange::Everywhere);
        w.add_collider(Box::new(Plane::ground(0.0)));
        assert_eq!(watch.changes(&w), LevelChange::Everywhere);
    }

    /// **A terrain re-mesh wakes only what rests on the chunks it re-meshed.**
    /// Two hundred particles at rest on a planet's ground; a collision chunk
    /// 30 m away re-meshes, as terrain streaming around a player does every
    /// few frames, and not one wakes. The chunk under them re-meshes and every
    /// one does. A re-mesh used to bump one counter that named no place, so
    /// landed debris near streaming terrain cast a ray a particle a frame.
    #[test]
    fn a_terrain_re_mesh_wakes_only_what_rests_on_it() {
        use floptle_vfx::{Clip, Emit, ParticleEffect, Space, Track, Value, ValueOrCurve};
        // Far from the origin, where f32 rounding is real.
        let anchor = DVec3::new(0.0, 4.9e6, 0.0);
        let field = floptle_field::ChunkField::new(0.5);
        let ecs = World::new();
        let mut sim = floptle_physics::Sim::build(&ecs, &[], floptle_physics::GravityField::uniform(Vec3::ZERO), anchor);
        sim.world.add_collider_tagged(anchor, Box::new(floptle_physics::ChunkTerrain::new(field)), 0, Some(7), false);
        let mut watch = LevelWatch::default();
        assert_eq!(watch.changes(&sim.world), LevelChange::Nothing);

        // 200 particles landed on the ground at the anchor, at rest.
        let mut t = Track {
            space: Space::World,
            gravity: 1.0,
            velocity: ValueOrCurve::Const(Value::Vec3(Vec3::ZERO)),
            collide: Some(floptle_vfx::Collide { bounce: 0.0, friction: 1.0, die: false }),
            ..Track::default()
        };
        t.clips = vec![Clip {
            start: 0.0,
            end: 30.0,
            lifetime_jitter: 0.0,
            emit: Emit::Burst { count: 200, count_jitter: 0.0, pulses: 1, interval: 0.0, interval_jitter: 0.0 },
        }];
        let fx = std::sync::Arc::new(ParticleEffect { lifetime: 30.0, tracks: vec![t], ..ParticleEffect::default() }.compile());
        let mut inst = floptle_vfx::EffectInstance::new(fx, 3);
        let ground = |from: DVec3, to: DVec3| {
            let y = anchor.y;
            (from.y >= y && to.y < y).then(|| (from + (to - from) * ((from.y - y) / (from.y - to.y)), Vec3::Y))
        };
        let level: floptle_vfx::LevelHit<'_> = &ground;
        let at = floptle_core::transform::Transform::from_translation(anchor + DVec3::new(0.0, 0.5, 0.0));
        for _ in 0..90 {
            inst.advance_in_level(1.0 / 60.0, Vec3::new(0.0, -9.81, 0.0), at, Some(level));
        }
        assert_eq!((inst.alive(), inst.resting()), (200, 200), "the pile did not come to rest");

        // A chunk two chunks over (16 m chunks at a 0.5 m voxel) re-meshes.
        let _ = sim.terrain_collider_mut_at(7, &[[2, -1, 0]]);
        let change = watch.changes(&sim.world);
        change.wake(&mut inst);
        assert_eq!(inst.resting(), 200, "a re-mesh 30 m away woke {} particles ({change:?})", 200 - inst.resting());

        // The chunk under the pile re-meshes.
        let _ = sim.terrain_collider_mut_at(7, &[[0, -1, 0], [-1, -1, -1]]);
        watch.changes(&sim.world).wake(&mut inst);
        assert_eq!(inst.resting(), 0, "a re-mesh under the pile left {} asleep", inst.resting());

        // An edit that names no chunk still wakes everything.
        for _ in 0..30 {
            inst.advance_in_level(1.0 / 60.0, Vec3::new(0.0, -9.81, 0.0), at, Some(level));
        }
        assert_eq!(inst.resting(), 200);
        let _ = sim.terrain_collider_mut(7);
        assert_eq!(watch.changes(&sim.world), LevelChange::Everywhere);
    }
}

#[cfg(test)]
mod effect_rotation_tests {
    use super::effect_rotation;
    use floptle_core::math::{Quat, Vec3};

    fn near(a: Vec3, b: Vec3) -> bool {
        (a - b).length() < 1e-5
    }

    /// **`forward` turns the effect about its normal and nothing else.** +Y
    /// lands on the normal, +Z on the forward made square to it, and +X
    /// completes a right-handed frame, so the shape is turned, never
    /// mirrored or sheared.
    #[test]
    fn forward_lands_on_z_square_to_the_normal() {
        let up = Vec3::new(1.0, 1.0, 0.0).normalize();
        let r = effect_rotation(Some(up), Some(Vec3::new(0.0, 3.0, 2.0)));
        assert!(near(r * Vec3::Y, up), "+Y went to {}", r * Vec3::Y);
        let f = Vec3::new(0.0, 3.0, 2.0);
        let want = (f - up * f.dot(up)).normalize();
        assert!(near(r * Vec3::Z, want), "+Z went to {} not {want}", r * Vec3::Z);
        assert!(near((r * Vec3::X).cross(r * Vec3::Y), r * Vec3::Z), "the frame is mirrored");
        // No normal: +Y stays up, and the effect turns about it.
        let flat = effect_rotation(None, Some(Vec3::X));
        assert!(near(flat * Vec3::Y, Vec3::Y) && near(flat * Vec3::Z, Vec3::X));
        assert!(near(flat * Vec3::X, Vec3::NEG_Z), "+X should complete the frame: {}", flat * Vec3::X);
    }

    /// **Without a usable forward, nothing changes.** No forward, a zero
    /// one, or one along the normal gives exactly the turn an effect with
    /// only a normal always had.
    #[test]
    fn no_forward_or_a_parallel_one_keeps_the_old_turn() {
        let up = Vec3::new(0.3, 1.0, -0.2).normalize();
        let old = Quat::from_rotation_arc(Vec3::Y, up);
        assert_eq!(effect_rotation(Some(up), None), old);
        assert_eq!(effect_rotation(None, None), Quat::IDENTITY);
        assert_eq!(effect_rotation(Some(up), Some(Vec3::ZERO)), old);
        assert_eq!(effect_rotation(Some(up), Some(up * 5.0)), old, "a forward along the normal");
        assert_eq!(effect_rotation(Some(up), Some(-up)), old, "a forward against the normal");
        assert_eq!(effect_rotation(None, Some(Vec3::new(0.0, -2.0, 0.0))), Quat::IDENTITY);
    }
}
