//! What a movement controller reads and writes: the capsule's feet report,
//! the oriented shape queries and the batched sweep, world axes after a turn
//! in the same hook, and the input interval.

use super::*;

/// A fresh scripts folder for one test, named for it.
fn scripts_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("floptle-move-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run `body` as one script's `update` once, and hand back what it logged.
fn logs_of(host: &mut ScriptHost, world: &mut World, dir: &Path) -> Vec<String> {
    host.run(world, dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    host.drain_logs().into_iter().map(|l| l.msg).collect()
}

fn post(x: f32, half: glam::Vec3) -> floptle_physics::AnchoredCollider {
    floptle_physics::AnchoredCollider::world(Box::new(floptle_physics::BoxShape::new(
        glam::Vec3::new(x, 0.0, 0.0),
        half,
        glam::Quat::IDENTITY,
    )))
}

/// The feet report reads straight off the body bridge, the skip queues one
/// tick for the sim, and the switch is a live RigidBody field.
#[test]
fn a_script_reads_the_feet_and_skips_or_switches_the_snap() {
    let dir = scripts_dir("feet");
    write_script(
        &dir,
        "walker",
        concat!(
            "function update(node, dt)\n",
            "  log(string.format('%.3f %s', node.snapDelta, tostring(node.snapStep)))\n",
            "  node.skipGroundSnap = true\n",
            "  local rb = node:getcomponent('RigidBody')\n",
            "  log('snap ' .. rb.groundSnap)\n",
            "  rb.groundSnap = false\n",
            "  log('bad ' .. tostring(pcall(function() node.skipGroundSnap = 3 end)))\n",
            "end\n",
        ),
    );
    let (mut world, e) = world_with_script("walker");
    world.insert(e, RigidBody { kind: floptle_core::BodyKind::Capsule, ..Default::default() });
    let mut host = ScriptHost::new();
    host.set_bodies(HashMap::from([(
        e.index(),
        BodyState { grounded: true, snap_delta: -0.2, snap_step: true, ..Default::default() },
    )]));
    let said = logs_of(&mut host, &mut world, &dir);
    assert_eq!(said.first().map(String::as_str), Some("-0.200 true"), "{said:?}");
    assert!(said.iter().any(|m| m == "snap 1"), "a capsule snaps by default: {said:?}");
    assert!(said.iter().any(|m| m == "bad false"), "a number is refused: {said:?}");
    assert!(host.take_body_snap_skips().contains(&e.index()), "the skip is queued for the sim");
    assert!(host.take_body_snap_skips().is_empty(), "and drained once");
    assert!(!world.get::<RigidBody>(e).unwrap().ground_snap, "rb.groundSnap = false switched it off");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The two-point capsulecast is told from the upright one by its fourth
/// argument, and both answer: the upright form exactly as it always has.
#[test]
fn capsulecast_takes_two_points_and_still_takes_the_upright_form() {
    let dir = scripts_dir("capsule");
    write_script(
        &dir,
        "prone",
        concat!(
            "function update(node, dt)\n",
            "  local up = capsulecast(vec3(0, 2, 0), vec3(0, -1, 0), 0.2, 1.0, 5)\n",
            "  log('upright ' .. tostring(up))\n",
            "  local lying = capsulecast(vec3(-1, 2, 0), vec3(1, 2, 0), 0.2, vec3(0, -1, 0), 5)\n",
            "  log(string.format('lying %.2f %.2f', lying.distance, lying.ny))\n",
            "  log('room ' .. #overlapCapsule(vec3(-1, 0.2, 0), vec3(1, 0.2, 0), 0.2))\n",
            "  log('clear ' .. #overlapCapsule(vec3(-1, 0.4, 0), vec3(1, 0.4, 0), 0.2))\n",
            "  log('bad ' .. tostring(pcall(capsulecast, vec3(0,0,0), vec3(1,0,0), 0.2, vec3(0,-1,0))))\n",
            "end\n",
        ),
    );
    let (mut world, _) = world_with_script("prone");
    let mut host = ScriptHost::new();
    // A post off to the side of the upright capsule's line, under the lying one.
    host.set_colliders(vec![post(0.8, glam::Vec3::new(0.05, 0.05, 1.0))], glam::DVec3::ZERO);
    let said = logs_of(&mut host, &mut world, &dir);
    assert!(said.iter().any(|m| m == "upright nil"), "nothing under the upright capsule: {said:?}");
    assert!(said.iter().any(|m| m == "lying 1.75 1.00"), "the lying capsule lands on the post: {said:?}");
    assert!(said.iter().any(|m| m == "room 1"), "a capsule lying on the post overlaps it: {said:?}");
    assert!(said.iter().any(|m| m == "clear 0"), "one above it does not: {said:?}");
    assert!(said.iter().any(|m| m == "bad false"), "a two-point cast without max is refused: {said:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A 3D box is turned by a node, by axes, or not at all; the 2D forms still
/// answer as they did.
#[test]
fn boxcast_and_overlap_box_take_a_turned_3d_box_beside_the_2d_one() {
    let dir = scripts_dir("box");
    write_script(
        &dir,
        "crate",
        concat!(
            "function update(node, dt)\n",
            "  local h = vec3(0.5, 0.5, 0.5)\n",
            "  local function d(r) return string.format('%.2f', boxcast(vec3(0, 3, 0), vec3(0, -1, 0), h, r, 10).distance) end\n",
            "  log('square ' .. d(nil))\n",
            "  log('node ' .. d(find('Tilt')))\n",
            "  log('axes ' .. d({ up = vec3(1, 1, 0) }))\n",
            "  log('flat2d ' .. string.format('%.1f', boxcast(vec3(0, 3, 0), vec3(0, -1, 0), 0.5, 0.5, 10).distance))\n",
            "  log('in ' .. #overlapBox(vec3(0, 0.6, 0), h, find('Tilt')) .. ' ' .. #overlapBox(vec3(0, 0.6, 0), h, nil))\n",
            "  log('in2d ' .. #overlapBox(vec3(0, 0.4, 0), 0.5, 0.5))\n",
            "  log('bad ' .. tostring(pcall(boxcast, vec3(0,0,0), vec3(1,0,0), h, 5, 10)))\n",
            "end\n",
        ),
    );
    let (mut world, _) = world_with_script("crate");
    let tilt = world.spawn();
    world.insert(tilt, Transform { rotation: glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_4), ..Transform::IDENTITY });
    world.insert(tilt, floptle_core::Name("Tilt".into()));
    let mut host = ScriptHost::new();
    host.set_colliders(
        vec![floptle_physics::AnchoredCollider::world(Box::new(floptle_physics::Plane::ground(0.0)))],
        glam::DVec3::ZERO,
    );
    let said = logs_of(&mut host, &mut world, &dir);
    assert!(said.iter().any(|m| m == "square 2.50"), "face first: {said:?}");
    assert!(said.iter().any(|m| m == "node 2.29"), "turned by the node, corner first: {said:?}");
    assert!(said.iter().any(|m| m == "axes 2.29"), "turned by its up axis, corner first: {said:?}");
    assert!(said.iter().any(|m| m == "flat2d 2.5"), "the 2D box sweeps as it did: {said:?}");
    assert!(said.iter().any(|m| m == "in 1 0"), "the turned box's corner is in the floor, the square one clears it: {said:?}");
    assert!(said.iter().any(|m| m == "in2d 1"), "the 2D overlap still answers: {said:?}");
    assert!(said.iter().any(|m| m == "bad false"), "a number for rot is refused: {said:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `spherecastMany` answers each sweep exactly as `spherecast` would, in
/// order, with `false` for a miss, and refuses lists that do not pair up.
#[test]
fn spherecast_many_answers_each_sweep_as_spherecast_does() {
    let dir = scripts_dir("many");
    write_script(
        &dir,
        "probe",
        concat!(
            "function update(node, dt)\n",
            "  local os = { vec3(0, 2, 0), vec3(3, 2, 0), vec3(-3, 2, 0), vec3(0, 2, 0) }\n",
            "  local ds = { vec3(0, -1, 0), vec3(0, -1, 0), vec3(0, 1, 0), vec3(1, 0, 0) }\n",
            "  local radii = { 0.25, 0.5, 0.25, 0.25 }\n",
            "  local hits = spherecastMany(os, ds, radii, 10)\n",
            "  log('n ' .. #hits)\n",
            "  for i = 1, #os do\n",
            "    local one = spherecast(os[i], ds[i], radii[i], 10)\n",
            "    local many = hits[i]\n",
            "    if one then\n",
            "      log(string.format('%d %.4f %.4f', i, one.distance, many.distance))\n",
            "    else\n",
            "      log(i .. ' miss ' .. tostring(many))\n",
            "    end\n",
            "  end\n",
            "  local flat = spherecastMany({ 0, 2, 0 }, { 0, -1, 0 }, 0.25, { 1 })\n",
            "  log('short ' .. tostring(flat[1]))\n",
            "  log('bad ' .. tostring(pcall(spherecastMany, { vec3(0,0,0) }, {}, 0.2, 5)))\n",
            "end\n",
        ),
    );
    let (mut world, _) = world_with_script("probe");
    let mut host = ScriptHost::new();
    host.set_colliders(
        vec![
            floptle_physics::AnchoredCollider::world(Box::new(floptle_physics::Plane::ground(0.0))),
            post(3.0, glam::Vec3::new(0.5, 0.5, 0.5)),
        ],
        glam::DVec3::ZERO,
    );
    let said = logs_of(&mut host, &mut world, &dir);
    assert!(said.iter().any(|m| m == "n 4"), "one entry per sweep: {said:?}");
    for i in 1..=2 {
        let row = said.iter().find(|m| m.starts_with(&format!("{i} "))).unwrap_or_else(|| panic!("row {i}: {said:?}"));
        let v: Vec<&str> = row.split(' ').collect();
        assert_eq!(v[1], v[2], "sweep {i} answers as spherecast does: {row}");
    }
    assert!(said.iter().any(|m| m == "3 miss false"), "a miss is false: {said:?}");
    assert!(said.iter().any(|m| m == "4 miss false"), "along the floor, nothing: {said:?}");
    assert!(said.iter().any(|m| m == "short false"), "per-sweep maxes, flat lists: {said:?}");
    assert!(said.iter().any(|m| m == "bad false"), "unpaired lists are refused: {said:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A turn written in a hook is in every world read made after it in the same
/// hook: the node's own world axes, its local facing, and the axes of a
/// child, which composes through it.
#[test]
fn world_axes_read_after_a_turn_in_the_same_hook_face_the_new_way() {
    let dir = scripts_dir("axes");
    write_script(
        &dir,
        "aim",
        concat!(
            "local function v(a) return string.format('%.2f,%.2f,%.2f', a.x, a.y, a.z) end\n",
            "function update(node, dt)\n",
            "  node:lookAt(vec3(10, 0, 0))\n",
            "  log('fwd ' .. v(node:worldForward()) .. ' local ' .. v(node.forward))\n",
            "  log('child ' .. v(find('Cam'):worldForward()))\n",
            "  log('self ' .. v(find('Me'):worldForward()))\n",
            "  node.yaw = math.pi\n",
            "  log('right ' .. v(node:worldRight()))\n",
            "  node.pos = vec3(0, 0, 4)\n",
            "  log('childpos ' .. string.format('%.2f', find('Cam').worldZ))\n",
            "end\n",
        ),
    );
    let (mut world, e) = world_with_script("aim");
    world.insert(e, floptle_core::Name("Me".into()));
    let cam = world.spawn();
    world.insert(cam, Transform::IDENTITY);
    world.insert(cam, floptle_core::Name("Cam".into()));
    world.insert(cam, floptle_core::Parent(e));
    let mut host = ScriptHost::new();
    let said = logs_of(&mut host, &mut world, &dir);
    assert!(said.iter().any(|m| m == "fwd 1.00,0.00,0.00 local 1.00,0.00,-0.00" || m == "fwd 1.00,0.00,0.00 local 1.00,0.00,0.00"), "the node's own axes: {said:?}");
    assert!(said.iter().any(|m| m == "child 1.00,0.00,0.00" || m == "child 1.00,0.00,-0.00"), "a child turns with it: {said:?}");
    assert!(said.iter().any(|m| m == "self 1.00,0.00,0.00" || m == "self 1.00,0.00,-0.00"), "another handle to it agrees: {said:?}");
    assert!(said.iter().any(|m| m.starts_with("right -1.00,0.00,")), "a yaw written is read: {said:?}");
    assert!(said.iter().any(|m| m == "childpos 4.00"), "a child moves with a position written: {said:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `inputDt` is the interval of whichever input the pass reads.
#[test]
fn input_dt_rides_the_input_it_describes() {
    let dir = scripts_dir("inputdt");
    write_script(&dir, "look", "function update(node, dt)\n  log(string.format('%.4f', inputDt))\nend\n");
    let (mut world, _) = world_with_script("look");
    let mut host = ScriptHost::new();
    host.set_input(InputSnapshot { interval: 0.0213, ..Default::default() });
    assert_eq!(logs_of(&mut host, &mut world, &dir), vec!["0.0213".to_string()]);
    host.set_input(InputSnapshot::default());
    assert_eq!(logs_of(&mut host, &mut world, &dir), vec!["0.0000".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}
