//! Region streaming (`region_stream`): the contents of the stream regions far
//! from every focus are switched off, colliders, bodies and scripts with
//! them, and what a frame costs does not grow with the number of regions.

use floptle_core::math::{DVec3, Quat, Vec3};
use floptle_core::transform::Transform;
use floptle_core::{BodyKind, ChildrenOff, Collidable, Matter, Name, Parent, RigidBody, ScriptInst, Scripts, StreamRegion, Tags};

const DT: f32 = 1.0 / 60.0;
/// Rooms are this far apart along X.
const PITCH: f64 = 20.0;

fn inst(kind: &str) -> ScriptInst {
    ScriptInst { kind: kind.into(), enabled: true, params: Vec::new(), refs: Vec::new(), strs: Vec::new(), pinned_bools: None }
}

struct World {
    ed: crate::Editor,
    rooms: Vec<floptle_core::Entity>,
    walkers: Vec<floptle_core::Entity>,
    player: floptle_core::Entity,
    dir: std::path::PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn child(ed: &mut crate::Editor, parent: floptle_core::Entity, name: &str, at: DVec3) -> floptle_core::Entity {
    let e = ed.world.spawn();
    ed.world.insert(e, Transform::from_translation(at));
    ed.world.insert(e, Name(name.into()));
    ed.world.insert(e, Parent(parent));
    e
}

/// `n` rooms in a row along X, each a stream region 16 × 12 with a floor
/// (a static box body), a wall (a Collidable cube), a walker (a dynamic box
/// body running a script that counts its ticks) and a lamp (a scripted node).
/// A player tagged `player` with a box body stands in room 0.
fn world(tag: &str, n: usize) -> World {
    let dir = std::env::temp_dir().join(format!("floptle_regions_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
    floptle_vfs::write(
        dir.join("scripts/walker.lua"),
        "ticks = 0\nstarted = false\nfunction start(node) started = true end\nfunction fixedUpdate(node, dt) ticks = ticks + 1 end\n",
    )
    .unwrap();
    floptle_vfs::write(dir.join("scripts/lamp.lua"), "frames = 0\nfunction update(node, dt) frames = frames + 1 end\n").unwrap();
    let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
    ed.project.stream_regions = Some(floptle_scene::StreamRegionsDoc {
        near: [6.0, 6.0, 6.0],
        far: [10.0, 10.0, 10.0],
        linger: 0.5,
        ..Default::default()
    });

    let g = ed.world.spawn();
    ed.world.insert(g, Transform::IDENTITY);
    ed.world.insert(g, Matter::GravityVolume { mode: floptle_core::GravityMode::Down, strength: 9.81, radius: 1.0e6 });

    let mut rooms = Vec::new();
    let mut walkers = Vec::new();
    for i in 0..n {
        let room = ed.world.spawn();
        ed.world.insert(room, Transform::from_translation(DVec3::new(i as f64 * PITCH, 0.0, 0.0)));
        ed.world.insert(room, Name(format!("Room {i}")));
        ed.world.insert(room, StreamRegion { min: [-8.0, -6.0, -1.0], max: [8.0, 6.0, 1.0] });
        let floor = child(&mut ed, room, "Floor", DVec3::new(0.0, -5.5, 0.0));
        ed.world.insert(
            floor,
            RigidBody {
                kind: BodyKind::Box,
                mode: floptle_core::BodyMode::Static,
                half_extents: [8.0, 0.5, 1.0],
                two_d: true,
                ..Default::default()
            },
        );
        let wall = child(&mut ed, room, "Wall", DVec3::new(7.5, 0.0, 0.0));
        ed.world.insert(wall, Matter::Primitive { shape: floptle_core::Shape::Cube, color: [1.0; 3] });
        ed.world.get_mut::<Transform>(wall).unwrap().scale = Vec3::new(1.0, 10.0, 2.0) / (2.0 * crate::matter_catalog::PRIMITIVE_HALF);
        ed.world.insert(wall, Collidable);
        let walker = child(&mut ed, room, "Walker", DVec3::new(-3.0, -4.4, 0.0));
        ed.world.insert(walker, RigidBody { kind: BodyKind::Box, two_d: true, half_extents: [0.4, 0.5, 0.5], ..Default::default() });
        ed.world.insert(walker, Scripts(vec![inst("walker")]));
        walkers.push(walker);
        let lamp = child(&mut ed, room, "Lamp", DVec3::new(0.0, 3.0, 0.0));
        ed.world.insert(lamp, Scripts(vec![inst("lamp")]));
        rooms.push(room);
    }
    let player = ed.world.spawn();
    ed.world.insert(player, Transform { translation: DVec3::new(0.0, -4.4, 0.0), rotation: Quat::IDENTITY, scale: Vec3::ONE });
    ed.world.insert(player, Name("Player".into()));
    ed.world.insert(player, Tags(vec!["player".into()]));
    ed.world.insert(player, RigidBody { kind: BodyKind::Box, two_d: true, half_extents: [0.4, 0.5, 0.5], ..Default::default() });
    ed.toggle_play();
    assert!(ed.playing);
    World { ed, rooms, walkers, player, dir }
}

impl World {
    fn step(&mut self, n: usize) {
        for _ in 0..n {
            self.ed.play_step(DT, true);
            self.ed.drain_script_logs();
            assert!(self.ed.script_host.errors().is_empty(), "{:?}", self.ed.script_host.errors());
        }
    }

    fn on(&self, i: usize) -> bool {
        self.ed.world.get::<ChildrenOff>(self.rooms[i]).is_none()
    }

    fn counts(&self) -> floptle_core::profile::WorldCounts {
        self.ed.script_host.profile().borrow().world_counts()
    }

    fn ticks(&self, i: usize) -> Option<f64> {
        let env = self.ed.script_host.instance_env(self.walkers[i].index(), "walker")?;
        env.get::<Option<f64>>("ticks").ok().flatten()
    }
}

#[test]
fn far_rooms_are_off_from_the_first_frame_and_cost_nothing() {
    let mut w = world("first", 12);
    // Before a single frame ran: room 0 is on (the player stands in it), the
    // rooms beyond `near` are off, and nothing of theirs is in the sim.
    assert!(w.on(0));
    assert!(!w.on(1), "room 1 is 4 units beyond near (gap 12 > 6)");
    assert!(!w.on(11));
    let sim = w.ed.sim.as_ref().unwrap();
    let (bodies, live, _off, _asleep, _cl, parked) = sim.census();
    assert_eq!(bodies, 2, "only the player's and room 0's walker are bodies: a switched-off walker is never made");
    assert_eq!(live, 2);
    assert_eq!(parked, 11 * 2, "the other rooms' floors and walls are made and parked");
    w.step(30);
    assert!(w.ticks(0).is_some_and(|t| t > 0.0), "room 0's walker ticks");
    assert!(w.ticks(5).is_none(), "room 5's walker was never started");
    let c = w.counts();
    assert_eq!(c.regions, 12);
    assert_eq!(c.regions_on, 1);
    assert_eq!(c.scripts_on, 2, "room 0's walker and lamp");
    assert_eq!(c.bodies_live, 2);
}

#[test]
fn a_teleport_lands_on_a_floor_the_same_tick() {
    let mut w = world("teleport", 10);
    w.step(10);
    assert!(!w.on(7));
    // A script (or a door, a respawn) writes the player into room 7, which is
    // off, its floor parked: the tick's check switches it on before the step.
    let to = DVec3::new(7.0 * PITCH, -4.4, 0.0);
    w.ed.world.get_mut::<Transform>(w.player).unwrap().translation = to;
    if let Some(sim) = w.ed.sim.as_mut() {
        sim.set_body_position(w.player.index(), to);
    }
    w.step(1);
    assert!(w.on(7), "the room the player stands in is on");
    w.step(60);
    let y = floptle_core::world_transform(&w.ed.world, w.player).translation.y;
    assert!(y > -5.5, "the player stands on room 7's floor (its top at -5), not below it: y = {y:.2}");
    assert!(w.ticks(7).is_some_and(|t| t > 0.0), "room 7's walker started once its room came on");
    // Room 0 goes off after `linger`, and its walker keeps what it had.
    w.step(120);
    assert!(!w.on(0), "room 0 went off once the player had been far from it for linger");
    let kept = w.ticks(0);
    assert!(kept.is_some_and(|t| t > 0.0));
    w.step(30);
    assert_eq!(w.ticks(0), kept, "a switched-off room's script does not tick, and keeps its state");
}

#[test]
fn walking_switches_rooms_ahead_on_and_behind_off() {
    let mut w = world("walk", 8);
    w.step(5);
    // Carry the player along X at 20 units a second for three seconds.
    for f in 0..180 {
        let x = (f as f64) * PITCH / 60.0;
        let to = DVec3::new(x, -4.4, 0.0);
        w.ed.world.get_mut::<Transform>(w.player).unwrap().translation = to;
        if let Some(sim) = w.ed.sim.as_mut() {
            sim.set_body_position(w.player.index(), to);
        }
        w.step(1);
        let room = ((x + 8.0) / PITCH).floor() as usize;
        if (x - room as f64 * PITCH).abs() <= 8.0 {
            assert!(w.on(room.min(7)), "frame {f}: the room the player is in (room {room}) is on");
        }
    }
    assert!(!w.on(0), "the first room went off behind the player");
}

/// The rule: what a frame costs depends on what is near the players, not on
/// how big the world is. The same world with twice the rooms keeps every
/// per-frame count where it was, but for the region nodes themselves (one
/// switched-on node each, with nothing under it).
#[test]
fn doubling_the_world_keeps_the_frame_flat() {
    let mut small = world("small", 20);
    let mut big = world("big", 40);
    small.step(60);
    big.step(60);
    let (a, b) = (small.counts(), big.counts());
    assert_eq!(b.nodes, a.nodes * 2 - 2, "the big world has twice the rooms (and one player, one gravity)");
    assert_eq!(a.regions_on, b.regions_on);
    // The region nodes themselves stay on (a game keeps an index of its rooms), one node a
    // region; nothing under a switched-off one is counted.
    assert_eq!(a.nodes_on - a.regions, b.nodes_on - b.regions, "switched-on nodes besides the regions themselves");
    assert_eq!(a.mirror_copied - a.regions, b.mirror_copied - b.regions, "transforms the scripts' copy takes a pass");
    assert_eq!(a.scripts_on, b.scripts_on);
    assert_eq!(a.scripts_built, b.scripts_built, "script instances built");
    assert_eq!(a.bodies_live, b.bodies_live);
    assert_eq!(a.colliders_live, b.colliders_live, "static colliders in the sim");
    assert_eq!(b.colliders_parked, a.colliders_parked + 40, "the extra rooms' colliders are parked, not live");
}

/// **A body is there from its node's first tick, in a room switched on
/// between two ticks.** The frame's look switches rooms on; the physics heard
/// of it only at the next tick's step, after that tick's scripts had run, so
/// a walker met for the first time ran a `fixedUpdate` with no body:
/// `node.vel` nil. At an uneven 144 frames a second most frames run no tick,
/// and a game's enemies raised one after another (Fate of Scyrulia).
#[test]
fn a_body_is_there_from_the_first_tick_of_a_room_switched_on_between_ticks() {
    let mut w = world("firsttick", 8);
    floptle_vfs::write(
        w.dir.join("scripts/walker.lua"),
        "ticks = 0\nfunction fixedUpdate(node, dt)\n  ticks = ticks + 1\n  if node.vel == nil then error('a tick with no body') end\nend\n",
    )
    .unwrap();
    // Frames of 7 ms give or take 3, the way a 144 Hz display runs them.
    let mut seed = 7u32;
    let mut x = 0.0f64;
    let mut frames = 0;
    while x < 7.0 * PITCH {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let dt = (7.0 + ((seed >> 8) % 7) as f32 - 3.0) / 1000.0;
        x += 30.0 * f64::from(dt);
        let to = DVec3::new(x, -4.4, 0.0);
        w.ed.world.get_mut::<Transform>(w.player).unwrap().translation = to;
        if let Some(sim) = w.ed.sim.as_mut() {
            sim.set_body_position(w.player.index(), to);
        }
        w.ed.play_step(dt, true);
        w.ed.drain_script_logs();
        let errors = w.ed.script_host.errors();
        assert!(errors.is_empty(), "frame {frames}, x {x:.1}: {errors:?}");
        frames += 1;
    }
    let met = (1..8).filter(|&i| w.ticks(i).is_some_and(|t| t > 0.0)).count();
    assert!(met >= 6, "the walk met {met} rooms' walkers: the test proves nothing");
}
