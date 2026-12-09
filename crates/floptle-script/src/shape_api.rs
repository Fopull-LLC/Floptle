//! Shape queries: `overlapSphere`, `overlapCapsule`, `overlapBox`, `spherecast`,
//! `spherecastMany`, `capsulecast` and `boxcast`.
//!
//! `raycast` answers "what is along this line"; a combat game asks "what is
//! inside this volume", which a fan of rays misses for anything thinner than
//! the fan and cannot report penetration depth for.
//!
//! Every collider answers a signed distance, so an overlap is
//! `d(center) < radius` and a swept sphere is the ray march with the radius
//! subtracted; no new geometry kernels. Inside `net.rewind` the lent hulls are
//! the rewound ones, so an overlap sees the world as the attacker saw it,
//! which a game cannot do from outside.
//!
//! Every query takes the same `{ ignore = node, layers = "Ground" | {...} }`
//! options table as `raycast`, parsed by the same code, so learning one teaches
//! the others.

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Lua, Table, Value};

/// The shared state a query needs: the lent collider/hull sets, the sim origin
/// (scripts speak world, the sim runs origin-relative), the running
/// script's own entity, and the project's layer table.
#[derive(Clone)]
pub(crate) struct QueryShared {
    pub colliders: Rc<RefCell<Vec<floptle_physics::AnchoredCollider>>>,
    pub hulls: Rc<RefCell<Vec<floptle_physics::BodyHull>>>,
    pub sim_origin: Rc<RefCell<glam::DVec3>>,
    pub current: Rc<RefCell<Option<(u32, String)>>>,
    pub layers: Rc<RefCell<floptle_core::Layers>>,
    /// Where a sweep's count and time go: `perf.counts().sweeps`/`sweepMs`.
    pub profile: crate::SharedProfile,
    /// The scripts' copy of the scene, whose children `ignoreChildren` walks.
    pub scene: Rc<RefCell<crate::SceneMirror>>,
}

impl QueryShared {
    /// Run one sweep, counted and timed into the profile when it is on.
    /// `call` is the binding's name, which the calling script is charged
    /// under in `perf.scripts()`.
    fn swept<T>(&self, call: &'static str, sweep: impl FnOnce() -> T) -> T {
        let timer = self.profile.borrow().enabled().then(floptle_core::profile::Span::new);
        let out = sweep();
        if let Some(t) = timer {
            let ms = t.ms();
            let mut p = self.profile.borrow_mut();
            p.record_sweeps(1, ms);
            if let Some((_, kind)) = self.current.borrow().as_ref() {
                p.record_call(kind, call, 1, ms);
            }
        }
        out
    }
}

/// Every key a query options table reads (`raycast`, `overlapSphere`,
/// `spherecast`, …). Anything else is refused.
pub(crate) const QUERY_KEYS: &[&str] = &["ignore", "layers", "ignoreChildren"];

/// A sweep's keys: the query's, and `ignoreStart` — surfaces the shape starts
/// against do not count, so a body resting on a floor can cast along it.
pub(crate) const CAST_KEYS: &[&str] = &["ignore", "layers", "ignoreStart", "ignoreChildren"];

/// Parse the shared options table into (bodies to skip, layer mask).
///
/// Identical in meaning to `raycast`'s: an unknown layer name is
/// an error rather than a silent everything-misses, which is the failure mode
/// that costs an afternoon.
fn query_opts(
    who: &str,
    opts: Option<&Value>,
    shared: &QueryShared,
) -> mlua::Result<(Vec<u32>, u32)> {
    query_opts_with(who, opts, shared, QUERY_KEYS)
}

/// A sweep's options: the query's, plus whether to skip starting contacts.
fn cast_opts(who: &str, opts: Option<&Value>, shared: &QueryShared) -> mlua::Result<(Vec<u32>, u32, bool)> {
    let (exclude, mask) = query_opts_with(who, opts, shared, CAST_KEYS)?;
    let skip = match opts {
        Some(Value::Table(t)) if t.raw_get::<Option<u32>>("__id").ok().flatten().is_none() => {
            crate::opts::opt_bool(t, who, "ignoreStart")?.unwrap_or(false)
        }
        _ => false,
    };
    Ok((exclude, mask, skip))
}

