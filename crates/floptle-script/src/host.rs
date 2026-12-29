//! The [`ScriptHost`] engine loop: source hot-reload generations, per-(node,
//! script) sandbox instances, the per-frame update (mirror the scene, call
//! `start`/`update`, apply node writes), and log/error capture.

use crate::{seed_fingerprint, source_may_assign_global, source_writes_params, Hooks, KindId};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use floptle_core::transform::Transform;
use floptle_core::{Entity, Material, Matter, Scripts, Visible, World};
use mlua::{Lua, RegistryKey, Table, Value, Variadic};

use crate::api::{apply_component_field, mirror_components};
use crate::env::{
    apply_node, build_env, build_env_compiled, lifecycle_fn, material_key, new_node_handle, node_pre, node_table,
    params_table,
};
use crate::preprocess::preprocess;

/// Collect the dotted names reachable from a Lua table, for
/// [`ScriptHost::api_surface`].
///
/// `seen` breaks the reference cycles Lua tables freely contain (`_G._G`, a
/// module that stores itself). The depth cap keeps the walk to the shape an API
/// actually has — a table, its members, and one level of nesting under those.
fn flatten(
    t: &Table,
    prefix: &str,
    seen: &mut std::collections::HashSet<usize>,
    depth: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    if depth > 2 || !seen.insert(t.to_pointer() as usize) {
        return out;
    }
    for pair in t.pairs::<Value, Value>().flatten() {
        let (k, v) = pair;
        let Value::String(name) = k else { continue };
        let Ok(name) = name.to_str() else { continue };
        let name = name.to_string();
        // `_G`, `__index` and friends are plumbing, not API. `package` and
        // `debug` are stdlib bulk that the diff would drop anyway — skipping
        // them keeps the walk cheap.
        if name.starts_with('_') || name == "package" || name == "debug" {
            continue;
        }
        let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}.{name}") };
        match v {
            Value::Table(inner) => {
                out.push(path.clone());
                out.extend(flatten(&inner, &path, seen, depth + 1));
            }
            Value::Function(_) => out.push(path),
            // A plain value the engine seeded (`dt`, `time`, `synced`).
            _ if depth == 0 => out.push(path),
            _ => {}
        }
    }
    out
}

/// Lua argument tuples for the `gizmo.*` draw calls: positions, then the
/// optional size/length and 0–1 RGB tail.
type GizmoLineArgs = (f64, f64, f64, f64, f64, f64, Option<f64>, Option<f64>, Option<f64>);
type GizmoRayArgs = (f64, f64, f64, f64, f64, f64, Option<f64>, Option<f64>, Option<f64>, Option<f64>);
type GizmoBallArgs = (f64, f64, f64, Option<f64>, Option<f64>, Option<f64>, Option<f64>);
use crate::{
    error_line, gizmo_color, install_handle_api, AnimCmd, AnimInfo, BodyState, GizmoCmd,
    CompiledChunk, InputSnapshot, Instance, LogLevel, SceneMirror, ScriptHost, ScriptLog, Shared, Source,
    VfxCmd, VfxInfo,
};

/// Every key a `scene.load` options table reads.
pub(crate) const SCENE_LOAD_KEYS: &[&str] = &["additive", "environment", "offset", "parent", "replicate", "fade", "color"];

/// Render any Lua value as readable Console text: primitives plainly, engine
/// handles by identity (`node "Player" (#4)`, `component "RigidBody" of …`),
/// userdata via `__tostring` (vec3/vec2 print their components), and tables
/// Deeply — short arrays inline, everything else as an indented block with
/// sorted keys, cycle detection, and depth/entry caps so a self-referential
/// or huge table can never wedge a frame.
fn pretty_value(v: &Value, depth: usize, seen: &mut Vec<*const std::ffi::c_void>) -> String {
    const MAX_DEPTH: usize = 4;
    match v {
        Value::Nil => "nil".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Integer(n) => n.to_string(),
        Value::Number(n) => n.to_string(),
        // Bare at the top level (what you print reads as you wrote it),
        // quoted inside tables (so "" vs nil vs 5 stay distinguishable).
        Value::String(s) if depth == 0 => s.to_string_lossy().to_string(),
        Value::String(s) => format!("\"{}\"", s.to_string_lossy()),
        Value::Function(_) => "<function>".into(),
        Value::Thread(_) => "<thread>".into(),
        Value::LightUserData(_) => "<pointer>".into(),
        Value::UserData(_) => v.to_string().unwrap_or_else(|_| "<userdata>".into()),
        // Luau's native vector — a `fast` vec3, written the way
        // `exact`'s `__tostring` writes one so `print(v)` reads `vec3(1, 2, 3)`
        // in both modes. Not `Value::to_string`: mlua formats a vector itself
        // (`vector(1, 2, 3)`) rather than through the metatable, and not
        // `<value>`, which is what this arm's absence printed.
        Value::Vector(vec) => format!(
            "vec3({}, {}, {})",
            f64::from(vec.x()),
            f64::from(vec.y()),
            f64::from(vec.z())
        ),
        Value::Error(e) => format!("<error: {e}>"),
        Value::Table(t) => {
            // An `exact` vec3 is a table now, and prints as the vector it is.
            if let Some(v) = crate::math_api::exact_components(t) {
                return format!("vec3({}, {}, {})", v.x, v.y, v.z);
            }
            if depth >= MAX_DEPTH {
                return "{…}".into();
            }
            let p = t.to_pointer();
            if seen.contains(&p) {
                return "<cycle>".into();
            }
            seen.push(p);
            let out = pretty_table(t, depth, seen);
            seen.pop();
            out
        }
        _ => "<value>".into(),
    }
}

/// The table arm of [`pretty_value`]: engine handles first, then arrays
/// (inline when short), then key-sorted blocks.
fn pretty_table(t: &Table, depth: usize, seen: &mut Vec<*const std::ffi::c_void>) -> String {
    // Engine handles are `{__id, …}` tables with a metatable — print what
    // they point at, not their internals.
    if let Ok(Some(id)) = t.raw_get::<Option<u32>>("__id") {
        if let Ok(Some(comp)) = t.raw_get::<Option<String>>("__comp") {
            return format!("component \"{comp}\" (node #{id})");
        }
        if let Ok(Some(script)) = t.raw_get::<Option<String>>("__script") {
            return format!("script \"{script}\" (node #{id})");
        }
        // A node handle: name + position through its own metatable getters.
        let name = t.get::<Option<String>>("name").ok().flatten();
        let pos = t
            .get::<Value>("pos")
            .ok()
            .filter(|p| !p.is_nil())
            .and_then(|p| p.to_string().ok());
        return match (name, pos) {
            (Some(n), Some(p)) => format!("node \"{n}\" (#{id}) at {p}"),
            (Some(n), None) => format!("node \"{n}\" (#{id})"),
            _ => format!("node #{id} (not in the scene)"),
        };
    }

    const MAX_ENTRIES: usize = 40;
    let mut items: Vec<(Value, Value)> = Vec::new();
    let mut extra = 0usize;
    for pair in t.clone().pairs::<Value, Value>() {
        let Ok((k, v)) = pair else { continue };
        if items.len() < MAX_ENTRIES {
            items.push((k, v));
        } else {
            extra += 1;
        }
    }
    if items.is_empty() && extra == 0 {
        return "{}".into();
    }
    // Array part: keys exactly 1..=n (any order) render without keys.
    let is_array = extra == 0
        && items.iter().all(|(k, _)| matches!(k, Value::Integer(i) if *i >= 1))
        && {
            let mut ks: Vec<mlua::Integer> = items
                .iter()
                .filter_map(|(k, _)| if let Value::Integer(i) = k { Some(*i) } else { None })
                .collect();
            ks.sort_unstable();
            ks.iter().enumerate().all(|(i, &k)| k == i as mlua::Integer + 1)
        };
    let pad = "  ".repeat(depth + 1);
    let close_pad = "  ".repeat(depth);
    if is_array {
        items.sort_by_key(|(k, _)| if let Value::Integer(i) = k { *i } else { 0 });
        let vals: Vec<String> =
            items.iter().map(|(_, v)| pretty_value(v, depth + 1, seen)).collect();
        let width: usize = vals.iter().map(|s| s.len() + 2).sum();
        if width <= 64 && vals.iter().all(|s| !s.contains('\n')) {
            return format!("{{{}}}", vals.join(", "));
        }
        let body: Vec<String> = vals.iter().map(|v| format!("{pad}{v},")).collect();
        return format!("{{\n{}\n{close_pad}}}", body.join("\n"));
    }
    // Map: sort by rendered key so output is stable run to run.
    let mut rows: Vec<(String, String)> = items
        .iter()
        .map(|(k, v)| {
            let key = match k {
                Value::String(s) => {
                    let s = s.to_string_lossy().to_string();
                    let ident = !s.is_empty()
                        && s.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
                        && s.chars().all(|c| c.is_alphanumeric() || c == '_');
                    if ident { s } else { format!("[\"{s}\"]") }
                }
                other => format!("[{}]", pretty_value(other, depth + 1, seen)),
            };
            (key, pretty_value(v, depth + 1, seen))
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut body: Vec<String> =
        rows.iter().map(|(k, v)| format!("{pad}{k} = {v},")).collect();
    if extra > 0 {
        body.push(format!("{pad}… (+{extra} more)"));
    }
    format!("{{\n{}\n{close_pad}}}", body.join("\n"))
}

/// Which lifecycle pass a script run is: the per-frame pass (`start`/`update`),
/// the per-gameplay-tick pass (`fixedUpdate`), or the post-physics camera pass
/// (`lateUpdate` — after the interpolated transform writeback, so followers
/// sample this frame's final poses instead of last frame's).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Frame,
    Fixed,
    Late,
}

/// What a pass owes an instance it has no hook for — see
/// [`ScriptHost::hookless_here`].
enum Hookless {
    /// It has a hook here, or it is not started: the full road.
    No,
    /// Nothing anyone could see.
    Nothing,
    /// Its kept `node` table, drained and re-stamped.
    Refresh((u32, KindId)),
}

impl Default for ScriptHost {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
thread_local! {
    /// How many times a `params` table was built from its seed — the guard on
    /// the fingerprint. Test-only; the number means nothing outside one.
    pub(crate) static PARAMS_REBUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many times the scene mirror was rebuilt from scratch rather than
    /// refreshed — the guard on the revision test in `sync_scene`.
    pub(crate) static FULL_SYNCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many times a `params` table was scanned for writes — the guard on
    /// the source flag. Test-only.
    pub(crate) static PARAMS_SCANS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Node transforms written back to the world by `flush_scene` — the
    /// guard on flushing each write once. Test-only.
    pub(crate) static FLUSHED_TRANSFORMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Node tables handed back untouched because nothing could have changed
    /// them (`env::stamp_unchanged`) — the guard that the check is reached.
    /// Test-only.
    pub(crate) static STAMPS_SKIPPED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The share of `STAMPS_SKIPPED` answered by `hookless_here`, before
    /// any refresh began — the guard that the early answer is reached.
    /// Test-only.
    pub(crate) static STAMPS_SKIPPED_EARLY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Nanoseconds spent inside the at-rest check's Lua call, while
    /// `STAMP_CHECK_TIMED` is set — the bench's split between the call and
    /// the rest of the hookless road. Test-only.
    pub(crate) static STAMP_CHECK_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    pub(crate) static STAMP_CHECK_TIMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A screen shader's name as a script writes it: the file name without its
/// extension, lower-cased (`"shaders/WaterFx.flsl"` is `"waterfx"`).
fn screen_shader_stem(path: &str) -> String {
    std::path::Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// `node:setShaderParam` on a model that has per-part overrides and no node
/// Material: the uniform goes to every part that wears a shader.
/// `false` when no part does — the caller says so.
fn fan_out_param(world: &mut World, ent: Entity, name: &str, v: [f32; 4]) -> bool {
    let Some(om) = world.get_mut::<floptle_core::ObjectMaterials>(ent) else { return false };
    let mut landed = false;
    for m in om.0.values_mut().filter(|m| m.shader.is_some()) {
        m.shader_params.insert(name.to_string(), v);
        landed = true;
    }
    landed
}

/// A shader write with nothing to land on, said once per (node, material,
/// knob) — it is written from `update`, so anything louder is a Console full
/// of the same line. Silence was the bug: `setShaderTexture("face", …)` on a
/// model with part overrides did nothing and said nothing.
fn shader_nowhere(
    warned: &mut std::collections::HashSet<(u32, String, String)>,
    logs: &RefCell<Vec<ScriptLog>>,
    names: &HashMap<u32, String>,
    eid: u32,
    part: &str,
    knob: &str,
    why: &str,
) {
    if !warned.insert((eid, part.to_string(), knob.to_string())) {
        return;
    }
    let node = names.get(&eid).cloned().unwrap_or_else(|| format!("#{eid}"));
    let target = if part.is_empty() {
        format!("node {node:?}")
    } else {
        format!("part {part:?} of {node:?}")
    };
    logs.borrow_mut().push(ScriptLog {
        level: LogLevel::Warn,
        msg: format!(
            "setShaderParam/setShaderTexture({knob:?}): {target} {why}, so there is nothing for \
             it to drive. Give the part a material with a .flsl shader in the Inspector \
             (per-part shader assignment is authoring, not a script call); said once."
        ),
        source: None,
    });
}

/// The current script's `(name, line)` taken from the Lua call stack, so a
/// Console line can jump to where it was logged.
fn caller(lua: &Lua) -> Option<(String, u32)> {
        let d = lua.inspect_stack(1)?;
        let src = d.source();
        let name = src.source.as_ref().map(|c| c.trim_start_matches(['@', '=']).to_string())?;
        Some((name, d.curr_line().max(0) as u32))
}


/// `log(...)` and Lua's own `print(...)`, both feeding the engine Console.
fn install_console(lua: &Lua, logs: &Rc<RefCell<Vec<ScriptLog>>>, dropped_lines: &Rc<Cell<usize>>) {
    // `log("...")` and Lua's stdlib `print(...)` both feed the engine Console.
    {
        let sink = logs.clone();
        let dropped = dropped_lines.clone();
        if let Ok(log) = lua.create_function(move |lua, msg: String| {
            // Pushed, not printed. Whoever owns this host mirrors the drained
            // feed to stderr itself (`Editor::drain_script_logs`), so an
            // `eprintln!` here put every `log(...)` on the terminal twice
            // while `print(...)` — which only pushes — appeared once. Two
            // copies of one line reads as the code having run twice, which
            // is a bad thing for a logging call to imply.
            push_capped(&sink, &dropped, ScriptLog { level: LogLevel::Debug, msg, source: caller(lua) });
            Ok(())
        }) {
            let _ = lua.globals().set("log", log);
        }
    }
    {
        let sink = logs.clone();
        let dropped = dropped_lines.clone();
        if let Ok(print) = lua.create_function(move |lua, args: Variadic<Value>| {
            // Deep, Console-ready rendering of any value: nested tables,
            // node/component/script handles, vec3s — see `pretty_value`.
            let parts: Vec<String> = args
                .iter()
                .map(|v| pretty_value(v, 0, &mut Vec::new()))
                .collect();
            let msg = if parts.iter().any(|p| p.contains('\n')) {
                parts.join("\n")
            } else {
                parts.join("\t")
            };
            // Pushed, not printed — see the note on `log` above.
            push_capped(&sink, &dropped, ScriptLog { level: LogLevel::Debug, msg, source: caller(lua) });
            Ok(())
        }) {
            let _ = lua.globals().set("print", print);
        }
    }
}

/// The option keys `input.simulate` takes.
pub(crate) const SIMULATE_KEYS: &[&str] = &["key", "button", "action", "down", "mouse", "scroll", "text", "touch", "at"];

/// The binding `input.simulate{ action = name }` presses: the first one a
/// keyboard and mouse can reach (its source and every modifier a key or a
/// mouse button) that serves player 1, preferring one with no modifiers. The
/// error says why there is none — an action nobody defined, or one bound only
/// to a gamepad or a mouse axis, which a simulated press has no way to move.
pub(crate) fn simulated_binding(map: &floptle_input::InputMap, name: &str) -> Result<floptle_input::Binding, String> {
    use floptle_input::Source;
    let Some(action) = map.actions.iter().find(|a| a.name == name) else {
        return Err(format!("no action called \"{name}\" (the names input.action takes; input.actions() lists them)"));
    };
    let pressable = |s: &Source| matches!(s, Source::Key(_) | Source::Mouse(_));
    let reachable = |b: &&floptle_input::Binding| {
        b.serves(0) && pressable(&b.source) && b.modifiers.iter().all(pressable)
    };
    action
        .bindings
        .iter()
        .filter(reachable)
        .find(|b| b.modifiers.is_empty())
        .or_else(|| action.bindings.iter().find(reachable))
        .cloned()
        .ok_or_else(|| {
            format!(
                "\"{name}\" has no keyboard or mouse binding to press: simulate presses keys and mouse \
                 buttons, not a gamepad or a mouse axis"
            )
        })
}

#[cfg(test)]
mod simulated_binding_tests {
    use super::simulated_binding;
    use floptle_input::{Action, Binding, InputMap, Key, MouseButton, PadButton, PadControl, PadId, Source};

    fn map(bindings: Vec<Binding>) -> InputMap {
        InputMap { actions: vec![Action { name: "Fire".into(), bindings }], ..Default::default() }
    }

    /// **An action presses what a keyboard and mouse can reach.** A pad
    /// binding listed first is passed over for the mouse button after it; a
    /// plain binding wins over a chord; another player's key is not player
    /// 1's; and an action with nothing pressable, or no action at all, says so.
    #[test]
    fn an_action_resolves_to_its_first_reachable_key_or_button() {
        let pad = Binding::new(Source::Pad { id: PadId::Any, ctrl: PadControl::Button(PadButton::South) });
        let mouse = Binding::new(Source::Mouse(MouseButton::Left));
        let chord = Binding::with_modifiers(Source::Key(Key::KeyF), vec![Source::Key(Key::ShiftRight)]);
        let p2 = Binding { player: Some(1), ..Binding::new(Source::Key(Key::KeyJ)) };

        let got = simulated_binding(&map(vec![pad.clone(), mouse.clone()]), "Fire").unwrap();
        assert_eq!(got.source, Source::Mouse(MouseButton::Left), "past the pad, to the mouse");
        let got = simulated_binding(&map(vec![chord.clone(), mouse]), "Fire").unwrap();
        assert_eq!(got.source, Source::Mouse(MouseButton::Left), "a plain binding before a chord");
        let got = simulated_binding(&map(vec![p2.clone(), chord]), "Fire").unwrap();
        assert_eq!(got.source, Source::Key(Key::KeyF), "player 2's key is not player 1's");
        assert_eq!(got.modifiers, vec![Source::Key(Key::ShiftRight)], "a chord keeps its exact modifier");

        let err = simulated_binding(&map(vec![pad, p2]), "Fire").unwrap_err();
        assert!(err.contains("no keyboard or mouse binding"), "{err}");
        let err = simulated_binding(&map(vec![]), "Jump").unwrap_err();
        assert!(err.contains("no action called \"Jump\""), "{err}");
    }
}

/// What [`install_input`] hands back to the host.
struct InputCells {
    input: Rc<RefCell<InputSnapshot>>,
    input_sys: crate::input_api::SharedInput,
    input_domain: crate::input_api::SharedDomain,
    mouse_lock: Rc<RefCell<Option<bool>>>,
    text_input: Rc<std::cell::Cell<bool>>,
    reserved_keys: crate::ReservedKeys,
    input_sim: Rc<RefCell<Vec<crate::SimulatedInput>>>,
}

/// The `input` global and the action layer behind it.
fn install_input(lua: &Lua, logs: &Rc<RefCell<Vec<ScriptLog>>>) -> InputCells {
    // The `input` global: a table of functions reading this frame's input
    // snapshot (so games can poll the keyboard/mouse).
    let input: Rc<RefCell<InputSnapshot>> = Rc::new(RefCell::new(InputSnapshot::default()));
    // The action layer, shared with the driver: it resolves devices into
    // this, scripts read named actions out of it.
    let input_sys: crate::input_api::SharedInput =
        Rc::new(RefCell::new(floptle_input::InputSystem::default()));
    let input_domain: crate::input_api::SharedDomain =
        Rc::new(std::cell::Cell::new(floptle_input::Domain::Frame));
    // Mouse-lock request channel (drained by the editor each frame). See the field docs.
    let mouse_lock: Rc<RefCell<Option<bool>>> = Rc::new(RefCell::new(None));
    // Whether the game is taking text without a focused field (see
    // `input.startTextInput`): read by the driver each frame.
    let text_input: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
    // Keys the host keeps for itself, and which of them a script has already
    // been told about. The driver fills the list — the editor
    // reserves Play/Pause/Step; a headless test reserves nothing — and the
    // first poll of a reserved key writes one Console line naming it and what
    // takes it. A key that is never going to arrive must not be
    // indistinguishable from a key the player did not press: that is exactly
    // how a game shipped a bag on Tab and heard about it from a player.
    let reserved_keys: crate::ReservedKeys = Rc::new(RefCell::new(Vec::new()));
    let input_sim: Rc<RefCell<Vec<crate::SimulatedInput>>> = Rc::default();
    let reserved_warned: Rc<RefCell<std::collections::HashSet<String>>> =
        Rc::new(RefCell::new(std::collections::HashSet::new()));
    if let Ok(t) = lua.create_table() {
        // One check behind all three raw pollers, so they cannot disagree
        // about which keys are reachable.
        let warn_reserved = {
            let list = reserved_keys.clone();
            let warned = reserved_warned.clone();
            let sink = logs.clone();
            let actions = input_sys.clone();
            move |lua: &Lua, name: &str| {
                // An action's name handed to a raw key poller reads false
                // forever: no key is called "jump". Say so once, and name
                // the pollers that read actions.
                if floptle_input::Key::from_script_name(name).is_none() {
                    let action = actions
                        .borrow()
                        .map()
                        .actions
                        .iter()
                        .find(|a| a.name.eq_ignore_ascii_case(name))
                        .map(|a| a.name.clone());
                    if let Some(action) = action {
                        if warned.borrow_mut().insert(name.to_string()) {
                            sink.borrow_mut().push(ScriptLog {
                                level: LogLevel::Warn,
                                msg: format!(
                                    "input: \"{action}\" is an action, not a key, so the \
                                     raw key pollers never see it held — read it with \
                                     input.action(\"{action}\"), input.justPressed or \
                                     input.justReleased."
                                ),
                                source: caller(lua),
                            });
                        }
                        return;
                    }
                }
                let Some(why) = list
                    .borrow()
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, why)| why.clone())
                else {
                    return;
                };
                if !warned.borrow_mut().insert(name.to_string()) {
                    return;
                }
                sink.borrow_mut().push(ScriptLog {
                    level: LogLevel::Warn,
                    msg: format!(
                        "input: \"{name}\" is reserved by the editor for {why}, so this \
                         script will never see it pressed — bind something else. (Every \
                         other key reaches a focused Game view, Tab included.)"
                    ),
                    source: caller(lua),
                });
            }
        };
        let held = input.clone();
        let wr = warn_reserved.clone();
        let _ = t.set(
            "key",
            lua.create_function(move |lua, name: String| {
                let name = name.to_lowercase();
                wr(lua, &name);
                Ok(held.borrow().keys_down.contains(&name))
            })
            .ok(),
        );
        let pressed = input.clone();
        let wr = warn_reserved.clone();
        let _ = t.set(
            "pressed",
            lua.create_function(move |lua, name: String| {
                let name = name.to_lowercase();
                wr(lua, &name);
                Ok(pressed.borrow().keys_pressed.contains(&name))
            })
            .ok(),
        );
        let released = input.clone();
        let wr = warn_reserved;
        let _ = t.set(
            "released",
            lua.create_function(move |lua, name: String| {
                let name = name.to_lowercase();
                wr(lua, &name);
                Ok(released.borrow().keys_released.contains(&name))
            })
            .ok(),
        );
        let ty = input.clone();
        let _ = t.set(
            "typed",
            lua.create_function(move |_, ()| Ok(ty.borrow().typed.clone())).ok(),
        );
        let m = input.clone();
        let _ = t.set(
            "mouse",
            lua.create_function(move |_, ()| {
                let p = m.borrow().mouse;
                Ok((p.0, p.1))
            })
            .ok(),
        );
        let md = input.clone();
        let _ = t.set(
            "mouse_delta",
            lua.create_function(move |_, ()| {
                let d = md.borrow().mouse_delta;
                Ok((d.0, d.1))
            })
            .ok(),
        );
        let sc = input.clone();
        let _ = t.set(
            "scroll",
            lua.create_function(move |_, ()| Ok(sc.borrow().scroll)).ok(),
        );
        // The active camera's view angles, captured with the input snapshot.
        // the way to do camera-relative movement in multiplayer: the aim
        // rides the input command, so the server + prediction replay see
        // exactly the angle the player did (a camera node can't replicate
        // that). nil when the scene has no active camera.
        let ay = input.clone();
        let _ = t.set(
            "aimYaw",
            lua.create_function(move |_, ()| Ok(ay.borrow().aim.map(|a| a[0]))).ok(),
        );
        let ap = input.clone();
        let _ = t.set(
            "aimPitch",
            lua.create_function(move |_, ()| Ok(ap.borrow().aim.map(|a| a[1]))).ok(),
        );
        let bd = input.clone();
        let _ = t.set(
            "button",
            lua.create_function(move |_, i: usize| {
                Ok(bd.borrow().buttons_down.get(i).copied().unwrap_or(false))
            })
            .ok(),
        );
        let bp = input.clone();
        let _ = t.set(
            "clicked",
            lua.create_function(move |_, i: usize| {
                Ok(bp.borrow().buttons_pressed.get(i).copied().unwrap_or(false))
            })
            .ok(),
        );
        // Fingers on the screen: every active touch, with its edge flags, so a
        // game can draw its own sticks and buttons. One table per finger.
        let tc = input.clone();
        let _ = t.set(
            "touches",
            lua.create_function(move |lua, ()| {
                let d = tc.borrow();
                let out = lua.create_table()?;
                for (i, p) in d.touches.iter().enumerate() {
                    let f = lua.create_table()?;
                    f.set("id", p.id)?;
                    f.set("x", p.x)?;
                    f.set("y", p.y)?;
                    f.set("dx", p.dx)?;
                    f.set("dy", p.dy)?;
                    f.set("phase", p.phase)?;
                    f.set("pressure", p.pressure)?;
                    f.set("began", p.began)?;
                    f.set("ui", p.ui)?;
                    out.set(i + 1, f)?;
                }
                Ok(out)
            })
            .ok(),
        );
        let tb = input.clone();
        let _ = t.set(
            "touchBegan",
            lua.create_function(move |_, id: u64| Ok(tb.borrow().touches.iter().any(|p| p.id == id && p.began))).ok(),
        );
        let te = input.clone();
        let _ = t.set(
            "touchEnded",
            lua.create_function(move |_, id: u64| {
                Ok(te.borrow().touches.iter().any(|p| p.id == id && matches!(p.phase, "ended" | "cancelled")))
            })
            .ok(),
        );
        // A convenience -1..1 axis from a negative/positive key pair.
        let ax = input.clone();
        let _ = t.set(
            "axis",
            lua.create_function(move |_, (neg, pos): (String, String)| {
                let d = ax.borrow();
                let mut v = 0.0f32;
                if d.keys_down.contains(&neg.to_lowercase()) {
                    v -= 1.0;
                }
                if d.keys_down.contains(&pos.to_lowercase()) {
                    v += 1.0;
                }
                Ok(v)
            })
            .ok(),
        );
        // Mouse capture: lock the cursor to the window and hide it (for FPS / free-look
        // mouselook without holding a button), or release it back to the desktop.
        let ml_lock = mouse_lock.clone();
        let _ = t.set(
            "lockMouse",
            lua.create_function(move |_, ()| {
                *ml_lock.borrow_mut() = Some(true);
                Ok(())
            })
            .ok(),
        );
        let ml_unlock = mouse_lock.clone();
        let _ = t.set(
            "unlockMouse",
            lua.create_function(move |_, ()| {
                *ml_unlock.borrow_mut() = Some(false);
                Ok(())
            })
            .ok(),
        );
        // Explicit form: `input.setMouseLocked(true/false)`.
        let ml_set = mouse_lock.clone();
        let _ = t.set(
            "setMouseLocked",
            lua.create_function(move |_, locked: bool| {
                *ml_set.borrow_mut() = Some(locked);
                Ok(())
            })
            .ok(),
        );
        // Text entry without a field: a game that reads `input.typed()` itself
        // (a console, a chat line, a search box it draws) says when it is
        // listening, so a device with no keyboard of its own (a phone in a
        // browser) can bring its on-screen one up. A focused UI field asks
        // for it by itself; this is for everything else.
        let ti = text_input.clone();
        let _ = t.set(
            "startTextInput",
            lua.create_function(move |_, ()| {
                ti.set(true);
                Ok(())
            })
            .ok(),
        );
        let ti = text_input.clone();
        let _ = t.set(
            "stopTextInput",
            lua.create_function(move |_, ()| {
                ti.set(false);
                Ok(())
            })
            .ok(),
        );
        let ti = text_input.clone();
        let _ = t.set("isTextInput", lua.create_function(move |_, ()| Ok(ti.get())).ok());
        // The action layer sits on the same table, so a project can migrate
        // one call at a time: `input.key("w")` and `input.action("Jump")`
        // coexist for as long as a game wants them to.
        crate::input_api::install(lua, &t, &input_sys, &input_domain);
        // input.simulate{ key = "w", down = true } / { button = 0, down = … } /
        // { action = "Fire", down = … } / { mouse = {x, y} } / { scroll = n } /
        // { text = "…" } / { touch = id, at = {x, y}, down = … } — a testing aid: queues the input for the driver,
        // which feeds it through the same path a real keyboard and mouse
        // take, from the next frame on. Every script sees it, through
        // `input.key`, `input.pressed`, `input.action`, `input.mouse`,
        // `input.typed` and the rest alike, and so does the game's UI: a click
        // at a button's centre clicks it, and text lands in a focused field.
        // Buttons are numbered as `input.button` numbers them. In one call the
        // pointer moves first, then the wheel, the text, the key, the button
        // and the action, so `{ mouse = {x, y}, button = 0 }` presses where it
        // points.
        //
        // `action` presses whatever key or mouse button the project bound the
        // action to (with its modifiers), so a bot can press `Fire` without
        // knowing it is the left mouse button, and keeps pressing it after the
        // player rebinds it.
        let q = input_sim.clone();
        let sys = input_sys.clone();
        let _ = t.set(
            "simulate",
            lua.create_function(move |_, opts: mlua::Table| {
                const CALL: &str = "input.simulate";
                crate::opts::check_keys(&opts, SIMULATE_KEYS, CALL)?;
                let down: bool = opts.get::<Option<bool>>("down")?.unwrap_or(true);
                let mut evs = Vec::new();
                match opts.get::<Value>("mouse")? {
                    Value::Nil => {}
                    v => {
                        // `{x, y}`, or anything with `x` and `y` (a vec2, a vec3).
                        let listed = match &v {
                            Value::Table(t) => t.get::<Option<f64>>(1)?.zip(t.get::<Option<f64>>(2)?),
                            _ => None,
                        };
                        let p = listed.or_else(|| crate::math_api::vec3_of(&v).map(|p| (p.x, p.y))).map(|(x, y)| [x as f32, y as f32]).ok_or_else(|| {
                            mlua::Error::runtime(format!("{CALL}: `mouse` is a point, {{x, y}} or vec2(x, y), in the pixels input.mouse() reports"))
                        })?;
                        evs.push(crate::SimulatedInput::Mouse(p[0], p[1]));
                    }
                }
                if let Some(n) = crate::opts::opt_num(&opts, CALL, "scroll", -1000.0, 1000.0)? {
                    evs.push(crate::SimulatedInput::Scroll(n as f32));
                }
                if let Some(text) = opts.get::<Option<String>>("text")? {
                    evs.push(crate::SimulatedInput::Text(text));
                }
                if let Some(k) = opts.get::<Option<String>>("key")? {
                    let k = k.to_lowercase();
                    if floptle_input::Key::from_script_name(&k).is_none() {
                        return Err(mlua::Error::runtime(format!(
                            "{CALL}: no key called \"{k}\" (the names input.key takes)"
                        )));
                    }
                    evs.push(crate::SimulatedInput::Key(k, down));
                }
                match opts.get::<Option<i64>>("button")? {
                    None => {}
                    Some(b @ 0..=4) => evs.push(crate::SimulatedInput::Button(b as usize, down)),
                    Some(b) => {
                        return Err(mlua::Error::runtime(format!(
                            "{CALL}: button {b} — buttons are numbered as input.button numbers them: 0 left, 1 right, 2 middle, 3 and 4 the side buttons"
                        )));
                    }
                }
                if let Some(name) = opts.get::<Option<String>>("action")? {
                    let binding = simulated_binding(sys.borrow().map(), &name).map_err(|why| {
                        mlua::Error::runtime(format!("{CALL}: {why}"))
                    })?;
                    // Modifiers go down before the key and come up after it,
                    // the order a hand on a keyboard has to use.
                    let source = crate::SimulatedInput::Source(binding.source, down);
                    let mods = binding.modifiers.iter().map(|m| crate::SimulatedInput::Source(*m, down));
                    if down {
                        evs.extend(mods);
                        evs.push(source);
                    } else {
                        evs.push(source);
                        evs.extend(mods);
                    }
                }
                // A finger: `{ touch = id, at = {x, y} }` puts it down there,
                // or moves it there if it is already down; `down = false`
                // lifts it (where it is, or at `at`). It goes through the
                // window's own touch path, so `input.touches()` lists it and
                // a finger landing on a game-UI button works the button.
                match opts.get::<Value>("touch")? {
                    Value::Nil => {
                        if !matches!(opts.get::<Value>("at")?, Value::Nil) {
                            return Err(mlua::Error::runtime(format!("{CALL}: `at` is where a `touch` goes — name the finger with touch = id")));
                        }
                    }
                    v => {
                        let id = match v {
                            Value::Integer(i) if i >= 0 => i as u64,
                            Value::Number(n) if n >= 0.0 && n.fract() == 0.0 => n as u64,
                            _ => {
                                return Err(mlua::Error::runtime(format!(
                                    "{CALL}: `touch` is a finger's id, a whole number from 0 (the id input.touches() reports for it)"
                                )));
                            }
                        };
                        let at = match opts.get::<Value>("at")? {
                            Value::Nil => None,
                            v => {
                                let listed = match &v {
                                    Value::Table(t) => t.get::<Option<f64>>(1)?.zip(t.get::<Option<f64>>(2)?),
                                    _ => None,
                                };
                                Some(listed.or_else(|| crate::math_api::vec3_of(&v).map(|p| (p.x, p.y))).map(|(x, y)| (x as f32, y as f32)).ok_or_else(|| {
                                    mlua::Error::runtime(format!("{CALL}: `at` is a point, {{x, y}} or vec2(x, y), in the pixels input.mouse() reports"))
                                })?)
                            }
                        };
                        if down && at.is_none() {
                            return Err(mlua::Error::runtime(format!(
                                "{CALL}: a finger going down or moving needs `at = {{x, y}}`, where on the screen"
                            )));
                        }
                        evs.push(crate::SimulatedInput::Touch(id, at, down));
                    }
                }
                if evs.is_empty() {
                    return Err(mlua::Error::runtime(format!(
                        "{CALL}{{ key = \"w\" }}, {{ button = 0 }}, {{ action = \"Fire\" }}, {{ mouse = {{x, y}} }}, {{ scroll = n }}, {{ text = \"...\" }} or {{ touch = 1, at = {{x, y}} }}: say what to simulate"
                    )));
                }
                q.borrow_mut().extend(evs);
                Ok(())
            })
            .ok(),
        );
        let _ = lua.globals().set("input", t);
    }
    InputCells {
        input,
        input_sys,
        input_domain,
        mouse_lock,
        text_input,
        reserved_keys,
        input_sim,
    }
}

/// What [`install_world_queries`] hands back to the host.
struct WorldQueryCells {
    net: crate::net_api::SharedNet,
    colliders: Rc<RefCell<Vec<floptle_physics::AnchoredCollider>>>,
    hulls: Rc<RefCell<Vec<floptle_physics::BodyHull>>>,
    sim_origin: Rc<RefCell<glam::DVec3>>,
    layer_table: Rc<RefCell<floptle_core::Layers>>,
}

/// `raycast`, the shape queries and the layer table they filter by; the `net` bridge state the raycast closure shares.
/// The ray a script cast, what it passes through, and which layers it sees:
/// the parse `raycast` and `raycastMany` share.
fn ray_filter(
    opts: Option<&Value>,
    current: &Option<(u32, String)>,
    layers: &floptle_core::Layers,
    scene: &SceneMirror,
    call: &str,
) -> mlua::Result<(Vec<u32>, u32)> {
    // Bodies the ray passes through: the caster's own, plus an optional
    // explicit ignore (a node handle or entity id) — e.g. an orbit camera
    // skipping the character it follows. The argument is either that ignore
    // directly, or an options table: `{ ignore = node, layers = "Ground" |
    // {"Ground", "Props"} }` — `layers` filters both static geometry and body
    // hulls by the project's named layers (a misspelled name is an error, not
    // a silent everything-misses).
    let mut exclude: Vec<u32> = Vec::with_capacity(2);
    let mut mask = !0u32;
    if let Some((eid, _)) = current.as_ref() {
        exclude.push(*eid);
    }
    match opts {
        Some(Value::Table(t)) => {
            if let Ok(eid) = t.raw_get::<u32>("__id") {
                exclude.push(eid);
            } else {
                // No __id → an options table. Checked against the same list
                // `shape_api`'s queries use, because this is a second copy of
                // that parsing and the two lists drifting is how `layers` ends
                // up honoured by one and ignored by the other.
                crate::opts::check_keys(t, crate::shape_api::QUERY_KEYS, call)?;
                let named = exclude.len();
                crate::shape_api::ignore_into(call, t.get::<Value>("ignore")?, &mut exclude)?;
                crate::shape_api::ignore_children(t, scene, named, &mut exclude)?;
                let names: Vec<String> = match t.get::<Value>("layers") {
                    Ok(Value::String(s)) => vec![s.to_string_lossy().to_string()],
                    Ok(Value::Table(list)) => list.sequence_values::<String>().flatten().collect(),
                    _ => Vec::new(),
                };
                if !names.is_empty() {
                    mask = 0;
                    for n in &names {
                        match layers.index_of(n) {
                            Some(i) => mask |= 1u32 << i,
                            None => {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "{call}: no layer named '{n}' (project layers: {})",
                                    layers.names.join(", ")
                                )))
                            }
                        }
                    }
                }
            }
        }
        Some(Value::Integer(id)) => exclude.push(*id as u32),
        Some(Value::Number(id)) => exclude.push(*id as u32),
        _ => {}
    }
    Ok((exclude, mask))
}

/// One ray, sim frame in and out: static geometry and body hulls, nearest
/// surface wins.
fn cast_ray(
    cols: &[floptle_physics::AnchoredCollider],
    hulls: &[floptle_physics::BodyHull],
    o: glam::Vec3,
    dir: glam::Vec3,
    max: f32,
    exclude: &[u32],
    mask: u32,
) -> Option<floptle_physics::RayHit> {
    let solid = floptle_physics::raycast_colliders_excluding(cols, o, dir, max, mask, exclude);
    let body = floptle_physics::raycast_hulls(hulls, o, dir, max, exclude, mask);
    match (solid, body) {
        (Some(s), Some((_, b))) if b.distance < s.distance => Some(b),
        (Some(s), _) => Some(s),
        (None, Some((_, b))) => Some(b),
        (None, None) => None,
    }
}

/// `raycastMany`'s point lists: an array of vec3s (or anything `vec3_of`
/// reads), or a flat `{x1,y1,z1, x2,...}` array.
pub(crate) fn ray_points(t: &Table, what: &str, who: &str) -> mlua::Result<Vec<glam::DVec3>> {
    let n = t.raw_len();
    if matches!(t.raw_get::<Value>(1)?, Value::Number(_) | Value::Integer(_)) {
        if !n.is_multiple_of(3) {
            return Err(mlua::Error::runtime(format!(
                "{who}: a flat `{what}` list is x,y,z triples, but this one has {n} numbers"
            )));
        }
        return (0..n / 3)
            .map(|i| {
                let c = |k: usize| t.raw_get::<f64>(i * 3 + k + 1);
                Ok(glam::DVec3::new(c(0)?, c(1)?, c(2)?))
            })
            .collect();
    }
    (1..=n)
        .map(|i| {
            crate::math_api::vec3_of(&t.raw_get::<Value>(i)?).ok_or_else(|| {
                mlua::Error::runtime(format!("{who}: `{what}[{i}]` is not a vec3 or {{x,y,z}}"))
            })
        })
        .collect()
}

fn install_world_queries(
    lua: &Lua,
    logs: &Rc<RefCell<Vec<ScriptLog>>>,
    profile: &crate::SharedProfile,
    scene: &Rc<RefCell<SceneMirror>>,
) -> WorldQueryCells {
    // The `net.*` bridge state — created early so the raycast closure can
    // read the current-instance marker (self-hit exclusion) and `net.rewind`
    // can re-pose the hulls (the API itself installs further down).
    let net = crate::net_api::SharedNet::new(logs.clone());

    // `raycast(ox,oy,oz, dx,dy,dz, max)` against the world's colliders (terrain +
    // mesh + static primitives) and every dynamic body's hull (players, crates):
    // returns a hit table {x,y,z, nx,ny,nz, distance, node} or nil — `node` is the
    // hit body's node handle (nil for static geometry), so combat code can do
    // `hit.node:getscript("combat")`. The caster's own body is excluded (a ray from
    // your center must not hit you). Use it for ground checks, line-of-sight,
    // shooting. Scripts speak world coordinates; the sim runs origin-relative
    //, so convert in f64 on the way in and out.
    let colliders: Rc<RefCell<Vec<floptle_physics::AnchoredCollider>>> =
        Rc::new(RefCell::new(Vec::new()));
    let hulls: Rc<RefCell<Vec<floptle_physics::BodyHull>>> =
        Rc::new(RefCell::new(Vec::new()));
    let sim_origin: Rc<RefCell<glam::DVec3>> = Rc::new(RefCell::new(glam::DVec3::ZERO));
    // The project's layer table (names → bits + collision matrix), lent by
    // the driver at Play start — shared with the raycast closure (named
    // layer filters) and the node handles (`node.layer` validation).
    let layer_table: Rc<RefCell<floptle_core::Layers>> =
        Rc::new(RefCell::new(floptle_core::Layers::default()));
    {
        let cols = colliders.clone();
        let hus = hulls.clone();
        let so = sim_origin.clone();
        let cur = net.current.clone();
        let lt = layer_table.clone();
        let sc = scene.clone();
        let prof = profile.clone();
        if let Ok(f) = lua.create_function(move |lua, args: mlua::MultiValue| {
            // Two spellings, one ray: the vector form
            // `raycast(origin, dir, max [, ignore])` — origin may be a node
            // handle — and the original six-number form. The docs have
            // taught the vector one since 0.17; it only became true here.
            let a: Vec<Value> = args.into_iter().collect();
            let num = |v: Option<&Value>| -> Option<f64> {
                match v {
                    Some(Value::Number(n)) => Some(*n),
                    Some(Value::Integer(i)) => Some(*i as f64),
                    _ => None,
                }
            };
            // Which spelling this is, asked as "is the first argument a
            // vector" rather than "is it one of these two Value variants".
            // The variant test was right until a vec3 could also be the
            // VM's own `vector` — a native one matched
            // neither arm, fell through to the six-number form and failed
            // there, which is how `raycast(node.pos, vec3(0,-1,0), n)`
            // stopped working the moment a project chose `fast`. Asking
            // the shared reader means the next backing needs no edit here.
            let (ox, oy, oz, dx, dy, dz, max, ignore) = if a.len() >= 3
                && crate::math_api::vec3_of(&a[0]).is_some()
            {
                let (Some(o), Some(d)) = (
                    crate::math_api::vec3_of(&a[0]),
                    crate::math_api::vec3_of(&a[1]),
                ) else {
                    return Err(mlua::Error::RuntimeError(
                        "raycast(origin, dir, max [, ignore]) — origin and dir are vec3s \
                         (or a node, or anything with x/y/z)"
                            .into(),
                    ));
                };
                let Some(max) = num(a.get(2)) else {
                    return Err(mlua::Error::RuntimeError(
                        "raycast(origin, dir, max) — max is a distance in metres".into(),
                    ));
                };
                (o.x, o.y, o.z, d.x, d.y, d.z, max, a.get(3).cloned())
            } else {
                let n: Vec<f64> = a.iter().take(7).map(|v| num(Some(v)).unwrap_or(f64::NAN)).collect();
                if n.len() < 7 || n.iter().any(|v| v.is_nan()) {
                    return Err(mlua::Error::RuntimeError(
                        "raycast(origin, dir, max [, ignore]) or \
                         raycast(ox,oy,oz, dx,dy,dz, max [, ignore])"
                            .into(),
                    ));
                }
                (n[0], n[1], n[2], n[3], n[4], n[5], n[6], a.get(7).cloned())
            };
            let origin = *so.borrow();
            let o = (glam::DVec3::new(ox, oy, oz) - origin).as_vec3();
            let dir = glam::Vec3::new(dx as f32, dy as f32, dz as f32);
            let (exclude, mask) = ray_filter(ignore.as_ref(), &cur.borrow(), &lt.borrow(), &sc.borrow(), "raycast")?;
            let timer = prof.borrow().enabled().then(floptle_core::profile::Span::new);
            let hit = cast_ray(&cols.borrow(), &hus.borrow(), o, dir, max as f32, &exclude, mask);
            if let Some(t) = timer {
                let ms = t.ms();
                let mut p = prof.borrow_mut();
                p.record_rays(1, ms);
                if let Some((_, kind)) = cur.borrow().as_ref() {
                    p.record_call(kind, "raycast", 1, ms);
                }
            }
            // `hit.node` is answered for both static geometry and body hulls,
            // so a ray down at the floor of a level names the map mesh the way
            // `spherecast` does.
            let Some(h) = hit else { return Ok(Value::Nil) };
            // Built by the same function every shape query uses, so the two
            // cannot drift apart again.
            Ok(Value::Table(crate::shape_api::hit_table(
                lua, h.point, h.normal, h.distance, h.eid, origin,
            )?))
        }) {
            let _ = lua.globals().set("raycast", f);
        }
    }
    // `raycastMany(origins, dirs, maxes [, opts])` — many rays in one call, for
    // probes known up front (a decal's corners, a ragdoll's contacts). Same
    // query and options as `raycast`; the answer is one entry per ray, a hit
    // table or `false`.
    {
        let cols = colliders.clone();
        let hus = hulls.clone();
        let so = sim_origin.clone();
        let cur = net.current.clone();
        let lt = layer_table.clone();
        let sc = scene.clone();
        let prof = profile.clone();
        type Args = (Table, Table, Value, Option<Value>);
        if let Ok(f) = lua.create_function(move |lua, (origins, dirs, maxes, opts): Args| {
            let os = ray_points(&origins, "origins", "raycastMany")?;
            let ds = ray_points(&dirs, "dirs", "raycastMany")?;
            if os.len() != ds.len() {
                return Err(mlua::Error::runtime(format!(
                    "raycastMany: {} origins and {} dirs — one of each per ray",
                    os.len(),
                    ds.len()
                )));
            }
            let max_of = |i: usize| -> mlua::Result<f64> {
                match &maxes {
                    Value::Number(n) => Ok(*n),
                    Value::Integer(n) => Ok(*n as f64),
                    Value::Table(t) => t.raw_get::<f64>(i + 1).map_err(|_| {
                        mlua::Error::runtime(format!("raycastMany: `maxes[{}]` is not a distance", i + 1))
                    }),
                    _ => Err(mlua::Error::runtime("raycastMany: `maxes` is a distance, or a list of one per ray")),
                }
            };
            let (exclude, mask) = ray_filter(opts.as_ref(), &cur.borrow(), &lt.borrow(), &sc.borrow(), "raycastMany")?;
            let origin = *so.borrow();
            let out = lua.create_table_with_capacity(os.len(), 0)?;
            let timer = prof.borrow().enabled().then(floptle_core::profile::Span::new);
            let (cols, hus) = (cols.borrow(), hus.borrow());
            for (i, (o, d)) in os.iter().zip(&ds).enumerate() {
                let hit = cast_ray(&cols, &hus, (*o - origin).as_vec3(), d.as_vec3(), max_of(i)? as f32, &exclude, mask);
                let v = match hit {
                    Some(h) => Value::Table(crate::shape_api::hit_table(lua, h.point, h.normal, h.distance, h.eid, origin)?),
                    None => Value::Boolean(false),
                };
                out.raw_set(i + 1, v)?;
            }
            if let Some(t) = timer {
                let ms = t.ms();
                let mut p = prof.borrow_mut();
                p.record_rays(os.len() as u64, ms);
                if let Some((_, kind)) = cur.borrow().as_ref() {
                    p.record_call(kind, "raycastMany", os.len() as u64, ms);
                }
            }
            Ok(out)
        }) {
            let _ = lua.globals().set("raycastMany", f);
        }
    }

    // Shape queries — the volume half of the same question `raycast` asks,
    // sharing its collider/hull loans (so they are rewound inside
    // `net.rewind` for free) and its options table (roadmap B2).
    crate::shape_api::install_shape_api(
        lua,
        crate::shape_api::QueryShared {
            colliders: colliders.clone(),
            hulls: hulls.clone(),
            sim_origin: sim_origin.clone(),
            current: net.current.clone(),
            layers: layer_table.clone(),
            profile: profile.clone(),
            scene: scene.clone(),
        },
    );

    WorldQueryCells {
        net,
        colliders,
        hulls,
        sim_origin,
        layer_table,
    }
}

/// `gizmo.*`: immediate-mode debug drawing.
fn install_gizmos(lua: &Lua) -> Rc<RefCell<Vec<GizmoCmd>>> {
    // `gizmo.*` — immediate-mode debug drawing: world-space lines, rays, spheres
    // and points that show for one frame in the Scene view (never the Game view;
    // the viewport's gizmo toggle hides them). Colors are optional 0–1 floats.
    // Per-frame command count is capped so a runaway loop can't flood the renderer.
    let gizmos: Rc<RefCell<Vec<GizmoCmd>>> = Rc::new(RefCell::new(Vec::new()));
    const GIZMO_CAP: usize = 4096;
    if let Ok(t) = lua.create_table() {
        let q = gizmos.clone();
        let _ = t.set(
            "line",
            lua.create_function(move |_, (x1, y1, z1, x2, y2, z2, r, g, b): GizmoLineArgs| {
                let mut q = q.borrow_mut();
                if q.len() < GIZMO_CAP {
                    q.push(GizmoCmd::Line {
                        a: [x1 as f32, y1 as f32, z1 as f32],
                        b: [x2 as f32, y2 as f32, z2 as f32],
                        color: gizmo_color(r, g, b),
                    });
                }
                Ok(())
            })
            .ok(),
        );
        let q = gizmos.clone();
        let _ = t.set(
            "ray",
            lua.create_function(move |_, (ox, oy, oz, dx, dy, dz, len, r, g, b): GizmoRayArgs| {
                let mut q = q.borrow_mut();
                if q.len() < GIZMO_CAP {
                    let d = glam::DVec3::new(dx, dy, dz);
                    // With a length the direction is normalized (matches raycast);
                    // without one the vector is the ray.
                    let end = match len {
                        Some(l) if d.length_squared() > 1e-12 => {
                            glam::DVec3::new(ox, oy, oz) + d.normalize() * l
                        }
                        _ => glam::DVec3::new(ox + dx, oy + dy, oz + dz),
                    };
                    q.push(GizmoCmd::Line {
                        a: [ox as f32, oy as f32, oz as f32],
                        b: [end.x as f32, end.y as f32, end.z as f32],
                        color: gizmo_color(r, g, b),
                    });
                }
                Ok(())
            })
            .ok(),
        );
        let q = gizmos.clone();
        let _ = t.set(
            "sphere",
            lua.create_function(move |_, (x, y, z, radius, r, g, b): GizmoBallArgs| {
                let mut q = q.borrow_mut();
                if q.len() < GIZMO_CAP {
                    q.push(GizmoCmd::Sphere {
                        center: [x as f32, y as f32, z as f32],
                        radius: radius.unwrap_or(0.5).max(0.001) as f32,
                        color: gizmo_color(r, g, b),
                    });
                }
                Ok(())
            })
            .ok(),
        );
        let q = gizmos.clone();
        let _ = t.set(
            "point",
            lua.create_function(move |_, (x, y, z, size, r, g, b): GizmoBallArgs| {
                let mut q = q.borrow_mut();
                if q.len() < GIZMO_CAP {
                    q.push(GizmoCmd::Point {
                        pos: [x as f32, y as f32, z as f32],
                        size: size.unwrap_or(0.25).max(0.001) as f32,
                        color: gizmo_color(r, g, b),
                    });
                }
                Ok(())
            })
            .ok(),
        );
        let _ = lua.globals().set("gizmo", t);
    }

    gizmos
}

/// `assets.*`: files under the project root, read and written from a script.
fn install_assets(
    lua: &Lua,
    logs: &Rc<RefCell<Vec<ScriptLog>>>,
    preloads: Rc<RefCell<crate::preload_api::Preloads>>,
    writes: Rc<RefCell<crate::write_api::Writes>>,
    profile: &crate::SharedProfile,
) -> crate::paths::Paths {
    // `assets.getFile(path)` / `assets.getContents(dir)`: resolve files in the project's
    // `Assets/` folder by a path the dev writes relative to it (e.g. "models/armor.glb").
    // getFile returns the asset's path (or nil if missing); getContents returns an
    // array of every file's path under a directory (recursive), for building tables of
    // assets. The returned strings are exactly what `node.model` / `node.material` accept.
    //
    // **What they answer is project-relative**, spelled the way a scene names the
    // file, so it is what every other `assets.*` call takes. Both once answered the
    // full path on disk: `readText` refuses an absolute path, so a listed file could
    // not be read; a texture or shader warmed by that name was prepared a second time
    // under it; and a headless run, whose root is `.`, answered `./models/…` instead.
    //
    // **Both stay inside the project.** The path is relative to the project
    // root or it is nothing: an absolute path or a `..` answers `nil` / an
    // empty list and one Console line naming the rule. A game runs on a
    // machine that is not the developer's, and "list everything under
    // `../../..`" is not a question about its assets.
    //
    // A path that starts `user://` is the player's own files instead — see
    // `crate::paths` for where that is on each host.
    let paths = crate::paths::Paths::new();
    let project_root = paths.project.clone();
    if let Ok(t) = lua.create_table() {
        let pp = paths.clone();
        let sink = logs.clone();
        let _ = t.set(
            "getFile",
            lua.create_function(move |lua, path: String| {
                let (root, rel, user) = pp.split(&path);
                let Some(full) = floptle_vfs::contain(&root, rel) else {
                    refuse_outside(&sink, "assets.getFile", &path);
                    return Ok(Value::Nil);
                };
                Ok(if floptle_vfs::is_file(&full) {
                    let shown = if user { full.to_string_lossy().to_string() } else { project_relative(&full, &root) };
                    Value::String(lua.create_string(shown.as_bytes())?)
                } else {
                    Value::Nil
                })
            })
            .ok(),
        );
        let pp = paths.clone();
        let sink = logs.clone();
        let _ = t.set(
            "getContents",
            lua.create_function(move |lua, dir: String| {
                let arr = lua.create_table()?;
                let (root, rel, user) = pp.split(&dir);
                let Some(base) = floptle_vfs::contain(&root, rel) else {
                    refuse_outside(&sink, "assets.getContents", &dir);
                    return Ok(arr);
                };
                let (files, stopped) = list_files_under(&base);
                if stopped {
                    sink.borrow_mut().push(ScriptLog {
                        level: LogLevel::Warn,
                        msg: format!(
                            "assets.getContents(\"{dir}\"): stopped at {MAX_LISTED_FILES} \
                             files — narrow the folder"
                        ),
                        source: None,
                    });
                }
                // The player's files come back as `user://` paths and the
                // project's relative to it, so what the list names is what
                // the reads take.
                for (i, f) in files.iter().enumerate() {
                    let shown = match user.then(|| Path::new(f).strip_prefix(&root).ok()).flatten() {
                        Some(r) => format!("{}{}", crate::paths::USER_PREFIX, r.to_string_lossy().replace('\\', "/")),
                        None if user => f.clone(),
                        None => project_relative(Path::new(f), &root),
                    };
                    arr.set(i + 1, lua.create_string(shown.as_bytes())?)?;
                }
                Ok(arr)
            })
            .ok(),
        );
        // `assets.readText` / `writeText` / `readJson` / `writeJson`: a
        // script's own data files. `getFile` answers a path, which is what
        // a model or a material wants, and nothing a script can open — so
        // a rhythm chart, a dialogue tree or a level table had to be
        // written as a Lua table or pushed through `save.*` one 1 KB value
        // at a time. These read and write the file itself, contained to
        // the project the same way `getFile` is, so a chart editor built
        // in the game writes straight into `assets/` and the level it
        // wrote is a file the Asset Browser shows.
        //
        // Every one answers `value, err` rather than raising: a data file
        // is content, and a missing or mangled one is a message in the
        // Console, not a script that stops loading. They go through
        // `floptle_vfs`, so the same script reads from the bundle in a
        // browser and its writes land in the page's overlay.
        let pp = paths.clone();
        let sink = logs.clone();
        let ww = writes.clone();
        let _ = t.set(
            "readText",
            lua.create_function(move |lua, path: String| {
                settle_write(&ww, &pp, &path);
                match read_project_text(&pp, &path, "assets.readText") {
                    Ok(text) => Ok((Value::String(lua.create_string(text.as_bytes())?), Value::Nil)),
                    Err(why) => {
                        refuse_read(&sink, &why);
                        Ok((Value::Nil, Value::String(lua.create_string(why.as_bytes())?)))
                    }
                }
            })
            .ok(),
        );
        let pp = paths.clone();
        let sink = logs.clone();
        let ww = writes.clone();
        let _ = t.set(
            "readJson",
            lua.create_function(move |lua, path: String| {
                settle_write(&ww, &pp, &path);
                let text = match read_project_text(&pp, &path, "assets.readJson") {
                    Ok(text) => text,
                    Err(why) => {
                        refuse_read(&sink, &why);
                        return Ok((Value::Nil, Value::String(lua.create_string(why.as_bytes())?)));
                    }
                };
                match serde_json::from_str::<serde_json::Value>(&text) {
                    Ok(v) => Ok((crate::http_api::json_to_lua(lua, &v)?, Value::Nil)),
                    Err(e) => {
                        let why = format!("assets.readJson(\"{path}\"): not valid JSON — {e}");
                        refuse_read(&sink, &why);
                        Ok((Value::Nil, Value::String(lua.create_string(why.as_bytes())?)))
                    }
                }
            })
            .ok(),
        );
        let pp = paths.clone();
        let sink = logs.clone();
        let ww = writes.clone();
        let prof = profile.clone();
        let _ = t.set(
            "writeText",
            lua.create_function(move |lua, (path, text, a3, a4): (String, mlua::String, Option<Value>, Option<mlua::Function>)| {
                let (opts, cb) = write_opts_and_callback(a3, a4, "assets.writeText")?;
                let off_frame = write_off_frame(opts.as_ref(), &cb, "assets.writeText", &[])?;
                match write_or_hand_over(&pp, &ww, &path, text.as_bytes().to_vec(), off_frame, cb, "assets.writeText", &sink, &prof) {
                    Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                    Err(why) => {
                        refuse_read(&sink, &why);
                        Ok((Value::Boolean(false), Value::String(lua.create_string(why.as_bytes())?)))
                    }
                }
            })
            .ok(),
        );
        let pp = paths.clone();
        let sink = logs.clone();
        let ww = writes.clone();
        let prof = profile.clone();
        let _ = t.set(
            "writeJson",
            lua.create_function(move |lua, (path, value, a3, a4): (String, Value, Option<Value>, Option<mlua::Function>)| {
                let (opts, cb) = write_opts_and_callback(a3, a4, "assets.writeJson")?;
                let off_frame = write_off_frame(opts.as_ref(), &cb, "assets.writeJson", &["pretty"])?;
                // `{ pretty = true }` writes it indented — a chart a person
                // will open in a text editor, or diff in git, wants that.
                let pretty = match &opts {
                    Some(o) => crate::opts::opt_bool(o, "assets.writeJson", "pretty")?.unwrap_or(false),
                    None => false,
                };
                // A table that cannot be JSON (nests forever, a mis-tagged
                // list) is a bug in the script and raises, exactly as
                // `json.encode` would.
                let j = crate::http_api::lua_to_json(&value)?;
                let text = if pretty { serde_json::to_string_pretty(&j) } else { serde_json::to_string(&j) }
                    .map_err(|e| mlua::Error::RuntimeError(format!("assets.writeJson: {e}")))?;
                match write_or_hand_over(&pp, &ww, &path, text.into_bytes(), off_frame, cb, "assets.writeJson", &sink, &prof) {
                    Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                    Err(why) => {
                        refuse_read(&sink, &why);
                        Ok((Value::Boolean(false), Value::String(lua.create_string(why.as_bytes())?)))
                    }
                }
            })
            .ok(),
        );
        // `readBytes` / `writeBytes`: the same files as bytes. A PNG, a
        // compressed level or a replay goes through a Lua string untouched;
        // `readText` would refuse it as not UTF-8.
        let pp = paths.clone();
        let sink = logs.clone();
        let ww = writes.clone();
        let _ = t.set(
            "readBytes",
            lua.create_function(move |lua, path: String| {
                settle_write(&ww, &pp, &path);
                match read_project_bytes(&pp, &path, "assets.readBytes") {
                    Ok(bytes) => Ok((Value::String(lua.create_string(&bytes)?), Value::Nil)),
                    Err(why) => {
                        refuse_read(&sink, &why);
                        Ok((Value::Nil, Value::String(lua.create_string(why.as_bytes())?)))
                    }
                }
            })
            .ok(),
        );
        let pp = paths.clone();
        let sink = logs.clone();
        let ww = writes.clone();
        let prof = profile.clone();
        let _ = t.set(
            "writeBytes",
            lua.create_function(move |lua, (path, bytes, a3, a4): (String, mlua::String, Option<Value>, Option<mlua::Function>)| {
                let (opts, cb) = write_opts_and_callback(a3, a4, "assets.writeBytes")?;
                let off_frame = write_off_frame(opts.as_ref(), &cb, "assets.writeBytes", &[])?;
                match write_or_hand_over(&pp, &ww, &path, bytes.as_bytes().to_vec(), off_frame, cb, "assets.writeBytes", &sink, &prof) {
                    Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                    Err(why) => {
                        refuse_read(&sink, &why);
                        Ok((Value::Boolean(false), Value::String(lua.create_string(why.as_bytes())?)))
                    }
                }
            })
            .ok(),
        );
        // `remove`: a player deleting their own level or replay. Only
        // `user://` — the game's own files are not the script's to delete.
        let pp = paths.clone();
        let sink = logs.clone();
        let _ = t.set(
            "remove",
            lua.create_function(move |lua, path: String| match remove_user_file(&pp, &path) {
                Ok(()) => Ok((Value::Boolean(true), Value::Nil)),
                Err(why) => {
                    refuse_read(&sink, &why);
                    Ok((Value::Boolean(false), Value::String(lua.create_string(why.as_bytes())?)))
                }
            })
            .ok(),
        );
        let _ = crate::preload_api::install(lua, &t, preloads);
        let _ = lua.globals().set("assets", t);
    }

    let _ = project_root;
    paths
}

/// What [`install_scene`] hands back to the host.
struct SceneCells {
    scene_request: crate::SceneQueue,
    scene_loaded: Rc<RefCell<Vec<(u32, mlua::RegistryKey)>>>,
    scene_name: Rc<RefCell<String>>,
}

/// `scene.*`: loading, additive loading and the scene a script is in.
fn install_scene(lua: &Lua, net: &crate::net_api::SharedNet, project_root: &Rc<RefCell<PathBuf>>) -> SceneCells {
    // `scene.*` — scene management: `scene.load(name)` queues a transition
    // the engine performs between frames (in multiplayer only the server
    // may switch — clients follow automatically); `scene.current()` is the
    // running scene's name; `scene.list()` enumerates the project's scenes.
    let scene_request: crate::SceneQueue = Rc::new(RefCell::new(Vec::new()));
    let scene_loaded: Rc<RefCell<Vec<(u32, mlua::RegistryKey)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let scene_name: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    if let Ok(t) = lua.create_table() {
        let q = scene_request.clone();
        let _ = t.set(
            "load",
            lua.create_function(move |_, (name, opts): (String, Option<Table>)| {
                // `{ additive = true }` layers the scene on top of the
                // running one instead of replacing it.
                //
                // Anything else in the table is refused. Ignoring it would let
                // the option set grow without breaking a script that passed
                // one, and it is wrong in the one direction that matters: a typo'd
                // `addative = true` reads as `additive = false`, which
                // Destroys the running scene instead of layering onto it.
                // Every node it held is gone, the request queue is cleared,
                // and nothing anywhere mentions a key.
                //
                // `{ environment = true }` additionally hands the world's
                // environment to the layer: its sun, fog, skybox and post
                // chain replace the base scene's for as long as it is
                // loaded. Meaningless without `additive` (a full swap
                // already brings its own), so it is read alongside it.
                // `{ fade = 0.5, color = {0, 0, 0} }`: a full swap that fades the
                // screen out, swaps while it is covered, and fades back in.
                let mut fade = None;
                if let Some(o) = &opts
                    && let Some(seconds) = crate::opts::opt_num(o, "scene.load", "fade", 0.0, 30.0)?
                {
                    let mut color = [0.0, 0.0, 0.0, 1.0];
                    match o.get::<Value>("color")? {
                        Value::Nil => {}
                        Value::Table(c) => {
                            for (i, slot) in color.iter_mut().enumerate() {
                                if let Some(v) = c.get::<Option<f32>>(i + 1)? {
                                    *slot = v.clamp(0.0, 1.0);
                                }
                            }
                        }
                        _ => {
                            return Err(mlua::Error::runtime(
                                "scene.load: `color` is {r, g, b} or {r, g, b, a}, each 0 to 1",
                            ))
                        }
                    }
                    fade = (seconds > 0.0).then_some(crate::SceneFade { seconds: seconds as f32, color });
                } else if opts.as_ref().is_some_and(|o| o.contains_key("color").unwrap_or(false)) {
                    return Err(mlua::Error::runtime("scene.load: `color` is the colour of a fade; add `fade = seconds`"));
                }
                let (additive, environment, offset, replicate, parent) = match &opts {
                    Some(o) => {
                        crate::opts::check_keys(o, SCENE_LOAD_KEYS, "scene.load")?;
                        let parent = match o.get::<Value>("parent")? {
                            Value::Nil => None,
                            Value::Table(t) => match t.raw_get::<Option<u32>>("__id")? {
                                Some(id) => Some(id),
                                None => return Err(mlua::Error::runtime("scene.load: `parent` is a node, the one the layer goes under")),
                            },
                            _ => return Err(mlua::Error::runtime("scene.load: `parent` is a node, the one the layer goes under")),
                        };
                        let offset = match o.get::<Value>("offset")? {
                            Value::Nil => None,
                            v => {
                                let p = crate::math_api::vec3_of(&v).ok_or_else(|| {
                                    mlua::Error::runtime("scene.load: `offset` is a vec3, where the layer's origin goes")
                                })?;
                                Some([p.x, p.y, p.z])
                            }
                        };
                        (
                            crate::opts::opt_bool(o, "scene.load", "additive")?
                                .unwrap_or(false),
                            crate::opts::opt_bool(o, "scene.load", "environment")?
                                .unwrap_or(false),
                            offset,
                            crate::opts::opt_bool(o, "scene.load", "replicate")?,
                            parent,
                        )
                    }
                    None => (false, false, None, None, None),
                };
                // Both only mean something for a layer. Read as a full swap,
                // `offset` would be dropped in silence and the level would
                // arrive at the origin with everything else gone.
                if additive && fade.is_some() {
                    return Err(mlua::Error::runtime(
                        "scene.load: `fade` is for a full swap; a layer arrives over the running scene",
                    ));
                }
                if !additive && (offset.is_some() || replicate.is_some() || parent.is_some()) {
                    return Err(mlua::Error::runtime(
                        "scene.load: `offset`, `parent` and `replicate` are for a layer; add `additive = true`",
                    ));
                }
                // A node on this machine is not one a client can name, so a
                // layer under one is this machine's alone.
                if parent.is_some() && replicate == Some(true) {
                    return Err(mlua::Error::runtime(
                        "scene.load: a layer under a `parent` stays on this machine; leave out `replicate`",
                    ));
                }
                let req = if additive {
                    crate::SceneRequest::Additive {
                        name,
                        environment,
                        offset,
                        replicate: replicate.unwrap_or(parent.is_none()),
                        parent,
                    }
                } else {
                    crate::SceneRequest::Load { name, fade }
                };
                let mut q = q.borrow_mut();
                // A full swap ends the frame's queue: everything already
                // asked for named the world that is about to stop existing.
                if req.is_swap() {
                    q.clear();
                }
                q.push(req);
                Ok(())
            })
            .ok(),
        );
        let q = scene_request.clone();
        let _ = t.set(
            "unload",
            lua.create_function(move |_, name: String| {
                q.borrow_mut().push(crate::SceneRequest::Unload { name });
                Ok(())
            })
            .ok(),
        );
        let subs = scene_loaded.clone();
        let cur = net.current.clone();
        let _ = t.set(
            "onLoaded",
            lua.create_function(move |lua, f: mlua::Function| {
                let owner = cur.borrow().as_ref().map(|(e, _)| *e).unwrap_or(0);
                match lua.create_registry_value(f) {
                    Ok(k) => subs.borrow_mut().push((owner, k)),
                    Err(e) => return Err(e),
                }
                Ok(())
            })
            .ok(),
        );
        let sn = scene_name.clone();
        let _ = t.set(
            "current",
            lua.create_function(move |lua, ()| {
                lua.create_string(sn.borrow().as_bytes())
            })
            .ok(),
        );
        let pr = project_root.clone();
        let _ = t.set(
            "list",
            lua.create_function(move |lua, ()| {
                // Scene names relative to `scenes/`, extension dropped,
                // subfolders kept ("arenas/desert") — exactly what
                // `scene.load` accepts.
                let base = pr.borrow().join("scenes");
                let mut names: Vec<String> = Vec::new();
                let mut stack = vec![base.clone()];
                while let Some(d) = stack.pop() {
                    if let Ok(rd) = floptle_vfs::read_dir(&d) {
                        for entry in rd {
                            let p = entry.path();
                            if entry.is_dir() {
                                stack.push(p);
                            } else if p.extension().is_some_and(|x| x == "ron")
                                && let Ok(rel) = p.strip_prefix(&base)
                            {
                                let mut s = rel.to_string_lossy().replace('\\', "/");
                                s.truncate(s.len().saturating_sub(4));
                                names.push(s);
                            }
                        }
                    }
                }
                names.sort();
                let arr = lua.create_table()?;
                for (i, n) in names.iter().enumerate() {
                    arr.set(i + 1, lua.create_string(n.as_bytes())?)?;
                }
                Ok(arr)
            })
            .ok(),
        );
        let _ = lua.globals().set("scene", t);
    }

    SceneCells {
        scene_request,
        scene_loaded,
        scene_name,
    }
}

/// What [`install_ui`] hands back to the host.
struct UiCells {
    ui_focus: Rc<RefCell<Option<u32>>>,
    ui_focus_request: Rc<RefCell<Option<Option<u32>>>>,
    ui_drag: crate::UiDragCell,
    ui_bindings: Rc<RefCell<Vec<crate::UiBinding>>>,
    ui_makes: crate::UiMakes,
    ui_handlers: crate::UiHandlers,
    ui_listeners: crate::UiListeners,
    ui_listener_checks: Rc<RefCell<Vec<(u32, String)>>>,
    ui_frame_events: crate::UiFrameEvents,
    ui_hover: Rc<RefCell<Option<u32>>>,
    ui_active: Rc<RefCell<Option<u32>>>,
    ui_pointer_over: Rc<std::cell::Cell<bool>>,
    ui_scale: Rc<std::cell::Cell<f32>>,
}

/// `ui.*`: the game-UI runtime surface.
fn install_ui(lua: &Lua, net: &crate::net_api::SharedNet) -> UiCells {
    // `ui.*` — the game-UI runtime surface. Focus is engine state rather
    // than a component (a hover that survived into a saved scene would be a
    // bug), so it travels through its own channels instead of the mirror.
    let ui_focus: Rc<RefCell<Option<u32>>> = Rc::new(RefCell::new(None));
    let ui_focus_request: Rc<RefCell<Option<Option<u32>>>> = Rc::new(RefCell::new(None));
    // (drag source, drop target under it) — live for the whole drag and
    // for the frame the `dropped` hooks run on, which is the frame that
    // actually needs to read it.
    let ui_drag: crate::UiDragCell = Rc::new(RefCell::new(None));
    let ui_bindings: Rc<RefCell<Vec<crate::UiBinding>>> = Rc::new(RefCell::new(Vec::new()));
    let ui_makes: crate::UiMakes = Rc::new(RefCell::new(Vec::new()));
    let ui_handlers: crate::UiHandlers = Rc::new(RefCell::new(HashMap::new()));
    let ui_listeners: crate::UiListeners = Rc::new(RefCell::new(Vec::new()));
    let ui_listener_checks: Rc<RefCell<Vec<(u32, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let ui_frame_events: crate::UiFrameEvents = Rc::new(RefCell::new(Vec::new()));
    let ui_hover: Rc<RefCell<Option<u32>>> = Rc::new(RefCell::new(None));
    let ui_active: Rc<RefCell<Option<u32>>> = Rc::new(RefCell::new(None));
    let ui_pointer_over: Rc<std::cell::Cell<bool>> = Rc::default();
    let ui_scale: Rc<std::cell::Cell<f32>> = Rc::new(std::cell::Cell::new(1.0));
    if let Ok(t) = lua.create_table() {
        // ui.setScale(s) / ui.scale() — one size for the whole interface: every
        // layer's layout and text, multiplied over each layer's own
        // designHeight scaling (and under access.setTextScale, which still
        // sizes text alone). What an "Interface size" setting is.
        let sc = ui_scale.clone();
        let _ = t.set(
            "setScale",
            lua.create_function(move |_, s: f64| {
                if !(s.is_finite() && (0.25..=4.0).contains(&s)) {
                    return Err(mlua::Error::runtime(format!(
                        "ui.setScale({s}): the interface scale is between 0.25 and 4 (1 = as designed)"
                    )));
                }
                sc.set(s as f32);
                Ok(())
            })
            .ok(),
        );
        let sc = ui_scale.clone();
        let _ = t.set("scale", lua.create_function(move |_, ()| Ok(sc.get() as f64)).ok());
        let req = ui_focus_request.clone();
        let cur = ui_focus.clone();
        let _ = t.set(
            "focus",
            lua.create_function(move |_, node: mlua::Value| {
                // `ui.focus(node)` moves the ring; `ui.focus(nil)` drops it
                // (a screen that wants nothing focused until the player
                // touches something).
                let want = match &node {
                    mlua::Value::Nil => None,
                    v => Some(crate::env::node_id_of(v).ok_or_else(|| {
                        mlua::Error::runtime("ui.focus expects a node or nil")
                    })?),
                };
                // Read-your-writes within the frame, same as `node.style`.
                *cur.borrow_mut() = want;
                *req.borrow_mut() = Some(want);
                Ok(())
            })
            .ok(),
        );
        let cur = ui_focus.clone();
        let _ = t.set(
            "focused",
            // `ui.focused()` = which element; `ui.focused(el)` = is it that
            // one. Same shape as `ui.hovered` / `ui.held`, so the three
            // states a screen asks about answer the same way.
            lua.create_function(move |lua, node: Option<mlua::Value>| {
                let f = *cur.borrow();
                match node.as_ref().and_then(crate::env::node_id_of) {
                    Some(e) => Ok(mlua::Value::Boolean(f == Some(e))),
                    None => match f {
                        Some(id) => {
                            crate::env::new_node_handle(lua, id).map(mlua::Value::Table)
                        }
                        None => Ok(mlua::Value::Nil),
                    },
                }
            })
            .ok(),
        );
        // The drag in flight. There is no separate payload channel on
        // purpose: the source is a node, and a node already carries params,
        // a name, tags and its own scripts — everything an inventory row
        // needs to say what it is. A second data path would only be a
        // second thing to keep in sync.
        let d = ui_drag.clone();
        let _ = t.set(
            "dragging",
            lua.create_function(move |lua, ()| match d.borrow().map(|(s, _)| s) {
                Some(id) => crate::env::new_node_handle(lua, id).map(mlua::Value::Table),
                None => Ok(mlua::Value::Nil),
            })
            .ok(),
        );
        let d = ui_drag.clone();
        let _ = t.set(
            "dropTarget",
            lua.create_function(move |lua, ()| match d.borrow().and_then(|(_, t)| t) {
                Some(id) => crate::env::new_node_handle(lua, id).map(mlua::Value::Table),
                None => Ok(mlua::Value::Nil),
            })
            .ok(),
        );
        // `ui.bind(node, prop, fn)` — say the relationship once instead of
        // writing an `update` that keeps it true. The engine calls `fn`
        // once a frame and writes what comes back; a binding on a node
        // that goes away goes away with it.
        let binds = ui_bindings.clone();
        let _ = t.set(
            "bind",
            lua.create_function(
                move |lua, (node, prop, f): (mlua::Value, String, mlua::Function)| {
                    let e = crate::env::node_id_of(&node).ok_or_else(|| {
                        mlua::Error::runtime("ui.bind expects (node, property, function)")
                    })?;
                    let key = lua.create_registry_value(f)?;
                    let mut b = binds.borrow_mut();
                    // Re-binding the same property replaces rather than
                    // stacks: two functions fighting over one label every
                    // frame is never what was meant.
                    b.retain(|x| !(x.e == e && x.prop == prop));
                    b.push(crate::UiBinding { e, prop, f: key });
                    Ok(())
                },
            )
            .ok(),
        );
        let binds = ui_bindings.clone();
        let _ = t.set(
            "unbind",
            lua.create_function(move |_, (node, prop): (mlua::Value, Option<String>)| {
                let e = crate::env::node_id_of(&node)
                    .ok_or_else(|| mlua::Error::runtime("ui.unbind expects a node"))?;
                binds
                    .borrow_mut()
                    .retain(|x| x.e != e || prop.as_ref().is_some_and(|p| *p != x.prop));
                Ok(())
            })
            .ok(),
        );
        // `ui.make(container, tree)` — a screen described as data, and
        // reconciled against the one already there. The counterpart to
        // `ui.bind`: bind keeps a value true, make keeps a tree true.
        let makes = ui_makes.clone();
        let _ = t.set(
            "make",
            lua.create_function(move |lua, (node, tree): (mlua::Value, mlua::Value)| {
                let container = crate::env::node_id_of(&node).ok_or_else(|| {
                    mlua::Error::runtime("ui.make expects (node, table)")
                })?;
                // Parsing raises rather than logs: a mistyped property is a
                // mistake in the description, and a screen that quietly
                // builds without it is harder to debug than one that stops
                // with a line number.
                let (roots, hooks) = crate::ui_make::parse_tree(lua, &tree)?;
                makes.borrow_mut().push(crate::ui_make::MakeRequest {
                    container,
                    roots,
                    hooks,
                });
                Ok(())
            })
            .ok(),
        );
        // `ui.on(element, hook, fn)` — listen to an element from a script
        // that does not live on it.
        //
        // A `clicked` function in a script file answers for the node that
        // script is on, which means one script file per button: eight
        // three-line files whose only real content is "tell the menu".
        // A listener puts all eight in the menu's own script, where the
        // state they change already lives.
        let listeners = ui_listeners.clone();
        let checks = ui_listener_checks.clone();
        let n = net.clone();
        let _ = t.set(
            "on",
            lua.create_function(
                move |lua, (node, hook, f): (mlua::Value, String, mlua::Function)| {
                    let e = crate::env::node_id_of(&node).ok_or_else(|| {
                        mlua::Error::runtime("ui.on expects (element, hook, function)")
                    })?;
                    // A mistyped hook is the failure mode here — the
                    // listener registers, nothing ever calls it, and there
                    // is nothing to see. Naming the hooks is cheap.
                    if !crate::ui_make::HOOKS.contains(&hook.as_str()) {
                        return Err(mlua::Error::runtime(format!(
                            "ui.on: \"{hook}\" is not a UI hook (one of: {})",
                            crate::ui_make::HOOKS.join(", ")
                        )));
                    }
                    // Registered outside a script (a bare `ui.on` in a made
                    // element's closure, say) — still legal, but it belongs
                    // to nobody, so nothing reloads or destroys it early.
                    let owner = n.current.borrow().clone().unwrap_or((0, String::new()));
                    let key = lua.create_registry_value(f)?;
                    let mut ls = listeners.borrow_mut();
                    // Same owner, same element, same hook replaces — like
                    // `ui.bind`. That makes `ui.on` safe to call from
                    // `update`, and makes the classic mistake (registering
                    // every frame) cost one closure instead of thousands.
                    if let Some(old) = ls
                        .iter_mut()
                        .find(|l| l.e == e && l.hook == hook && l.owner == owner)
                    {
                        let stale = std::mem::replace(&mut old.f, key);
                        let _ = lua.remove_registry_value(stale);
                        return Ok(());
                    }
                    checks.borrow_mut().push((e, hook.clone()));
                    ls.push(crate::UiListener { e, hook, owner, f: key });
                    Ok(())
                },
            )
            .ok(),
        );
        // `ui.off(element)` / `ui.off(element, hook)` — stop listening.
        // Only the caller's listeners go: two managers on one element must
        // not be able to unregister each other.
        let listeners = ui_listeners.clone();
        let n = net.clone();
        let _ = t.set(
            "off",
            lua.create_function(move |_, (node, hook): (mlua::Value, Option<String>)| {
                let e = crate::env::node_id_of(&node)
                    .ok_or_else(|| mlua::Error::runtime("ui.off expects an element"))?;
                let owner = n.current.borrow().clone().unwrap_or((0, String::new()));
                listeners.borrow_mut().retain(|l| {
                    !(l.e == e
                        && l.owner == owner
                        && hook.as_ref().is_none_or(|h| *h == l.hook))
                });
                Ok(())
            })
            .ok(),
        );
        // The other half: asking, instead of being called back. Both read
        // the same list of events the hooks fire from, published before the
        // scripts run — so a poll in `update` and a `clicked` hook can
        // never disagree about what happened this frame.
        let ev = ui_frame_events.clone();
        let _ = t.set(
            "event",
            lua.create_function(move |_, (node, hook): (mlua::Value, String)| {
                let Some(e) = crate::env::node_id_of(&node) else {
                    return Ok(false);
                };
                Ok(ev.borrow().iter().any(|(x, h)| *x == e && *h == hook))
            })
            .ok(),
        );
        for (name, hook) in [
            ("clicked", "clicked"),
            ("pressed", "pressed"),
            ("released", "released"),
            ("changed", "changed"),
            ("submitted", "submitted"),
        ] {
            let ev = ui_frame_events.clone();
            let _ = t.set(
                name,
                lua.create_function(move |_, node: mlua::Value| {
                    let Some(e) = crate::env::node_id_of(&node) else {
                        return Ok(false);
                    };
                    Ok(ev.borrow().iter().any(|(x, h)| *x == e && h == hook))
                })
                .ok(),
            );
        }
        // `ui.events()` — everything that happened this frame, so a manager
        // can handle a whole screen without naming a single element:
        // `for _, ev in ipairs(ui.events("clicked")) do ... end`.
        let ev = ui_frame_events.clone();
        let _ = t.set(
            "events",
            lua.create_function(move |lua, hook: Option<String>| {
                let out = lua.create_table()?;
                let mut i = 1;
                for (e, h) in ev.borrow().iter() {
                    if hook.as_ref().is_some_and(|w| w != h) {
                        continue;
                    }
                    let row = lua.create_table()?;
                    row.set("node", crate::env::new_node_handle(lua, *e)?)?;
                    row.set("event", h.as_str())?;
                    out.set(i, row)?;
                    i += 1;
                }
                Ok(out)
            })
            .ok(),
        );
        // Live states, not events: what the pointer is over, and what it is
        // holding down. With an element they answer yes/no; with nothing
        // they answer *which* — the shape `ui.focused()` already has.
        for (name, cell) in [("hovered", &ui_hover), ("held", &ui_active)] {
            let c = cell.clone();
            let _ = t.set(
                name,
                lua.create_function(move |lua, node: Option<mlua::Value>| {
                    let cur = *c.borrow();
                    match node.as_ref().and_then(crate::env::node_id_of) {
                        Some(e) => Ok(mlua::Value::Boolean(cur == Some(e))),
                        None => match cur {
                            Some(id) => {
                                crate::env::new_node_handle(lua, id).map(mlua::Value::Table)
                            }
                            None => Ok(mlua::Value::Nil),
                        },
                    }
                })
                .ok(),
            );
        }
        // ui.wantsPointer() — is the pointer over UI that covers the world
        // this frame: anything clickable, or any element that draws a
        // surface (a fill, a border, a frame, a picture, a scroll view)?
        // Raw input.button and input.scroll reach the world under a panel;
        // a game asks this before treating a click or the wheel as the
        // world's. Text and empty layout boxes do not count.
        {
            let c = ui_pointer_over.clone();
            let _ = t.set("wantsPointer", lua.create_function(move |_, ()| Ok(c.get())).ok());
        }
        let _ = lua.globals().set("ui", t);
        // `ui.engineSettings`: the Controls and Accessibility pages, written in
        // Lua over ui.make, input.* and access.* — nothing a game could not
        // write itself, so it is written once here instead of in every game.
        if let Err(e) = lua.load(include_str!("settings_ui.lua")).set_name("=ui.engineSettings").exec() {
            floptle_say::say_err!("[lua] failed to install ui.engineSettings: {e}");
        }
    }

    UiCells {
        ui_focus,
        ui_focus_request,
        ui_drag,
        ui_bindings,
        ui_makes,
        ui_handlers,
        ui_listeners,
        ui_listener_checks,
        ui_frame_events,
        ui_hover,
        ui_active,
        ui_pointer_over,
        ui_scale,
    }
}

/// Every key `spawnEffect`'s options table reads.
pub const SPAWN_EFFECT_KEYS: &[&str] =
    &["normal", "forward", "up", "scale", "intensity", "volume", "vel", "tint", "frame"];

/// Read `spawnEffect`'s arguments in either form: `x, y, z [, vx, vy, vz]`, or
/// `pos [, opts]`.
fn spawn_effect_args(key: String, args: Vec<mlua::Value>) -> mlua::Result<crate::SpawnedEffect> {
    const CALL: &str = "spawnEffect";
    let num = |v: Option<&mlua::Value>| -> Option<f64> {
        match v {
            Some(mlua::Value::Number(n)) => Some(*n),
            Some(mlua::Value::Integer(i)) => Some(*i as f64),
            _ => None,
        }
    };
    if let Some(x) = num(args.first()) {
        let (Some(y), Some(z)) = (num(args.get(1)), num(args.get(2))) else {
            return Err(mlua::Error::runtime("spawnEffect(key, x, y, z [, vx, vy, vz]): x, y and z are numbers"));
        };
        let v = |i| num(args.get(i)).unwrap_or(0.0);
        return Ok(crate::SpawnedEffect { key, pos: [x, y, z], vel: [v(3), v(4), v(5)], ..Default::default() });
    }
    let Some(pos) = args.first().and_then(crate::vec3_of) else {
        return Err(mlua::Error::runtime(
            "spawnEffect(key, pos [, opts]) or spawnEffect(key, x, y, z [, vx, vy, vz]): give a point",
        ));
    };
    let mut fx = crate::SpawnedEffect { key, pos: pos.to_array(), ..Default::default() };
    let opts = match args.get(1) {
        None | Some(mlua::Value::Nil) => return Ok(fx),
        Some(mlua::Value::Table(t)) => t.clone(),
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "spawnEffect(key, pos, opts): opts is a table, got {}",
                other.type_name()
            )));
        }
    };
    crate::opts::check_keys(&opts, SPAWN_EFFECT_KEYS, CALL)?;
    let vec = |name: &str| -> mlua::Result<Option<[f64; 3]>> {
        match opts.get::<mlua::Value>(name)? {
            mlua::Value::Nil => Ok(None),
            v => crate::vec3_of(&v).map(|d| Some(d.to_array())).ok_or_else(|| {
                mlua::Error::runtime(format!("spawnEffect: `{name}` takes a vec3, got {}", v.type_name()))
            }),
        }
    };
    fx.normal = vec("normal")?;
    fx.forward = vec("forward")?;
    fx.up = vec("up")?;
    fx.vel = vec("vel")?.unwrap_or([0.0; 3]);
    fx.scale = crate::opts::opt_num(&opts, CALL, "scale", 0.0, 1.0e4)?.map(|v| v as f32);
    fx.intensity = crate::opts::opt_num(&opts, CALL, "intensity", 0.0, 100.0)?.map(|v| v as f32);
    fx.volume = crate::opts::opt_num(&opts, CALL, "volume", 0.0, 1.0e4)?.map(|v| v as f32);
    fx.tint = match opts.get::<mlua::Value>("tint")? {
        mlua::Value::Nil => None,
        mlua::Value::Table(t) => Some(crate::api::read_color(&t)?),
        v => return Err(mlua::Error::runtime(format!("spawnEffect: `tint` takes a color, got {}", v.type_name()))),
    };
    fx.frame = match opts.get::<mlua::Value>("frame")? {
        mlua::Value::Nil => None,
        v => Some(crate::env::node_id_of(&v).ok_or_else(|| {
            mlua::Error::runtime(format!("spawnEffect: `frame` takes a node, got {}", v.type_name()))
        })?),
    };
    Ok(fx)
}

/// `spawnEffect(...)`: a one-shot particle effect at a point.
fn install_spawn_effect(lua: &Lua) -> Rc<RefCell<Vec<crate::SpawnedEffect>>> {
    // `spawnEffect(key, x, y, z [, vx, vy, vz])` — fire a one-shot particle effect at
    // a world point, no node required. The editor spawns a detached instance that
    // plays once and auto-despawns (the fire-and-forget path for hits, pickups,
    // poofs). The optional velocity is the emitter's world velocity: inherit-velocity
    // tracks (smoke/dust off a fast vessel) ride it so they aren't stranded in space.
    //
    // `spawnEffect(key, pos [, opts])` is the full form: `opts` turns, sizes,
    // tints and anchors the effect (see `SPAWN_EFFECT_KEYS`).
    let spawn_effects: Rc<RefCell<Vec<crate::SpawnedEffect>>> =
        Rc::new(RefCell::new(Vec::new()));
    {
        let q = spawn_effects.clone();
        if let Ok(f) = lua.create_function(move |_, (key, args): (String, mlua::MultiValue)| {
            let fx = spawn_effect_args(key, args.into_vec())?;
            q.borrow_mut().push(fx);
            Ok(())
        }) {
            let _ = lua.globals().set("spawnEffect", f);
        }
    }

    spawn_effects
}

/// `draw.polyline`'s points: a flat `{x1,y1,z1, x2,...}` array, or an array of
/// vec3s (or anything `vec3_of` reads).
fn polyline_points(points: &Table) -> mlua::Result<Vec<glam::DVec3>> {
    let n = points.raw_len();
    let flat = matches!(points.raw_get::<Value>(1)?, Value::Number(_) | Value::Integer(_));
    if flat {
        if !n.is_multiple_of(3) {
            return Err(mlua::Error::runtime(format!(
                "draw.polyline: a flat point list is x,y,z triples, but this one has {n} numbers"
            )));
        }
        let mut out = Vec::with_capacity(n / 3);
        for i in 0..n / 3 {
            let c = |k: usize| points.raw_get::<f64>(i * 3 + k + 1);
            out.push(glam::DVec3::new(c(0)?, c(1)?, c(2)?));
        }
        return Ok(out);
    }
    let mut out = Vec::with_capacity(n);
    for i in 1..=n {
        let v: Value = points.raw_get(i)?;
        out.push(crate::math_api::vec3_of(&v).ok_or_else(|| {
            mlua::Error::runtime(format!("draw.polyline: point {i} is not a vec3 or {{x,y,z}}"))
        })?);
    }
    Ok(out)
}

/// `draw.conic`'s points: the orbit `r(θ) = p / (1 + ecc·cos θ)` around the
/// focus `center`, in the plane of `e1` (toward periapsis) and `e2`. A closed
/// ellipse for `ecc < 1`; an open arc for `ecc ≥ 1`, cut where `r` reaches
/// `max_r`.
fn conic_points(
    center: glam::DVec3,
    e1: glam::DVec3,
    e2: glam::DVec3,
    p: f64,
    ecc: f64,
    segs: usize,
    max_r: f64,
) -> (Vec<glam::DVec3>, bool) {
    let u = e1.try_normalize().unwrap_or(glam::DVec3::X);
    let v = (e2 - u * e2.dot(u)).try_normalize().unwrap_or_else(|| u.any_orthonormal_vector());
    let segs = segs.clamp(3, 4096);
    let ecc = ecc.max(0.0);
    let (lo, hi, closed) = if ecc < 1.0 {
        (0.0, std::f64::consts::TAU, true)
    } else {
        // 1 + ecc·cosθ = p / max_r at the cut.
        let c = ((p / max_r.max(p) - 1.0) / ecc).clamp(-1.0, 1.0);
        let t = c.acos();
        (-t, t, false)
    };
    let count = if closed { segs } else { segs + 1 };
    let pts = (0..count)
        .map(|k| {
            let th = lo + (hi - lo) * k as f64 / segs as f64;
            let r = p / (1.0 + ecc * th.cos()).max(1e-9);
            center + (u * th.cos() + v * th.sin()) * r
        })
        .collect();
    (pts, closed)
}

fn push_polyline(
    q: &mut Vec<crate::DrawLine>,
    pts: &[glam::DVec3],
    closed: bool,
    color: [f32; 4],
    depth: bool,
    frame: Option<u32>,
) {
    for w in pts.windows(2) {
        q.push(crate::DrawLine { a: w[0].into(), b: w[1].into(), color, depth, frame });
    }
    if closed && pts.len() > 2 {
        q.push(crate::DrawLine { a: pts[pts.len() - 1].into(), b: pts[0].into(), color, depth, frame });
    }
}

/// What [`install_draw`] hands back to the host.
struct DrawCells {
    draw_lines: Rc<RefCell<Vec<crate::DrawLine>>>,
    native_lines: Rc<std::cell::Cell<bool>>,
    draw_tris: Rc<RefCell<Vec<crate::DrawTri>>>,
    draw_quads: Rc<RefCell<Vec<crate::DrawQuad>>>,
    draw_rects: Rc<RefCell<Vec<crate::DrawRect>>>,
    draw_texts: Rc<RefCell<Vec<crate::DrawText>>>,
}

/// The frame each script draws in (`draw.setFrame`), by the script that set
/// it: one script's frame never moves another script's shapes.
#[derive(Clone)]
struct DrawFrames {
    set: Rc<RefCell<HashMap<(u32, String), u32>>>,
    current: Rc<RefCell<Option<(u32, String)>>>,
}

impl DrawFrames {
    /// The frame the calling script's shapes are in now.
    fn now(&self) -> Option<u32> {
        let cur = self.current.borrow();
        cur.as_ref().and_then(|k| self.set.borrow().get(k).copied())
    }
}

/// `draw.*`: world-space and screen-space debug drawing that lasts one frame.
fn install_draw(lua: &Lua, current: Rc<RefCell<Option<(u32, String)>>>) -> DrawCells {
    let frames = DrawFrames { set: Rc::default(), current };
    // `draw.line(x1,y1,z1, x2,y2,z2, r,g,b [, a])` — queue one world-space
    // 3D line segment for this tick. Immediate mode: segments live for one
    // tick and are re-drawn every fixedUpdate while wanted (the S6 v2 map
    // screen draws its orbit conics this way). Drawn through the scene
    // unless `draw.depthTest(true)` came first.
    let draw_lines: Rc<RefCell<Vec<crate::DrawLine>>> = Rc::new(RefCell::new(Vec::new()));
    let native_lines: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
    // `draw.depthTest(on)`: whether the lines queued after it hide behind
    // surfaces. Off by default, so an orbit still reads through its planet.
    let line_depth: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
    let draw_tris: Rc<RefCell<Vec<crate::DrawTri>>> = Rc::new(RefCell::new(Vec::new()));
    let draw_quads: Rc<RefCell<Vec<crate::DrawQuad>>> = Rc::new(RefCell::new(Vec::new()));
    let draw_rects: Rc<RefCell<Vec<crate::DrawRect>>> = Rc::new(RefCell::new(Vec::new()));
    let draw_texts: Rc<RefCell<Vec<crate::DrawText>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let q = draw_lines.clone();
        let fr = frames.clone();
        let ld = line_depth.clone();
        if let (Ok(f), Ok(t)) = (
            lua.create_function(
                move |_,
                      (x1, y1, z1, x2, y2, z2, r, g, b, a): (
                    f64,
                    f64,
                    f64,
                    f64,
                    f64,
                    f64,
                    f32,
                    f32,
                    f32,
                    Option<f32>,
                )| {
                    q.borrow_mut().push(crate::DrawLine {
                        a: [x1, y1, z1],
                        b: [x2, y2, z2],
                        color: [r, g, b, a.unwrap_or(1.0)],
                        depth: ld.get(),
                        frame: fr.now(),
                    });
                    Ok(())
                },
            ),
            lua.create_table(),
        ) {
            let _ = t.set("line", f);
            // `draw.ring(cx,cy,cz, nx,ny,nz, radius, r,g,b [,a])` — a circle
            // around `n` at `c`. `draw.sphere(cx,cy,cz, radius, r,g,b [,a])` —
            // three rings. `draw.box(cx,cy,cz, hx,hy,hz, yaw, r,g,b [,a])` —
            // a yaw-rotated wireframe box. All build on the same always-on
            // line pass: draw.* is the game's visual telegraph layer
            // (attach markers, selection outlines, range rings), rendered
            // unconditionally in the game view — unlike `gizmo.*`, the
            // Debug layer the editor's gizmos toggle gates.
            let ring_segs = |q: &mut Vec<crate::DrawLine>,
                             c: glam::DVec3,
                             n: glam::DVec3,
                             radius: f64,
                             color: [f32; 4],
                             depth: bool,
                             frame: Option<u32>| {
                let n = n.try_normalize().unwrap_or(glam::DVec3::Y);
                let u = if n.x.abs() < 0.9 { glam::DVec3::X } else { glam::DVec3::Z };
                let u = (u - n * u.dot(n)).normalize();
                let v = n.cross(u);
                const N: usize = 28;
                let mut prev = c + u * radius;
                for k in 1..=N {
                    let t = k as f64 / N as f64 * std::f64::consts::TAU;
                    let p = c + u * (radius * t.cos()) + v * (radius * t.sin());
                    q.push(crate::DrawLine { a: prev.into(), b: p.into(), color, depth, frame });
                    prev = p;
                }
            };
            {
                let q = draw_lines.clone();
                let fr = frames.clone();
                let ld = line_depth.clone();
                type RingArgs = (f64, f64, f64, f64, f64, f64, f64, f32, f32, f32, Option<f32>);
                if let Ok(f) = lua.create_function(
                    move |_, (cx, cy, cz, nx, ny, nz, radius, r, g, b, a): RingArgs| {
                        ring_segs(
                            &mut q.borrow_mut(),
                            glam::DVec3::new(cx, cy, cz),
                            glam::DVec3::new(nx, ny, nz),
                            radius.max(1e-4),
                            [r, g, b, a.unwrap_or(1.0)],
                            ld.get(),
                            fr.now(),
                        );
                        Ok(())
                    },
                ) {
                    let _ = t.set("ring", f);
                }
            }
            // `draw.nativeLines([on])` — lines and rings drawn over the finished
            // picture (after post and any render-scale upscale) at full window
            // resolution, instead of into the scene. Persistent. Returns the
            // setting.
            {
                let nl = native_lines.clone();
                if let Ok(f) = lua.create_function(move |_, on: Option<bool>| {
                    if let Some(on) = on {
                        nl.set(on);
                    }
                    Ok(nl.get())
                }) {
                    let _ = t.set("nativeLines", f);
                }
            }
            // `draw.setFrame(node)` — the 3D shapes this script queues after it
            // are in that node's own space, and are drawn where the node is
            // when the frame is drawn: an overlay on a planet on rails stays on
            // it, however far the planet moves after the script drew.
            // `draw.setFrame(nil)` is world space again. Holds for this script
            // until changed; another script's shapes are never in it. Returns
            // the frame it replaced.
            {
                let fr = frames.clone();
                if let Ok(f) = lua.create_function(move |lua, node: Value| {
                    let Some(key) = fr.current.borrow().clone() else {
                        return Err(mlua::Error::runtime("draw.setFrame is called from a script"));
                    };
                    let id = match &node {
                        Value::Nil => None,
                        v => Some(crate::env::node_id_of(v).ok_or_else(|| {
                            mlua::Error::runtime("draw.setFrame(node): a node, or nil for world space")
                        })?),
                    };
                    let mut set = fr.set.borrow_mut();
                    let was = match id {
                        Some(id) => set.insert(key, id),
                        None => set.remove(&key),
                    };
                    match was {
                        Some(e) => Ok(Value::Table(crate::env::new_node_handle(lua, e)?)),
                        None => Ok(Value::Nil),
                    }
                }) {
                    let _ = t.set("setFrame", f);
                }
            }
            // `draw.depthTest([on])` — whether the lines, rings, boxes, polylines
            // and conics queued after it hide behind the surfaces in front of
            // them. Off by default: an orbit line reads through its planet.
            // Holds until changed, like `nativeLines`. Returns the setting.
            {
                let ld = line_depth.clone();
                if let Ok(f) = lua.create_function(move |_, on: Option<bool>| {
                    if let Some(on) = on {
                        ld.set(on);
                    }
                    Ok(ld.get())
                }) {
                    let _ = t.set("depthTest", f);
                }
            }
            // `draw.polyline(points, r,g,b [,a [, closed]])` — one call per curve
            // rather than one per segment.
            {
                let q = draw_lines.clone();
                let fr = frames.clone();
                let ld = line_depth.clone();
                type PolyArgs = (Table, f32, f32, f32, Option<f32>, Option<bool>);
                if let Ok(f) = lua.create_function(move |_, (points, r, g, b, a, closed): PolyArgs| {
                    let pts = polyline_points(&points)?;
                    push_polyline(&mut q.borrow_mut(), &pts, closed.unwrap_or(false), [r, g, b, a.unwrap_or(1.0)], ld.get(), fr.now());
                    Ok(())
                }) {
                    let _ = t.set("polyline", f);
                }
            }
            // `draw.conic(center, e1, e2, p, ecc, segs, r,g,b [,a [, maxR]])` —
            // a Kepler orbit around a focus.
            {
                let q = draw_lines.clone();
                let fr = frames.clone();
                let ld = line_depth.clone();
                type ConicArgs =
                    (Value, Value, Value, f64, f64, usize, f32, f32, f32, Option<f32>, Option<f64>);
                if let Ok(f) = lua.create_function(
                    move |_, (c, e1, e2, p, ecc, segs, r, g, b, a, max_r): ConicArgs| {
                        let v = |x: &Value, what: &str| {
                            crate::math_api::vec3_of(x).ok_or_else(|| {
                                mlua::Error::runtime(format!("draw.conic: `{what}` is not a vec3 or {{x,y,z}}"))
                            })
                        };
                        if !(p.is_finite() && p > 0.0) {
                            return Err(mlua::Error::runtime(format!(
                                "draw.conic: the semi-latus rectum `p` must be above 0, got {p}"
                            )));
                        }
                        let (pts, closed) = conic_points(
                            v(&c, "center")?,
                            v(&e1, "e1")?,
                            v(&e2, "e2")?,
                            p,
                            ecc,
                            segs,
                            max_r.unwrap_or(p * 10.0),
                        );
                        push_polyline(&mut q.borrow_mut(), &pts, closed, [r, g, b, a.unwrap_or(1.0)], ld.get(), fr.now());
                        Ok(())
                    },
                ) {
                    let _ = t.set("conic", f);
                }
            }
            {
                let q = draw_lines.clone();
                let fr = frames.clone();
                let ld = line_depth.clone();
                type BallArgs = (f64, f64, f64, f64, f32, f32, f32, Option<f32>);
                if let Ok(f) = lua.create_function(
                    move |_, (cx, cy, cz, radius, r, g, b, a): BallArgs| {
                        let c = glam::DVec3::new(cx, cy, cz);
                        let col = [r, g, b, a.unwrap_or(1.0)];
                        let mut q = q.borrow_mut();
                        for n in [glam::DVec3::X, glam::DVec3::Y, glam::DVec3::Z] {
                            ring_segs(&mut q, c, n, radius.max(1e-4), col, ld.get(), fr.now());
                        }
                        Ok(())
                    },
                ) {
                    let _ = t.set("sphere", f);
                }
            }
            {
                let q = draw_lines.clone();
                let fr = frames.clone();
                let ld = line_depth.clone();
                type BoxArgs = (f64, f64, f64, f64, f64, f64, mlua::Value, f32, f32, f32, Option<f32>);
                if let Ok(f) = lua.create_function(
                    move |_, (cx, cy, cz, hx, hy, hz, turn, r, g, b, a): BoxArgs| {
                        let c = glam::DVec3::new(cx, cy, cz);
                        // The box's turn: a yaw in radians, as it always was; or
                        // `{ yaw =, pitch =, roll = }`, a node's own angles; or
                        // `{ up = vec3 [, yaw =] }`, standing on a surface whose
                        // normal is `up` and spun about it — a box on a slope.
                        let spin_q = match &turn {
                            mlua::Value::Table(t) => {
                                let num = |k: &str| t.get::<Option<f64>>(k).ok().flatten().unwrap_or(0.0);
                                let spin = glam::DQuat::from_rotation_y(num("yaw"));
                                match t.get::<mlua::Value>("up").ok().as_ref().and_then(crate::math_api::vec3_of) {
                                    Some(up) => glam::DQuat::from_rotation_arc(glam::DVec3::Y, up.normalize_or(glam::DVec3::Y)) * spin,
                                    None => glam::DQuat::from_euler(glam::EulerRot::YXZ, num("yaw"), num("pitch"), num("roll")),
                                }
                            }
                            v => match crate::math_api::num_of(v) {
                                Some(yaw) => glam::DQuat::from_rotation_y(yaw),
                                None => {
                                    return Err(mlua::Error::runtime(
                                        "draw.box(cx,cy,cz, hx,hy,hz, turn, r,g,b[,a]): turn is a yaw in radians, \
                                         { yaw =, pitch =, roll = }, or { up = vec3 [, yaw =] }",
                                    ));
                                }
                            },
                        };
                        let rot = |p: glam::DVec3| spin_q * p;
                        let col = [r, g, b, a.unwrap_or(1.0)];
                        let corner = |i: usize| {
                            let sx = if i & 1 == 0 { -hx } else { hx };
                            let sy = if i & 2 == 0 { -hy } else { hy };
                            let sz = if i & 4 == 0 { -hz } else { hz };
                            c + rot(glam::DVec3::new(sx, sy, sz))
                        };
                        let mut q = q.borrow_mut();
                        for (i, j) in [
                            (0, 1), (2, 3), (4, 5), (6, 7), // x edges
                            (0, 2), (1, 3), (4, 6), (5, 7), // y edges
                            (0, 4), (1, 5), (2, 6), (3, 7), // z edges
                        ] {
                            q.push(crate::DrawLine { a: corner(i).into(), b: corner(j).into(), color: col, depth: ld.get(), frame: fr.now() });
                        }
                        Ok(())
                    },
                ) {
                    let _ = t.set("box", f);
                }
            }
            // ── filled triangle layer: solid gizmos & world markers ──
            // `draw.tri(x1..z3, r,g,b[,a][, { blend = "add" }])` — one raw
            // triangle; `{ material = "Lava", uv = {...} }` draws it with a
            // project material instead.
            {
                let q = draw_tris.clone();
                let fr = frames.clone();
                if let Ok(f) = lua.create_function(
                    move |_, args: mlua::MultiValue| {
                        let mut it = args.into_iter();
                        let mut n = [0.0f64; 12];
                        for (i, slot) in n.iter_mut().enumerate() {
                            *slot = draw_num(it.next(), "draw.tri", i)?;
                        }
                        let (a, opts) = draw_tail(it, "draw.tri", false)?;
                        q.borrow_mut().push(crate::DrawTri {
                            a: [n[0], n[1], n[2]],
                            b: [n[3], n[4], n[5]],
                            c: [n[6], n[7], n[8]],
                            color: [n[9] as f32, n[10] as f32, n[11] as f32, a.first().copied().flatten().unwrap_or(1.0)],
                            add: opts.add,
                            material: opts.material,
                            uv: opts.uv,
                            frame: fr.now(),
                        });
                        Ok(())
                    },
                ) {
                    let _ = t.set("tri", f);
                }
            }
            // `draw.quad(texture, x0,y0,z0, x1,y1,z1, x2,y2,z2, x3,y3,z3, r,g,b[,a
            // [,u0,v0,u1,v1]][, { blend = "add", wrap = true }])` — one textured
            // quad in the world, depth-tested against the scene and blended with
            // the image's alpha (or added to what is behind it); with
            // `{ material = "Lava" }` it is drawn by that project material
            // through the mesh path instead, and the texture is unused. The corners
            // run around the quad; the UV rectangle defaults to the whole image,
            // corner 0 at (u0, v0) and corner 2 at (u1, v1). A ribbon is one quad
            // per segment with `u` walking along it.
            {
                let q = draw_quads.clone();
                let fr = frames.clone();
                if let Ok(f) = lua.create_function(
                    move |_, args: mlua::MultiValue| {
                        let QuadArgs { texture, c, r, g, b, a, u0, v0, u1, v1, opts } = quad_args(args)?;
                        q.borrow_mut().push(crate::DrawQuad {
                            p: [
                                [c[0], c[1], c[2]],
                                [c[3], c[4], c[5]],
                                [c[6], c[7], c[8]],
                                [c[9], c[10], c[11]],
                            ],
                            uv: [u0.unwrap_or(0.0), v0.unwrap_or(0.0), u1.unwrap_or(1.0), v1.unwrap_or(1.0)],
                            color: [r, g, b, a.unwrap_or(1.0)],
                            texture,
                            add: opts.add,
                            wrap: opts.wrap,
                            material: opts.material,
                            frame: fr.now(),
                        });
                        Ok(())
                    },
                ) {
                    let _ = t.set("quad", f);
                }
            }
            // A basis ⊥ to a direction, for fan-tessellating cones/discs.
            let basis = |n: glam::DVec3| {
                let n = n.try_normalize().unwrap_or(glam::DVec3::Y);
                let u = if n.x.abs() < 0.9 { glam::DVec3::X } else { glam::DVec3::Z };
                let u = (u - n * u.dot(n)).normalize();
                (u, n.cross(u), n)
            };
            // `draw.cone(bx,by,bz, dx,dy,dz, radius, height, r,g,b[,a])` — a
            // solid cone: base disc at (bx,by,bz), apex `height` along the
            // unit dir. Gizmo arrowheads, thruster nozzles, markers.
            {
                let q = draw_tris.clone();
                let fr = frames.clone();
                type ConeArgs =
                    (f64, f64, f64, f64, f64, f64, f64, f64, f32, f32, f32, Option<f32>);
                if let Ok(f) = lua.create_function(
                    move |_,
                          (bx, by, bz, dx, dy, dz, radius, height, r, g, b, a): ConeArgs| {
                        let base = glam::DVec3::new(bx, by, bz);
                        let (u, v, n) = basis(glam::DVec3::new(dx, dy, dz));
                        let apex = base + n * height;
                        let col = [r, g, b, a.unwrap_or(1.0)];
                        const N: usize = 20;
                        let mut q = q.borrow_mut();
                        let frame = fr.now();
                        let rim = |k: usize| {
                            let t = k as f64 / N as f64 * std::f64::consts::TAU;
                            base + u * (radius * t.cos()) + v * (radius * t.sin())
                        };
                        for k in 0..N {
                            let p0 = rim(k);
                            let p1 = rim(k + 1);
                            // side
                            q.push(crate::DrawTri {
                                a: p0.into(),
                                b: p1.into(),
                                c: apex.into(),
                                color: col,
                                add: false,
                                material: None,
                                uv: None,
                                frame,
                            });
                            // base cap
                            q.push(crate::DrawTri {
                                a: p1.into(),
                                b: p0.into(),
                                c: base.into(),
                                color: col,
                                add: false,
                                material: None,
                                uv: None,
                                frame,
                            });
                        }
                        Ok(())
                    },
                ) {
                    let _ = t.set("cone", f);
                }
            }
            // `draw.disc(cx,cy,cz, nx,ny,nz, r0, r1, r,g,b[,a])` — a filled
            // annulus (r0=inner, r1=outer) around normal n: solid rotation
            // gizmo bands, ring markers. r0=0 gives a full disc.
            {
                let q = draw_tris.clone();
                let fr = frames.clone();
                type DiscArgs =
                    (f64, f64, f64, f64, f64, f64, f64, f64, f32, f32, f32, Option<f32>);
                if let Ok(f) = lua.create_function(
                    move |_,
                          (cx, cy, cz, nx, ny, nz, r0, r1, r, g, b, a): DiscArgs| {
                        let c = glam::DVec3::new(cx, cy, cz);
                        let (u, v, _) = basis(glam::DVec3::new(nx, ny, nz));
                        let col = [r, g, b, a.unwrap_or(1.0)];
                        const N: usize = 36;
                        let mut q = q.borrow_mut();
                        let frame = fr.now();
                        let at = |rad: f64, k: usize| {
                            let t = k as f64 / N as f64 * std::f64::consts::TAU;
                            c + u * (rad * t.cos()) + v * (rad * t.sin())
                        };
                        for k in 0..N {
                            let o0 = at(r1, k);
                            let o1 = at(r1, k + 1);
                            let i0 = at(r0, k);
                            let i1 = at(r0, k + 1);
                            q.push(crate::DrawTri {
                                a: i0.into(),
                                b: o0.into(),
                                c: o1.into(),
                                color: col,
                                add: false,
                                material: None,
                                uv: None,
                                frame,
                            });
                            q.push(crate::DrawTri {
                                a: i0.into(),
                                b: o1.into(),
                                c: i1.into(),
                                color: col,
                                add: false,
                                material: None,
                                uv: None,
                                frame,
                            });
                        }
                        Ok(())
                    },
                ) {
                    let _ = t.set("disc", f);
                }
            }
            // ---- screen space -------------------------------------
            // One count across rects, circles and text, so the frame's screen
            // draws composite in the order the script made them.
            let draw_seq: Rc<std::cell::Cell<u64>> = Rc::default();
            // `draw.rect(x, y, w, h, r,g,b[,a][,radius])` — a filled
            // rectangle in pixels, and `draw.rectOutline(..., [thickness])`
            // its hollow twin. The pixels are `input.mouse()`'s, so an RTS
            // marquee is the two corners you dragged between — the 3D line
            // version of the same box has to be projected onto a ground
            // plane, which fights the camera angle and misses anything the
            // plane doesn't pass through.
            for (name, outline_default) in [("rect", 0.0f32), ("rectOutline", 2.0f32)] {
                let q = draw_rects.clone();
                let seq = draw_seq.clone();
                type RectArgs =
                    (f32, f32, f32, f32, f32, f32, f32, Option<f32>, Option<f32>);
                if let Ok(f) = lua.create_function(
                    move |_, (x, y, w, h, r, g, b, a, extra): RectArgs| {
                        // `extra` is the corner radius on a fill, the border
                        // thickness on an outline — the one number each wants.
                        let (outline, radius) = if outline_default > 0.0 {
                            (extra.unwrap_or(outline_default).max(0.0), 0.0)
                        } else {
                            (0.0, extra.unwrap_or(0.0).max(0.0))
                        };
                        seq.set(seq.get() + 1);
                        q.borrow_mut().push(crate::DrawRect {
                            seq: seq.get(),
                            rect: [x, y, w, h],
                            color: [r, g, b, a.unwrap_or(1.0)],
                            outline,
                            radius,
                        });
                        Ok(())
                    },
                ) {
                    let _ = t.set(name, f);
                }
            }
            // `draw.circle(x, y, radius, r,g,b[,a])` and its outline twin —
            // a rect with a corner radius of half its side is a circle to
            // the UI quad shader, so a debug ring, a minimap blip or a
            // reticle costs nothing new. `x, y` is the centre, which is what
            // anyone drawing a circle has in hand.
            for (name, outline_default) in [("circle", 0.0f32), ("circleOutline", 2.0f32)] {
                let q = draw_rects.clone();
                let seq = draw_seq.clone();
                type CircleArgs = (f32, f32, f32, f32, f32, f32, Option<f32>, Option<f32>);
                if let Ok(f) = lua.create_function(
                    move |_, (x, y, rad, r, g, b, a, extra): CircleArgs| {
                        let rad = rad.max(0.0);
                        let outline = if outline_default > 0.0 {
                            extra.unwrap_or(outline_default).max(0.0)
                        } else {
                            0.0
                        };
                        seq.set(seq.get() + 1);
                        q.borrow_mut().push(crate::DrawRect {
                            seq: seq.get(),
                            rect: [x - rad, y - rad, rad * 2.0, rad * 2.0],
                            color: [r, g, b, a.unwrap_or(1.0)],
                            outline,
                            radius: rad,
                        });
                        Ok(())
                    },
                ) {
                    let _ = t.set(name, f);
                }
            }
            // `draw.text(x, y, s, size, r,g,b[,a][,align])` — a string on
            // the screen without building a UI tree: a damage number, a
            // frame-time readout, the count under a selection box. The
            // renderer measures and lays out the glyphs (the same font
            // stack `ui.make` uses), so a script never has to know how wide
            // an 'm' is. `align` is "left" (default) | "center" | "right",
            // and x is that edge.
            {
                let q = draw_texts.clone();
                let seq = draw_seq.clone();
                type TextArgs = (
                    f32,
                    f32,
                    String,
                    Option<f32>,
                    Option<f32>,
                    Option<f32>,
                    Option<f32>,
                    Option<f32>,
                    Option<String>,
                    Option<String>,
                );
                if let Ok(f) = lua.create_function(
                    move |_, (x, y, s, size, r, g, b, a, align, font): TextArgs| {
                        seq.set(seq.get() + 1);
                        q.borrow_mut().push(crate::DrawText {
                            seq: seq.get(),
                            pos: [x, y],
                            text: s,
                            size: size.unwrap_or(16.0).max(1.0),
                            color: [
                                r.unwrap_or(1.0),
                                g.unwrap_or(1.0),
                                b.unwrap_or(1.0),
                                a.unwrap_or(1.0),
                            ],
                            align: match align.as_deref() {
                                Some("center") | Some("centre") => 1,
                                Some("right") => 2,
                                _ => 0,
                            },
                            // Absent = the project's UI font, which is the
                            // answer a game wants often enough that naming
                            // it here should be the exception.
                            font: font.unwrap_or_default(),
                        });
                        Ok(())
                    },
                ) {
                    let _ = t.set("text", f);
                }
            }
            let _ = lua.globals().set("draw", t);
        }
    }

    DrawCells {
        draw_lines,
        native_lines,
        draw_tris,
        draw_quads,
        draw_rects,
        draw_texts,
    }
}

/// `draw.quad`'s argument list: the texture, twelve corner numbers, a colour
/// with optional alpha, and an optional UV rectangle. Read by position so a
/// missing corner number is named, not silently zero.
#[allow(clippy::type_complexity)]
/// `draw.quad`'s arguments, read off the call.
struct QuadArgs {
    texture: String,
    c: [f64; 12],
    r: f32,
    g: f32,
    b: f32,
    a: Option<f32>,
    u0: Option<f32>,
    v0: Option<f32>,
    u1: Option<f32>,
    v1: Option<f32>,
    opts: DrawOpts,
}

fn quad_args(args: mlua::MultiValue) -> mlua::Result<QuadArgs> {
    let mut it = args.into_iter();
    let texture = match it.next() {
        Some(mlua::Value::String(s)) => s.to_str()?.to_string(),
        other => {
            return Err(mlua::Error::runtime(format!(
                "draw.quad: the first argument is the texture path, got {}",
                other.map(|v| v.type_name()).unwrap_or("nothing")
            )));
        }
    };
    let mut c = [0.0; 12];
    for (i, slot) in c.iter_mut().enumerate() {
        *slot = draw_num(it.next(), "draw.quad", i)?;
    }
    let r = draw_num(it.next(), "draw.quad", 12)? as f32;
    let g = draw_num(it.next(), "draw.quad", 13)? as f32;
    let b = draw_num(it.next(), "draw.quad", 14)? as f32;
    let (rest, opts) = draw_tail(it, "draw.quad", true)?;
    // A material draws its own pictures: a path here would be ignored, and
    // an ignored argument reads as a bug in the material.
    if opts.material.is_some() && !texture.is_empty() {
        return Err(mlua::Error::runtime(format!(
            "draw.quad: a quad drawn with a material shows the material's own textures; pass \"\" for the texture, not \"{texture}\""
        )));
    }
    let at = |i: usize| rest.get(i).copied().flatten();
    Ok(QuadArgs { texture, c, r, g, b, a: at(0), u0: at(1), v0: at(2), u1: at(3), v1: at(4), opts })
}

/// What a draw call's options table asked for.
#[derive(Clone, Debug, Default)]
struct DrawOpts {
    add: bool,
    wrap: bool,
    /// The project material it is drawn with (`material = "Lava"`).
    material: Option<String>,
    /// A triangle's three texture coordinates (`uv = {u1,v1, u2,v2, u3,v3}`).
    uv: Option<[[f32; 2]; 3]>,
}

/// The `i`th required number of a draw call: corners first, then `r, g, b`.
fn draw_num(v: Option<mlua::Value>, call: &str, i: usize) -> mlua::Result<f64> {
    let what = match i {
        0..=11 => format!("corner {} {}", i / 3, ["x", "y", "z"][i % 3]),
        12 => "r".into(),
        13 => "g".into(),
        _ => "b".into(),
    };
    match v {
        Some(mlua::Value::Number(n)) => Ok(n),
        Some(mlua::Value::Integer(n)) => Ok(n as f64),
        other => Err(mlua::Error::runtime(format!(
            "{call}: {what} must be a number, got {}",
            other.map(|v| v.type_name()).unwrap_or("nothing")
        ))),
    }
}

/// The optional end of a draw call: numbers (`a`, then for a quad
/// `u0, v0, u1, v1`), then an options table. Options are read by name, and a
/// name the call does not know is an error rather than a silent no-op.
fn draw_tail(
    it: impl Iterator<Item = mlua::Value>,
    call: &str,
    quad: bool,
) -> mlua::Result<(Vec<Option<f32>>, DrawOpts)> {
    const NAMES: [&str; 5] = ["a", "u0", "v0", "u1", "v1"];
    let most = if quad { 5 } else { 1 };
    let mut nums = Vec::new();
    let mut opts = DrawOpts::default();
    let mut table_seen = false;
    // Which of `blend` and `wrap` the table named, so a material beside
    // either is refused whatever order the keys come out in.
    let mut styled: Option<&str> = None;
    for v in it {
        if table_seen {
            return Err(mlua::Error::runtime(format!(
                "{call}: the options table is the last argument"
            )));
        }
        match v {
            mlua::Value::Number(n) if nums.len() < most => nums.push(Some(n as f32)),
            mlua::Value::Integer(n) if nums.len() < most => nums.push(Some(n as f32)),
            mlua::Value::Table(t) => {
                table_seen = true;
                for pair in t.pairs::<mlua::Value, mlua::Value>() {
                    let (k, v) = pair?;
                    let key = match &k {
                        mlua::Value::String(s) => s.to_str()?.to_string(),
                        _ => {
                            return Err(mlua::Error::runtime(format!(
                                "{call}: options are named, as in {{ blend = \"add\" }}"
                            )));
                        }
                    };
                    match (key.as_str(), v) {
                        ("blend", mlua::Value::String(s)) => match &*s.to_str()? {
                            "add" => (opts.add, styled) = (true, Some("blend")),
                            "alpha" => (opts.add, styled) = (false, Some("blend")),
                            other => {
                                return Err(mlua::Error::runtime(format!(
                                    "{call}: blend is \"alpha\" or \"add\", got \"{other}\""
                                )));
                            }
                        },
                        ("wrap", mlua::Value::Boolean(b)) if quad => (opts.wrap, styled) = (b, Some("wrap")),
                        ("material", mlua::Value::String(s)) => {
                            let name = s.to_str()?.trim().to_string();
                            if name.is_empty() {
                                return Err(mlua::Error::runtime(format!(
                                    "{call}: material is a project material's name or path, as in {{ material = \"Lava\" }}"
                                )));
                            }
                            opts.material = Some(name);
                        }
                        ("uv", mlua::Value::Table(uv)) if !quad => {
                            let n: Vec<f32> = uv.sequence_values::<f32>().collect::<mlua::Result<_>>().map_err(|_| {
                                mlua::Error::runtime(format!("{call}: uv is six numbers, u and v for each corner"))
                            })?;
                            let [u1, v1, u2, v2, u3, v3] = n[..] else {
                                return Err(mlua::Error::runtime(format!(
                                    "{call}: uv is six numbers, u and v for each corner, got {}",
                                    n.len()
                                )));
                            };
                            opts.uv = Some([[u1, v1], [u2, v2], [u3, v3]]);
                        }
                        (k, v) if matches!(k, "blend" | "material") || (k == "wrap" && quad) || (k == "uv" && !quad) => {
                            return Err(mlua::Error::runtime(format!(
                                "{call}: {key} cannot be a {}",
                                v.type_name()
                            )));
                        }
                        _ => {
                            let known = if quad { "blend, wrap, material" } else { "blend, material, uv" };
                            return Err(mlua::Error::runtime(format!(
                                "{call}: no option called {key} (it takes {known})"
                            )));
                        }
                    }
                }
            }
            mlua::Value::Nil if nums.len() < most => nums.push(None),
            // Past the last number, anything but the options table is
            // ignored, as it always was.
            _ if nums.len() >= most => {}
            other => {
                return Err(mlua::Error::runtime(format!(
                    "{call}: {} must be a number, got {}",
                    NAMES[nums.len()],
                    other.type_name()
                )));
            }
        }
    }
    if let (Some(what), Some(_)) = (styled, &opts.material) {
        return Err(mlua::Error::runtime(format!(
            "{call}: {what} does not go with material: the material says how it is drawn"
        )));
    }
    if opts.uv.is_some() && opts.material.is_none() {
        return Err(mlua::Error::runtime(format!(
            "{call}: uv goes with material; a plain triangle has no picture to map"
        )));
    }
    Ok((nums, opts))
}

/// What [`install_node_queues`] hands back to the host.
struct NodeQueueCells {
    spawn_requests: Rc<RefCell<Vec<crate::SpawnRequest>>>,
    create_requests: Rc<RefCell<Vec<crate::CreateRequest>>>,
    destroy_queue: Rc<RefCell<Vec<u32>>>,
}

/// `spawn`, `createNode` and `destroy`: the node requests the driver applies after the pass.
fn install_node_queues(lua: &Lua) -> NodeQueueCells {
    // `spawn(prefab [, pos [, fn]])` — queue a prefab instance. The driver
    // spawns the subtree after this pass (physics/animators/scripts wire up
    // automatically); the optional callback receives the new root's handle
    // right after it exists — the "configure what I just spawned" hook:
    //   spawn("bullet", node.pos + dir, function(b) b.vx = dir.x * 40 end)
    let spawn_requests: Rc<RefCell<Vec<crate::SpawnRequest>>> =
        Rc::new(RefCell::new(Vec::new()));
    {
        let q = spawn_requests.clone();
        if let Ok(f) = lua.create_function(
            move |lua, (name, a, b, c): (String, Value, Value, Value)| {
                let (mut pos, mut cb) = (None, None);
                for v in [a, b] {
                    match v {
                        Value::Nil => {}
                        Value::Function(f) => cb = Some(lua.create_registry_value(f)?),
                        other => match crate::math_api::vec3_of(&other) {
                            Some(p) => pos = Some([p.x, p.y, p.z]),
                            None => {
                                return Err(mlua::Error::runtime(
                                    "spawn(prefab [, pos [, fn]]): pos must be a vec3/node and fn a function",
                                ))
                            }
                        },
                    }
                }
                // Optional 4th arg: a parent node — the spawned subtree
                // lands under it (still at the world `pos`) — or an options
                // table, `{ parent = node, body = false }`. `body = false`
                // leaves the prefab's bodies and colliders out: a display
                // copy of a part, which costs physics nothing.
                let (mut parent, mut bodies) = (None, true);
                if let Value::Table(t) = &c {
                    match t.raw_get::<u32>("__id") {
                        Ok(id) => parent = Some(id),
                        Err(_) => {
                            parent = match t.raw_get::<Value>("parent")? {
                                Value::Table(p) => p.raw_get::<u32>("__id").ok(),
                                _ => None,
                            };
                            match t.raw_get::<Value>("body")? {
                                Value::Nil => {}
                                Value::Boolean(b) => bodies = b,
                                _ => {
                                    return Err(mlua::Error::runtime(
                                        "spawn(prefab, pos, fn, { body = false }): body must be true or false",
                                    ))
                                }
                            }
                        }
                    }
                }
                let handle = crate::api::deferred_handle(lua, "spawn", &name)?;
                q.borrow_mut().push(crate::SpawnRequest { prefab: name, pos, cb, parent, bodies });
                Ok(handle)
            },
        ) {
            let _ = lua.globals().set("spawn", f);
        }
    }
    // `createNode(name [, parentNode] [, fn])` — queue a plain node (Empty
    // matter, identity transform). The driver creates it after this pass;
    // the callback receives its handle — combine with `setTerrain`/
    // `setCelestial`/`setPrimitive`/`setMaterial` to build content from
    // script (the editor-action construction kit):
    //   createNode("Oria", function(n) n:setTerrain(2); n.x = 500 end)
    let create_requests: Rc<RefCell<Vec<crate::CreateRequest>>> =
        Rc::new(RefCell::new(Vec::new()));
    {
        let q = create_requests.clone();
        if let Ok(f) = lua.create_function(
            move |lua, (name, a, b): (String, Value, Value)| {
                let (mut parent, mut cb) = (None, None);
                for v in [a, b] {
                    match v {
                        Value::Nil => {}
                        Value::Function(f) => cb = Some(lua.create_registry_value(f)?),
                        Value::Table(t) => match t.raw_get::<Option<u32>>("__id")? {
                            Some(id) => parent = Some(id),
                            None => {
                                return Err(mlua::Error::runtime(
                                    "createNode(name [, parent] [, fn]): parent must be a node handle",
                                ))
                            }
                        },
                        _ => {
                            return Err(mlua::Error::runtime(
                                "createNode(name [, parent] [, fn]): bad argument",
                            ))
                        }
                    }
                }
                let handle = crate::api::deferred_handle(lua, "createNode", &name)?;
                q.borrow_mut().push(crate::CreateRequest { name, parent, cb });
                Ok(handle)
            },
        ) {
            let _ = lua.globals().set("createNode", f);
        }
    }
    // `destroy(node)` — queue a node (and its whole subtree) for removal.
    // Also available as `node:destroy()` (installed with the handle API).
    let destroy_queue: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    {
        if let Ok(f) = lua.create_function(move |_, v: Value| match &v {
            // The handle's own `destroy`, so a handle whose node has gone is
            // refused in one place.
            Value::Table(t) if t.raw_get::<u32>("__id").is_ok() => t.get::<mlua::Function>("destroy")?.call::<()>(t.clone()),
            _ => Err(mlua::Error::runtime("destroy(node): pass a node or node handle")),
        }) {
            let _ = lua.globals().set("destroy", f);
        }
    }

    install_spawn_pacing(lua, &spawn_requests);
    NodeQueueCells {
        spawn_requests,
        create_requests,
        destroy_queue,
    }
}

/// How spawns are paced across frames: `spawnBudget`, `spawnPending` and
/// `spawnDone`. Held as state app data, shared by the globals and the host.
#[derive(Default)]
pub(crate) struct SpawnPacing {
    /// Milliseconds of spawning a frame, when a game set a budget.
    budget: std::cell::Cell<Option<f64>>,
    /// Spawns the engine has taken and not made yet.
    waiting: std::cell::Cell<usize>,
    /// `spawnDone` callbacks, called once nothing is left to spawn.
    done: RefCell<Vec<mlua::RegistryKey>>,
}

fn install_spawn_pacing(lua: &Lua, spawn_requests: &Rc<RefCell<Vec<crate::SpawnRequest>>>) {
    let pacing = Rc::new(SpawnPacing::default());
    lua.set_app_data(pacing.clone());
    // spawnBudget([ms]) — the milliseconds of a frame the engine spends making
    // spawned prefabs; the rest wait, in order, for the frames after, and
    // their callbacks run as they are made. nil (the default) makes every
    // spawn the frame it was asked for, as always. Clamped to 0.5..1000;
    // returns the budget it replaced (nil for none). With no argument it only
    // reads it.
    {
        let p = pacing.clone();
        if let Ok(f) = lua.create_function(move |_, v: mlua::MultiValue| {
            let prev = p.budget.get();
            if let Some(v) = v.into_iter().next() {
                match v {
                    Value::Nil => p.budget.set(None),
                    Value::Integer(n) => p.budget.set(Some((n as f64).clamp(0.5, 1000.0))),
                    Value::Number(n) if n.is_finite() => p.budget.set(Some(n.clamp(0.5, 1000.0))),
                    _ => return Err(mlua::Error::runtime("spawnBudget takes milliseconds or nil")),
                }
            }
            Ok(prev)
        }) {
            let _ = lua.globals().set("spawnBudget", f);
        }
    }
    // spawnPending() — how many spawns asked for have not been made yet.
    {
        let (p, q) = (pacing.clone(), spawn_requests.clone());
        if let Ok(f) = lua.create_function(move |_, ()| Ok(q.borrow().len() + p.waiting.get())) {
            let _ = lua.globals().set("spawnPending", f);
        }
    }
    // spawnDone(fn) — call fn once every spawn asked for so far has been made
    // and its callback run: the end of a big build spread over frames.
    {
        let p = pacing.clone();
        if let Ok(f) = lua.create_function(move |lua, f: mlua::Function| {
            let mut done = p.done.borrow_mut();
            if done.len() >= 256 {
                return Err(mlua::Error::runtime("spawnDone: 256 callbacks are already waiting"));
            }
            done.push(lua.create_registry_value(f)?);
            Ok(())
        }) {
            let _ = lua.globals().set("spawnDone", f);
        }
    }
}

impl ScriptHost {
    pub fn new() -> Self {
        let lua = Lua::new();
        // The two limits a script runs under, before it can run at all: how
        // long a pass may take (`budget`) and how much the state may hold. The
        // memory limit is Luau's; LuaJIT's allocator is not ours to bound, and
        // that build is on its way out.
        let budget = crate::budget::Budget::new();
        budget.install(&lua);
        // Before anything else touches the globals: make the documented Lua
        // surface the same on both VMs. No-op under LuaJIT.
        if let Err(e) = crate::vm::install_compat(&lua) {
            // A failure here means a shipped script loses a documented library
            // silently, which is the one outcome this migration promised not to
            // produce — so it is loud, and it is not recoverable by ignoring it.
            panic!("the {} compatibility layer failed to install: {e}", crate::vm::VM_NAME);
        }
        let logs: Rc<RefCell<Vec<ScriptLog>>> = Rc::new(RefCell::new(Vec::new()));
        // Lines `print`/`log` were refused this frame past the cap — see
        // `MAX_CONSOLE_LINES_PER_FRAME`; reported as one line at the drain.
        let dropped_lines: Rc<Cell<usize>> = Rc::new(Cell::new(0));
        install_console(&lua, &logs, &dropped_lines);
        let InputCells {
            input,
            input_sys,
            input_domain,
            mouse_lock,
            text_input,
            reserved_keys,
            input_sim,
        } = install_input(&lua, &logs);
        let profile: crate::SharedProfile = Rc::new(RefCell::new(Default::default()));
        // The collector's work inside each pass is counted in the frame's
        // `gc_ms`.
        budget.report_gc_to(&profile);
        // The scripts' copy of the scene: made before the queries, whose
        // `ignoreChildren` walks its children.
        let scene_mirror: Rc<RefCell<SceneMirror>> = Rc::default();
        let WorldQueryCells {
            net,
            colliders,
            hulls,
            sim_origin,
            layer_table,
        } = install_world_queries(&lua, &logs, &profile, &scene_mirror);
        // `water.*` — the engine floats
        // things; a game still decides what being wet means, and every one of
        // those decisions is the same question with a different answer.
        let water_volumes: Rc<RefCell<Vec<crate::water_api::WaterInfo>>> =
            Rc::new(RefCell::new(Vec::new()));
        let water_freeze: Rc<RefCell<Vec<(u32, bool)>>> = Rc::new(RefCell::new(Vec::new()));
        let water_declared: Rc<RefCell<Vec<floptle_core::water::DeclaredWater>>> = Rc::default();
        let water_surfaces = crate::water_api::SurfaceBook::default();
        let water_changed: Rc<RefCell<Vec<u32>>> = Rc::default();
        let water_sim_cmds: Rc<RefCell<Vec<floptle_core::water::SimCmd>>> = Rc::default();
        let water_exchanged: Rc<RefCell<std::collections::HashMap<u32, std::collections::BTreeMap<u16, f64>>>> = Rc::default();
        let water_filled: Rc<RefCell<std::collections::HashMap<u32, std::collections::BTreeMap<u16, f64>>>> = Rc::default();
        let water_splashes: Rc<RefCell<std::collections::VecDeque<floptle_physics::splash::Splash>>> = Rc::default();
        let water_wet: Rc<RefCell<(f64, HashMap<u32, f64>)>> = Rc::default();
        let water_slam: Rc<RefCell<HashMap<u32, f32>>> = Rc::default();
        let water_swells: Rc<RefCell<HashMap<u32, crate::water_api::NodeSwell>>> = Rc::default();
        let water_clock: Rc<std::cell::Cell<f64>> = Rc::default();
        let water_swell_writes: Rc<RefCell<crate::water_api::SwellWrites>> = Rc::default();
        let water_swell_binds: Rc<RefCell<HashMap<u32, crate::water_api::SwellSource>>> = Rc::default();
        let water_worlds: Rc<RefCell<std::collections::HashSet<String>>> = Rc::default();
        crate::water_api::install_water_api(
            &lua,
            crate::water_api::WaterShared {
                volumes: water_volumes.clone(),
                freeze: water_freeze.clone(),
                declared: water_declared.clone(),
                changed: water_changed.clone(),
                sim_cmds: water_sim_cmds.clone(),
                exchanged: water_exchanged.clone(),
                filled: water_filled.clone(),
                splashes: water_splashes.clone(),
                wet: water_wet.clone(),
                slam: water_slam.clone(),
                worlds: water_worlds.clone(),
                next_id: Rc::default(),
                colliders: colliders.clone(),
                sim_origin: sim_origin.clone(),
                surfaces: water_surfaces.clone(),
                swells: water_swells.clone(),
                clock: water_clock.clone(),
                swell_writes: water_swell_writes.clone(),
                swell_binds: water_swell_binds.clone(),
            },
        );

        // `scatter.*` — thousands of props from a seed. The
        // game keeps deciding what grows where; the engine draws them.
        let scatter_sources: crate::scatter_api::Sources = Rc::new(RefCell::new(Vec::new()));
        let scatter_next_id: Rc<std::cell::Cell<u32>> = Rc::new(std::cell::Cell::new(0));
        let scatter_owners = crate::scatter_api::Owners::default();
        let scatter_settled = crate::scatter_api::Settled::default();
        let scatter_interactors = crate::scatter_api::Interactors::default();
        let scatter_resettles = crate::scatter_api::Resettles::default();
        // The scripts' copy of the scene, made here rather than with the rest
        // of the handle layer below: a source that rides a node reads where
        // that node stands the moment it is created.
        crate::scatter_api::install_scatter_api(
            &lua,
            scatter_sources.clone(),
            scatter_owners.clone(),
            net.current.clone(),
            scatter_next_id.clone(),
            logs.clone(),
            scene_mirror.clone(),
            scatter_settled.clone(),
            scatter_interactors.clone(),
            scatter_resettles.clone(),
        );

        // `weather.*` — the wind every system is moved by.
        let weather = crate::weather_api::WeatherShared::default();
        crate::weather_api::install_weather_api(&lua, weather.clone());

        let gizmos = install_gizmos(&lua);
        let preloads: Rc<RefCell<crate::preload_api::Preloads>> = Rc::default();
        let writes: Rc<RefCell<crate::write_api::Writes>> = Rc::default();
        let paths = install_assets(&lua, &logs, preloads.clone(), writes.clone(), &profile);
        let project_root = paths.project.clone();
        let SceneCells {
            scene_request,
            scene_loaded,
            scene_name,
        } = install_scene(&lua, &net, &project_root);
        let UiCells {
            ui_focus,
            ui_focus_request,
            ui_drag,
            ui_bindings,
            ui_makes,
            ui_handlers,
            ui_listeners,
            ui_listener_checks,
            ui_frame_events,
            ui_hover,
            ui_active,
            ui_pointer_over,
            ui_scale,
        } = install_ui(&lua, &net);
        let spawn_effects = install_spawn_effect(&lua);
        let DrawCells {
            draw_lines,
            native_lines,
            draw_tris,
            draw_quads,
            draw_rects,
            draw_texts,
        } = install_draw(&lua, net.current.clone());
        let NodeQueueCells {
            spawn_requests,
            create_requests,
            destroy_queue,
        } = install_node_queues(&lua);
        // The cross-node / cross-script reference layer: a scene-graph mirror plus Lua
        // `node`/`script` handles and the `find`/`findScript` globals (see
        // `install_handle_api`). Shared (interior-mutable) with the handle closures.
        let shared = Shared {
            destroy_queue: destroy_queue.clone(),
            scene: scene_mirror,
            bodies: Rc::new(RefCell::new(HashMap::new())),
            ui_rects: Rc::new(RefCell::new(HashMap::new())),
            body_changes: Rc::new(RefCell::new(HashMap::new())),
            body_height_changes: Rc::new(RefCell::new(HashMap::new())),
            body_sleep_changes: Rc::new(RefCell::new(HashMap::new())),
            body_drop_changes: Rc::new(RefCell::new(HashMap::new())),
            body_snap_skips: Rc::new(RefCell::new(Default::default())),
            body_spin_changes: Rc::new(RefCell::new(HashMap::new())),
            snap_requests: Rc::new(RefCell::new(Default::default())),
            body_pos_changes: Rc::new(RefCell::new(HashMap::new())),
            carry: Rc::new(RefCell::new(HashMap::new())),
            sprite_draws: Rc::new(RefCell::new(HashMap::new())),
            shader_param_sets: Rc::new(RefCell::new(Vec::new())),
            shader_array_sets: Rc::new(RefCell::new(Vec::new())),
            shader_texture_sets: Rc::new(RefCell::new(Vec::new())),
            screen_shader_toggles: Rc::new(RefCell::new(Vec::new())),
            envs: Rc::new(RefCell::new(HashMap::new())),
            rebound: Rc::default(),
            model_changes: Rc::new(RefCell::new(HashMap::new())),
            material_changes: Rc::new(RefCell::new(HashMap::new())),
            visible_changes: Rc::new(RefCell::new(HashMap::new())),
            cast_shadow_changes: Rc::new(RefCell::new(HashMap::new())),
            enabled_changes: Rc::new(RefCell::new(HashMap::new())),
            children_changes: Rc::new(RefCell::new(HashMap::new())),
            persistent_changes: Rc::new(RefCell::new(HashMap::new())),
            layer_changes: Rc::new(RefCell::new(HashMap::new())),
            tag_changes: Rc::new(RefCell::new(HashMap::new())),
            name_changes: Rc::new(RefCell::new(HashMap::new())),
            layer_table: layer_table.clone(),
            ui_text_changes: Rc::new(RefCell::new(HashMap::new())),
            ui_style_changes: Rc::new(RefCell::new(HashMap::new())),
            ui_focus: ui_focus.clone(),
            component_changes: Rc::new(RefCell::new(HashMap::new())),
            component_colors: Rc::new(RefCell::new(HashMap::new())),
            component_strs: Rc::new(RefCell::new(HashMap::new())),
            rich_sets: Rc::new(RefCell::new(Vec::new())),
            anim_info: Rc::new(RefCell::new(HashMap::new())),
            bone_poses: Rc::default(),
            anim_commands: Rc::new(RefCell::new(Vec::new())),
            vfx_info: Rc::new(RefCell::new(HashMap::new())),
            vfx_commands: Rc::new(RefCell::new(Vec::new())),
            broken: Rc::new(RefCell::new(std::collections::HashSet::new())),
            broken_read_warned: Rc::new(RefCell::new(std::collections::HashSet::new())),
            find_scope_warned: Rc::new(RefCell::new(std::collections::HashSet::new())),
            miss_warned: Rc::new(RefCell::new(std::collections::HashSet::new())),
            logs: logs.clone(),
        };
        if let Err(e) = install_handle_api(&lua, &shared) {
            floptle_say::say_err!("[lua] failed to install the node/script reference API: {e}");
        }
        // Vector math: `vec3`/`vec2` value types + the `distance` global.
        if let Err(e) = crate::math_api::install(&lua) {
            floptle_say::say_err!("[lua] failed to install the vector math API: {e}");
        }
        // `perf.*` — a game reading its own frame cost. Off by
        // default and free while off, so this costs nothing but the table.
        // The script sampler shares the interrupt with the pass budget.
        let sampler = crate::sampler::Sampler::new(profile.clone());
        crate::sampler::install(&lua, &budget, &sampler);
        if let Err(e) = crate::perf_api::install(&lua, &profile, &sampler) {
            floptle_say::say_err!("[lua] failed to install the perf API: {e}");
        }
        // `access.*` + `caption(...)` — the accessibility surface a game offers
        // its players.
        let access: crate::access_api::SharedAccess =
            Rc::new(RefCell::new(floptle_core::access::Accessibility::default()));
        let caption_queue: crate::access_api::CaptionQueue = Rc::new(RefCell::new(Vec::new()));
        if let Err(e) = crate::access_api::install(&lua, &access, &caption_queue) {
            floptle_say::say_err!("[lua] failed to install the access API: {e}");
        }
        // `app.*` — the settings a game offers a player, and the one thing every
        // main menu needs: quit.
        let app_info: crate::app_api::SharedAppInfo = Rc::new(RefCell::new(Default::default()));
        let app_requests: crate::app_api::SharedAppRequests =
            Rc::new(RefCell::new(Default::default()));
        if let Err(e) = crate::app_api::install(&lua, &app_info, &app_requests) {
            floptle_say::say_err!("[lua] failed to install the app API: {e}");
        }
        // `app.dataPath()`: the folder `user://` is, for a game to show
        // "your files are in …". A page has no folder a player can open.
        if let Ok(app) = lua.globals().get::<Table>("app") {
            let pp = paths.clone();
            let _ = lua
                .create_function(move |lua, ()| {
                    #[cfg(target_arch = "wasm32")]
                    {
                        let _ = (&pp, lua);
                        Ok(Value::Nil)
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let dir = pp.user_dir();
                        let dir = std::path::absolute(&dir).unwrap_or(dir);
                        Ok(Value::String(lua.create_string(dir.to_string_lossy().as_bytes())?))
                    }
                })
                .and_then(|f| app.set("dataPath", f));
        }
        // The `audio` API (one-shots, sound handles, mixer tracks) + `node:sound()`.
        // Must come after the handle API: it extends the node methods table.
        let audio_bridges = crate::audio_api::AudioBridges {
            commands: Rc::new(RefCell::new(Vec::new())),
            info: Rc::new(RefCell::new(crate::AudioInfo::default())),
            next_handle: Rc::new(RefCell::new(0)),
        };
        if let Err(e) = crate::audio_api::install_audio_api(&lua, &audio_bridges) {
            floptle_say::say_err!("[lua] failed to install the audio API: {e}");
        }
        if let Err(e) = crate::preload_api::install_audio(&lua, preloads.clone()) {
            floptle_say::say_err!("[lua] failed to install audio.preload: {e}");
        }
        // The `net.*` API (docs/multiplayer.md §8): command queue out,
        // session state in, `net.on` handler registry, `net.rewind` (§7).
        let synced_stores: Rc<RefCell<HashMap<(u32, String), Table>>> =
            Rc::new(RefCell::new(HashMap::new()));
        // `http.*` / `json.*` / `openUrl` (proposal §4): requests run on worker
        // threads, replies are delivered in the frame pass on this thread.
        let http: Rc<RefCell<crate::http_api::HttpState>> =
            Rc::new(RefCell::new(crate::http_api::HttpState::new()));
        let http_in_fixed: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
        crate::http_api::install_http_api(
            &lua,
            http.clone(),
            logs.clone(),
            http_in_fixed.clone(),
        );
        // The script whose load or hook is running, as `charge_memory_to`
        // sets it: who made a mesh or a texture (`perf.resources`).
        let running_script: Rc<RefCell<String>> = Rc::default();
        let textures: Rc<RefCell<crate::texture_api::TextureLoads>> = Rc::default();
        textures.borrow_mut().running = crate::mesh_api::Maker::new(running_script.clone(), &lua);
        if let Err(e) =
            crate::texture_api::install(&lua, textures.clone(), http.clone(), logs.clone(), http_in_fixed.clone())
        {
            floptle_say::say_err!("[lua] failed to install the runtime texture API: {e}");
        }
        // `image.*`: pictures a script draws, uploaded through the same book.
        {
            let pp = paths.clone();
            let read: crate::image_api::ReadFile = Rc::new(move |path: &str| read_project_bytes(&pp, path, "img:text"));
            if let Err(e) = crate::image_api::install(&lua, crate::image_api::ImageHost::new(textures.clone(), read)) {
                floptle_say::say_err!("[lua] failed to install the image API: {e}");
            }
        }
        let meshes: Rc<RefCell<crate::mesh_api::MeshBook>> = Rc::default();
        meshes.borrow_mut().running = crate::mesh_api::Maker::new(running_script.clone(), &lua);
        if let Err(e) = crate::mesh_api::install(&lua, meshes.clone()) {
            floptle_say::say_err!("[lua] failed to install the runtime mesh API: {e}");
        }
        let cloud: crate::cloud_api::CloudState = Rc::default();
        let fetcher = crate::texture_api::Fetcher {
            book: textures.clone(),
            http: http.clone(),
            logs: logs.clone(),
            in_fixed: http_in_fixed.clone(),
        };
        if let Err(e) = crate::cloud_api::install(&lua, cloud.clone(), fetcher.clone()) {
            floptle_say::say_err!("[lua] failed to install the cloud API: {e}");
        }
        // `account.*`: the same worker-thread + frame-pass
        // shape, against fopull.com only, with the token kept in Rust.
        let account: Rc<RefCell<crate::account_api::AccountState>> =
            Rc::new(RefCell::new(crate::account_api::AccountState::new()));
        crate::account_api::install_account_api(
            &lua,
            account.clone(),
            logs.clone(),
            http_in_fixed.clone(),
        );
        // `steam.*` — always installed (`steam.available()` must always be
        // callable), backed by `NullPlatform` until a caller opts a session
        // into a real backend via `set_platform`.
        let platform: crate::steam_api::SharedPlatform =
            Rc::new(RefCell::new(Rc::new(floptle_services::NullPlatform) as Rc<dyn floptle_services::Platform>));
        let steam_state: Rc<RefCell<crate::steam_api::SteamState>> =
            Rc::new(RefCell::new(crate::steam_api::SteamState::default()));
        if let Err(e) =
            crate::steam_api::install_steam_api(&lua, platform.clone(), steam_state.clone())
        {
            floptle_say::say_err!("[lua] failed to install the steam API: {e}");
        }

        // The rollback `replaying` flag (§4) — shared so `net.replaying()` can
        // answer it, which is the escape hatch for any cosmetic the engine's
        // queue gating can't see (a script writing a material, say).
        let replaying: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
        // The `voice.*` API — proximity voice chat. Same
        // queue-drain shape as `net.*`.
        let voice = crate::voice_api::SharedVoice::new(logs.clone());
        if let Err(e) = crate::voice_api::install_voice_api(&lua, &voice) {
            floptle_say::say_err!("[lua] failed to install the voice API: {e}");
        }
        if let Err(e) = crate::net_api::install_net_api(
            &lua,
            &net,
            &hulls,
            &sim_origin,
            &synced_stores,
            &replaying,
            // `net.findSessions` searches the directory as the game, over
            // `http.get`'s own path — the same key and the same Play-only rule
            // as `cloud.*`.
            cloud.clone(),
            fetcher,
        ) {
            floptle_say::say_err!("[lua] failed to install the net API: {e}");
        }
        // The `terrain.*` API (Terrain 2.0 P6): writes queue TerrainOps the editor
        // drains after the script pass; reads run against the lent colliders.
        let terrain_ops: Rc<RefCell<Vec<crate::terrain_api::TerrainOp>>> =
            Rc::new(RefCell::new(Vec::new()));
        let terrain_generates: Rc<RefCell<Vec<(u32, floptle_field::procgen::PlanetFill)>>> =
            Rc::new(RefCell::new(Vec::new()));
        // Save-slot terrain persistence (G2): the game sets terrain.saveDir(path)
        // and the residency streamer prefers/writes player-edited fields there.
        let terrain_save_dir: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let terrain_warm: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let terrain_lod_anchor: Rc<RefCell<Option<crate::terrain_api::LodAnchor>>> = Rc::new(RefCell::new(None));
        let terrain_edit_budget: Rc<std::cell::Cell<Option<f64>>> = Rc::default();
        let terrain_flush: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
        let terrain_busy: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
        // Until the engine says otherwise, the slot counts as in use: a host
        // that never publishes keeps the old, cautious refusal.
        let terrain_save_dir_in_use: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(true));
        let terrain_yields: Rc<RefCell<Vec<crate::terrain_api::TerrainYield>>> =
            Rc::new(RefCell::new(Vec::new()));
        let terrain_op_id: Rc<std::cell::Cell<u64>> = Rc::new(std::cell::Cell::new(0));
        let terrain_planet: Rc<RefCell<crate::terrain_api::PlanetQueries>> = Rc::default();
        let terrain_queued: Rc<std::cell::Cell<usize>> = Rc::default();
        let terrain_generator = Rc::new(std::cell::Cell::new(floptle_field::procgen::GENERATOR_VERSION));
        let terrain_impostors: crate::terrain_api::ImpostorCalls = Rc::default();
        let terrain_water_levels: crate::terrain_api::WaterLevelCalls = Rc::default();
        let terrain_unmade: Rc<RefCell<Vec<crate::terrain_api::UnmadeRegion>>> = Rc::default();
        let terrain_view: crate::terrain_api::TerrainViewShares = Rc::default();
        let terrain_dropped: Rc<std::cell::Cell<u64>> = Rc::default();
        let terrain_edit_feed: Rc<RefCell<crate::terrain_api::EditFeed>> = Rc::default();
        let terrain_prepare: crate::terrain_api::PrepareCalls = Rc::default();
        let terrain_copies: crate::terrain_api::TerrainCopies = Rc::default();
        crate::terrain_api::install_terrain_api(
            &lua,
            terrain_ops.clone(),
            terrain_generates.clone(),
            colliders.clone(),
            logs.clone(),
            crate::terrain_api::TerrainStreamShared {
                save_dir: terrain_save_dir.clone(),
                lod_anchor: terrain_lod_anchor.clone(),
                edit_budget: terrain_edit_budget.clone(),
                warm: terrain_warm.clone(),
                flush: terrain_flush.clone(),
                busy: terrain_busy.clone(),
                save_dir_in_use: terrain_save_dir_in_use.clone(),
                unmade: terrain_unmade.clone(),
                view: terrain_view.clone(),
                prepare: terrain_prepare.clone(),
                paths: paths.clone(),
                copies: terrain_copies.clone(),
            },
            crate::terrain_api::TerrainReceipts {
                yields: terrain_yields.clone(),
                next_op_id: terrain_op_id.clone(),
                planet: terrain_planet.clone(),
                queued: terrain_queued.clone(),
                generator: terrain_generator.clone(),
                impostors: terrain_impostors.clone(),
                water_levels: terrain_water_levels.clone(),
                dropped: terrain_dropped.clone(),
                edits: terrain_edit_feed.clone(),
            },
        );
        let terrain_slots: Rc<RefCell<crate::terrain_slot_api::SlotMaterials>> = Rc::default();
        if let Err(e) = crate::terrain_slot_api::install(&lua, terrain_slots.clone()) {
            floptle_say::say_err!("[lua] failed to install terrain slot materials: {e}");
        }
        let terrain_stats: Rc<RefCell<crate::terrain_stats_api::Counted>> = Rc::default();
        if let Err(e) = crate::terrain_stats_api::install(&lua, terrain_stats.clone()) {
            floptle_say::say_err!("[lua] failed to install terrain.stats: {e}");
        }
        let terrain_chunks: Rc<RefCell<crate::terrain_chunk_api::ChunkCalls>> = Rc::default();
        if let Err(e) = crate::terrain_chunk_api::install(&lua, terrain_chunks.clone()) {
            floptle_say::say_err!("[lua] failed to install terrain.chunkInfo: {e}");
        }
        let memcats: Rc<RefCell<HashMap<String, u8>>> = Rc::default();
        if let Err(e) = crate::perf_api::install_script_memory(&lua, memcats.clone()) {
            floptle_say::say_err!("[lua] failed to install perf.scriptMemory: {e}");
        }
        if let Err(e) = crate::perf_api::install_resources(&lua, meshes.clone(), textures.clone()) {
            floptle_say::say_err!("[lua] failed to install perf.resources: {e}");
        }
        let particle_budget: Rc<std::cell::Cell<Option<u32>>> = Rc::default();
        if let Err(e) = crate::particles_api::install(&lua, particle_budget.clone()) {
            floptle_say::say_err!("[lua] failed to install particles: {e}");
        }
        // `decals.*`: marks laid on the static colliders lent for the pass.
        let decals: Rc<RefCell<crate::decal_api::DecalStore>> = Rc::default();
        if let Err(e) = crate::decal_api::install_decal_api(
            &lua,
            crate::decal_api::DecalShared {
                store: decals.clone(),
                colliders: colliders.clone(),
                sim_origin: sim_origin.clone(),
                layers: layer_table.clone(),
                logs: logs.clone(),
                profile: profile.clone(),
            },
        ) {
            floptle_say::say_err!("[lua] failed to install the decals API: {e}");
        }
        // The `save.*` persistent store (roadmap A2).
        let save_state: Rc<RefCell<crate::save_api::SaveState>> =
            Rc::new(RefCell::new(crate::save_api::SaveState::default()));
        crate::save_api::install_save_api(&lua, save_state.clone(), paths.clone(), logs.clone());
        // The `after`/`every`/`tween` scheduler (roadmap A4).
        let sched: Rc<RefCell<crate::sched_api::SchedState>> =
            Rc::new(RefCell::new(crate::sched_api::SchedState::default()));
        crate::sched_api::install_sched_api(&lua, sched.clone());
        // `script.sleep/wake/setRate`: instances the engine stops calling.
        let sleepers: Rc<RefCell<crate::sleep_api::Sleepers>> = Rc::default();
        let script_clock: Rc<std::cell::Cell<f64>> = Rc::default();
        if let Err(e) = crate::sleep_api::install_sleep_api(
            &lua,
            sleepers.clone(),
            net.current.clone(),
            script_clock.clone(),
            logs.clone(),
        ) {
            floptle_say::say_err!("[lua] failed to install the script API: {e}");
        }
        // `script.errors()`: what went wrong in the scripts, for the game's
        // own console in a build that has no editor beside it.
        let error_digest: crate::errors_api::SharedErrorDigest = Rc::default();
        if let Err(e) = crate::errors_api::install(&lua, error_digest.clone()) {
            floptle_say::say_err!("[lua] failed to install script.errors: {e}");
        }
        // `stream.*`: the region streaming's requests and what it published.
        let stream: crate::SharedStream = Rc::default();
        if let Err(e) = crate::stream_api::install(&lua, stream.clone(), shared.scene.clone()) {
            floptle_say::say_err!("[lua] failed to install the stream API: {e}");
        }
        // `script.generation(kind)`: a number that moves whenever
        // `findScripts(kind)` could answer differently, so a game that asks
        // for the same list every frame can keep it until it does.
        {
            let scene = shared.scene.clone();
            let generation = lua.create_function(move |_, kind: String| {
                let s = scene.borrow();
                let canonical = match crate::match_kind(s.by_kind.keys().map(String::as_str), &kind) {
                    crate::KindMatch::One(k) => k,
                    _ => kind,
                };
                Ok(s.kind_generation(&canonical))
            });
            match (lua.globals().get::<mlua::Table>("script"), generation) {
                (Ok(t), Ok(f)) => {
                    let _ = t.set("generation", f);
                }
                _ => floptle_say::say_err!("[lua] failed to install script.generation"),
            }
        }
        // The `space.*` orbital readouts (solar demo S2).
        let space_info: Rc<RefCell<crate::space_api::SpaceInfo>> =
            Rc::new(RefCell::new(crate::space_api::SpaceInfo::default()));
        let warp_request: Rc<RefCell<Option<f64>>> = Rc::new(RefCell::new(None));
        crate::space_api::install_space_api(&lua, space_info.clone(), warp_request.clone());
        // `space.belt`: rocks on `space.beltOrbits` rows (see the file).
        if let Err(e) = lua.load(include_str!("belt_sugar.lua")).set_name("=space.belt").exec() {
            floptle_say::say_err!("[lua] failed to install space.belt: {e}");
        }
        // The `nav.*` pathfinding surface, reading whatever navmesh the open
        // scene baked. Empty until one is loaded, which is the ordinary state
        // of a project that has not made one.
        let nav_mesh: crate::nav_api::NavShared = Rc::new(RefCell::new(None));
        let nav_agents: crate::nav_api::AgentsShared = Rc::new(RefCell::new(Default::default()));
        // `nav.rebake` cannot act here: re-measuring a box needs the world's
        // triangles, which only the editor has. It queues, like `spawn`.
        let nav_rebakes: Rc<RefCell<Vec<crate::NavRebakeRequest>>> = Rc::new(RefCell::new(Vec::new()));
        crate::nav_api::install_nav_api(
            &lua,
            nav_mesh.clone(),
            nav_agents.clone(),
            shared.scene.clone(),
            nav_rebakes.clone(),
        );
        // The `physics.*` sim controls: pause/resume the whole physics step
        // while scripts keep running (loading screens, cutscenes, pause menus).
        let physics_pause_request: Rc<RefCell<Option<bool>>> = Rc::new(RefCell::new(None));
        let ignore_pairs: crate::IgnorePairs = Rc::default();
        let physics_paused: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
        let frame_step_request: Rc<std::cell::Cell<u32>> = Rc::new(std::cell::Cell::new(0));
        {
            let t = lua.create_table().expect("physics table");
            let req = physics_pause_request.clone();
            let f = lua
                .create_function(move |_, on: bool| {
                    *req.borrow_mut() = Some(on);
                    Ok(())
                })
                .expect("physics.pause");
            t.set("pause", f).expect("physics.pause");
            let mirror = physics_paused.clone();
            let f = lua
                .create_function(move |_, ()| Ok(mirror.get()))
                .expect("physics.isPaused");
            t.set("isPaused", f).expect("physics.isPaused");
            // `physics.step([n])` — frame-step the whole gameplay tick, the same thing
            // the editor's ⏭ button does, so a game can build its own training-mode
            // stepper. Freezing first is implied: advancing one frame while running
            // isn't a thing. Call it from `update` (the frame pass still runs while the
            // tick is frozen); a `fixedUpdate` caller would never get a second turn.
            let steps = frame_step_request.clone();
            let f = lua
                .create_function(move |_, n: Option<u32>| {
                    let n = n.unwrap_or(1).min(600);
                    steps.set(steps.get().saturating_add(n));
                    Ok(())
                })
                .expect("physics.step");
            t.set("step", f).expect("physics.step");
            // `physics.ignorePair(a, b [, seconds])`: two nodes pass through each
            // other, each a dynamic body or any node of an assembly (which
            // stands for the whole assembly). For good without `seconds`; 0
            // lifts it. Applied at the next tick's physics step.
            let pairs = ignore_pairs.clone();
            let f = lua
                .create_function(move |_, (a, b, secs): (mlua::Value, mlua::Value, Option<f32>)| {
                    let (Some(a), Some(b)) = (crate::env::node_id_of(&a), crate::env::node_id_of(&b)) else {
                        return Err(mlua::Error::runtime("physics.ignorePair(a, b [, seconds]): a and b must be nodes"));
                    };
                    if secs.is_some_and(|s| s.is_nan()) {
                        return Err(mlua::Error::runtime("physics.ignorePair: seconds is NaN"));
                    }
                    pairs.borrow_mut().push((a, b, secs));
                    Ok(())
                })
                .expect("physics.ignorePair");
            t.set("ignorePair", f).expect("physics.ignorePair");
            lua.globals().set("physics", t).expect("physics global");
        }
        // The `assembly.*` API: compound-vessel forces/splits out, per-frame
        // assembly mirror in (SC1 ship physics surface).
        let assembly_info: Rc<RefCell<HashMap<u32, crate::assembly_api::AssemblyInfo>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let assembly_impacts: Rc<
            RefCell<HashMap<u32, Vec<crate::assembly_api::AssemblyImpact>>>,
        > = Rc::new(RefCell::new(HashMap::new()));
        let assembly_cmds: Rc<RefCell<Vec<crate::assembly_api::AssemblyCmd>>> =
            Rc::new(RefCell::new(Vec::new()));
        if let Err(e) = crate::assembly_api::install_assembly_api(
            &lua,
            assembly_info.clone(),
            assembly_impacts.clone(),
            assembly_cmds.clone(),
        ) {
            floptle_say::say_err!("[lua] failed to install the assembly API: {e}");
        }
        // The `camera.*` world→screen API (map click-on-line picking).
        let view_info: Rc<RefCell<crate::view_api::ViewInfo>> =
            Rc::new(RefCell::new(crate::view_api::ViewInfo::default()));
        crate::view_api::install_camera_api(&lua, view_info.clone(), shared.scene.clone());
        let camera_transitions: Rc<RefCell<crate::view_api::CameraTransitions>> = Rc::default();
        if let Err(e) = crate::view_api::install_camera_transitions(&lua, camera_transitions.clone()) {
            floptle_say::say_err!("[lua] failed to install camera.transition: {e}");
        }
        if let Err(e) = crate::data_api::install(&lua) {
            floptle_say::say_err!("[lua] failed to install the data API: {e}");
        }
        let captures: Rc<RefCell<crate::capture_api::Captures>> = Rc::default();
        if let Err(e) = crate::capture_api::install(&lua, captures.clone(), textures.clone()) {
            floptle_say::say_err!("[lua] failed to install camera.capture: {e}");
        }
        let compute: Rc<RefCell<crate::compute_api::ComputeBook>> = Rc::default();
        if let Err(e) = crate::compute_api::install(&lua, compute.clone()) {
            floptle_say::say_err!("[lua] failed to install gpu/compute: {e}");
        }
        let files: Rc<RefCell<crate::file_api::Files>> = Rc::default();
        if let Err(e) = crate::file_api::install(&lua, files.clone()) {
            floptle_say::say_err!("[lua] failed to install app.openFile: {e}");
        }

        let stamp_unchanged = lua
            .load(crate::env::stamp_unchanged_lua())
            .set_name("=stamp_unchanged")
            .eval::<mlua::Function>()
            .expect("the stamp check compiles");
        Self {
            lua,
            stamp_unchanged,
            sampler: sampler.clone(),
            extra_script_dirs: Vec::new(),
            sources: HashMap::new(),
            chunks: HashMap::new(),
            alloc_by_kind: RefCell::new(HashMap::new()),
            alloc_track: std::cell::Cell::new(false),
            memcats,
            memcat_now: std::cell::Cell::new(0),
            running_script,
            instances: Default::default(),
            kind_ids: Default::default(),
            kind_names: Vec::new(),
            any_fenv: false,
            errors: Vec::new(),
            logs,
            input,
            input_sys,
            input_domain,
            bodies: shared.bodies.clone(),
            ui_rects: shared.ui_rects.clone(),
            body_changes: shared.body_changes.clone(),
            body_height_changes: shared.body_height_changes.clone(),
            body_sleep_changes: shared.body_sleep_changes.clone(),
            body_drop_changes: shared.body_drop_changes.clone(),
            body_snap_skips: shared.body_snap_skips.clone(),
            body_spin_changes: shared.body_spin_changes.clone(),
            snap_requests: shared.snap_requests.clone(),
            body_pos_changes: shared.body_pos_changes.clone(),
            carry: shared.carry.clone(),
            sprite_draws: shared.sprite_draws.clone(),
            sprites_written: None,
            shader_param_sets: shared.shader_param_sets.clone(),
            shader_array_sets: shared.shader_array_sets.clone(),
            shader_texture_sets: shared.shader_texture_sets.clone(),
            screen_shader_toggles: shared.screen_shader_toggles.clone(),
            colliders,
            colliders_lent: Default::default(),
            hulls,
            sim_origin,
            terrain_ops,
            terrain_yields,
            terrain_planet,
            terrain_chunks,
            terrain_queued,
            terrain_generator,
            terrain_impostors,
            terrain_water_levels,
            terrain_generates,
            terrain_save_dir,
            terrain_warm,
            terrain_lod_anchor,
            terrain_edit_budget,
            terrain_flush,
            terrain_copies,
            terrain_busy,
            terrain_save_dir_in_use,
            terrain_unmade,
            terrain_view,
            terrain_slots,
            terrain_dropped,
            terrain_edit_feed,
            terrain_prepare,
            create_requests,
            rich_sets: shared.rich_sets.clone(),
            scene: shared.scene.clone(),
            envs: shared.envs.clone(),
            rebound: shared.rebound.clone(),
            broken: shared.broken.clone(),
            broken_read_warned: shared.broken_read_warned.clone(),
            find_scope_warned: shared.find_scope_warned.clone(),
            miss_warned: shared.miss_warned.clone(),
            model_changes: shared.model_changes.clone(),
            material_changes: shared.material_changes.clone(),
            visible_changes: shared.visible_changes.clone(),
            cast_shadow_changes: shared.cast_shadow_changes.clone(),
            enabled_changes: shared.enabled_changes.clone(),
            children_changes: shared.children_changes.clone(),
            enabled_toggled: std::cell::Cell::new(false),
            switches: RefCell::new(floptle_core::SwitchIndex::new()),
            mirror_switch_rev: std::cell::Cell::new(0),
            off_moved: RefCell::new(Vec::new()),
            work_cache: RefCell::new(crate::WorkCache::default()),
            sweep_cursor: None,
            persistent_changes: shared.persistent_changes.clone(),
            layer_changes: shared.layer_changes.clone(),
            tag_changes: shared.tag_changes.clone(),
            name_changes: shared.name_changes.clone(),
            layer_table,
            ui_text_changes: shared.ui_text_changes.clone(),
            ui_style_changes: shared.ui_style_changes.clone(),
            component_changes: shared.component_changes.clone(),
            component_colors: shared.component_colors.clone(),
            component_strs: shared.component_strs.clone(),
            materials: Rc::new(RefCell::new(HashMap::new())),
            project_root,
            paths,
            save_state,
            sched,
            sleepers,
            stream,
            destroy_told: std::collections::HashSet::new(),
            kinds_this_frame: Default::default(),
            kind_direct: Default::default(),
            last_scripts_dir: None,
            script_clock,
            error_digest,
            space_info,
            nav_mesh,
            nav_agents,
            view_info,
            camera_transitions,
            warp_request,
            physics_pause_request,
            ignore_pairs,
            frame_step_request,
            physics_paused,
            mouse_lock,
            text_input,
            reserved_keys,
            input_sim,
            profile,
            access,
            app_info,
            app_requests,
            caption_queue,
            param_writes: RefCell::new(Vec::new()),
            scene_request,
            scene_loaded,
            water_volumes,
            water_freeze,
            water_declared,
            water_surfaces,
            water_changed,
            water_sim_cmds,
            water_exchanged,
            water_filled,
            water_splashes,
            water_wet,
            water_slam,
            water_swells,
            water_clock,
            water_swell_writes,
            water_swell_binds,
            water_worlds,
            scatter_sources,
            scatter_owners,
            scatter_settled,
            scatter_interactors,
            scatter_resettles,
            scatter_next_id,
            weather,
            scene_name,
            ui_focus,
            ui_focus_request,
            ui_drag,
            ui_bindings,
            ui_makes,
            ui_handlers,
            ui_listeners,
            ui_listener_checks,
            ui_frame_events,
            ui_hover,
            ui_active,
            ui_pointer_over,
            ui_scale,
            anim_info: shared.anim_info.clone(),
            bone_poses: shared.bone_poses.clone(),
            anim_commands: shared.anim_commands.clone(),
            vfx_info: shared.vfx_info.clone(),
            vfx_commands: shared.vfx_commands.clone(),
            audio_commands: audio_bridges.commands.clone(),
            audio_info: audio_bridges.info.clone(),
            gizmos,
            spawn_effects,
            spawn_requests,
            nav_rebakes,
            decals,
            assembly_info,
            assembly_impacts,
            assembly_cmds,
            draw_lines,
            native_lines,
            draw_tris,
            draw_quads,
            draw_rects,
            draw_texts,
            destroy_queue,
            net,
            voice,
            synced_stores,
            synced_warned: std::collections::HashSet::new(),
            shader_warned: std::collections::HashSet::new(),
            model_warned: std::collections::HashSet::new(),
            param_warned: std::collections::HashSet::new(),
            handle_key_warned: std::collections::HashSet::new(),
            load_failure_reported: std::collections::HashSet::new(),
            upvalue_warned: std::collections::HashSet::new(),
            script_skip: std::collections::HashSet::new(),
            frame_skip: std::collections::HashSet::new(),
            driver_skip: std::collections::HashSet::new(),
            replaying,
            replay_marks: None,
            http,
            budget,
            stopped: std::collections::HashSet::new(),
            budget_strikes: std::collections::HashMap::new(),
            dropped_lines,
            account,
            preloads,
            writes,
            textures,
            meshes,
            captures,
            compute,
            files,
            terrain_stats,
            particle_budget,
            cloud,
            http_in_fixed,
            platform,
            steam_state,
        }
    }

    /// How many bytes of Lua heap are in use right now.
    ///
    /// A level, not a total: the collector's work is invisible in it. To learn
    /// what a frame allocates, stop the collector across a window and take the
    /// difference — see [`gc_stop`](Self::gc_stop).
    pub fn lua_used_memory(&self) -> usize {
        self.lua.used_memory()
    }

    /// Give the collector up to `budget_ms` of work now, between frames, in
    /// small incremental steps, and name what it took `scriptsGc`. The
    /// collector does its work when scripts allocate, so its debt otherwise
    /// lands inside whichever hook allocates when it falls due: a frame of a
    /// second and a half sat in one hook that way, spread over many
    /// allocating lines. Paying some of it here every frame keeps that debt
    /// small. Answers whether a whole cycle finished.
    pub fn step_gc(&self, budget_ms: f32) -> bool {
        if budget_ms <= 0.0 {
            return false;
        }
        let t = floptle_core::profile::Span::new();
        let mut finished = false;
        // A few dozen KB of collector work a step: small enough to stop near
        // the budget, large enough that the loop costs nothing itself.
        while t.ms() < budget_ms {
            match self.lua.gc_step_kbytes(32) {
                Ok(true) => {
                    finished = true;
                    break;
                }
                Ok(false) => {}
                Err(_) => break,
            }
        }
        self.profile.borrow_mut().record_part("scriptsGc", t.ms());
        finished
    }

    /// Collect everything reachable, now. Two passes, because one leaves
    /// finalised objects behind.
    pub fn gc_collect(&self) {
        let _ = self.lua.gc_collect();
        let _ = self.lua.gc_collect();
    }

    /// Stop the collector, and start it again.
    ///
    /// **This is a measurement instrument, not a tuning knob.** Allocation per
    /// frame cannot be read off [`lua_used_memory`](Self::lua_used_memory)
    /// while the collector runs: an incremental step inside the window frees
    /// part of what the window allocated, and the difference then reads far
    /// below the truth; a hand-rolled Lua harness in a real project
    /// under-reported by 60x against this. Stop it, run a fixed number of frames, take the
    /// difference, start it again.
    ///
    /// The heap grows unchecked while it is stopped, so keep the window short
    /// and never leave it off for a session somebody is playing.
    pub fn gc_stop(&self) {
        self.lua.gc_stop();
    }

    /// The other half of [`gc_stop`](Self::gc_stop).
    pub fn gc_restart(&self) {
        self.lua.gc_restart();
    }

    /// Pin every source of randomness a script can reach: `math.random`, and
    /// the no-seed `rng()` form, which otherwise draws its seed from the clock.
    ///
    /// What `floptle run --seed` calls before the first script runs. A game
    /// that re-randomises its cast and loot per run moves its own frame time
    /// more than most optimisations do, so two runs of it cannot be compared
    /// until they are the same run — and asking the author to edit their game
    /// to make it so is the wrong place to put that work. Each `rng()` call
    /// still gets a stream of its own: the seed pins the run, it does not make
    /// every stream alike (which would change the game rather than fix it).
    pub fn set_seed(&self, seed: u32) {
        self.lua
            .set_app_data(crate::math_api::RunSeed(floptle_core::noise::Rng::new(seed)));
        if let Ok(math) = self.lua.globals().get::<Table>("math")
            && let Ok(f) = math.get::<mlua::Function>("randomseed")
        {
            let _ = f.call::<()>(seed);
        }
    }

    /// Attribute Lua-heap allocation to the script that made it, while on.
    ///
    /// Meaningful only with the collector stopped ([`gc_stop`](Self::gc_stop)):
    /// exactly then, the heap's growth across a hook call is what the call
    /// allocated — the script's own tables and strings, and the work the engine
    /// did on its behalf inside the call (its `params` rebuild, its node
    /// handle). `floptle run --alloc` turns it on for its measurement window;
    /// the per-script figures then say where a total that a vector change
    /// barely moved is actually coming from.
    ///
    /// Both edges clear the readout: a stale figure from before a fix looks
    /// exactly like a fix that did not work.
    pub fn track_alloc(&self, on: bool) {
        self.alloc_track.set(on);
        self.alloc_by_kind.borrow_mut().clear();
    }

    /// The id of script kind `name`, given one the first time it is seen —
    /// see [`KindId`].
    fn intern_kind(&mut self, name: &str) -> KindId {
        if let Some(&k) = self.kind_ids.get(name) {
            return k;
        }
        let k = self.kind_names.len() as KindId;
        self.kind_names.push(name.to_string());
        self.kind_ids.insert(name.to_string(), k);
        k
    }

    /// The id of script kind `name` if it has one. A kind without one has
    /// never been built, so it has no instance either.
    fn kind_id(&self, name: &str) -> Option<KindId> {
        self.kind_ids.get(name).copied()
    }

    /// An instance key spelled with the kind's name, for the books kept by
    /// name (net handlers, listeners, `onDestroy`). Only on the paths that
    /// build or drop an instance, never per pass.
    fn named_key(&self, key: (u32, KindId)) -> (u32, String) {
        (key.0, self.kind_names[key.1 as usize].clone())
    }

    /// Charge what the scripts allocate from now on to `kind`'s memory
    /// category, or to the engine's own with `None`: Luau keeps a running
    /// count a category, so what a script holds can be read however long it
    /// has held it (`perf.scriptMemory`). Called around each script's load
    /// and hooks; the category is only switched when it changes, so a crowd
    /// of one script pays once.
    pub(crate) fn charge_memory_to(&self, kind: Option<&str>) {
        let cat = match kind {
            None => 0,
            Some(k) => {
                let mut cats = self.memcats.borrow_mut();
                match cats.get(k) {
                    Some(c) => *c,
                    None => {
                        let c = (cats.len() as u32 + 1).min(crate::perf_api::MEMCAT_LAST as u32) as u8;
                        cats.insert(k.to_string(), c);
                        c
                    }
                }
            }
        };
        if cat == self.memcat_now.get() {
            return;
        }
        *self.running_script.borrow_mut() = kind.unwrap_or_default().to_string();
        self.memcat_now.set(cat);
        // SAFETY: lua_setmemcat only stores a byte in the state; nothing on
        // the stack is read or left.
        let _ = unsafe { self.lua.exec_raw::<()>((), |state| mlua::ffi::lua_setmemcat(state, i32::from(cat))) };
    }

    /// Bytes of Lua heap allocated inside each script kind's hook calls since
    /// [`track_alloc`](Self::track_alloc) was turned on — largest first, names
    /// as the author says them (`planet_walker`, not an entity id).
    pub fn alloc_by_script(&self) -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> =
            self.alloc_by_kind.borrow().iter().map(|(k, b)| (k.clone(), *b)).collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Choose which `vec3` this host's scripts get — a project's
    /// `script_vec3` setting.
    ///
    /// Called when a project is opened, before its scripts run. Answering `Err`
    /// rather than quietly falling back is the point: a project that asked for
    /// `fast` and silently got `exact` would be a behaviour difference nobody
    /// was told about. The caller is expected to surface the message and carry
    /// on in `exact`, which is what the state is left in.
    /// Which `vec3` this host's scripts currently get — see
    /// [`set_vec3_mode`](Self::set_vec3_mode).
    pub fn vec3_mode(&self) -> crate::Vec3Mode {
        crate::math_api::mode(&self.lua)
    }

    pub fn set_vec3_mode(&self, mode: crate::Vec3Mode) -> Result<(), String> {
        // Somewhere for the precision guardrail to report. Installed here
        // rather than inside `math_api` because this is where the Console feed
        // lives; a state without one simply never warns, which is what makes
        // the bare `Lua` states in tests and probes usable.
        if mode == crate::Vec3Mode::Fast {
            self.lua.set_app_data(crate::math_api::PrecisionWatch {
                sink: self.logs.clone(),
                warned: Default::default(),
            });
        }
        crate::math_api::set_mode_checked(&self.lua, mode).map_err(|e| e.to_string())
    }

    /// Points the `steam.*` bridge at a real backend — called (at most once,
    /// before any script runs) only when the caller has decided this session
    /// is the game: `floptle run --steam`, an exported/served build, never
    /// the editor's own docked Play-mode viewport. Left uncalled, every
    /// `steam.*` getter keeps answering through `NullPlatform`.
    pub fn set_platform(&self, platform: Rc<dyn floptle_services::Platform>) {
        // Request ids are only unique within one backend. Swapping backends
        // restarts that counter, so any callback still keyed on the old
        // backend's ids has to go — otherwise the new backend's request #1
        // delivers into the old backend's request #1's callback.
        self.steam_state.borrow_mut().cancel_all();
        *self.platform.borrow_mut() = platform;
    }

    /// Whether the platform's overlay (Steam's Shift+Tab UI) is being shown
    /// over the game right now. The driver reads this to feed scripts
    /// neutral input while it is up — the player's keys belong to the
    /// overlay, and a key held through the open would otherwise stay down
    /// until it was next physically released. Always `false` with no
    /// platform backend.
    pub fn overlay_active(&self) -> bool {
        self.platform.borrow().overlay().is_some_and(|o| o.is_active())
    }

    /// Every name the engine adds to a script's environment, as dotted paths
    /// (`water.depthAt`, `math.lerp`, `vec3`, …), sorted.
    ///
    /// Derived by **diffing a live host's globals against a bare `Lua`**, so it
    /// cannot drift from what scripts can actually call. Anything a hand-kept
    /// list would miss — a function added without a doc line, a table installed
    /// by a subsystem nobody remembered — shows up here the moment it exists.
    ///
    /// That is the point: `docs/lua-api.md` is checked against this, so a new
    /// API is undocumented for exactly as long as it takes `cargo test` to run.
    /// It reports only what is reachable by *name*; methods that live on a
    /// handle's metatable (`node:animator()`, the component handles) are
    /// userdata and are covered by the annotation list in the editor instead.
    pub fn api_surface() -> Vec<String> {
        let bare = Lua::new();
        // The baseline gets the compatibility layer too.
        //
        // It is not engine API — it is *standard library*, put back under a VM
        // that spells it differently, so that the surface a script sees is the
        // same on both. Leaving it out of the baseline would report `bit.band`
        // as a new engine binding on Luau and not on LuaJIT, which is both
        // wrong and, worse, a difference in the API surface across a VM swap
        // that promised there would be none. The docs-coverage test comparing
        // this against `LUA_API` is what enforces that promise, and it caught
        // this the first time the shim landed.
        let _ = crate::vm::install_compat(&bare);
        let base = flatten(&bare.globals(), "", &mut std::collections::HashSet::new(), 0);
        let host = Self::new();
        let all = flatten(&host.lua.globals(), "", &mut std::collections::HashSet::new(), 0);

        let base: std::collections::HashSet<String> = base.into_iter().collect();
        let mut out: Vec<String> = all.into_iter().filter(|k| !base.contains(k)).collect();
        out.sort();
        out.dedup();
        out
    }

    /// Every method a node handle answers to — `setSprite`, `sorting`, `shake`…
    ///
    /// [`api_surface`](Self::api_surface) walks the globals, so no `node:` method
    /// has ever been in it: the whole handle surface was covered by no test at
    /// all, and six 2D bindings were in the reference only because somebody
    /// typed them there. Read off the metatable the handles actually use, so a
    /// method that ships and is not documented is a build failure like any other.
    pub fn node_methods() -> Vec<String> {
        let host = Self::new();
        let mut out: Vec<String> = Vec::new();
        if let Ok(mt) = host.lua.named_registry_value::<mlua::Table>("floptle_node_methods") {
            for pair in mt.pairs::<mlua::Value, mlua::Value>().flatten() {
                if let (mlua::Value::String(k), mlua::Value::Function(_)) = pair {
                    out.push(k.to_string_lossy().to_string());
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Run one line of Lua against a real host, with `node` bound to a node
    /// handle — the harness `opts::TABLES`' guard test uses to call every option
    /// table for real.
    ///
    /// A real host, not a bare `Lua`: the whole point of that test is that the
    /// check runs in the code a game reaches, and a hand-built table proves
    /// nothing about the call that ships.
    #[cfg(test)]
    pub(crate) fn eval_for_test(src: &str) -> Result<(), String> {
        let host = Self::new();
        // Play mode, so the calls that are edit-mode-gated (http, account) reach
        // their option parsing instead of refusing for a different reason.
        host.set_playing(true);
        let handle = new_node_handle(&host.lua, 1).map_err(|e| e.to_string())?;
        host.lua.globals().set("node", handle).map_err(|e| e.to_string())?;
        host.lua.load(src).exec().map_err(|e| e.to_string())
    }

    /// Run `src` on this host's Lua, for a test reading the host after.
    #[cfg(test)]
    pub(crate) fn eval_on_for_test(&self, src: &str) -> Result<(), String> {
        self.lua.load(src).exec().map_err(|e| e.to_string())
    }

    /// The player's accessibility settings as they stand — a game's options menu
    /// writes them from Lua, and the driver honours them.
    pub fn access(&self) -> floptle_core::access::Accessibility {
        self.access.borrow().clamped()
    }

    /// Push settings in, so the editor's ⚙ Settings and a game's own menu drive
    /// one set of values rather than two that disagree.
    pub fn set_access(&self, a: floptle_core::access::Accessibility) {
        *self.access.borrow_mut() = a.clamped();
    }

    /// Take the captions `caption(...)` asked for this frame.
    ///
    /// Drained, like every immediate-mode queue here: a caption the driver has
    /// already shown must not be shown again next frame.
    pub fn take_captions(&self) -> Vec<crate::access_api::Caption> {
        std::mem::take(&mut *self.caption_queue.borrow_mut())
    }

    /// The package script folders a script name may also resolve in, after the
    /// project's own. Set when the project's packages load; cleared with them.
    pub fn set_extra_script_dirs(&mut self, dirs: Vec<std::path::PathBuf>) {
        self.extra_script_dirs = dirs;
    }

    /// Those folders, for a caller checking that a project's packages actually
    /// reached the host — a player build loaded none for a release, and the
    /// only symptom was a node whose script "was not found".
    pub fn extra_script_dirs(&self) -> &[std::path::PathBuf] {
        &self.extra_script_dirs
    }

    /// Feed the running scene's name (before `run`) — what `scene.current()` reads.
    pub fn set_scene_name(&self, name: &str) {
        let mut cur = self.scene_name.borrow_mut();
        if *cur != name {
            *cur = name.to_string();
        }
    }

    /// Drain the `scene.load` / `scene.unload` requests queued this frame, in
    /// the order they were made. The driver performs them between frames.
    pub fn take_scene_requests(&mut self) -> Vec<crate::SceneRequest> {
        std::mem::take(&mut *self.scene_request.borrow_mut())
    }

    /// Fire every live `scene.onLoaded(fn)` subscription with the name of the
    /// scene that just finished loading and whether it arrived additively.
    ///
    /// Runs after the world is whole — a loading screen's whole job is to go
    /// away once the thing it was covering exists, so being told early would be
    /// worse than not being told.
    pub fn fire_scene_loaded(&mut self, world: &mut World, name: &str, additive: bool) {
        let _budget = self.budget.arm();
        let subs: Vec<(u32, mlua::RegistryKey)> =
            std::mem::take(&mut *self.scene_loaded.borrow_mut());
        if subs.is_empty() {
            return;
        }
        self.sync_scene(world);
        let mut kept = Vec::with_capacity(subs.len());
        for (owner, key) in subs {
            // A subscription whose owning script no longer exists is dead
            // weight — the swap it was waiting for is the thing that took it.
            if !self.envs.borrow().keys().any(|(e, _)| *e == owner) {
                let _ = self.lua.remove_registry_value(key);
                continue;
            }
            let Ok(f) = self.lua.registry_value::<mlua::Function>(&key) else { continue };
            if let Err(err) = f.call::<()>((name, additive)) {
                self.record_error("scene", format!("scene.onLoaded: {err}"));
            }
            kept.push((owner, key));
        }
        self.scene_loaded.borrow_mut().extend(kept);
        self.flush_writes(world);
    }

    /// The scatter sources scripts have declared — what the driver resolves
    /// into instances and draws each frame.
    pub fn scatter_sources(&self) -> std::cell::Ref<'_, Vec<floptle_core::scatter::ScatterSource>> {
        self.scatter_sources.borrow()
    }

    /// Tell a source where its anchor node has got to.
    ///
    /// Called once a frame by the driver, before the sources are drawn or
    /// queried. This is the only thing that changes when a planet orbits — every
    /// id, every local position, every settled height and every removal is
    /// expressed in the frame this describes, so none of them move.
    pub fn set_scatter_frame(&self, id: u32, frame: floptle_core::scatter::Frame) {
        if let Some(s) = self.scatter_sources.borrow_mut().iter_mut().find(|s| s.id == id) {
            s.frame = frame;
        }
    }

    /// Bring every anchored source's frame to where its node stands in the
    /// scripts' copy of the scene. Run with each refresh of that copy, so
    /// `scatter.near` answers in the right place in every pass, including
    /// under a headless `run` that never draws. The driver's per-frame
    /// [`set_scatter_frame`](Self::set_scatter_frame) still has the last word
    /// before a draw. A lookup by name per source, never a walk of the scene.
    fn refresh_scatter_frames(&self) {
        let mut sources = self.scatter_sources.borrow_mut();
        if sources.iter().all(|s| s.anchor.is_none()) {
            return;
        }
        let Ok(scene) = self.scene.try_borrow() else { return };
        for src in sources.iter_mut() {
            if let Some(f) = src.anchor.as_deref().and_then(|a| crate::scatter_api::anchor_frame(&scene, a)) {
                src.frame = f;
            }
        }
    }

    /// The entity index the scripts' copy of the scene has under `name`: an
    /// O(1) lookup, for a driver that would otherwise walk every named node.
    /// It can be a pass behind the world; check the name before trusting it.
    pub fn mirror_entity_named(&self, name: &str) -> Option<u32> {
        self.scene.try_borrow().ok()?.by_name.get(name).copied()
    }

    /// Every global a game script can reach, with whether it is a table (a
    /// library such as `scatter`) — for an editor deciding what exists.
    pub fn global_names(&self) -> Vec<(String, bool)> {
        self.lua
            .globals()
            .pairs::<String, mlua::Value>()
            .flatten()
            .map(|(k, v)| (k, v.is_table()))
            .collect()
    }

    /// The presses and releases scripts asked `input.simulate` for since the
    /// last call, for the driver to feed through the real input path.
    /// Queue input as `input.simulate` does, for a driver's own tests and
    /// probes: it lands through the real input path on the next frame.
    pub fn simulate_input(&self, ev: crate::SimulatedInput) {
        self.input_sim.borrow_mut().push(ev);
    }

    pub fn take_simulated_input(&self) -> Vec<crate::SimulatedInput> {
        std::mem::take(&mut *self.input_sim.borrow_mut())
    }

    /// The interface scale a script set with `ui.setScale` (1 = as designed),
    /// for the driver to multiply into every UI layer's scale.
    pub fn ui_scale(&self) -> f32 {
        self.ui_scale.get()
    }

    /// Set the interface scale from the driver: back to 1 when Play starts,
    /// so a scale a game set does not outlive its session.
    pub fn set_ui_scale(&self, s: f32) {
        self.ui_scale.set(s);
    }

    /// Where the driver records each prop it drops onto the ground, for
    /// `scatter.near` to answer with. See [`crate::scatter_api::Settled`].
    pub fn scatter_settled(&self) -> crate::scatter_api::Settled {
        self.scatter_settled.clone()
    }

    /// Every point bending props away this frame, from every script.
    pub fn scatter_interactors(&self) -> Vec<floptle_core::scatter::Interactor> {
        self.scatter_interactors.borrow().values().flatten().copied().collect()
    }

    /// The props scripts asked to be dropped onto the ground again since the
    /// last call (`scatter.resettle`), by source id.
    pub fn take_scatter_resettles(&self) -> Vec<(u32, floptle_core::scatter::Resettle)> {
        std::mem::take(&mut *self.scatter_resettles.borrow_mut())
    }

    /// Every source that rides a node, as `(id, node name)`.
    pub fn anchored_scatter(&self) -> Vec<(u32, String)> {
        self.scatter_sources
            .borrow()
            .iter()
            .filter_map(|s| s.anchor.clone().map(|a| (s.id, a)))
            .collect()
    }

    /// Drop every scatter source — a scene switch. A source names a region of
    /// the world that is about to stop existing.
    pub fn clear_scatter(&mut self) {
        self.scatter_sources.borrow_mut().clear();
        self.scatter_owners.borrow_mut().clear();
        self.scatter_settled.borrow_mut().clear();
        self.scatter_interactors.borrow_mut().clear();
        self.scatter_resettles.borrow_mut().clear();
    }

    /// Every wind scripts have declared — what particles and props read.
    pub fn wind_field(&self) -> std::cell::Ref<'_, floptle_core::weather::WindField> {
        self.weather.field.borrow()
    }

    /// The game time the winds blow by, in seconds.
    pub fn weather_time(&self) -> f64 {
        self.weather.time.get()
    }

    /// Every wind that rides a node, as `(id, node name)`.
    pub fn anchored_winds(&self) -> Vec<(u32, String)> {
        self.weather.field.borrow().winds.iter().filter_map(|w| w.anchor.clone().map(|a| (w.id, a))).collect()
    }

    /// Tell a wind where its anchor node has got to — once a frame, as
    /// [`Self::set_scatter_frame`] does for scatter.
    pub fn set_wind_frame(&self, id: u32, frame: floptle_core::scatter::Frame) {
        if let Some(w) = self.weather.field.borrow_mut().winds.iter_mut().find(|w| w.id == id) {
            w.frame = frame;
        }
    }

    /// How scripts asked the cloud layers to be marched
    /// (`weather.setCloudQuality`): the share of the view's size, and the steps.
    pub fn cloud_quality(&self) -> (f32, u32) {
        let q = self.weather.cloud_quality.get();
        (q.scale, q.steps)
    }

    /// Drop every wind — a scene switch, like [`Self::clear_scatter`].
    pub fn clear_weather(&mut self) {
        self.weather.field.borrow_mut().winds.clear();
    }

    /// Drop the scatter sources a script instance created with an id up to
    /// `upto` — a destroyed node's, or the old generation's on a hot reload.
    fn drop_scatter_of(&self, key: &(u32, String), upto: u32) {
        crate::scatter_api::drop_owned(&self.scatter_sources, &self.scatter_owners, key, upto);
        // A destroyed node's points go with it; a reloaded script keeps its
        // last ones until it sets new ones.
        if upto == u32::MAX {
            self.scatter_interactors.borrow_mut().remove(key);
        }
    }

    /// Publish the scene's bodies of water, before scripts run — what
    /// `water.depthAt` and friends answer from.
    pub fn set_water_volumes(&mut self, v: Vec<crate::water_api::WaterInfo>) {
        *self.water_volumes.borrow_mut() = v;
    }

    /// Move one of the scene's bodies of water to where its node is this
    /// tick: a sea's centre and radius, a pool's centre, turn and
    /// half-extents. Between the once-a-frame [`Self::set_water_volumes`],
    /// so `water.at` in `fixedUpdate` answers for the water the solver
    /// floats things in.
    pub fn pose_water_volume(&self, entity: u32, center: glam::DVec3, rot: glam::Quat, radius: f64, half: glam::DVec3) {
        if let Some(v) = self.water_volumes.borrow_mut().iter_mut().find(|v| v.entity == entity) {
            v.center = center.to_array();
            if v.sea {
                v.radius = radius;
            } else {
                let q = rot.as_dquat();
                v.rot = [q.x, q.y, q.z, q.w];
                v.half = half.to_array();
            }
        }
    }

    /// The waves on each Water Volume node that has any, by entity, with the
    /// node's rotation: published with [`Self::set_water_volumes`], so
    /// `water.at` answers for the moving surface.
    pub fn set_water_swells(&self, swells: HashMap<u32, crate::water_api::NodeSwell>) {
        *self.water_swells.borrow_mut() = swells;
    }

    /// Turn a Water Volume node's swell with its node, tick by tick.
    pub fn pose_water_swell(&self, entity: u32, rot: glam::Quat) {
        if let Some(s) = self.water_swells.borrow_mut().get_mut(&entity) {
            s.rot = rot.as_dquat();
        }
    }

    /// The simulation time, seconds, that scripts read every swell at: set
    /// with `simTime` by [`Self::set_sim_clock`].
    pub fn set_water_clock(&self, t: f64) {
        self.water_clock.set(t);
        for w in self.water_declared.borrow_mut().iter_mut().filter(|w| w.swell.is_some()) {
            w.time = t;
        }
    }

    /// The clock [`Self::set_water_clock`] last set.
    pub fn water_clock(&self) -> f64 {
        self.water_clock.get()
    }

    /// `water.setSwell(node, waves)` calls since the last ask: the waves to
    /// write to each Water Volume node, by entity.
    pub fn take_water_swell_writes(&self) -> crate::water_api::SwellWrites {
        std::mem::take(&mut *self.water_swell_writes.borrow_mut())
    }

    /// The water a script bound a node's shader to (`water.bindSwell`), by
    /// the node's entity.
    pub fn water_swell_bind(&self, node: u32) -> Option<crate::water_api::SwellSource> {
        self.water_swell_binds.borrow().get(&node).copied()
    }

    /// The water scripts declared with `water.addVolume`, frames as of the
    /// last [`Self::set_water_frame`].
    pub fn declared_water(&self) -> std::cell::Ref<'_, Vec<floptle_core::water::DeclaredWater>> {
        self.water_declared.borrow()
    }

    /// Every declared water that lies on a node, as `(id, node name)`.
    pub fn anchored_water(&self) -> Vec<(u32, String)> {
        self.water_declared.borrow().iter().filter_map(|w| w.anchor.clone().map(|a| (w.id, a))).collect()
    }

    /// Tell declared water where its anchor node has got to, once a frame, as
    /// [`Self::set_wind_frame`] does for wind.
    pub fn set_water_frame(&self, id: u32, frame: floptle_core::scatter::Frame) {
        if let Some(w) = self.water_declared.borrow_mut().iter_mut().find(|w| w.id == id) {
            w.frame = frame;
        }
    }

    /// Replace declared water `id`'s surface: what the engine's simulation of
    /// it has reached this frame.
    pub fn set_water_surface(&self, id: u32, surface: floptle_core::water::Surface) {
        if let Some(w) = self.water_declared.borrow_mut().iter_mut().find(|w| w.id == id) {
            w.surface = surface;
        }
    }

    /// What the engine's simulation of declared water `id` knows at each
    /// point of its grid this frame (the bed, the foam), for the per-vertex
    /// colours `water.surface` gives.
    pub fn set_water_report(&self, id: u32, report: floptle_core::water::SimReport) {
        self.water_surfaces.set_report(id, report);
    }

    /// What simulated water `id`'s step cost this frame and what it holds,
    /// for `water.stats`.
    pub fn set_water_stats(&self, id: u32, stats: floptle_core::water::SimStats) {
        self.water_surfaces.set_stats(id, stats);
    }

    /// Has [`Self::set_water_report`] been called for declared water `id`?
    pub fn has_water_report(&self, id: u32) -> bool {
        self.water_surfaces.has_report(id)
    }

    /// Where a simulated volume's water pours off drops now, for
    /// `water.falls`.
    pub fn set_water_falls(&self, id: u32, falls: Vec<floptle_core::water::WaterFall>) {
        if let Some(sim) = self.water_declared.borrow_mut().iter_mut().find(|w| w.id == id).and_then(|w| w.simulated.as_mut()) {
            sim.falls = falls;
        }
    }

    /// Declared water a script moved the surface of (`water.setLevel`)
    /// since the last ask, by id, each once: the solver takes its new
    /// surface for the next tick.
    pub fn take_water_changed(&self) -> Vec<u32> {
        let mut ids = std::mem::take(&mut *self.water_changed.borrow_mut());
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// The holds, releases and water added to tiled sims since the last ask.
    pub fn take_water_sim_cmds(&self) -> Vec<floptle_core::water::SimCmd> {
        std::mem::take(&mut *self.water_sim_cmds.borrow_mut())
    }

    /// Add what a tiled sim's held groups gave to what `water.exchanged`
    /// hands back, m³ by group.
    pub fn add_water_exchanged(&self, id: u32, groups: &[(u16, f64)]) {
        let mut all = self.water_exchanged.borrow_mut();
        let e = all.entry(id).or_default();
        for &(g, v) in groups {
            *e.entry(g).or_insert(0.0) += v;
        }
    }

    /// Add what a tiled sim's held groups gave to fill the ground under
    /// newly held points to what `water.filled` hands back, m³ by group.
    pub fn add_water_filled(&self, id: u32, groups: &[(u16, f64)]) {
        let mut all = self.water_filled.borrow_mut();
        let e = all.entry(id).or_default();
        for &(g, v) in groups {
            *e.entry(g).or_insert(0.0) += v;
        }
    }

    /// Water entries and exits from a tick, for `water.splashes`: the last
    /// 64 are kept.
    pub fn push_water_splashes(&self, events: Vec<floptle_physics::splash::Splash>) {
        let mut ring = self.water_splashes.borrow_mut();
        for e in events {
            if ring.len() >= floptle_physics::splash::SPLASH_RING {
                ring.pop_front();
            }
            ring.push_back(e);
        }
    }

    /// The physics clock, and the nodes in water at it, for `water.wet`.
    pub fn set_water_wet(&self, clock: f64, wet: &[u32]) {
        let mut w = self.water_wet.borrow_mut();
        w.0 = clock;
        for &n in wet {
            w.1.insert(n, clock);
        }
    }

    /// Tell `water.addVolume` which nodes are round worlds (the scene's
    /// celestial bodies), by name, before scripts run: a river declared on
    /// one lies round it, and one declared anywhere else lies flat. Costs
    /// nothing while the set has not changed.
    pub fn set_water_worlds<'a>(&self, names: impl Iterator<Item = &'a str> + Clone) {
        let mut worlds = self.water_worlds.borrow_mut();
        if names.clone().count() == worlds.len() && names.clone().all(|n| worlds.contains(n)) {
            return;
        }
        *worlds = names.map(str::to_string).collect();
    }

    /// `water.setSlam`'s values, by the water's entity.
    pub fn water_slam(&self) -> HashMap<u32, f32> {
        self.water_slam.borrow().clone()
    }

    /// Drop every declared water — a scene switch, like [`Self::clear_weather`].
    pub fn clear_declared_water(&mut self) {
        self.water_declared.borrow_mut().clear();
        self.water_surfaces.retain(&|_| false);
        self.water_swell_binds.borrow_mut().clear();
    }

    /// Drain `water.setFrozen(node, on)` calls made this frame.
    pub fn take_water_freezes(&mut self) -> Vec<(u32, bool)> {
        std::mem::take(&mut *self.water_freeze.borrow_mut())
    }

    /// Publish the engine's current UI focus, before scripts run.
    pub fn set_ui_focus(&mut self, focused: Option<u32>) {
        *self.ui_focus.borrow_mut() = focused;
    }

    /// Drain a `ui.focus(...)` call made this frame (last one wins). `Some(None)`
    /// is a script explicitly asking for nothing to be focused, which is
    /// different from not asking.
    pub fn take_ui_focus_request(&mut self) -> Option<Option<u32>> {
        self.ui_focus_request.borrow_mut().take()
    }

    /// Publish the drag in flight, before scripts run.
    pub fn set_ui_drag(&mut self, drag: Option<(u32, Option<u32>)>) {
        *self.ui_drag.borrow_mut() = drag;
    }

    /// Publish this frame's UI events (`(element, hook)`) and the elements the
    /// pointer is over / holding down, before the scripts run — what
    /// `ui.clicked(el)`, `ui.events()`, `ui.hovered()` and `ui.held()` read.
    ///
    /// Early on purpose: these are the same events dispatched as hooks after
    /// the run, so a script that polls in `update` and a script that answers a
    /// `clicked` hook are looking at one frame's truth, not two.
    pub fn set_ui_frame_state(
        &mut self,
        events: &[(u32, &'static str)],
        hover: Option<u32>,
        held: Option<u32>,
    ) {
        let mut ev = self.ui_frame_events.borrow_mut();
        ev.clear();
        ev.extend(events.iter().map(|(e, h)| (*e, (*h).to_string())));
        *self.ui_hover.borrow_mut() = hover;
        *self.ui_active.borrow_mut() = held;
    }

    /// Publish whether the pointer is over UI that covers the world, before
    /// scripts run: `ui.wantsPointer()`.
    pub fn set_ui_pointer_over(&mut self, over: bool) {
        self.ui_pointer_over.set(over);
    }

    /// Evaluate every live `ui.bind` and queue what it returned.
    ///
    /// A binding whose node no longer exists is dropped silently — a screen
    /// closing should not be an error. A binding whose function throws is
    /// dropped **loudly, once**: left in place it would report the same
    /// failure sixty times a second and bury everything else in the Console.
    fn run_ui_bindings(&mut self) {
        if self.ui_bindings.borrow().is_empty() {
            return;
        }
        let mut dead: Vec<usize> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        {
            let binds = self.ui_bindings.borrow();
            let scene = self.scene.borrow();
            for (i, b) in binds.iter().enumerate() {
                if !scene.ents.contains_key(&b.e) {
                    dead.push(i);
                    continue;
                }
                let Ok(f) = self.lua.registry_value::<mlua::Function>(&b.f) else {
                    dead.push(i);
                    continue;
                };
                match f.call::<mlua::Value>(()) {
                    Ok(v) => self.apply_binding(&scene, b.e, &b.prop, v),
                    Err(err) => {
                        failures.push(format!("ui.bind({}): {err}", b.prop));
                        dead.push(i);
                    }
                }
            }
        }
        for i in dead.into_iter().rev() {
            let b = self.ui_bindings.borrow_mut().remove(i);
            let _ = self.lua.remove_registry_value(b.f);
        }
        for msg in failures {
            self.record_error("ui.bind", msg);
        }
    }

    /// Route one binding result onto the right write channel.
    ///
    /// The property name decides nothing on its own — `value` belongs to a
    /// slider and `opacity` to an element — so the component is picked by
    /// asking the mirror which one actually has that field. A binding written
    /// against the wrong component then does nothing instead of quietly
    /// writing to a field of the same name somewhere else.
    fn apply_binding(&self, scene: &crate::SceneMirror, e: u32, prop: &str, v: mlua::Value) {
        match (&v, prop) {
            // `text` and `style` are node properties, not component fields.
            (_, "text") => {
                let s = match &v {
                    mlua::Value::String(s) => s.to_string_lossy(),
                    mlua::Value::Number(n) => crate::api::format_lua_number(*n),
                    mlua::Value::Integer(n) => n.to_string(),
                    mlua::Value::Boolean(b) => b.to_string(),
                    _ => return,
                };
                self.ui_text_changes.borrow_mut().insert(e, s);
            }
            (mlua::Value::String(s), "style") => {
                self.ui_style_changes.borrow_mut().insert(e, s.to_string_lossy());
            }
            (mlua::Value::Table(t), _) => {
                if let Ok(c) = crate::api::read_color(t) {
                    let comp = Self::owning_component(scene, e, prop, true);
                    self.component_colors.borrow_mut().insert((e, comp, prop.to_string()), c);
                }
            }
            _ => {
                let n = match v {
                    mlua::Value::Number(n) => n,
                    mlua::Value::Integer(n) => n as f64,
                    mlua::Value::Boolean(b) => f64::from(u8::from(b)),
                    // nil means "nothing to say this frame", not "write zero".
                    _ => return,
                };
                let comp = Self::owning_component(scene, e, prop, false);
                self.component_changes.borrow_mut().insert((e, comp, prop.to_string()), n);
            }
        }
    }

    /// Which component on `e` owns `prop`, per the mirror. Defaults to
    /// `UiElement`, which is what a binding is nearly always about.
    fn owning_component(scene: &crate::SceneMirror, e: u32, prop: &str, color: bool) -> String {
        let found = if color {
            scene.component_colors.get(&e).and_then(|m| {
                m.iter().find(|(_, fields)| fields.contains_key(prop)).map(|(k, _)| k.clone())
            })
        } else {
            scene.components.get(&e).and_then(|m| {
                m.iter().find(|(_, fields)| fields.contains_key(prop)).map(|(k, _)| k.clone())
            })
        };
        found.unwrap_or_else(|| "UiElement".to_string())
    }

    /// Forget every diagnostic this host has already said once: a fresh Play,
    /// not a scene switch.
    ///
    /// Nearly every warning here is said once and then suppressed, since the
    /// thing that provokes it is per-frame and sixty identical lines a second
    /// is how a Console stops being read. The suppression key is the file's
    /// generation or the (node, name) pair, not the play session, and pressing
    /// Play clears the Console, so without this the second run of an unedited
    /// project would clear the panel and then suppress every line that would
    /// refill it. A script that fails to load is reported on the first frame
    /// of every run; within a run the generation key still collapses it to one
    /// line.
    ///
    /// A script held back by the budget comes back for the same reason: it is
    /// stopped until its file changes so the editor does not freeze every
    /// frame, a rule about frames rather than runs. On the next Play it trips
    /// again on its first frame and says so again. What frees it is the cached
    /// error on the source, below; `ensure_instance` empties `self.stopped`
    /// itself the moment the script rebuilds, and every path that fills it
    /// fills `Source::error` in the same breath.
    pub fn reset_diagnostics(&mut self) {
        self.load_failure_reported.clear();
        self.upvalue_warned.clear();
        self.synced_warned.clear();
        self.shader_warned.clear();
        self.param_warned.clear();
        self.handle_key_warned.clear();
        self.broken.borrow_mut().clear();
        // The cached compile/runtime failure on each source, which is what
        // actually keeps a failed script from being rebuilt: `ensure_instance`
        // sees a source carrying an error and refuses to recompile that
        // generation, on purpose, so that one bad file does not cost a compile
        // every frame. After `reset_instances` there is no instance left to
        // stand in for it, so the same cache turns "do not recompile this
        // frame" into "never run again this session" — a script that overran
        // its budget once was gone for every later Play, without a line.
        for src in self.sources.values_mut() {
            src.error = None;
        }
        self.broken_read_warned.borrow_mut().clear();
        self.find_scope_warned.borrow_mut().clear();
        self.miss_warned.borrow_mut().clear();
        // The `script_vec3 = fast` precision warning lives in Lua app data
        // rather than on the host, and is keyed by script name — so it has
        // exactly the same once-ever lifetime as the rest of these.
        if let Some(watch) = self.lua.app_data_ref::<crate::math_api::PrecisionWatch>() {
            watch.warned.borrow_mut().clear();
        }
        // A new Play's `script.errors()` lists its own failures, not the last
        // run's (whose stopped scripts this has just let run again), and no
        // script of it has asked for text input yet.
        *self.error_digest.borrow_mut() = Default::default();
        self.text_input.set(false);
    }

    /// Drop every per-(node, script) environment plus its net handlers and
    /// synced stores — a scene switch: the next `run` rebuilds fresh instances
    /// against the new world, and every `start` re-fires. Compiled sources stay
    /// cached (rebuilding is per-instance, not per-file).
    pub fn reset_instances(&mut self) {
        self.reset_instances_keeping(&std::collections::HashSet::new());
    }

    /// [`Self::reset_instances`], except that instances (and the UI
    /// subscriptions they own) belonging to the entities in `keep` are left
    /// running untouched.
    ///
    /// This is what `node.persistent` costs the script host. A persistent node
    /// keeps its entity across the swap — the driver despawns the old scene in
    /// place rather than building a new world, so the surviving index cannot be
    /// handed out again while it is alive — and because instances are keyed by
    /// entity index, keeping the instance keeps the running script: its state,
    /// its coroutines, its `synced` values. `start` does not re-fire, which is
    /// the difference between "survives" and "is rebuilt".
    ///
    /// A subscription is kept only when every entity it names survives. A
    /// binding whose element belonged to the old scene would otherwise drive
    /// whatever node inherits that index next.
    pub fn reset_instances_keeping(&mut self, keep: &std::collections::HashSet<u32>) {
        // Pending timers belong to the old session — a scene switch drops them.
        // (Including a persistent node's: a timer is a promise about a world.)
        self.sched.borrow_mut().clear();
        self.budget_strikes.clear();
        // Terrain edits still waiting to land were aimed at the old world, and
        // an anchor names a node in it.
        self.terrain_ops.borrow_mut().clear();
        *self.terrain_lod_anchor.borrow_mut() = None;
        self.terrain_edit_budget.set(None);
        // Marks were laid on the old world's surfaces.
        self.clear_decals();
        // So do agents: one belongs to a node in a world that is going away, and
        // a crowd that survived a Stop would walk the next Play's units from
        // wherever the last one left them.
        {
            let mut agents = self.nav_agents.borrow_mut();
            agents.crowd.clear();
            agents.bound.clear();
        }
        self.destroy_told.retain(|(e, _)| keep.contains(e));
        let all: Vec<_> = self.instances.drain().collect();
        for (k, inst) in all {
            if keep.contains(&k.0) {
                self.instances.insert(k, inst);
                continue;
            }
            let _ = self.lua.remove_registry_value(inst.env);
            let k = self.named_key(k);
            self.drop_net_instance(&k);
        }
        self.envs.borrow_mut().retain(|(e, _), _| keep.contains(e));
        self.sleepers.borrow_mut().retain_nodes(|e| keep.contains(&e));
        // Bindings point at the old scene's entity indices, which the new
        // scene will reuse. Left in place they would drive the wrong nodes.
        {
            let mut binds = self.ui_bindings.borrow_mut();
            let mut i = 0;
            while i < binds.len() {
                if keep.contains(&binds[i].e) {
                    i += 1;
                } else {
                    let b = binds.remove(i);
                    let _ = self.lua.remove_registry_value(b.f);
                }
            }
        }
        // Same reasoning for made screens: their described trees and their
        // behaviour closures both name the old scene's entity indices, which
        // the new scene reuses from zero.
        {
            let mut makes = self.ui_makes.borrow_mut();
            let mut i = 0;
            while i < makes.len() {
                if keep.contains(&makes[i].container) {
                    i += 1;
                } else {
                    let req = makes.remove(i);
                    for (_, _, f) in req.hooks {
                        let _ = self.lua.remove_registry_value(f);
                    }
                }
            }
        }
        {
            let mut handlers = self.ui_handlers.borrow_mut();
            let dead: Vec<_> =
                handlers.keys().filter(|(e, _)| !keep.contains(e)).cloned().collect();
            for k in dead {
                if let Some(f) = handlers.remove(&k) {
                    let _ = self.lua.remove_registry_value(f);
                }
            }
        }
        // …and `ui.on` listeners, which name old entity indices on both sides:
        // the element they watch and the script that owns them. both have to
        // survive for the listener to mean anything.
        {
            let mut ls = self.ui_listeners.borrow_mut();
            let mut i = 0;
            while i < ls.len() {
                if keep.contains(&ls[i].e) && keep.contains(&ls[i].owner.0) {
                    i += 1;
                } else {
                    let l = ls.remove(i);
                    let _ = self.lua.remove_registry_value(l.f);
                }
            }
        }
        self.ui_listener_checks.borrow_mut().clear();
        // `scene.onLoaded` subscriptions follow their owner, so a persistent
        // loading screen is still listening on the other side of the swap —
        // which is the only place a loading screen is any use.
        {
            let mut subs = self.scene_loaded.borrow_mut();
            let mut i = 0;
            while i < subs.len() {
                if keep.contains(&subs[i].0) {
                    i += 1;
                } else {
                    let (_, f) = subs.remove(i);
                    let _ = self.lua.remove_registry_value(f);
                }
            }
        }
        // Queued spawn/create/destroy requests must not leak across a scene
        // switch (their entities/prefabs belong to the old scene's session).
        // All three are drained in the same place — `apply_script_spawns` — so
        // all three have to be dropped here: a request queued on a frame that
        // ended in Stop would otherwise be applied on the next session, where
        // `parent` is an index the new scene has given to a different node and
        // `cb` closes over an environment that has already been dropped.
        for req in self.spawn_requests.borrow_mut().drain(..) {
            if let Some(cb) = req.cb {
                let _ = self.lua.remove_registry_value(cb);
            }
        }
        for req in self.create_requests.borrow_mut().drain(..) {
            if let Some(cb) = req.cb {
                let _ = self.lua.remove_registry_value(cb);
            }
        }
        self.destroy_queue.borrow_mut().clear();
        if let Some(p) = self.lua.app_data_ref::<Rc<SpawnPacing>>() {
            p.budget.set(None);
            p.waiting.set(0);
            for cb in p.done.borrow_mut().drain(..) {
                let _ = self.lua.remove_registry_value(cb);
            }
        }
        self.assembly_info.borrow_mut().clear();
        self.assembly_impacts.borrow_mut().clear();
        for cmd in self.assembly_cmds.borrow_mut().drain(..) {
            if let crate::assembly_api::AssemblyCmd::Split { cb: Some(cb), .. } = cmd {
                let _ = self.lua.remove_registry_value(cb);
            }
        }
    }

    /// Feed each animated entity's controller state for this frame (before `run`),
    /// so scripts can read `anim:state()/:time()/:clips()`.
    pub fn set_anim_info(&self, map: HashMap<u32, AnimInfo>) {
        *self.anim_info.borrow_mut() = map;
    }

    /// The skeleton poses `node:bonePos` reads — refilled by the driver each
    /// frame after the animators advance (`begin`, `set` per node, `end`).
    pub fn bone_poses(&self) -> std::cell::RefMut<'_, crate::BonePoses> {
        self.bone_poses.borrow_mut()
    }

    /// Feed this frame's assembly mirror (`assembly.info` reads it).
    pub fn set_assembly_info(&self, map: HashMap<u32, crate::assembly_api::AssemblyInfo>) {
        *self.assembly_info.borrow_mut() = map;
    }

    /// Feed the last tick's per-part contact loads (`assembly.impacts` reads it).
    pub fn set_assembly_impacts(
        &self,
        map: HashMap<u32, Vec<crate::assembly_api::AssemblyImpact>>,
    ) {
        *self.assembly_impacts.borrow_mut() = map;
    }

    /// Drain the `assembly.*` commands scripts queued (held forces, impulses,
    /// splits) — the driver applies them to the Sim, performing splits itself.
    pub fn take_assembly_cmds(&self) -> Vec<crate::assembly_api::AssemblyCmd> {
        std::mem::take(&mut *self.assembly_cmds.borrow_mut())
    }

    /// Hand the runtime the scene's baked navmesh, or `None` for a scene with
    /// none. Called when a scene loads and after a bake, not per frame: a
    /// navmesh changes when somebody bakes it and at no other time.
    pub fn set_nav_mesh(&self, mesh: Option<floptle_nav::NavMesh>) {
        *self.nav_mesh.borrow_mut() = mesh;
        // Every route in flight was worked out against the mesh that just went
        // away, and every filter was resolved against its area names. Both are
        // re-done on the next step rather than left to rot.
        let mut agents = self.nav_agents.borrow_mut();
        agents.crowd.navmesh_changed();
        let guard = self.nav_mesh.borrow();
        agents.resolve_filters(guard.as_ref());
    }

    /// How many times runtime obstacles have been cut or removed on the live
    /// navmesh, and the mesh itself if anything wants to draw it.
    ///
    /// The editor's navmesh overlay is built from the bake, and while a game is
    /// running the mesh it is actually walking on is the bake with holes in it.
    /// Comparing this number is how the overlay notices; `nav_mesh_snapshot`
    /// is what it then draws.
    pub fn nav_obstacle_rev(&self) -> u64 {
        self.nav_mesh.borrow().as_ref().map_or(0, |m| m.obstacle_rev())
    }

    /// A copy of the navmesh the game is walking on right now, holes included.
    pub fn nav_mesh_snapshot(&self) -> Option<floptle_nav::NavMesh> {
        self.nav_mesh.borrow().clone()
    }

    /// Walk every `nav.agent` one frame.
    ///
    /// Runs after the scripts, so an order given this frame is acted on this
    /// frame, and before the writes are flushed, so an agent's movement rides
    /// the same pass as a hand-written one.
    ///
    /// Positions are read from the scene **every frame** rather than owned
    /// outright: whatever else moved a node — a script, the physics sim, a
    /// parent, a cutscene — is the truth, and an agent that insisted otherwise
    /// would fight it and win, which is the ugliest way for this to fail.
    fn step_nav_agents(&mut self, dt: f32) {
        if self.nav_agents.borrow().crowd.is_empty() {
            return;
        }
        let mesh = self.nav_mesh.borrow();
        let mut agents = self.nav_agents.borrow_mut();
        let agents = &mut *agents;

        // ---- into the crowd ------------------------------------------------
        // Teleports write the node (below) rather than reading it — collected
        // here because the scene is only borrowed immutably in this pass.
        let mut teleports: Vec<(u32, [f64; 3])> = Vec::new();
        let gone: Vec<floptle_nav::AgentId> = {
            let scene = self.scene.borrow();
            let mut gone = Vec::new();
            for (id, b) in agents.bound.iter_mut() {
                if !scene.transforms.contains_key(&b.entity) {
                    // Its node has been destroyed. The agent goes with it.
                    gone.push(*id);
                    continue;
                }
                if let Some(tp) = b.teleport.take() {
                    // The scene still holds the old position this frame — skip
                    // the read-back, or the teleport is undone before it lands.
                    b.pos = tp;
                    if b.drive != crate::nav_api::Drive::None {
                        teleports.push((b.entity, tp));
                    }
                    continue;
                }
                // The node is the truth: whatever else moved it (physics, a
                // parent, a cutscene) wins over the agent.
                let world = crate::api::world_transform_of(&scene, b.entity).translation;
                b.pos = [world.x, world.y, world.z];
                let Some(agent) = agents.crowd.agent_mut(*id) else { continue };
                agent.pos = match mesh.as_ref() {
                    Some(m) => m.to_local(b.pos),
                    None => [world.x as f32, world.y as f32, world.z as f32],
                };
                match b.target {
                    Some(t) => {
                        let local = match mesh.as_ref() {
                            Some(m) => m.to_local(t),
                            None => [t[0] as f32, t[1] as f32, t[2] as f32],
                        };
                        // Sync, not re-order: an unchanged target must not wake
                        // a Blocked agent (or re-queue a search) every frame.
                        agent.sync_target(local);
                    }
                    None => agent.stop(),
                }
            }
            gone
        };
        for id in gone {
            agents.crowd.remove(id);
            agents.bound.remove(&id);
        }
        self.write_agent_moves(teleports);

        agents.crowd.step(mesh.as_ref(), dt);

        // ---- and back out --------------------------------------------------
        let Some(mesh) = mesh.as_ref() else { return };
        let mut moves: Vec<(u32, [f64; 3])> = Vec::new();
        let mut velocities: Vec<(u32, [f32; 3])> = Vec::new();
        for (id, b) in agents.bound.iter_mut() {
            let Some(agent) = agents.crowd.agent(*id) else { continue };
            let world = mesh.to_world(agent.pos);
            b.pos = world;
            let physics = match b.drive {
                crate::nav_api::Drive::None => continue,
                crate::nav_api::Drive::Transform => false,
                crate::nav_api::Drive::Velocity => true,
                // A node with a body is driven through the body, because moving
                // its transform underneath the sim is a fight nobody wins.
                crate::nav_api::Drive::Auto => self.bodies.borrow().contains_key(&b.entity),
            };
            if physics {
                // Horizontal only: gravity, slopes and jumps stay the sim's.
                let keep = self.bodies.borrow().get(&b.entity).map(|s| s.vel[1]).unwrap_or(0.0);
                velocities.push((b.entity, [agent.vel[0], keep, agent.vel[2]]));
            } else {
                moves.push((b.entity, world));
            }
        }
        self.write_agent_moves(moves);
        for (e, v) in velocities {
            self.body_changes.borrow_mut().insert(e, v);
        }
    }

    /// Put nodes where their agents say they are: world position in, node-local
    /// translation out (through the parent chain). Shared by the per-frame
    /// drive write-back and `agent:teleport`.
    fn write_agent_moves(&self, moves: Vec<(u32, [f64; 3])>) {
        if moves.is_empty() {
            return;
        }
        let mut scene = self.scene.borrow_mut();
        for (e, world) in moves {
            let parent = crate::api::parent_world_of(&scene, e);
            let Some(tr) = scene.transforms.get(&e).copied() else { continue };
            let mut want = tr;
            want.translation = glam::DVec3::new(world[0], world[1], world[2]);
            let local = parent.inv_mul(&want).translation;
            if let Some(slot) = scene.transforms.get_mut(&e) {
                slot.translation = local;
            }
            scene.dirty.insert(e);
            // A node with a body that was asked to be moved by its transform
            // anyway: the physics writeback would stomp it, so this has to go
            // through the same teleport channel a cross-node `node.pos` write
            // does.
            if self.bodies.borrow().contains_key(&e) {
                // The body is told the world place the agent is at.
                crate::env::queue_body_pos(&self.body_pos_changes, &self.bodies, e, world);
            }
        }
    }

    /// Feed this tick's celestial snapshot (`space.*` reads it — solar demo S2).
    pub fn set_space(&self, info: crate::space_api::SpaceInfo) {
        *self.space_info.borrow_mut() = info;
    }

    /// The names `space.bodies()` lists right now, in its order.
    pub fn space_body_names(&self) -> Vec<String> {
        self.space_info.borrow().bodies.iter().map(|b| b.name.clone()).collect()
    }

    /// Each body `space.bodies()` lists: (name, sphere of influence).
    pub fn space_body_spheres(&self) -> Vec<(String, f64)> {
        self.space_info.borrow().bodies.iter().map(|b| (b.name.clone(), b.soi)).collect()
    }

    /// Feed this frame's active game camera + viewport (`camera.worldToScreen`
    /// reads it). Fed every frame regardless of focus, so the map can pick.
    /// The `camera.transition` calls scripts made since the last take, for the
    /// active 2D camera.
    pub fn take_camera_transitions(&self) -> Vec<crate::view_api::CameraTransitionRequest> {
        std::mem::take(&mut self.camera_transitions.borrow_mut().requests)
    }

    /// Transition functions whose moment has come: they run in the next frame's
    /// scripts, before `update`.
    pub fn camera_transition_due(&self, ids: impl IntoIterator<Item = u64>) {
        self.camera_transitions.borrow_mut().due.extend(ids);
    }

    /// Whether the active camera is in a transition, for `camera.transitioning()`.
    pub fn set_camera_transitioning(&self, on: bool) {
        self.camera_transitions.borrow_mut().active = on;
    }

    pub fn set_view(&self, info: crate::view_api::ViewInfo) {
        *self.view_info.borrow_mut() = info;
    }

    /// The game viewport's size in pixels, as the renderer last reported it
    /// — the space `draw.*` and `input.mouse()` positions are in. `None`
    /// before anything has drawn.
    pub fn view_size(&self) -> Option<[f32; 2]> {
        let v = self.view_info.borrow();
        (v.valid && v.vp_h > 0.0 && v.vp_w > 0.0).then_some([v.vp_w, v.vp_h])
    }

    /// The game viewport's width over height, as the renderer last reported
    /// it. `None` before anything has drawn.
    pub fn view_aspect(&self) -> Option<f32> {
        let v = self.view_info.borrow();
        (v.valid && v.vp_h > 0.0 && v.vp_w > 0.0).then(|| v.vp_w / v.vp_h)
    }

    /// Drain a pending `space.warp(m)` request (the editor applies + clamps it).
    pub fn take_warp_request(&self) -> Option<f64> {
        self.warp_request.borrow_mut().take()
    }

    /// Tell `app.*` what the game currently is — its title, its version and the
    /// video settings a player can change.
    ///
    /// Pushed by the driver rather than reached for, because these live in the
    /// project config, which the script layer has no business knowing about.
    pub fn set_app_info(&self, info: crate::app_api::AppInfo) {
        *self.app_info.borrow_mut() = info;
    }

    /// Drain what `app.*` asked for this frame — a quit, a video setting, or
    /// nothing, which is the usual answer.
    pub fn take_app_requests(&self) -> crate::app_api::AppRequests {
        std::mem::take(&mut *self.app_requests.borrow_mut())
    }

    /// Drain a pending `physics.pause(on)` request (the editor gates its step).
    /// `physics.ignorePair` requests since the last call, in call order.
    pub fn take_ignore_pairs(&self) -> Vec<(u32, u32, Option<f32>)> {
        std::mem::take(&mut *self.ignore_pairs.borrow_mut())
    }

    pub fn take_physics_pause_request(&self) -> Option<bool> {
        self.physics_pause_request.borrow_mut().take()
    }

    /// Gameplay ticks a script asked to frame-step through `physics.step([n])`.
    pub fn take_frame_steps(&self) -> u32 {
        self.frame_step_request.replace(0)
    }

    /// How many terrain edits the engine has taken from scripts and not yet
    /// applied: what `terrain.pending()` adds to the ones still queued here.
    pub fn set_terrain_edits_queued(&self, n: usize) {
        self.terrain_queued.set(n);
    }

    /// The planet generator version a script's planet is made by when its
    /// options name none: the project's, so an upgraded project's worlds and
    /// its questions about their rivers and lakes stay as they were. A new
    /// host has the current one.
    pub fn set_terrain_generator(&self, v: u32) {
        self.terrain_generator.set(v);
    }

    /// The `terrain.setWaterLevel` calls made since the last take, in order.
    pub fn take_terrain_water_levels(&self) -> Vec<(u32, crate::terrain_api::TerrainWaterRule)> {
        std::mem::take(&mut *self.terrain_water_levels.borrow_mut())
    }

    /// The `terrain.impostorAt` calls made since the last take, in order: a
    /// terrain id and its rule, `None` for the default.
    pub fn take_terrain_impostors(&self) -> Vec<(u32, Option<crate::terrain_api::ImpostorRule>)> {
        std::mem::take(&mut *self.terrain_impostors.borrow_mut())
    }

    /// Mirror the background terrain worker's state into `terrain.busy()`.
    pub fn set_terrain_busy(&self, on: bool) {
        self.terrain_busy.set(on);
    }

    /// The ground not made yet, for `terrain.ready` and `terrain.raycast`:
    /// every terrain body generating, streaming in or put away, as a sphere
    /// holding all of its ground. Published each frame beside
    /// [`Self::set_terrain_busy`].
    pub fn set_terrain_unmade(&self, regions: Vec<crate::terrain_api::UnmadeRegion>) {
        *self.terrain_unmade.borrow_mut() = regions;
    }

    /// The `terrain.chunkInfo` calls since the last take, each answered with
    /// [`crate::ChunkAsk::answer`] once the frame's terrain meshing has run.
    pub fn take_terrain_chunk_asks(&self) -> Vec<crate::ChunkAsk> {
        self.terrain_chunks.borrow_mut().take_asks()
    }

    /// The `terrain.remeshChunk` calls since the last take: a terrain and a
    /// world point whose chunk is to be meshed again.
    pub fn take_terrain_remesh_asks(&self) -> Vec<(crate::TerrainRef, [f64; 3])> {
        self.terrain_chunks.borrow_mut().take_remesh()
    }

    /// Publish, per terrain id, the share of its ground in the camera's view
    /// drawn at the detail it stays at, for `terrain.viewReady`. Each frame,
    /// beside [`Self::set_terrain_unmade`].
    pub fn set_terrain_view_ready(&self, shares: std::collections::HashMap<u32, f32>) {
        *self.terrain_view.borrow_mut() = shares;
    }

    /// Publish the palette slots' Materials for `terrain.slotMaterial`, one
    /// entry per slot (`None`: the slot draws with its terrain's). Sets a
    /// script has made and the engine not yet taken stay laid over it, so
    /// a read never goes back on what the script just set.
    pub fn set_terrain_slot_materials(&self, view: Vec<Option<floptle_core::Material>>) {
        let mut s = self.terrain_slots.borrow_mut();
        s.view = view;
        let sets = s.sets.clone();
        for (i, m) in sets {
            if let Some(v) = s.view.get_mut(i) {
                *v = m;
            }
        }
    }

    /// The palette slots scripts gave a friction (`terrain.setSlotFriction`),
    /// as `(slot, friction)` with the slot as voxels are painted (1-based).
    pub fn terrain_slot_friction(&self) -> Vec<(u8, f32)> {
        let s = self.terrain_slots.borrow();
        s.friction.iter().enumerate().filter_map(|(i, f)| f.map(|f| ((i + 1).min(255) as u8, f))).collect()
    }

    /// The slot Materials scripts set since the last take, in order, 0-based
    /// (`None`: the slot's Material taken away).
    pub fn take_terrain_slot_sets(&self) -> Vec<(usize, Option<floptle_core::Material>)> {
        std::mem::take(&mut self.terrain_slots.borrow_mut().sets)
    }

    /// The `terrain.prepare` asks since the last take: world-space spheres
    /// whose stand-in ground a game wants made exactly, each with where every
    /// terrain was when the script asked.
    pub fn take_terrain_prepares(&self) -> Vec<crate::terrain_api::PrepareAsk> {
        std::mem::take(&mut *self.terrain_prepare.borrow_mut())
    }

    /// Terrain edits refused for a full queue since this host was made — what
    /// `perf.counts().terrainDropped` reports.
    pub fn terrain_edits_dropped(&self) -> u64 {
        self.terrain_dropped.get()
    }

    /// Record a terrain edit that landed in the ground, for
    /// `terrain.editSerial` / `terrain.editsSince`. Called by the engine
    /// for every edit that changed voxels, whoever made it.
    pub fn push_terrain_edit(&self, edit: crate::terrain_api::TerrainEdit) {
        self.terrain_edit_feed.borrow_mut().push(edit);
    }

    /// Every terrain edit recorded so far is in the copy the queries read
    /// (`terrain.landedSerial`). Call once that copy has been written, never
    /// before: the serial is a promise that a query reads the edit.
    pub fn mark_terrain_edits_landed(&self) {
        self.terrain_edit_feed.borrow_mut().mark_landed();
    }

    /// `terrain.landedSerial()`: the last edit whose ground the queries read.
    pub fn terrain_landed_serial(&self) -> u64 {
        self.terrain_edit_feed.borrow().landed()
    }

    /// The landed terrain edits after `since`, as `terrain.editsSince` sees
    /// them, or `None` when some have already left the feed.
    pub fn terrain_edits_since(&self, since: u64) -> Option<Vec<crate::terrain_api::TerrainEdit>> {
        self.terrain_edit_feed.borrow().since(since).map(|it| it.cloned().collect())
    }

    /// Mirror the editor's physics-paused state into `physics.isPaused()`.
    pub fn set_physics_paused(&self, on: bool) {
        self.physics_paused.set(on);
    }

    /// Drain the animator commands scripts queued this frame — the editor applies
    /// them to the controller runtimes before advancing them.
    pub fn take_anim_commands(&self) -> Vec<(u32, AnimCmd)> {
        std::mem::take(&mut *self.anim_commands.borrow_mut())
    }

    /// Feed each particle node's live state for this frame (before `run`), so scripts
    /// can read `node:particles():isPlaying()` / `:alive()`.
    pub fn set_vfx_info(&self, map: HashMap<u32, VfxInfo>) {
        *self.vfx_info.borrow_mut() = map;
    }

    /// Drain the particle commands scripts queued this frame — the editor applies
    /// them to the live VFX instances before advancing them.
    pub fn take_vfx_commands(&self) -> Vec<(u32, VfxCmd)> {
        std::mem::take(&mut *self.vfx_commands.borrow_mut())
    }

    /// Feed the audio playback mirror for this frame (before `run`), so scripts
    /// can read `sound:isPlaying()` / `node:sound():position()` / ….
    pub fn set_audio_info(&self, info: crate::AudioInfo) {
        *self.audio_info.borrow_mut() = info;
    }

    /// Drain the audio commands scripts queued this frame — the editor applies
    /// them to the audio engine the same frame.
    pub fn take_audio_commands(&self) -> Vec<crate::AudioCmd> {
        std::mem::take(&mut *self.audio_commands.borrow_mut())
    }

    /// Drain the debug-draw commands scripts queued this frame (`gizmo.*`) — the
    /// editor projects and paints them over the viewport for one frame.
    pub fn take_gizmos(&self) -> Vec<GizmoCmd> {
        std::mem::take(&mut *self.gizmos.borrow_mut())
    }

    /// Drain the one-shot effects scripts requested this frame (`spawnEffect(...)`):
    /// (asset key, world position). The editor spawns a detached instance for each.
    pub fn take_spawn_effects(&self) -> Vec<crate::SpawnedEffect> {
        std::mem::take(&mut *self.spawn_effects.borrow_mut())
    }

    /// Drain the prefab instances scripts requested via `spawn(...)`. The driver
    /// spawns each subtree, then calls [`Self::call_spawn_callback`] per request.
    /// Drain queued `nav.rebake(...)` requests. See [`crate::NavRebakeRequest`].
    /// Every decal laid, for the editor to batch and draw.
    pub fn decals(&self) -> &Rc<RefCell<crate::decal_api::DecalStore>> {
        &self.decals
    }

    /// Take every decal off the world: Play starting or stopping.
    pub fn clear_decals(&self) {
        self.decals.borrow_mut().clear();
        self.profile.borrow_mut().set_decal_counts(0, 0);
    }

    /// Whether a script switched a node on or off since the last call.
    /// The region streaming's link with the scripts (`stream.*`).
    pub fn stream_link(&self) -> &crate::SharedStream {
        &self.stream
    }

    /// Name switched-off nodes something outside the scripts moved (the
    /// physics writes a switched-off body's pose back, so one on a moving
    /// planet rides it): the scripts' copy of the scene, which skips
    /// switched-off nodes, takes their transforms on its next pass. A few
    /// entities a frame at most; what is never built is never named.
    pub fn note_moved_while_off(&self, ents: impl IntoIterator<Item = floptle_core::Entity>) {
        self.off_moved.borrow_mut().extend(ents);
    }

    pub fn take_enabled_toggled(&self) -> bool {
        self.enabled_toggled.replace(false)
    }

    /// Whether a script switched a node on or off since the physics was last
    /// told, without clearing it ([`Self::take_enabled_toggled`] does).
    pub fn enabled_toggled(&self) -> bool {
        self.enabled_toggled.get()
    }

    pub fn take_nav_rebakes(&self) -> Vec<crate::NavRebakeRequest> {
        std::mem::take(&mut *self.nav_rebakes.borrow_mut())
    }

    pub fn take_spawn_requests(&self) -> Vec<crate::SpawnRequest> {
        std::mem::take(&mut *self.spawn_requests.borrow_mut())
    }

    /// The game's per-frame spawn budget in ms (`spawnBudget`), or `None` to
    /// make every spawn the frame it was asked for.
    pub fn spawn_budget_ms(&self) -> Option<f64> {
        self.lua.app_data_ref::<Rc<SpawnPacing>>().and_then(|p| p.budget.get())
    }

    /// How many spawns the engine holds for later frames, for `spawnPending`.
    /// At zero, with nothing queued here either, the `spawnDone` callbacks
    /// waiting run, once each.
    pub fn set_spawns_waiting(&mut self, world: &mut World, n: usize) {
        let ready = {
            let Some(p) = self.lua.app_data_ref::<Rc<SpawnPacing>>() else { return };
            p.waiting.set(n);
            if n > 0 || !self.spawn_requests.borrow().is_empty() || p.done.borrow().is_empty() {
                return;
            }
            std::mem::take(&mut *p.done.borrow_mut())
        };
        let _budget = self.budget.arm();
        for cb in ready {
            if let Ok(f) = self.lua.registry_value::<mlua::Function>(&cb)
                && let Err(err) = f.call::<()>(())
            {
                self.record_error("spawn", format!("spawnDone callback: {err}"));
            }
            let _ = self.lua.remove_registry_value(cb);
        }
        self.flush_writes(world);
    }

    /// Drain queued `createNode(...)` requests (see the spawn drain).
    pub fn take_create_requests(&self) -> Vec<crate::CreateRequest> {
        std::mem::take(&mut *self.create_requests.borrow_mut())
    }

    /// Drain queued `terrain.generatePlanet` requests — heavyweight; run them
    /// on a background thread and adopt the fields when they arrive.
    pub fn take_terrain_generates(&self) -> Vec<(u32, floptle_field::procgen::PlanetFill)> {
        std::mem::take(&mut *self.terrain_generates.borrow_mut())
    }

    /// The game's save-slot terrain directory (`terrain.saveDir(path)`), or None
    /// when unset (editor-authoring mode — fields live in the project). Read by
    /// the residency streamer every load/evict.
    pub fn terrain_save_dir(&self) -> Option<String> {
        self.terrain_save_dir.borrow().clone()
    }

    /// [`terrain_save_dir`](Self::terrain_save_dir) on disk: beside the
    /// `save.*` slots, or under the player's folder for a `user://` path.
    pub fn terrain_save_path(&self) -> Option<PathBuf> {
        let sd = self.terrain_save_dir.borrow().clone()?;
        Some(crate::terrain_api::save_dir_path(&self.paths, &sd))
    }

    /// Reset the save-slot terrain dir (Play stop — a slot never outlives its run).
    pub fn clear_terrain_save_dir(&self) {
        *self.terrain_save_dir.borrow_mut() = None;
    }

    /// Is the save slot still in use: a terrain body in the world that could
    /// stream from it or into it, or a checkpoint still writing? Published each
    /// frame beside [`Self::set_terrain_busy`]. While it is not (a menu scene
    /// the game left its world for), `terrain.deleteSaveDir` may delete the
    /// active slot, and releases it.
    pub fn set_terrain_save_dir_in_use(&self, on: bool) {
        self.terrain_save_dir_in_use.set(on);
    }

    /// Drain this frame's `terrain.warm(name)` requests — body names whose
    /// terrain must be resident regardless of gameplay-anchor distance
    /// (immediate mode: callers re-warm every frame, e.g. the map's focus).
    /// What terrain detail follows instead of the render camera, if a script
    /// named one (`terrain.lodAnchor`).
    pub fn terrain_lod_anchor(&self) -> Option<crate::terrain_api::LodAnchor> {
        *self.terrain_lod_anchor.borrow()
    }

    /// Set what `terrain.lodAnchor` would, from the engine side.
    pub fn set_terrain_lod_anchor(&self, a: Option<crate::terrain_api::LodAnchor>) {
        *self.terrain_lod_anchor.borrow_mut() = a;
    }

    /// The milliseconds of script terrain edits to land a frame: the game's
    /// `terrain.editBudget`, else the default.
    pub fn terrain_edit_budget_ms(&self) -> f64 {
        self.terrain_edit_budget.get().unwrap_or(crate::terrain_api::TERRAIN_EDIT_BUDGET_MS)
    }

    /// Set what `terrain.editBudget` would, from the engine side (`None` is
    /// the default).
    pub fn set_terrain_edit_budget(&self, ms: Option<f64>) {
        self.terrain_edit_budget.set(ms);
    }

    pub fn take_terrain_warm(&self) -> Vec<String> {
        std::mem::take(&mut *self.terrain_warm.borrow_mut())
    }

    /// Drain the one-shot `terrain.flush()` request (write dirty resident
    /// fields to the save slot now — checkpoints, exit-to-menu).
    pub fn take_terrain_flush(&self) -> bool {
        std::mem::take(&mut *self.terrain_flush.borrow_mut())
    }

    /// Drain the `terrain.copySaveDir` calls that wait for the active slot's
    /// edits to be written back before its files are copied.
    pub fn take_terrain_copies(&self) -> Vec<crate::terrain_api::TerrainCopy> {
        std::mem::take(&mut *self.terrain_copies.borrow_mut())
    }

    /// Where a terrain save slot path is on disk.
    pub fn terrain_save_dir_on_disk(&self, sd: &str) -> std::path::PathBuf {
        crate::terrain_api::terrain_save_dir_on_disk(&self.paths, sd)
    }

    /// Invoke `cb` with a fresh handle for `eid` — the shared callback shape
    /// used by both `spawn(...)` and `createNode(...)` drains.
    pub fn call_create_callback(
        &mut self,
        world: &mut World,
        cb: mlua::RegistryKey,
        e: floptle_core::Entity,
    ) {
        self.call_spawn_callback(world, cb, e.index(), &[e]);
    }

    /// Drain this tick's `draw.line(...)` segments (immediate mode — the editor
    /// replaces its line list with each tick's drain, so an idle script clears).
    /// Whether a game asked for its lines at full resolution (`draw.nativeLines`).
    pub fn native_lines(&self) -> bool {
        self.native_lines.get()
    }

    pub fn take_draw_lines(&self) -> Vec<crate::DrawLine> {
        std::mem::take(&mut *self.draw_lines.borrow_mut())
    }

    /// Drain this tick's filled triangles (`draw.tri/cone/disc`).
    pub fn take_draw_tris(&self) -> Vec<crate::DrawTri> {
        std::mem::take(&mut *self.draw_tris.borrow_mut())
    }

    /// Drain this tick's textured quads (`draw.quad`).
    pub fn take_draw_quads(&self) -> Vec<crate::DrawQuad> {
        std::mem::take(&mut *self.draw_quads.borrow_mut())
    }

    /// Drain this tick's screen-space rectangles (`draw.rect/rectOutline`).
    pub fn take_draw_rects(&self) -> Vec<crate::DrawRect> {
        std::mem::take(&mut *self.draw_rects.borrow_mut())
    }

    /// How long one pass into Lua may run before the script is stopped —
    /// see [`crate::budget`]. The editor and the player use the default; a
    /// dedicated server sets a shorter one.
    pub fn set_script_budget(&self, limit: std::time::Duration) {
        self.budget.set_limit(limit);
    }

    /// The budget in force — see [`Self::set_script_budget`].
    pub fn script_budget(&self) -> std::time::Duration {
        self.budget.limit()
    }

    /// The file a node's script `name` runs from: `<scripts_dir>/<name>.lua`,
    /// or the same under a linked package's script folder — the lookup the
    /// scripts themselves use. The editor reads it to open or show the file.
    pub fn script_path(&self, scripts_dir: &Path, name: &str) -> PathBuf {
        resolve_script_path(scripts_dir, &self.extra_script_dirs, name)
    }

    /// Where `http.*` may connect — see [`crate::http_policy`]. The driver
    /// sets it once, before Play: `allow_local` for the editor's own Play and
    /// nothing else. A host that is never told refuses local addresses.
    pub fn set_http_policy(&self, policy: crate::HttpPolicy) {
        self.http.borrow_mut().set_policy(policy);
    }

    /// Play started / stopped. `http.*` and `openUrl` refuse outside Play, and
    /// Stop cancels every request in flight — a callback from the last session
    /// closes over nodes that no longer exist, so delivering it into a fresh
    /// Play is how one run inherits the previous one's network.
    pub fn set_playing(&self, playing: bool) {
        self.http.borrow_mut().set_playing(playing);
        // The account's session survives Stop — it is the player's, stored in
        // the OS keyring, and signing in again every time you press Play would
        // be absurd. Only the callbacks and an unfinished sign-in are dropped.
        self.account.borrow_mut().set_playing(playing);
        if !playing {
            self.preloads.borrow_mut().cancel_all();
            self.camera_transitions.borrow_mut().cancel_all();
            self.terrain_planet.borrow_mut().cancel_all();
            self.terrain_chunks.borrow_mut().cancel_all();
            self.textures.borrow_mut().reset();
            self.meshes.borrow_mut().reset();
            self.captures.borrow_mut().cancel_all();
            self.compute.borrow_mut().reset();
            self.files.borrow_mut().cancel_all();
            self.writes.borrow_mut().cancel_all();
            // A budget is the session's, like the other settings a game sets.
            self.particle_budget.set(None);
            self.terrain_stats.borrow_mut().shape = None;
        }
        // Stop drops every leaderboard callback still waiting, for the same
        // reason as `http.*` — the backend's own request stays in flight and
        // its result lands on nothing. A `steam.onPersonaChanged` registered
        // last session goes too; scripts re-register in `start`.
        if !playing {
            self.steam_state.borrow_mut().cancel_all();
        }
    }

    /// A scene load mid-session: same rule as Stop for anything on the wire.
    pub fn cancel_web_requests(&self) {
        // What a script made to last the scene (`scene = true`) goes with it.
        self.meshes.borrow_mut().release_owned(true, &|_| true);
        self.textures.borrow_mut().release_owned(true, &|_| true);
        self.http.borrow_mut().cancel_all();
        self.account.borrow_mut().cancel_all();
        self.preloads.borrow_mut().cancel_all();
        self.terrain_planet.borrow_mut().cancel_all();
        self.terrain_chunks.borrow_mut().cancel_all();
        self.textures.borrow_mut().cancel_all();
        self.captures.borrow_mut().cancel_all();
        self.compute.borrow_mut().reset();
        self.files.borrow_mut().cancel_all();
        self.steam_state.borrow_mut().cancel_all();
    }

    /// How many web requests are still waiting on a reply (`http.inFlight()`).
    pub fn web_requests_in_flight(&self) -> usize {
        self.http.borrow().in_flight()
    }

    /// Drain this tick's screen-space strings (`draw.text`).
    pub fn take_draw_texts(&self) -> Vec<crate::DrawText> {
        std::mem::take(&mut *self.draw_texts.borrow_mut())
    }

    /// Feed this frame's solved UI element rects in window physical pixels
    /// (entity index → [x, y, w, h]); `node:uiRect()` reads it. Window, not
    /// viewport-local, so it lines up with `input.mouse()`.
    pub fn set_ui_rects(&self, map: HashMap<u32, [f32; 4]>) {
        *self.ui_rects.borrow_mut() = map;
    }

    /// An element's screen rect from the last UI pass (`node:uiRect()`).
    pub fn ui_rect(&self, id: u32) -> Option<[f32; 4]> {
        self.ui_rects.borrow().get(&id).copied()
    }

    /// Drain the nodes scripts asked to remove via `destroy(...)` (entity indices).
    pub fn take_destroy_requests(&self) -> Vec<u32> {
        std::mem::take(&mut *self.destroy_queue.borrow_mut())
    }

    /// Apply this pass's `ui.make(...)` calls: reconcile each described tree
    /// against the world, install the behaviour closures on whichever entities
    /// the described elements turned out to be, and report the elements that
    /// are no longer described so the caller's destroy path can take them.
    ///
    /// Returns the entity indices to destroy. They are not despawned here: a
    /// made container can carry a repeater, whose rows are ordinary prefabs
    /// with scripts and physics, and the driver's destroy is the one path that
    /// knows how to unwind those.
    pub fn apply_ui_makes(&mut self, world: &mut World) -> Vec<u32> {
        let reqs = std::mem::take(&mut *self.ui_makes.borrow_mut());
        if reqs.is_empty() {
            return Vec::new();
        }
        let mut destroy = Vec::new();
        for req in reqs {
            let out = crate::ui_make::reconcile(world, req.container, &req.roots);
            destroy.extend(out.destroy);
            let mut handlers = self.ui_handlers.borrow_mut();
            // What this description asked for, so anything it did not ask for
            // can be taken off afterwards.
            let mut asked: std::collections::HashSet<(u32, &'static str)> =
                std::collections::HashSet::new();
            for (path, hook, f) in req.hooks {
                let Some((_, e)) = out.bound.iter().find(|(p, _)| *p == path) else {
                    // The described element it belonged to didn't survive
                    // parsing into a node — drop the closure rather than leak
                    // its registry slot.
                    let _ = self.lua.remove_registry_value(f);
                    continue;
                };
                asked.insert((*e, hook));
                // Re-describing a screen replaces its handlers: the closure is
                // freshly made every call and captures this call's values, so
                // keeping the old one would run against stale state.
                if let Some(old) = handlers.insert((*e, hook.to_string()), f) {
                    let _ = self.lua.remove_registry_value(old);
                }
            }
            // …and removes the ones it stopped asking for. Reconcile reuses
            // entities, so an element that was a buy button and is now a
            // sold-out label is the same entity with no `clicked` in its new
            // description — and it kept answering the old closure. Clicking one
            // thing did another thing's job, which reads from the outside as
            // the menu selecting the wrong row, intermittently, depending on
            // what the screen happened to show last.
            //
            // Scoped to the elements this call described (`out.bound`), so a
            // second `ui.make` on another container never disarms this one's.
            let stale: Vec<(u32, String)> = handlers
                .keys()
                .filter(|(e, hook)| {
                    out.bound.iter().any(|(_, b)| b == e)
                        && !asked.iter().any(|(ae, ah)| ae == e && ah == hook)
                })
                .cloned()
                .collect();
            for k in stale {
                if let Some(f) = handlers.remove(&k) {
                    let _ = self.lua.remove_registry_value(f);
                }
            }
        }
        destroy
    }

    /// Throw away queued `ui.make(...)` calls without applying them, freeing
    /// their closures. Returns how many were dropped.
    ///
    /// Edit mode: a made tree is runtime content — conjured from data the game
    /// is holding right now — and materialising it into the open scene would
    /// put engine-built nodes in a file about to be saved. Same rule as a
    /// repeater's rows, for the same reason.
    pub fn discard_ui_makes(&mut self) -> usize {
        let reqs = std::mem::take(&mut *self.ui_makes.borrow_mut());
        let n = reqs.len();
        for req in reqs {
            for (_, _, f) in req.hooks {
                let _ = self.lua.remove_registry_value(f);
            }
        }
        n
    }

    /// Forget the behaviour closures on entities that no longer exist.
    ///
    /// Called with the set that just went away rather than sweeping every
    /// frame: entity indices are reused, so a handler left behind by a
    /// destroyed element would fire on whatever node inherits its slot.
    pub fn drop_ui_handlers(&mut self, gone: &[u32]) {
        if gone.is_empty() {
            return;
        }
        let dead: Vec<(u32, String)> = self
            .ui_handlers
            .borrow()
            .keys()
            .filter(|(e, _)| gone.contains(e))
            .cloned()
            .collect();
        for k in dead {
            if let Some(f) = self.ui_handlers.borrow_mut().remove(&k) {
                let _ = self.lua.remove_registry_value(f);
            }
        }
        // A `ui.on` listener dies with either end: the element it watches (same
        // index-reuse reasoning as above) or the script that registered it — a
        // menu manager that has been destroyed should stop answering buttons,
        // and its closure still holds its whole environment alive.
        let orphans: Vec<crate::UiListener> = {
            let mut ls = self.ui_listeners.borrow_mut();
            let (dead, live) = std::mem::take(&mut *ls)
                .into_iter()
                .partition(|l| gone.contains(&l.e) || gone.contains(&l.owner.0));
            *ls = live;
            dead
        };
        for l in orphans {
            let _ = self.lua.remove_registry_value(l.f);
        }
    }

    /// Report `ui.on(...)` registrations aimed at an element that can't fire
    /// the hook — the one mistake this API makes easy, and the one that leaves
    /// nothing at all to look at.
    ///
    /// Deferred to here rather than checked inside `ui.on` because the element
    /// may not exist yet when the call runs (a `ui.make` screen is described in
    /// the same pass it is built). An element we can't find is left alone; only
    /// one we can see, and can see doesn't listen, is worth a word.
    fn check_ui_listeners(&mut self, world: &World) {
        let pending: Vec<(u32, String)> = std::mem::take(&mut *self.ui_listener_checks.borrow_mut());
        for (eid, hook) in pending {
            let Some(&ent) = self.scene.borrow().ents.get(&eid) else { continue };
            let Some(spec) = world.get::<floptle_ui::ElementSpec>(ent) else { continue };
            if crate::ui_make::hook_reaches(spec, &hook) {
                continue;
            }
            let name = world
                .get::<floptle_core::Name>(ent)
                .map(|n| n.0.clone())
                .unwrap_or_else(|| "element".into());
            let needs = crate::ui_make::hook_needs(&hook);
            self.logs.borrow_mut().push(crate::ScriptLog {
                level: crate::LogLevel::Warn,
                msg: format!(
                    "ui.on(\"{name}\", \"{hook}\", …): \"{name}\" doesn't take that \
                     interaction, so the listener will never fire — turn on {needs}."
                ),
                source: None,
            });
        }
    }

    /// Forget the `ui.on` listeners a `(node, script)` instance registered —
    /// it is being rebuilt (hot reload) or has gone away.
    ///
    /// Registering replaces (same owner, element and hook), so a reload that
    /// re-registers is already clean. This is for the reload that does not:
    /// delete the `ui.on` line, save, and the old closure would otherwise keep
    /// answering that button until the scene changed.
    fn drop_ui_listeners_of(&mut self, key: &(u32, String)) {
        let orphans: Vec<crate::UiListener> = {
            let mut ls = self.ui_listeners.borrow_mut();
            if !ls.iter().any(|l| l.owner == *key) {
                return;
            }
            let (dead, live) =
                std::mem::take(&mut *ls).into_iter().partition(|l| l.owner == *key);
            *ls = live;
            dead
        };
        for l in orphans {
            let _ = self.lua.remove_registry_value(l.f);
        }
    }

    /// Invoke a `spawn(...)` request's callback with the freshly spawned root's
    /// node handle. The new nodes are mirrored first (they didn't exist at the
    /// last sync) and the callback's writes are flushed straight back — so
    /// `spawn("bullet", p, function(b) b.vx = 40 end)` lands the same frame.
    ///
    /// **`new` is the entities this spawn created, and only those.** This used to
    /// re-mirror the whole scene per spawn, which is fine for a bullet and
    /// quadratic for a script that builds a level: a streamer spawning ~800
    /// nodes a chunk into a 7,000-node scene would rebuild a twenty-collection
    /// table 800 times to add 800 rows to it.
    /// The full write flush runs (not just transforms): a `createNode` callback
    /// configures its node with the construction API (`setTerrain`/`setCelestial`/
    /// `setPrimitive`/…), and those are RichSet-queued — in the play loop the next
    /// pass's flush would catch them a tick late, but an editor action drain has
    /// no next pass, and the components simply never landed (the "generated field
    /// … but no node carries it" bug: generator bodies stayed Matter::Empty).
    pub fn call_spawn_callback(
        &mut self,
        world: &mut World,
        cb: mlua::RegistryKey,
        eid: u32,
        new: &[floptle_core::Entity],
    ) {
        let _budget = self.budget.arm();
        self.sync_new_entities(world, new);
        self.load_spawned_scripts(world, new);
        let Ok(f) = self.lua.registry_value::<mlua::Function>(&cb) else { return };
        let Ok(node) = new_node_handle(&self.lua, eid) else { return };
        if let Err(err) = f.call::<()>(node) {
            self.record_error("spawn", format!("spawn callback: {err}"));
        }
        let _ = self.lua.remove_registry_value(cb);
        self.flush_writes(world);
    }

    /// Load the scripts on nodes a spawn just made, before its callback runs.
    ///
    /// Their file-scope code runs and their functions are there, so the
    /// callback can hand a spawned object its setup data through its script
    /// handle (`b:getScript("crew").bind(id)`). Waiting for the next pass, the
    /// handle read nil and the call was lost. `start` still runs on the next
    /// pass, with the node's other hooks; only the chunk runs early.
    fn load_spawned_scripts(&mut self, world: &World, new: &[floptle_core::Entity]) {
        let Some(dir) = self.last_scripts_dir.clone() else { return };
        for &e in new {
            if floptle_core::is_disabled(world, e) {
                continue;
            }
            let Some(scripts) = world.get::<Scripts>(e) else { continue };
            for inst in scripts.0.iter().filter(|i| i.enabled) {
                if self.ensure_instance(e, &inst.kind, &dir) {
                    self.seed_params(e, &inst.kind, &inst.params, &inst.refs, &inst.strs);
                }
            }
        }
    }

    /// Run a callback after re-mirroring the whole scene.
    ///
    /// The expensive one, kept for the case that needs it: an assembly split
    /// does not add nodes so much as re-parent existing ones, and the
    /// incremental path only ever inserts — it cannot correct a `parent` that
    /// changed. A split is one event when a vessel comes apart, not one per node
    /// of a level being built, so the cost is in the right place.
    ///
    /// The callback is an entry into Lua of its own, armed like every other:
    /// the pass budget bounds it, and the script sampler's clock starts at
    /// its first line. Unarmed, it ran on as part of the pass before it, and
    /// the split's own engine work (tens of ms on a big craft) was charged to
    /// the callback's first line.
    pub fn call_resync_callback(&mut self, world: &mut World, cb: mlua::RegistryKey, eid: u32) {
        self.sync_scene(world);
        let _budget = self.budget.arm();
        let Ok(f) = self.lua.registry_value::<mlua::Function>(&cb) else { return };
        let Ok(node) = new_node_handle(&self.lua, eid) else { return };
        if let Err(err) = f.call::<()>(node) {
            self.record_error("spawn", format!("spawn callback: {err}"));
        }
        let _ = self.lua.remove_registry_value(cb);
        self.flush_writes(world);
    }

    /// Discard an unused callback registry key (a split that failed).
    pub fn drop_registry_value(&self, cb: mlua::RegistryKey) {
        let _ = self.lua.remove_registry_value(cb);
    }

    /// Call `func(node)` on every script instance attached to entity `eid` whose
    /// environment defines it — the dispatch path for animation clip events.
    /// Missing functions are fine (an event can target one script of several).
    /// Runs after `run()`, so any transform writes the handler makes are
    /// flushed back to the ECS here (the next `run` would otherwise wipe them
    /// when it re-syncs the mirror).
    pub fn call_function(&mut self, world: &mut World, eid: u32, func: &str) {
        let _budget = self.budget.arm();
        let targets: Vec<(String, Table)> = self
            .envs
            .borrow()
            .iter()
            .filter(|((id, _), _)| *id == eid)
            .filter_map(|((_, kind), key)| Some((kind.clone(), self.env_of(key)?)))
            .collect();
        let mut called = false;
        for (kind, env) in targets {
            // raw_get: the env's metatable falls through to the Lua globals,
            // and an event must never mis-dispatch to a stdlib/global name.
            let Ok(Some(f)) = env.raw_get::<Option<mlua::Function>>(func) else { continue };
            let node = match new_node_handle(&self.lua, eid) {
                Ok(n) => n,
                Err(_) => continue,
            };
            called = true;
            if let Err(err) = f.call::<()>(node) {
                self.record_error(&kind, format!("{kind}: anim event {func}: {err}"));
            }
        }
        if called {
            self.flush_scene(world);
        }
    }

    /// editor actions (`--@editorButton`): run one named function of one
    /// script on one node against the (edit-mode) world. Syncs the scene
    /// mirror, builds the script's env if needed — without firing `start()`
    /// or any update pass — calls `func(node)`, and flushes every node/
    /// component write back. The editor then drains the spawn / create /
    /// terrain queues itself (that's where `createNode` and
    /// `terrain.generatePlanet` land). Returns whether the function existed.
    pub fn call_action(
        &mut self,
        world: &mut World,
        scripts_dir: &Path,
        eid: u32,
        kind: &str,
        func: &str,
    ) -> bool {
        let _budget = self.budget.arm();
        self.last_scripts_dir = Some(scripts_dir.to_path_buf());
        self.sync_scene(world);
        let Some(e) = self.scene.borrow().ents.get(&eid).copied() else {
            self.record_error(kind, format!("{kind}: editor action target node #{eid} not found"));
            return false;
        };
        if !self.ensure_instance(e, kind, scripts_dir) {
            return false;
        }
        let Some(kid) = self.kind_id(kind) else { return false };
        let Some(inst) = self.instances.get(&(eid, kid)) else { return false };
        let Ok(env) = self.lua.registry_value::<Table>(&inst.env) else { return false };
        let Ok(Some(f)) = env.raw_get::<Option<mlua::Function>>(func) else {
            self.record_error(kind, format!("{kind}: editor action '{func}' is not defined"));
            return false;
        };
        // Seed `params` from the node's stored tunables (what the Inspector
        // shows), exactly like a lifecycle tick would — an action without it
        // would read stale defaults. Reference params resolve by name.
        {
            let (params, refs, strs) = world
                .get::<Scripts>(e)
                .and_then(|s| s.0.iter().find(|i| i.kind == kind))
                .map(|i| (i.params.clone(), i.refs.clone(), i.strs.clone()))
                .unwrap_or_default();
            let resolved = self.resolve_refs(&env, &refs);
            if let Ok(t) = crate::env::params_table(&self.lua, &env, &params, &resolved, &strs) {
                let _ = env.set("params", t);
            }
        }
        let Ok(node) = new_node_handle(&self.lua, eid) else { return false };
        // An editor action is this script running, same as a lifecycle call —
        // so anything that registers by owner (`ui.on`, `net.on`) knows whose
        // it is. Without this, a `--@editorButton` that wires up a screen
        // registers listeners belonging to nobody, which nothing can unregister.
        *self.net.current.borrow_mut() = Some((eid, kind.to_string()));
        let r = f.call::<()>(node);
        *self.net.current.borrow_mut() = None;
        if let Err(err) = r {
            self.record_error(kind, format!("{kind}: {func}: {err}"));
        }
        self.flush_writes(world);
        true
    }

    /// Dispatch one collision/trigger event to every script on `eid` that
    /// defines `func` (`onCollisionEnter/Stay/Exit`, `onTriggerEnter/Stay/
    /// Exit`): called as `func(node, other, hit)` where `other` is the other
    /// node's handle and `hit = { x, y, z, nx, ny, nz }` (world point +
    /// contact normal). Same dispatch rules as anim events (raw env lookup —
    /// never a global), with a write flush when anything ran.
    #[allow(clippy::too_many_arguments)]
    pub fn call_touch(
        &mut self,
        world: &mut World,
        eid: u32,
        func: &str,
        other: u32,
        point: [f64; 3],
        normal: [f32; 3],
    ) {
        let _budget = self.budget.arm();
        let targets: Vec<(String, Table)> = self
            .envs
            .borrow()
            .iter()
            .filter(|((id, _), _)| *id == eid)
            .filter_map(|((_, kind), key)| Some((kind.clone(), self.env_of(key)?)))
            .collect();
        if targets.is_empty() {
            return;
        }
        let mut called = false;
        for (kind, env) in targets {
            let Ok(Some(f)) = env.raw_get::<Option<mlua::Function>>(func) else { continue };
            // Something touched it: a sleeping script hears about it, and is
            // awake again for whatever it decides to do next.
            self.sleepers.borrow_mut().wake(eid, Some(&kind));
            let (Ok(node), Ok(other)) =
                (new_node_handle(&self.lua, eid), new_node_handle(&self.lua, other))
            else {
                continue;
            };
            let hit = match self.lua.create_table() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let _ = hit.set("x", point[0]);
            let _ = hit.set("y", point[1]);
            let _ = hit.set("z", point[2]);
            let _ = hit.set("nx", normal[0] as f64);
            let _ = hit.set("ny", normal[1] as f64);
            let _ = hit.set("nz", normal[2] as f64);
            called = true;
            *self.net.current.borrow_mut() = Some((eid, kind.clone()));
            let result = f.call::<()>((node, other, hit));
            *self.net.current.borrow_mut() = None;
            if let Err(err) = result {
                self.record_error(&kind, format!("{kind}: {func}: {err}"));
            }
        }
        if called {
            self.flush_scene(world);
        }
    }

    /// Run `onDestroy(node)` for every script on the nodes in `ids`, which are
    /// about to go: a `destroy()`, a layer unloading. Called while the nodes
    /// still exist, so the script can read them and tidy up after itself.
    pub fn call_on_destroy_nodes(&mut self, world: &mut World, ids: &[u32]) {
        let ids: std::collections::HashSet<u32> = ids.iter().copied().collect();
        let keys: Vec<(u32, String)> =
            self.envs.borrow().keys().filter(|(id, _)| ids.contains(id)).cloned().collect();
        self.call_on_destroy(world, &keys);
    }

    /// [`Self::call_on_destroy_nodes`] for every script except those on the
    /// nodes in `keep`: a scene switch, where only persistent nodes stay.
    pub fn call_on_destroy_all_except(&mut self, world: &mut World, keep: &std::collections::HashSet<u32>) {
        let keys: Vec<(u32, String)> =
            self.envs.borrow().keys().filter(|(id, _)| !keep.contains(id)).cloned().collect();
        self.call_on_destroy(world, &keys);
    }

    /// `onDestroy(node)` once per (node, script) in `keys`, skipping any
    /// already told.
    fn call_on_destroy(&mut self, world: &mut World, keys: &[(u32, String)]) {
        let _budget = self.budget.arm();
        let mut called = false;
        for (eid, kind) in keys {
            if !self.destroy_told.insert((*eid, kind.clone())) {
                continue;
            }
            let key = (*eid, kind.clone());
            let Some(env) = self.envs.borrow().get(&key).and_then(|k| self.env_of(k)) else { continue };
            let Ok(Some(f)) = env.raw_get::<Option<mlua::Function>>("onDestroy") else { continue };
            let Ok(node) = new_node_handle(&self.lua, *eid) else { continue };
            called = true;
            *self.net.current.borrow_mut() = Some(key.clone());
            let result = f.call::<()>(node);
            *self.net.current.borrow_mut() = None;
            if let Err(err) = result {
                self.record_error(kind, format!("{kind}: onDestroy: {err}"));
            }
        }
        if called {
            self.flush_scene(world);
        }
    }

    // -------------------------------------------------------------------
    // net.* bridge (docs/multiplayer.md §8)
    // -------------------------------------------------------------------

    /// Drain the session commands scripts queued (`net.host{}`, `net.rpc`, …).
    pub fn take_net_commands(&self) -> Vec<crate::NetCmd> {
        std::mem::take(&mut *self.net.cmds.borrow_mut())
    }

    /// Mirror the live session state in for `net.role()`/`peers()`/`ping()`.
    pub fn set_net_state(&self, state: crate::NetState) {
        *self.net.state.borrow_mut() = state;
        // `voice.setForward` is server-only, and a client calling it should be
        // told so rather than watching nothing happen. Derived from the session
        // state so the two can never disagree.
        self.voice.is_server.set(state_is_server(&self.net.state.borrow()));
    }

    /// `voice.*` calls queued this tick.
    pub fn take_voice_commands(&self) -> Vec<crate::VoiceCmd> {
        std::mem::take(&mut *self.voice.cmds.borrow_mut())
    }

    /// Mirror the live microphone / speaker state in for `voice.level()`,
    /// `voice.speaking(peer)` and friends.
    pub fn set_voice_state(&self, state: crate::VoiceState) {
        *self.voice.state.borrow_mut() = state;
    }

    /// Mirror networked nodes' owners in (entity index → `Replicated::owner`)
    /// for `net.isMine(node)`. Feed each tick during a session; empty offline.
    pub fn set_net_owners(&self, owners: HashMap<u32, Option<u64>>) {
        *self.net.owners.borrow_mut() = owners;
    }

    /// Dispatch a received RPC to every script defining `onRpc.<name>` —
    /// `function onRpc.explode(args, sender) ... end`. Mirrors the animation
    /// clip-event dispatch; transform writes flush after the handlers.
    pub fn dispatch_rpc(
        &mut self,
        world: &mut World,
        name: &str,
        args: &floptle_net::NetValue,
        sender: u64,
    ) {
        let _budget = self.budget.arm();
        let targets: Vec<((u32, String), Table)> =
            self.envs.borrow().iter().filter_map(|(k, key)| Some((k.clone(), self.env_of(key)?))).collect();
        let mut called = false;
        for ((eid, kind), env) in targets {
            // raw_get: never fall through the env metatable to globals.
            let Ok(Some(handlers)) = env.raw_get::<Option<Table>>("onRpc") else { continue };
            let Ok(Some(f)) = handlers.raw_get::<Option<mlua::Function>>(name) else { continue };
            let arg = match crate::net_api::netvalue_to_lua(&self.lua, args) {
                Ok(a) => a,
                Err(_) => continue,
            };
            *self.net.current.borrow_mut() = Some((eid, kind.clone()));
            let r = f.call::<()>((arg, sender));
            *self.net.current.borrow_mut() = None;
            called = true;
            if let Err(err) = r {
                self.record_error(&kind, format!("{kind}: onRpc.{name}: {err}"));
            }
        }
        if called {
            self.flush_scene(world);
        }
    }

    /// Dispatch a whole bulk message (`net.send`) to every script defining
    /// `onData.<name>` — `function onData.level(data, sender) ... end`, with
    /// `data` a Lua string of the bytes sent. The same rules as
    /// [`Self::dispatch_rpc`].
    pub fn dispatch_data(&mut self, world: &mut World, name: &str, data: &[u8], sender: u64) {
        let _budget = self.budget.arm();
        let targets: Vec<((u32, String), Table)> =
            self.envs.borrow().iter().filter_map(|(k, key)| Some((k.clone(), self.env_of(key)?))).collect();
        let mut called = false;
        for ((eid, kind), env) in targets {
            let Ok(Some(handlers)) = env.raw_get::<Option<Table>>("onData") else { continue };
            let Ok(Some(f)) = handlers.raw_get::<Option<mlua::Function>>(name) else { continue };
            let Ok(bytes) = self.lua.create_string(data) else { continue };
            *self.net.current.borrow_mut() = Some((eid, kind.clone()));
            let r = f.call::<()>((bytes, sender));
            *self.net.current.borrow_mut() = None;
            called = true;
            if let Err(err) = r {
                self.record_error(&kind, format!("{kind}: onData.{name}: {err}"));
            }
        }
        if called {
            self.flush_scene(world);
        }
    }

    /// Fire a `net.on(event, fn)` handler set — `playerJoined`/`playerLeft`
    /// carry the peer id, `disconnected` a reason string, `connected` nothing.
    /// Fire `net.on("desync")` with a table the game can actually act on:
    /// `{ tick = n, node = "Player2" }`.
    ///
    /// With no payload, a game could not tell a player whether their
    /// connection or their build was at fault, and "desynced", "disconnected"
    /// and "opponent quit" would all reach them as the same thing:
    /// the game closed the match. Which is what they reported.
    pub fn fire_desync(&mut self, world: &mut World, tick: u64, node: Option<&str>) {
        let _budget = self.budget.arm();
        let payload = self.lua.create_table().ok().inspect(|t| {
            let _ = t.set("tick", tick);
            if let Some(n) = node {
                let _ = t.set("node", n.to_string());
            }
        });
        let handlers: Vec<(u32, String, mlua::Function)> = {
            let hs = self.net.handlers.borrow();
            hs.iter()
                .filter(|h| h.event == "desync")
                .filter_map(|h| {
                    self.lua
                        .registry_value::<mlua::Function>(&h.key)
                        .ok()
                        .map(|f| (h.eid, h.kind.clone(), f))
                })
                .collect()
        };
        let mut called = false;
        for (eid, kind, f) in handlers {
            *self.net.current.borrow_mut() = Some((eid, kind.clone()));
            let r = match &payload {
                Some(t) => f.call::<()>(t.clone()),
                None => f.call::<()>(()),
            };
            *self.net.current.borrow_mut() = None;
            called = true;
            if let Err(err) = r {
                self.record_error(&kind, format!("{kind}: net.on(\"desync\"): {err}"));
            }
        }
        if called {
            self.flush_scene(world);
        }
    }

    pub fn fire_net_event(
        &mut self,
        world: &mut World,
        event: &str,
        peer: Option<u64>,
        reason: Option<&str>,
    ) {
        let _budget = self.budget.arm();
        let handlers: Vec<(u32, String, mlua::Function)> = {
            let hs = self.net.handlers.borrow();
            hs.iter()
                .filter(|h| h.event == event)
                .filter_map(|h| {
                    self.lua
                        .registry_value::<mlua::Function>(&h.key)
                        .ok()
                        .map(|f| (h.eid, h.kind.clone(), f))
                })
                .collect()
        };
        let mut called = false;
        for (eid, kind, f) in handlers {
            *self.net.current.borrow_mut() = Some((eid, kind.clone()));
            let r = match (peer, reason) {
                (Some(p), _) => f.call::<()>(p),
                (None, Some(s)) => f.call::<()>(s.to_string()),
                (None, None) => f.call::<()>(()),
            };
            *self.net.current.borrow_mut() = None;
            called = true;
            if let Err(err) = r {
                self.record_error(&kind, format!("{kind}: net.on(\"{event}\"): {err}"));
            }
        }
        if called {
            self.flush_scene(world);
        }
    }

    /// Server: collect every instance's current `synced` values for the
    /// session to diff + send: (entity index, script kind, name→value).
    /// Guardrail violations drop the var with a once-per-var Console warning.
    #[allow(clippy::type_complexity)]
    pub fn collect_synced(&mut self) -> Vec<(u32, String, Vec<(String, floptle_net::NetValue)>)> {
        let mut out = Vec::new();
        let stores = self.synced_stores.borrow();
        for ((eid, kind), store) in stores.iter() {
            let mut vars = Vec::new();
            for pair in store.clone().pairs::<mlua::Value, mlua::Value>() {
                let Ok((k, v)) = pair else { continue };
                let name = match &k {
                    mlua::Value::String(s) => s.to_string_lossy().to_string(),
                    other => format!("{other:?}"),
                };
                match crate::net_api::lua_to_netvalue(&v, 0)
                    .and_then(|nv| nv.validate().map_err(|e| e.to_string()).map(|_| nv))
                {
                    Ok(nv) => vars.push((name, nv)),
                    Err(e) => {
                        let key = (*eid, kind.clone(), name.clone());
                        if self.synced_warned.insert(key) {
                            self.logs.borrow_mut().push(crate::ScriptLog {
                                level: crate::LogLevel::Warn,
                                msg: format!("{kind}: synced.{name}: {e} — not replicated"),
                                source: None,
                            });
                        }
                    }
                }
            }
            if !vars.is_empty() {
                vars.sort_by(|a, b| a.0.cmp(&b.0)); // deterministic order
                out.push((*eid, kind.clone(), vars));
            }
        }
        out
    }

    /// Client: write received `synced` updates into the instance's store
    /// (bypassing the client-write warning — this is the server's word).
    pub fn apply_synced(&self, eid: u32, kind: &str, vars: &[(String, floptle_net::NetValue)]) {
        let stores = self.synced_stores.borrow();
        let Some(store) = stores.get(&(eid, kind.to_string())) else { return };
        for (k, v) in vars {
            if let Ok(val) = crate::net_api::netvalue_to_lua(&self.lua, v) {
                let _ = store.raw_set(k.as_str(), val);
            }
        }
    }

    /// Reset the net bridge at a play-session boundary (Stop): queued commands
    /// and session state go; `net.on` handlers/synced stores belong to script
    /// instances and clean up with them.
    pub fn clear_net_state(&mut self) {
        self.net.cmds.borrow_mut().clear();
        *self.net.state.borrow_mut() = crate::NetState::default();
        *self.net.rewind.borrow_mut() = None;
        self.synced_warned.clear();
        self.param_warned.clear();
        self.handle_key_warned.clear();
    }

    /// Build the `synced` proxy for an instance whose script declares
    /// `replicated = { ... }` (called on every env (re)build).
    fn setup_synced(&mut self, env: &Table, key: &(u32, String)) {
        let Ok(Some(declared)) = env.raw_get::<Option<Table>>("replicated") else {
            // No `replicated` table: `synced` has no vars, which is correct and
            // common (transform-only replication). Bind a proxy that says so on
            // the first touch rather than leaving nil for Lua to trip over; see
            // the docs on the proxy itself.
            if let Ok(proxy) = crate::net_api::build_undeclared_synced_proxy(&self.lua, &key.1) {
                let _ = env.set("synced", proxy);
            }
            return;
        };
        match crate::net_api::build_synced_proxy(&self.lua, &self.net, &declared, &key.1) {
            Ok((proxy, store)) => {
                let _ = env.set("synced", proxy);
                self.synced_stores.borrow_mut().insert(key.clone(), store);
            }
            Err(e) => self.record_error(&key.1, format!("{}: replicated/synced: {e}", key.1)),
        }
    }

    /// Drop an instance's net registrations (env rebuild or instance death).
    fn drop_net_instance(&mut self, key: &(u32, String)) {
        self.drop_net_instance_before(key, usize::MAX);
    }

    /// [`Self::drop_net_instance`], keeping anything registered from index
    /// `keep_from` on.
    ///
    /// **This is what makes a file-scope `net.on` work at all.** An env rebuild
    /// runs the chunk first and prunes the old generation's registrations
    /// afterwards — so a `net.on(...)` at file scope, which is the form
    /// `docs/multiplayer.md` uses in every one of its examples, registered
    /// itself during the build and was then deleted by the prune that followed
    /// it. The handler never fired, nothing was logged, and the script looked
    /// like it had simply not been reached; only a `net.on` inside `start`
    /// survived. Pruning by position keeps the two generations apart without
    /// having to move the prune ahead of the build, which would strip a still-
    /// running instance's handlers whenever a hot reload failed to compile.
    fn drop_net_instance_before(&mut self, key: &(u32, String), keep_from: usize) {
        self.synced_stores.borrow_mut().remove(key);
        let mut hs = self.net.handlers.borrow_mut();
        let mut i = 0;
        hs.retain(|h| {
            let keep = i >= keep_from || !(h.eid == key.0 && h.kind == key.1);
            i += 1;
            keep
        });
    }

    /// Reset the animator bridge at a play-session boundary: drop the state
    /// mirror and any commands queued after the final drain (e.g. by a clip
    /// event handler on the session's last frame, or top-level script code
    /// evaluated outside play) so nothing leaks into the next session.
    pub fn clear_anim_state(&self) {
        self.anim_info.borrow_mut().clear();
        self.anim_commands.borrow_mut().clear();
        self.vfx_info.borrow_mut().clear();
        self.vfx_commands.borrow_mut().clear();
        self.spawn_effects.borrow_mut().clear();
    }

    /// Drain a pending `input.lockMouse()` / `input.unlockMouse()` request from this frame:
    /// `Some(true)` = lock (grab + hide cursor), `Some(false)` = unlock, `None` = unchanged.
    pub fn take_mouse_lock(&self) -> Option<bool> {
        self.mouse_lock.borrow_mut().take()
    }

    /// Whether a script is taking text without a focused field
    /// (`input.startTextInput()` until `input.stopTextInput()`).
    pub fn text_input_wanted(&self) -> bool {
        self.text_input.get()
    }

    /// Lend the sim's colliders to the script host for one frame so `raycast(...)` can see
    /// them (the editor takes them back with [`take_colliders`](Self::take_colliders)
    /// before stepping physics). `origin` is the sim's world origin so ray
    /// origins/hits convert between the world coordinates scripts speak and the sim frame.
    /// Call before [`run`](Self::run).
    pub fn set_colliders(&self, cols: Vec<floptle_physics::AnchoredCollider>, origin: glam::DVec3) {
        *self.colliders.borrow_mut() = cols;
        *self.sim_origin.borrow_mut() = origin;
        self.colliders_lent.set(true);
    }

    /// Whether the colliders are lent to the scripts right now, between
    /// [`set_colliders`](Self::set_colliders) and
    /// [`take_colliders`](Self::take_colliders).
    pub fn colliders_lent(&self) -> bool {
        self.colliders_lent.get()
    }

    /// The colliders lent via [`set_colliders`](Self::set_colliders), while
    /// they are here: what the driver asks the level when it needs to between
    /// lending and reclaiming them.
    pub fn lent_colliders(&self) -> std::cell::Ref<'_, Vec<floptle_physics::AnchoredCollider>> {
        self.colliders.borrow()
    }

    /// Reclaim the colliders lent via [`set_colliders`](Self::set_colliders). Call after
    /// [`run`](Self::run), before stepping the sim.
    pub fn take_colliders(&self) -> Vec<floptle_physics::AnchoredCollider> {
        self.colliders_lent.set(false);
        std::mem::take(&mut self.colliders.borrow_mut())
    }

    /// Hand the `save.*` store to its writer thread if dirty (the editor calls
    /// this every few seconds during Play, so a crash loses little). Returns
    /// at once: the frame pays for a list of the changed keys, and the
    /// encoding and the write happen on the writer. Errors — this write's or
    /// an earlier one's — surface in the Console via the script log channel.
    pub fn flush_save(&self) {
        self.flush_save_with(false);
    }

    /// [`flush_save`](Self::flush_save), returning only once the store is on
    /// disk: Stop, quit, and anything that reads the slot file next.
    pub fn flush_save_and_wait(&self) {
        self.flush_save_with(true);
    }

    fn flush_save_with(&self, wait: bool) {
        let mut s = self.save_state.borrow_mut();
        if let Err(e) = crate::save_api::flush(&mut s, &self.paths.runtime_base(), wait) {
            self.logs.borrow_mut().push(crate::ScriptLog {
                level: crate::LogLevel::Error,
                msg: e,
                source: None,
            });
        }
    }

    /// Drain the terrain edits scripts queued this pass (`terrain.sculpt/dig/paint`).
    /// The editor applies each to the authority field, the sim's collider copy, the
    /// remesh queue and the shadow proxy — the same pipeline as an editor brush dab.
    /// Post the measured result of an applied op back to the scripts, to be read
    /// by `terrain.yields()` on the next pass.
    pub fn push_terrain_yield(&self, y: crate::TerrainYield) {
        let mut q = self.terrain_yields.borrow_mut();
        // A game that never calls `terrain.yields()` must not grow a list
        // forever; the cap is far above any real frame's worth of edits.
        if q.len() < 4096 {
            q.push(y);
        }
    }

    /// Every terrain edit made since the last call, oldest first. All of them,
    /// the frame they were made: the engine places each on its terrain then,
    /// and lands them a few milliseconds' worth a frame. Left here with their
    /// world points, edits on a planet moving on its rails landed metres off.
    pub fn take_terrain_ops(&self) -> Vec<crate::TerrainOp> {
        self.terrain_ops.borrow_mut().drain(..).collect()
    }

    /// Feed this frame's dynamic-body hulls ([`Sim::body_hulls`] copies) so
    /// `raycast(...)` can hit players/crates and name the node it hit. Copies,
    /// not a loan — nothing to take back. Call next to [`Self::set_colliders`].
    pub fn set_hulls(&self, hulls: Vec<floptle_physics::BodyHull>) {
        *self.hulls.borrow_mut() = hulls;
    }

    /// Stage (or clear) the lag-compensation context for the RPC about to be
    /// dispatched (`docs/multiplayer.md` §7): the rewound world as the
    /// sender perceived it, precomputed by the driver from its history ring.
    /// `net.rewind(peer, fn)` applies it for the duration of `fn`. Clear after
    /// the dispatch — a stale scope must never leak into the next handler.
    pub fn set_rewind(&self, scope: Option<crate::RewindScope>) {
        *self.net.rewind.borrow_mut() = scope;
    }

    /// Set the player input for the frame's scripts (call before [`run`](Self::run)).
    pub fn set_input(&self, snapshot: InputSnapshot) {
        // `inputDt` rides the snapshot it describes: whichever input a pass
        // reads, the interval beside it is that input's.
        let _ = self.lua.globals().raw_set("inputDt", snapshot.interval as f64);
        *self.input.borrow_mut() = snapshot;
    }

    /// The shared action layer. The driver resolves devices into it (see
    /// [`floptle_input::InputSystem::resolve_frame`] /
    /// [`resolve_tick`](floptle_input::InputSystem::resolve_tick)) and the Lua
    /// `input.action(...)` family reads out of it.
    /// This frame's cost breakdown, shared with the Lua `perf` table.
    ///
    /// The driver records subsystem times into it and folds each frame with
    /// `end_frame`; the host itself records per-script times inside `run_pass`.
    /// One structure on purpose — the number a game asserts on and the number the
    /// editor shows must be the same number, or one of them is a lie.
    pub fn profile(&self) -> &crate::SharedProfile {
        &self.profile
    }

    pub fn input_system(&self) -> &crate::input_api::SharedInput {
        &self.input_sys
    }

    /// Install the project's action map (call at project load and whenever
    /// `input.ron` changes on disk). Resets per-player state, since action
    /// indices may have moved.
    pub fn set_input_map(&self, map: floptle_input::InputMap) {
        self.input_sys.borrow_mut().set_map(map);
    }

    /// Declare the keys the host answers itself, as `(script name, why)`.
    ///
    /// A script polling one of these gets a Console warning naming the key and
    /// what takes it, once, the first time — instead of `false` forever.
    /// The editor passes its three transport controls; a
    /// headless harness passes nothing, which is why the default is empty.
    ///
    /// The point is the *reachability* of the information, not the reservation:
    /// a key that will never arrive reads identically to a key the player did not
    /// press, so there is nothing to detect from inside the game and nothing to
    /// fall back to. A game shipped an inventory bound to Tab, passed its
    /// headless tests, and learnt about it from a player.
    pub fn set_reserved_keys(&self, keys: &[(&str, &str)]) {
        *self.reserved_keys.borrow_mut() =
            keys.iter().map(|(k, w)| (k.to_lowercase(), (*w).to_owned())).collect();
    }

    /// Lend the project's resolved layer table (call at Play start, alongside
    /// the sim build). Validates `node.layer` writes and resolves the named
    /// `layers` filter in `raycast(...)` to a bitmask.
    pub fn set_layers(&self, layers: floptle_core::Layers) {
        *self.layer_table.borrow_mut() = layers;
    }

    /// Lend the project's loaded tilesets, keyed by project-relative path.
    ///
    /// The host does no file I/O, so the parse belongs to whoever owns the project
    /// — the editor at Play start, the runtime at load. A path the map references
    /// but this map does not contain makes `tm:solid` answer `false`; the caller is
    /// the one positioned to say why, and does.
    pub fn set_tilesets(
        &self,
        sets: std::collections::HashMap<String, floptle_tiles::TileSet>,
    ) {
        self.scene.borrow_mut().tilesets = sets;
    }

    /// Lend the material slots of every model the editor has imported, keyed by
    /// asset path — what `node:materials()` answers from.
    ///
    /// Lent rather than read: a `.glb`'s parts are the importer's knowledge and
    /// this host does no file I/O, the same deal `set_tilesets` makes. Cheap to
    /// re-publish (one `Vec` per model), so the editor does it whenever the mesh
    /// registry changes rather than trying to keep a diff.
    pub fn set_model_slots(&self, slots: std::collections::HashMap<String, Vec<crate::ModelSlot>>) {
        self.scene.borrow_mut().model_slots = slots;
    }

    /// A live `(entity, script)` environment table, if built — for tests and
    /// tooling that read a script's state from Rust.
    pub fn instance_env(&self, eid: u32, kind: &str) -> Option<Table> {
        self.env_of(self.envs.borrow().get(&(eid, kind.to_string()))?)
    }

    /// Resolve a stored environment key to its Lua table.
    ///
    /// The one place the registry indirection is paid, and it is paid at USE
    /// rather than held: see the note on `Shared::envs` for why holding it
    /// capped how many scripted nodes a scene could have.
    fn env_of(&self, key: &RegistryKey) -> Option<Table> {
        self.lua.registry_value::<Table>(key).ok()
    }

    /// Every script kind on `eid`, in the order the instances run. The rollback
    /// driver walks this so a captured state and a restore visit the same
    /// scripts in the same order.
    fn script_kinds_on(&self, eid: u32) -> Vec<(String, Table)> {
        let mut v: Vec<(String, Table)> = self
            .envs
            .borrow()
            .iter()
            .filter(|((id, _), _)| *id == eid)
            .filter_map(|((_, kind), key)| Some((kind.clone(), self.env_of(key)?)))
            .collect();
        // `envs` is a HashMap; a rollback must be reproducible, and "which
        // script's restore ran first" is observable when two scripts on a node
        // talk to each other. Sort so the order is the same on every machine and
        // every replay.
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Capture `eid`'s rollback state: each script's `snapshot()` return value,
    /// deep-copied out of Lua (see [`crate::rollback_api`]). Scripts that define
    /// no `snapshot` contribute nothing and are simply not rolled back.
    ///
    /// Runs every tick under rollback, so it must stay cheap; the conversion is
    /// linear in the size of what the script actually returns.
    pub fn snapshot_scripts(&mut self, eid: u32) -> crate::rollback_api::ScriptState {
        let _budget = self.budget.arm();
        let mut out = crate::rollback_api::ScriptState::default();
        for (kind, env) in self.script_kinds_on(eid) {
            let Ok(Some(f)) = env.raw_get::<Option<mlua::Function>>("snapshot") else { continue };
            // A second return value is the cosmetic half: restored on rollback,
            // never hashed. Multi-return rather than a `{state=, cosmetic=}`
            // table so it cannot be confused with a state table that happens to
            // use those keys — and so every existing one-value `snapshot()`
            // keeps its exact meaning, with the second value simply nil.
            let (v, cosmetic) = match f.call::<(mlua::Value, mlua::Value)>(()) {
                Ok(pair) => pair,
                Err(e) => {
                    self.fail(&kind, format!("{kind}: snapshot() failed — {e}"));
                    continue;
                }
            };
            if !matches!(cosmetic, mlua::Value::Nil) {
                match crate::net_api::lua_to_netvalue_max(
                    &cosmetic,
                    0,
                    crate::rollback_api::MAX_STATE_DEPTH,
                ) {
                    Ok(nv) => out.cosmetic.push((kind.clone(), nv)),
                    Err(e) => self.fail(
                        &kind,
                        format!("{kind}: snapshot()'s cosmetic half can't be rolled back — {e}"),
                    ),
                }
            }
            match crate::net_api::lua_to_netvalue_max(
                &v,
                0,
                crate::rollback_api::MAX_STATE_DEPTH,
            ) {
                Ok(nv) => out.entries.push((kind, nv)),
                Err(e) => self.fail(
                    &kind,
                    format!(
                        "{kind}: snapshot() returned something that can't be rolled back — \
                         {e}. Rollback state holds numbers, strings, booleans and nested \
                         tables; a node handle or a function can't be restored."
                    ),
                ),
            }
        }
        out
    }

    /// Hand `eid`'s scripts a previously captured state through their
    /// `restore(s)` hooks. Each script sees a fresh table built from the
    /// capture, so re-simulating after the restore cannot corrupt the snapshot
    /// it came from — which would otherwise make the second replay of a tick
    /// disagree with the first.
    pub fn restore_scripts(&mut self, eid: u32, state: &crate::rollback_api::ScriptState) {
        let _budget = self.budget.arm();
        for (kind, env) in self.script_kinds_on(eid) {
            let Some((_, nv)) = state.entries.iter().find(|(k, _)| *k == kind) else { continue };
            let Ok(Some(f)) = env.raw_get::<Option<mlua::Function>>("restore") else { continue };
            let v = match crate::net_api::netvalue_to_lua(&self.lua, nv) {
                Ok(v) => v,
                Err(e) => {
                    self.fail(&kind, format!("{kind}: restore() value rebuild failed — {e}"));
                    continue;
                }
            };
            // The cosmetic half rides as a second argument, mirroring
            // `snapshot()`'s second return. A `restore(s)` that ignores it is
            // unaffected.
            let c = state
                .cosmetic
                .iter()
                .find(|(k, _)| *k == kind)
                .and_then(|(_, nv)| crate::net_api::netvalue_to_lua(&self.lua, nv).ok())
                .unwrap_or(mlua::Value::Nil);
            if let Err(e) = f.call::<()>((v, c)) {
                self.fail(&kind, format!("{kind}: restore() failed — {e}"));
            }
        }
    }

    /// Enter re-simulation (`docs/multiplayer.md` §4).
    ///
    /// A re-simulated tick runs the same Lua the live tick ran, so without a
    /// gate every replay re-fires the cosmetics: `spawnEffect` doubles the hit
    /// sparks, `audio.play` stutters the same impact, `spawn()` duplicates a
    /// projectile prefab, `print` floods the Console, `net.rpc` sends again.
    /// Simulation-relevant writes — body velocity/position, script state,
    /// component writes — all still land; that is the point of the replay.
    ///
    /// Errors are not suppressed. A replay that throws is a
    /// correctness problem, and hiding it would leave a desync with no
    /// symptom. The scheduler needs no gating here: it already refuses to
    /// advance in the targeted passes a replay uses (see [`crate::sched_api`]).
    pub fn begin_replay(&mut self) {
        if self.replay_marks.is_some() {
            return; // already replaying; a nested begin must not move the marks
        }
        self.replaying.set(true);
        self.replay_marks = Some(crate::ReplayMarks {
            spawn_effects: self.spawn_effects.borrow().len(),
            audio_commands: self.audio_commands.borrow().len(),
            spawn_requests: self.spawn_requests.borrow().len(),
            destroy_queue: self.destroy_queue.borrow().len(),
            net_cmds: self.net.cmds.borrow().len(),
            logs: self.logs.borrow().len(),
        });
    }

    /// Leave re-simulation, discarding the one-shot side effects it queued.
    ///
    /// The honest consequence, which belongs in the docs and not in a comment
    /// alone: a correction can *eat* a cosmetic (the spark that only exists on
    /// the corrected timeline never fires) or *orphan* one (the spark fired on
    /// the mispredicted timeline for a hit that turned out not to happen).
    /// Every rollback game lives with this; at depth ≤ 8 ticks it reads as
    /// network crackle. Gameplay-relevant spawns belong in rollback state.
    pub fn end_replay(&mut self) {
        let Some(m) = self.replay_marks.take() else { return };
        self.replaying.set(false);
        self.spawn_effects.borrow_mut().truncate(m.spawn_effects);
        self.audio_commands.borrow_mut().truncate(m.audio_commands);
        self.destroy_queue.borrow_mut().truncate(m.destroy_queue);
        self.net.cmds.borrow_mut().truncate(m.net_cmds);
        // Spawn requests carry a Lua registry key for their callback — dropping
        // the request without releasing it leaks a registry slot per replayed
        // `spawn()`, which a match-long stream of corrections would grow without
        // bound.
        for req in self.spawn_requests.borrow_mut().drain(m.spawn_requests..) {
            if let Some(cb) = req.cb {
                let _ = self.lua.remove_registry_value(cb);
            }
        }
        // Console output goes, errors stay.
        let mut logs = self.logs.borrow_mut();
        let mut i = m.logs;
        while i < logs.len() {
            if logs[i].level == crate::LogLevel::Error {
                i += 1;
            } else {
                logs.remove(i);
            }
        }
    }

    /// Is the driver re-simulating right now? (`net.replaying()` in Lua.)
    pub fn is_replaying(&self) -> bool {
        self.replaying.get()
    }

    /// Feed this tick's rollback state — diagnostics for `net.rollbackDepth()`
    /// and friends, and the seed behind `net.random()`.
    ///
    /// The draw counter resets here, which is the whole trick: a re-simulated
    /// tick starts its random sequence over, so it draws exactly the numbers
    /// the live tick drew. Call it once per tick, live and replayed alike,
    /// before any hook runs.
    pub fn set_rollback_info(&self, info: crate::RollbackInfo) {
        self.net.rollback.set(info);
        self.net.random_draws.set(0);
    }

    /// Has `eid`'s script environment been built yet — i.e. has pass 1 run for
    /// it and published a table to look things up in?
    ///
    /// The distinction matters because every other query here answers "no" for
    /// a node whose envs do not exist yet, which reads identically to "no, and
    /// I checked". A rollback driver engaging on the same frame as a scene
    /// switch asked [`Self::has_rollback_hooks`] before the new scene's scripts
    /// had been loaded, got `false`, and told the user their fighter would not
    /// be rolled back — about a script that defines both hooks.
    /// Callers that audit a node must gate on this and try again later.
    pub fn has_env(&self, eid: u32) -> bool {
        self.envs.borrow().keys().any(|(id, _)| *id == eid)
    }

    /// Does any script on `eid` participate in rollback? A `Rollback` node whose
    /// scripts define neither hook is almost always a mistake, and the driver
    /// warns about it once rather than desyncing quietly.
    ///
    /// Answers `false` for a node whose environments have not been built yet —
    /// check [`Self::has_env`] first if the answer is going to be shown to
    /// anyone.
    pub fn has_rollback_hooks(&self, eid: u32) -> bool {
        self.script_kinds_on(eid).iter().any(|(_, env)| {
            matches!(env.raw_get::<Option<mlua::Function>>("snapshot"), Ok(Some(_)))
                || matches!(env.raw_get::<Option<mlua::Function>>("restore"), Ok(Some(_)))
        })
    }

    /// Which of `eid`'s scripts declare `synced` vars, if any.
    ///
    /// On a rollback node that is two ownership models fighting over one value:
    /// `snapshot()`/`restore()` say the local simulation owns it and a
    /// correction may rewrite it, while `synced` says the host owns it and
    /// ships it. The driver reports the overlap rather than letting the loser
    /// be decided by arrival timing.
    pub fn synced_kinds_on(&self, eid: u32) -> Vec<String> {
        let stores = self.synced_stores.borrow();
        let mut out: Vec<String> = stores
            .iter()
            .filter(|((e, _), store)| {
                *e == eid && (*store).clone().pairs::<mlua::Value, mlua::Value>().next().is_some()
            })
            .map(|((_, kind), _)| kind.clone())
            .collect();
        out.sort();
        out
    }

    /// Feed the physics body state (entity index → vel + grounded) for the frame, so
    /// scripts can read `node.vx/vy/vz/grounded`. Call before [`run`](Self::run).
    pub fn set_bodies(&self, map: HashMap<u32, BodyState>) {
        *self.bodies.borrow_mut() = map;
    }

    /// Drain the velocities scripts wrote this frame (entity index → new velocity), to
    /// apply back to the physics sim. Call after [`run`](Self::run).
    pub fn take_body_changes(&self) -> HashMap<u32, [f32; 3]> {
        std::mem::take(&mut *self.body_changes.borrow_mut())
    }

    /// Drain the capsule heights scripts wrote this frame (entity index → height), for
    /// the editor to apply to the sim (crouch). Call after [`run`](Self::run).
    pub fn take_body_height_changes(&self) -> HashMap<u32, f32> {
        std::mem::take(&mut *self.body_height_changes.borrow_mut())
    }

    /// Drain the `node.asleep = …` writes (entity index → asleep), for the
    /// driver to apply to the sim after the velocity writes.
    pub fn take_body_sleep_changes(&self) -> HashMap<u32, bool> {
        std::mem::take(&mut *self.body_sleep_changes.borrow_mut())
    }

    /// Drain the `node.dropThrough = …` writes (entity index → seconds).
    /// Drain the `node.spin = …` writes (entity index → degrees a second).
    pub fn take_body_spin_changes(&self) -> HashMap<u32, f32> {
        std::mem::take(&mut *self.body_spin_changes.borrow_mut())
    }

    /// Drain the `node:snap()` calls (entity indices): nodes the driver draws
    /// at their pose now, not blended in from where the last tick left them.
    pub fn take_snap_requests(&self) -> std::collections::HashSet<u32> {
        std::mem::take(&mut *self.snap_requests.borrow_mut())
    }

    /// `tickAlpha` and `tickTime`: how far the drawn frame stands into the
    /// gameplay tick after the last one (0..1, what every blended pose is
    /// drawn at), and the `time` that last tick ran at. Set as each tick
    /// runs (alpha 0: a tick pass stands on its own tick) and once a frame
    /// after the ticks, so `lateUpdate` and the next `update` read the
    /// fraction the frame is drawn at.
    pub fn set_tick_clock(&self, alpha: f32, tick_time: f64) {
        let g = self.lua.globals();
        let _ = g.raw_set("tickAlpha", alpha as f64);
        let _ = g.raw_set("tickTime", tick_time);
    }

    pub fn take_body_drop_changes(&self) -> HashMap<u32, f32> {
        std::mem::take(&mut *self.body_drop_changes.borrow_mut())
    }

    /// Drain the `node.skipGroundSnap = true` writes: entity indices whose
    /// bodies skip the ground snap for their next tick.
    pub fn take_body_snap_skips(&self) -> std::collections::HashSet<u32> {
        std::mem::take(&mut *self.body_snap_skips.borrow_mut())
    }

    /// Drain cross-node position writes on body entities — the driver teleports
    /// each body there (the transform alone would be stomped by the physics
    /// writeback next frame).
    /// A body node's local position as the world one its body is sent to
    /// (see `api::body_world_of`).
    fn body_world(&self, eid: u32, local: glam::DVec3) -> [f64; 3] {
        match self.scene.try_borrow() {
            Ok(s) => crate::api::body_world_of(&s, eid, local),
            Err(_) => [local.x, local.y, local.z],
        }
    }

    /// What `node.carry` answers until the next call: how far the world
    /// under each body was carried (entity index → world displacement).
    pub fn set_carry(&self, map: HashMap<u32, [f64; 3]>) {
        *self.carry.borrow_mut() = map;
    }

    pub fn take_body_pos_changes(&self) -> HashMap<u32, [f64; 3]> {
        std::mem::take(&mut *self.body_pos_changes.borrow_mut())
    }


    /// Lend the material presets (name → Material) so a script can apply one with
    /// `node.material = "<name>"`. Call before [`run`](Self::run).
    pub fn set_materials(&self, map: HashMap<String, Material>) {
        *self.materials.borrow_mut() = map;
    }

    /// Point `assets.getFile` / `assets.getContents` at the project's asset root (the
    /// `Assets/` folder). Paths the dev writes are resolved relative to this.
    pub fn set_project_root(&self, root: PathBuf) {
        *self.project_root.borrow_mut() = root;
    }

    /// An exported build's per-user data folder, or `None` to keep the
    /// player's files inside the project (the editor, `floptle run` /
    /// `shot` / `play`, a browser build). Moves `save.*` and `user://`; the
    /// game's own `assets.*` paths stay on the project. See [`crate::paths`].
    pub fn set_data_root(&self, root: Option<PathBuf>) {
        *self.paths.data.borrow_mut() = root;
    }

    /// Where `user://` points right now, for `app.dataPath` and the driver.
    pub fn user_dir(&self) -> PathBuf {
        self.paths.user_dir()
    }

    /// Drain the mesh model swaps scripts wrote this frame (entity index → new asset
    /// path), so the editor can re-import the GPU mesh. The `Matter::Mesh` component is
    /// already updated by [`run`](Self::run); this only signals which paths to load.
    pub fn take_model_changes(&self) -> HashMap<u32, String> {
        std::mem::take(&mut *self.model_changes.borrow_mut())
    }

    /// Paths of one kind `assets.preload` / `audio.preload` asked for since
    /// the last call, for the driver to start loading.
    pub fn take_preload_requests(&self, kind: crate::PreloadKind) -> Vec<String> {
        self.preloads.borrow_mut().take_requests(kind)
    }

    /// Every path of one kind a preload callback is still waiting on.
    pub fn preload_waiting_on(&self, kind: crate::PreloadKind) -> Vec<String> {
        self.preloads.borrow().waiting_on(kind)
    }

    /// The driver's answer for that kind's paths: `true` loaded, `false`
    /// failed; a path left out is still on its way. The next frame pass runs
    /// every callback whose paths have all answered.
    pub fn set_preload_status(&self, kind: crate::PreloadKind, status: HashMap<String, bool>) {
        self.preloads.borrow_mut().set_status(kind, status);
    }

    /// Pictures scripts handed over since the last call
    /// (`assets.textureFromUrl` / `textureFromBytes`), for the driver to decode
    /// and register under each request's `name`.
    pub fn take_texture_requests(&self) -> Vec<crate::TextureRequest> {
        self.textures.borrow_mut().take_requests()
    }

    /// The driver's answer for a texture request: its name once it is drawable,
    /// or why it is not. The callback runs in the next frame pass.
    pub fn answer_texture(&self, id: u64, result: Result<String, String>) {
        self.textures.borrow_mut().answer(id, result);
    }

    /// The bytes a script's texture `name` holds on the GPU, once the driver
    /// has made it and knows its size: `perf.resources` and `perf.counts`.
    pub fn note_texture_size(&self, name: &str, bytes: u64) {
        if let Some(m) = self.textures.borrow_mut().live.get_mut(name) {
            m.bytes = bytes;
        }
    }

    /// Textures `assets.release` gave back since the last call.
    pub fn take_texture_releases(&self) -> Vec<String> {
        self.textures.borrow_mut().take_releases()
    }

    /// Meshes scripts built since the last call (`mesh.build`), for the driver
    /// to upload and register under each request's `name`.
    pub fn take_mesh_requests(&self) -> Vec<crate::MeshRequest> {
        self.meshes.borrow_mut().take_requests()
    }

    /// What `mesh.update` changed since the last call, one entry a mesh, for
    /// the driver to write into each mesh's own buffers.
    pub fn take_mesh_updates(&self) -> Vec<crate::MeshUpdate> {
        self.meshes.borrow_mut().take_updates()
    }

    /// Meshes `mesh.free` gave back since the last call.
    pub fn take_mesh_releases(&self) -> Vec<String> {
        self.meshes.borrow_mut().take_releases()
    }

    /// The Floptle Cloud game this project is connected to — its slug and
    /// game key from `project.ron` — for `cloud.*`, or `None` when it is not
    /// connected. Set by the driver before Play.
    pub fn set_cloud_game(&self, game: Option<(String, String)>) {
        let base = std::env::var("FLOPTLE_ACCOUNT_BASE")
            .unwrap_or_else(|_| floptle_account::DEFAULT_BASE.to_string());
        *self.cloud.borrow_mut() = game
            .filter(|(_, key)| !key.trim().is_empty())
            .map(|(game, key)| crate::cloud_api::CloudGame { game, key, base });
    }

    /// Whether this host can draw. One that cannot answers every texture
    /// request at once with an error and downloads nothing.
    pub fn set_can_draw(&self, can: bool) {
        self.textures.borrow_mut().set_can_draw(can);
        self.captures.borrow_mut().set_can_draw(can);
        self.compute.borrow_mut().set_can_draw(can);
    }

    /// What scripts made on the GPU, wrote, freed, read or asked to run since
    /// the last call, in order (`gpu.*`, `compute.run`).
    pub fn take_compute_requests(&self) -> Vec<crate::ComputeRequest> {
        self.compute.borrow_mut().take_requests()
    }

    /// The driver's answer for a `buffer:read` / `texture:read`: the bytes, or
    /// why not. The callback runs in the next frame pass.
    pub fn answer_compute_read(&self, token: u64, result: Result<Vec<u8>, String>) {
        self.compute.borrow_mut().answer(token, result);
    }

    /// The device's limits, as `gpu.limits()` reports them and the API checks
    /// a request against.
    pub fn set_compute_limits(&self, limits: Vec<(String, u64)>) {
        self.compute.borrow_mut().set_limits(limits);
    }

    /// Pictures scripts asked for since the last call (`camera.capture` /
    /// `captureTexture`), for the driver to render on a later frame.
    pub fn take_capture_requests(&self) -> Vec<crate::CaptureRequest> {
        self.captures.borrow_mut().take_requests()
    }

    /// The driver's answer for a `camera.capture`: the encoded picture, or why
    /// not. The callback runs in the next frame pass.
    pub fn answer_capture(&self, id: u64, result: Result<Vec<u8>, String>) {
        self.captures.borrow_mut().answer(id, result);
    }

    /// The driver's answer for a `camera.captureTexture`: the texture's name
    /// once it is registered, or why not. Answered through the texture book,
    /// so the name is released like any runtime texture.
    pub fn answer_capture_texture(&self, id: u64, result: Result<String, String>) {
        self.captures.borrow_mut().texture_done(id);
        self.textures.borrow_mut().answer(id, result);
    }

    /// The engine's latest count of what each terrain holds in memory, for
    /// `terrain.stats`.
    pub fn set_terrain_stats(&self, terrains: Vec<crate::TerrainStats>, detail: f32) {
        let mut c = self.terrain_stats.borrow_mut();
        c.terrains = terrains;
        c.detail = detail;
        c.at = Some(floptle_core::time::Instant::now());
    }

    /// The most live particles a game allows across every effect
    /// (`particles.setMax`), if it set one.
    pub fn particle_budget(&self) -> Option<u32> {
        self.particle_budget.get()
    }

    /// The memory budget a game set for its terrains (`terrain.setBudget`).
    pub fn terrain_budget(&self) -> Option<u64> {
        self.terrain_stats.borrow().budget
    }

    /// How many times a game asked its terrain's curved ground to be
    /// subdivided (`terrain.setShape`), if it did.
    pub fn terrain_shape(&self) -> Option<u8> {
        self.terrain_stats.borrow().shape
    }

    /// How far a game asked its terrain's LOD rings to reach, as a share of
    /// the engine's own (`terrain.setDetail`; 1 when it has not).
    pub fn terrain_detail_scale(&self) -> f32 {
        self.terrain_stats.borrow().scale.unwrap_or(1.0)
    }

    /// Files scripts asked the player for since the last call
    /// (`app.openFile`), for the driver to show a picker for.
    pub fn take_open_file_requests(&self) -> Vec<crate::OpenFileRequest> {
        self.files.borrow_mut().take_requests()
    }

    /// The driver's answer for an `app.openFile`: the file's name and bytes,
    /// or why not. The callback runs in the next frame pass.
    pub fn answer_open_file(&self, id: u64, result: crate::OpenFileAnswer) {
        self.files.borrow_mut().answer(id, result);
    }

    /// `filesDropped(node, files)` on every script that has it, with
    /// `files[i] = { name = …, bytes = … }`: files the player dropped on the
    /// window. Names only, never paths.
    pub fn call_files_dropped(&mut self, world: &mut World, files: &[(String, Vec<u8>)]) {
        if files.is_empty() {
            return;
        }
        let _budget = self.budget.arm();
        let keys: Vec<(u32, String)> = self.envs.borrow().keys().cloned().collect();
        let mut called = false;
        for key in keys {
            let Some(env) = self.envs.borrow().get(&key).and_then(|k| self.env_of(k)) else { continue };
            let Ok(Some(f)) = env.raw_get::<Option<mlua::Function>>("filesDropped") else { continue };
            let list = (|| -> mlua::Result<mlua::Table> {
                let list = self.lua.create_table()?;
                for (i, (name, bytes)) in files.iter().enumerate() {
                    let t = self.lua.create_table()?;
                    t.set("name", name.as_str())?;
                    t.set("bytes", self.lua.create_string(bytes)?)?;
                    list.raw_set(i + 1, t)?;
                }
                Ok(list)
            })();
            let (Ok(list), Ok(node)) = (list, new_node_handle(&self.lua, key.0)) else { continue };
            called = true;
            *self.net.current.borrow_mut() = Some(key.clone());
            let result = f.call::<()>((node, list));
            *self.net.current.borrow_mut() = None;
            if let Err(err) = result {
                self.record_error(&key.1, format!("{}: filesDropped: {err}", key.1));
            }
        }
        if called {
            self.flush_scene(world);
        }
    }

    /// Errors raised by the most recent [`run`](Self::run) (one per failing script).
    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    /// Take the script log lines captured since the last call (Console feed).
    pub fn drain_logs(&self) -> Vec<ScriptLog> {
        let mut out = std::mem::take(&mut *self.logs.borrow_mut());
        let dropped = self.dropped_lines.replace(0);
        if dropped > 0 {
            out.push(ScriptLog {
                level: LogLevel::Warn,
                msg: format!(
                    "…and {dropped} more line(s) this frame. The Console keeps \
                     {MAX_CONSOLE_LINES_PER_FRAME} a frame from scripts; a print inside a loop \
                     is nearly always the cause"
                ),
                source: None,
            });
        }
        out
    }

    /// Record a script error: into `errors` (the Scripting tab) and the Console feed
    /// (tagged with the script's name + parsed line for jump-to-source).
    fn record_error(&mut self, name: &str, msg: String) {
        let stopped = self.stopped.contains(name);
        self.error_digest.borrow_mut().note(name, &msg, stopped, self.script_clock.get());
        self.logs.borrow_mut().push(ScriptLog {
            level: LogLevel::Error,
            msg: msg.clone(),
            source: Some((name.to_string(), error_line(&msg))),
        });
        self.errors.push(msg);
    }

    /// Syntax-check Lua source without running it. Returns `(line, message)` for the
    /// first error (the line parsed from the `[string ...]:N:` prefix), or `None` if
    /// it parses cleanly — the in-engine IDE uses this for red squiggles.
    pub fn check_syntax(&self, src: &str) -> Option<(usize, String)> {
        let src = preprocess(src);
        match self.lua.load(&src).set_name("@chunk").into_function() {
            Ok(_) => None,
            Err(e) => {
                let full = e.to_string();
                // mlua formats syntax errors as `...:LINE: message`.
                let line = full
                    .split(':')
                    .find_map(|s| s.trim().parse::<usize>().ok())
                    .unwrap_or(1);
                let msg = full.lines().next().unwrap_or(&full).to_string();
                Some((line, msg))
            }
        }
    }

    /// Run every enabled script attached to a node in `world`. `scripts_dir` is the
    /// project's `scripts/` folder (script names resolve to `<dir>/<name>.lua`);
    /// `dt` is the frame delta and `time` is seconds since play started.
    pub fn run(&mut self, world: &mut World, scripts_dir: &Path, dt: f32, time: f32) {
        let _budget = self.budget.arm();
        self.weather.time.set(time as f64);
        // A scatter source dissolving out (`scatter.destroy` with a fade) runs
        // down its time and goes when it is up.
        {
            let mut v = self.scatter_sources.borrow_mut();
            if v.iter().any(|s| s.dying.is_some()) {
                v.retain_mut(|s| match &mut s.dying {
                    Some((left, _)) => {
                        *left -= dt.max(0.0);
                        *left > 0.0
                    }
                    None => true,
                });
            }
        }
        self.errors.clear();
        // A script that went a whole frame without overrunning starts its
        // count again: only overruns in a row stop it.
        self.budget_strikes.retain(|_, s| std::mem::take(&mut s.1));
        // Gizmos are immediate mode — a fresh frame starts empty even if the last
        // frame's batch was never drained. Sprite-batch draws are the same
        // contract and so are cleared in the same place: every pass of the
        // frame may draw, and the frame boundary — here — is the only thing
        // that empties them.
        self.gizmos.borrow_mut().clear();
        self.sprite_draws.borrow_mut().clear();
        self.sprites_written = None;
        self.bone_poses.borrow_mut().frame_pass_starts();
        // The sweep for instances whose node or script is gone (below, after
        // the pass) has something to find only when a node was spawned or
        // despawned or a node's scripts changed since the last one; otherwise
        // it is skipped, and with it a walk over every instance ever built.
        let sweep = {
            let scripts = std::any::TypeId::of::<Scripts>();
            let due = self.sweep_cursor.is_none_or(|cur| {
                world.changes_since(cur).is_none_or(|ch| {
                    ch.iter().any(|x| {
                        matches!(x.kind, floptle_core::ChangeKind::Lifetime)
                            || matches!(x.kind, floptle_core::ChangeKind::Component(t) if t == scripts)
                    })
                })
            });
            self.sweep_cursor = Some(world.change_cursor());
            due || self.last_scripts_dir.as_deref() != Some(scripts_dir)
        };
        if sweep {
            for inst in self.instances.values_mut() {
                inst.seen = false;
            }
        }
        // Mirror the scene graph (names / parents / transforms / scripts) so node handles
        // can traverse and reference any node this frame.
        self.sync_scene(world);
        // What a script made for a node (`owner = node`) goes when the node does.
        {
            let s = self.scene.borrow();
            let alive = |id: u32| s.ents.contains_key(&id);
            self.meshes.borrow_mut().release_owned(false, &alive);
            self.textures.borrow_mut().release_owned(false, &alive);
        }

        // Snapshot (entity, scripts) so we can mutate Transforms while iterating.
        // A switched-off node's scripts do not run — not its `update`, not its
        // `start`, and (because the node is out of the sim too) not its collision
        // hooks. `Disabled` is inherited, so turning off a folder turns off every
        // script under it.
        let work = self.scripted_and_on(world);
        // Pass 1: build/refresh every environment so cross-references (findScript, etc.)
        // resolve regardless of which script ticks first.
        self.kinds_this_frame.clear();
        if self.last_scripts_dir.as_deref() != Some(scripts_dir) {
            self.last_scripts_dir = Some(scripts_dir.to_path_buf());
        }
        let seed_t = self.part_start();
        self.mark_rebound();
        let (mut seeded, mut skipped) = (0u32, 0u32);
        for &e in &work {
            let Some(scripts) = world.get::<Scripts>(e) else { continue };
            for inst in &scripts.0 {
                if inst.enabled {
                    // Built, current, published and seeded already: all this
                    // frame asks of it is to be counted as still here. The
                    // seed is for what changed — a new instance, a hot
                    // reload, a node index taken by a new node, a `params`
                    // a sleeper has not been given yet, a `node` or
                    // `params` somebody replaced.
                    if self.seed_is_current(e, &inst.kind, scripts_dir) {
                        skipped += 1;
                        continue;
                    }
                    seeded += 1;
                    self.charge_memory_to(Some(&inst.kind));
                    self.ensure_instance(e, &inst.kind, scripts_dir);
                    // A sleeper's params are seeded when it wakes, by the tick
                    // that calls it.
                    if !self.sleepers.borrow().is_asleep(e.index(), &inst.kind) {
                        self.seed_params(e, &inst.kind, &inst.params, &inst.refs, &inst.strs);
                    }
                }
            }
        }
        self.charge_memory_to(None);
        if sweep {
            self.keep_switched_off_instances(world);
        }
        if let Ok(mut p) = self.profile.try_borrow_mut() {
            p.set_seed_counts(seeded, skipped);
        }
        self.part_end("scriptsSeed", seed_t);
        // Web replies land here — the frame pass, never the tick pass. A reply
        // arrives when it arrives, so a rollback replay must never see one.
        // Before `update`, so a callback's writes are visible to the same frame.
        // Each kind of reply named on its own as well as in the total, so a
        // heavy one says which it is.
        let drains_t = self.part_start();
        let t = self.part_start();
        crate::http_api::set_now(&self.http, time as f64);
        crate::http_api::drain(&self.lua, &self.http, &self.logs);
        crate::account_api::drain(&self.lua, &self.account, &self.logs);
        self.part_end("callbacksHttp", t);
        let t = self.part_start();
        crate::preload_api::drain(&self.lua, &self.preloads, &self.logs);
        crate::view_api::drain_transitions(&self.lua, &self.camera_transitions, &self.logs);
        self.part_end("callbacksPreload", t);
        let t = self.part_start();
        crate::write_api::drain(&self.lua, &self.writes, &self.logs);
        crate::file_api::drain(&self.lua, &self.files, &self.logs);
        self.part_end("callbacksFile", t);
        let t = self.part_start();
        crate::capture_api::drain(&self.lua, &self.captures, &self.logs);
        self.part_end("callbacksCapture", t);
        let t = self.part_start();
        crate::compute_api::drain(&self.lua, &self.compute, &self.logs);
        self.part_end("callbacksCompute", t);
        let t = self.part_start();
        crate::texture_api::drain(&self.lua, &self.textures, &self.logs);
        self.part_end("callbacksTexture", t);
        let t = self.part_start();
        crate::terrain_api::drain_planet_queries(&self.lua, &self.terrain_planet, &self.logs);
        crate::terrain_chunk_api::drain(&self.lua, &self.terrain_chunks, &self.logs);
        self.part_end("callbacksPlanet", t);
        // Pumps the platform backend's callbacks and fires
        // `steam.onPersonaChanged` — a no-op under `NullPlatform`.
        let t = self.part_start();
        crate::steam_api::drain(&self.lua, &self.platform, &self.steam_state, &self.logs);
        self.part_end("callbacksSteam", t);
        self.part_end("scriptsCallbacks", drains_t);
        // Sleepers whose timer ran out, or whose camera came close, wake before
        // the pass that would call them.
        self.script_clock.set(time as f64);
        {
            let mut sl = self.sleepers.borrow_mut();
            if !sl.asleep.is_empty() {
                let cam = floptle_core::active_camera(world)
                    .map(|c| floptle_core::world_transform(world, c).translation);
                sl.wake_due(time as f64, cam, |id| {
                    world.entity_at(id).map(|e| floptle_core::world_transform(world, e).translation)
                });
            }
        }
        // Pass 2: run each script's start/update.
        self.run_pass(world, &work, dt, time, Pass::Frame, floptle_input::Domain::Frame);
        // Every `nav.agent` walks here: after the orders this frame's scripts
        // gave, before those writes reach the ECS.
        let nav_t = self.part_start();
        self.step_nav_agents(dt);
        self.part_end("scriptsNav", nav_t);
        // Bindings run after every `update`, so a label always shows this
        // frame's value rather than last frame's, and before the flush, so a
        // binding's write rides the same pass as a hand-written one.
        let bind_t = self.part_start();
        self.run_ui_bindings();
        self.part_end("scriptsBindings", bind_t);
        self.flush_writes(world);
        self.check_ui_listeners(world);

        // Drop environments whose (node, script) no longer exists — a node
        // deleted some way that did not call `onDestroy` first, or a script
        // taken off its node. Told now, with the environment still intact;
        // the node itself may already be gone.
        let stale_ids: Vec<(u32, KindId)> = if sweep {
            self.instances.iter().filter(|(_, i)| !i.seen).map(|(k, _)| *k).collect()
        } else {
            Vec::new()
        };
        let stale: Vec<(u32, String)> = stale_ids.iter().map(|k| self.named_key(*k)).collect();
        if !stale.is_empty() {
            self.call_on_destroy(world, &stale);
        }
        for (k, id) in stale.into_iter().zip(stale_ids) {
            self.destroy_told.remove(&k);
            if let Some(inst) = self.instances.remove(&id) {
                let _ = self.lua.remove_registry_value(inst.env);
            }
            self.envs.borrow_mut().remove(&k);
            self.drop_net_instance(&k);
            self.drop_ui_listeners_of(&k);
            self.drop_scatter_of(&k, u32::MAX);
            self.sleepers.borrow_mut().forget(k.0, &k.1);
        }
        self.publish_world_counts(world);
    }

    /// `perf.world()`'s script and node counts, after the frame pass.
    fn publish_world_counts(&self, world: &World) {
        let (nodes, nodes_on) = {
            let sw = self.switches.borrow();
            ((sw.on().len() + sw.off_count()) as u32, sw.on().len() as u32)
        };
        let scripts_on: u32 = {
            let c = self.work_cache.borrow();
            c.on.iter().filter_map(|&e| world.get::<Scripts>(e)).map(|s| s.0.iter().filter(|x| x.enabled).count() as u32).sum()
        };
        let asleep: u32 = self.sleepers.borrow().asleep.values().map(|v| v.len() as u32).sum();
        let built = self.instances.len() as u32;
        self.profile.borrow_mut().set_world(|w| {
            w.nodes = nodes;
            w.nodes_on = nodes_on;
            w.scripts_built = built;
            w.scripts_on = scripts_on;
            w.scripts_asleep = asleep;
        });
    }

    /// `drawDt`: seconds the drawn world moved between the last two frames
    /// drawn. Set once a frame, at the late pass, so `update` reads the step
    /// the positions it sees were drawn over. Equals `dt` until ticks drop.
    pub fn set_draw_dt(&self, draw_dt: f32) {
        let _ = self.lua.globals().raw_set("drawDt", draw_dt);
    }

    /// The simulation's clock, for the pass about to run: `simTime` is the
    /// seconds the simulation has actually advanced (ticks run times the
    /// step), `simDt` what it advanced since this pass last ran. They equal
    /// `time` and `dt` until the catch-up budget or slow motion drops ticks;
    /// then `time` keeps the frame and these keep the physics. Every script
    /// reads the same pair, as with `time` (see `run_pass`).
    pub fn set_sim_clock(&self, sim_time: f64, sim_dt: f64) {
        let g = self.lua.globals();
        let _ = g.raw_set("simTime", sim_time);
        let _ = g.raw_set("simDt", sim_dt);
        // A swell runs on this clock: `water.at` in a pass answers for the
        // surface as it stands at that pass's `simTime`.
        self.set_water_clock(sim_time);
    }

    /// Run every script's `fixedUpdate(node, dt)` for one gameplay tick (the netcode-era
    /// fixed step, `docs/multiplayer.md` §3). Called zero or more times per frame by
    /// the play loop, between [`Self::run`] (which handles `start`/`update`, instance
    /// lifecycle, and hot reload) and the physics tick — so `dt` here is the constant
    /// tick delta and gameplay code sees the same cadence the sim steps at.
    ///
    /// Instances are the ones `run` built this frame; a not-yet-`start`ed script is
    /// skipped (its `start` fires in the next frame pass first). Errors accumulate onto
    /// the frame's list rather than clearing it.
    pub fn run_fixed(&mut self, world: &mut World, dt: f32, time: f32) {
        let _budget = self.budget.arm();
        // Re-mirror the scene: earlier ticks this frame moved transforms/physics, and
        // handles must read post-step state, not the frame-start snapshot.
        self.sync_scene(world);
        // Advance `after`/`every`/`tween` timers — here and only here (the global
        // tick). `run_fixed_for` replays must not touch the scheduler, or a net
        // correction double-fires every pending timer. Before the script pass, so
        // a timer's effects are visible to this tick's `fixedUpdate`s.
        {
            let span = self.profile.borrow().enabled().then(floptle_core::profile::Span::new);
            crate::sched_api::tick(&self.sched, &self.logs, dt as f64);
            if let Some(span) = span {
                self.profile.borrow_mut().record_part("scriptsTimers", span.ms());
            }
        }
        // A switched-off node's scripts do not run — not its `update`, not its
        // `start`, and (because the node is out of the sim too) not its collision
        // hooks. `Disabled` is inherited, so turning off a folder turns off every
        // script under it.
        let work = self.scripted_and_on(world);
        self.run_pass(world, &work, dt, time, Pass::Fixed, floptle_input::Domain::Tick);
        self.flush_writes(world);
    }

    /// Run every script's `lateUpdate(node, dt)` — the camera pass. The driver
    /// calls it once per frame after scripts, animation, physics, and the
    /// interpolated transform writeback, so a follower (orbit camera, name
    /// tag, listener) samples this frame's final poses. Positioning a camera
    /// in `update` reads the previous frame's pose — a follow error of
    /// `velocity × dt` that turns frame-time noise into visible jitter.
    pub fn run_late(&mut self, world: &mut World, dt: f32, time: f32) {
        let _budget = self.budget.arm();
        // Re-mirror: physics writeback just moved transforms.
        self.sync_scene(world);
        // A switched-off node's scripts do not run — not its `update`, not its
        // `start`, and (because the node is out of the sim too) not its collision
        // hooks. `Disabled` is inherited, so turning off a folder turns off every
        // script under it.
        let work = self.scripted_and_on(world);
        self.run_pass(world, &work, dt, time, Pass::Late, floptle_input::Domain::Frame);
        self.flush_writes(world);
    }

    /// Run one entity's `fixedUpdate` for one tick — the prediction-replay
    /// driver (`docs/multiplayer.md` §6): after a correction, the owner's
    /// controller re-runs its buffered inputs off the server state, touching
    /// only the predicted node's scripts.
    pub fn run_fixed_for(&mut self, world: &mut World, eid: u32, dt: f32, time: f32) {
        self.run_one(world, eid, dt, time, true);
    }

    /// Run one entity's frame pass (`update`) at the gameplay-tick cadence —
    /// how a predicted node's `update`-style controller stays deterministic in
    /// a net session: the server integrates it per tick, so the owning client
    /// must too, or every snapshot reads as a misprediction and the two sides
    /// fight. Pair with the frame filter (skip it in the per-frame pass).
    pub fn run_frame_for(&mut self, world: &mut World, eid: u32, dt: f32, time: f32) {
        self.run_one(world, eid, dt, time, false);
    }

    fn run_one(&mut self, world: &mut World, eid: u32, dt: f32, time: f32, fixed: bool) {
        let _budget = self.budget.arm();
        self.sync_scene(world);
        let work: Vec<Entity> = world
            .query::<Scripts>()
            .filter(|(e, _)| e.index() == eid)
            .map(|(e, _)| e)
            .collect();
        // The targeted passes bypass the skip sets — they are the substitute
        // execution for a filtered entity.
        let (skip, fskip, dskip) = (
            std::mem::take(&mut self.script_skip),
            std::mem::take(&mut self.frame_skip),
            std::mem::take(&mut self.driver_skip),
        );
        // both targeted passes run on the gameplay tick, including the `update`
        // one — that is the whole point of `run_frame_for`. So a predicted
        // node's `update` reads tick input, or client and server would resolve
        // different edges and every snapshot would read as a misprediction.
        self.run_pass(
            world,
            &work,
            dt,
            time,
            if fixed { Pass::Fixed } else { Pass::Frame },
            floptle_input::Domain::Tick,
        );
        self.script_skip = skip;
        self.frame_skip = fskip;
        self.driver_skip = dskip;
        self.flush_writes(world);
    }

    /// Skip these entities' scripts in every pass — a networked client doesn't
    /// run server-authoritative nodes' scripts (their state arrives in
    /// snapshots). Pass an empty set to clear (Stop / role change).
    /// Is `eid` excluded from the global script passes? True means something
    /// else has taken responsibility for running it (the rollback driver, the
    /// host's replayed-input pass) — and if nothing has, its scripts never run
    /// at all, which is a failure with no symptom other than silence.
    pub fn is_filtered(&self, eid: u32) -> bool {
        self.script_skip.contains(&eid) || self.driver_skip.contains(&eid)
    }

    /// Is `eid` in the snapshot-driven filter — the one that gates every pass,
    /// `lateUpdate` included? A driver-owned node must never be in here: no
    /// driver replays the late pass, so it would simply stop.
    pub fn is_snapshot_filtered(&self, eid: u32) -> bool {
        self.script_skip.contains(&eid)
    }

    pub fn set_script_filter(&mut self, skip: std::collections::HashSet<u32>) {
        self.script_skip = skip;
    }

    /// Skip these entities in the per-frame pass only (`update`) — the driver
    /// re-runs them on the gameplay tick via [`Self::run_frame_for`] instead
    /// (a predicted node in a net session). `fixedUpdate` is unaffected.
    pub fn set_frame_filter(&mut self, skip: std::collections::HashSet<u32>) {
        self.frame_skip = skip;
    }

    /// A driver (the rollback driver, the replayed-input pass) is taking over
    /// these nodes' ticks: their `fixedUpdate` and `update` run from there
    /// instead of the global passes, and their `lateUpdate` keeps running
    /// here. Adds to the set rather than replacing it, since a driver owns
    /// only part of it.
    ///
    /// A separate set from [`Self::set_script_filter`]: a snapshot-driven node
    /// is not simulated locally at all, so skipping every pass is right, while
    /// a driver-owned node is locally simulated and only the scheduling of its
    /// ticks moved. `lateUpdate` is where a node's presentation transform is
    /// written, after the interpolated writeback, and it has no substitute
    /// anywhere; skipped, a game breaks the moment a node becomes a Rollback
    /// node, with no error and no log line.
    pub fn extend_filters(&mut self, skip: impl IntoIterator<Item = u32> + Clone) {
        self.driver_skip.extend(skip);
    }

    /// Whole-set form of [`Self::extend_filters`] — the session recomputing who
    /// the driver owns. Pass an empty set to clear (Stop / session end).
    pub fn set_driver_filter(&mut self, skip: std::collections::HashSet<u32>) {
        self.driver_skip = skip;
    }

    /// Undo an [`Self::extend_filters`] — the same caller taking its own half
    /// back out. Needed because the whole-set setters do not always run after a
    /// caller stops owning a set (an entity index left behind here is later
    /// Reused by the allocator, and would then silently skip an unrelated
    /// node's scripts).
    pub fn shrink_filters(&mut self, drop: impl IntoIterator<Item = u32> + Clone) {
        for eid in drop.clone() {
            self.driver_skip.remove(&eid);
        }
        // Both sets, in case a driver wrote into both: a stale index here
        // would silently skip an unrelated node once the allocator reused it.
        for eid in drop.clone() {
            self.script_skip.remove(&eid);
        }
        for eid in drop {
            self.frame_skip.remove(&eid);
        }
    }

    /// One lifecycle pass over `work`: per-frame (`start`/`update`), per-tick
    /// (`fixedUpdate`), or post-physics (`lateUpdate`), with the same self-move
    /// write-back rules.
    /// A wall clock for a named part of the script bucket, only while the
    /// profiler collects (see [`Self::part_end`]).
    fn part_start(&self) -> Option<floptle_core::profile::Span> {
        self.profile.borrow().enabled().then(floptle_core::profile::Span::new)
    }

    /// Name the time since [`Self::part_start`] as `part` of the script
    /// bucket. The bucket is the whole pass; its parts say what the engine
    /// did around the hooks, which no Lua line and no named call shows.
    fn part_end(&self, part: &'static str, span: Option<floptle_core::profile::Span>) {
        if let Some(span) = span {
            self.profile.borrow_mut().record_part(part, span.ms());
        }
    }

    /// Every node with scripts that is not switched off, in scene order: one
    /// pass's work list. Its ancestors are worked out once for the whole list
    /// ([`floptle_core::TreeCache`]): asking each node climbed its chain once
    /// per pass, three passes a frame. The time goes to `scriptsWorkList`.
    /// The switched-on scripted nodes, in scene order (the order every pass
    /// runs them in).
    ///
    /// Kept between passes: worked out again only when the switch index
    /// moved (something was switched on or off, reparented, spawned or
    /// despawned) or a node gained or lost its scripts. A world with most of
    /// its rooms put away paid, every pass, for a walk over every scripted
    /// node in it and each one's ancestors, to learn that most were off.
    fn scripted_and_on(&self, world: &World) -> Vec<Entity> {
        let span = self.profile.borrow().enabled().then(floptle_core::profile::Span::new);
        self.refresh_work(world);
        let work = self.work_cache.borrow().on.clone();
        if let Some(span) = span {
            self.profile.borrow_mut().record_part("scriptsWorkList", span.ms());
        }
        work
    }

    /// Bring [`Self::work_cache`] up to date (see [`Self::scripted_and_on`]).
    fn refresh_work(&self, world: &World) {
        let mut sw = self.switches.borrow_mut();
        sw.refresh(world);
        let mut c = self.work_cache.borrow_mut();
        let scripts = std::any::TypeId::of::<Scripts>();
        let stale = c.rev != sw.revision()
            || c.cursor.is_none_or(|cur| {
                world.changes_since(cur).is_none_or(|ch| {
                    ch.iter().any(|x| match x.kind {
                        floptle_core::ChangeKind::Lifetime => true,
                        // A write to a node's scripts (a param) leaves the list
                        // as it was; attaching or taking off the component
                        // does not.
                        floptle_core::ChangeKind::Component(t) if t == scripts => {
                            let has = world.entity_at(x.index).is_some_and(|e| world.get::<Scripts>(e).is_some());
                            let listed = c.on.iter().chain(c.off.iter()).any(|e| e.index() == x.index);
                            has != listed
                        }
                        _ => false,
                    })
                })
            });
        c.cursor = Some(world.change_cursor());
        if !stale {
            return;
        }
        c.rev = sw.revision();
        c.on.clear();
        c.off.clear();
        for (e, _) in world.query::<Scripts>() {
            // The index knows the nodes with a transform; a scripted entity
            // without one (rare) is asked the slow way.
            let off = if world.get::<Transform>(e).is_some() { sw.is_off(e) } else { floptle_core::is_disabled(world, e) };
            if off {
                c.off.push(e);
            } else {
                c.on.push(e);
            }
        }
    }

    fn run_pass(
        &mut self,
        world: &mut World,
        work: &[Entity],
        dt: f32,
        time: f32,
        pass: Pass,
        domain: floptle_input::Domain,
    ) {
        // Point the action API at this pass's input domain before any script
        // runs. It is passed in rather than derived from `pass` because the
        // prediction paths run an `update` pass on the tick clock.
        self.input_domain.set(domain);
        // `http.*` warns when it is called from the tick pass — a reply arrives
        // when it arrives, which no replay can reproduce.
        self.http_in_fixed.set(pass == Pass::Fixed);
        // `time` and `dt` are the pass's, for every script, before any runs.
        // Written into each script's own environment as its hooks ran, a
        // function of one script called from another read its own last value:
        // a frame behind, or nil before its first hook in the scene. A script's
        // environment falls through to these (`build_env`), so one write here
        // is every script's.
        let g = self.lua.globals();
        let _ = g.raw_set("time", time as f64);
        let _ = g.raw_set("dt", dt as f64);
        // Before the driver has run a tick, the tick clock still reads as
        // numbers: no blend yet, and no tick.
        if matches!(g.raw_get::<Value>("tickAlpha"), Ok(Value::Nil)) {
            let _ = g.raw_set("tickAlpha", 0.0);
            let _ = g.raw_set("tickTime", 0.0);
        }
        // The pass's own wall clock, and what of it went to the hooks (each
        // script's figure). The rest is the engine between them: skips,
        // sleepers, the transform write-back. Named, so the script bucket's
        // remainder is never a mystery a game cannot see into.
        let pass_t = self.profile.borrow().enabled().then(floptle_core::profile::Span::new);
        let mut in_hooks = 0.0f32;
        // What went to instances with no hook for this pass, keeping their
        // `node` tables current — named on its own (`scriptsHookless`), so it
        // is neither a hook's figure nor a mystery.
        let mut in_hookless = 0.0f32;
        for e in work {
            if self.script_skip.contains(&e.index()) {
                continue; // networked: this node's state arrives in snapshots
            }
            // A driver owns this node's ticks, not its frames. `lateUpdate` is
            // per-frame cosmetic work that no driver replays — and must not be
            // replayed, since a rollback frame runs many ticks and would fire it
            // once per tick. So it alone survives this filter.
            if pass != Pass::Late && self.driver_skip.contains(&e.index()) {
                continue; // driver-owned: its fixedUpdate/update run from there
            }
            if pass == Pass::Frame && self.frame_skip.contains(&e.index()) {
                continue; // predicted: its `update` re-runs on the tick clock
            }
            let Some(mut tr) = world.get::<Transform>(*e).copied() else { continue };
            // Borrowed, not cloned: no hook can reach the world, so nothing
            // changes a node's script list while its scripts run. Cloning
            // every list — names, params, strings — three passes a frame was
            // an allocation per scripted node per pass.
            let Some(scripts) = world.get::<Scripts>(*e) else { continue };
            let tr0 = tr; // pass-start, to detect a self-move via the `node` argument
            let mut ran = false;
            for inst in &scripts.0 {
                // Asleep (`script.sleep`): not called at all — no hook, no
                // node stamp, no setup. A `fixedUpdate` on a lower rate
                // (`script.setRate`) skips the ticks between its calls and is
                // handed the time since the last one.
                let mut dt = dt;
                if inst.enabled && self.sleepers.borrow().is_asleep(e.index(), &inst.kind) {
                    continue;
                }
                if inst.enabled && pass == Pass::Fixed {
                    match self.sleepers.borrow_mut().fixed_dt(e.index(), &inst.kind, dt) {
                        Some(d) => dt = d,
                        None => continue,
                    }
                }
                // No hook for this pass: only what the script could notice of
                // the walk is done, and for most such instances that is
                // nothing — see `hookless_here`. They used to go the whole
                // road below, a `String` key and a node stamp each, three
                // passes a frame and every tick, in no hook's figure.
                if inst.enabled {
                    match self.hookless_here(e.index(), &inst.kind, pass, &tr) {
                        Hookless::No => {}
                        Hookless::Nothing => {
                            ran = true;
                            continue;
                        }
                        Hookless::Refresh(key) => {
                            let span = self.profile.borrow().enabled().then(floptle_core::profile::Span::new);
                            self.charge_memory_to(Some(&inst.kind));
                            // Engine work, not the script's: the stamp check
                            // runs a little Lua, which the sampler must not
                            // take for a script line nor charge the engine's
                            // time since the last sample to.
                            self.budget.restart();
                            self.refresh_hookless(key, &inst.kind, &mut tr);
                            if let Some(span) = span {
                                let ms = span.ms();
                                in_hooks += ms;
                                in_hookless += ms;
                            }
                            ran = true;
                            continue;
                        }
                    }
                }
                if inst.enabled {
                    // Per-script attribution. One `Instant` pair
                    // per instance per pass would be thousands of syscalls in a
                    // crowded scene, so it is skipped entirely unless somebody is
                    // collecting — the profiler must not be a frame cost itself.
                    // Named by kind, because "which of my scripts is doing this"
                    // is the whole question and a game author says `planet_walker`,
                    // not entity 4173.
                    let span = self.profile.borrow().enabled().then(floptle_core::profile::Span::new);
                    // Heap size before the call, only while somebody is
                    // attributing allocation (`track_alloc`) — a counter read,
                    // but two per instance per pass is still not free.
                    let heap0 = self.alloc_track.get().then(|| self.lua.used_memory());
                    self.charge_memory_to(Some(&inst.kind));
                    // This script's own clock: what the ones before it spent
                    // is not its time — see `budget`.
                    self.budget.restart();
                    let called = self.tick_instance(
                        *e, &inst.kind, &inst.params, &inst.refs, &inst.strs,
                        inst.pinned_bools.as_deref(), &mut tr, dt, time, pass,
                    );
                    if let Some(heap0) = heap0 {
                        let grew = self.lua.used_memory().saturating_sub(heap0) as u64;
                        if grew > 0 {
                            *self.alloc_by_kind.borrow_mut().entry(inst.kind.clone()).or_default() += grew;
                        }
                    }
                    // **Only a script that actually ran gets charged for the
                    // time.** This is wall clock, so whatever the machine did
                    // during the span lands on whoever was inside it — and a
                    // script with no hook for this pass is inside a span that
                    // does nothing at all. A game profiling itself found 12–21 ms
                    // "peaks" attributed to a file with no `update` in it, and
                    // went looking for the problem in the wrong place. A stall
                    // can still land on a script that is running; that is
                    // inherent to sampling a wall clock, and `docs/scripting.md`
                    // says so rather than implying otherwise.
                    if let Some(span) = span {
                        let ms = span.ms();
                        in_hooks += ms;
                        if called {
                            self.profile.borrow_mut().record_script(&inst.kind, ms);
                        }
                    }
                    ran = true;
                }
            }
            // Only write back when the script moved its own node via the `node` argument.
            // If it didn't, leave the transform alone so a write from another script's
            // handle (which lands in the mirror) isn't clobbered by a no-op rewrite. A
            // later script reading this node via a handle then sees the move this frame.
            if ran && tr != tr0 {
                if let Some(slot) = world.get_mut::<Transform>(*e) {
                    *slot = tr;
                }
                let mut s = self.scene.borrow_mut();
                s.transforms.insert(e.index(), tr);
                s.dirty.remove(&e.index());
            }
        }
        self.charge_memory_to(None);
        if let Some(t) = pass_t {
            let mut p = self.profile.borrow_mut();
            p.record_part("scriptsBetweenHooks", (t.ms() - in_hooks).max(0.0));
            if in_hookless > 0.0 {
                p.record_part("scriptsHookless", in_hookless);
            }
        }
    }

    /// Flush a pass's queued writes to the ECS: cross-node handle transforms, model /
    /// material / visibility swaps, and `node:getcomponent(...)` field writes. Runs
    /// after every pass (frame or fixed) so a tick's writes land before physics steps.
    fn flush_writes(&mut self, world: &mut World) {
        let span = self.profile.borrow().enabled().then(floptle_core::profile::Span::new);
        self.flush_writes_inner(world);
        if let Some(span) = span {
            self.profile.borrow_mut().record_part("scriptsFlush", span.ms());
        }
    }

    /// [`Self::flush_writes`]'s body, timed by it into `scriptsFlush`.
    fn flush_writes_inner(&mut self, world: &mut World) {
        // Flush transforms that a handle wrote on other nodes back to the ECS.
        self.flush_scene(world);
        // Model swaps: the node becomes the model before the construction
        // writes below see it. A runtime prop made with `n.model = …` then
        // `n:setMaterial{ color = … }` in one callback was still an Empty when
        // its material landed, so it got a whole Material and lost its own
        // textures, leaves and normal maps. (Paths stay in `model_changes`
        // for the editor to drain and import the mesh.)
        {
            let scene = self.scene.borrow();
            for (eid, path) in self.model_changes.borrow().iter() {
                let Some(&ent) = scene.ents.get(eid) else { continue };
                match world.get_mut::<Matter>(ent) {
                    Some(Matter::Mesh { asset_path }) => *asset_path = path.clone(),
                    // An Empty — what `createNode` makes — becomes the model,
                    // which is how a script assembles an object at runtime.
                    None | Some(Matter::Empty) => {
                        world.insert(ent, Matter::Mesh { asset_path: path.clone() });
                    }
                    // Anything else already is something; swapping a light or a
                    // camera for a model would throw that away. Said once.
                    Some(other) => {
                        if self.model_warned.insert(*eid) {
                            let dbg = format!("{other:?}");
                            let kind = dbg.split([' ', '{', '(']).next().unwrap_or("").to_string();
                            let name = world
                                .get::<floptle_core::Name>(ent)
                                .map(|n| n.0.clone())
                                .unwrap_or_default();
                            self.logs.borrow_mut().push(crate::ScriptLog {
                                level: crate::LogLevel::Warn,
                                msg: format!(
                                    "node.model = \"{path}\" on \"{name}\" does nothing: it is a \
                                     {kind}, and only an Empty or a model node can wear a model. \
                                     Make a child for it — createNode(\"Part\", node) then \
                                     part.model = \"{path}\"."
                                ),
                                source: None,
                            });
                        }
                    }
                }
            }
        }
        // Construction-API writes (setCelestial/setMaterial/setTerrain/
        // setPrimitive) — before the numeric component mirror, so a component
        // created here can be tweaked by getcomponent writes the same pass.
        {
            let sets = std::mem::take(&mut *self.rich_sets.borrow_mut());
            if !sets.is_empty() {
                let (ents, tilesets) = {
                    let s = self.scene.borrow();
                    (s.ents.clone(), s.tilesets.clone())
                };
                crate::api::apply_rich_sets(world, &ents, sets, &tilesets);
            }
        }
        // 2D sprite batches: immediate mode, scoped to the frame. Whatever the
        // scripts drew since the frame began is the node's whole set of
        // sprites, and a batch nobody drew to all frame draws nothing, so
        // `b:draw` behaves like `draw.*`: no retained list, no pool to grow, no
        // `clear()` to forget on the frame a wave dies.
        //
        // The frame, not the pass, is the unit. Emptying per pass would let the
        // fixed and late passes wipe whatever `update` drew, and a game with
        // its renderer in `update` would draw nothing at all. `draw.rect` and
        // `draw.line` are drained once a frame by the driver, and these have
        // the same lifetime.
        //
        // `sprites_written` is how a pass that drew nothing new costs nothing:
        // the accumulator only grows within a frame, so an unchanged total
        // means unchanged contents. It is reset rather than zeroed at the frame
        // boundary, since a frame that draws the same number of sprites as the
        // last one is still drawing them somewhere else.
        {
            let drawn = self.sprite_draws.borrow();
            let n: usize = drawn.values().map(Vec::len).sum();
            if self.sprites_written != Some(n) {
                let batches: Vec<(Entity, u32)> = world
                    .query::<Matter>()
                    .filter(|(_, m)| matches!(m, Matter::SpriteBatch { .. }))
                    .map(|(e, _)| (e, e.index()))
                    .collect();
                for (ent, id) in batches {
                    let list = drawn.get(&id).cloned().unwrap_or_default();
                    match world.get_mut::<floptle_core::Sprites>(ent) {
                        Some(slot) => slot.0 = list,
                        None => world.insert(ent, floptle_core::Sprites(list)),
                    }
                }
                self.sprites_written = Some(n);
            }
        }
        // Persist `params.X = ...` writes into the node's stored ScriptInst —
        // the next pass seeds from them (the write sticks) and the Inspector
        // shows them live. Stop reverts them with the rest of the play state.
        {
            let scene = self.scene.borrow();
            for (eid, kind, key, v) in self.param_writes.borrow_mut().drain(..) {
                if let Some(&ent) = scene.ents.get(&eid)
                    && let Some(scripts) = world.get_mut::<Scripts>(ent)
                    && let Some(inst) = scripts.0.iter_mut().find(|i| i.kind == kind)
                {
                    match v {
                        crate::ParamWrite::Num(v) => {
                            match inst.params.iter_mut().find(|(k, _)| *k == key) {
                                Some(slot) => slot.1 = v,
                                None => inst.params.push((key, v)),
                            }
                        }
                        crate::ParamWrite::Str(v) => {
                            match inst.strs.iter_mut().find(|(k, _)| *k == key) {
                                Some(slot) => slot.1 = v,
                                None => inst.strs.push((key, v)),
                            }
                        }
                    }
                }
            }
        }
        // Apply script-driven material swaps, resolved here against the lent
        // preset map. (A model swap was made before the construction writes.)
        {
            let scene = self.scene.borrow();
            let mats = self.materials.borrow();
            for (eid, refstr) in self.material_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid)
                    && let Some(m) = mats.get(&material_key(refstr)) {
                        world.insert(ent, m.clone());
                    }
            }
            // `bar.visible = show` every frame with `show` unchanged is the
            // common case, and a write that changes nothing should cost nothing.
            for (eid, shown) in self.visible_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid)
                    && world.get::<Visible>(ent).is_none_or(|v| v.0 != *shown)
                {
                    world.insert(ent, Visible(*shown));
                }
            }
            for (eid, casts) in self.cast_shadow_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid)
                    && world.get::<floptle_core::CastShadow>(ent).is_none_or(|c| c.0) != *casts
                {
                    world.insert(ent, floptle_core::CastShadow(*casts));
                }
            }
            // `node.enabled = …`. Absence is enabled, so turning one on removes the
            // marker rather than storing a `true` — same rule as `layer`, and it keeps
            // scene files free of a field that means nothing.
            // A write that changes nothing writes nothing: a switch logged is
            // every cache of what is switched off worked out again.
            for (eid, on) in self.enabled_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    let off = world.get::<floptle_core::Disabled>(ent).is_some();
                    if *on && off {
                        world.remove::<floptle_core::Disabled>(ent);
                        self.enabled_toggled.set(true);
                    } else if !*on && !off {
                        world.insert(ent, floptle_core::Disabled);
                        self.enabled_toggled.set(true);
                    }
                }
            }
            // `node.childrenEnabled = …`: the same, for everything under it.
            for (eid, on) in self.children_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    let off = world.get::<floptle_core::ChildrenOff>(ent).is_some();
                    if *on && off {
                        world.remove::<floptle_core::ChildrenOff>(ent);
                        self.enabled_toggled.set(true);
                    } else if !*on && !off {
                        world.insert(ent, floptle_core::ChildrenOff);
                        self.enabled_toggled.set(true);
                    }
                }
            }
            // `node.persistent = …`. Same shape as `enabled`, opposite polarity:
            // presence is the flag, so `false` removes the marker.
            for (eid, on) in self.persistent_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    if *on {
                        world.insert(ent, floptle_core::Persistent);
                    } else {
                        world.remove::<floptle_core::Persistent>(ent);
                    }
                }
            }
            // `node.layer = ...` (pre-validated): "Default" removes the
            // component (absence is Default — keeps scene files clean).
            for (eid, layer) in self.layer_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    if layer == floptle_core::layers::DEFAULT_LAYER {
                        world.remove::<floptle_core::Layer>(ent);
                    } else {
                        world.insert(ent, floptle_core::Layer(layer.clone()));
                    }
                }
            }
            // Tag edits: the handle computed the node's full new list.
            for (eid, tags) in self.tag_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    if tags.is_empty() {
                        world.remove::<floptle_core::Tags>(ent);
                    } else {
                        world.insert(ent, floptle_core::Tags(tags.clone()));
                    }
                }
            }
            // Renames. The mirror patches its name lists on the next sync, so
            // `find` answers with the new name from the next pass on.
            for (eid, name) in self.name_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    world.insert(ent, floptle_core::Name(name.clone()));
                }
            }
            // `node.text = ...`: write the UI element's label (creating the text
            // spec if the element doesn't have one yet).
            for (eid, txt) in self.ui_text_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid)
                    && let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(ent)
                {
                    spec.text.get_or_insert_with(Default::default).text = txt.clone();
                }
            }
            // `node.style = ...`: swap which named style paints the element —
            // a row that becomes an error row, a button that turns primary.
            for (eid, name) in self.ui_style_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid)
                    && let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(ent)
                {
                    spec.style = name.clone();
                }
            }
            // Apply node:getcomponent(...) field writes back to the ECS.
            for ((eid, comp, field), val) in self.component_changes.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    apply_component_field(world, ent, comp, field, *val);
                }
            }
            for ((eid, comp, field), c) in self.component_colors.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    crate::apply_component_color(world, ent, comp, field, *c);
                }
            }
            // String-valued component writes — `el.texture = "portraits/sae.png"`
            // and friends. The apply side has existed since the animation
            // system's property tracks used it; until 0052 nothing in Lua could
            // reach it, so a portrait assignment did nothing at all, silently.
            for ((eid, comp, field), s) in self.component_strs.borrow().iter() {
                if let Some(&ent) = scene.ents.get(eid) {
                    crate::apply_component_field_str(world, ent, comp, field, s);
                }
            }
            // `node:setShaderParam(name, ...)`: fold into the node's UI element
            // (when it has a `stage ui` shader), the sky, or its Material's
            // params. The per-frame shader drivers see the change and upload a
            // uniform write — never a recompile.
            let param_sets: Vec<_> = self.shader_param_sets.borrow_mut().drain(..).collect();
            for (eid, part, name, v) in param_sets {
                let Some(&ent) = scene.ents.get(&eid) else { continue };
                // **One part of a model**: the write lands on
                // that part's existing override, and only on one that wears a
                // shader. It never creates an override — an override is a whole
                // material, so creating one for a uniform would blank the part
                // to default white with nothing for the uniform to drive, and
                // report nothing. A write with nowhere to land is said once.
                if let Some(part) = part {
                    let target = world
                        .get_mut::<floptle_core::ObjectMaterials>(ent)
                        .and_then(|om| om.0.get_mut(&part));
                    match target {
                        Some(m) if m.shader.is_some() => {
                            m.shader_params.insert(name, v);
                        }
                        Some(_) => shader_nowhere(
                            &mut self.shader_warned, &self.logs, &scene.names,
                            eid, &part, &name, "wears no .flsl shader",
                        ),
                        None => shader_nowhere(
                            &mut self.shader_warned, &self.logs, &scene.names,
                            eid, &part, &name, "has no material override",
                        ),
                    }
                    continue;
                }
                let on_ui = world
                    .get::<floptle_ui::ElementSpec>(ent)
                    .is_some_and(|s| !s.shader.is_empty());
                let on_sky =
                    matches!(world.get::<Matter>(ent), Some(Matter::Skybox { .. }));
                let on_post =
                    matches!(world.get::<Matter>(ent), Some(Matter::PostProcess { .. }));
                if on_post {
                    // A PostProcess node holds a list of screen shaders, so the
                    // name may carry which one: `"inkOutline.thickness"`. Left
                    // bare it writes the knob on every pass that has one, which
                    // is what a scene with a single screen shader wants and what
                    // it will almost always be.
                    //
                    // Matched on the file stem, because the file name is what
                    // the Inspector shows and what a script author is looking
                    // at — not the project-relative path they never typed.
                    if let Some(Matter::PostProcess { screen_shaders, .. }) =
                        world.get_mut::<Matter>(ent)
                    {
                        let (want, knob) = match name.split_once('.') {
                            Some((pass, knob)) => (Some(pass.to_ascii_lowercase()), knob),
                            None => (None, name.as_str()),
                        };
                        for pass in screen_shaders.iter_mut() {
                            let stem = std::path::Path::new(&pass.shader)
                                .file_stem()
                                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                                .unwrap_or_default();
                            if want.as_ref().is_none_or(|w| *w == stem) {
                                pass.params.insert(knob.to_string(), v);
                            }
                        }
                    }
                } else if on_ui {
                    if let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(ent) {
                        spec.shader_params.insert(name, v);
                    }
                } else if on_sky {
                    // Before the Material arm, not after: the sky pipeline reads
                    // `Matter::Skybox.shader_params`, so that is where a write
                    // has to land even on the unlikely sky node that also
                    // carries a Material.
                    if let Some(Matter::Skybox { shader_params, .. }) = world.get_mut::<Matter>(ent)
                    {
                        shader_params.insert(name, v);
                    }
                } else if let Some(mat) = world.get_mut::<floptle_core::Material>(ent) {
                    mat.shader_params.insert(name, v);
                } else if !fan_out_param(world, ent, &name, v) {
                    // A model with per-part overrides and no node Material:
                    // the write fans out to every part that wears a shader
                    // (above), and with none it must say so, not vanish.
                    shader_nowhere(
                        &mut self.shader_warned, &self.logs, &scene.names,
                        eid, "", &name, "has no Material and no part wears a shader",
                    );
                }
            }
            // `node:setShaderParam(name, { … })`: a whole uniform array. It
            // lands where a single knob would: on the screen shaders that
            // declare one (`"waterfx.bodies"` for one pass, `"bodies"` for
            // every pass), on one part's material through its handle, or on
            // the node's own Material, fanning out to the parts that wear a
            // shader when the node has none. The list a script writes every
            // frame is the same length every frame: its storage is reused.
            let fill = |slot: &mut Vec<[f32; 4]>, values: &[[f32; 4]]| {
                slot.clear();
                slot.extend_from_slice(values);
            };
            let array_sets: Vec<_> = self.shader_array_sets.borrow_mut().drain(..).collect();
            for (eid, part, name, values) in array_sets {
                let Some(&ent) = scene.ents.get(&eid) else { continue };
                if let Some(part) = part {
                    let target = world
                        .get_mut::<floptle_core::ObjectMaterials>(ent)
                        .and_then(|om| om.0.get_mut(&part));
                    match target {
                        Some(m) if m.shader.is_some() => fill(m.shader_arrays.entry(name).or_default(), &values),
                        Some(_) => shader_nowhere(
                            &mut self.shader_warned, &self.logs, &scene.names,
                            eid, &part, &name, "wears no .flsl shader",
                        ),
                        None => shader_nowhere(
                            &mut self.shader_warned, &self.logs, &scene.names,
                            eid, &part, &name, "has no material override",
                        ),
                    }
                    continue;
                }
                if let Some(Matter::PostProcess { screen_shaders, .. }) = world.get_mut::<Matter>(ent) {
                    let (want, knob) = match name.split_once('.') {
                        Some((pass, knob)) => (Some(pass.to_ascii_lowercase()), knob),
                        None => (None, name.as_str()),
                    };
                    for pass in screen_shaders.iter_mut() {
                        if want.as_ref().is_none_or(|w| *w == screen_shader_stem(&pass.shader)) {
                            fill(pass.arrays.entry(knob.to_string()).or_default(), &values);
                        }
                    }
                } else if let Some(mat) = world.get_mut::<floptle_core::Material>(ent) {
                    fill(mat.shader_arrays.entry(name).or_default(), &values);
                } else {
                    let mut landed = false;
                    if let Some(om) = world.get_mut::<floptle_core::ObjectMaterials>(ent) {
                        for m in om.0.values_mut().filter(|m| m.shader.is_some()) {
                            fill(m.shader_arrays.entry(name.clone()).or_default(), &values);
                            landed = true;
                        }
                    }
                    if !landed {
                        shader_nowhere(
                            &mut self.shader_warned, &self.logs, &scene.names,
                            eid, "", &name, "has no Material and no part wears a shader",
                        );
                    }
                }
            }
            // `node:setShaderTexture(slot, ref)`: point one of the shader's
            // declared texture slots somewhere else, this frame.
            //
            // A shader could always declare up to eight textures; what it could
            // not do was change one at runtime, so every multi-texture effect
            // was frozen at whatever the Inspector was set to when the scene was
            // saved. A damage state, a swapped decal, a screen showing what
            // another camera sees — all of them are this one call.
            //
            // Empty clears the slot rather than binding an empty path: a slot
            // pointed at "" would otherwise fail to resolve every frame and the
            // shader would read whatever the fallback is, silently.
            let texture_sets: Vec<_> = self.shader_texture_sets.borrow_mut().drain(..).collect();
            for (eid, part, slot, path) in texture_sets {
                let Some(&ent) = scene.ents.get(&eid) else { continue };
                let write = |mat: &mut floptle_core::Material| {
                    if path.is_empty() {
                        mat.shader_textures.remove(&slot);
                    } else {
                        mat.shader_textures.insert(slot.clone(), path.clone());
                    }
                };
                // One part: the same rule as a uniform — the existing override
                // that wears a shader, and nothing is created.
                if let Some(part) = part {
                    let target = world
                        .get_mut::<floptle_core::ObjectMaterials>(ent)
                        .and_then(|om| om.0.get_mut(&part));
                    match target {
                        Some(m) if m.shader.is_some() => write(m),
                        Some(_) => shader_nowhere(
                            &mut self.shader_warned, &self.logs, &scene.names,
                            eid, &part, &slot, "wears no .flsl shader",
                        ),
                        None => shader_nowhere(
                            &mut self.shader_warned, &self.logs, &scene.names,
                            eid, &part, &slot, "has no material override",
                        ),
                    }
                    continue;
                }
                // A Post Processing node: the slot of a screen shader, named
                // as its knobs are (`"waterfx.pattern"`, or bare for every
                // pass).
                if let Some(Matter::PostProcess { screen_shaders, .. }) = world.get_mut::<Matter>(ent) {
                    let (want, knob) = match slot.split_once('.') {
                        Some((pass, knob)) => (Some(pass.to_ascii_lowercase()), knob),
                        None => (None, slot.as_str()),
                    };
                    for pass in screen_shaders.iter_mut() {
                        if want.as_ref().is_none_or(|w| *w == screen_shader_stem(&pass.shader)) {
                            if path.is_empty() {
                                pass.textures.remove(knob);
                            } else {
                                pass.textures.insert(knob.to_string(), path.clone());
                            }
                        }
                    }
                    continue;
                }
                if let Some(mat) = world.get_mut::<floptle_core::Material>(ent) {
                    write(mat);
                } else {
                    let mut landed = false;
                    if let Some(om) = world.get_mut::<floptle_core::ObjectMaterials>(ent) {
                        for m in om.0.values_mut().filter(|m| m.shader.is_some()) {
                            write(m);
                            landed = true;
                        }
                    }
                    if !landed {
                        shader_nowhere(
                            &mut self.shader_warned, &self.logs, &scene.names,
                            eid, "", &slot, "has no Material and no part wears a shader",
                        );
                    }
                }
            }
            // `node:setScreenShader(name, on)`: switch one of the PostProcess
            // node's screen shaders on or off this frame. The pass and its knobs
            // stay in the scene either way — an outline that turns on for a boss
            // and off again is one call, not an edit to the scene's list.
            for (eid, name, on) in self.screen_shader_toggles.borrow_mut().drain(..) {
                let Some(&ent) = scene.ents.get(&eid) else { continue };
                if let Some(Matter::PostProcess { screen_shaders, .. }) =
                    world.get_mut::<Matter>(ent)
                {
                    let want = name.to_ascii_lowercase();
                    for pass in screen_shaders.iter_mut() {
                        let stem = std::path::Path::new(&pass.shader)
                            .file_stem()
                            .map(|s| s.to_string_lossy().to_ascii_lowercase())
                            .unwrap_or_default();
                        if want.is_empty() || want == stem {
                            pass.enabled = on;
                        }
                    }
                }
            }
        }
        self.material_changes.borrow_mut().clear();
        self.visible_changes.borrow_mut().clear();
        self.cast_shadow_changes.borrow_mut().clear();
        self.enabled_changes.borrow_mut().clear();
        self.children_changes.borrow_mut().clear();
        self.persistent_changes.borrow_mut().clear();
        self.layer_changes.borrow_mut().clear();
        self.tag_changes.borrow_mut().clear();
        self.name_changes.borrow_mut().clear();
        self.ui_text_changes.borrow_mut().clear();
        self.ui_style_changes.borrow_mut().clear();
        self.component_changes.borrow_mut().clear();
        self.component_colors.borrow_mut().clear();
        self.component_strs.borrow_mut().clear();
    }

    /// Fire UI-interaction hooks on a node's scripts: for each `(entity, hook)`
    /// event, every script instance on that entity that defines `hook` as a
    /// function is called with a node handle (`function clicked(node) ... end`).
    /// Hooks: `hoverStart`, `hoverEnd`, `pressed`, `released`, `clicked`.
    /// Call after [`run`](Self::run) each frame — the events were detected
    /// against this frame's layout, and the writes flush here.
    pub fn run_ui_hooks(&mut self, world: &mut World, events: &[(u32, &str)]) {
        let _budget = self.budget.arm();
        if events.is_empty() {
            return;
        }
        let mut failures: Vec<(String, String)> = Vec::new();
        for (eid, hook) in events {
            let envs: Vec<(String, Table)> = self
                .envs
                .borrow()
                .iter()
                .filter(|((e, _), _)| e == eid)
                .filter_map(|((_, kind), key)| Some((kind.clone(), self.env_of(key)?)))
                .collect();
            for (kind, env) in envs {
                let f = match env.get::<Value>(*hook) {
                    Ok(Value::Function(f)) => f,
                    _ => continue,
                };
                let node = match crate::env::new_node_handle(&self.lua, *eid) {
                    Ok(n) => n,
                    Err(_) => continue,
                };
                *self.net.current.borrow_mut() = Some((*eid, kind.clone()));
                if let Err(err) = f.call::<()>(node) {
                    failures.push((kind.clone(), format!("{kind}: {hook}: {err}")));
                }
                *self.net.current.borrow_mut() = None;
            }
            // …and the closure a described element carried, if any. Same
            // event, same node handle, same place — a made button and an
            // authored one behave identically from here on.
            let handler = self
                .ui_handlers
                .borrow()
                .get(&(*eid, (*hook).to_string()))
                .and_then(|k| self.lua.registry_value::<mlua::Function>(k).ok());
            if let Some(f) = handler
                && let Ok(node) = crate::env::new_node_handle(&self.lua, *eid)
                && let Err(err) = f.call::<()>(node)
            {
                failures.push(("ui.make".into(), format!("ui.make: {hook} handler: {err}")));
            }
            // …and every `ui.on(element, hook, fn)` listener, in registration
            // order. Last, because the element's own script is the specific
            // answer and a manager listening from across the scene is the
            // general one — and because a listener that despawns the screen
            // must not do it out from under the element's own handler.
            let listening: Vec<(u32, String, mlua::Function)> = self
                .ui_listeners
                .borrow()
                .iter()
                .filter(|l| l.e == *eid && l.hook == *hook)
                .filter_map(|l| {
                    let f = self.lua.registry_value::<mlua::Function>(&l.f).ok()?;
                    Some((l.owner.0, l.owner.1.clone(), f))
                })
                .collect();
            for (owner_e, owner_kind, f) in listening {
                let Ok(node) = crate::env::new_node_handle(&self.lua, *eid) else { continue };
                // The listening script is what's running, not the element's —
                // so `synced`, `net.*` and error reporting name the manager.
                *self.net.current.borrow_mut() = Some((owner_e, owner_kind.clone()));
                let r = f.call::<()>((node, *hook));
                *self.net.current.borrow_mut() = None;
                if let Err(err) = r {
                    let who = if owner_kind.is_empty() { "ui.on" } else { &owner_kind };
                    failures.push((who.to_string(), format!("{who}: {hook} listener: {err}")));
                }
            }
        }
        for (kind, msg) in failures {
            self.record_error(&kind, msg);
        }
        self.flush_writes(world);
    }

    /// Rebuild the scene-graph mirror the Lua handles read/write, from the live ECS.
    /// Timed into [`Bucket::Mirror`]. Three of these a frame were 1.2 ms each on
    /// a 376-node scene and had no bucket at all until 0.84.2; `enabled()` gates
    /// the `Span` the way `record_script` does, so it costs nothing while the
    /// profiler is off.
    #[cfg(test)]
    pub(crate) fn sync_scene_for_test(&self, world: &World) {
        self.sync_scene(world);
    }

    fn sync_scene(&self, world: &World) {
        let span = self.profile.borrow().enabled().then(floptle_core::profile::Span::new);
        self.sync_scene_inner(world);
        self.retire_handles();
        self.refresh_scatter_frames();
        if let Some(span) = span {
            self.profile.borrow_mut().record(floptle_core::profile::Bucket::Mirror, span.ms());
        }
    }

    fn sync_scene_inner(&self, world: &World) {
        let mut s = self.scene.borrow_mut();
        // The mirror is refreshed three times a frame — before the frame, tick
        // and late passes — and between two of those, in the ordinary case,
        // what changed is where things are (physics moved bodies, a script
        // moved its node) plus a handful of component values: a camera's FOV
        // eased, a light flickered, a node was hidden. Names, parents, tags and
        // scripts are exactly as they were.
        //
        // The world's change log says which entities were touched and in what
        // type. Transforms are never logged (every one is copied below), so an
        // empty log is the transforms-only case. A touched entity only needs
        // its own fields re-read, and a spawn, despawn, rename, retag or
        // reparent patches the lists that name it, which costs that entity and
        // nothing else. What the log cannot express that way — a log that
        // overflowed, a whole column rewritten, an id handed to a new entity —
        // rebuilds the whole mirror, and says why.
        //
        // Rebuilding on every value write used to be the only path: a single
        // `cam.fovY = …` a frame cost O(scene) three times over, and the cost
        // grew with the level while the profiler blamed no script at all.
        let cursor = s.synced_cursor;
        s.synced_cursor = world.change_cursor();
        let cause = match world.changes_since(cursor) {
            None => Some(if s.order.is_empty() {
                "first sync".to_string()
            } else {
                world.why_changes_unknown(cursor)
            }),
            Some(changes) => Self::refresh_touched(&mut s, world, changes),
        };
        let refreshed = std::mem::take(&mut s.refreshed_now);
        let Some(cause) = cause else {
            // Where things are: the switched-on nodes' transforms, and the
            // switched-off ones the physics said it moved (a switched-off body
            // on a moving planet rides the planet, `note_moved_while_off`).
            // Any other switched-off node cannot move (its scripts do not run,
            // and a script that moves one writes the copy itself), so its copy
            // stays as it was. Every transform is copied again on a pass after
            // something was switched.
            let mut sw = self.switches.borrow_mut();
            sw.refresh(world);
            let mut copied = 0u32;
            let off_moved = std::mem::take(&mut *self.off_moved.borrow_mut());
            if self.mirror_switch_rev.get() != sw.revision() {
                self.mirror_switch_rev.set(sw.revision());
                for (e, tr) in world.query::<Transform>() {
                    s.transforms.insert(e.index(), *tr);
                    copied += 1;
                }
            } else {
                for &e in sw.on() {
                    if let Some(tr) = world.get::<Transform>(e) {
                        s.transforms.insert(e.index(), *tr);
                        copied += 1;
                    }
                }
                for e in off_moved {
                    if sw.is_off(e)
                        && let Some(tr) = world.get::<Transform>(e)
                    {
                        s.transforms.insert(e.index(), *tr);
                        copied += 1;
                    }
                }
            }
            drop(sw);
            self.profile.borrow_mut().set_mirror_copied(copied);
            s.dirty.clear();
            self.profile.borrow_mut().record_mirror(None, refreshed);
            return;
        };
        // A full rebuild copies every transform below.
        self.off_moved.borrow_mut().clear();
        #[cfg(test)]
        FULL_SYNCS.with(|c| c.set(c.get() + 1));
        self.profile.borrow_mut().record_mirror(Some(cause), 0);
        s.structure_rev += 1;
        s.order.clear();
        s.names.clear();
        s.by_name.clear();
        s.parent.clear();
        s.ents_before = Some(std::mem::take(&mut s.ents));
        let old_children = std::mem::take(&mut s.children);
        s.scripts.clear();
        s.transforms.clear();
        s.ents.clear();
        s.dirty.clear();
        s.models.clear();
        s.visible.clear();
        s.cast_shadow.clear();
        s.disabled.clear();
        s.children_off.clear();
        s.persistent.clear();
        s.layers.clear();
        s.tags.clear();
        s.components.clear();
        s.ui_texts.clear();
        s.ui_styles.clear();
        s.ui_textures.clear();
        s.component_strings.clear();
        s.material_sources.clear();
        s.component_colors.clear();
        s.shader_state.clear();
        s.repeat_index.clear();
        // not cleared: the grids are reused when a map has not changed.
        // Entities that are gone, or that stopped being a
        // tilemap, are dropped by the retain after the loop.
        let mut live_tilemaps: std::collections::HashSet<u32> =
            std::collections::HashSet::new();
        s.sprite_batches.clear();
        s.sprites.clear();
        s.sorting.clear();
        s.fine_paint.clear();
        s.by_kind.clear();
        s.by_tag.clear();
        s.bump_scope();
        for (e, tr) in world.query::<Transform>() {
            Self::mirror_entity(&mut s, world, e, tr, Some(&mut live_tilemaps));
        }
        s.settle_children(&old_children);
        // A node that was despawned, or whose Matter became something else, must
        // not leave a grid behind for a later node to be handed by id reuse.
        s.tilemaps.retain(|id, _| live_tilemaps.contains(id));
    }

    /// Bring the mirror up to date with `changes` one entity at a time.
    ///
    /// Returns why a full rebuild is needed instead, or `None` once every
    /// touched entity has been re-read. Nothing here is wasted when it bails
    /// half way: the rebuild clears every table it wrote to.
    fn refresh_touched(
        s: &mut crate::SceneMirror,
        world: &World,
        changes: &[floptle_core::Change],
    ) -> Option<String> {
        if changes.is_empty() {
            return None;
        }
        let transform = std::any::TypeId::of::<Transform>();
        // Spawns and despawns first. A spawn goes in whole, a despawn comes out
        // whole, and neither re-reads any other node: a game laying one decal a
        // frame used to rebuild the scripts' copy of all 1400 nodes for it.
        let mut born: Vec<Entity> = Vec::new();
        let mut gone = false;
        let mut lifetime: Vec<u32> = changes
            .iter()
            .filter(|c| c.kind == floptle_core::ChangeKind::Lifetime)
            .map(|c| c.index)
            .collect();
        lifetime.sort_unstable();
        lifetime.dedup();
        for &id in &lifetime {
            let now = world.entity_with::<Transform>(id);
            let was = s.ents.get(&id).copied();
            if was.is_some() && was != now {
                Self::forget_node(s, id);
                gone = true;
            }
            if let Some(e) = now
                && was != Some(e)
            {
                born.push(e);
            }
        }
        let mut touched: Vec<u32> = Vec::with_capacity(changes.len());
        for ch in changes {
            match ch.kind {
                floptle_core::ChangeKind::Lifetime => {}
                // A transform attached or detached decides whether the entity is
                // in the mirror at all.
                floptle_core::ChangeKind::Component(t) if t == transform => {
                    if lifetime.binary_search(&ch.index).is_ok() {
                        continue;
                    }
                    // Attached: the node joins the mirror the way a spawn does.
                    // Removed: it leaves the way a despawn does.
                    match (world.entity_with::<Transform>(ch.index), s.ents.contains_key(&ch.index)) {
                        (Some(e), false) if !born.contains(&e) => born.push(e),
                        (None, true) => {
                            Self::forget_node(s, ch.index);
                            gone = true;
                        }
                        _ => {}
                    }
                }
                floptle_core::ChangeKind::Component(_) => touched.push(ch.index),
            }
        }
        // Read whole just below, so their other changes need no second read.
        // Not every spawn is in here: a `createNode` drain mirrors the node
        // before its callback runs, and what the callback wrote comes in this
        // same batch for a node the mirror already holds.
        let mut fresh: Vec<u32> = born.iter().map(|e| e.index()).collect();
        fresh.sort_unstable();
        if !born.is_empty() || gone {
            // In the order the rows hold them, which is scene order.
            born.sort_unstable_by_key(|e| world.row_of::<Transform>(*e));
            let spawned = born.len() as u32;
            for e in born {
                let Some(tr) = world.get::<Transform>(e) else { continue };
                if gone {
                    Self::mirror_node_data(s, world, e, tr);
                } else {
                    Self::mirror_entity(s, world, e, tr, None);
                }
            }
            // A despawn moves the last row into its place, so the order and the
            // lists built in it are re-derived from what is already mirrored.
            // A spawn alone only appends, unless the rows say otherwise.
            if gone || !s.order.iter().copied().eq(world.query::<Transform>().map(|(e, _)| e.index())) {
                Self::rebuild_indices(s, world);
            }
            s.structure_rev += 1;
            s.refreshed_now += spawned;
        }
        touched.sort_unstable();
        touched.dedup();
        for id in touched {
            if fresh.binary_search(&id).is_ok() {
                continue;
            }
            // Not in the mirror (no Transform) and not joining it: nothing to do.
            let Some(&mirrored) = s.ents.get(&id) else { continue };
            let Some(e) = world.entity_at(id).filter(|&e| e == mirrored) else {
                return Some(format!("{} was replaced by a new node", Self::label(s, world, id)));
            };
            if Self::structure_moved(s, world, e).is_some() {
                Self::restructure(s, world, e);
                s.structure_rev += 1;
            }
            Self::forget_values(s, id);
            Self::mirror_values(s, world, e, None);
            s.refreshed_now += 1;
        }
        None
    }

    /// Take a despawned node out of every per-node table. The lists built in
    /// scene order are the caller's to re-derive ([`Self::rebuild_indices`]).
    fn forget_node(s: &mut crate::SceneMirror, id: u32) {
        s.retired.push(id);
        Self::forget_values(s, id);
        s.ents.remove(&id);
        s.transforms.remove(&id);
        s.names.remove(&id);
        s.tags.remove(&id);
        s.set_parent(id, None);
        s.set_disabled(id, false);
        s.set_children_off(id, false);
        s.scripts.remove(&id);
        s.tilemaps.remove(&id);
        s.dirty.remove(&id);
    }

    /// [`Self::mirror_entity`]'s per-node half: everything but the lists kept
    /// in scene order, which [`Self::rebuild_indices`] derives afterwards.
    fn mirror_node_data(s: &mut crate::SceneMirror, world: &World, e: Entity, tr: &Transform) {
        let id = e.index();
        s.ents.insert(id, e);
        s.transforms.insert(id, *tr);
        Self::mirror_values(s, world, e, None);
        if let Some(t) = world.get::<floptle_core::Tags>(e) {
            s.tags.insert(id, t.0.clone());
        }
        if let Some(n) = world.get::<floptle_core::Name>(e) {
            s.names.insert(id, n.0.clone());
        }
        if let Some(p) = world.get::<floptle_core::Parent>(e) {
            s.set_parent(id, Some(p.0.index()));
        }
        if let Some(sc) = world.get::<Scripts>(e) {
            s.scripts.insert(id, sc.0.iter().map(|i| i.kind.clone()).collect());
        }
    }

    /// Re-derive the tables kept in scene order — `order`, `by_name` (first
    /// wins), `by_kind`, `by_tag`, `children` — from the rows and the per-node
    /// data already mirrored. The same lists a full rebuild makes, without
    /// re-reading a single component.
    fn rebuild_indices(s: &mut crate::SceneMirror, world: &World) {
        s.order.clear();
        s.by_name.clear();
        s.by_kind.clear();
        s.by_tag.clear();
        s.bump_scope();
        let old_children = std::mem::take(&mut s.children);
        for (e, _) in world.query::<Transform>() {
            let id = e.index();
            s.order.push(id);
            if let Some(n) = s.names.get(&id)
                && !s.by_name.contains_key(n)
            {
                s.by_name.insert(n.clone(), id);
            }
            if let Some(tags) = s.tags.get(&id) {
                for t in tags {
                    match s.by_tag.get_mut(t) {
                        Some(v) => v.push(id),
                        None => {
                            s.by_tag.insert(t.clone(), vec![id]);
                        }
                    }
                }
            }
            if let Some(kinds) = s.scripts.get(&id) {
                for k in kinds {
                    match s.by_kind.get_mut(k) {
                        Some(v) => v.push(id),
                        None => {
                            s.by_kind.insert(k.clone(), vec![id]);
                        }
                    }
                }
            }
            if let Some(&p) = s.parent.get(&id) {
                s.children.entry(p).or_default().push(id);
            }
        }
        s.settle_children(&old_children);
    }

    /// `'Enemy 3' (node 812)`, or `node 812` for a node with no name.
    fn label(s: &crate::SceneMirror, world: &World, id: u32) -> String {
        let name = world
            .entity_at(id)
            .and_then(|e| world.get::<floptle_core::Name>(e))
            .map(|n| n.0.as_str())
            .or_else(|| s.names.get(&id).map(String::as_str));
        match name {
            Some(n) => format!("'{n}' (node {id})"),
            None => format!("node {id}"),
        }
    }

    /// Which of the fields the mirror indexes by — the ones behind `find`,
    /// `children`, `findScript` and `findTagged` — no longer matches the world,
    /// if any. Allocation-free: this runs for every touched entity.
    fn structure_moved(s: &crate::SceneMirror, world: &World, e: Entity) -> Option<&'static str> {
        let id = e.index();
        if s.names.get(&id).map(String::as_str) != world.get::<floptle_core::Name>(e).map(|n| n.0.as_str()) {
            return Some("the name");
        }
        if s.tags.get(&id).map(Vec::as_slice) != world.get::<floptle_core::Tags>(e).map(|t| t.0.as_slice()) {
            return Some("the tags");
        }
        if s.parent.get(&id).copied() != world.get::<floptle_core::Parent>(e).map(|p| p.0.index()) {
            return Some("the parent");
        }
        let kinds_match = match (s.scripts.get(&id), world.get::<Scripts>(e)) {
            (None, None) => true,
            (Some(have), Some(now)) => {
                have.len() == now.0.len() && have.iter().zip(&now.0).all(|(a, b)| *a == b.kind)
            }
            _ => false,
        };
        if !kinds_match {
            return Some("the attached scripts");
        }
        None
    }

    /// Bring a mirrored node's name, tags, parent and script kinds up to date,
    /// and patch the scene-order lists that name it (`by_name`, `by_tag`,
    /// `children`, `by_kind`) in place. Proportional to the node and the
    /// lists it is in, never to the scene: a game retagging one plant as it
    /// streams in used to rebuild the scripts' copy of every node for it.
    fn restructure(s: &mut crate::SceneMirror, world: &World, e: Entity) {
        let id = e.index();
        // A node's place in scene order is its Transform row, which is the
        // order every one of these lists is kept in.
        let rank = |ents: &HashMap<u32, Entity>, x: u32| {
            ents.get(&x).and_then(|&e| world.row_of::<Transform>(e)).unwrap_or(usize::MAX)
        };
        let insert = |list: &mut Vec<u32>, ents: &HashMap<u32, Entity>| {
            let r = rank(ents, id);
            let at = list.partition_point(|&x| rank(ents, x) < r);
            list.insert(at, id);
        };
        let remove = |map: &mut HashMap<String, Vec<u32>>, key: &str| {
            if let Some(v) = map.get_mut(key) {
                v.retain(|&x| x != id);
                if v.is_empty() {
                    map.remove(key);
                }
            }
        };

        let name = world.get::<floptle_core::Name>(e).map(|n| n.0.clone());
        if s.names.get(&id) != name.as_ref() {
            if let Some(old) = s.names.remove(&id)
                && s.by_name.get(&old) == Some(&id)
            {
                // First in scene order wins, so the next holder of the name
                // takes it over.
                s.by_name.remove(&old);
                if let Some(&next) = s.order.iter().find(|&&x| s.names.get(&x) == Some(&old)) {
                    s.by_name.insert(old, next);
                }
            }
            if let Some(new) = name {
                let r = rank(&s.ents, id);
                match s.by_name.get(&new) {
                    Some(&held) if rank(&s.ents, held) < r => {}
                    _ => {
                        s.by_name.insert(new.clone(), id);
                    }
                }
                s.names.insert(id, new);
            }
        }

        let tags = world.get::<floptle_core::Tags>(e).map(|t| t.0.clone());
        if s.tags.get(&id) != tags.as_ref() {
            for t in s.tags.remove(&id).unwrap_or_default() {
                remove(&mut s.by_tag, &t);
            }
            if let Some(tags) = tags {
                for t in &tags {
                    insert(s.by_tag.entry(t.clone()).or_default(), &s.ents);
                }
                s.tags.insert(id, tags);
            }
        }

        let parent = world.get::<floptle_core::Parent>(e).map(|p| p.0.index());
        if s.parent.get(&id).copied() != parent {
            if let Some(old) = s.set_parent(id, None)
                && let Some(v) = s.children.get_mut(&old)
            {
                v.retain(|&x| x != id);
                if v.is_empty() {
                    s.children.remove(&old);
                }
                s.bump_children(old);
            }
            if let Some(p) = parent {
                s.set_parent(id, Some(p));
                insert(s.children.entry(p).or_default(), &s.ents);
                s.bump_children(p);
            }
        }

        let kinds: Option<Vec<String>> = world.get::<Scripts>(e).map(|sc| sc.0.iter().map(|i| i.kind.clone()).collect());
        if s.scripts.get(&id) != kinds.as_ref() {
            for k in s.scripts.remove(&id).unwrap_or_default() {
                remove(&mut s.by_kind, &k);
                s.bump_kind(&k);
            }
            if let Some(kinds) = kinds {
                for k in &kinds {
                    insert(s.by_kind.entry(k.clone()).or_default(), &s.ents);
                    s.bump_kind(k);
                }
                s.scripts.insert(id, kinds);
            }
        }
    }

    /// Drop every value field [`Self::mirror_values`] writes for `id`, so it can
    /// be written again. The tilemap grid stays: `mirror_values` reuses it.
    fn forget_values(s: &mut crate::SceneMirror, id: u32) {
        s.models.remove(&id);
        s.sprites.remove(&id);
        s.sprite_batches.remove(&id);
        s.sorting.remove(&id);
        s.ui_texts.remove(&id);
        s.ui_styles.remove(&id);
        s.ui_textures.remove(&id);
        s.components.remove(&id);
        s.repeat_index.remove(&id);
        s.component_colors.remove(&id);
        s.component_strings.remove(&id);
        s.material_sources.remove(&id);
        s.shader_state.remove(&id);
        s.visible.remove(&id);
        s.cast_shadow.remove(&id);
        // `disabled` is not dropped here: `mirror_values` sets it either way,
        // and moves `script.generation` only if it changed.
        s.persistent.remove(&id);
        s.layers.remove(&id);
    }

    /// Put one entity into the mirror.
    ///
    /// Split out of [`Self::sync_scene`] so that a freshly spawned node can be
    /// added to the mirror without rebuilding it. Every collection it writes to
    /// is an insert or a push, never a replace, so mirroring an entity that is
    /// already in there would duplicate it — the incremental caller is for new
    /// entities and nothing else.
    ///
    /// `live` is `Some` only on a full rebuild, where it collects which tilemaps
    /// still exist so the stale ones can be dropped afterwards. There is nothing
    /// to drop when the pass only adds.
    fn mirror_entity(
        s: &mut crate::SceneMirror,
        world: &World,
        e: floptle_core::Entity,
        tr: &Transform,
        live: Option<&mut std::collections::HashSet<u32>>,
    ) {
            let id = e.index();
            s.order.push(id);
            if s.ents.insert(id, e).is_some_and(|was| was != e) {
                s.retired.push(id);
            }
            s.transforms.insert(id, *tr);
            let rebuilding = live.is_some();
            Self::mirror_values(s, world, e, live);
            if let Some(t) = world.get::<floptle_core::Tags>(e) {
                for tag in &t.0 {
                    s.by_tag.entry(tag.clone()).or_default().push(id);
                }
                s.tags.insert(id, t.0.clone());
            }
            if let Some(n) = world.get::<floptle_core::Name>(e) {
                s.names.insert(id, n.0.clone());
                s.by_name.entry(n.0.clone()).or_insert(id);
            }
            if let Some(p) = world.get::<floptle_core::Parent>(e) {
                let pid = p.0.index();
                s.set_parent(id, Some(pid));
                s.children.entry(pid).or_default().push(id);
                // A whole rebuild stamps by comparing lists once at the end.
                if !rebuilding {
                    s.bump_children(pid);
                }
            }
            if let Some(sc) = world.get::<Scripts>(e) {
                for inst in &sc.0 {
                    s.by_kind.entry(inst.kind.clone()).or_default().push(id);
                    s.bump_kind(&inst.kind);
                }
                s.scripts.insert(id, sc.0.iter().map(|i| i.kind.clone()).collect());
            }
    }

    /// The value half of [`Self::mirror_entity`]: everything a script reads
    /// off a node that no index is built from. Safe to redo for one entity
    /// after [`Self::forget_values`].
    fn mirror_values(
        s: &mut crate::SceneMirror,
        world: &World,
        e: floptle_core::Entity,
        mut live: Option<&mut std::collections::HashSet<u32>>,
    ) {
            let id = e.index();
            match world.get::<Matter>(e) {
                Some(Matter::Mesh { asset_path }) => {
                    s.models.insert(id, asset_path.clone());
                }
                Some(Matter::Tilemap { cols, rows, tile, data, tileset }) => {
                    if let Some(live) = &mut live {
                        live.insert(id);
                    }
                    // Not `data.clone()`d here twice a frame: that is a heap
                    // allocation and a memcpy of the whole map whether or not
                    // any script ever looks at it. A 200×200 map is 160 KB a frame of pure
                    // churn, and a level made of several is worse.
                    //
                    // Reuse the buffer when the map has not changed, which is
                    // nearly always: a comparison reads the same bytes a copy
                    // would but allocates nothing, frees nothing, and stops at
                    // the first square that differs.
                    //
                    // Deliberately not "clone only for maps a script asked
                    // about": the mirror is built before the scripts run, so the
                    // first `node:tilemap()` of a session would read a grid that
                    // was not there yet. A quiet wrong answer costs more than
                    // this comparison does.
                    match s.tilemaps.get_mut(&id) {
                        Some(m) if m.data == *data => {
                            m.cols = *cols;
                            m.rows = *rows;
                            m.tile = *tile;
                            if m.tileset != *tileset {
                                m.tileset.clone_from(tileset);
                            }
                        }
                        Some(m) => {
                            m.cols = *cols;
                            m.rows = *rows;
                            m.tile = *tile;
                            // `clone_from` reuses the existing allocation when
                            // it is big enough — a repaint of the same-sized map
                            // is then a memcpy with no allocator traffic at all.
                            m.data.clone_from(data);
                            if m.tileset != *tileset {
                                m.tileset.clone_from(tileset);
                            }
                        }
                        None => {
                            s.tilemaps.insert(
                                id,
                                crate::TilemapMirror {
                                    cols: *cols,
                                    rows: *rows,
                                    tile: *tile,
                                    data: data.clone(),
                                    tileset: tileset.clone(),
                                },
                            );
                        }
                    }
                }
                Some(Matter::Sprite { ppu, size, cell, flip_x, flip_y, pivot }) => {
                    s.sprites.insert(
                        id,
                        crate::SpriteMirror {
                            ppu: *ppu,
                            size: *size,
                            cell: *cell,
                            flip_x: *flip_x,
                            flip_y: *flip_y,
                            pivot: *pivot,
                        },
                    );
                }
                Some(Matter::SpriteBatch { .. }) => {
                    s.sprite_batches.insert(id);
                }
                _ => {}
            }
            if let Some(so) = world.get::<floptle_core::Sorting>(e) {
                let mode = match so.mode {
                    floptle_core::SortMode::Y => "y",
                    floptle_core::SortMode::Order => "order",
                };
                s.sorting.insert(id, (so.layer.clone(), so.order, mode));
            }
            if let Some(f) = world.get::<floptle_core::TerrainFinePaint>(e).filter(|f| f.0 != 0) {
                s.fine_paint.insert(id, f.0);
            }
            if let Some(spec) = world.get::<floptle_ui::ElementSpec>(e) {
                if let Some(t) = spec.text.as_ref() {
                    s.ui_texts.insert(id, t.text.clone());
                }
                if !spec.style.is_empty() {
                    s.ui_styles.insert(id, spec.style.clone());
                }
                if let Some(img) = spec.image.as_ref()
                    && !img.texture.is_empty()
                {
                    s.ui_textures.insert(id, img.texture.clone());
                }
            }
            // Mirror the numeric fields scripts can reach via node:getcomponent(...).
            let comps = mirror_components(world, e);
            if !comps.is_empty() {
                s.components.insert(id, comps);
            }
            if let Some(i) = world.get::<floptle_core::RepeatIndex>(e) {
                s.repeat_index.insert(id, i.0);
            }
            let cols = crate::mirror_component_colors(world, e);
            if !cols.is_empty() {
                s.component_colors.insert(id, cols);
            }
            // The string half — what a material is wearing, what an element
            // says. Mirrored for the same reason the numbers are: a field a
            // script can write and cannot read is half a field.
            let strs = crate::mirror_component_strings(world, e);
            if !strs.is_empty() {
                s.component_strings.insert(id, strs);
            }
            let sources = crate::api::mirror_material_sources(world, e);
            if !sources.is_empty() {
                s.material_sources.insert(id, sources);
            }
            let knobs = crate::mirror_shader_state(world, e);
            if !knobs.is_empty() {
                s.shader_state.insert(id, knobs);
            }
            if let Some(v) = world.get::<Visible>(e) {
                s.visible.insert(id, v.0);
            }
            if let Some(c) = world.get::<floptle_core::CastShadow>(e) {
                s.cast_shadow.insert(id, c.0);
            }
            s.set_disabled(id, world.get::<floptle_core::Disabled>(e).is_some());
            s.set_children_off(id, world.get::<floptle_core::ChildrenOff>(e).is_some());
            if world.get::<floptle_core::Persistent>(e).is_some() {
                s.persistent.insert(id);
            }
            if let Some(l) = world.get::<floptle_core::Layer>(e) {
                s.layers.insert(id, l.0.clone());
            }
    }

    /// Add newly created entities to the mirror, leaving the rest of it alone.
    ///
    /// **This is what a `spawn(...)` callback needs and a full re-sync was doing
    /// instead.** The callback has to be able to hold a handle on a node that did
    /// not exist at the last sync, which is an argument for inserting one entity,
    /// not for rebuilding a table of twenty collections from every entity in the
    /// scene. Doing the latter once per spawned node makes building a level
    /// quadratic in how much level is already loaded — invisible when a script
    /// spawns a bullet at a time, and the whole frame budget when it streams a
    /// building.
    pub fn sync_new_entities(&self, world: &World, ents: &[floptle_core::Entity]) {
        {
            let mut s = self.scene.borrow_mut();
            for &e in ents {
                let Some(tr) = world.get::<Transform>(e) else { continue };
                Self::mirror_entity(&mut s, world, e, tr, None);
            }
        }
        self.retire_handles();
    }

    /// Retire the handles of every node that has gone, or whose slot another
    /// node now holds, since the last sync.
    fn retire_handles(&self) {
        let ids = {
            let mut s = self.scene.borrow_mut();
            if let Some(before) = s.ents_before.take() {
                for (id, e) in before {
                    if s.ents.get(&id) != Some(&e) {
                        s.retired.push(id);
                    }
                }
            }
            std::mem::take(&mut s.retired)
        };
        if !ids.is_empty() {
            crate::env::retire_node_handles(&self.lua, &ids);
        }
    }

    /// Write transforms that a node handle modified on other nodes back to the ECS.
    ///
    /// Each write is flushed once: what is flushed leaves the dirty set, and a
    /// node written again is marked again. A burst of spawn callbacks flushes
    /// after every callback, and keeping the set until the next sync wrote
    /// every node moved so far again on each one — quadratic in the burst,
    /// and a change logged per write, which tipped the next sync into
    /// rebuilding the whole mirror.
    fn flush_scene(&self, world: &mut World) {
        let mut s = self.scene.borrow_mut();
        let dirty = std::mem::take(&mut s.dirty);
        for &id in &dirty {
            if let (Some(&ent), Some(tr)) = (s.ents.get(&id), s.transforms.get(&id))
                && let Some(slot) = world.get_mut::<Transform>(ent) {
                    *slot = *tr;
                }
        }
        #[cfg(test)]
        FLUSHED_TRANSFORMS.with(|c| c.set(c.get() + dirty.len()));
    }

    /// The tunables a script declares via its top-level `defaults` table, used to
    /// seed a freshly attached instance's params: `(numeric params, reference
    /// params with their kinds)`. A default of `noderef()` / `scriptref(kind)` /
    /// `componentref(name)` marks a reference param (the Inspector shows a
    /// filtered node picker for it). Empty if none declared or unloadable.
    pub fn script_defaults(&self, path: &Path) -> crate::ScriptDefaults {
        let Ok(src) = floptle_vfs::read_to_string(path) else { return Default::default() };
        let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let Ok(env) = build_env(&self.lua, &src, &name) else { return Default::default() };
        let Ok(defaults) = env.get::<Table>("defaults") else { return Default::default() };
        let mut nums = Vec::new();
        let mut refs = Vec::new();
        let mut strs = Vec::new();
        for (k, v) in defaults.pairs::<String, mlua::Value>().flatten() {
            match v {
                mlua::Value::Number(n) => nums.push((k, n)),
                mlua::Value::Integer(n) => nums.push((k, n as f64)),
                // A `flag = false` default is a boolean tunable: stored as 0/1
                // (the param vec is floats), drawn as a checkbox, and handed
                // back to Lua as a real boolean by `params_table` — so the
                // script sees the type it declared.
                mlua::Value::Boolean(b) => nums.push((k, f64::from(u8::from(b)))),
                mlua::Value::String(s) => {
                    let s = s.to_string_lossy();
                    match crate::env::parse_ref_sentinel(&s) {
                        Some(kind) => refs.push((k, kind)),
                        // A plain string default = a string param (a portal's
                        // destination scene, an item id) — Inspector-editable.
                        None => strs.push((k, s.to_string())),
                    }
                }
                _ => {}
            }
        }
        nums.sort_by(|a, b| a.0.cmp(&b.0));
        refs.sort_by(|a, b| a.0.cmp(&b.0));
        strs.sort_by(|a, b| a.0.cmp(&b.0));
        (nums, refs, strs)
    }

    /// Make sure the `(entity, script)` environment is built (hot-reloading on change),
    /// published to the shared env map, and carries its persistent `node` handle — so
    /// cross-references (`findScript`, `node:getscript`, …) resolve no matter the run
    /// order. Returns false if the script is missing or broken this frame. Done for every
    /// script before any `update`, so a manager is reachable even by a script that ticks
    /// first.
    /// A script on a switched-off node, or with its own tickbox off, keeps the
    /// environment it already has: it does not run, but its state survives until
    /// it is switched back on. Dropping it lost every call another script had
    /// made into it (`handle.follow(x)` on the frame before a rig was switched
    /// off), because switching back on built a fresh environment.
    fn keep_switched_off_instances(&mut self, world: &World) {
        self.refresh_work(world);
        let (on, off) = {
            let c = self.work_cache.borrow();
            (c.on.clone(), c.off.clone())
        };
        // The switched-off nodes' instances, and the switched-off instances
        // on switched-on nodes.
        for (e, off) in off.into_iter().map(|e| (e, true)).chain(on.into_iter().map(|e| (e, false))) {
            let Some(scripts) = world.get::<Scripts>(e) else { continue };
            for s in &scripts.0 {
                if !(off || !s.enabled) {
                    continue;
                }
                if let Some(kid) = self.kind_id(&s.kind)
                    && let Some(inst) = self.instances.get_mut(&(e.index(), kid))
                    && inst.entity == e
                {
                    inst.seen = true;
                }
            }
        }
    }

    /// Instances whose `node` or `params` another script set through a
    /// script handle since the last frame are reset every frame from now on
    /// — see `Shared::rebound`.
    fn mark_rebound(&mut self) {
        let rebound = std::mem::take(&mut *self.rebound.borrow_mut());
        for (eid, kind) in rebound {
            if let Some(kid) = self.kind_id(&kind)
                && let Some(inst) = self.instances.get_mut(&(eid, kid))
            {
                inst.rebinds_globals = true;
            }
        }
    }

    /// Kind `kid`'s source generation this frame (`None`: no such file).
    ///
    /// Where a kind's file is, and whether it changed, is asked once per
    /// kind per frame: it is three filesystem calls, and asking it for
    /// every instance made a crowd of one script cost a syscall storm.
    fn kind_generation(&mut self, kid: KindId, name: &str, scripts_dir: &Path) -> Option<u64> {
        if let Some(g) = self.kinds_this_frame.get(&kid) {
            return *g;
        }
        // The project's own file, when it is there, is where every other
        // place a script can live would be looked past to: one question to
        // the disk answers both where the file is and whether it changed.
        let direct = match self.kind_direct.get(&kid) {
            Some((dir, p)) if dir.as_os_str() == scripts_dir.as_os_str() => Some(p.clone()),
            _ => floptle_vfs::contain(scripts_dir, &format!("{name}.lua")).map(|p| {
                let p: std::rc::Rc<Path> = p.into();
                self.kind_direct.insert(kid, (scripts_dir.to_path_buf(), p.clone()));
                p
            }),
        };
        let g = match direct.and_then(|p| floptle_vfs::presence(&p).map(|m| (p, m))) {
            Some((path, mtime)) => Some(self.note_source(name, &path, mtime)),
            None => {
                let path = resolve_script_path(scripts_dir, &self.extra_script_dirs, name);
                self.ensure_source(name, &path)
            }
        };
        self.kinds_this_frame.insert(kid, g);
        g
    }

    /// Whether the seed has nothing to do for this enabled instance this
    /// frame — built from the current source for this very node, published,
    /// its `params` given, and nothing in its source that could have undone
    /// either — marking it seen if so. What [`Self::ensure_instance`] and
    /// [`Self::seed_params`] would do for it puts back what is already there,
    /// and doing that for every instance every frame was most of
    /// `scriptsSeed`: two `String` keys, two registry fetches, a fresh `node`
    /// handle and a fresh registry slot each, per instance per frame.
    ///
    /// A sleeper not yet given its `params` is current too: the seed leaves
    /// that to the tick that wakes it. And an instance whose `node` or
    /// `params` might have been replaced — by its own source, through its
    /// handle, or by a script that reaches environments by function — is
    /// current while `node` is still the handle the seed put there and
    /// `params` is still set: the two things the seed would put back.
    fn seed_is_current(&mut self, e: Entity, name: &str, scripts_dir: &Path) -> bool {
        let kid = self.intern_kind(name);
        let Some(generation) = self.kind_generation(kid, name, scripts_dir) else { return false };
        let Some(inst) = self.instances.get(&(e.index(), kid)) else { return false };
        if inst.generation != generation || inst.entity != e {
            return false;
        }
        if !inst.seeded && !self.sleepers.borrow().is_asleep(e.index(), name) {
            return false;
        }
        if (inst.rebinds_globals || self.any_fenv) && !self.globals_in_place(inst) {
            return false;
        }
        if let Some(inst) = self.instances.get_mut(&(e.index(), kid)) {
            inst.seen = true;
        }
        true
    }

    /// Whether `inst`'s environment still holds, raw, the `node` handle the
    /// seed last put there and a `params` (unless it is a sleeper the seed
    /// has not given one yet) — everything the seed would otherwise put back.
    fn globals_in_place(&self, inst: &Instance) -> bool {
        let Some((_, addr)) = inst.own_handle.as_ref() else { return false };
        let Ok(env) = self.lua.registry_value::<Table>(&inst.env) else { return false };
        let node_held = match env.raw_get::<Value>("node") {
            Ok(v @ Value::Table(_)) => v.to_pointer() as usize == *addr,
            _ => false,
        };
        node_held && (!inst.seeded || env.raw_get::<Value>("params").is_ok_and(|v| !v.is_nil()))
    }

    fn ensure_instance(&mut self, e: Entity, name: &str, scripts_dir: &Path) -> bool {
        let kid = self.intern_kind(name);
        let Some(generation) = self.kind_generation(kid, name, scripts_dir) else {
            let path = resolve_script_path(scripts_dir, &self.extra_script_dirs, name);
            self.record_error(name, format!("{name}: script not found ({})", path.display()));
            return false;
        };
        let id = (e.index(), kid);
        let needs_build = self.instances.get(&id).is_none_or(|i| i.generation != generation || i.entity != e);
        if needs_build {
            let key = (e.index(), name.to_string());
            let path = resolve_script_path(scripts_dir, &self.extra_script_dirs, name);
            // Don't recompile a known-broken generation every frame; re-emit it
            // to the Scripting tab, which is a live list of what is wrong right
            // now. not to the Console — `fail` already said it once, and this
            // path runs every frame for as long as the file stays broken.
            if let Some(err) = self.sources.get(name).and_then(|s| s.error.clone()) {
                self.errors.push(err);
                return false;
            }
            // The kind's chunk, compiled once per generation (see `chunks`);
            // the first instance of a generation reads, scans and compiles.
            let cached = self.chunks.get(name).filter(|c| c.generation == generation).cloned();
            let (chunk, src) = match cached {
                Some(c) => (Some(c), None),
                None => {
                    let src = match floptle_vfs::read_to_string(&path) {
                        Ok(s) => s,
                        Err(err) => {
                            self.fail_load(name, format!("{name}.lua could not be read: {err}"), generation);
                            return false;
                        }
                    };
                    // A source that does not compile keeps the old path, which
                    // raises the error in the words it always has.
                    let chunk = mlua::Compiler::new()
                        .compile(preprocess(&src))
                        .ok()
                        .and_then(|bc| crate::env::load_compiled(&self.lua, &bc, name).ok())
                        .map(|main| CompiledChunk {
                            generation,
                            main,
                            writes_params: source_writes_params(&src),
                            rebinds_globals: source_may_assign_global(&src, "node")
                                || source_may_assign_global(&src, "params"),
                            fenv: src.contains("getfenv") || src.contains("setfenv"),
                        });
                    match &chunk {
                        Some(c) => {
                            self.chunks.insert(name.to_string(), c.clone());
                        }
                        None => {
                            self.chunks.remove(name);
                        }
                    }
                    (chunk, Some(src))
                }
            };
            // Mark the current instance while top-level code runs, so a
            // `net.on(...)` at file scope knows its owner — and remember where
            // the handler list ended, so the prune below can tell the chunk's
            // own registrations from the previous generation's.
            *self.net.current.borrow_mut() = Some((e.index(), name.to_string()));
            let registered_from = self.net.handlers.borrow().len();
            let scatter_upto = self.scatter_next_id.get();
            let built = match (&chunk, &src) {
                (Some(c), _) => build_env_compiled(&self.lua, &c.main),
                (None, Some(src)) => build_env(&self.lua, src, name),
                (None, None) => unreachable!("a chunk not cached was read"),
            };
            *self.net.current.borrow_mut() = None;
            match built {
                Ok(env) => {
                    // It loaded, so it is no longer broken — and a script that
                    // was fixed must stop being reported as broken by the
                    // handles reading it.
                    if self.broken.borrow_mut().remove(name) {
                        self.broken_read_warned.borrow_mut().retain(|(k, _)| k != name);
                    }
                    self.stopped.remove(name);
                    // Once a generation: they say so once each anyway.
                    if let Some(src) = &src {
                        self.warn_upvalue_pressure(name, generation, src);
                        self.warn_sleep_numbers(name, generation, src);
                    }
                    if let Some(old) = self.instances.remove(&id) {
                        let _ = self.lua.remove_registry_value(old.env);
                    }
                    // A rebuild (hot reload) drops the old generation's net
                    // handlers + synced store + UI listeners — the fresh run
                    // re-registers whatever it still asks for. Everything the
                    // run just registered stays: the chunk has already executed
                    // at this point, so pruning it wholesale would delete a
                    // file-scope `net.on` the instant it was written.
                    self.drop_net_instance_before(&key, registered_from);
                    self.drop_ui_listeners_of(&key);
                    self.drop_scatter_of(&key, scatter_upto);
                    self.setup_synced(&env, &key);
                    let hooks = Hooks::of(&env);
                    let (writes_params, rebinds_globals, fenv) = match (&chunk, &src) {
                        (Some(c), _) => (c.writes_params, c.rebinds_globals, c.fenv),
                        (None, Some(src)) => (
                            source_writes_params(src),
                            source_may_assign_global(src, "node") || source_may_assign_global(src, "params"),
                            src.contains("getfenv") || src.contains("setfenv"),
                        ),
                        (None, None) => (true, true, true),
                    };
                    if fenv {
                        self.any_fenv = true;
                    }
                    // A fresh instance has told nobody anything yet, even
                    // under an entity index a destroyed node used to hold.
                    self.destroy_told.remove(&key);
                    match self.lua.create_registry_value(env) {
                        Ok(reg) => {
                            self.instances.insert(
                                id,
                                Instance {
                                    env: reg,
                                    entity: e,
                                    generation,
                                    started: false,
                                    seen: true,
                                    node: None,
                                    hooks,
                                    writes_params,
                                    seed_fp: 0,
                                    params_dirty: false,
                                    seeded: false,
                                    rebinds_globals,
                                    own_handle: None,
                                },
                            );
                        }
                        Err(err) => {
                            self.fail_load(name, format!("{name}.lua did not load: {err}"), generation);
                            return false;
                        }
                    }
                }
                // LuaJIT's own words are terse and name the wrong line — the
                // upvalue ceiling in particular. Say what happened in the
                // engine's voice, naming the script and the limit.
                Err(err) => {
                    self.fail_load(name, crate::load_error::explain(name, &err.to_string()), generation);
                    return false;
                }
            }
        }
        let Some(inst) = self.instances.get_mut(&id) else { return false };
        inst.seen = true;
        // Published, with its `node` handle, when it was built: both are
        // still there unless something may have replaced its `node`: the
        // script itself, or one that reaches environments by function.
        if !needs_build && !inst.rebinds_globals && !self.any_fenv {
            return true;
        }
        let Ok(env) = self.lua.registry_value::<Table>(&inst.env) else { return false };
        // A persistent `node` handle for this script's own entity, so methods called from
        // other scripts (which don't get the per-call `node` argument) can still reach it.
        if let Ok(h) = new_node_handle(&self.lua, e.index()) {
            let addr = Value::Table(h.clone()).to_pointer() as usize;
            let key = self.lua.create_registry_value(&h).ok();
            let _ = env.set("node", h);
            if let Some(inst) = self.instances.get_mut(&id) {
                inst.own_handle = key.map(|k| (k, addr));
            }
        }
        // Publish the live environment for other scripts' handles.
        // Published as a registry key: a live `Table` per instance is what the
        // auxiliary ref stack runs out of.
        let Ok(key) = self.lua.create_registry_value(&env) else { return false };
        self.envs.borrow_mut().insert((e.index(), name.to_string()), key);
        true
    }

    /// A script instance's reference params, resolved against the scene by name.
    ///
    /// Its own function because two callers need the same answer and used to
    /// have one and a half: the editor-action path resolved them, and the
    /// pass-1 seed passed an empty list — so a library script's wired node
    /// reference read nil, and for a hookless script (which never ticks) it
    /// stayed nil for the whole session.
    fn resolve_refs(
        &self,
        env: &Table,
        refs: &[(String, String)],
    ) -> Vec<(String, crate::env::ResolvedRef)> {
        use crate::env::{parse_ref_sentinel, ResolvedRef};
        let s = self.scene.borrow();
        let defaults = env.get::<Table>("defaults").ok();
        refs.iter()
            .map(|(k, target)| {
                let id =
                    (!target.is_empty()).then(|| s.by_name.get(target).copied()).flatten();
                let rk = defaults
                    .as_ref()
                    .and_then(|d| d.get::<String>(k.as_str()).ok())
                    .and_then(|v| parse_ref_sentinel(&v));
                let r = match (rk, id) {
                    (Some(crate::RefKind::Node), Some(id)) => ResolvedRef::Node(id),
                    _ => ResolvedRef::None,
                };
                (k.clone(), r)
            })
            .collect()
    }

    /// Give a freshly built environment its `params` before any script runs.
    ///
    /// `tick` seeds `params` too, but only for the instance it is ticking, so
    /// until then an instance's `params` would be nil. A script whose `update`
    /// runs early and calls a library script through `findScript` would have
    /// the callee raise on `params.foo`, depending on the two nodes' order in
    /// the scene file. A hookless library script never ticks at all, so this is
    /// the only seed it gets.
    ///
    /// Only when unset: once an instance has ticked, `tick`'s table is the live
    /// one, carrying the resolved reference params (which need the world) and
    /// the two-way param writes, which re-seeding would discard.
    ///
    /// Once it is set the instance is marked [`Instance::seeded`], and the
    /// frame's seed passes it by from then on ([`Self::seed_is_current`]).
    fn seed_params(
        &mut self,
        e: Entity,
        name: &str,
        params: &[(String, f64)],
        refs: &[(String, String)],
        strs: &[(String, String)],
    ) {
        let Some(id) = self.kind_id(name).map(|k| (e.index(), k)) else { return };
        let Some(inst) = self.instances.get(&id) else { return };
        let Ok(env) = self.lua.registry_value::<Table>(&inst.env) else { return };
        // `raw_get`, so an env whose metatable reaches the globals cannot answer
        // this with somebody else's `params`.
        let mut set = env.raw_get::<Value>("params").is_ok_and(|v| !v.is_nil());
        if !set {
            // Reference params too, resolved the same way every other caller
            // resolves them. Seeding without them looked harmless — the tick
            // would fill them in — but a hookless library script never ticks,
            // so its wired-up node reference would have been nil for the
            // entire session.
            let resolved = self.resolve_refs(&env, refs);
            if let Ok(t) = crate::env::params_table(&self.lua, &env, params, &resolved, strs) {
                set = env.set("params", t).is_ok();
            }
        }
        if set && let Some(inst) = self.instances.get_mut(&id) {
            inst.seeded = true;
        }
    }

    /// Run one already-ensured `(entity, script)` instance's lifecycle for
    /// `pass` — per-frame (`start`/`update`), per-gameplay-tick
    /// (`fixedUpdate`), or post-physics (`lateUpdate`).
    /// Report a script exporting a name a `findScript` handle answers itself —
    /// once per `(script, key)` per session.
    ///
    /// **Why at load.** The handle is a proxy, so the export is reachable from
    /// inside the script and from nowhere else: every cross-script caller gets
    /// the handle's own value instead. What arrives is the wrong type, not a nil
    /// — so nothing raises when the handle resolves, nothing raises when the
    /// field is read, and the eventual `attempt to call field 'x' (a string
    /// value)` points at the caller rather than at the script that took the
    /// name. One real case broke four screens in a shipped game, each only at
    /// the moment it had something to show.
    ///
    /// The collision is decidable here, where both the script and the reserved
    /// list are in hand, and undecidable by anyone reading a call site.
    fn warn_shadowed_handle_keys(&mut self, kind: &str, env: &Table) {
        for (key, purpose) in crate::api::HANDLE_KEYS {
            // `node` is set into every env by the host itself (a persistent
            // handle for the script's own entity), so an env having it proves
            // nothing about what the script wrote.
            if *key == "node" {
                continue;
            }
            if matches!(env.get::<Value>(*key), Ok(Value::Nil) | Err(_)) {
                continue;
            }
            if !self.handle_key_warned.insert((kind.to_string(), (*key).to_string())) {
                continue;
            }
            self.logs.borrow_mut().push(crate::ScriptLog {
                level: crate::LogLevel::Warn,
                msg: format!(
                    "{kind}.lua exports `{key}`, which a findScript handle answers itself \
                     ({purpose}) — so `{kind}` can use it and no other script can: a \
                     cross-script `h.{key}` reads the handle's value, not yours. Rename the \
                     export (`{key}Of`, `label`, …). Note `name` is NOT reserved: a script's \
                     own `name` wins, and `kind` still reports which script a handle is."
                ),
                // Line 0: the collision is with the handle, not with a line —
                // the editor's `reservedKey` lint is what points at the export.
                source: Some((kind.to_string(), 0)),
            });
        }
    }

    /// Report a scene param the script no longer declares — once per
    /// `(script, param)` per session.
    ///
    /// **Why this is worth a line in the Console.** A scene's `params:` list
    /// overrides a script's `defaults`. An entry naming something the script
    /// does not declare is not an error today — it is simply a value nobody
    /// reads. Both that and its sibling (a name the script does still declare,
    /// pinned to whatever it was when the scene was saved) look identical from
    /// the outside: you change a number in the script, press Play, and nothing
    /// happens. One real case cost two rounds of "the laser still feels wrong"
    /// spent editing numbers the game was never reading.
    ///
    /// This catches the cheap half — the name that means nothing any more. The
    /// pinned half is the Inspector's to show, because there the value is
    /// legitimate and only its AGE is wrong.
    fn warn_unread_params(
        &mut self,
        eid: u32,
        kind: &str,
        params: &[(String, f64)],
        strs: &[(String, String)],
        pinned_bools: Option<&[String]>,
        env: &Table,
    ) {
        if params.is_empty() && strs.is_empty() {
            return;
        }
        self.warn_retyped_params(eid, kind, params, strs, pinned_bools, env);
        let declared = env.get::<Table>("defaults").ok();
        let known = |k: &str| {
            declared.as_ref().is_some_and(|d| {
                !matches!(d.get::<Value>(k), Ok(Value::Nil) | Err(_))
            })
        };
        let unread: Vec<String> = params
            .iter()
            .map(|(k, _)| k)
            .chain(strs.iter().map(|(k, _)| k))
            .filter(|k| !known(k))
            .filter(|k| self.param_warned.insert((kind.to_string(), (*k).to_string())))
            .cloned()
            .collect();
        if unread.is_empty() {
            return;
        }
        let node = self
            .scene
            .borrow()
            .names
            .get(&eid)
            .cloned()
            .unwrap_or_else(|| format!("node {eid}"));
        let scene = self.scene_name.borrow().clone();
        let where_ = if scene.is_empty() {
            format!("{node} · {kind}")
        } else {
            format!("{scene} · {node} · {kind}")
        };
        let list = unread.join(", ");
        let does = if unread.len() == 1 { "does" } else { "do" };
        self.logs.borrow_mut().push(crate::ScriptLog {
            level: crate::LogLevel::Warn,
            msg: format!(
                "{where_}: the scene sets {list}, which the script does not declare in \
                 `defaults`, so the Inspector cannot show or check it. Add it to `defaults` \
                 if the script reads it, or delete the param if it {does} not belong."
            ),
            // Line 0: the param is in the scene file, not on a line of the
            // script — pointing at line 1 would send you to the wrong file.
            source: Some((kind.to_string(), 0)),
        });
    }

    /// Report a param the scene pins as one kind that the script now declares
    /// as another (a number turned into an on/off switch, a switch into a
    /// number, text into either) — once per `(script, param)` per session.
    ///
    /// The value still reaches the script, coerced to the new kind, so a
    /// pinned `0` that meant "automatic" arrives as a switch that is off, and
    /// nothing else says so. A scene saved before pin kinds were recorded
    /// (`pinned_bools` of `None`) cannot tell a pinned 0 or 1 from a switch,
    /// so only a number that is neither is reported there.
    fn warn_retyped_params(
        &mut self,
        eid: u32,
        kind: &str,
        params: &[(String, f64)],
        strs: &[(String, String)],
        pinned_bools: Option<&[String]>,
        env: &Table,
    ) {
        let Ok(declared) = env.get::<Table>("defaults") else { return };
        let kind_of = |v: &Value| match v {
            Value::Boolean(_) => Some("an on/off switch"),
            Value::Integer(_) | Value::Number(_) => Some("a number"),
            Value::String(_) => Some("text"),
            _ => None,
        };
        let mut found: Vec<(String, &'static str, &'static str)> = Vec::new();
        for (k, v) in params {
            let Ok(d) = declared.get::<Value>(k.as_str()) else { continue };
            let Some(now) = kind_of(&d) else { continue };
            let was = match pinned_bools {
                Some(b) if b.contains(k) => "an on/off switch",
                Some(_) => "a number",
                None if matches!(d, Value::Boolean(_)) && *v != 0.0 && *v != 1.0 => "a number",
                None => continue,
            };
            if was != now {
                found.push((k.clone(), was, now));
            }
        }
        for (k, _) in strs {
            let Ok(d) = declared.get::<Value>(k.as_str()) else { continue };
            if let Some(now) = kind_of(&d)
                && now != "text"
            {
                found.push((k.clone(), "text", now));
            }
        }
        if found.is_empty() {
            return;
        }
        let node = self.scene.borrow().names.get(&eid).cloned().unwrap_or_else(|| format!("node {eid}"));
        let scene = self.scene_name.borrow().clone();
        let where_ = if scene.is_empty() { format!("{node} · {kind}") } else { format!("{scene} · {node} · {kind}") };
        for (k, was, now) in found {
            if !self.param_warned.insert((kind.to_string(), format!("{k}#type"))) {
                continue;
            }
            self.logs.borrow_mut().push(crate::ScriptLog {
                level: crate::LogLevel::Warn,
                msg: format!(
                    "{where_}: the scene pins {k} as {was}, but the script now declares it as {now}, \
                     so the pinned value is read as {now}. Reset {k} in the Inspector (↺) to use \
                     the script's default, or set it again."
                ),
                source: Some((kind.to_string(), 0)),
            });
        }
    }

    /// For a pass this instance has no hook for, what of the pass is still
    /// owed to it — asked by `run_pass` before anything else is done for it.
    ///
    /// A pass is the hook, plus whatever the script could notice of the walk
    /// around it. Without a hook that is only its `node` table — the one its
    /// hooks are handed, which a script may keep (`me = node` in `start`):
    /// kept, it must go on reading the live transform, and a write made to it
    /// from outside a hook must reach the world, so it is drained and
    /// re-stamped every pass as it always was. A table no hook was ever
    /// handed is one no script holds, and stamping it is work nobody can see —
    /// so a hookless library script, or a `fixedUpdate`-only one on the frame
    /// pass before its first tick, costs two hash lookups a pass.
    ///
    /// A kept table at rest is answered here too, before any of the work a
    /// refresh starts with (a profile span, the memory owner, the budget
    /// clock, the registry fetch): still armed since a clean stamp from this
    /// same transform, on a node that still has no body, means nothing wrote
    /// to it and a stamp would change nothing (`KeptNode::at_rest`). That is
    /// most kept tables on most passes, and it costs one body lookup and one
    /// byte read over the two lookups above.
    ///
    /// Not for a first frame pass (`start` and the first-pass warnings belong
    /// to `tick_instance`), nor a missing instance or kind (nothing to skip).
    fn hookless_here(&self, eid: u32, name: &str, pass: Pass, tr: &Transform) -> Hookless {
        let Some(kid) = self.kind_id(name) else { return Hookless::No };
        let Some(inst) = self.instances.get(&(eid, kid)) else { return Hookless::No };
        if !inst.started {
            // Never called outside the frame pass before `start`.
            return if pass == Pass::Frame { Hookless::No } else { Hookless::Nothing };
        }
        let wants = match pass {
            Pass::Frame => inst.hooks.update,
            Pass::Fixed => inst.hooks.fixed,
            Pass::Late => inst.hooks.late,
        };
        if wants {
            Hookless::No
        } else if inst.node.is_none() || (!self.stopped.is_empty() && self.stopped.contains(name)) {
            Hookless::Nothing
        } else if let Some(kept) = inst.node.as_ref()
            && kept.at_rest(tr, self.bodies.borrow().contains_key(&eid))
        {
            #[cfg(test)]
            {
                STAMPS_SKIPPED.with(|c| c.set(c.get() + 1));
                STAMPS_SKIPPED_EARLY.with(|c| c.set(c.get() + 1));
                // Not even fetched for the timing guards, which time this
                // answer as a game build makes it.
                if !crate::env::NO_CROSS_CHECK.with(|c| c.get())
                    && let Ok(t) = self.lua.registry_value::<Table>(&kept.key)
                {
                    // Engine work, not a script line, as on the refresh road.
                    self.budget.restart();
                    crate::env::cross_check(&self.stamp_unchanged, &t, eid, &kept.stamp);
                }
            }
            Hookless::Nothing
        } else {
            Hookless::Refresh((eid, kid))
        }
    }

    /// Drain and re-stamp the `node` table of an instance with no hook for
    /// this pass — see [`Self::hookless_here`]. Nothing at all for a table no
    /// hook has been handed yet.
    fn refresh_hookless(&mut self, key: (u32, KindId), name: &str, tr: &mut Transform) {
        let Some(inst) = self.instances.get_mut(&key) else { return };
        if inst.node.is_none() {
            return;
        }
        let mut slot = inst.node.take();
        let body = self.bodies.borrow().get(&key.0).copied();
        let r = self.refresh_node(key.0, tr, body, &mut slot);
        if let Some(inst) = self.instances.get_mut(&key) {
            inst.node = slot;
        }
        if let Err(err) = r {
            self.fail(name, format!("{name}: {err}"));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn tick_instance(
        &mut self,
        e: Entity,
        name: &str,
        params: &[(String, f64)],
        refs: &[(String, String)],
        strs: &[(String, String)],
        pinned_bools: Option<&[String]>,
        tr: &mut Transform,
        dt: f32,
        time: f32,
        pass: Pass,
    ) -> bool {
        let eid = e.index();
        // No id: never built, so no instance to tick.
        let Some(key) = self.kind_id(name).map(|k| (eid, k)) else { return false };
        // A script that ran past its budget waits for an edit, and one that
        // overran this frame sits out the rest of it — see `fail`.
        if self.stopped.contains(name) || self.sat_out(name) {
            return false;
        }
        let (first, env, mut node_slot, rebuild, writes_params, fp) = {
            let Some(inst) = self.instances.get_mut(&key) else { return false };
            // `fixedUpdate`/`lateUpdate` never run before `start` — a brand-new
            // instance waits for the next frame pass to start it first.
            if pass != Pass::Frame && !inst.started {
                return false;
            }
            let first = !inst.started;
            if pass == Pass::Frame {
                inst.started = true;
            }
            // No hook for this pass: the script cannot observe anything the
            // full setup below would do, except through the node table — a
            // handle stashed in `start()` must keep reading the live transform,
            // and a write made to it from a timer callback must still reach the
            // world. So the node is stamped and drained exactly as before, and
            // the rest — the params table, the refs, the write scan — is not
            // done for a hook that is not there. With three passes a frame this
            // was most of what a scripted node cost. (`run_pass` takes the same
            // road for a started instance without coming here at all — see
            // [`Self::hookless_here`].)
            let wants = match pass {
                Pass::Frame => inst.hooks.update || (first && inst.hooks.start),
                Pass::Fixed => inst.hooks.fixed,
                Pass::Late => inst.hooks.late,
            };
            // The two first-pass warnings are about the scene's wiring — a
            // param stored on the node that the script never declares, a
            // global that shadows a handle key — and have nothing to do with
            // which hooks this pass wants. In the full setup below, a
            // `fixedUpdate`-only script, whose first Frame pass is hook-less,
            // would consume `first` on the fast path and never be warned. The
            // env is resolved here on that one pass only.
            let first_env = if first { self.lua.registry_value::<Table>(&inst.env).ok() } else { None };
            if !wants {
                self.refresh_hookless(key, name, tr);
                if let Some(env) = first_env.as_ref() {
                    self.warn_unread_params(eid, name, params, strs, pinned_bools, env);
                    self.warn_shadowed_handle_keys(name, env);
                }
                return false;
            }
            let env = match first_env {
                Some(env) => env,
                None => match self.lua.registry_value::<Table>(&inst.env) {
                    Ok(env) => env,
                    Err(_) => return false,
                },
            };
            // The seed the table is built from — and, for a script with
            // reference params, the shape of the scene too. A ref resolves by
            // name against the live scene, so a target that spawns, despawns or
            // is renamed mid-play must rebind although the wire itself never
            // changed. The mirror already knows when the scene's structure last
            // moved (the revision `sync_scene` rebuilt at); folding it in
            // rebuilds the table exactly then, and a script with no refs never
            // pays for it. Only for a hook that is there: nothing else reads it.
            let structure = if refs.is_empty() { 0 } else { self.scene.borrow().structure_rev };
            let fp = seed_fingerprint(params, refs, strs, structure);
            let rebuild = inst.seed_fp != fp || inst.params_dirty;
            // Taken out and put back, because `tick` borrows `self` while it runs.
            (first, env, inst.node.take(), rebuild, inst.writes_params, fp)
        };
        if first {
            self.warn_unread_params(eid, name, params, strs, pinned_bools, &env);
            self.warn_shadowed_handle_keys(name, &env);
        }
        let body = self.bodies.borrow().get(&eid).copied();
        // Resolve reference params by name through the O(1) index — a target
        // spawned or renamed mid-play rebinds when the table is next built. The
        // Kind (node / script / component) comes from the declared `defaults`
        // sentinel, and script/component targets validate against the live
        // scene so an invalid wire reads nil rather than a dead handle. Only
        // when the params table is going to be rebuilt: they are part of what
        // goes into it and nothing else reads them.
        let resolved: Vec<(String, crate::env::ResolvedRef)> = if !rebuild { Vec::new() } else {
            use crate::env::{parse_ref_sentinel, ResolvedRef};
            let s = self.scene.borrow();
            let envs = self.envs.borrow();
            let defaults = env.get::<Table>("defaults").ok();
            refs.iter()
                .map(|(k, target)| {
                    let id = if target.is_empty() {
                        None
                    } else {
                        s.by_name.get(target).copied()
                    };
                    let kind = defaults
                        .as_ref()
                        .and_then(|d| d.get::<String>(k.as_str()).ok())
                        .and_then(|v| parse_ref_sentinel(&v));
                    let r = match (kind, id) {
                        (Some(crate::RefKind::Node), Some(id)) => ResolvedRef::Node(id),
                        (Some(crate::RefKind::Script(sk)), Some(id))
                            if envs.contains_key(&(id, sk.clone())) =>
                        {
                            ResolvedRef::Script(id, sk)
                        }
                        (Some(crate::RefKind::Component(c)), Some(id))
                            if s.components.get(&id).is_some_and(|m| m.contains_key(&c)) =>
                        {
                            ResolvedRef::Component(id, c)
                        }
                        _ => ResolvedRef::None,
                    };
                    (k.clone(), r)
                })
                .collect()
        };
        // Mark the current instance while its hooks run (`net.on` ownership).
        *self.net.current.borrow_mut() = Some((eid, name.to_string()));
        let mut called = false;
        let result = self.tick(
            &env,
            params,
            &resolved,
            strs,
            tr,
            dt,
            time,
            first,
            eid,
            body,
            pass,
            &mut node_slot,
            &mut called,
            rebuild,
        );
        *self.net.current.borrow_mut() = None;
        if let Some(inst) = self.instances.get_mut(&key) {
            inst.node = node_slot;
            if rebuild && result.is_ok() {
                inst.seed_fp = fp;
                inst.params_dirty = false;
            }
        }
        match result {
            // Only a hook that ran can have written into `params`, and only a
            // script whose source assigns into it at all; a pass whose hook
            // turned out absent, or a script that never writes, has nothing to
            // scan.
            Ok(()) if called && writes_params => {
                let wrote = self.collect_param_writes(&env, name, eid, params, strs);
                if wrote && let Some(inst) = self.instances.get_mut(&key) {
                    inst.params_dirty = true;
                }
            }
            Ok(()) => {}
            Err(err) => self.fail(name, format!("{name}: {err}")),
        }
        called
    }

    /// Hand back this instance's `node` table, re-stamped with the live
    /// transform and with any write made to it since the last stamp drained
    /// into the world — the part of a hook call that has to happen even when
    /// there is no hook. Shared with [`tick`](Self::tick) so the two cannot
    /// disagree about what a stamp means.
    ///
    /// one node table per instance, re-stamped each pass — see `node_table`. A
    /// handle kept from `start()` is therefore the same table, and stays live.
    /// Held as a registry key, not a live `Table`: a `Table` alive in Rust
    /// occupies a slot on mlua's auxiliary ref stack, which is bounded at
    /// ~8,000, and one per script instance was a hard ceiling on how big a
    /// scene may be. The registry has no such bound.
    fn refresh_node(
        &self,
        eid: u32,
        tr: &mut Transform,
        mut body: Option<BodyState>,
        slot: &mut Option<crate::env::KeptNode>,
    ) -> mlua::Result<Table> {
        let fetched = slot.as_ref().and_then(|k| self.lua.registry_value::<Table>(&k.key).ok());
        // Stamped last from this same transform, and untouched since: there
        // is no write to drain and nothing a stamp would change, so the table
        // is handed back as it is. A node at rest whose script has no hook
        // this pass — or whose last hook was a pass ago — was paying a full
        // drain and stamp, some fifty table reads and writes, to learn that.
        if let Some(t) = fetched
            .as_ref()
            .zip(slot.as_ref())
            .filter(|(t, kept)| {
                crate::env::stamp_unchanged(&self.stamp_unchanged, t, eid, kept, tr, body)
            })
            .map(|(t, _)| t.clone())
        {
            #[cfg(test)]
            STAMPS_SKIPPED.with(|c| c.set(c.get() + 1));
            return Ok(t);
        }
        let cached = fetched.filter(
            // Entity indices are reused after a despawn; a table tagged with a
            // different one is not this node's, so start over.
            |t| t.raw_get::<u32>("__id").ok() == Some(eid),
        );
        let node = match cached {
            Some(t) => t,
            None => {
                let t = node_table(&self.lua, eid, tr, body)?;
                *slot = Some(crate::env::KeptNode::new(&self.lua, &t, crate::env::node_stamp(&t, tr))?);
                t
            }
        };
        if let Some(crate::env::KeptNode { stamp, .. }) = slot.as_ref() {
            // Writes made through a stashed handle from outside this script's hooks (a
            // cross-script `other:knockBack()`, a timer callback) land after the last
            // read-back has drained. Apply them now, before the re-stamp overwrites them.
            //
            // The stamp below then has to show those writes, not the body as it
            // was before them: the driver has not applied them yet, and a hook
            // that reads `node.tickPos` right after a teleport must read where
            // the body was sent.
            let drained = crate::env::drain_node_writes(&node, stamp, tr)?;
            let mut sent = None;
            if drained.moved && body.is_some() {
                sent = Some(self.body_world(eid, tr.translation));
            }
            if let Some(v) = drained.vel {
                self.body_changes.borrow_mut().insert(eid, v);
                if let Some(b) = body.as_mut() {
                    b.vel = v;
                }
            }
            if let Some(h) = drained.height {
                self.body_height_changes.borrow_mut().insert(eid, h);
            }
            // After the transform, so a handle that set both teleports to the
            // tick channel's answer, as the post-hook read-back does.
            if let Some(p) = drained.tick_pos {
                sent = Some(p);
            }
            if let Some(p) = sent {
                crate::env::queue_body_pos(&self.body_pos_changes, &self.bodies, eid, p);
                if let Some(b) = body.as_mut() {
                    b.pos = p;
                }
            }
        }
        crate::env::stamp_node_table(&node, tr, body)?;
        if let Some(kept) = slot.as_mut() {
            kept.stamp = crate::env::stamp_of(tr, body);
        }
        // Armed last, after every write the stamp made: from here until
        // something writes to the table, `KeptNode::armed` says so without
        // reading it. Only when the stamp is clean, the one case the at-rest
        // check can use.
        if body.is_none() {
            crate::env::arm(&node);
        }
        Ok(node)
    }

    /// Persist `params.X = value` writes the hook just made: tunables are
    /// two-way — a script's write sticks across frames (the next seed reads it
    /// back) and lands in the node's stored params, so the Inspector shows it
    /// live during Play (and Stop reverts it with everything else). Numbers
    /// and strings; only declared tunables persist — a key present in
    /// `defaults` or the stored params; ad-hoc keys stay frame-local, and
    /// reference params (node/script/component handles) never round-trip.
    fn collect_param_writes(
        &self,
        env: &Table,
        name: &str,
        eid: u32,
        seeded: &[(String, f64)],
        seeded_strs: &[(String, String)],
    ) -> bool {
        #[cfg(test)]
        PARAMS_SCANS.with(|c| c.set(c.get() + 1));
        let before = self.param_writes.borrow().len();
        self.collect_param_writes_into(env, name, eid, seeded, seeded_strs);
        self.param_writes.borrow().len() != before
    }

    fn collect_param_writes_into(
        &self,
        env: &Table,
        name: &str,
        eid: u32,
        seeded: &[(String, f64)],
        seeded_strs: &[(String, String)],
    ) {
        let Ok(pt) = env.get::<Table>("params") else { return };
        let defaults = env.get::<Table>("defaults").ok();
        for (k, v) in pt.pairs::<String, Value>().flatten() {
            match v {
                Value::Number(_) | Value::Integer(_) => {
                    let new = match v {
                        Value::Number(n) => n,
                        Value::Integer(i) => i as f64,
                        _ => unreachable!(),
                    };
                    // The value this key was seeded with: the stored override,
                    // else the declared default. (Stored as the f64 Lua holds,
                    // so an untouched param compares bit-equal and costs nothing.)
                    let seed = seeded
                        .iter()
                        .find(|(pk, _)| *pk == k)
                        .map(|(_, pv)| *pv)
                        .or_else(|| {
                            defaults
                                .as_ref()
                                .and_then(|d| d.get::<f64>(k.as_str()).ok())
                        });
                    let Some(seed) = seed else { continue }; // undeclared: frame-local
                    if new != seed {
                        self.param_writes.borrow_mut().push((
                            eid,
                            name.to_string(),
                            k,
                            crate::ParamWrite::Num(new),
                        ));
                    }
                }
                Value::String(s) => {
                    let new = s.to_string_lossy().to_string();
                    // Declared = stored string override, or a non-sentinel
                    // string default (ref sentinels never round-trip).
                    let seed = seeded_strs
                        .iter()
                        .find(|(pk, _)| *pk == k)
                        .map(|(_, pv)| pv.clone())
                        .or_else(|| {
                            defaults
                                .as_ref()
                                .and_then(|d| d.get::<String>(k.as_str()).ok())
                                .filter(|d| crate::env::parse_ref_sentinel(d).is_none())
                        });
                    let Some(seed) = seed else { continue }; // undeclared: frame-local
                    if new != seed {
                        self.param_writes.borrow_mut().push((
                            eid,
                            name.to_string(),
                            k,
                            crate::ParamWrite::Str(new),
                        ));
                    }
                }
                // `params.flag = true` from Lua — the boolean twin of the
                // numeric arm above (stored as 0/1, seeded from the declared
                // boolean default).
                Value::Boolean(b) => {
                    let new = f64::from(u8::from(b));
                    let seed = seeded
                        .iter()
                        .find(|(pk, _)| *pk == k)
                        .map(|(_, pv)| *pv)
                        .or_else(|| {
                            defaults
                                .as_ref()
                                .and_then(|d| d.get::<bool>(k.as_str()).ok())
                                .map(|b| f64::from(u8::from(b)))
                        });
                    let Some(seed) = seed else { continue };
                    if new != seed {
                        self.param_writes.borrow_mut().push((
                            eid,
                            name.to_string(),
                            k,
                            crate::ParamWrite::Num(new),
                        ));
                    }
                }
                _ => continue,
            }
        }
    }

    /// One lifecycle tick against an already-built environment.
    #[allow(clippy::too_many_arguments)]
    fn tick(
        &self,
        env: &Table,
        params: &[(String, f64)],
        refs: &[(String, crate::env::ResolvedRef)],
        strs: &[(String, String)],
        tr: &mut Transform,
        dt: f32,
        time: f32,
        first: bool,
        eid: u32,
        body: Option<BodyState>,
        pass: Pass,
        slot: &mut Option<crate::env::KeptNode>,
        // **Set to true only if a hook was actually called.**
        //
        // Separate from the `ran` flag below, which gates the node read-back and
        // must keep its meaning. This one exists for the profiler: timing a
        // script with no `update` at all reports whatever the machine did
        // during its empty span — a garbage collection, the OS taking the core
        // away — as that script's cost, and a game goes looking for 12–21 ms
        // "peaks" in a file with no `update` in it.
        called: &mut bool,
        rebuild_params: bool,
    ) -> mlua::Result<()> {
        // Built from the seed only when the seed changed or the script wrote
        // into it last time (`Instance::seed_fp`, `Instance::params_dirty`).
        // Rebuilt on every hook call, sixty scripted nodes would cost a hundred
        // and eighty tables a frame that are, almost always, the table already
        // there.
        if rebuild_params {
            env.raw_set("params", params_table(&self.lua, env, params, refs, strs)?)?;
            #[cfg(test)]
            PARAMS_REBUILDS.with(|c| c.set(c.get() + 1));
        }
        // `time` and `dt` are not written here: `run_pass` sets them for every
        // script at once, before any runs.
        let _ = (time, dt);

        let node = self.refresh_node(eid, tr, body, slot)?;

        let pre = node_pre(tr);
        // World reads during the hook see what it has written to its own
        // node so far (`node:worldForward()` right after `node:lookAt`).
        let live = crate::api::live_node_scope(eid, node.clone(), pre);
        let ran = (|| -> mlua::Result<bool> {
            match pass {
                Pass::Fixed => {
                    // The per-gameplay-tick hook (constant dt — gameplay/netcode cadence).
                    let Some(f) = lifecycle_fn(env, &["fixedUpdate", "onFixedUpdate"])? else {
                        return Ok(false); // no hook: skip the body read-back (nothing ran)
                    };
                    *called = true;
                    f.call::<()>((node.clone(), dt as f64))?;
                }
                Pass::Late => {
                    // The post-physics camera pass — followers sample final poses.
                    let Some(f) = lifecycle_fn(env, &["lateUpdate", "onLateUpdate"])? else {
                        return Ok(false);
                    };
                    *called = true;
                    f.call::<()>((node.clone(), dt as f64))?;
                }
                Pass::Frame => {
                    // Prefer the short hook names (`start`/`update`); `on_start`/`on_update`
                    // still work for older scripts.
                    if first
                        && let Some(f) = lifecycle_fn(env, &["start", "on_start"])? {
                            *called = true;
                            f.call::<()>(node.clone())?;
                            // `script.sleep()` in `start` means from now on,
                            // this frame's `update` included.
                            let asleep = self.net.current.borrow().as_ref().is_some_and(|(e, k)| {
                                self.sleepers.borrow().is_asleep(*e, k)
                            });
                            if asleep {
                                return Ok(true);
                            }
                        }
                    if let Some(f) = lifecycle_fn(env, &["update", "on_update"])? {
                        *called = true;
                        f.call::<()>((node.clone(), dt as f64))?;
                    }
                }
            }
            Ok(true)
        })();
        drop(live);
        // Record what the table holds now, whatever happened — an errored hook's partial
        // writes are discarded (the read-back below is skipped), so they must not read as
        // pending writes on the next hook either.
        let finish = |slot: &mut Option<crate::env::KeptNode>, tr: &Transform| {
            if let Some(kept) = slot.as_mut() {
                kept.stamp = crate::env::node_stamp(&node, tr);
            }
        };
        match ran {
            Err(e) => {
                finish(slot, tr);
                return Err(e);
            }
            Ok(false) => {
                finish(slot, tr);
                return Ok(());
            }
            Ok(true) => {}
        }
        // Read back the velocity + height for a physics body — but only when
        // this script actually changed them from the seeded values. The node
        // table was seeded from the body's pre-hook state (f32→f64→f32 is
        // exact, so untouched fields compare bit-equal); writing back
        // unconditionally would let a second script on the same node clobber
        // an earlier script's writes with the stale seed (e.g. a weapon
        // script silently canceling the movement controller every frame).
        if let Some(b) = body {
            // Raw, like `apply_node` and for the same reason — `stamp_node_table`
            // wrote every one of these directly, and only a body node reaches
            // here at all. A field the script nil'd falls back to the value it
            // was seeded with, which reads as "unchanged".
            let num = |k: &str, unchanged: f64| -> f64 {
                node.raw_get::<Option<f64>>(k).ok().flatten().unwrap_or(unchanged)
            };
            let vx = num("vx", b.vel[0] as f64);
            let vy = num("vy", b.vel[1] as f64);
            let vz = num("vz", b.vel[2] as f64);
            let vel = [vx as f32, vy as f32, vz as f32];
            if vel != b.vel {
                self.body_changes.borrow_mut().insert(eid, vel);
            }
            let h: f64 = num("height", b.height as f64);
            if h as f32 != b.height {
                self.body_height_changes.borrow_mut().insert(eid, h as f32);
            }
            // Own-node position writes on a body entity teleport the body,
            // exactly like cross-node handle writes do — without this, the
            // physics writeback reverts the transform next frame and
            // `node.x = spawn_x` (respawns!) silently does nothing.
            let (x, y, z) = (num("x", pre.x), num("y", pre.y), num("z", pre.z));
            if x != pre.x || y != pre.y || z != pre.z {
                let w = self.body_world(eid, glam::DVec3::new(x, y, z));
                crate::env::queue_body_pos(&self.body_pos_changes, &self.bodies, eid, w);
            }
            // A write to the tick channel is a body teleport that never touches
            // the render transform — which is the whole point of having it
            // (`docs/multiplayer.md` §3). It is read back after the
            // transform write above, so a script that sets both gets the one it
            // meant: the deterministic one.
            let tick =
                [num("tickX", b.pos[0]), num("tickY", b.pos[1]), num("tickZ", b.pos[2])];
            if tick != b.pos {
                crate::env::queue_body_pos(&self.body_pos_changes, &self.bodies, eid, tick);
            }
        }
        let out = apply_node(&node, tr, &pre);
        finish(slot, tr);
        out
    }

    /// Stat the source; bump its generation (and clear the cached error) when the
    /// file's mtime changes. Returns the current generation, or `None` if missing.
    fn ensure_source(&mut self, name: &str, path: &Path) -> Option<u64> {
        // A browser build has no mtimes at all: a file there is present or
        // absent, and never newer. Only absence answers `None`.
        let mtime = floptle_vfs::presence(path)?;
        Some(self.note_source(name, path, mtime))
    }

    /// [`Self::ensure_source`] for a file already found at `path` with
    /// `mtime`: the generation, bumped if the mtime moved.
    fn note_source(&mut self, name: &str, path: &Path, mtime: Option<floptle_core::time::SystemTime>) -> u64 {
        if !self.sources.contains_key(name) {
            self.sources.insert(
                name.to_string(),
                Source { generation: 0, mtime: None, error: None, path: path.to_path_buf(), text: None, reads: 0 },
            );
        }
        let Some(entry) = self.sources.get_mut(name) else { return 0 };
        // A script can move between package folders and the project's own
        // (the project wins — see `resolve`), so the path is refreshed rather
        // than fixed at first sight: quoting a line out of the file that is no
        // longer the one running would be worse than quoting none. Another
        // file is another source, whatever its mtime says: a project file
        // written in the same second as the package's it now shadows is still
        // the one that must run.
        let moved = entry.path != path;
        if moved {
            entry.path = path.to_path_buf();
        }
        if moved || entry.mtime != mtime {
            entry.mtime = mtime;
            entry.generation += 1;
            entry.error = None;
            // A quoted line must come from the file that is running.
            entry.text = None;
        }
        entry.generation
    }

    /// A script failed to load. Three things have to happen, and they are not
    /// the same thing:
    ///
    /// * the message is cached on the source, so the next frame re-emits it
    ///   instead of recompiling a file that cannot compile;
    /// * the kind joins `broken`, so a handle reading it can say "this script
    ///   did not load" rather than handing back the `nil` that a missing export
    ///   also gives;
    /// * and the Console gets it once per version of the file. Failing at load
    ///   means failing every frame, and sixty identical lines a second is how a
    ///   Console stops being read at all.
    fn fail_load(&mut self, name: &str, msg: String, generation: u64) {
        if let Some(src) = self.sources.get_mut(name) {
            src.error = Some(msg.clone());
        }
        self.error_digest.borrow_mut().note(name, &msg, true, self.script_clock.get());
        self.broken.borrow_mut().insert(name.to_string());
        self.errors.push(msg.clone());
        if self.load_failure_reported.insert((name.to_string(), generation)) {
            self.logs.borrow_mut().push(ScriptLog {
                level: LogLevel::Error,
                msg: msg.clone(),
                source: Some((name.to_string(), error_line(&msg))),
            });
        }
    }

    /// A script failed while running — a hook raised. The script itself loaded,
    /// so this is not [`fail_load`](Self::fail_load): nothing here touches
    /// `broken`, and the Console wants every occurrence.
    /// Whether `name` overran its budget this frame: its other instances are
    /// not called again until the next one — see `fail`.
    fn sat_out(&self, name: &str) -> bool {
        !self.budget_strikes.is_empty() && self.budget_strikes.get(name).is_some_and(|s| s.1)
    }

    fn fail(&mut self, name: &str, msg: String) {
        // Past the memory limit: what the script was holding is unreachable
        // now that its call has unwound, so collect it here, outside Lua, or
        // every script after it trips the same limit on the same garbage.
        //
        // Named as a part: collecting a heap at the limit is a full sweep of
        // half a gigabyte, the better part of a second, and a frame that paid
        // for it should say so.
        if msg.contains("not enough memory") {
            let t = floptle_core::profile::Span::new();
            self.lua.gc_collect().ok();
            if let Ok(mut p) = self.profile.try_borrow_mut() {
                p.record_part("scriptOutOfMemory", t.ms());
            }
        }
        let mut msg = self.explain_runtime(name, msg);
        // Past the budget: the pass is abandoned and the script runs again
        // next frame, so one slow pass does not end it for the session. Past
        // it `STRIKES` frames in a row, it is not called again until its file
        // changes: calling it on would freeze every frame for the whole
        // budget, which is the freeze the budget exists to end — and `broken`
        // so a handle reading it says why it is silent.
        //
        // **One strike a frame, per file.** Every instance of a file shares
        // its name, so counting each instance's overrun counted one frame's
        // crowd as frames in a row: a pass that a stall ran out (a phone that
        // suspends the page, a debugger) for one enemy could stop every enemy
        // for the session. A file that overran sits out the rest of its frame
        // instead (`sat_out`) — every other instance of a loop without an exit
        // would overrun too, a budget each — and the next frame tries again.
        let mut stopped_now = false;
        if crate::budget::Budget::is_timeout(&msg) {
            let strikes = crate::budget::STRIKES;
            let s = self.budget_strikes.entry(name.to_string()).or_insert((0, false));
            if !s.1 {
                s.0 += 1;
                s.1 = true;
            }
            if s.0 >= strikes {
                msg.push_str(&format!(" It overran {strikes} frames in a row and is stopped until it is edited."));
                self.stopped.insert(name.to_string());
                self.broken.borrow_mut().insert(name.to_string());
                stopped_now = true;
            } else {
                msg.push_str(&format!(
                    " This pass was abandoned and the script runs again next frame; {strikes} frames in a row stop it."
                ));
            }
        }
        // Only a stopped script is kept from being built again (the cache on
        // the source is what `ensure_instance` refuses to build past). A hook
        // that raised is one instance's failure, not the file's: caching it
        // there left every node given the script afterwards — an enemy whose
        // room streamed in, a spawned one — without its `start` or anything
        // after it for the rest of the session, while the instances already
        // built ran on.
        if stopped_now && let Some(src) = self.sources.get_mut(name) {
            src.error = Some(msg.clone());
        }
        self.record_error(name, msg);
    }

    /// Name what was nil, and quote the line, using the script's own source.
    ///
    /// See [`crate::runtime_error`] for why: Luau names the field read from the
    /// nil rather than the expression that was nil, so a one-letter typo — the
    /// commonest mistake there is — stops naming the letter. The rewrite is
    /// driven by the source line rather than by the VM's phrasing, so both VMs
    /// end up printing the same sentence.
    ///
    /// Every step is allowed to fail into "leave the message alone": no line
    /// number, no such script, an unreadable file, a line past the end.
    ///
    /// The file is read once per version: a script raising in `update` raises
    /// every frame on every instance, and a read per error would be 180 reads
    /// a frame for sixty nodes on one broken script. The text lives on
    /// the [`Source`] and goes when its mtime changes, so a quote is never from
    /// a file that is no longer the one running.
    fn explain_runtime(&mut self, name: &str, msg: String) -> String {
        let line = error_line(&msg);
        if line == 0 {
            return msg;
        }
        let Some(src) = self.sources.get_mut(name) else { return msg };
        let text = match &src.text {
            Some(text) => text.clone(),
            None => {
                src.reads += 1;
                let Ok(text) = floptle_vfs::read_to_string(&src.path) else { return msg };
                let text: Rc<str> = text.into();
                src.text = Some(text.clone());
                text
            }
        };
        let line_text = text.lines().nth(line as usize - 1);
        crate::runtime_error::explain(&msg, line_text)
    }

    /// How many times `name`'s file has been read to quote a line — the guard
    /// on the per-source text cache counts this.
    #[cfg(test)]
    pub(crate) fn source_reads(&self, name: &str) -> u32 {
        self.sources.get(name).map_or(0, |s| s.reads)
    }

    /// Say, when a script loads, where it calls `script.sleep` with a number
    /// — once per version of the file. The call raises every time it runs,
    /// and a `pcall` around it hides that.
    fn warn_sleep_numbers(&mut self, name: &str, generation: u64, src: &str) {
        let calls = crate::sleep_api::sleep_number_calls(src);
        if calls.is_empty() || !self.upvalue_warned.insert((format!("{name}#sleep"), generation)) {
            return;
        }
        for (line, n) in calls {
            self.logs.borrow_mut().push(ScriptLog {
                level: LogLevel::Warn,
                msg: format!("{name}.lua:{line}: {}", crate::sleep_api::sleep_number_message(&n)),
                source: Some((name.to_string(), line as u32)),
            });
        }
    }

    /// Warn a script that is one edit from unloadable.
    ///
    /// The ceiling is invisible from inside the editor — there is no way to know
    /// you are at 58 rather than 30 — and crossing it costs the whole script, at
    /// load, with a message that names neither the limit nor the fix. So a
    /// script that loads cleanly but sits within
    /// [`UPVALUE_WARN`](crate::load_error::UPVALUE_WARN) of the wall says so,
    /// once per version of the file.
    ///
    /// This runs where the editor's Lua lint does not: on the scripts a scene
    /// actually runs, in a build as well as in the IDE, whether or not anyone
    /// has the file open.
    fn warn_upvalue_pressure(&mut self, name: &str, generation: u64, src: &str) {
        use crate::load_error::{file_scope_locals, UPVALUE_LIMIT, UPVALUE_WARN};
        // No ceiling, nothing to warn about. Under Luau there is none
        // (measured in `tests/vm_dialect.rs`), and a warning about a wall that is
        // not there would send somebody to restructure a script for no reason.
        let (Some(limit), Some(warn)) = (UPVALUE_LIMIT, UPVALUE_WARN) else {
            return;
        };
        let n = file_scope_locals(src);
        if n < warn {
            return;
        }
        if !self.upvalue_warned.insert((name.to_string(), generation)) {
            return;
        }
        let left = limit.saturating_sub(n);
        self.logs.borrow_mut().push(ScriptLog {
            level: LogLevel::Warn,
            msg: format!(
                "{name}.lua declares {n} file-scope locals and this build's Lua allows {limit} \
                 upvalues per function — {left} to go before the script stops loading at all. \
                 Every file-scope `local` is an upvalue of every function below it, so hold \
                 related state in ONE table (`local s = {{ … }}`) or split the long function."
            ),
            source: Some((name.to_string(), 1)),
        });
    }
}

/// Where a script name resolves to.
///
/// The project's own `scripts/` folder first, then any **package** script
/// folders in load order. The project wins on purpose: a project that has a
/// `player.lua` and installs a package that also ships one keeps its own, and a
/// package cannot change what a game's scripts mean by being installed.
///
/// A name that resolves nowhere comes back as the project-relative path it
/// would have had, so the error names the file somebody meant to write.
/// How many lines `print`/`log` may put on the Console between two drains —
/// one frame. Past this they are counted and the count is one line at the
/// drain. A `print` in a hot loop is the other way a script eats memory, and
/// with the time budget it has two seconds to do it in.
pub const MAX_CONSOLE_LINES_PER_FRAME: usize = 1_000;

/// Push a script's line, or count it as dropped once the frame is full.
fn push_capped(sink: &Rc<RefCell<Vec<ScriptLog>>>, dropped: &Rc<Cell<usize>>, line: ScriptLog) {
    let mut s = sink.borrow_mut();
    if s.len() >= MAX_CONSOLE_LINES_PER_FRAME {
        dropped.set(dropped.get() + 1);
        return;
    }
    s.push(line);
}

/// How many files `assets.getContents` will list before it stops and says so.
/// A project has thousands of assets, not tens of thousands; the walk that
/// needs more is a walk that has left the project or was pointed at `/`.
const MAX_LISTED_FILES: usize = 20_000;
/// How deep it descends. Thirty-two levels is more than any asset tree has and
/// less than a symlink loop produces.
const MAX_LIST_DEPTH: usize = 32;

/// Every file under `base`, sorted, and whether the walk was cut short by
/// [`MAX_LISTED_FILES`]. A directory reached through a symlink is not
/// descended: `read_dir` reports what an entry is rather than what it points
/// at, so a link to a directory is listed as one entry and its contents —
/// wherever they are — are not.
/// A file under the project root as a scene names it: relative to the root,
/// with forward slashes. One outside it (which `contain` never hands back)
/// keeps its full path.
fn project_relative(file: &Path, root: &Path) -> String {
    match file.strip_prefix(root) {
        Ok(r) => r.to_string_lossy().replace('\\', "/"),
        Err(_) => file.to_string_lossy().to_string(),
    }
}

fn list_files_under(base: &Path) -> (Vec<String>, bool) {
    let mut files: Vec<String> = Vec::new();
    // The base is asked the same question as every directory under it:
    // `read_dir` on a link lists the target, wherever that is.
    if floptle_vfs::is_symlink(base) {
        return (files, false);
    }
    let mut stack = vec![(base.to_path_buf(), 0usize)];
    let mut stopped = false;
    'walk: while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = floptle_vfs::read_dir(&d) else { continue };
        for entry in rd {
            let p = entry.path();
            if entry.is_dir() {
                if depth + 1 < MAX_LIST_DEPTH {
                    stack.push((p, depth + 1));
                }
            } else if floptle_vfs::is_file(&p) {
                if files.len() >= MAX_LISTED_FILES {
                    stopped = true;
                    break 'walk;
                }
                files.push(p.to_string_lossy().to_string());
            }
        }
    }
    files.sort();
    (files, stopped)
}

/// One Console line for a path that tried to leave the project. Once per
/// distinct `(call, path)` is what a script that asks every frame deserves,
/// and `ScriptLog` de-duplicates identical lines downstream.
/// The most a script may read as one string through `assets.readText` /
/// `readJson` / `readBytes`. A chart, a dialogue tree or a level table is
/// kilobytes; the only thing past this is a model handed to the wrong call,
/// and reading a 300 MB `.glb` into a Lua string before saying "not data" is
/// a stall.
const MAX_TEXT_READ_BYTES: u64 = 64 * 1024 * 1024;

/// The containment rule, in the words of whichever root the path named.
fn outside_rule(call: &str, path: &str, user: bool) -> String {
    if user {
        format!(
            "{call}(\"{path}\"): a `user://` path stays inside the player's folder — an absolute \
             path or `..` is refused"
        )
    } else {
        format!(
            "{call}(\"{path}\"): a path is relative to the project and stays inside it — an \
             absolute path or `..` is refused"
        )
    }
}

/// Find a file the script named, contained to its root, and check its size.
fn readable_file(paths: &crate::paths::Paths, path: &str, call: &str) -> Result<PathBuf, String> {
    let (root, rel, user) = paths.split(path);
    let Some(full) = floptle_vfs::contain(&root, rel) else {
        return Err(outside_rule(call, path, user));
    };
    if !floptle_vfs::is_file(&full) {
        return Err(if user {
            format!("{call}(\"{path}\"): no such file in the player's folder")
        } else {
            format!("{call}(\"{path}\"): no such file in the project")
        });
    }
    if let Some(n) = floptle_vfs::size(&full)
        && n > MAX_TEXT_READ_BYTES
    {
        return Err(format!(
            "{call}(\"{path}\"): {n} bytes is more than the {} MB a script read allows — is this \
             a data file?",
            MAX_TEXT_READ_BYTES / (1024 * 1024)
        ));
    }
    Ok(full)
}

/// Read a text file the script named. The error is the whole Console line:
/// which call, which path, and which rule or failure.
fn read_project_text(paths: &crate::paths::Paths, path: &str, call: &str) -> Result<String, String> {
    let full = readable_file(paths, path, call)?;
    floptle_vfs::read_to_string(&full).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidData {
            format!("{call}(\"{path}\"): not UTF-8 text — `assets.readBytes` reads any file")
        } else {
            format!("{call}(\"{path}\"): {e}")
        }
    })
}

/// Read a file the script named as bytes.
fn read_project_bytes(paths: &crate::paths::Paths, path: &str, call: &str) -> Result<Vec<u8>, String> {
    let full = readable_file(paths, path, call)?;
    floptle_vfs::read(&full).map_err(|e| format!("{call}(\"{path}\"): {e}"))
}

/// Write a file the script named, contained to its root, creating the
/// folders on the way. Same containment rule as the reads: a game runs on a
/// machine that is not the developer's, and `../../.bashrc` is not its data.
fn write_project_bytes(
    paths: &crate::paths::Paths,
    path: &str,
    bytes: &[u8],
    call: &str,
    sink: &Rc<RefCell<Vec<ScriptLog>>>,
) -> Result<(), String> {
    let (full, user) = prepare_project_write(paths, path, call, sink)?;
    let wrote = if user { floptle_vfs::write_atomic(&full, bytes) } else { floptle_vfs::write(&full, bytes) };
    wrote.map_err(|e| format!("{call}(\"{path}\"): {e}"))
}

/// Write now, or hand the write to the writer thread to call `cb(ok, err)` on
/// a later frame ([`crate::write_api`]). Either way the path is checked, its
/// folders made and any rule broken said now, on the frame.
#[allow(clippy::too_many_arguments)]
fn write_or_hand_over(
    paths: &crate::paths::Paths,
    writes: &Rc<RefCell<crate::write_api::Writes>>,
    path: &str,
    bytes: Vec<u8>,
    off_frame: bool,
    cb: Option<mlua::Function>,
    call: &str,
    sink: &Rc<RefCell<Vec<ScriptLog>>>,
    profile: &crate::SharedProfile,
) -> Result<(), String> {
    if !off_frame {
        // A write made now goes after any still on their way to the same
        // file, or the older one would land on top of it.
        //
        // It holds the frame for as long as the disk takes, and a busy disk
        // took seconds: a screenshot written this way from a capture
        // callback froze one game for 0.9 to 7.5 s a shot, and showed up
        // only as script time. So the frame's time in it is named
        // (`fileWriteOnFrame`), and a write that held the frame past
        // ON_FRAME_WRITE_WARN_MS says which file and how to move it off.
        let t = floptle_core::profile::Span::new();
        settle_write(writes, paths, path);
        let r = write_project_bytes(paths, path, &bytes, call, sink);
        let ms = t.ms();
        profile.borrow_mut().record_part("fileWriteOnFrame", ms);
        if ms > ON_FRAME_WRITE_WARN_MS && SLOW_WRITE_WARNED.with(|w| w.borrow_mut().insert(path.to_string())) {
            sink.borrow_mut().push(ScriptLog {
                level: crate::LogLevel::Warn,
                msg: format!(
                    "{call}(\"{path}\") held the frame {ms:.0} ms writing to the disk. Pass {{ async = true }} \
                     (or a callback) to write it off the frame; the call then returns at once"
                ),
                source: None,
            });
        }
        return r;
    }
    let (full, user) = prepare_project_write(paths, path, call, sink)?;
    writes.borrow_mut().submit(full, bytes, user, format!("{call}(\"{path}\")"), cb);
    Ok(())
}

/// How long one write may hold the frame before the console says so.
const ON_FRAME_WRITE_WARN_MS: f32 = 50.0;

thread_local! {
    /// Files already warned about for a slow on-frame write: once each.
    static SLOW_WRITE_WARNED: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
}

/// Wait for any write to `path` still on its way.
fn settle_write(writes: &Rc<RefCell<crate::write_api::Writes>>, paths: &crate::paths::Paths, path: &str) {
    let (root, rel, _) = paths.split(path);
    if let Some(full) = floptle_vfs::contain(&root, rel) {
        writes.borrow_mut().settle(&full);
    }
}

/// `assets.write*(path, data [, opts] [, callback])`: the options table and
/// the callback, either of which may be left out.
fn write_opts_and_callback(a3: Option<Value>, a4: Option<mlua::Function>, call: &str) -> mlua::Result<(Option<Table>, Option<mlua::Function>)> {
    match (a3, a4) {
        (None | Some(Value::Nil), cb) => Ok((None, cb)),
        (Some(Value::Table(t)), cb) => Ok((Some(t), cb)),
        (Some(Value::Function(f)), None) => Ok((None, Some(f))),
        (Some(other), _) => Err(mlua::Error::RuntimeError(format!(
            "{call}: the third argument is an options table or a callback, not a {}",
            other.type_name()
        ))),
    }
}

/// Whether a write goes off the frame: `{ async = true }`, or a callback to
/// hear how it went (which only a write made later needs).
fn write_off_frame(opts: Option<&Table>, cb: &Option<mlua::Function>, call: &str, more: &[&str]) -> mlua::Result<bool> {
    let asked = match opts {
        Some(o) => {
            let keys: Vec<&str> = ["async"].iter().chain(more).copied().collect();
            crate::opts::check_keys(o, &keys, call)?;
            crate::opts::opt_bool(o, call, "async")?
        }
        None => None,
    };
    Ok(asked.unwrap_or(cb.is_some()))
}

/// Check where a write is going, make its folders, and say once if it is the
/// game's install folder: everything about a write but the write.
fn prepare_project_write(
    paths: &crate::paths::Paths,
    path: &str,
    call: &str,
    sink: &Rc<RefCell<Vec<ScriptLog>>>,
) -> Result<(PathBuf, bool), String> {
    let (root, rel, user) = paths.split(path);
    let Some(full) = floptle_vfs::contain(&root, rel) else {
        return Err(outside_rule(call, path, user));
    };
    if rel.is_empty() || full == root || floptle_vfs::is_dir(&full) {
        return Err(format!("{call}(\"{path}\"): that is a folder, not a file"));
    }
    if let Some(parent) = full.parent()
        && let Err(e) = floptle_vfs::create_dir_all(parent)
    {
        return Err(format!("{call}(\"{path}\"): could not create its folder — {e}"));
    }
    // A player's file is replaced whole or not at all: a kill mid-write
    // leaves the one they had. The game's own files keep the plain write —
    // a hidden sibling appearing in `assets/` is something the Asset Browser
    // and hot reload would see. (The write itself is the caller's.)
    // An exported build that writes into its own install folder has written
    // somewhere the next build will not look, and that may not be writable
    // on a player's machine at all. It still works, so a game made before
    // `user://` existed keeps running; the Console says where it belongs.
    if !user && paths.data.borrow().is_some() && !WARNED_INSTALL_WRITE.with(|w| w.replace(true)) {
        sink.borrow_mut().push(ScriptLog {
            level: LogLevel::Warn,
            msg: format!(
                "{call}(\"{path}\"): written into the game's install folder. A new build will \
                 not see it, and an installed game may not be allowed to write there — a \
                 player's own files belong under `user://`"
            ),
            source: None,
        });
    }
    Ok((full, user))
}

thread_local! {
    /// Once per process: the install-folder write notice above.
    static WARNED_INSTALL_WRITE: Cell<bool> = const { Cell::new(false) };
}

/// Delete one of the player's own files.
fn remove_user_file(paths: &crate::paths::Paths, path: &str) -> Result<(), String> {
    const CALL: &str = "assets.remove";
    let (root, rel, user) = paths.split(path);
    if !user {
        return Err(format!(
            "{CALL}(\"{path}\"): only the player's own files can be removed — a `user://` path. \
             The game's files ship with it"
        ));
    }
    let Some(full) = floptle_vfs::contain(&root, rel) else {
        return Err(outside_rule(CALL, path, true));
    };
    if !floptle_vfs::is_file(&full) {
        return Err(format!("{CALL}(\"{path}\"): no such file in the player's folder"));
    }
    floptle_vfs::remove_file(&full).map_err(|e| format!("{CALL}(\"{path}\"): {e}"))
}

/// One Console line for a read or write that answered `nil, err` — the
/// script may handle it, but a data file that fails to load is worth seeing
/// even when the script shrugs.
fn refuse_read(sink: &Rc<RefCell<Vec<ScriptLog>>>, why: &str) {
    sink.borrow_mut().push(ScriptLog { level: LogLevel::Warn, msg: why.to_owned(), source: None });
}

fn refuse_outside(sink: &Rc<RefCell<Vec<ScriptLog>>>, call: &str, path: &str) {
    sink.borrow_mut().push(ScriptLog {
        level: LogLevel::Warn,
        msg: format!(
            "{call}(\"{path}\"): a path is relative to the project and stays inside it — an \
             absolute path or `..` is refused"
        ),
        source: None,
    });
}

/// Where a script named on a node lives: `<scripts>/<name>.lua`, or the same
/// under a package's script folder. A name that would leave those folders —
/// `../../x`, an absolute path — resolves to a file that does not exist under
/// `scripts/`, so the node reports "script not found" with the name it wrote.
fn resolve_script_path(scripts_dir: &Path, extra: &[PathBuf], name: &str) -> PathBuf {
    // A path that cannot exist, built so that `join` cannot be handed an
    // absolute name and discard the base — which is exactly the shape being
    // refused.
    let missing = || {
        let flat: String = name.chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
        scripts_dir.join("__outside_project__").join(format!("{flat}.lua"))
    };
    for dir in std::iter::once(scripts_dir).chain(extra.iter().map(|p| p.as_path())) {
        let Some(direct) = floptle_vfs::contain(dir, &format!("{name}.lua")) else {
            return missing();
        };
        if floptle_vfs::exists(&direct) {
            return direct;
        }
        let Some(nested) = floptle_vfs::contain(dir, name) else { return missing() };
        let nested = nested.with_extension("lua");
        if floptle_vfs::exists(&nested) {
            return nested;
        }
    }
    floptle_vfs::contain(scripts_dir, &format!("{name}.lua")).unwrap_or_else(missing)
}

#[cfg(test)]
mod host_tests {
    use super::*;

    /// A script's sweeps are counted and timed the way its rays are, each
    /// call once: a chase camera's dozen casts a frame showed up only as
    /// the calling script's time, with nothing pointing at the casts.
    #[test]
    fn sweeps_are_counted_and_timed_beside_rays() {
        let host = ScriptHost::new();
        host.set_playing(true);
        host.profile().borrow_mut().enable(true);
        host.lua
            .load(
                "for i = 1, 3 do spherecast(vec3(0, 5, 0), vec3(0, -1, 0), 0.5, 10) end
                 capsulecast(vec3(0, 5, 0), vec3(0, -1, 0), 0.4, 0.9, 10)
                 boxcast(vec3(0, 5, 0), vec3(0, -1, 0), 0.5, 0.5, 10)
                 raycast(0, 5, 0, 0, -1, 0, 10)",
            )
            .exec()
            .unwrap();
        host.profile().borrow_mut().end_frame();
        let (sweeps, ms, rays): (i64, f64, i64) =
            host.lua.load("local c = perf.counts() return c.sweeps, c.sweepMs, c.rays").eval().unwrap();
        assert_eq!((sweeps, rays), (5, 1), "three spherecasts, a capsulecast and a boxcast are five sweeps");
        assert!(ms >= 0.0 && ms.is_finite(), "sweepMs reads {ms}");
    }

    /// `input.simulate{ touch = id, at = {x, y} }` queues a finger for the
    /// driver: down at a point, or lifted where it is; a finger going down
    /// with nowhere to go, or an `at` with no finger, is refused by name.
    #[test]
    fn a_simulated_touch_is_queued_and_a_malformed_one_refused() {
        use crate::SimulatedInput as Sim;
        let host = ScriptHost::new();
        host.lua
            .load("input.simulate{ touch = 3, at = {10, 20} } input.simulate{ touch = 3, at = vec2(12, 21) } input.simulate{ touch = 3, down = false }")
            .exec()
            .unwrap();
        assert_eq!(
            host.take_simulated_input(),
            vec![Sim::Touch(3, Some((10.0, 20.0)), true), Sim::Touch(3, Some((12.0, 21.0)), true), Sim::Touch(3, None, false)]
        );
        for (bad, says) in [
            ("input.simulate{ touch = 1 }", "needs `at"),
            ("input.simulate{ touch = -1, at = {0, 0} }", "whole number"),
            ("input.simulate{ touch = 1.5, at = {0, 0} }", "whole number"),
            ("input.simulate{ at = {0, 0} }", "name the finger"),
            ("input.simulate{ touch = 1, at = \"here\" }", "is a point"),
        ] {
            let e = host.lua.load(bad).exec().expect_err(bad).to_string();
            assert!(e.contains(says), "{bad}: {e}");
        }
        assert!(host.take_simulated_input().is_empty(), "a refused call queues nothing");
    }

    /// `input.startTextInput()` holds until `input.stopTextInput()`: the
    /// driver reads it every frame (`text_input_wanted`) to bring an
    /// on-screen keyboard up, and a script can ask where it stands.
    #[test]
    fn text_input_is_wanted_from_start_to_stop() {
        let host = ScriptHost::new();
        assert!(!host.text_input_wanted(), "nothing wanted before a script asks");
        host.lua.load("input.startTextInput()").exec().unwrap();
        assert!(host.text_input_wanted());
        assert!(host.text_input_wanted(), "a state, not a one-frame request");
        let on: bool = host.lua.load("return input.isTextInput()").eval().unwrap();
        assert!(on);
        host.lua.load("input.stopTextInput()").exec().unwrap();
        assert!(!host.text_input_wanted());
        let on: bool = host.lua.load("return input.isTextInput()").eval().unwrap();
        assert!(!on);
    }

    /// The SDF field's slots read as one table each: what holds a slot, the
    /// ceiling, and what the ceiling left out.
    #[test]
    fn field_slot_counts_read_as_tables_with_their_ceilings() {
        let host = ScriptHost::new();
        host.profile().borrow_mut().enable(true);
        let mut c = host.profile().borrow().counts();
        c.field_volumes_terrain = 1;
        c.field_volumes_shadow_only = 3;
        c.field_volumes_dropped = 2;
        c.blobs = 16;
        c.blobs_dropped = 1;
        c.field_shapes = 1;
        host.profile().borrow_mut().set_counts(c);
        let read: (i64, i64, i64, i64, i64, i64, i64, i64, i64, i64) = host
            .lua
            .load(
                "local c = perf.counts()
                 local v, b, s = c.fieldVolumes, c.blobs, c.fieldShapes
                 return v.terrain, v.shadowOnly, v.max, v.dropped, b.used, b.max, b.dropped, s.used, s.max, s.dropped",
            )
            .eval()
            .unwrap();
        assert_eq!(read, (1, 3, 32, 2, 16, 16, 1, 1, 4, 0));
    }

    #[test]
    fn resolve_script_path_supports_nested_script_folders() {
        let dir = std::env::temp_dir().join(format!("floptle-host-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts/fighterScripts")).unwrap();
        floptle_vfs::write(dir.join("scripts/fighterScripts/attack.lua"), "return {}\n").unwrap();

        let path = resolve_script_path(&dir.join("scripts"), &[], "fighterScripts/attack");
        assert_eq!(path, dir.join("scripts/fighterScripts/attack.lua"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A world with one scripted node named `kind`, so a test can run one
    /// script file through the real `run` pass.
    fn world_with_script(kind: &str) -> World {
        let mut world = World::default();
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform::IDENTITY);
        world.insert(e, floptle_core::Name(kind.into()));
        world.insert(
            e,
            floptle_core::Scripts(vec![floptle_core::ScriptInst {
                kind: kind.into(),
                enabled: true,
                params: Vec::new(),
                refs: Vec::new(),
                strs: Vec::new(),
                pinned_bools: None,
            }]),
        );
        world
    }

    /// **A script's frame is its own.** `draw.setFrame(node)` marks the
    /// shapes the setting script queues after it, until it sets nil; another
    /// script's shapes in the same frame stay in world space.
    #[test]
    fn a_draw_frame_is_the_setting_scripts_alone() {
        let dir = std::env::temp_dir().join(format!("floptle-draw-frame-host-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("framed.lua"),
            "function update(node, dt)\n  draw.setFrame(node)\n  draw.line(0,0,0, 1,0,0, 0,1,0)\n  draw.tri(0,0,0, 1,0,0, 0,1,0, 0,1,0)\nend\n",
        )
        .unwrap();
        std::fs::write(dir.join("plain.lua"), "function update(node, dt)\n  draw.line(0,0,0, 1,0,0, 1,0,0)\nend\n").unwrap();
        let mut world = world_with_script("framed");
        let other = world.spawn();
        world.insert(other, floptle_core::transform::Transform::IDENTITY);
        world.insert(
            other,
            floptle_core::Scripts(vec![floptle_core::ScriptInst {
                kind: "plain".into(),
                enabled: true,
                params: Vec::new(),
                refs: Vec::new(),
                strs: Vec::new(),
                pinned_bools: None,
            }]),
        );
        let framed_node = world.query::<floptle_core::Name>().find(|(_, n)| n.0 == "framed").unwrap().0.index();
        let mut host = ScriptHost::new();
        host.set_playing(true);
        for _ in 0..2 {
            host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
        }
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let lines = host.take_draw_lines();
        let green: Vec<_> = lines.iter().filter(|l| l.color[1] == 1.0).collect();
        let red: Vec<_> = lines.iter().filter(|l| l.color[0] == 1.0).collect();
        assert!(!green.is_empty() && green.iter().all(|l| l.frame == Some(framed_node)), "the framed script's line: {green:?}");
        assert!(!red.is_empty() && red.iter().all(|l| l.frame.is_none()), "another script's line took its frame: {red:?}");
        assert!(host.take_draw_tris().iter().all(|t| t.frame == Some(framed_node)), "a triangle left the frame");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`node:uiRect()` is `nil` until something has laid the element out**
    /// — not `0, 0, 0, 0`, which under `floptle run` (no
    /// surface, so nothing ever lays out) is a measurement a script cannot
    /// tell from a real one. The reference always said nil; this makes it so,
    /// and the same call answers the real rect once one is published.
    #[test]
    fn ui_rect_is_nil_rather_than_four_zeros_until_the_element_is_laid_out() {
        let dir = std::env::temp_dir().join(format!("floptle-uirect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/probe.lua"),
            "function update(node, dt)\n\
             \x20 local x, y, w, h = node:uiRect()\n\
             \x20 if x == nil then print('nil') else print(x .. ',' .. y .. ',' .. w .. ',' .. h) end\n\
             \x20 print(select('#', node:uiRect()))\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("probe");
        let e = world.query::<floptle_core::Name>().map(|(e, _)| e).next().unwrap();
        let mut host = ScriptHost::new();
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert_eq!(said, ["nil", "0"], "an unlaid-out element answered something: {said:?}");

        host.set_ui_rects(HashMap::from([(e.index(), [12.0, 34.0, 100.0, 50.0])]));
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 1.0 / 60.0);
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert_eq!(said, ["12,34,100,50", "4"], "{said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`assets.*` stays inside the project.** `getFile("../project.ron")` is
    /// `nil` and one Console line naming the rule; `getContents("../..")` is
    /// an empty list and the same line. The project's own files still answer.
    #[test]
    fn assets_refuse_to_leave_the_project_and_say_which_rule() {
        let dir = std::env::temp_dir().join(format!("floptle-assets-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        floptle_vfs::create_dir_all(root.join("scripts")).unwrap();
        floptle_vfs::create_dir_all(root.join("models")).unwrap();
        floptle_vfs::write(root.join("models/a.glb"), "").unwrap();
        floptle_vfs::write(dir.join("secret.txt"), "outside").unwrap();
        let abs_secret = dir.join("secret.txt").to_string_lossy().to_string();
        floptle_vfs::write(
            root.join("scripts/lister.lua"),
            format!(
                "function start()\n\
                 \x20 print('up=' .. tostring(assets.getFile('../secret.txt')))\n\
                 \x20 print('abs=' .. tostring(assets.getFile({abs_secret:?})))\n\
                 \x20 print('in=' .. tostring(assets.getFile('models/a.glb') ~= nil))\n\
                 \x20 print('upn=' .. #assets.getContents('../..'))\n\
                 \x20 print('absn=' .. #assets.getContents('/'))\n\
                 \x20 print('inn=' .. #assets.getContents('models'))\n\
                 end\n"
            ),
        )
        .unwrap();
        let mut world = world_with_script("lister");
        let mut host = ScriptHost::new();
        host.set_project_root(root.clone());
        host.set_playing(true);
        host.run(&mut world, &root.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        let joined = said.join("\n");
        for want in ["up=nil", "abs=nil", "in=true", "upn=0", "absn=0", "inn=1"] {
            assert!(said.iter().any(|m| m == want), "missing {want} in:\n{joined}");
        }
        let rule = said.iter().filter(|m| m.contains("stays inside it")).count();
        assert_eq!(rule, 4, "one line per refused call, naming the rule:\n{joined}");
        assert!(joined.contains("assets.getFile(\"../secret.txt\")"), "{joined}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A data file round-trips through `assets.writeJson` / `readJson`.** A
    /// chart written by one script — into a folder that did not exist — is
    /// read back by another with its numbers, strings, nested tables and
    /// Lists intact (an empty list stays `[]`, and a decoded list is still
    /// tagged as one). `readText` sees the same bytes, and `pretty` indents.
    #[test]
    fn a_json_file_written_by_a_script_reads_back_whole() {
        let dir = std::env::temp_dir().join(format!("floptle-assets-json-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        floptle_vfs::create_dir_all(root.join("scripts")).unwrap();
        floptle_vfs::write(
            root.join("scripts/writer.lua"),
            "function start()\n\
             \x20 local chart = { bpm = 174.5, title = \"Neon\", notes = { {t = 0.5, lane = 2}, {t = 1, lane = 4} }, tags = json.array{} }\n\
             \x20 local ok, err = assets.writeJson('charts/neon.json', chart)\n\
             \x20 print('ok=' .. tostring(ok) .. ' err=' .. tostring(err))\n\
             \x20 local ok2 = assets.writeJson('charts/pretty.json', chart, { pretty = true })\n\
             \x20 print('ok2=' .. tostring(ok2))\n\
             end\n",
        )
        .unwrap();
        floptle_vfs::write(
            root.join("scripts/reader.lua"),
            "function start()\n\
             \x20 local c, err = assets.readJson('charts/neon.json')\n\
             \x20 print('err=' .. tostring(err))\n\
             \x20 print('bpm=' .. c.bpm .. ' title=' .. c.title .. ' n=' .. #c.notes .. ' lane=' .. c.notes[2].lane)\n\
             \x20 print('tags=' .. tostring(json.isArray(c.tags)) .. ' notes=' .. tostring(json.isArray(c.notes)))\n\
             \x20 local raw = assets.readText('charts/neon.json')\n\
             \x20 print('raw=' .. raw)\n\
             \x20 local p = assets.readText('charts/pretty.json')\n\
             \x20 print('indented=' .. tostring(p:find('\\n  ') ~= nil))\n\
             end\n",
        )
        .unwrap();
        let run = |kind: &str| -> Vec<String> {
            let mut world = world_with_script(kind);
            let mut host = ScriptHost::new();
            host.set_project_root(root.clone());
            host.set_playing(true);
            host.run(&mut world, &root.join("scripts"), 1.0 / 60.0, 0.0);
            assert!(host.errors().is_empty(), "{kind}: {:?}", host.errors());
            host.drain_logs().into_iter().map(|l| l.msg).collect()
        };
        let said = run("writer");
        assert_eq!(said, ["ok=true err=nil", "ok2=true"], "{said:?}");
        assert!(root.join("charts/neon.json").is_file(), "the folder was created on the way");

        let said = run("reader");
        let joined = said.join("\n");
        for want in [
            "err=nil",
            "bpm=174.5 title=Neon n=2 lane=4",
            "tags=true notes=true",
            "raw={\"bpm\":174.5,\"notes\":[{\"lane\":2,\"t\":0.5},{\"lane\":4,\"t\":1}],\"tags\":[],\"title\":\"Neon\"}",
            "indented=true",
        ] {
            assert!(said.iter().any(|m| m == want), "missing {want} in:\n{joined}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **Two handles to one node are equal**, however each was got: the own
    /// `node`, and two separate lookups. A handle to another node is not.
    #[test]
    fn two_handles_to_one_node_compare_equal() {
        let dir = std::env::temp_dir().join(format!("floptle-node-eq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/eqtest.lua"),
            "function start(node)\n\
             \x20 local a, b = find('eqtest'), find('eqtest')\n\
             \x20 print('lookups=' .. tostring(a == b) .. ' own=' .. tostring(node == a) .. ' ne=' .. tostring(a ~= b))\n\
             \x20 print('other=' .. tostring(node == { __id = node.id + 1 }) .. ' plain=' .. tostring(node == {}))\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("eqtest");
        let mut host = ScriptHost::new();
        host.set_project_root(dir.clone());
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert_eq!(said, ["lookups=true own=true ne=false", "other=false plain=false"], "{said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **Large player data has a home with no slot cap.** A save slot stops
    /// at 4 MB and says where big data goes; a 20 MB `user://` file stores and
    /// reads back byte for byte, and a write that cannot finish leaves the
    /// file the player had.
    #[test]
    fn a_twenty_megabyte_player_file_stores_and_reads_back_and_a_failed_write_keeps_the_old_one() {
        let dir = std::env::temp_dir().join(format!("floptle-user-blob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/player.lua"),
            "function start()\n\
             \x20 local blob = string.rep('\\0\\1\\2\\255', 5 * 1024 * 1024)\n\
             \x20 print('w=' .. tostring(assets.writeBytes('user://crafts/big.bin', blob)))\n\
             \x20 local back = assets.readBytes('user://crafts/big.bin')\n\
             \x20 print('same=' .. tostring(back == blob) .. ' len=' .. #back)\n\
             \x20 local ok, err = pcall(save.set, 'craft', blob)\n\
             \x20 print('slot=' .. tostring(ok) .. ' ' .. tostring(err))\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("player");
        let mut host = ScriptHost::new();
        host.set_project_root(dir.clone());
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        let joined = said.join("\n");
        assert!(said.iter().any(|m| m == "w=true"), "{joined}");
        assert!(said.iter().any(|m| m == &format!("same=true len={}", 20 * 1024 * 1024)), "{joined}");
        assert!(
            said.iter().any(|m| m.starts_with("slot=false") && m.contains("user://")),
            "the slot cap did not name where big data goes: {joined}"
        );

        // The next write cannot finish (its hidden sibling's name is taken, as
        // a full disk would refuse it): it answers false and the file stays.
        let file = dir.join("save/user/crafts/big.bin");
        std::fs::create_dir_all(dir.join("save/user/crafts/.big.bin.tmp")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/player.lua"),
            "function start()\n\
             \x20 local ok, err = assets.writeBytes('user://crafts/big.bin', 'cut off')\n\
             \x20 print('again=' .. tostring(ok))\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("player");
        let mut host = ScriptHost::new();
        host.set_project_root(dir.clone());
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert!(said.iter().any(|m| m == "again=false"), "{}", said.join("\n"));
        assert_eq!(std::fs::metadata(&file).unwrap().len(), 20 * 1024 * 1024, "a failed write cut the player's file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A file can be written off the frame.** `{ async = true }` hands the
    /// bytes to a writer thread and answers at once; the callback comes on a
    /// later frame, never the one that asked. A read of the file before then
    /// reads what was asked to be written, and a write that fails tells its
    /// callback why. Written on the frame, the flush to the disk cost a game
    /// caching terrain 918 ms in one frame.
    #[test]
    fn a_file_written_off_the_frame_answers_later_and_reads_back_at_once() {
        let dir = std::env::temp_dir().join(format!("floptle-async-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/player.lua"),
            "local frame = 0\n\
             function start()\n\
             \x20 local blob = string.rep('\\0\\1\\2\\255', 768 * 1024)\n\
             \x20 local ok = assets.writeBytes('user://cache/lod.bin', blob, { async = true }, function(ok, err)\n\
             \x20   print('cb=' .. tostring(ok) .. ' frame=' .. frame)\n\
             \x20 end)\n\
             \x20 print('queued=' .. tostring(ok))\n\
             \x20 print('read=' .. tostring(assets.readBytes('user://cache/lod.bin') == blob))\n\
             \x20 assets.writeJson('user://cache/s.json', { a = 1 }, function(ok) print('json=' .. tostring(ok)) end)\n\
             end\n\
             function update() frame = frame + 1 end\n",
        )
        .unwrap();
        let mut world = world_with_script("player");
        let mut host = ScriptHost::new();
        host.set_project_root(dir.clone());
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let first: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert!(first.iter().any(|m| m == "queued=true"), "{first:?}");
        assert!(first.iter().any(|m| m == "read=true"), "a read before the write landed did not read it: {first:?}");
        assert!(!first.iter().any(|m| m.starts_with("cb=")), "the callback ran on the frame that asked: {first:?}");
        // Later frames hear back.
        let mut heard = Vec::new();
        for i in 1..200 {
            host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, i as f32 / 60.0);
            heard.extend(host.drain_logs().into_iter().map(|l| l.msg));
            if heard.iter().any(|m| m.starts_with("cb=")) && heard.iter().any(|m| m.starts_with("json=")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(heard.iter().any(|m| m.starts_with("cb=true")), "{heard:?}");
        assert!(heard.iter().any(|m| m == "json=true"), "{heard:?}");
        assert_eq!(std::fs::read_to_string(dir.join("save/user/cache/s.json")).unwrap(), r#"{"a":1}"#);

        // A write that cannot finish (its hidden sibling's name is taken, as a
        // full disk would refuse it) tells its callback so.
        std::fs::create_dir_all(dir.join("save/user/cache/.lod.bin.tmp")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/player.lua"),
            "function start()\n\
             \x20 assets.writeBytes('user://cache/lod.bin', 'x', { async = true }, function(ok, err) print('fail=' .. tostring(ok) .. ' ' .. tostring(err)) end)\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("player");
        let mut host = ScriptHost::new();
        host.set_project_root(dir.clone());
        host.set_playing(true);
        let mut heard = Vec::new();
        for i in 0..200 {
            host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, i as f32 / 60.0);
            heard.extend(host.drain_logs().into_iter().map(|l| l.msg));
            if heard.iter().any(|m| m.starts_with("fail=")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(heard.iter().any(|m| m.starts_with("fail=false") && m.contains("assets.writeBytes")), "{heard:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A player's files live under `user://`, apart from the game's.** In
    /// development that is the project's `save/user/` (which an export leaves
    /// out); with a data root it is `<data>/user/`, and `save.*` slots move to
    /// `<data>/save/` beside it. Bytes survive the trip untouched, a listing
    /// names what the reads take, and only the player's files can be removed.
    #[test]
    fn a_players_files_live_under_user_and_follow_the_data_root() {
        let dir = std::env::temp_dir().join(format!("floptle-user-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        let data = dir.join("data");
        floptle_vfs::create_dir_all(root.join("scripts")).unwrap();
        floptle_vfs::write(
            root.join("scripts/player.lua"),
            "function start()\n\
             \x20 local blob = '\\0\\255\\1png' .. string.rep('\\200', 3)\n\
             \x20 print('w=' .. tostring(assets.writeBytes('user://levels/a.lvl', blob)))\n\
             \x20 local back = assets.readBytes('user://levels/a.lvl')\n\
             \x20 print('same=' .. tostring(back == blob) .. ' len=' .. #back)\n\
             \x20 local list = assets.getContents('user://levels')\n\
             \x20 print('list=' .. table.concat(list, ','))\n\
             \x20 local ok, err = assets.remove('levels/shipped.lvl')\n\
             \x20 print('rmGame=' .. tostring(ok))\n\
             \x20 print('rm=' .. tostring(assets.remove('user://levels/a.lvl')))\n\
             \x20 print('gone=' .. tostring(assets.readBytes('user://levels/a.lvl') == nil))\n\
             \x20 assets.writeText('user://keep.txt', 'mine')\n\
             \x20 print('esc=' .. tostring(assets.writeText('user://../x.txt', 'no')))\n\
             \x20 save.set('best', 12)\n\
             \x20 print('path=' .. tostring(app.dataPath() ~= nil))\n\
             end\n",
        )
        .unwrap();
        floptle_vfs::create_dir_all(root.join("levels")).unwrap();
        floptle_vfs::write(root.join("levels/shipped.lvl"), "game").unwrap();
        let run = |data_root: Option<std::path::PathBuf>| -> Vec<String> {
            let mut world = world_with_script("player");
            let mut host = ScriptHost::new();
            host.set_project_root(root.clone());
            host.set_data_root(data_root);
            host.set_playing(true);
            host.run(&mut world, &root.join("scripts"), 1.0 / 60.0, 0.0);
            assert!(host.errors().is_empty(), "{:?}", host.errors());
            host.flush_save_and_wait();
            host.drain_logs().into_iter().map(|l| l.msg).collect()
        };
        let want = [
            "w=true",
            "same=true len=9",
            "list=user://levels/a.lvl",
            "rmGame=false",
            "rm=true",
            "gone=true",
            "esc=false",
            "path=true",
        ];
        let said = run(None);
        for w in want {
            assert!(said.iter().any(|m| m == w), "missing {w} in:\n{}", said.join("\n"));
        }
        assert!(root.join("save/user/keep.txt").is_file(), "user:// is the project's save/user in development");
        assert!(root.join("save/main.ron").is_file());
        assert!(root.join("levels/shipped.lvl").is_file(), "a game file was removed");

        let said = run(Some(data.clone()));
        for w in want {
            assert!(said.iter().any(|m| m == w), "with a data root, missing {w} in:\n{}", said.join("\n"));
        }
        assert!(data.join("user/keep.txt").is_file(), "user:// did not follow the data root");
        assert!(data.join("save/main.ron").is_file(), "save.* did not follow the data root");
        assert!(!dir.join("x.txt").exists() && !data.join("x.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A read or write that cannot be done answers `nil, why` and one
    /// Console line** — never a raise, never a silent nil. Four ways: a path
    /// out of the project (read and write), a file that is not there, a file
    /// that is not text, and a file that is not JSON. The writes that were
    /// refused left nothing behind.
    #[test]
    fn a_data_file_that_cannot_be_read_or_written_says_why() {
        let dir = std::env::temp_dir().join(format!("floptle-assets-json-no-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        floptle_vfs::create_dir_all(root.join("scripts")).unwrap();
        floptle_vfs::create_dir_all(root.join("data")).unwrap();
        floptle_vfs::write(root.join("data/blob.bin"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
        floptle_vfs::write(root.join("data/broken.json"), "{ \"bpm\": ").unwrap();
        floptle_vfs::write(
            root.join("scripts/prober.lua"),
            "function start()\n\
             \x20 local v, e = assets.readText('../secret.txt')   print('up=' .. tostring(v) .. '|' .. e)\n\
             \x20 local v, e = assets.readJson('data/nope.json')  print('missing=' .. tostring(v) .. '|' .. e)\n\
             \x20 local v, e = assets.readText('data/blob.bin')   print('bin=' .. tostring(v) .. '|' .. e)\n\
             \x20 local v, e = assets.readJson('data/broken.json') print('broken=' .. tostring(v) .. '|' .. e)\n\
             \x20 local ok, e = assets.writeText('../escape.txt', 'x') print('wup=' .. tostring(ok) .. '|' .. e)\n\
             \x20 local ok, e = assets.writeJson('/tmp/escape.json', {}) print('wabs=' .. tostring(ok) .. '|' .. e)\n\
             \x20 local ok, e = assets.writeText('data', 'x') print('wdir=' .. tostring(ok) .. '|' .. e)\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("prober");
        let mut host = ScriptHost::new();
        host.set_project_root(root.clone());
        host.set_playing(true);
        host.run(&mut world, &root.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        let joined = said.join("\n");
        let line = |tag: &str| -> String {
            said.iter().find(|m| m.starts_with(tag)).unwrap_or_else(|| panic!("no {tag} in:\n{joined}")).clone()
        };
        assert!(line("up=").starts_with("up=nil|assets.readText(\"../secret.txt\"): a path is relative"), "{joined}");
        assert!(line("missing=").starts_with("missing=nil|assets.readJson(\"data/nope.json\"): no such file"), "{joined}");
        assert!(line("bin=").starts_with("bin=nil|assets.readText(\"data/blob.bin\"): not UTF-8"), "{joined}");
        assert!(line("broken=").starts_with("broken=nil|assets.readJson(\"data/broken.json\"): not valid JSON"), "{joined}");
        assert!(line("wup=").starts_with("wup=false|assets.writeText(\"../escape.txt\"): a path is relative"), "{joined}");
        assert!(line("wabs=").starts_with("wabs=false|assets.writeJson(\"/tmp/escape.json\"): a path is relative"), "{joined}");
        assert!(line("wdir=").starts_with("wdir=false|assets.writeText(\"data\"): that is a folder"), "{joined}");
        // Each refusal was also a Console line of its own (the script's print
        // is the other seven), so a shrugged-off failure is still visible.
        let warned = said.iter().filter(|m| m.starts_with("assets.")).count();
        assert_eq!(warned, 7, "one Console line per refusal:\n{joined}");
        assert!(!dir.join("escape.txt").exists() && !Path::new("/tmp/escape.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`getContents` stops at the cap and says so**, and a symlinked
    /// directory contributes nothing — the two halves of "a walk that cannot
    /// leave the project cannot be made to take the whole disk either".
    #[test]
    fn get_contents_is_capped_and_does_not_follow_a_symlinked_directory() {
        let dir = std::env::temp_dir().join(format!("floptle-assets-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        floptle_vfs::create_dir_all(root.join("scripts")).unwrap();
        floptle_vfs::create_dir_all(dir.join("elsewhere")).unwrap();
        for i in 0..3 {
            floptle_vfs::write(dir.join(format!("elsewhere/{i}.txt")), "").unwrap();
        }
        // Many small files, in one folder: over the cap by a margin that a
        // depth or ordering quirk could not hide.
        let many = root.join("many");
        floptle_vfs::create_dir_all(&many).unwrap();
        for i in 0..(MAX_LISTED_FILES + 500) {
            floptle_vfs::write(many.join(format!("{i:05}.bin")), "").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("elsewhere"), root.join("linked")).unwrap();
        #[cfg(not(unix))]
        floptle_vfs::create_dir_all(root.join("linked")).unwrap();
        floptle_vfs::write(
            root.join("scripts/lister.lua"),
            "function start()\n\
             \x20 print('many=' .. #assets.getContents('many'))\n\
             \x20 print('linked=' .. #assets.getContents('linked'))\n\
             \x20 print('all=' .. #assets.getContents(''))\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("lister");
        let mut host = ScriptHost::new();
        host.set_project_root(root.clone());
        host.set_playing(true);
        host.run(&mut world, &root.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        let joined = said.join("\n");
        assert!(said.iter().any(|m| m == &format!("many={MAX_LISTED_FILES}")), "{joined}");
        assert!(said.iter().any(|m| m == "linked=0"), "the link was followed:\n{joined}");
        assert!(said.iter().any(|m| m == &format!("all={MAX_LISTED_FILES}")), "{joined}");
        assert!(
            said.iter().any(|m| m.contains("stopped at") && m.contains("narrow the folder")),
            "the cap was silent:\n{joined}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`getContents` and `getFile` answer the path a scene names the file
    /// by**, relative to the project, so a listed file is one `readText` reads
    /// and one a warm keeps under the name a scene draws it with. Run from a
    /// full root and from `.`, the two spellings a project root has.
    #[test]
    fn get_contents_and_get_file_answer_project_relative_paths() {
        let dir = std::env::temp_dir().join(format!("floptle-assets-rel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::create_dir_all(dir.join("levels/deep")).unwrap();
        floptle_vfs::write(dir.join("levels/deep/one.json"), "{\"n\": 1}").unwrap();
        floptle_vfs::write(
            dir.join("scripts/lister.lua"),
            "function start()\n\
             \x20 local list = assets.getContents('levels')\n\
             \x20 print('listed=' .. tostring(list[1]))\n\
             \x20 print('file=' .. tostring(assets.getFile('levels/deep/one.json')))\n\
             \x20 print('read=' .. tostring(assets.readJson(list[1]) and assets.readJson(list[1]).n))\n\
             end\n",
        )
        .unwrap();
        // The same folder named from the working directory, as a headless
        // run started in the project names its root.
        let cwd = std::env::current_dir().unwrap();
        let up = cwd.components().count().saturating_sub(1);
        let relative: std::path::PathBuf =
            std::iter::repeat_n(std::path::Component::ParentDir.as_os_str(), up).collect::<std::path::PathBuf>().join(
                dir.strip_prefix("/").unwrap_or(&dir),
            );
        for root in [dir.clone(), relative] {
            let mut world = world_with_script("lister");
            let mut host = ScriptHost::new();
            host.set_project_root(root.clone());
            host.set_playing(true);
            host.run(&mut world, &root.join("scripts"), 1.0 / 60.0, 0.0);
            assert!(host.errors().is_empty(), "{:?}", host.errors());
            let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
            let joined = said.join("\n");
            assert!(said.iter().any(|m| m == "listed=levels/deep/one.json"), "root {root:?}:\n{joined}");
            assert!(said.iter().any(|m| m == "file=levels/deep/one.json"), "root {root:?}:\n{joined}");
            assert!(said.iter().any(|m| m == "read=1"), "a listed file did not read, root {root:?}:\n{joined}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **Every run explains itself, not just the first one.** Pressing Play
    /// clears the Console, and every diagnostic in the host is suppressed after
    /// its first appearance — keyed by the file's generation, or by the node
    /// and the name asked for, never by the play session. Together those two
    /// facts meant the second run of an unedited project emptied the panel and
    /// then refused to refill it: a script that failed to load said so once,
    /// ever, and every run after that was silent.
    ///
    /// Three shapes at once, because they are suppressed by three different
    /// keys and one of them working proves nothing about the others: a load
    /// failure (`load_failure_reported`, keyed by generation), a `getscript`
    /// that finds nothing (`miss_warned`, keyed by node + name), and a script
    /// held back by the budget (`stopped`, which silences the script itself
    /// rather than a line).
    #[test]
    fn a_second_play_session_says_everything_the_first_one_said() {
        let dir = std::env::temp_dir().join(format!("floptle-replay-diag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        // (a) does not compile, (b) asks a node for a script it has not got,
        // (c) never returns.
        floptle_vfs::write(dir.join("scripts/wonky.lua"), "function update(  \n").unwrap();
        floptle_vfs::write(
            dir.join("scripts/asker.lua"),
            "function update(node, dt)\n  local _ = node:getscript(\"nosuch\")\nend\n",
        )
        .unwrap();
        floptle_vfs::write(
            dir.join("scripts/spinner.lua"),
            "function update(node, dt)\n  print('spun')\n  while true do end\nend\n",
        )
        .unwrap();
        let mut world = floptle_core::World::default();
        for k in ["wonky", "asker", "spinner"] {
            let e = world.spawn();
            world.insert(e, floptle_core::transform::Transform::IDENTITY);
            world.insert(e, floptle_core::Name(k.into()));
            world.insert(e, floptle_core::Scripts(vec![floptle_core::ScriptInst::new(k)]));
        }
        let scripts = dir.join("scripts");

        // What one run puts in the console — `drain_logs`, which is exactly
        // what `adopt_script_logs` moves into the panel. Deliberately not
        // `errors()`: that feeds the Scripting tab, it is re-pushed every
        // frame from the cached failure, and asserting on it passes while the
        // Console stays empty — which is the bug.
        let session = |host: &mut ScriptHost, world: &mut floptle_core::World| {
            host.set_script_budget(std::time::Duration::from_millis(50));
            host.set_playing(true);
            host.run(world, &scripts, 1.0 / 60.0, 0.0);
            host.drain_logs().into_iter().map(|l| l.msg).collect::<Vec<_>>().join("\n")
        };

        let mut host = ScriptHost::new();
        let first = session(&mut host, &mut world);
        assert!(first.contains("wonky"), "run 1 never reported the load failure:\n{first}");
        assert!(first.contains("nosuch"), "run 1 never reported the miss:\n{first}");
        assert!(first.contains("spun"), "run 1 never ran the spinner:\n{first}");
        assert!(first.contains("50 ms"), "run 1 never reported the budget:\n{first}");

        // Press Stop, then Play again, with nothing edited — exactly what
        // `toggle_play` does, and what the Console is cleared for.
        host.reset_instances();
        host.reset_diagnostics();
        let second = session(&mut host, &mut world);
        assert!(second.contains("wonky"), "run 2 swallowed the load failure:\n{second}");
        assert!(second.contains("nosuch"), "run 2 swallowed the miss:\n{second}");
        assert!(second.contains("spun"), "run 2 never ran the spinner at all:\n{second}");
        assert!(second.contains("50 ms"), "run 2 swallowed the budget:\n{second}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A loop without an exit stops the script, not the editor.** With a
    /// 50 ms budget, `while true do end` in `update` returns the frame and the
    /// error names the budget. The pass is abandoned and the script runs
    /// again next frame; after `STRIKES` overruns in a row it is `broken` and
    /// the next frame does not call it. Luau only: LuaJIT has no interrupt.
    #[test]
    fn a_script_that_runs_past_its_budget_is_stopped_and_not_called_again() {
        let dir = std::env::temp_dir().join(format!("floptle-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/spinner.lua"),
            "calls = 0\n\
             function update(node, dt)\n\
             \x20 calls = calls + 1\n\
             \x20 print('called ' .. calls)\n\
             \x20 while true do end\n\
             end\n",
        )
        .unwrap();
        floptle_vfs::write(dir.join("scripts/fine.lua"), "function update() print('fine') end\n").unwrap();
        let mut world = world_with_script("spinner");
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform::IDENTITY);
        world.insert(e, floptle_core::Name("fine".into()));
        world.insert(
            e,
            floptle_core::Scripts(vec![floptle_core::ScriptInst {
                kind: "fine".into(),
                enabled: true,
                params: Vec::new(),
                refs: Vec::new(),
                strs: Vec::new(),
                pinned_bools: None,
            }]),
        );
        let mut host = ScriptHost::new();
        host.set_script_budget(std::time::Duration::from_millis(50));
        host.set_playing(true);
        let strikes = crate::budget::STRIKES;
        for n in 1..=strikes {
            let t0 = std::time::Instant::now();
            host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, n as f32 / 60.0);
            let took = t0.elapsed();
            assert!(took < std::time::Duration::from_secs(1), "the frame did not come back: {took:?}");
            let errors = host.errors().join("\n");
            assert!(errors.contains("ran for more than 50 ms"), "the budget is not named:\n{errors}");
            let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
            assert!(said.iter().any(|m| *m == format!("called {n}")), "overrun {n} was not called: {said:?}");
            if n < strikes {
                assert!(errors.contains("runs again next frame"), "{errors}");
                assert!(!host.broken.borrow().contains("spinner"), "stopped after {n} overruns");
            }
        }
        let errors = host.errors().join("\n");
        assert!(errors.contains("stopped until it is edited"), "{errors}");
        assert!(host.broken.borrow().contains("spinner"), "the script did not join `broken`");

        // The next frame: the spinner is not called; everything else is.
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 1.0);
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert!(!said.iter().any(|m| m.starts_with("called")), "the stopped script ran again: {said:?}");
        assert!(said.iter().any(|m| m == "fine"), "a healthy script was stopped too: {said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **One slow pass does not end a script.** A script that overruns its
    /// budget once and then returns quickly is still running ten frames
    /// later, and one that overruns every other frame is never stopped: only
    /// overruns in a row count.
    #[test]
    fn a_script_that_overran_once_keeps_running() {
        let dir = std::env::temp_dir().join(format!("floptle-budget-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        // Overruns on frames 1, 3, 5, … up to 2 × STRIKES, never twice in a row.
        floptle_vfs::write(
            dir.join("scripts/spinner.lua"),
            format!(
                "calls = 0\n\
                 function update(node, dt)\n\
                 \x20 calls = calls + 1\n\
                 \x20 print('called ' .. calls)\n\
                 \x20 if calls % 2 == 1 and calls < {} then while true do end end\n\
                 end\n",
                2 * crate::budget::STRIKES
            ),
        )
        .unwrap();
        let mut world = world_with_script("spinner");
        let mut host = ScriptHost::new();
        host.set_script_budget(std::time::Duration::from_millis(30));
        host.set_playing(true);
        let frames = 2 * crate::budget::STRIKES + 10;
        let mut last = String::new();
        let mut overruns = 0;
        for n in 1..=frames {
            host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, n as f32 / 60.0);
            overruns += host.errors().iter().filter(|e| e.contains("ran for more than")).count();
            for l in host.drain_logs() {
                if l.msg.starts_with("called") {
                    last = l.msg;
                }
            }
        }
        assert_eq!(overruns as u32, crate::budget::STRIKES, "the overruns did not happen");
        assert_eq!(last, format!("called {frames}"), "the script stopped running");
        assert!(!host.broken.borrow().contains("spinner"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A script that eats memory fails in its own call, and the host goes
    /// on.** The failure is Luau's "not enough memory"; the next script runs.
    #[test]
    fn a_script_that_exhausts_memory_errors_and_the_host_is_still_usable() {
        let dir = std::env::temp_dir().join(format!("floptle-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/hog.lua"),
            "function start()\n\
             \x20 local t = {}\n\
             \x20 -- Distinct strings: Luau interns equal ones, so a loop of\n\
             \x20 -- identical reps costs one megabyte total and never fills anything.\n\
             \x20 while true do t[#t + 1] = string.rep('x', 1000000) .. #t end\n\
             end\n",
        )
        .unwrap();
        floptle_vfs::write(dir.join("scripts/after.lua"), "function update() print('still here') end\n").unwrap();
        let mut world = world_with_script("hog");
        let mut host = ScriptHost::new();
        host.profile().borrow_mut().enable(true);
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        let errors = host.errors().join("\n");
        assert!(errors.to_lowercase().contains("not enough memory"), "the limit is not named:\n{errors}");
        // The collection after it is named, so the frame says what it paid for.
        host.profile().borrow_mut().end_frame();
        let parts = host.profile().borrow().last_parts().to_vec();
        assert!(parts.iter().any(|(p, _)| *p == "scriptOutOfMemory"), "the collection was not named: {parts:?}");
        // Afterwards: a fresh script on a fresh node runs and prints.
        let mut world = world_with_script("after");
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert!(said.iter().any(|m| m == "still here"), "the host was not usable after: {said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **The Console keeps a thousand script lines a frame and counts the
    /// rest.** A `print` in a loop is the other way to eat memory, and the
    /// summary line says how many were dropped rather than pretending the
    /// script went quiet.
    #[test]
    fn a_print_storm_is_capped_per_frame_and_the_count_is_reported() {
        let dir = std::env::temp_dir().join(format!("floptle-printcap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/noisy.lua"),
            "function update()\n\
             \x20 for i = 1, 5000 do print('line ' .. i) end\n\
             \x20 for i = 1, 10 do log('logged ' .. i) end\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("noisy");
        let mut host = ScriptHost::new();
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert_eq!(said.len(), MAX_CONSOLE_LINES_PER_FRAME + 1, "{}", said.len());
        assert_eq!(said[0], "line 1");
        let last = said.last().unwrap();
        assert!(last.starts_with("…and 4010 more line(s) this frame"), "{last}");
        // The next frame starts fresh.
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 1.0 / 60.0);
        let again: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert_eq!(again.len(), MAX_CONSOLE_LINES_PER_FRAME + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A split's callback starts the sampler's clock afresh.** The engine
    /// does an `assembly.split` after the pass, then calls back into Lua. The
    /// callback was not armed as an entry of its own, so the sampler took it
    /// for more of the pass before it and charged everything since that
    /// pass's last sample, the split's engine work included (24 ms on a
    /// 1,000-part craft), to the callback's first line. Here 20 ms of engine
    /// work sits between a sampled pass and a callback whose body is a short
    /// loop.
    #[test]
    fn a_resync_callback_starts_the_sampler_clock_afresh() {
        let mut host = ScriptHost::new();
        let mut world = World::default();
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform::IDENTITY);
        host.profile().borrow_mut().enable(true);
        // The callback, made by the pass that asks for the split.
        let f: mlua::Function = host
            .lua
            .load("return function(n)\n  local x = 0\n  for i = 1, 2000 do x = x + i end\nend\n")
            .set_name("=split_cb")
            .eval()
            .unwrap();
        let key = host.lua.create_registry_value(f).unwrap();
        {
            let _pass = host.budget.arm();
            host.lua
                .load("perf.sampleScripts(true, 0.05)\nlocal x = 0\nfor i = 1, 200000 do x = x + i end\n")
                .set_name("=pass")
                .exec()
                .unwrap();
        }
        // The split: engine work, on this thread, between the two.
        let t = floptle_core::time::Instant::now();
        while t.elapsed().as_secs_f32() < 0.02 {}
        host.call_resync_callback(&mut world, key, e.index());
        host.profile().borrow_mut().end_frame();
        let samples = host.profile().borrow_mut().take_samples();
        let cb: f32 = samples.iter().filter(|s| s.script == "split_cb").map(|s| s.ms).sum();
        assert!(samples.iter().any(|s| s.script == "pass"), "the pass was never sampled: {samples:?}");
        assert!(cb < 10.0, "the callback was charged {cb:.2} ms for a short loop after 20 ms of engine work: {samples:?}");
    }

    /// **Each script the pass is handed to starts the sampler's clock
    /// afresh.** The engine's work between two hooks of one pass (stamps,
    /// the scene mirror, a tick's timers) was charged to the first line the
    /// next script ran: the first line of a `fixedUpdate` most visibly. Here
    /// 20 ms of engine work sits between a sampled hook and a short one in
    /// the same armed pass.
    #[test]
    fn each_script_handed_the_pass_starts_the_sampler_clock_afresh() {
        let host = ScriptHost::new();
        host.profile().borrow_mut().enable(true);
        let first: mlua::Function = host
            .lua
            .load("return function()\n  perf.sampleScripts(true, 0.05)\n  local x = 0\n  for i = 1, 200000 do x = x + i end\nend\n")
            .set_name("=first")
            .eval()
            .unwrap();
        let next: mlua::Function = host
            .lua
            .load("return function()\n  local x = 0\n  for i = 1, 2000 do x = x + i end\nend\n")
            .set_name("=next")
            .eval()
            .unwrap();
        {
            let _pass = host.budget.arm();
            first.call::<()>(()).unwrap();
            let t = floptle_core::time::Instant::now();
            while t.elapsed().as_secs_f32() < 0.02 {}
            host.budget.restart();
            next.call::<()>(()).unwrap();
        }
        host.profile().borrow_mut().end_frame();
        let samples = host.profile().borrow_mut().take_samples();
        let charged: f32 = samples.iter().filter(|s| s.script == "next").map(|s| s.ms).sum();
        assert!(samples.iter().any(|s| s.script == "first"), "the first hook was never sampled: {samples:?}");
        assert!(charged < 10.0, "the next hook was charged {charged:.2} ms for a short loop after 20 ms of engine work");
    }

    /// **The engine's check of a kept `node` table is no script's line.** A
    /// crowd whose hooks were handed their `node` tables is checked every
    /// pass without a hook; that check is a little Lua of the engine's own,
    /// and the sampler named it the hottest line of a game.
    #[test]
    fn the_engines_node_table_check_is_never_a_sampled_line() {
        let dir = std::env::temp_dir().join(format!("floptle-sampler-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::tests::write_script(&dir, "starter", "function start(node) node.x = node.x + 0 end\n");
        crate::tests::write_script(
            &dir,
            "busy",
            "function update(node, dt) local x = 0 for i = 1, 3000 do x = x + i end end\n",
        );
        let mut world = World::default();
        for i in 0..200 {
            let e = world.spawn();
            world.insert(e, floptle_core::transform::Transform::IDENTITY);
            world.insert(e, Scripts(vec![floptle_core::ScriptInst::new(if i % 10 == 0 { "busy" } else { "starter" })]));
        }
        let mut host = ScriptHost::new();
        host.profile().borrow_mut().enable(true);
        host.profile().borrow_mut().set_sampling(Some(0.01));
        host.sampler.set(Some(0.01));
        for f in 0..20 {
            host.run(&mut world, &dir, 1.0 / 60.0, f as f32 / 60.0);
            host.run_fixed(&mut world, 1.0 / 60.0, f as f32 / 60.0);
            host.run_late(&mut world, 1.0 / 60.0, f as f32 / 60.0);
            host.profile().borrow_mut().end_frame();
        }
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let samples = host.profile().borrow_mut().take_samples();
        assert!(samples.iter().any(|s| s.script == "busy"), "nothing was sampled: {samples:?}");
        let stamp: Vec<_> = samples.iter().filter(|s| s.script.contains("stamp_unchanged")).collect();
        assert!(stamp.is_empty(), "the engine's check was charged as a line: {stamp:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`terrain.saveDir` is a directory the engine writes into**, so it is
    /// held to the same rule as `deleteSaveDir`: relative, inside, no `..`.
    #[test]
    fn terrain_save_dir_cannot_point_outside_the_project() {
        let dir = std::env::temp_dir().join(format!("floptle-savedir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/saver.lua"),
            "function start()\n\
             \x20 for _, p in ipairs({'/tmp/x', '../x', 'saves/../../x', 'C:\\\\x'}) do\n\
             \x20   local ok, why = pcall(terrain.saveDir, p)\n\
             \x20   print(p .. ' ok=' .. tostring(ok) .. ' dir=' .. tostring(terrain.saveDir()))\n\
             \x20 end\n\
             \x20 terrain.saveDir('saves/slot1/terrain')\n\
             \x20 print('in=' .. tostring(terrain.saveDir()))\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("saver");
        let mut host = ScriptHost::new();
        host.set_project_root(dir.clone());
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        let joined = said.join("\n");
        for p in ["/tmp/x", "../x", "saves/../../x", "C:\\x"] {
            assert!(said.iter().any(|m| m == &format!("{p} ok=false dir=nil")), "{p}:\n{joined}");
        }
        assert!(said.iter().any(|m| m == "in=saves/slot1/terrain"), "{joined}");
        assert_eq!(host.terrain_save_dir().as_deref(), Some("saves/slot1/terrain"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A script name on a node cannot climb out of `scripts/`.** A scene
    /// file is data somebody else may have written, and `../../x` as a script
    /// name would run any `.lua` on the disk. It resolves to nothing instead.
    #[test]
    fn a_script_name_that_leaves_the_scripts_folder_resolves_to_nothing() {
        let dir = std::env::temp_dir().join(format!("floptle-host-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(dir.join("outside.lua"), "return {}\n").unwrap();
        let scripts = dir.join("scripts");
        for name in ["../outside", "../outside.lua", "/etc/hostname"] {
            let path = resolve_script_path(&scripts, &[], name);
            assert!(!floptle_vfs::exists(&path), "{name} resolved to {}", path.display());
            assert!(path.starts_with(&scripts), "{name} left scripts/: {}", path.display());
        }
        let abs = dir.join("outside").to_string_lossy().to_string();
        let path = resolve_script_path(&scripts, &[], &abs);
        assert!(!floptle_vfs::exists(&path), "an absolute name resolved: {}", path.display());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A `net.on(...)` written at file scope has to survive the build that
    /// ran it.**
    ///
    /// `ensure_instance` runs the chunk and then prunes the previous
    /// generation's registrations — and the prune matched by (entity, script),
    /// which is also what the chunk had *just* registered under. So the one
    /// form `docs/multiplayer.md` uses in every example registered itself and
    /// was deleted a few lines later, every build. Nothing failed and nothing
    /// was logged: the handler simply never fired, and only a `net.on` inside
    /// `start` worked. Watched failing here before the fix.
    #[test]
    fn a_file_scope_net_on_handler_survives_the_build_that_registered_it() {
        let dir = std::env::temp_dir().join(format!("floptle-net-on-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/greeter.lua"),
            "net.on(\"playerJoined\", function(peer) log(\"welcome \" .. peer) end)\n",
        )
        .unwrap();

        let mut world = World::default();
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform::IDENTITY);
        world.insert(e, floptle_core::Name("Greeter".into()));
        world.insert(
            e,
            floptle_core::Scripts(vec![floptle_core::ScriptInst {
                kind: "greeter".into(),
                enabled: true,
                params: Vec::new(),
                refs: Vec::new(),
                strs: Vec::new(),
                pinned_bools: None,
            }]),
        );

        let mut host = ScriptHost::new();
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "the script did not load: {:?}", host.errors());
        let _ = host.drain_logs();

        host.fire_net_event(&mut world, "playerJoined", Some(7), None);
        let said: Vec<String> = host.drain_logs().into_iter().map(|l| l.msg).collect();
        assert!(
            said.iter().any(|m| m == "welcome 7"),
            "a file-scope net.on never fired — it said {said:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `createNode` and `spawn` are queued, so neither can return a node — and
    /// returning nothing made `local n = createNode("Stain")`, which is the
    /// obvious thing to write, fail one line later as `attempt to index nil
    /// with 'position'`.
    ///
    /// A shipped game carries a comment in its own source warning its future
    /// self that "the obvious `local n = createNode(…)` reads as nil forever".
    /// A developer paid for that and wrote it down; this is the engine paying
    /// instead.
    #[test]
    fn a_queued_create_hands_back_something_that_says_why_it_is_not_a_node() {
        let dir = std::env::temp_dir().join(format!("floptle-deferred-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/maker.lua"),
            "function start()\n\
             \x20 local n = createNode(\"Stain\")\n\
             \x20 n.position = vec3(1, 2, 3)\n\
             end\n",
        )
        .unwrap();
        // A read is the quieter half — it came back nil and did nothing at all.
        floptle_vfs::write(
            dir.join("scripts/reader.lua"),
            "function start()\n\
             \x20 local b = spawn(\"bullet\")\n\
             \x20 local _ = b.vx\n\
             end\n",
        )
        .unwrap();

        let mut world = World::default();
        for kind in ["maker", "reader"] {
            let e = world.spawn();
            world.insert(e, floptle_core::transform::Transform::IDENTITY);
            world.insert(e, floptle_core::Name(kind.into()));
            world.insert(
                e,
                floptle_core::Scripts(vec![floptle_core::ScriptInst {
                    kind: kind.into(),
                    enabled: true,
                    params: Vec::new(),
                    refs: Vec::new(),
                    strs: Vec::new(),
                    pinned_bools: None,
                }]),
            );
        }

        let mut host = ScriptHost::new();
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        let errs: Vec<String> = host.errors().iter().map(|e| e.to_string()).collect();
        let said = errs.join("\n");

        for (kind, call, field) in
            [("maker", "createNode", "position"), ("reader", "spawn", "vx")]
        {
            let msg = errs
                .iter()
                .find(|e| e.contains(kind))
                .unwrap_or_else(|| panic!("{kind} raised nothing: {said}"));
            assert!(
                !msg.contains("index nil"),
                "{kind} still fails in Lua's words rather than the engine's: {msg}"
            );
            assert!(msg.contains("does not return a node"), "{kind}: {msg}");
            // The working line, handed back ready to copy — the field included,
            // because a message that says "use the callback" without showing it
            // is the doc sentence that was already there and did not land.
            assert!(
                msg.contains(&format!("function(n) n.{field} = ...")),
                "{kind} must show the form that works, with the field in it: {msg}"
            );
            assert!(msg.contains(call), "{kind} must name the call it came from: {msg}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The counter-example that once cost forty minutes, kept.
    ///
    /// `door` declares `replicated` and `barrel` does not. They sat in the same
    /// generated scene, on nodes given identical `net` blocks by the same
    /// generator, in the same session — and behaved differently with nothing
    /// distinguishing them: the barrel's first `synced` write raised
    /// `attempt to index nil with 'hx'`, which names Lua and not the cause.
    ///
    /// Both halves are asserted here because either alone passes while the
    /// other is broken: bind the diagnostic proxy to *every* script and the
    /// door stops replicating; bind it to none and the barrel is nil again.
    #[test]
    fn a_synced_touch_without_a_replicated_table_names_the_cause() {
        let dir = std::env::temp_dir().join(format!("floptle-synced-0189-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        // Declares `replicated` — the sibling that worked all along.
        floptle_vfs::write(
            dir.join("scripts/door.lua"),
            "replicated = { hx = 0 }
function update() synced.hx = synced.hx + 1 end
",
        )
        .unwrap();
        // Does not — the one whose failure named nothing.
        floptle_vfs::write(
            dir.join("scripts/barrel.lua"),
            "function update() synced.hx = 1 end
",
        )
        .unwrap();
        // …and a read is the worse half: it came back nil and failed silently.
        floptle_vfs::write(
            dir.join("scripts/mirror.lua"),
            "function update() local _ = synced.state end
",
        )
        .unwrap();

        let mut world = World::default();
        for kind in ["door", "barrel", "mirror"] {
            let e = world.spawn();
            world.insert(e, floptle_core::transform::Transform::IDENTITY);
            world.insert(e, floptle_core::Name(kind.into()));
            world.insert(
                e,
                floptle_core::Scripts(vec![floptle_core::ScriptInst {
                    kind: kind.into(),
                    enabled: true,
                    params: Vec::new(),
                    refs: Vec::new(),
                    strs: Vec::new(),
                    pinned_bools: None,
                }]),
            );
        }

        let mut host = ScriptHost::new();
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);

        let errs: Vec<String> = host.errors().iter().map(|e| e.to_string()).collect();
        let said = errs.join("\n");

        // The door replicates, exactly as before.
        assert!(
            !said.contains("door"),
            "a script that DOES declare `replicated` must be untouched by this: {said}"
        );
        assert_eq!(
            host.collect_synced().len(),
            1,
            "and it is still the one script collecting synced vars"
        );

        // The barrel's write, and the mirror's read, both name the cause.
        for kind in ["barrel", "mirror"] {
            let msg = errs
                .iter()
                .find(|e| e.contains(kind))
                .unwrap_or_else(|| panic!("{kind} raised nothing at all: {said}"));
            assert!(
                !msg.contains("index nil"),
                "{kind} still fails in Lua's words rather than the engine's: {msg}"
            );
            assert!(
                msg.contains("declares no `replicated` table"),
                "{kind} must name the cause: {msg}"
            );
            assert!(msg.contains("scripting.md"), "…and where to read about it: {msg}");
        }
        // The var that was touched is named, so the fix can be copied out.
        assert!(said.contains("hx"), "the write names its var: {said}");
        assert!(said.contains("state"), "the read names its var too: {said}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`draw.quad` queues a textured quad in the world.** The corners, colour
    /// and UV rectangle arrive as given; alpha and the UV rectangle default to 1
    /// and the whole image; the queue is drained per tick, so an idle script
    /// draws nothing; and a short argument list is a named error, not a quad
    /// with a zero corner.
    #[test]
    fn draw_quad_queues_corners_uv_and_texture_and_names_a_missing_corner() {
        let dir = std::env::temp_dir().join(format!("floptle-drawquad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/ribbon.lua"),
            "local n = 0\n\
             function update(node, dt)\n\
             \x20 n = n + 1\n\
             \x20 if n == 1 then\n\
             \x20   draw.quad('textures/VFX/SlashTrail.png',\n\
             \x20     0,1,2, 3,4,5, 6,7,8, 9,10,11,\n\
             \x20     0.5, 0.25, 1, 0.75,\n\
             \x20     0.1, 0, 0.6, 1)\n\
             \x20   draw.quad('textures/dot.png', 1,1,1, 2,2,2, 3,3,3, 4,4,4, 1, 1, 1)\n\
             \x20 elseif n == 3 then\n\
             \x20   draw.quad('textures/dot.png', 1,1,1, 2,2,2, 3,3,3, 1, 1, 1)\n\
             \x20 end\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("ribbon");
        let mut host = ScriptHost::new();
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let quads = host.take_draw_quads();
        assert_eq!(quads.len(), 2, "two quads this tick: {quads:?}");
        assert_eq!(
            quads[0],
            crate::DrawQuad {
                p: [[0.0, 1.0, 2.0], [3.0, 4.0, 5.0], [6.0, 7.0, 8.0], [9.0, 10.0, 11.0]],
                uv: [0.1, 0.0, 0.6, 1.0],
                color: [0.5, 0.25, 1.0, 0.75],
                texture: "textures/VFX/SlashTrail.png".into(),
                add: false,
                wrap: false,
                material: None,
                frame: None,
            }
        );
        assert_eq!(quads[1].color, [1.0, 1.0, 1.0, 1.0], "alpha defaults to 1");
        assert_eq!(quads[1].uv, [0.0, 0.0, 1.0, 1.0], "the UV rectangle defaults to the whole image");
        assert!(host.take_draw_quads().is_empty(), "the drain empties the queue");

        // Tick 2 draws nothing; the queue stays empty rather than replaying tick 1.
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 1.0 / 60.0);
        assert!(host.take_draw_quads().is_empty(), "an idle tick queues nothing");

        // Tick 3: eleven corner numbers, then the colour — the twelfth corner
        // number is missing and the error says which.
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 2.0 / 60.0);
        let errs = host.errors();
        assert_eq!(errs.len(), 1, "{errs:?}");
        let msg = format!("{:?}", errs[0]);
        assert!(msg.contains("draw.quad") && msg.contains("must be a number"), "{msg}");
        assert!(host.take_draw_quads().is_empty(), "a refused call queues nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A draw call's options table comes last and is read by name.**
    /// `blend = "add"` reaches the quad and the triangle, `wrap = true` the
    /// quad; a nil alpha keeps the UVs after it in their places; and a name
    /// the call does not know, or a blend it has never heard of, is an error
    /// that says so, not a quad drawn as if it were not there.
    #[test]
    fn draw_options_are_read_by_name_and_an_unknown_one_is_refused() {
        let dir = std::env::temp_dir().join(format!("floptle-drawopts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/opts.lua"),
            "local n = 0\n\
             function update(node, dt)\n\
             \x20 n = n + 1\n\
             \x20 if n == 1 then\n\
             \x20   draw.quad('a.png', 0,0,0, 1,0,0, 1,1,0, 0,1,0, 1,1,1, { blend = 'add', wrap = true })\n\
             \x20   draw.quad('a.png', 0,0,0, 1,0,0, 1,1,0, 0,1,0, 1,1,1, nil, 0,0,3,1, { blend = 'alpha' })\n\
             \x20   draw.tri(0,0,0, 1,0,0, 0,1,0, 1,0,0, { blend = 'add' })\n\
             \x20   draw.tri(0,0,0, 1,0,0, 0,1,0, 1,0,0, 0.5)\n\
             \x20 elseif n == 2 then\n\
             \x20   draw.quad('a.png', 0,0,0, 1,0,0, 1,1,0, 0,1,0, 1,1,1, { shader = 'lava.flsl' })\n\
             \x20 elseif n == 3 then\n\
             \x20   draw.tri(0,0,0, 1,0,0, 0,1,0, 1,0,0, { blend = 'glow' })\n\
             \x20 elseif n == 4 then\n\
             \x20   draw.quad('', 0,0,0, 1,0,0, 1,1,0, 0,1,0, 1,1,1, 0.5, { material = 'materials/Lava.ron' })\n\
             \x20   draw.tri(0,0,0, 1,0,0, 0,1,0, 1,1,1, { material = 'Lava', uv = { 0,0, 2,0, 0,3 } })\n\
             \x20 elseif n == 5 then\n\
             \x20   draw.quad('', 0,0,0, 1,0,0, 1,1,0, 0,1,0, 1,1,1, { material = 'Lava', blend = 'add' })\n\
             \x20 elseif n == 6 then\n\
             \x20   draw.quad('a.png', 0,0,0, 1,0,0, 1,1,0, 0,1,0, 1,1,1, { material = 'Lava' })\n\
             \x20 elseif n == 7 then\n\
             \x20   draw.tri(0,0,0, 1,0,0, 0,1,0, 1,1,1, { uv = { 0,0, 1,0, 0,1 } })\n\
             \x20 elseif n == 8 then\n\
             \x20   draw.tri(0,0,0, 1,0,0, 0,1,0, 1,1,1, { material = 'Lava', uv = { 0,0, 1,0 } })\n\
             \x20 end\n\
             end\n",
        )
        .unwrap();
        let mut world = world_with_script("opts");
        let mut host = ScriptHost::new();
        host.set_playing(true);
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let quads = host.take_draw_quads();
        assert_eq!(quads.len(), 2, "{quads:?}");
        assert!(quads[0].add && quads[0].wrap, "the options reached the quad: {:?}", quads[0]);
        assert_eq!(quads[0].color[3], 1.0, "alpha defaults to 1 before a table");
        assert!(!quads[1].add && !quads[1].wrap, "{:?}", quads[1]);
        assert_eq!(quads[1].uv, [0.0, 0.0, 3.0, 1.0], "a nil alpha moved the UVs: {:?}", quads[1]);
        let tris = host.take_draw_tris();
        assert_eq!(tris.len(), 2, "{tris:?}");
        assert!(tris[0].add, "blend = 'add' reached the triangle");
        assert!(!tris[1].add);
        assert_eq!(tris[1].color, [1.0, 0.0, 0.0, 0.5]);

        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 1.0 / 60.0);
        let msg = format!("{:?}", host.errors());
        assert!(msg.contains("no option called shader") && msg.contains("blend, wrap, material"), "{msg}");
        assert!(host.take_draw_quads().is_empty(), "a refused call queues nothing");

        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 2.0 / 60.0);
        let msg = format!("{:?}", host.errors());
        assert!(msg.contains("draw.tri: blend is") && msg.contains("glow"), "{msg}");
        assert!(host.take_draw_tris().is_empty(), "a refused call queues nothing");

        // A material reaches the quad and the triangle by the name written,
        // with the triangle's own texture coordinates.
        host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, 3.0 / 60.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let quads = host.take_draw_quads();
        assert_eq!(quads.len(), 1, "{quads:?}");
        assert_eq!(quads[0].material.as_deref(), Some("materials/Lava.ron"));
        assert_eq!(quads[0].color, [1.0, 1.0, 1.0, 0.5]);
        let tris = host.take_draw_tris();
        assert_eq!(tris.len(), 1, "{tris:?}");
        assert_eq!(tris[0].material.as_deref(), Some("Lava"));
        assert_eq!(tris[0].uv, Some([[0.0, 0.0], [2.0, 0.0], [0.0, 3.0]]));

        // What a material cannot be drawn beside is said by name.
        for (t, want) in [
            (4.0, "blend does not go with material"),
            (5.0, "for the texture, not"),
            (6.0, "uv goes with material"),
            (7.0, "uv is six numbers"),
        ] {
            host.run(&mut world, &dir.join("scripts"), 1.0 / 60.0, t / 60.0);
            let msg = format!("{:?}", host.errors());
            assert!(msg.contains(want), "{want}: {msg}");
            assert!(host.take_draw_quads().is_empty() && host.take_draw_tris().is_empty(), "a refused call queues nothing");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod pretty_tests {
    use super::*;

    #[test]
    fn prints_tables_arrays_and_strings_deeply() {
        let lua = Lua::new();
        let v: Value = lua
            .load("return {b = 2, a = 1, list = {1, 2, 3}, s = \"hi\", nested = {x = {y = true}}}")
            .eval()
            .unwrap();
        let s = pretty_value(&v, 0, &mut Vec::new());
        assert!(s.contains("a = 1"), "{s}");
        assert!(s.contains("list = {1, 2, 3}"), "short arrays inline: {s}");
        assert!(s.contains("s = \"hi\""), "nested strings quoted: {s}");
        assert!(s.contains("y = true"), "recurses: {s}");
        // Keys are sorted for stable output.
        assert!(s.find("a = 1").unwrap() < s.find("b = 2").unwrap(), "{s}");
    }

    #[test]
    fn cycles_and_depth_never_hang() {
        let lua = Lua::new();
        let cyc: Value = lua.load("local t = {}; t.me = t; return t").eval().unwrap();
        let s = pretty_value(&cyc, 0, &mut Vec::new());
        assert!(s.contains("<cycle>"), "{s}");
        let deep: Value = lua
            .load("local t = {}; local c = t; for _ = 1, 10 do c.next = {}; c = c.next end; return t")
            .eval()
            .unwrap();
        let s = pretty_value(&deep, 0, &mut Vec::new());
        assert!(s.contains("{…}"), "depth caps: {s}");
    }

    #[test]
    fn engine_handles_print_by_identity() {
        let lua = Lua::new();
        let t = lua.create_table().unwrap();
        t.raw_set("__id", 7u32).unwrap();
        t.raw_set("__comp", "RigidBody").unwrap();
        let s = pretty_value(&Value::Table(t), 0, &mut Vec::new());
        assert_eq!(s, "component \"RigidBody\" (node #7)");
        let t = lua.create_table().unwrap();
        t.raw_set("__id", 3u32).unwrap();
        let s = pretty_value(&Value::Table(t), 0, &mut Vec::new());
        assert!(s.starts_with("node #3"), "{s}");
    }
}

/// Is this endpoint the authoritative host? One place, so `net` and `voice`
/// cannot disagree about it.
fn state_is_server(state: &crate::NetState) -> bool {
    state.role == crate::NetRoleState::Server
}
