//! Region streaming: the contents of every stream region near a focus node
//! switched on, the rest switched off.
//!
//! A node with a [`StreamRegion`] (a box in its own frame, `stream_region` in
//! the scene) is a region. Its contents (its children and everything under
//! them) are on while the region's box is within `near` of a focus (by
//! default every node tagged `player`) and go off once it has been beyond
//! `far` of every focus for `linger` seconds. Off is [`ChildrenOff`] on the
//! region node: one marker for a whole room, the region node itself stays on
//! (a game can keep an index of every room), and a child a game switched off
//! itself keeps its own `Disabled` through any number of switches.
//!
//! When it runs:
//!
//! * **Prime**, at Play and at every scene swap, before the physics is built
//!   and before any script is seeded: what is far from the foci is off from
//!   the first frame, so its scripts are never built and its bodies never
//!   made until something comes near ([`Editor::stream_prime`]).
//! * **Urgent**, every fixed tick right before the physics step and once a
//!   frame after the frame pass: a focus standing in a region that is off
//!   (a teleport, a door, a respawn, a fall) has every region near it switched
//!   on there and then, colliders included, so it never falls through a floor
//!   that was not there yet. `stream.ensure` points are served the same way.
//! * **The look**, every `every` seconds of real time (a held world, a
//!   loading screen, still streams): regions near a focus, or near where its
//!   velocity takes it in `look_ahead` seconds, come on; regions beyond `far`
//!   of every focus for `linger` go off. At most `per_frame` switches a look,
//!   nearest first, so a run across the world never switches a dozen rooms on
//!   one frame.
//!
//! What a frame costs is the cells near each focus and the regions that are
//! on: regions are kept in a grid, and nothing here walks every region per
//! frame. The list of regions is gathered again only when the change log says
//! a region or a focus came, went, moved under another parent, or was retagged.

use std::collections::{HashMap, HashSet};

use floptle_core::ecs::{ChangeCursor, ChangeKind, Entity, World};
use floptle_core::math::DVec3;
use floptle_core::{ChildrenOff, Parent, StreamRegion, Tags};
use floptle_script::StreamConfig;

use crate::Editor;

/// One region: its node, its box in world space as of the last gather, and
/// whether its contents are on.
#[derive(Clone, Debug)]
struct Region {
    e: Entity,
    min: DVec3,
    max: DVec3,
    on: bool,
    /// Real time since which it has been beyond `far` of every focus.
    away: Option<f64>,
}

impl Region {
    /// The gap between the box and `p` on each axis (0 inside).
    fn gap(&self, p: DVec3) -> DVec3 {
        (self.min - p).max(p - self.max).max(DVec3::ZERO)
    }

    fn within(&self, p: DVec3, reach: [f32; 3]) -> bool {
        let g = self.gap(p);
        g.x <= reach[0] as f64 && g.y <= reach[1] as f64 && g.z <= reach[2] as f64
    }

    fn contains(&self, p: DVec3) -> bool {
        self.within(p, [0.0; 3])
    }
}

/// The streaming's state. See the [module docs](self).
#[derive(Default)]
pub(crate) struct RegionStreamer {
    cursor: Option<ChangeCursor>,
    /// Whether `regions` and `foci` were gathered for the world as it is.
    gathered: bool,
    regions: Vec<Region>,
    /// Region entity index → its place in `regions`.
    by_index: HashMap<u32, usize>,
    /// Grid cell → the regions whose box touches it.
    grid: HashMap<(i32, i32, i32), Vec<usize>>,
    cell: f64,
    /// The regions that are on, by place in `regions`.
    on: Vec<usize>,
    foci: Vec<Entity>,
    focus_ids: HashSet<u32>,
    /// Each focus's position at the last look, for its velocity.
    last_at: HashMap<u32, DVec3>,
    last_look: f64,
    clock: f64,
    next_look: f64,
    /// The look switched something the physics has not been told about.
    unsynced: bool,
    enabled: bool,
    config: StreamConfig,
    /// The project's settings were read into `config`.
    configured: bool,
    /// "Regions but no focus" was said for this scene.
    said_no_focus: bool,
    ready: bool,
    progress: f32,
}

