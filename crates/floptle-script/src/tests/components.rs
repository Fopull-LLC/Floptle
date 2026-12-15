use super::*;

/// The 2D layer, end to end from Lua: build a grid, paint
/// squares, read them back, and draw sprites into a batch.
#[test]
fn a_script_builds_a_tilemap_and_fills_a_sprite_batch() {
    let dir = std::env::temp_dir().join(format!("floptle_2d_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "flat",
        "\
function start(node)
  node:setTilemap{ cols = 4, rows = 3, tile = 2.0 }
end

function update(node, dt)
  local tm = node:tilemap()
  tm:fill(1)
  tm:set(0, 0, 7)
  tm:set(3, 2, 9)
  tm:set(99, 99, 5)      -- outside the grid: a no-op, not a wrap
  readBack = tm:get(0, 0)
  cols, rows = tm:size()

  -- A node is not a sprite batch until it is told to be one, and taking the
  -- handle in the very next line has to work. A separate node
  -- because Matter is exclusive: a tilemap is not also a batch.
  local nd = find('Batch')
  nd:setSpriteBatch{ size = 1.0 }
  local b = nd:sprites()
  b:draw(1, 2)                                   -- the short form
  b:draw(3, 4, 0, 2.0, 1.5, 6, 1, 0.2, 0.2, 0.5) -- …and the whole thing
  b:draw(5, 6, 0, vec2(1.4, 0.6))                -- squash and stretch
end
",
    );
    let (mut world, e) = world_with_script("flat");
    world.insert(e, floptle_core::Matter::Empty);
    let batch = world.spawn();
    world.insert(batch, Transform::IDENTITY);
    world.insert(batch, floptle_core::Name("Batch".into()));
    world.insert(batch, floptle_core::Matter::Empty);
    let mut host = ScriptHost::new();
    // Two passes: `start` builds the grid, and the writes queued in the
    // first `update` land before the second reads them back.
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    assert!(host.errors().is_empty(), "{:?}", host.errors());

    let Some(floptle_core::Matter::Tilemap { cols, rows, tile, data, .. }) =
        world.get::<floptle_core::Matter>(e)
    else {
        panic!("setTilemap did not make a tilemap: {:?}", world.get::<floptle_core::Matter>(e))
    };
    assert_eq!((*cols, *rows, *tile), (4, 3, 2.0));
    assert_eq!(data.len(), 12, "the grid is sized even with no data given");
    assert_eq!(data[0], 7, "tm:set(0, 0, ..) writes the top-left");
    assert_eq!(data[11], 9, "…and (3, 2) the bottom-right");
    assert_eq!(data[1], 1, "tm:fill covered the rest");
    assert!(data.iter().all(|c| *c != 5), "an out-of-bounds set must not wrap");

    // `setSpriteBatch` made the other node a batch, from Lua alone.
    assert!(
        matches!(
            world.get::<floptle_core::Matter>(batch),
            Some(floptle_core::Matter::SpriteBatch { .. })
        ),
        "setSpriteBatch made it a batch: {:?}",
        world.get::<floptle_core::Matter>(batch)
    );
    host.run(&mut world, &dir, 1.0 / 60.0, 2.0 / 60.0);
    let sprites = world.get::<floptle_core::Sprites>(batch).expect("sprites");
    assert_eq!(sprites.0.len(), 3, "three draws, three sprites");
    assert_eq!(sprites.0[0].pos, [1.0, 2.0, 0.0]);
    assert_eq!(sprites.0[0].tint, [1.0, 1.0, 1.0, 1.0], "the short form is untinted");
    assert_eq!(sprites.0[0].scale, [1.0, 1.0], "…and unscaled");
    assert_eq!(sprites.0[1].cell, 6);
    assert_eq!(sprites.0[1].tint, [1.0, 0.2, 0.2, 0.5], "the per-sprite tint survives");
    assert_eq!(sprites.0[1].scale, [2.0, 2.0], "one number scales both axes");
    assert_eq!(sprites.0[2].scale, [1.4, 0.6], "…and a vec2 stretches one of them");

    // Immediate mode: a pass that draws nothing leaves nothing behind.
    write_script(&dir, "flat", "function update(node, dt)\nend\n");
    host.run(&mut world, &dir, 1.0 / 60.0, 3.0 / 60.0);
    assert!(
        world.get::<floptle_core::Sprites>(batch).is_some_and(|s| s.0.is_empty()),
        "sprites must not survive a frame nobody drew them"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The 2D surface a real tilemap game reaches for, end to end through Lua.
///
/// Every one of these was hand-rolled in both in-house games before it
/// existed, and each hand-rolled copy was wrong in the same way: it
/// duplicated the grid's centring and its row-0-is-the-top convention, and
/// went stale the moment the map was moved. So the test that matters is not
/// "does `set` write a square" — it is "does the world conversion survive the
/// node's transform", which is the part a script cannot check for itself.
#[test]
fn a_script_can_place_read_and_locate_tiles_through_the_handle() {
    let dir = std::env::temp_dir().join(format!("floptle_tiles2d_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "level",
        "\
function start(node)
  node:setTilemap{ cols = 4, rows = 3, tile = 2.0 }
  local tm = node:tilemap()
  tm:fill(0)
  -- A turned tile: rot is degrees clockwise, and the pair reads back canonically.
  tm:set(1, 1, 5, { rot = 90 })
  tm:set(2, 1, 6, { flipX = true })
  -- A rectangle, corners in either order, clipped at the edge.
  tm:fillRect(3, 0, 9, 9, 7)
end

-- The reads live in `update`, because the construction API is DEFERRED: what
-- `start` queued lands in the flush after it, and the scene mirror a handle
-- reads is rebuilt at the top of the next pass. A game reading back its own
-- writes in the same hook is reading the frame before.
function update(node, dt)
  local tm = node:tilemap()
  cols, rows = tm:size()
  edge = tm:tileSize()
  cellAt11, xf11, flip11 = tm:at(1, 1)
  plainGet = tm:get(1, 1)
  -- World <-> cell, through the node's own transform.
  local c = tm:worldAt(0, 0)
  cx, cy = tm:cellAt(c)
  -- …and a point well outside the map is off the map, not clamped to an edge.
  offX, offY = tm:cellAt(vec3(1000, 0, 0))
  clipped = tm:get(3, 2)
end
",
    );
    let (mut world, e) = world_with_script("level");
    world.insert(e, floptle_core::Matter::Empty);
    // A moved, turned and scaled map — the case a Lua copy of the maths gets
    // wrong. If `cellAt(worldAt(0, 0))` still comes back (0, 0) here, the
    // conversion is going through the transform rather than assuming
    // identity.
    world.insert(
        e,
        Transform {
            translation: glam::DVec3::new(37.0, -12.0, 4.0),
            rotation: glam::Quat::from_rotation_z(0.7),
            scale: glam::Vec3::new(1.5, 1.5, 1.0),
        },
    );
    let mut host = ScriptHost::new();
    // Two passes: `start` queues the construction writes, and the second run
    // re-mirrors the scene so the reads see them.
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    assert!(host.errors().is_empty(), "{:?}", host.errors());

    let env = host.instance_env(e.index(), "level").expect("the script ran");
    let num = |k: &str| env.get::<f64>(k).unwrap_or(-999.0);
    assert_eq!((num("cols"), num("rows")), (4.0, 3.0));
    assert_eq!(num("edge"), 2.0, "tm:tileSize is the world edge of one square");

    assert_eq!(num("cellAt11"), 5.0, "tm:at gives the cell");
    assert_eq!(num("xf11"), 90.0, "…and the rotation, in degrees clockwise");
    assert_eq!(num("plainGet"), 5.0, "tm:get strips the orientation");
    assert!(
        !env.get::<bool>("flip11").unwrap_or(true),
        "a pure rotation is not mirrored"
    );

    assert_eq!(
        (num("cx"), num("cy")),
        (0.0, 0.0),
        "worldAt then cellAt must round-trip THROUGH the node's transform"
    );
    assert!(
        env.get::<mlua::Value>("offX").map(|v| v.is_nil()).unwrap_or(false),
        "a point off the map is nil, not clamped to an edge square"
    );
    assert_eq!(num("clipped"), 7.0, "the rectangle clipped to the grid and filled the corner");

    // The component itself carries the packed orientation, so a saved scene
    // records it and the mesh draws it.
    let Some(floptle_core::Matter::Tilemap { data, .. }) =
        world.get::<floptle_core::Matter>(e)
    else {
        panic!("setTilemap did not make a tilemap")
    };
    // row 1, column 1 of a 4-wide grid.
    let turned = data[4 + 1];
    assert_eq!(floptle_core::tile_index(turned), 5);
    assert_eq!(floptle_core::tile_xform(turned), floptle_core::TileXform::new(1, false));
    let mirrored = data[4 + 2];
    assert_eq!(floptle_core::tile_index(mirrored), 6);
    assert!(floptle_core::tile_xform(mirrored).flip_x, "flipX = true must mirror it");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wrong orientation is refused where it was written, not rounded down to
/// something that looks almost right.
#[test]
fn a_bad_tile_orientation_is_refused_at_the_call() {
    let dir = std::env::temp_dir().join(format!("floptle_tilexf_bad_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let cases: &[(&str, &[&str])] = &[
        // 45 degrees is not one of the eight things a square tile can be.
        ("tm:set(0, 0, 1, { rot = 45 })", &["rot = 45", "quarter-turns"]),
        // A typo in an orientation key is a tile placed unturned, silently.
        ("tm:set(0, 0, 1, { flipx = true })", &["flipx", "did you mean `flipX`"]),
        // A resize with nothing to resize to is a mistake, not a no-op.
        ("tm:resize{}", &["cols", "rows"]),
        ("tm:resize{ colls = 4 }", &["colls", "did you mean `cols`"]),
    ];
    for (i, (src, wants)) in cases.iter().enumerate() {
        let name = format!("tbad{i}");
        write_script(
            &dir,
            &name,
            &format!(
                "function start(node)\n  node:setTilemap{{ cols = 2, rows = 2 }}\n  \
                 local tm = node:tilemap()\n  {src}\nend\n"
            ),
        );
        let (mut world, e) = world_with_script(&name);
        world.insert(e, floptle_core::Matter::Empty);
        let mut host = ScriptHost::new();
        host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
        let errs = host.errors().to_vec();
        assert!(!errs.is_empty(), "`{src}` was accepted silently");
        let msg = errs.join(" | ");
        for want in *wants {
            assert!(msg.contains(want), "`{src}` error is missing {want:?}: {msg}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The arena loop that shipped with its walls missing now runs to the end.
///
/// This is the real thing, not a unit test of the converter: a wall tilemap
/// written row by row with the play area punched out of the middle, and a
/// line after the loop that has to be reached. `-1` used to fail the `u32`
/// conversion and raise, so the loop died on the first inside square — two
/// rows in — the mesh kept its padding, and the node never reached the line
/// that positions it. What the player saw was "the walls are not visible".
///
/// The `EMPTY_TILE` global is checked in the same pass because it is what
/// the editor's autocomplete has told people to write since tilemaps
/// shipped; before this it resolved to `nil`, which then also failed to
/// convert.
/// the mirror now reuses a tilemap's buffer instead of
/// reallocating it every sync. The whole risk in that is staleness — a map
/// that changed must still read as changed, on the very next frame — so this
/// writes through the handle, steps frames, and reads back.
#[test]
fn a_reused_tilemap_mirror_still_sees_the_map_change() {
    let dir = std::env::temp_dir().join(format!("floptle_tm_reuse_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "tick",
        "\
function start(node)
  node:setTilemap{ cols = 4, rows = 4, tile = 1.0 }
  frame = 0
  stale = 0
end
function update(node, dt)
  local tm = node:tilemap()
  local got = tm:get(1, 1)
  -- The very first update runs before setTilemap has been applied, so there is
  -- nothing to read yet. From then on, what we read must be exactly what we
  -- wrote last frame — a reused buffer that was not refreshed would hand back
  -- an older number.
  if frame > 0 and got ~= frame then stale = stale + 1 end
  frame = frame + 1
  tm:set(1, 1, frame)
  tm:set(0, 0, stale)
end
",
    );
    let mut world = World::default();
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(
        e,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "tick".into(),
            enabled: true,
            params: vec![],
            refs: vec![],
            strs: Vec::new(),
            pinned_bools: None,
        }]),
    );
    let mut host = ScriptHost::new();
    for _ in 0..4 {
        host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    }
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let Some(Matter::Tilemap { data, .. }) = world.get::<Matter>(e) else {
        panic!("no tilemap")
    };
    assert_eq!(
        floptle_core::tile_index(data[0]),
        0,
        "a frame read a stale grid — the reused buffer was not refreshed"
    );
    // Four runs, the first of which only creates the map: three writes land.
    assert_eq!(
        floptle_core::tile_index(data[5]),
        4,
        "the last write did not reach the ECS"
    );
}

#[test]
fn punching_a_hole_in_a_wall_tilemap_runs_to_the_end_of_the_loop() {
    let dir = std::env::temp_dir().join(format!("floptle_empty_tile_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "arena",
        "\
function start(node)
  local gw, gh, band = 5, 5, 1
  node:setTilemap{ cols = gw, rows = gh, tile = 1.0 }
  local tm = node:tilemap()
  for gy = 0, gh - 1 do
for gx = 0, gw - 1 do
  local inside = gx >= band and gx < gw - band and gy >= band and gy < gh - band
  tm:set(gx, gy, inside and -1 or 4)
end
  end
  -- The three other spellings of empty all have to reach the same value.
  tm:set(2, 2, EMPTY_TILE)
  tm:set(3, 2, tm.EMPTY)
  tm:set(1, 3, nil)
  -- The line after the loop. This is the one the raise used to eat.
  reachedTheEnd = true
end
",
    );
    let (mut world, e) = world_with_script("arena");
    world.insert(e, floptle_core::Matter::Empty);
    let mut host = ScriptHost::new();
    // `start` queues the grid and the writes; the second pass applies them.
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    assert!(host.errors().is_empty(), "a negative cell must not raise: {:?}", host.errors());

    let Some(floptle_core::Matter::Tilemap { data, .. }) =
        world.get::<floptle_core::Matter>(e)
    else {
        panic!("no tilemap")
    };
    // The border is wall on every side — the loop got all the way round,
    // rather than dying on the first square that wanted to be empty.
    for (i, cell) in data.iter().enumerate() {
        let (x, y) = (i as u32 % 5, i as u32 / 5);
        let border = x == 0 || y == 0 || x == 4 || y == 4;
        let want = if border { 4 } else { floptle_core::EMPTY_TILE };
        assert_eq!(*cell, want, "cell ({x}, {y}) is wrong: the play area is the empty part");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sprite survives to the end of the frame whichever pass drew it.
///
/// The batches used to be emptied after every pass, so the fixed pass wiped
/// whatever `update` drew and the late pass wiped that — leaving `lateUpdate`
/// as the only place a draw survived, silently, with no error and nothing on
/// screen. `update` is where every tutorial puts per-frame work and where
/// `draw.*` goes, so the one obvious spelling was the one that could not work.
#[test]
fn a_sprite_drawn_in_any_pass_survives_the_frame() {
    let dir = std::env::temp_dir().join(format!("floptle_0070_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "render",
        "\
frames = 0
function start(node)
  node:setSpriteBatch{ size = 1.0 }
  find('Fixed'):setSpriteBatch{ size = 1.0 }
  find('Late'):setSpriteBatch{ size = 1.0 }
end

-- One batch per pass, so a wipe by a LATER pass is visible as an empty list
-- rather than hidden by the next pass redrawing the same thing.
function update(node, dt)
  frames = frames + 1
  if frames > 2 then return end     -- …and then the game stops drawing entirely
  node:sprites():draw(1, 1)
  node:sprites():draw(2, 2)
end

function fixedUpdate(node, dt)
  if frames > 2 then return end
  find('Fixed'):sprites():draw(3, 3)
end

function lateUpdate(node, dt)
  if frames > 2 then return end
  find('Late'):sprites():draw(4, 4)
end
",
    );
    let (mut world, e) = world_with_script("render");
    world.insert(e, floptle_core::Name("Frame".into()));
    world.insert(e, floptle_core::Matter::Empty);
    let mut named = |n: &str| {
        let b = world.spawn();
        world.insert(b, Transform::IDENTITY);
        world.insert(b, floptle_core::Name(n.into()));
        world.insert(b, floptle_core::Matter::Empty);
        b
    };
    let fixed = named("Fixed");
    let late = named("Late");

    let mut host = ScriptHost::new();
    let count = |world: &World, b| {
        world.get::<floptle_core::Sprites>(b).map(|s| s.0.len()).unwrap_or(0)
    };
    // The driver's whole frame, in its real order.
    for f in 0..2 {
        let t = f as f32 / 60.0;
        host.run(&mut world, &dir, 1.0 / 60.0, t);
        host.run_fixed(&mut world, 1.0 / 60.0, t);
        host.run_late(&mut world, 1.0 / 60.0, t);
        assert!(host.errors().is_empty(), "{:?}", host.errors());

        assert_eq!(count(&world, e), 2, "frame {f}: the `update` draws survived to the end");
        assert_eq!(count(&world, fixed), 1, "frame {f}: so did the `fixedUpdate` draw");
        assert_eq!(count(&world, late), 1, "frame {f}: and the `lateUpdate` draw");
    }

    // Still immediate mode: the frame is the unit, so a frame nobody draws
    // in clears every batch — no pool to grow, nothing to `clear()`.
    host.run(&mut world, &dir, 1.0 / 60.0, 2.0 / 60.0);
    host.run_fixed(&mut world, 1.0 / 60.0, 2.0 / 60.0);
    host.run_late(&mut world, 1.0 / 60.0, 2.0 / 60.0);
    for (b, who) in [(e, "update"), (fixed, "fixedUpdate"), (late, "lateUpdate")] {
        assert_eq!(count(&world, b), 0, "a frame with no draws empties the {who} batch");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `node:sprites()` on a node that is not a batch used to return a handle
/// whose every draw was collected and then dropped by the renderer's own
/// filter — no error, no warning, nothing drawn, ever.
#[test]
fn asking_a_plain_node_for_a_sprite_batch_says_so() {
    let dir = std::env::temp_dir().join(format!("floptle_0062_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "flat",
        "function update(node, dt)\n  local b = node:sprites()\n  b:draw(1, 2)\nend\n",
    );
    let (mut world, e) = world_with_script("flat");
    world.insert(e, floptle_core::Matter::Empty);
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    let errs = host.errors().to_vec();
    assert_eq!(errs.len(), 1, "it must complain: {errs:?}");
    assert!(
        errs[0].contains("setSpriteBatch"),
        "…and name the call that fixes it: {}",
        errs[0]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn particles_api_queues_commands_and_reads_state() {
    let dir = std::env::temp_dir().join("floptle_script_test_vfx");
    let _ = std::fs::create_dir_all(&dir);
    // First frame: not playing → play(). Once the editor reports it playing, read
    // alive() into node.y.
    write_script(
        &dir,
        "smoke",
        "function update(node, dt)\n  local p = node:particles()\n  if p:isPlaying() then node.y = p:alive() else p:play() end\nend\n",
    );
    let (mut world, e) = world_with_script("smoke");
    world.insert(e, ParticleSystem { asset: "vfx/Smoke".into(), play_on_start: false });
    let mut host = ScriptHost::new();

    // Frame 1: empty info → isPlaying() false → the script queues play().
    host.run(&mut world, &dir, 0.1, 0.1);
    let cmds = host.take_vfx_commands();
    assert_eq!(cmds.len(), 1, "play() must queue exactly one command");
    assert!(matches!(cmds[0], (idx, VfxCmd::Play) if idx == e.index()), "wrong cmd: {cmds:?}");

    // Frame 2: the editor reports it playing with 12 alive → the script reads alive().
    host.set_vfx_info(HashMap::from([(
        e.index(),
        VfxInfo { playing: true, alive: 12, asset: "vfx/Smoke".into() },
    )]));
    host.run(&mut world, &dir, 0.1, 0.1);
    assert_eq!(
        world.get::<Transform>(e).unwrap().translation.y,
        12.0,
        "alive() must read the fed count"
    );
    assert!(host.take_vfx_commands().is_empty(), "no play() when already playing");
}

/// Ground truth for the `cond and X or Y` conditional idiom through the real
/// host — with animator method calls in the chain — plus the animator getters
/// reading the fed mirror. Lua's ternary spelling is core syntax; the reported
/// "errors writing statements like that" came from method casing (see
/// `animator_method_typo_names_the_camel_case_fix`), not from the idiom.
#[test]
fn animator_getters_and_conditional_idiom() {
    let dir = std::env::temp_dir().join("floptle_script_test_anim");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "locomotion",
        "function update(node, dt)\n  local anim = node:animator()\n  node.x = anim:isPlaying('Running') and 2 or anim:isPlaying('Walking') and 1 or 0\n  node.y = anim:time() or -1\n  node.z = ((anim:current() == 'Running') and 10 or 0) + #anim:clips()\nend\n",
    );
    let (mut world, e) = world_with_script("locomotion");
    let mut host = ScriptHost::new();

    // The IDE's red-squiggle path must accept the idiom too.
    assert!(
        host.check_syntax(
            "function f(a) return a:isPlaying('R') and 2 or a:isPlaying('W') and 1 or 0 end"
        )
        .is_none(),
        "and/or chain must parse cleanly"
    );

    let info = |state: &str, t: f32, fin: bool| {
        HashMap::from([(
            e.index(),
            AnimInfo {
                layers: vec![("Base".into(), Some(state.into()), t, fin)],
                clips: Rc::new(
                    ["Idle", "Walking", "Running"]
                        .iter()
                        .map(|n| ClipInfo {
                            name: (*n).into(),
                            duration: 1.0,
                            events: Vec::new(),
                        })
                        .collect(),
                ),
            },
        )])
    };
    let pos = |world: &World| world.get::<Transform>(e).unwrap().translation;

    // Running → the chain picks 2; current()/time()/clips() read the mirror.
    host.set_anim_info(info("Running", 0.25, false));
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let p = pos(&world);
    assert_eq!(p.x, 2.0, "isPlaying('Running') and 2 must win");
    assert!((p.y - 0.25).abs() < 1e-5, "time() reads the fed playhead");
    assert_eq!(p.z, 13.0, "current()=='Running' (10) + 3 clips");

    // Walking → the middle arm.
    host.set_anim_info(info("Walking", 1.5, false));
    host.run(&mut world, &dir, 0.1, 0.2);
    assert_eq!(pos(&world).x, 1.0, "isPlaying('Walking') and 1 must win");

    // Running but finished → isPlaying is false → the chain falls to 0.
    host.set_anim_info(info("Running", 2.0, true));
    host.run(&mut world, &dir, 0.1, 0.3);
    assert_eq!(pos(&world).x, 0.0, "a finished one-shot is not 'playing'");

    // No animator mirror at all → every arm false → 0 (and no errors).
    host.set_anim_info(HashMap::new());
    host.run(&mut world, &dir, 0.1, 0.4);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    assert_eq!(pos(&world).x, 0.0);
}

/// A casing typo on an animator method (`anim:IsPlaying`) must fail with a
/// did-you-mean naming the camelCase method — not a bare "attempt to call a
/// nil value". Genuinely unknown keys still index to nil (feature probes).
#[test]
fn animator_method_typo_names_the_camel_case_fix() {
    let dir = std::env::temp_dir().join("floptle_script_test_anim_typo");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "typo",
        "function update(node, dt)\n  if dt < 0.15 then\n    if node:animator().notAThing == nil then node.y = 7 end\n  else\n    node.x = node:animator():IsPlaying('Run') and 2 or 0\n  end\nend\n",
    );
    let (mut world, e) = world_with_script("typo");
    let mut host = ScriptHost::new();
    // Frame 1: the unknown-key probe indexes to nil — no error, the write lands.
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "nil probe must not error: {:?}", host.errors());
    assert_eq!(world.get::<Transform>(e).unwrap().translation.y, 7.0);
    // Frame 2: the casing typo errors with the camelCase suggestion.
    host.run(&mut world, &dir, 0.2, 0.3);
    let errs = host.errors().join("\n");
    assert!(
        errs.contains("did you mean 'isPlaying'"),
        "typo must suggest the camelCase method: {errs}"
    );
}

#[test]
fn audio_play_queues_and_handle_controls() {
    let dir = std::env::temp_dir().join("floptle_script_test_audio");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "sfx",
        "function update(node, dt)\n  local s = audio.play('audio/hit.ogg', 1.0, 2.0, 3.0, { maxDistance = 35, track = 'SFX', endBehavior = 'Destroy' })\n  s:setVolume(0.5)\n  audio.play('audio/music.ogg', { loop = true })\n  audio.track('Music'):setVolume(-6)\nend\n",
    );
    let (mut world, _e) = world_with_script("sfx");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    let cmds = host.take_audio_commands();
    assert_eq!(cmds.len(), 4, "expected play+setVolume+play+trackVolume: {cmds:?}");
    let AudioCmd::Play { handle, clip, at, params, .. } = &cmds[0] else {
        panic!("first cmd must be Play: {cmds:?}")
    };
    assert_eq!(clip, "audio/hit.ogg");
    assert!(matches!(at, AudioAt::Pos([1.0, 2.0, 3.0])), "positional play: {at:?}");
    assert_eq!(params.max_distance, 35.0);
    assert_eq!(params.track, "SFX");
    assert_eq!(params.end, floptle_audio::EndBehavior::Destroy);
    assert!(
        matches!(&cmds[1], AudioCmd::SetParam { handle: h, field, value }
            if h == handle && field == "volume" && *value == 0.5),
        "handle setter must target the played sound: {cmds:?}"
    );
    let AudioCmd::Play { at: at2, params: p2, .. } = &cmds[2] else {
        panic!("third cmd must be the flat play: {cmds:?}")
    };
    assert!(matches!(at2, AudioAt::Flat), "opts-only play is flat: {at2:?}");
    assert_eq!(p2.end, floptle_audio::EndBehavior::Loop, "loop = true shorthand");
    assert!(
        matches!(&cmds[3], AudioCmd::TrackVolume { track, db } if track == "Music" && *db == -6.0),
        "mixer track handle: {cmds:?}"
    );
    assert!(host.take_audio_commands().is_empty(), "drained");
}

/// **Streaming, fades and crossfades reach the engine by name, and anything
/// else is refused by name.** `stream`, `fadeIn` and `fadeCurve` ride on the
/// play; `sound:stop{ fade }` carries its fade; `audio.crossfade` fades in the
/// new sound over its seconds and names the sound it takes over from. A plain
/// `audio.play` starts exactly as before, and a plain `stop()` is the usual
/// declick. Misspelled or misplaced options are errors that say what was
/// wrong.
#[test]
fn streaming_fades_and_crossfades_reach_the_engine() {
    use crate::{PlayStart, StopFade};
    use floptle_audio::FadeCurve;
    let dir = std::env::temp_dir().join("floptle_script_test_audio_fades");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "music",
        "function start(node)\n\
         \x20 local a = audio.play('music/area1.ogg', { stream = true, fadeIn = 2, loop = true })\n\
         \x20 local b = audio.crossfade(a, 'music/area2.ogg', 3, { loop = true, fadeCurve = 'linear', volume = 0.8 })\n\
         \x20 b:stop{ fade = 1.5, curve = 'Linear' }\n\
         \x20 a:stop()\n\
         \x20 audio.play('sfx/hit.ogg', { stream = false })\n\
         \x20 audio.crossfade(nil, 'music/area3.ogg', 0.5)\n\
         \x20 for _, bad in ipairs({\n\
         \x20   function() audio.play('x.ogg', { fadein = 1 }) end,\n\
         \x20   function() audio.play('x.ogg', { fadeIn = -1 }) end,\n\
         \x20   function() audio.play('x.ogg', { stream = 1 }) end,\n\
         \x20   function() audio.play('x.ogg', { fadeCurve = 'sine' }) end,\n\
         \x20   function() a:stop{ fade = 1, nonesuch = 2 } end,\n\
         \x20   function() a:stop(2) end,\n\
         \x20   function() audio.crossfade(a, 'x.ogg', 1, { fadeIn = 2 }) end,\n\
         \x20   function() audio.crossfade(a, 'x.ogg', 1, { maxDistance = 2 }) end,\n\
         \x20   function() audio.crossfade('a', 'x.ogg', 1) end,\n\
         \x20 }) do\n\
         \x20   local ok, e = pcall(bad)\n\
         \x20   print(tostring(ok) .. ' | ' .. tostring(e))\n\
         \x20 end\n\
         end\n",
    );
    let (mut world, _e) = world_with_script("music");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    let refused: Vec<&String> = said.iter().filter(|l| l.starts_with("false | ")).collect();
    assert_eq!(refused.len(), 9, "every bad call is refused: {said:#?}");
    for (line, why) in refused.iter().zip([
        "no option called `fadein` (did you mean `fadeIn`?)",
        "`fadeIn = -1` is outside",
        "`stream` takes true or false",
        "`fadeCurve = \"sine\"` is not a name I know — it takes equalPower, linear",
        "sound:stop: no option called `nonesuch`",
        "sound:stop: takes nothing, or options by name",
        "the crossfade's seconds are its fade in",
        "audio.crossfade: no option called `maxDistance`",
        "`from` is a sound audio.play returned, or nil",
    ]) {
        assert!(line.contains(why), "expected {why:?} in {line:?}");
    }

    let cmds = host.take_audio_commands();
    let plays: Vec<(&u32, &String, &floptle_audio::PlayParams, &PlayStart)> = cmds
        .iter()
        .filter_map(|c| match c {
            AudioCmd::Play { handle, clip, params, start, .. } => Some((handle, clip, &**params, &**start)),
            _ => None,
        })
        .collect();
    assert_eq!(plays.len(), 4, "{cmds:?}");
    let (a, _, _, sa) = plays[0];
    assert_eq!(*sa, PlayStart { stream: Some(true), fade_in: Some(2.0), ..Default::default() });
    let (b, clip, pb, sb) = plays[1];
    assert_eq!(clip, "music/area2.ogg");
    assert_eq!(*sb, PlayStart { stream: None, fade_in: Some(3.0), fade_curve: FadeCurve::Linear, replaces: Some(*a) });
    assert_eq!((pb.volume, pb.end, pb.mode), (0.8, floptle_audio::EndBehavior::Loop, floptle_audio::SpatialMode::Flat));
    assert_eq!(*plays[2].3, PlayStart { stream: Some(false), ..Default::default() }, "stream = false");
    assert_eq!(*plays[3].3, PlayStart { fade_in: Some(0.5), ..Default::default() }, "a crossfade from nothing");
    let stops: Vec<(u32, Option<StopFade>)> = cmds
        .iter()
        .filter_map(|c| match c {
            AudioCmd::Stop { handle, fade } => Some((*handle, *fade)),
            _ => None,
        })
        .collect();
    assert_eq!(
        stops,
        vec![(*b, Some(StopFade { secs: 1.5, curve: FadeCurve::Linear })), (*a, None)],
        "a faded stop carries its fade; a plain one carries none"
    );
}

/// **A sound joins a voice group, and a script caps the group.** `group`
/// and `priority` reach the play parameters, `audio.limit` reaches the
/// engine (nil lifts the cap), and `audio.groupCount` reads the count the
/// mixer published. A sound that names no group carries none.
#[test]
fn voice_group_options_and_limits_reach_the_engine() {
    let dir = std::env::temp_dir().join("floptle_script_test_voice_groups");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "splash",
        "function start(node)\n\
         \x20 audio.limit('water', 8)\n\
         \x20 audio.limit('steps', nil)\n\
         \x20 audio.play('audio/splash.ogg', 1, 2, 3, { group = 'water', priority = 3 })\n\
         \x20 audio.play('audio/ding.ogg')\n\
         \x20 node.x = audio.groupCount('water')\n\
         \x20 node.y = audio.groupCount('nope')\n\
         \x20 local ok, e = pcall(audio.limit, 'water', -1)\n\
         \x20 print(tostring(ok) .. ' ' .. tostring(e))\n\
         \x20 local ok2, e2 = pcall(audio.play, 'audio/a.ogg', { group = 4 })\n\
         \x20 print(tostring(ok2) .. ' ' .. tostring(e2))\n\
         end\n",
    );
    let (mut world, e) = world_with_script("splash");
    let mut host = ScriptHost::new();
    host.set_audio_info(AudioInfo { groups: vec![("water".into(), 5)], ..Default::default() });
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said = host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n");
    assert!(said.contains("false") && said.contains("maxVoices is 0 or more"), "{said}");
    assert!(said.contains("`group` takes a group name"), "{said}");

    let cmds = host.take_audio_commands();
    assert!(
        matches!(&cmds[0], AudioCmd::GroupLimit { group, max: Some(8) } if group == "water"),
        "{cmds:?}"
    );
    assert!(matches!(&cmds[1], AudioCmd::GroupLimit { group, max: None } if group == "steps"), "{cmds:?}");
    let AudioCmd::Play { params, .. } = &cmds[2] else { panic!("{cmds:?}") };
    assert_eq!((params.group.as_str(), params.priority), ("water", 3));
    let AudioCmd::Play { params: plain, .. } = &cmds[3] else { panic!("{cmds:?}") };
    assert_eq!((plain.group.as_str(), plain.priority), ("", 0), "a sound that names no group");
    let tr = world.get::<Transform>(e).unwrap().translation;
    assert_eq!((tr.x, tr.y), (5.0, 0.0), "audio.groupCount reads the mixer's count");
}

#[test]
fn node_sound_handle_and_component_mirror() {
    let dir = std::env::temp_dir().join("floptle_script_test_audio_src");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "alarm",
        "function update(node, dt)\n  if not node:sound():isPlaying() then node:sound():play() end\n  node:getcomponent('AudioSource').volume = 0.25\nend\n",
    );
    let (mut world, e) = world_with_script("alarm");
    world.insert(e, floptle_audio::AudioSource { clip: "audio/alarm.ogg".into(), ..Default::default() });
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    let cmds = host.take_audio_commands();
    assert!(
        matches!(cmds.as_slice(), [AudioCmd::SourcePlay { ent }] if *ent == e.index()),
        "not playing -> one SourcePlay: {cmds:?}"
    );
    assert_eq!(
        world.get::<floptle_audio::AudioSource>(e).unwrap().params.volume,
        0.25,
        "component mirror write must land on the ECS"
    );

    // Once the mirror says it's playing, no more play commands.
    let mut info = AudioInfo::default();
    info.sources.insert(
        e.index(),
        AudioPlayState { playing: true, paused: false, position: 0.5, loading: false, audible: 0.0 },
    );
    host.set_audio_info(info);
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.take_audio_commands().is_empty(), "no play() when already playing");
}

#[test]
fn spawn_effect_global_queues_a_one_shot() {
    let dir = std::env::temp_dir().join("floptle_script_test_spawnfx");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "boom",
        "function update(node, dt)\n  spawnEffect('vfx/Impact', 1.0, 2.0, 3.0)\nend\n",
    );
    let (mut world, _e) = world_with_script("boom");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    let spawns = host.take_spawn_effects();
    assert_eq!(spawns.len(), 1, "one spawnEffect call = one queued one-shot");
    assert_eq!(spawns[0].key, "vfx/Impact");
    assert_eq!(spawns[0].pos, [1.0, 2.0, 3.0]);
    assert!(host.take_spawn_effects().is_empty(), "drained");
}

/// The full form reads every option, and the frame is the node passed.
#[test]
fn spawn_effect_reads_a_point_and_its_options() {
    let dir = std::env::temp_dir().join(format!("floptle_spawnfx_opts_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "boom",
        "function update(node, dt)\n\
         \x20 spawnEffect('vfx/Dust', vec3(1, 2, 3), { normal = vec3(0, 0, 1), scale = 2, intensity = 0.5,\n\
         \x20   tint = color(0.5, 0.25, 1), vel = vec3(4, 0, 0), frame = node })\n\
         end\n",
    );
    let (mut world, e) = world_with_script("boom");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let fx = host.take_spawn_effects().pop().expect("queued");
    assert_eq!(fx.pos, [1.0, 2.0, 3.0]);
    assert_eq!(fx.normal, Some([0.0, 0.0, 1.0]));
    assert_eq!(fx.scale, Some(2.0));
    assert_eq!(fx.intensity, Some(0.5));
    assert_eq!(fx.tint, Some([0.5, 0.25, 1.0, 1.0]));
    assert_eq!(fx.vel, [4.0, 0.0, 0.0]);
    assert_eq!(fx.frame, Some(e.index()));
}

#[test]
fn getcomponent_toggles_particle_play_on_start() {
    let dir = std::env::temp_dir().join("floptle_script_test_vfx_comp");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "arm",
        "function update(node, dt)\n  node:getcomponent('ParticleSystem').play_on_start = 1\nend\n",
    );
    let (mut world, e) = world_with_script("arm");
    world.insert(e, ParticleSystem { asset: "vfx/Smoke".into(), play_on_start: false });
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(world.get::<ParticleSystem>(e).unwrap().play_on_start, "field must flush to the ECS");
}

/// The sprite component as a handle — `node:sprite()` — plus the call that
/// used to fail in total silence.
///
/// A 2D character flips on a turn, which is one boolean written every frame.
/// The only route was `node:setSprite{ flipX = }`, and written positionally
/// — `setSprite{ 8, 1, flipX }`, which is what somebody reaching for a
/// six-argument call writes — every key read back as absent, so the call
/// re-set the sprite to exactly what it already was: the print said `true`,
/// the Inspector said nothing, and there was no error anywhere.
#[test]
fn a_script_reads_and_writes_the_sprite_component() {
    use floptle_core::Matter;

    let dir = std::env::temp_dir().join("floptle_script_test_sprite_handle");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "hero",
        concat!(
            "function start(node)\n",
            "  local sp = node:sprite()\n",
            "  sp.flipX = true\n",
            "  sp.cell = 4\n",
            "  sp.pivotY = 0\n",
            // Read-your-writes: the queue applies after the pass, so a
            // handle that could only see the mirror would answer with the
            // value from before the line above it.
            "  log('flipX reads ' .. tostring(sp.flipX))\n",
            "  log('cell reads ' .. tostring(sp.cell))\n",
            // The generic component route has to answer with a boolean:
            // 0 is truthy in Lua, so a number makes `if sp.flipY then`
            // always taken.
            "  local c = node:getcomponent('Sprite')\n",
            "  log('component flipY is a ' .. type(c.flipY))\n",
            // And the positional call raises instead of doing nothing.
            "  local ok, err = pcall(function() node:setSprite{ 8, 1, true } end)\n",
            "  log('positional: ' .. tostring(ok) .. ' ' .. tostring(err))\n",
            "end\n",
        ),
    );

    let mut world = World::default();
    let hero = world.spawn();
    world.insert(hero, Transform::IDENTITY);
    world.insert(
        hero,
        Matter::Sprite {
            ppu: 32.0,
            size: 1.0,
            cell: 0,
            flip_x: false,
            flip_y: false,
            pivot: [0.5, 0.5],
        },
    );
    world.insert(
        hero,
        Scripts(vec![floptle_core::ScriptInst {
            kind: "hero".into(),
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

    let Some(Matter::Sprite { cell, flip_x, pivot, ppu, .. }) = world.get::<Matter>(hero)
    else {
        panic!("the node stopped being a sprite")
    };
    assert!(*flip_x, "sp.flipX = true must reach the component the renderer reads");
    assert_eq!(*cell, 4, "sp.cell = 4 must reach the component");
    assert_eq!(pivot[1], 0.0, "sp.pivotY = 0 puts the origin at the feet");
    assert_eq!(pivot[0], 0.5, "…and leaves the axis it did not name alone");
    assert_eq!(*ppu, 32.0, "an untouched field keeps what the node had");

    let logs: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
    let said = |what: &str| {
        assert!(logs.iter().any(|l| l.contains(what)), "no log said {what:?}: {logs:?}");
    };
    said("flipX reads true");
    said("cell reads 4");
    said("component flipY is a boolean");
    said("positional: false");
    said("setSprite");
    assert!(
        logs.iter().any(|l| l.contains("positional") && l.contains("pivotX")),
        "the refusal must name the keys it does read: {logs:?}"
    );
}

/// A sprite frame lands on whichever thing owns the cell.
///
/// A `Matter::Sprite` carries its own `cell` and its Material's is unused,
/// so writing the Material's for a Sprite node would set a number the
/// Inspector shows and nothing draws — the worst kind of wrong, because it
/// looks like it worked.
#[test]
fn a_sprite_frame_writes_the_cell_the_node_actually_reads() {
    use floptle_core::{Material, Matter};

    // A plane wearing a material: the Material's cell is the live one.
    let mut world = World::default();
    let plane = world.spawn();
    world.insert(plane, Transform::IDENTITY);
    world.insert(plane, Matter::Primitive { shape: floptle_core::Shape::Plane, color: [1.0; 3] });
    world.insert(plane, Material::default());
    crate::apply_sprite_frame(&mut world, plane, "art/hero.png", 8, 4, 5);
    let m = world.get::<Material>(plane).unwrap();
    assert_eq!(m.texture.as_deref(), Some("art/hero.png"));
    assert_eq!((m.sheet_cols, m.sheet_rows, m.cell), (8, 4, 5));

    // A Sprite node: the cell is on the Matter, and the Material's must be
    // left alone rather than set to a number nothing looks at.
    let sprite = world.spawn();
    world.insert(sprite, Transform::IDENTITY);
    world.insert(
        sprite,
        Matter::Sprite { ppu: 32.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] },
    );
    world.insert(sprite, Material::default());
    crate::apply_sprite_frame(&mut world, sprite, "art/hero.png", 8, 4, 5);
    let Some(Matter::Sprite { cell, .. }) = world.get::<Matter>(sprite) else {
        panic!("not a sprite any more")
    };
    assert_eq!(*cell, 5, "the Sprite's own cell is the one that draws");
    let m = world.get::<Material>(sprite).unwrap();
    assert_eq!((m.sheet_cols, m.sheet_rows), (8, 4), "the grid is still the Material's");
    assert_eq!(m.cell, 0, "the Material's cell is unused here and must not be written");

    // …and reading it back gives what playing it put in — the two halves a
    // record-then-play round trip depends on.
    assert_eq!(
        crate::read_sprite_frame(&world, sprite),
        Some(("art/hero.png".to_string(), 8, 4, 5))
    );
    assert_eq!(
        crate::read_sprite_frame(&world, plane),
        Some(("art/hero.png".to_string(), 8, 4, 5))
    );
}

/// `anim:events` / `anim:duration` expose the authored clip data so a game can bake
/// integer frame data at load, instead of letting float playback events drive
/// gameplay (which stepped playback quantises and a prediction replay never re-fires).
/// They read the asset mirror, so they answer in `start()` — before anything has
/// played a frame.
#[test]
fn animator_exposes_authored_clip_events_and_duration() {
    let dir = std::env::temp_dir().join("floptle_script_test_anim_events");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "bake",
        "function start(node)\n\
           local a = node:animator()\n\
           local dur = a:duration('Punch')\n\
           local evs = a:events('Punch')\n\
           -- 12 gameplay frames over the clip: which frame is the hitbox on?\n\
           for _, e in ipairs(evs) do\n\
             if e.func == 'onHitboxStart' then\n\
               node.x = math.floor(e.t / dur * 12 + 0.5)\n\
             end\n\
           end\n\
           node.y = #evs\n\
           node.z = (a:events('NoSuchClip') == nil) and 1 or 0\n\
         end\n\
         function update(node, dt) end\n",
    );
    let (mut world, e) = world_with_script("bake");
    let mut host = ScriptHost::new();
    host.set_anim_info(HashMap::from([(
        e.index(),
        AnimInfo {
            layers: vec![("Base".into(), None, 0.0, false)],
            clips: Rc::new(vec![ClipInfo {
                name: "Punch".into(),
                duration: 0.5,
                events: vec![(0.125, "onHitboxStart".into()), (0.25, "onHitboxEnd".into())],
            }]),
        },
    )]));
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
    let tr = world.get::<Transform>(e).unwrap().translation;
    assert_eq!(tr.x, 3.0, "0.125s of a 0.5s clip over 12 frames is frame 3");
    assert_eq!(tr.y, 2.0, "both authored events came through");
    assert_eq!(tr.z, 1.0, "an unknown clip reads nil rather than erroring");
}

/// **A sound and a remote voice can both sit partly in a reverb.**
/// `sends` and `lowpass` on `audio.play` and `voice.attach` reach their
/// parameters, `:setSend` and `:setLowpass` retune them, and a mode or falloff
/// the engine would not understand raises on a voice exactly as it does on
/// `audio.play`.
#[test]
fn sends_lowpass_and_strict_voice_options_reach_their_commands() {
    let dir = std::env::temp_dir().join("floptle_script_test_sends");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "wet",
        "function start(node)\n\
         \x20 local s = audio.play('audio/hit.ogg', { sends = { ['Verb Large'] = 0.4, Room = 0.25 }, lowpass = 900 })\n\
         \x20 s:setSend('Room', 0)\n\
         \x20 s:setLowpass(2000)\n\
         \x20 voice.attach(7, node, { track = 'Voice', sends = { Hall = 0.6 }, lowpass = 850 })\n\
         \x20 local src = voice.source(7)\n\
         \x20 src:setSend('Hall', 0.3)\n\
         \x20 src:setLowpass(0)\n\
         \x20 voice.setAutoGain(false)\n\
         \x20 voice.setInputGain(6)\n\
         \x20 local ok1, e1 = pcall(voice.attach, 7, node, { mode = 'spacial' })\n\
         \x20 local ok2, e2 = pcall(function() src:setFalloff('exponentail') end)\n\
         \x20 print(tostring(ok1) .. ' ' .. tostring(e1))\n\
         \x20 print(tostring(ok2) .. ' ' .. tostring(e2))\n\
         end\n",
    );
    let (mut world, _e) = world_with_script("wet");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said = host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n");
    assert!(said.contains("false") && said.contains("`mode = \"spacial\"` is not a name I know"), "{said}");
    assert!(said.contains("`falloff = \"exponentail\"` is not a name I know"), "{said}");

    let audio = host.take_audio_commands();
    let AudioCmd::Play { params, handle, .. } = &audio[0] else { panic!("{audio:?}") };
    let level = |t: &str| params.sends.iter().find(|s| s.track == t).map(|s| s.level);
    assert_eq!((level("Verb Large"), level("Room"), params.lowpass), (Some(0.4), Some(0.25), 900.0));
    assert!(
        matches!(&audio[1], AudioCmd::SetSend { handle: h, track, level } if h == handle && track == "Room" && *level == 0.0),
        "{audio:?}"
    );
    assert!(
        matches!(&audio[2], AudioCmd::SetParam { field, value, .. } if field == "lowpass" && *value == 2000.0),
        "{audio:?}"
    );

    let voice = host.take_voice_commands();
    let attach = voice.iter().find_map(|c| match c {
        crate::VoiceCmd::Attach { peer: 7, opts, .. } => Some(opts.clone()),
        _ => None,
    });
    let attach = attach.expect("the attach");
    assert_eq!((attach.sends.clone(), attach.lowpass), (vec![("Hall".to_string(), 0.6)], Some(850.0)));
    let params: Vec<_> = voice
        .iter()
        .filter_map(|c| match c {
            crate::VoiceCmd::Params { peer: 7, opts } => Some(opts.clone()),
            _ => None,
        })
        .collect();
    assert!(params.iter().any(|o| o.sends == vec![("Hall".to_string(), 0.3)]), "{params:?}");
    assert!(params.iter().any(|o| o.lowpass == Some(0.0)), "{params:?}");
    assert!(voice.contains(&crate::VoiceCmd::AutoGain { on: false }), "{voice:?}");
    assert!(voice.contains(&crate::VoiceCmd::InputGain { db: 6.0 }), "{voice:?}");
    assert_eq!(voice.iter().filter(|c| matches!(c, crate::VoiceCmd::Attach { .. })).count(), 1, "the typo'd attach was queued anyway");
}

/// `tm:path` goes round the solid tiles, and says when it cannot get there.
#[test]
fn a_tilemap_path_goes_round_its_walls() {
    let dir = std::env::temp_dir().join(format!("floptle_tilepath_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "walker",
        "\
function start(node)
  node:setTilemap{ cols = 5, rows = 3, tile = 1.0, tileset = \"tilesets/w.tileset.ron\" }
  local tm = node:tilemap()
  tm:fill(-1)
  -- A wall down column 2, open only on the bottom row.
  tm:set(2, 0, 1)
  tm:set(2, 1, 1)
end

function update(node, dt)
  local tm = node:tilemap()
  local path, ok = tm:path(tm:worldAt(0, 0), tm:worldAt(4, 0))
  reached = ok
  steps = #path
  hitWall = false
  lowest = 0
  for _, p in ipairs(path) do
    local x, y = tm:cellAt(p)
    if tm:solid(x, y) then hitWall = true end
    if y > lowest then lowest = y end
  end
  tm:set(2, 2, 1)
end
",
    );
    let (mut world, e) = world_with_script("walker");
    world.insert(e, floptle_core::Matter::Empty);
    let mut set = floptle_tiles::TileSet { name: "w".into(), sheet_cols: 2, sheet_rows: 1, ..Default::default() };
    set.info_mut(1).collision = floptle_tiles::TileCollision::Full;
    let mut host = ScriptHost::new();
    host.set_tilesets([("tilesets/w.tileset.ron".to_string(), set)].into_iter().collect());
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let env = host.instance_env(e.index(), "walker").unwrap();
    assert!(env.get::<bool>("reached").unwrap());
    assert!(!env.get::<bool>("hitWall").unwrap(), "the path must never stand on a solid tile");
    assert_eq!(env.get::<f64>("lowest").unwrap(), 2.0, "it goes down to the gap in the wall");
    // The gap is filled now; the next pass finds no way through.
    host.run(&mut world, &dir, 1.0 / 60.0, 2.0 / 60.0);
    assert!(!env.get::<bool>("reached").unwrap(), "a sealed wall cannot be crossed");
    let _ = std::fs::remove_dir_all(&dir);
}

/// On an isometric map `tm:worldAt` and `tm:cellAt` are the diamonds': every
/// cell's centre comes back to that cell, and two cells in a row are half a
/// tile apart across and a quarter down, not a tile apart.
#[test]
fn an_isometric_map_converts_by_its_diamonds() {
    let dir = std::env::temp_dir().join(format!("floptle_isocell_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "iso",
        "\
function start(node)
  node:setTilemap{ cols = 4, rows = 3, tile = 2.0, tileset = \"tilesets/iso.tileset.ron\" }
end
function update(node, dt)
  local tm = node:tilemap()
  roundTrip = true
  for y = 0, 2 do
    for x = 0, 3 do
      local cx, cy = tm:cellAt(tm:worldAt(x, y))
      if cx ~= x or cy ~= y then roundTrip = false end
    end
  end
  local a, b = tm:worldAt(0, 0), tm:worldAt(1, 0)
  dx, dy = b.x - a.x, b.y - a.y
end
",
    );
    let (mut world, e) = world_with_script("iso");
    world.insert(e, floptle_core::Matter::Empty);
    let set = floptle_tiles::TileSet { grid: floptle_tiles::GridShape::Isometric, ..Default::default() };
    let mut host = ScriptHost::new();
    host.set_tilesets([("tilesets/iso.tileset.ron".to_string(), set)].into_iter().collect());
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let env = host.instance_env(e.index(), "iso").unwrap();
    assert!(env.get::<bool>("roundTrip").unwrap(), "a cell's centre must pick that cell");
    assert_eq!((env.get::<f64>("dx").unwrap(), env.get::<f64>("dy").unwrap()), (1.0, -0.5));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `scene.load{ fade, color }` queues a fading swap; a fade on a layer is
/// refused, since a layer has nothing to swap.
#[test]
fn scene_load_takes_a_fade_and_its_colour() {
    let dir = std::env::temp_dir().join(format!("floptle_scenefade_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "door",
        "function start(node)\n  scene.load('next', { fade = 0.8, color = {1, 0.5, 0} })\n  ok = pcall(scene.load, 'x', { fade = 1, additive = true })\nend\n",
    );
    let (mut world, e) = world_with_script("door");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let reqs = host.take_scene_requests();
    assert_eq!(
        reqs,
        vec![crate::SceneRequest::Load {
            name: "next".into(),
            fade: Some(crate::SceneFade { seconds: 0.8, color: [1.0, 0.5, 0.0, 1.0] }),
        }]
    );
    let env = host.instance_env(e.index(), "door").unwrap();
    assert!(!env.get::<bool>("ok").unwrap(), "a fading layer must be refused");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A celestial body reads back, and its sky is a script's to set.** A
/// weather script reads the clouds it is about to change through
/// `getcomponent`, writes a storm deck there, and sets the aureole through
/// `setCelestial`; both reach the component.
#[test]
fn a_script_reads_and_styles_a_celestial_bodys_sky() {
    use floptle_core::CelestialBody;
    let dir = std::env::temp_dir().join("floptle_script_test_celestial_sky");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "weather",
        concat!(
            "function update(node, dt)\n",
            "  local c = node:getcomponent('CelestialBody')\n",
            "  node.x = c.clouds + c.cloudHeight\n",
            "  c.cloudDarkness = 0.8\n",
            "  c.cloudColorR = 0.4\n",
            "  node:setCelestial{ aureole = 2.5, aureoleSize = 0.5, cloudColor = {0.4, 0.45, 0.5}, cloudHeight = 0.6 }\n",
            "end\n",
        ),
    );
    let (mut world, e) = world_with_script("weather");
    world.insert(e, CelestialBody { clouds: 0.3, ..Default::default() });
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let c = world.get::<CelestialBody>(e).unwrap();
    let read = world.get::<floptle_core::Transform>(e).unwrap().translation.x;
    assert!((read - 0.65).abs() < 1e-4, "clouds + cloudHeight read back as {read}");
    assert!((c.cloud_darkness - 0.8).abs() < 1e-6, "cloudDarkness {}", c.cloud_darkness);
    assert!((c.aureole - 2.5).abs() < 1e-6 && (c.aureole_size - 0.5).abs() < 1e-6);
    assert_eq!(c.cloud_color, [0.4, 0.45, 0.5]);
    assert!((c.cloud_height - 0.6).abs() < 1e-6);
}

/// **A cloud layer is a script's to make, steer and take away.** A script
/// makes a layer on a planet (a shell, since it is on a CelestialBody), points
/// it at a map's alpha channel with remaps and a wind, reads its numbers back
/// through `getcomponent` and writes one there; a second node's layer is taken
/// off. A misspelt word is refused at the call.
#[test]
fn a_script_makes_steers_and_removes_a_cloud_layer() {
    use floptle_core::{CloudGeometry, CloudLayer};
    let dir = std::env::temp_dir().join(format!("floptle_cloud_layer_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "weather",
        concat!(
            "local made = false\n",
            "function update(node, dt)\n",
            "  if not made then\n",
            "    made = true\n",
            "    node:setCloudLayer{ map = 'gpu:3', coverageChannel = 'a', coverageRemap = {0.2, 0.9}, wind = {4, 0, -2}, ",
            "top = 0.7, autoAdvance = false, tint = {1, 0.9, 0.8} }\n",
            "    return\n",
            "  end\n",
            "  local c = node:getcomponent('CloudLayer')\n",
            "  node.x = c.windX + c.coverageHi + c.coverageChannel\n",
            "  if c.map ~= 'gpu:3' or c.geometry ~= 'sphere' or c.units ~= 'atmosphere' or c.body ~= '' then\n",
            "    error('text fields read back as ' .. tostring(c.map) .. ' ' .. tostring(c.geometry) .. ' ' .. tostring(c.units) .. ' ' .. tostring(c.body))\n",
            "  end\n",
            "  c.map = 'gpu:5'\n",
            "  weather.setCloudQuality{ steps = 32 }\n",
            "  weather.setCloudQuality{ scale = 0.25 }\n",
            "  local q = weather.cloudQuality()\n",
            "  if q.steps ~= 32 or q.scale ~= 0.25 then error('cloudQuality read back ' .. q.steps .. ' ' .. q.scale) end\n",
            "  if pcall(function() weather.setCloudQuality{ resolution = 1 } end) then error('an unknown quality key was accepted') end\n",
            "  c.coverage = 0.25\n",
            "  c.offsetX = 120\n",
            "  local ok, err = pcall(function() node:setCloudLayer{ geometry = 'cube' } end)\n",
            "  node.y = ok and 1 or 0\n",
            "  find('Other'):removeCloudLayer()\n",
            "  local f, u, v = weather.cubeFace(vec3(0, 0, 2))\n",
            "  local back = weather.cubeDir(weather.cubeFace(vec3(1, 2, -3)))\n",
            "  node.z = f * 10 + u + v + (back - vec3(1, 2, -3):normalized()):length()\n",
            "end\n",
        ),
    );
    let (mut world, e) = world_with_script("weather");
    world.insert(e, floptle_core::CelestialBody::default());
    let other = world.spawn();
    world.insert(other, floptle_core::Name("Other".into()));
    world.insert(other, floptle_core::Transform::default());
    world.insert(other, CloudLayer::default());
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let c = world.get::<CloudLayer>(e).expect("the script made a layer").clone();
    assert_eq!(c.geometry, CloudGeometry::Sphere, "a layer made on a planet is a shell round it");
    assert_eq!(c.map, "gpu:3");
    assert_eq!(c.coverage_channel, 3);
    assert_eq!(c.coverage_remap, [0.2, 0.9]);
    assert_eq!(c.wind, [4.0, 0.0, -2.0]);
    assert!(!c.auto_advance);
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let t = world.get::<floptle_core::Transform>(e).unwrap().translation;
    assert!((t.x - (4.0 + 0.9 + 3.0)).abs() < 1e-4, "windX + coverageHi + coverageChannel read back as {}", t.x);
    assert_eq!(t.y, 0.0, "a geometry of 'cube' was accepted");
    assert!((t.z - 40.0).abs() < 1e-4, "weather.cubeFace put +Z off its face's middle, or cubeDir did not lead back: {}", t.z);
    let c = world.get::<CloudLayer>(e).unwrap();
    assert!((c.coverage - 0.25).abs() < 1e-6 && c.offset[0] == 120.0, "the component writes did not land: {c:?}");
    assert_eq!(c.map, "gpu:5", "a text field written through the component did not land");
    assert_eq!(host.cloud_quality(), (0.25, 32), "weather.setCloudQuality did not reach the host");
    assert!(world.get::<CloudLayer>(other).is_none(), "removeCloudLayer left the layer on");
}

/// **Turning a camera on through its component makes it the only one on**, as
/// `setCamera{ active = true }` and the Inspector do. Two cameras, the first
/// active; the second's component is set `active = true`. The first reads
/// false at once, the world agrees after the frame, and the view is the
/// second's. The component's `projection` reads and writes by the names
/// `setCamera` takes.
#[test]
fn a_camera_turned_on_from_its_component_is_the_only_one_on() {
    let dir = std::env::temp_dir().join(format!("floptle_cam_active_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "rig",
        "\
frame = 0
function update(node, dt)
  frame = frame + 1
  local a = find('CamA'):getComponent('Camera')
  local b = find('CamB'):getComponent('Camera')
  if frame == 1 then
    b.active = true
    print('same ' .. tostring(a.active) .. ' ' .. tostring(b.active))
  elseif frame == 2 then
    print('next ' .. tostring(a.active) .. ' ' .. tostring(b.active))
    b.projection = 'ortho'
    print('wrote ' .. b.projection)
  elseif frame == 3 then
    print('projection ' .. a.projection .. ' ' .. b.projection)
    local ok, err = pcall(function() b.projection = 'fisheye' end)
    print('refused ' .. tostring(not ok) .. ' ' .. tostring(err))
  end
end
",
    );
    let (mut world, _) = world_with_script("rig");
    let cam = |world: &mut World, name: &str, active: bool| {
        let c = world.spawn();
        world.insert(c, Transform::IDENTITY);
        world.insert(c, floptle_core::Name(name.into()));
        world.insert(
            c,
            floptle_core::Matter::Camera {
                fov_y: 1.0,
                active,
                target: String::new(),
                cull_mask: u32::MAX,
                target_w: floptle_core::Matter::TARGET_W,
                target_h: floptle_core::Matter::TARGET_H,
                target_hz: 0.0,
                ortho: false,
                ortho_height: floptle_core::Matter::ORTHO_HEIGHT,
                stack: Vec::new(),
                draws: floptle_core::CameraDraws::default(),
                post_after: false,
                near: 0.05,
                far: 300_000.0,
            },
        );
        c
    };
    let a = cam(&mut world, "CamA", true);
    let b = cam(&mut world, "CamB", false);
    assert_eq!(floptle_core::active_camera(&world), Some(a));
    let mut host = ScriptHost::new();
    let mut said = Vec::new();
    for n in 0..3 {
        host.run(&mut world, &dir, 1.0 / 60.0, n as f32 / 60.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        said.extend(host.drain_logs().into_iter().map(|l| l.msg));
        if n == 0 {
            let on = |e| matches!(world.get::<floptle_core::Matter>(e), Some(floptle_core::Matter::Camera { active: true, .. }));
            assert!(!on(a), "the first camera is still active");
            assert!(on(b), "the second camera did not turn on");
            assert_eq!(floptle_core::active_camera(&world), Some(b), "the view is not the second camera's");
        }
    }
    assert!(said.iter().any(|m| m == "same false true"), "{said:?}");
    assert!(said.iter().any(|m| m == "next false true"), "{said:?}");
    assert!(said.iter().any(|m| m == "wrote orthographic"), "{said:?}");
    assert!(said.iter().any(|m| m == "projection perspective orthographic"), "{said:?}");
    assert!(said.iter().any(|m| m.starts_with("refused true") && m.contains("perspective")), "{said:?}");
    assert!(matches!(world.get::<floptle_core::Matter>(b), Some(floptle_core::Matter::Camera { ortho: true, .. })));

    // The same rule where no script queued it: an animation lane keying a
    // camera on writes through `apply_component_field` alone.
    crate::apply_component_field(&mut world, a, "Camera", "active", 1.0);
    assert_eq!(floptle_core::active_camera(&world), Some(a));
    assert!(
        matches!(world.get::<floptle_core::Matter>(b), Some(floptle_core::Matter::Camera { active: false, .. })),
        "a lane turned a camera on and left the other on"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A sound can be dulled by its distance.** `airAbsorption` and
/// `lowpassFalloff` reach the play parameters; a sound that names neither
/// carries neither; a malformed curve is refused with the shape it takes.
#[test]
fn distance_lowpass_options_reach_the_engine() {
    let dir = std::env::temp_dir().join("floptle_script_test_distance_lowpass");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "far",
        "function start(node)\n\
         \x20 audio.play('audio/wave.ogg', 1, 2, 3, { airAbsorption = 0.05 })\n\
         \x20 audio.play('audio/wave.ogg', 1, 2, 3, { lowpassFalloff = { near = 8000, far = 400 } })\n\
         \x20 audio.play('audio/ding.ogg')\n\
         \x20 for _, bad in ipairs({ { lowpassFalloff = 400 }, { lowpassFalloff = { near = 8000 } },\n\
         \x20     { lowpassFalloff = { near = 8000, far = 0 } }, { airAbsorption = -1 } }) do\n\
         \x20   local ok, e = pcall(audio.play, 'audio/a.ogg', 0, 0, 0, bad)\n\
         \x20   print(tostring(ok) .. ' ' .. tostring(e))\n\
         \x20 end\n\
         end\n",
    );
    let (mut world, _) = world_with_script("far");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said = host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>();
    assert_eq!(said.len(), 4, "{said:?}");
    assert!(said.iter().all(|l| l.starts_with("false")), "a malformed option was taken: {said:?}");
    assert!(said[0].contains("{near = Hz, far = Hz}") && said[1].contains("`far` is missing"), "{said:?}");
    assert!(said[2].contains("far") && said[3].contains("airAbsorption"), "{said:?}");

    let cmds = host.take_audio_commands();
    let params = |i: usize| match &cmds[i] {
        AudioCmd::Play { params, .. } => params.clone(),
        c => panic!("{c:?}"),
    };
    assert_eq!((params(0).air_absorption, params(0).lowpass_falloff), (0.05, None));
    assert_eq!(params(1).lowpass_falloff, Some(floptle_audio::LowpassFalloff { near: 8000.0, far: 400.0 }));
    assert_eq!((params(2).air_absorption, params(2).lowpass_falloff), (0.0, None), "a sound that names neither");
    assert_eq!(cmds.len(), 3, "a refused play still queued: {cmds:?}");
}

/// **A script muffles the world and marks what is heard inside the helmet.**
/// `audio.setWorldLowpass` queues the medium (nil and 0 clear it, a negative
/// is refused), and `listenerSpace` reaches the play parameters.
#[test]
fn the_world_lowpass_and_listener_space_reach_the_engine() {
    let dir = std::env::temp_dir().join("floptle_script_test_world_lowpass");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "dive",
        "function start(node)\n\
         \x20 audio.setWorldLowpass(600)\n\
         \x20 audio.setWorldLowpass(nil)\n\
         \x20 audio.setWorldLowpass(0)\n\
         \x20 audio.play('audio/breath.ogg', node, { listenerSpace = true })\n\
         \x20 audio.play('audio/fish.ogg', 1, 2, 3)\n\
         \x20 local ok, e = pcall(audio.setWorldLowpass, -5)\n\
         \x20 print(tostring(ok) .. ' ' .. tostring(e))\n\
         \x20 local ok2, e2 = pcall(audio.play, 'audio/a.ogg', { listenerSpace = 1 })\n\
         \x20 print(tostring(ok2) .. ' ' .. tostring(e2))\n\
         end\n",
    );
    let (mut world, _) = world_with_script("dive");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let said = host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n");
    assert!(said.contains("false") && said.contains("hz is 0 or more"), "{said}");
    assert!(said.contains("`listenerSpace` is true or false"), "{said}");
    let cmds = host.take_audio_commands();
    let hz: Vec<f32> = cmds.iter().filter_map(|c| match c { AudioCmd::WorldLowpass { hz } => Some(*hz), _ => None }).collect();
    assert_eq!(hz, vec![600.0, 0.0, 0.0], "{cmds:?}");
    let spaces: Vec<bool> = cmds.iter().filter_map(|c| match c { AudioCmd::Play { params, .. } => Some(params.listener_space), _ => None }).collect();
    assert_eq!(spaces, vec![true, false], "{cmds:?}");
}

/// **A script reads a clip's length and how loud a sound reaches it.**
/// `audio.duration` answers from the mirror once the clip is in and is nil
/// before, asking for the clip to be read; `s:audible()` and
/// `node:sound():audible()` read the gain the mixer published.
#[test]
fn duration_and_audible_read_the_mirror() {
    let dir = std::env::temp_dir().join("floptle_script_test_duration_audible");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "len",
        "function start(node)\n\
         \x20 local s = audio.play('audio/splash.ogg', 1, 2, 3)\n\
         \x20 node.x = audio.duration('audio/splash.ogg') or -1\n\
         \x20 node.y = audio.duration('audio/new.ogg') or -1\n\
         \x20 node.z = s:audible()\n\
         \x20 print(tostring(node:sound():audible()))\n\
         end\n",
    );
    let (mut world, e) = world_with_script("len");
    let mut host = ScriptHost::new();
    let mut info = AudioInfo {
        durations: std::sync::Arc::new(HashMap::from([("audio/splash.ogg".to_string(), 1.25)])),
        ..Default::default()
    };
    // The handle audio.play hands out first, as the mixer would report it.
    info.sounds.insert(1, AudioPlayState { playing: true, audible: 0.375, ..Default::default() });
    info.sources.insert(e.index(), AudioPlayState { playing: true, audible: 0.5, ..Default::default() });
    host.set_audio_info(info);
    host.run(&mut world, &dir, 0.1, 0.1);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    let tr = world.get::<Transform>(e).unwrap().translation;
    assert_eq!((tr.x, tr.y, tr.z), (1.25, -1.0, 0.375), "duration of a known clip, nil for one not in, audible");
    let said = host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n");
    assert_eq!(said, "0.5", "node:sound():audible()");
    let cmds = host.take_audio_commands();
    let asked: Vec<&str> = cmds.iter().filter_map(|c| match c { AudioCmd::Decode { clip } => Some(clip.as_str()), _ => None }).collect();
    assert_eq!(asked, vec!["audio/new.ogg"], "only the clip not in yet is read: {cmds:?}");
}
