//! When a fixed tick costs more than the time it simulates, the game slows
//! down instead of falling to a few frames a second, and says so once.
//!
//! Driven the way a window drives the editor: each frame is handed the wall
//! time the previous one took. That feedback is what turns an expensive tick
//! into a spiral — a long frame banks more ticks, which make the next frame
//! longer — so a test that stepped a fixed `dt` could not see it at all.

use floptle_core::time::Instant;

use floptle_core::{Matter, Name, ScriptInst, Scripts, Transform};

/// A project whose one script burns `ms` of wall time in every `fixedUpdate`.
fn heavy_project(root: &std::path::Path, ms: f64) {
    std::fs::create_dir_all(root.join("scripts")).unwrap();
    std::fs::write(
        root.join("scripts/heavy.lua"),
        format!(
            "function fixedUpdate(node, dt)\n\
               local t = os.clock()\n\
               while os.clock() - t < {} do end\n\
             end\n",
            ms / 1000.0
        ),
    )
    .unwrap();
}

/// Frames rendered in `seconds` of wall time, and what the Console said.
fn play_for(dir: &std::path::Path, policy: floptle_scene::TickOverloadDoc, seconds: f64) -> (usize, Vec<String>) {
    let mut ed = crate::Editor { project_root: dir.to_path_buf(), ..Default::default() };
    ed.project.tick_overload = policy;
    let e = ed.world.spawn();
    ed.world.insert(e, Transform::IDENTITY);
    ed.world.insert(e, Name("Heavy".into()));
    ed.world.insert(e, Matter::Empty);
    ed.world.insert(
        e,
        Scripts(vec![ScriptInst { kind: "heavy".into(), enabled: true, params: Vec::new(), refs: Vec::new(), strs: Vec::new(), pinned_bools: None }]),
    );
    ed.toggle_play();
    assert!(ed.playing, "did not enter play");
    let start = Instant::now();
    let mut last = 1.0f32 / 60.0;
    let mut frames = 0;
    // The first second is detection; count the frames after it.
    let mut counted = 0;
    while start.elapsed().as_secs_f64() < seconds {
        let t0 = Instant::now();
        ed.play_step(last, true);
        ed.drain_script_logs();
        ed.script_host.profile().borrow_mut().end_frame();
        last = t0.elapsed().as_secs_f32().min(0.25);
        frames += 1;
        if start.elapsed().as_secs_f64() > 1.0 {
            counted += 1;
        }
    }
    assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
    assert!(frames > 0);
    let said = ed.console.entries.iter().map(|e| e.msg.clone()).collect();
    (counted, said)
}