/// Grid cells a box covers, inclusive.
fn cells(min: DVec3, max: DVec3, cell: f64) -> impl Iterator<Item = (i32, i32, i32)> {
    let lo = (min / cell).floor();
    let hi = (max / cell).floor();
    // A region the size of a continent is in a lot of cells; clamp what one
    // box can claim so a mistaken scale cannot make the grid the world.
    let span = |a: f64, b: f64| (a as i32, (b as i32).min(a as i32 + 64));
    let (x0, x1) = span(lo.x, hi.x);
    let (y0, y1) = span(lo.y, hi.y);
    let (z0, z1) = span(lo.z, hi.z);
    (x0..=x1).flat_map(move |x| (y0..=y1).flat_map(move |y| (z0..=z1).map(move |z| (x, y, z))))
}

impl RegionStreamer {
    fn reach_box(p: DVec3, reach: [f32; 3]) -> (DVec3, DVec3) {
        let r = DVec3::new(reach[0] as f64, reach[1] as f64, reach[2] as f64);
        (p - r, p + r)
    }

    /// Whether anything in `changes` could change which nodes are regions or
    /// foci, or where a region is.
    fn stale(&self, world: &World, cursor: ChangeCursor) -> bool {
        let Some(ch) = world.changes_since(cursor) else { return true };
        let region = std::any::TypeId::of::<StreamRegion>();
        let tags = std::any::TypeId::of::<Tags>();
        let parent = std::any::TypeId::of::<Parent>();
        ch.iter().any(|c| {
            let relevant = match c.kind {
                ChangeKind::Lifetime => true,
                ChangeKind::Component(t) => t == region || t == tags || t == parent,
            };
            if !relevant {
                return false;
            }
            if self.by_index.contains_key(&c.index) || self.focus_ids.contains(&c.index) {
                return true;
            }
            world.entity_at(c.index).is_some_and(|e| {
                world.get::<StreamRegion>(e).is_some()
                    || world.get::<Tags>(e).is_some_and(|t| t.has(&self.config.focus_tag))
            })
        })
    }

    /// Gather the regions and foci again if the world says they may have
    /// changed. Region boxes are measured here: a region that moves is
    /// measured again when something structural happens, not every frame.
    fn refresh(&mut self, world: &World) {
        let stale = !self.gathered || self.cursor.is_none_or(|c| self.stale(world, c));
        self.cursor = Some(world.change_cursor());
        if !stale {
            return;
        }
        self.gathered = true;
        let mut regions = Vec::new();
        for (e, r) in world.query::<StreamRegion>() {
            let wt = floptle_core::world_transform(world, e);
            let (a, b) = (DVec3::from(r.min.map(f64::from)), DVec3::from(r.max.map(f64::from)));
            let mut min = DVec3::splat(f64::INFINITY);
            let mut max = DVec3::splat(f64::NEG_INFINITY);
            for i in 0..8 {
                let c = DVec3::new(
                    if i & 1 == 0 { a.x } else { b.x },
                    if i & 2 == 0 { a.y } else { b.y },
                    if i & 4 == 0 { a.z } else { b.z },
                );
                let w = wt.translation + wt.rotation.as_dquat() * (c * wt.scale.as_dvec3());
                min = min.min(w);
                max = max.max(w);
            }
            let on = world.get::<ChildrenOff>(e).is_none();
            let away = self.by_index.get(&e.index()).and_then(|&i| self.regions.get(i)).filter(|o| o.e == e).and_then(|o| o.away);
            regions.push(Region { e, min, max, on, away });
        }
        self.regions = regions;
        self.by_index = self.regions.iter().enumerate().map(|(i, r)| (r.e.index(), i)).collect();
        // Cells about the size of the reach: a look visits a few of them.
        self.cell = (self.config.near.iter().fold(0.0f32, |a, b| a.max(*b)) as f64).clamp(8.0, 256.0);
        self.grid.clear();
        for (i, r) in self.regions.iter().enumerate() {
            for c in cells(r.min, r.max, self.cell) {
                self.grid.entry(c).or_default().push(i);
            }
        }
        self.on = (0..self.regions.len()).filter(|&i| self.regions[i].on).collect();
        self.foci = world
            .query::<Tags>()
            .filter(|(_, t)| t.has(&self.config.focus_tag))
            .map(|(e, _)| e)
            .collect();
        self.focus_ids = self.foci.iter().map(|e| e.index()).collect();
    }

