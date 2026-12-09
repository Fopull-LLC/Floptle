use super::*;

/// `terrain.busy()` has to be true the moment work is
/// queued, not on the frame after.
///
/// The consumer is a game that builds its world as the player travels: it
/// queues one system, then asks whether it may queue the next. Answering
/// with last frame's state means the answer to "did what I just asked for
/// start?" is "no" — so the game queues it again, and the second request is
/// the one that lands behind the ground somebody is standing on. The flag is
/// therefore raised by the queueing call itself; the editor's per-frame
/// publish then owns it from the real job state and is what lowers it again.
#[test]
fn terrain_busy_is_true_the_moment_a_fill_is_queued() {
    let dir = std::env::temp_dir().join(format!("floptle-busy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "galaxy",
        concat!(
            "function update(node, dt)\n",
            "  if not asked then\n",
            "    log('before=' .. tostring(terrain.busy()))\n",
            "    terrain.generatePlanet(1, { radius = 20 })\n",
            "    log('after=' .. tostring(terrain.busy()))\n",
            "    asked = true\n",
            "  else\n",
            "    log('later=' .. tostring(terrain.busy()))\n",
            "  end\n",
            "end\n",
        ),
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "galaxy".into(),
            enabled: true,
            params: vec![],
            refs: vec![],
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(logs.iter().any(|l| l == "before=false"), "idle to start with: {logs:?}");
    assert!(
        logs.iter().any(|l| l == "after=true"),
        "the queueing call itself must raise it — a game that queues and then asks in the \
         same breath is the whole consumer: {logs:?}"
    );

    // What the editor does with the queue, and then its per-frame publish
    // finding nothing left to do. The flag is the worker's state, so the
    // host is what lowers it — and the script sees that on the next tick.
    let queued = host.take_terrain_generates();
    assert_eq!(queued.len(), 1, "the fill was queued for the editor to drain");
    host.set_terrain_busy(false);
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(logs.iter().any(|l| l == "later=false"), "quiet again once nothing is running: {logs:?}");
}

/// `terrain.viewReady(id)` reads what the engine last published for that
/// terrain id, and nil for an id it published nothing for.
#[test]
fn terrain_view_ready_reads_the_published_share() {
    let dir = std::env::temp_dir().join(format!("floptle-view-ready-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "waiter",
        "local function f(v) return v and string.format('%.2f', v) or 'nil' end\nfunction update(node, dt)\n  log('seven=' .. f(terrain.viewReady(7)) .. ' eight=' .. f(terrain.viewReady(8)))\nend\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst { kind: "waiter".into(), enabled: true, params: vec![], refs: Vec::new(), strs: Vec::new(), pinned_bools: None }]),
    );
    let mut host = ScriptHost::new();
    host.set_terrain_view_ready([(7, 0.25)].into_iter().collect());
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(logs.iter().any(|l| l == "seven=0.25 eight=nil"), "{logs:?}");
    host.set_terrain_view_ready([(7, 1.0)].into_iter().collect());
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(logs.iter().any(|l| l == "seven=1.00 eight=nil"), "{logs:?}");
}

#[test]
fn script_can_raycast() {
    let dir = std::env::temp_dir().join("floptle_script_test_raycast");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "caster",
        "function update(node, dt)\n  local h = raycast(0, 5, 0, 0, -1, 0, 20)\n  if h then node.y = h.y end\nend\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst { kind: "caster".into(), enabled: true, params: vec![], refs: Vec::new(), strs: Vec::new(), pinned_bools: None }]),
    );
    let mut host = ScriptHost::new();
    host.set_colliders(
        vec![floptle_physics::AnchoredCollider::world(Box::new(floptle_physics::Plane::ground(0.0)))],
        glam::DVec3::ZERO,
    );
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let _ = host.take_colliders();
    let y = world.get::<Transform>(e).unwrap().translation.y;
    assert!(y.abs() < 0.1, "raycast should have set y to the ground (≈0), got {y}");
}

/// A first-person game asks "what am I standing on" to pick a footstep. It
/// got two wrong answers. `raycast` returned no `hit.node` at all for static
/// geometry — so the level, which is all static geometry, was invisible to
/// the one query the docs point people at. And the best available answer,
/// the node's own material, is one material per node: a mansion that is one
/// map mesh with nine slots reported stone for its grass, its boards and its
/// wallpaper alike.
///
/// Both are read here the way a footstep script reads them.
#[test]
fn a_script_can_ask_what_surface_it_is_standing_on() {
    let dir = std::env::temp_dir().join("floptle_script_test_surface");
    let _ = std::fs::create_dir_all(&dir);
    // Cast down from above each half of the floor and record what came back.
    write_script(
        &dir,
        "footsteps",
        "function update(node, dt)\n            \x20 local l = raycast(-2, 5, 0, 0, -1, 0, 20)\n            \x20 local r = raycast(2, 5, 0, 0, -1, 0, 20)\n            \x20 local s = spherecast(vec3(2, 5, 0), vec3(0, -1, 0), 0.2, 20)\n            \x20 node.strs = {\n            \x20   left = l and l.material or \"nil\",\n            \x20   right = r and r.material or \"nil\",\n            \x20   sphere = s and s.material or \"nil\",\n            \x20   node = (l and l.node) and \"yes\" or \"no\",\n            \x20 }\n            \x20 print(node.strs.left .. \"|\" .. node.strs.right .. \"|\" .. node.strs.sphere .. \"|\" .. node.strs.node)\n            end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "footsteps".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut host = ScriptHost::new();
    host.set_colliders(vec![labelled_floor(7)], glam::DVec3::ZERO);
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let _ = host.take_colliders();
    let said =
        host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n");
    assert!(
        said.contains("Grass|Boards|Boards|yes"),
        "a script asked what it was standing on and got {said:?} — it should read the \
         floor's own material on each side, and name the node it hit"
    );
}

/// The other half of the same promise: something with no per-face material
/// answers `nil`, not a plausible wrong name. A name that is right for map
/// meshes and quietly wrong for terrain is worse than no name at all.
#[test]
fn a_surface_with_no_per_face_material_answers_nothing() {
    let dir = std::env::temp_dir().join("floptle_script_test_surface_none");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "asker",
        "function update(node, dt)\n            \x20 local h = raycast(0, 5, 0, 0, -1, 0, 20)\n            \x20 print(h and (h.material or \"nil\") or \"miss\")\n            end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "asker".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut host = ScriptHost::new();
    let mut plane =
        floptle_physics::AnchoredCollider::world(Box::new(floptle_physics::Plane::ground(0.0)));
    plane.eid = Some(3);
    host.set_colliders(vec![plane], glam::DVec3::ZERO);
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let _ = host.take_colliders();
    let said =
        host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n");
    assert!(said.contains("nil"), "an analytic plane invented a material: {said:?}");
}

/// **A line-of-sight ray must not pay for a footstep's question.**
///
/// The per-face lookup costs a closest-point search of its own, and the
/// ordinary ray — cast far more often than a ground check and never
/// interested in the answer — must not run it. Which is why `hit.material`
/// is resolved lazily rather than filled in when the hit is built: a script
/// that never reads the field never triggers the search.
///
/// Counted rather than timed. A timing ratio cannot see one extra
/// closest-point search against a march of dozens of steps, so it would pass
/// while the promise was broken.
#[test]
fn a_query_that_never_asks_what_it_hit_pays_nothing_for_the_answer() {
    use std::sync::atomic::Ordering;
    let dir = std::env::temp_dir().join("floptle_script_test_surface_cost");
    let _ = std::fs::create_dir_all(&dir);
    // Three queries, and not one of them reads `material`.
    write_script(
        &dir,
        "looker",
        "function update(node, dt)\n\
        \x20 local a = raycast(-2, 5, 0, 0, -1, 0, 20)\n\
        \x20 local b = spherecast(vec3(2, 5, 0), vec3(0, -1, 0), 0.2, 20)\n\
        \x20 local c = overlapSphere(vec3(0, 0, 0), 2)\n\
        \x20 node.y = (a and a.distance or 0) + (b and b.nx or 0) + #c\n\
        end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "looker".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let verts = [
        glam::Vec3::new(-4.0, 0.0, -4.0),
        glam::Vec3::new(0.0, 0.0, -4.0),
        glam::Vec3::new(0.0, 0.0, 4.0),
        glam::Vec3::new(-4.0, 0.0, 4.0),
        glam::Vec3::new(4.0, 0.0, -4.0),
        glam::Vec3::new(4.0, 0.0, 4.0),
    ];
    let shape = std::sync::Arc::new(CountsLabelAsks {
        inner: floptle_physics::TriMeshCollider::labelled(
            &verts,
            &[0, 1, 2, 0, 2, 3, 1, 4, 5, 1, 5, 2],
            &[0, 0, 1, 1],
            vec!["Grass".into(), "Boards".into()],
        ),
        asks: std::sync::atomic::AtomicU32::new(0),
    });
    struct Shared(std::sync::Arc<CountsLabelAsks>);
    impl floptle_physics::CollisionShape for Shared {
        fn distance(&self, p: glam::Vec3) -> f32 {
            self.0.distance(p)
        }
        fn normal(&self, p: glam::Vec3) -> glam::Vec3 {
            self.0.normal(p)
        }
        fn face_label(&self, p: glam::Vec3) -> Option<&str> {
            self.0.face_label(p)
        }
    }
    let mut c = floptle_physics::AnchoredCollider::world(Box::new(Shared(shape.clone())));
    c.eid = Some(7);

    let mut host = ScriptHost::new();
    host.set_colliders(vec![c], glam::DVec3::ZERO);
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let _ = host.take_colliders();
    assert_eq!(
        shape.asks.load(Ordering::Relaxed),
        0,
        "three queries ran and none of them read hit.material, yet the per-face lookup was \
         paid anyway — that cost belongs to the caller that wants the answer"
    );

    // …and the counter is not stuck at zero: asking does reach the shape.
    assert_eq!(
        floptle_physics::CollisionShape::face_label(&*shape, glam::Vec3::new(2.0, 0.1, 0.0)),
        Some("Boards")
    );
    assert_eq!(shape.asks.load(Ordering::Relaxed), 1);
}

#[test]
fn script_reads_grounded_and_writes_velocity() {
    // The physics API: a script reads node.grounded + sets node.vx; the engine
    // reads that velocity back via take_body_changes.
    let dir = std::env::temp_dir().join("floptle_script_test_physapi");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "drive",
        "function update(node, dt)\n  if node.grounded then node.vx = 5.0 end\nend\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(e, Scripts(vec![floptle_core::ScriptInst {
        kind: "drive".into(),
        enabled: true,
        params: Vec::new(), refs: Vec::new(),
        strs: Vec::new(),
        pinned_bools: None,
    }]));
    let mut host = ScriptHost::new();
    let mut bodies = HashMap::new();
    bodies.insert(
        e.index(),
        BodyState { grounded: true, ..Default::default() },
    );
    host.set_bodies(bodies);
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let changes = host.take_body_changes();
    assert_eq!(changes.get(&e.index()).copied().unwrap()[0], 5.0);
}

