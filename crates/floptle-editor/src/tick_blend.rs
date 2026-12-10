//! Poses the fixed step writes, drawn blended between ticks.
//!
//! A game that moves things in `fixedUpdate` moves them at the tick rate,
//! and a screen that refreshes at another rate shows them holding still and
//! then stepping. Dynamic bodies never had that problem: the physics
//! writeback draws each one partway between where the last two ticks left
//! it. This does the same for every node a script moved during a tick: a
//! kinematic walker, a door, each joint of a robot arm.
//!
//! The rule is one sentence: **a node whose transform the fixed step wrote
//! is drawn between its pose at the start of the last tick and its pose at
//! the end of it, by the same fraction the bodies are.** It is measured in
//! the node's parent's frame, so a chain blends link by link and every link
//! still hangs off its parent as drawn.
//!
//! Only the drawing changes. The blended pose is put on the node after the
//! ticks, where `lateUpdate`, the renderer, particles and attachments read
//! it, just as they read a dynamic body's. Before the next frame's scripts
//! run the tick's own pose goes back, so `update` and `fixedUpdate` read and
//! build on what the simulation holds, and a kinematic body's collider
//! follows that pose, not the drawn one.
//!
//! Nodes the fixed step does not write cost nothing: the world notes only
//! the transforms handed out for writing while the tick's scripts run
//! ([`floptle_core::World::record_transform_writes`]).
//!
//! **On a moving world the span is measured in that world's frame.** A
//! planet on its rails moves before the tick's scripts run, and is drawn
//! where the tick left it. A node placed in world coordinates beside it
//! (top level, or under anything that is not a celestial) began the tick
//! where the planet *was*, so blending from there drew it up to a whole
//! tick's carry behind the ground it stands on: 1.5 to 6 m at a home
//! planet's orbital speed, a jolt that changed with every frame's fraction.
//! The start of its span moves by the carry of the frame it rides, exactly
//! as a dynamic body's last tick pose does, so it is drawn where it stands
//! on the planet as drawn. A node under a celestial already rides it through
//! the hierarchy and needs nothing.

use std::collections::{HashMap, HashSet};

use floptle_core::math::DVec3;
use floptle_core::{CelestialBody, Entity, Parent, Transform, TransformBefore, World};

/// How far one celestial's rails moved it this tick, with the sphere of
/// influence a node must be in to ride it, measured from where it was.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TickFrame {
    pub(crate) old_center: DVec3,
    pub(crate) soi: f64,
    pub(crate) delta: DVec3,
}

/// How far this tick's rails moved the frame node `e` rides, in its parent's
/// frame, for the start of its span (see the module docs). `carried` is each
/// body's own `node.carry`, which settles which frame a body rides; any other
/// node rides the smallest sphere of influence that held it when the tick
/// began. Nothing for a node under a celestial, or in no frame.
pub(crate) fn frame_carry(
    world: &World,
    frames: &[TickFrame],
    carried: &HashMap<u32, [f64; 3]>,
    e: Entity,
    from: &Transform,
) -> DVec3 {
    if frames.is_empty() {
        return DVec3::ZERO;
    }
    let parent = world.get::<Parent>(e).map(|p| p.0);
    let mut cur = Some(e);
    while let Some(c) = cur {
        if world.get::<CelestialBody>(c).is_some() {
            return DVec3::ZERO;
        }
        cur = world.get::<Parent>(c).map(|p| p.0);
    }
    let pw = parent.map(|p| floptle_core::world_transform(world, p));
    let d = match carried.get(&e.index()) {
        Some(c) => DVec3::from_array(*c),
        None => {
            let at = match &pw {
                Some(pw) => pw.translation + pw.rotation.as_dquat() * (from.translation * pw.scale.as_dvec3()),
                None => from.translation,
            };
            frames
                .iter()
                .filter(|f| (at - f.old_center).length() <= f.soi)
                .min_by(|a, b| a.soi.total_cmp(&b.soi))
                .map_or(DVec3::ZERO, |f| f.delta)
        }
    };
    match pw {
        Some(pw) => (pw.rotation.as_dquat().inverse() * d) / pw.scale.as_dvec3().max(DVec3::splat(1e-9)),
        None => d,
    }
}

/// One node the last tick moved: where it stood when the tick began and
/// where the tick left it, both in its parent's frame.
#[derive(Debug, Clone, Copy)]
struct Span {
    entity: Entity,
    from: Transform,
    to: Transform,
}

/// See the module docs.
#[derive(Default)]
pub(crate) struct TickBlend {
    /// What the tick in progress has noted so far, across its recordings.
    pending: HashMap<u32, TransformBefore>,
    /// The nodes the last tick moved. Replaced by every tick: a node the
    /// last tick left alone stands still until the next one moves it.
    spans: HashMap<u32, Span>,
    /// What the frame drew in place of a tick pose: `(node, tick pose,
    /// drawn pose)`, for [`Self::restore`].
    drawn: Vec<(Entity, Transform, Transform)>,
    /// The `time` the last tick ran at, for scripts' `tickTime`.
    pub(crate) tick_time: f64,
}

