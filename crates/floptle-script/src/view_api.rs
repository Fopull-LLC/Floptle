//! The Lua `camera.*` API — project a world point to the active game camera's
//! screen pixels (and the inverse: a world ray from a screen pixel). The editor
//! feeds this the active game camera's **camera-relative** view-projection (no
//! translation), its absolute world position, and the game viewport
//! rect in physical pixels each frame — the same numbers the renderer and
//! `input.mouse()` use. All the picking logic (nearest orbit point to the
//! cursor, hover, drag) stays game-side in Lua; the engine only exposes the
//! transform the renderer already knows.

use std::cell::RefCell;
use std::rc::Rc;

use glam::{DVec3, Mat4, Vec4};
use mlua::Lua;

use crate::SceneMirror;

/// The active game camera + viewport for this frame (fed by the editor).
#[derive(Clone, Debug)]
pub struct ViewInfo {
    /// Camera-relative view-projection (`cam.view_proj(aspect)`), column-major.
    pub view_proj: [f32; 16],
    /// The camera's absolute world position (points are made camera-relative first).
    pub cam_world: [f64; 3],
    /// Game viewport rect in physical pixels (origin + size; matches `input.mouse()`).
    pub vp_x: f32,
    pub vp_y: f32,
    pub vp_w: f32,
    pub vp_h: f32,
    /// The camera's vertical field of view, radians — what turns "how many
    /// pixels tall is the view" into "how many pixels is a metre".
    pub fov_y: f32,
    /// An orthographic camera's view height in world units; `0` for a
    /// perspective one.
    ///
    /// Here because "how many pixels is a metre" has a completely different
    /// answer under the two projections, and `fov_y` alone cannot tell them
    /// apart. An orthographic camera reports the angle that would cover its
    /// height one unit away, which is a useful fiction everywhere except in the
    /// one place it gets multiplied by a distance — and `pixelsPerUnit` was
    /// doing exactly that, so a 2D camera nine units back answered nine times
    /// too small.
    pub ortho_height: f32,
    /// False until the editor has fed a real camera (screen queries no-op).
    pub valid: bool,
    /// The camera node this view is of, when it is one: the projections below
    /// then take its transform from the scene as it stands when the script
    /// asks, not as it stood when the renderer last drew.
    ///
    /// The renderer feeds this view, so without it a script projected with the
    /// previous frame's camera. On a world that moves between frames — a
    /// planet on rails, and the camera following it — every planet-fixed point
    /// came out off by that frame's motion, and a label pinned to one shook by
    /// however many ticks the frame happened to run.
    pub camera: Option<u32>,
    /// The projection alone (`cam.proj_matrix(aspect)`), column-major — what
    /// `view_proj` is built from once the camera's live rotation is known.
    pub proj: [f32; 16],
}

impl Default for ViewInfo {
    fn default() -> Self {
        Self {
            view_proj: [0.0; 16],
            cam_world: [0.0; 3],
            vp_x: 0.0,
            vp_y: 0.0,
            vp_w: 0.0,
            vp_h: 0.0,
            fov_y: 60f32.to_radians(),
            ortho_height: 0.0,
            valid: false,
            camera: None,
            proj: [0.0; 16],
        }
    }
}

/// The view-projection and camera position to project with right now: the
/// camera node's transform in the script mirror — which carries every write
/// made so far this pass — when the view names a camera the mirror holds, and
/// the view as last drawn otherwise (the editor's own camera, or no camera).
fn live_view(v: &ViewInfo, scene: &RefCell<SceneMirror>) -> (Mat4, DVec3) {
    if let Some(e) = v.camera
        && let Ok(s) = scene.try_borrow()
        && s.transforms.contains_key(&e)
    {
        let wt = crate::api::world_transform_of(&s, e);
        let vp = Mat4::from_cols_array(&v.proj) * Mat4::from_quat(wt.rotation.conjugate());
        return (vp, wt.translation);
    }
    (Mat4::from_cols_array(&v.view_proj), DVec3::from(v.cam_world))
}