/// `node.contactForce` reads the body's ground load the driver reported.
#[test]
fn node_contact_force_reads_the_bodys_load() {
    let dir = std::env::temp_dir().join(format!("floptle_body_load_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(&dir, "loadmeter", "function update(node, dt)\n  node.x = node.contactForce\nend\n");
    let (mut world, e) = world_with_script("loadmeter");
    let mut host = ScriptHost::new();
    let mut bodies = HashMap::new();
    bodies.insert(e.index(), BodyState { grounded: true, contact_force: 2.5, ..Default::default() });
    host.set_bodies(bodies);
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    assert_eq!(world.get::<Transform>(e).unwrap().translation.x, 2.5);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `node.asleep` reads the solver's state and a write queues for the driver,
/// reading back at once.
#[test]
fn node_asleep_reads_the_body_and_a_write_queues_for_the_sim() {
    let dir = std::env::temp_dir().join(format!("floptle_body_sleep_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "napper",
        "function update(node, dt)\n  node.x = node.asleep and 1 or 0\n  node.asleep = true\n  node.y = node.asleep and 1 or 0\nend\n",
    );
    let (mut world, e) = world_with_script("napper");
    let mut host = ScriptHost::new();
    let mut bodies = HashMap::new();
    bodies.insert(e.index(), BodyState { grounded: true, ..Default::default() });
    host.set_bodies(bodies);
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let t = world.get::<Transform>(e).unwrap().translation;
    assert_eq!((t.x, t.y), (0.0, 1.0), "read before the write, then read back after it");
    assert_eq!(host.take_body_sleep_changes().get(&e.index()), Some(&true));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `node.asleep` on a part of an assembly reads its craft's: the part has
/// no body of its own, the root above it does. A node under the root that
/// is not a part (a light, a mesh with no rigidbody) still reads false.
#[test]
fn node_asleep_on_a_part_reads_its_assembly() {
    let dir = std::env::temp_dir().join(format!("floptle_part_sleep_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(&dir, "part_nap", "function update(node, dt)\n  node.x = node.asleep and 1 or 0\nend\n");
    let script = || {
        Scripts(vec![floptle_core::ScriptInst {
            kind: "part_nap".into(),
            enabled: true,
            params: Vec::new(),
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }])
    };
    for asleep in [true, false] {
        let mut world = World::default();
        let root = world.spawn();
        world.insert(root, Transform::IDENTITY);
        world.insert(root, floptle_core::RigidBody { assembly: true, ..Default::default() });
        // A part two levels down, under a group node, and a plain child.
        let group = world.spawn();
        world.insert(group, Transform::IDENTITY);
        world.insert(group, floptle_core::Parent(root));
        let part = world.spawn();
        world.insert(part, Transform::from_translation(glam::DVec3::new(0.0, 5.0, 0.0)));
        world.insert(part, floptle_core::Parent(group));
        world.insert(part, floptle_core::RigidBody { kind: floptle_core::BodyKind::Box, ..Default::default() });
        world.insert(part, script());
        let plain = world.spawn();
        world.insert(plain, Transform::from_translation(glam::DVec3::new(0.0, 5.0, 0.0)));
        world.insert(plain, floptle_core::Parent(root));
        world.insert(plain, script());
        let mut host = ScriptHost::new();
        let mut bodies = HashMap::new();
        bodies.insert(root.index(), BodyState { grounded: true, asleep, ..Default::default() });
        host.set_bodies(bodies);
        host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
        let x = |e| world.get::<Transform>(e).unwrap().translation.x;
        assert_eq!(x(part), if asleep { 1.0 } else { 0.0 }, "a part reads its craft asleep = {asleep}");
        assert_eq!(x(plain), 0.0, "a node with no rigidbody is not a part");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Three lines of Lua, and the node walks across the level.
///
/// This is the shape the whole agent layer exists to make possible, so it is
/// worth pinning end to end rather than only in the crate that does the
/// walking: a script that says `moveTo` and never touches a position, and a
/// node that arrives anyway.
#[test]
fn an_agent_ordered_from_a_script_walks_the_node_there() {
    let dir = std::env::temp_dir().join("floptle_script_test_navagent");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "unit",
        "function start(node)\n\
         \x20 agent = nav.agent(node, { speed = 6, arrive = 0.4 })\n\
         \x20 agent:moveTo(vec3(9, 0, 9))\n\
         end\n\
         function update(node, dt)\n\
         \x20 if agent.arrived then arrived = true end\n\
         end\n",
    );

    // A plain 12x12 floor, baked for a small character.
    let floor = [
        floptle_nav::Tri::new([0.0, 0.0, 0.0], [12.0, 0.0, 0.0], [0.0, 0.0, 12.0]),
        floptle_nav::Tri::new([12.0, 0.0, 0.0], [12.0, 0.0, 12.0], [0.0, 0.0, 12.0]),
    ];
    let mesh = floptle_nav::bake(
        &floor,
        &floptle_nav::NavSettings { agent_radius: 0.3, cell_size: 0.15, ..Default::default() },
    )
    .expect("this floor bakes");

    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::from_translation(floptle_core::math::DVec3::new(1.5, 0.0, 1.5)));
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "unit".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );

    let mut host = ScriptHost::new();
    host.set_nav_mesh(Some(mesh));
    for _ in 0..400 {
        host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    }
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());

    let at = world.get::<Transform>(e).unwrap().translation;
    assert!(
        (at.x - 9.0).abs() < 0.6 && (at.z - 9.0).abs() < 0.6,
        "the node should have walked to (9, 9): {at:?}"
    );
}

/// `agent:teleport` puts the node there — the host used to read the scene
/// position straight back over it every frame, which turned a documented
/// teleport into a `stop()` that moved nothing.
#[test]
fn an_agent_teleported_from_a_script_moves_the_node() {
    let dir = std::env::temp_dir().join("floptle_script_test_navteleport");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "porter",
        "function start(node)\n\
         \x20 agent = nav.agent(node)\n\
         \x20 agent:teleport(vec3(10, 0, 10))\n\
         end\n",
    );

    let floor = [
        floptle_nav::Tri::new([0.0, 0.0, 0.0], [12.0, 0.0, 0.0], [0.0, 0.0, 12.0]),
        floptle_nav::Tri::new([12.0, 0.0, 0.0], [12.0, 0.0, 12.0], [0.0, 0.0, 12.0]),
    ];
    let mesh = floptle_nav::bake(
        &floor,
        &floptle_nav::NavSettings { agent_radius: 0.3, cell_size: 0.15, ..Default::default() },
    )
    .expect("this floor bakes");

    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::from_translation(floptle_core::math::DVec3::new(1.5, 0.0, 1.5)));
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "porter".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );

    let mut host = ScriptHost::new();
    host.set_nav_mesh(Some(mesh));
    for _ in 0..10 {
        host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    }
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let at = world.get::<Transform>(e).unwrap().translation;
    assert!(
        (at.x - 10.0).abs() < 0.3 && (at.z - 10.0).abs() < 0.3,
        "the node should be AT the teleport point, not still at the spawn: {at:?}"
    );
}

/// The shape queries exist as globals and answer from Lua — the Rust unit
/// tests prove the geometry, this proves a script can actually reach it.
#[test]
fn shape_queries_are_callable_from_lua() {
    let dir = std::env::temp_dir().join("floptle_script_test_shape_api");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "probe",
        "function update(node, dt)\n  \
           kinds = type(overlapSphere) .. type(spherecast) .. type(capsulecast)\n  \
           n = #overlapSphere(vec3(0, 0, 0), 5)\n  \
           miss = spherecast(vec3(0, 0, 0), vec3(1, 0, 0), 0.5, 10)\n\
         end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "probe".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    // No colliders lent, so the answers are "nothing" — but they must be
    // Answers (an empty list, a nil) rather than an error about a missing
    // global, which is what a query nobody wired would give.
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
}

#[test]
fn script_tunes_every_rigidbody_field() {
    // Every Inspector tunable on a Rigidbody is scriptable: read the mirror,
    // assign new values (booleans allowed), and the ECS component reflects
    // them after the same run() — which is what the live sim re-reads.
    let dir = std::env::temp_dir().join("floptle_script_test_rigidbody");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "ice",
        "function update(node, dt)\n\
         local rb = node:getcomponent(\"RigidBody\")\n\
         rb.friction = 0.02\n\
         rb.restitution = 0.9\n\
         rb.gravity = false\n\
         rb.shape = 2\n\
         rb.radius = 1.5\n\
         rb.height = 3.0\n\
         rb.half_x = 0.25\n\
         rb.half_y = 0.5\n\
         rb.half_z = 0.75\n\
         rb.lock_z = true\n\
         rb.lock_rot_x = true\n\
         rb.lock_rot_z = 1\n\
         if rb.lock_y then rb.friction = -1 end -- reads back as a BOOLEAN, and is false\n\
        end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(e, RigidBody::default());
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst { kind: "ice".into(), enabled: true, params: vec![], refs: Vec::new(), strs: Vec::new(), pinned_bools: None }]),
    );
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let rb = world.get::<RigidBody>(e).unwrap();
    assert!((rb.friction - 0.02).abs() < 1e-4, "friction = {}", rb.friction);
    assert!((rb.restitution - 0.9).abs() < 1e-4);
    assert!(!rb.gravity);
    assert_eq!(rb.kind, floptle_core::BodyKind::Box);
    assert!((rb.radius - 1.5).abs() < 1e-4);
    assert!((rb.height - 3.0).abs() < 1e-4);
    assert_eq!(rb.half_extents, [0.25, 0.5, 0.75]);
    assert_eq!(rb.lock_pos, [false, false, true]);
    assert_eq!(rb.lock_rot, [true, false, true]);
}

