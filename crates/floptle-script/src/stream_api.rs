//! `stream.*`: the engine's region streaming, from Lua.
//!
//! A node with a `stream_region` (a box, in its own frame) is a region. The
//! engine keeps the contents of every region near a focus node (by default
//! every node tagged `player`) switched on, and switches the contents of the
//! others off (`floptle_core::ChildrenOff` on the region node: the region
//! itself stays on, its children do not). Off is what `node.enabled = false`
//! is: not drawn, no pictures held, no colliders, no bodies, no scripts.
//!
//! The driver (the editor's play loop) does the switching; this module is
//! the scripts' side of it: what they ask for, queued in a [`StreamLink`] the
//! driver drains, and what the driver last published there.
//!
//! * `stream.isOn(node)` — is a region's content on (for any other node:
//!   is it switched on)?
//! * `stream.ensure(x, y[, z])` / `stream.ensure(vec3)` / `stream.ensure(node)`
//!   — switch the regions around a point on, before the next physics step.
//! * `stream.ready()` — every focus stands in a region that is on, and
//!   nothing near a focus is still waiting to come on.
//! * `stream.progress()` — 0..1 of the regions near the foci that are on.
//! * `stream.info()` — the settings, and how many regions there are and on.
//! * `stream.configure{ near =, far =, linger =, lookAhead =, perFrame =,
//!   focusTag =, every = }` — for this session; the project's
//!   `stream_regions` sets them for good.
//! * `stream.setEnabled(on)` / `stream.enabled()` — off: every region on.

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Lua, Table, Value};

/// How the regions stream. See the [module docs](self).
#[derive(Clone, Debug, PartialEq)]
pub struct StreamConfig {
    /// A region comes on once the gap between its box and a focus is within
    /// this on every axis (units).
    pub near: [f32; 3],
    /// …and goes off once that gap is beyond this on some axis for every
    /// focus, and has been for `linger` seconds.
    pub far: [f32; 3],
    pub linger: f32,
    /// A focus's velocity reaches this many seconds ahead of it: the regions
    /// it is moving towards come on before it is near.
    pub look_ahead: f32,
    /// At most this many regions switched a frame by the look that is not
    /// urgent (a focus standing in a region that is off is urgent).
    pub per_frame: u32,
    /// The tag that makes a node a focus.
    pub focus_tag: String,
    /// Seconds between the looks that are not urgent.
    pub every: f32,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            near: [24.0, 24.0, 24.0],
            far: [32.0, 32.0, 32.0],
            linger: 3.0,
            look_ahead: 0.5,
            per_frame: 4,
            focus_tag: "player".into(),
            every: 0.1,
        }
    }
}

/// The scripts' side of the streaming: requests the driver drains, and what
/// it published last.
#[derive(Debug)]
pub struct StreamLink {
    /// Streaming on (the driver's state; `set_enabled` is a request).
    pub enabled: bool,
    pub config: StreamConfig,
    /// A `stream.configure` since the driver last looked.
    pub config_changed: bool,
    pub regions: u32,
    pub regions_on: u32,
    pub ready: bool,
    pub progress: f32,
    /// `stream.ensure` points, in world units.
    pub ensure: Vec<[f64; 3]>,
    pub set_enabled: Option<bool>,
}

impl Default for StreamLink {
    fn default() -> Self {
        Self {
            enabled: true,
            config: StreamConfig::default(),
            config_changed: false,
            regions: 0,
            regions_on: 0,
            ready: true,
            progress: 1.0,
            ensure: Vec::new(),
            set_enabled: None,
        }
    }
}

pub type SharedStream = Rc<RefCell<StreamLink>>;

const CONFIGURE_KEYS: &[&str] = &["near", "far", "linger", "lookAhead", "perFrame", "focusTag", "every"];

/// A distance on each axis: one number for all three, `{x, y, z}`, or a vec3.
fn axes(v: &Value, call: &str, key: &str) -> mlua::Result<Option<[f32; 3]>> {
    let bad = || mlua::Error::runtime(format!("{call}: `{key}` takes a number, {{x, y, z}} or a vec3 of numbers ≥ 0"));
    let out = match v {
        Value::Nil => return Ok(None),
        Value::Integer(i) => [*i as f32; 3],
        Value::Number(n) => [*n as f32; 3],
        Value::Table(t) => {
            let get = |i: usize, k: &str| -> mlua::Result<Option<f64>> {
                match t.raw_get::<Value>(k)? {
                    Value::Nil => match t.raw_get::<Value>(i)? {
                        Value::Integer(n) => Ok(Some(n as f64)),
                        Value::Number(n) => Ok(Some(n)),
                        Value::Nil => Ok(None),
                        _ => Err(bad()),
                    },
                    Value::Integer(n) => Ok(Some(n as f64)),
                    Value::Number(n) => Ok(Some(n)),
                    _ => Err(bad()),
                }
            };
            let (x, y, z) = (get(1, "x")?, get(2, "y")?, get(3, "z")?);
            let (Some(x), Some(y)) = (x, y) else { return Err(bad()) };
            [x as f32, y as f32, z.unwrap_or(y) as f32]
        }
        other => match crate::vec3_of(other) {
            Some(p) => [p.x as f32, p.y as f32, p.z as f32],
            None => return Err(bad()),
        },
    };
    if out.iter().any(|a| !a.is_finite() || *a < 0.0) {
        return Err(bad());
    }
    Ok(Some(out))
}