    /// The regions whose box touches the reach of `p`.
    fn near_cells(&self, p: DVec3, reach: [f32; 3], out: &mut Vec<usize>) {
        let (lo, hi) = Self::reach_box(p, reach);
        for c in cells(lo, hi, self.cell) {
            if let Some(l) = self.grid.get(&c) {
                out.extend_from_slice(l);
            }
        }
    }

    fn focus_points(&self, world: &World) -> Vec<(u32, DVec3)> {
        self.foci
            .iter()
            .filter(|&&e| world.entity_at(e.index()) == Some(e))
            .map(|&e| (e.index(), floptle_core::world_transform(world, e).translation))
            .collect()
    }

    fn switch(&mut self, world: &mut World, i: usize, on: bool) -> bool {
        let r = &mut self.regions[i];
        if r.on == on {
            return false;
        }
        r.on = on;
        r.away = None;
        if on {
            world.remove::<ChildrenOff>(r.e);
            self.on.push(i);
        } else {
            world.insert(r.e, ChildrenOff);
            self.on.retain(|&j| j != i);
        }
        true
    }

    /// Switch on every region within `near` of `p`, now. True if any was off.
    fn ensure(&mut self, world: &mut World, p: DVec3) -> bool {
        let mut near = Vec::new();
        self.near_cells(p, self.config.near, &mut near);
        near.sort_unstable();
        near.dedup();
        let mut any = false;
        for i in near {
            if !self.regions[i].on && self.regions[i].within(p, self.config.near) {
                any |= self.switch(world, i, true);
            }
        }
        any
    }

    /// The urgent check: a focus inside a region that is off, and the
    /// scripts' `stream.ensure` points. True if anything switched.
    ///
    /// Only what a focus stands in is switched on here, there and then: the
    /// floor under it. The regions around it come on through the look, which
    /// is brought forward to this frame and keeps its per-frame budget, so a
    /// teleport into the middle of nowhere starts one room's scripts on its
    /// first frame rather than a dozen rooms'.
    fn urgent(&mut self, world: &mut World, asks: Vec<[f64; 3]>) -> bool {
        let mut any = false;
        for a in asks {
            any |= self.ensure(world, DVec3::from(a));
        }
        for (_, p) in self.focus_points(world) {
            let key = (
                (p.x / self.cell).floor() as i32,
                (p.y / self.cell).floor() as i32,
                (p.z / self.cell).floor() as i32,
            );
            let inside: Vec<usize> = self
                .grid
                .get(&key)
                .map(|l| l.iter().copied().filter(|&i| !self.regions[i].on && self.regions[i].contains(p)).collect())
                .unwrap_or_default();
            if !inside.is_empty() {
                for i in inside {
                    any |= self.switch(world, i, true);
                }
                self.next_look = self.clock;
            }
        }
        any
    }

    /// Every region's contents on (streaming off, or a scene without foci
    /// asked for it).
    fn all_on(&mut self, world: &mut World) -> bool {
        let mut any = false;
        for i in 0..self.regions.len() {
            any |= self.switch(world, i, true);
        }
        any
    }

