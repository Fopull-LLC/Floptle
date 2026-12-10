//! **What `fixedUpdate` moves is drawn as smoothly as a dynamic body.**
//! At 60 Hz ticks and 65 fps, a kinematic walker a script moves in
//! `fixedUpdate` was drawn at its node pose: still on one frame in thirteen,
//! a whole tick's step on the rest, a stutter on the frame/tick beat. A robot
//! arm's links did the same. Now every node the fixed step writes is drawn
//! between its last two tick poses, by the fraction the bodies use, while
//! `update` and `fixedUpdate` keep reading the tick's own pose.

use floptle_core::FixedTimestep;

const SPEED: f64 = 1.4; // a walk: 2.3 cm a tick at 60 Hz
const LINK_SPEED: f64 = 0.6;
const TELEPORT_TICK: u32 = 40;
const FRAME: f32 = 1.0 / 65.0;
const STEP: f64 = 1.0 / 60.0;

#[derive(Default, Debug)]
struct Run {
    /// Each tick: (tick number, node.x at entry, time).
    fixed: Vec<(u32, f64, f64)>,
    /// Each frame: node.x as `update` read it.
    upd: Vec<f64>,
    /// Each frame: (node.x drawn, tickAlpha, tickTime, ticks run so far).
    late: Vec<(f64, f64, f64, usize)>,
    /// Each frame: the arm link's local x as drawn.
    link: Vec<f64>,
}

