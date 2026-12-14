//! **Under `floptle run`, a press is a press for one frame.** A script that
//! simulates a key and reads `input.justPressed` in `update` used to see it
//! true on every frame after the first, because the headless loop never
//! opened or closed a frame's input the way the windowed loop does: the edge
//! stayed in place until the process ended. A game whose interact prompt and
//! dialogue advance on `justPressed` fired them on every frame of a test run.
//!
//! The same run presses an action bound only to the mouse (`Fire`, as the
//! starter map binds it) by name, which `input.simulate` could not reach
//! through its keyboard route.

// The `floptle` binary needs the authoring half; see the note at the top of
// `the_json_verbs_emit_only_json.rs`.
#![cfg(feature = "editor-ui")]

use std::process::Command;

#[test]
fn a_simulated_press_is_just_pressed_for_one_frame_and_an_action_presses_by_name() {
    let d = std::env::temp_dir().join(format!("flrunpress-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("scenes")).unwrap();
    std::fs::create_dir_all(d.join("scripts")).unwrap();
    std::fs::write(d.join("project.ron"), "(title: Some(\"k\"), entry_scene: Some(\"scenes/first.ron\"))").unwrap();
    std::fs::write(
        d.join("input.ron"),
        "InputMap(actions: [\
         Action(name: \"Interact\", bindings: [Binding(source: Key(KeyE))]),\
         Action(name: \"Fire\", bindings: [Binding(source: Mouse(Left)), Binding(source: Pad(id: Any, ctrl: Axis(RightZ)))]),\
         Action(name: \"Guard\", bindings: [Binding(source: Pad(id: Any, ctrl: Button(South)))]),\
         ])",
    )
    .unwrap();
    // One letter per thing seen on a frame, frames separated by spaces:
    // J justPressed Interact, P input.pressed('e'), K input.key('e'),
    // F justPressed Fire, H Fire held, C input.clicked(0), B input.button(0),
    // R justReleased Fire.
    std::fs::write(
        d.join("scripts/bot.lua"),
        r#"local f = 0
local seen = {}
function update(node, dt)
  f = f + 1
  local s = ''
  if input.justPressed('Interact') then s = s .. 'J' end
  if input.pressed('e') then s = s .. 'P' end
  if input.key('e') then s = s .. 'K' end
  if input.justPressed('Fire') then s = s .. 'F' end
  if input.action('Fire') then s = s .. 'H' end
  if input.clicked(0) then s = s .. 'C' end
  if input.button(0) then s = s .. 'B' end
  if input.justReleased('Fire') then s = s .. 'R' end
  seen[#seen + 1] = s == '' and '-' or s
  if f == 2 then input.simulate{ key = 'e' } end
  if f == 5 then input.simulate{ key = 'e', down = false } end
  if f == 7 then input.simulate{ action = 'Fire' } end
  if f == 10 then input.simulate{ action = 'Fire', down = false } end
  if f == 13 then
    print('trace ' .. table.concat(seen, ' '))
    local ok, err = pcall(input.simulate, { action = 'Guard' })
    print('padOnly ' .. tostring(ok) .. ' ' .. tostring(err):match('has no keyboard or mouse binding') )
    ok, err = pcall(input.simulate, { action = 'Nope' })
    print('unknown ' .. tostring(ok) .. ' ' .. tostring(err):match('no action called "Nope"'))
  end
end
"#,
    )
    .unwrap();
    std::fs::write(d.join("scenes/first.ron"), "(name: \"s\", nodes: [(name: \"Bot\", scripts: [(kind: \"bot\")])])")
        .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_floptle"))
        .args(["run", &d.to_string_lossy(), "--frames", "20", "--json"])
        .output()
        .expect("run floptle run");
    let text = String::from_utf8_lossy(&out.stdout);
    let doc: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(doc["errors"], 0, "the script raised: {text}");
    let line = |tag: &str| {
        doc["log"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|l| l["message"].as_str().filter(|m| m.starts_with(tag)).map(str::to_string))
            .unwrap_or_else(|| panic!("no `{tag}` line: {text}"))
    };
    // Simulated on frame 2, seen from frame 3: pressed once, held to the
    // release asked for on frame 5. Then Fire, by name, through the left
    // mouse button: down from frame 8, clicked once, up on frame 11.
    assert_eq!(
        line("trace "),
        "trace - - JPK K K - - FHCB HB HB R - -",
        "per frame: Interact/e, then Fire through the mouse"
    );
    assert_eq!(line("padOnly "), "padOnly false has no keyboard or mouse binding");
    assert_eq!(line("unknown "), "unknown false no action called \"Nope\"");
    let _ = std::fs::remove_dir_all(&d);
}
