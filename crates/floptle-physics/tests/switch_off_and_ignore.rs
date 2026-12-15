//! A switched-off node leaves the simulation with its body, and two named
//! movers can be told to pass through each other.

use floptle_core::math::{DVec3, Vec3};
use floptle_core::{BodyKind, Disabled, Parent, RigidBody, Transform, World};
use floptle_physics::{GravityField, Sim};

const DT: f32 = 1.0 / 60.0;

fn ball(ecs: &mut World, at: DVec3, gravity: bool) -> floptle_core::Entity {
    let e = ecs.spawn();
    ecs.insert(e, Transform::from_translation(at));
    ecs.insert(e, RigidBody { gravity, radius: 0.5, ..Default::default() });
    e
}

/// A one-part assembly: a 2 m crate.
fn crate_assembly(ecs: &mut World, at: DVec3) -> floptle_core::Entity {
    let root = ecs.spawn();
    ecs.insert(root, Transform::from_translation(at));
    ecs.insert(root, RigidBody { assembly: true, gravity: false, mass: 10.0, ..Default::default() });
    let part = ecs.spawn();
    ecs.insert(part, Transform::default());
    ecs.insert(part, Parent(root));
    ecs.insert(
        part,
        RigidBody { kind: BodyKind::Box, half_extents: [1.0, 1.0, 1.0], mass: 10.0, ..Default::default() },
    );
    root
}

fn build(ecs: &World, g: f32) -> Sim {
    Sim::build_layered(
        ecs,
        &[],
        GravityField::uniform(Vec3::new(0.0, -g, 0.0)),
        DVec3::ZERO,
        floptle_core::Layers::default(),
    )
}

fn crate_pos(sim: &Sim, root: floptle_core::Entity) -> DVec3 {
    sim.compound_positions().into_iter().find(|(e, _)| *e == root.index()).expect("the crate's compound").1
}

fn off(ecs: &World) -> impl Fn(u32) -> bool + '_ {
    move |eid| {
        ecs.entity_with::<Transform>(eid).is_some_and(|e| floptle_core::is_disabled(ecs, e))
    }
}

#[test]
fn a_falling_body_switched_off_mid_air_stops_and_resumes_when_switched_on() {
    let mut ecs = World::default();
    let b = ball(&mut ecs, DVec3::new(0.0, 50.0, 0.0), true);
    let mut sim = build(&ecs, 10.0);
    for _ in 0..30 {
        sim.step_tick(DT, None);
    }
    let falling = sim.body_snapshot(b.index()).unwrap();
    assert!(falling.vel.y < -1.0, "the ball should be falling, vel {:?}", falling.vel);

    ecs.insert(b, Disabled);
    assert!(sim.sync_switched_off(off(&ecs)));
    for _ in 0..60 {
        sim.step_tick(DT, None);
    }
    let held = sim.body_snapshot(b.index()).unwrap();
    assert_eq!(held.pos, falling.pos, "a switched-off body moved");

    ecs.remove::<Disabled>(b);
    assert!(sim.sync_switched_off(off(&ecs)));
    for _ in 0..10 {
        sim.step_tick(DT, None);
    }
    let resumed = sim.body_snapshot(b.index()).unwrap();
    assert!(resumed.pos.y < held.pos.y - 0.5, "switched back on, it should fall again: {} -> {}", held.pos.y, resumed.pos.y);
}

#[test]
fn a_mover_passes_through_where_a_switched_off_body_was() {
    // The crate drifts through the ball's spot. With the ball on it is pushed
    // off its line; with the ball switched off it is not.
    let run = |switch_off: bool| {
        let mut ecs = World::default();
        let b = ball(&mut ecs, DVec3::new(0.0, 0.0, 0.0), false);
        let c = crate_assembly(&mut ecs, DVec3::new(-6.0, 0.4, 0.0));
        let mut sim = build(&ecs, 0.0);
        sim.set_compound_velocity(c.index(), Vec3::new(4.0, 0.0, 0.0));
        if switch_off {
            ecs.insert(b, Disabled);
            sim.sync_switched_off(off(&ecs));
        }
        for _ in 0..180 {
            sim.step_tick(DT, None);
        }
        crate_pos(&sim, c)
    };
    let blocked = run(false);
    let through = run(true);
    assert!(through.x > 5.0, "the crate should have crossed the empty spot, x {}", through.x);
    assert!((through.y - 0.4).abs() < 1e-3, "nothing should have nudged it, y {}", through.y);
    assert!(
        (blocked - through).length() > 0.2,
        "the control: an active ball must change the crate's path ({blocked:?} vs {through:?})"
    );
}

#[test]
fn a_body_that_starts_switched_off_is_simulated_once_switched_on() {
    let mut ecs = World::default();
    let b = ball(&mut ecs, DVec3::new(0.0, 50.0, 0.0), true);
    ecs.insert(b, Disabled);
    let mut sim = build(&ecs, 10.0);
    assert!(sim.body_snapshot(b.index()).is_none(), "built switched off, it has no body");
    ecs.remove::<Disabled>(b);
    sim.sync_switched_off(off(&ecs));
    sim.adopt_switched_on(&ecs);
    for _ in 0..30 {
        sim.step_tick(DT, None);
    }
    let s = sim.body_snapshot(b.index()).expect("switched on, it has a body");
    assert!(s.pos.y < 49.0, "and it falls, y {}", s.pos.y);
}

