//! The cross-node / cross-script Lua reference layer: `node` and `script`
//! handle metatables (transform/body/component access, hierarchy traversal),
//! and the `find` / `findAll` / `findScript` globals.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use floptle_core::math::{EulerRot, Quat, Vec3};
use floptle_core::{Entity, Matter, ParticleSystem, RigidBody, World};
use mlua::{IntoLua, IntoLuaMulti, Lua, MultiValue, Table, Value};

use crate::env::{as_num, new_component_handle, new_node_handle, new_script_handle};
use crate::{AnimCmd, AnimInfo, Shared, VfxCmd};

/// The 1-based array every `find*` and `node:children()` answers with.
///
/// Under [`LIST_MT`], so a 0 or negative index says what it is instead of
/// handing back a `nil` that dies one call later as "attempt to index a nil
/// value" — the single most common first-hour mistake in a Lua API, because
/// every other language the caller knows counts from zero.
fn list_table(
    lua: &Lua,
    ids: &[u32],
    mut make: impl FnMut(&Lua, u32) -> mlua::Result<Table>,
) -> mlua::Result<Table> {
    let arr = lua.create_table_with_capacity(ids.len(), 0)?;
    for (i, e) in ids.iter().enumerate() {
        arr.raw_set(i + 1, make(lua, *e)?)?;
    }
    if let Ok(mt) = lua.named_registry_value::<Table>(LIST_MT) {
        arr.set_metatable(Some(mt));
    }
    Ok(arr)
}

/// Registry name of the shared list metatable — see [`list_table`].
const LIST_MT: &str = "floptle_list_mt";

/// Install [`LIST_MT`]: an `__index` that refuses a non-positive index and
/// stays out of the way otherwise.
///
/// Only `[0]` and below raise. An out-of-range positive index still reads nil,
/// because `if findTagged("enemy")[1] then` is how you ask whether there are
/// any and breaking that would trade one bad afternoon for a hundred.
fn install_list_mt(lua: &Lua) -> mlua::Result<()> {
    let mt = lua.create_table()?;
    mt.set(
        "__index",
        lua.create_function(|_, (this, key): (Table, Value)| {
            let n = match key {
                Value::Integer(n) => Some(n),
                Value::Number(n) if n.fract() == 0.0 => Some(n as mlua::Integer),
                _ => None,
            };
            if let Some(n) = n
                && n < 1
            {
                let len = this.raw_len();
                return Err(mlua::Error::runtime(format!(
                    "this list is 1-based, so [{n}] is never one of its elements — the first \
                     is [1] and the last is [#list]. It holds {len}."
                )));
            }
            Ok(Value::Nil)
        })?,
    )?;
    lua.set_named_registry_value(LIST_MT, mt)
}

/// The sentence a `findScript*` miss is reported with.
///
/// Names what the scene actually carries, because the useful half of "no such
/// script" is nearly always one line of that list.
fn no_such_kind_in_scene(call: &str, kind: &str, s: &crate::SceneMirror) -> String {
    let mut names: Vec<&str> = s.by_kind.keys().map(String::as_str).collect();
    names.sort_unstable();
    if names.is_empty() {
        return format!(
            "{call}(\"{kind}\") found nothing — no node in this scene has a script attached at \
             all."
        );
    }
    let hint = crate::opts::near_miss_hint(kind, &names);
    if hint.starts_with(" (did you mean") {
        return format!("{call}(\"{kind}\") found nothing —{}", &hint[1..]);
    }
    // No near miss: list what is there, capped — a forty-name list buries the
    // answer as surely as no list at all.
    const CAP: usize = 12;
    let more = names.len().saturating_sub(CAP);
    let shown = names.iter().take(CAP).copied().collect::<Vec<_>>().join(", ");
    let tail = if more > 0 { format!(", … (+{more} more)") } else { String::new() };
    format!(
        "{call}(\"{kind}\") found nothing — no node in this scene carries a script by that \
         name. This scene runs: {shown}{tail}."
    )
}

/// Say something to the Console **once**.
///
/// `key` is what makes it once — the call plus what it was asked for, never the
/// rendered message. A lookup that misses in `update` misses sixty times a
/// second, and a diagnostic that scrolls its own explanation off the screen is
/// worse than none; keying on the message text would let a number in the
/// sentence defeat that.
fn warn_once(
    logs: &Rc<RefCell<Vec<crate::ScriptLog>>>,
    warned: &Rc<RefCell<std::collections::HashSet<String>>>,
    key: String,
    msg: impl FnOnce() -> String,
) {
    if warned.borrow_mut().insert(key) {
        logs.borrow_mut().push(crate::ScriptLog {
            level: crate::LogLevel::Warn,
            msg: msg(),
            source: None,
        });
    }
}

/// How far up a parent chain the world composers walk before giving up. A cycle
/// in the parent map must cost a frame nothing, not hang it.
const MAX_PARENT_DEPTH: usize = 64;

/// A PostProcess node's AO mode as the number a script reads and writes:
/// 0 off, 1 screen space, 2 SDF.
fn ao_mode_number(m: floptle_core::AoMode) -> f64 {
    match m {
        floptle_core::AoMode::Off => 0.0,
        floptle_core::AoMode::ScreenSpace => 1.0,
        floptle_core::AoMode::Sdf => 2.0,
    }
}

/// The AO mode a script's number names; anything else is off.
fn ao_mode_of(v: f64) -> floptle_core::AoMode {
    match v.round() as i64 {
        1 => floptle_core::AoMode::ScreenSpace,
        2 => floptle_core::AoMode::Sdf,
        _ => floptle_core::AoMode::Off,
    }
}

/// A node's transform composed all the way up the parent chain — the same
/// composition `floptle_core::world_transform` performs, against the script
/// host's live mirror (which carries this frame's writes; the ECS does not yet).
///
/// The node whose hook is running is read through its own table (see
/// [`live_node_scope`]), so a write it made earlier in the hook — `lookAt`, a
/// yaw, a position — is in every world read in the same hook: its own axes,
/// and those of everything under it.
pub(crate) fn world_transform_of(s: &crate::SceneMirror, e: u32) -> floptle_core::Transform {
    let Some(mut w) = local_of(s, e) else { return floptle_core::Transform::IDENTITY };
    let mut cur = e;
    for _ in 0..MAX_PARENT_DEPTH {
        let Some(&up) = s.parent.get(&cur) else { break };
        let Some(ptr) = local_of(s, up) else { break };
        w = ptr.mul_transform(&w);
        cur = up;
    }
    w
}

/// The node table of the script whose hook is running, and the values it was
/// stamped with: what a world read composes for that node instead of the
/// mirror, which only takes the hook's writes once the hook has returned.
struct LiveNode {
    eid: u32,
    table: Table,
    pre: crate::env::NodePre,
}

thread_local! {
    static LIVE_NODE: std::cell::RefCell<Option<LiveNode>> = const { std::cell::RefCell::new(None) };
}

/// Puts back the node that was live before [`live_node_scope`] when dropped.
pub(crate) struct LiveNodeScope(Option<LiveNode>);

impl Drop for LiveNodeScope {
    fn drop(&mut self) {
        let prev = self.0.take();
        LIVE_NODE.with(|l| *l.borrow_mut() = prev);
    }
}

/// While the returned scope lives, node `eid`'s transform is read from its own
/// hook table `table` (stamped with `pre`), exactly as the read-back after the
/// hook will apply it: the fields the script changed, over the mirror.
///
/// Without it a script's own writes sat in its table until the hook
/// returned, and `node:lookAt(t)` followed by `node:worldForward()` answered
/// with the rotation from before the turn — a frame stale, off by the turn.
pub(crate) fn live_node_scope(eid: u32, table: Table, pre: crate::env::NodePre) -> LiveNodeScope {
    let prev = LIVE_NODE.with(|l| l.borrow_mut().replace(LiveNode { eid, table, pre }));
    LiveNodeScope(prev)
}

/// A node's local transform as a world read should see it: the mirror's, with
/// the running hook's own writes over it when it is that hook's node.
fn local_of(s: &crate::SceneMirror, e: u32) -> Option<floptle_core::Transform> {
    let mirror = s.transforms.get(&e).copied();
    LIVE_NODE.with(|l| match l.borrow().as_ref() {
        Some(live) if live.eid == e => {
            let mut t = mirror.unwrap_or(floptle_core::Transform::IDENTITY);
            match crate::env::apply_node(&live.table, &mut t, &live.pre) {
                Ok(()) => Some(t),
                Err(_) => mirror,
            }
        }
        _ => mirror,
    })
}

/// The composed world transform of `e`'s parent (identity when it has none) —
/// the frame a world position has to be brought back through to become a local
/// one.
/// Where a node's local position is in the world, through its parent as the
/// mirror has it: what a body teleport is given. A body's place in the sim
/// is a world one, and handing it the node-local position put a body under
/// a planet (a post the crew should walk into) near the world's origin while
/// its node stood on the planet.
pub(crate) fn body_world_of(s: &crate::SceneMirror, e: u32, local: glam::DVec3) -> [f64; 3] {
    let pw = parent_world_of(s, e);
    let w = pw.translation + pw.rotation.as_dquat() * (local * pw.scale.as_dvec3());
    [w.x, w.y, w.z]
}

pub(crate) fn parent_world_of(s: &crate::SceneMirror, e: u32) -> floptle_core::Transform {
    match s.parent.get(&e) {
        Some(&p) => world_transform_of(s, p),
        None => floptle_core::Transform::IDENTITY,
    }
}

/// A node's local transform as the script currently sees it: the handle's live
/// raw `x`/`y`/`z` when this is the script's own node — possibly written earlier
/// in this same hook — otherwise the mirror.
///
/// The own-node handle carries raw position fields (that is what makes
/// `node.x = node.x + 1` a plain table write), so the mirror is a frame behind
/// for the duration of a hook. Reading world space without this rule is how
/// `node.pos = p; log(node.worldX)` answers about where the node used to be.
///
/// The whole transform, not only the position: a rotation or scale written
/// this hook is as live as a position, and `node:lookAt(t)` followed by
/// `node:worldForward()` must face the target. A handle with no raw fields
/// (any other node's) reads the mirror unchanged.
fn live_local_of(s: &crate::SceneMirror, this: &Table, e: u32) -> floptle_core::Transform {
    let is_live = LIVE_NODE.with(|l| {
        l.borrow().as_ref().is_some_and(|live| live.eid == e && live.table.to_pointer() == this.to_pointer())
    });
    // The running hook's own table, or a plain handle with no fields of its
    // own (`findNode` of the script's own node among them): the node as the
    // hook has it so far.
    if is_live || matches!(this.raw_get::<Value>("x"), Ok(Value::Nil)) {
        return local_of(s, e).unwrap_or(floptle_core::Transform::IDENTITY);
    }
    let mirror = s.transforms.get(&e).copied().unwrap_or(floptle_core::Transform::IDENTITY);
    let mut t = mirror;
    // Against the mirror's own values: a field that still reads what the
    // mirror holds was not written, and keeps the mirror's exact value.
    match crate::env::apply_node(this, &mut t, &crate::env::node_pre(&mirror)) {
        Ok(()) => t,
        Err(_) => mirror,
    }
}

/// [`world_transform_of`], but honouring a handle's live local position.
pub(crate) fn world_transform_of_handle(
    s: &crate::SceneMirror,
    this: &Table,
    e: u32,
) -> floptle_core::Transform {
    parent_world_of(s, e).mul_transform(&live_local_of(s, this, e))
}

/// The rotation that turns a world direction into `e`'s parent's frame — the
/// frame a node's own yaw/pitch/roll are measured in. Rotation only: a
/// parent's scale does not change which way something points.
fn parent_rotation_inverse(s: &crate::SceneMirror, e: u32) -> glam::DQuat {
    parent_world_of(s, e).rotation.as_dquat().inverse()
}

/// A node's local rotation as the script currently sees it: the own-node
/// handle's live raw angles, else the mirror. See [`live_local_of`].
fn local_rotation_of_handle(s: &crate::SceneMirror, this: &Table, e: u32) -> Quat {
    match (this.raw_get::<f64>("yaw"), this.raw_get::<f64>("pitch"), this.raw_get::<f64>("roll")) {
        (Ok(y), Ok(p), Ok(r)) => Quat::from_euler(EulerRot::YXZ, y as f32, p as f32, r as f32),
        _ => s.transforms.get(&e).map_or(Quat::IDENTITY, |t| t.rotation),
    }
}

/// A whole rotation written to a node in one step.
enum RotationWrite {
    /// Yaw, pitch, roll, composed as given whatever their range.
    Angles(f64, f64, f64),
    Quat(Quat),
}

/// Write a node's whole local rotation at once: the own-node handle's raw
/// yaw/pitch/roll, composed after the hook (a quaternion goes there as its
/// angles, so reads in the same hook agree), or the mirror for any other
/// handle.
fn write_rotation(this: &Table, s: &mut crate::SceneMirror, e: u32, w: RotationWrite) -> mlua::Result<()> {
    if this.raw_get::<f64>("yaw").is_ok() {
        let (y, p, r) = match w {
            RotationWrite::Angles(y, p, r) => (y, p, r),
            RotationWrite::Quat(q) => {
                let (y, p, r) = q.to_euler(EulerRot::YXZ);
                (y as f64, p as f64, r as f64)
            }
        };
        this.raw_set("yaw", y)?;
        this.raw_set("pitch", p)?;
        this.raw_set("roll", r)?;
        return Ok(());
    }
    if let Some(tr) = s.transforms.get_mut(&e) {
        tr.rotation = match w {
            RotationWrite::Angles(y, p, r) => Quat::from_euler(EulerRot::YXZ, y as f32, p as f32, r as f32),
            RotationWrite::Quat(q) => q,
        };
        s.dirty.insert(e);
    }
    Ok(())
}

/// The rotation whose +Y is `up` (parent space, any length). With a
/// `forward`, −Z is that direction made perpendicular to `up`; without one,
/// or when it lies along `up`, `current` is tipped the shortest way so the
/// heading it had is kept.
pub(crate) fn up_rotation(up: glam::DVec3, forward: Option<glam::DVec3>, current: glam::DQuat) -> glam::DQuat {
    use glam::{DMat3, DQuat, DVec3};
    let y = up.normalize();
    if let Some(f) = forward {
        let back = -(f - y * f.dot(y));
        if back.length_squared() > 1e-18 {
            let z = back.normalize();
            let x = y.cross(z);
            return DQuat::from_mat3(&DMat3::from_cols(x, y, z)).normalize();
        }
    }
    let now = (current * DVec3::Y).normalize();
    (DQuat::from_rotation_arc(now, y) * current).normalize()
}

/// The world position of whatever a Lua value refers to: a node handle (through
/// its parent chain, live local included) or any plain `{x=,y=,z=}` / vec3,
/// which is already a world point.
fn world_pos_of_value(s: &crate::SceneMirror, v: &Value) -> Option<glam::DVec3> {
    if let Value::Table(t) = v
        && let Ok(e) = t.raw_get::<u32>("__id")
    {
        return Some(world_transform_of_handle(s, t, e).translation);
    }
    crate::math_api::vec3_of(v)
}

/// Wrap into (−π, π]: the shortest way round, which is the whole point of a
/// turn-towards step.
fn wrap_pi_f64(a: f64) -> f64 {
    let tau = std::f64::consts::TAU;
    let mut x = (a + std::f64::consts::PI).rem_euclid(tau) - std::f64::consts::PI;
    if x <= -std::f64::consts::PI {
        x += tau;
    }
    x
}

/// Build a Lua colour: `{ r = , g = , b = , a = }`, also indexable `[1]`..`[4]`.
///
/// A plain table rather than a userdata, so it prints, serialises, compares and
/// can be built by hand out of a save file — and so `{1, 0, 0}` from anywhere
/// else in a project is already a colour.
pub(crate) fn new_color(lua: &Lua, c: [f32; 4]) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    for (k, v) in ["r", "g", "b", "a"].iter().zip(c) {
        t.raw_set(*k, v as f64)?;
    }
    for (i, v) in c.iter().enumerate() {
        t.raw_set(i + 1, *v as f64)?;
    }
    Ok(t)
}

/// What `createNode` and `spawn` hand back: not a node, and loud about it.
///
/// Both are queued, so there is no handle to return at the call; the handle
/// arrives through the callback. `local n = createNode("Stain")` is the
/// obvious thing to write, and a nil return would fail on the next line as
///
/// ```text
/// attempt to index nil with 'position'
/// ```
///
/// which names Lua and not the cause. So the call returns a table that raises
/// the engine's own message on the first touch, naming the call, the field and
/// the form that works. Read and write say the same thing, since a read that
/// came back nil would be the quieter half. The same mechanism as the `synced`
/// diagnostic.
pub(crate) fn deferred_handle(lua: &Lua, call: &str, name: &str) -> mlua::Result<Table> {
    // One metatable for every handle, the call and the name riding in the
    // handle itself: a build of a thousand spawns made two closures and two
    // tables for each, to say something only a mistaken script ever hears.
    let mt = match lua.app_data_ref::<DeferredMeta>() {
        Some(m) => m.0.clone(),
        None => {
            let mt = lua.create_table()?;
            fn explain(this: &Table, k: &Value) -> String {
                let call: String = this.raw_get("__deferredCall").unwrap_or_default();
                let name: String = this.raw_get("__deferredName").unwrap_or_default();
                let field = match k {
                    Value::String(s) => s.to_string_lossy().to_string(),
                    other => format!("{other:?}"),
                };
                format!(
                    "{call}(\"{name}\") does not return a node — the node does not exist yet (it is \
                     made after this pass), so `.{field}` has nothing to read. The handle arrives in \
                     the callback: {call}(\"{name}\", function(n) n.{field} = ... end). See scripting.md."
                )
            }
            for key in ["__index", "__newindex"] {
                // One closure shape for both, so the two can never drift into
                // saying different things about the same mistake.
                let f = lua.create_function(move |_, args: mlua::MultiValue| -> mlua::Result<Value> {
                    let this = match args.front() {
                        Some(Value::Table(t)) => t.clone(),
                        _ => return Err(mlua::Error::runtime("a spawned node does not exist yet")),
                    };
                    let k = args.get(1).cloned().unwrap_or(Value::Nil);
                    Err(mlua::Error::runtime(explain(&this, &k)))
                })?;
                mt.set(key, f)?;
            }
            lua.set_app_data(DeferredMeta(mt.clone()));
            mt
        }
    };
    let proxy = lua.create_table_with_capacity(0, 2)?;
    proxy.raw_set("__deferredCall", call)?;
    proxy.raw_set("__deferredName", name)?;
    proxy.set_metatable(Some(mt));
    Ok(proxy)
}

/// The metatable every [`deferred_handle`] shares.
struct DeferredMeta(Table);

/// Read a colour out of a Lua table: named `r/g/b/a` first, then `[1]`..`[4]`.
/// A missing alpha is 1: `color(1, 0, 0)` is opaque red, not invisible red.
pub(crate) fn read_color(t: &Table) -> mlua::Result<[f32; 4]> {
    // A vec3 is a colour wherever one is: x, y, z as r, g, b.
    if let Some(v) = crate::math_api::exact_components(t) {
        return Ok([v.x as f32, v.y as f32, v.z as f32, 1.0]);
    }
    let get = |named: &str, i: usize| -> f64 {
        t.raw_get::<Option<f64>>(named)
            .ok()
            .flatten()
            .or_else(|| t.raw_get::<Option<f64>>(i).ok().flatten())
            .unwrap_or(if named == "a" { 1.0 } else { 0.0 })
    };
    Ok([
        get("r", 1) as f32,
        get("g", 2) as f32,
        get("b", 3) as f32,
        get("a", 4) as f32,
    ])
}

/// Component fields that read and write as a whole colour rather than as four
/// channels: `(component, field)`.
///
/// `e.fill = color(1, 0.85, 0.35)` instead of four lines of `e.fillR = …`. The
/// channel names stay — a script that pokes one channel to fade something
/// keeps working — but nobody has to write a colour that way any more.
///
/// A separate channel from the numeric one rather than an expansion into
/// `fillR`..`fillA`, because `borderR` already means the right border width.
/// Sharing the namespace would have made a colour assignment silently resize
/// an edge.
pub fn mirror_component_colors(
    world: &World,
    e: Entity,
) -> HashMap<String, HashMap<String, [f32; 4]>> {
    let mut out: HashMap<String, HashMap<String, [f32; 4]>> = HashMap::new();
    if let Some(spec) = world.get::<floptle_ui::ElementSpec>(e) {
        let mut f: HashMap<String, [f32; 4]> = HashMap::new();
        if let Some(s) = &spec.shape {
            f.insert("fill".into(), s.fill);
            f.insert("borderColor".into(), s.border_color);
        }
        if let Some(t) = &spec.text {
            f.insert("textColor".into(), t.color);
        }
        if let Some(img) = &spec.image {
            f.insert("tint".into(), img.tint);
        }
        if let Some(fl) = &spec.field {
            f.insert("caretColor".into(), fl.caret_color);
            f.insert("selectionColor".into(), fl.selection_color);
            f.insert("placeholderColor".into(), fl.placeholder_color);
        }
        // The subtree multiplier. Named apart from the image `tint` because
        // they are genuinely different things and the channel names already
        // were (`groupR` vs `tintR`).
        f.insert("groupTint".into(), spec.tint);
        out.insert("UiElement".to_string(), f);
    }
    if let Some(Matter::PointLight { color, .. }) = world.get::<Matter>(e) {
        out.insert(
            "PointLight".to_string(),
            HashMap::from([("color".to_string(), [color[0], color[1], color[2], 1.0])]),
        );
    }
    // The node's tint — a multiplier over everything it draws. Mirrored as a
    // component so `node:getcomponent("Tint").color = …` reads and writes it and
    // an animation lane can key it: a hit flash IS a tint keyed over 0.2s.
    if let Some(t) = world.get::<floptle_core::Tint>(e) {
        out.insert(
            "Tint".to_string(),
            HashMap::from([("color".to_string(), [t.color[0], t.color[1], t.color[2], t.alpha])]),
        );
    }
    // A material's four colours, readable as colours — the other half of the
    // write path above. Alpha rides `color` because a material HAS one and a
    // script reading a colour to put it back would otherwise lose it.
    let mat_colors = |m: &floptle_core::Material| {
        let rgb = |c: [f32; 3], a: f32| [c[0], c[1], c[2], a];
        HashMap::from([
            ("color".to_string(), rgb(m.color, m.alpha)),
            ("emissive".to_string(), rgb(m.emissive, 1.0)),
            ("specular".to_string(), rgb(m.specular, 1.0)),
            ("rim".to_string(), rgb(m.rim, 1.0)),
        ])
    };
    if let Some(m) = world.get::<floptle_core::Material>(e) {
        out.insert("Material".to_string(), mat_colors(m));
    }
    if let Some(om) = world.get::<floptle_core::ObjectMaterials>(e) {
        for (key, m) in &om.0 {
            out.insert(format!("{OBJECT_MATERIAL_PREFIX}{key}"), mat_colors(m));
        }
    }
    out
}

/// Apply a colour-valued `node:getcomponent(...).field = color(...)` write.
pub fn apply_component_color(
    world: &mut World,
    ent: Entity,
    comp: &str,
    field: &str,
    v: [f32; 4],
) {
    // `Material:<object>` addresses ONE part of a model's materials. Matching on
    // the head lets the same arm serve a whole node and one of its parts, which
    // is the point of the namespace: everything that can already do this to a
    // Material can do it to a part without knowing that is what it is doing.
    let comp_head =
        if comp.starts_with(OBJECT_MATERIAL_PREFIX) { OBJECT_MATERIAL_PREFIX } else { comp };
    match comp_head {
        // **A material's colours, as colours.** The mirror publishes them per
        // channel (`m.r`, `m.emissiveG`) because a keyframe holds one number,
        // and every one of those works — and `m.color = color(1, 0.8, 0.6)` is
        // what anybody writes first, so it must not land in the colour map and
        // be dropped here with the write looking successful.
        "Material" | OBJECT_MATERIAL_PREFIX => {
            let known = matches!(field, "color" | "tint" | "emissive" | "specular" | "rim");
            let Some(m) = material_target(world, ent, comp, known, false) else { return };
            let rgb = [v[0], v[1], v[2]];
            match field {
                "color" | "tint" => m.color = rgb,
                "emissive" => m.emissive = rgb,
                "specular" => m.specular = rgb,
                "rim" => m.rim = rgb,
                _ => {}
            }
        }
        // `node:getcomponent("Tint").color = color(1, 0.3, 0.3)` — the whole
        // tint in one write, which is how anybody says "flash red".
        "Tint" => {
            if field != "color" && field != "tint" {
                return;
            }
            // The colour lanes only — the rim and the ambient lift keep
            // whatever they were, for the reason on `RichSet::NodeTint`.
            let cur = world.get::<floptle_core::Tint>(ent).copied().unwrap_or_default();
            let t = floptle_core::Tint {
                color: [v[0], v[1], v[2]],
                alpha: v[3],
                ..cur
            };
            if t.is_identity() {
                world.remove::<floptle_core::Tint>(ent);
            } else {
                world.insert(ent, t);
            }
        }
        "UiElement" => {
            let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(ent) else { return };
            match field {
                "fill" => spec.shape.get_or_insert_with(Default::default).fill = v,
                "borderColor" => {
                    spec.shape.get_or_insert_with(Default::default).border_color = v;
                }
                // Colouring text on a node that has none is a no-op rather
                // than a surprise label appearing.
                "textColor" => {
                    if let Some(t) = &mut spec.text {
                        t.color = v;
                    }
                }
                "tint" => {
                    if let Some(img) = &mut spec.image {
                        img.tint = v;
                    }
                }
                "caretColor" | "selectionColor" | "placeholderColor" => {
                    if let Some(f) = &mut spec.field {
                        match field {
                            "caretColor" => f.caret_color = v,
                            "selectionColor" => f.selection_color = v,
                            _ => f.placeholder_color = v,
                        }
                    }
                }
                "groupTint" => spec.tint = v,
                _ => {}
            }
        }
        "PointLight" => {
            if let Some(Matter::PointLight { color, .. }) = world.get_mut::<Matter>(ent)
                && field == "color"
            {
                *color = [v[0], v[1], v[2]];
            }
        }
        _ => {}
    }
}

/// Component fields that read back as a boolean, by `(component, field)`.
///
/// They are stored as 1/0 like everything else, and that is a trap in Lua:
/// `0` is **truthy**, so `if el.visible then` was always taken. Returning a
/// real boolean is the only way `if` means what it looks like.
pub fn is_bool_field(comp: &str, field: &str) -> bool {
    // One part of a model's materials answers exactly as the whole node's does.
    let comp =
        if comp.starts_with(OBJECT_MATERIAL_PREFIX) { "Material" } else { comp };
    matches!(
        (comp, field),
        ("UiElement", "visible" | "disabled" | "selected" | "toggle" | "focusable")
            | ("UiLayer", "enabled" | "worldSpace")
            | ("Camera", "active")
            | (
                "PostProcess",
                "enabled" | "bloom" | "vignette" | "posterizeDither" | "posterizeChroma"
            )
            | ("LightProbes", "enabled")
            | ("ReflectionProbe", "enabled")
            | ("PointLight", "twoSided" | "shadows")
            // A material's two flags. `if mat.unlit then` was always taken:
            // the field came back as the number 0, and 0 is truthy in Lua.
            | ("Material", "unlit" | "fog")
            // A flip is a flag, and 0 is truthy in Lua: without this arm
            // `if node:getcomponent("Sprite").flipX then` is a branch that is
            // always taken, whichever way the sprite is facing.
            | ("Sprite", "flipX" | "flipY")
            | (
                "Light",
                "stars"
                    | "keyOverride"
                    | "keyOverrideColor"
                    | "shadows"
                    | "shadows2d"
                    | "shadowDither"
                    | "contactShadows"
                    | "reflections"
                    | "fog"
                    | "fogDither"
                    | "fogVolumetric"
                    | "fogShafts"
                    | "fogShaftsMap"
                    | "fogFollowsBody"
            )
            | (
                "RigidBody",
                "gravity"
                    | "kinematic"
                    | "pushboxOnly"
                    | "lock_x"
                    | "lock_y"
                    | "lock_z"
                    | "lock_rot_x"
                    | "lock_rot_y"
                    | "lock_rot_z"
                    | "two_d"
                    | "alignUp"
            )
    )
}

/// A light emitter's kind as the number scripts read and write: 0 point,
/// 1 sphere, 2 rect, 3 disk, 4 tube. A number rather than a string because every
/// component-handle field in this API is a number, and a script that reads
/// `l.shape` to restore it later must get something it can assign straight back.
fn light_shape_id(s: floptle_core::LightShape) -> f64 {
    use floptle_core::LightShape as LS;
    match s {
        LS::Point => 0.0,
        LS::Sphere { .. } => 1.0,
        LS::Rect { .. } => 2.0,
        LS::Disk { .. } => 3.0,
        LS::Tube { .. } => 4.0,
    }
}

/// The inverse, carrying `size` across so switching kind keeps the emitter the
/// size it was. An unknown number is a point, not an error: a script computing a
/// shape index should degrade to the light every scene already has.
fn light_shape_from_id(id: f64, size: f32) -> floptle_core::LightShape {
    use floptle_core::LightShape as LS;
    let s = size.max(0.25);
    match id.round() as i32 {
        1 => LS::Sphere { radius: s },
        2 => LS::Rect { width: s * 2.0, height: s * 2.0, two_sided: false },
        3 => LS::Disk { radius: s, two_sided: false },
        4 => LS::Tube { length: s * 4.0, radius: s * 0.25 },
        _ => LS::Point,
    }
}

/// The component-name prefix that addresses ONE part of a model's materials:
/// `Material:Clothing`, `Material:Torso#2`.
///
/// A namespace rather than a new kind of handle, so a per-object material is
/// read, written, recorded and played back by everything that already knows how
/// to do those things to a Material.
pub const OBJECT_MATERIAL_PREFIX: &str = "Material:";

/// Every numeric field of a Material a script (or an animation lane) can write.
///
/// It exists to answer one question before anything is created: *is this write
/// real?* Naming a field that does not exist must not be able to bring a
/// per-object material override into being — an override is a whole material,
/// so a typo would replace a part of a model with flat white and report
/// nothing. `material_fields` is the read half and the two are checked against
/// each other by a test.
pub(crate) const MATERIAL_NUM_FIELDS: &[&str] = &[
    "cell", "sheetCols", "sheetRows", "roughness", "metallic", "normalStrength",
    "occlusionStrength", "reflectivity", "transmission", "ior", "thickness", "sway", "backlight", "nearFadeStart",
    "nearFadeEnd", "jitter",
    "alpha", "opacity", "ambient", "r", "g", "b", "emissiveR", "emissiveG", "emissiveB",
    "emissiveStrength", "specularR", "specularG", "specularB", "specularStrength",
    "shininess", "rimR", "rimG", "rimB", "rimStrength", "unlit", "fog",
];

/// …and every string-valued one: the texture and the surface maps, plus the
/// shading model's name and how glass refracts.
pub(crate) const MATERIAL_STR_FIELDS: &[&str] = &[
    "texture", "normalMap", "roughnessMap", "metallicMap", "occlusionMap", "emissiveMap", "shading", "shader",
    "refraction",
];

/// The Material a component name addresses: the node's own for `Material`, or
/// one sub-object's override for `Material:<key>` — created on demand, because
/// a script that says what a part should look like has said that the part has
/// its own material.
///
/// `None` for any other component name, and for a `Material` write to a node
/// that has none: writing a look onto a node that was never given one would
/// invent a component out of a typo.
pub(crate) fn material_target<'a>(
    world: &'a mut World,
    ent: Entity,
    comp: &str,
    // Does this write actually name a field of a material? Checked before the
    // override is created, because creating one is a visible act: an override
    // is a whole material, so a part that had a texture and gets a default
    // white one has changed its look. A typo'd field name must not be able to
    // do that — it would blank a part of a model and report nothing.
    known_field: bool,
    // Is this write one that makes the node's own Material when there is
    // none? Only a shader: it is a whole surface, and a patch cannot carry it
    // (see `promote_patch_to_material`). Any other write keeps its old reach.
    creates: bool,
) -> Option<&'a mut floptle_core::Material> {
    let Some(key) = comp.strip_prefix(OBJECT_MATERIAL_PREFIX) else {
        if comp != "Material" {
            return None;
        }
        if creates && known_field && world.get::<floptle_core::Material>(ent).is_none() {
            promote_patch_to_material(world, ent);
        }
        return world.get_mut::<floptle_core::Material>(ent);
    };
    if key.is_empty() || !known_field {
        return None;
    }
    if world.get::<floptle_core::ObjectMaterials>(ent).is_none() {
        world.insert(ent, floptle_core::ObjectMaterials::default());
    }
    let om = world.get_mut::<floptle_core::ObjectMaterials>(ent)?;
    Some(om.0.entry(key.to_string()).or_default())
}

/// Give node `ent` a Material of its own, starting from what its
/// `MaterialPatch` already said (or the default), and drop the patch: the
/// Material now speaks for the whole node, so a patch beside it would never
/// be read. Used when a script gives a node a shader.
pub(crate) fn promote_patch_to_material(world: &mut World, ent: Entity) {
    let base = world.get::<floptle_core::MaterialPatch>(ent).map(|p| p.mat.clone()).unwrap_or_default();
    world.remove::<floptle_core::MaterialPatch>(ent);
    world.insert(ent, base);
}

/// Every numeric field of a Material, in the spellings the API uses.
///
/// One function because there are two callers who must agree: the node's own
/// Material and each per-object override under `Material:<key>`. A field
/// published for one and not the other is a field that works on a whole model
/// and silently does nothing on one part of it.
///
/// `cell` is passed in rather than read off `m`: on a Sprite node the node owns
/// the cell, and the mirror has to report the one that actually draws.
#[cfg(test)]
pub(crate) fn material_fields_for_test(m: &floptle_core::Material, cell: u32) -> HashMap<String, f64> {
    material_fields(m, cell)
}

fn material_fields(m: &floptle_core::Material, cell: u32) -> HashMap<String, f64> {
    HashMap::from([
        ("cell".to_string(), cell as f64),
        ("sheetCols".to_string(), m.sheet_cols as f64),
        ("sheetRows".to_string(), m.sheet_rows as f64),
        // The look.
        ("alpha".to_string(), m.alpha as f64),
        ("opacity".to_string(), m.alpha as f64),
        ("r".to_string(), m.color[0] as f64),
        ("g".to_string(), m.color[1] as f64),
        ("b".to_string(), m.color[2] as f64),
        ("ambient".to_string(), m.ambient as f64),
        ("emissiveR".to_string(), m.emissive[0] as f64),
        ("emissiveG".to_string(), m.emissive[1] as f64),
        ("emissiveB".to_string(), m.emissive[2] as f64),
        ("emissiveStrength".to_string(), m.emissive_strength as f64),
        ("specularR".to_string(), m.specular[0] as f64),
        ("specularG".to_string(), m.specular[1] as f64),
        ("specularB".to_string(), m.specular[2] as f64),
        ("specularStrength".to_string(), m.specular_strength as f64),
        ("shininess".to_string(), m.shininess as f64),
        ("rimR".to_string(), m.rim[0] as f64),
        ("rimG".to_string(), m.rim[1] as f64),
        ("rimB".to_string(), m.rim[2] as f64),
        ("rimStrength".to_string(), m.rim_strength as f64),
        ("unlit".to_string(), f64::from(m.unlit)),
        ("fog".to_string(), f64::from(m.fog)),
        // The surface.
        ("normalStrength".to_string(), m.normal_strength as f64),
        ("roughness".to_string(), m.roughness as f64),
        ("metallic".to_string(), m.metallic as f64),
        ("occlusionStrength".to_string(), m.occlusion_strength as f64),
        ("reflectivity".to_string(), m.reflectivity as f64),
        ("transmission".to_string(), m.transmission as f64),
        ("ior".to_string(), m.ior as f64),
        ("thickness".to_string(), m.thickness as f64),
        ("sway".to_string(), m.sway as f64),
        ("backlight".to_string(), m.backlight as f64),
        ("nearFadeStart".to_string(), m.near_fade[0] as f64),
        ("nearFadeEnd".to_string(), m.near_fade[1] as f64),
        ("jitter".to_string(), m.retro.jitter as f64),
    ])
}

/// The spritesheet cell this entity draws — the node's own on a `Matter::Sprite`,
/// the Material's otherwise. The read half of [`set_sprite_cell`].
pub fn effective_cell(world: &World, e: Entity) -> u32 {
    match world.get::<Matter>(e) {
        Some(Matter::Sprite { cell, .. }) => *cell,
        _ => world.get::<floptle_core::Material>(e).map(|m| m.cell).unwrap_or(0),
    }
}

/// The numeric component fields exposed to scripts via `node:getcomponent(name)`, mirrored
/// from the live ECS each frame. Extend here (and in [`apply_component_field`]) to reach
/// more components / fields.
pub fn mirror_components(world: &World, e: Entity) -> HashMap<String, HashMap<String, f64>> {
    let mut out: HashMap<String, HashMap<String, f64>> = HashMap::new();
    if let Some(Matter::PointLight { color, intensity, range, shape, shadows, spot_angle, spot_softness, fog }) =
        world.get::<Matter>(e)
    {
        use floptle_core::LightShape as LS;
        // The emitter's dimensions, each reading 0 on a shape that has no such
        // dimension. One flat set rather than a nested table because every
        // component handle in this API is flat numbers, and because "the width
        // of a sphere" should read as an obvious nothing rather than as an error.
        let (w, h, rad, len, thick, two) = match shape {
            LS::Point => (0.0, 0.0, 0.0, 0.0, 0.0, 0.0),
            LS::Sphere { radius } => (0.0, 0.0, *radius as f64, 0.0, 0.0, 0.0),
            LS::Rect { width, height, two_sided } => {
                (*width as f64, *height as f64, 0.0, 0.0, 0.0, f64::from(*two_sided))
            }
            LS::Disk { radius, two_sided } => {
                (0.0, 0.0, *radius as f64, 0.0, 0.0, f64::from(*two_sided))
            }
            LS::Tube { length, radius } => (0.0, 0.0, 0.0, *length as f64, *radius as f64, 0.0),
        };
        out.insert(
            "PointLight".to_string(),
            HashMap::from([
                ("intensity".to_string(), *intensity as f64),
                ("range".to_string(), *range as f64),
                ("r".to_string(), color[0] as f64),
                ("g".to_string(), color[1] as f64),
                ("b".to_string(), color[2] as f64),
                ("shape".to_string(), light_shape_id(*shape)),
                ("width".to_string(), w),
                ("height".to_string(), h),
                ("radius".to_string(), rad),
                ("length".to_string(), len),
                ("thickness".to_string(), thick),
                ("twoSided".to_string(), two),
                ("shadows".to_string(), f64::from(*shadows)),
                // The cone. Reads 180 on an ordinary lamp — the same number
                // that turns one back off — so a script can test
                // `light.spotAngle < 180` rather than needing a separate
                // "is it a spot" it would have to keep in step.
                ("spotAngle".to_string(), *spot_angle as f64),
                ("spotSoftness".to_string(), *spot_softness as f64),
                ("fog".to_string(), *fog as f64),
            ]),
        );
    }
    if let Some(ps) = world.get::<ParticleSystem>(e) {
        out.insert(
            "ParticleSystem".to_string(),
            HashMap::from([("play_on_start".to_string(), if ps.play_on_start { 1.0 } else { 0.0 })]),
        );
    }
    // The Lighting node. `ambient2d*` is the reason this arm exists: it is the
    // whole light a flat scene has until a torch is placed, so turning it
    // down is how a 2D game gets a dark room — a decision a script must be
    // able to read back, animate and undo, not one made once in the scene
    // file. That is what a quality governor that parks every light at
    // `intensity = 0` on a weak machine needs to put the base back to white;
    // what a brightness setting is, the single most common request a game
    // with atmospheric lighting gets; and what a blackout, or a lights-back-on
    // beat, is — one lerp on a value the renderer already reads per frame.
    //
    // The rest of `Light`'s numeric surface comes along because the arm is being
    // written anyway and each of them is a day cycle or a weather system
    // somebody would otherwise reach for a second time.
    if let Some(l) = world.get::<floptle_core::Light>(e) {
        out.insert(
            "Light".to_string(),
            HashMap::from([
                ("directionX".to_string(), l.direction[0] as f64),
                ("directionY".to_string(), l.direction[1] as f64),
                ("directionZ".to_string(), l.direction[2] as f64),
                ("stars".to_string(), f64::from(l.stars)),
                ("keyOverride".to_string(), f64::from(l.key_override)),
                ("keyOverrideColor".to_string(), f64::from(l.key_override_color)),
                ("colorR".to_string(), l.color[0] as f64),
                ("colorG".to_string(), l.color[1] as f64),
                ("colorB".to_string(), l.color[2] as f64),
                ("intensity".to_string(), l.intensity as f64),
                ("ambientR".to_string(), l.ambient[0] as f64),
                ("ambientG".to_string(), l.ambient[1] as f64),
                ("ambientB".to_string(), l.ambient[2] as f64),
                ("ambient2dR".to_string(), l.ambient_2d[0] as f64),
                ("ambient2dG".to_string(), l.ambient_2d[1] as f64),
                ("ambient2dB".to_string(), l.ambient_2d[2] as f64),
                ("shadows2d".to_string(), f64::from(l.shadows_2d)),
                ("shadowStep2d".to_string(), l.shadow_step_2d as f64),
                ("shadows".to_string(), f64::from(l.shadows)),
                ("shadowSoftness".to_string(), l.shadow_softness as f64),
                ("shadowStrength".to_string(), l.shadow_strength as f64),
                ("shadowTintR".to_string(), l.shadow_tint[0] as f64),
                ("shadowTintG".to_string(), l.shadow_tint[1] as f64),
                ("shadowTintB".to_string(), l.shadow_tint[2] as f64),
                ("shadowQuantize".to_string(), l.shadow_quantize as f64),
                ("shadowDither".to_string(), f64::from(l.shadow_dither)),
                ("shadowDistance".to_string(), l.shadow_distance as f64),
                ("shadowSteps".to_string(), l.shadow_steps as f64),
                ("shadowMap".to_string(), f64::from(l.shadow_map)),
                ("shadowMapSize".to_string(), l.shadow_map_size as f64),
                ("shadowNearDistance".to_string(), l.shadow_near_distance as f64),
                ("shadowNearAlways".to_string(), f64::from(l.shadow_near_always)),
                ("shadowNormalOffset".to_string(), l.shadow_normal_offset as f64),
                ("shadowDepthBias".to_string(), l.shadow_depth_bias as f64),
                ("shadowSunStep".to_string(), l.shadow_sun_step as f64),
                ("contactShadows".to_string(), f64::from(l.contact_shadows)),
                ("contactLength".to_string(), l.contact_length as f64),
                ("contactSteps".to_string(), l.contact_steps as f64),
                ("contactStrength".to_string(), l.contact_strength as f64),
                ("reflections".to_string(), f64::from(l.reflections)),
                ("refractionLayers".to_string(), l.refraction_layers as f64),
                ("reflectionDistance".to_string(), l.reflection_distance as f64),
                ("reflectionSteps".to_string(), l.reflection_steps as f64),
                ("reflectionThickness".to_string(), l.reflection_thickness as f64),
                ("reflectionClamp".to_string(), l.reflection_clamp as f64),
                ("fog".to_string(), f64::from(l.fog)),
                ("fogColorR".to_string(), l.fog_color[0] as f64),
                ("fogColorG".to_string(), l.fog_color[1] as f64),
                ("fogColorB".to_string(), l.fog_color[2] as f64),
                ("fogStart".to_string(), l.fog_start as f64),
                ("fogEnd".to_string(), l.fog_end as f64),
                ("fogDither".to_string(), f64::from(l.fog_dither)),
                ("fogDitherStrength".to_string(), l.fog_dither_strength as f64),
                ("fogVolumetric".to_string(), f64::from(l.fog_volumetric)),
                ("fogDensity".to_string(), l.fog_density as f64),
                ("fogHeight".to_string(), l.fog_height as f64),
                ("fogFalloff".to_string(), l.fog_falloff as f64),
                ("fogNoise".to_string(), l.fog_noise as f64),
                ("fogNoiseScale".to_string(), l.fog_noise_scale as f64),
                ("fogLight".to_string(), l.fog_light as f64),
                ("fogAnisotropy".to_string(), l.fog_anisotropy as f64),
                ("fogSun".to_string(), l.fog_sun as f64),
                ("fogLamps".to_string(), l.fog_lamps as f64),
                ("fogAmbient".to_string(), l.fog_ambient as f64),
                ("fogClamp".to_string(), l.fog_clamp as f64),
                ("fogNormalize".to_string(), f64::from(l.fog_normalize)),
                ("fogSteps".to_string(), l.fog_steps as f64),
                ("fogShafts".to_string(), f64::from(l.fog_shafts)),
                ("fogShaftsMap".to_string(), f64::from(l.fog_shafts_map)),
                ("fogSky".to_string(), l.fog_sky as f64),
                ("fogFollowsBody".to_string(), f64::from(l.fog_follows_body)),
                ("skyCacheReach".to_string(), l.sky_cache_reach as f64),
            ]),
        );
    }
    // A material's numbers, every one of them.
    //
    // Not only the three spritesheet fields: a script can set the rest through
    // `node:setMaterial{...}`, but this list also decides what the animation
    // system can key, because the timeline's record
    // pass reads this map to notice a change: a field missing here can be set
    // from Lua and cannot be animated, and the Animating tab says nothing
    // about why.
    //
    // So the rule is: anything `apply_component_field` can write, this can
    // read. The two are a pair — a field readable but not writable keys and
    // never plays back, and one writable but not readable can be keyed by hand
    // and never picked up by record. Both failures are silent.
    //
    // Colours come out per channel, the spelling `PointLight` and `UiElement`
    // already use, because a keyframe holds one number.
    if let Some(t) = world.get::<floptle_core::Tint>(e) {
        out.insert(
            "Tint".to_string(),
            HashMap::from([
                ("r".to_string(), t.color[0] as f64),
                ("g".to_string(), t.color[1] as f64),
                ("b".to_string(), t.color[2] as f64),
                ("alpha".to_string(), t.alpha as f64),
            ]),
        );
    }
    if let Some(m) = world.get::<floptle_core::Material>(e) {
        // The cell as the node actually draws it. On a Sprite node the node owns
        // it (see `set_sprite_cell`), and a mirror reporting the Material's
        // stale copy would make record diff a value playback never writes —
        // keying the same frame every pass.
        out.insert("Material".to_string(), material_fields(m, effective_cell(world, e)));
    }
    // **Each per-object override, under `Material:<key>`.**
    //
    // Same fields, same spellings, one namespace: `node:material("Clothing")`
    // hands back a handle over `Material:Clothing`, so everything that already
    // knows how to read and write a Material — the handle, the appliers, record
    // and playback — works on one part of a model without knowing that is what
    // it is doing.
    if let Some(om) = world.get::<floptle_core::ObjectMaterials>(e) {
        for (key, m) in &om.0 {
            out.insert(format!("{OBJECT_MATERIAL_PREFIX}{key}"), material_fields(m, m.cell));
        }
    }
    // The post chain. A mandatory scene node, so a script that
    // wants to dim the bloom for a cutscene finds it with `find` and writes
    // here. `ao` is absent: it picks HOW occlusion is computed, and
    // switching that mid-scene is a look change nobody asked a number for.
    if let Some(Matter::PostProcess {
        tonemap,
        enabled,
        bloom,
        bloom_threshold,
        bloom_intensity,
        vignette,
        vignette_strength,
        vignette_radius,
        ao,
        ao_strength,
        ao_radius,
        posterize_bands,
        posterize_dither,
        posterize_chroma,
        dof_focus,
        dof_range,
        dof_near_range,
        dof_max_blur,
        dof_blades,
        dof_blade_rotation,
        dof_highlight,
        dof_quality,
        dof_show_focus,
        motion_blur,
        motion_samples,
        exposure,
        contrast,
        saturation,
        temperature,
        tint,
        lift,
        grade_gamma,
        gain,
        aberration,
        distortion,
        grain,
        ..
    }) = world.get::<Matter>(e)
    {
        out.insert(
            "PostProcess".to_string(),
            HashMap::from([
                ("enabled".to_string(), f64::from(*enabled)),
                ("bloom".to_string(), f64::from(*bloom)),
                ("bloomThreshold".to_string(), *bloom_threshold as f64),
                ("bloomIntensity".to_string(), *bloom_intensity as f64),
                ("vignette".to_string(), f64::from(*vignette)),
                ("vignetteStrength".to_string(), *vignette_strength as f64),
                ("vignetteRadius".to_string(), *vignette_radius as f64),
                ("aoStrength".to_string(), *ao_strength as f64),
                ("aoRadius".to_string(), *ao_radius as f64),
                ("aoMode".to_string(), ao_mode_number(*ao)),
                ("posterizeBands".to_string(), *posterize_bands as f64),
                ("tonemap".to_string(), *tonemap as f64),
                ("posterizeDither".to_string(), f64::from(*posterize_dither)),
                ("posterizeChroma".to_string(), f64::from(*posterize_chroma)),
                // Depth of field. `dofFocus` is here because a rack focus is a
                // Script: pull the focus from one distance to another over a
                // second and the shot changes. Doing it by hand meant a shader
                // edit, which is not a thing that can happen mid-cutscene.
                ("dofFocus".to_string(), *dof_focus as f64),
                ("dofRange".to_string(), *dof_range as f64),
                ("dofNearRange".to_string(), *dof_near_range as f64),
                ("dofBlur".to_string(), *dof_max_blur as f64),
                ("dofBlades".to_string(), *dof_blades as f64),
                ("dofBladeAngle".to_string(), *dof_blade_rotation as f64),
                ("dofHighlight".to_string(), *dof_highlight as f64),
                ("dofSamples".to_string(), *dof_quality as f64),
                ("dofShowFocus".to_string(), f64::from(*dof_show_focus)),
                // The shutter. Scriptable for the same reason the focus is: a
                // slow-motion moment wants it opened up and a freeze wants it
                // shut, and both are things that happen mid-shot.
                ("motionBlur".to_string(), *motion_blur as f64),
                ("motionSamples".to_string(), *motion_samples as f64),
                // The grade, whole, so "colour grade: off" is eight writes of
                // known values: 0 for the offsets, 1 for the scales.
                ("exposure".to_string(), *exposure as f64),
                ("contrast".to_string(), *contrast as f64),
                ("saturation".to_string(), *saturation as f64),
                ("temperature".to_string(), *temperature as f64),
                ("tint".to_string(), *tint as f64),
                ("lift".to_string(), *lift as f64),
                ("gradeGamma".to_string(), *grade_gamma as f64),
                ("gain".to_string(), *gain as f64),
                // The lens and the film. These three are the ones players ask
                // to switch off, so a settings screen has to reach them.
                ("aberration".to_string(), *aberration as f64),
                ("distortion".to_string(), *distortion as f64),
                ("grain".to_string(), *grain as f64),
            ]),
        );
    }
    // Baked GI. Read/write is the live half of the volume — the numbers that
    // change what the bake looks like without re-baking it. Dimming `intensity`
    // as the lights go out, or dropping it to 0 for a flashback, is exactly the
    // kind of thing a script should be able to do to a bounce.
    if let Some(Matter::LightProbes { enabled, intensity, leak, normal_bias, bounces, .. }) =
        world.get::<Matter>(e)
    {
        out.insert(
            "LightProbes".to_string(),
            HashMap::from([
                ("enabled".to_string(), f64::from(*enabled)),
                ("intensity".to_string(), *intensity as f64),
                ("leak".to_string(), *leak as f64),
                ("normalBias".to_string(), *normal_bias as f64),
                // Read-only in practice: writing it does nothing until the next
                // bake, which a script cannot start. Exposed so a script can ASK
                // what it is looking at.
                ("bounces".to_string(), *bounces as f64),
            ]),
        );
    }
    // A reflection probe's live half. `enabled` and `intensity` change what a
    // room reflects without re-capturing anything, which is what a script wants
    // — dimming the reflections as the lights go out. The box is not here: it is
    // the node's own shape, and changing it re-captures.
    if let Some(Matter::ReflectionProbe { enabled, intensity, fade, .. }) = world.get::<Matter>(e) {
        out.insert(
            "ReflectionProbe".to_string(),
            HashMap::from([
                ("enabled".to_string(), f64::from(*enabled)),
                ("intensity".to_string(), *intensity as f64),
                ("fade".to_string(), *fade as f64),
            ]),
        );
    }
    // AudioSource tunables (camelCase, live during play — the audio system
    // diffs the component each frame and updates the voice). Enums are
    // numeric here (the f64 mirror): mode 0=Spatial 1=Distance 2=Flat;
    // falloff 0=Inverse 1=Linear 2=Exponential; endBehavior 0=Stop 1=Destroy
    // 2=Loop. `node:sound()` covers play/stop/setClip (strings/methods).
    if let Some(src) = world.get::<floptle_audio::AudioSource>(e) {
        let p = &src.params;
        out.insert(
            "AudioSource".to_string(),
            HashMap::from([
                ("volume".to_string(), p.volume as f64),
                ("pitch".to_string(), p.pitch as f64),
                ("pan".to_string(), p.pan as f64),
                ("minDistance".to_string(), p.min_distance as f64),
                ("maxDistance".to_string(), p.max_distance as f64),
                ("playOnStart".to_string(), if src.play_on_start { 1.0 } else { 0.0 }),
                ("mode".to_string(), match p.mode {
                    floptle_audio::SpatialMode::Spatial => 0.0,
                    floptle_audio::SpatialMode::Distance => 1.0,
                    floptle_audio::SpatialMode::Flat => 2.0,
                }),
                ("falloff".to_string(), match p.falloff {
                    floptle_audio::Falloff::Inverse => 0.0,
                    floptle_audio::Falloff::Linear => 1.0,
                    floptle_audio::Falloff::Exponential => 2.0,
                }),
                ("endBehavior".to_string(), match p.end {
                    floptle_audio::EndBehavior::Stop => 0.0,
                    floptle_audio::EndBehavior::Destroy => 1.0,
                    floptle_audio::EndBehavior::Loop => 2.0,
                }),
            ]),
        );
    }
    // Game-UI components (docs/ui-make.md): drive HUDs from scripts.
    // Fields are camelCase (user-facing API); `node.text` covers the string side.
    if let Some(spec) = world.get::<floptle_ui::ElementSpec>(e) {
        let b = |v: bool| if v { 1.0 } else { 0.0 };
        let mut f: HashMap<String, f64> = HashMap::from([
            ("visible".to_string(), b(spec.visible)),
            ("opacity".to_string(), spec.opacity as f64),
        ]);
        // Position: the active placement's numbers (Free pos, Pin offset, or a
        // Stretch's leading margin).
        let (px, py) = match spec.place {
            floptle_ui::Place::Free { pos } => (pos[0], pos[1]),
            floptle_ui::Place::Pin { offset, .. } => (offset[0], offset[1]),
            floptle_ui::Place::Stretch { margin, .. } => (margin[0], margin[1]),
        };
        f.insert("posX".to_string(), px as f64);
        f.insert("posY".to_string(), py as f64);
        // Size: the numeric part of the current mode (Fixed px, Pct fraction,
        // Grow weight). A Fit axis has no number — the field is absent (nil).
        for (key, s) in [("width", spec.size[0]), ("height", spec.size[1])] {
            match s {
                floptle_ui::Size::Fixed(v) | floptle_ui::Size::Pct(v) | floptle_ui::Size::Grow(v) => {
                    f.insert(key.to_string(), v as f64);
                }
                floptle_ui::Size::Fit => {}
            }
        }
        if let Some(s) = &spec.shape {
            // `radius`/`border` read back the first entry: with a uniform value
            // (the overwhelmingly common case) that is exactly the number the
            // designer typed, and per-corner shapes have the indexed fields
            // below to read instead.
            f.insert("radius".to_string(), s.radius[0] as f64);
            f.insert("border".to_string(), s.border[0] as f64);
            for (k, v) in ["radiusTL", "radiusTR", "radiusBR", "radiusBL"].iter().zip(s.radius.0) {
                f.insert(k.to_string(), v as f64);
            }
            for (k, v) in ["borderL", "borderT", "borderR", "borderB"].iter().zip(s.border.0) {
                f.insert(k.to_string(), v as f64);
            }
            for (k, v) in ["fillR", "fillG", "fillB", "fillA"].iter().zip(s.fill) {
                f.insert(k.to_string(), v as f64);
            }
        }
        if let Some(t) = &spec.text {
            f.insert("textSize".to_string(), t.size as f64);
            f.insert("tracking".to_string(), t.tracking as f64);
            for (k, v) in ["textR", "textG", "textB", "textA"].iter().zip(t.color) {
                f.insert(k.to_string(), v as f64);
            }
        }
        // Interaction states a script drives. `hover`/`pressed` are the
        // engine's to set; these two are the game's — "this row is the current
        // one", "this button can't be used yet".
        f.insert("disabled".to_string(), f64::from(u8::from(spec.disabled)));
        f.insert("selected".to_string(), f64::from(u8::from(spec.selected)));
        // Sibling depth: lower draws further back, and orders a stack's flow.
        // Scriptable because "raise the panel the player is talking to" is a
        // gameplay decision, not a layout one.
        f.insert("order".to_string(), spec.order as f64);
        f.insert("focusable".to_string(), f64::from(u8::from(spec.focusable)));
        // The visual transform — the press-dip / hover-pop channel. Layout is
        // unaffected, so a script can animate these every frame without ever
        // reflowing the screen.
        f.insert("rotation".to_string(), spec.rotation as f64);
        f.insert("scaleX".to_string(), spec.scale[0] as f64);
        f.insert("scaleY".to_string(), spec.scale[1] as f64);
        // Named `group*`, not `tint*`: an image already owns `tintR..A`, and
        // this one multiplies the whole subtree rather than one texture.
        for (k, v) in ["groupR", "groupG", "groupB", "groupA"].iter().zip(spec.tint) {
            f.insert(k.to_string(), v as f64);
        }
        if let Some(img) = &spec.image {
            for (k, v) in ["tintR", "tintG", "tintB", "tintA"].iter().zip(img.tint) {
                f.insert(k.to_string(), v as f64);
            }
            f.insert("cell".to_string(), img.cell as f64);
        }
        if let Some(sc) = spec.scroll {
            f.insert("scrollY".to_string(), sc.offset as f64);
            f.insert("scrollX".to_string(), sc.offset_x as f64);
            f.insert("scrollFade".to_string(), sc.fade as f64);
            // Read only: the travel the layout found last frame, which the
            // wheel and scrollX/scrollY are clamped to.
            f.insert("scrollMaxX".to_string(), sc.max[0] as f64);
            f.insert("scrollMaxY".to_string(), sc.max[1] as f64);
        }
        f.insert("toggle".to_string(), f64::from(u8::from(spec.toggle)));
        // A repeater's row count — the one number a data-driven list needs,
        // and the natural target for `ui.bind(list, "count", …)`.
        if let Some(r) = &spec.repeater {
            f.insert("count".to_string(), f64::from(r.count));
        }
        out.insert("UiElement".to_string(), f);
        if let Some(s) = spec.slider {
            out.insert(
                "UiSlider".to_string(),
                HashMap::from([
                    ("value".to_string(), s.value as f64),
                    ("min".to_string(), s.min as f64),
                    ("max".to_string(), s.max as f64),
                ]),
            );
        }
    }
    if let Some(Matter::Camera {
        fov_y,
        active,
        target_w,
        target_h,
        target_hz,
        ortho_height,
        near,
        far,
        ..
    }) = world.get::<Matter>(e)
    {
        out.insert(
            "Camera".to_string(),
            HashMap::from([
                ("fovY".to_string(), *fov_y as f64),
                ("active".to_string(), if *active { 1.0 } else { 0.0 }),
                // The render target's shape, readable so a game can size its
                // minimap UI to the texture it is actually getting.
                ("width".to_string(), f64::from(*target_w)),
                ("height".to_string(), f64::from(*target_h)),
                ("hz".to_string(), f64::from(*target_hz)),
                // How much world an orthographic camera covers, top to bottom —
                // a 2D game's zoom, and the only camera number a flat game
                // animates.
                ("orthoHeight".to_string(), *ortho_height as f64),
                // The planes: a view-distance setting writes `far`.
                ("near".to_string(), *near as f64),
                ("far".to_string(), *far as f64),
            ]),
        );
    }
    // A celestial body's numbers, so a weather script can read the clouds it
    // is about to change and a HUD can read a world's air without a mirror of
    // its own. Colours read as R/G/B lanes, the way `Light`'s do.
    if let Some(c) = world.get::<floptle_core::CelestialBody>(e) {
        out.insert(
            "CelestialBody".to_string(),
            HashMap::from([
                ("mu".to_string(), c.mu),
                ("bodyRadius".to_string(), c.body_radius),
                ("soi".to_string(), c.soi),
                ("a".to_string(), c.a),
                ("e".to_string(), c.e),
                ("i".to_string(), c.i),
                ("lan".to_string(), c.lan),
                ("argPe".to_string(), c.arg_pe),
                ("m0".to_string(), c.m0),
                ("atmoColorR".to_string(), c.atmo_color[0] as f64),
                ("atmoColorG".to_string(), c.atmo_color[1] as f64),
                ("atmoColorB".to_string(), c.atmo_color[2] as f64),
                ("atmoHeight".to_string(), c.atmo_height),
                ("atmoDensity".to_string(), c.atmo_density as f64),
                ("clouds".to_string(), c.clouds as f64),
                ("cloudColorR".to_string(), c.cloud_color[0] as f64),
                ("cloudColorG".to_string(), c.cloud_color[1] as f64),
                ("cloudColorB".to_string(), c.cloud_color[2] as f64),
                ("cloudDarkness".to_string(), c.cloud_darkness as f64),
                ("cloudHeight".to_string(), c.cloud_height as f64),
                ("aureoleSize".to_string(), c.aureole_size as f64),
                ("aureole".to_string(), c.aureole as f64),
                ("luminosity".to_string(), c.luminosity as f64),
                ("starColorR".to_string(), c.star_color[0] as f64),
                ("starColorG".to_string(), c.star_color[1] as f64),
                ("starColorB".to_string(), c.star_color[2] as f64),
                ("occluderRadius".to_string(), c.occluder_radius),
                ("reach".to_string(), c.reach),
            ]),
        );
    }
    // A cloud layer's numbers by their camelCase names, so a weather script
    // can steer coverage, wind or the boil without a mirror of its own.
    if let Some(c) = world.get::<floptle_core::CloudLayer>(e) {
        out.insert(
            "CloudLayer".to_string(),
            floptle_core::cloud_layer::CLOUD_NUMBER_KEYS
                .iter()
                .filter_map(|k| c.number(k).map(|v| (k.to_string(), v)))
                .collect(),
        );
    }
    // The Skybox's colour (the plain background with no texture or shader)
    // and tint (multiplies a textured sky), so a game can dim its sky as a
    // day ends or tint it as it leaves the air.
    if let Some(Matter::Skybox { color, tint, .. }) = world.get::<Matter>(e) {
        out.insert(
            "Skybox".to_string(),
            HashMap::from([
                ("colorR".to_string(), color[0] as f64),
                ("colorG".to_string(), color[1] as f64),
                ("colorB".to_string(), color[2] as f64),
                ("tintR".to_string(), tint[0] as f64),
                ("tintG".to_string(), tint[1] as f64),
                ("tintB".to_string(), tint[2] as f64),
            ]),
        );
    }
    // **The Sprite node's own numbers.** The `Sprite ▸ frame` lane writes the
    // Material — which image and which cell — and works on anything wearing one.
    // These are the other half: what the node does with that picture. Without
    // them a squash-and-stretch, a flip on a turn, or a pivot shifted for a
    // crouch were things a script could do and a clip could not, which is the
    // wrong way round for a 2D game where the clip IS the character.
    //
    // Same component name as the frame lane on purpose: one `Sprite` heading in
    // the ✚ Property menu holds everything about drawing a sprite, and the field
    // names cannot collide because `frame` is the only one the lane owns.
    if let Some(Matter::Sprite { ppu, size, flip_x, flip_y, pivot, .. }) = world.get::<Matter>(e) {
        // "Sprite" is `floptle_scene::SPRITE_COMPONENT`, spelled out because this
        // crate does not depend on the scene crate. `cell` is NOT
        // here: it belongs to the `frame` lane, and two lanes writing one value
        // is a conflict settled by whichever is applied second.
        out.insert(
            "Sprite".to_string(),
            HashMap::from([
                ("ppu".to_string(), *ppu as f64),
                ("size".to_string(), *size as f64),
                ("flipX".to_string(), f64::from(*flip_x)),
                ("flipY".to_string(), f64::from(*flip_y)),
                ("pivotX".to_string(), pivot[0] as f64),
                ("pivotY".to_string(), pivot[1] as f64),
            ]),
        );
    }
    if let Some(l) = world.get::<floptle_ui::UiLayer>(e) {
        out.insert(
            "UiLayer".to_string(),
            HashMap::from([
                ("enabled".to_string(), if l.enabled { 1.0 } else { 0.0 }),
                ("z".to_string(), l.z as f64),
                ("designHeight".to_string(), l.design_height as f64),
                // 0 = Screen overlay, 1 = World-space panel.
                ("worldSpace".to_string(), if l.is_world() { 1.0 } else { 0.0 }),
                // Whole screen pixels every rasterized text size rounds to,
                // for a pixel font whose art is a grid. 0 = off.
                ("textSnap".to_string(), l.text_snap as f64),
            ]),
        );
    }
    if let Some(rb) = world.get::<RigidBody>(e) {
        let b = |v: bool| if v { 1.0 } else { 0.0 };
        // The box the physics builds is the half-extents times the node's
        // world scale; `half_*` stay the authored numbers.
        let scale = floptle_core::world_transform(world, e).scale.abs();
        out.insert(
            "RigidBody".to_string(),
            HashMap::from([
                ("friction".to_string(), rb.friction as f64),
                // Read and write. On an assembly part it is that part's share
                // of the compound, which re-derives its mass, centre of mass
                // and inertia the next tick.
                ("mass".to_string(), rb.mass as f64),
                // Degrees. The steepest surface this body can stand on: past it
                // there is no ground under it and no grip holds it.
                ("slopeLimit".to_string(), rb.slope_limit as f64),
                // 1/0. A capsule's feet pull it down onto ground it walks
                // over; off, it steps off stairs and crests and falls on its
                // own. `node.skipGroundSnap = true` skips it for one tick.
                ("groundSnap".to_string(), b(rb.ground_snap)),
                ("restitution".to_string(), rb.restitution as f64),
                ("gravity".to_string(), b(rb.gravity)),
                // Kinematic (1/0): transform-driven, never falls/pushed, but
                // pushes dynamic bodies. Assignable live (Dynamic ↔ Kinematic
                // — grab an object, ride an elevator). Static mode is
                // authoring-time (the Inspector dropdown; it's a baked
                // collider, not a body, so there's nothing here to toggle).
                ("kinematic".to_string(), b(rb.mode == floptle_core::BodyMode::Kinematic)),
                // Pushbox-only (1/0): the solver never resolves this body's
                // contacts — it integrates its velocity and nothing else. The
                // supported rollback profile; the script owns gravity, ground
                // and separation (`docs/multiplayer.md` §3).
                ("pushboxOnly".to_string(), b(rb.pushbox_only)),
                ("radius".to_string(), rb.radius as f64),
                ("height".to_string(), rb.height as f64),
                // Shape kind: 0 = sphere, 1 = capsule, 2 = box, 3 = polygon,
                // 4 = mesh (the node's own geometry).
                ("shape".to_string(), match rb.kind {
                    floptle_core::BodyKind::Sphere => 0.0,
                    floptle_core::BodyKind::Capsule => 1.0,
                    floptle_core::BodyKind::Box => 2.0,
                    floptle_core::BodyKind::Polygon => 3.0,
                    floptle_core::BodyKind::Mesh => 4.0,
                }),
                ("half_x".to_string(), rb.half_extents[0] as f64),
                ("half_y".to_string(), rb.half_extents[1] as f64),
                ("half_z".to_string(), rb.half_extents[2] as f64),
                // Read-only: what the solver collides with.
                ("worldHalfX".to_string(), (rb.half_extents[0] * scale.x) as f64),
                ("worldHalfY".to_string(), (rb.half_extents[1] * scale.y) as f64),
                ("worldHalfZ".to_string(), (rb.half_extents[2] * scale.z) as f64),
                ("worldRadius".to_string(), rb.world_radius(scale) as f64),
                ("worldHeight".to_string(), rb.world_height(scale) as f64),
                ("lock_x".to_string(), b(rb.lock_pos[0])),
                ("lock_y".to_string(), b(rb.lock_pos[1])),
                ("lock_z".to_string(), b(rb.lock_pos[2])),
                ("lock_rot_x".to_string(), b(rb.lock_rot[0])),
                ("lock_rot_y".to_string(), b(rb.lock_rot[1])),
                ("lock_rot_z".to_string(), b(rb.lock_rot[2])),
                ("two_d".to_string(), b(rb.two_d)),
                // The physics turns it (1/0): a crate tips, a ball rolls.
                ("rotates".to_string(), b(rb.rotates)),
                // Stood up along gravity's up. A character leaving the ground
                // (EVA, swimming, a tumble) turns it off to face what it holds.
                ("alignUp".to_string(), b(rb.align_up)),
            ]),
        );
    }
    if let Some(j) = world.get::<floptle_core::joint::Joint>(e) {
        let b = |v: bool| if v { 1.0 } else { 0.0 };
        out.insert(
            "Joint".to_string(),
            HashMap::from([
                ("motor".to_string(), b(j.motor)),
                // Degrees a second for a hinge or wheel, units a second for a
                // slider; anticlockwise positive.
                ("motorSpeed".to_string(), j.motor_speed as f64),
                ("maxForce".to_string(), j.max_force as f64),
                ("stiffness".to_string(), j.stiffness as f64),
                ("springRate".to_string(), j.spring_rate as f64),
                ("damperBump".to_string(), j.damper_bump as f64),
                ("damperRebound".to_string(), j.damper_rebound as f64),
                ("damping".to_string(), j.damping as f64),
                // Below zero: the length the anchors had when play started.
                ("length".to_string(), j.length as f64),
                ("limit".to_string(), b(j.limit)),
                ("min".to_string(), j.min as f64),
                ("max".to_string(), j.max as f64),
                ("breakForce".to_string(), j.break_force as f64),
                // 1 once it has broken; write 0 to mend it.
                ("broken".to_string(), b(j.broken)),
                // The largest force it carried last step, read-only.
                ("force".to_string(), j.force as f64),
                // A servo or piston: the motor drives to `goal` (degrees for
                // a hinge, units for a slider) instead of at a speed.
                ("servo".to_string(), b(j.servo)),
                ("goal".to_string(), j.goal as f64),
                // Read-only, from the last step: the turn (degrees) or the
                // travel, and how fast it is changing a second.
                ("position".to_string(), j.position as f64),
                ("speed".to_string(), j.speed as f64),
                // A wheel's steering, degrees about its suspension axis.
                ("steer".to_string(), j.steer as f64),
                // Read-only: where it holds on this node and on the other, each
                // in its own node's space, and its axis in the other's.
                ("anchorX".to_string(), j.anchor[0] as f64),
                ("anchorY".to_string(), j.anchor[1] as f64),
                ("anchorZ".to_string(), j.anchor[2] as f64),
                ("otherAnchorX".to_string(), j.other_anchor[0] as f64),
                ("otherAnchorY".to_string(), j.other_anchor[1] as f64),
                ("otherAnchorZ".to_string(), j.other_anchor[2] as f64),
                ("axisX".to_string(), j.axis[0] as f64),
                ("axisY".to_string(), j.axis[1] as f64),
                ("axisZ".to_string(), j.axis[2] as f64),
            ]),
        );
    }
    out
}

/// The component fields still stored in snake_case, so a camelCase write can be
/// recognised as naming one of them rather than inventing a new key. Everything
/// added since the camelCase convention landed is absent from this list by
/// construction — it only ever shrinks.
pub(crate) const LEGACY_SNAKE_FIELDS: &[&str] = &[
    "play_on_start",
    "half_x",
    "half_y",
    "half_z",
    "lock_x",
    "lock_y",
    "lock_z",
    "lock_rot_x",
    "lock_rot_y",
    "lock_rot_z",
    "two_d",
];

/// camelCase → snake_case, for the handful of component fields that predate the
/// camelCase convention (`lock_rot_x`, `half_y`, `play_on_start`).
///
/// Both spellings work on a component handle: the mirror stays single-keyed (so
/// the animation recorder can't produce two tracks for one change) and the
/// camelCase name a script writes is normalised on the way in. Returns None when
/// the field has no uppercase letters — nothing to translate.
pub(crate) fn snake_of(field: &str) -> Option<String> {
    if !field.chars().any(|c| c.is_ascii_uppercase()) {
        return None;
    }
    let mut out = String::with_capacity(field.len() + 3);
    for c in field.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// Format a Lua number the way `tostring` would (integers without the `.0`).
pub(crate) fn format_lua_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// Which of four corners/edges a `radiusTL`/`borderB`-style field addresses.
/// `suffixes` is in the stored order — `[TL, TR, BR, BL]` for corners,
/// `[L, T, R, B]` for edges. An unmatched suffix falls back to 0 rather than
/// panicking; the callers only pass names they already matched.
fn quad_index(field: &str, suffixes: [&str; 4]) -> usize {
    suffixes.iter().position(|s| field.ends_with(s)).unwrap_or(0)
}

/// Which RGBA channel a `fillR`/`textG`/`tintA`-style field addresses.
fn rgba_index(field: &str) -> usize {
    match field.as_bytes().last() {
        Some(b'R') => 0,
        Some(b'G') => 1,
        Some(b'B') => 2,
        _ => 3,
    }
}

/// Apply a `node:getcomponent(name).field = value` write back to the ECS (mirror of
/// [`mirror_components`]). Unknown component/field names are ignored.
/// Make `ent` the one active camera: every other camera's `active` goes off.
/// Authority is exclusive: with two `active` cameras the game view renders
/// from whichever the query reaches first, which is not a decision anybody
/// made. `ent` itself is left for the caller to set.
pub(crate) fn make_only_active_camera(world: &mut World, ent: Entity) {
    let others: Vec<Entity> = world
        .query::<Matter>()
        .filter_map(|(c, m)| (c != ent && matches!(m, Matter::Camera { active: true, .. })).then_some(c))
        .collect();
    for c in others {
        if let Some(Matter::Camera { active, .. }) = world.get_mut::<Matter>(c) {
            *active = false;
        }
    }
}

pub fn apply_component_field(world: &mut World, ent: Entity, comp: &str, field: &str, val: f64) {
    // `Material:<object>` addresses ONE part of a model's materials. Matching on
    // the head lets the same arm serve a whole node and one of its parts, which
    // is the point of the namespace: everything that can already do this to a
    // Material can do it to a part without knowing that is what it is doing.
    let comp_head =
        if comp.starts_with(OBJECT_MATERIAL_PREFIX) { OBJECT_MATERIAL_PREFIX } else { comp };
    match comp_head {
        "UiElement" => {
            if let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(ent) {
                let v = val as f32;
                match field {
                    "visible" => spec.visible = val != 0.0,
                    "opacity" => spec.opacity = v.clamp(0.0, 1.0),
                    "posX" | "posY" => {
                        let i = usize::from(field == "posY");
                        match &mut spec.place {
                            floptle_ui::Place::Free { pos } => pos[i] = v,
                            floptle_ui::Place::Pin { offset, .. } => offset[i] = v,
                            floptle_ui::Place::Stretch { margin, .. } => margin[i] = v,
                        }
                    }
                    "width" | "height" => {
                        let i = usize::from(field == "height");
                        // Keep the axis's sizing mode; a Fit axis becomes Fixed.
                        spec.size[i] = match spec.size[i] {
                            floptle_ui::Size::Pct(_) => floptle_ui::Size::Pct(v),
                            floptle_ui::Size::Grow(_) => floptle_ui::Size::Grow(v),
                            _ => floptle_ui::Size::Fixed(v),
                        };
                    }
                    // Writing the bare name sets ALL four — "make this pill
                    // shaped" stays one line. The indexed names below reach a
                    // single corner or edge.
                    "radius" => {
                        if let Some(s) = &mut spec.shape {
                            s.radius = floptle_ui::Corners::all(v);
                        }
                    }
                    "border" => {
                        if let Some(s) = &mut spec.shape {
                            s.border = floptle_ui::Sides::all(v);
                        }
                    }
                    "radiusTL" | "radiusTR" | "radiusBR" | "radiusBL" => {
                        if let Some(s) = &mut spec.shape {
                            s.radius[quad_index(field, ["TL", "TR", "BR", "BL"])] = v;
                        }
                    }
                    "borderL" | "borderT" | "borderR" | "borderB" => {
                        if let Some(s) = &mut spec.shape {
                            s.border[quad_index(field, ["L", "T", "R", "B"])] = v;
                        }
                    }
                    "fillR" | "fillG" | "fillB" | "fillA" => {
                        if let Some(s) = &mut spec.shape {
                            s.fill[rgba_index(field)] = v;
                        }
                    }
                    "disabled" => spec.disabled = val != 0.0,
                    "selected" => spec.selected = val != 0.0,
                    "order" => spec.order = v.round() as i32,
                    "focusable" => spec.focusable = val != 0.0,
                    "rotation" => spec.rotation = v,
                    "scaleX" => spec.scale[0] = v,
                    "scaleY" => spec.scale[1] = v,
                    "groupR" | "groupG" | "groupB" | "groupA" => {
                        spec.tint[rgba_index(field)] = v;
                    }
                    "tracking" => {
                        if let Some(t) = &mut spec.text {
                            t.tracking = v;
                        }
                    }
                    "textSize" => {
                        if let Some(t) = &mut spec.text {
                            t.size = v;
                        }
                    }
                    "textR" | "textG" | "textB" | "textA" => {
                        if let Some(t) = &mut spec.text {
                            t.color[rgba_index(field)] = v;
                        }
                    }
                    "tintR" | "tintG" | "tintB" | "tintA" => {
                        if let Some(img) = &mut spec.image {
                            img.tint[rgba_index(field)] = v;
                        }
                    }
                    // Spritesheet cell — animate (stepped) for sprite animation.
                    "cell" => {
                        if let Some(img) = &mut spec.image {
                            img.cell = val.max(0.0) as u32;
                        }
                    }
                    // Scroll-view position (the wheel drives it too; the input
                    // pass clamps to the content every frame).
                    "scrollY" => {
                        if let Some(sc) = &mut spec.scroll {
                            sc.offset = v.max(0.0);
                        }
                    }
                    "scrollX" => {
                        if let Some(sc) = &mut spec.scroll {
                            sc.offset_x = v.max(0.0);
                        }
                    }
                    "scrollFade" => {
                        if let Some(sc) = &mut spec.scroll {
                            sc.fade = v.max(0.0);
                        }
                    }
                    "toggle" => spec.toggle = val != 0.0,
                    "count" => {
                        if let Some(r) = &mut spec.repeater {
                            r.count = val.max(0.0) as u32;
                        }
                    }
                    _ => {}
                }
            }
        }
        "UiSlider" => {
            if let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(ent)
                && let Some(s) = &mut spec.slider
            {
                match field {
                    "value" => s.value = val as f32,
                    "min" => s.min = val as f32,
                    "max" => s.max = val as f32,
                    _ => {}
                }
            }
        }
        "CloudLayer" => {
            if let Some(c) = world.get_mut::<floptle_core::CloudLayer>(ent) {
                c.set_number(field, val);
            }
        }
        // Every number `mirror_components` reads back, written the same way
        // `setCelestial` writes it.
        "CelestialBody" => {
            if let Some(c) = world.get_mut::<floptle_core::CelestialBody>(ent) {
                let v = val as f32;
                match field {
                    "mu" => c.mu = val,
                    "bodyRadius" => c.body_radius = val,
                    "soi" => c.soi = val,
                    "a" => c.a = val,
                    "e" => c.e = val,
                    "i" => c.i = val,
                    "lan" => c.lan = val,
                    "argPe" => c.arg_pe = val,
                    "m0" => c.m0 = val,
                    "atmoColorR" => c.atmo_color[0] = v.max(0.0),
                    "atmoColorG" => c.atmo_color[1] = v.max(0.0),
                    "atmoColorB" => c.atmo_color[2] = v.max(0.0),
                    "atmoHeight" => c.atmo_height = val.max(0.0),
                    "atmoDensity" => c.atmo_density = v.max(0.0),
                    "clouds" => c.clouds = v.clamp(0.0, 1.0),
                    "cloudColorR" => c.cloud_color[0] = v.max(0.0),
                    "cloudColorG" => c.cloud_color[1] = v.max(0.0),
                    "cloudColorB" => c.cloud_color[2] = v.max(0.0),
                    "cloudDarkness" => c.cloud_darkness = v.clamp(0.0, 1.0),
                    "cloudHeight" => c.cloud_height = v.clamp(0.01, 1.0),
                    "aureoleSize" => c.aureole_size = v.max(0.0),
                    "aureole" => c.aureole = v.max(0.0),
                    "luminosity" => c.luminosity = v.max(0.0),
                    "starColorR" => c.star_color[0] = v.max(0.0),
                    "starColorG" => c.star_color[1] = v.max(0.0),
                    "starColorB" => c.star_color[2] = v.max(0.0),
                    "occluderRadius" => c.occluder_radius = val.max(0.0),
                    "reach" => c.reach = val.max(0.0),
                    _ => {}
                }
            }
        }
        "Camera" => {
            // Turning one camera on turns every other one off, as
            // `setCamera{ active = true }` and the Inspector do.
            if field == "active" && val != 0.0 && matches!(world.get::<Matter>(ent), Some(Matter::Camera { .. })) {
                make_only_active_camera(world, ent);
            }
            if let Some(Matter::Camera {
                fov_y,
                active,
                target_w,
                target_h,
                target_hz,
                ortho_height,
                near,
                far,
                ..
            }) = world.get_mut::<Matter>(ent)
            {
                match field {
                    "fovY" => *fov_y = (val as f32).clamp(0.05, 3.0),
                    // A view distance: past `far` nothing is drawn. Kept a
                    // usable pair, the far plane always past the near one.
                    "near" => (*near, *far) = Matter::clamp_camera_planes(val as f32, *far),
                    "far" => (*near, *far) = Matter::clamp_camera_planes(*near, val as f32),
                    // A 2D camera's zoom. `fovY` is what an orthographic camera
                    // does not have, so without this the one thing a flat game
                    // wants to animate about its camera had no route at all —
                    // and `fovY` was offered where it does nothing.
                    "orthoHeight" => *ortho_height = Matter::clamp_ortho_height(val as f32),
                    "active" => *active = val != 0.0,
                    // The live-mirror spelling of the same three fields
                    // `node:setCamera{...}` sets, so a game can
                    // drop a target's rate while it is behind a wall.
                    "width" => {
                        let (w, _) = Matter::clamp_target_size(val.max(0.0) as u32, *target_h);
                        *target_w = w;
                    }
                    "height" => {
                        let (_, h) = Matter::clamp_target_size(*target_w, val.max(0.0) as u32);
                        *target_h = h;
                    }
                    "hz" => *target_hz = (val as f32).clamp(0.0, 240.0),
                    _ => {}
                }
            }
        }
        "Skybox" => {
            if let Some(Matter::Skybox { color, tint, .. }) = world.get_mut::<Matter>(ent) {
                let v = (val as f32).max(0.0);
                match field {
                    "colorR" => color[0] = v,
                    "colorG" => color[1] = v,
                    "colorB" => color[2] = v,
                    "tintR" => tint[0] = v,
                    "tintG" => tint[1] = v,
                    "tintB" => tint[2] = v,
                    _ => {}
                }
            }
        }
        // The node's tint, per channel — what an animation lane keys.
        "Tint" => {
            let t = world.get::<floptle_core::Tint>(ent).copied().unwrap_or_default();
            let mut t = t;
            let v = val as f32;
            match field {
                "r" => t.color[0] = v,
                "g" => t.color[1] = v,
                "b" => t.color[2] = v,
                "alpha" | "opacity" => t.alpha = v,
                _ => return,
            }
            // Back to white at full opacity IS no tint. Dropping the component
            // rather than storing an identity keeps it out of scenes that
            // finished with it — the same rule `Sorting` and `Parallax` follow.
            if t.is_identity() {
                world.remove::<floptle_core::Tint>(ent);
            } else {
                world.insert(ent, t);
            }
        }
        // The Sprite node's own numbers — see the matching arm in
        // `mirror_components`, which is also where the name is explained.
        "Sprite" => {
            if let Some(Matter::Sprite { ppu, size, flip_x, flip_y, pivot, .. }) =
                world.get_mut::<Matter>(ent)
            {
                let v = val as f32;
                match field {
                    // Zero is meaningful: it is "size me by `size` instead", the
                    // escape hatch for art that is not pixel art. Negative is
                    // not, and a lane easing through zero would otherwise mirror
                    // the sprite at the halfway point.
                    "ppu" => *ppu = if v.is_finite() { v.max(0.0) } else { *ppu },
                    "size" => *size = if v.is_finite() { v.max(1e-4) } else { *size },
                    // Written as a number because every lane is: anything past
                    // the halfway point is flipped, so a stepped key of 0 or 1
                    // does the obvious thing and an eased one flips once.
                    "flipX" => *flip_x = val >= 0.5,
                    "flipY" => *flip_y = val >= 0.5,
                    // Not clamped to 0..1 — an origin outside the sprite is a
                    // legitimate thing to want — but not-a-number is not a
                    // pivot, and one would take the quad's whole geometry with
                    // it for the rest of the session.
                    "pivotX" if v.is_finite() => pivot[0] = v,
                    "pivotY" if v.is_finite() => pivot[1] = v,
                    _ => {}
                }
            }
        }
        "UiLayer" => {
            if let Some(l) = world.get_mut::<floptle_ui::UiLayer>(ent) {
                match field {
                    "enabled" => l.enabled = val != 0.0,
                    "z" => l.z = val as i32,
                    "designHeight" => l.design_height = (val as f32).max(1.0),
                    // A settings screen that offers a pixel-perfect mode writes
                    // this; 0 turns it off.
                    "textSnap" => l.text_snap = (val as f32).clamp(0.0, 64.0),
                    "worldSpace" => {
                        l.space = if val != 0.0 {
                            floptle_ui::UiSpace::World
                        } else {
                            floptle_ui::UiSpace::Screen
                        };
                    }
                    _ => {}
                }
            }
        }
        "ParticleSystem" => {
            if let Some(ps) = world.get_mut::<ParticleSystem>(ent)
                && field == "play_on_start"
            {
                ps.play_on_start = val != 0.0;
            }
        }
        // The spritesheet frame — a plain uniform-cheap write, so a script can
        // step it every tick (`face:getcomponent("Material").cell = f`) and an
        // animation clip can key it on a stepped track.
        //
        // `Material:<object>` lands here too and writes ONE part of a model's
        // materials; `material_target` is what turns the name into the material.
        "Material" | OBJECT_MATERIAL_PREFIX => {
            // **The cell first, and not through the Material borrow.** On a
            // Sprite node it belongs to the node; see `set_sprite_cell`.
            //
            // Only for the node's OWN material: a per-object override has its
            // own `cell` (it is a whole material, and the mirror publishes it),
            // and routing that through the node would put one part's frame on
            // the whole node.
            if field == "cell" && comp == "Material" {
                set_sprite_cell(world, ent, val.max(0.0) as u32);
                return;
            }
            if let Some(m) = material_target(world, ent, comp, MATERIAL_NUM_FIELDS.contains(&field), false)
            {
                let n = val.max(0.0) as u32;
                match field {
                    "cell" => m.cell = n,
                    // At least one, like every reader of these. Stored as 0 they
                    // read back as 1 through `Material::sheet()`, which leaves a
                    // permanent difference between what was written and what is
                    // read — and record diffs the two every frame.
                    "sheetCols" => m.sheet_cols = n.max(1),
                    "sheetRows" => m.sheet_rows = n.max(1),
                    // The PBR scalars, on the same cheap per-tick write path —
                    // so a script can rust a surface over, wet a floor down, or
                    // key roughness on a property track.
                    "roughness" => m.roughness = val as f32,
                    "metallic" => m.metallic = val as f32,
                    "normalStrength" => m.normal_strength = val as f32,
                    "occlusionStrength" => m.occlusion_strength = val as f32,
                    "reflectivity" => m.reflectivity = val as f32,
                    "transmission" => m.transmission = (val as f32).clamp(0.0, 1.0),
                    "ior" => m.ior = (val as f32).clamp(1.0, 3.0),
                    "thickness" => m.thickness = (val as f32).clamp(0.0, 100.0),
                    "sway" => m.sway = (val as f32).clamp(0.0, 100.0),
                    "backlight" => m.backlight = (val as f32).clamp(0.0, 1.0),
                    "nearFadeStart" => m.near_fade[0] = (val as f32).max(0.0),
                    "nearFadeEnd" => m.near_fade[1] = (val as f32).max(0.0),
                    "jitter" => m.retro.jitter = val as f32,
                    // The look. These were reachable from `setMaterial` and
                    // from nowhere else, which quietly meant **not animatable**
                    // — the timeline keys what this function can write. Fading a
                    // material out is the ordinary case and had no route.
                    // Two spellings on purpose. The Inspector says "opacity",
                    // `node:setMaterial` says `alpha`, and neither is going to
                    // be renamed for the other — so both are accepted here
                    // rather than a translation layer sitting between the
                    // animation system and the ECS, which is a thing to get
                    // wrong at every call site instead of once.
                    // A fade is a blend, as from setMaterial.
                    "alpha" | "opacity" => m.fade_to(val as f32),
                    "ambient" => m.ambient = val as f32,
                    "r" => m.color[0] = val as f32,
                    "g" => m.color[1] = val as f32,
                    "b" => m.color[2] = val as f32,
                    "emissiveR" => m.emissive[0] = val as f32,
                    "emissiveG" => m.emissive[1] = val as f32,
                    "emissiveB" => m.emissive[2] = val as f32,
                    "emissiveStrength" => m.emissive_strength = val as f32,
                    "specularR" => m.specular[0] = val as f32,
                    "specularG" => m.specular[1] = val as f32,
                    "specularB" => m.specular[2] = val as f32,
                    "specularStrength" => m.specular_strength = val as f32,
                    "shininess" => m.shininess = val as f32,
                    "rimR" => m.rim[0] = val as f32,
                    "rimG" => m.rim[1] = val as f32,
                    "rimB" => m.rim[2] = val as f32,
                    "rimStrength" => m.rim_strength = val as f32,
                    // Flags, as 0/1. Keyed on a step lane they are a switch on
                    // the timeline — a material that goes fullbright for three
                    // frames is a hit flash.
                    "unlit" => m.unlit = val != 0.0,
                    "fog" => m.fog = val != 0.0,
                    _ => {}
                }
            }
        }
        "PointLight" => {
            if let Some(Matter::PointLight {
                color,
                intensity,
                range,
                shape,
                shadows,
                spot_angle,
                spot_softness,
                fog,
            }) = world.get_mut::<Matter>(ent)
            {
                use floptle_core::LightShape as LS;
                let v = (val as f32).max(0.0);
                match field {
                    "intensity" => *intensity = val as f32,
                    "range" => *range = val as f32,
                    "r" => color[0] = val as f32,
                    "g" => color[1] = val as f32,
                    "b" => color[2] = val as f32,
                    // Switching kind keeps the size where the two shapes have
                    // one, so a script cross-fading a window into a bulb does
                    // not have to restate its dimensions to avoid a flash.
                    "shape" => *shape = light_shape_from_id(val, shape.extent()),
                    "shadows" => *shadows = val != 0.0,
                    // Aiming it. `spotAngle` is the full cone in degrees, and
                    // 180 or more is the omnidirectional lamp this has always
                    // been — so `light.spotAngle = 180` is how a script opens a
                    // spot back up, and there is no second flag to remember.
                    "spotAngle" => {
                        *spot_angle = if val >= floptle_core::OMNI_ANGLE as f64 {
                            floptle_core::OMNI_ANGLE
                        } else {
                            (val as f32).max(floptle_core::MIN_SPOT_ANGLE)
                        }
                    }
                    "spotSoftness" => *spot_softness = (val as f32).clamp(0.0, 1.0),
                    "fog" => *fog = v,
                    // A dimension write lands only on a shape that has it. A
                    // zero would collapse the emitter into a degenerate polygon,
                    // so every one of these has a floor.
                    "radius" => match shape {
                        LS::Sphere { radius } | LS::Disk { radius, .. } => *radius = v.max(0.001),
                        _ => {}
                    },
                    "width" => {
                        if let LS::Rect { width, .. } = shape {
                            *width = v.max(0.001);
                        }
                    }
                    "height" => {
                        if let LS::Rect { height, .. } = shape {
                            *height = v.max(0.001);
                        }
                    }
                    "length" => {
                        if let LS::Tube { length, .. } = shape {
                            *length = v.max(0.001);
                        }
                    }
                    "thickness" => {
                        if let LS::Tube { radius, .. } = shape {
                            *radius = v.max(0.001);
                        }
                    }
                    "twoSided" => match shape {
                        LS::Rect { two_sided, .. } | LS::Disk { two_sided, .. } => {
                            *two_sided = val != 0.0;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        // The post chain, so a cutscene can push a vignette or dim the bloom.
        // Unlike the sky these are typed knobs rather than a
        // shader's uniforms, so they come through the component route.
        "PostProcess" => {
            if let Some(Matter::PostProcess {
                tonemap,
                enabled,
                bloom,
                bloom_threshold,
                bloom_intensity,
                vignette,
                vignette_strength,
                vignette_radius,
                ao,
                ao_strength,
                ao_radius,
                posterize_bands,
                posterize_dither,
                posterize_chroma,
                dof_focus,
                dof_range,
                dof_near_range,
                dof_max_blur,
                dof_blades,
                dof_blade_rotation,
                dof_highlight,
                dof_quality,
                dof_show_focus,
            motion_blur,
            motion_samples,
            exposure,
            contrast,
            saturation,
            temperature,
            tint,
            lift,
            grade_gamma,
            gain,
            aberration,
            distortion,
            grain,
            ..
            }) = world.get_mut::<Matter>(ent)
            {
                let v = val as f32;
                match field {
                    "enabled" => *enabled = val != 0.0,
                    "bloom" => *bloom = val != 0.0,
                    "bloomThreshold" => *bloom_threshold = v.max(0.0),
                    "bloomIntensity" => *bloom_intensity = v.max(0.0),
                    "vignette" => *vignette = val != 0.0,
                    "vignetteStrength" => *vignette_strength = v.clamp(0.0, 1.0),
                    "vignetteRadius" => *vignette_radius = v.max(0.0),
                    "aoStrength" => *ao_strength = v.clamp(0.0, 1.0),
                    "aoRadius" => *ao_radius = v.max(0.0),
                    // 0 off / 1 screen space / 2 SDF. Off, or a strength of
                    // 0, runs no AO pass at all: a settings screen's "off"
                    // saves what the pass costs.
                    "aoMode" => *ao = ao_mode_of(val),
                    // 0 and 1 both mean off, and the field is a count, so a
                    // negative from Lua must not wrap into a huge one.
                    "posterizeBands" => *posterize_bands = val.max(0.0) as u32,
                    // 0 clip / 1 Reinhard / 2 aces / 3 AgX.
                    "tonemap" => *tonemap = val.clamp(0.0, 3.0) as u32,
                    "posterizeDither" => *posterize_dither = val != 0.0,
                    // step brightness and keep the colour,
                    // so a warm light does not band into hues nobody chose.
                    "posterizeChroma" => *posterize_chroma = val != 0.0,
                    // Depth of field. Every one clamped where it has a range and
                    // floored at 0 where it is a count, so a negative from Lua
                    // cannot wrap into an enormous one.
                    "dofFocus" => *dof_focus = v.max(0.0),
                    "dofRange" => *dof_range = v.max(0.01),
                    // 0 is meaningful here: it means "half the far range".
                    "dofNearRange" => *dof_near_range = v.max(0.0),
                    "dofBlur" => *dof_max_blur = v.clamp(0.0, 64.0),
                    "dofBlades" => *dof_blades = val.clamp(0.0, 12.0) as u32,
                    "dofBladeAngle" => *dof_blade_rotation = v,
                    "dofHighlight" => *dof_highlight = v.max(0.0),
                    "dofSamples" => *dof_quality = val.clamp(0.0, 64.0) as u32,
                    "dofShowFocus" => *dof_show_focus = val != 0.0,
                    "motionBlur" => *motion_blur = v.clamp(0.0, 1.0),
                    "motionSamples" => *motion_samples = val.clamp(0.0, 32.0) as u32,
                    // The Inspector's slider ranges, so a script cannot push a
                    // knob somewhere the editor could never show it.
                    "exposure" => *exposure = v.clamp(-4.0, 4.0),
                    "contrast" => *contrast = v.clamp(0.0, 3.0),
                    "saturation" => *saturation = v.clamp(0.0, 3.0),
                    "temperature" => *temperature = v.clamp(-1.0, 1.0),
                    "tint" => *tint = v.clamp(-1.0, 1.0),
                    "lift" => *lift = v.clamp(-0.5, 0.5),
                    "gradeGamma" => *grade_gamma = v.clamp(0.2, 3.0),
                    "gain" => *gain = v.clamp(0.0, 3.0),
                    "aberration" => *aberration = v.clamp(0.0, 2.0),
                    // Signed: negative pincushions.
                    "distortion" => *distortion = v.clamp(-0.5, 0.5),
                    "grain" => *grain = v.clamp(0.0, 1.0),
                    _ => {}
                }
            }
        }
        // Baked GI (`Matter::LightProbes`). Only the knobs that take effect
        // Without a re-bake are here: intensity, leak rejection, the surface
        // offset and the master switch. `bounces`, `quality` and `spacing`
        // describe how to bake and would do nothing at all from a script, so
        // offering them would be offering a lie.
        "LightProbes" => {
            if let Some(Matter::LightProbes { enabled, intensity, leak, normal_bias, .. }) =
                world.get_mut::<Matter>(ent)
            {
                let v = val as f32;
                match field {
                    "enabled" => *enabled = val != 0.0,
                    "intensity" => *intensity = v.max(0.0),
                    "leak" => *leak = v.max(0.0),
                    "normalBias" => *normal_bias = v.max(0.0),
                    _ => {}
                }
            }
        }
        // A reflection probe, on the same terms as the volume above: the knobs
        // that change what a captured room looks like are here, and the box —
        // which decides what was captured in the first place — is not.
        "ReflectionProbe" => {
            if let Some(Matter::ReflectionProbe { enabled, intensity, fade, .. }) =
                world.get_mut::<Matter>(ent)
            {
                let v = val as f32;
                match field {
                    "enabled" => *enabled = val != 0.0,
                    "intensity" => *intensity = v.max(0.0),
                    "fade" => *fade = v.max(0.0),
                    _ => {}
                }
            }
        }
        // The Lighting node. Clamped where a value has a range
        // and left alone where it does not: a colour channel above 1 is a
        // legitimate over-bright, and `ambient2d*` above 1 is how you blow a
        // flat scene out on purpose.
        "Light" => {
            if let Some(l) = world.get_mut::<floptle_core::Light>(ent) {
                let v = val as f32;
                match field {
                    "directionX" => l.direction[0] = v,
                    "directionY" => l.direction[1] = v,
                    "directionZ" => l.direction[2] = v,
                    "stars" => l.stars = val != 0.0,
                    "keyOverride" => l.key_override = val != 0.0,
                    "keyOverrideColor" => l.key_override_color = val != 0.0,
                    "colorR" => l.color[0] = v.max(0.0),
                    "colorG" => l.color[1] = v.max(0.0),
                    "colorB" => l.color[2] = v.max(0.0),
                    "intensity" => l.intensity = v.max(0.0),
                    "ambientR" => l.ambient[0] = v.max(0.0),
                    "ambientG" => l.ambient[1] = v.max(0.0),
                    "ambientB" => l.ambient[2] = v.max(0.0),
                    "ambient2dR" => l.ambient_2d[0] = v.max(0.0),
                    "ambient2dG" => l.ambient_2d[1] = v.max(0.0),
                    "ambient2dB" => l.ambient_2d[2] = v.max(0.0),
                    "shadows2d" => l.shadows_2d = val != 0.0,
                    "shadowStep2d" => l.shadow_step_2d = v.clamp(1.0, 8.0),
                    "shadows" => l.shadows = val != 0.0,
                    "shadowSoftness" => l.shadow_softness = v.clamp(0.0, 1.0),
                    "shadowStrength" => l.shadow_strength = v.clamp(0.0, 1.0),
                    "shadowTintR" => l.shadow_tint[0] = v.clamp(0.0, 1.0),
                    "shadowTintG" => l.shadow_tint[1] = v.clamp(0.0, 1.0),
                    "shadowTintB" => l.shadow_tint[2] = v.clamp(0.0, 1.0),
                    // A count, so a negative from Lua must not wrap into a huge
                    // one — the same care `posterizeBands` takes above.
                    "shadowQuantize" => l.shadow_quantize = val.max(0.0) as u32,
                    "shadowDither" => l.shadow_dither = val != 0.0,
                    "shadowDistance" => l.shadow_distance = v.max(0.0),
                    "shadowSteps" => l.shadow_steps = (v.max(8.0) as u32).min(64),
                    "shadowMap" => l.shadow_map = val != 0.0,
                    // A power of two from 512 to 4096; the map is made again
                    // at the new size on the next frame.
                    "shadowMapSize" => l.shadow_map_size = (val.clamp(512.0, 4096.0) as u32).next_power_of_two(),
                    // 0 is one map; the near cascade reaches at most as far
                    // as the shadow map itself can.
                    "shadowNearDistance" => l.shadow_near_distance = v.clamp(0.0, 400.0),
                    "shadowNearAlways" => l.shadow_near_always = val != 0.0,
                    "shadowNormalOffset" => l.shadow_normal_offset = v.clamp(0.0, 16.0),
                    "shadowDepthBias" => l.shadow_depth_bias = v.clamp(0.0, 16.0),
                    // Degrees; 0 follows the sun every frame.
                    "shadowSunStep" => l.shadow_sun_step = v.clamp(0.0, 5.0),
                    "contactShadows" => l.contact_shadows = val != 0.0,
                    "contactLength" => l.contact_length = v.clamp(0.01, 20.0),
                    "contactSteps" => l.contact_steps = (val.max(2.0) as u32).min(32),
                    "contactStrength" => l.contact_strength = v.clamp(0.0, 1.0),
                    "reflections" => l.reflections = val != 0.0,
                    "reflectionDistance" => l.reflection_distance = v.clamp(0.1, 500.0),
                    "reflectionSteps" => l.reflection_steps = (val.max(8.0) as u32).min(64),
                    "reflectionThickness" => l.reflection_thickness = v.clamp(0.01, 20.0),
                    "reflectionClamp" => l.reflection_clamp = v.clamp(0.0, 10_000.0),
                    "refractionLayers" => {
                        l.refraction_layers = (val.max(1.0) as u32)
                            .min(floptle_core::Light::MAX_REFRACTION_LAYERS)
                    }
                    "fog" => l.fog = val != 0.0,
                    "fogColorR" => l.fog_color[0] = v.max(0.0),
                    "fogColorG" => l.fog_color[1] = v.max(0.0),
                    "fogColorB" => l.fog_color[2] = v.max(0.0),
                    "fogStart" => l.fog_start = v.max(0.0),
                    "fogEnd" => l.fog_end = v.max(0.0),
                    "fogDither" => l.fog_dither = val != 0.0,
                    "fogDitherStrength" => l.fog_dither_strength = v.clamp(0.0, 1.0),
                    "fogVolumetric" => l.fog_volumetric = val != 0.0,
                    "fogDensity" => l.fog_density = v.max(0.0),
                    "fogHeight" => l.fog_height = v,
                    "fogFalloff" => l.fog_falloff = v.max(0.0),
                    "fogNoise" => l.fog_noise = v.clamp(0.0, 1.0),
                    "fogNoiseScale" => l.fog_noise_scale = v.max(0.001),
                    "fogLight" => l.fog_light = v.max(0.0),
                    "fogAnisotropy" => l.fog_anisotropy = v.clamp(-0.95, 0.95),
                    "fogSun" => l.fog_sun = v.max(0.0),
                    "fogLamps" => l.fog_lamps = v.max(0.0),
                    "fogAmbient" => l.fog_ambient = v.max(0.0),
                    "fogClamp" => l.fog_clamp = v.max(0.0),
                    "fogNormalize" => l.fog_normalize = val != 0.0,
                    "fogSteps" => l.fog_steps = (val.max(2.0) as u32).min(64),
                    "fogShafts" => l.fog_shafts = val != 0.0,
                    "fogShaftsMap" => l.fog_shafts_map = val != 0.0,
                    "fogSky" => l.fog_sky = v.clamp(0.0, 1.0),
                    "fogFollowsBody" => l.fog_follows_body = val != 0.0,
                    // 0 (or anything not above it) turns the cache off.
                    "skyCacheReach" => {
                        l.sky_cache_reach = floptle_core::Light { sky_cache_reach: v, ..Default::default() }.sky_cache().unwrap_or(0.0)
                    }
                    _ => {}
                }
            }
        }
        "AudioSource" => {
            if let Some(src) = world.get_mut::<floptle_audio::AudioSource>(ent) {
                let p = &mut src.params;
                match field {
                    "volume" => p.volume = (val as f32).clamp(0.0, 4.0),
                    "pitch" => p.pitch = (val as f32).clamp(0.05, 8.0),
                    "pan" => p.pan = (val as f32).clamp(-1.0, 1.0),
                    "minDistance" => p.min_distance = (val as f32).max(0.01),
                    "maxDistance" => p.max_distance = (val as f32).max(0.02),
                    "playOnStart" => src.play_on_start = val != 0.0,
                    "mode" => {
                        p.mode = match val as i64 {
                            1 => floptle_audio::SpatialMode::Distance,
                            2 => floptle_audio::SpatialMode::Flat,
                            _ => floptle_audio::SpatialMode::Spatial,
                        }
                    }
                    "falloff" => {
                        p.falloff = match val as i64 {
                            1 => floptle_audio::Falloff::Linear,
                            2 => floptle_audio::Falloff::Exponential,
                            _ => floptle_audio::Falloff::Inverse,
                        }
                    }
                    "endBehavior" => {
                        p.end = match val as i64 {
                            1 => floptle_audio::EndBehavior::Destroy,
                            2 => floptle_audio::EndBehavior::Loop,
                            _ => floptle_audio::EndBehavior::Stop,
                        }
                    }
                    _ => {}
                }
            }
        }
        "RigidBody" => {
            if let Some(rb) = world.get_mut::<RigidBody>(ent) {
                match field {
                    "friction" => rb.friction = val as f32,
                    // Never zero or below: an inverse mass of infinity is a
                    // body that any touch flings out of the world.
                    "mass" => rb.mass = (val as f32).max(1e-3),
                    "slopeLimit" => rb.slope_limit = (val as f32).clamp(0.0, 90.0),
                    "groundSnap" => rb.ground_snap = val != 0.0,
                    "restitution" => rb.restitution = val as f32,
                    "gravity" => rb.gravity = val != 0.0,
                    // Live Dynamic ↔ Kinematic (the sim re-reads the mode each
                    // tick). Never touches a Static body — that's a baked
                    // collider with no live body to switch.
                    "kinematic" => {
                        if rb.mode != floptle_core::BodyMode::Static {
                            rb.mode = if val != 0.0 {
                                floptle_core::BodyMode::Kinematic
                            } else {
                                floptle_core::BodyMode::Dynamic
                            };
                        }
                    }
                    "pushboxOnly" => rb.pushbox_only = val != 0.0,
                    "radius" => rb.radius = val as f32,
                    "height" => rb.height = val as f32,
                    "shape" => {
                        rb.kind = match val as i64 {
                            0 => floptle_core::BodyKind::Sphere,
                            1 => floptle_core::BodyKind::Capsule,
                            3 => floptle_core::BodyKind::Polygon,
                            4 => floptle_core::BodyKind::Mesh,
                            _ => floptle_core::BodyKind::Box,
                        }
                    }
                    "half_x" => rb.half_extents[0] = val as f32,
                    "half_y" => rb.half_extents[1] = val as f32,
                    "half_z" => rb.half_extents[2] = val as f32,
                    "lock_x" => rb.lock_pos[0] = val != 0.0,
                    "lock_y" => rb.lock_pos[1] = val != 0.0,
                    "lock_z" => rb.lock_pos[2] = val != 0.0,
                    "lock_rot_x" => rb.lock_rot[0] = val != 0.0,
                    "lock_rot_y" => rb.lock_rot[1] = val != 0.0,
                    "lock_rot_z" => rb.lock_rot[2] = val != 0.0,
                    "two_d" => rb.two_d = val != 0.0,
                    "rotates" => rb.rotates = val != 0.0,
                    "alignUp" => rb.align_up = val != 0.0,
                    _ => {}
                }
            }
        }
        "Joint" => {
            if let Some(j) = world.get_mut::<floptle_core::joint::Joint>(ent) {
                match field {
                    "motor" => j.motor = val != 0.0,
                    "motorSpeed" => j.motor_speed = val as f32,
                    "maxForce" => j.max_force = (val as f32).max(0.0),
                    "stiffness" => j.stiffness = (val as f32).max(0.0),
                    "springRate" => j.spring_rate = (val as f32).max(0.0),
                    "damperBump" => j.damper_bump = (val as f32).max(0.0),
                    "damperRebound" => j.damper_rebound = (val as f32).max(0.0),
                    "damping" => j.damping = (val as f32).max(0.0),
                    "length" => j.length = val as f32,
                    "limit" => j.limit = val != 0.0,
                    "min" => j.min = val as f32,
                    "max" => j.max = val as f32,
                    "breakForce" => j.break_force = (val as f32).max(0.0),
                    "broken" => j.broken = val != 0.0,
                    "servo" => j.servo = val != 0.0,
                    "goal" => j.goal = val as f32,
                    "steer" => j.steer = val as f32,
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Every spelling of a three-component value the docs promise: a `vec3`, an
/// `{x=,y=,z=}` table, an array `{1,2,3}`, and — for colours, which is what most
/// of these fields are — `{r=,g=,b=}`. `{r,g,b}` was documented in `floptle.lua`
/// and named in this function's own error message while being the one shape it
/// refused.
fn triple_of(v: &Value) -> Option<[f64; 3]> {
    if let Some(p) = crate::math_api::vec3_of(v) {
        return Some([p.x, p.y, p.z]);
    }
    if let Value::Table(t) = v {
        if let (Ok(Some(r)), Ok(Some(g)), Ok(Some(b))) = (
            t.get::<Option<f64>>("r"),
            t.get::<Option<f64>>("g"),
            t.get::<Option<f64>>("b"),
        ) {
            // Alpha is accepted and dropped: these fields are all three-component.
            return Some([r, g, b]);
        }
        let a = t.raw_get::<Option<f64>>(1).ok().flatten()?;
        let b = t.raw_get::<Option<f64>>(2).ok().flatten()?;
        let c = t.raw_get::<Option<f64>>(3).ok().flatten()?;
        return Some([a, b, c]);
    }
    None
}

/// A rich write's fields (`node:setMaterial{...}` and friends): numbers,
/// bools, strings and 3-vectors, by key.
pub(crate) fn rich_fields(t: &Table) -> mlua::Result<Vec<(String, crate::CompVal)>> {
    let mut out = Vec::new();
    for pair in t.pairs::<String, Value>() {
        let (k, v) = pair?;
        let cv = match &v {
            Value::Number(n) => crate::CompVal::Num(*n),
            Value::Integer(n) => crate::CompVal::Num(*n as f64),
            Value::Boolean(b) => crate::CompVal::Num(if *b { 1.0 } else { 0.0 }),
            Value::String(st) => crate::CompVal::Str(st.to_string_lossy().to_string()),
            other => match triple_of(other) {
                Some(p) => crate::CompVal::Vec3(p),
                None => {
                    return Err(mlua::Error::runtime(format!(
                        "set*: field '{k}' must be a number, bool, string, vec3/{{x,y,z}} or {{r,g,b}}"
                    )))
                }
            },
        };
        out.push((k, cv));
    }
    Ok(out)
}

/// Lay `fields` (the keys `node:setMaterial{...}` takes) over Material `m`:
/// each key given changes its value, the rest keep theirs, and an unknown
/// key or a value of the wrong kind changes nothing. True when an `alpha`
/// with no `blend` named turned blending on or off, which a patch has to
/// record as a key of its own.
pub(crate) fn apply_material_fields(m: &mut floptle_core::Material, fields: &[(String, crate::CompVal)]) -> bool {
    use crate::CompVal;
    let num = |v: &CompVal| match v {
        CompVal::Num(n) => Some(*n),
        _ => None,
    };
    let v3 = |v: &CompVal| match v {
        CompVal::Vec3(a) => Some([a[0] as f32, a[1] as f32, a[2] as f32]),
        _ => None,
    };
    for (k, v) in fields {
        match k.as_str() {
            "color" => m.color = v3(v).unwrap_or(m.color),
            "emissive" => m.emissive = v3(v).unwrap_or(m.emissive),
            "emissiveStrength" => {
                m.emissive_strength =
                    num(v).map(|n| n as f32).unwrap_or(m.emissive_strength)
            }
            "specular" => m.specular = v3(v).unwrap_or(m.specular),
            "shininess" => {
                m.shininess = num(v).map(|n| n as f32).unwrap_or(m.shininess)
            }
            "specularStrength" => {
                m.specular_strength =
                    num(v).map(|n| n as f32).unwrap_or(m.specular_strength)
            }
            "rim" => m.rim = v3(v).unwrap_or(m.rim),
            "rimStrength" => {
                m.rim_strength = num(v).map(|n| n as f32).unwrap_or(m.rim_strength)
            }
            "unlit" => m.unlit = num(v).map(|n| n != 0.0).unwrap_or(m.unlit),
            // `fog = false` exempts the surface from the scene's fog.
            "fog" => m.fog = num(v).map(|n| n != 0.0).unwrap_or(m.fog),
            "ambient" => m.ambient = num(v).map(|n| n as f32).unwrap_or(m.ambient),
            "alpha" => m.alpha = num(v).map(|n| n as f32).unwrap_or(m.alpha),
            // Where an opaque surface's texture alpha cuts holes
            // (0 cuts none), and whether a face is drawn from behind.
            "alphaCutoff" => {
                m.alpha_cutoff = num(v).map(|n| (n as f32).clamp(0.0, 1.0)).unwrap_or(m.alpha_cutoff)
            }
            "doubleSided" => m.double_sided = num(v).map(|n| n != 0.0).unwrap_or(m.double_sided),
            // `surfaceDepth = false` leaves a blended surface out of what a
            // screen shader's `sceneSurfaceDepth` reads.
            "surfaceDepth" => m.surface_depth = num(v).map(|n| n != 0.0).unwrap_or(m.surface_depth),
            // "opaque", "cutout" or "blend": how alpha is drawn.
            "blend" => {
                if let CompVal::Str(b) = v
                    && let Some(b) = floptle_core::BlendMode::from_name(b)
                {
                    m.blend = b;
                }
            }
            "texture" => {
                if let CompVal::Str(t) = v {
                    m.texture = (!t.is_empty()).then(|| t.clone());
                }
            }
            // Spritesheet: slice the base texture into a grid and pick
            // a cell. `sheetCols`/`sheetRows` are usually authored in
            // the Inspector (inherited from the texture's own asset
            // settings) and only `cell` moves at runtime.
            "cell" => m.cell = num(v).unwrap_or(m.cell as f64).max(0.0) as u32,
            "sheetCols" => {
                m.sheet_cols = num(v).unwrap_or(m.sheet_cols as f64).max(0.0) as u32
            }
            "sheetRows" => {
                m.sheet_rows = num(v).unwrap_or(m.sheet_rows as f64).max(0.0) as u32
            }
            // A 9-slice border, in texture pixels, the same on all
            // four sides; 0 turns it off. The Inspector sets the
            // four sides apart.
            "slice" => {
                if let Some(n) = num(v) {
                    m.slice = [n.max(0.0) as f32; 4];
                }
            }
            // --- the surface maps + the two lighting models. An
            // empty string clears a map slot, the same spelling
            // `texture` uses.
            "normalMap" => {
                if let CompVal::Str(t) = v {
                    m.normal_map = (!t.is_empty()).then(|| t.clone());
                }
            }
            "normalStrength" => {
                m.normal_strength =
                    num(v).map(|n| n as f32).unwrap_or(m.normal_strength)
            }
            "roughnessMap" => {
                if let CompVal::Str(t) = v {
                    m.roughness_map = (!t.is_empty()).then(|| t.clone());
                }
            }
            "roughness" => {
                m.roughness = num(v).map(|n| n as f32).unwrap_or(m.roughness)
            }
            "metallicMap" => {
                if let CompVal::Str(t) = v {
                    m.metallic_map = (!t.is_empty()).then(|| t.clone());
                }
            }
            "metallic" => {
                m.metallic = num(v).map(|n| n as f32).unwrap_or(m.metallic)
            }
            "occlusionMap" => {
                if let CompVal::Str(t) = v {
                    m.ao_map = (!t.is_empty()).then(|| t.clone());
                }
            }
            "occlusionStrength" => {
                m.occlusion_strength =
                    num(v).map(|n| n as f32).unwrap_or(m.occlusion_strength)
            }
            "emissiveMap" => {
                if let CompVal::Str(t) = v {
                    m.emissive_map = (!t.is_empty()).then(|| t.clone());
                }
            }
            // A `.flsl` surface shader (project-relative path); "" back to the
            // built-in look.
            "shader" => {
                if let CompVal::Str(t) = v {
                    m.shader = (!t.is_empty()).then(|| t.clone());
                }
            }
            "reflectivity" => {
                m.reflectivity = num(v).map(|n| n as f32).unwrap_or(m.reflectivity)
            }
            "transmission" => {
                m.transmission =
                    num(v).map(|n| (n as f32).clamp(0.0, 1.0)).unwrap_or(m.transmission)
            }
            "ior" => m.ior = num(v).map(|n| (n as f32).clamp(1.0, 3.0)).unwrap_or(m.ior),
            "thickness" => {
                m.thickness =
                    num(v).map(|n| (n as f32).clamp(0.0, 100.0)).unwrap_or(m.thickness)
            }
            "sway" => m.sway = num(v).map(|n| (n as f32).clamp(0.0, 100.0)).unwrap_or(m.sway),
            "backlight" => {
                m.backlight = num(v).map(|n| (n as f32).clamp(0.0, 1.0)).unwrap_or(m.backlight)
            }
            "nearFadeStart" => m.near_fade[0] = num(v).map(|n| (n as f32).max(0.0)).unwrap_or(m.near_fade[0]),
            "nearFadeEnd" => m.near_fade[1] = num(v).map(|n| (n as f32).max(0.0)).unwrap_or(m.near_fade[1]),
            // A bad name here would silently pick a lighting model,
            // so an unparseable one leaves the material alone and the
            // key check (`MATERIAL_KEYS`) is what reports the typo.
            "shading" => {
                if let CompVal::Str(t) = v
                    && let Some(sh) = floptle_core::Shading::parse(t)
                {
                    m.shading = sh;
                }
            }
            // "project", "auto", "solid" or "thin": how glass bends
            // the view. An unknown name changes nothing, as above.
            "refraction" => {
                if let CompVal::Str(t) = v
                    && let Some(r) = floptle_core::Refraction::parse(t)
                {
                    m.refraction = r;
                }
            }
            // --- the deliberate PS1/N64 artefacts.
            "jitter" => {
                m.retro.jitter = num(v).map(|n| n as f32).unwrap_or(m.retro.jitter)
            }
            "affineUv" => {
                m.retro.affine_uv = num(v).map(|n| n != 0.0).unwrap_or(m.retro.affine_uv)
            }
            "vertexLit" => {
                m.retro.vertex_lit =
                    num(v).map(|n| n != 0.0).unwrap_or(m.retro.vertex_lit)
            }
            "ditherAlpha" => {
                m.retro.dither_alpha =
                    num(v).map(|n| n != 0.0).unwrap_or(m.retro.dither_alpha)
            }
            // …and the opt-out from the project'S artefacts, so a
            // script that spawns a viewmodel can hold it steady in a
            // world the project has wobbling.
            "retroExempt" => {
                m.retro.exempt = num(v).map(|n| n != 0.0).unwrap_or(m.retro.exempt)
            }
            _ => {}
        }
    }
    // Fading a solid surface is asking to see through it: an alpha
    // below 1 with no blend named turns blend on, which is what
    // `setMaterial{ alpha = … }` has always done, and back at 1 it
    // draws as it did before. A blend named is the script's own.
    let names_blend = fields.iter().any(|(k, _)| k == "blend");
    let was = m.blend;
    if names_blend {
        m.faded_from = None;
    } else if fields.iter().any(|(k, _)| k == "alpha") {
        m.fade_to(m.alpha);
    }
    m.blend != was && !names_blend
}

/// Apply the construction-API writes (`RichSet`) queued this pass: whole
/// component field-sets — the component is inserted with defaults when the
/// node doesn't carry it — and Matter swaps. Unknown field names apply
/// nothing (fail-soft, like the numeric component mirror).
pub(crate) fn apply_rich_sets(
    world: &mut World,
    ents: &std::collections::HashMap<u32, Entity>,
    sets: Vec<(u32, crate::RichSet)>,
    tilesets: &std::collections::HashMap<String, floptle_tiles::TileSet>,
) {
    use crate::{CompVal, RichSet};
    let num = |v: &CompVal| match v {
        CompVal::Num(n) => Some(*n),
        _ => None,
    };
    let v3 = |v: &CompVal| match v {
        CompVal::Vec3(a) => Some([a[0] as f32, a[1] as f32, a[2] as f32]),
        _ => None,
    };
    for (eid, set) in sets {
        let Some(&e) = ents.get(&eid) else { continue };
        match set {
            RichSet::CloudLayer(None) => {
                world.remove::<floptle_core::CloudLayer>(e);
            }
            RichSet::CloudLayer(Some(fields)) => {
                if world.get::<floptle_core::CloudLayer>(e).is_none() {
                    // On a planet, a shell around it; anywhere else, a slab.
                    let fresh = if world.get::<floptle_core::CelestialBody>(e).is_some() {
                        floptle_core::CloudLayer::sphere()
                    } else {
                        floptle_core::CloudLayer::default()
                    };
                    world.insert(e, fresh);
                }
                if let Some(c) = world.get_mut::<floptle_core::CloudLayer>(e) {
                    apply_cloud_layer_fields(c, &fields);
                }
            }
            RichSet::Celestial(fields) => {
                if world.get::<floptle_core::CelestialBody>(e).is_none() {
                    world.insert(e, floptle_core::CelestialBody::default());
                }
                let Some(c) = world.get_mut::<floptle_core::CelestialBody>(e) else { continue };
                for (k, v) in &fields {
                    match k.as_str() {
                        "mu" => c.mu = num(v).unwrap_or(c.mu),
                        "bodyRadius" => c.body_radius = num(v).unwrap_or(c.body_radius),
                        "soi" => c.soi = num(v).unwrap_or(c.soi),
                        "parent" => {
                            if let CompVal::Str(p) = v {
                                c.parent = p.clone();
                            }
                        }
                        "a" => c.a = num(v).unwrap_or(c.a),
                        "e" => c.e = num(v).unwrap_or(c.e),
                        "i" => c.i = num(v).unwrap_or(c.i),
                        "lan" => c.lan = num(v).unwrap_or(c.lan),
                        "argPe" => c.arg_pe = num(v).unwrap_or(c.arg_pe),
                        "m0" => c.m0 = num(v).unwrap_or(c.m0),
                        "atmoColor" => c.atmo_color = v3(v).unwrap_or(c.atmo_color),
                        "atmoHeight" => c.atmo_height = num(v).unwrap_or(c.atmo_height),
                        "atmoDensity" => {
                            c.atmo_density = num(v).map(|n| n as f32).unwrap_or(c.atmo_density)
                        }
                        "clouds" => c.clouds = num(v).map(|n| n as f32).unwrap_or(c.clouds),
                        "luminosity" => {
                            c.luminosity = num(v).map(|n| n as f32).unwrap_or(c.luminosity)
                        }
                        "starColor" => c.star_color = v3(v).unwrap_or(c.star_color),
                        "cloudColor" => c.cloud_color = v3(v).unwrap_or(c.cloud_color),
                        "cloudDarkness" => {
                            c.cloud_darkness =
                                num(v).map(|n| (n as f32).clamp(0.0, 1.0)).unwrap_or(c.cloud_darkness)
                        }
                        "cloudHeight" => {
                            c.cloud_height = num(v).map(|n| (n as f32).clamp(0.01, 1.0)).unwrap_or(c.cloud_height)
                        }
                        "aureoleSize" => {
                            c.aureole_size = num(v).map(|n| (n as f32).max(0.0)).unwrap_or(c.aureole_size)
                        }
                        "aureole" => c.aureole = num(v).map(|n| (n as f32).max(0.0)).unwrap_or(c.aureole),
                        "occluderRadius" => {
                            c.occluder_radius = num(v).unwrap_or(c.occluder_radius)
                        }
                        "reach" => c.reach = num(v).map(|n| n.max(0.0)).unwrap_or(c.reach),
                        _ => {}
                    }
                }
            }
            RichSet::Material(fields) => {
                // A model with no Material of its own is patched, not replaced:
                // the keys given are laid over each part's own material when it
                // draws (`MaterialPatch`), so its textures, cut-out leaves and
                // shader survive a tint. A whole Material on it would supersede
                // all of that. A node that has a Material is changed in place,
                // as before.
                let model = matches!(world.get::<Matter>(e), Some(Matter::Mesh { .. }));
                // **A shader is a whole surface, so it makes the node's own
                // Material.** A patch lays keys over each part's material and
                // cannot carry a shader (the FLSL draw reads the node's
                // Material), so `setMaterial{ shader = … }` on a model, a
                // built mesh above all, used to be refused and the surface
                // drew in the default look. What a patch already said is kept.
                let wants_shader = fields
                    .iter()
                    .any(|(k, v)| k == "shader" && matches!(v, crate::CompVal::Str(t) if !t.is_empty()));
                if model && wants_shader && world.get::<floptle_core::Material>(e).is_none() {
                    promote_patch_to_material(world, e);
                }
                let patching = model && world.get::<floptle_core::Material>(e).is_none();
                let mut patch = patching
                    .then(|| world.get::<floptle_core::MaterialPatch>(e).cloned().unwrap_or_default());
                if !patching && world.get::<floptle_core::Material>(e).is_none() {
                    world.insert(e, floptle_core::Material::default());
                }
                let m = match patch.as_mut() {
                    Some(p) => &mut p.mat,
                    None => match world.get_mut::<floptle_core::Material>(e) {
                        Some(m) => m,
                        None => continue,
                    },
                };
                let fades = apply_material_fields(m, &fields);
                if let Some(mut p) = patch {
                    for (k, _) in &fields {
                        // `shader` is never a patch key: a shader made the node
                        // its own Material above, and an empty one says nothing.
                        if k != "shader" && !p.names(k) && MATERIAL_KEYS.contains(&k.as_str()) {
                            p.keys.push(k.clone());
                        }
                    }
                    if fades && !p.names("blend") {
                        p.keys.push("blend".into());
                    }
                    world.insert(e, p);
                }
            }
            RichSet::ScrollTo(row, align) => {
                world.insert(e, floptle_ui::ScrollToRequest { row, align, frames: 0 });
            }
            RichSet::MatterTerrain(id) => {
                world.insert(e, Matter::Terrain { id, collision: Default::default() });
            }
            RichSet::Joint(None) => {
                world.remove::<floptle_core::joint::Joint>(e);
            }
            RichSet::Joint(Some((mut j, other))) => {
                // Handed a node: joined to that node by its index, and by name
                // too when it has one, so the Inspector shows what it holds.
                if let Some(o) = other.and_then(|id| ents.get(&id).copied()) {
                    j.other_id = Some(o.index());
                    j.other = world.get::<floptle_core::Name>(o).map(|n| n.0.clone()).unwrap_or_default();
                }
                world.insert(e, j);
            }
            RichSet::JointTarget(t) => {
                if let Some(j) = world.get_mut::<floptle_core::joint::Joint>(e) {
                    j.target = t;
                }
            }
            RichSet::SurfaceFriction(f) => match f {
                Some(f) => {
                    world.insert(e, floptle_core::SurfaceFriction(f));
                }
                None => {
                    world.remove::<floptle_core::SurfaceFriction>(e);
                }
            },
            RichSet::BodyOutline(outline) => {
                if let Some(rb) = world.get_mut::<RigidBody>(e) {
                    rb.kind = floptle_core::BodyKind::Polygon;
                    rb.outline = outline;
                }
            }
            RichSet::TerrainFinePaint(f) => {
                if f == 0 {
                    world.remove::<floptle_core::TerrainFinePaint>(e);
                } else {
                    world.insert(e, floptle_core::TerrainFinePaint(f));
                }
            }
            RichSet::TerrainGen(spec) => match spec {
                Some(s) => {
                    world.insert(e, floptle_core::TerrainGen(s));
                }
                None => {
                    world.remove::<floptle_core::TerrainGen>(e);
                }
            },
            // `node:setCamera{...}`. Values were checked at the
            // call, so everything present here is something to write.
            RichSet::MatterCamera {
                fov_y,
                near: set_near,
                far: set_far,
                active,
                target,
                target_w,
                target_h,
                target_hz,
                cull_mask,
                ortho,
                ortho_height,
                stack,
                post_after,
                shadows,
                sky,
                terrain,
                fog,
                clear,
            } => {
                // A node that is not a camera becomes one, the way setPrimitive
                // and setTerrain also set the node's Matter.
                if !matches!(world.get::<Matter>(e), Some(Matter::Camera { .. })) {
                    world.insert(
                        e,
                        Matter::Camera {
                            fov_y: 60f32.to_radians(),
                            active: false,
                            target: String::new(),
                            cull_mask: u32::MAX,
                            target_w: Matter::TARGET_W,
                            target_h: Matter::TARGET_H,
                            target_hz: 0.0,
                            ortho: false,
                            ortho_height: Matter::ORTHO_HEIGHT,
                            stack: Vec::new(),
                            draws: floptle_core::CameraDraws::default(),
                            post_after: false,
                            near: 0.05,
                            far: 300_000.0,
                        },
                    );
                }
                // Authority is exclusive: two `active` cameras and the game view
                // renders from whichever the query reaches first, which is not a
                // decision anybody made.
                if active == Some(true) {
                    make_only_active_camera(world, e);
                }
                let Some(Matter::Camera {
                    fov_y: f,
                    active: a,
                    target: t,
                    cull_mask: cm,
                    target_w: tw,
                    target_h: th,
                    target_hz: thz,
                    ortho: orth,
                    ortho_height: oh,
                    stack: st,
                    draws,
                    post_after: pa,
                    near,
                    far,
                }) = world.get_mut::<Matter>(e)
                else {
                    continue;
                };
                if let Some(v) = fov_y {
                    *f = v;
                }
                if set_near.is_some() || set_far.is_some() {
                    (*near, *far) = Matter::clamp_camera_planes(set_near.unwrap_or(*near), set_far.unwrap_or(*far));
                }
                if let Some(v) = active {
                    *a = v;
                }
                if let Some(v) = target {
                    *t = v;
                }
                if let Some(v) = target_w {
                    *tw = v;
                }
                if let Some(v) = target_h {
                    *th = v;
                }
                if let Some(v) = target_hz {
                    *thz = v;
                }
                if let Some(v) = cull_mask {
                    *cm = v;
                }
                if let Some(v) = ortho {
                    *orth = v;
                }
                if let Some(v) = ortho_height {
                    *oh = Matter::clamp_ortho_height(v);
                }
                if let Some(v) = stack {
                    *st = v;
                }
                if let Some(v) = post_after {
                    *pa = v;
                }
                for (want, have) in [
                    (shadows, &mut draws.shadows),
                    (sky, &mut draws.sky),
                    (terrain, &mut draws.terrain),
                    (fog, &mut draws.fog),
                ] {
                    if let Some(v) = want {
                        *have = v;
                    }
                }
                if let Some(v) = clear {
                    draws.clear = v;
                }
            }
            // Both write the element's text spec, creating it if the element
            // has none yet — the same shape `node.text = ...` uses, so setting
            // a colour on a label that has not been given words yet is a no-op
            // rather than an error.
            RichSet::TextSpans(spans) => {
                if let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(e) {
                    spec.text.get_or_insert_with(Default::default).spans = spans;
                }
            }
            RichSet::GlyphOffsets(offsets) => {
                if let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(e) {
                    spec.text.get_or_insert_with(Default::default).glyph_offsets = offsets;
                }
            }
            RichSet::SetParent { parent, keep_world } => {
                let parent = match parent {
                    Some(p) => match ents.get(&p) {
                        Some(&pe) => Some(pe),
                        None => continue, // the parent is gone; leave the node be
                    },
                    None => None,
                };
                // Under itself or one of its own children would be a loop the
                // transform walk never leaves.
                if let Some(pe) = parent {
                    let mut cur = Some(pe);
                    let mut looped = false;
                    for _ in 0..64 {
                        let Some(c) = cur else { break };
                        if c == e {
                            looped = true;
                            break;
                        }
                        cur = world.get::<floptle_core::Parent>(c).map(|p| p.0);
                    }
                    if looped {
                        continue;
                    }
                }
                let before = floptle_core::world_transform(world, e);
                // A node moved in the hierarchy follows its new parent, not a
                // bone it was pinned to.
                world.remove::<floptle_core::BoneAttach>(e);
                match parent {
                    Some(pe) => world.insert(e, floptle_core::Parent(pe)),
                    None => {
                        world.remove::<floptle_core::Parent>(e);
                    }
                }
                if keep_world {
                    let local = match parent {
                        Some(pe) => floptle_core::world_transform(world, pe).inv_mul(&before),
                        None => before,
                    };
                    world.insert(e, local);
                }
            }
            RichSet::MatterPrimitive(shape, color) => {
                world.insert(
                    e,
                    Matter::Primitive {
                        shape,
                        color: [color[0] as f32, color[1] as f32, color[2] as f32],
                    },
                );
            }
            // 2D. The sheet is the node's Material, so a
            // tilemap only ever carries its grid.
            RichSet::MatterTilemap { cols, rows, tile, mut data, tileset } => {
                let want = (cols as usize) * (rows as usize);
                // A short `data` fills the rest with holes rather than
                // repeating or refusing: a caller who sized the grid and then
                // filled part of it meant the rest to be empty.
                data.resize(want, floptle_core::EMPTY_TILE);
                data.truncate(want);
                // Keep whatever tileset the node already had unless one was
                // given: `setTilemap` is also how a script resizes a map, and
                // dropping the tileset on a resize would silently un-solid the
                // level.
                let tileset = tileset.unwrap_or_else(|| match world.get::<Matter>(e) {
                    Some(Matter::Tilemap { tileset, .. }) => tileset.clone(),
                    _ => String::new(),
                });
                world.insert(e, Matter::Tilemap { cols, rows, tile, data, tileset });
            }
            // The counterpart setter. Like a tilemap, a batch
            // takes its sheet from the node's ordinary Material — so this
            // carries only the quad's edge length.
            RichSet::MatterSpriteBatch { size } => {
                world.insert(e, Matter::SpriteBatch { size: size.max(1e-4) });
            }
            // Absent = the default layer at order 0, which is
            // also how the component is stored: a node back at the default
            // carries no Sorting at all, so its scene mentions none.
            RichSet::MatterSorting { layer, order, mode } => {
                let cur = world.get::<floptle_core::Sorting>(e).cloned().unwrap_or_default();
                let next = floptle_core::Sorting {
                    layer: layer.unwrap_or(cur.layer),
                    order: order.unwrap_or(cur.order),
                    mode: mode.as_deref().map(floptle_core::SortMode::parse).unwrap_or(cur.mode),
                };
                // Back at the default in every respect = no component at all.
                // The mode has to be part of that test: a node put back to
                // `order` on the default layer should stop carrying sorting, and
                // a node left on `y` must keep it even at order 0 on Default —
                // which is the ordinary top-down case and would otherwise be
                // dropped the moment a script touched it.
                if next.order == 0
                    && next.mode == floptle_core::SortMode::default()
                    && (next.layer.is_empty()
                        || next.layer == floptle_core::DEFAULT_SORTING_LAYER)
                {
                    world.remove::<floptle_core::Sorting>(e);
                } else {
                    world.insert(e, next);
                }
            }
            RichSet::MatterSprite { .. } => {
                // Keep whatever the node already had, so retuning one field
                // never resets the rest — the same rule `setTilemap` follows
                // for its tileset. The fold itself is `SpriteMirror::apply`,
                // which is also what the script-side handle writes through, so
                // a value read back mid-frame is the value that lands here.
                let mut m = world
                    .get::<Matter>(e)
                    .and_then(crate::SpriteMirror::of)
                    .unwrap_or_default();
                m.apply(&set);
                world.insert(e, m.matter());
            }
            RichSet::NodeTint { color, alpha, rim, rim_strength, ambient, emissive, emissive_strength, clear } => {
                // Merged onto whatever is already there, lane by lane — see the
                // note on the variant for why a colour write must not cost this
                // node its ambient lift.
                let cur = world.get::<floptle_core::Tint>(e).copied().unwrap_or_default();
                let t = floptle_core::Tint {
                    color: color.unwrap_or(cur.color),
                    alpha: alpha.unwrap_or(cur.alpha),
                    rim: rim.unwrap_or(cur.rim),
                    rim_strength: rim_strength.unwrap_or(cur.rim_strength),
                    ambient: ambient.unwrap_or(cur.ambient),
                    emissive: emissive.unwrap_or(cur.emissive),
                    emissive_strength: emissive_strength.unwrap_or(cur.emissive_strength),
                };
                // Clearing and setting the identity are the same act, and both
                // mean "no tint" — so neither leaves a component behind.
                if clear || t.is_identity() {
                    world.remove::<floptle_core::Tint>(e);
                } else {
                    world.insert(e, t);
                }
            }
            RichSet::Mask { by, cut } => match by.and_then(|b| ents.get(&b).copied()).filter(|b| *b != e) {
                Some(by) => world.insert(e, floptle_core::SpriteMask { by, cut }),
                None => {
                    world.remove::<floptle_core::SpriteMask>(e);
                }
            },
            RichSet::MatterParallax { x, y } => {
                let cur = world.get::<floptle_core::Parallax>(e).copied().unwrap_or_default();
                let next = floptle_core::Parallax {
                    factor: [x.unwrap_or(cur.factor[0]), y.unwrap_or(cur.factor[1])],
                };
                // Identity IS the absence of the component, the same rule the
                // sorting arm above follows.
                if next.is_identity() {
                    world.remove::<floptle_core::Parallax>(e);
                } else {
                    world.insert(e, next);
                }
            }
            RichSet::MatterCamera2D {
                follow,
                smoothing,
                dead_zone_x,
                dead_zone_y,
                limits_on,
                min_x,
                min_y,
                max_x,
                max_y,
                pixel_snap,
                look_ahead_x,
                look_ahead_y,
                room_tag,
                art_pixels,
                auto_zoom,
                transition,
                transition_time,
                transition_color,
                transition_rules,
                off,
            } => {
                if off {
                    world.remove::<floptle_core::camera2d::Camera2D>(e);
                } else {
                    let mut c = world
                        .get::<floptle_core::camera2d::Camera2D>(e)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(f) = follow {
                        // Only when it actually changed. Setting the follow every
                        // frame (`update(dt) cam:setCamera2D{follow=target} end`)
                        // is an ordinary thing to write, and re-seeding on every
                        // one of those calls re-reads the camera's own transform
                        // sixty times a second — which, mid-shake, walks the
                        // follow away from its target.
                        if c.follow != f {
                            // A new target restarts the follow from where the
                            // camera is, not from wherever the last one left it
                            // — otherwise handing the camera to a second
                            // character makes it travel between them through the
                            // level.
                            c.started = false;
                            c.follow = f;
                        }
                    }
                    if let Some(v) = smoothing {
                        c.smoothing = v.max(0.0);
                    }
                    // Per axis, so naming one keeps the other.
                    let dz = |v: Option<f32>, slot: &mut f32| {
                        if let Some(v) = v.filter(|v| v.is_finite()) {
                            *slot = v.max(0.0);
                        }
                    };
                    dz(dead_zone_x, &mut c.dead_zone[0]);
                    dz(dead_zone_y, &mut c.dead_zone[1]);
                    if let Some(v) = limits_on {
                        c.limits_on = v;
                    }
                    // A limit that is not a number would make the camera NaN for
                    // the rest of the session, with nothing to put it back.
                    // Ignored rather than stored.
                    let lim = |v: Option<f32>, slot: &mut f32| {
                        if let Some(v) = v.filter(|v| v.is_finite()) {
                            *slot = v;
                        }
                    };
                    lim(min_x, &mut c.limit_min[0]);
                    lim(min_y, &mut c.limit_min[1]);
                    lim(max_x, &mut c.limit_max[0]);
                    lim(max_y, &mut c.limit_max[1]);
                    // Negative and not-a-number are not grids. Zero IS the off
                    // switch, so it goes through.
                    if let Some(v) = pixel_snap.filter(|v| v.is_finite() && *v >= 0.0) {
                        c.pixel_snap = v;
                    }
                    dz(look_ahead_x, &mut c.look_ahead[0]);
                    dz(look_ahead_y, &mut c.look_ahead[1]);
                    if let Some(t) = room_tag {
                        c.room_tag = t;
                        c.room = None;
                    }
                    if let Some(v) = art_pixels.filter(|v| v.is_finite() && *v >= 0.0) {
                        c.art_pixels = v;
                    }
                    if let Some(v) = auto_zoom {
                        c.auto_zoom = v;
                    }
                    if let Some(v) = transition {
                        c.transition = v;
                    }
                    if let Some(v) = transition_time.filter(|v| v.is_finite()) {
                        c.transition_seconds = v.clamp(0.0, 30.0);
                    }
                    if let Some(v) = transition_color {
                        c.transition_color = v;
                    }
                    if let Some(v) = transition_rules {
                        c.transition_rules = v;
                    }
                    world.insert(e, c);
                }
            }
            RichSet::MatterCameraRoom { width, height, section, off } => {
                if off {
                    world.remove::<floptle_core::camera_rooms::CameraRoom>(e);
                } else {
                    let mut r = world
                        .get::<floptle_core::camera_rooms::CameraRoom>(e)
                        .cloned()
                        .unwrap_or_default();
                    // Negative and not-a-number are not sizes; zero is "the
                    // node's tile layers", so it goes through.
                    if let Some(v) = width.filter(|v| v.is_finite()) {
                        r.size[0] = v.max(0.0);
                    }
                    if let Some(v) = height.filter(|v| v.is_finite()) {
                        r.size[1] = v.max(0.0);
                    }
                    if let Some(s) = section {
                        r.section = s;
                    }
                    world.insert(e, r);
                }
            }
            RichSet::CameraShake { amount, seconds } => {
                // On a camera that has no 2D behaviour, this makes one — a shake
                // is a complete thing to want on its own, and refusing it
                // because there is no follow target would be the engine
                // insisting on a feature nobody asked for.
                let mut c = world
                    .get::<floptle_core::camera2d::Camera2D>(e)
                    .cloned()
                    .unwrap_or_default();
                c.shake(amount, seconds);
                world.insert(e, c);
            }
            // Same rule: `auto` with no layer list is the
            // default, so a node put back to it stops carrying the component and
            // its scene stops mentioning 2D lighting.
            RichSet::MatterLighting2D {
                mode,
                layers,
                blocks,
                inner,
                falloff,
                shadows,
                sun,
                shadow_strength,
                height,
                follow_sun,
            } => {
                if mode.is_some()
                    || layers.is_some()
                    || inner.is_some()
                    || falloff.is_some()
                    || shadows.is_some()
                    || sun.is_some()
                    || shadow_strength.is_some()
                    || height.is_some()
                    || follow_sun.is_some()
                {
                    let cur =
                        world.get::<floptle_core::Lighting2D>(e).cloned().unwrap_or_default();
                    let next = floptle_core::Lighting2D {
                        mode: mode.unwrap_or(cur.mode),
                        layers: layers.unwrap_or(cur.layers),
                        // Clamped where a nonsense value can still be seen. An
                        // inner radius past the range would flatten the light
                        // into a disc and an exponent of zero would do the same;
                        // both are one typo away.
                        inner: inner.unwrap_or(cur.inner).max(0.0),
                        falloff: falloff.unwrap_or(cur.falloff).max(0.01),
                        shadows: shadows.unwrap_or(cur.shadows),
                        sun: sun.unwrap_or(cur.sun),
                        shadow_strength: shadow_strength.unwrap_or(cur.shadow_strength).clamp(0.0, 1.0),
                        height: height.unwrap_or(cur.height).max(0.0),
                        follow_sun: follow_sun.unwrap_or(cur.follow_sun),
                    };
                    if next == floptle_core::Lighting2D::default() {
                        world.remove::<floptle_core::Lighting2D>(e);
                    } else {
                        world.insert(e, next);
                    }
                }
                if let Some(c) = blocks {
                    if c == floptle_core::Cast2D::Auto {
                        world.remove::<floptle_core::Shadow2D>(e);
                    } else {
                        world.insert(e, floptle_core::Shadow2D(c));
                    }
                }
            }
            // Omitted fields keep what the node had, so this is
            // both "make a light" and "retune this one"; a node that was not a
            // light yet starts from the same defaults the editor's Add gives.
            RichSet::MatterPointLight { color, intensity, range } => {
                // The shape is kept, never reset: a script retuning a window's
                // colour must not quietly turn it back into a bare point.
                // The shape and the cone are kept, never reset, for the same
                // reason: a script retuning a spot's colour must not quietly
                // point it back at everything.
                let (mut c, mut i, mut r, keep) = match world.get::<Matter>(e) {
                    Some(Matter::PointLight {
                        color,
                        intensity,
                        range,
                        shape,
                        shadows,
                        spot_angle,
                        spot_softness,
                        fog,
                    }) => (*color, *intensity, *range, (*shape, *shadows, *spot_angle, *spot_softness, *fog)),
                    _ => (
                        [1.0, 1.0, 1.0],
                        1.0,
                        10.0,
                        (floptle_core::LightShape::default(), false, floptle_core::OMNI_ANGLE, 0.25, 1.0),
                    ),
                };
                let (shape, shadows, spot_angle, spot_softness, fog) = keep;
                if let Some(v) = color {
                    c = v;
                }
                if let Some(v) = intensity {
                    // Zero is meaningful and must survive: parking a pooled
                    // light at zero is how a game frees its slot, and clamping
                    // it up would defeat the fix that made that work.
                    i = v.max(0.0);
                }
                if let Some(v) = range {
                    r = v.max(0.0);
                }
                world.insert(
                    e,
                    Matter::PointLight {
                        color: c,
                        intensity: i,
                        range: r,
                        shape,
                        shadows,
                        spot_angle,
                        spot_softness,
                        fog,
                    },
                );
            }
            RichSet::TileCells(writes) => {
                let Some(Matter::Tilemap { cols, rows, data, .. }) =
                    world.get_mut::<Matter>(e)
                else {
                    continue;
                };
                let (cols, rows) = (*cols, *rows);
                for (x, y, cell) in writes {
                    // Out of bounds is a no-op, not a panic and not a wrap: a
                    // loop that runs one past the edge is a bug in the caller's
                    // bounds, and wrapping would silently paint the far side.
                    if x < cols && y < rows {
                        let i = (y * cols + x) as usize;
                        if let Some(slot) = data.get_mut(i) {
                            *slot = cell;
                        }
                    }
                }
            }
            RichSet::TileResize { cols, rows, ox, oy } => {
                let Some(Matter::Tilemap { cols: c, rows: r, data, .. }) =
                    world.get_mut::<Matter>(e)
                else {
                    continue;
                };
                let (want_c, want_r) = (cols.unwrap_or(*c).max(1), rows.unwrap_or(*r).max(1));
                let (nc, nr, next) = floptle_tiles::TileGrid::new(*c, *r, data)
                    .resized(want_c, want_r, ox, oy);
                *c = nc;
                *r = nr;
                *data = next;
            }
            RichSet::TileAutotile { x0, y0, x1, y1 } => {
                // The tileset is what says which tiles are in which group, so
                // there is nothing to do without one. Silently doing nothing is
                // the right answer here rather than an error: a map may be
                // art-only on purpose, and `tm:autotile` in a shared behaviour
                // script should not blow up on the one map that is.
                let Some(Matter::Tilemap { cols, rows, data, tileset, .. }) =
                    world.get_mut::<Matter>(e)
                else {
                    continue;
                };
                let Some(set) = tilesets.get(tileset.as_str()) else { continue };
                let at = floptle_tiles::Autotiler::build(set);
                let (cols, rows) = (*cols, *rows);
                floptle_tiles::TileGrid::new(cols, rows, data)
                    .retile((x0, y0), (x1, y1), set, &at);
            }
        }
    }
}

/// One tilemap cell as Lua spells it, in the widest form a caller might try.
///
/// **Anything negative is the empty square.** That is the convention in Tiled,
/// Godot's TileMap, LDtk and every hand-rolled tilemap, so `-1` is the first
/// thing a game will write and it now means what it looks like. `nil` is empty
/// too, matching the `data` list where a hole has always meant empty.
///
/// Everything else has to be a whole number that fits a cell index. A float or
/// an out-of-range integer refuses and names the value it got and what it
/// accepts, rather than truncating to a neighbouring tile.
fn tile_cell(v: &Value) -> mlua::Result<u32> {
    // Carried as **f64**, not as `mlua::Integer`. Every `u32` is exactly
    // representable in an f64, while a Lua integer is 64-bit under LuaJIT and
    // **32-bit under Luau** — so `cell = 4294967295`, which is
    // `EMPTY_TILE` and the value the editor's own autocomplete names, arrives
    // on Luau as a `Number` that a cast to `mlua::Integer` saturates to
    // 2147483647. That paints tile 2147483647, reports success, and is exactly
    // the silent-wrong-answer shape this function was written to end.
    let n: f64 = match v {
        Value::Nil => return Ok(floptle_core::EMPTY_TILE),
        Value::Integer(i) => *i as f64,
        // A number that happens to be whole is fine — `gx * 2` is a float in
        // both VMs. One that is not is a mistake worth naming.
        Value::Number(f) if f.fract() == 0.0 && f.is_finite() => *f,
        other => {
            return Err(mlua::Error::runtime(format!(
                "tilemap cell: expected a whole number, a negative for empty, or nil, got {} \
                 ({})",
                other.type_name(),
                describe_cell_range(),
            )))
        }
    };
    if n < 0.0 {
        // The obvious guess is the right answer.
        return Ok(floptle_core::EMPTY_TILE);
    }
    if n > f64::from(u32::MAX) {
        return Err(mlua::Error::runtime(format!(
            "tilemap cell: {n} is out of range ({})",
            describe_cell_range()
        )));
    }
    Ok(n as u32)
}

/// The accepted-values half of a cell error. Split out so the two messages
/// cannot drift.
fn describe_cell_range() -> String {
    format!(
        "accepted: 0 .. {}, any negative number or nil for an empty square, or EMPTY_TILE",
        floptle_core::EMPTY_TILE - 1
    )
}

/// The keys a `findScript` handle answers itself, and what each one is for.
///
/// A handle is a proxy onto another script's environment, and these three names
/// belong to the proxy rather than to the script behind it — so a script that
/// exports one of them can reach its own copy and nobody else can.
/// They are reported at load, because the collision is
/// decidable then and undecidable by anyone reading a call site.
///
/// `name` is NOT here: it asks the script first, and falls back to
/// the script's kind only when the script has no `name` of its own. `kind` is
/// the same string, so nothing lost the ability to ask.
pub const HANDLE_KEYS: &[(&str, &str)] = &[
    ("node", "the handle's own node"),
    ("kind", "which script this is (the file name)"),
    ("valid", "whether the script is still loaded"),
];

/// Every key `node:setParent(other, {...})` reads.
pub(crate) const SET_PARENT_KEYS: &[&str] = &["keepWorld"];

/// `clear =` in `node:setCamera{...}`: `"transparent"`, `"sky"` (the
/// default, back to drawing the sky) or a colour, `{r, g, b, a}` or
/// `color(...)`. `None` when the key is absent; `Some(None)` is the sky.
fn camera_clear(t: &Table, call: &str) -> mlua::Result<Option<Option<[f32; 4]>>> {
    match t.get::<Value>("clear")? {
        Value::Nil => Ok(None),
        Value::String(s) => match s.to_str()?.to_ascii_lowercase().as_str() {
            "transparent" => Ok(Some(Some([0.0; 4]))),
            "sky" => Ok(Some(None)),
            other => Err(mlua::Error::runtime(format!(
                "{call}: `clear = \"{other}\"` — expected \"transparent\", \"sky\" or a colour \
                 such as {{r = 0, g = 0, b = 0, a = 0.5}}"
            ))),
        },
        Value::Table(c) => {
            let [r, g, b, a] = read_color(&c)?;
            Ok(Some(Some([r.max(0.0), g.max(0.0), b.max(0.0), a.clamp(0.0, 1.0)])))
        }
        other => Err(mlua::Error::runtime(format!(
            "{call}: `clear` is {}, not \"transparent\", \"sky\" or a colour",
            other.type_name()
        ))),
    }
}

/// Every key `node:setCamera{...}` reads. Anything else is refused, naming the
/// nearest real one.
pub(crate) const CAMERA_KEYS: &[&str] = &[
    "fovY", "active", "target", "width", "height", "hz", "cullMask", "projection", "orthoHeight",
    "stack", "post", "shadows", "sky", "terrain", "fog", "near", "far", "clear",
];

/// Every key `node:setMaterial{...}` reads.
///
/// These lists are the ONE place each construction call's surface is written
/// down: the check reads them and `apply_rich_sets` acts on exactly these names,
/// so a key that is accepted is a key that does something.
pub(crate) const MATERIAL_KEYS: &[&str] = &[
    "color", "emissive", "emissiveStrength", "specular", "shininess", "specularStrength", "rim",
    "rimStrength", "unlit", "fog", "ambient", "alpha", "texture", "cell", "sheetCols", "sheetRows", "slice",
    "normalMap", "normalStrength", "roughnessMap", "roughness", "metallicMap", "metallic",
    "occlusionMap", "occlusionStrength", "emissiveMap", "reflectivity", "transmission", "ior", "thickness",
    "refraction", "sway", "backlight", "nearFadeStart", "nearFadeEnd", "shading", "jitter", "affineUv", "vertexLit",
    "ditherAlpha", "retroExempt", "alphaCutoff", "doubleSided", "surfaceDepth", "blend", "shader",
];

/// Every key `node:setCelestial{...}` reads.
pub(crate) const CELESTIAL_KEYS: &[&str] = &[
    "mu", "bodyRadius", "soi", "parent", "a", "e", "i", "lan", "argPe", "m0", "atmoColor",
    "atmoHeight", "atmoDensity", "clouds", "luminosity", "starColor", "occluderRadius", "reach", "cloudColor",
    "cloudDarkness", "cloudHeight", "aureoleSize", "aureole",
];

/// Every key `node:setCloudLayer{...}` reads: the layer's numbers by their
/// mirror names, its whole vectors and remaps, and its words.
pub(crate) const CLOUD_LAYER_KEYS: &[&str] = &[
    "geometry", "body", "units", "map", "radius", "bottom", "top", "size", "edgeFade", "mapOrigin", "mapSize", "mapTile",
    "coverageChannel", "coverageRemap", "typeRemap", "densityRemap", "coverage", "typeBias", "weatherScale", "wind",
    "evolution", "offset", "phase", "autoAdvance", "shapeScale", "shapeOctaves", "detailScale", "detailStrength", "curl",
    "density", "edgeSharpness", "bottomFlatness", "forwardG", "backG", "lobeMix", "silverLining", "silverSpread",
    "absorption", "scattering", "powder", "multiScatter", "ambientTop", "ambientBottom", "tint", "darkness", "lightSteps",
    "lightDistance", "maxDistance",
];

/// A two-number field of `node:setCloudLayer{...}` (`size`, `mapOrigin`,
/// `mapSize`, a remap): `{a, b}`, `{x =, z =}` or `{lo =, hi =}`.
fn pair_of(v: &Value) -> Option<[f64; 2]> {
    let Value::Table(t) = v else { return None };
    for (a, b) in [("lo", "hi"), ("x", "z")] {
        if let (Ok(Some(x)), Ok(Some(y))) = (t.get::<Option<f64>>(a), t.get::<Option<f64>>(b)) {
            return Some([x, y]);
        }
    }
    let x = t.raw_get::<Option<f64>>(1).ok().flatten()?;
    let y = t.raw_get::<Option<f64>>(2).ok().flatten()?;
    Some([x, y])
}

/// `node:setCloudLayer{...}`'s table as fields, every value checked here at
/// the call so a misspelt word or a wrong kind names the line that wrote it.
pub(crate) fn cloud_layer_fields(t: &Table) -> mlua::Result<Vec<(String, crate::CompVal)>> {
    use crate::CompVal;
    let bad = |k: &str, want: &str| mlua::Error::runtime(format!("node:setCloudLayer: '{k}' must be {want}"));
    let mut out = Vec::new();
    for pair in t.pairs::<String, Value>() {
        let (k, v) = pair?;
        let cv = match k.as_str() {
            "geometry" | "body" | "units" | "map" => {
                let Value::String(st) = &v else { return Err(bad(&k, "a string")) };
                let s = st.to_string_lossy().to_string();
                match k.as_str() {
                    "geometry" if floptle_core::CloudGeometry::from_name(&s).is_none() => return Err(bad(&k, "\"sphere\" or \"plane\"")),
                    "units" if floptle_core::CloudUnits::from_name(&s).is_none() => return Err(bad(&k, "\"metres\" or \"atmosphere\"")),
                    _ => {}
                }
                CompVal::Str(s)
            }
            "coverageChannel" => match &v {
                Value::String(st) => {
                    let s = st.to_string_lossy().to_string();
                    let c = floptle_core::CloudLayer::channel_from_name(&s).ok_or_else(|| bad(&k, "\"r\", \"g\", \"b\" or \"a\""))?;
                    CompVal::Num(f64::from(c))
                }
                Value::Integer(n) if (0..=3).contains(n) => CompVal::Num(*n as f64),
                Value::Number(n) if (0.0..=3.0).contains(n) => CompVal::Num(n.round()),
                _ => return Err(bad(&k, "\"r\", \"g\", \"b\" or \"a\"")),
            },
            "size" | "mapOrigin" | "mapSize" | "coverageRemap" | "typeRemap" | "densityRemap" => {
                let p = pair_of(&v).ok_or_else(|| bad(&k, "a pair, {a, b}"))?;
                CompVal::Vec3([p[0], p[1], 0.0])
            }
            "wind" | "offset" | "ambientTop" | "ambientBottom" | "tint" => {
                CompVal::Vec3(triple_of(&v).ok_or_else(|| bad(&k, "a vec3, {x, y, z} or {r, g, b}"))?)
            }
            _ => match &v {
                Value::Number(n) => CompVal::Num(*n),
                Value::Integer(n) => CompVal::Num(*n as f64),
                Value::Boolean(b) => CompVal::Num(if *b { 1.0 } else { 0.0 }),
                _ => return Err(bad(&k, "a number")),
            },
        };
        out.push((k, cv));
    }
    Ok(out)
}

/// Lay `fields` (checked by [`cloud_layer_fields`]) over a layer.
pub(crate) fn apply_cloud_layer_fields(c: &mut floptle_core::CloudLayer, fields: &[(String, crate::CompVal)]) {
    use crate::CompVal;
    for (k, v) in fields {
        match (k.as_str(), v) {
            ("geometry", CompVal::Str(s)) => c.geometry = floptle_core::CloudGeometry::from_name(s).unwrap_or(c.geometry),
            ("units", CompVal::Str(s)) => c.units = floptle_core::CloudUnits::from_name(s).unwrap_or(c.units),
            ("body", CompVal::Str(s)) => c.body = s.clone(),
            ("map", CompVal::Str(s)) => c.map = s.clone(),
            ("size", CompVal::Vec3(p)) => c.size = [p[0], p[1]],
            ("mapOrigin", CompVal::Vec3(p)) => c.map_origin = [p[0], p[1]],
            ("mapSize", CompVal::Vec3(p)) => c.map_size = [p[0], p[1]],
            ("coverageRemap", CompVal::Vec3(p)) => c.coverage_remap = [p[0] as f32, p[1] as f32],
            ("typeRemap", CompVal::Vec3(p)) => c.type_remap = [p[0] as f32, p[1] as f32],
            ("densityRemap", CompVal::Vec3(p)) => c.density_remap = [p[0] as f32, p[1] as f32],
            ("wind", CompVal::Vec3(p)) => c.wind = [p[0] as f32, p[1] as f32, p[2] as f32],
            ("offset", CompVal::Vec3(p)) => c.offset = *p,
            ("ambientTop", CompVal::Vec3(p)) => c.ambient_top = [p[0] as f32, p[1] as f32, p[2] as f32],
            ("ambientBottom", CompVal::Vec3(p)) => c.ambient_bottom = [p[0] as f32, p[1] as f32, p[2] as f32],
            ("tint", CompVal::Vec3(p)) => c.tint = [p[0] as f32, p[1] as f32, p[2] as f32],
            (key, CompVal::Num(n)) => {
                c.set_number(key, *n);
            }
            _ => {}
        }
    }
    c.clamp();
}

/// Every key `node:setTilemap{...}` reads.
pub(crate) const TILEMAP_KEYS: &[&str] = &["cols", "rows", "tile", "data", "tileset"];
pub(crate) const JOINT_KEYS: &[&str] = &[
    "kind", "to", "anchor", "otherAnchor", "axis", "length", "limit", "min", "max", "motor", "motorSpeed",
    "maxForce", "stiffness", "damping", "breakForce", "collide", "goal", "steer", "springRate", "damperBump",
    "damperRebound",
];

/// Every key `node:setSorting{...}` reads.
pub(crate) const SORTING_KEYS: &[&str] = &["layer", "order", "mode"];

/// Every key `node:setParallax{...}` reads.
pub(crate) const PARALLAX_KEYS: &[&str] = &["x", "y"];
pub(crate) const CAMERA_2D_KEYS: &[&str] = &[
    "follow",
    "smoothing",
    "deadZoneX",
    "deadZoneY",
    "limits",
    "minX",
    "minY",
    "maxX",
    "maxY",
    "pixelSnap",
    "lookAheadX",
    "lookAheadY",
    "roomTag",
    "artPixels",
    "autoZoom",
    "transition",
    "transitionTime",
    "transitionColor",
    "transitionRules",
    "off",
];

/// Every key `node:setCameraRoom{...}` reads.
pub(crate) const CAMERA_ROOM_KEYS: &[&str] = &["width", "height", "section", "off"];

/// A transition style by name, or an error naming them all.
pub(crate) fn transition_style(call: &str, s: &str) -> mlua::Result<floptle_core::camera_rooms::TransitionStyle> {
    floptle_core::camera_rooms::TransitionStyle::parse(s).ok_or_else(|| {
        let all: Vec<&str> = floptle_core::camera_rooms::TransitionStyle::ALL.iter().map(|t| t.name()).collect();
        mlua::Error::runtime(format!("{call}: \"{s}\" is not a transition (one of: {})", all.join(", ")))
    })
}

/// `{r, g, b}` or `{r, g, b, a}`, each 0 to 1.
pub(crate) fn color4(call: &str, key: &str, v: mlua::Value) -> mlua::Result<Option<[f32; 4]>> {
    match v {
        mlua::Value::Nil => Ok(None),
        mlua::Value::Table(c) => {
            let mut color = [0.0, 0.0, 0.0, 1.0];
            for (i, slot) in color.iter_mut().enumerate() {
                if let Some(v) = c.get::<Option<f32>>(i + 1)?.filter(|v| v.is_finite()) {
                    *slot = v.clamp(0.0, 1.0);
                }
            }
            Ok(Some(color))
        }
        _ => Err(mlua::Error::runtime(format!("{call}: `{key}` is {{r, g, b}} or {{r, g, b, a}}, each 0 to 1"))),
    }
}

/// Every key `node:setSprite{...}` reads.
pub(crate) const SPRITE_KEYS: &[&str] =
    &["ppu", "size", "cell", "flipX", "flipY", "pivotX", "pivotY"];

/// Every key `node:setLighting2D{...}` reads.
pub(crate) const LIGHTING_2D_KEYS: &[&str] =
    &["mode", "layers", "blocks", "inner", "falloff", "shadows", "sun", "shadowStrength", "height", "followSun"];

/// Every key `node:setPointLight{...}` reads.
pub(crate) const POINT_LIGHT_KEYS: &[&str] = &["color", "intensity", "range"];

/// Every key `node:setSpriteBatch{...}` reads.
pub(crate) const SPRITE_BATCH_KEYS: &[&str] = &["size"];

/// Every key a tile-orientation table (`{ rot =, flipX =, flipY = }`) reads.
///
/// `flipY` is here even though there is no vertical-mirror bit, because it is
/// what somebody will write. It composes to `flipX` plus a half-turn — the eight
/// orientations are the square's symmetries and a vertical mirror is one of them,
/// just not an independent one. Refusing it would be pedantry; silently
/// ignoring it would be a typo that does nothing. See `floptle_core::TileXform`.
pub(crate) const TILE_XFORM_KEYS: &[&str] = &["rot", "flipX", "flipY"];

/// Every key `tm:resize{...}` reads.
pub(crate) const TILE_RESIZE_KEYS: &[&str] = &["cols", "rows", "offsetX", "offsetY"];

/// Every key `tm:path(from, to, {...})` reads.
pub(crate) const TILE_PATH_KEYS: &[&str] = &["diagonal", "avoid", "cost"];

/// A tile orientation as Lua spells it: `{ rot = 90, flipX = true }`.
///
/// `rot` is degrees clockwise and must be a multiple of 90 — a rotation of 45 is
/// not one of the eight things a square tile can be, and rounding it to 0 would
/// mean the tile came out unturned with nothing said.
fn tile_xform_opts(v: &Value, call: &str) -> mlua::Result<floptle_core::TileXform> {
    use floptle_core::TileXform;
    let Value::Table(t) = v else {
        if matches!(v, Value::Nil) {
            return Ok(TileXform::NONE);
        }
        return Err(mlua::Error::runtime(format!(
            "{call}: the orientation is a table like {{ rot = 90, flipX = true }}, got {}",
            v.type_name()
        )));
    };
    crate::opts::check_keys(t, TILE_XFORM_KEYS, call)?;
    let mut xf = TileXform::NONE;
    if let Some(deg) = crate::opts::opt_num(t, call, "rot", -1080.0, 1080.0)? {
        if deg % 90.0 != 0.0 {
            return Err(mlua::Error::runtime(format!(
                "{call}: `rot = {deg}` — a square tile turns in quarter-turns, so rot takes \
                 0, 90, 180 or 270 (negatives and multiples wrap)"
            )));
        }
        // Fold into 0..3 the long way round so -90 means 270 rather than erroring.
        let quarters = (((deg / 90.0) as i64 % 4) + 4) % 4;
        xf = TileXform::new(quarters as u8, false);
    }
    if crate::opts::opt_bool(t, call, "flipX")? == Some(true) {
        xf = xf.flipped_x();
    }
    if crate::opts::opt_bool(t, call, "flipY")? == Some(true) {
        xf = xf.flipped_y();
    }
    Ok(xf)
}

/// The handle `node:tilemap()` returns: the grid, and what the tileset says
/// about it.
///
/// Beyond `set` and `fill`, three things every 2D game needs and cannot build
/// well in Lua:
///
/// * World ↔ cell: which tile the player clicked, or the character stands on.
///   A Lua copy divides by a tile size and cannot see the node's transform, so
///   it is wrong the day the map is moved, rotated or scaled.
/// * What a tile is. Solidity and tags live in the tileset, keyed by cell
///   index; a game's own table keyed the same way goes stale the moment the
///   artist reorders the sheet.
/// * Orientation. "This tile, mirrored" needs the bit layout, and a game that
///   hard-codes the bits breaks when the layout changes.
fn new_tilemap_handle(
    lua: &Lua,
    e: u32,
    q: crate::RichSetQueue,
    scene: std::rc::Rc<std::cell::RefCell<crate::SceneMirror>>,
) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("__id", e)?;
    // `tm.EMPTY`, beside the methods that take it. The global `EMPTY_TILE` is
    // the same number; this spelling is here because a handle is where somebody
    // holding one will look.
    t.raw_set("EMPTY", floptle_core::EMPTY_TILE)?;

    // tm:set(x, y, cell [, {rot=, flipX=, flipY=}]) — 0-based from the top-left.
    let qs = q.clone();
    t.raw_set(
        "set",
        lua.create_function(
            move |_, (this, x, y, cell, xf): (Table, u32, u32, Value, Value)| {
                let e: u32 = this.raw_get("__id")?;
                let cell = tile_cell(&cell)?;
                let xf = tile_xform_opts(&xf, "tm:set")?;
                let packed = if cell == floptle_core::EMPTY_TILE {
                    cell
                } else {
                    floptle_core::tile_pack(cell, xf)
                };
                qs.borrow_mut().push((e, crate::RichSet::TileCells(vec![(x, y, packed)])));
                Ok(())
            },
        )?,
    )?;

    // tm:fill(cell [, xform]) — every square, including the empty ones.
    let qf = q.clone();
    let sf = scene.clone();
    t.raw_set(
        "fill",
        lua.create_function(move |_, (this, cell, xf): (Table, Value, Value)| {
            let e: u32 = this.raw_get("__id")?;
            let cell = tile_cell(&cell)?;
            let xf = tile_xform_opts(&xf, "tm:fill")?;
            let packed = if cell == floptle_core::EMPTY_TILE {
                cell
            } else {
                floptle_core::tile_pack(cell, xf)
            };
            let (cols, rows) =
                sf.borrow().tilemaps.get(&e).map(|m| (m.cols, m.rows)).unwrap_or((0, 0));
            let mut writes = Vec::with_capacity((cols * rows) as usize);
            for y in 0..rows {
                for x in 0..cols {
                    writes.push((x, y, packed));
                }
            }
            qf.borrow_mut().push((e, crate::RichSet::TileCells(writes)));
            Ok(())
        })?,
    )?;

    // tm:fillRect(x0, y0, x1, y1, cell [, xform]) — corners in either order,
    // clipped to the grid.
    let qr = q.clone();
    t.raw_set(
        "fillRect",
        lua.create_function(
            move |_, (this, x0, y0, x1, y1, cell, xf): (Table, i64, i64, i64, i64, Value, Value)| {
                let e: u32 = this.raw_get("__id")?;
                let cell = tile_cell(&cell)?;
                let xf = tile_xform_opts(&xf, "tm:fillRect")?;
                let packed = if cell == floptle_core::EMPTY_TILE {
                    cell
                } else {
                    floptle_core::tile_pack(cell, xf)
                };
                // Clip here rather than relying on the write to drop what falls
                // outside: a rect from -1e9 to 1e9 would otherwise queue four
                // quintillion writes before anything looked at the bounds.
                let (lo_x, hi_x) = (x0.min(x1).max(0), x0.max(x1));
                let (lo_y, hi_y) = (y0.min(y1).max(0), y0.max(y1));
                let mut writes = Vec::new();
                for y in lo_y..=hi_y {
                    for x in lo_x..=hi_x {
                        if let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) {
                            writes.push((x, y, packed));
                        }
                    }
                    if writes.len() > 4_000_000 {
                        return Err(mlua::Error::runtime(
                            "tm:fillRect: that rectangle is larger than any tilemap — check \
                             the corners (they are tile coordinates, not world units)",
                        ));
                    }
                }
                qr.borrow_mut().push((e, crate::RichSet::TileCells(writes)));
                Ok(())
            },
        )?,
    )?;

    // tm:size() -> cols, rows
    let ss = scene.clone();
    t.raw_set(
        "size",
        lua.create_function(move |_, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            let (c, r) = ss.borrow().tilemaps.get(&e).map(|m| (m.cols, m.rows)).unwrap_or((0, 0));
            Ok((c, r))
        })?,
    )?;

    // tm:tileSize() -> the world edge length of one square.
    let st = scene.clone();
    t.raw_set(
        "tileSize",
        lua.create_function(move |_, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            Ok(st.borrow().tilemaps.get(&e).map(|m| m.tile).unwrap_or(0.0))
        })?,
    )?;

    // tm:tileset() -> the project-relative .tileset.ron, or nil.
    let sts = scene.clone();
    t.raw_set(
        "tileset",
        lua.create_function(move |_, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            let s = sts.borrow();
            Ok(s.tilemaps
                .get(&e)
                .map(|m| m.tileset.clone())
                .filter(|p| !p.is_empty()))
        })?,
    )?;

    // tm:get(x, y) -> cell, or nil outside the grid / on an empty square.
    // The orientation is stripped: `tm:get` answers "which tile", which is what
    // every comparison against it wants. `tm:at` answers the whole question.
    let sg = scene.clone();
    t.raw_set(
        "get",
        lua.create_function(move |_, (this, x, y): (Table, u32, u32)| {
            let e: u32 = this.raw_get("__id")?;
            let s = sg.borrow();
            match packed_at(&s, e, x, y) {
                Some(p) if p != floptle_core::EMPTY_TILE => {
                    Ok(Value::Integer(floptle_core::tile_index(p) as mlua::Integer))
                }
                _ => Ok(Value::Nil),
            }
        })?,
    )?;

    // tm:at(x, y) -> cell, rot, flipX — the full answer, for a game that cares
    // which way a tile faces (a conveyor, a pipe, a one-way platform).
    let sa = scene.clone();
    t.raw_set(
        "at",
        lua.create_function(move |_, (this, x, y): (Table, u32, u32)| {
            let e: u32 = this.raw_get("__id")?;
            let s = sa.borrow();
            match packed_at(&s, e, x, y) {
                Some(p) if p != floptle_core::EMPTY_TILE => {
                    let xf = floptle_core::tile_xform(p);
                    Ok((
                        Value::Integer(floptle_core::tile_index(p) as mlua::Integer),
                        Value::Integer(xf.rot as mlua::Integer * 90),
                        Value::Boolean(xf.flip_x),
                    ))
                }
                _ => Ok((Value::Nil, Value::Nil, Value::Nil)),
            }
        })?,
    )?;

    // tm:cellAt(worldPoint) -> x, y — or nil off the map.
    //
    // Takes a world point (or a node handle) and goes through the tilemap node's
    // own world transform, so a map that has been moved, turned or scaled still
    // answers correctly. That is the part a game cannot reasonably write itself.
    let sc = scene.clone();
    t.raw_set(
        "cellAt",
        lua.create_function(move |_, (this, p): (Table, Value)| {
            let e: u32 = this.raw_get("__id")?;
            let s = sc.borrow();
            let Some(p) = world_pos_of_value(&s, &p) else {
                return Err(mlua::Error::runtime(
                    "tm:cellAt: expected a world position (a vec3, {x=,y=,z=} or a node)",
                ));
            };
            match cell_of_world(&s, e, p) {
                Some((x, y)) => {
                    Ok((Value::Integer(x as mlua::Integer), Value::Integer(y as mlua::Integer)))
                }
                None => Ok((Value::Nil, Value::Nil)),
            }
        })?,
    )?;

    // tm:worldAt(x, y) -> the world position of that square's centre.
    //
    // The centre and not a corner, because what a game does with this is put
    // something on the tile.
    let sw = scene.clone();
    t.raw_set(
        "worldAt",
        lua.create_function(move |lua, (this, x, y): (Table, i64, i64)| {
            let e: u32 = this.raw_get("__id")?;
            let s = sw.borrow();
            match world_of_cell(&s, e, x, y) {
                Some(p) => Ok(crate::math_api::LuaVec3(p).into_lua(lua)?),
                None => Ok(Value::Nil),
            }
        })?,
    )?;

    // tm:resize{ cols =, rows =, offsetX =, offsetY = } — keep what overlaps.
    let qz = q.clone();
    t.raw_set(
        "resize",
        lua.create_function(move |_, (this, opts): (Table, Table)| {
            const CALL: &str = "tm:resize";
            let e: u32 = this.raw_get("__id")?;
            crate::opts::check_keys(&opts, TILE_RESIZE_KEYS, CALL)?;
            // A resize with no size is a mistake, not a no-op: somebody meant to
            // pass one and mistyped it, and the typo is already refused above.
            let cols = crate::opts::opt_num(&opts, CALL, "cols", 0.0, 8192.0)?;
            let rows = crate::opts::opt_num(&opts, CALL, "rows", 0.0, 8192.0)?;
            if cols.is_none() && rows.is_none() {
                return Err(mlua::Error::runtime(format!(
                    "{CALL}: give at least one of cols / rows"
                )));
            }
            qz.borrow_mut().push((
                e,
                crate::RichSet::TileResize {
                    cols: cols.map(|v| v as u32),
                    rows: rows.map(|v| v as u32),
                    ox: crate::opts::opt_num(&opts, CALL, "offsetX", -8192.0, 8192.0)?
                        .map(|v| v as i32)
                        .unwrap_or(0),
                    oy: crate::opts::opt_num(&opts, CALL, "offsetY", -8192.0, 8192.0)?
                        .map(|v| v as i32)
                        .unwrap_or(0),
                },
            ));
            Ok(())
        })?,
    )?;

    // tm:solid(x, y) -> whether the tileset says that square collides.
    let ssl = scene.clone();
    t.raw_set(
        "solid",
        lua.create_function(move |_, (this, x, y): (Table, u32, u32)| {
            let e: u32 = this.raw_get("__id")?;
            let s = ssl.borrow();
            let Some(p) = packed_at(&s, e, x, y) else { return Ok(false) };
            let Some(set) = tileset_of(&s, e) else { return Ok(false) };
            if set.is_empty_square(p) {
                return Ok(false);
            }
            Ok(set.collision(floptle_core::tile_index(p)).is_solid())
        })?,
    )?;

    // tm:oneWay(x, y) -> whether that square is a one-way platform: solid
    // from above only, so a character jumps up through it and lands on top.
    let sow = scene.clone();
    t.raw_set(
        "oneWay",
        lua.create_function(move |_, (this, x, y): (Table, u32, u32)| {
            let e: u32 = this.raw_get("__id")?;
            let s = sow.borrow();
            let Some(p) = packed_at(&s, e, x, y) else { return Ok(false) };
            let Some(set) = tileset_of(&s, e) else { return Ok(false) };
            if set.is_empty_square(p) {
                return Ok(false);
            }
            let cell = floptle_core::tile_index(p);
            Ok(set.collision(cell).is_solid() && set.one_way(cell))
        })?,
    )?;

    // tm:tags(x, y) -> the tileset's tags for that square, as a list.
    let stg = scene.clone();
    t.raw_set(
        "tags",
        lua.create_function(move |lua, (this, x, y): (Table, u32, u32)| {
            let e: u32 = this.raw_get("__id")?;
            let s = stg.borrow();
            let out = lua.create_table()?;
            let (Some(p), Some(set)) = (packed_at(&s, e, x, y), tileset_of(&s, e)) else {
                return Ok(out);
            };
            if set.is_empty_square(p) {
                return Ok(out);
            }
            for (i, tag) in set.tags(floptle_core::tile_index(p)).iter().enumerate() {
                out.raw_set(i + 1, tag.clone())?;
            }
            Ok(out)
        })?,
    )?;

    // tm:hasTag(x, y, tag) -> the common case of the above without a table
    // allocation per square, because a per-frame ground check does this.
    let sht = scene.clone();
    t.raw_set(
        "hasTag",
        lua.create_function(move |_, (this, x, y, tag): (Table, u32, u32, String)| {
            let e: u32 = this.raw_get("__id")?;
            let s = sht.borrow();
            let (Some(p), Some(set)) = (packed_at(&s, e, x, y), tileset_of(&s, e)) else {
                return Ok(false);
            };
            if set.is_empty_square(p) {
                return Ok(false);
            }
            Ok(set.tags(floptle_core::tile_index(p)).contains(&tag))
        })?,
    )?;

    // tm:path(from, to[, opts]) -> a list of square centres, and whether it
    // reaches `to`. A* over the map's own grid: solid tiles are walls, empty
    // squares and walk-through tiles are floor.
    let spa = scene.clone();
    t.raw_set(
        "path",
        lua.create_function(move |lua, (this, from, to, opts): (Table, Value, Value, Option<Table>)| {
            const CALL: &str = "tm:path";
            let e: u32 = this.raw_get("__id")?;
            let s = spa.borrow();
            let (Some(a), Some(b)) = (world_pos_of_value(&s, &from), world_pos_of_value(&s, &to)) else {
                return Err(mlua::Error::runtime(
                    "tm:path: expected two world positions (vec3s, {x=,y=,z=} or nodes)",
                ));
            };
            let mut diagonal = true;
            let mut avoid: Vec<String> = Vec::new();
            let mut costs: Vec<(String, f32)> = Vec::new();
            if let Some(o) = &opts {
                crate::opts::check_keys(o, TILE_PATH_KEYS, CALL)?;
                diagonal = crate::opts::opt_bool(o, CALL, "diagonal")?.unwrap_or(true);
                avoid = crate::opts::opt_str_list(o, CALL, "avoid")?.unwrap_or_default();
                if let Some(c) = o.get::<Option<Table>>("cost")? {
                    for pair in c.pairs::<String, f64>() {
                        let (tag, n) = pair.map_err(|_| {
                            mlua::Error::runtime("tm:path: cost is a table of tag = number, e.g. { mud = 3 }")
                        })?;
                        costs.push((tag, n as f32));
                    }
                }
            }
            let Some(m) = s.tilemaps.get(&e) else { return Ok((Value::Nil, Value::Boolean(false))) };
            let (cols, rows) = (m.cols, m.rows);
            let (Some(fc), Some(tc)) = (cell_of_world(&s, e, a), cell_of_world(&s, e, b)) else {
                return Ok((Value::Nil, Value::Boolean(false)));
            };
            let set = tileset_of(&s, e);
            let cost = |x: u32, y: u32| -> Option<f32> {
                let (Some(p), Some(set)) = (packed_at(&s, e, x, y), set) else { return Some(1.0) };
                if set.is_empty_square(p) {
                    return Some(1.0);
                }
                let ix = floptle_core::tile_index(p);
                if set.collision(ix).is_solid() {
                    return None;
                }
                let tags = set.tags(ix);
                if tags.iter().any(|t| avoid.contains(t)) {
                    return None;
                }
                Some(costs.iter().filter(|(t, _)| tags.contains(t)).map(|(_, c)| *c).fold(1.0, f32::max))
            };
            let Some((cells, reached)) = floptle_tiles::grid_path(cols, rows, &cost, fc, tc, diagonal) else {
                return Ok((Value::Nil, Value::Boolean(false)));
            };
            let out = lua.create_table()?;
            for (i, (x, y)) in cells.into_iter().enumerate() {
                if let Some(w) = world_of_cell(&s, e, x as i64, y as i64) {
                    out.raw_set(i + 1, crate::math_api::LuaVec3(w))?;
                }
            }
            Ok((Value::Table(out), Value::Boolean(reached)))
        })?,
    )?;

    // tm:autotile(x0, y0, x1, y1) — recompute the region's autotiled squares.
    //
    // A script that paints into an autotiled group has to say when it is done,
    // because retiling per `set` would be O(area) per square and would also fight
    // a stroke that is still being laid down.
    let qa = q.clone();
    t.raw_set(
        "autotile",
        lua.create_function(move |_, (this, x0, y0, x1, y1): (Table, i32, i32, i32, i32)| {
            let e: u32 = this.raw_get("__id")?;
            qa.borrow_mut().push((e, crate::RichSet::TileAutotile { x0, y0, x1, y1 }));
            Ok(())
        })?,
    )?;
    Ok(t)
}

/// One square as the mirror holds it, or `None` outside the grid.
///
/// Outside reads as absent rather than wrapping: a loop that runs one past the
/// edge is a bug in the caller's bounds, and wrapping would hide it by answering
/// about the far side of the map.
fn packed_at(s: &crate::SceneMirror, e: u32, x: u32, y: u32) -> Option<u32> {
    let m = s.tilemaps.get(&e)?;
    (x < m.cols && y < m.rows).then(|| m.data.get((y * m.cols + x) as usize).copied())?
}

/// The tileset a tilemap node references, if it has one and it is loaded.
fn tileset_of(s: &crate::SceneMirror, e: u32) -> Option<&floptle_tiles::TileSet> {
    let path = &s.tilemaps.get(&e)?.tileset;
    (!path.is_empty()).then(|| s.tilesets.get(path))?
}

/// Which square of a tilemap a world point falls in.
///
/// Goes through the node's full world transform, so a rotated or scaled tilemap
/// answers correctly. The grid is centred on the node and row 0 is the TOP —
/// both conventions come from the mesh builder, and this is the only place a
/// script has to trust rather than reproduce them.
fn cell_of_world(s: &crate::SceneMirror, e: u32, p: glam::DVec3) -> Option<(u32, u32)> {
    let m = s.tilemaps.get(&e)?;
    if m.tile <= 0.0 || m.cols == 0 || m.rows == 0 {
        return None;
    }
    let xf = world_transform_of(s, e);
    // World -> local. Scale is divided out per axis; a zero axis makes the map
    // degenerate, and answering about a collapsed grid would be a made-up number.
    let rel = xf.rotation.inverse() * (p - xf.translation).as_vec3();
    let s3 = xf.scale;
    if s3.x.abs() < 1e-9 || s3.y.abs() < 1e-9 {
        return None;
    }
    let local = glam::Vec2::new(rel.x / s3.x, rel.y / s3.y);
    // The cells' shape is the tileset's: squares, diamonds or hexagons.
    let layout = floptle_tiles::CellLayout::of(s.tilesets.get(&m.tileset), m.cols, m.rows, m.tile);
    let (x, y) = layout.cell_at(local.x, local.y);
    let (x, y) = (x as i64, y as i64);
    (x >= 0 && y >= 0 && x < m.cols as i64 && y < m.rows as i64)
        .then_some((x as u32, y as u32))
}

/// The world position of a square's centre — the inverse of [`cell_of_world`].
fn world_of_cell(s: &crate::SceneMirror, e: u32, x: i64, y: i64) -> Option<glam::DVec3> {
    let m = s.tilemaps.get(&e)?;
    if x < 0 || y < 0 || x >= m.cols as i64 || y >= m.rows as i64 {
        return None;
    }
    let layout = floptle_tiles::CellLayout::of(s.tilesets.get(&m.tileset), m.cols, m.rows, m.tile);
    let [cx, cy] = layout.center(x as i32, y as i32);
    let local = glam::Vec3::new(cx, cy, 0.0);
    let xf = world_transform_of(s, e);
    Some(xf.translation + (xf.rotation * (xf.scale * local)).as_dvec3())
}

/// A sprite's scale argument: one number for both axes, or a `vec2` (or any
/// `{x=, y=}` table) for squash-and-stretch. Missing = 1.
///
/// One argument slot rather than a trailing `sy`, because the tail of `b:draw`
/// is already the tint and a game should not have to spell four colours to
/// stretch a sprite.
fn sprite_scale(v: &Value) -> [f32; 2] {
    match v {
        Value::Nil => [1.0, 1.0],
        Value::Number(n) => [*n as f32; 2],
        Value::Integer(i) => [*i as f32; 2],
        other => match crate::math_api::vec3_of(other) {
            Some(v) => [v.x as f32, v.y as f32],
            None => [1.0, 1.0],
        },
    }
}

/// The handle `node:sprites()` returns.
///
/// One method, on purpose. `b:draw(...)` is immediate mode — the same contract
/// as `draw.*` and `gizmo.*`: what you draw this frame is what shows, and next
/// frame starts empty. There is nothing to allocate, nothing to pool, and no
/// `clear()` to forget on the frame a wave dies.
fn new_sprite_batch_handle(
    lua: &Lua,
    e: u32,
    draws: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<u32, Vec<floptle_core::Sprite>>>>,
) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("__id", e)?;
    #[allow(clippy::type_complexity)]
    let f = lua.create_function(
        move |_,
              (this, x, y, z, scale, rot, cell, r, g, b, a): (
            Table,
            f32,
            f32,
            Option<f32>,
            Value,
            Option<f32>,
            Option<u32>,
            Option<f32>,
            Option<f32>,
            Option<f32>,
            Option<f32>,
        )| {
            let e: u32 = this.raw_get("__id")?;
            let sprite = floptle_core::Sprite {
                pos: [x, y, z.unwrap_or(0.0)],
                rot: rot.unwrap_or(0.0),
                scale: sprite_scale(&scale),
                cell: cell.unwrap_or(0),
                // The tint defaults to white, so the common call is short and
                // a game only pays for colour where it wants colour.
                tint: [r.unwrap_or(1.0), g.unwrap_or(1.0), b.unwrap_or(1.0), a.unwrap_or(1.0)],
            };
            draws.borrow_mut().entry(e).or_default().push(sprite);
            Ok(())
        },
    )?;
    t.raw_set("draw", f)?;
    Ok(t)
}

/// Apply a string-valued component field — the string counterpart of
/// [`apply_component_field`], for path/text fields that a number can't express.
/// The headline use is animating a UI image's texture (sprite frame-swapping);
/// also covers a Material's texture and a text element's string. Used by the
/// animation system's property tracks (and available for future Lua setters).
pub fn apply_component_field_str(world: &mut World, ent: Entity, comp: &str, field: &str, val: &str) {
    // `Material:<object>` addresses ONE part of a model's materials. Matching on
    // the head lets the same arm serve a whole node and one of its parts, which
    // is the point of the namespace: everything that can already do this to a
    // Material can do it to a part without knowing that is what it is doing.
    let comp_head =
        if comp.starts_with(OBJECT_MATERIAL_PREFIX) { OBJECT_MATERIAL_PREFIX } else { comp };
    match comp_head {
        "CloudLayer" => {
            if let Some(c) = world.get_mut::<floptle_core::CloudLayer>(ent) {
                apply_cloud_layer_fields(c, &[(field.to_string(), crate::CompVal::Str(val.to_string()))]);
            }
        }
        "UiElement" => {
            if let Some(spec) = world.get_mut::<floptle_ui::ElementSpec>(ent) {
                match field {
                    // Swap the image's texture; create the image slot on demand
                    // so a track can turn a bare element into a sprite.
                    "image" | "texture" => match &mut spec.image {
                        Some(img) => img.texture = val.to_string(),
                        None => {
                            spec.image = Some(floptle_ui::ImageSpec {
                                texture: val.to_string(),
                                ..Default::default()
                            })
                        }
                    },
                    "text" => {
                        if let Some(t) = &mut spec.text {
                            t.text = val.to_string();
                        }
                    }
                    // Swap which named style paints this element — a row that
                    // becomes an error row, a button that turns primary.
                    "style" => spec.style = val.to_string(),
                    _ => {}
                }
            }
        }
        "Material" | OBJECT_MATERIAL_PREFIX => {
            if let Some(m) =
                material_target(world, ent, comp, MATERIAL_STR_FIELDS.contains(&field), field == "shader" && !val.is_empty())
            {
                // `""` clears a slot — the spelling `texture` already used, kept
                // for the surface maps so there is one rule, not five.
                let path = (!val.is_empty()).then(|| val.to_string());
                match field {
                    "texture" => m.texture = path,
                    "normalMap" => m.normal_map = path,
                    "roughnessMap" => m.roughness_map = path,
                    "metallicMap" => m.metallic_map = path,
                    "occlusionMap" => m.ao_map = path,
                    "emissiveMap" => m.emissive_map = path,
                    "shader" => m.shader = path,
                    "shading" => {
                        if let Some(sh) = floptle_core::Shading::parse(val) {
                            m.shading = sh;
                        }
                    }
                    "refraction" => {
                        if let Some(r) = floptle_core::Refraction::parse(val) {
                            m.refraction = r;
                        }
                    }
                    _ => {}
                }
            }
        }
        // `cam.projection = "orthographic"`: the switch `setCamera{
        // projection = ... }` makes, from the component.
        "Camera" => {
            if field == "projection"
                && let Some(o) = Matter::parse_projection(val)
                && let Some(Matter::Camera { ortho, .. }) = world.get_mut::<Matter>(ent)
            {
                *ortho = o;
            }
        }
        _ => {}
    }
}

/// Which project material file each of `e`'s materials follows, by component
/// name. Materials of their own are absent.
pub(crate) fn mirror_material_sources(world: &World, e: Entity) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(src) = world.get::<floptle_core::Material>(e).and_then(|m| m.source.clone()) {
        out.insert("Material".to_string(), src);
    }
    if let Some(om) = world.get::<floptle_core::ObjectMaterials>(e) {
        for (key, m) in &om.0 {
            if let Some(src) = &m.source {
                out.insert(format!("{OBJECT_MATERIAL_PREFIX}{key}"), src.clone());
            }
        }
    }
    out
}

/// The **text** half of [`mirror_components`]: every path-or-name field a
/// property lane can write, read back.
///
/// It exists because there was no way to notice one had changed. `mirror_components`
/// is `f64` by construction, so the timeline's record pass — which works by
/// diffing that map against a baseline — could see a number move and could not
/// see a texture swap. Recording a sprite animation by changing the material's
/// texture therefore wrote **nothing at all**, with no error and no lane: the
/// one gesture the feature is for.
///
/// Kept in step with [`apply_component_field_str`]. A field this
/// reads and that cannot write is a key that never plays back; one that writes
/// and this cannot read is a lane record will never notice. Both are silent, so
/// the two lists are the same list.
pub fn mirror_component_strings(
    world: &World,
    e: Entity,
) -> HashMap<String, HashMap<String, String>> {
    let mut out: HashMap<String, HashMap<String, String>> = HashMap::new();
    // A cleared slot reads as `""`, which is the same spelling that clears one —
    // so a lane can key "no texture here" rather than only ever being able to
    // key a path.
    let paths = |m: &floptle_core::Material| {
        let p = |o: &Option<String>| o.clone().unwrap_or_default();
        HashMap::from([
            ("texture".to_string(), p(&m.texture)),
            ("normalMap".to_string(), p(&m.normal_map)),
            ("roughnessMap".to_string(), p(&m.roughness_map)),
            ("metallicMap".to_string(), p(&m.metallic_map)),
            ("occlusionMap".to_string(), p(&m.ao_map)),
            ("emissiveMap".to_string(), p(&m.emissive_map)),
            ("shading".to_string(), m.shading.as_str().to_string()),
            ("shader".to_string(), p(&m.shader)),
            ("refraction".to_string(), m.refraction.as_str().to_string()),
        ])
    };
    if let Some(m) = world.get::<floptle_core::Material>(e) {
        out.insert("Material".to_string(), paths(m));
    }
    // …and every per-object override, so `node:material("Clothing").texture`
    // reads back what the part is wearing.
    if let Some(om) = world.get::<floptle_core::ObjectMaterials>(e) {
        for (key, m) in &om.0 {
            out.insert(format!("{OBJECT_MATERIAL_PREFIX}{key}"), paths(m));
        }
    }
    if let Some(spec) = world.get::<floptle_ui::ElementSpec>(e) {
        let mut fields = HashMap::from([("style".to_string(), spec.style.clone())]);
        if let Some(img) = &spec.image {
            fields.insert("image".to_string(), img.texture.clone());
        }
        if let Some(t) = &spec.text {
            fields.insert("text".to_string(), t.text.clone());
        }
        out.insert("UiElement".to_string(), fields);
    }
    // A cloud layer's names — which body, which map, which shape — read back
    // in the spellings `node:setCloudLayer` takes. Its numbers are in
    // `mirror_components`; without this half, `body` and `map` read as nil.
    if let Some(c) = world.get::<floptle_core::CloudLayer>(e) {
        out.insert(
            "CloudLayer".to_string(),
            floptle_core::cloud_layer::CLOUD_TEXT_KEYS
                .iter()
                .filter_map(|k| c.text(k).map(|v| (k.to_string(), v)))
                .collect(),
        );
    }
    // Which projection a camera draws with, in the names `setCamera` takes.
    if let Some(Matter::Camera { ortho, .. }) = world.get::<Matter>(e) {
        let p = if *ortho { "orthographic" } else { "perspective" };
        out.insert("Camera".to_string(), HashMap::from([("projection".to_string(), p.to_string())]));
    }
    out
}

/// Every material's shader knobs on this node — the node's own `Material` and
/// each per-part override — for read-back through a handle's `:shaderParam` /
/// `:shaderTexture`. Only materials that carry any, so a
/// scene with no `.flsl` on anything mirrors nothing here.
pub fn mirror_shader_state(world: &World, e: Entity) -> HashMap<String, crate::ShaderState> {
    let mut out = HashMap::new();
    let knobs = |m: &floptle_core::Material| -> Option<crate::ShaderState> {
        (!m.shader_params.is_empty() || !m.shader_textures.is_empty())
            .then(|| (m.shader_params.clone(), m.shader_textures.clone()))
    };
    if let Some(k) = world.get::<floptle_core::Material>(e).and_then(knobs) {
        out.insert("Material".to_string(), k);
    }
    if let Some(om) = world.get::<floptle_core::ObjectMaterials>(e) {
        for (key, m) in &om.0 {
            if let Some(k) = knobs(m) {
                out.insert(format!("{OBJECT_MATERIAL_PREFIX}{key}"), k);
            }
        }
    }
    out
}

/// Put one **sprite frame** on a node: the image, how it is cut, and which
/// piece — written together.
///
/// Four values, one act. Animating them as four lanes is what confined a clip
/// to a single sheet: a texture key and a grid key that land on different
/// frames give you a cell index read against the wrong grid, which draws a
/// slice of the wrong picture and never reports anything.
///
/// The cell lands on whichever thing owns it — see [`set_sprite_cell`].
pub fn apply_sprite_frame(
    world: &mut World,
    ent: Entity,
    texture: &str,
    cols: u32,
    rows: u32,
    cell: u32,
) {
    if let Some(m) = world.get_mut::<floptle_core::Material>(ent) {
        m.texture = (!texture.is_empty()).then(|| texture.to_string());
        m.sheet_cols = cols.max(1);
        m.sheet_rows = rows.max(1);
    }
    set_sprite_cell(world, ent, cell);
}

/// **Put a spritesheet cell where the thing that draws it will read it.**
///
/// A [`Matter::Sprite`] carries its own `cell` and ignores its Material's, so a
/// cell written to the Material of a Sprite node sets a number the Inspector
/// shows and nothing draws. Every other surface reads the Material's.
///
/// This is one function because the rule was written twice and only one copy
/// knew it: `apply_sprite_frame` got it right, and the `Material ▸ cell`
/// property lane did not — so recording a sprite's cell in the timeline keyed
/// the change correctly and played it back into a field with no reader. The
/// keys were there, the values were right, and the sprite never moved.
pub fn set_sprite_cell(world: &mut World, ent: Entity, cell: u32) {
    if let Some(Matter::Sprite { cell: c, .. }) = world.get_mut::<floptle_core::Matter>(ent) {
        *c = cell;
        // **And the Material's copy is NOT written.** It is unused
        // here, the Inspector re-seeds its frame grid from the node every time
        // it draws, and writing it would mutate the material on every frame of
        // every playback — a scene that marks itself edited because somebody
        // pressed play. An existing guard says so, and it caught this being
        // added.
        return;
    }
    if let Some(m) = world.get_mut::<floptle_core::Material>(ent) {
        m.cell = cell;
    }
}

/// Read a node's current sprite frame — the inverse of [`apply_sprite_frame`].
///
/// Used to key "what it looks like now", so recording a sprite lane takes the
/// same four values back out that playing one puts in.
pub fn read_sprite_frame(world: &World, ent: Entity) -> Option<(String, u32, u32, u32)> {
    let cell = effective_cell(world, ent);
    let m = world.get::<floptle_core::Material>(ent)?;
    Some((m.texture.clone().unwrap_or_default(), m.sheet_cols.max(1), m.sheet_rows.max(1), cell))
}

/// Install the cross-node / cross-script reference layer into the Lua state: the `node`
/// and `script` metatables (transform/body access + hierarchy traversal + method/state
/// access) and the `find` / `findAll` / `findScript` globals. The handle closures share
/// the scene mirror + body bridges + env map via `shared`.
pub(crate) fn install_handle_api(lua: &Lua, shared: &Shared) -> mlua::Result<()> {
    install_node_metatable(lua, shared)?;
    install_component_metatable(lua, shared)?;
    install_sprite_metatable(lua, shared)?;
    install_list_mt(lua)?;
    install_node_methods(lua, shared)?;
    install_script_metatable(lua, shared)?;
    install_find_globals(lua, shared)?;
    Ok(())
}

/// Every `find*` takes the same optional trailing options table, so the rule
/// is learned once. See [`FindScope`] for why enabled-only is the default.
///
/// ```lua
/// find("Player")                        -- enabled only (the default)
/// find("Player", { scope = "all" })     -- switched-off ones too
/// find("Spawner", { scope = "disabled" })
/// findAll("Enemy", { includeDisabled = true })   -- sugar for scope="all"
/// ```
///
/// A wrong key and a wrong value both raise, listing what is accepted: a
/// defaulted typo is an options table nobody can see the effect of.
/// `{ quiet = true }`: a lookup that finds nothing says nothing. For a game
/// that looks for a manager and makes one when it is missing, where finding
/// nothing is the expected answer and not a mistake.
fn find_quiet(opts: &Option<Value>) -> bool {
    matches!(opts, Some(Value::Table(t)) if t.get::<Option<bool>>("quiet").ok().flatten() == Some(true))
}

fn find_scope(opts: &Option<Value>) -> mlua::Result<crate::FindScope> {
    let t = match opts {
        None | Some(Value::Nil) => return Ok(crate::FindScope::default()),
        Some(Value::Table(t)) => t,
        Some(_) => {
            return Err(mlua::Error::RuntimeError(
                "the second argument to find/findAll/findScript/findTagged is an options \
                 TABLE, e.g. { scope = \"all\" }"
                    .into(),
            ));
        }
    };
    for pair in t.clone().pairs::<String, Value>() {
        let (k, _) = pair?;
        if !matches!(k.as_str(), "scope" | "includeDisabled" | "onlyDisabled" | "quiet") {
            return Err(mlua::Error::RuntimeError(format!(
                "find options: unknown key '{k}' — accepted: scope, includeDisabled, \
                 onlyDisabled, quiet"
            )));
        }
    }
    if let Some(s) = t.get::<Option<String>>("scope")? {
        return crate::FindScope::parse(&s).ok_or_else(|| {
            mlua::Error::RuntimeError(format!(
                "find options: scope = '{s}' — accepted: {}",
                crate::FindScope::ACCEPTS.join(", ")
            ))
        });
    }
    if t.get::<Option<bool>>("onlyDisabled")?.unwrap_or(false) {
        return Ok(crate::FindScope::Disabled);
    }
    if t.get::<Option<bool>>("includeDisabled")?.unwrap_or(false) {
        return Ok(crate::FindScope::All);
    }
    Ok(crate::FindScope::default())
}

/// The node handle's metatable: `node.x`, `node.pos`, the component fields and every write a script makes through a node.
fn install_node_metatable(lua: &Lua, shared: &Shared) -> mlua::Result<()> {
// ---- node metatable -------------------------------------------------------------
let node_mt = lua.create_table()?;
{
    let scene = shared.scene.clone();
    let carry = shared.carry.clone();
    let bodies = shared.bodies.clone();
    let body_changes = shared.body_changes.clone();
    let ui_text_changes = shared.ui_text_changes.clone();
    let ui_style_changes = shared.ui_style_changes.clone();
    let node_strs_r = shared.component_strs.clone();
    let ui_focus = shared.ui_focus.clone();
    let layer_changes = shared.layer_changes.clone();
    let enabled_changes = shared.enabled_changes.clone();
    let children_r = shared.children_changes.clone();
    let cast_shadow_r = shared.cast_shadow_changes.clone();
    let persistent_changes = shared.persistent_changes.clone();
    let tag_changes = shared.tag_changes.clone();
    let name_changes = shared.name_changes.clone();
    let idx = lua.create_function(move |lua, (this, key): (Table, String)| {
        let e: u32 = this.raw_get("__id")?;
        // `node.pos` — the position as a vec3 value. The script's OWN node
        // table carries live raw x/y/z (possibly written earlier this
        // hook), so prefer those; cross-node handles read the mirror.
        if key == "pos" {
            if let (Ok(x), Ok(y), Ok(z)) = (
                this.raw_get::<f64>("x"),
                this.raw_get::<f64>("y"),
                this.raw_get::<f64>("z"),
            ) {
                return crate::math_api::LuaVec3(glam::DVec3::new(x, y, z)).into_lua(lua);
            }
            if let Some(tr) = scene.borrow().transforms.get(&e) {
                return crate::math_api::LuaVec3(tr.translation).into_lua(lua);
            }
            return Ok(Value::Nil);
        }
        // `node.tickPos` / `node.tickX|Y|Z` — the body's pose at the start
        // of this tick, in absolute world coordinates.
        //
        // `x`/`y`/`z` are the *interpolated render pose* between ticks, so
        // building a hurtbox from them inside `fixedUpdate` is an
        // alpha-dependent read: frame-rate-dependent, and therefore
        // impossible for any replay to reproduce
        // (`docs/multiplayer.md` §3). The own-node table
        // carries live raw tick fields (possibly written earlier this
        // hook), so prefer those; a cross-node handle reads the body
        // bridge. Neither answers on a node with no body.
        // `node.carry` — how far the world under this node was carried
        // since the last pass (see `Shared::carry`); zero when nothing moved.
        if key == "carry" {
            let c = carry.borrow().get(&e).copied().unwrap_or([0.0; 3]);
            return crate::math_api::LuaVec3(glam::DVec3::from_array(c)).into_lua(lua);
        }
        if matches!(key.as_str(), "tickPos" | "tickX" | "tickY" | "tickZ") {
            let own = (
                this.raw_get::<f64>("tickX"),
                this.raw_get::<f64>("tickY"),
                this.raw_get::<f64>("tickZ"),
            );
            let p = match own {
                (Ok(x), Ok(y), Ok(z)) => Some([x, y, z]),
                _ => bodies.borrow().get(&e).map(|b| b.pos),
            };
            let Some(p) = p else { return Ok(Value::Nil) };
            return Ok(match key.as_str() {
                "tickX" => Value::Number(p[0]),
                "tickY" => Value::Number(p[1]),
                "tickZ" => Value::Number(p[2]),
                _ => crate::math_api::LuaVec3(
                    glam::DVec3::new(p[0], p[1], p[2]),
                ).into_lua(lua)?,
            });
        }
        // Transform reads.
        {
            let s = scene.borrow();
            // `node.worldX/worldY/worldZ` / `node.worldPos` — the position in
            // World space, composed up the parent chain. Read-only, and the
            // answer to a whole class of "my unit walked off forever": x/y/z
            // are local, so a script that compares a node under a moved
            // parent against a world-space target never arrives.
            if matches!(key.as_str(), "worldX" | "worldY" | "worldZ" | "worldPos") {
                if !s.transforms.contains_key(&e) {
                    return Ok(Value::Nil);
                }
                // Live local position when this is the script's own node, so
                // `node.pos = p` is visible to `node.worldX` on the very next
                // line rather than one hook later.
                let w = world_transform_of_handle(&s, &this, e).translation;
                return Ok(match key.as_str() {
                    "worldX" => Value::Number(w.x),
                    "worldY" => Value::Number(w.y),
                    "worldZ" => Value::Number(w.z),
                    _ => crate::math_api::LuaVec3(w).into_lua(lua)?,
                });
            }
            if let Some(tr) = s.transforms.get(&e) {
                match key.as_str() {
                    "x" => return Ok(Value::Number(tr.translation.x)),
                    "y" => return Ok(Value::Number(tr.translation.y)),
                    "z" => return Ok(Value::Number(tr.translation.z)),
                    "scale" | "scale_x" | "scaleX" => {
                        return Ok(Value::Number(tr.scale.x as f64));
                    }
                    "scale_y" | "scaleY" => return Ok(Value::Number(tr.scale.y as f64)),
                    "scale_z" | "scaleZ" => return Ok(Value::Number(tr.scale.z as f64)),
                    // `node.size` — the whole scale as a vec3, for the
                    // non-uniform case (`node.scale` stays the uniform
                    // shortcut it has always been).
                    "size" => {
                        return crate::math_api::LuaVec3(glam::DVec3::new(
                                tr.scale.x as f64,
                                tr.scale.y as f64,
                                tr.scale.z as f64,
                            )).into_lua(lua);
                    }
                    "yaw" | "pitch" | "roll" => {
                        let (y, p, r) = tr.rotation.to_euler(EulerRot::YXZ);
                        let v = match key.as_str() {
                            "yaw" => y,
                            "pitch" => p,
                            _ => r,
                        };
                        return Ok(Value::Number(v as f64));
                    }
                    _ => {}
                }
            }
        }
        // Identity / hierarchy fields.
        match key.as_str() {
            // A retired handle still says which node it was.
            "id" => return Ok(Value::Integer(this.raw_get::<Option<u32>>("__was")?.unwrap_or(e) as mlua::Integer)),
            "name" => {
                // Read-your-writes: a rename lands in the scene after the pass.
                let n = name_changes.borrow().get(&e).cloned().or_else(|| scene.borrow().names.get(&e).cloned());
                return Ok(match n {
                    Some(n) => Value::String(lua.create_string(&n)?),
                    None => Value::Nil,
                });
            }
            "valid" => return Ok(Value::Boolean(scene.borrow().transforms.contains_key(&e))),
            "parent" => {
                let p = scene.borrow().parent.get(&e).copied();
                return Ok(match p {
                    Some(p) => Value::Table(new_node_handle(lua, p)?),
                    None => Value::Nil,
                });
            }
            // `node.scripts` — every script on this node, as handles, in
            // the order they were attached. Possibly empty, never nil.
            //
            // This is the plural of `node:getScript(name)`, and it exists
            // because the singular is unanswerable until you already know
            // the answer: a script reaching across to a sibling or a parent
            // has to spell the name exactly, a wrong spelling reads `nil`,
            // and `nil` is also what "no such node" and "not running yet"
            // look like. `for _, s in ipairs(n.scripts) do print(s.kind)
            // end` settles which of those it is in one line, and reaching
            // for the plural first is what people actually type.
            "scripts" => {
                let kinds = scene.borrow().kinds_on(e).to_vec();
                let arr = lua.create_table()?;
                for (i, k) in kinds.iter().enumerate() {
                    arr.set(i + 1, new_script_handle(lua, e, k)?)?;
                }
                return Ok(Value::Table(arr));
            }
            // The mesh node's current model path (nil on non-mesh nodes). Assigning it
            // (see __newindex) swaps the model at runtime.
            "model" => {
                let m = scene.borrow().models.get(&e).cloned();
                return Ok(match m {
                    Some(p) => Value::String(lua.create_string(&p)?),
                    None => Value::Nil,
                });
            }
            // Whether the node's geometry is drawn (true unless explicitly hidden).
            "visible" => {
                let v = scene.borrow().visible.get(&e).copied().unwrap_or(true);
                return Ok(Value::Boolean(v));
            }
            // Read-your-writes within the frame, then the scene mirror.
            "enabled" => {
                let v = enabled_changes
                    .borrow()
                    .get(&e)
                    .copied()
                    .unwrap_or_else(|| !scene.borrow().disabled.contains(&e));
                return Ok(Value::Boolean(v));
            }
            // Whether the node's children are on (its own `ChildrenOff`; the
            // region streaming writes one on a room it puts away).
            "childrenEnabled" => {
                let v = children_r
                    .borrow()
                    .get(&e)
                    .copied()
                    .unwrap_or_else(|| !scene.borrow().children_off.contains(&e));
                return Ok(Value::Boolean(v));
            }
            // Whether the node casts sun shadows (read-your-writes, then the
            // mirror; absent = casts).
            "castShadow" => {
                let v = cast_shadow_r
                    .borrow()
                    .get(&e)
                    .copied()
                    .unwrap_or_else(|| scene.borrow().cast_shadow.get(&e).copied().unwrap_or(true));
                return Ok(Value::Boolean(v));
            }
            // Whether the node survives a scene swap (read-your-writes, as
            // above). Reports what was SET on this node — the subtree rule
            // means a child of a persistent folder also survives, but it is
            // the folder that carries the flag.
            "persistent" => {
                let v = persistent_changes
                    .borrow()
                    .get(&e)
                    .copied()
                    .unwrap_or_else(|| scene.borrow().persistent.contains(&e));
                return Ok(Value::Boolean(v));
            }
            // The node's collision/query layer, by name ("Default" when unset) —
            // read-your-writes within the frame via the pending-changes map.
            "layer" => {
                let l = layer_changes
                    .borrow()
                    .get(&e)
                    .cloned()
                    .or_else(|| scene.borrow().layers.get(&e).cloned())
                    .unwrap_or_else(|| floptle_core::layers::DEFAULT_LAYER.to_string());
                return Ok(Value::String(lua.create_string(&l)?));
            }
            // The node's tags as a fresh array table (possibly empty) —
            // read-your-writes via the pending map, like `layer`.
            "tags" => {
                let tags = tag_changes
                    .borrow()
                    .get(&e)
                    .cloned()
                    .or_else(|| scene.borrow().tags.get(&e).cloned())
                    .unwrap_or_default();
                let arr = lua.create_table()?;
                for (i, t) in tags.iter().enumerate() {
                    arr.set(i + 1, lua.create_string(t)?)?;
                }
                return Ok(Value::Table(arr));
            }
            // A UI element's text (nil on non-text nodes). Assigning it (see
            // __newindex) changes what the label shows — read-your-writes within
            // the frame via the pending-changes map.
            "text" => {
                let t = ui_text_changes
                    .borrow()
                    .get(&e)
                    .cloned()
                    .or_else(|| scene.borrow().ui_texts.get(&e).cloned());
                return Ok(match t {
                    Some(t) => Value::String(lua.create_string(&t)?),
                    None => Value::Nil,
                });
            }
            // A UI image's texture path (nil on elements with no image).
            // Readable as well as writable, so `node.texture` behaves like
            // `node.text` rather than being a write-only corner.
            "texture" => {
                let t = node_strs_r
                    .borrow()
                    .get(&(e, "UiElement".to_string(), "texture".to_string()))
                    .cloned()
                    .or_else(|| scene.borrow().ui_textures.get(&e).cloned());
                return Ok(match t {
                    Some(t) => Value::String(lua.create_string(&t)?),
                    None => Value::Nil,
                });
            }
            // The element's style name. Same read-your-writes rule as
            // `text`: a write earlier this frame reads back before the
            // flush to the ECS.
            "style" => {
                let s = ui_style_changes
                    .borrow()
                    .get(&e)
                    .cloned()
                    .or_else(|| scene.borrow().ui_styles.get(&e).cloned());
                return Ok(match s {
                    Some(s) => Value::String(lua.create_string(&s)?),
                    None => Value::Nil,
                });
            }
            // Is the keyboard/gamepad ring on this element right now? Read
            // only — moving focus is `ui.focus(node)`, so there is exactly
            // one place that can change it and one place to look for bugs.
            "focused" => return Ok(Value::Boolean(*ui_focus.borrow() == Some(e))),
            // Which row of a repeater this is, 0-based. `nil` on anything
            // a repeater didn't spawn — so `if node.index then` is a
            // perfectly good "am I a row".
            "index" => {
                return Ok(match scene.borrow().repeat_index.get(&e) {
                    Some(i) => Value::Integer(*i as mlua::Integer),
                    None => Value::Nil,
                });
            }
            _ => {}
        }
        // Physics body fields.
        match key.as_str() {
            "vx" | "vy" | "vz" => {
                let vel = body_changes
                    .borrow()
                    .get(&e)
                    .copied()
                    .or_else(|| bodies.borrow().get(&e).map(|b| b.vel));
                return Ok(match vel {
                    Some(v) => Value::Number(match key.as_str() {
                        "vx" => v[0],
                        "vy" => v[1],
                        _ => v[2],
                    } as f64),
                    None => Value::Nil,
                });
            }
            "up_x" | "up_y" | "up_z" | "upX" | "upY" | "upZ" => {
                return Ok(match bodies.borrow().get(&e) {
                    Some(b) => Value::Number(match key.as_str() {
                        "up_x" | "upX" => b.up[0],
                        "up_y" | "upY" => b.up[1],
                        _ => b.up[2],
                    } as f64),
                    None => Value::Nil,
                });
            }
            // ---- the vector reads ------------------------------------
            // `node.vel`, `node.up`, `node.forward`, `node.right`: the same
            // state the scalar fields above expose, as one vec3 each — so a
            // controller writes `node.vel = node.vel + up * jump` instead of
            // three lines and a hand-rolled `norm(x, y, z)`.
            "vel" => {
                let vel = body_changes
                    .borrow()
                    .get(&e)
                    .copied()
                    .or_else(|| bodies.borrow().get(&e).map(|b| b.vel));
                return Ok(match vel {
                    Some(v) => crate::math_api::LuaVec3(glam::DVec3::new(
                            v[0] as f64,
                            v[1] as f64,
                            v[2] as f64,
                        )).into_lua(lua)?,
                    None => Value::Nil,
                });
            }
            "up" => {
                return Ok(match bodies.borrow().get(&e) {
                    Some(b) => crate::math_api::LuaVec3(glam::DVec3::new(
                            b.up[0] as f64,
                            b.up[1] as f64,
                            b.up[2] as f64,
                        )).into_lua(lua)?,
                    None => Value::Nil,
                });
            }
            // What the body is touching: the floor under it, and the
            // steepest thing it is pressed against. `nil` when there is no
            // such surface this step — `if node.wallNormal then` is the
            // whole test. A controller uses the second one to stop pushing
            // into a cliff, which is what otherwise fires it into the sky.
            "groundNormal" | "wallNormal" => {
                let n = bodies.borrow().get(&e).and_then(|b| {
                    if key == "groundNormal" { b.ground_normal } else { b.wall_normal }
                });
                return Ok(match n {
                    Some(v) => crate::math_api::LuaVec3(glam::DVec3::new(
                            v[0] as f64,
                            v[1] as f64,
                            v[2] as f64,
                        )).into_lua(lua)?,
                    None => Value::Nil,
                });
            }
            // Facing, from the node's rotation (not the body) so it answers
            // on anything with a transform. −Z forward matches the camera
            // convention (`floptle_render::camera`), +X right, +Y local up.
            "forward" | "right" | "localUp" => {
                // The handle's live rotation: a turn written earlier in this
                // hook already faces the new way.
                let rot = {
                    let s = scene.borrow();
                    s.transforms.contains_key(&e).then(|| live_local_of(&s, &this, e).rotation)
                };
                return Ok(match rot {
                    Some(r) => {
                        let v = match key.as_str() {
                            "forward" => r * glam::Vec3::NEG_Z,
                            "right" => r * glam::Vec3::X,
                            _ => r * glam::Vec3::Y,
                        };
                        crate::math_api::LuaVec3(
                            glam::DVec3::new(v.x as f64, v.y as f64, v.z as f64),
                        ).into_lua(lua)?
                    }
                    None => Value::Nil,
                });
            }
            "grounded" => {
                return Ok(Value::Boolean(
                    bodies.borrow().get(&e).map(|b| b.grounded).unwrap_or(false),
                ));
            }
            // What the capsule's feet moved the body along its up last tick,
            // and whether that was a step rather than ground being followed:
            // a controller eases its camera or model by exactly the pop
            // instead of guessing at one from positions.
            "snapDelta" => {
                return Ok(Value::Number(bodies.borrow().get(&e).map(|b| b.snap_delta as f64).unwrap_or(0.0)));
            }
            "snapStep" => {
                return Ok(Value::Boolean(bodies.borrow().get(&e).is_some_and(|b| b.snap_step)));
            }
            // How hard the ground pushes back, as a force: a wheel's tyre
            // load, read beside `grounded` and `groundNormal`.
            "contactForce" => {
                return Ok(Value::Number(bodies.borrow().get(&e).map(|b| b.contact_force as f64).unwrap_or(0.0)));
            }
            "asleep" => {
                let bodies = bodies.borrow();
                if let Some(b) = bodies.get(&e) {
                    return Ok(Value::Boolean(b.asleep));
                }
                // A part of an assembly is asleep when its craft is: the
                // nearest node above it with a body of its own is the root
                // whose compound it is part of.
                let s = scene.borrow();
                if s.components.get(&e).is_some_and(|c| c.contains_key("RigidBody")) {
                    let mut cur = e;
                    for _ in 0..64 {
                        let Some(&p) = s.parent.get(&cur) else { break };
                        if let Some(b) = bodies.get(&p) {
                            return Ok(Value::Boolean(b.asleep));
                        }
                        cur = p;
                    }
                }
                return Ok(Value::Boolean(false));
            }
            // Why it is awake, a part reading its craft's, as `asleep` does.
            "wake" => {
                let bodies = bodies.borrow();
                let mut why = bodies.get(&e).map(|b| b.wake);
                if why.is_none() {
                    let s = scene.borrow();
                    if s.components.get(&e).is_some_and(|c| c.contains_key("RigidBody")) {
                        let mut cur = e;
                        for _ in 0..64 {
                            let Some(&p) = s.parent.get(&cur) else { break };
                            if let Some(b) = bodies.get(&p) {
                                why = Some(b.wake);
                                break;
                            }
                            cur = p;
                        }
                    }
                }
                return match why {
                    Some(w) => Ok(Value::String(lua.create_string(w)?)),
                    None => Ok(Value::Nil),
                };
            }
            // Degrees a second about Z, anticlockwise positive: how fast a
            // turning body spins.
            "spin" => {
                return Ok(match bodies.borrow().get(&e) {
                    Some(b) => Value::Number(b.spin as f64),
                    None => Value::Nil,
                });
            }
            "height" => {
                return Ok(match bodies.borrow().get(&e) {
                    Some(b) => Value::Number(b.height as f64),
                    None => Value::Nil,
                });
            }
            _ => {}
        }
        // Otherwise a method (children / getChild / getscript / find …) or nil.
        let methods: Table = lua.named_registry_value("floptle_node_methods")?;
        let hit = methods.get::<Value>(key.as_str())?;
        if hit != Value::Nil {
            return Ok(hit);
        }
        // A casing slip on a real method would die at the call with "attempt
        // to call method 'getChild' (a nil value)", which names the symptom
        // and nothing to do about it. Answer it here instead, the way the
        // animator metatable does. Only a case-insensitive exact match
        // raises: anything genuinely unknown still indexes to nil, so
        // feature probes (`if node.someday then`) keep working.
        for pair in methods.pairs::<String, Value>() {
            let (known, _) = pair?;
            if known.eq_ignore_ascii_case(&key) {
                return Err(mlua::Error::runtime(format!(
                    "a node has no `{key}` — did you mean `{known}`?"
                )));
            }
        }
        Ok(Value::Nil)
    })?;
    node_mt.set("__index", idx)?;
}
{
    let scene = shared.scene.clone();
    let bodies = shared.bodies.clone();
    let body_changes = shared.body_changes.clone();
    let body_height = shared.body_height_changes.clone();
    let body_sleep = shared.body_sleep_changes.clone();
    let body_drop = shared.body_drop_changes.clone();
    let body_snap_skip = shared.body_snap_skips.clone();
    let body_spin = shared.body_spin_changes.clone();
    let body_pos = shared.body_pos_changes.clone();
    let model_changes = shared.model_changes.clone();
    let material_changes = shared.material_changes.clone();
    let visible_changes = shared.visible_changes.clone();
    let cast_shadow_changes = shared.cast_shadow_changes.clone();
    let enabled_changes = shared.enabled_changes.clone();
    let children_changes = shared.children_changes.clone();
    let persistent_changes = shared.persistent_changes.clone();
    let layer_changes = shared.layer_changes.clone();
    let tag_changes = shared.tag_changes.clone();
    let name_changes = shared.name_changes.clone();
    let layer_table = shared.layer_table.clone();
    let ui_text_changes = shared.ui_text_changes.clone();
    let ui_style_changes = shared.ui_style_changes.clone();
    let node_strs = shared.component_strs.clone();
    let logs = shared.logs.clone();
    let warned = shared.miss_warned.clone();
    let newidx = lua.create_function(move |_, (this, key, val): (Table, String, Value)| {
        let e: u32 = this.raw_get("__id")?;
        // `node.pos = vec3(...)` (or any {x=,y=,z=} / node) — the own-node
        // table writes its live raw fields (the normal read-back path);
        // cross-node handles write the mirror.
        if key == "pos" {
            let Some(v) = crate::math_api::vec3_of(&val) else {
                return Err(mlua::Error::RuntimeError(
                    "node.pos takes a vec3 (or anything with x/y/z)".into(),
                ));
            };
            let own = this.raw_get::<f64>("x").is_ok();
            if own {
                this.raw_set("x", v.x)?;
                this.raw_set("y", v.y)?;
                this.raw_set("z", v.z)?;
            } else {
                let mut s = scene.borrow_mut();
                if let Some(tr) = s.transforms.get_mut(&e) {
                    tr.translation = v;
                    s.dirty.insert(e);
                    // A body node: the physics writeback would stomp this —
                    // queue a real teleport for the driver.
                    if bodies.borrow().contains_key(&e) {
                        let w = body_world_of(&s, e, v);
                        crate::env::queue_body_pos(&body_pos, &bodies, e, w);
                    }
                }
            }
            return Ok(());
        }
        // `node.tickPos = vec3(...)` / `node.tickX = n` — move the body in
        // the tick channel, without touching the render transform. The
        // transform would be overwritten by the interpolated writeback
        // anyway, which is what makes `node.x = node.x + d` inside
        // fixedUpdate teleport a fighter back onto its visual position:
        // the classic "the visuals take the knockback, the hitbox stays
        // put" bug (`docs/multiplayer.md` §3).
        if matches!(key.as_str(), "tickPos" | "tickX" | "tickY" | "tickZ") {
            let own = this.raw_get::<f64>("tickX").is_ok();
            let mut p = match (
                this.raw_get::<f64>("tickX"),
                this.raw_get::<f64>("tickY"),
                this.raw_get::<f64>("tickZ"),
            ) {
                (Ok(x), Ok(y), Ok(z)) => [x, y, z],
                _ => match bodies.borrow().get(&e) {
                    Some(b) => b.pos,
                    // No body means no tick channel; a silent no-op here
                    // would look exactly like a working teleport.
                    None => {
                        return Err(mlua::Error::RuntimeError(
                            "node.tickPos is the physics body's tick pose — this node has \
                             no RigidBody. Use node.pos for a plain transform move."
                                .into(),
                        ))
                    }
                },
            };
            match key.as_str() {
                "tickX" => p[0] = as_num(&val).unwrap_or(p[0]),
                "tickY" => p[1] = as_num(&val).unwrap_or(p[1]),
                "tickZ" => p[2] = as_num(&val).unwrap_or(p[2]),
                _ => {
                    let Some(v) = crate::math_api::vec3_of(&val) else {
                        return Err(mlua::Error::RuntimeError(
                            "node.tickPos takes a vec3 (or anything with x/y/z)".into(),
                        ));
                    };
                    p = [v.x, v.y, v.z];
                }
            }
            if own {
                // The own-node read-back picks these up after the hook,
                // alongside every other body write.
                this.raw_set("tickX", p[0])?;
                this.raw_set("tickY", p[1])?;
                this.raw_set("tickZ", p[2])?;
                // …but another node may read this body before that, and a
                // write made from a method call is not read back until the
                // body's own next hook. The bridge answers those reads, so it
                // says where the body was sent from now on.
                if let Some(b) = bodies.borrow_mut().get_mut(&e) {
                    b.pos = p;
                }
            } else {
                crate::env::queue_body_pos(&body_pos, &bodies, e, p);
            }
            return Ok(());
        }
        // Transform writes.
        {
            let mut s = scene.borrow_mut();
            if let Some(tr) = s.transforms.get_mut(&e) {
                let mut handled = true;
                match key.as_str() {
                    "x" => {
                        if let Some(n) = as_num(&val) {
                            tr.translation.x = n;
                        }
                    }
                    "y" => {
                        if let Some(n) = as_num(&val) {
                            tr.translation.y = n;
                        }
                    }
                    "z" => {
                        if let Some(n) = as_num(&val) {
                            tr.translation.z = n;
                        }
                    }
                    // A number splats (the classic form); a vec3 sets each
                    // axis, so `node.scale = vec3(2, 1, 1)` is one statement.
                    // `node.size` is the same setter.
                    "scale" | "size" => {
                        if let Some(n) = as_num(&val) {
                            tr.scale = Vec3::splat(n as f32);
                        } else if let Some(v) = crate::math_api::vec3_of(&val) {
                            tr.scale = Vec3::new(v.x as f32, v.y as f32, v.z as f32);
                        }
                    }
                    "scale_x" | "scaleX" => {
                        if let Some(n) = as_num(&val) {
                            tr.scale.x = n as f32;
                        }
                    }
                    "scale_y" | "scaleY" => {
                        if let Some(n) = as_num(&val) {
                            tr.scale.y = n as f32;
                        }
                    }
                    "scale_z" | "scaleZ" => {
                        if let Some(n) = as_num(&val) {
                            tr.scale.z = n as f32;
                        }
                    }
                    "yaw" | "pitch" | "roll" => {
                        if let Some(n) = as_num(&val) {
                            let (mut y, mut p, mut r) = tr.rotation.to_euler(EulerRot::YXZ);
                            let changed = match key.as_str() {
                                "yaw" => n != y as f64,
                                "pitch" => n != p as f64,
                                _ => n != r as f64,
                            };
                            if changed {
                                match key.as_str() {
                                    "yaw" => y = n as f32,
                                    "pitch" => p = n as f32,
                                    _ => r = n as f32,
                                }
                                tr.rotation = Quat::from_euler(EulerRot::YXZ, y, p, r);
                            }
                        }
                    }
                    _ => handled = false,
                }
                if handled {
                    // Position writes on a body node also teleport the body
                    // (the writeback would revert the transform otherwise).
                    if matches!(key.as_str(), "x" | "y" | "z")
                        && bodies.borrow().contains_key(&e)
                    {
                        let t = tr.translation;
                        let w = body_world_of(&s, e, t);
                        crate::env::queue_body_pos(&body_pos, &bodies, e, w);
                    }
                    s.dirty.insert(e);
                    return Ok(());
                }
            }
        }
        // Physics body writes.
        match key.as_str() {
            "vx" | "vy" | "vz" => {
                if let Some(n) = as_num(&val) {
                    let mut bc = body_changes.borrow_mut();
                    let mut v = bc
                        .get(&e)
                        .copied()
                        .or_else(|| bodies.borrow().get(&e).map(|b| b.vel))
                        .unwrap_or([0.0; 3]);
                    match key.as_str() {
                        "vx" => v[0] = n as f32,
                        "vy" => v[1] = n as f32,
                        _ => v[2] = n as f32,
                    }
                    bc.insert(e, v);
                }
                return Ok(());
            }
            // `node.vel = vec3(...)` — the whole velocity in one write (or
            // anything with x/y/z, so `node.vel = other.vel` works).
            "vel" => {
                let Some(v) = crate::math_api::vec3_of(&val) else {
                    return Err(mlua::Error::RuntimeError(
                        "node.vel takes a vec3 (or anything with x/y/z)".into(),
                    ));
                };
                body_changes.borrow_mut().insert(e, [v.x as f32, v.y as f32, v.z as f32]);
                return Ok(());
            }
            "height" => {
                if let Some(n) = as_num(&val) {
                    body_height.borrow_mut().insert(e, n as f32);
                }
                return Ok(());
            }
            // `node.asleep = true` — the solver stops simulating this body
            // until something wakes it (a velocity write, a moving platform,
            // its ground going away). Read back at once, so a script that
            // slept it sees it asleep the same frame.
            "asleep" => {
                let Value::Boolean(on) = val else {
                    return Err(mlua::Error::RuntimeError("node.asleep takes true or false".into()));
                };
                body_sleep.borrow_mut().insert(e, on);
                if let Some(b) = bodies.borrow_mut().get_mut(&e) {
                    b.asleep = on;
                }
                return Ok(());
            }
            // `node.skipGroundSnap = true` — the feet do not pull the body
            // down onto the ground for its next tick: a controller lifting it
            // off a step, or easing a descent of its own, for that one tick.
            "skipGroundSnap" => {
                match val {
                    Value::Boolean(true) => {
                        body_snap_skip.borrow_mut().insert(e);
                    }
                    Value::Boolean(false) | Value::Nil => {
                        body_snap_skip.borrow_mut().remove(&e);
                    }
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "node.skipGroundSnap takes true (skip the next tick's snap) or false".into(),
                        ))
                    }
                }
                return Ok(());
            }
            // `node.dropThrough = 0.25` — one-way platforms let the body fall
            // through them for that many seconds; `true` is a quarter second.
            "dropThrough" => {
                let secs = match val {
                    Value::Boolean(true) => 0.25,
                    Value::Boolean(false) => 0.0,
                    ref v => match as_num(v) {
                        Some(n) => n as f32,
                        None => {
                            return Err(mlua::Error::RuntimeError(
                                "node.dropThrough takes seconds or true".into(),
                            ))
                        }
                    },
                };
                body_drop.borrow_mut().insert(e, secs);
                return Ok(());
            }
            // `node.spin = 360` — a turning body spins at that many degrees a
            // second about Z. Read back at once.
            "spin" => {
                let Some(n) = as_num(&val) else {
                    return Err(mlua::Error::RuntimeError("node.spin takes degrees a second".into()));
                };
                body_spin.borrow_mut().insert(e, n as f32);
                if let Some(b) = bodies.borrow_mut().get_mut(&e) {
                    b.spin = n as f32;
                }
                return Ok(());
            }
            _ => {}
        }
        // Component swaps (applied to the ECS at the end of `run`): the mesh model path
        // and a material (preset name or `assets.getFile("materials/X.ron")`).
        match key.as_str() {
            "model" => {
                if let Value::String(s) = &val {
                    model_changes.borrow_mut().insert(e, s.to_string_lossy().to_string());
                }
                return Ok(());
            }
            "material" => {
                if let Value::String(s) = &val {
                    material_changes.borrow_mut().insert(e, s.to_string_lossy().to_string());
                }
                return Ok(());
            }
            "visible" => {
                if let Value::Boolean(b) = val {
                    visible_changes.borrow_mut().insert(e, b);
                }
                return Ok(());
            }
            // Whether the node casts sun shadows: its body or collider in the
            // shadow march, or a mesh's own shadow volume.
            "castShadow" => {
                let Value::Boolean(b) = val else {
                    return Err(mlua::Error::runtime("node.castShadow takes true or false"));
                };
                cast_shadow_changes.borrow_mut().insert(e, b);
                return Ok(());
            }
            // Switch the node — and everything under it — off or on. Stronger than
            // `visible`, which only stops the draw: this also takes the node out of
            // physics and stops its scripts. A node cannot re-enable itself (its
            // scripts aren't running); something else has to.
            "enabled" => {
                if let Value::Boolean(b) = val {
                    enabled_changes.borrow_mut().insert(e, b);
                }
                return Ok(());
            }
            // Switch everything under the node off or on, the node itself
            // staying on: one write for a whole room (`floptle_core::ChildrenOff`).
            // The children's own `enabled` is untouched, so a child switched off
            // stays off when its parent's children come back.
            "childrenEnabled" => {
                let Value::Boolean(b) = val else {
                    return Err(mlua::Error::runtime("node.childrenEnabled takes true or false"));
                };
                children_changes.borrow_mut().insert(e, b);
                return Ok(());
            }
            // Carry the node — and everything under it — across a scene
            // swap: the DontDestroyOnLoad equivalent. Its scripts keep
            // running rather than re-`start`ing, because the node never
            // stopped existing.
            "persistent" => {
                let Value::Boolean(b) = val else {
                    return Err(mlua::Error::RuntimeError(
                        "node.persistent takes a boolean".into(),
                    ));
                };
                persistent_changes.borrow_mut().insert(e, b);
                return Ok(());
            }
            // `node.layer = "Enemies"` — validated against the project's
            // layer table NOW, so a typo errors at the assignment (never a
            // silently-Default node). Applied to the ECS after the pass;
            // a dynamic body re-resolves its bit next frame (live).
            "layer" => {
                let Value::String(s) = &val else {
                    return Err(mlua::Error::RuntimeError(
                        "node.layer takes a layer name (a string)".into(),
                    ));
                };
                let name = s.to_string_lossy().to_string();
                let lt = layer_table.borrow();
                if lt.index_of(&name).is_none() {
                    return Err(mlua::Error::RuntimeError(format!(
                        "no layer named '{name}' (project layers: {})",
                        lt.names.join(", ")
                    )));
                }
                drop(lt);
                layer_changes.borrow_mut().insert(e, name);
                return Ok(());
            }
            // `node.name = "Vessel 2"` — rename. Raises on a non-string: this
            // assignment used to be dropped without a word, and a fleet restore
            // set names for months that never landed.
            "name" => {
                let Value::String(s) = &val else {
                    return Err(mlua::Error::RuntimeError("node.name takes a string".into()));
                };
                name_changes.borrow_mut().insert(e, s.to_string_lossy().to_string());
                return Ok(());
            }
            // `node.tags = {"enemy", "boss"}` — replace the whole list
            // (use node:addTag / node:removeTag for single edits).
            "tags" => {
                let Value::Table(t) = &val else {
                    return Err(mlua::Error::RuntimeError(
                        "node.tags takes an array of strings".into(),
                    ));
                };
                let mut tags: Vec<String> = Vec::new();
                for v in t.sequence_values::<String>() {
                    let v = v?;
                    if !tags.contains(&v) {
                        tags.push(v);
                    }
                }
                tag_changes.borrow_mut().insert(e, tags);
                return Ok(());
            }
            // Which named style paints this element ("" = none).
            "style" => {
                if let Value::String(s) = &val {
                    ui_style_changes.borrow_mut().insert(e, s.to_string_lossy().to_string());
                }
                return Ok(());
            }
            // `node.texture = "textures/ui/portrait.png"` — the UI image's
            // texture, creating the image slot if the element has none, so
            // a bare element can become a sprite. Raises on a non-string
            // rather than dropping it: this write did nothing for months and
            // nobody could tell, which is the whole of.
            "texture" => {
                let Value::String(s) = &val else {
                    return Err(mlua::Error::RuntimeError(
                        "node.texture takes an asset path (a string)".into(),
                    ));
                };
                node_strs.borrow_mut().insert(
                    (e, "UiElement".to_string(), "texture".to_string()),
                    s.to_string_lossy().to_string(),
                );
                return Ok(());
            }
            // UI element text: numbers coerce (hp counters write numbers directly).
            "text" => {
                match &val {
                    Value::String(s) => {
                        ui_text_changes.borrow_mut().insert(e, s.to_string_lossy().to_string());
                    }
                    Value::Number(n) => {
                        ui_text_changes.borrow_mut().insert(e, format_lua_number(*n));
                    }
                    Value::Integer(n) => {
                        ui_text_changes.borrow_mut().insert(e, n.to_string());
                    }
                    _ => {}
                }
                return Ok(());
            }
            _ => {}
        }
        // Unknown key: stash it on the handle table. That is a real
        // affordance on the script's OWN `node` — there is one table per
        // instance, re-stamped each hook rather than rebuilt (see
        // `env::node_table`), so `node.myFlag = true` in `start` is still
        // there in `update`.
        //
        // On a handle from `find(...)` / `:getchild(...)` it is not. Those
        // are built fresh per call, so the write lands on a table nobody
        // will hold again and reads back nil from the very next lookup —
        // and the same is true of a casing slip on a field that does exist
        // (`node.Yaw = 3`). Say it once.
        let own = this.raw_get::<f64>("x").is_ok();
        if !own {
            warn_once(&logs, &warned, format!("nodestash:{e}:{key}"), || {
                format!(
                    "a node has no `{key}` to write, so `.{key} = ...` on a handle from \
                     find/getChild/findTagged goes nowhere — that handle is built fresh \
                     each time you ask for it. Check the spelling, or keep the value in \
                     your own script (or on your own `node`, which does persist)."
                )
            });
        }
        this.raw_set(key, val)?;
        Ok(())
    })?;
    node_mt.set("__newindex", newidx)?;
    // Two handles to one node are equal. Handles are built fresh per lookup,
    // so without this `find("Door") == find("Door")` was false, and a script
    // keeping a handle to compare against later saw every node as new.
    node_mt.set(
        "__eq",
        lua.create_function(|_, (a, b): (Table, Table)| {
            // Two handles of the same node, live or retired: a retired handle
            // is still the node it was, and never the node that took its slot.
            let id = |t: &Table| -> mlua::Result<Option<(u32, Option<u32>)>> {
                Ok(t.raw_get::<Option<u32>>("__id")?.map(|id| (id, t.raw_get::<Option<u32>>("__was").ok().flatten())))
            };
            Ok(match (id(&a)?, id(&b)?) {
                (Some(x), Some(y)) => x == y,
                _ => false,
            })
        })?,
    )?;
}
lua.set_app_data(crate::env::NodeMeta(node_mt.clone()));
    let weak_keys = lua.create_table()?;
    weak_keys.raw_set("__mode", "k")?;
    lua.set_app_data(crate::env::NodeBook { by_id: lua.create_table()?, weak_keys });
lua.set_named_registry_value("floptle_node_mt", node_mt)?;
    Ok(())
}

/// The component handle's metatable (`node:getcomponent`).
fn install_component_metatable(lua: &Lua, shared: &Shared) -> mlua::Result<()> {
// ---- component handle metatable (node:getcomponent) -----------------------------
// A component handle reads its numeric fields from the mirror (or this frame's pending
// writes) and records assignments; the writes are flushed to the ECS after `run`.
{
    let comp_mt = lua.create_table()?;
    // **A material handle's shader knobs**: the four
    // methods below mirror `node:setShaderParam` / `setShaderTexture`, but
    // address the material the handle names — the node's own for
    // `node:material()`, one part's override for `node:material("Head#2")`.
    // The node-level call folds into the node's own Material and could
    // never reach a part, so a character whose parts wear `.flsl` shaders
    // had every uniform authored in the scene and not one of them changeable
    // at runtime. Built once and handed out by `__index`, not created per
    // lookup: a script calls these every tick.
    let which_material = |comp: &str| -> Option<Option<String>> {
        if comp == "Material" {
            Some(None)
        } else {
            comp.strip_prefix(OBJECT_MATERIAL_PREFIX).map(|k| Some(k.to_string()))
        }
    };
    let set_shader_param = {
        let sets = shared.shader_param_sets.clone();
        let arrays = shared.shader_array_sets.clone();
        lua.create_function(
            move |_,
                  (this, name, x, y, z, w): (
                Table,
                String,
                Value,
                Option<f32>,
                Option<f32>,
                Option<f32>,
            )| {
                let e: u32 = this.raw_get("__id")?;
                let comp: String = this.raw_get("__comp")?;
                let part = which_material(&comp).expect("only handed to a material handle");
                // A list fills a uniform array, as on the node.
                let x = match x {
                    Value::Number(n) => n as f32,
                    Value::Integer(n) => n as f32,
                    Value::Table(list) => {
                        arrays.borrow_mut().push((e, part, name, shader_array_values(&list)?));
                        return Ok(());
                    }
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "material:setShaderParam(name, x, y?, z?, w?): x is a number, or a list to fill \
                             a uniform array (got {})",
                            other.type_name()
                        )));
                    }
                };
                sets.borrow_mut().push((
                    e,
                    part,
                    name,
                    [x, y.unwrap_or(0.0), z.unwrap_or(0.0), w.unwrap_or(0.0)],
                ));
                Ok(())
            },
        )?
    };
    let set_shader_texture = {
        let sets = shared.shader_texture_sets.clone();
        lua.create_function(move |_, (this, slot, path): (Table, String, String)| {
            let e: u32 = this.raw_get("__id")?;
            let comp: String = this.raw_get("__comp")?;
            if slot.trim().is_empty() {
                return Err(mlua::Error::RuntimeError(
                    "material:setShaderTexture(slot, ref) — slot is the name the shader \
                     declares, e.g. \"ramp\" for `texture ramp`"
                        .into(),
                ));
            }
            let part = which_material(&comp).expect("only handed to a material handle");
            sets.borrow_mut().push((e, part, slot, path));
            Ok(())
        })?
    };
    // Read-back: this frame's pending write first, then the mirror — the
    // same order the numeric fields answer in, so `m:shaderParam("glow")`
    // is true in the line after `m:setShaderParam("glow", 2)`.
    let shader_param = {
        let sets = shared.shader_param_sets.clone();
        let scene = shared.scene.clone();
        lua.create_function(move |lua, (this, name): (Table, String)| {
            let e: u32 = this.raw_get("__id")?;
            let comp: String = this.raw_get("__comp")?;
            let part = which_material(&comp).expect("only handed to a material handle");
            let pending = sets
                .borrow()
                .iter()
                .rev()
                .find(|(qe, qp, qn, _)| *qe == e && *qp == part && *qn == name)
                .map(|(_, _, _, v)| *v);
            let v = pending.or_else(|| {
                scene.borrow().shader_state.get(&e)?.get(&comp)?.0.get(&name).copied()
            });
            match v {
                Some(v) => (v[0], v[1], v[2], v[3]).into_lua_multi(lua),
                None => Ok(MultiValue::new()),
            }
        })?
    };
    let shader_texture = {
        let sets = shared.shader_texture_sets.clone();
        let scene = shared.scene.clone();
        lua.create_function(move |lua, (this, slot): (Table, String)| {
            let e: u32 = this.raw_get("__id")?;
            let comp: String = this.raw_get("__comp")?;
            let part = which_material(&comp).expect("only handed to a material handle");
            let pending = sets
                .borrow()
                .iter()
                .rev()
                .find(|(qe, qp, qs, _)| *qe == e && *qp == part && *qs == slot)
                .map(|(_, _, _, p)| p.clone());
            let p = pending.or_else(|| {
                scene.borrow().shader_state.get(&e)?.get(&comp)?.1.get(&slot).cloned()
            });
            match p {
                // A cleared slot reads as `""`, the spelling that clears one.
                Some(p) => Ok(Value::String(lua.create_string(&p)?)),
                None => Ok(Value::Nil),
            }
        })?
    };
    {
        let scene = shared.scene.clone();
        let changes = shared.component_changes.clone();
        let colors = shared.component_colors.clone();
        let strs_r = shared.component_strs.clone();
        let idx = lua.create_function(move |lua, (this, key): (Table, String)| {
            let e: u32 = this.raw_get("__id")?;
            let comp: String = this.raw_get("__comp")?;
            if which_material(&comp).is_some() {
                let method = match key.as_str() {
                    "setShaderParam" => Some(&set_shader_param),
                    "setShaderTexture" => Some(&set_shader_texture),
                    "shaderParam" => Some(&shader_param),
                    "shaderTexture" => Some(&shader_texture),
                    _ => None,
                };
                if let Some(f) = method {
                    return Ok(Value::Function(f.clone()));
                }
                // The project material file this one follows, or nil for a
                // material of its own. What a gameplay rule keys on: it
                // survives the file being re-textured, which the texture
                // path does not.
                if key == "source" {
                    let s = scene.borrow();
                    return Ok(
                        match s.material_sources.get(&e).and_then(|m| m.get(&comp)) {
                            Some(p) => Value::String(lua.create_string(p)?),
                            None => Value::Nil,
                        },
                    );
                }
            }
            // Colours first: a colour field never has a numeric twin.
            if let Some(c) = colors.borrow().get(&(e, comp.clone(), key.clone())) {
                return Ok(Value::Table(new_color(lua, *c)?));
            }
            let s = scene.borrow();
            if let Some(c) =
                s.component_colors.get(&e).and_then(|m| m.get(&comp)).and_then(|m| m.get(&key))
            {
                return Ok(Value::Table(new_color(lua, *c)?));
            }
            // Booleans read back as booleans, because 0 is truthy in Lua
            // and `if el.visible then` was always taken.
            let wrap = |v: f64| {
                if is_bool_field(&comp, &key) {
                    Value::Boolean(v != 0.0)
                } else {
                    Value::Number(v)
                }
            };
            if let Some(v) = changes.borrow().get(&(e, comp.clone(), key.clone())) {
                return Ok(wrap(*v));
            }
            if let Some(v) =
                s.components.get(&e).and_then(|c| c.get(&comp)).and_then(|m| m.get(&key))
            {
                return Ok(wrap(*v));
            }
            // Strings read back too: `mat.texture = p` then `mat.texture`
            // answers `p`, so a script can ask a material what it wears. This
            // frame's pending write first, then the
            // mirror, exactly as the numbers above do it.
            if let Some(v) = strs_r.borrow().get(&(e, comp.clone(), key.clone())) {
                return Ok(Value::String(lua.create_string(v)?));
            }
            if let Some(v) =
                s.component_strings.get(&e).and_then(|c| c.get(&comp)).and_then(|m| m.get(&key))
            {
                return Ok(Value::String(lua.create_string(v)?));
            }
            // `rb.lockRotX` → the mirror's `lock_rot_x`: the camelCase
            // spelling the docs teach, over the snake_case names a few
            // components still store.
            if let Some(alt) = snake_of(&key) {
                if let Some(v) = changes.borrow().get(&(e, comp.clone(), alt.clone())) {
                    return Ok(wrap(*v));
                }
                if let Some(v) =
                    s.components.get(&e).and_then(|c| c.get(&comp)).and_then(|m| m.get(&alt))
                {
                    return Ok(wrap(*v));
                }
            }
            // **A per-object material answers before it exists.**
            //
            // `node:material("Clothing")` hands back a handle whether or not
            // that part has an override yet — writing one is how it comes to
            // exist. But nothing is mirrored until it does, so every field
            // read back nil and the ordinary first line anybody writes,
            // `m.alpha = m.alpha * 0.5`, raised on arithmetic against nil.
            //
            // A fresh override IS the engine's default material, so that is
            // what it reads as. The value is true before the write and after
            // it, which is the only thing a reader can rely on.
            if comp.starts_with(OBJECT_MATERIAL_PREFIX) {
                let d = floptle_core::Material::default();
                if let Some(v) = material_fields(&d, d.cell).get(&key) {
                    return Ok(wrap(*v));
                }
                if MATERIAL_STR_FIELDS.contains(&key.as_str()) {
                    let s = match key.as_str() {
                        "shading" => d.shading.as_str(),
                        "refraction" => d.refraction.as_str(),
                        _ => "",
                    };
                    return Ok(Value::String(lua.create_string(s)?));
                }
                if matches!(key.as_str(), "color" | "emissive" | "specular" | "rim") {
                    let c = match key.as_str() {
                        "color" => [d.color[0], d.color[1], d.color[2], d.alpha],
                        "emissive" => [d.emissive[0], d.emissive[1], d.emissive[2], 1.0],
                        "specular" => [d.specular[0], d.specular[1], d.specular[2], 1.0],
                        _ => [d.rim[0], d.rim[1], d.rim[2], 1.0],
                    };
                    return Ok(Value::Table(new_color(lua, c)?));
                }
            }
            Ok(Value::Nil)
        })?;
        comp_mt.set("__index", idx)?;
    }
    {
        let changes = shared.component_changes.clone();
        let colors = shared.component_colors.clone();
        let strs = shared.component_strs.clone();
        let scene = shared.scene.clone();
        let newidx = lua.create_function(move |_, (this, key, val): (Table, String, Value)| {
            let e: u32 = this.raw_get("__id")?;
            let comp: String = this.raw_get("__comp")?;
            // A table is a colour: `e.fill = color(1, 0.85, 0.35)`, or any
            // `{r,g,b,a}` / `{1,0,0}` table, so a palette read out of a
            // save file works without a conversion step.
            // A camelCase spelling of a legacy snake_case field writes the
            // field it names (see `snake_of`), so the mirror keeps ONE key
            // per field. An unknown camelCase name is left alone — its
            // "unknown field" behaviour is unchanged.
            let key = snake_of(&key)
                .filter(|alt| LEGACY_SNAKE_FIELDS.contains(&alt.as_str()))
                .unwrap_or(key);
            if key == "source" && (comp == "Material" || comp.starts_with(OBJECT_MATERIAL_PREFIX)) {
                return Err(mlua::Error::RuntimeError(
                    "a material's `source` is read-only: it names the project material file this \
                     one follows, which is set in the editor. Change the look through the \
                     material's own fields, or give the node a different material."
                        .into(),
                ));
            }
            if let Value::Table(t) = &val {
                let c = read_color(t)?;
                colors.borrow_mut().insert((e, comp, key), c);
                return Ok(());
            }
            // A string is a path or a label: a UI image's texture, a
            // Material's texture, a text element's string. This used to
            // raise "must be a number, a boolean or a color", which was the
            // one path that failed loudly and it pointed nowhere useful.
            if let Value::String(s) = &val {
                let mut s = s.to_string_lossy().to_string();
                // A projection is checked here, at the write, and stored by
                // its full name so it reads back the way the mirror spells it.
                if comp == "Camera" && key == "projection" {
                    s = match Matter::parse_projection(&s) {
                        Some(true) => "orthographic".into(),
                        Some(false) => "perspective".into(),
                        None => {
                            return Err(mlua::Error::RuntimeError(format!(
                                "Camera.projection = \"{s}\": expected one of {}",
                                Matter::PROJECTION_ACCEPTS.join(", ")
                            )));
                        }
                    };
                }
                strs.borrow_mut().insert((e, comp, key), s);
                return Ok(());
            }
            let n = match val {
                Value::Number(n) => n,
                Value::Integer(n) => n as f64,
                Value::Boolean(b) => f64::from(u8::from(b)),
                _ => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "component field '{key}' must be a number, a boolean, a string or a \
                         color"
                    )));
                }
            };
            // One active camera: turning this one on turns the others off,
            // and they read so straight away, not only from next frame.
            if comp == "Camera" && key == "active" && n != 0.0 {
                let mut ch = changes.borrow_mut();
                let on = |v: Option<&f64>| v.is_some_and(|v| *v != 0.0);
                let mut off: Vec<u32> = scene
                    .borrow()
                    .components
                    .iter()
                    .filter(|(id, c)| **id != e && on(c.get("Camera").and_then(|m| m.get("active"))))
                    .map(|(id, _)| *id)
                    .collect();
                off.extend(
                    ch.iter()
                        .filter(|((id, c, k), v)| *id != e && c == "Camera" && k == "active" && **v != 0.0)
                        .map(|((id, _, _), _)| *id),
                );
                for id in off {
                    ch.insert((id, "Camera".to_string(), "active".to_string()), 0.0);
                }
            }
            changes.borrow_mut().insert((e, comp, key), n);
            Ok(())
        })?;
        comp_mt.set("__newindex", newidx)?;
    }
    lua.set_named_registry_value("floptle_component_mt", comp_mt)?;
}
    Ok(())
}

/// The sprite handle's metatable (`node:sprite`).
fn install_sprite_metatable(lua: &Lua, shared: &Shared) -> mlua::Result<()> {
// ---- sprite handle metatable (node:sprite) -------------------------------------
// The Sprite component as something you hold: `local sp = node:sprite()`,
// then `sp.flipX = mx > 0`. `node:setSprite{...}` shipped as the only route,
// which makes the commonest 2D line in any game — face the way you are
// walking — a table literal rebuilt every frame, and gives no way at all to
// ASK which way the sprite is facing.
//
// Reads answer from the mirror and every write updates it as it queues, so a
// read straight after an assignment is the value just assigned rather than
// the one the frame started with. An unknown field raises on both sides: a
// handle is where somebody guesses a name, and `sp.flipx = true` doing
// nothing at all is the failure this whole feature exists to end.
{
    let sprite_mt = lua.create_table()?;
    {
        let scene = shared.scene.clone();
        let idx = lua.create_function(move |_, (this, key): (Table, String)| {
            let e: u32 = this.raw_get("__id")?;
            let Some(m) = scene.borrow().sprites.get(&e).copied() else {
                return Err(mlua::Error::runtime(
                    "node:sprite(): this node is not a sprite any more — something \
                     changed its Matter after the handle was taken.",
                ));
            };
            Ok(match key.as_str() {
                "ppu" => Value::Number(f64::from(m.ppu)),
                "size" => Value::Number(f64::from(m.size)),
                "cell" => Value::Integer(m.cell as mlua::Integer),
                // Booleans as booleans: 0 is truthy in Lua, so a number here
                // would make `if sp.flipX then` a branch that is always taken.
                "flipX" => Value::Boolean(m.flip_x),
                "flipY" => Value::Boolean(m.flip_y),
                "pivotX" => Value::Number(f64::from(m.pivot[0])),
                "pivotY" => Value::Number(f64::from(m.pivot[1])),
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "node:sprite() has no field `{other}`{}",
                        crate::opts::near_miss_hint(other, SPRITE_KEYS)
                    )));
                }
            })
        })?;
        sprite_mt.set("__index", idx)?;
    }
    {
        let scene = shared.scene.clone();
        let q = shared.rich_sets.clone();
        let newidx = lua.create_function(move |_, (this, key, val): (Table, String, Value)| {
            let e: u32 = this.raw_get("__id")?;
            // A number is a number; a flip is a boolean, but a number is
            // taken too (past the halfway point is flipped) because that is
            // what an animation lane writes and what a value restored from a
            // save file arrives as.
            let num = |field: &str| -> mlua::Result<f64> {
                match &val {
                    Value::Number(n) => Ok(*n),
                    Value::Integer(n) => Ok(*n as f64),
                    Value::Boolean(b) => Ok(f64::from(u8::from(*b))),
                    other => Err(mlua::Error::runtime(format!(
                        "sprite field `{field}` takes a number, got {}",
                        other.type_name()
                    ))),
                }
            };
            let flag = |field: &str| -> mlua::Result<bool> { Ok(num(field)? >= 0.5) };
            let mut set = crate::RichSet::MatterSprite {
                ppu: None,
                size: None,
                cell: None,
                flip_x: None,
                flip_y: None,
                pivot_x: None,
                pivot_y: None,
            };
            let crate::RichSet::MatterSprite {
                ppu,
                size,
                cell,
                flip_x,
                flip_y,
                pivot_x,
                pivot_y,
            } = &mut set
            else {
                unreachable!("built one line above")
            };
            match key.as_str() {
                "ppu" => *ppu = Some(num("ppu")? as f32),
                "size" => *size = Some(num("size")? as f32),
                "cell" => {
                    let n = num("cell")?;
                    // A cell is an index into the sheet. `as u32` on a
                    // negative would wrap to four billion and draw whatever
                    // that lands on, which is the kind of wrong that reads
                    // as a corrupt spritesheet.
                    if n < 0.0 || n.is_nan() {
                        return Err(mlua::Error::runtime(format!(
                            "sprite field `cell` is an index into the sheet, so it cannot \
                             be {n}"
                        )));
                    }
                    *cell = Some(n as u32);
                }
                "flipX" => *flip_x = Some(flag("flipX")?),
                "flipY" => *flip_y = Some(flag("flipY")?),
                "pivotX" => *pivot_x = Some(num("pivotX")? as f32),
                "pivotY" => *pivot_y = Some(num("pivotY")? as f32),
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "node:sprite() has no field `{other}`{}",
                        crate::opts::near_miss_hint(other, SPRITE_KEYS)
                    )));
                }
            }
            // The mirror first, so a read on the next line answers with what
            // was just written; the queue is what reaches the component
            // after the pass.
            scene.borrow_mut().sprites.entry(e).or_default().apply(&set);
            q.borrow_mut().push((e, set));
            Ok(())
        })?;
        sprite_mt.set("__newindex", newidx)?;
    }
    lua.set_named_registry_value("floptle_sprite_mt", sprite_mt)?;
}
    Ok(())
}

/// The script handle's metatable: another script's exported fields and functions.
fn install_script_metatable(lua: &Lua, shared: &Shared) -> mlua::Result<()> {
// ---- script metatable -----------------------------------------------------------
let script_mt = lua.create_table()?;
{
    let envs = shared.envs.clone();
    let broken = shared.broken.clone();
    let broken_read_warned = shared.broken_read_warned.clone();
    let logs = shared.logs.clone();
    let scene = shared.scene.clone();
    let idx = lua.create_function(move |lua, (this, key): (Table, String)| {
        let e: u32 = this.raw_get("__id")?;
        let name: String = this.raw_get("__script")?;
        // Resolved from the registry rather than held as a live table —
        // see `Shared::envs`.
        let env =
            envs.borrow().get(&(e, name.clone())).and_then(|k| lua.registry_value::<Table>(k).ok());
        match key.as_str() {
            "node" => return Ok(Value::Table(new_node_handle(lua, e)?)),
            "kind" => return Ok(Value::String(lua.create_string(&name)?)),
            // `name` asks the script first. The handle used
            // to answer it itself, so a script exporting `function name(id)`
            // — the obvious name for "turn an id into a display name" —
            // could call it from inside itself and from nowhere else: every
            // cross-script caller got the script's own kind back, as a
            // string, and died at the call site with `attempt to call field
            // 'name' (a string value)`. Nothing raised until something
            // called it, which for a display-name function is the first
            // moment there is anything to display.
            //
            // `kind` is the same string and is not shadowable, so nothing
            // loses the ability to ask which script a handle is.
            "name" => {
                if let Some(env) = &env
                    && let Ok(v) = env.get::<Value>("name")
                    && !matches!(v, Value::Nil)
                {
                    return Ok(v);
                }
                return Ok(Value::String(lua.create_string(&name)?));
            }
            "valid" => {
                return Ok(Value::Boolean(envs.borrow().contains_key(&(e, name.clone()))));
            }
            _ => {}
        }
        match env {
            Some(env) => env.get::<Value>(key),
            // No environment. Two very different things read `nil` here: a
            // script that has no such export, and a script that failed TO
            // Load and therefore has no exports at all. The second wants a
            // completely different fix and looks identical to the first at
            // every call site, so say
            // which it is — once per `(script, key)`, because a handle
            // polled in `update` would otherwise say it sixty times a
            // second.
            None => {
                if broken_read_warned.borrow_mut().insert((name.clone(), key.clone())) {
                    // Three things reach here and they want three different
                    // fixes. A script that failed TO load has no exports at
                    // all; one that is attached but switched OFF never got
                    // an environment built; and a live script simply has no
                    // export by that name — which is the only one of the
                    // three a bare `nil` describes.
                    let msg = if broken.borrow().contains(&name) {
                        Some(crate::load_error::unavailable(&name, &key))
                    } else if scene.borrow().kinds_on(e).iter().any(|k| k == &name) {
                        Some(format!(
                            "reading `.{key}` from the \"{name}\" script on node #{e}: that \
                             script is attached but not running — its tickbox is off in the \
                             Inspector, or the node itself is switched off — so it has no \
                             state to read and everything on this handle is nil."
                        ))
                    } else {
                        None
                    };
                    if let Some(msg) = msg {
                        logs.borrow_mut().push(crate::ScriptLog {
                            level: crate::LogLevel::Warn,
                            msg,
                            source: None,
                        });
                    }
                }
                Ok(Value::Nil)
            }
        }
    })?;
    script_mt.set("__index", idx)?;
}
{
    let envs = shared.envs.clone();
    let rebound = shared.rebound.clone();
    let newidx = lua.create_function(move |lua, (this, key, val): (Table, String, Value)| {
        let e: u32 = this.raw_get("__id")?;
        let name: String = this.raw_get("__script")?;
        // The two globals the seed puts back, which it now puts back only
        // for a script that might change them itself — see `Shared::rebound`.
        let rebinds = (key == "node" || key == "params").then(|| (e, name.clone()));
        let env = envs.borrow().get(&(e, name)).and_then(|k| lua.registry_value::<Table>(k).ok());
        if let Some(env) = env {
            if let Some(r) = rebinds {
                rebound.borrow_mut().push(r);
            }
            env.set(key, val)?;
        }
        Ok(())
    })?;
    script_mt.set("__newindex", newidx)?;
}
lua.set_named_registry_value("floptle_script_mt", script_mt)?;
    Ok(())
}

/// The globals: `find`, `findAll`, `findScript`, `findScripts`, `findTagged`, `noderef`, `scriptref`, `moveTowards`, `EMPTY_TILE`.
fn install_find_globals(lua: &Lua, shared: &Shared) -> mlua::Result<()> {
// ---- globals: find / findAll / findScript / noderef -----------------------------
{
    let scene = shared.scene.clone();
    let logs = shared.logs.clone();
    let warned = shared.find_scope_warned.clone();
    lua.globals().set(
        "find",
        lua.create_function(move |lua, (name, opts): (String, Option<Value>)| {
            let scope = find_scope(&opts)?;
            let s = scene.borrow();
            // O(1) against the name index when the default scope can take
            // its answer (first node in scene order wins, as always). A
            // narrowed scope has to walk, because the index holds the first
            // node of that name and it may be the one being filtered out —
            // returning nil while a perfectly good second one exists would
            // be worse than the bug this fixes.
            //
            // The index holds every node, switched off or not, so no entry
            // means no node of that name at all, and a miss is answered from
            // it too. Walking the scene for one cost a game that polls for an
            // optional node (a muzzle that exists only while the tool is out)
            // the whole scene every frame: 3 ms at 2,000 building pieces.
            let first = s.by_name.get(&name).copied();
            let found = match first {
                None => None,
                Some(e) if s.in_scope(e, scope) => Some(e),
                Some(_) => s
                    .order
                    .iter()
                    .copied()
                    .find(|e| s.names.get(e).is_some_and(|n| n == &name) && s.in_scope(*e, scope)),
            };
            // Came up empty, but a node of that name IS in the scene and is
            // simply switched off. Say so — once. Without this the only
            // symptom of the enabled-only default is a `nil` in somebody
            // else's code.
            if found.is_none()
                && first.is_some()
                && scope == crate::FindScope::Enabled
                && !find_quiet(&opts)
                && warned.borrow_mut().insert(name.clone())
            {
                logs.borrow_mut().push(crate::ScriptLog {
                    level: crate::LogLevel::Warn,
                    msg: format!(
                        "find(\"{name}\") found nothing — a node called \"{name}\" IS in this \
                         scene, but it is switched OFF, and find skips switched-off nodes now. \
                         Turn it on in the Hierarchy, or ask for it with \
                         find(\"{name}\", {{ scope = \"all\" }})."
                    ),
                    source: None,
                });
            }
            drop(s);
            Ok(match found {
                Some(e) => Value::Table(new_node_handle(lua, e)?),
                None => Value::Nil,
            })
        })?,
    )?;
}
// EMPTY_TILE: the cell value that leaves a square empty. The editor's own
// autocomplete has told people to pass this since tilemaps shipped, and for
// that whole time it was a Rust constant Lua could not name — so following
// the documentation produced `nil`. Negative cells mean the
// same thing now; this exists so the documented spelling resolves.
lua.globals().set("EMPTY_TILE", floptle_core::EMPTY_TILE)?;
// noderef(): mark a `defaults` entry as a node-reference param — the Inspector
// shows a node picker for it and the script receives a node handle (or nil).
lua.globals().set(
    "noderef",
    lua.create_function(|_, ()| Ok(crate::env::NODEREF_SENTINEL))?,
)?;
// scriptref("health"): the param binds to that script on the wired node — the
// Inspector only lists nodes carrying it, and the script gets a script handle
// directly (call its functions, read its state). componentref("RigidBody"):
// same idea for a component handle. Both read nil while unwired/invalid.
lua.globals().set(
    "scriptref",
    lua.create_function(|_, kind: String| {
        Ok(format!("{}{kind}", crate::env::SCRIPTREF_PREFIX))
    })?,
)?;
lua.globals().set(
    "componentref",
    lua.create_function(|_, name: String| {
        Ok(format!("{}{name}", crate::env::COMPREF_PREFIX))
    })?,
)?;
// moveTowards(node, target, maxDelta) — the free-function spelling of
// `node:moveTowards`, so it reads the same way as `dirTo` and `distance`
// beside it. One implementation; this is a forward.
lua.globals().set(
    "moveTowards",
    lua.create_function(|lua, (node, target, max): (Table, Value, f64)| {
        let methods: Table = lua.named_registry_value("floptle_node_methods")?;
        let f: mlua::Function = methods.get("moveTowards")?;
        f.call::<bool>((node, target, max))
    })?,
)?;
{
    let scene = shared.scene.clone();
    lua.globals().set(
        "findAll",
        lua.create_function(move |lua, (name, opts): (String, Option<Value>)| {
            let scope = find_scope(&opts)?;
            let ids: Vec<u32> = {
                let s = scene.borrow();
                s.order
                    .iter()
                    .copied()
                    .filter(|e| {
                        s.names.get(e).map(|n| n == &name).unwrap_or(false)
                            && s.in_scope(*e, scope)
                    })
                    .collect()
            };
            list_table(lua, &ids, new_node_handle)
        })?,
    )?;
}
{
    let scene = shared.scene.clone();
    let logs = shared.logs.clone();
    let warned = shared.miss_warned.clone();
    let f = lua.create_function(move |lua, (kind, opts): (String, Option<Value>)| {
        let scope = find_scope(&opts)?;
        // Resolve the name the caller typed to the kind the scene stores —
        // the bare file name reaches a script filed in a folder, same rule as
        // `node:getscript`. See [`crate::match_kind`].
        let resolved = {
            let s = scene.borrow();
            crate::match_kind(s.by_kind.keys().map(String::as_str), &kind)
        };
        let canonical = match resolved {
            crate::KindMatch::One(k) => k,
            crate::KindMatch::Ambiguous(hits) => {
                return Err(crate::ambiguous_kind_error("findScript", &kind, &hits));
            }
            // Nothing in the scene carries it. Worth saying out loud: the
            // alternative is a `nil` that surfaces as an unset value in a
            // different script several frames later.
            crate::KindMatch::None => {
                if !find_quiet(&opts) {
                    warn_once(&logs, &warned, format!("findScript:{kind}"), || {
                        no_such_kind_in_scene("findScript", &kind, &scene.borrow())
                    });
                }
                return Ok(Value::Nil);
            }
        };
        // O(1) against the kind index. Still the first in
        // scene order, because the index is built in scene order — call
        // sites depend on which one they get. The scope filter runs over the
        // index rather than replacing it, so the ordering guarantee holds.
        let found = {
            let s = scene.borrow();
            s.by_kind
                .get(&canonical)
                .and_then(|v| v.iter().copied().find(|e| s.in_scope(*e, scope)))
        };
        Ok(match found {
            Some(e) => Value::Table(new_script_handle(lua, e, &canonical)?),
            None => Value::Nil,
        })
    })?;
    lua.globals().set("findScript", f.clone())?;
    lua.globals().set("findScriptInScene", f)?;
}
// findScripts(kind): every node carrying that script, as script handles in
// scene order — for picking among several instances (e.g. a camera finding
// the one player controller that is net.isMine, out of many avatars).
{
    let scene = shared.scene.clone();
    let logs = shared.logs.clone();
    let warned = shared.miss_warned.clone();
    lua.globals().set(
        "findScripts",
        lua.create_function(move |lua, (kind, opts): (String, Option<Value>)| {
            let scope = find_scope(&opts)?;
            let resolved = {
                let s = scene.borrow();
                crate::match_kind(s.by_kind.keys().map(String::as_str), &kind)
            };
            let canonical = match resolved {
                crate::KindMatch::One(k) => k,
                crate::KindMatch::Ambiguous(hits) => {
                    return Err(crate::ambiguous_kind_error("findScripts", &kind, &hits));
                }
                crate::KindMatch::None => {
                    if !find_quiet(&opts) {
                        warn_once(&logs, &warned, format!("findScripts:{kind}"), || {
                            no_such_kind_in_scene("findScripts", &kind, &scene.borrow())
                        });
                    }
                    return list_table(lua, &[], |_, _| unreachable!("empty"));
                }
            };
            let ids: Vec<u32> = {
                let s = scene.borrow();
                s.by_kind
                    .get(&canonical)
                    .map(|v| v.iter().copied().filter(|e| s.in_scope(*e, scope)).collect())
                    .unwrap_or_default()
            };
            list_table(lua, &ids, |lua, e| new_script_handle(lua, e, &canonical))
        })?,
    )?;
}
// findTagged(tag): every node carrying that tag, as node handles in scene
// order (an empty table when none). `findTagged("enemy")[1]` for the first.
{
    let scene = shared.scene.clone();
    lua.globals().set(
        "findTagged",
        lua.create_function(move |lua, (tag, opts): (String, Option<Value>)| {
            let scope = find_scope(&opts)?;
            let ids: Vec<u32> = {
                let s = scene.borrow();
                s.by_tag
                    .get(&tag)
                    .map(|v| v.iter().copied().filter(|e| s.in_scope(*e, scope)).collect())
                    .unwrap_or_default()
            };
            list_table(lua, &ids, new_node_handle)
        })?,
    )?;
}
    Ok(())
}

/// `children`, `getChild`, `getParent`, `getscript`, `getcomponent`, `setTint`, `material`, `materials`, `uiRect`.
fn node_lookup_methods(lua: &Lua, shared: &Shared, methods: &Table) -> mlua::Result<()> {
{
    let scene = shared.scene.clone();
    methods.set(
        "children",
        lua.create_function(move |lua, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            let kids = scene.borrow().children.get(&e).cloned().unwrap_or_default();
            list_table(lua, &kids, new_node_handle)
        })?,
    )?;
}
// node:childrenGeneration() — a number that changes whenever this node's
// child list does (a child added, removed, reparented or reordered), and only
// then. A script that keeps the list `node:children()` built asks this
// instead of rebuilding it: the same number means the list is still right.
{
    let scene = shared.scene.clone();
    methods.set(
        "childrenGeneration",
        lua.create_function(move |_, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            Ok(scene.borrow().children_generation(e))
        })?,
    )?;
}
// node:child(name | id) — the direct child with that name (the first, in
// scene order), or the direct child with that node id; nil when there is
// none. By id it is one lookup however many children there are. A number that
// is no child's id is still tried as a name, which is what a number meant
// before ids were accepted.
{
    let scene = shared.scene.clone();
    let f = lua.create_function(move |lua, (this, key): (Table, Value)| {
        let e: u32 = this.raw_get("__id")?;
        let name = match key {
            Value::String(s) => s.to_str()?.to_owned(),
            Value::Integer(_) | Value::Number(_) => {
                let n = crate::env::as_num(&key).unwrap_or(f64::NAN);
                if n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&n) {
                    let id = n as u32;
                    if scene.borrow().parent.get(&id) == Some(&e) {
                        return Ok(Value::Table(new_node_handle(lua, id)?));
                    }
                    format!("{}", n as i64)
                } else {
                    format!("{n}")
                }
            }
            other => {
                return Err(mlua::Error::runtime(format!(
                    "node:child takes a child's name or its node id, got {}",
                    other.type_name()
                )));
            }
        };
        let found = {
            let s = scene.borrow();
            s.children
                .get(&e)
                .into_iter()
                .flatten()
                .copied()
                .find(|c| s.names.get(c).map(|n| n == &name).unwrap_or(false))
        };
        Ok(match found {
            Some(c) => Value::Table(new_node_handle(lua, c)?),
            None => Value::Nil,
        })
    })?;
    methods.set("child", f.clone())?;
    methods.set("getchild", f.clone())?;
    methods.set("getChild", f)?;
}
{
    let scene = shared.scene.clone();
    let f = lua.create_function(move |lua, this: Table| {
        let e: u32 = this.raw_get("__id")?;
        let p = scene.borrow().parent.get(&e).copied();
        Ok(match p {
            Some(p) => Value::Table(new_node_handle(lua, p)?),
            None => Value::Nil,
        })
    })?;
    methods.set("getparent", f.clone())?;
    methods.set("getParent", f)?;
}
// node:snap() — draw this node where it stands now, not blended in from the
// last tick's pose: a teleport made in fixedUpdate, a respawn, a cut.
{
    let snaps = shared.snap_requests.clone();
    let f = lua.create_function(move |_, this: Table| {
        let e: u32 = this.raw_get("__id")?;
        snaps.borrow_mut().insert(e);
        Ok(())
    })?;
    methods.set("snap", f)?;
}
// node:getscript("health") — a handle on that script, by the name the editor
// shows. The kind stored on the node is its path under `scripts/` without the
// extension, so a file in a folder is "forgery/playermovement" while every
// surface a person reads — the tab, the Inspector row, the Console prefix —
// says `playermovement`. Matching the stored kind exactly meant asking by the
// name on screen returned `nil` and said nothing; the lookup
// takes either spelling now, and a genuine miss names what the node does
// carry. See [`crate::match_kind`].
{
    let scene = shared.scene.clone();
    let logs = shared.logs.clone();
    let warned = shared.miss_warned.clone();
    let f = lua.create_function(move |lua, (this, name): (Table, String)| {
        let e: u32 = this.raw_get("__id")?;
        let matched = {
            let s = scene.borrow();
            crate::match_kind(s.kinds_on(e).iter().map(String::as_str), &name)
        };
        match matched {
            crate::KindMatch::One(kind) => Ok(Value::Table(new_script_handle(lua, e, &kind)?)),
            crate::KindMatch::Ambiguous(hits) => {
                Err(crate::ambiguous_kind_error("node:getscript", &name, &hits))
            }
            crate::KindMatch::None => {
                let (who, has) = {
                    let s = scene.borrow();
                    let who = s
                        .names
                        .get(&e)
                        .cloned()
                        .unwrap_or_else(|| format!("#{e}"));
                    (who, s.kinds_on(e).to_vec())
                };
                warn_once(&logs, &warned, format!("getscript:{e}:{name}"), || {
                    if has.is_empty() {
                        format!(
                            "{who}:getscript(\"{name}\") found nothing — that node has no \
                             scripts attached at all. Attach one in the Inspector, or check \
                             this is the node you meant."
                        )
                    } else {
                        format!(
                            "{who}:getscript(\"{name}\") found nothing — that node carries \
                             {}. A script is named by its file without the .lua, and the \
                             folder in front of it is optional.",
                            has.join(", ")
                        )
                    }
                });
                Ok(Value::Nil)
            }
        }
    })?;
    methods.set("script", f.clone())?;
    methods.set("getscript", f.clone())?;
    methods.set("getScript", f)?;
}
// node:getcomponent("PointLight" | "RigidBody") → a component handle whose numeric
// fields you can read + assign (writes flush to the ECS after the frame), or nil if the
// node has no such component.
{
    let scene = shared.scene.clone();
    let logs = shared.logs.clone();
    let warned = shared.miss_warned.clone();
    let f = lua.create_function(move |lua, (this, name): (Table, String)| {
        let e: u32 = this.raw_get("__id")?;
        let has =
            scene.borrow().components.get(&e).map(|c| c.contains_key(&name)).unwrap_or(false);
        if has {
            return Ok(Value::Table(new_component_handle(lua, e, &name)?));
        }
        // A miss here is nearly always a casing slip on a name the node does
        // carry ("rigidbody" for "RigidBody"), and the old answer to that was
        // a bare nil. Say which components are actually on the node — that
        // list is the did-you-mean, and it is short.
        let (who, mut have) = {
            let s = scene.borrow();
            let who = s.names.get(&e).cloned().unwrap_or_else(|| format!("#{e}"));
            let have: Vec<String> = s
                .components
                .get(&e)
                .map(|c| c.keys().cloned().collect())
                .unwrap_or_default();
            (who, have)
        };
        have.sort();
        warn_once(&logs, &warned, format!("getcomponent:{e}:{name}"), || {
            if have.is_empty() {
                format!(
                    "{who}:getcomponent(\"{name}\") found nothing — that node has no \
                     components with script-readable fields. Add one in the Inspector."
                )
            } else {
                let known: Vec<&str> = have.iter().map(String::as_str).collect();
                // `near_miss_hint` falls back to listing everything when
                // nothing is close, and the sentence already does that — so
                // only the pointed half of it is worth appending.
                let hint = crate::opts::near_miss_hint(&name, &known);
                let hint = if hint.starts_with(" (did you mean") { hint } else { String::new() };
                format!(
                    "{who}:getcomponent(\"{name}\") found nothing — that node carries {}.{hint}",
                    have.join(", ")
                )
            }
        });
        Ok(Value::Nil)
    })?;
    methods.set("component", f.clone())?;
    methods.set("getcomponent", f.clone())?;
    methods.set("getComponent", f)?;
}
// node:setTint(color [, alpha]) / node:setTint{ ... } / node:setTint() — the
// modifiers over everything this node draws, its own textures and its parts'
// own colours included. The easy "same model, but red" — and, in the table
// form, the additive rim and ambient lift that a multiply alone cannot do.
{
    let q = shared.rich_sets.clone();
    methods.set(
        "setTint",
        lua.create_function(move |_, (this, c, a): (Table, Value, Option<f32>)| {
            let e: u32 = this.raw_get("__id")?;
            let mut set = crate::RichSet::NodeTint {
                color: None,
                alpha: a,
                rim: None,
                rim_strength: None,
                ambient: None,
                emissive: None,
                emissive_strength: None,
                clear: false,
            };
            let crate::RichSet::NodeTint {
                color, alpha, rim, rim_strength, ambient, emissive, emissive_strength, clear,
            } = &mut set
            else {
                unreachable!()
            };
            match &c {
                // No argument clears it. `node:setTint()` reads as "no
                // tint", and a caller turning a highlight off should not
                // have to know that white is the identity.
                Value::Nil => *clear = true,
                Value::Table(t) => {
                    // **A colour or AN options table, decided by name.** A
                    // colour is `{1,0.5,0.2}` or `{r=,g=,b=}` and never
                    // carries any of these names, so their presence is the
                    // whole test — a positional list stays a colour and
                    // keeps working exactly as it did.
                    //
                    // **`alpha` has to be in this list**, and leaving it out
                    // was not a no-op: `read_color` defaults a missing r/g/b
                    // to zero, so `setTint{ alpha = 0.5 }` read as a colour
                    // is black at full opacity — the model goes dark, the
                    // fade never happens, and nothing is logged. It cannot
                    // collide with a colour, because a `color(...)` table
                    // carries `r/g/b/a` and `[1]..[4]` and never `alpha`.
                    let opts = ["color", "alpha", "rim", "rimStrength", "ambient", "emissive", "emissiveStrength"]
                        .iter()
                        .any(|k| t.contains_key(*k).unwrap_or(false));
                    if opts {
                        // Each field is read strictly: present and wrong is
                        // an error naming the field, never a silent skip.
                        // A field that quietly does nothing is the failure
                        // this whole API keeps being bitten by.
                        let colour_at = |key: &str| -> mlua::Result<Option<[f32; 3]>> {
                            match t.get::<Value>(key) {
                                Ok(Value::Nil) | Err(_) => Ok(None),
                                Ok(Value::Table(ct)) => {
                                    let v = read_color(&ct)?;
                                    Ok(Some([v[0], v[1], v[2]]))
                                }
                                // `vec3` is a colour everywhere else this
                                // API takes one, so it is one here too.
                                Ok(other) => match crate::math_api::vec3_of(&other) {
                                    Some(v) => {
                                        Ok(Some([v.x as f32, v.y as f32, v.z as f32]))
                                    }
                                    None => Err(mlua::Error::runtime(format!(
                                        "node:setTint{{ {key} = … }} takes a colour: \
                                         color(r,g,b), {{r,g,b}}, {{1,0.5,0.2}} or vec3"
                                    ))),
                                },
                            }
                        };
                        let number_at = |key: &str| -> mlua::Result<Option<f32>> {
                            match t.get::<Value>(key) {
                                Ok(Value::Nil) | Err(_) => Ok(None),
                                Ok(v) => match crate::math_api::num_of(&v) {
                                    Some(n) => Ok(Some(n as f32)),
                                    None => Err(mlua::Error::runtime(format!(
                                        "node:setTint{{ {key} = … }} takes a number"
                                    ))),
                                },
                            }
                        };
                        *color = colour_at("color")?;
                        if let Some(r) = colour_at("rim")? {
                            *rim = Some(r);
                            // A rim with no strength named is a rim you
                            // asked for: default it on rather than writing
                            // a colour at strength 0, which would look like
                            // the call did nothing.
                            *rim_strength = Some(1.0);
                        }
                        if let Some(s) = number_at("rimStrength")? {
                            *rim_strength = Some(s);
                        }
                        *ambient = number_at("ambient")?;
                        // A glow over the whole model, like `rim`: a colour
                        // with no strength named is a glow asked for, at 1.
                        if let Some(c) = colour_at("emissive")? {
                            *emissive = Some(c);
                            *emissive_strength = Some(1.0);
                        }
                        if let Some(s) = number_at("emissiveStrength")? {
                            *emissive_strength = Some(s);
                        }
                        if let Some(v) = number_at("alpha")? {
                            *alpha = Some(v);
                        }
                    } else {
                        // Any spelling of a colour the rest of the API
                        // takes: `color(...)`, `{r=,g=,b=}`, `{1,0.5,0.2}`.
                        let v = read_color(t)?;
                        *color = Some([v[0], v[1], v[2]]);
                        *alpha = Some(a.unwrap_or(1.0));
                    }
                }
                other => {
                    let v = crate::math_api::vec3_of(other).ok_or_else(|| {
                        mlua::Error::runtime(
                            "node:setTint(color [, alpha]): a colour takes color(r,g,b), \
                             {r,g,b}, {1,0.5,0.2} or vec3; node:setTint{ color =, alpha =, \
                             rim =, rimStrength =, ambient = } sets the rest — and \
                             node:setTint() with nothing clears it",
                        )
                    })?;
                    *color = Some([v.x as f32, v.y as f32, v.z as f32]);
                    *alpha = Some(a.unwrap_or(1.0));
                }
            }
            q.borrow_mut().push((e, set));
            Ok(())
        })?,
    )?;
}
// node:material() / node:material("Clothing") — the node's own Material, or
// one part of a model's materials, as a handle you can read and assign.
{
    let scene = shared.scene.clone();
    let q = shared.rich_sets.clone();
    methods.set(
        "material",
        lua.create_function(move |lua, (this, key): (Table, Option<String>)| {
            let e: u32 = this.raw_get("__id")?;
            let Some(key) = key else {
                // No name: the node's own Material — the one that covers the
                // whole model. Refused rather than invented when the node has
                // none, because a handle whose writes create a component
                // nobody asked for is how a typo becomes a look change.
                let has = scene
                    .borrow()
                    .components
                    .get(&e)
                    .is_some_and(|c| c.contains_key("Material"))
                    // …or it is about to have one: `setMaterial` is queued
                    // and applied after the pass, so the two lines anybody
                    // writes — give it a material, then take its handle —
                    // have to work in that order. The batch handle makes the
                    // same allowance for `setSpriteBatch`.
                    || q.borrow().iter().any(|(qe, set)| {
                        *qe == e && matches!(set, crate::RichSet::Material(_))
                    });
                if !has {
                    return Err(mlua::Error::runtime(
                        "node:material(): this node has no Material. Add one in the \
                         Inspector, or call node:setMaterial{ ... } first. On a MODEL, \
                         setMaterial lays its keys over every part, and \
                         setMaterial{ shader = \"shaders/x.flsl\" } gives the model a Material \
                         of its own (a mesh.build surface wanting a shader); \
                         node:material(\"<name>\") reaches one part instead.",
                    ));
                }
                return crate::env::new_component_handle(lua, e, "Material");
            };
            if key.trim().is_empty() {
                return Err(mlua::Error::runtime(
                    "node:material(name): the name is one of node:materials() — an \
                     object like \"Torso#2\" or a material like \"Clothing\".",
                ));
            }
            // A part's material handle is not refused when the part has no
            // override yet: writing one is how an override comes to exist,
            // and that is the whole point of the call. It starts as the
            // engine's default material (white, untextured) rather than as
            // the part's imported look, because the imported look lives in
            // the model file and this side of the engine has never read it —
            // so state what you want, don't tweak what you assume.
            crate::env::new_component_handle(lua, e, &format!("{}{key}", crate::api::OBJECT_MATERIAL_PREFIX))
        })?,
    )?;
}
// node:materials() -> the model's material slots, so a script can find out
// what the parts are called before trying to address one.
{
    let scene = shared.scene.clone();
    methods.set(
        "materials",
        lua.create_function(move |lua, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            let s = scene.borrow();
            let arr = lua.create_table()?;
            let Some(model) = s.models.get(&e) else { return Ok(arr) };
            let Some(slots) = s.model_slots.get(model) else { return Ok(arr) };
            let overridden = |k: &str| {
                s.components
                    .get(&e)
                    .is_some_and(|c| c.contains_key(&format!("{}{k}", crate::api::OBJECT_MATERIAL_PREFIX)))
            };
            for (i, slot) in slots.iter().enumerate() {
                let t = lua.create_table()?;
                t.set("object", slot.object.as_str())?;
                t.set("material", slot.material.as_str())?;
                t.set("textured", slot.textured)?;
                // Whether this node has already said something about it —
                // either by its object name or by its material name.
                t.set("overridden", overridden(&slot.object) || overridden(&slot.material))?;
                arr.set(i + 1, t)?;
            }
            Ok(arr)
        })?,
    )?;
}
// node:uiRect() -> x, y, w, h — this UI element's solved screen rect in
// Window physical pixels: the same space input.mouse() reports and
// camera.worldToScreen() returns, so a docked editor Game tab's rects carry
// that tab's offset. Lets a script hit-test the cursor against a panel's
// actual rendered position instead of guessing its geometry.
//
// **`nil` when it has no screen-space rect this frame** — not a UI
// element, not laid out yet, or no surface to lay out against at all,
// which is every frame of `floptle run`. It answered
// `0, 0, 0, 0` for all three, and under `run` that is a measurement a
// script cannot tell from a real one: a four-button menu "verified"
// headless was verified against zeros. The reference always said nil,
// and every shipped caller already guards for it (`if rx and rw > 1`).
{
    let ui_rects = shared.ui_rects.clone();
    methods.set(
        "uiRect",
        lua.create_function(move |lua, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            match ui_rects.borrow().get(&e).copied() {
                Some(r) => (r[0], r[1], r[2], r[3]).into_lua_multi(lua),
                None => Ok(MultiValue::new()),
            }
        })?,
    )?;
}
{
    let scene = shared.scene.clone();
    methods.set(
        "find",
        lua.create_function(move |lua, (this, name, opts): (Table, String, Option<Value>)| {
            let e: u32 = this.raw_get("__id")?;
            let scope = find_scope(&opts)?;
            let found = {
                let s = scene.borrow();
                let mut stack: Vec<u32> =
                    s.children.get(&e).cloned().unwrap_or_default();
                let mut hit = None;
                while let Some(c) = stack.pop() {
                    if s.names.get(&c).map(|n| n == &name).unwrap_or(false)
                        && s.in_scope(c, scope)
                    {
                        hit = Some(c);
                        break;
                    }
                    if let Some(cc) = s.children.get(&c) {
                        stack.extend(cc.iter().copied());
                    }
                }
                hit
            };
            Ok(match found {
                Some(c) => Value::Table(new_node_handle(lua, c)?),
                None => Value::Nil,
            })
        })?,
    )?;
}
    Ok(())
}

/// The construction API: `setCelestial`, `setMaterial`, `setTerrain`, `setPrimitive` and the other component writes a procgen script makes.
fn node_construction_methods(lua: &Lua, shared: &Shared, methods: &Table) -> mlua::Result<()> {
// ---- the construction API (editor actions / procgen scripts) ----------
// node:setCelestial{mu=..., bodyRadius=..., parent="Sun", atmoColor={r,g,b}, ...}
// node:setMaterial{color={..}, emissive={..}, emissiveStrength=2, unlit=true, texture="..."}
// node:setTerrain(id)   node:setPrimitive("Sphere" [, {r,g,b}])
// All queued as RichSet writes; the component is inserted (defaults) if
// the node doesn't have it. Field names are the Lua-facing camelCase.
{
    let q = shared.rich_sets.clone();
    let fields_of = rich_fields;
    {
        let q = q.clone();
        let fo = fields_of;
        methods.set(
            "setCelestial",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, CELESTIAL_KEYS, "node:setCelestial")?;
                q.borrow_mut().push((e, crate::RichSet::Celestial(fo(&t)?)));
                Ok(())
            })?,
        )?;
    }
    // node:setCloudLayer{ coverage = 0.6, map = gtex.name, ... } — set (and
    // make, if absent) the node's volumetric cloud layer; node:removeCloudLayer()
    {
        let q = q.clone();
        methods.set(
            "setCloudLayer",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, CLOUD_LAYER_KEYS, "node:setCloudLayer")?;
                q.borrow_mut().push((e, crate::RichSet::CloudLayer(Some(cloud_layer_fields(&t)?))));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        methods.set(
            "removeCloudLayer",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                q.borrow_mut().push((e, crate::RichSet::CloudLayer(None)));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        let fo = fields_of;
        methods.set(
            "setMaterial",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, MATERIAL_KEYS, "node:setMaterial")?;
                q.borrow_mut().push((e, crate::RichSet::Material(fo(&t)?)));
                Ok(())
            })?,
        )?;
    }
    // el:scrollTo(row [, "nearest" | "start" | "center"]) — bring `row`, any
    // element under this scroll view, into view, once both are laid out
    // (the frame a row is made, too). "nearest" (the default) scrolls as
    // little as shows the row whole and not at all when it already shows;
    // "start" and "center" put its top or middle at the view's.
    {
        let q = q.clone();
        methods.set(
            "scrollTo",
            lua.create_function(move |_, (this, row, align): (Table, Table, Option<String>)| {
                let e: u32 = this.raw_get("__id")?;
                let row: u32 = row
                    .raw_get("__id")
                    .map_err(|_| mlua::Error::runtime("el:scrollTo(row): row is an element under this scroll view"))?;
                let align = match align.as_deref() {
                    None | Some("nearest") => floptle_ui::ScrollAlign::Nearest,
                    Some("start") => floptle_ui::ScrollAlign::Start,
                    Some("center") => floptle_ui::ScrollAlign::Center,
                    Some(other) => {
                        return Err(mlua::Error::runtime(format!(
                            "el:scrollTo: \"{other}\" is not a place — \"nearest\" (the default), \"start\" or \"center\""
                        )))
                    }
                };
                q.borrow_mut().push((e, crate::RichSet::ScrollTo(row, align)));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        methods.set(
            "setTerrain",
            lua.create_function(move |_, (this, id): (Table, u32)| {
                let e: u32 = this.raw_get("__id")?;
                q.borrow_mut().push((e, crate::RichSet::MatterTerrain(id)));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setTerrainGen(opts) — attach an on-demand generation spec (the
        // same opts table terrain.generatePlanet takes): the body's field
        // generates from it, on a background thread, when something first
        // approaches — no .cfield on disk, no up-front generation (G2 galaxy
        // streaming; docs/subsystems/large-world-space.md). Player edits saved
        // under terrain.saveDir take priority over regeneration. nil clears.
        let q = q.clone();
        methods.set(
            "setTerrainGen",
            lua.create_function(move |_, (this, opts): (Table, Option<Table>)| {
                let e: u32 = this.raw_get("__id")?;
                let spec = match &opts {
                    Some(t) => {
                        let fill = crate::terrain_api::planet_fill_from_table(Some(t))?;
                        Some(ron::to_string(&fill).map_err(|err| {
                            mlua::Error::runtime(format!("setTerrainGen: {err}"))
                        })?)
                    }
                    None => None,
                };
                q.borrow_mut().push((e, crate::RichSet::TerrainGen(spec)));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setTerrainFinePaint(factor): paint finer than the voxels on
        // this Terrain node, 2 or 4 cells a voxel side; 0 (or nil) paints
        // whole voxels. What the Terrain tab's "Fine paint" sets.
        let q = q.clone();
        methods.set(
            "setTerrainFinePaint",
            lua.create_function(move |_, (this, f): (Table, Option<f64>)| {
                let e: u32 = this.raw_get("__id")?;
                let f = f.unwrap_or(0.0);
                let Some(&factor) = floptle_core::TerrainFinePaint::FACTORS.iter().find(|k| **k as f64 == f) else {
                    return Err(mlua::Error::runtime(format!(
                        "node:setTerrainFinePaint({f}): the factor is 0 (whole voxels), 2 or 4"
                    )));
                };
                q.borrow_mut().push((e, crate::RichSet::TerrainFinePaint(factor)));
                Ok(())
            })?,
        )?;
        // node:terrainFinePaint() -> 0, 2 or 4: the read half.
        let scene = shared.scene.clone();
        methods.set(
            "terrainFinePaint",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                Ok(scene.borrow().fine_paint.get(&e).copied().unwrap_or(0))
            })?,
        )?;
    }
    {
        let q = q.clone();
    // ---- 2D: node:setTilemap{...} and node:tilemap() ----
    {
        let q = q.clone();
        methods.set(
            "setTilemap",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, TILEMAP_KEYS, "node:setTilemap")?;
                let cols: u32 = t.get::<Option<u32>>("cols")?.unwrap_or(0);
                let rows: u32 = t.get::<Option<u32>>("rows")?.unwrap_or(0);
                let tile: f32 = t.get::<Option<f32>>("tile")?.unwrap_or(1.0);
                if cols == 0 || rows == 0 {
                    return Err(mlua::Error::runtime(
                        "setTilemap{ cols =, rows =, tile = }: cols and rows must be > 0",
                    ));
                }
                // `data` is optional: a grid with no cells yet is a blank
                // room you then paint with tm:set, which is how a game that
                // re-dresses a floor actually works.
                let data: Vec<u32> = match t.get::<Option<Table>>("data")? {
                    Some(list) => {
                        let mut v = Vec::with_capacity(list.raw_len());
                        for i in 1..=list.raw_len() {
                            // Lua is 1-based; a nil hole, and any negative,
                            // is an empty tile.
                            v.push(tile_cell(&list.raw_get::<Value>(i)?)?);
                        }
                        v
                    }
                    None => Vec::new(),
                };
                q.borrow_mut().push((
                    e,
                    crate::RichSet::MatterTilemap {
                        cols,
                        rows,
                        tile,
                        data,
                        tileset: crate::opts::opt_str(&t, "node:setTilemap", "tileset")?,
                    },
                ));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        methods.set(
            "setSpriteBatch",
            lua.create_function(move |_, (this, t): (Table, Option<Table>)| {
                let e: u32 = this.raw_get("__id")?;
                // `size` is the quad's edge; every sprite scales it. One
                // optional argument, so `nd:setSpriteBatch()` is the whole
                // call for the common case.
                let size: f32 = match &t {
                    Some(t) => {
                        crate::opts::check_keys(
                            t,
                            SPRITE_BATCH_KEYS,
                            "node:setSpriteBatch",
                        )?;
                        t.get::<Option<f32>>("size")?.unwrap_or(1.0)
                    }
                    None => 1.0,
                };
                // NaN spelled out rather than `!(size > 0.0)`: same guard,
                // and it says which two things it is refusing.
                if size.is_nan() || size <= 0.0 {
                    return Err(mlua::Error::runtime(
                        "setSpriteBatch{ size = }: size must be greater than 0",
                    ));
                }
                q.borrow_mut().push((e, crate::RichSet::MatterSpriteBatch { size }));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        // node:setSorting{ layer = "Terrain", order = 3 } — where this 2D
        // node draws in the stack. Sorting layers shipped
        // with no script access at all, which rules out a character walking
        // behind a counter.
        methods.set(
            "setSorting",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, SORTING_KEYS, "node:setSorting")?;
                q.borrow_mut().push((
                    e,
                    crate::RichSet::MatterSorting {
                        layer: t.get::<Option<String>>("layer")?,
                        order: t.get::<Option<i32>>("order")?,
                        mode: t.get::<Option<String>>("mode")?,
                    },
                ));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        let scene = shared.scene.clone();
        // node:setSprite{ ppu = 32, cell = 3, pivotY = 0 } — make this node
        // one sprite, or retune one. Every key optional and every key keeps
        // what the node had.
        methods.set(
            "setSprite",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, SPRITE_KEYS, "node:setSprite")?;
                let px = t.get::<Option<f32>>("pivotX")?;
                let py = t.get::<Option<f32>>("pivotY")?;
                let set = crate::RichSet::MatterSprite {
                    ppu: t.get::<Option<f32>>("ppu")?,
                    size: t.get::<Option<f32>>("size")?,
                    cell: t.get::<Option<u32>>("cell")?,
                    flip_x: t.get::<Option<bool>>("flipX")?,
                    flip_y: t.get::<Option<bool>>("flipY")?,
                    // One axis at a time, and the other keeps what the node
                    // had. Defaulting the unmentioned axis to 0.5 here made
                    // `setSprite{ pivotY = 0 }` — the documented way to put
                    // a character's origin at its feet — silently recentre
                    // it horizontally.
                    pivot_x: px,
                    pivot_y: py,
                };
                // The mirror moves with the queue, so `node:sprite()` on the
                // next line reads what this call just set — and so a node
                // Becoming a sprite here can be read at all, since the
                // component itself does not exist until after the pass.
                scene.borrow_mut().sprites.entry(e).or_default().apply(&set);
                q.borrow_mut().push((e, set));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        // node:setMask(helmetCut, { cut = true }) — clip this sprite by
        // another node's picture, or nil for no mask.
        methods.set(
            "setMask",
            lua.create_function(move |_, (this, by, t): (Table, Option<Table>, Option<Table>)| {
                let e: u32 = this.raw_get("__id")?;
                let by = match by {
                    Some(n) => Some(n.raw_get::<u32>("__id").map_err(|_| {
                        mlua::Error::runtime("node:setMask: the first argument is the node to clip by (a node), or nil")
                    })?),
                    None => None,
                };
                let cut = match t {
                    Some(t) => {
                        crate::opts::check_keys(&t, &["cut"], "node:setMask")?;
                        t.get::<Option<bool>>("cut")?.unwrap_or(false)
                    }
                    None => false,
                };
                q.borrow_mut().push((e, crate::RichSet::Mask { by, cut }));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        // node:setParallax{ x = 0.3 } — how much of the camera's movement
        // this layer keeps. The one 2D feature that could not be had at all
        // before: distance parallaxes under a perspective camera and does
        // nothing under an orthographic one, and a flat game wants
        // orthographic for its pixels.
        methods.set(
            "setParallax",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, PARALLAX_KEYS, "node:setParallax")?;
                q.borrow_mut().push((
                    e,
                    crate::RichSet::MatterParallax {
                        x: t.get::<Option<f32>>("x")?,
                        y: t.get::<Option<f32>>("y")?,
                    },
                ));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        // node:setCamera2D{ follow = "Player", smoothing = 0.12 } — how this
        // orthographic camera follows. The target is the reason this is a
        // script call and not only an Inspector one: which node the camera
        // chases is a game decision, made at a character select or when a
        // level hands control to something else.
        methods.set(
            "setCamera2D",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, CAMERA_2D_KEYS, "node:setCamera2D")?;
                q.borrow_mut().push((
                    e,
                    crate::RichSet::MatterCamera2D {
                        follow: t.get::<Option<String>>("follow")?,
                        smoothing: t.get::<Option<f32>>("smoothing")?,
                        dead_zone_x: t.get::<Option<f32>>("deadZoneX")?,
                        dead_zone_y: t.get::<Option<f32>>("deadZoneY")?,
                        limits_on: t.get::<Option<bool>>("limits")?,
                        min_x: t.get::<Option<f32>>("minX")?,
                        min_y: t.get::<Option<f32>>("minY")?,
                        max_x: t.get::<Option<f32>>("maxX")?,
                        max_y: t.get::<Option<f32>>("maxY")?,
                        pixel_snap: t.get::<Option<f32>>("pixelSnap")?,
                        look_ahead_x: t.get::<Option<f32>>("lookAheadX")?,
                        look_ahead_y: t.get::<Option<f32>>("lookAheadY")?,
                        room_tag: t.get::<Option<String>>("roomTag")?,
                        art_pixels: t.get::<Option<f32>>("artPixels")?,
                        auto_zoom: t.get::<Option<bool>>("autoZoom")?,
                        transition: t
                            .get::<Option<String>>("transition")?
                            .map(|s| transition_style("node:setCamera2D", &s))
                            .transpose()?,
                        transition_time: t.get::<Option<f32>>("transitionTime")?,
                        transition_color: color4("node:setCamera2D", "transitionColor", t.get("transitionColor")?)?,
                        transition_rules: match t.get::<mlua::Value>("transitionRules")? {
                            mlua::Value::Nil => None,
                            mlua::Value::Table(list) => {
                                let mut rules = Vec::new();
                                for r in list.sequence_values::<Table>() {
                                    let r = r.map_err(|_| {
                                        mlua::Error::runtime(
                                            "node:setCamera2D: `transitionRules` is a list of { a =, b =, style =, seconds = }",
                                        )
                                    })?;
                                    crate::opts::check_keys(&r, &["a", "b", "style", "seconds"], "node:setCamera2D transitionRules")?;
                                    let style = r.get::<Option<String>>("style")?.unwrap_or_else(|| "glide".into());
                                    rules.push(floptle_core::camera_rooms::TransitionRule {
                                        a: r.get::<Option<String>>("a")?.unwrap_or_default(),
                                        b: r.get::<Option<String>>("b")?.unwrap_or_default(),
                                        style: transition_style("node:setCamera2D", &style)?,
                                        seconds: r
                                            .get::<Option<f32>>("seconds")?
                                            .filter(|v| v.is_finite())
                                            .map_or(0.0, |v| v.clamp(0.0, 30.0)),
                                    });
                                }
                                Some(rules)
                            }
                            _ => {
                                return Err(mlua::Error::runtime(
                                    "node:setCamera2D: `transitionRules` is a list of { a =, b =, style =, seconds = }",
                                ))
                            }
                        },
                        off: t.get::<Option<bool>>("off")?.unwrap_or(false),
                    },
                ));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        // node:setCameraRoom{ width = 20, height = 11, section = "caves" } —
        // a rectangle a 2D camera keeps its view inside, for a level built
        // without a tilemap or laid out at run time.
        methods.set(
            "setCameraRoom",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, CAMERA_ROOM_KEYS, "node:setCameraRoom")?;
                q.borrow_mut().push((
                    e,
                    crate::RichSet::MatterCameraRoom {
                        width: t.get::<Option<f32>>("width")?,
                        height: t.get::<Option<f32>>("height")?,
                        section: t.get::<Option<String>>("section")?,
                        off: t.get::<Option<bool>>("off")?.unwrap_or(false),
                    },
                ));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        // node:shake(amount, seconds) — the one camera move every 2D game
        // wants and nobody should have to write. It is added to what is
        // Drawn and never fed back into the follow, so it composes with a
        // chase and with the world limits instead of fighting them.
        methods.set(
            "shake",
            lua.create_function(move |_, (this, amount, seconds): (Table, f32, Option<f32>)| {
                let e: u32 = this.raw_get("__id")?;
                if !amount.is_finite() || amount < 0.0 {
                    return Err(mlua::Error::RuntimeError(
                        "node:shake(amount, seconds): amount is a distance in world units and cannot be negative"
                            .into(),
                    ));
                }
                q.borrow_mut().push((
                    e,
                    crate::RichSet::CameraShake {
                        amount,
                        seconds: seconds.unwrap_or(0.3).max(0.0),
                    },
                ));
                Ok(())
            })?,
        )?;
    }
    {
        let scene = shared.scene.clone();
        // node:sorting() -> { layer =, order =, mode = } — the read half of
        // the pair above, which shipped without one.
        //
        // A node that has said nothing about sorting answers with the
        // Default rather than nil. "Default layer, order 0, order mode" is
        // the true answer for such a node, and nil would make every caller
        // that wants to nudge something one in front write the same three
        // lines of fallback before it could add 1.
        let f = lua.create_function(move |lua, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            let (layer, order, mode) = scene
                .borrow()
                .sorting
                .get(&e)
                .cloned()
                .unwrap_or_else(|| (String::new(), 0, "order"));
            let t = lua.create_table()?;
            let layer = if layer.trim().is_empty() {
                floptle_core::DEFAULT_SORTING_LAYER.to_string()
            } else {
                layer
            };
            t.set("layer", layer)?;
            t.set("order", order)?;
            t.set("mode", mode)?;
            Ok(t)
        })?;
        methods.set("sorting", f.clone())?;
        methods.set("getsorting", f.clone())?;
        methods.set("getSorting", f)?;
    }
    {
        let q = q.clone();
        // node:setLighting2D{ mode = "2d", layers = {"Terrain"}, blocks = "on" }.
        // A torch that flickers is a script writing an
        // intensity; a torch that stops lighting the background is a script
        // writing this.
        methods.set(
            "setLighting2D",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, LIGHTING_2D_KEYS, "node:setLighting2D")?;
                // Both enums answer through their own parsers, so a typo
                // names the accepted set instead of silently meaning `auto`.
                let mode = match t.get::<Option<String>>("mode")? {
                    None => None,
                    Some(s) => Some(floptle_core::Lit2D::parse(&s).ok_or_else(|| {
                        mlua::Error::runtime(format!(
                            "setLighting2D{{ mode = }}: `{s}` is not one of {}",
                            floptle_core::Lit2D::ACCEPTS.join(", ")
                        ))
                    })?),
                };
                let blocks = match t.get::<Option<String>>("blocks")? {
                    None => None,
                    Some(s) => Some(floptle_core::Cast2D::parse(&s).ok_or_else(|| {
                        mlua::Error::runtime(format!(
                            "setLighting2D{{ blocks = }}: `{s}` is not one of {}",
                            floptle_core::Cast2D::ACCEPTS.join(", ")
                        ))
                    })?),
                };
                // An empty list means every layer, and so does no list — but
                // `layers = {}` is somebody saying "reset this to all of
                // them", which is a different thing from not mentioning it.
                let layers = match t.get::<Option<Table>>("layers")? {
                    None => None,
                    Some(list) => Some(
                        list.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?,
                    ),
                };
                q.borrow_mut().push((
                    e,
                    crate::RichSet::MatterLighting2D {
                        mode,
                        layers,
                        blocks,
                        inner: t.get::<Option<f32>>("inner")?,
                        falloff: t.get::<Option<f32>>("falloff")?,
                        shadows: t.get::<Option<bool>>("shadows")?,
                        sun: t.get::<Option<bool>>("sun")?,
                        shadow_strength: t.get::<Option<f32>>("shadowStrength")?,
                        height: t.get::<Option<f32>>("height")?,
                        follow_sun: t.get::<Option<bool>>("followSun")?,
                    },
                ));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        // node:setPointLight{ color = {r,g,b}, intensity =, range = }
        //
        // The one Matter kind a script could edit but never create.
        // Every field is optional and keeps what the node
        // had, so the same call makes a light and retunes one.
        methods.set(
            "setPointLight",
            lua.create_function(move |_, (this, t): (Table, Option<Table>)| {
                let e: u32 = this.raw_get("__id")?;
                let (mut color, mut intensity, mut range) = (None, None, None);
                if let Some(t) = t {
                    crate::opts::check_keys(&t, POINT_LIGHT_KEYS, "node:setPointLight")?;
                    if let Some(c) = t.get::<Option<Table>>("color")? {
                        let lane = |i: i64| -> mlua::Result<f32> {
                            Ok(c.get::<Option<f32>>(i)?.unwrap_or(1.0))
                        };
                        color = Some([lane(1)?, lane(2)?, lane(3)?]);
                    }
                    intensity = t.get::<Option<f32>>("intensity")?;
                    range = t.get::<Option<f32>>("range")?;
                }
                // A NaN would sort as neither greater nor less when the
                // sixteen are ranked, which is a light that flickers for a
                // reason nobody could ever find.
                for (name, v) in [("intensity", intensity), ("range", range)] {
                    if v.is_some_and(|v| v.is_nan()) {
                        return Err(mlua::Error::runtime(format!(
                            "setPointLight{{ {name} = }}: not a number"
                        )));
                    }
                }
                q.borrow_mut()
                    .push((e, crate::RichSet::MatterPointLight { color, intensity, range }));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setTextSpans{ {len =, color =}, … } — colour stretches of
        // this element's text.
        //
        // A run carried ONE colour for the whole string, so a keyword tinted
        // to match the key it names, or a proper noun in the speaker's
        // colour, meant splitting the line into sibling elements laid out by
        // hand — which re-wraps wrong at every resolution and cannot be
        // revealed a glyph at a time.
        //
        // `len` is characters of the authored string, not bytes: "the fifth
        // character" and "the fifth byte" disagree the moment anyone types
        // anything but ASCII, and in bytes this would fail in front of
        // whoever was writing the dialogue.
        let q = q.clone();
        methods.set(
            "setTextSpans",
            lua.create_function(move |_, (this, list): (Table, Table)| {
                use crate::opts::{check_keys, opt_num};
                const CALL: &str = "node:setTextSpans";
                let e: u32 = this.raw_get("__id")?;
                let mut spans = Vec::new();
                for (i, v) in list.sequence_values::<Value>().enumerate() {
                    let Value::Table(t) = v? else {
                        return Err(mlua::Error::runtime(format!(
                            "{CALL}: entry {} is not a table — each span is \
                             {{ len = n, color = {{r, g, b}} }}",
                            i + 1
                        )));
                    };
                    check_keys(&t, &["len", "color"], CALL)?;
                    // Required, and refused rather than defaulted: a span
                    // with no length is a colour with nothing to paint, and
                    // silently skipping it would slide every later span.
                    let len = opt_num(&t, CALL, "len", 0.0, u32::MAX as f64)?.ok_or_else(
                        || {
                            mlua::Error::runtime(format!(
                                "{CALL}: span {} has no `len` — every span says how many \
                                 characters it covers, or the ones after it land in the \
                                 wrong place",
                                i + 1
                            ))
                        },
                    )? as u32;
                    let color = match t.get::<Value>("color")? {
                        Value::Nil => None,
                        Value::Table(c) => Some(crate::api::read_color(&c).map_err(|e| {
                            mlua::Error::runtime(format!("{CALL}: span {}: {e}", i + 1))
                        })?),
                        other => {
                            return Err(mlua::Error::runtime(format!(
                                "{CALL}: span {}: `color` is {}, not a colour",
                                i + 1,
                                other.type_name()
                            )));
                        }
                    };
                    spans.push(floptle_ui::TextSpan {
                        len,
                        color,
                    });
                }
                q.borrow_mut().push((e, crate::RichSet::TextSpans(spans)));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setGlyphOffsets{ vec2(…), … } — displace characters at draw
        // time.
        //
        // The half spans cannot do. Glyph positions are computed inside the
        // renderer and never surfaced, so a game could not move one letter
        // at any price. This applies after layout: a displaced glyph never
        // re-wraps its line and never moves its neighbours, which is what
        // makes wobble, jitter and per-glyph reveal the game's own to write
        // rather than a catalogue of named effects the engine maintains.
        let q = q.clone();
        methods.set(
            "setGlyphOffsets",
            lua.create_function(move |_, (this, list): (Table, Table)| {
                const CALL: &str = "node:setGlyphOffsets";
                let e: u32 = this.raw_get("__id")?;
                let mut offsets = Vec::new();
                for (i, v) in list.sequence_values::<Value>().enumerate() {
                    let p = crate::vec3_of(&v?).ok_or_else(|| {
                        mlua::Error::runtime(format!(
                            "{CALL}: entry {} is not a vec2 — one offset per character, \
                             in design units",
                            i + 1
                        ))
                    })?;
                    offsets.push([p.x as f32, p.y as f32]);
                }
                q.borrow_mut().push((e, crate::RichSet::GlyphOffsets(offsets)));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setJoint{ kind = "rope", to = hook, length = 4 } — hold this
        // node's body to another node, or to where it is, at runtime: a
        // grappling hook, a rope swing, a door knocked off its hinges and
        // put back. Replaces any joint the node had.
        let q = q.clone();
        methods.set(
            "setJoint",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                const CALL: &str = "node:setJoint";
                let e: u32 = this.raw_get("__id")?;
                crate::opts::check_keys(&t, JOINT_KEYS, CALL)?;
                let mut j = floptle_core::joint::Joint::default();
                if let Some(k) = t.get::<Option<String>>("kind")? {
                    j.kind = floptle_core::joint::JointKind::parse(&k).ok_or_else(|| {
                        let all: Vec<&str> = floptle_core::joint::JointKind::ALL.iter().map(|k| k.name()).collect();
                        mlua::Error::runtime(format!("{CALL}: kind \"{k}\" is not one of {}", all.join(", ")))
                    })?;
                }
                let mut other = None;
                match t.get::<Value>("to")? {
                    Value::Nil => {}
                    Value::String(s) => j.other = s.to_str()?.to_string(),
                    Value::Table(n) => other = Some(n.raw_get::<u32>("__id")?),
                    _ => return Err(mlua::Error::runtime(format!("{CALL}: to is a node or a node's name"))),
                }
                let vec = |key: &str| -> mlua::Result<Option<[f32; 3]>> {
                    match t.get::<Value>(key)? {
                        Value::Nil => Ok(None),
                        v => crate::vec3_of(&v)
                            .map(|p| Some([p.x as f32, p.y as f32, p.z as f32]))
                            .ok_or_else(|| mlua::Error::runtime(format!("{CALL}: {key} is a vec2 or vec3"))),
                    }
                };
                if let Some(v) = vec("anchor")? {
                    j.anchor = v;
                }
                if let Some(v) = vec("otherAnchor")? {
                    j.other_anchor = v;
                }
                if let Some(v) = vec("axis")? {
                    j.axis = v;
                }
                let num = |key: &str| t.get::<Option<f32>>(key);
                if let Some(v) = num("length")? { j.length = v; }
                if let Some(v) = num("min")? { j.min = v; j.limit = true; }
                if let Some(v) = num("max")? { j.max = v; j.limit = true; }
                if let Some(v) = t.get::<Option<bool>>("limit")? { j.limit = v; }
                if let Some(v) = num("motorSpeed")? { j.motor_speed = v; j.motor = true; }
                if let Some(v) = t.get::<Option<bool>>("motor")? { j.motor = v; }
                if let Some(v) = num("maxForce")? { j.max_force = v.max(0.0); }
                if let Some(v) = num("stiffness")? { j.stiffness = v.max(0.0); }
                if let Some(v) = num("springRate")? { j.spring_rate = v.max(0.0); }
                if let Some(v) = num("damperBump")? { j.damper_bump = v.max(0.0); }
                if let Some(v) = num("damperRebound")? { j.damper_rebound = v.max(0.0); }
                if let Some(v) = num("damping")? { j.damping = v.max(0.0); }
                if let Some(v) = num("breakForce")? { j.break_force = v.max(0.0); }
                if let Some(v) = t.get::<Option<bool>>("collide")? { j.collide_connected = v; }
                // A goal makes the motor a servo: it drives there and holds.
                if let Some(v) = num("goal")? { j.goal = v; j.servo = true; j.motor = true; }
                if let Some(v) = num("steer")? { j.steer = v; }
                q.borrow_mut().push((e, crate::RichSet::Joint(Some((j, other)))));
                Ok(())
            })?,
        )?;
    }
    {
        // node:removeJoint() — let go.
        let q = q.clone();
        methods.set(
            "removeJoint",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                q.borrow_mut().push((e, crate::RichSet::Joint(None)));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setJointTarget(point) — where this node's target joint pulls,
        // in world space; nil lets go.
        let q = q.clone();
        methods.set(
            "setJointTarget",
            lua.create_function(move |_, (this, p): (Table, Value)| {
                let e: u32 = this.raw_get("__id")?;
                let target = match p {
                    Value::Nil => None,
                    v => Some(crate::vec3_of(&v).map(|p| [p.x, p.y, p.z]).ok_or_else(|| {
                        mlua::Error::runtime("node:setJointTarget: the point is a vec2 or vec3, or nil to let go")
                    })?),
                };
                q.borrow_mut().push((e, crate::RichSet::JointTarget(target)));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setSurfaceFriction(f) — how slippery this node's surface is:
        // what touches it grips by its own friction times f. nil, or 1, grips
        // as surfaces always have.
        let q = q.clone();
        methods.set(
            "setSurfaceFriction",
            lua.create_function(move |_, (this, f): (Table, Option<f64>)| {
                let e: u32 = this.raw_get("__id")?;
                let f = match f {
                    None => None,
                    Some(f) if f.is_finite() && f >= 0.0 => Some(f as f32).filter(|f| *f != 1.0),
                    Some(f) => {
                        return Err(mlua::Error::runtime(format!(
                            "node:setSurfaceFriction({f}): a surface friction is 0 or more (0.1 is ice, 1 is ordinary)"
                        )));
                    }
                };
                q.borrow_mut().push((e, crate::RichSet::SurfaceFriction(f)));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setBodyOutline{ vec2(-0.5, 0), vec2(0.5, 0), vec2(0, 1) } — the
        // node's Rigidbody becomes a 2D polygon of these corners: a body that
        // changes shape with what the character is doing (crouched, rolled
        // into a ball), or an outline worked out by the game.
        let q = q.clone();
        methods.set(
            "setBodyOutline",
            lua.create_function(move |_, (this, list): (Table, Table)| {
                const CALL: &str = "node:setBodyOutline";
                let e: u32 = this.raw_get("__id")?;
                let mut pts = Vec::new();
                for (i, v) in list.sequence_values::<Value>().enumerate() {
                    let p = crate::vec3_of(&v?).ok_or_else(|| {
                        mlua::Error::runtime(format!(
                            "{CALL}: corner {} is not a vec2 — corners are x, y from the node",
                            i + 1
                        ))
                    })?;
                    pts.push([p.x as f32, p.y as f32]);
                }
                let outline = floptle_core::outline::Outline::convex(&pts);
                if outline.is_empty() {
                    return Err(mlua::Error::runtime(format!(
                        "{CALL}: {} corners enclose no area — it takes at least three, not all in a line",
                        pts.len()
                    )));
                }
                q.borrow_mut().push((e, crate::RichSet::BodyOutline(outline)));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setParent(other | nil [, { keepWorld = false }]) — re-parent at
        // runtime: assemble a gun out of parts under a hand, drop a carried
        // crate back into the level. Keeps the world pose unless told not to,
        // which is the choice the editor's drag makes.
        let q = q.clone();
        methods.set(
            "setParent",
            lua.create_function(move |_, (this, target, opts): (Table, Value, Option<Table>)| {
                const CALL: &str = "node:setParent";
                let e: u32 = this.raw_get("__id")?;
                let parent = match &target {
                    Value::Nil => None,
                    Value::Table(t) => match t.raw_get::<u32>("__id") {
                        Ok(p) => Some(p),
                        Err(_) => {
                            return Err(mlua::Error::runtime(format!(
                                "{CALL}(parent [, opts]): the parent is a node, or nil for the top level"
                            )));
                        }
                    },
                    other => {
                        return Err(mlua::Error::runtime(format!(
                            "{CALL}(parent [, opts]): the parent is a node, or nil for the top level — got a {}",
                            other.type_name()
                        )));
                    }
                };
                if parent == Some(e) {
                    return Err(mlua::Error::runtime(format!("{CALL}: a node cannot be its own parent")));
                }
                let keep_world = match &opts {
                    Some(t) => {
                        crate::opts::check_keys(t, SET_PARENT_KEYS, CALL)?;
                        crate::opts::opt_bool(t, CALL, "keepWorld")?.unwrap_or(true)
                    }
                    None => true,
                };
                q.borrow_mut().push((e, crate::RichSet::SetParent { parent, keep_world }));
                Ok(())
            })?,
        )?;
    }
    {
        // node:setCamera{ fovY =, active =, target =, width =, height =,
        // hz =, cullMask = } — the whole camera surface a game needs.
        // With a `target` the camera renders into a live
        // texture any material or UI image wears as `rt:<name>`: minimaps,
        // mirrors, security monitors, scopes, split-screen.
        //
        // Every value is checked here, at the call. `hz = "10"` and
        // `width = 0` raise with the property, the value and the range —
        // not three frames later as a black rectangle.
        let q = q.clone();
        methods.set(
            "setCamera",
            lua.create_function(move |_, (this, t): (Table, Table)| {
                use crate::opts::{check_keys, opt_bool, opt_num, opt_str};
                const CALL: &str = "node:setCamera";
                let e: u32 = this.raw_get("__id")?;
                check_keys(&t, CAMERA_KEYS, CALL)?;
                let target = opt_str(&t, CALL, "target")?;
                if let Some(name) = &target
                    && let Some(bare) = name.strip_prefix("rt:")
                {
                    // `target = "rt:minimap"` would make the texture
                    // `rt:rt:minimap`, which resolves to nothing and says
                    // nothing. The prefix belongs to the texture ref, not
                    // to the name.
                    return Err(mlua::Error::runtime(format!(
                        "{CALL}: `target = \"{name}\"` — the target name is bare; write \
                         `target = \"{bare}\"` and then use the texture \"rt:{bare}\""
                    )));
                }
                q.borrow_mut().push((
                    e,
                    crate::RichSet::MatterCamera {
                        near: opt_num(&t, CALL, "near", 0.001, 1000.0)?.map(|v| v as f32),
                        far: opt_num(&t, CALL, "far", 1.0, 1.0e7)?.map(|v| v as f32),
                        fov_y: opt_num(&t, CALL, "fovY", 0.05, 3.0)?.map(|v| v as f32),
                        active: opt_bool(&t, CALL, "active")?,
                        target,
                        target_w: opt_num(
                            &t,
                            CALL,
                            "width",
                            floptle_core::Matter::TARGET_MIN as f64,
                            floptle_core::Matter::TARGET_MAX as f64,
                        )?
                        .map(|v| v as u32),
                        target_h: opt_num(
                            &t,
                            CALL,
                            "height",
                            floptle_core::Matter::TARGET_MIN as f64,
                            floptle_core::Matter::TARGET_MAX as f64,
                        )?
                        .map(|v| v as u32),
                        target_hz: opt_num(&t, CALL, "hz", 0.0, 240.0)?.map(|v| v as f32),
                        cull_mask: opt_num(&t, CALL, "cullMask", 0.0, u32::MAX as f64)?
                            .map(|v| v as u32),
                        ortho: match opt_str(&t, CALL, "projection")? {
                            Some(s) => Some(crate::opts::parse_enum(
                                CALL,
                                "projection",
                                &s,
                                floptle_core::Matter::PROJECTION_ACCEPTS,
                                floptle_core::Matter::parse_projection,
                            )?),
                            None => None,
                        },
                        ortho_height: opt_num(
                            &t,
                            CALL,
                            "orthoHeight",
                            floptle_core::Matter::ORTHO_MIN as f64,
                            floptle_core::Matter::ORTHO_MAX as f64,
                        )?
                        .map(|v| v as f32),
                        stack: crate::opts::opt_str_list(&t, CALL, "stack")?,
                        post_after: match opt_str(&t, CALL, "post")? {
                            Some(s) => Some(crate::opts::parse_enum(
                                CALL,
                                "post",
                                &s,
                                &["after", "with"],
                                |s| match s {
                                    "after" => Some(true),
                                    "with" => Some(false),
                                    _ => None,
                                },
                            )?),
                            None => None,
                        },
                        shadows: opt_bool(&t, CALL, "shadows")?,
                        sky: opt_bool(&t, CALL, "sky")?,
                        terrain: opt_bool(&t, CALL, "terrain")?,
                        fog: opt_bool(&t, CALL, "fog")?,
                        clear: camera_clear(&t, CALL)?,
                    },
                ));
                Ok(())
            })?,
        )?;
    }
    {
        let q = q.clone();
        let scene = shared.scene.clone();
        methods.set(
            "tilemap",
            lua.create_function(move |lua, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                new_tilemap_handle(lua, e, q.clone(), scene.clone())
            })?,
        )?;
    }
    {
        let scene = shared.scene.clone();
        // node:sprite() -> the Sprite component as a handle: read and assign
        // `flipX`, `flipY`, `cell`, `ppu`, `size`, `pivotX`, `pivotY`.
        methods.set(
            "sprite",
            lua.create_function(move |lua, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                let (is_sprite, is_batch) = {
                    let s = scene.borrow();
                    (s.sprites.contains_key(&e), s.sprite_batches.contains(&e))
                };
                // Refuse rather than hand back a handle whose every write is
                // queued and then dropped — the same call the batch handle
                // makes, for the same reason. The two names are one letter
                // apart, so each error names the other.
                if !is_sprite {
                    return Err(mlua::Error::runtime(if is_batch {
                        "node:sprite(): this node is a sprite BATCH. Its sprites are the \
                         ones you draw into it — take node:sprites() (plural) and call \
                         b:draw(...) per sprite."
                    } else {
                        "node:sprite(): this node is not a sprite. Set Matter to Sprite in \
                         the Inspector, or call node:setSprite{ ppu = 32 } first — a handle \
                         to a component that is not there could only throw its writes away."
                    }));
                }
                crate::env::new_sprite_handle(lua, e)
            })?,
        )?;
    }
    {
        let draws = shared.sprite_draws.clone();
        let scene = shared.scene.clone();
        let q = q.clone();
        methods.set(
            "sprites",
            lua.create_function(move |lua, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                // Refuse a node that is not a batch, rather than handing
                // back a handle whose every `draw` is collected and then
                // dropped by the renderer's own filter. That silence cost a
                // real project an afternoon: the calls all
                // returned, nothing was ever drawn, and there was no line
                // anywhere to say why.
                let is_batch = scene.borrow().sprite_batches.contains(&e)
                    // …or it is about to be one: `setSpriteBatch` is queued
                    // and applied after the pass, so the obvious two lines
                    // — make it a batch, then take its handle — have to
                    // work in the order anybody would write them.
                    || q.borrow().iter().any(|(qe, set)| {
                        *qe == e && matches!(set, crate::RichSet::MatterSpriteBatch { .. })
                    });
                if !is_batch {
                    // A plain Sprite is the near miss worth naming: the two
                    // calls differ by one letter and do different jobs.
                    return Err(mlua::Error::runtime(
                        if scene.borrow().sprites.contains_key(&e) {
                            "node:sprites(): this node is one SPRITE, not a batch. To \
                             change how it draws — flipX, cell, pivot — take \
                             node:sprite() (singular). node:sprites() is for a node that \
                             draws many sprites a frame, which needs \
                             node:setSpriteBatch{ size = 1.0 } first."
                        } else {
                            "node:sprites(): this node is not a sprite batch. Call \
                             node:setSpriteBatch{ size = 1.0 } first (or set Matter to \
                             Sprite Batch in the Inspector) — without it every draw is \
                             thrown away."
                        },
                    ));
                }
                new_sprite_batch_handle(lua, e, draws.clone())
            })?,
        )?;
    }
        methods.set(
            "setPrimitive",
            lua.create_function(move |_, (this, shape, color): (Table, String, Value)| {
                let e: u32 = this.raw_get("__id")?;
                let c = match &color {
                    Value::Nil => [0.8, 0.8, 0.8],
                    other => triple_of(other).ok_or_else(|| {
                        mlua::Error::runtime(
                            "setPrimitive(shape [, color]): a colour takes {r,g,b}, \
                             {x,y,z}, {1,0.5,0.2} or vec3",
                        )
                    })?,
                };
                // Checked here, through the parser the write itself uses, so
                // a misspelled shape raises rather than becoming a cube
                // standing exactly where you put it.
                let shape = crate::opts::parse_enum(
                    "node:setPrimitive",
                    "shape",
                    &shape,
                    floptle_core::Shape::ACCEPTS,
                    floptle_core::Shape::parse,
                )?;
                q.borrow_mut().push((e, crate::RichSet::MatterPrimitive(shape, c)));
                Ok(())
            })?,
        )?;
    }
}
    Ok(())
}

/// `hasTag`, `addTag`, `removeTag`.
fn node_tag_methods(lua: &Lua, shared: &Shared, methods: &Table) -> mlua::Result<()> {
// Tags: node:hasTag("enemy") → bool; node:addTag / node:removeTag edit the
// list (dedup on add, no-op removes are fine). Reads see this frame's
// node:destroy() — remove this node (and its whole subtree) from the scene.
// Queued like every other write: the driver despawns after the pass, so the
// handle stays safely readable for the rest of this call.
{
    let q = shared.destroy_queue.clone();
    let logs = shared.logs.clone();
    methods.set(
        "destroy",
        lua.create_function(move |_, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            // A retired handle's node is gone, and its slot may already hold
            // another: nothing is queued, so nothing else can be removed.
            if e == crate::env::RETIRED_NODE {
                let was = this.raw_get::<Option<u32>>("__was")?.unwrap_or(e);
                logs.borrow_mut().push(crate::ScriptLog {
                    level: crate::LogLevel::Warn,
                    msg: format!("destroy: node #{was} no longer exists (a stale handle) — nothing was removed"),
                    source: None,
                });
                return Ok(());
            }
            q.borrow_mut().push(e);
            Ok(())
        })?,
    )?;
}
// pending edits (read-your-writes), the ECS component updates after the pass.
{
    let scene = shared.scene.clone();
    let tag_changes = shared.tag_changes.clone();
    methods.set(
        "hasTag",
        lua.create_function(move |_, (this, tag): (Table, String)| {
            let e: u32 = this.raw_get("__id")?;
            let has = tag_changes
                .borrow()
                .get(&e)
                .map(|t| t.contains(&tag))
                .unwrap_or_else(|| {
                    scene.borrow().tags.get(&e).map(|t| t.contains(&tag)).unwrap_or(false)
                });
            Ok(has)
        })?,
    )?;
}
{
    let scene = shared.scene.clone();
    let tag_changes = shared.tag_changes.clone();
    methods.set(
        "addTag",
        lua.create_function(move |_, (this, tag): (Table, String)| {
            let e: u32 = this.raw_get("__id")?;
            let mut ch = tag_changes.borrow_mut();
            let tags = ch
                .entry(e)
                .or_insert_with(|| scene.borrow().tags.get(&e).cloned().unwrap_or_default());
            if !tags.contains(&tag) {
                tags.push(tag);
            }
            Ok(())
        })?,
    )?;
}
{
    let scene = shared.scene.clone();
    let tag_changes = shared.tag_changes.clone();
    methods.set(
        "removeTag",
        lua.create_function(move |_, (this, tag): (Table, String)| {
            let e: u32 = this.raw_get("__id")?;
            let mut ch = tag_changes.borrow_mut();
            let tags = ch
                .entry(e)
                .or_insert_with(|| scene.borrow().tags.get(&e).cloned().unwrap_or_default());
            tags.retain(|t| t != &tag);
            Ok(())
        })?,
    )?;
}
    Ok(())
}

/// What `anim:reach`'s options table reads.
pub(crate) const REACH_KEYS: &[&str] = &["pole", "weight", "root", "mid"];
/// What `anim:lookAt`'s options table reads.
pub(crate) const LOOK_KEYS: &[&str] = &["weight", "limit", "axis"];

/// Read an optional weight argument: 0..1, default 1.
fn anim_weight(v: Option<f64>, call: &str) -> mlua::Result<f32> {
    let w = v.unwrap_or(1.0);
    if !w.is_finite() {
        return Err(mlua::Error::runtime(format!("anim:{call}: the weight is a number from 0 to 1")));
    }
    Ok(w.clamp(0.0, 1.0) as f32)
}

/// The animator methods that change this frame's pose after the animator has
/// made it: bone writes, reach (two-bone IK) and look-at, plus the
/// parameters blend states read, `boneWorld` and `boneDrawn`.
fn install_anim_pose_methods(
    lua: &Lua,
    shared: &Shared,
    anim_methods: &Table,
    queue: impl Fn(&Rc<RefCell<Vec<(u32, AnimCmd)>>>, u32, AnimCmd) + Copy + 'static,
) -> mlua::Result<()> {
    use crate::AnimPoseOp;
    let euler = |y: f64, p: f64, r: f64| {
        let q = glam::Quat::from_euler(EulerRot::YXZ, y as f32, p as f32, r as f32);
        [q.x, q.y, q.z, q.w]
    };
    // A bone is its name, or its number from `anim:boneIndex` — the number
    // skips the name copy and the lookup, which is most of a write's cost.
    let bone_op = |bone: Value, rot: Option<[f32; 4]>, pos: Option<[f32; 3]>, add: bool, weight: f32, call: &str| -> mlua::Result<AnimPoseOp> {
        Ok(match bone {
            Value::String(n) => AnimPoseOp::Bone { bone: n.to_str()?.to_string(), rot, pos, add, weight },
            Value::Integer(i) if i >= 1 => {
                AnimPoseOp::Bones { bones: vec![(i - 1) as u32], rot: rot.map(|r| vec![r]), pos: pos.map(|p| vec![p]), add, weight }
            }
            Value::Number(n) if n >= 1.0 && n.fract() == 0.0 => AnimPoseOp::Bones {
                bones: vec![(n as u32) - 1],
                rot: rot.map(|r| vec![r]),
                pos: pos.map(|p| vec![p]),
                add,
                weight,
            },
            _ => return Err(mlua::Error::runtime(format!("anim:{call}: the bone is a name or a number from anim:boneIndex"))),
        })
    };
    for (name, add) in [("setBoneRot", false), ("addBoneRot", true)] {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            name,
            lua.create_function(move |_, (this, bone, y, p, r, w): (Table, Value, f64, f64, f64, Option<f64>)| {
                let e: u32 = this.raw_get("__id")?;
                let weight = anim_weight(w, name)?;
                queue(&cmds, e, AnimCmd::Pose(bone_op(bone, Some(euler(y, p, r)), None, add, weight, name)?));
                Ok(())
            })?,
        )?;
    }
    for (name, add) in [("setBonePos", false), ("addBonePos", true)] {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            name,
            lua.create_function(move |_, (this, bone, v, w): (Table, Value, Value, Option<f64>)| {
                let e: u32 = this.raw_get("__id")?;
                let p = crate::math_api::vec3_of(&v)
                    .ok_or_else(|| mlua::Error::runtime(format!("anim:{name}: the position is a vec3")))?;
                let weight = anim_weight(w, name)?;
                let pos = Some([p.x as f32, p.y as f32, p.z as f32]);
                queue(&cmds, e, AnimCmd::Pose(bone_op(bone, None, pos, add, weight, name)?));
                Ok(())
            })?,
        )?;
    }
    {
        // anim:boneIndex(name) — the bone's number on this model, the same as
        // its place in node:bones(). Nil until the model has posed once.
        let poses = shared.bone_poses.clone();
        anim_methods.set(
            "boneIndex",
            lua.create_function(move |_, (this, name): (Table, String)| {
                let e: u32 = this.raw_get("__id")?;
                let Some(names) = poses.borrow().names(e) else { return Ok(None) };
                match names.iter().position(|n| *n == name) {
                    Some(i) => Ok(Some(i as i64 + 1)),
                    None => Err(mlua::Error::runtime(format!(
                        "anim:boneIndex: no bone \"{name}\" on this model{}",
                        crate::opts::near_miss_hint(&name, &names.iter().map(String::as_str).collect::<Vec<_>>())
                    ))),
                }
            })?,
        )?;
    }
    {
        // anim:setBones(bones, positions, rotations [, weight]) — many bones
        // in one call: `bones` lists numbers from boneIndex, `positions` is
        // flat x,y,z per bone and `rotations` flat yaw,pitch,roll per bone,
        // either nil to leave that channel alone.
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setBones",
            lua.create_function(
                move |_, (this, bones, pos, rot, w): (Table, Table, Option<Table>, Option<Table>, Option<f64>)| {
                    let e: u32 = this.raw_get("__id")?;
                    let weight = anim_weight(w, "setBones")?;
                    let n = bones.raw_len();
                    let mut ids = Vec::with_capacity(n);
                    for i in 1..=n {
                        let b: f64 = bones.raw_get(i)?;
                        if !(b >= 1.0 && b.fract() == 0.0) {
                            return Err(mlua::Error::runtime(format!(
                                "anim:setBones: bones[{i}] is {b}, not a number from anim:boneIndex"
                            )));
                        }
                        ids.push(b as u32 - 1);
                    }
                    let flat = |t: &Table, per: usize, what: &str| -> mlua::Result<Vec<f64>> {
                        if t.raw_len() != n * per {
                            return Err(mlua::Error::runtime(format!(
                                "anim:setBones: {what} holds {} numbers; {n} bones take {}",
                                t.raw_len(),
                                n * per
                            )));
                        }
                        (1..=n * per).map(|i| t.raw_get::<f64>(i)).collect()
                    };
                    let pos = match &pos {
                        Some(t) => Some(
                            flat(t, 3, "positions")?
                                .as_chunks::<3>()
                                .0
                                .iter()
                                .map(|c| [c[0] as f32, c[1] as f32, c[2] as f32])
                                .collect(),
                        ),
                        None => None,
                    };
                    let rot = match &rot {
                        Some(t) => Some(flat(t, 3, "rotations")?.as_chunks::<3>().0.iter().map(|c| euler(c[0], c[1], c[2])).collect()),
                        None => None,
                    };
                    queue(&cmds, e, AnimCmd::Pose(AnimPoseOp::Bones { bones: ids, rot, pos, add: false, weight }));
                    Ok(())
                },
            )?,
        )?;
    }
    {
        // anim:setSpringEnabled(chain, on) — one spring-bones chain off (it
        // follows its pose exactly, as hair under a helmet) or back on, from
        // its pose with no swing.
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setSpringEnabled",
            lua.create_function(move |_, (this, chain, on): (Table, String, bool)| {
                let e: u32 = this.raw_get("__id")?;
                queue(&cmds, e, AnimCmd::SpringEnabled { chain, on });
                Ok(())
            })?,
        )?;
    }
    {
        // anim:resetSprings([chain]) — start the chain (every chain with no
        // name) from its pose with no speed: after moving the model somewhere
        // new, so its hair does not whip across the jump.
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "resetSprings",
            lua.create_function(move |_, (this, chain): (Table, Option<String>)| {
                let e: u32 = this.raw_get("__id")?;
                queue(&cmds, e, AnimCmd::SpringReset(chain));
                Ok(())
            })?,
        )?;
    }
    {
        // anim:setSpringBones(path | nil) — this node's spring bones from a
        // .springs.ron file (a hairstyle's chains and colliders), swapped in
        // the next frame; nil goes back to the model's own default.
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setSpringBones",
            lua.create_function(move |_, (this, path): (Table, Option<String>)| {
                let e: u32 = this.raw_get("__id")?;
                queue(&cmds, e, AnimCmd::SpringSpec(path));
                Ok(())
            })?,
        )?;
    }
    {
        // anim:setSpringGravity(x, y, z) — the gravity its spring bones feel,
        // m/s², over the component's: a world's own.
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setSpringGravity",
            lua.create_function(move |_, (this, x, y, z): (Table, f32, f32, f32)| {
                let e: u32 = this.raw_get("__id")?;
                if !(x.is_finite() && y.is_finite() && z.is_finite()) {
                    return Err(mlua::Error::runtime("anim:setSpringGravity takes three finite numbers"));
                }
                queue(&cmds, e, AnimCmd::SpringGravity([x, y, z]));
                Ok(())
            })?,
        )?;
    }
    {
        // anim:holdPose(on) — keep the last pose a script wrote while a frame
        // writes none, instead of falling back to the animator's pose.
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "holdPose",
            lua.create_function(move |_, (this, on): (Table, bool)| {
                let e: u32 = this.raw_get("__id")?;
                queue(&cmds, e, AnimCmd::HoldPose(on));
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "reach",
            lua.create_function(move |_, (this, tip, target, opts): (Table, String, Value, Option<Table>)| {
                let e: u32 = this.raw_get("__id")?;
                let t = crate::math_api::vec3_of(&target)
                    .ok_or_else(|| mlua::Error::runtime("anim:reach: the target is a vec3 (world space)"))?;
                let (mut pole, mut weight, mut root, mut mid) = (None, 1.0, None, None);
                if let Some(o) = &opts {
                    crate::opts::check_keys(o, REACH_KEYS, "anim:reach")?;
                    if let Ok(v) = o.get::<Value>("pole")
                        && !v.is_nil()
                    {
                        let p = crate::math_api::vec3_of(&v)
                            .ok_or_else(|| mlua::Error::runtime("anim:reach: `pole` is a vec3 (world space)"))?;
                        pole = Some([p.x, p.y, p.z]);
                    }
                    weight = anim_weight(o.get::<Option<f64>>("weight")?, "reach")?;
                    root = o.get::<Option<String>>("root")?;
                    mid = o.get::<Option<String>>("mid")?;
                }
                queue(&cmds, e, AnimCmd::Pose(AnimPoseOp::Reach { root, mid, tip, target: [t.x, t.y, t.z], pole, weight }));
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "lookAt",
            lua.create_function(move |_, (this, bones, target, opts): (Table, Value, Value, Option<Table>)| {
                let e: u32 = this.raw_get("__id")?;
                let bones: Vec<String> = match bones {
                    Value::String(s) => vec![s.to_str()?.to_string()],
                    Value::Table(t) => t.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                    _ => return Err(mlua::Error::runtime("anim:lookAt: the bones are a name or a list of names, root-most first")),
                };
                if bones.is_empty() {
                    return Err(mlua::Error::runtime("anim:lookAt: name at least one bone"));
                }
                let t = crate::math_api::vec3_of(&target)
                    .ok_or_else(|| mlua::Error::runtime("anim:lookAt: the target is a vec3 (world space)"))?;
                let (mut weight, mut limit, mut axis) = (1.0, 75.0f32, None);
                if let Some(o) = &opts {
                    crate::opts::check_keys(o, LOOK_KEYS, "anim:lookAt")?;
                    weight = anim_weight(o.get::<Option<f64>>("weight")?, "lookAt")?;
                    if let Some(l) = o.get::<Option<f64>>("limit")? {
                        limit = l.clamp(0.0, 180.0) as f32;
                    }
                    if let Ok(v) = o.get::<Value>("axis")
                        && !v.is_nil()
                    {
                        let a = crate::math_api::vec3_of(&v)
                            .ok_or_else(|| mlua::Error::runtime("anim:lookAt: `axis` is a vec3"))?;
                        axis = Some([a.x as f32, a.y as f32, a.z as f32]);
                    }
                }
                queue(&cmds, e, AnimCmd::Pose(AnimPoseOp::LookAt { bones, target: [t.x, t.y, t.z], axis, limit_deg: limit, weight }));
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setParam",
            lua.create_function(move |_, (this, name, v): (Table, String, f64)| {
                let e: u32 = this.raw_get("__id")?;
                if !v.is_finite() {
                    return Err(mlua::Error::runtime("anim:setParam: the value is a finite number"));
                }
                queue(&cmds, e, AnimCmd::SetParam { name, value: v as f32 });
                Ok(())
            })?,
        )?;
    }
    {
        let (scene, poses, cmds) =
            (shared.scene.clone(), shared.bone_poses.clone(), shared.anim_commands.clone());
        anim_methods.set(
            "boneWorld",
            lua.create_function(move |lua, (this, name): (Table, String)| {
                let e: u32 = this.raw_get("__id")?;
                let node = new_node_handle(lua, e)?;
                bone_pose_values(lua, bone_world(&scene, &poses, &cmds, &node, &name, "boneWorld")?)
            })?,
        )?;
    }
    {
        let (scene, poses, cmds) =
            (shared.scene.clone(), shared.bone_poses.clone(), shared.anim_commands.clone());
        anim_methods.set(
            "boneDrawn",
            lua.create_function(move |lua, (this, name): (Table, String)| {
                let e: u32 = this.raw_get("__id")?;
                let node = new_node_handle(lua, e)?;
                bone_pose_values(lua, bone_drawn(&scene, &poses, &cmds, &node, &name)?)
            })?,
        )?;
    }
    Ok(())
}

/// `node:animator()` and the animation handle it returns.
fn node_animator_method(lua: &Lua, shared: &Shared, methods: &Table) -> mlua::Result<()> {
// node:animator() → the animation handle: play/stop/fade animation states on the
// node's AnimationController (or a rigged model's embedded clips). Setters queue
// into `anim_commands` (applied before the animators advance, same frame); getters
// read the `anim_info` mirror the editor feeds each frame.
{
    let anim_methods = lua.create_table()?;
    let queue = |cmds: &Rc<RefCell<Vec<(u32, AnimCmd)>>>, e: u32, c: AnimCmd| {
        cmds.borrow_mut().push((e, c));
    };
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "play",
            lua.create_function(
                move |_, (this, state, fade, layer): (Table, String, Option<f64>, Option<String>)| {
                    let e: u32 = this.raw_get("__id")?;
                    queue(&cmds, e, AnimCmd::Play {
                        state,
                        layer,
                        fade: fade.map(|f| f as f32),
                        restart: false,
                    });
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "restart",
            lua.create_function(
                move |_, (this, state, fade, layer): (Table, String, Option<f64>, Option<String>)| {
                    let e: u32 = this.raw_get("__id")?;
                    queue(&cmds, e, AnimCmd::Play {
                        state,
                        layer,
                        fade: fade.map(|f| f as f32),
                        restart: true,
                    });
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "crossfade",
            lua.create_function(
                move |_, (this, state, fade, layer): (Table, String, f64, Option<String>)| {
                    let e: u32 = this.raw_get("__id")?;
                    queue(&cmds, e, AnimCmd::Play {
                        state,
                        layer,
                        fade: Some(fade as f32),
                        restart: false,
                    });
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "stop",
            lua.create_function(
                move |_, (this, layer, fade): (Table, Option<String>, Option<f64>)| {
                    let e: u32 = this.raw_get("__id")?;
                    queue(&cmds, e, AnimCmd::Stop { layer, fade: fade.map(|f| f as f32) });
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setSpeed",
            lua.create_function(move |_, (this, s, layer): (Table, f64, Option<String>)| {
                let e: u32 = this.raw_get("__id")?;
                queue(&cmds, e, match layer {
                    Some(layer) => AnimCmd::SetLayerSpeed { layer, speed: s as f32 },
                    None => AnimCmd::SetSpeed(s as f32),
                });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setEnabled",
            lua.create_function(move |_, (this, on): (Table, bool)| {
                let e: u32 = this.raw_get("__id")?;
                queue(&cmds, e, AnimCmd::SetEnabled(on));
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setCulling",
            lua.create_function(move |_, (this, mode): (Table, String)| {
                let e: u32 = this.raw_get("__id")?;
                let m = match mode.as_str() {
                    "always" => crate::AnimCulling::Always,
                    "whenVisible" => crate::AnimCulling::WhenVisible,
                    "reduced" => crate::AnimCulling::Reduced,
                    other => {
                        return Err(mlua::Error::runtime(format!(
                            "anim:setCulling: '{other}' is not a culling mode — accepted: always, whenVisible, reduced"
                        )));
                    }
                };
                queue(&cmds, e, AnimCmd::SetCulling(m));
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "setLayerWeight",
            lua.create_function(move |_, (this, layer, w): (Table, String, f64)| {
                let e: u32 = this.raw_get("__id")?;
                queue(&cmds, e, AnimCmd::SetLayerWeight { layer, weight: w as f32 });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = shared.anim_commands.clone();
        anim_methods.set(
            "seek",
            lua.create_function(move |_, (this, t, layer): (Table, f64, Option<String>)| {
                let e: u32 = this.raw_get("__id")?;
                queue(&cmds, e, AnimCmd::Seek { t: t as f32, layer });
                Ok(())
            })?,
        )?;
    }
    install_anim_pose_methods(lua, shared, &anim_methods, queue)?;
    // The layer whose state "shows": the topmost active layer, else the base.
    fn showing(info: &AnimInfo) -> Option<&(String, Option<String>, f32, bool)> {
        info.layers.iter().rev().find(|(_, s, _, _)| s.is_some()).or(info.layers.first())
    }
    {
        let inf = shared.anim_info.clone();
        let f = lua.create_function(move |lua, (this, layer): (Table, Option<String>)| {
            let e: u32 = this.raw_get("__id")?;
            let info = inf.borrow();
            let Some(i) = info.get(&e) else { return Ok(Value::Nil) };
            let slot = match &layer {
                Some(l) => i.layers.iter().find(|(n, _, _, _)| n == l),
                None => showing(i),
            };
            Ok(match slot.and_then(|(_, s, _, _)| s.as_ref()) {
                Some(s) => Value::String(lua.create_string(s)?),
                None => Value::Nil,
            })
        })?;
        anim_methods.set("state", f.clone())?;
        anim_methods.set("current", f)?;
    }
    {
        let inf = shared.anim_info.clone();
        anim_methods.set(
            "time",
            lua.create_function(move |_, (this, layer): (Table, Option<String>)| {
                let e: u32 = this.raw_get("__id")?;
                let info = inf.borrow();
                let Some(i) = info.get(&e) else { return Ok(Value::Nil) };
                let slot = match &layer {
                    Some(l) => i.layers.iter().find(|(n, _, _, _)| n == l),
                    None => showing(i),
                };
                Ok(slot.map(|(_, _, t, _)| Value::Number(*t as f64)).unwrap_or(Value::Nil))
            })?,
        )?;
    }
    {
        let inf = shared.anim_info.clone();
        anim_methods.set(
            "finished",
            lua.create_function(move |_, (this, layer): (Table, Option<String>)| {
                let e: u32 = this.raw_get("__id")?;
                let info = inf.borrow();
                let Some(i) = info.get(&e) else { return Ok(Value::Boolean(false)) };
                let slot = match &layer {
                    Some(l) => i.layers.iter().find(|(n, _, _, _)| n == l),
                    None => showing(i),
                };
                Ok(Value::Boolean(slot.map(|(_, _, _, f)| *f).unwrap_or(false)))
            })?,
        )?;
    }
    {
        let inf = shared.anim_info.clone();
        anim_methods.set(
            "isPlaying",
            lua.create_function(move |_, (this, state): (Table, Option<String>)| {
                let e: u32 = this.raw_get("__id")?;
                let info = inf.borrow();
                let Some(i) = info.get(&e) else { return Ok(Value::Boolean(false)) };
                Ok(Value::Boolean(match &state {
                    Some(s) => i
                        .layers
                        .iter()
                        .any(|(_, cur, _, fin)| cur.as_deref() == Some(s) && !fin),
                    None => i.layers.iter().any(|(_, cur, _, _)| cur.is_some()),
                }))
            })?,
        )?;
    }
    {
        let inf = shared.anim_info.clone();
        anim_methods.set(
            "clips",
            lua.create_function(move |lua, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                let arr = lua.create_table()?;
                if let Some(i) = inf.borrow().get(&e) {
                    for (n, c) in i.clips.iter().enumerate() {
                        arr.set(n + 1, lua.create_string(&c.name)?)?;
                    }
                }
                Ok(arr)
            })?,
        )?;
    }
    // A clip's authored duration + events, read from the asset rather than from
    // playback — so a game can bake integer frame data once at load. Runtime event
    // dispatch is unchanged; these are read-only.
    //
    // A fighter cannot let clip events drive gameplay: they fire off float playback
    // time, stepped playback (`sample_fps`) quantises them to the step grid, clip
    // time and state frame disagree mid-crossfade, and a prediction replay
    // does not re-fire them. Baking at load sidesteps all four — every
    // machine loads the same `.anim.ron`, so the numbers are identical and constant.
    {
        let inf = shared.anim_info.clone();
        anim_methods.set(
            "duration",
            lua.create_function(move |_, (this, clip): (Table, String)| {
                let e: u32 = this.raw_get("__id")?;
                let info = inf.borrow();
                let Some(i) = info.get(&e) else { return Ok(Value::Nil) };
                Ok(i.clips
                    .iter()
                    .find(|c| c.name == clip)
                    .map(|c| Value::Number(c.duration as f64))
                    .unwrap_or(Value::Nil))
            })?,
        )?;
    }
    {
        let inf = shared.anim_info.clone();
        anim_methods.set(
            "events",
            lua.create_function(move |lua, (this, clip): (Table, String)| {
                let e: u32 = this.raw_get("__id")?;
                let info = inf.borrow();
                let Some(i) = info.get(&e) else { return Ok(Value::Nil) };
                // Unknown clip → nil, so `if anim:events(c) then` guards work; a
                // clip with no events → an empty array, which is a different answer.
                let Some(c) = i.clips.iter().find(|c| c.name == clip) else {
                    return Ok(Value::Nil);
                };
                let arr = lua.create_table()?;
                for (n, (t, func)) in c.events.iter().enumerate() {
                    let ev = lua.create_table()?;
                    ev.set("t", *t as f64)?;
                    ev.set("func", lua.create_string(func)?)?;
                    arr.set(n + 1, ev)?;
                }
                Ok(Value::Table(arr))
            })?,
        )?;
    }
    {
        let inf = shared.anim_info.clone();
        anim_methods.set(
            "layers",
            lua.create_function(move |lua, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                let arr = lua.create_table()?;
                if let Some(i) = inf.borrow().get(&e) {
                    for (n, (name, _, _, _)) in i.layers.iter().enumerate() {
                        arr.set(n + 1, lua.create_string(name)?)?;
                    }
                }
                Ok(arr)
            })?,
        )?;
    }
    // Method lookup goes through a function so a casing typo fails with a
    // fix instead of a bare nil-call: the animator API is camelCase
    // (`anim:isPlaying`), and a case-insensitive near-miss such as
    // `anim:IsPlaying(...)` errors with "did you mean 'isPlaying'?" rather than
    // "attempt to call a nil value (method 'IsPlaying')". Genuinely unknown keys still index to nil, so
    // feature probes (`if anim.someday then`) keep working.
    let anim_mt = lua.create_table()?;
    anim_mt.set(
        "__index",
        lua.create_function(move |_, (_this, key): (Table, Value)| {
            let Value::String(k) = &key else { return Ok(Value::Nil) };
            let name = k.to_string_lossy().to_string();
            let hit: Value = anim_methods.raw_get(name.as_str())?;
            if hit != Value::Nil {
                return Ok(hit);
            }
            for pair in anim_methods.pairs::<String, Value>() {
                let (known, _) = pair?;
                if known.eq_ignore_ascii_case(&name) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "animator has no method '{name}' — did you mean '{known}'? \
                         (animator methods are camelCase)"
                    )));
                }
            }
            Ok(Value::Nil)
        })?,
    )?;
    lua.set_named_registry_value("floptle_anim_mt", anim_mt)?;

    methods.set(
        "animator",
        lua.create_function(move |lua, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            let t = lua.create_table()?;
            t.raw_set("__id", e)?;
            if let Ok(mt) = lua.named_registry_value::<Table>("floptle_anim_mt") {
                t.set_metatable(Some(mt));
            }
            Ok(t)
        })?,
    )?;
}
    Ok(())
}

/// `node:particles()` and the particle handle it returns.
fn node_particles_method(lua: &Lua, shared: &Shared, methods: &Table) -> mlua::Result<()> {
// node:particles() → the particle-system handle: play / stop / restart the node's
// ParticleSystem effect, and read its live state. Setters queue into `vfx_commands`
// (applied before the effects advance, same frame); getters read the `vfx_info`
// mirror the editor feeds each frame.
{
    let vfx_methods = lua.create_table()?;
    for (name, cmd) in
        [("play", VfxCmd::Play), ("stop", VfxCmd::Stop), ("restart", VfxCmd::Restart)]
    {
        let cmds = shared.vfx_commands.clone();
        let cmd = cmd.clone();
        vfx_methods.set(
            name,
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                cmds.borrow_mut().push((e, cmd.clone()));
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = shared.vfx_commands.clone();
        vfx_methods.set(
            "setIntensity",
            lua.create_function(move |_, (this, i): (Table, f32)| {
                let e: u32 = this.raw_get("__id")?;
                cmds.borrow_mut().push((e, VfxCmd::Intensity(i)));
                Ok(())
            })?,
        )?;
    }
    {
        // ps:setTint(r, g, b [, a]) — or one colour: one dust effect matching
        // each world's ground.
        let cmds = shared.vfx_commands.clone();
        vfx_methods.set(
            "setTint",
            lua.create_function(move |_, (this, r, g, b, a): (Table, mlua::Value, Option<f32>, Option<f32>, Option<f32>)| {
                let e: u32 = this.raw_get("__id")?;
                let tint = match (r, g, b) {
                    (mlua::Value::Table(t), None, None) => read_color(&t)?,
                    (r, Some(g), Some(b)) => {
                        let r = match r {
                            mlua::Value::Number(n) => n as f32,
                            mlua::Value::Integer(i) => i as f32,
                            _ => return Err(mlua::Error::runtime("ps:setTint(r, g, b [, a]) or ps:setTint(color)")),
                        };
                        [r, g, b, a.unwrap_or(1.0)]
                    }
                    _ => return Err(mlua::Error::runtime("ps:setTint(r, g, b [, a]) or ps:setTint(color)")),
                };
                cmds.borrow_mut().push((e, VfxCmd::Tint(tint)));
                Ok(())
            })?,
        )?;
    }
    {
        // ps:setBeamEnd(x, y, z) — aim every Beam track of the node's effect at a
        // World-space point (the engine converts it to effect-local, so the beam
        // tracks the target as the emitter moves/rotates).
        let cmds = shared.vfx_commands.clone();
        vfx_methods.set(
            "setBeamEnd",
            lua.create_function(move |_, (this, x, y, z): (Table, f64, f64, f64)| {
                let e: u32 = this.raw_get("__id")?;
                cmds.borrow_mut().push((e, VfxCmd::SetBeamEnd([x, y, z])));
                Ok(())
            })?,
        )?;
    }
    {
        // ps:setBeamControl(x, y, z) — bow every Beam track of the node's effect
        // toward a World-space point: the ribbon curves from the origin to its
        // end, pulled toward it (a rope's sag, a tether's bow). No point puts
        // each track back to its authored control point, or straight.
        let cmds = shared.vfx_commands.clone();
        vfx_methods.set(
            "setBeamControl",
            lua.create_function(move |_, (this, rest): (Table, mlua::MultiValue)| {
                let e: u32 = this.raw_get("__id")?;
                let a: Vec<Value> = rest.into_iter().collect();
                let num = |v: Option<&Value>| match v {
                    Some(Value::Number(n)) => Some(*n),
                    Some(Value::Integer(i)) => Some(*i as f64),
                    _ => None,
                };
                let at = match a.first() {
                    None | Some(Value::Nil) => None,
                    Some(v) => match (num(Some(v)), num(a.get(1)), num(a.get(2))) {
                        (Some(x), Some(y), Some(z)) => Some([x, y, z]),
                        _ => Some(crate::vec3_of(v).map(|p| p.to_array()).ok_or_else(|| {
                            mlua::Error::runtime("ps:setBeamControl(x, y, z), ps:setBeamControl(vec3) or ps:setBeamControl()")
                        })?),
                    },
                };
                cmds.borrow_mut().push((e, VfxCmd::SetBeamControl(at)));
                Ok(())
            })?,
        )?;
    }
    {
        // ps:setVolume(v) — how big the space the effect fills is, as a
        // multiple of its authored emission shape. Particle size, count and
        // brightness stay as authored, so one mark fits a tuft or a tree.
        let cmds = shared.vfx_commands.clone();
        vfx_methods.set(
            "setVolume",
            lua.create_function(move |_, (this, v): (Table, f64)| {
                let e: u32 = this.raw_get("__id")?;
                if !(v >= 0.0 && v.is_finite()) {
                    return Err(mlua::Error::runtime(format!("ps:setVolume(v): v must be 0 or more, got {v}")));
                }
                cmds.borrow_mut().push((e, VfxCmd::Volume(v.min(1.0e4) as f32)));
                Ok(())
            })?,
        )?;
    }
    {
        let inf = shared.vfx_info.clone();
        vfx_methods.set(
            "isPlaying",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                Ok(Value::Boolean(inf.borrow().get(&e).map(|i| i.playing).unwrap_or(false)))
            })?,
        )?;
    }
    {
        let inf = shared.vfx_info.clone();
        vfx_methods.set(
            "alive",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                Ok(Value::Number(inf.borrow().get(&e).map(|i| i.alive as f64).unwrap_or(0.0)))
            })?,
        )?;
    }
    {
        let inf = shared.vfx_info.clone();
        vfx_methods.set(
            "asset",
            lua.create_function(move |lua, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                match inf.borrow().get(&e) {
                    Some(i) => Ok(Value::String(lua.create_string(&i.asset)?)),
                    None => Ok(Value::Nil),
                }
            })?,
        )?;
    }
    let vfx_mt = lua.create_table()?;
    vfx_mt.set("__index", vfx_methods)?;
    lua.set_named_registry_value("floptle_vfx_mt", vfx_mt)?;

    methods.set(
        "particles",
        lua.create_function(move |lua, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            let t = lua.create_table()?;
            t.raw_set("__id", e)?;
            if let Ok(mt) = lua.named_registry_value::<Table>("floptle_vfx_mt") {
                t.set_metatable(Some(mt));
            }
            Ok(t)
        })?,
    )?;

    // node:setShaderParam(name, x, y?, z?, w?) — drive a `.flsl` uniform
    // from a script every tick (a uniform write on the GPU, never a
    // recompile). Works on a mesh Material's shader AND on a UI element's
    // `stage ui` shader — instruments like the navball live on this.
    //
    // node:setShaderParam(name, { … }) — fill a uniform array
    // (`uniform bodies: vec4[8]`) of the node's surface shader or of a
    // screen shader in one call: a list of numbers for a `float[n]`, a list
    // of `{x, y, z, w}` lists for a vector one.
    {
        let sets = shared.shader_param_sets.clone();
        let arrays = shared.shader_array_sets.clone();
        methods.set(
            "setShaderParam",
            lua.create_function(
                move |_,
                      (this, name, x, y, z, w): (
                    Table,
                    String,
                    mlua::Value,
                    Option<f32>,
                    Option<f32>,
                    Option<f32>,
                )| {
                    let e: u32 = this.raw_get("__id")?;
                    let x = match x {
                        mlua::Value::Number(n) => n as f32,
                        mlua::Value::Integer(n) => n as f32,
                        mlua::Value::Table(list) => {
                            arrays.borrow_mut().push((e, None, name, shader_array_values(&list)?));
                            return Ok(());
                        }
                        other => {
                            return Err(mlua::Error::RuntimeError(format!(
                                "node:setShaderParam(name, x, y?, z?, w?): x is a number, or a list to fill \
                                 a uniform array (got {})",
                                other.type_name()
                            )));
                        }
                    };
                    sets.borrow_mut().push((
                        e,
                        None,
                        name,
                        [x, y.unwrap_or(0.0), z.unwrap_or(0.0), w.unwrap_or(0.0)],
                    ));
                    Ok(())
                },
            )?,
        )?;
    }

    // node:setShaderTexture(slot, ref) — point one of a `.flsl` shader's
    // declared texture slots at a different image, at runtime.
    //
    // `ref` is a project-relative path ("textures/rust.png"), an `rt:` render
    // target ("rt:securityCam" — what another camera is looking at, live), or
    // "" to clear the slot back to nothing.
    //
    // The slot name is the one the shader declares (`texture ramp` → "ramp"),
    // so a script names what the artist named, not an index that shifts the
    // moment a slot is added.
    {
        let sets = shared.shader_texture_sets.clone();
        methods.set(
            "setShaderTexture",
            lua.create_function(move |_, (this, slot, path): (Table, String, String)| {
                let e: u32 = this.raw_get("__id")?;
                if slot.trim().is_empty() {
                    return Err(mlua::Error::RuntimeError(
                        "node:setShaderTexture(slot, ref) — slot is the name the shader \
                         declares, e.g. \"ramp\" for `texture ramp`"
                            .into(),
                    ));
                }
                sets.borrow_mut().push((e, None, slot, path));
                Ok(())
            })?,
        )?;
    }

    // node:setScreenShader(name, on) — switch one of the PostProcess node's
    // screen shaders on or off.
    //
    // `name` is the shader's file name without the extension ("inkOutline"),
    // which is what the Inspector lists and what the author is looking at.
    // Empty means every pass on the node — the whole authored look, off.
    //
    // The pass and its knobs stay in the scene, so this is a switch and not
    // a deletion: turn the outline on for a boss fight and off again after.
    {
        let toggles = shared.screen_shader_toggles.clone();
        methods.set(
            "setScreenShader",
            lua.create_function(move |_, (this, name, on): (Table, String, bool)| {
                let e: u32 = this.raw_get("__id")?;
                toggles.borrow_mut().push((e, name, on));
                Ok(())
            })?,
        )?;
    }
}
    Ok(())
}

/// Orientation, local ↔ world conversion and movement.
fn node_motion_methods(lua: &Lua, shared: &Shared, methods: &Table) -> mlua::Result<()> {

// ---- orientation, local ↔ world, movement ---------------------------------------
//
// The half of the API every script would otherwise write out longhand:
// `atan2` with two minus signs, a four-line project-onto-plane, and an
// inverse-parent-transform nobody wants to derive. Each one names the
// intent, so it cannot get the sign wrong.
//
// They all go through the handle's own `__index`/`__newindex` (`this.get` /
// `this.set`, never `raw_*`), so the own-node-vs-mirror rule, the body
// teleport queue and the read-your-writes behaviour stay in ONE place.
{
    // node:lookAt(target [, up]) — point at a node handle or a world point.
    // Sets yaw + pitch; roll only when you pass an `up` (and then it is
    // whatever puts that up over the node's head — a level horizon on a
    // planet, in one call instead of twenty lines of undo-yaw-then-pitch).
    //
    // World space on both ends: the node's own world position against the
    // target's. The direction (and `up`) is then turned into the parent's
    // frame, because yaw/pitch/roll are local — so a node under a rotated
    // parent still ends up facing the world target.
    let scene = shared.scene.clone();
    methods.set(
        "lookAt",
        lua.create_function(move |_, (this, target, up): (Table, Value, Option<Value>)| {
            let e: u32 = this.raw_get("__id")?;
            // A node handle aims at where it world is; a bare vec3 is taken
            // as the world point it plainly is.
            let (t, here, to_parent) = {
                let s = scene.borrow();
                let Some(t) = world_pos_of_value(&s, &target) else {
                    return Err(mlua::Error::RuntimeError(
                        "node:lookAt(target [, up]) — target is a node or a vec3".into(),
                    ));
                };
                (t, world_transform_of_handle(&s, &this, e).translation, parent_rotation_inverse(&s, e))
            };
            let up = match up {
                Some(u) => Some(crate::math_api::vec3_of(&u).ok_or_else(|| {
                    mlua::Error::RuntimeError("node:lookAt's up is a vec3".into())
                })?),
                None => None,
            };
            let (yaw, pitch, roll) =
                crate::math_api::look_rotation(to_parent * (t - here), up.map(|u| to_parent * u));
            this.set("yaw", yaw)?;
            this.set("pitch", pitch)?;
            if up.is_some() {
                this.set("roll", roll)?;
            }
            Ok(())
        })?,
    )?;
}
{
    // node:setAngles(yaw, pitch, roll) — all three at once, composed exactly
    // as given. A node stores a rotation, not three numbers, so writing the
    // fields one by one re-reads the other two in canonical form (pitch
    // within ±90°) between writes, and a valid triple outside that range
    // lands as a different rotation.
    let scene = shared.scene.clone();
    methods.set(
        "setAngles",
        lua.create_function(move |_, (this, yaw, pitch, roll): (Table, f64, f64, f64)| {
            let e: u32 = this.raw_get("__id")?;
            write_rotation(&this, &mut scene.borrow_mut(), e, RotationWrite::Angles(yaw, pitch, roll))
        })?,
    )?;
}
{
    // node:setUp(up [, forward]) — turn the node so its +Y lies along a
    // world direction: standing something on a surface normal anywhere on a
    // planet, the lower half included, with no Euler angles in sight. With a
    // `forward` its −Z faces that way as nearly as the up allows; without
    // one it tips the shortest way from where it points now, so its heading
    // is kept.
    let scene = shared.scene.clone();
    methods.set(
        "setUp",
        lua.create_function(move |_, (this, up, forward): (Table, Value, Option<Value>)| {
            let e: u32 = this.raw_get("__id")?;
            let vec = |v: &Value, what: &str| {
                crate::math_api::vec3_of(v)
                    .filter(|v| v.length_squared() > 1e-24 && v.is_finite())
                    .ok_or_else(|| mlua::Error::RuntimeError(format!("node:setUp's {what} is a non-zero vec3")))
            };
            let up = vec(&up, "up")?;
            let forward = match &forward {
                Some(Value::Nil) | None => None,
                Some(f) => Some(vec(f, "forward")?),
            };
            let mut s = scene.borrow_mut();
            let to_parent = parent_rotation_inverse(&s, e);
            let current = local_rotation_of_handle(&s, &this, e).as_dquat();
            let q = up_rotation(to_parent * up, forward.map(|f| to_parent * f), current);
            write_rotation(&this, &mut s, e, RotationWrite::Quat(q.as_quat()))
        })?,
    )?;
}
{
    // node:turnTowards(target, maxRadians) — the shortest-arc step toward
    // facing something, capped. Pass `rate * dt` and the turn is
    // frame-rate independent; the ±π seam is handled (`math.approachAngle`),
    // which is where every hand-written version went the long way round.
    // The target may be a node, a world point, or a direction vector.
    let scene = shared.scene.clone();
    methods.set(
        "turnTowards",
        lua.create_function(move |_, (this, target, max): (Table, Value, f64)| {
            let e: u32 = this.raw_get("__id")?;
            // A node handle or a point is somewhere to face; a short vector
            // that isn't a position would be ambiguous, so the rule is
            // simple and stated: handles resolve to their world position,
            // everything else is taken as a direction.
            let dir = match &target {
                Value::Table(tt) if tt.raw_get::<u32>("__id").is_ok() => {
                    let s = scene.borrow();
                    world_pos_of_value(&s, &target).unwrap_or_default()
                        - world_transform_of_handle(&s, &this, e).translation
                }
                _ => crate::math_api::vec3_of(&target).ok_or_else(|| {
                    mlua::Error::RuntimeError(
                        "node:turnTowards(target, maxRadians) — target is a node, a world \
                         point or a direction"
                            .into(),
                    )
                })?,
            };
            if dir.length_squared() < 1e-18 {
                return Ok(()); // nowhere to turn: leave the facing alone
            }
            // Yaw and pitch are local, so a world direction is turned into the
            // parent's frame first, as `lookAt` does.
            let dir = parent_rotation_inverse(&scene.borrow(), e) * dir;
            let step = |cur: f64, want: f64| -> f64 {
                let d = wrap_pi_f64(want - cur);
                if d.abs() <= max.abs() { want } else { cur + d.signum() * max.abs() }
            };
            let yaw: f64 = this.get("yaw").unwrap_or(0.0);
            let pitch: f64 = this.get("pitch").unwrap_or(0.0);
            this.set("yaw", step(yaw, crate::math_api::yaw_of(dir)))?;
            this.set("pitch", step(pitch, crate::math_api::pitch_of(dir)))?;
            Ok(())
        })?,
    )?;
}
{
    // node:toWorld(v) / node:toLocal(v) — a point through this node's own
    // frame (its position, rotation AND scale, composed up the parent
    // chain). "Where is the muzzle?" is `gun:toWorld(vec3(0, 0, -1.2))`.
    let scene = shared.scene.clone();
    let f = lua.create_function(move |lua, (this, v, to_local): (Table, Value, bool)| {
        let e: u32 = this.raw_get("__id")?;
        let Some(v) = crate::math_api::vec3_of(&v) else {
            return Err(mlua::Error::RuntimeError(
                "node:toWorld/toLocal take a vec3 (or anything with x/y/z)".into(),
            ));
        };
        let w = world_transform_of_handle(&scene.borrow(), &this, e);
        let p = if to_local {
            w.inv_mul(&floptle_core::Transform::from_translation(v)).translation
        } else {
            w.mul_transform(&floptle_core::Transform::from_translation(v)).translation
        };
        crate::math_api::LuaVec3(p).into_lua(lua)
    })?;
    let to_world = f.clone();
    methods.set(
        "toWorld",
        lua.create_function(move |_, (this, v): (Table, Value)| {
            to_world.call::<Value>((this, v, false))
        })?,
    )?;
    methods.set(
        "toLocal",
        lua.create_function(move |_, (this, v): (Table, Value)| {
            f.call::<Value>((this, v, true))
        })?,
    )?;
}
{
    // node:setWorldPos(v) — put a node at a world point without deriving the
    // parent inverse by hand. Through `Transform::inv_mul`, the componentwise
    // TRS inverse: a matrix decomposition attributes a mirrored parent's
    // negative determinant to X regardless of which axis is actually
    // flipped, so a child of a mirrored character would land off by a
    // reflection.
    let scene = shared.scene.clone();
    methods.set(
        "setWorldPos",
        lua.create_function(move |_, (this, v): (Table, Value)| {
            let e: u32 = this.raw_get("__id")?;
            let Some(v) = crate::math_api::vec3_of(&v) else {
                return Err(mlua::Error::RuntimeError(
                    "node:setWorldPos takes a vec3 (or anything with x/y/z)".into(),
                ));
            };
            let local = parent_world_of(&scene.borrow(), e)
                .inv_mul(&floptle_core::Transform::from_translation(v))
                .translation;
            this.set("pos", crate::math_api::LuaVec3(local))?;
            Ok(())
        })?,
    )?;
}
{
    // node:worldForward() / worldRight() / worldUp() — the node's axes after
    // the parent chain. `node.forward` is the local one: a gun barrel
    // parented to an arm points where the ARM says, not where the gun's own
    // rotation says, and shooting along the local forward misses.
    let scene = shared.scene.clone();
    for (name, axis) in
        [("worldForward", Vec3::NEG_Z), ("worldRight", Vec3::X), ("worldUp", Vec3::Y)]
    {
        let scene = scene.clone();
        methods.set(
            name,
            lua.create_function(move |lua, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                // Through the handle, so a turn this hook made is in it.
                let r = world_transform_of_handle(&scene.borrow(), &this, e).rotation * axis;
                crate::math_api::LuaVec3(
                    glam::DVec3::new(r.x as f64, r.y as f64, r.z as f64),
                ).into_lua(lua)
            })?,
        )?;
    }
}
{
    // node:distanceTo(other) and node:distanceFlat(other [, up]) — measured
    // in world space, because that is the answer people mean. `distance(a,
    // b)` compares local positions, which reads correctly right up until one
    // of the two is parented and then quietly answers about the wrong frame.
    // `distanceFlat` drops the component along `up` (default +Y): the "have
    // I arrived?" test for anything that walks on ground it doesn't control
    // the height of.
    let scene = shared.scene.clone();
    let f = lua.create_function(
        move |_, (this, other, up, flat): (Table, Value, Option<Value>, bool)| {
            let e: u32 = this.raw_get("__id")?;
            let s = scene.borrow();
            let a = world_transform_of_handle(&s, &this, e).translation;
            let b = world_pos_of_value(&s, &other).ok_or_else(|| {
                mlua::Error::RuntimeError("node:distanceTo takes a node or a vec3".into())
            })?;
            let d = b - a;
            if !flat {
                return Ok(d.length());
            }
            let up = match up {
                Some(u) => crate::math_api::vec3_of(&u)
                    .and_then(|u| u.try_normalize())
                    .unwrap_or(glam::DVec3::Y),
                None => glam::DVec3::Y,
            };
            Ok((d - up * d.dot(up)).length())
        },
    )?;
    let plain = f.clone();
    methods.set(
        "distanceTo",
        lua.create_function(move |_, (this, other): (Table, Value)| {
            plain.call::<f64>((this, other, Value::Nil, false))
        })?,
    )?;
    methods.set(
        "distanceFlat",
        lua.create_function(move |_, (this, other, up): (Table, Value, Value)| {
            f.call::<f64>((this, other, up, true))
        })?,
    )?;
}
{
    // node:moveTowards(target, maxDelta) — walk toward a world point at a
    // speed, never overshooting it. Pass `speed * dt`. Returns true once it
    // has arrived, so `if node:moveTowards(goal, s * dt) then ... end` is the
    // whole patrol step. World-space and placed with setWorldPos, so a node
    // under a container arrives where you actually pointed.
    let scene = shared.scene.clone();
    methods.set(
        "moveTowards",
        lua.create_function(move |_, (this, target, max): (Table, Value, f64)| {
            let e: u32 = this.raw_get("__id")?;
            let (here, goal, parent) = {
                let s = scene.borrow();
                let goal = world_pos_of_value(&s, &target).ok_or_else(|| {
                    mlua::Error::RuntimeError(
                        "node:moveTowards(target, maxDelta) — target is a node or a vec3"
                            .into(),
                    )
                })?;
                (
                    world_transform_of_handle(&s, &this, e).translation,
                    goal,
                    parent_world_of(&s, e),
                )
            };
            let next = crate::math_api::towards(here, goal, max);
            let local = parent
                .inv_mul(&floptle_core::Transform::from_translation(next))
                .translation;
            this.set("pos", crate::math_api::LuaVec3(local))?;
            Ok((next - goal).length() < 1e-9)
        })?,
    )?;
}

    Ok(())
}

/// The node methods table, in the registry as `floptle_node_methods`.
fn install_node_methods(lua: &Lua, shared: &Shared) -> mlua::Result<()> {
    let methods = lua.create_table()?;
    node_lookup_methods(lua, shared, &methods)?;
    node_construction_methods(lua, shared, &methods)?;
    node_tag_methods(lua, shared, &methods)?;
    node_animator_method(lua, shared, &methods)?;
    node_particles_method(lua, shared, &methods)?;
    node_motion_methods(lua, shared, &methods)?;
    node_bone_methods(lua, shared, &methods)?;
    lua.set_named_registry_value("floptle_node_methods", methods)?;
    Ok(())
}

/// A bone's world transform on an animated skeleton: the node's world
/// transform composed with the bone's model-space pose — the frame a
/// bone-attached node is placed in, so a read here and a marker node attached
/// to the same bone agree.
///
/// Pose writes this node's scripts queued since the pose was made (`setBonePos`,
/// `reach`, …) are applied before answering, so a script reads back the bone it
/// just moved, where the frame will draw it.
fn bone_world(
    scene: &Rc<RefCell<crate::SceneMirror>>,
    poses: &Rc<RefCell<crate::BonePoses>>,
    cmds: &Rc<RefCell<Vec<(u32, AnimCmd)>>>,
    this: &Table,
    name: &str,
    call: &str,
) -> mlua::Result<Option<floptle_core::Transform>> {
    let e: u32 = this.raw_get("__id")?;
    let ops: Vec<crate::AnimPoseOp> = cmds
        .borrow()
        .iter()
        .filter_map(|(id, c)| match c {
            AnimCmd::Pose(op) if *id == e => Some(op.clone()),
            _ => None,
        })
        .collect();
    let s = scene.borrow();
    let world = world_transform_of_handle(&s, this, e);
    let posed = poses.borrow().bone_posed(e, name, &ops, world.world_matrix());
    let model = match posed {
        Ok(Some(m)) => m,
        Ok(None) => return Ok(None),
        Err(names) => {
            return Err(mlua::Error::runtime(format!(
                "node:{call}: no bone \"{name}\" on this model — node:bones() lists them ({})",
                crate::opts::near_miss_hint(name, &names.iter().map(String::as_str).collect::<Vec<_>>())
            )));
        }
    };
    Ok(Some(world.mul_transform(&floptle_core::Transform::from_matrix(model.as_dmat4()))))
}

/// `anim:boneWorld` / `anim:boneDrawn`'s answer: the position, then yaw,
/// pitch and roll; nothing for a node without a posed skeleton.
fn bone_pose_values(lua: &Lua, w: Option<floptle_core::Transform>) -> mlua::Result<mlua::MultiValue> {
    Ok(match w {
        Some(w) => {
            let (y, p, r) = w.rotation.to_euler(EulerRot::YXZ);
            mlua::MultiValue::from_vec(vec![
                crate::math_api::LuaVec3(w.translation).into_lua(lua)?,
                Value::Number(y as f64),
                Value::Number(p as f64),
                Value::Number(r as f64),
            ])
        }
        None => mlua::MultiValue::new(),
    })
}

/// A bone where the last frame drew it, spring bones swung in
/// (`anim:boneDrawn`): that frame's drawn pose, placed by the node's world
/// transform now. Springs step after `lateUpdate`, so every script read in
/// a frame sees the previous frame's picture. A rig with no springs, or one nothing has drawn yet,
/// answers with [`bone_world`] — the pose that is drawn when no spring
/// moves it — refusals included.
fn bone_drawn(
    scene: &Rc<RefCell<crate::SceneMirror>>,
    poses: &Rc<RefCell<crate::BonePoses>>,
    cmds: &Rc<RefCell<Vec<(u32, AnimCmd)>>>,
    this: &Table,
    name: &str,
) -> mlua::Result<Option<floptle_core::Transform>> {
    let e: u32 = this.raw_get("__id")?;
    let Some(model) = poses.borrow().bone_drawn(e, name) else {
        return bone_world(scene, poses, cmds, this, name, "boneDrawn");
    };
    let s = scene.borrow();
    let world = world_transform_of_handle(&s, this, e);
    Ok(Some(world.mul_transform(&floptle_core::Transform::from_matrix(model.as_dmat4()))))
}

/// `node:bonePos(name)`, `node:boneRot(name)`, `node:bones()` — where an
/// animated skeleton's bones are this frame, without a marker node per bone.
fn node_bone_methods(lua: &Lua, shared: &Shared, methods: &Table) -> mlua::Result<()> {
    let (scene, poses, cmds) =
        (shared.scene.clone(), shared.bone_poses.clone(), shared.anim_commands.clone());
    methods.set(
        "bonePos",
        lua.create_function(move |lua, (this, name): (Table, String)| {
            Ok(match bone_world(&scene, &poses, &cmds, &this, &name, "bonePos")? {
                Some(w) => crate::math_api::LuaVec3(w.translation).into_lua(lua)?,
                None => Value::Nil,
            })
        })?,
    )?;
    let (scene, poses, cmds) =
        (shared.scene.clone(), shared.bone_poses.clone(), shared.anim_commands.clone());
    methods.set(
        "boneRot",
        lua.create_function(move |_, (this, name): (Table, String)| {
            Ok(match bone_world(&scene, &poses, &cmds, &this, &name, "boneRot")? {
                Some(w) => {
                    let (y, p, r) = w.rotation.to_euler(EulerRot::YXZ);
                    (Some(y as f64), Some(p as f64), Some(r as f64))
                }
                None => (None, None, None),
            })
        })?,
    )?;
    let poses = shared.bone_poses.clone();
    methods.set(
        "bones",
        lua.create_function(move |lua, this: Table| {
            let e: u32 = this.raw_get("__id")?;
            let Some(names) = poses.borrow().names(e) else { return Ok(Value::Nil) };
            Ok(Value::Table(lua.create_sequence_from(names.iter().cloned())?))
        })?,
    )?;
    Ok(())
}

/// The elements of a uniform array as a script hands them to
/// `node:setShaderParam(name, { … })`: each a number (a `float[n]` element)
/// or a list of up to four (`{x, y, z, w}`); lanes left out are zero.
fn shader_array_values(list: &Table) -> mlua::Result<Vec<[f32; 4]>> {
    let n = list.raw_len();
    let mut out = Vec::with_capacity(n);
    for i in 1..=n {
        let v = match list.raw_get::<mlua::Value>(i)? {
            mlua::Value::Number(x) => [x as f32, 0.0, 0.0, 0.0],
            mlua::Value::Integer(x) => [x as f32, 0.0, 0.0, 0.0],
            mlua::Value::Table(t) => {
                let mut v = [0.0f32; 4];
                for (lane, slot) in v.iter_mut().enumerate() {
                    *slot = t.raw_get::<Option<f32>>(lane + 1)?.unwrap_or(0.0);
                }
                v
            }
            other => {
                return Err(mlua::Error::RuntimeError(format!(
                    "node:setShaderParam(name, list): element {i} is a {}; each element is a number or a \
                     list of up to four numbers",
                    other.type_name()
                )));
            }
        };
        out.push(v);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use floptle_core::Material;

    /// the 2D base light is a value a script can read, write,
    /// and — the half that is easy to leave out — read back *first* so it can
    /// restore what it dimmed.
    ///
    /// The case that made it a card is a quality governor: it parks every light
    /// at `intensity = 0` on a weak machine, which with a base at 0.4 leaves a
    /// permanently dark room and nothing left to light it. Putting the base back
    /// is one line, and there was nowhere to write it.
    #[test]
    fn the_2d_base_light_reads_back_and_writes_through() {
        let mut world = World::default();
        let e = world.spawn();
        world.insert(e, floptle_core::Light { ambient_2d: [0.4, 0.38, 0.5], ..Default::default() });

        // Read: the scene's authored value, not a constant the script had to know.
        let mirror = mirror_components(&world, e);
        let light = mirror.get("Light").expect("the Lighting node mirrors a Light");
        assert_eq!(light.get("ambient2dR").copied(), Some(0.4f32 as f64));
        assert_eq!(light.get("ambient2dG").copied(), Some(0.38f32 as f64));
        assert_eq!(light.get("ambient2dB").copied(), Some(0.5f32 as f64));
        let authored = [light["ambient2dR"], light["ambient2dG"], light["ambient2dB"]];

        // Write: the governor's "put the room back".
        for (f, v) in [("ambient2dR", 1.0), ("ambient2dG", 1.0), ("ambient2dB", 1.0)] {
            apply_component_field(&mut world, e, "Light", f, v);
        }
        assert_eq!(world.get::<floptle_core::Light>(e).unwrap().ambient_2d, [1.0, 1.0, 1.0]);

        // …and back to what the scene said, from the value it read first.
        for (f, v) in [("ambient2dR", authored[0]), ("ambient2dG", authored[1]), ("ambient2dB", authored[2])] {
            apply_component_field(&mut world, e, "Light", f, v);
        }
        assert_eq!(world.get::<floptle_core::Light>(e).unwrap().ambient_2d, [0.4, 0.38, 0.5]);
    }

    /// The rest of the node came along in the same arm, so it has to actually
    /// work — a day cycle writes `direction*`, a weather system writes the fog
    /// set, and a boolean has to survive the round trip through an `f64`.
    #[test]
    fn the_lighting_nodes_other_fields_write_through_too() {
        let mut world = World::default();
        let e = world.spawn();
        world.insert(e, floptle_core::Light::default());
        for (f, v) in [
            ("directionY", -1.0),
            ("intensity", 2.5),
            ("fog", 1.0),
            ("fogEnd", 900.0),
            ("shadowQuantize", 4.0),
        ] {
            apply_component_field(&mut world, e, "Light", f, v);
        }
        let l = world.get::<floptle_core::Light>(e).unwrap();
        assert_eq!(l.direction[1], -1.0);
        assert_eq!(l.intensity, 2.5);
        assert!(l.fog);
        assert_eq!(l.fog_end, 900.0);
        assert_eq!(l.shadow_quantize, 4);
        // A bool reads back as 1/0 and is declared a bool, so the handle's
        // `= true` / `= false` spelling works rather than storing 1.0.
        assert_eq!(mirror_components(&world, e)["Light"]["fog"], 1.0);
        assert!(is_bool_field("Light", "fog"));
        assert!(!is_bool_field("Light", "fogEnd"));

        // A count must not wrap when a script hands it a negative.
        apply_component_field(&mut world, e, "Light", "shadowQuantize", -3.0);
        assert_eq!(world.get::<floptle_core::Light>(e).unwrap().shadow_quantize, 0);
    }

    /// `-1` means empty, and so does every other negative, and so does `nil`.
    ///
    /// The bug this pins was not that the engine lacked an empty value — it was
    /// that the only one it had was a Rust constant Lua could not name, so the
    /// universal convention (`-1`) hit the `u32` conversion and raised, inside a
    /// `createNode` callback, taking the rest of the callback with it. A game
    /// shipped a level with two-thirds of its walls missing because of it.
    #[test]
    fn a_negative_tilemap_cell_is_the_empty_square() {
        for n in [-1, -2, -999, mlua::Integer::MIN] {
            assert_eq!(
                tile_cell(&Value::Integer(n)).unwrap(),
                floptle_core::EMPTY_TILE,
                "{n} should mean empty, the way it does in Tiled, Godot and LDtk"
            );
        }
        // A nil hole has always meant empty in the `data` list; `set` and `fill`
        // agree with it now.
        assert_eq!(tile_cell(&Value::Nil).unwrap(), floptle_core::EMPTY_TILE);
        // And the constant the editor's autocomplete has always named round-trips.
        //
        // As a `Number`: `EMPTY_TILE` is `u32::MAX`, which is past
        // what a Lua integer holds under Luau, so that is the shape the value
        // actually arrives in there — and `u32::MAX as i32` is `-1`, which would
        // have let this pass for entirely the wrong reason.
        assert_eq!(
            tile_cell(&Value::Number(f64::from(floptle_core::EMPTY_TILE))).unwrap(),
            floptle_core::EMPTY_TILE
        );
    }

    /// Ordinary cells pass through untouched, including the whole-valued floats
    /// LuaJIT hands back from arithmetic like `gx * 2`.
    #[test]
    fn a_real_tilemap_cell_survives_the_conversion() {
        assert_eq!(tile_cell(&Value::Integer(0)).unwrap(), 0);
        assert_eq!(tile_cell(&Value::Integer(37)).unwrap(), 37);
        assert_eq!(tile_cell(&Value::Number(12.0)).unwrap(), 12);
    }

    /// A cell that is neither a tile nor an empty marker refuses, and the error
    /// names the value and the accepted range — the 0082 shape. Truncating a
    /// float would paint a neighbouring tile and say nothing.
    #[test]
    fn a_nonsense_tilemap_cell_names_what_it_wanted() {
        let err = tile_cell(&Value::Number(2.5)).unwrap_err().to_string();
        assert!(err.contains("accepted"), "no accepted-values list in: {err}");
        let err = tile_cell(&Value::Boolean(true)).unwrap_err().to_string();
        assert!(err.contains("boolean"), "the type it got is not named in: {err}");
        assert!(err.contains("accepted"), "no accepted-values list in: {err}");
        // Past the top of a u32 is out of range, not a wrap to a low tile — and
        // not a saturation to one either, which is what a 32-bit Lua integer
        // would do with it. 2^33 as a `Number` is what a script produces on
        // either VM.
        assert!(tile_cell(&Value::Number(8589934592.0)).is_err());
        // The last value that is still a tile, and the first that is not.
        assert_eq!(tile_cell(&Value::Number(4294967294.0)).unwrap(), u32::MAX - 1);
        assert!(tile_cell(&Value::Number(4294967296.0)).is_err());
    }

    /// A material's spritesheet frame is reachable from a script the same way a UI
    /// image's is: `getcomponent("Material").cell = n`. That means both halves —
    /// the mirror (which is also what makes the field animatable and what
    /// `getcomponent` gates presence on) and the write-back.
    #[test]
    fn a_scripts_material_handle_carries_the_sprite_cell() {
        let mut world = World::new();
        let e = world.spawn();
        // No Material yet ⇒ no handle at all (getcomponent must return nil).
        assert!(!mirror_components(&world, e).contains_key("Material"));

        world.insert(e, Material { sheet_cols: 4, sheet_rows: 4, cell: 2, ..Material::default() });
        let mir = mirror_components(&world, e);
        let m = mir.get("Material").expect("a Material node exposes its handle");
        assert_eq!(m.get("cell"), Some(&2.0));
        assert_eq!(m.get("sheetCols"), Some(&4.0));

        apply_component_field(&mut world, e, "Material", "cell", 9.0);
        assert_eq!(world.get::<Material>(e).unwrap().cell, 9);
        // Negative frames clamp instead of wrapping to four billion.
        apply_component_field(&mut world, e, "Material", "cell", -3.0);
        assert_eq!(world.get::<Material>(e).unwrap().cell, 0);
    }

    /// **A script can see which shader a material draws with, and swap it.**
    /// The path mirrored for reading is the path written back, so
    /// `node:material().shader` reads what the surface wears and an
    /// assignment changes it; `""` clears it.
    #[test]
    fn a_materials_shader_is_read_and_written_by_path() {
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, Material { shader: Some("shaders/ocean.flsl".into()), ..Material::default() });
        let strs = mirror_component_strings(&world, e);
        assert_eq!(strs["Material"].get("shader").map(String::as_str), Some("shaders/ocean.flsl"));

        apply_component_field_str(&mut world, e, "Material", "shader", "shaders/ice.flsl");
        assert_eq!(world.get::<Material>(e).unwrap().shader.as_deref(), Some("shaders/ice.flsl"));
        apply_component_field_str(&mut world, e, "Material", "shader", "");
        assert_eq!(world.get::<Material>(e).unwrap().shader, None);
        assert_eq!(mirror_component_strings(&world, e)["Material"].get("shader").map(String::as_str), Some(""));
    }

    /// Both spellings of a legacy snake_case component field reach the same
    /// mirror key — so the docs can teach camelCase (`rb.lockRotX`) while every
    /// script already written against `rb.lock_rot_x` keeps working, and the
    /// animation recorder still sees exactly one field change.
    #[test]
    fn camel_case_and_snake_case_name_the_same_component_field() {
        assert_eq!(snake_of("lockRotX").as_deref(), Some("lock_rot_x"));
        assert_eq!(snake_of("playOnStart").as_deref(), Some("play_on_start"));
        assert_eq!(snake_of("halfY").as_deref(), Some("half_y"));
        // Already snake_case, or a single word: nothing to translate.
        assert_eq!(snake_of("lock_rot_x"), None);
        assert_eq!(snake_of("friction"), None);
        // Every name it can produce for a legacy field is in the list the write
        // path filters on — otherwise a camelCase write would silently create a
        // second key that nothing reads.
        for f in LEGACY_SNAKE_FIELDS {
            let camel = {
                let mut out = String::new();
                let mut up = false;
                for c in f.chars() {
                    if c == '_' {
                        up = true;
                    } else if up {
                        out.push(c.to_ascii_uppercase());
                        up = false;
                    } else {
                        out.push(c);
                    }
                }
                out
            };
            assert_eq!(snake_of(&camel).as_deref(), Some(*f), "round trip for {f}");
        }
    }

    /// `node:setMaterial{ cell = n }` — the construction-API spelling — reaches the
    /// same field, and inserts a Material if the node had none.
    #[test]
    fn set_material_can_slice_a_sheet_and_pick_a_cell() {
        let mut world = World::new();
        let e = world.spawn();
        let ents = std::collections::HashMap::from([(e.index(), e)]);
        apply_rich_sets(
            &mut world,
            &ents,
            vec![(
                e.index(),
                crate::RichSet::Material(vec![
                    ("sheetCols".into(), crate::CompVal::Num(8.0)),
                    ("sheetRows".into(), crate::CompVal::Num(2.0)),
                    ("cell".into(), crate::CompVal::Num(11.0)),
                ]),
            )],
            &std::collections::HashMap::new(),
        );
        let m = world.get::<Material>(e).expect("setMaterial inserts the component");
        assert_eq!((m.sheet_cols, m.sheet_rows, m.cell), (8, 2, 11));
        assert!(m.is_sheet());
    }
}