/// **An overloaded tick plays in slow motion, not at 2 fps.** Thirty
/// milliseconds a tick against a 16.7 ms slice: catching up runs the maximum
/// ticks every frame and settles near 4 fps; slow motion runs one a frame and
/// stays above 15. The Console says it once, with the numbers.
#[test]
fn an_overloaded_tick_plays_in_slow_motion_and_says_so_once() {
    let dir = std::env::temp_dir().join(format!("floptle_overload_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    heavy_project(&dir, 30.0);
    let secs = 3.5;
    let (slow, said) = play_for(&dir, floptle_scene::TickOverloadDoc::SlowMotion, secs);
    let (catch, _) = play_for(&dir, floptle_scene::TickOverloadDoc::CatchUp, secs);
    let fps = |n: usize| n as f64 / (secs - 1.0);
    assert!(fps(slow) >= 15.0, "slow motion ran at {:.1} fps", fps(slow));
    assert!(fps(catch) < fps(slow) / 2.0, "catch-up {:.1} fps vs slow motion {:.1}: no spiral to escape?", fps(catch), fps(slow));
    let warnings: Vec<&String> = said.iter().filter(|m| m.contains("more than its")).collect();
    assert_eq!(warnings.len(), 1, "said {} times: {said:#?}", warnings.len());
    let w = warnings[0];
    assert!(w.contains("16.7 ms slice") && w.contains("slow motion") && w.contains("scripts"), "{w}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **The tick clock keeps up with the frame clock after a long load.** A
/// 30-second frame banks far more than the catch-up cap allows, and the
/// ticks it drops used to be time the tick clock never got back: `time` in
/// `fixedUpdate` trailed `time` in `update` by the dropped seconds for the
/// rest of the session, so a deadline set in one pass and checked in the
/// other was never reached. After the load, for 10 s of frames, the two stay
/// within one tick.
#[test]
fn the_tick_clock_keeps_up_after_a_long_load() {
    let dir = std::env::temp_dir().join(format!("floptle_tick_clock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/clocks.lua"),
        "function update(node, dt) ut = time end\nfunction fixedUpdate(node, dt) ft = time end\n",
    )
    .unwrap();
    let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
    let e = ed.world.spawn();
    ed.world.insert(e, Transform::IDENTITY);
    ed.world.insert(e, Name("Clocks".into()));
    ed.world.insert(e, Matter::Empty);
    ed.world.insert(e, Scripts(vec![ScriptInst::new("clocks")]));
    ed.toggle_play();
    assert!(ed.playing, "did not enter play");
    let step = ed.game_tick.step as f64;
    ed.play_step(1.0 / 60.0, true);
    // The load: one frame that took 30 s.
    ed.play_step(30.0, true);
    let mut worst = 0.0f64;
    for _ in 0..600 {
        ed.play_step(1.0 / 60.0, true);
        let env = ed.script_host.instance_env(e.index(), "clocks").expect("ran");
        let (ut, ft): (f64, f64) = (env.get("ut").unwrap(), env.get("ft").unwrap());
        worst = worst.max((ut - ft).abs());
    }
    assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
    assert!(worst < step + 1e-3, "update's time and fixedUpdate's drifted {worst:.3} s apart (a tick is {step:.4} s)");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **Each frame's ticks read that frame's clock.** At 20 fps a frame runs
/// three ticks; they read the clock one frame behind `update` (6.004–6.038
/// against `update`'s 6.100), and across a 0.9 s hitch a whole hitch behind,
/// so a deadline `update` set was seen up to a hitch late. Every tick of a
/// frame now falls after the previous frame's `update` time and at or before
/// this one's, the last within a tick of it, through a hitch as well.
#[test]
fn every_tick_reads_its_own_frames_clock() {
    let dir = std::env::temp_dir().join(format!("floptle_tick_frame_clock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/clocks.lua"),
        "ticks = {}\nfunction update(node, dt) ut = time; ticks = {} end\n\
         function fixedUpdate(node, dt) ticks[#ticks + 1] = time end\n",
    )
    .unwrap();
    let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
    let e = ed.world.spawn();
    ed.world.insert(e, Transform::IDENTITY);
    ed.world.insert(e, Name("Clocks".into()));
    ed.world.insert(e, Matter::Empty);
    ed.world.insert(e, Scripts(vec![ScriptInst::new("clocks")]));
    ed.toggle_play();
    assert!(ed.playing, "did not enter play");
    let step = ed.game_tick.step as f64;
    ed.play_step(1.0 / 20.0, true);
    let mut prev: f64 = ed.script_host.instance_env(e.index(), "clocks").expect("ran").get("ut").unwrap();
    // 20 fps, a 0.9 s hitch, 20 fps again.
    let frames: Vec<f32> = (0..20).map(|_| 0.05).chain([0.9]).chain((0..20).map(|_| 0.05)).collect();
    let mut checked = 0;
    for (n, dt) in frames.into_iter().enumerate() {
        ed.play_step(dt, true);
        let env = ed.script_host.instance_env(e.index(), "clocks").expect("ran");
        let ut: f64 = env.get("ut").unwrap();
        let ticks: Vec<f64> = env.get::<mlua::Table>("ticks").unwrap().sequence_values::<f64>().map(Result::unwrap).collect();
        for t in &ticks {
            assert!(*t > prev - 1e-4 && *t <= ut + 1e-4, "frame {n}: a tick read {t:.4}, outside this frame ({prev:.4}, {ut:.4}]: {ticks:?}");
            checked += 1;
        }
        if let Some(last) = ticks.last() {
            assert!(ut - last < step + 1e-4, "frame {n}: the last tick read {last:.4}, {:.4} s behind update's {ut:.4}", ut - last);
        }
        prev = ut;
    }
    assert!(checked > 40, "too few ticks ran to say anything: {checked}");
    assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ticks each frame ran over `seconds` of wall time, after the first half
/// second, for a project whose `fixedUpdate` burns `tick_ms` and whose
/// `update` burns `frame_ms`, under the given catch-up budget.
/// Also: how many times the Console said the budget dropped ticks, and how
/// many dropped ticks the profiler's frames recorded.
fn ticks_and_drops(dir: &std::path::Path, tick_ms: f64, frame_ms: f64, budget: Option<f32>, seconds: f64) -> (Vec<u64>, usize, u64) {
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/dear.lua"),
        format!(
            "local function burn(s) local t = os.clock() while os.clock() - t < s do end end\n\
             function update(node, dt) burn({}) end\n\
             function fixedUpdate(node, dt) burn({}) end\n",
            frame_ms / 1000.0,
            tick_ms / 1000.0
        ),
    )
    .unwrap();
    let mut ed = crate::Editor { project_root: dir.to_path_buf(), ..Default::default() };
    // Catch up, so the slow-motion watch cannot step in for the control: a
    // budget has to bound the ticks on its own.
    ed.project.tick_overload = floptle_scene::TickOverloadDoc::CatchUp;
    ed.project.tick_budget_ms = budget;
    let e = ed.world.spawn();
    ed.world.insert(e, Transform::IDENTITY);
    ed.world.insert(e, Name("Dear".into()));
    ed.world.insert(e, Matter::Empty);
    ed.world.insert(e, Scripts(vec![ScriptInst::new("dear")]));
    ed.toggle_play();
    assert!(ed.playing, "did not enter play");
    ed.script_host.profile().borrow_mut().enable(true);
    let start = Instant::now();
    let mut last = 1.0f32 / 60.0;
    let mut out = Vec::new();
    let mut dropped = 0u64;
    while start.elapsed().as_secs_f64() < seconds {
        let t0 = Instant::now();
        let ticks0 = ed.game_tick_no;
        ed.play_step(last, true);
        ed.drain_script_logs();
        {
            let mut p = ed.script_host.profile().borrow_mut();
            p.end_frame();
            dropped += p.recent_frames(1).map(|r| r.ticks_dropped as u64).sum::<u64>();
        }
        last = t0.elapsed().as_secs_f32().min(0.25);
        if start.elapsed().as_secs_f64() > 0.5 {
            out.push(ed.game_tick_no - ticks0);
        }
    }
    assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
    let said = ed.console.entries.iter().filter(|e| e.msg.contains("the catch-up budget")).count();
    (out, said, dropped)
}

/// **A catch-up budget keeps an expensive tick from compounding.** A 14 ms
/// tick is under its 16.7 ms slice, so the overload watch never fires, and
/// with 10 ms of other work a frame it still spirals: each long frame banks
/// more ticks for the next, and frames settle at several ticks each. Under a
/// 20 ms budget no frame runs more than one, and with no budget set (every
/// project before it existed) the frames compound as they always did.
///
/// Counts, not times: on a slower machine the ticks only get dearer, which
/// makes the control compound harder and leaves the budgeted run at one.
#[test]
fn a_catch_up_budget_bounds_the_ticks_a_frame_runs() {
    let dir = std::env::temp_dir().join(format!("floptle_tick_budget_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bounded, said, dropped) = ticks_and_drops(&dir, 14.0, 10.0, Some(20.0), 2.0);
    let (free, free_said, free_dropped) = ticks_and_drops(&dir, 14.0, 10.0, None, 2.0);
    // What it gave up is counted and said: once, however many frames dropped.
    assert_eq!(said, 1, "the Console said the budget dropped ticks {said} times");
    assert!(dropped > 0, "perf.frames counted no dropped ticks under the budget");
    assert_eq!((free_said, free_dropped), (0, 0), "with no budget nothing is dropped or said");
    assert!(bounded.len() > 10 && free.len() > 5, "too few frames: {} / {}", bounded.len(), free.len());
    let most = bounded.iter().copied().max().unwrap_or(0);
    assert_eq!(most, 1, "a 20 ms budget ran {most} ticks of 14 ms in one frame: {bounded:?}");
    let mean = free.iter().sum::<u64>() as f64 / free.len() as f64;
    assert!(mean >= 2.0, "with no budget the ticks should compound, ran {mean:.2} a frame: {free:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A frame that is slow for another reason still keeps real time.** 40 ms
/// of `update` a frame (standing in for a GPU that draws slowly) with a 5 ms
/// tick owes three or four ticks a frame. A fixed 12 ms budget ran two and
/// dropped the rest, so a machine that drew slowly played in slow motion;
/// the frame's budget lets the ticks take as long as the rest of the frame
/// did, and nothing is dropped once the first frames are past.
#[test]
fn a_slow_frame_that_is_not_its_ticks_keeps_real_time_under_the_budget() {
    let dir = std::env::temp_dir().join(format!("floptle_tick_budget_slow_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (ticks, said, dropped) = ticks_and_drops(&dir, 5.0, 40.0, Some(12.0), 2.0);
    assert!(ticks.len() > 10, "too few frames: {}", ticks.len());
    let mean = ticks.iter().sum::<u64>() as f64 / ticks.len() as f64;
    assert!(mean >= 2.6, "a 45 ms frame should run about three 60 Hz ticks, ran {mean:.2}: {ticks:?}");
    assert!(dropped <= 4 && said <= 1, "the budget dropped {dropped} ticks of a frame that was slow for another reason");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A physics frame names its stages and the body that cost it.** A ball
/// dropped onto a blockout floor, played with the profiler on: every frame
/// that ran a tick records physics parts, the static stage among them, and
/// names the ball by its node name in the frame's costliest bodies and in
/// `perf.bodies`' source. Off, the sim times nothing.
#[test]
fn a_physics_frame_names_its_stages_and_its_body() {
    use floptle_core::math::{DVec3, Vec3};
    let mut ed = crate::Editor::default();
    let g = ed.world.spawn();
    ed.world.insert(g, Transform::IDENTITY);
    ed.world.insert(g, Matter::GravityVolume { mode: floptle_core::GravityMode::Down, strength: 9.81, radius: 500.0 });
    ed.maps.meshes.insert(100, floptle_map::box_mesh(Vec3::new(6.0, 0.1, 6.0)));
    let floor = ed.world.spawn();
    ed.world.insert(floor, Transform::from_translation(DVec3::new(0.0, -0.1, 0.0)));
    ed.world.insert(floor, Matter::MapMesh { id: 100 });
    ed.world.insert(floor, floptle_core::Collidable);
    let ball = ed.world.spawn();
    ed.world.insert(ball, Transform::from_translation(DVec3::new(0.0, 3.0, 0.0)));
    ed.world.insert(ball, Name("Ball".into()));
    ed.world.insert(ball, Matter::Primitive { shape: floptle_core::Shape::Sphere, color: [1.0; 3] });
    let rb = ed.default_body_for(ball);
    ed.world.insert(ball, rb);
    ed.toggle_play();
    assert!(ed.playing, "did not enter play");
    // Off: no timing reaches the sim.
    ed.play_step(1.0 / 60.0, true);
    assert_eq!(ed.sim.as_mut().and_then(|s| s.world.take_timing()), None, "the sim timed steps nobody asked for");
    ed.script_host.profile().borrow_mut().enable(true);
    let mut named = 0;
    for _ in 0..30 {
        let ticks0 = ed.game_tick_no;
        ed.play_step(1.0 / 60.0, true);
        ed.script_host.profile().borrow_mut().end_frame();
        if ed.game_tick_no == ticks0 {
            continue;
        }
        let p = ed.script_host.profile().borrow();
        let r = p.recent_frames(1).next().expect("a frame");
        assert!(r.part("physicsStatic") > 0.0, "a tick ran with no static stage: {:?}", r.parts);
        assert!(r.parts.iter().any(|(n, _)| *n == "physicsBroadphase"), "{:?}", r.parts);
        if r.bodies.iter().any(|(n, ms)| n == "Ball" && *ms > 0.0) {
            named += 1;
        }
        assert_eq!(p.last_bodies(), r.bodies.as_slice());
    }
    assert!(named >= 20, "the ball was named on {named} of the frames that ticked");
}

/// **A new project starts with the catch-up budget, and an old one without.**
/// `floptle new` (the Hub) and the editor's New Project both make a project
/// with the 12 ms budget; a `project.ron` from before it, with no such field,
/// still runs every banked tick.
#[test]
fn a_new_project_has_the_catch_up_budget_and_an_old_one_does_not() {
    assert_eq!(floptle_scene::ProjectConfigDoc::for_new_project().tick_budget_ms, Some(floptle_scene::NEW_PROJECT_TICK_BUDGET_MS));
    assert_eq!(floptle_scene::NEW_PROJECT_TICK_BUDGET_MS, 12.0);
    let old: floptle_scene::ProjectConfigDoc = ron::from_str("(title: Some(\"old\"))").unwrap();
    assert_eq!(old.tick_budget_ms, None, "a project from before the budget got one");
    let dir = std::env::temp_dir().join(format!("floptle_tick_budget_new_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut ed = crate::Editor::default();
    ed.new_project(dir.clone());
    assert_eq!(ed.project.tick_budget_ms, Some(12.0), "the editor's New Project made one without the budget");
    let saved: floptle_scene::ProjectConfigDoc =
        ron::from_str(&std::fs::read_to_string(dir.join("project.ron")).unwrap()).unwrap();
    assert_eq!(saved.tick_budget_ms, Some(12.0), "the budget was not written to project.ron");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The frames [`clock_lines`] plays by default: steady 60 fps around one frame
/// long enough that the step cap drops ticks.
fn dropping_frames() -> Vec<f32> {
    // A quarter-second frame banks fifteen 60 Hz ticks; the step cap runs
    // eight and drops the rest, which is what the budget and slow motion do.
    [1.0 / 60.0; 6].into_iter().chain([0.25]).chain([1.0 / 60.0; 4]).collect()
}

/// What one script logged each pass under `clock` across `frames`:
/// `U time dt simTime simDt` from `update`, `L` the same from `lateUpdate`,
/// `F time simTime simDt` from `fixedUpdate`, as numbers.
fn clock_lines(clock: floptle_scene::ScriptClockDoc, frames: &[f32]) -> Vec<(char, Vec<f64>)> {
    let dir = std::env::temp_dir().join(format!("floptle_script_clock_{clock:?}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/clock.lua"),
        "function update(node, dt)\n\
           log(string.format(\"U %.9f %.9f %.9f %.9f\", time, dt, simTime, simDt))\n\
         end\n\
         function lateUpdate(node, dt)\n\
           log(string.format(\"L %.9f %.9f %.9f %.9f\", time, dt, simTime, simDt))\n\
         end\n\
         function fixedUpdate(node, dt)\n\
           log(string.format(\"F %.9f %.9f %.9f\", time, simTime, simDt))\n\
         end\n",
    )
    .unwrap();
    let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
    ed.project.script_clock = clock;
    let e = ed.world.spawn();
    ed.world.insert(e, Transform::IDENTITY);
    ed.world.insert(e, Name("Clock".into()));
    ed.world.insert(e, Matter::Empty);
    ed.world.insert(
        e,
        Scripts(vec![ScriptInst { kind: "clock".into(), enabled: true, params: Vec::new(), refs: Vec::new(), strs: Vec::new(), pinned_bools: None }]),
    );
    ed.toggle_play();
    assert!(ed.playing, "did not enter play");
    for &dt in frames {
        ed.play_step(dt, true);
        ed.drain_script_logs();
    }
    assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
    let lines: Vec<(char, Vec<f64>)> = ed
        .console
        .entries
        .iter()
        .filter_map(|l| {
            let mut w = l.msg.split_whitespace();
            let kind = w.next()?.chars().next()?;
            if kind != 'U' && kind != 'L' && kind != 'F' {
                return None;
            }
            Some((kind, w.map(|n| n.parse::<f64>().unwrap()).collect()))
        })
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    lines
}

/// **Scripts can read the simulation's clock when ticks are dropped.** A
/// frame long enough to drop ticks leaves the frame clock `time` ahead of the
/// physics, by design. `simTime` counts only the ticks that ran, a step apart
/// in every `fixedUpdate`, and the `simDt` the frame pass sees adds up to it.
/// With the project's script clock on "simulation", `time` and `dt` are that
/// clock. On "frame" (every project before the setting) `time` is unchanged.
#[test]
fn scripts_read_the_simulation_clock_when_ticks_are_dropped() {
    use floptle_scene::ScriptClockDoc as C;
    let step = 1.0 / 60.0;
    let frame = clock_lines(C::Frame, &dropping_frames());
    let fixed: Vec<&Vec<f64>> = frame.iter().filter(|(k, _)| *k == 'F').map(|(_, v)| v).collect();
    let upd: Vec<&Vec<f64>> = frame.iter().filter(|(k, _)| *k == 'U').map(|(_, v)| v).collect();
    assert!(fixed.len() >= 10 && upd.len() >= 10, "too few passes: {} ticks, {} frames", fixed.len(), upd.len());
    for w in fixed.windows(2) {
        assert!((w[1][1] - w[0][1] - step).abs() < 1e-6, "simTime is not a step apart tick to tick: {w:?}");
        assert!((w[1][2] - step).abs() < 1e-6, "simDt in fixedUpdate is not the step: {w:?}");
    }
    let last = fixed.last().unwrap();
    assert!(last[0] - last[1] > 5.0 * step, "the frame clock should run ahead of the dropped ticks: time {} simTime {}", last[0], last[1]);
    let summed: f64 = upd.iter().map(|v| v[3]).sum();
    let u_last = upd.last().unwrap();
    assert!((summed - u_last[2]).abs() < 1e-6, "update's simDt adds up to {summed}, simTime is {}", u_last[2]);
    assert!(upd.iter().any(|v| (v[1] - 0.25).abs() < 1e-6), "frame-mode dt is not the frame's own: {upd:?}");

    for (k, v) in clock_lines(C::Simulation, &dropping_frames()) {
        match k {
            'U' | 'L' => {
                assert!((v[0] - v[2]).abs() < 1e-6, "simulation clock: update's time {} is not simTime {}", v[0], v[2]);
                assert!((v[1] - v[3]).abs() < 1e-6, "simulation clock: update's dt {} is not simDt {}", v[1], v[3]);
            }
            _ => assert!((v[0] - v[1]).abs() < 1e-6, "simulation clock: fixedUpdate's time {} is not simTime {}", v[0], v[1]),
        }
    }
}

/// **The simulation clock is smooth in the frame passes at any frame rate.**
/// At a display rate above the tick rate most frames run no tick. A clock
/// that counted only ticks would hand `update` a `dt` of 0 on those frames and
/// a whole step on the rest, and every eased camera, FOV and UI animation
/// would step at the tick rate. The frame passes read the ticks run plus the
/// time banked towards the next (the fraction the renderer blends tick states
/// by), so a steady 144 fps over 60 Hz ticks reads a steady 1/144 s, in
/// `update` and `lateUpdate` alike, and still does right after a hitch.
#[test]
fn the_simulation_clock_is_smooth_above_the_tick_rate() {
    use floptle_scene::ScriptClockDoc as C;
    let f = 1.0 / 144.0;
    let frames: Vec<f32> = [f; 40].into_iter().chain([0.25]).chain([f; 20]).collect();
    let lines = clock_lines(C::Simulation, &frames);
    for pass in ['U', 'L'] {
        let rows: Vec<&Vec<f64>> = lines.iter().filter(|(k, _)| *k == pass).map(|(_, v)| v).collect();
        assert_eq!(rows.len(), frames.len(), "{pass}: one row a frame");
        for (i, (v, &dt)) in rows.iter().zip(&frames).enumerate() {
            if dt == 0.25 {
                // The step cap drops part of this frame: less than the frame,
                // never more, never nothing.
                assert!(v[1] > 0.0 && v[1] <= 0.25 + 1e-6, "{pass} frame {i}: the hitch frame read dt {}", v[1]);
                continue;
            }
            assert!((v[1] - dt as f64).abs() < 1e-5, "{pass} frame {i}: dt {} is not the steady frame's {dt}: {rows:?}", v[1]);
        }
        for w in rows.windows(2) {
            assert!(w[1][2] >= w[0][2], "{pass}: simTime went backwards: {w:?}");
        }
    }
    // The fixed pass still reads whole ticks.
    let fixed: Vec<&Vec<f64>> = lines.iter().filter(|(k, _)| *k == 'F').map(|(_, v)| v).collect();
    for w in fixed.windows(2) {
        assert!((w[1][1] - w[0][1] - 1.0 / 60.0).abs() < 1e-6, "fixedUpdate's simTime is not a step apart: {w:?}");
    }
}

/// **A new project reads the simulation clock; an old one keeps the frame's.**
#[test]
fn a_new_project_reads_the_simulation_clock_and_an_old_one_the_frame() {
    use floptle_scene::ScriptClockDoc as C;
    assert_eq!(floptle_scene::ProjectConfigDoc::for_new_project().script_clock, C::Simulation);
    let old: floptle_scene::ProjectConfigDoc = ron::from_str("(title: Some(\"old\"))").unwrap();
    assert_eq!(old.script_clock, C::Frame, "a project from before the setting changed clocks");
    let plain = ron::ser::to_string(&old).unwrap();
    assert!(!plain.contains("script_clock"), "the default clock is written: {plain}");
    let back: floptle_scene::ProjectConfigDoc =
        ron::from_str(&ron::ser::to_string(&floptle_scene::ProjectConfigDoc::for_new_project()).unwrap()).unwrap();
    assert_eq!(back.script_clock, C::Simulation, "the simulation clock does not round trip");
}