#[test]
fn an_ignored_pair_overlaps_untouched_until_its_time_runs_out() {
    // A ball sitting inside a crate. Ignored, neither moves; once the second
    // runs out, the pair pass pushes them apart.
    let mut ecs = World::default();
    let b = ball(&mut ecs, DVec3::new(0.3, 0.0, 0.0), false);
    let c = crate_assembly(&mut ecs, DVec3::ZERO);
    let mut sim = build(&ecs, 0.0);
    // A part of the assembly stands for the whole of it.
    let part = ecs.query::<Parent>().find(|(_, p)| p.0 == c).unwrap().0;
    assert!(sim.ignore_pair(b.index(), part.index(), Some(1.0)));
    let start = crate_pos(&sim, c);
    let ball_start = sim.body_snapshot(b.index()).unwrap().pos;
    for _ in 0..50 {
        sim.step_tick(DT, None);
    }
    assert_eq!(crate_pos(&sim, c), start, "an ignored pair pushed the crate");
    assert_eq!(sim.body_snapshot(b.index()).unwrap().pos, ball_start, "an ignored pair pushed the ball");
    for _ in 0..30 {
        sim.step_tick(DT, None);
    }
    assert!((crate_pos(&sim, c) - start).length() > 0.05, "after a second the pair should collide again");
}

#[test]
fn ignoring_a_node_with_no_body_changes_nothing_and_says_so() {
    let mut ecs = World::default();
    let b = ball(&mut ecs, DVec3::ZERO, false);
    let plain = ecs.spawn();
    ecs.insert(plain, Transform::default());
    let mut sim = build(&ecs, 0.0);
    assert!(!sim.ignore_pair(b.index(), plain.index(), None));
    assert!(sim.world.ignored_pairs.is_empty());
}

/// **A switched-off collider rides its world while it is away.** A floor on
/// a world moving on its rails, switched off and back on: it comes back where
/// the world is, carried every way the rails carry it (the sim's frame riding
/// it, or its owner shifted), not where the world was when it left. Parked,
/// it was skipped by every carry and came back offset by the world's travel:
/// a player who stepped outside a lab and back walked through its floor.
#[test]
fn a_switched_off_collider_rides_its_world_while_it_is_away() {
    for ride in [true, false] {
        let mut ecs = World::default();
        let floor = ecs.spawn();
        ecs.insert(floor, Transform::from_translation(DVec3::new(0.0, -1.0, 0.0)));
        ecs.insert(floor, RigidBody { kind: BodyKind::Box, mode: floptle_core::BodyMode::Static, half_extents: [10.0, 1.0, 10.0], ..Default::default() });
        let mut sim = build(&ecs, 10.0);
        let at = |sim: &Sim| sim.world.colliders().iter().find(|c| c.eid == Some(floor.index())).map(|c| c.anchor);
        let start = at(&sim).expect("the floor's collider");
        let step = DVec3::new(4.1, 0.6, -4.05);
        let carry = |sim: &mut Sim| {
            if ride {
                sim.ride_frame(step, &[floor.index()]);
            } else {
                sim.shift_statics_by(&std::collections::HashMap::from([(floor.index(), step)]));
            }
        };
        carry(&mut sim);
        ecs.insert(floor, Disabled);
        assert!(sim.sync_parked_colliders(off(&ecs)));
        assert_eq!(at(&sim), None, "the fixture: a switched-off floor is out of the world");
        for _ in 0..3 {
            carry(&mut sim);
        }
        ecs.remove::<Disabled>(floor);
        assert!(sim.sync_parked_colliders(off(&ecs)));
        let back = at(&sim).expect("the floor is back");
        let want = start + step * 4.0;
        assert!((back - want).length() < 1e-6, "carried by {}: the floor came back at {back:?}, its world is at {want:?}", if ride { "the ride" } else { "a shift" });
    }
}

/// A kinematic box swept through a dynamic one, ignored or not: how far the
/// dynamic box ends up from where it started.
fn kinematic_sweep(ignore: bool) -> f64 {
    let mut ecs = World::default();
    let mover = ecs.spawn();
    ecs.insert(mover, Transform::from_translation(DVec3::new(-3.0, 0.0, 0.0)));
    ecs.insert(
        mover,
        RigidBody {
            kind: BodyKind::Box,
            mode: floptle_core::BodyMode::Kinematic,
            half_extents: [0.5, 0.5, 0.5],
            gravity: false,
            ..Default::default()
        },
    );
    let pushed = ecs.spawn();
    ecs.insert(pushed, Transform::from_translation(DVec3::ZERO));
    ecs.insert(
        pushed,
        RigidBody { kind: BodyKind::Box, half_extents: [0.5, 0.5, 0.5], gravity: false, ..Default::default() },
    );
    let mut sim = build(&ecs, 0.0);
    if ignore {
        assert!(sim.ignore_pair(mover.index(), pushed.index(), None));
    }
    let start = sim.body_snapshot(pushed.index()).unwrap().pos;
    for i in 0..60 {
        let x = -3.0 + 6.0 * (i + 1) as f64 / 60.0;
        ecs.insert(mover, Transform::from_translation(DVec3::new(x, 0.0, 0.0)));
        sim.sync_dynamic_params(&ecs);
        sim.step_tick(DT, None);
    }
    (sim.body_snapshot(pushed.index()).unwrap().pos - start).length()
}

/// **A kinematic body passes through a dynamic one it ignores.** Kinematic
/// bodies push dynamic ones as moving geometry, not in the pair pass, so
/// `ignore_pair` was asked only there and a kinematic boss swept its player
/// through the arena wall. The same sweep without the ignore pushes, so the
/// test can tell.
#[test]
fn a_kinematic_body_passes_through_a_dynamic_body_it_ignores() {
    let shoved = kinematic_sweep(false);
    assert!(shoved > 1.0, "the sweep should push a body it does not ignore (moved {shoved:.3})");
    let ignored = kinematic_sweep(true);
    assert!(ignored < 1e-3, "an ignored kinematic body pushed the dynamic one {ignored:.3} m");
}