impl TickBlend {
    /// A new tick: what the last one moved is superseded.
    pub(crate) fn begin_tick(&mut self) {
        self.spans.clear();
        self.pending.clear();
    }

    /// Start noting what the code that follows writes: the tick's script
    /// passes and its collision hooks.
    pub(crate) fn record(&mut self, world: &mut World) {
        world.record_transform_writes();
    }

    /// Stop noting, and keep what was noted. A node noted twice in one tick
    /// keeps the pose from before its first write.
    pub(crate) fn pause(&mut self, world: &mut World) {
        for (k, v) in world.take_transform_writes() {
            self.pending.entry(k).or_insert(v);
        }
    }

    /// The tick is done: every noted node that really moved, and kept its
    /// parent, is a span to blend along. `snapped` are the nodes a script
    /// asked to draw where they stand (`node:snap()`), `skip` the nodes
    /// something else already draws between ticks (dynamic bodies), and
    /// `carry` how far the frame a node rides moved this tick, in its parent's
    /// frame ([`frame_carry`]).
    pub(crate) fn end_tick(
        &mut self,
        world: &mut World,
        snapped: &HashSet<u32>,
        skip: &HashSet<u32>,
        carry: &dyn Fn(&World, Entity, &Transform) -> DVec3,
    ) {
        self.pause(world);
        for (k, before) in self.pending.drain() {
            if snapped.contains(&k) || skip.contains(&k) || !world.is_alive(before.entity) {
                continue;
            }
            let Some(&to) = world.get::<Transform>(before.entity) else { continue };
            let parent = world.get::<Parent>(before.entity).map(|p| p.0);
            // A node moved to another parent has two poses in two frames:
            // nothing between them means anything.
            if parent != before.parent {
                continue;
            }
            // Only a node the tick moved rides a frame. One it only turned
            // stands where it stood in the world, and keeps doing so.
            let mut from = before.transform;
            if to.translation != from.translation {
                from.translation += carry(world, before.entity, &from);
            }
            if to == from {
                continue;
            }
            self.spans.insert(k, Span { entity: before.entity, from, to });
        }
    }

    /// Whether the tick in progress has noted anything yet.
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Forget the spans of nodes asked to snap outside a tick.
    pub(crate) fn snap(&mut self, snapped: &HashSet<u32>) {
        self.spans.retain(|k, _| !snapped.contains(k));
    }

    /// Put each moved node's blended pose on it, `alpha` (0..1) of the way
    /// from the last tick's start to its end. A node found anywhere but where
    /// the tick left it was moved since, by code that runs at the frame rate,
    /// and is left where that code put it.
    pub(crate) fn draw(&mut self, world: &mut World, alpha: f32) {
        // Drawn twice without the scripts between: from the tick poses again.
        self.restore(world);
        let a = alpha.clamp(0.0, 1.0);
        let mut gone = Vec::new();
        for (&k, s) in &self.spans {
            if !world.is_alive(s.entity) || world.get::<Transform>(s.entity) != Some(&s.to) {
                gone.push(k);
                continue;
            }
            let drawn = blend(&s.from, &s.to, a);
            if let Some(t) = world.get_mut::<Transform>(s.entity) {
                *t = drawn;
            }
            self.drawn.push((s.entity, s.to, drawn));
        }
        for k in gone {
            self.spans.remove(&k);
        }
    }

    /// Put the tick poses back before the frame's scripts run. A node whose
    /// drawn pose something replaced since (a `lateUpdate` that placed it)
    /// keeps what replaced it.
    pub(crate) fn restore(&mut self, world: &mut World) {
        for (e, tick, drawn) in self.drawn.drain(..) {
            if world.is_alive(e) && world.get::<Transform>(e) == Some(&drawn)
                && let Some(t) = world.get_mut::<Transform>(e)
            {
                *t = tick;
            }
        }
    }

    /// The nodes drawn blended, by entity index.
    pub(crate) fn blended(&self) -> impl Iterator<Item = u32> + '_ {
        self.spans.keys().copied()
    }

    /// Forget everything: a new Play, or the end of one.
    pub(crate) fn clear(&mut self, world: &mut World) {
        let _ = world.take_transform_writes();
        *self = Self::default();
    }
}

/// `alpha` of the way from `a` to `b`: positions and scales straight, the
/// rotation along the shorter arc.
fn blend(a: &Transform, b: &Transform, alpha: f32) -> Transform {
    Transform {
        translation: a.translation.lerp(b.translation, alpha as f64),
        rotation: a.rotation.slerp(b.rotation, alpha).normalize(),
        scale: a.scale.lerp(b.scale, alpha),
    }
}