    /// The look that is not urgent. True if anything switched.
    fn look(&mut self, world: &mut World) -> bool {
        let pts = self.focus_points(world);
        let dt = (self.clock - self.last_look).max(1e-3);
        self.last_look = self.clock;
        let cfg = self.config.clone();
        // Where each focus is, and where its velocity takes it.
        let mut probes: Vec<DVec3> = Vec::with_capacity(pts.len() * 2);
        for &(id, p) in &pts {
            probes.push(p);
            if let Some(&was) = self.last_at.get(&id) {
                let v = (p - was) / dt;
                let mut ahead = v * cfg.look_ahead as f64;
                // A teleport is not a velocity.
                let cap = cfg.near.iter().fold(0.0f32, |a, b| a.max(*b)) as f64;
                if ahead.length() > cap {
                    ahead = DVec3::ZERO;
                }
                if ahead.length_squared() > 1e-6 {
                    probes.push(p + ahead);
                }
            }
        }
        self.last_at = pts.iter().copied().collect();
        // Regions to come on: near a probe and off, nearest first.
        let mut cand = Vec::new();
        for &p in &probes {
            self.near_cells(p, cfg.near, &mut cand);
        }
        cand.sort_unstable();
        cand.dedup();
        let mut want: Vec<(f64, usize)> = Vec::new();
        let (mut wanted_now, mut on_now) = (0u32, 0u32);
        for &i in &cand {
            let r = &self.regions[i];
            // Readiness counts what is near the foci themselves, not ahead.
            if pts.iter().any(|&(_, p)| r.within(p, cfg.near)) {
                wanted_now += 1;
                on_now += u32::from(r.on);
            }
            if r.on {
                continue;
            }
            let best = probes.iter().filter(|&&p| r.within(p, cfg.near)).map(|&p| r.gap(p).length()).fold(f64::INFINITY, f64::min);
            if best.is_finite() {
                want.push((best, i));
            }
        }
        want.sort_by(|a, b| a.0.total_cmp(&b.0));
        let budget = cfg.per_frame.max(1) as usize;
        let mut switched = 0usize;
        let mut any = false;
        for &(_, i) in want.iter().take(budget) {
            any |= self.switch(world, i, true);
            switched += 1;
        }
        // Regions to go off: on, beyond `far` of every focus (and of where it
        // is heading) for `linger` seconds. Only the regions that are on are
        // visited.
        let mut leaving: Vec<usize> = Vec::new();
        for &i in &self.on.clone() {
            let r = &mut self.regions[i];
            let kept = probes.iter().any(|&p| r.within(p, cfg.far));
            if kept {
                r.away = None;
                continue;
            }
            let since = *r.away.get_or_insert(self.clock);
            if self.clock - since >= cfg.linger as f64 {
                leaving.push(i);
            }
        }
        for i in leaving.into_iter().take(budget.saturating_sub(switched).max(1)) {
            any |= self.switch(world, i, false);
        }
        self.ready = on_now >= wanted_now && !pts.is_empty();
        self.progress = if wanted_now == 0 { 1.0 } else { on_now as f32 / wanted_now as f32 };
        any
    }

    /// Everything far from the foci off and everything near them on, at once.
    fn prime(&mut self, world: &mut World) -> bool {
        let pts = self.focus_points(world);
        self.last_at = pts.iter().copied().collect();
        let mut any = false;
        for i in 0..self.regions.len() {
            let near = pts.iter().any(|&(_, p)| self.regions[i].within(p, self.config.near));
            any |= self.switch(world, i, near);
        }
        self.ready = !pts.is_empty();
        self.progress = 1.0;
        any
    }
}