fn axes_table(lua: &Lua, a: [f32; 3]) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("x", a[0])?;
    t.set("y", a[1])?;
    t.set("z", a[2])?;
    Ok(t)
}

/// Install the `stream` global.
pub(crate) fn install(lua: &Lua, link: SharedStream, scene: Rc<RefCell<crate::SceneMirror>>) -> mlua::Result<()> {
    let t = lua.create_table()?;

    let sc = scene.clone();
    t.set(
        "isOn",
        lua.create_function(move |_, n: Value| {
            let Some(id) = crate::env::node_id_of(&n) else {
                return Err(mlua::Error::runtime("stream.isOn takes a node"));
            };
            let s = sc.borrow();
            Ok(!s.off(id) && !s.children_off_of(id))
        })?,
    )?;

    let (l, sc) = (link.clone(), scene.clone());
    t.set(
        "ensure",
        lua.create_function(move |_, (a, b, c): (Value, Option<f64>, Option<f64>)| {
            let at = match (&a, b) {
                (Value::Integer(_) | Value::Number(_), Some(y)) => {
                    let x = match a {
                        Value::Integer(i) => i as f64,
                        Value::Number(n) => n,
                        _ => unreachable!(),
                    };
                    [x, y, c.unwrap_or(0.0)]
                }
                _ => {
                    if let Some(id) = crate::env::node_id_of(&a) {
                        let s = sc.borrow();
                        if !s.ents.contains_key(&id) {
                            return Err(mlua::Error::runtime("stream.ensure: that node is gone"));
                        }
                        let p = crate::api::world_transform_of(&s, id).translation;
                        [p.x, p.y, p.z]
                    } else if let Some(p) = crate::vec3_of(&a) {
                        [p.x, p.y, p.z]
                    } else {
                        return Err(mlua::Error::runtime("stream.ensure takes x, y[, z], a vec3 or a node"));
                    }
                }
            };
            if at.iter().any(|v| !v.is_finite()) {
                return Err(mlua::Error::runtime("stream.ensure: the point is not finite"));
            }
            l.borrow_mut().ensure.push(at);
            Ok(())
        })?,
    )?;

    let l = link.clone();
    t.set("ready", lua.create_function(move |_, ()| Ok(l.borrow().ready))?)?;
    let l = link.clone();
    t.set("progress", lua.create_function(move |_, ()| Ok(l.borrow().progress))?)?;
    let l = link.clone();
    t.set(
        "enabled",
        lua.create_function(move |_, ()| {
            let l = l.borrow();
            Ok(l.set_enabled.unwrap_or(l.enabled))
        })?,
    )?;
    let l = link.clone();
    t.set(
        "setEnabled",
        lua.create_function(move |_, on: bool| {
            l.borrow_mut().set_enabled = Some(on);
            Ok(())
        })?,
    )?;

    let l = link.clone();
    t.set(
        "info",
        lua.create_function(move |lua, ()| {
            let l = l.borrow();
            let out = lua.create_table()?;
            out.set("enabled", l.set_enabled.unwrap_or(l.enabled))?;
            out.set("regions", l.regions)?;
            out.set("regionsOn", l.regions_on)?;
            out.set("ready", l.ready)?;
            out.set("near", axes_table(lua, l.config.near)?)?;
            out.set("far", axes_table(lua, l.config.far)?)?;
            out.set("linger", l.config.linger)?;
            out.set("lookAhead", l.config.look_ahead)?;
            out.set("perFrame", l.config.per_frame)?;
            out.set("focusTag", l.config.focus_tag.clone())?;
            out.set("every", l.config.every)?;
            Ok(out)
        })?,
    )?;

    let l = link.clone();
    t.set(
        "configure",
        lua.create_function(move |_, o: Table| {
            const CALL: &str = "stream.configure";
            crate::opts::check_keys(&o, CONFIGURE_KEYS, CALL)?;
            let mut c = l.borrow().config.clone();
            if let Some(a) = axes(&o.get::<Value>("near")?, CALL, "near")? {
                c.near = a;
            }
            if let Some(a) = axes(&o.get::<Value>("far")?, CALL, "far")? {
                c.far = a;
            }
            if let Some(v) = crate::opts::opt_num(&o, CALL, "linger", 0.0, 3600.0)? {
                c.linger = v as f32;
            }
            if let Some(v) = crate::opts::opt_num(&o, CALL, "lookAhead", 0.0, 10.0)? {
                c.look_ahead = v as f32;
            }
            if let Some(v) = crate::opts::opt_num(&o, CALL, "perFrame", 1.0, 10_000.0)? {
                c.per_frame = v as u32;
            }
            if let Some(v) = crate::opts::opt_num(&o, CALL, "every", 0.0, 10.0)? {
                c.every = v as f32;
            }
            if let Some(v) = crate::opts::opt_str(&o, CALL, "focusTag")? {
                if v.is_empty() {
                    return Err(mlua::Error::runtime("stream.configure: `focusTag` cannot be empty"));
                }
                c.focus_tag = v;
            }
            // `far` is never inside `near`: a region would go off the moment it
            // came on, and back, every look.
            for i in 0..3 {
                c.far[i] = c.far[i].max(c.near[i]);
            }
            let mut l = l.borrow_mut();
            l.config = c;
            l.config_changed = true;
            Ok(())
        })?,
    )?;

    lua.globals().set("stream", t)?;
    Ok(())
}