pub(crate) fn install_camera_api(lua: &Lua, view: Rc<RefCell<ViewInfo>>, scene: Rc<RefCell<SceneMirror>>) {
    let Ok(t) = lua.create_table() else { return };

    // camera.exists() — true once the editor is feeding a live game camera.
    {
        let v = view.clone();
        if let Ok(f) = lua.create_function(move |_, ()| Ok(v.borrow().valid)) {
            let _ = t.set("exists", f);
        }
    }

    // camera.screenSize() -> w, h (the game viewport, physical pixels).
    {
        let v = view.clone();
        if let Ok(f) = lua.create_function(move |_, ()| {
            let v = v.borrow();
            Ok((v.vp_w, v.vp_h))
        }) {
            let _ = t.set("screenSize", f);
        }
    }

    // camera.pixelsPerUnit([distance]) -> px.
    //
    // Every 2D project was deriving this itself out of the FOV and the camera's
    // Z — one project's copy reads `240 / (2 * 9.33 * tan 30°)` — and then
    // snapping the camera to a multiple of it. That constant is the engine's to
    // know: it is the projection, which the renderer already has.
    {
        let v = view.clone();
        let sc = scene.clone();
        if let Ok(f) = lua.create_function(move |_, distance: Option<f32>| {
            let v = v.borrow();
            if !v.valid {
                return Ok(0.0f32);
            }
            // **An orthographic view is the same height at every distance** —
            // that is the whole reason a flat game uses one — so the distance is
            // not in the answer at all, and is not even computed. Multiplying by
            // it was the bug: an orthographic camera's stand-in `fov_y` makes
            // `tan(fov/2)` its half-height, so a 2D camera parked nine units
            // back reported nine times too few pixels per unit, and only
            // `pixelsPerUnit(1)` happened to be right.
            let world_h = if v.ortho_height > 0.0 {
                v.ortho_height
            } else {
                // Default to the camera's distance from the world origin — a
                // flat game is built around the origin plane, and asking for the
                // number at "where my game is" should not require restating
                // where that is.
                let d = distance.unwrap_or_else(|| live_view(&v, &sc).1.length() as f32);
                let half = (v.fov_y * 0.5).tan().max(1e-6);
                2.0 * d.abs().max(1e-6) * half
            };
            Ok(v.vp_h / world_h.max(1e-6))
        }) {
            let _ = t.set("pixelsPerUnit", f);
        }
    }

    // camera.screenRect() -> x, y, w, h — the game viewport in the same space as
    // input.mouse() and worldToScreen (which both carry the viewport's offset).
    // `screenSize` alone can't answer "is the cursor over the game view?": in the
    // editor the view is a dock panel, so the cursor's x is offset by whatever is
    // to its left, and comparing it against the width reads as "past the right
    // edge" from the moment you open the panel. That is an edge-pan camera that
    // slides away forever.
    {
        let v = view.clone();
        if let Ok(f) = lua.create_function(move |_, ()| {
            let v = v.borrow();
            Ok((v.vp_x, v.vp_y, v.vp_w, v.vp_h))
        }) {
            let _ = t.set("screenRect", f);
        }
    }

    // camera.worldToScreen(x,y,z) -> sx, sy, depth, onscreen.
    // Pixels are in the same space as input.mouse() (game-view physical px).
    // `onscreen` is false for points behind the camera or outside the frustum —
    // Lua should skip those when finding the nearest orbit point to the cursor.
    {
        let v = view.clone();
        let sc = scene.clone();
        if let Ok(f) = lua.create_function(move |_, (x, y, z): (f64, f64, f64)| {
            let v = v.borrow();
            if !v.valid {
                return Ok((0.0f32, 0.0f32, 0.0f32, false));
            }
            let (view_proj, cam_world) = live_view(&v, &sc);
            let rel = (DVec3::new(x, y, z) - cam_world).as_vec3();
            let clip = view_proj * rel.extend(1.0);
            if clip.w <= 1e-4 {
                return Ok((0.0f32, 0.0f32, 0.0f32, false)); // behind the camera
            }
            let ndc = clip.truncate() / clip.w;
            let sx = v.vp_x + (ndc.x * 0.5 + 0.5) * v.vp_w;
            let sy = v.vp_y + (1.0 - (ndc.y * 0.5 + 0.5)) * v.vp_h;
            let onscreen = ndc.x >= -1.0 && ndc.x <= 1.0 && ndc.y >= -1.0 && ndc.y <= 1.0;
            Ok((sx, sy, ndc.z, onscreen))
        }) {
            let _ = t.set("worldToScreen", f);
        }
    }

    // camera.screenToRay(sx,sy) -> ox,oy,oz, dx,dy,dz — a world-space ray from
    // the cursor (origin on the near plane, unit direction into the scene).
    {
        let v = view.clone();
        let sc = scene;
        if let Ok(f) = lua.create_function(move |_, (sx, sy): (f32, f32)| {
            let v = v.borrow();
            if !v.valid || v.vp_w <= 0.0 || v.vp_h <= 0.0 {
                return Ok((0.0f64, 0.0, 0.0, 0.0, 0.0, 1.0));
            }
            let (view_proj, cam_world) = live_view(&v, &sc);
            let nx = ((sx - v.vp_x) / v.vp_w) * 2.0 - 1.0;
            let ny = 1.0 - ((sy - v.vp_y) / v.vp_h) * 2.0;
            let inv = view_proj.inverse();
            let near = inv * Vec4::new(nx, ny, 0.0, 1.0); // wgpu near plane z=0
            let far = inv * Vec4::new(nx, ny, 1.0, 1.0);
            let np = near.truncate() / near.w; // camera-relative
            let fp = far.truncate() / far.w;
            let dir = (fp - np).normalize_or_zero();
            let o = cam_world + np.as_dvec3();
            Ok((o.x, o.y, o.z, dir.x as f64, dir.y as f64, dir.z as f64))
        }) {
            let _ = t.set("screenToRay", f);
        }
    }

    let _ = lua.globals().set("camera", t);
}