impl Editor {
    /// The project's `stream_regions`, as the streaming's settings.
    fn project_stream_config(&self) -> (StreamConfig, bool) {
        let d = self.project.stream_regions.clone().unwrap_or_default();
        let mut c = StreamConfig {
            near: d.near,
            far: d.far,
            linger: d.linger.max(0.0),
            look_ahead: d.look_ahead.max(0.0),
            per_frame: d.per_frame.max(1),
            focus_tag: if d.focus_tag.is_empty() { "player".into() } else { d.focus_tag },
            every: d.every.max(0.0),
        };
        for i in 0..3 {
            c.near[i] = c.near[i].max(0.0);
            c.far[i] = c.far[i].max(c.near[i]);
        }
        (c, d.enabled)
    }

    /// Prime the streaming for the scene about to play: gather its regions,
    /// and switch off at once what is far from its foci and on what is near.
    /// Called before the physics is built and before the first script pass,
    /// at Play and at every scene swap.
    pub(crate) fn stream_prime(&mut self) {
        let (cfg, enabled) = self.project_stream_config();
        let s = &mut self.region_stream;
        // Settings a script set (`stream.configure`, `stream.setEnabled`) last
        // for the session: a scene swap keeps them.
        if !s.configured {
            s.configured = true;
            s.config = cfg;
            s.enabled = enabled;
            let mut l = self.script_host.stream_link().borrow_mut();
            l.config = s.config.clone();
            l.enabled = s.enabled;
        }
        s.gathered = false;
        s.said_no_focus = false;
        s.clock = 0.0;
        s.next_look = 0.0;
        s.last_look = 0.0;
        s.last_at.clear();
        s.refresh(&self.world);
        if s.regions.is_empty() {
            s.ready = true;
            self.stream_publish();
            return;
        }
        if s.enabled {
            s.prime(&mut self.world);
        } else {
            s.all_on(&mut self.world);
        }
        self.region_stream.unsynced = false;
        self.stream_publish();
    }

    /// Forget the streaming's session (Play stopped).
    pub(crate) fn stream_reset(&mut self) {
        self.region_stream = RegionStreamer::default();
        *self.script_host.stream_link().borrow_mut() = floptle_script::StreamLink::default();
    }

    /// The scripts' requests since the last look: settings, on/off.
    fn stream_take_requests(&mut self) -> (Vec<[f64; 3]>, bool) {
        let mut l = self.script_host.stream_link().borrow_mut();
        let s = &mut self.region_stream;
        let mut changed = false;
        if l.config_changed {
            l.config_changed = false;
            let tag_moved = l.config.focus_tag != s.config.focus_tag;
            let near_moved = l.config.near != s.config.near;
            s.config = l.config.clone();
            if tag_moved || near_moved {
                s.gathered = false;
            }
            s.next_look = 0.0;
        }
        if let Some(on) = l.set_enabled.take() {
            if on != s.enabled {
                s.enabled = on;
                s.next_look = 0.0;
                changed = true;
            }
            l.enabled = on;
        }
        (std::mem::take(&mut l.ensure), changed)
    }

    fn stream_publish(&mut self) {
        let s = &self.region_stream;
        let (regions, on) = (s.regions.len() as u32, s.on.len() as u32);
        {
            let mut l = self.script_host.stream_link().borrow_mut();
            l.regions = regions;
            l.regions_on = on;
            l.ready = s.ready || !s.enabled || regions == 0;
            l.progress = if s.enabled { s.progress } else { 1.0 };
            l.enabled = s.enabled;
        }
        self.script_host.profile().borrow_mut().set_world(|w| {
            w.regions = regions;
            w.regions_on = on;
        });
    }