fn play(tag: &str, frames: usize, snap: bool) -> Run {
    let d = std::env::temp_dir().join(format!("floptle_tick_blend_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("scenes")).unwrap();
    std::fs::create_dir_all(d.join("scripts")).unwrap();
    std::fs::write(d.join("project.ron"), "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))").unwrap();
    let teleport = if snap { "node.x = 100\n node:snap()" } else { "node.x = 100" };
    std::fs::write(
        d.join("scripts/walker.lua"),
        format!(
            "local n = 0\n\
             function fixedUpdate(node, dt)\n\
               n = n + 1\n\
               log(string.format('FIX %d %.12f %.12f', n, node.x, time))\n\
               if n == {TELEPORT_TICK} then\n {teleport}\n else node.x = node.x + {SPEED} * dt end\n\
             end\n\
             function update(node, dt) log(string.format('UPD %.12f', node.x)) end\n\
             function lateUpdate(node, dt)\n\
               log(string.format('LATE %.12f %.12f %.12f', node.x, tickAlpha, tickTime))\n\
             end\n"
        ),
    )
    .unwrap();
    std::fs::write(
        d.join("scripts/link.lua"),
        format!(
            "function fixedUpdate(node, dt) node.x = node.x + {LINK_SPEED} * dt end\n\
             function lateUpdate(node, dt) log(string.format('LINK %.12f', node.x)) end\n"
        ),
    )
    .unwrap();
    std::fs::write(
        d.join("scenes/first.ron"),
        "(name: \"s\", nodes: [\
         (name: \"Walker\", scripts: [(kind: \"walker\")], matter: Empty,\
          rigidbody: Some((mode: Kinematic, boxed: true, half_extents: (0.3, 0.9, 0.3), gravity: false))),\
         (name: \"Arm\", transform: (translation: (5.0, 0.0, 0.0)), matter: Empty),\
         (name: \"Link\", parent: Some(1), scripts: [(kind: \"link\")], matter: Empty)])",
    )
    .unwrap();
    let mut ed = crate::Editor::default();
    ed.open_project(d.clone());
    ed.game_tick = FixedTimestep::new(60.0);
    ed.toggle_play();
    assert!(ed.playing, "{tag}: did not enter play");
    let mut run = Run::default();
    for _ in 0..frames {
        ed.play_step(FRAME, true);
        ed.drain_script_logs();
        for e in ed.console.entries.drain(..) {
            let v: Vec<f64> = e.msg.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
            if e.msg.starts_with("FIX ") {
                run.fixed.push((v[0] as u32, v[1], v[2]));
            } else if e.msg.starts_with("UPD ") {
                run.upd.push(v[0]);
            } else if e.msg.starts_with("LATE ") {
                run.late.push((v[0], v[1], v[2], run.fixed.len()));
            } else if e.msg.starts_with("LINK ") {
                run.link.push(v[0]);
            }
        }
    }
    assert!(ed.script_host.errors().is_empty(), "{tag}: {:?}", ed.script_host.errors());
    let _ = std::fs::remove_dir_all(&d);
    assert_eq!(run.late.len(), frames, "{tag}: a frame logged no lateUpdate");
    run
}

/// **A kinematic walker and an arm's link glide at the frame rate.** Every
/// drawn frame advances by the speed times the frame, never 0 and never a
/// whole tick's step; the link, a child posed in its parent's frame, too.
#[test]
fn what_fixed_update_moves_is_drawn_between_ticks() {
    let run = play("glide", 36, true);
    // From the third frame on there is a tick behind every frame, and the
    // teleport is many frames away.
    let want = SPEED * FRAME as f64;
    for (i, w) in run.late.windows(2).enumerate().skip(2) {
        let step = w[1].0 - w[0].0;
        assert!(
            (step - want).abs() < 1e-4,
            "frame {}: the walker was drawn {:.5} m on (want {want:.5} m a frame): it steps with the ticks",
            i + 1,
            step
        );
    }
    let want = LINK_SPEED * FRAME as f64;
    for (i, w) in run.link.windows(2).enumerate().skip(2) {
        let step = w[1] - w[0];
        assert!(
            (step - want).abs() < 1e-4,
            "frame {}: the arm link was drawn {step:.5} on in its parent's frame (want {want:.5}): it steps with the ticks",
            i + 1
        );
    }
}

/// **Scripts keep reading the simulated pose.** `update` and `fixedUpdate`
/// read whole ticks of walking, so a script that builds on `node.x` never
/// loses ground to the blend; `lateUpdate` reads the drawn pose, which is the
/// last tick's span at `tickAlpha`; and `tickTime` is the last tick's `time`.
#[test]
fn scripts_read_the_tick_pose_and_the_tick_clock() {
    let run = play("reads", 36, true);
    let tick_step = SPEED * STEP;
    assert!(run.fixed.len() < TELEPORT_TICK as usize, "the run reached the teleport");
    for (n, x, _) in &run.fixed {
        let want = (*n as f64 - 1.0) * tick_step;
        // `dt` is an f32 sixtieth: a nanometre a tick of rounding, nothing like
        // the centimetres a drawn pose would be off by.
        assert!((x - want).abs() < 1e-6, "tick {n}: fixedUpdate read x = {x}, the tick pose is {want}: it built on a drawn pose");
    }
    for (i, x) in run.upd.iter().enumerate() {
        let k = x / tick_step;
        assert!((k - k.round()).abs() < 1e-3, "frame {i}: update read x = {x}, between two tick poses: the drawn pose leaked into update");
    }
    for (i, &(drawn, alpha, tick_time, ticks)) in run.late.iter().enumerate().skip(2) {
        let (_, entry, time) = run.fixed[ticks - 1];
        let (from, to) = (entry, entry + tick_step);
        let want = from + (to - from) * alpha;
        assert!((0.0..=1.0).contains(&alpha), "frame {i}: tickAlpha {alpha}");
        assert!((drawn - want).abs() < 1e-6, "frame {i}: drawn {drawn}, the last tick's span at tickAlpha {alpha} is {want}");
        assert!((tick_time - time).abs() < 1e-6, "frame {i}: tickTime {tick_time}, the last tick ran at time {time}");
    }
}

/// **A teleport snaps.** The tick that moves the walker a hundred metres
/// calls `node:snap()`, and no frame draws it anywhere along the way; the
/// glide picks up again from the new place on the next tick.
#[test]
fn a_snapped_teleport_never_glides() {
    let run = play("snap", 60, true);
    let tick_step = SPEED * STEP;
    let before_max = TELEPORT_TICK as f64 * tick_step;
    let mut after = 0;
    for (i, &(x, ..)) in run.late.iter().enumerate() {
        assert!(x <= before_max + 1e-6 || x >= 100.0 - 1e-9, "frame {i}: the walker was drawn at x = {x}, partway to its teleport");
        after += usize::from(x >= 100.0);
    }
    assert!(after > 5, "the teleport never happened in the run: {after} frames after it");
    // Unsnapped, the same teleport is a fast move and glides: the snap is
    // what made the difference, not the distance.
    let glide = play("nosnap", 60, false);
    assert!(
        glide.late.iter().any(|&(x, ..)| x > before_max + 1e-3 && x < 100.0 - 1e-3),
        "without node:snap() the teleport was drawn snapped too: the snap test proves nothing"
    );
}

/// **A node placed beside a moving planet in `fixedUpdate` is drawn on it.**
/// A planet orbiting at 87 m/s moves 1.45 m a tick and is drawn where the
/// tick left it. Three nodes are placed at a fixed offset from it every tick:
/// a top-level kinematic body (the body's own carry settles its frame), a
/// top-level prop with no body (it rides the sphere of influence it is in),
/// and a hand under a turned, scaled rig that is not a celestial (the carry
/// in the rig's frame). Blending each from where the planet *was* drew them
/// up to a tick's carry behind it, a jolt that changed every frame. Over a
/// frame clock running 0 to 6 ticks a frame, each holds its offset from the
/// drawn planet.
#[test]
fn a_node_placed_beside_a_moving_planet_is_drawn_on_it_at_every_alpha() {
    use floptle_core::math::{DVec3, Quat, Vec3};
    use floptle_core::{BodyMode, CelestialBody, Matter, Name, Parent, RigidBody, ScriptInst, Scripts, Transform};
    let dir = std::env::temp_dir().join(format!("floptle-tick-blend-planet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    let place = |name: &str, body: &str| {
        std::fs::write(
            dir.join(format!("scripts/{name}.lua")),
            format!("function fixedUpdate(node, dt)\n local h = find('Home')\n {body}\nend\n"),
        )
        .unwrap();
    };
    place("crew", "node.x = h.x + 20; node.y = h.y + 60; node.z = h.z");
    place("prop", "node.x = h.x - 20; node.y = h.y + 60; node.z = h.z");
    // The rig turns +x to -z and doubles: world (h + (0, 60, 20)) is local
    // (-(h.z + 20) / 2, (h.y + 60) / 2, h.x / 2).
    place("hand", "node.x = -(h.z + 20) / 2; node.y = (h.y + 60) / 2; node.z = h.x / 2");
    let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
    let spawn = |ed: &mut crate::Editor, name: &str, at: DVec3| {
        let e = ed.world.spawn();
        ed.world.insert(e, Name(name.into()));
        ed.world.insert(e, Transform { translation: at, ..Transform::IDENTITY });
        e
    };
    let script = |ed: &mut crate::Editor, e, kind: &str| {
        ed.world.insert(e, Matter::Empty);
        ed.world.insert(
            e,
            Scripts(vec![ScriptInst { kind: kind.into(), enabled: true, params: Vec::new(), refs: Vec::new(), strs: Vec::new(), pinned_bools: None }]),
        );
    };
    let sun = spawn(&mut ed, "Sun", DVec3::ZERO);
    ed.world.insert(sun, CelestialBody { mu: 3.78e7, ..Default::default() });
    let home = spawn(&mut ed, "Home", DVec3::new(5000.0, 0.0, 0.0));
    ed.world.insert(home, CelestialBody { parent: "Sun".into(), a: 5000.0, mu: 1.0e4, soi: 500.0, ..Default::default() });
    let crew = spawn(&mut ed, "Crew", DVec3::new(5020.0, 60.0, 0.0));
    script(&mut ed, crew, "crew");
    ed.world.insert(crew, RigidBody { mode: BodyMode::Kinematic, half_extents: [0.3, 0.9, 0.3], gravity: false, ..Default::default() });
    let prop = spawn(&mut ed, "Prop", DVec3::new(4980.0, 60.0, 0.0));
    script(&mut ed, prop, "prop");
    let rig = ed.world.spawn();
    ed.world.insert(rig, Name("Rig".into()));
    ed.world.insert(
        rig,
        Transform { translation: DVec3::ZERO, rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2), scale: Vec3::splat(2.0) },
    );
    let hand = spawn(&mut ed, "Hand", DVec3::ZERO);
    ed.world.insert(hand, Parent(rig));
    script(&mut ed, hand, "hand");
    ed.toggle_play();
    assert!(ed.playing, "did not enter play");
    let want = [(crew, DVec3::new(20.0, 60.0, 0.0)), (prop, DVec3::new(-20.0, 60.0, 0.0)), (hand, DVec3::new(0.0, 60.0, 20.0))];
    const JITTERY: [f32; 10] = [0.005, 0.016, 0.03, 0.008, 0.1, 0.0167, 0.004, 0.02, 0.033, 0.011];
    let mut worst = [0.0f64; 3];
    let mut start = None;
    for k in 0..240 {
        ed.play_step(JITTERY[k % JITTERY.len()], true);
        assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
        let at = floptle_core::world_transform(&ed.world, home).translation;
        start.get_or_insert(at);
        if k < 10 {
            continue;
        }
        for (i, (e, off)) in want.iter().enumerate() {
            let got = floptle_core::world_transform(&ed.world, *e).translation - at;
            worst[i] = worst[i].max((got - *off).length());
        }
    }
    let travelled = (floptle_core::world_transform(&ed.world, home).translation - start.unwrap()).length();
    assert!(travelled > 100.0, "the planet should have moved: {travelled:.1} m");
    let _ = std::fs::remove_dir_all(&dir);
    for (name, w) in ["the kinematic body", "the prop", "the hand under a rig"].iter().zip(worst) {
        assert!(w < 0.01, "{name} was drawn up to {w:.3} m off its place on the drawn planet");
    }
}