/// Every key `camera.transition`'s options table reads.
pub(crate) const TRANSITION_KEYS: &[&str] = &["seconds", "color"];

/// A `camera.transition` a script asked for this frame, for the host to hand
/// to the active 2D camera.
#[derive(Clone, Debug, PartialEq)]
pub struct CameraTransitionRequest {
    pub style: floptle_core::camera_rooms::TransitionStyle,
    pub seconds: Option<f32>,
    pub color: Option<[f32; 4]>,
    /// The function to run when the screen allows, by id. See
    /// [`floptle_core::camera2d::TransitionRun::callback`].
    pub callback: Option<u64>,
}

/// `camera.transition` state: what was asked for, the functions waiting for
/// their moment, and the ones whose moment has come.
#[derive(Default)]
pub struct CameraTransitions {
    pub(crate) requests: Vec<CameraTransitionRequest>,
    pub(crate) waiting: std::collections::HashMap<u64, mlua::RegistryKey>,
    pub(crate) due: Vec<u64>,
    pub(crate) next: u64,
    /// Is the active camera in a transition? Fed by the host each frame.
    pub(crate) active: bool,
}

impl CameraTransitions {
    /// Forget every waiting function (the scripts are going away).
    pub fn cancel_all(&mut self) {
        self.requests.clear();
        self.waiting.clear();
        self.due.clear();
        self.active = false;
    }
}

/// `camera.transition(style [, fn] [, { seconds =, color = }])` and
/// `camera.transitioning()`.
pub(crate) fn install_camera_transitions(lua: &Lua, state: Rc<RefCell<CameraTransitions>>) -> mlua::Result<()> {
    let t: mlua::Table = lua.globals().get("camera")?;
    let st = state.clone();
    t.set(
        "transition",
        lua.create_function(
            move |lua, (style, f, opts): (String, Option<mlua::Function>, Option<mlua::Table>)| {
                let style = crate::api::transition_style("camera.transition", &style)?;
                let (mut seconds, mut color) = (None, None);
                if let Some(o) = &opts {
                    crate::opts::check_keys(o, TRANSITION_KEYS, "camera.transition")?;
                    seconds = crate::opts::opt_num(o, "camera.transition", "seconds", 0.0, 30.0)?.map(|s| s as f32);
                    color = crate::api::color4("camera.transition", "color", o.get("color")?)?;
                }
                let mut s = st.borrow_mut();
                let callback = match f {
                    Some(f) => {
                        s.next += 1;
                        let id = s.next;
                        s.waiting.insert(id, lua.create_registry_value(f)?);
                        Some(id)
                    }
                    None => None,
                };
                s.requests.push(CameraTransitionRequest { style, seconds, color, callback });
                Ok(())
            },
        )?,
    )?;
    let st = state;
    t.set("transitioning", lua.create_function(move |_, ()| Ok(st.borrow().active))?)?;
    Ok(())
}

