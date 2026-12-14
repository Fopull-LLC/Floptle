use super::*;

/// Polling a key the host keeps says so, once, instead of reading `false`
/// forever.
///
/// The failure this replaces has no symptom: `input.pressed(k)` returning
/// false is what a key nobody pressed also looks like, so there is nothing
/// to log, nothing to assert and nothing to fall back to from inside the
/// game. One Console line is the whole difference between a five-second fix
/// and a player telling you your feature does not exist.
#[test]
fn polling_a_reserved_key_warns_once_and_says_what_takes_it() {
    let dir = std::env::temp_dir().join(format!("floptle_reserved_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "hotkey",
        "\
function update(node, dt)
  if input.pressed('f1') then end
  if input.key('F1') then end      -- same key, different spelling
  if input.pressed('i') then end   -- a key the game actually gets
end
",
    );
    let (mut world, _e) = world_with_script("hotkey");
    let mut host = ScriptHost::new();
    host.set_reserved_keys(&[("f1", "Play / Stop")]);
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    let warns: Vec<String> = host
        .drain_logs()
        .into_iter()
        .filter(|l| l.level == LogLevel::Warn)
        .map(|l| l.msg)
        .collect();
    assert_eq!(warns.len(), 1, "one line per key, not one per poll: {warns:?}");
    assert!(warns[0].contains("f1"), "names the key: {}", warns[0]);
    assert!(warns[0].contains("Play / Stop"), "names what takes it: {}", warns[0]);

    // …and it does not repeat every frame. A warning that floods the Console
    // is a warning that gets scrolled past.
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    assert!(
        host.drain_logs().iter().all(|l| l.level != LogLevel::Warn),
        "the same key warned twice"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An action's name handed to a raw key poller says so, once. `input.key("jump")`
/// reads false forever, which is also what nobody pressing jump looks like.
/// A name that is a key as well as an action ("Space") stays a key and is
/// silent: that poll works.
#[test]
fn polling_an_action_as_a_key_warns_once_and_names_the_action_reader() {
    let dir = std::env::temp_dir().join(format!("floptle_action_as_key_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "jumper",
        "\
function update(node, dt)
  if input.key('jump') then end
  if input.pressed('Jump') then end  -- same action, different spelling
  if input.key('space') then end     -- an action named Space is still a key
  if input.key('w') then end
end
",
    );
    let (mut world, _e) = world_with_script("jumper");
    let mut host = ScriptHost::new();
    {
        let sys = host.input_system();
        let mut sys = sys.borrow_mut();
        let mut map = sys.map().clone();
        map.actions.push(floptle_input::Action::new("Jump"));
        map.actions.push(floptle_input::Action::new("Space"));
        sys.set_map(map);
    }
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    let warns: Vec<String> = host
        .drain_logs()
        .into_iter()
        .filter(|l| l.level == LogLevel::Warn)
        .map(|l| l.msg)
        .collect();
    assert_eq!(warns.len(), 1, "one line for Jump, none for Space or w: {warns:?}");
    assert!(warns[0].contains("\"Jump\""), "names the action: {}", warns[0]);
    assert!(warns[0].contains("input.action(\"Jump\")"), "names the reader: {}", warns[0]);
    host.run(&mut world, &dir, 1.0 / 60.0, 1.0 / 60.0);
    assert!(
        host.drain_logs().iter().all(|l| l.level != LogLevel::Warn),
        "the same action warned twice"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// With nothing reserved — a headless harness, or a build that keeps no keys
/// — the check is silent. The default must not invent warnings.
#[test]
fn nothing_is_reserved_by_default() {
    let dir = std::env::temp_dir().join(format!("floptle_unreserved_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(&dir, "poll", "function update(node, dt)\n  if input.pressed('f1') then end\nend\n");
    let (mut world, _e) = world_with_script("poll");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    assert!(host.drain_logs().iter().all(|l| l.level != LogLevel::Warn));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn input_api_drives_a_script() {
    let dir = std::env::temp_dir().join("floptle_script_test_input");
    let _ = std::fs::create_dir_all(&dir);
    // Move +z while "w" is held; jump (+y) on the click edge.
    write_script(
        &dir,
        "mover",
        "function update(node, dt)\n  if input.key('w') then node.z = node.z + 1.0 end\n  if input.clicked(0) then node.y = node.y + 5.0 end\nend\n",
    );
    let (mut world, e) = world_with_script("mover");
    let mut host = ScriptHost::new();

    // No input → no movement.
    host.run(&mut world, &dir, 0.1, 0.1);
    assert_eq!(world.get::<Transform>(e).unwrap().translation.z, 0.0);

    // Hold "w" + click → moves +z and jumps +y.
    let mut snap = InputSnapshot::default();
    snap.keys_down.insert("w".into());
    snap.buttons_pressed[0] = true;
    host.set_input(snap);
    host.run(&mut world, &dir, 0.1, 0.1);
    let t = world.get::<Transform>(e).unwrap();
    assert!(t.translation.z >= 1.0, "w should move +z, z={}", t.translation.z);
    assert!(t.translation.y >= 5.0, "click should jump +y, y={}", t.translation.y);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
}

#[test]
fn input_released_edge() {
    let dir = std::env::temp_dir().join("floptle_script_test_released");
    let _ = std::fs::create_dir_all(&dir);
    write_script(
        &dir,
        "rel",
        "function update(node, dt)\n  if input.released('e') then node.x = node.x + 1 end\nend\n",
    );
    let (mut world, e) = world_with_script("rel");
    let mut host = ScriptHost::new();
    // Release edge → +1.
    let mut snap = InputSnapshot::default();
    snap.keys_released.insert("e".into());
    host.set_input(snap);
    host.run(&mut world, &dir, 0.1, 0.0);
    assert!((world.get::<Transform>(e).unwrap().translation.x - 1.0).abs() < 1e-6);
    // No release → unchanged.
    host.set_input(InputSnapshot::default());
    host.run(&mut world, &dir, 0.1, 0.0);
    assert!((world.get::<Transform>(e).unwrap().translation.x - 1.0).abs() < 1e-6);
    assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
}

/// **`{ quiet = true }` lets a lookup find nothing without a word.** A game
/// that looks for its manager and makes one when it is missing expects the
/// miss; the warning was noise there. Without the option it still says what
/// the scene does carry.
#[test]
fn a_quiet_find_script_says_nothing_and_a_plain_one_still_warns() {
    let dir = std::env::temp_dir().join(format!("floptle_quiet_find_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    write_script(&dir, "quiet", "function update(node, dt)\n  local m = findScript('manager', { quiet = true })\n  local ms = findScripts('manager', { quiet = true })\nend\n");
    let (mut world, _e) = world_with_script("quiet");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    let said: Vec<String> = host.drain_logs().into_iter().filter(|l| l.msg.contains("found nothing")).map(|l| l.msg).collect();
    assert!(said.is_empty(), "a quiet lookup spoke: {said:?}");
    assert!(host.errors().is_empty(), "{:?}", host.errors());

    write_script(&dir, "loud", "function update(node, dt)\n  local m = findScript('manager')\nend\n");
    let (mut world, _e) = world_with_script("loud");
    let mut host = ScriptHost::new();
    host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
    let said: Vec<String> = host.drain_logs().into_iter().filter(|l| l.msg.contains("found nothing")).map(|l| l.msg).collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(said.len(), 1, "a plain lookup still says so: {said:?}");
}
