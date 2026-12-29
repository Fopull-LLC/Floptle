//! A script that fails once is not a script that is gone: what one instance
//! raised, or one pass that overran, must not stop the instances of that file
//! that come later — every enemy of a game is one file, and a streamed world
//! builds each enemy's instance the first time its room is switched on.

use super::*;

fn foe(world: &mut World, name: &str) -> floptle_core::Entity {
    let e = world.spawn();
    world.insert(e, Transform::IDENTITY);
    world.insert(e, floptle_core::Name(name.into()));
    world.insert(e, Scripts(vec![floptle_core::ScriptInst::new("foe")]));
    e
}

const FOE: &str = "\
function start(node)
  node.x = 1
end
function update(node, dt)
  node.y = node.y + 1
  if node.name == 'bad' and not raised then
    raised = true
    error('boom')
  end
end
";

/// **One instance raising does not keep the next one from being built.** A
/// runtime error used to be cached on the file the way a compile error is,
/// and a file carrying a cached error is never built again: every node given
/// that script afterwards — an enemy streamed in, a spawned one — sat there
/// without its `start`, without its `update`, for the rest of the session.
#[test]
fn an_instance_that_raised_once_does_not_stop_later_instances_of_its_file() {
    let dir = std::env::temp_dir().join(format!("floptle-survives-raise-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write_script(&dir, "foe", FOE);
    let mut world = World::default();
    let bad = foe(&mut world, "bad");
    let mut host = ScriptHost::new();
    host.set_playing(true);
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    let said = host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n");
    assert!(said.contains("boom"), "the error was never reported:\n{said}");
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    // Later, a new node with the same script: its room was switched on.
    let late = foe(&mut world, "late");
    for i in 2..5 {
        host.run(&mut world, &dir, 1.0 / 60.0, i as f32 / 60.0);
    }
    let t = world.get::<Transform>(late).unwrap().translation;
    assert_eq!(t.x, 1.0, "the later instance's start never ran");
    assert!(t.y >= 2.0, "the later instance's update never ran (y {})", t.y);
    let b = world.get::<Transform>(bad).unwrap().translation;
    assert!(b.y >= 4.0, "the instance that raised once stopped running (y {})", b.y);
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A pass that overran once does not keep the next instance from being
/// built either.** On the web the budget's clock is the wall, and a phone
/// that suspends the page mid-pass runs it out for whichever script was in
/// the middle of one.
#[test]
fn an_instance_that_overran_once_does_not_stop_later_instances_of_its_file() {
    let dir = std::env::temp_dir().join(format!("floptle-survives-overrun-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write_script(
        &dir,
        "foe",
        "function start(node) node.x = 1 end\n\
         function update(node, dt)\n  node.y = node.y + 1\n  if node.name == 'slow' and not spun then\n    spun = true\n    while true do end\n  end\nend\n",
    );
    let mut world = World::default();
    foe(&mut world, "slow");
    let mut host = ScriptHost::new();
    host.set_script_budget(std::time::Duration::from_millis(50));
    host.set_playing(true);
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    let said = host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n");
    assert!(said.contains("50 ms"), "the overrun was never reported:\n{said}");
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    let late = foe(&mut world, "late");
    for i in 2..5 {
        host.run(&mut world, &dir, 1.0 / 60.0, i as f32 / 60.0);
    }
    let t = world.get::<Transform>(late).unwrap().translation;
    assert_eq!(t.x, 1.0, "the later instance's start never ran");
    assert!(t.y >= 2.0, "the later instance's update never ran (y {})", t.y);
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A crowd counts one strike a frame, and its loop costs one budget a
/// frame.** Every instance of a file shares the file's name, so a frame in
/// which ten of them overran counted as ten frames in a row: one bad frame
/// could stop the file for the session. The instances after the first
/// overrun sit the rest of the frame out instead, so a loop without an exit
/// in every instance still freezes a frame for one budget, not ten, and is
/// stopped after `STRIKES` frames. `script.errors()` then says so.
#[test]
fn a_crowd_of_one_file_counts_one_strike_a_frame_and_says_when_it_is_stopped() {
    let dir = std::env::temp_dir().join(format!("floptle-survives-crowd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write_script(&dir, "foe", "function update(node, dt)\n  while true do end\nend\n");
    let mut world = World::default();
    for i in 0..10 {
        foe(&mut world, &format!("foe{i}"));
    }
    let mut host = ScriptHost::new();
    let budget = std::time::Duration::from_millis(40);
    host.set_script_budget(budget);
    host.set_playing(true);
    let errors = |host: &ScriptHost| -> (f64, Vec<String>) {
        host.lua
            .load(
                "local out = {}\n\
                 for _, e in ipairs(script.errors()) do\n\
                   out[#out + 1] = string.format('%s %s %d %s', e.script, e.kind, e.count, tostring(e.stopped))\n\
                 end\n\
                 return script.errorCount(), out",
            )
            .eval::<(f64, Vec<String>)>()
            .unwrap()
    };
    // Timed as the budget times it: this thread's CPU where the platform
    // says, the wall where it does not. By the wall, a machine running the
    // rest of the suite beside it took 200 ms to give the frame its 40.
    let spent = || crate::budget::thread_cpu().unwrap_or_else(|| START.elapsed());
    static START: std::sync::LazyLock<floptle_core::time::Instant> = std::sync::LazyLock::new(floptle_core::time::Instant::now);
    for frame in 0..crate::budget::STRIKES {
        let t = spent();
        host.run(&mut world, &dir, 1.0 / 60.0, frame as f32 / 60.0);
        let took = spent().saturating_sub(t);
        assert!(took < budget * 4, "frame {frame} froze for {took:?}: every instance overran in turn");
        let (count, list) = errors(&host);
        assert_eq!(count, (frame + 1) as f64, "frame {frame}: {list:?}");
        let stopped = frame + 1 == crate::budget::STRIKES;
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0], format!("foe budget {} {stopped}", frame + 1), "frame {frame}");
    }
    // Stopped: no more overruns, no more errors.
    let t = spent();
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0);
    assert!(spent().saturating_sub(t) < budget, "a stopped file was called again");
    assert_eq!(errors(&host).0, crate::budget::STRIKES as f64);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `script.errors()` names a hook that raised, grouped, with its count.
#[test]
fn script_errors_lists_what_raised() {
    let dir = std::env::temp_dir().join(format!("floptle-survives-list-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write_script(&dir, "foe", "function update(node, dt)\n  local t = nil\n  return t.x\nend\n");
    let mut world = World::default();
    foe(&mut world, "a");
    foe(&mut world, "b");
    let mut host = ScriptHost::new();
    host.set_playing(true);
    for i in 0..3 {
        host.run(&mut world, &dir, 1.0 / 60.0, i as f32 / 60.0);
    }
    let (n, script, kind, count, stopped, msg): (usize, String, String, u32, bool, String) = host
        .lua
        .load("local l = script.errors() local e = l[1] return #l, e.script, e.kind, e.count, e.stopped, e.message")
        .eval()
        .unwrap();
    assert_eq!((n, script.as_str(), kind.as_str(), count, stopped), (1, "foe", "error", 6, false), "{msg}");
    assert!(msg.contains(":3:") && msg.contains("index nil"), "{msg}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A new Play starts with no failures and no text input.** What the last
/// run raised stayed in `script.errors()`, still marked stopped after the new
/// run let those scripts go again; and a script that had asked for text input
/// left `input.isTextInput()` true, and a phone's keyboard up, in the next.
#[test]
fn a_new_play_forgets_the_last_runs_failures_and_text_input() {
    let dir = std::env::temp_dir().join(format!("floptle-survives-replay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write_script(&dir, "foe", "function update(node, dt)\n  input.startTextInput()\n  local t = nil\n  return t.x\nend\n");
    let mut world = World::default();
    foe(&mut world, "a");
    let mut host = ScriptHost::new();
    host.set_playing(true);
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    let before: (u32, bool) = host.lua.load("return script.errorCount(), input.isTextInput()").eval().unwrap();
    assert_eq!(before, (1, true), "the first run neither raised nor asked for text: the test proves nothing");
    // Stop, then Play: what the editor does at the start of a run.
    host.reset_instances();
    host.reset_diagnostics();
    let after: (u32, bool) = host.lua.load("return script.errorCount(), input.isTextInput()").eval().unwrap();
    assert_eq!(after, (0, false), "a new Play kept the last run's failures or its text input");
    let _ = std::fs::remove_dir_all(&dir);
}