    /// The frame's streaming, after the frame pass: the urgent check, then the
    /// look when it is due. `dt` is real seconds (a held world still streams).
    pub(crate) fn stream_frame(&mut self, dt: f32) {
        // `perf.world()`'s physics counts, once a frame.
        if let Some(sim) = self.sim.as_ref() {
            let (all, live, off, asleep, cl, cp) = sim.census();
            self.script_host.profile().borrow_mut().set_world(|w| {
                w.bodies = all;
                w.bodies_live = live;
                w.bodies_off = off;
                w.bodies_asleep = asleep;
                w.colliders_live = cl;
                w.colliders_parked = cp;
            });
        }
        let (asks, toggled) = self.stream_take_requests();
        let s = &mut self.region_stream;
        s.clock += f64::from(dt.clamp(0.0, 0.25));
        s.refresh(&self.world);
        if s.regions.is_empty() {
            return;
        }
        let mut any = false;
        if !s.enabled {
            if toggled {
                any |= s.all_on(&mut self.world);
            }
        } else {
            if s.foci.is_empty() && !s.said_no_focus {
                s.said_no_focus = true;
                let msg = format!(
                    "this scene has {} stream regions and no node tagged '{}': their contents stay off until one \
                     is (stream.configure{{ focusTag = ... }} names another tag)",
                    s.regions.len(),
                    s.config.focus_tag
                );
                self.console.push(floptle_script::LogLevel::Warn, msg, None);
            }
            let s = &mut self.region_stream;
            any |= s.urgent(&mut self.world, asks);
            if s.clock >= s.next_look {
                s.next_look = s.clock + f64::from(s.config.every);
                any |= s.look(&mut self.world);
            }
        }
        // The physics is told in the next tick, right before its step (after
        // that tick's scripts have read the bodies' contacts): told here,
        // between the frame's scripts and the ticks, the contacts it clears
        // would read as "in the air" to the tick's scripts.
        if any {
            self.region_stream.unsynced = true;
        }
        self.stream_publish();
    }

    /// The tick's streaming, right before the physics step: the urgent check
    /// (a focus a script moved this tick into a region that is off). True when
    /// something switched since the physics was last told, this tick or by the
    /// frame's look.
    pub(crate) fn stream_tick(&mut self) -> bool {
        let s = &mut self.region_stream;
        if s.regions.is_empty() || !s.gathered {
            return std::mem::take(&mut s.unsynced);
        }
        let asks = if s.enabled {
            std::mem::take(&mut self.script_host.stream_link().borrow_mut().ensure)
        } else {
            Vec::new()
        };
        let s = &mut self.region_stream;
        s.refresh(&self.world);
        let mut any = false;
        if s.enabled {
            any = s.urgent(&mut self.world, asks);
        }
        if any {
            self.stream_publish();
        }
        any | std::mem::take(&mut self.region_stream.unsynced)
    }

    /// Give a body to every node switched on for the first time since the
    /// physics was last told, before scripts read the bodies.
    ///
    /// The rest of a switch waits for the tick's own sync, right before the
    /// step ([`Self::sync_switches_to_physics`]): parking and switching bodies
    /// off clears the contacts, which the tick's scripts have yet to read.
    /// A new body clears nothing, and without it a node a region switched on
    /// between two ticks ran its scripts' first `fixedUpdate` with no body:
    /// `node.vel` nil, which the docs say a node with a RigidBody never sees.
    pub(crate) fn adopt_bodies_switched_on(&mut self) {
        if !(self.region_stream.unsynced || self.script_host.enabled_toggled()) {
            return;
        }
        let Some(sim) = self.sim.as_mut() else { return };
        let mut sw = self.switch_index.borrow_mut();
        sw.refresh(&self.world);
        sim.adopt_switched_on_where(&self.world, |e| sw.is_off(e));
    }

    /// Tell the physics what is switched off now: colliders parked or put
    /// back, bodies switched off or on, and a body for a node switched on for
    /// the first time.
    pub(crate) fn sync_switches_to_physics(&mut self) {
        let Some(sim) = self.sim.as_mut() else { return };
        let mut sw = self.switch_index.borrow_mut();
        sw.refresh(&self.world);
        let world = &self.world;
        let off = |eid: u32| world.entity_with::<floptle_core::transform::Transform>(eid).is_some_and(|e| sw.is_off(e));
        sim.sync_parked_colliders(off);
        sim.sync_switched_off(off);
        sim.adopt_switched_on_where(world, |e| sw.is_off(e));
    }
}