/// Run every transition function whose moment has come: frame pass only.
pub(crate) fn drain_transitions(
    lua: &Lua,
    state: &Rc<RefCell<CameraTransitions>>,
    logs: &Rc<RefCell<Vec<crate::ScriptLog>>>,
) {
    // Collected with the borrow held, called with it released: a door's
    // function may well start another transition.
    let ready: Vec<mlua::RegistryKey> = {
        let Ok(mut s) = state.try_borrow_mut() else { return };
        let due = std::mem::take(&mut s.due);
        due.into_iter().filter_map(|id| s.waiting.remove(&id)).collect()
    };
    for key in ready {
        let Ok(f) = lua.registry_value::<mlua::Function>(&key) else { continue };
        let _ = lua.remove_registry_value(key);
        if let Err(e) = f.call::<()>(()) {
            logs.borrow_mut().push(crate::ScriptLog {
                level: crate::LogLevel::Error,
                msg: format!("camera.transition callback: {e}"),
                source: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::{Quat, Vec3};

    /// Build a camera-relative view-projection exactly like `RenderCamera::view_proj`:
    /// projection * (rotation-only view), i.e. no translation.
    fn view_info(cam_world: [f64; 3], rot: Quat, w: f32, h: f32) -> ViewInfo {
        let proj = Mat4::perspective_rh(1.0, w / h, 0.1, 10_000.0);
        let view = Mat4::from_quat(rot.conjugate());
        ViewInfo {
            view_proj: (proj * view).to_cols_array(),
            cam_world,
            vp_x: 0.0,
            vp_y: 0.0,
            vp_w: w,
            vp_h: h,
            // The same 1.0 rad the projection above was built with, so
            // `pixelsPerUnit` and `worldToScreen` describe one camera.
            fov_y: 1.0,
            ortho_height: 0.0,
            valid: true,
            camera: None,
            proj: proj.to_cols_array(),
        }
    }

    /// `pixelsPerUnit` has to agree with the projection it came from: a metre
    /// at the camera's distance must measure the same as `worldToScreen` says
    /// it does. Otherwise a game snapping to it snaps to the wrong grid, which
    /// is exactly the hand-rolled constant this replaces.
    #[test]
    fn pixels_per_unit_matches_what_world_to_screen_measures() {
        // Camera 10 units back down +Z, looking at the origin.
        let lua = lua_with(view_info([0.0, 0.0, 10.0], Quat::IDENTITY, 800.0, 600.0));
        let px: f32 = lua.load("return camera.pixelsPerUnit()").eval().unwrap();

        // Measure the same metre by projecting two points a metre apart on the
        // plane the default distance refers to (the origin).
        let (ax, _, _, _): (f32, f32, f32, bool) =
            lua.load("return camera.worldToScreen(0, 0, 0)").eval().unwrap();
        let (bx, _, _, _): (f32, f32, f32, bool) =
            lua.load("return camera.worldToScreen(1, 0, 0)").eval().unwrap();
        let measured = (bx - ax).abs();
        assert!(
            (px - measured).abs() < 0.5,
            "pixelsPerUnit says {px} px/unit but projecting a unit measures {measured}"
        );

        // Twice as far away is half the size — the thing a flat game relies on.
        let far = lua_with(view_info([0.0, 0.0, 20.0], Quat::IDENTITY, 800.0, 600.0));
        let px_far: f32 = far.load("return camera.pixelsPerUnit()").eval().unwrap();
        assert!((px_far * 2.0 - px).abs() < 0.5, "{px_far} should be half of {px}");

        // An explicit distance overrides the default.
        let same: f32 = lua.load("return camera.pixelsPerUnit(20)").eval().unwrap();
        assert!((same - px_far).abs() < 0.5);
    }

    /// **An orthographic view is the same height at every distance.**
    ///
    /// `pixelsPerUnit` divided by `2 · d · tan(fov/2)`, and an orthographic
    /// camera's stand-in `fov_y` makes `tan(fov/2)` its half-height — so the
    /// answer came out scaled by the camera's distance from the origin, which
    /// has nothing to do with it. Reported from a real 2D project: a camera at
    /// z = 9.33 got an answer 9.33× too small, and only `pixelsPerUnit(1)` was
    /// usable.
    ///
    /// Checked against `worldToScreen`, the same way the perspective case is:
    /// the two describe one camera or one of them is lying.
    #[test]
    fn pixels_per_unit_ignores_distance_under_an_orthographic_camera() {
        // 800×600, ten world units tall, camera parked well back — the shape a
        // 2D project actually has.
        let (w, h, height) = (800.0f32, 600.0f32, 10.0f32);
        let proj = Mat4::orthographic_rh(
            -height * 0.5 * (w / h),
            height * 0.5 * (w / h),
            -height * 0.5,
            height * 0.5,
            -1000.0,
            1000.0,
        );
        let info = |z: f64| ViewInfo {
            view_proj: (proj * Mat4::from_quat(Quat::IDENTITY)).to_cols_array(),
            cam_world: [0.0, 0.0, z],
            vp_x: 0.0,
            vp_y: 0.0,
            vp_w: w,
            vp_h: h,
            fov_y: 2.0 * (height * 0.5).atan(),
            ortho_height: height,
            valid: true,
            camera: None,
            proj: proj.to_cols_array(),
        };

        let near = lua_with(info(9.33));
        let px: f32 = near.load("return camera.pixelsPerUnit()").eval().unwrap();
        assert!((px - h / height).abs() < 0.01, "{px} px/unit for a {height}-unit view of {h}px");

        // It must agree with what projecting a unit actually measures. Measured
        // up the Y axis, because `vp_h` is what the answer is in terms of.
        let (_, ay, _, _): (f32, f32, f32, bool) =
            near.load("return camera.worldToScreen(0, 0, 0)").eval().unwrap();
        let (_, by, _, _): (f32, f32, f32, bool) =
            near.load("return camera.worldToScreen(0, 1, 0)").eval().unwrap();
        assert!(
            (px - (by - ay).abs()).abs() < 0.5,
            "pixelsPerUnit says {px} but projecting a unit measures {}",
            (by - ay).abs()
        );

        // Distance is not in the answer — neither the camera's, nor one asked
        // for explicitly. That is what an orthographic projection means.
        let far: f32 = lua_with(info(400.0)).load("return camera.pixelsPerUnit()").eval().unwrap();
        assert!((far - px).abs() < 0.01, "moving the camera back changed {px} to {far}");
        let asked: f32 = near.load("return camera.pixelsPerUnit(37)").eval().unwrap();
        assert!((asked - px).abs() < 0.01, "an explicit distance changed {px} to {asked}");
    }

    fn lua_with(view: ViewInfo) -> Lua {
        let lua = Lua::new();
        install_camera_api(&lua, Rc::new(RefCell::new(view)), Rc::default());
        lua
    }

    #[test]
    fn optical_axis_point_lands_at_viewport_center() {
        // Camera far from the origin, looking down -Z; a point straight ahead
        // must project to the center regardless of the camera's world offset.
        let cam = [1000.0, -500.0, 300.0];
        let lua = lua_with(view_info(cam, Quat::IDENTITY, 800.0, 600.0));
        let target = format!(
            "return camera.worldToScreen({}, {}, {})",
            cam[0],
            cam[1],
            cam[2] - 10.0
        );
        let (sx, sy, _d, on): (f32, f32, f32, bool) = lua.load(&target).eval().unwrap();
        assert!(on, "point ahead must be on-screen");
        assert!((sx - 400.0).abs() < 0.5, "sx={sx} (want 400)");
        assert!((sy - 300.0).abs() < 0.5, "sy={sy} (want 300)");
    }

    #[test]
    fn behind_camera_is_offscreen() {
        let lua = lua_with(view_info([0.0, 0.0, 0.0], Quat::IDENTITY, 800.0, 600.0));
        // +Z is behind a -Z-looking camera.
        let (_sx, _sy, _d, on): (f32, f32, f32, bool) =
            lua.load("return camera.worldToScreen(0, 0, 10)").eval().unwrap();
        assert!(!on, "a point behind the camera must be off-screen");
    }

    #[test]
    fn screen_to_ray_round_trips_world_to_screen() {
        let cam = [10.0, 20.0, -30.0];
        let vi = view_info(cam, Quat::IDENTITY, 1280.0, 720.0);
        let lua = lua_with(vi);
        // A world point off-axis: project it, unproject the pixel, and the ray
        // must point from the camera straight at it.
        let p = [cam[0] + 4.0, cam[1] - 2.5, cam[2] - 40.0];
        let w2s = format!("return camera.worldToScreen({},{},{})", p[0], p[1], p[2]);
        let (sx, sy, _d, on): (f32, f32, f32, bool) = lua.load(&w2s).eval().unwrap();
        assert!(on);
        let s2r = format!("return camera.screenToRay({sx},{sy})");
        let (ox, oy, oz, dx, dy, dz): (f64, f64, f64, f64, f64, f64) =
            lua.load(&s2r).eval().unwrap();
        let origin = Vec3::new(ox as f32, oy as f32, oz as f32);
        let dir = Vec3::new(dx as f32, dy as f32, dz as f32).normalize();
        let to_p = (Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32) - origin).normalize();
        assert!(dir.dot(to_p) > 0.999, "ray {dir:?} should aim at the point {to_p:?}");
    }
}