/// A query's `ignore`: one node, or a list of them, onto `out`. A list
/// used to be read as one node, found to have no id and dropped, so a cast
/// told to pass through a craft and its crew hit them both. Anything in the
/// list that is not a node is an error, not a quiet miss.
/// `ignoreChildren = true`: every node under the ones `ignore` named is
/// passed through too, so a prefab whose colliders sit on child nodes (a
/// craft, a launch stand) is skipped whole by naming its root. Off, only the
/// nodes named are skipped, as before. `named` is where the nodes `ignore`
/// gave start in `exclude`: the caller's own node, ahead of them, keeps its
/// children, so a query skips what the caller carries only when it names
/// itself.
pub(crate) fn ignore_children(t: &mlua::Table, scene: &crate::SceneMirror, named: usize, exclude: &mut Vec<u32>) -> mlua::Result<()> {
    if !t.get::<Option<bool>>("ignoreChildren")?.unwrap_or(false) {
        return Ok(());
    }
    let roots: Vec<u32> = exclude[named..].to_vec();
    scene.subtree_into(&roots, exclude);
    Ok(())
}

pub(crate) fn ignore_into(who: &str, ignore: Value, out: &mut Vec<u32>) -> mlua::Result<()> {
    let node = |v: &Value| -> Option<u32> {
        match v {
            Value::Table(t) => t.raw_get::<u32>("__id").ok(),
            _ => None,
        }
    };
    if let Some(eid) = node(&ignore) {
        out.push(eid);
        return Ok(());
    }
    match &ignore {
        Value::Nil => Ok(()),
        Value::Table(list) => {
            for (k, v) in list.clone().pairs::<Value, Value>().flatten() {
                match node(&v) {
                    Some(eid) => out.push(eid),
                    None => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "{who}: ignore[{}] is {}, not a node — ignore takes a node or a list of nodes",
                            match k {
                                Value::Integer(i) => i.to_string(),
                                other => format!("{other:?}"),
                            },
                            v.type_name()
                        )));
                    }
                }
            }
            Ok(())
        }
        other => Err(mlua::Error::RuntimeError(format!(
            "{who}: ignore is {}, not a node — ignore takes a node or a list of nodes",
            other.type_name()
        ))),
    }
}

