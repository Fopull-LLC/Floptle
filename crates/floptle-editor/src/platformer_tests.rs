//! The shipped 2D platformer controller (`builtin/scripts/platformer2d.lua`)
//! driven through the real frame loop: real keys through the starter input
//! map, the play sim, and the script host. Each test is one of the things a
//! platformer is judged by in its first ten seconds.

use floptle_core::math::{DVec3, Quat, Vec3};
use floptle_core::transform::Transform;
use floptle_core::{BodyKind, Collidable, Matter, Name, RigidBody, ScriptInst, Scripts};
use floptle_input::{Key, Source};

const SET: &str = "tilesets/ground.tileset.ron";
const DT: f32 = 1.0 / 60.0;

/// The controller's source as every new project gets it.
fn controller() -> &'static str {
    crate::lua_support::DEFAULT_SCRIPTS
        .iter()
        .find(|(n, _)| *n == "platformer2d.lua")
        .map(|(_, b)| *b)
        .expect("platformer2d.lua ships in every project")
}

/// A listener beside the controller that logs its events, plus `setup`: Lua
/// run once with `pc` bound to the controller's handle.
fn probe(setup: &str) -> String {
    format!(
        "local hooked = false
function fixedUpdate(node, dt)
  if hooked then return end
  hooked = true
  local pc = node:getScript(\"platformer2d\")
  pc.on(\"landed\", function(s, i) print(\"EV landed\") end)
  pc.on(\"jumped\", function(s, i) print(\"EV jumped \" .. i.kind) end)
  pc.on(\"leftGround\", function(s, i) print(\"EV left \" .. i.reason) end)
  {setup}
end
"
    )
}

struct Rig {
    ed: crate::Editor,
    player: floptle_core::Entity,
    dir: std::path::PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn inst(kind: &str, params: &[(&str, f64)]) -> ScriptInst {
    ScriptInst {
        kind: kind.into(),
        enabled: true,
        params: params.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        refs: Vec::new(),
        strs: Vec::new(),
        pinned_bools: None,
    }
}

/// A static box collider: a Collidable cube `size` big, centred at `at`,
/// turned `deg` degrees about Z.
fn block(ed: &mut crate::Editor, at: (f64, f64), size: (f32, f32), deg: f32) -> floptle_core::Entity {
    let e = ed.world.spawn();
    ed.world.insert(
        e,
        Transform {
            translation: DVec3::new(at.0, at.1, 0.0),
            rotation: Quat::from_rotation_z(deg.to_radians()),
            // A unit-scaled cube primitive is PRIMITIVE_HALF * 2 across.
            scale: Vec3::new(size.0, size.1, 2.0) / (2.0 * crate::matter_catalog::PRIMITIVE_HALF),
        },
    );
    ed.world.insert(e, Matter::Primitive { shape: floptle_core::Shape::Cube, color: [1.0; 3] });
    ed.world.insert(e, Collidable);
    e
}

/// A project holding the controller and a probe, a Down gravity volume, and
/// a player with a 2D `kind` body at `at`. `level` adds the ground.
fn rig(tag: &str, kind: BodyKind, at: (f64, f64), params: &[(&str, f64)], setup: &str, level: impl FnOnce(&mut crate::Editor)) -> Rig {
    let dir = std::env::temp_dir().join(format!("floptle_platformer_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
    floptle_vfs::write(dir.join("scripts/platformer2d.lua"), controller()).unwrap();
    floptle_vfs::write(dir.join("scripts/probe.lua"), probe(setup)).unwrap();
    let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
    ed.load_input_map();

    let g = ed.world.spawn();
    ed.world.insert(g, Transform::IDENTITY);
    ed.world.insert(g, Matter::GravityVolume { mode: floptle_core::GravityMode::Down, strength: 9.81, radius: 500.0 });
    level(&mut ed);

    let player = ed.world.spawn();
    ed.world.insert(player, Transform { translation: DVec3::new(at.0, at.1, 0.0), rotation: Quat::IDENTITY, scale: Vec3::ONE });
    ed.world.insert(player, Name("Player".into()));
    ed.world.insert(player, Matter::Sprite { ppu: 16.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
    let rb = match kind {
        BodyKind::Capsule => RigidBody { kind, two_d: true, radius: 0.4, height: 1.0, friction: 0.0, ..Default::default() },
        _ => RigidBody { kind, two_d: true, half_extents: [0.4, 0.5, 0.5], friction: 0.0, ..Default::default() },
    };
    ed.world.insert(player, rb);
    ed.world.insert(player, Scripts(vec![inst("platformer2d", params), inst("probe", &[])]));
    ed.toggle_play();
    assert!(ed.playing);
    Rig { ed, player, dir }
}

/// A floor whose top is y = 0, from x = -30 to `right`.
fn floor_to(ed: &mut crate::Editor, right: f64) {
    let w = right + 30.0;
    block(ed, (right - w / 2.0, -0.5), (w as f32, 1.0), 0.0);
}

impl Rig {
    fn step(&mut self, n: usize) {
        for _ in 0..n {
            self.ed.play_step(DT, true);
            self.ed.raw_input.pressed.clear();
            self.ed.drain_script_logs();
            assert!(self.ed.script_host.errors().is_empty(), "{:?}", self.ed.script_host.errors());
        }
    }

    fn pos(&self) -> DVec3 {
        floptle_core::world_transform(&self.ed.world, self.player).translation
    }

    fn hold(&mut self, k: Key) {
        self.ed.raw_input.keys.insert(k);
    }

    fn release(&mut self, k: Key) {
        self.ed.raw_input.keys.remove(&k);
    }

    /// Jump goes down this tick, and stays held.
    fn press_jump(&mut self) {
        self.ed.raw_input.keys.insert(Key::Space);
        self.ed.raw_input.pressed.insert(Source::Key(Key::Space));
        self.ed.tick_input_edges.0.insert(Source::Key(Key::Space));
    }

    /// The controller's events so far, in order.
    fn events(&mut self) -> Vec<String> {
        self.ed.drain_script_logs();
        self.ed.console.entries.iter().filter_map(|e| e.msg.strip_prefix("EV ").map(str::to_string)).collect()
    }

    /// Step until `cond` holds, at most `max` ticks; how many it took.
    fn until(&mut self, max: usize, mut cond: impl FnMut(&mut Self) -> bool) -> Option<usize> {
        for i in 0..max {
            if cond(self) {
                return Some(i);
            }
            self.step(1);
        }
        None
    }

    /// The highest the player gets over the next `n` ticks.
    fn peak(&mut self, n: usize) -> f64 {
        let mut top = self.pos().y;
        for _ in 0..n {
            self.step(1);
            top = top.max(self.pos().y);
        }
        top
    }
}

/// Run off a ledge, and press Jump a few ticks after the ground went: inside
/// coyote time it still jumps. Past it, it does not.
#[test]
fn a_jump_just_after_running_off_a_ledge_still_jumps() {
    for (late, jumps) in [(3usize, true), (20, false)] {
        let mut r = rig(&format!("coyote{late}"), BodyKind::Box, (-3.0, 0.6), &[], "", |ed| {
            floor_to(ed, 0.0);
            block(ed, (0.0, -20.5), (80.0, 1.0), 0.0);
        });
        r.step(30);
        r.hold(Key::KeyD);
        let off = r.until(120, |r| r.events().iter().any(|e| e == "left fall"));
        assert!(off.is_some(), "it never ran off the ledge: {:?}", r.events());
        r.step(late);
        let before = r.pos().y;
        r.press_jump();
        let top = r.peak(30);
        let jumped = r.events().iter().any(|e| e == "jumped coyote");
        assert_eq!(jumped, jumps, "{late} ticks off the ledge: events {:?}", r.events());
        if jumps {
            assert!(top - before > 2.0, "a coyote jump is a whole jump; rose {:.2}", top - before);
        } else {
            assert!(top <= before + 0.01, "no jump past coyote time; rose {:.2}", top - before);
        }
    }
}

/// Press Jump while still falling, a few ticks before touching down, and the
/// jump happens on landing.
#[test]
fn a_jump_pressed_just_before_landing_happens_on_landing() {
    let mut r = rig("buffer", BodyKind::Box, (-5.0, 5.0), &[], "", |ed| floor_to(ed, 20.0));
    // About four ticks above the floor at this speed: inside the 0.12 s buffer,
    // and well outside the ground check's reach.
    let near = r.until(120, |r| r.pos().y < 2.2);
    assert!(near.is_some(), "never fell near the floor");
    assert!(!r.events().iter().any(|e| e == "landed"), "pressed before landing: {:?}", r.events());
    r.press_jump();
    let top = r.peak(40);
    let ev = r.events();
    let landed = ev.iter().position(|e| e == "landed");
    let jumped = ev.iter().position(|e| e == "jumped ground");
    assert!(landed.is_some() && jumped > landed, "landed, then jumped: {ev:?}");
    assert!(top > 2.5, "the buffered jump went up from the floor; peak {top:.2}");
}

/// Held, a jump rises the jump height; a tap rises much less.
#[test]
fn a_tap_jumps_lower_than_a_held_press() {
    for kind in [BodyKind::Box, BodyKind::Capsule] {
        let rest = |r: &mut Rig| {
            r.step(60);
            r.pos().y
        };
        let mut r = rig(&format!("held{kind:?}"), kind, (0.0, 1.5), &[], "", |ed| floor_to(ed, 20.0));
        let ground = rest(&mut r);
        r.press_jump();
        let held = r.peak(60) - ground;

        let mut r = rig(&format!("tap{kind:?}"), kind, (0.0, 1.5), &[], "", |ed| floor_to(ed, 20.0));
        let ground = rest(&mut r);
        r.press_jump();
        r.step(2);
        r.release(Key::Space);
        let tap = r.peak(60) - ground;

        assert!((held - 3.0).abs() < 0.3, "{kind:?}: a held jump rises the 3 m jumpHeight; rose {held:.2}");
        assert!(tap < held * 0.5, "{kind:?}: a tap rises well under a held jump; tap {tap:.2}, held {held:.2}");
    }
}

/// A one-way ledge three metres up: jump up through it and land on top, then
/// hold down and press Jump to drop back through to the floor.
#[test]
fn a_one_way_platform_is_jumped_through_and_dropped_through() {
    let mut r = rig("oneway", BodyKind::Box, (2.0, 0.6), &[("jumpHeight", 5.0)], "", |ed| {
        floor_to(ed, 30.0);
        let mut set = floptle_tiles::TileSet { name: "ground".into(), sheet_cols: 4, sheet_rows: 4, ..Default::default() };
        set.info_mut(0).collision = floptle_tiles::TileCollision::Full;
        set.info_mut(0).one_way = true;
        ed.tiles.sets.insert(SET.into(), set);
        let map = ed.world.spawn();
        ed.world.insert(map, Transform { translation: DVec3::new(0.0, 3.0, 0.0), ..Transform::IDENTITY });
        let e = floptle_core::EMPTY_TILE;
        // The top row (y 3..4) is the ledge; nothing under it.
        let data = [vec![0u32; 8], vec![e; 8]].concat();
        ed.world.insert(map, Matter::Tilemap { cols: 8, rows: 2, tile: 1.0, data, tileset: SET.into() });
        ed.world.insert(map, Collidable);
    });
    r.step(30);
    assert!((r.pos().y - 0.5).abs() < 0.08, "on the floor first; y = {:.3}", r.pos().y);
    r.press_jump();
    r.step(90);
    let on = r.pos().y;
    assert!((on - 4.5).abs() < 0.1, "jumped up through the ledge and stands on it; y = {on:.3}");
    r.release(Key::Space);
    r.step(5);
    r.hold(Key::KeyS);
    r.press_jump();
    r.step(60);
    let y = r.pos().y;
    assert!((y - 0.5).abs() < 0.1, "down + Jump dropped back through to the floor; y = {y:.3}");
    assert!(r.events().iter().any(|e| e == "left drop"), "{:?}", r.events());
}

/// A 30 degree ramp: standing on it you stay put, and running along it you
/// move along the surface at the run speed, up and down, never leaving it.
#[test]
fn a_slope_is_stood_on_and_run_along() {
    let slope = 30f64.to_radians();
    for kind in [BodyKind::Box, BodyKind::Capsule] {
        let mut r = rig(&format!("slope{kind:?}"), kind, (-1.0, 2.0), &[], "", |ed| {
            block(ed, (0.0, 0.0), (14.0, 1.0), 30.0);
            block(ed, (0.0, -12.0), (80.0, 1.0), 0.0);
        });
        r.step(60);
        let still = r.pos();
        r.step(60);
        let drift = (r.pos() - still).length();
        assert!(drift < 0.05, "{kind:?}: standing on the slope it stays put; drifted {drift:.3}");
        assert!(r.events().iter().any(|e| e == "landed"), "{kind:?}: {:?}", r.events());

        // Up: after half a second the run is at full speed along the surface.
        r.hold(Key::KeyD);
        r.step(30);
        let a = r.pos();
        r.step(12);
        let b = r.pos();
        let along = (b - a).length() / (12.0 * DT as f64);
        let rise = (b.y - a.y).atan2(b.x - a.x);
        assert!((along - 8.0).abs() < 0.6, "{kind:?}: runs up the slope at 8 m/s along it; {along:.2}");
        assert!((rise - slope).abs() < 0.05, "{kind:?}: along the surface; climbing at {:.1} deg", rise.to_degrees());
        r.release(Key::KeyD);
        r.step(20);

        // Down: the same, and it never leaves the ground on the way.
        let before = r.events().len();
        r.hold(Key::KeyA);
        r.step(30);
        let a = r.pos();
        r.step(12);
        let b = r.pos();
        let along = (b - a).length() / (12.0 * DT as f64);
        let fall = (a.y - b.y).atan2(a.x - b.x);
        assert!((along - 8.0).abs() < 0.6, "{kind:?}: runs down the slope at 8 m/s along it; {along:.2}");
        assert!((fall - slope).abs() < 0.05, "{kind:?}: down the surface; at {:.1} deg", fall.to_degrees());
        let ev = r.events();
        assert!(!ev[before..].iter().any(|e| e.starts_with("left")), "{kind:?}: never left the slope: {:?}", &ev[before..]);
    }
}

/// An ability added from another script: a second jump in the air, through
/// the jump hook, reset by the landed event.
#[test]
fn an_ability_adds_a_double_jump() {
    let setup = "local air = 1
  pc.on(\"landed\", function() air = 1 end)
  pc.addAbility(\"doubleJump\", { jump = function(s)
    if air < 1 then return false end
    air = air - 1
    pc.jump(nil, \"doubleJump\")
    return true
  end })";
    let mut r = rig("double", BodyKind::Box, (0.0, 0.6), &[], setup, |ed| floor_to(ed, 20.0));
    r.step(30);
    let ground = r.pos().y;
    r.press_jump();
    r.step(20);
    r.release(Key::Space);
    r.step(2);
    r.press_jump();
    let top = r.peak(60) - ground;
    let ev = r.events();
    assert!(ev.iter().any(|e| e == "jumped doubleJump"), "{ev:?}");
    assert!(top > 4.5, "two jumps go higher than one 3 m jump; rose {top:.2}");
    // Once only until landing.
    r.step(60);
    let n = r.events().iter().filter(|e| *e == "jumped doubleJump").count();
    assert_eq!(n, 1, "{:?}", r.events());
}

/// Hold up on a ladder (a trigger tagged "ladder") and you climb it, with no
/// floor under the rungs.
#[test]
fn a_ladder_is_climbed() {
    let mut r = rig("ladder", BodyKind::Box, (0.0, 0.6), &[], "", |ed| {
        floor_to(ed, 20.0);
        let l = block(ed, (0.0, 4.0), (1.0, 8.0), 0.0);
        ed.world.insert(l, floptle_core::Trigger);
        ed.world.insert(l, floptle_core::Tags(vec!["ladder".into()]));
    });
    r.step(30);
    let ground = r.pos().y;
    r.hold(Key::KeyW);
    r.step(60);
    let up = r.pos().y - ground;
    assert!(up > 3.5, "a second of climbing at 5 m/s; rose {up:.2}");
    r.release(Key::KeyW);
    // The tick in flight when up was let go still moves.
    r.step(2);
    let hold = r.pos().y;
    r.step(30);
    assert!((r.pos().y - hold).abs() < 0.05, "let go of up and you hang on the ladder");
}

/// A fall out of the world puts the player back on the last safe ground; a
/// locked input does not move them; the fly cheat floats.
#[test]
fn respawn_input_lock_and_fly() {
    // Off the end of a floor with nothing below.
    let mut r = rig("respawn", BodyKind::Box, (-3.0, 0.6), &[("fallLimit", 6.0)], "", |ed| floor_to(ed, 0.0));
    r.step(30);
    r.hold(Key::KeyD);
    r.step(45);
    r.release(Key::KeyD);
    assert!(r.until(120, |r| r.pos().y < -3.0).is_some(), "it fell off the end");
    let back = r.until(180, |r| r.pos().y > -0.1);
    assert!(back.is_some(), "never came back; y = {:.2}", r.pos().y);
    r.step(30);
    let p = r.pos();
    assert!(p.x < 0.0 && (p.y - 0.5).abs() < 0.1, "back on the floor it fell from; at ({:.2}, {:.2})", p.x, p.y);

    let mut r = rig("lock", BodyKind::Box, (0.0, 0.6), &[], "pc.lockInput(0.5)", |ed| floor_to(ed, 20.0));
    r.step(5);
    r.hold(Key::KeyD);
    r.step(20);
    assert!(r.pos().x.abs() < 0.05, "Move is ignored while locked; x = {:.2}", r.pos().x);
    r.step(30);
    assert!(r.pos().x > 1.0, "and works again after; x = {:.2}", r.pos().x);

    let mut r = rig("fly", BodyKind::Box, (0.0, 0.6), &[], "pc.setCheat(\"fly\")", |ed| floor_to(ed, 20.0));
    r.step(5);
    r.hold(Key::KeyW);
    r.step(30);
    r.release(Key::KeyW);
    r.step(2);
    let y = r.pos().y;
    assert!(y > 4.0, "flying up; y = {y:.2}");
    r.step(30);
    assert!((r.pos().y - y).abs() < 0.05, "and hovering, no gravity");
}
