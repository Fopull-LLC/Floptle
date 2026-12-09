//! A movement controller's engine half, through the real play loop: the
//! capsule's feet report reaching `fixedUpdate`, a one-tick snap skip reaching
//! the simulation, and `inputDt` beside the input each pass reads.

use floptle_core::FixedTimestep;

/// A project whose only scene is a landing and a flight of stairs going
/// down in +x (treads 0.6 deep, risers 0.2), with a capsule on the landing
/// running `walker.lua`. Played at 60 ticks a second.
fn stairs_project(tag: &str, walker: &str) -> (crate::Editor, std::path::PathBuf) {
    let d = std::env::temp_dir().join(format!("floptle_movement_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("scenes")).unwrap();
    std::fs::create_dir_all(d.join("scripts")).unwrap();
    std::fs::write(d.join("project.ron"), "(title: Some(\"m\"), entry_scene: Some(\"scenes/first.ron\"))").unwrap();
    std::fs::write(d.join("scripts/walker.lua"), walker).unwrap();
    let mut nodes = String::from(
        "(name: \"Gravity\", matter: GravityVolume(radial: false, strength: 10.0, radius: 0.0)),\
         (name: \"Landing\", transform: (translation: (-5.0, -2.5, 0.0)), matter: Empty, \
          rigidbody: Some((mode: Static, boxed: true, half_extents: (5.0, 2.5, 3.0)))),",
    );
    for i in 1..8 {
        let top = -0.2 * i as f32;
        let x = 0.6 * (i - 1) as f32 + 0.3;
        nodes += &format!(
            "(name: \"Tread{i}\", transform: (translation: ({x}, {}, 0.0)), matter: Empty, \
             rigidbody: Some((mode: Static, boxed: true, half_extents: (0.3, 2.5, 3.0)))),",
            top - 2.5
        );
    }
    nodes += "(name: \"Walker\", transform: (translation: (-0.6, 1.3, 0.0)), scripts: [(kind: \"walker\")], matter: Empty, \
              rigidbody: Some((capsule: true, radius: 0.35, height: 2.4, friction: 0.0)))";
    std::fs::write(d.join("scenes/first.ron"), format!("(name: \"s\", nodes: [{nodes}])")).unwrap();
    let mut ed = crate::Editor::default();
    ed.open_project(d.clone());
    ed.game_tick = FixedTimestep::new(60.0);
    ed.toggle_play();
    assert!(ed.playing, "{tag}: did not enter play");
    (ed, d)
}

/// Each `FEET` line the walker logged: `(snapDelta, snapStep)`, and how far
/// below where it started the body ended.
fn walk(tag: &str, walker: &str, frames: usize) -> (Vec<(f64, bool)>, f64) {
    let (mut ed, d) = stairs_project(tag, walker);
    let mut out = Vec::new();
    let mut heights = Vec::new();
    for _ in 0..frames {
        ed.play_step(1.0 / 60.0, true);
        ed.drain_script_logs();
        for e in ed.console.entries.drain(..) {
            if let Some(rest) = e.msg.strip_prefix("FEET ") {
                let v: Vec<&str> = rest.split_whitespace().collect();
                out.push((v[0].parse().unwrap(), v[1] == "true"));
                heights.push(v[2].parse::<f64>().unwrap());
            }
        }
    }
    assert!(ed.script_host.errors().is_empty(), "{tag}: {:?}", ed.script_host.errors());
    let _ = std::fs::remove_dir_all(&d);
    let dropped = heights.first().copied().unwrap_or(0.0) - heights.last().copied().unwrap_or(0.0);
    (out, dropped)
}

const WALKER: &str = "function fixedUpdate(node, dt)\n\
       n = (n or 0) + 1\n\
       if n > 60 then node.vx = 1.5 node.vz = 0 end\n\
       SKIP\n\
       log(string.format('FEET %.4f %s %.4f', node.snapDelta, tostring(node.snapStep), node.tickY))\n\
     end\n";

/// **A script reads each stair riser the feet took the body down.** The
/// body is walked off the landing and down the stairs; the tick after each
/// riser, `node.snapDelta` reads the riser's drop and `node.snapStep` says it
/// was a step.
#[test]
fn a_script_reads_the_riser_the_feet_took_its_body_down() {
    let (feet, dropped) = walk("riser", &WALKER.replace("SKIP", ""), 150);
    assert!(dropped > 0.5, "the body went down the stairs, {dropped} m");
    let steps: Vec<f64> = feet.iter().filter(|f| f.1).map(|f| f.0).collect();
    // The lip of the landing can take the body over two ticks (the rounded
    // bottom slides off it before the feet find the tread below); every
    // tread after that is one whole riser in one tick.
    let whole = steps.iter().filter(|d| (**d + 0.2).abs() < 0.03).count();
    assert!(whole >= 2, "several risers walked down, each read as its drop: {steps:?} of {feet:?}");
    assert!(steps.iter().all(|d| (-0.23..-0.05).contains(d)), "every step is a drop down a riser: {steps:?}");
}

/// **`node.skipGroundSnap` reaches the simulation, a tick at a time.**
/// Written every tick, the feet never take the body down a riser: it steps
/// off each tread and falls instead, and no tick reads a pull down.
#[test]
fn a_skip_written_each_tick_leaves_the_body_to_fall_down_the_stairs() {
    let (feet, dropped) = walk("skip", &WALKER.replace("SKIP", "node.skipGroundSnap = true"), 150);
    assert!(dropped > 0.5, "the body still went down the stairs, {dropped} m");
    let pulled = feet.iter().map(|f| f.0).fold(0.0f64, f64::min);
    assert!(pulled > -1e-3, "skipped every tick, the feet never pulled the body down: {pulled} in {feet:?}");
    assert!(feet.iter().all(|f| !f.1), "and nothing read as a step: {feet:?}");
}

/// **`inputDt` is the measured span of the input each pass reads.** A frame
/// measured at 21 ms reads 21 ms in `update` however its `dt` was snapped;
/// in `fixedUpdate` the first tick of a frame reads the frames of input it
/// drains and a second tick in the same frame reads none.
#[test]
fn input_dt_is_the_span_of_input_each_pass_reads() {
    let (mut ed, d) = stairs_project(
        "inputdt",
        "function update(node, dt) log(string.format('U %.4f %.4f', inputDt, dt)) end\n\
         function fixedUpdate(node, dt) log(string.format('F %.4f', inputDt)) end\n",
    );
    let mut run = |measured: Option<f32>, dt: f32| -> Vec<String> {
        ed.frame_input_dt = measured;
        ed.play_step(dt, true);
        ed.drain_script_logs();
        ed.console.entries.drain(..).map(|e| e.msg).filter(|m| m.starts_with("U ") || m.starts_with("F ")).collect()
    };
    run(None, 1.0 / 60.0);
    let one = run(Some(0.021), 1.0 / 60.0);
    assert!(one.contains(&"U 0.0210 0.0167".to_string()), "update reads the measured span, dt the snapped one: {one:?}");
    assert!(one.contains(&"F 0.0210".to_string()), "its tick reads the same frame's input: {one:?}");
    let two = run(Some(0.034), 2.0 / 60.0);
    let ticks: Vec<&String> = two.iter().filter(|m| m.starts_with("F ")).collect();
    assert_eq!(ticks.len(), 2, "a long frame runs two ticks: {two:?}");
    assert_eq!(ticks[0], "F 0.0340", "the first drains the frame's input: {two:?}");
    assert_eq!(ticks[1], "F 0.0000", "the second reads none: {two:?}");
    assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
    let _ = std::fs::remove_dir_all(&d);
}