/// Collision/trigger hooks: `call_touch` dispatches to a script's
/// `onCollisionEnter(node, other, hit)` with the other node's handle and
/// the contact info — and never mis-fires a hook the script doesn't define.
#[test]
fn touch_dispatch_reaches_the_hook_with_other_and_hit() {
    let dir = std::env::temp_dir().join("floptle_script_test_touch");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "bumper",
        "function update(node, dt) end\n\
         function onCollisionEnter(node, other, hit)\n\
           -- prove we got the right other node + contact info\n\
           if other.name == \"Wall\" and hit.ny == 1 then\n\
             node.x = hit.x + 100\n\
           end\n\
         end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "bumper".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let wall = world.spawn();
    world.insert(wall, Transform::IDENTITY);
    world.insert(wall, floptle_core::Name("Wall".into()));
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.016, 0.0); // build envs + mirror
    host.call_touch(&mut world, e.index(), "onCollisionEnter", wall.index(), [7.0, 0.0, 0.0], [
        0.0, 1.0, 0.0,
    ]);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    assert_eq!(world.get::<Transform>(e).unwrap().translation.x, 107.0);
    // An undefined hook is a clean no-op.
    host.call_touch(&mut world, e.index(), "onTriggerEnter", wall.index(), [0.0; 3], [0.0; 3]);
    assert!(host.errors().is_empty());
}