fn query_opts_with(
    who: &str,
    opts: Option<&Value>,
    shared: &QueryShared,
    keys: &[&str],
) -> mlua::Result<(Vec<u32>, u32)> {
    let mut exclude: Vec<u32> = Vec::with_capacity(2);
    let mut mask = !0u32;
    // Your own body never counts as a hit — a hitbox centred on you must not
    // report you, the same rule the ray uses.
    if let Some((eid, _)) = shared.current.borrow().as_ref() {
        exclude.push(*eid);
    }
    match opts {
        Some(Value::Table(t)) => {
            if let Ok(eid) = t.raw_get::<u32>("__id") {
                exclude.push(eid);
            } else {
                // An options table, not a node handle. A misspelled `ignor`
                // would have meant "ignore nothing", so the ray hits the caller
                // and every query returns itself.
                crate::opts::check_keys(t, keys, who)?;
                let named = exclude.len();
                ignore_into(who, t.get::<Value>("ignore")?, &mut exclude)?;
                ignore_children(t, &shared.scene.borrow(), named, &mut exclude)?;
                let names: Vec<String> = match t.get::<Value>("layers") {
                    Ok(Value::String(s)) => vec![s.to_string_lossy().to_string()],
                    Ok(Value::Table(list)) => list.sequence_values::<String>().flatten().collect(),
                    _ => Vec::new(),
                };
                if !names.is_empty() {
                    let lt = shared.layers.borrow();
                    mask = 0;
                    for n in &names {
                        match lt.index_of(n) {
                            Some(i) => mask |= 1u32 << i,
                            None => {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "{who}: no layer named '{n}' (project layers: {})",
                                    lt.names.join(", ")
                                )));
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

/// The registry key the shared hit metatable lives under.
const HIT_MT: &str = "floptle_hit_mt";

/// Install the metatable every query hit carries, which is what makes
/// `hit.material` cost nothing until somebody reads it.
///
/// **Lazy rather than a flag.** The obvious alternative is an opt-in —
/// `raycast(o, d, max, { material = true })` — and it is the wrong shape for
/// this engine: a flag you can forget, whose forgotten form answers `nil`
/// rather than failing, is the silent-failure pattern this codebase keeps
/// paying for. A line-of-sight ray that never touches `hit.material` pays
/// nothing here, and a footstep check that does pays one closest-point search.
///
/// Registered once per host, not per hit: `overlapSphere` can return dozens of
/// hits in a frame and building a closure for each would cost more than the
/// lookup it defers.
pub(crate) fn install_hit_meta(lua: &Lua, shared: &QueryShared) {
    let cols = shared.colliders.clone();
    let origin = shared.sim_origin.clone();
    let Ok(index) = lua.create_function(move |lua, (t, key): (Table, String)| {
        // Only the one field is lazy. Everything else about a hit is already in
        // the table, and answering nil here for an unknown key is what a table
        // without a metatable would have done.
        if key != "material" {
            return Ok(Value::Nil);
        }
        // Which node was hit, and where. Read back off the hit itself rather
        // than captured per-hit, so this metatable can be shared by every query.
        let Ok(node) = t.raw_get::<Table>("node") else { return Ok(Value::Nil) };
        let Ok(eid) = node.raw_get::<u32>("__id") else { return Ok(Value::Nil) };
        let (Ok(x), Ok(y), Ok(z)) =
            (t.raw_get::<f64>("x"), t.raw_get::<f64>("y"), t.raw_get::<f64>("z"))
        else {
            return Ok(Value::Nil);
        };
        // Scripts speak world; the sim runs origin-relative.
        let o = *origin.borrow();
        let p = glam::Vec3::new((x - o.x) as f32, (y - o.y) as f32, (z - o.z) as f32);
        // The colliders on the node that was hit — usually exactly one. Asking
        // by entity rather than by a collider index means nothing here depends
        // on the collider list not having been rebuilt since the query.
        for c in cols.borrow().iter().filter(|c| c.eid == Some(eid)) {
            if let Some(name) = c.face_label(p) {
                return Ok(Value::String(lua.create_string(name)?));
            }
        }
        Ok(Value::Nil)
    }) else {
        return;
    };
    let Ok(mt) = lua.create_table() else { return };
    if mt.set("__index", index).is_ok() {
        let _ = lua.set_named_registry_value(HIT_MT, mt);
    }
}

/// Build the Lua table one hit becomes — the same field names `raycast`
/// returns, so a script that handles one handles the other.
///
/// One builder, so `raycast` and `spherecast` cannot drift: two hit tables
/// built in two places is how one of them answers `nil` for `node` on the
/// entire level while the other names it. That survives
/// being fixed once.
pub(crate) fn hit_table(
    lua: &Lua,
    point: [f32; 3],
    normal: [f32; 3],
    distance: f32,
    eid: Option<u32>,
    origin: glam::DVec3,
) -> mlua::Result<Table> {
    let t = lua.create_table_with_capacity(0, 8)?;
    t.raw_set("x", origin.x + point[0] as f64)?;
    t.raw_set("y", origin.y + point[1] as f64)?;
    t.raw_set("z", origin.z + point[2] as f64)?;
    t.raw_set("nx", normal[0] as f64)?;
    t.raw_set("ny", normal[1] as f64)?;
    t.raw_set("nz", normal[2] as f64)?;
    t.raw_set("distance", distance as f64)?;
    if let Some(eid) = eid {
        t.raw_set("node", crate::env::new_node_handle(lua, eid)?)?;
    }
    // `material` comes from here — see `install_hit_meta`.
    if let Ok(mt) = lua.named_registry_value::<Table>(HIT_MT) {
        t.set_metatable(Some(mt));
    }
    Ok(t)
}

/// One [`floptle_physics::ShapeHit`] as its Lua table.
fn shape_hit_table(
    lua: &Lua,
    h: &floptle_physics::ShapeHit,
    origin: glam::DVec3,
) -> mlua::Result<Table> {
    hit_table(lua, h.point, h.normal, h.distance, h.eid, origin)
}

/// Install `overlapSphere`, `spherecast` and `capsulecast`, and the metatable
/// their hits (and `raycast`'s) carry.
pub(crate) fn install_shape_api(
    lua: &Lua,
    shared: QueryShared,
) {
    // The hit metatable first: `raycast` builds its hits through the same
    // `hit_table` these do, and it was installed before this ran.
    install_hit_meta(lua, &shared);
    // overlapSphere(center, radius [, opts]) → list of hits, nearest-surface
    // first. Reports both static geometry and body hulls; `hit.node` is the
    // node where there is one.
    {
        let s = shared.clone();
        if let Ok(f) = lua.create_function(move |lua, args: mlua::MultiValue| {
            let a: Vec<Value> = args.into_iter().collect();
            let Some(c) = a.first().and_then(crate::math_api::vec3_of) else {
                return Err(mlua::Error::RuntimeError(
                    "overlapSphere(center, radius [, opts]) — center is a vec3 (or a node)".into(),
                ));
            };
            let radius = match a.get(1) {
                Some(Value::Number(n)) => *n,
                Some(Value::Integer(i)) => *i as f64,
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "overlapSphere(center, radius [, opts]) — radius is a number".into(),
                    ));
                }
            };
            let (exclude, mask) = query_opts("overlapSphere", a.get(2), &s)?;
            let origin = *s.sim_origin.borrow();
            let p = (glam::DVec3::new(c.x, c.y, c.z) - origin).as_vec3();
            let r = radius as f32;
            let mut hits =
                floptle_physics::overlap_sphere_colliders(&s.colliders.borrow(), p, r, mask, &exclude);
            hits.extend(floptle_physics::overlap_sphere_hulls(
                &s.hulls.borrow(),
                p,
                r,
                &exclude,
                mask,
            ));
            // Deepest overlap first: the thing most inside the volume is the
            // thing a hit most wants to resolve against.
            hits.sort_by(|a, b| b.distance.total_cmp(&a.distance));
            let out = lua.create_table()?;
            for (i, h) in hits.iter().enumerate() {
                out.set(i + 1, shape_hit_table(lua, h, origin)?)?;
            }
            Ok(out)
        }) {
            let _ = lua.globals().set("overlapSphere", f);
        }
    }

    // spherecast(origin, dir, radius, max [, opts]) → the first hit, or nil.
    {
        let s = shared.clone();
        if let Ok(f) = lua.create_function(move |lua, args: mlua::MultiValue| {
            let a: Vec<Value> = args.into_iter().collect();
            let num = |v: Option<&Value>| -> Option<f64> {
                match v {
                    Some(Value::Number(n)) => Some(*n),
                    Some(Value::Integer(i)) => Some(*i as f64),
                    _ => None,
                }
            };
            let (Some(o), Some(d), Some(radius), Some(max)) = (
                a.first().and_then(crate::math_api::vec3_of),
                a.get(1).and_then(crate::math_api::vec3_of),
                num(a.get(2)),
                num(a.get(3)),
            ) else {
                return Err(mlua::Error::RuntimeError(
                    "spherecast(origin, dir, radius, max [, opts]) — origin and dir are vec3s \
                     (or a node), radius and max are numbers"
                        .into(),
                ));
            };
            let (exclude, mask, skip) = cast_opts("spherecast", a.get(4), &s)?;
            let sim = *s.sim_origin.borrow();
            let p = (glam::DVec3::new(o.x, o.y, o.z) - sim).as_vec3();
            let dir = glam::Vec3::new(d.x as f32, d.y as f32, d.z as f32);
            let hit = s.swept("spherecast", || {
                floptle_physics::spherecast(
                    &s.colliders.borrow(),
                    &s.hulls.borrow(),
                    p,
                    dir,
                    radius as f32,
                    max as f32,
                    &exclude,
                    mask,
                    skip,
                )
            });
            match hit {
                Some(h) => Ok(Value::Table(shape_hit_table(lua, &h, sim)?)),
                None => Ok(Value::Nil),
            }
        }) {
            let _ = lua.globals().set("spherecast", f);
        }
    }

    // capsulecast(origin, dir, radius, halfHeight, max [, opts]) → first hit or
    // nil. The player-shaped sweep: "can I actually move there", asked with the
    // shape that will be moving.
    {
        let s = shared.clone();
        if let Ok(f) = lua.create_function(move |lua, args: mlua::MultiValue| {
            let a: Vec<Value> = args.into_iter().collect();
            let num = |v: Option<&Value>| -> Option<f64> {
                match v {
                    Some(Value::Number(n)) => Some(*n),
                    Some(Value::Integer(i)) => Some(*i as f64),
                    _ => None,
                }
            };
            // Two points and a direction: `capsulecast(a, b, radius, dir, max
            // [, opts])`, a capsule lying any way. A vec3 where the upright
            // form has its half height is never an upright call.
            if a.get(3).and_then(crate::math_api::vec3_of).is_some() {
                return segment_capsulecast(lua, &s, &a);
            }
            let (Some(o), Some(d), Some(radius), Some(half), Some(max)) = (
                a.first().and_then(crate::math_api::vec3_of),
                a.get(1).and_then(crate::math_api::vec3_of),
                num(a.get(2)),
                num(a.get(3)),
                num(a.get(4)),
            ) else {
                return Err(mlua::Error::RuntimeError(
                    "capsulecast(origin, dir, radius, halfHeight, max [, opts]) or \
                     capsulecast(a, b, radius, dir, max [, opts])"
                        .into(),
                ));
            };
            let (exclude, mask, skip) = cast_opts("capsulecast", a.get(5), &s)?;
            let sim = *s.sim_origin.borrow();
            let p = (glam::DVec3::new(o.x, o.y, o.z) - sim).as_vec3();
            let dir = glam::Vec3::new(d.x as f32, d.y as f32, d.z as f32);
            // Upright along the capsule's own axis; the solver keeps a capsule
            // body aligned to −gravity, so a cast agrees with the move.
            let up = s
                .hulls
                .borrow()
                .iter()
                .find(|h| s.current.borrow().as_ref().is_some_and(|(e, _)| *e == h.eid))
                .map(|h| h.up)
                .unwrap_or(glam::Vec3::Y);
            let hit = s.swept("capsulecast", || {
                floptle_physics::capsulecast(
                    &s.colliders.borrow(),
                    &s.hulls.borrow(),
                    p,
                    dir,
                    radius as f32,
                    half as f32,
                    up,
                    max as f32,
                    &exclude,
                    mask,
                    skip,
                )
            });
            match hit {
                Some(h) => Ok(Value::Table(shape_hit_table(lua, &h, sim)?)),
                None => Ok(Value::Nil),
            }
        }) {
            let _ = lua.globals().set("capsulecast", f);
        }
    }

    // boxcast(origin, dir, halfX, halfY, max [, opts]) → first hit or nil. A
    // 2D body's sweep: the box it is, held in the XY plane.
    {
        let s = shared.clone();
        if let Ok(f) = lua.create_function(move |lua, args: mlua::MultiValue| {
            let a: Vec<Value> = args.into_iter().collect();
            let num = |v: Option<&Value>| -> Option<f64> {
                match v {
                    Some(Value::Number(n)) => Some(*n),
                    Some(Value::Integer(i)) => Some(*i as f64),
                    _ => None,
                }
            };
            // Half-extents as a vec3: the 3D box, `boxcast(origin, dir, half,
            // rot, max [, opts])`. The 2D form has a number there.
            if a.get(2).and_then(crate::math_api::vec3_of).is_some() {
                return oriented_boxcast(lua, &s, &a);
            }
            let (Some(o), Some(d), Some(hx), Some(hy), Some(max)) = (
                a.first().and_then(crate::math_api::vec3_of),
                a.get(1).and_then(crate::math_api::vec3_of),
                num(a.get(2)),
                num(a.get(3)),
                num(a.get(4)),
            ) else {
                return Err(mlua::Error::RuntimeError(
                    "boxcast(origin, dir, halfX, halfY, max [, opts]) — origin and dir are vec3s \
                     (or a node); halfX, halfY and max are numbers. In 3D: \
                     boxcast(origin, dir, half, rot, max [, opts]) with half a vec3"
                        .into(),
                ));
            };
            let (exclude, mask, skip) = cast_opts("boxcast", a.get(5), &s)?;
            let sim = *s.sim_origin.borrow();
            let p = (glam::DVec3::new(o.x, o.y, o.z) - sim).as_vec3();
            let dir = glam::Vec3::new(d.x as f32, d.y as f32, 0.0);
            let hit = s.swept("boxcast", || {
                floptle_physics::boxcast(
                    &s.colliders.borrow(),
                    &s.hulls.borrow(),
                    p,
                    dir,
                    [hx.max(0.0) as f32, hy.max(0.0) as f32],
                    max as f32,
                    &exclude,
                    mask,
                    skip,
                )
            });
            match hit {
                Some(h) => Ok(Value::Table(shape_hit_table(lua, &h, sim)?)),
                None => Ok(Value::Nil),
            }
        }) {
            let _ = lua.globals().set("boxcast", f);
        }
    }

    // overlapBox(center, halfX, halfY [, opts]) → everything a 2D box touches,
    // deepest first.
    {
        let s = shared.clone();
        if let Ok(f) = lua.create_function(move |lua, args: mlua::MultiValue| {
            let a: Vec<Value> = args.into_iter().collect();
            let num = |v: Option<&Value>| -> Option<f64> {
                match v {
                    Some(Value::Number(n)) => Some(*n),
                    Some(Value::Integer(i)) => Some(*i as f64),
                    _ => None,
                }
            };
            // Half-extents as a vec3: the 3D box, `overlapBox(center, half, rot
            // [, opts])`.
            if a.get(1).and_then(crate::math_api::vec3_of).is_some() {
                return oriented_overlap_box(lua, &s, &a);
            }
            let (Some(c), Some(hx), Some(hy)) =
                (a.first().and_then(crate::math_api::vec3_of), num(a.get(1)), num(a.get(2)))
            else {
                return Err(mlua::Error::RuntimeError(
                    "overlapBox(center, halfX, halfY [, opts]) — center is a vec3 (or a node). In 3D: \
                     overlapBox(center, half, rot [, opts]) with half a vec3"
                        .into(),
                ));
            };
            let (exclude, mask) = query_opts("overlapBox", a.get(3), &s)?;
            let origin = *s.sim_origin.borrow();
            let p = (glam::DVec3::new(c.x, c.y, c.z) - origin).as_vec3();
            let hits = floptle_physics::overlap_box_2d(
                &s.colliders.borrow(),
                &s.hulls.borrow(),
                p,
                [hx.max(0.0) as f32, hy.max(0.0) as f32],
                &exclude,
                mask,
            );
            let out = lua.create_table()?;
            for (i, h) in hits.iter().enumerate() {
                out.set(i + 1, shape_hit_table(lua, h, origin)?)?;
            }
            Ok(out)
        }) {
            let _ = lua.globals().set("overlapBox", f);
        }
    }

    // overlapCapsule(a, b, radius [, opts]) → everything a capsule from `a` to
    // `b` overlaps, deepest first. Sensors count, as they do for
    // overlapSphere: a hitbox wants to know it swept a trigger.
    {
        let s = shared.clone();
        if let Ok(f) = lua.create_function(move |lua, args: mlua::MultiValue| {
            let a: Vec<Value> = args.into_iter().collect();
            let (Some(p), Some(q), Some(radius)) = (
                a.first().and_then(crate::math_api::vec3_of),
                a.get(1).and_then(crate::math_api::vec3_of),
                a.get(2).and_then(crate::math_api::num_of),
            ) else {
                return Err(mlua::Error::RuntimeError(
                    "overlapCapsule(a, b, radius [, opts]) — a and b are the ends of its axis \
                     (vec3s or nodes), radius is a number"
                        .into(),
                ));
            };
            let (exclude, mask) = query_opts("overlapCapsule", a.get(3), &s)?;
            let origin = *s.sim_origin.borrow();
            let (centre, shape) = capsule_between(p, q, radius, origin);
            let hits = floptle_physics::shape_overlap(
                &s.colliders.borrow(),
                &s.hulls.borrow(),
                centre,
                shape,
                &exclude,
                mask,
                true,
            );
            hits_table(lua, &hits, origin)
        }) {
            let _ = lua.globals().set("overlapCapsule", f);
        }
    }

    // spherecastMany(origins, dirs, radii, maxes [, opts]) → one entry per
    // sweep, in order: spherecast's hit table, or false for a miss. The
    // batch raycastMany is for rays: a foot or stair probe's several sweeps
    // pay for crossing into the engine once.
    {
        let s = shared.clone();
        type Args = (Table, Table, Value, Value, Option<Value>);
        if let Ok(f) = lua.create_function(move |lua, (origins, dirs, radii, maxes, opts): Args| {
            const WHO: &str = "spherecastMany";
            let os = crate::host::ray_points(&origins, "origins", WHO)?;
            let ds = crate::host::ray_points(&dirs, "dirs", WHO)?;
            if os.len() != ds.len() {
                return Err(mlua::Error::runtime(format!(
                    "{WHO}: {} origins and {} dirs — one of each per sweep",
                    os.len(),
                    ds.len()
                )));
            }
            let each = |v: &Value, i: usize, what: &str| -> mlua::Result<f64> {
                match v {
                    Value::Number(n) => Ok(*n),
                    Value::Integer(n) => Ok(*n as f64),
                    Value::Table(t) => t.raw_get::<f64>(i + 1).map_err(|_| {
                        mlua::Error::runtime(format!("{WHO}: `{what}[{}]` is not a number", i + 1))
                    }),
                    _ => Err(mlua::Error::runtime(format!(
                        "{WHO}: `{what}` is a number, or a list of one per sweep"
                    ))),
                }
            };
            let (exclude, mask, skip) = cast_opts(WHO, opts.as_ref(), &s)?;
            let origin = *s.sim_origin.borrow();
            let out = lua.create_table_with_capacity(os.len(), 0)?;
            let timer = s.profile.borrow().enabled().then(floptle_core::profile::Span::new);
            {
                let (cols, hus) = (s.colliders.borrow(), s.hulls.borrow());
                for (i, (o, d)) in os.iter().zip(&ds).enumerate() {
                    let hit = floptle_physics::spherecast(
                        &cols,
                        &hus,
                        (*o - origin).as_vec3(),
                        d.as_vec3(),
                        each(&radii, i, "radii")? as f32,
                        each(&maxes, i, "maxes")? as f32,
                        &exclude,
                        mask,
                        skip,
                    );
                    let v = match hit {
                        Some(h) => Value::Table(shape_hit_table(lua, &h, origin)?),
                        None => Value::Boolean(false),
                    };
                    out.raw_set(i + 1, v)?;
                }
            }
            if let Some(t) = timer {
                let ms = t.ms();
                let mut p = s.profile.borrow_mut();
                p.record_sweeps(os.len() as u64, ms);
                if let Some((_, kind)) = s.current.borrow().as_ref() {
                    p.record_call(kind, WHO, os.len() as u64, ms);
                }
            }
            Ok(out)
        }) {
            let _ = lua.globals().set("spherecastMany", f);
        }
    }
}

/// A list of hits as the Lua array every overlap returns.
fn hits_table(lua: &Lua, hits: &[floptle_physics::ShapeHit], origin: glam::DVec3) -> mlua::Result<Table> {
    let out = lua.create_table_with_capacity(hits.len(), 0)?;
    for (i, h) in hits.iter().enumerate() {
        out.raw_set(i + 1, shape_hit_table(lua, h, origin)?)?;
    }
    Ok(out)
}

/// The capsule from world point `p` to `q`, as a sim-frame centre and the
/// shape around it. Measured from its middle, so a capsule far out in the
/// world keeps its precision.
fn capsule_between(
    p: glam::DVec3,
    q: glam::DVec3,
    radius: f64,
    origin: glam::DVec3,
) -> (glam::Vec3, floptle_physics::QueryShape) {
    let mid = (p + q) * 0.5;
    let shape = floptle_physics::QueryShape::Capsule {
        a: (p - mid).as_vec3(),
        b: (q - mid).as_vec3(),
        radius: radius.max(0.0) as f32,
    };
    ((mid - origin).as_vec3(), shape)
}

/// A query box's rotation: `nil` for none, a node for that node's world
/// rotation (written this pass included), or `{ up = vec3, forward = vec3 }`
/// for the box whose +Y is `up` and whose −Z faces `forward`, either one
/// alone allowed, the axes `node:setUp` takes.
fn rotation_of(who: &str, v: Option<&Value>, s: &QueryShared) -> mlua::Result<glam::Quat> {
    let bad = || {
        mlua::Error::RuntimeError(format!(
            "{who}: rot is nil, a node (its world rotation) or {{ up = vec3, forward = vec3 }}"
        ))
    };
    let t = match v {
        None | Some(Value::Nil) => return Ok(glam::Quat::IDENTITY),
        Some(Value::Table(t)) => t,
        Some(_) => return Err(bad()),
    };
    if let Ok(e) = t.raw_get::<u32>("__id") {
        let scene = s.scene.borrow();
        return Ok(crate::api::world_transform_of_handle(&scene, t, e).rotation);
    }
    crate::opts::check_keys(t, ROT_KEYS, who)?;
    let axis = |k: &str| -> mlua::Result<Option<glam::DVec3>> {
        match t.get::<Value>(k)? {
            Value::Nil => Ok(None),
            v => crate::math_api::vec3_of(&v)
                .filter(|v| v.length_squared() > 1e-24 && v.is_finite())
                .map(Some)
                .ok_or_else(bad),
        }
    };
    let (up, forward) = (axis("up")?, axis("forward")?);
    let q = match (up, forward) {
        (None, None) => glam::DQuat::IDENTITY,
        (Some(u), f) => crate::api::up_rotation(u, f, glam::DQuat::IDENTITY),
        // Facing only: level, turned to face it.
        (None, Some(f)) => crate::api::up_rotation(glam::DVec3::Y, Some(f), glam::DQuat::IDENTITY),
    };
    Ok(q.as_quat())
}

/// The keys a box rotation table reads.
pub(crate) const ROT_KEYS: &[&str] = &["up", "forward"];

/// A 3D box's half-extents from a vec3, never negative.
fn half_of(v: Option<&Value>) -> Option<glam::Vec3> {
    v.and_then(crate::math_api::vec3_of).map(|h| h.abs().as_vec3())
}

/// `capsulecast(a, b, radius, dir, max [, opts])`: a capsule lying any way.
fn segment_capsulecast(lua: &Lua, s: &QueryShared, a: &[Value]) -> mlua::Result<Value> {
    let (Some(p), Some(q), Some(radius), Some(d), Some(max)) = (
        a.first().and_then(crate::math_api::vec3_of),
        a.get(1).and_then(crate::math_api::vec3_of),
        a.get(2).and_then(crate::math_api::num_of),
        a.get(3).and_then(crate::math_api::vec3_of),
        a.get(4).and_then(crate::math_api::num_of),
    ) else {
        return Err(mlua::Error::RuntimeError(
            "capsulecast(a, b, radius, dir, max [, opts]) — a and b are the ends of its axis, dir a vec3, \
             radius and max numbers"
                .into(),
        ));
    };
    let (exclude, mask, skip) = cast_opts("capsulecast", a.get(5), s)?;
    let origin = *s.sim_origin.borrow();
    let (centre, shape) = capsule_between(p, q, radius, origin);
    let hit = s.swept("capsulecast", || {
        floptle_physics::shape_cast(
            &s.colliders.borrow(),
            &s.hulls.borrow(),
            centre,
            shape,
            d.as_vec3(),
            max as f32,
            &exclude,
            mask,
            skip,
        )
    });
    match hit {
        Some(h) => Ok(Value::Table(shape_hit_table(lua, &h, origin)?)),
        None => Ok(Value::Nil),
    }
}

/// `boxcast(origin, dir, half, rot, max [, opts])`: a box at any rotation.
fn oriented_boxcast(lua: &Lua, s: &QueryShared, a: &[Value]) -> mlua::Result<Value> {
    let (Some(o), Some(d), Some(half), Some(max)) = (
        a.first().and_then(crate::math_api::vec3_of),
        a.get(1).and_then(crate::math_api::vec3_of),
        half_of(a.get(2)),
        a.get(4).and_then(crate::math_api::num_of),
    ) else {
        return Err(mlua::Error::RuntimeError(
            "boxcast(origin, dir, half, rot, max [, opts]) — origin, dir and half are vec3s, rot is nil, \
             a node or { up =, forward = }, max is a number"
                .into(),
        ));
    };
    let rot = rotation_of("boxcast", a.get(3), s)?;
    let (exclude, mask, skip) = cast_opts("boxcast", a.get(5), s)?;
    let origin = *s.sim_origin.borrow();
    let hit = s.swept("boxcast", || {
        floptle_physics::shape_cast(
            &s.colliders.borrow(),
            &s.hulls.borrow(),
            (o - origin).as_vec3(),
            floptle_physics::QueryShape::Box { half, rot },
            d.as_vec3(),
            max as f32,
            &exclude,
            mask,
            skip,
        )
    });
    match hit {
        Some(h) => Ok(Value::Table(shape_hit_table(lua, &h, origin)?)),
        None => Ok(Value::Nil),
    }
}

/// `overlapBox(center, half, rot [, opts])`: everything a 3D box overlaps.
/// Sensors do not count, as for the 2D box.
fn oriented_overlap_box(lua: &Lua, s: &QueryShared, a: &[Value]) -> mlua::Result<Table> {
    let (Some(c), Some(half)) = (a.first().and_then(crate::math_api::vec3_of), half_of(a.get(1))) else {
        return Err(mlua::Error::RuntimeError(
            "overlapBox(center, half, rot [, opts]) — center and half are vec3s".into(),
        ));
    };
    let rot = rotation_of("overlapBox", a.get(2), s)?;
    let (exclude, mask) = query_opts("overlapBox", a.get(3), s)?;
    let origin = *s.sim_origin.borrow();
    let hits = floptle_physics::shape_overlap(
        &s.colliders.borrow(),
        &s.hulls.borrow(),
        (c - origin).as_vec3(),
        floptle_physics::QueryShape::Box { half, rot },
        &exclude,
        mask,
        false,
    );
    hits_table(lua, &hits, origin)
}