/// Position writes on body nodes must queue real teleports — the physics
/// writeback stomps bare transform writes next frame, which silently ate
/// respawns ("G restores the ship… nothing moves") and the parked-in-hull
/// astronaut. Both write paths: own-node raw fields and cross-node handles.
#[test]
fn body_position_writes_queue_teleports() {
    let dir = std::env::temp_dir().join("floptle_script_test_teleport");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "teleporter",
        "function fixedUpdate(node, dt)\n\
           node.y = 50.0\n\
           local buddy = find(\"Buddy\")\n\
           if buddy then buddy.x = 7.0 end\n\
         end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "teleporter".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    world.insert(e, floptle_core::Name("Pilot".into()));
    let buddy = world.spawn();
    world.insert(buddy, Transform::IDENTITY);
    world.insert(buddy, floptle_core::Name("Buddy".into()));
    let mut host = ScriptHost::new();
    // Both entities have bodies this tick (the gate for teleport queuing).
    let mut states = HashMap::new();
    for eid in [e.index(), buddy.index()] {
        states.insert(eid, BodyState::default());
    }
    host.set_bodies(states.clone());
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    host.set_bodies(states);
    host.run_fixed(&mut world, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let tp = host.take_body_pos_changes();
    assert_eq!(
        tp.get(&e.index()).map(|p| p[1]),
        Some(50.0),
        "own-node position write must queue a body teleport (got {tp:?})"
    );
    assert_eq!(
        tp.get(&buddy.index()).map(|p| p[0]),
        Some(7.0),
        "cross-node handle position write must queue a body teleport (got {tp:?})"
    );
}

#[test]
fn raycast_hits_body_hulls_with_node_identity_and_self_exclusion() {
    let dir = std::env::temp_dir().join("floptle_script_test_hulls");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "caster",
        "function update(node, dt)\n\
           -- the explicit ignore makes the only other hull invisible too\n\
           if raycast(0, 0, 0, 1, 0, 0, 50, params.targetid) == nil then\n\
             node.scale = 3\n\
           end\n\
           local hit = raycast(node.x, node.y, node.z, 1, 0, 0, 50)\n\
           if hit then\n\
             node.y = hit.distance\n\
             if hit.node then node.z = 42 end\n\
           end\n\
           net.rpc(\"swing\", { dir = 1 }, { withInput = true })\n\
         end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "caster".into(),
            enabled: true,
            params: vec![("targetid".into(), (e.index() + 1000) as f64)], refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut host = ScriptHost::new();
    // The caster's own hull sits at its position — without self-exclusion
    // the ray would hit it at distance 0.
    host.set_hulls(vec![hull(e.index(), 0.0), hull(e.index() + 1000, 5.0)]);
    host.run(&mut world, &dir, 0.01, 0.01);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let tr = world.get::<Transform>(e).unwrap();
    assert!(
        (tr.translation.y - 4.6).abs() < 0.05,
        "must hit the OTHER hull's surface (5 − 0.4), not itself: {}",
        tr.translation.y
    );
    assert_eq!(tr.translation.z, 42.0, "a body hit must carry hit.node");
    assert_eq!(tr.scale.x, 3.0, "the explicit `ignore` arg must skip that body");
    // `{withInput = true}` reaches the command queue.
    let cmds = host.take_net_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            NetCmd::Rpc { name, with_input: true, .. } if name == "swing"
        )),
        "withInput must ride the rpc command: {cmds:?}"
    );
}

#[test]
fn second_script_on_a_body_node_must_not_clobber_velocity_writes() {
    // A movement controller sets the velocity; a weapon script on the same
    // node never touches it. The weapon's pass must not write the stale
    // seeded velocity back over the controller's (the sliding-player bug).
    let dir = std::env::temp_dir().join("floptle_script_test_two_scripts");
    let _ = std::fs::create_dir_all(&dir);
    write_script(&dir, "mover", "function update(node, dt)\n  node.vx = 5\n  node.vy = 7\nend\n");
    write_script(&dir, "weapon", "function update(node, dt)\n  -- looks at the node, never writes velocity\n  local _ = node.vx\nend\n");
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![
            floptle_core::ScriptInst { kind: "mover".into(), enabled: true, params: vec![], refs: Vec::new(), strs: Vec::new(), pinned_bools: None },
            floptle_core::ScriptInst { kind: "weapon".into(), enabled: true, params: vec![], refs: Vec::new(), strs: Vec::new(), pinned_bools: None },
        ]),
    );
    let mut host = ScriptHost::new();
    // The body's pre-hook state this frame (what node.vx is seeded with).
    let mut bodies = HashMap::new();
    bodies.insert(
        e.index(),
        BodyState { vel: [0.0, -2.0, 0.0], grounded: true, ..Default::default() },
    );
    host.set_bodies(bodies);
    host.run(&mut world, &dir, 0.016, 0.016);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let changes = host.take_body_changes();
    assert_eq!(
        changes.get(&e.index()),
        Some(&[5.0, 7.0, 0.0f32]),
        "the controller's write must survive the weapon's pass"
    );
    // And a script that touches nothing queues nothing.
    assert!(host.take_body_height_changes().is_empty(), "untouched height must not queue");
}

/// Physics moving a body between hooks must not read as a pending write through the
/// stashed handle — otherwise every tick would teleport the body back to where the
/// table happened to be left. The drain compares the table against what the engine
/// last stamped into it, not against the transform.
#[test]
fn physics_moving_a_body_is_not_mistaken_for_a_stashed_write() {
    let dir = std::env::temp_dir().join("floptle_script_test_no_phantom_teleport");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "rider",
        "function start(node) me = node end\n\
         function update(node, dt) seen = me.x end\n",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "rider".into(),
            enabled: true,
            params: vec![],
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.016, 0.0);
    // The driver (physics) moves the body between hooks; the script wrote nothing.
    for i in 1..=3 {
        world.get_mut::<Transform>(e).unwrap().translation.x = i as f64;
        host.run(&mut world, &dir, 0.016, i as f32 * 0.016);
        assert_eq!(
            world.get::<Transform>(e).unwrap().translation.x,
            i as f64,
            "the engine must not drag the body back to the table's last value"
        );
    }
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let seen = host
        .instance_env(e.index(), "rider")
        .and_then(|env| env.get::<f64>("seen").ok())
        .unwrap_or(f64::NAN);
    assert_eq!(seen, 3.0, "and the stashed handle still reads the live pose");
}

/// **Terrain edits reach the engine in order, none dropped.** A game laying
/// 100 small flattens in one frame hands all 100 over, in the order it asked,
/// each carrying the normal it named. How many land a frame is the engine's
/// time budget, not a count here; the drop that used to happen past 64 also
/// applied its own "warning" op as a 65th edit.
#[test]
fn terrain_edits_reach_the_engine_in_order_with_their_normal() {
    let dir = std::env::temp_dir().join(format!("floptle-ops-queue-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "pads",
        "local done = false\n\
         function update(node, dt)\n  \
           if done then return end\n  \
           done = true\n  \
           for i = 1, 100 do\n    \
             terrain.sculpt(i, 0, 0, 2, 1, \"flatten\", { normal = vec3(0, 0, 2) })\n  \
           end\n  \
           local ok, err = pcall(terrain.sculpt, 0, 0, 0, 2, 1, \"flatten\", { norml = vec3(0, 1, 0) })\n  \
           log(ok and \"accepted\" or tostring(err))\n\
         end\n",
    );
    let (mut world, _) = world_with_script("pads");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(said.iter().any(|m| m.contains("did you mean `normal`")), "an unknown option names the fix: {said:?}");

    let ops = host.take_terrain_ops();
    assert_eq!(ops.len(), 100, "every edit is handed over");
    assert!(host.take_terrain_ops().is_empty());
    let xs: Vec<f64> = ops.iter().map(|o| o.pos[0]).collect();
    assert_eq!(xs, (1..=100).map(f64::from).collect::<Vec<_>>(), "in the order they were asked");
    assert!(ops.iter().all(|o| o.normal == Some([0.0, 0.0, 1.0])), "each carries its normal, unit length");
}


/// **A brush table reaches the edit.** `terrain.paint`, `terrain.dig`,
/// `terrain.sculpt` and `terrain.paintTexture` take `{ hardness, falloff }`; a name left out keeps the
/// soft default's, a call with no table is the soft default, and a falloff
/// that is no falloff is refused by name.
#[test]
fn a_brush_table_reaches_the_terrain_edit() {
    let dir = std::env::temp_dir().join(format!("floptle-ops-brush-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "brush",
        "local done = false\n\
         function update(node, dt)\n  \
           if done then return end\n  \
           done = true\n  \
           terrain.paint(0, 0, 0, 3, 1, 0, 0, 1, { hardness = 1, falloff = \"linear\" })\n  \
           terrain.dig(1, 0, 0, 2, 1, { falloff = \"sharp\" })\n  \
           terrain.sculpt(2, 0, 0, 2, 1, \"smooth\", { hardness = 0.8 })\n  \
           terrain.paint(3, 0, 0, 3, 1, 0, 0)\n  \
           terrain.paintTexture(4, 0, 0, 3, 2, { hardness = 0.3, falloff = \"soft\" })\n  \
           terrain.paintTexture(5, 0, 0, 3, 2)\n  \
           local ok, err = pcall(terrain.paint, 0, 0, 0, 3, 1, 0, 0, 1, { falloff = \"crisp\" })\n  \
           log(ok and \"accepted\" or tostring(err))\n\
         end\n",
    );
    let (mut world, _) = world_with_script("brush");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(said.iter().any(|m| m.contains("falloff") && m.contains("linear")), "a bad falloff names the ones there are: {said:?}");
    use floptle_field::{BrushProfile as B, Falloff as F};
    let d = B::default();
    let brushes: Vec<Option<B>> = host.take_terrain_ops().into_iter().map(|o| o.brush).collect();
    assert_eq!(
        brushes,
        vec![
            Some(B { hardness: 1.0, falloff: F::Linear }),
            Some(B { hardness: d.hardness, falloff: F::Sharp }),
            Some(B { hardness: 0.8, falloff: d.falloff }),
            None,
            Some(B { hardness: 0.3, falloff: F::Soft }),
            None,
        ]
    );
}

/// **Many rays in one call answer what one call each would.** A hit
/// table where `raycast` gives one, `false` where it gives nil, in order, and
/// `perf.counts().rays` counts every ray of both.
#[test]
fn raycast_many_answers_what_one_raycast_each_would() {
    let dir = std::env::temp_dir().join(format!("floptle-raymany-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "probe",
        "local frame = 0\n\
         function update(node, dt)\n  \
           frame = frame + 1\n  \
           if frame == 1 then perf.enable(true) return end\n  \
           if frame == 3 then log('rays=' .. perf.counts().rays) return end\n  \
           if frame ~= 2 then return end\n  \
           local os, ds = {}, {}\n  \
           for i = 1, 6 do os[i] = vec3(i, 2, 0); ds[i] = vec3(0, i % 2 == 0 and 1 or -1, 0) end\n  \
           local many = raycastMany(os, ds, 5)\n  \
           local flat = raycastMany({1,2,0, 2,2,0}, {0,-1,0, 0,-1,0}, {1, 5})\n  \
           for i = 1, 6 do\n    \
             local one = raycast(os[i], ds[i], 5)\n    \
             local m = many[i]\n    \
             if (one == nil) ~= (m == false) then error('ray ' .. i .. ' disagrees') end\n    \
             if one and math.abs(one.distance - m.distance) > 1e-6 then error('ray ' .. i .. ' distance') end\n  \
           end\n  \
           log(string.format('n=%d hit1=%s miss2=%s flat=%s,%s', #many, tostring(many[1] ~= false), tostring(many[2]), tostring(flat[1]), tostring(flat[2] ~= false)))\n\
         end\n",
    );
    let (mut world, _) = world_with_script("probe");
    let mut host = ScriptHost::new();
    host.set_colliders(
        vec![floptle_physics::AnchoredCollider::world(Box::new(floptle_physics::Plane::ground(0.0)))],
        glam::DVec3::ZERO,
    );
    for i in 1..=3 {
        host.run(&mut world, &dir, 0.1, 0.1 * i as f32);
        host.profile().borrow_mut().end_frame();
        assert!(host.errors().is_empty(), "frame {i}: {:?}", host.errors());
    }
    let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(said.iter().any(|m| m == "n=6 hit1=true miss2=false flat=false,true"), "{said:?}");
    assert!(said.iter().any(|m| m == "rays=14"), "6 + 2 in the batches and 6 single rays: {said:?}");
}

/// **`terrain.lodAnchor` takes a node, a point or nil, and hands back
/// what it replaced.** Anything else is refused rather than read as nil.
#[test]
fn a_terrain_lod_anchor_is_a_node_a_point_or_nothing() {
    let dir = std::env::temp_dir().join(format!("floptle-lodanchor-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "anchor",
        "function update(node, dt)\n  \
           local was = terrain.lodAnchor(node)\n  \
           local back = terrain.lodAnchor(vec3(1, 2, 3))\n  \
           local p = terrain.lodAnchor()\n  \
           local ok = pcall(terrain.lodAnchor, 'ship')\n  \
           log(string.format('%s %s %.0f,%.0f,%.0f %s', tostring(was), tostring(back.id == node.id), p.x, p.y, p.z, tostring(ok)))\n\
         end\n",
    );
    let (mut world, e) = world_with_script("anchor");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(said.iter().any(|m| m == "nil true 1,2,3 false"), "{said:?}");
    assert_eq!(host.terrain_lod_anchor(), Some(crate::LodAnchor::Point([1.0, 2.0, 3.0])));
    let _ = e;
}

/// **`terrain.editBudget` sets the milliseconds a frame lands edits in,
/// and hands back what it replaced.** No argument only reads it, nil goes
/// back to the default, a budget is clamped, and anything else is refused.
#[test]
fn a_terrain_edit_budget_is_milliseconds_or_nothing() {
    let dir = std::env::temp_dir().join(format!("floptle-editbudget-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "budget",
        "function update(node, dt)\n  \
           local was = terrain.editBudget(40)\n  \
           local now = terrain.editBudget()\n  \
           local big = terrain.editBudget(1e9)\n  \
           local back = terrain.editBudget(nil)\n  \
           local ok = pcall(terrain.editBudget, 'fast')\n  \
           terrain.editBudget(25)\n  \
           log(string.format('%g %g %g %g %g %s', was, now, big, back, terrain.editBudget(), tostring(ok)))\n\
         end\n",
    );
    let (mut world, _) = world_with_script("budget");
    let mut host = ScriptHost::new();
    assert_eq!(host.terrain_edit_budget_ms(), crate::TERRAIN_EDIT_BUDGET_MS);
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(said.iter().any(|m| m == "4 40 40 1000 25 false"), "{said:?}");
    assert_eq!(host.terrain_edit_budget_ms(), 25.0);
}

/// `node.dropThrough` queues seconds for the sim: a number as written, `true`
/// as a quarter second.
#[test]
fn node_drop_through_queues_seconds_for_the_sim() {
    let dir = std::env::temp_dir().join(format!("floptle_drop_through_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(&dir, "dropper", "function update(node, dt)\n  node.dropThrough = true\nend\n");
    let (mut world, e) = world_with_script("dropper");
    let mut host = ScriptHost::new();
    let mut bodies = HashMap::new();
    bodies.insert(e.index(), BodyState { grounded: true, ..Default::default() });
    host.set_bodies(bodies);
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    assert_eq!(host.take_body_drop_changes().get(&e.index()), Some(&0.25));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `node:setBodyOutline` makes the body a polygon of the corners given, and a
/// list that encloses nothing raises rather than leaving a body with no shape.
#[test]
fn a_script_sets_a_polygon_body_outline() {
    let dir = std::env::temp_dir().join(format!("floptle-outline-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "shape",
        concat!(
            "function start(node)\n",
            "  node:setBodyOutline{ vec2(-0.4, 0), vec2(0.4, 0), vec2(0.1, 0.2), vec2(0, 1) }\n",
            "  local ok, err = pcall(function() node:setBodyOutline{ vec2(0, 0), vec2(1, 1), vec2(2, 2) } end)\n",
            "  log(tostring(ok) .. ' ' .. tostring(err))\n",
            "end\n",
        ),
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(e, floptle_core::RigidBody { kind: floptle_core::BodyKind::Box, two_d: true, ..Default::default() });
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "shape".into(),
            enabled: true,
            params: vec![],
            refs: vec![],
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let rb = world.get::<floptle_core::RigidBody>(e).unwrap();
    assert_eq!(rb.kind, floptle_core::BodyKind::Polygon);
    // The point inside the triangle is not a corner.
    assert_eq!(rb.outline.points().len(), 3, "{:?}", rb.outline.points());
    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(
        logs.iter().any(|l| l.starts_with("false") && l.contains("enclose no area")),
        "a line of corners raised: {logs:?}"
    );
}

/// `node:setJoint{...}` gives the node a joint to the node handed over (by
/// index, and by name when it has one); `setJointTarget` aims a target joint;
/// `removeJoint` lets go; a misspelled kind raises with the kinds it takes.
#[test]
fn a_script_joins_two_nodes() {
    let dir = std::env::temp_dir().join(format!("floptle-joint-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "join",
        concat!(
            "function start(node)\n",
            "  local hook = find('Hook')\n",
            "  node:setJoint{ kind = 'rope', to = hook, length = 3, anchor = vec2(0, 0.5), breakForce = 50 }\n",
            "  find('Grabbed'):setJoint{ kind = 'target', stiffness = 6 }\n",
            "  find('Grabbed'):setJointTarget(vec3(1, 2, 0))\n",
            "  find('Loose'):removeJoint()\n",
            "  local ok, err = pcall(function() node:setJoint{ kind = 'rubberband' } end)\n",
            "  log(tostring(err))\n",
            "end\n",
        ),
    );
    let mut world = World::default();
    let me = world.spawn();
    world.insert(me, Transform::IDENTITY);
    world.insert(
        me,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "join".into(),
            enabled: true,
            params: vec![],
            refs: vec![],
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut named = |name: &str| {
        let e = world.spawn();
        world.insert(e, Transform::IDENTITY);
        world.insert(e, floptle_core::Name(name.into()));
        e
    };
    let hook = named("Hook");
    let grabbed = named("Grabbed");
    let loose = named("Loose");
    world.insert(loose, floptle_core::joint::Joint::default());
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let j = world.get::<floptle_core::joint::Joint>(me).expect("a joint");
    assert_eq!(j.kind, floptle_core::joint::JointKind::Rope);
    assert_eq!((j.other_id, j.other.as_str()), (Some(hook.index()), "Hook"));
    assert_eq!((j.length, j.anchor, j.break_force), (3.0, [0.0, 0.5, 0.0], 50.0));
    let g = world.get::<floptle_core::joint::Joint>(grabbed).expect("a target joint");
    assert_eq!(g.kind, floptle_core::joint::JointKind::Target);
    assert_eq!(g.target, Some([1.0, 2.0, 0.0]));
    assert!(world.get::<floptle_core::joint::Joint>(loose).is_none(), "removed");
    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(logs.iter().any(|l| l.contains("rubberband") && l.contains("hinge")), "the kinds are named: {logs:?}");
}

/// Every query's `ignore` takes one node or a list of them. Three bodies
/// in a line: told to pass through the first two, each query meets the
/// third; told to pass through the first, the second. A list holding
/// something that is not a node is an error.
#[test]
fn every_query_ignores_a_node_or_a_list_of_nodes() {
    let dir = std::env::temp_dir().join(format!("floptle_script_ignore_list_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "caster",
        r#"
local function id(h) return h and h.node and h.node.__id end
local function ids(list)
  local s = {}
  for _, h in ipairs(list) do if h.node then s[h.node.__id] = true end end
  return s
end
function update(node, dt)
  local a, b, c = find("A"), find("B"), find("C")
  local o, d = vec3(0, 0, 0), vec3(1, 0, 0)
  for _, case in ipairs({ { { a, b }, c }, { a, b } }) do
    local ig, want = case[1], case[2].__id
    local opts = { ignore = ig }
    local function check(what, got)
      if got ~= want then error(what .. " with " .. (#ig > 0 and "a list" or "a node") .. " met " .. tostring(got) .. ", not " .. want) end
    end
    check("raycast", id(raycast(0, 0, 0, 1, 0, 0, 50, opts)))
    check("raycastMany", id(raycastMany({ o }, { d }, 50, opts)[1]))
    check("spherecast", id(spherecast(o, d, 0.1, 50, opts)))
    check("capsulecast", id(capsulecast(o, d, 0.1, 0.2, 50, opts)))
    check("boxcast", id(boxcast(o, d, 0.1, 0.1, 50, opts)))
    local s = ids(overlapSphere(vec3(6, 0, 0), 4, opts))
    if s[a.__id] or not s[want] then error("overlapSphere did not honour the ignore") end
    s = ids(overlapBox(vec3(6, 0, 0), 4, 1, opts))
    if s[a.__id] or not s[want] then error("overlapBox did not honour the ignore") end
  end
  local ok, err = pcall(raycast, 0, 0, 0, 1, 0, 0, 50, { ignore = { a, 7 } })
  if ok or not tostring(err):find("not a node") then error("a non-node in the list was accepted: " .. tostring(err)) end
  node.x = 1
end
"#,
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::from_translation(glam::DVec3::new(0.0, 0.0, 50.0)));
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "caster".into(),
            enabled: true,
            params: Vec::new(),
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut hulls = Vec::new();
    for (name, x) in [("A", 3.0), ("B", 6.0), ("C", 9.0)] {
        let n = world.spawn();
        world.insert(n, Transform::from_translation(glam::DVec3::new(x as f64, 0.0, 0.0)));
        world.insert(n, floptle_core::Name(name.into()));
        hulls.push(hull(n.index(), x));
    }
    let mut host = ScriptHost::new();
    host.set_hulls(hulls);
    host.run(&mut world, &dir, 0.01, 0.01);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    assert_eq!(world.get::<Transform>(e).unwrap().translation.x, 1.0, "the script did not finish");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **`ignoreChildren` skips a node's whole subtree.** A stand whose colliders
/// sit on child nodes was not skipped by ignoring its root: a ray meant to
/// pass the stand met the stand's own child, and a rover jacked down onto it.
/// Root A at x 3 holds B at 6, which holds D at 7.5; C at 9 stands alone.
/// Ignoring A alone still meets B, as before; with `ignoreChildren` every
/// query passes A, B and D and meets C.
#[test]
fn ignore_children_skips_a_nodes_whole_subtree() {
    let dir = std::env::temp_dir().join(format!("floptle_script_ignore_children_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "caster",
        r#"
local function id(h) return h and h.node and h.node.__id end
local function ids(list)
  local s = {}
  for _, h in ipairs(list) do if h.node then s[h.node.__id] = true end end
  return s
end
function update(node, dt)
  local a, b, c, d = find("A"), find("B"), find("C"), find("D")
  local o, dir = vec3(0, 0, 0), vec3(1, 0, 0)
  for _, case in ipairs({ { false, b }, { true, c } }) do
    local opts, want = { ignore = a, ignoreChildren = case[1] }, case[2].__id
    local function check(what, got)
      if got ~= want then error(what .. " (ignoreChildren " .. tostring(case[1]) .. ") met " .. tostring(got) .. ", not " .. want) end
    end
    check("raycast", id(raycast(0, 0, 0, 1, 0, 0, 50, opts)))
    check("raycastMany", id(raycastMany({ o }, { dir }, 50, opts)[1]))
    check("spherecast", id(spherecast(o, dir, 0.1, 50, opts)))
    check("capsulecast", id(capsulecast(o, dir, 0.1, 0.2, 50, opts)))
    check("boxcast", id(boxcast(o, dir, 0.1, 0.1, 50, opts)))
    local s = ids(overlapSphere(vec3(6, 0, 0), 5, opts))
    if s[a.__id] or (case[1] and (s[b.__id] or s[d.__id])) or not s[want] then
      error("overlapSphere (ignoreChildren " .. tostring(case[1]) .. ") did not skip the subtree")
    end
    s = ids(overlapBox(vec3(6, 0, 0), 5, 1, opts))
    if s[a.__id] or (case[1] and (s[b.__id] or s[d.__id])) or not s[want] then
      error("overlapBox (ignoreChildren " .. tostring(case[1]) .. ") did not skip the subtree")
    end
  end
  node.x = 1
end
"#,
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::from_translation(glam::DVec3::new(0.0, 0.0, 50.0)));
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "caster".into(),
            enabled: true,
            params: Vec::new(),
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut hulls = Vec::new();
    let mut made = std::collections::HashMap::new();
    for (name, x, parent) in [("A", 3.0, None), ("B", 6.0, Some("A")), ("D", 7.5, Some("B")), ("C", 9.0, None)] {
        let n = world.spawn();
        world.insert(n, Transform::from_translation(glam::DVec3::new(x as f64, 0.0, 0.0)));
        world.insert(n, floptle_core::Name(name.into()));
        if let Some(p) = parent {
            world.insert(n, floptle_core::Parent(made[p]));
        }
        made.insert(name, n);
        hulls.push(hull(n.index(), x));
    }
    let mut host = ScriptHost::new();
    host.set_hulls(hulls);
    host.run(&mut world, &dir, 0.01, 0.01);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    assert_eq!(world.get::<Transform>(e).unwrap().translation.x, 1.0, "the script did not finish");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **`ignore` skips static colliders, not only bodies.** A launch stand is
/// static `Collidable` boxes under a root, with no body; every query
/// filtered its exclude list against body hulls alone, so a ray told to
/// skip the stand, even naming its wall directly, still stopped on the wall.
/// Root A (no collider of its own) holds box B at x 6, which holds box D at
/// 7.5; box C at 9 stands alone. Ignoring B by name meets D; ignoring A with
/// `ignoreChildren` meets C; on every query.
#[test]
fn ignore_skips_static_colliders_by_node() {
    let dir = std::env::temp_dir().join(format!("floptle_script_ignore_static_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "caster",
        r#"
local function id(h) return h and h.node and h.node.__id end
local function ids(list)
  local s = {}
  for _, h in ipairs(list) do if h.node then s[h.node.__id] = true end end
  return s
end
function update(node, dt)
  local a, b, c, d = find("A"), find("B"), find("C"), find("D")
  local o, dir = vec3(0, 0, 0), vec3(1, 0, 0)
  for _, case in ipairs({ { { ignore = b }, d, { b } }, { { ignore = a, ignoreChildren = true }, c, { b, d } } }) do
    local opts, want, gone = case[1], case[2].__id, case[3]
    local function check(what, got)
      if got ~= want then error(what .. " met " .. tostring(got) .. ", not " .. want) end
    end
    check("raycast", id(raycast(0, 0, 0, 1, 0, 0, 50, opts)))
    check("raycastMany", id(raycastMany({ o }, { dir }, 50, opts)[1]))
    check("spherecast", id(spherecast(o, dir, 0.1, 50, opts)))
    check("capsulecast", id(capsulecast(o, dir, 0.1, 0.2, 50, opts)))
    check("boxcast", id(boxcast(o, dir, 0.1, 0.1, 50, opts)))
    for _, q in ipairs({ { "overlapSphere", overlapSphere(vec3(7.5, 0, 0), 2.5, opts) }, { "overlapBox", overlapBox(vec3(7.5, 0, 0), 2.5, 1, opts) } }) do
      local s = ids(q[2])
      for _, g in ipairs(gone) do
        if s[g.__id] then error(q[1] .. " met " .. g.__id .. ", which it was told to skip") end
      end
      if not s[want] then error(q[1] .. " missed " .. want) end
    end
  end
  node.x = 1
end
"#,
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::from_translation(glam::DVec3::new(0.0, 0.0, 50.0)));
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "caster".into(),
            enabled: true,
            params: Vec::new(),
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut cols = Vec::new();
    let mut made = std::collections::HashMap::new();
    for (name, x, parent) in [("A", None, None), ("B", Some(6.0), Some("A")), ("D", Some(7.5), Some("B")), ("C", Some(9.0), None)] {
        let n = world.spawn();
        world.insert(n, Transform::from_translation(glam::DVec3::new(x.unwrap_or(3.0) as f64, 0.0, 0.0)));
        world.insert(n, floptle_core::Name(name.into()));
        if let Some(p) = parent {
            world.insert(n, floptle_core::Parent(made[p]));
        }
        made.insert(name, n);
        if let Some(x) = x {
            let mut c = floptle_physics::AnchoredCollider::world(Box::new(floptle_physics::BoxShape::new(
                glam::Vec3::new(x, 0.0, 0.0),
                glam::Vec3::splat(0.4),
                glam::Quat::IDENTITY,
            )));
            c.eid = Some(n.index());
            cols.push(c);
        }
    }
    let mut host = ScriptHost::new();
    host.set_colliders(cols, glam::DVec3::ZERO);
    host.run(&mut world, &dir, 0.01, 0.01);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    assert_eq!(world.get::<Transform>(e).unwrap().translation.x, 1.0, "the script did not finish");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **`terrain.editsSince` hands a game the edits that landed, wherever they
/// came from, and finds them on the body as it stands now.** Edits pushed
/// the way the engine pushes each one that changed the ground: the feed
/// numbers them, filters by body and by a sphere measured through the
/// body's current rotation, says where each is in the world now, and
/// answers "too old" to a caller further behind than the ring keeps.
#[test]
fn terrain_edits_since_reports_landed_edits_on_the_body_as_it_stands() {
    use floptle_core::math::{DVec3, Quat};
    let dir = std::env::temp_dir().join(format!("floptle-edits-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "listen",
        concat!(
            "local function row(e) return string.format('%d %s %s %.1f,%.1f,%.1f r%.1f w%s', e.serial, e.body, e.kind, e.x, e.y, e.z, e.r,\n",
            "  e.wx and string.format('%.1f,%.1f,%.1f', e.wx, e.wy, e.wz) or '-') end\n",
            "function update(node, dt)\n",
            "  frame = (frame or 0) + 1\n",
            "  if frame == 1 then\n",
            "    log('serial=' .. terrain.editSerial())\n",
            "    for _, e in ipairs(terrain.editsSince(0)) do log('all ' .. row(e)) end\n",
            "    log('rock=' .. #terrain.editsSince(0, { body = 'Rock' }))\n",
            "    for _, e in ipairs(terrain.editsSince(0, { near = vec3(1000, 0, -10), radius = 1 })) do log('near ' .. row(e)) end\n",
            "    log('after2=' .. #terrain.editsSince(2))\n",
            "    log('bad=' .. tostring(pcall(terrain.editsSince, 0, { nera = vec3(0, 0, 0) })))\n",
            "  else\n",
            "    local got, why = terrain.editsSince(1)\n",
            "    log('behind=' .. tostring(got) .. ' ' .. tostring(why))\n",
            "    log('caught=' .. #terrain.editsSince(terrain.editSerial() - 5) .. ' serial=' .. terrain.editSerial())\n",
            "  end\n",
            "end\n",
        ),
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "listen".into(),
            enabled: true,
            params: vec![],
            refs: vec![],
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let host = ScriptHost::new();
    // A terrain body turned a quarter about Y, standing at x = 1000.
    let field = floptle_field::ChunkField::new(1.0);
    let rock = floptle_physics::ChunkTerrain::posed(field, Quat::from_rotation_y(core::f32::consts::FRAC_PI_2), 1.0);
    let mut col = floptle_physics::AnchoredCollider::world(Box::new(rock));
    col.anchor = DVec3::new(1000.0, 0.0, 0.0);
    col.eid = Some(7);
    host.set_colliders(vec![col], DVec3::ZERO);
    let edit = |entity: u32, body: &str, local: [f64; 3], radius: f64, kind: &'static str| crate::TerrainEdit {
        serial: 0,
        id: 0,
        entity,
        body: body.into(),
        local,
        radius,
        kind,
    };
    host.push_terrain_edit(edit(7, "Rock", [10.0, 0.0, 0.0], 2.0, "dig"));
    host.push_terrain_edit(edit(7, "Rock", [-50.0, 0.0, 0.0], 3.0, "paint"));
    host.push_terrain_edit(edit(9, "Other", [0.0, 5.0, 0.0], 1.0, "raise"));
    let mut host = host;
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    let has = |want: &str| logs.iter().any(|l| l == want);
    assert!(has("serial=3"), "{logs:?}");
    assert!(has("all 1 Rock dig 10.0,0.0,0.0 r2.0 w1000.0,0.0,-10.0"), "the dig, in the body's frame and where that is now: {logs:?}");
    assert!(has("all 2 Rock paint -50.0,0.0,0.0 r3.0 w1000.0,0.0,50.0"), "{logs:?}");
    assert!(has("all 3 Other raise 0.0,5.0,0.0 r1.0 w-"), "a body with no collider has no world place: {logs:?}");
    assert!(has("rock=2"), "{logs:?}");
    let near: Vec<&String> = logs.iter().filter(|l| l.starts_with("near ")).collect();
    assert_eq!(near.len(), 1, "only the dig reaches a sphere at its world place, through the body's turn: {logs:?}");
    assert!(near[0].starts_with("near 1 Rock dig"), "{logs:?}");
    assert!(has("after2=1"), "{logs:?}");
    assert!(has("bad=false"), "an unknown option is an error: {logs:?}");

    for i in 0..crate::terrain_api::EditFeed::KEEP + 10 {
        host.push_terrain_edit(edit(7, "Rock", [i as f64, 0.0, 0.0], 1.0, "dig"));
    }
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    assert!(logs.iter().any(|l| l == "behind=nil too old"), "{logs:?}");
    assert!(logs.iter().any(|l| l == &format!("caught=5 serial={}", 3 + crate::terrain_api::EditFeed::KEEP + 10)), "{logs:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
