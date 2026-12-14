//! Viewport overlay visualization: world→screen projection and the wireframe
//! line builders for camera frustums, collider outlines (mesh, terrain
//! iso-surface, boxes, spheres, capsules), point-light and gravity-volume
//! gizmos. Everything returns plain screen-space (or model-space) line
//! segments; main.rs paints them with egui.

use floptle_core::math::{DVec3, Mat4, Quat, Vec2, Vec3, Vec4};

/// Project an absolute world point to physical-pixel screen space (camera-relative,
/// Adr-0015). Returns `None` when the point is behind the camera.
pub(crate) fn project(world: DVec3, cam_world: DVec3, vp: Mat4, w: f32, h: f32) -> Option<Vec2> {
    let rel = (world - cam_world).as_vec3();
    let clip = vp * rel.extend(1.0);
    if clip.w <= 1e-4 {
        return None;
    }
    let ndc = clip.truncate() / clip.w;
    Some(Vec2::new((ndc.x * 0.5 + 0.5) * w, (1.0 - (ndc.y * 0.5 + 0.5)) * h))
}

/// Project a script's `gizmo.*` commands into screen-space segments for one camera and
/// viewport. `origin` + `size` are physical pixels, so a docked Game tab passes its own
/// sub-rect while a full-window view passes `(0,0)` and the surface size.
///
/// Split out because the Game view can now draw these too: a hitbox you can only see
/// while not playing is the wrong way round for tuning one.
pub(crate) fn project_script_gizmos(
    cmds: &[floptle_script::GizmoCmd],
    cam_world: DVec3,
    vp: Mat4,
    origin: Vec2,
    size: Vec2,
    out: &mut Vec<(Vec2, Vec2, [f32; 3])>,
) {
    let mut seg = |a: DVec3, b: DVec3, color: [f32; 3]| {
        if let (Some(pa), Some(pb)) = (
            project(a, cam_world, vp, size.x, size.y),
            project(b, cam_world, vp, size.x, size.y),
        ) {
            out.push((origin + pa, origin + pb, color));
        }
    };
    let v3 = |p: [f32; 3]| DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64);
    for cmd in cmds {
        match *cmd {
            floptle_script::GizmoCmd::Line { a, b, color } => seg(v3(a), v3(b), color),
            floptle_script::GizmoCmd::Sphere { center, radius, color } => {
                // Three axis-aligned rings read as a sphere from any angle.
                let c = v3(center);
                let r = radius as f64;
                const N: usize = 20;
                for (u, v) in
                    [(DVec3::X, DVec3::Y), (DVec3::Y, DVec3::Z), (DVec3::X, DVec3::Z)]
                {
                    let mut prev = c + u * r;
                    for k in 1..=N {
                        let t = k as f64 / N as f64 * std::f64::consts::TAU;
                        let p = c + u * (r * t.cos()) + v * (r * t.sin());
                        seg(prev, p, color);
                        prev = p;
                    }
                }
            }
            floptle_script::GizmoCmd::Point { pos, size, color } => {
                let p = v3(pos);
                let h = size as f64 * 0.5;
                for off in [DVec3::X, DVec3::Y, DVec3::Z] {
                    seg(p - off * h, p + off * h, color);
                }
            }
        }
    }
}

/// Which world plane a drop lands on: `0` is x = 0, `1` the ground (y = 0),
/// `2` the 2D plane (z = 0).
///
/// The plane the view is square to. A view locked to the front, or a free
/// camera looking almost straight down −Z, is somebody building a 2D game, and
/// their sprites belong on z = 0 under the cursor. Aimed at the ground instead,
/// that ray ran parallel to it and the drop landed six units in front of the
/// camera, wherever that was.
pub(crate) fn drop_axis(lock: floptle_render::ViewLock, cam_rot: Quat) -> usize {
    use floptle_render::ViewLock;
    match lock {
        ViewLock::Front => 2,
        ViewLock::Side => 0,
        ViewLock::Top => 1,
        ViewLock::Free if (cam_rot * Vec3::NEG_Z).z.abs() > 0.9 => 2,
        ViewLock::Free => 1,
    }
}

/// The world point under `cursor` (physical px): its ray's hit on the plane
/// `axis` = 0 (see [`drop_axis`]), or ~6 units ahead of the camera if the ray
/// misses. `inv_vp` is the inverse of the camera's view-projection at this
/// `w`/`h` aspect.
pub(crate) fn cursor_ground(
    cam_world: DVec3,
    cam_rot: Quat,
    inv_vp: Mat4,
    w: f32,
    h: f32,
    cursor: Option<Vec2>,
    axis: usize,
) -> DVec3 {
    let fallback = cam_world + (cam_rot * Vec3::NEG_Z * 6.0).as_dvec3();
    let Some(cursor) = cursor else { return fallback };
    let ndc = Vec2::new(cursor.x / w * 2.0 - 1.0, 1.0 - cursor.y / h * 2.0);
    let near = inv_vp * Vec4::new(ndc.x, ndc.y, 0.0, 1.0);
    let far = inv_vp * Vec4::new(ndc.x, ndc.y, 1.0, 1.0);
    let ro = near.truncate() / near.w; // camera-relative
    let rd = (far.truncate() / far.w - ro).normalize();
    let (cam_a, ro_a, rd_a) = match axis {
        0 => (cam_world.x as f32, ro.x, rd.x),
        2 => (cam_world.z as f32, ro.z, rd.z),
        _ => (cam_world.y as f32, ro.y, rd.y),
    };
    if rd_a.abs() > 1e-4 {
        let t = -(cam_a + ro_a) / rd_a;
        if (0.1..1000.0).contains(&t) {
            let mut p = cam_world + (ro + rd * t).as_dvec3();
            // Exactly on the plane, not a float's width off it: a sprite at
            // z = 1e-7 sorts against one at z = 0 by an accident.
            match axis {
                0 => p.x = 0.0,
                2 => p.z = 0.0,
                _ => p.y = 0.0,
            }
            return p;
        }
    }
    fallback
}

/// The on-screen brush telegraph: a projected ring at the terrain hit point + a
/// surface-normal line, so you can see exactly where (and on what facing) a stroke
/// will land. Points are full-window physical pixels (divided by ppp when drawn).
#[derive(Default)]
pub(crate) struct TerrainViz {
    pub(crate) ring: Vec<Vec2>,
    pub(crate) normal: Option<(Vec2, Vec2)>,
}

/// A camera's frustum drawn in the viewport (screen-space px line pairs) so you can
/// see + position cameras. `active` is the camera holding play-mode authority.
pub(crate) struct CameraGizmo {
    pub(crate) lines: Vec<(Vec2, Vec2)>,
    pub(crate) active: bool,
}

/// Build a camera frustum's projected screen-space line segments (apex → 4 far
/// corners + the far rectangle), or empty if it doesn't project.
#[allow(clippy::too_many_arguments)]
pub(crate) fn camera_frustum_lines(
    pos: DVec3,
    rot: Quat,
    fov_y: f32,
    aspect: f32,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
    ortho_height: Option<f32>,
) -> Vec<(Vec2, Vec2)> {
    let fwd = rot * Vec3::NEG_Z;
    let up = rot * Vec3::Y;
    let right = rot * Vec3::X;
    let far = 2.2f32; // a compact visualization length, not the real far plane
    // An orthographic camera has no apex: its frame is the same rectangle at
    // every distance, so the gizmo is a BOX. Drawing the perspective cone for it
    // would say the shot narrows toward the camera, which is the one thing
    // choosing orthographic means it does not — and a gizmo that contradicts the
    // projection is worse than no gizmo, because people frame shots by it.
    let hh = match ortho_height {
        Some(height) => height * 0.5,
        None => far * (fov_y * 0.5).tan(),
    };
    let hw = hh * aspect.max(0.1);
    let rect_at = |d: f32| {
        let c = pos + (fwd * d).as_dvec3();
        [
            c + ((right * hw + up * hh).as_dvec3()),
            c + ((-right * hw + up * hh).as_dvec3()),
            c + ((-right * hw - up * hh).as_dvec3()),
            c + ((right * hw - up * hh).as_dvec3()),
        ]
    };
    let corners = rect_at(far);
    let pc: Vec<Option<Vec2>> = corners.iter().map(|&c| project(c, cam_world, vp, w, h)).collect();
    let mut lines = Vec::new();
    // The near end: the apex for a perspective camera, the near rect for an
    // orthographic one.
    let near: Vec<Option<Vec2>> = match ortho_height {
        Some(_) => rect_at(0.0).iter().map(|&c| project(c, cam_world, vp, w, h)).collect(),
        None => vec![project(pos, cam_world, vp, w, h); 4],
    };
    for i in 0..4 {
        if let (Some(a), Some(b)) = (near[i], pc[i]) {
            lines.push((a, b)); // apex/near corner → far corner
        }
        if let (Some(a), Some(b)) = (pc[i], pc[(i + 1) % 4]) {
            lines.push((a, b)); // far-rect edge
        }
        if ortho_height.is_some()
            && let (Some(a), Some(b)) = (near[i], near[(i + 1) % 4])
        {
            lines.push((a, b)); // near-rect edge — the box's other face
        }
    }
    lines
}

/// Model-local deduped triangle edges of an imported model — the mesh collider's
/// wireframe. Edges are deduped per part (shared triangle edges collapse) and a global
/// budget caps a dense map so the overlay stays a sane line count.
pub(crate) fn mesh_collider_wire_local(model: &floptle_assets::gltf_import::ImportedModel) -> Vec<(Vec3, Vec3)> {
    const MAX_EDGES: usize = 6000;
    let mut edges = Vec::new();
    for part in &model.parts {
        let vs = &part.mesh.vertices;
        let mut seen = std::collections::HashSet::new();
        for tri in part.mesh.indices.as_chunks::<3>().0 {
            for (a, b) in [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])] {
                if seen.insert((a.min(b), a.max(b))) {
                    edges.push((Vec3::from(vs[a as usize].pos), Vec3::from(vs[b as usize].pos)));
                    if edges.len() >= MAX_EDGES {
                        return edges;
                    }
                }
            }
        }
    }
    edges
}

/// World-space line segments tracing the terrain's collision iso-surface (where the SDF
/// crosses zero — exactly what the player collides with), via coarse Surface Nets: one
/// vertex per straddling cell (averaged edge crossings), connected to its +X/+Y/+Z
/// neighbors. `stride` sets coarseness (bigger = fewer lines). Cached by the caller and
/// projected to screen each frame.
/// The edges of the surface a terrain collides with, in the field's local
/// frame: the drawn triangles (`floptle_physics::drawn_surface`), each edge
/// once. Drawn over the terrain, this either lies exactly on the picture or
/// it does not — which is the whole question the toggle exists to answer.
pub(crate) fn terrain_collision_wire(field: &floptle_field::ChunkField) -> Vec<(Vec3, Vec3)> {
    let key = |p: Vec3| (p.x.to_bits(), p.y.to_bits(), p.z.to_bits());
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for tri in floptle_physics::drawn_surface(field) {
        for (a, b) in [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])] {
            let (ka, kb) = (key(a), key(b));
            let e = if ka < kb { (ka, kb) } else { (kb, ka) };
            if seen.insert(e) {
                out.push((a, b));
            }
        }
    }
    out
}

/// The field's own zero crossing, coarsely, from the shadow proxy — what the
/// collider sees when a terrain is set to collide with the field.
pub(crate) fn terrain_collider_wire(b: &floptle_field::BakedSdf, stride: u32) -> Vec<(Vec3, Vec3)> {
    let [w, h, d] = b.dims;
    let s = stride.max(1);
    if w < 2 || h < 2 || d < 2 {
        return Vec::new();
    }
    let dist = |x: u32, y: u32, z: u32| -> f32 {
        b.distance[((z.min(d - 1) * h + y.min(h - 1)) * w + x.min(w - 1)) as usize]
    };
    let gpos = |x: u32, y: u32, z: u32| -> Vec3 {
        let f = |i: u32, n: u32, c: f32, hf: f32| c - hf + (i as f32 + 0.5) / n as f32 * 2.0 * hf;
        Vec3::new(
            f(x.min(w - 1), w, b.center[0], b.half_extent[0]),
            f(y.min(h - 1), h, b.center[1], b.half_extent[1]),
            f(z.min(d - 1), d, b.center[2], b.half_extent[2]),
        )
    };
    // Coarse cell grid (each cell spans `s` voxels). One optional vertex per cell.
    let (cx_n, cy_n, cz_n) = ((w - 1) / s, (h - 1) / s, (d - 1) / s);
    let ci = |cx: u32, cy: u32, cz: u32| ((cz * cy_n + cy) * cx_n + cx) as usize;
    let mut verts: Vec<Option<Vec3>> = vec![None; (cx_n * cy_n * cz_n) as usize];
    // The 12 edges of a cube (corner index pairs), corners ordered (x,y,z) bit = 1<<axis.
    const EDGES: [(usize, usize); 12] =
        [(0, 1), (0, 2), (0, 4), (1, 3), (1, 5), (2, 3), (2, 6), (4, 5), (4, 6), (3, 7), (5, 7), (6, 7)];
    for cz in 0..cz_n {
        for cy in 0..cy_n {
            for cx in 0..cx_n {
                let (x0, y0, z0) = (cx * s, cy * s, cz * s);
                let corner = |k: usize| {
                    (x0 + (k as u32 & 1) * s, y0 + ((k as u32 >> 1) & 1) * s, z0 + ((k as u32 >> 2) & 1) * s)
                };
                let ds: [f32; 8] = std::array::from_fn(|k| {
                    let (x, y, z) = corner(k);
                    dist(x, y, z)
                });
                if ds.iter().all(|&v| v > 0.0) || ds.iter().all(|&v| v <= 0.0) {
                    continue; // doesn't straddle the surface
                }
                let cp: [Vec3; 8] = std::array::from_fn(|k| {
                    let (x, y, z) = corner(k);
                    gpos(x, y, z)
                });
                let mut acc = Vec3::ZERO;
                let mut n = 0.0f32;
                for (a, c) in EDGES {
                    if (ds[a] > 0.0) != (ds[c] > 0.0) {
                        let f = (ds[a] / (ds[a] - ds[c])).clamp(0.0, 1.0);
                        acc += cp[a].lerp(cp[c], f);
                        n += 1.0;
                    }
                }
                if n > 0.0 {
                    verts[ci(cx, cy, cz)] = Some(acc / n);
                }
            }
        }
    }
    // Connect each cell's vertex to its +X/+Y/+Z neighbour (a surface-conforming net).
    let mut segs = Vec::new();
    for cz in 0..cz_n {
        for cy in 0..cy_n {
            for cx in 0..cx_n {
                let Some(v) = verts[ci(cx, cy, cz)] else { continue };
                if cx + 1 < cx_n
                    && let Some(v2) = verts[ci(cx + 1, cy, cz)] {
                        segs.push((v, v2));
                    }
                if cy + 1 < cy_n
                    && let Some(v2) = verts[ci(cx, cy + 1, cz)] {
                        segs.push((v, v2));
                    }
                if cz + 1 < cz_n
                    && let Some(v2) = verts[ci(cx, cy, cz + 1)] {
                        segs.push((v, v2));
                    }
            }
        }
    }
    segs
}

/// Build a light's projected gizmo: the shape it emits from, plus a horizontal
/// ring at its `range` (so its reach on the ground is visible). Empty if it
/// doesn't project in front of the camera.
///
/// Drawing the emitter at its real size and facing is the whole point. A rect
/// light aimed at the wall behind it lights nothing, and there is no way to see
/// that in the finished picture — the room is just dark, and the light looks
/// like it is on.
#[allow(clippy::too_many_arguments)]
pub(crate) fn point_light_lines(
    pos: DVec3,
    rot: Quat,
    scale: Vec3,
    range: f32,
    shape: floptle_core::LightShape,
    // The full cone angle in degrees; `OMNI_ANGLE` and up draws no cone.
    spot_angle: f32,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Vec<(Vec2, Vec2)> {
    use floptle_core::LightShape as LS;
    let mut lines = Vec::new();
    let seg = |a: DVec3, b: DVec3, lines: &mut Vec<(Vec2, Vec2)>| {
        if let (Some(p0), Some(p1)) = (
            project(a, cam_world, vp, w, h),
            project(b, cam_world, vp, w, h),
        ) {
            lines.push((p0, p1));
        }
    };
    let ax = |v: DVec3| rot.as_dquat() * v;
    let sx = scale.x.abs() as f64;
    let sy = scale.y.abs() as f64;
    let su = scale.x.abs().max(scale.y.abs()).max(scale.z.abs()) as f64;
    // A ring of `n` segments about `pos` in the plane spanned by `u` and `v`.
    let ring = |u: DVec3, v: DVec3, r: f64, n: usize, lines: &mut Vec<(Vec2, Vec2)>| {
        let mut prev = pos + u * r;
        for i in 1..=n {
            let a = (i as f64 / n as f64) * std::f64::consts::TAU;
            let p = pos + u * (a.cos() * r) + v * (a.sin() * r);
            if let (Some(p0), Some(p1)) = (
                project(prev, cam_world, vp, w, h),
                project(p, cam_world, vp, w, h),
            ) {
                lines.push((p0, p1));
            }
            prev = p;
        }
    };
    match shape {
        LS::Point => {
            let s = 0.5; // cross half-size (world units)
            for a in [DVec3::X, DVec3::Y, DVec3::Z] {
                seg(pos - a * s, pos + a * s, &mut lines);
            }
        }
        LS::Sphere { radius } => {
            let r = (radius as f64 * su).max(0.01);
            ring(DVec3::X, DVec3::Y, r, 20, &mut lines);
            ring(DVec3::Y, DVec3::Z, r, 20, &mut lines);
            ring(DVec3::Z, DVec3::X, r, 20, &mut lines);
        }
        LS::Rect { width, height, two_sided } => {
            let hx = ax(DVec3::X) * (width as f64 * 0.5 * sx).max(0.001);
            let hy = ax(DVec3::Y) * (height as f64 * 0.5 * sy).max(0.001);
            let c = [pos - hx - hy, pos + hx - hy, pos + hx + hy, pos - hx + hy];
            for i in 0..4 {
                seg(c[i], c[(i + 1) % 4], &mut lines);
            }
            // The facing arrow: which way it actually lights. Both ways when
            // it is two-sided, because that is a different light.
            let reach = (width.max(height) as f64 * 0.5).max(0.3);
            let fwd = ax(DVec3::NEG_Z) * reach;
            seg(pos, pos + fwd, &mut lines);
            if two_sided {
                seg(pos, pos - fwd, &mut lines);
            }
        }
        LS::Disk { radius, two_sided } => {
            let r = (radius as f64 * su).max(0.001);
            ring(ax(DVec3::X), ax(DVec3::Y), r, 24, &mut lines);
            let fwd = ax(DVec3::NEG_Z) * r.max(0.3);
            seg(pos, pos + fwd, &mut lines);
            if two_sided {
                seg(pos, pos - fwd, &mut lines);
            }
        }
        LS::Tube { length, radius } => {
            let half = ax(DVec3::X) * (length as f64 * 0.5 * sx).max(0.001);
            let r = (radius as f64 * su).max(0.001);
            let u = ax(DVec3::Y) * r;
            let v = ax(DVec3::Z) * r;
            for (a, b) in [(u, v), (-u, v), (u, -v), (-u, -v)] {
                let off = a + b;
                seg(pos - half + off, pos + half + off, &mut lines);
            }
            ring(ax(DVec3::Y), ax(DVec3::Z), r, 16, &mut lines);
        }
    }
    let r = range.clamp(0.2, 500.0) as f64;
    // AN aimed lamp draws its cone, not a ring around itself. The ring says
    // "this reaches this far in every direction", which for a spot is exactly
    // the thing that is not true — and a spot pointed at the ceiling looks
    // identical to one pointed at the floor if all you can see is a circle.
    if floptle_core::is_spot(spot_angle) {
        let half = (spot_angle.clamp(floptle_core::MIN_SPOT_ANGLE, floptle_core::OMNI_ANGLE) * 0.5)
            as f64;
        let fwd = ax(DVec3::NEG_Z);
        let up = ax(DVec3::Y);
        let right = ax(DVec3::X);
        // The cone at its range: how wide the beam is where it stops.
        let spread = half.to_radians().tan().min(64.0) * r;
        let centre = pos + fwd * r;
        // Four ribs at the diagonals as well as the axes, so the cone reads as a
        // cone from any angle rather than collapsing to a triangle edge-on.
        let mut prev: Option<Vec2> = None;
        let segs = 24;
        for i in 0..=segs {
            let a = (i as f64 / segs as f64) * std::f64::consts::TAU;
            let p = centre + right * (a.cos() * spread) + up * (a.sin() * spread);
            let cp = project(p, cam_world, vp, w, h);
            if let (Some(a0), Some(a1)) = (prev, cp) {
                lines.push((a0, a1));
            }
            prev = cp;
            if i % (segs / 4) == 0 {
                seg(pos, p, &mut lines);
            }
        }
        return lines;
    }
    let segs = 28;
    let mut prev = project(pos + DVec3::new(r, 0.0, 0.0), cam_world, vp, w, h);
    for i in 1..=segs {
        let a = (i as f64 / segs as f64) * std::f64::consts::TAU;
        let p = project(pos + DVec3::new(a.cos() * r, 0.0, a.sin() * r), cam_world, vp, w, h);
        if let (Some(pp), Some(cp)) = (prev, p) {
            lines.push((pp, cp));
        }
        prev = p;
    }
    lines
}

/// Directional ("sun") light gizmo: a small sun disc with radiating spokes, plus a
/// bundle of parallel rays flowing along −`dir` (the way the light travels) to `anchor`,
/// each capped with an arrowhead. `dir` points toward the sun (matches `Light.direction`).
/// The directional light has no world position, so callers anchor it in front of the
/// camera. All-`DVec3` so it stays precise under floating origin. Empty if the
/// direction is degenerate or nothing projects in front of the camera.
pub(crate) fn light_dir_lines(
    anchor: DVec3,
    dir: Vec3,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Vec<(Vec2, Vec2)> {
    let d = dir.normalize_or_zero().as_dvec3();
    if d.length_squared() < 1e-9 {
        return Vec::new();
    }
    let mut lines: Vec<(Vec2, Vec2)> = Vec::new();
    let push = |a: DVec3, b: DVec3, lines: &mut Vec<(Vec2, Vec2)>| {
        if let (Some(p0), Some(p1)) =
            (project(a, cam_world, vp, w, h), project(b, cam_world, vp, w, h))
        {
            lines.push((p0, p1));
        }
    };
    // Orthonormal basis around the light direction.
    let refv = if d.y.abs() > 0.9 { DVec3::X } else { DVec3::Y };
    let side = d.cross(refv).normalize();
    let up = side.cross(d);
    // Sun disc sits a few units toward the sun from the anchor.
    let sun = anchor + d * 3.0;
    let r = 0.5;
    let segs = 24;
    let disc = |a: f64| -> DVec3 { sun + side * (a.cos() * r) + up * (a.sin() * r) };
    let mut prev = disc(0.0);
    for i in 1..=segs {
        let p = disc(i as f64 / segs as f64 * std::f64::consts::TAU);
        push(prev, p, &mut lines);
        prev = p;
    }
    // Short spokes radiating from the disc (the "sun" read).
    for i in 0..8 {
        let a = i as f64 / 8.0 * std::f64::consts::TAU;
        let dirp = side * a.cos() + up * a.sin();
        push(sun + dirp * (r * 1.2), sun + dirp * (r * 1.7), &mut lines);
    }
    // Parallel rays flowing sun → anchor (along −d), each with a 4-line arrowhead.
    let flow = -d;
    let barb = 0.22;
    for (ox, oy) in [(0.0, 0.0), (0.7, 0.0), (-0.7, 0.0), (0.0, 0.7), (0.0, -0.7)] {
        let off = side * ox + up * oy;
        let base = sun + off;
        let tip = anchor + off;
        push(base, tip, &mut lines);
        for hd in [side, -side, up, -up] {
            push(tip, tip - flow * barb + hd * (barb * 0.6), &mut lines);
        }
    }
    lines
}

/// Build a gravity-volume gizmo: a radial well is a 3-ring sphere wireframe at its
/// `radius`; a Down volume is a downward arrow. Empty if it doesn't project.
/// Three great circles around a point — the shape of "this reaches that far".
///
/// For the radii nobody can see: how far a sound carries, where it starts to
/// fade. Those are numbers in a panel, and a number in a panel is a guess until
/// you can see where it lands in the room you are standing in.
pub(crate) fn radius_rings(
    pos: DVec3,
    radius: f32,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Vec<(Vec2, Vec2)> {
    let mut lines = Vec::new();
    if !radius.is_finite() || radius <= 0.0 {
        return lines;
    }
    let r = radius.min(100_000.0) as f64;
    const SEGS: usize = 32;
    for plane in 0..3 {
        let ring = |a: f64| -> DVec3 {
            let (c, s) = (a.cos() * r, a.sin() * r);
            match plane {
                0 => DVec3::new(c, 0.0, s),
                1 => DVec3::new(c, s, 0.0),
                _ => DVec3::new(0.0, c, s),
            }
        };
        let mut prev = project(pos + ring(0.0), cam_world, vp, w, h);
        for i in 1..=SEGS {
            let p = project(
                pos + ring((i as f64 / SEGS as f64) * std::f64::consts::TAU),
                cam_world,
                vp,
                w,
                h,
            );
            if let (Some(pp), Some(cp)) = (prev, p) {
                lines.push((pp, cp));
            }
            prev = p;
        }
    }
    lines
}

pub(crate) fn gravity_volume_lines(
    pos: DVec3,
    radial: bool,
    radius: f32,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Vec<(Vec2, Vec2)> {
    let mut lines = Vec::new();
    if radial {
        let r = radius.clamp(0.2, 500.0) as f64;
        let segs = 28;
        for plane in 0..3 {
            let ring = |a: f64| -> DVec3 {
                let (c, s) = (a.cos() * r, a.sin() * r);
                match plane {
                    0 => DVec3::new(c, 0.0, s), // XZ (ground)
                    1 => DVec3::new(c, s, 0.0), // XY
                    _ => DVec3::new(0.0, c, s), // YZ
                }
            };
            let mut prev = project(pos + ring(0.0), cam_world, vp, w, h);
            for i in 1..=segs {
                let p = project(pos + ring((i as f64 / segs as f64) * std::f64::consts::TAU), cam_world, vp, w, h);
                if let (Some(pp), Some(cp)) = (prev, p) {
                    lines.push((pp, cp));
                }
                prev = p;
            }
        }
    } else {
        let top = project(pos + DVec3::new(0.0, 1.0, 0.0), cam_world, vp, w, h);
        let bot = project(pos + DVec3::new(0.0, -1.2, 0.0), cam_world, vp, w, h);
        if let (Some(a), Some(b)) = (top, bot) {
            lines.push((a, b));
        }
        for dx in [-0.35, 0.35] {
            let head = project(pos + DVec3::new(dx, -0.55, 0.0), cam_world, vp, w, h);
            if let (Some(a), Some(b)) = (bot, head) {
                lines.push((a, b));
            }
        }
    }
    lines
}

/// Build a world-axis-aligned box wireframe (12 edges) centered at `center` with the
/// given world half-extents — the outline of a `BodyKind::Box` collider (which the
/// solver treats as axis-aligned).
/// The Scene view's baked-GI probe dots: each probe projected to screen with the
/// colour it baked, plus a flag for probes the leak test has thrown away.
///
/// Seeing the probes is not decoration. A grid too coarse for the room, a volume
/// nudged half out of the level, or a row of probes buried in the floor are all
/// invisible in the final picture — they only make the light quietly wrong — and
/// all three are obvious the instant the probes are drawn.
#[allow(clippy::too_many_arguments)]
pub(crate) fn probe_dots(
    baked: &floptle_gi::BakedGi,
    center: DVec3,
    leak: f32,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
    out: &mut Vec<(Vec2, [f32; 3], bool)>,
) {
    let sp = baked.grid.spacing();
    let min_sp = sp[0].min(sp[1]).min(sp[2]).max(1e-4);
    let origin = Vec3::from(baked.grid.center);
    for (i, p) in baked.probes.iter().enumerate() {
        let local = baked.grid.probe_world(i) - origin;
        let world = center + DVec3::new(local.x as f64, local.y as f64, local.z as f64);
        let Some(s) = project(world, cam_world, vp, w, h) else { continue };
        // Its light as an upward-facing surface would see it — the direction
        // most easily compared against the floor underneath the probe.
        let e = p.sh.irradiance(Vec3::Y);
        let dead = leak > 0.0 && p.nearest < leak * 0.20 * min_sp;
        out.push((s, e, dead));
    }
}

/// A fully-saturated colour from a hue in 0..1.
///
/// For telling groups apart rather than for looking pretty: kept bright and
/// even so no group reads as more important than another, and so a group never
/// comes out near the background.
pub(crate) fn hue_rgb(h: f32) -> [f32; 3] {
    let h = h.rem_euclid(1.0) * 6.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    // Lifted off pure saturation so a thin line stays legible over dark ground.
    [r * 0.75 + 0.25, g * 0.75 + 0.25, b * 0.75 + 0.25]
}

pub(crate) fn box_lines(
    center: DVec3,
    half: Vec3,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Vec<(Vec2, Vec2)> {
    let hd = DVec3::new(half.x.max(0.01) as f64, half.y.max(0.01) as f64, half.z.max(0.01) as f64);
    let signs = [
        (-1.0, -1.0, -1.0), (1.0, -1.0, -1.0), (1.0, -1.0, 1.0), (-1.0, -1.0, 1.0), // bottom
        (-1.0, 1.0, -1.0), (1.0, 1.0, -1.0), (1.0, 1.0, 1.0), (-1.0, 1.0, 1.0), // top
    ];
    let corners: Vec<Option<Vec2>> = signs
        .iter()
        .map(|&(sx, sy, sz)| {
            project(center + DVec3::new(sx * hd.x, sy * hd.y, sz * hd.z), cam_world, vp, w, h)
        })
        .collect();
    // bottom loop, top loop, and the four vertical edges connecting them.
    let edges = [
        (0, 1), (1, 2), (2, 3), (3, 0),
        (4, 5), (5, 6), (6, 7), (7, 4),
        (0, 4), (1, 5), (2, 6), (3, 7),
    ];
    let mut lines = Vec::new();
    for &(a, b) in &edges {
        if let (Some(pa), Some(pb)) = (corners[a], corners[b]) {
            lines.push((pa, pb));
        }
    }
    lines
}

/// A flat rectangle `[min x, min y, max x, max y]` at depth `z`: four edges.
/// A rectangle with no width or height (a section too small for the view, on
/// that axis) is still drawn, as the line the camera is held on.
pub(crate) fn rect_lines(r: [f64; 4], z: f64, cam_world: DVec3, vp: Mat4, w: f32, h: f32) -> Vec<(Vec2, Vec2)> {
    let c = [
        DVec3::new(r[0], r[1], z),
        DVec3::new(r[2], r[1], z),
        DVec3::new(r[2], r[3], z),
        DVec3::new(r[0], r[3], z),
    ];
    let p: Vec<Option<Vec2>> = c.iter().map(|q| project(*q, cam_world, vp, w, h)).collect();
    let mut lines = Vec::new();
    for i in 0..4 {
        if let (Some(a), Some(b)) = (p[i], p[(i + 1) % 4]) {
            lines.push((a, b));
        }
    }
    lines
}

/// A nav link: the line an agent crosses, with an arrowhead at each end it can
/// be entered from.
///
/// The arrowheads are the whole point of drawing it as anything other than a
/// line. A one-way drop and a two-way ladder are the same two points, and which
/// one a link is decides whether a level is a loop or a trap — so the direction
/// has to be visible without opening the Inspector.
pub(crate) fn link_lines(
    from: DVec3,
    to: DVec3,
    both_ways: bool,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Vec<(Vec2, Vec2)> {
    let mut lines = Vec::new();
    let span = to - from;
    let len = span.length();
    if !len.is_finite() || len <= 1e-4 {
        return lines;
    }
    let dir = span / len;
    // The perpendicular frame and both mark sizes depend only on the link, so
    // they are worked out once rather than per end.
    let side = if dir.y.abs() > 0.9 { DVec3::X } else { DVec3::Y.cross(dir).normalize() };
    let up = dir.cross(side);
    let r = (len * 0.06).clamp(0.05, 0.35);
    let wing = (len * 0.05).clamp(0.04, 0.3);
    // A cross at each mouth, so an end that lands on nothing is obvious as a
    // mark hanging in the air rather than as a line that stops early.
    for (at, sign) in [(from, 1.0), (to, -1.0)] {
        let Some(tip) = project(at, cam_world, vp, w, h) else { continue };
        for axis in [side, up] {
            if let (Some(a), Some(b)) = (
                project(at + axis * r, cam_world, vp, w, h),
                project(at - axis * r, cam_world, vp, w, h),
            ) {
                lines.push((a, b));
            }
        }
        // The arrowhead, drawn only at an end you can arrive at: four barbs
        // back from the tip, one per perpendicular direction.
        if sign < 0.0 || both_ways {
            let back = at + dir * (len * 0.12 * sign);
            for off in [side * wing, -side * wing, up * wing, -up * wing] {
                if let Some(b) = project(back + off, cam_world, vp, w, h) {
                    lines.push((tip, b));
                }
            }
        }
    }
    if let (Some(a), Some(b)) =
        (project(from, cam_world, vp, w, h), project(to, cam_world, vp, w, h))
    {
        lines.push((a, b));
    }
    lines
}

/// Oriented box wireframe (12 edges): the 8 corners of a ±`half` cube transformed by
/// `m` (a node's world matrix), so the box follows the node's rotation + scale — the
/// outline of a static `Collidable` Cube's box collider.
pub(crate) fn oriented_box_lines(
    m: Mat4,
    half: f32,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Vec<(Vec2, Vec2)> {
    let signs: [(f32, f32, f32); 8] = [
        (-1.0, -1.0, -1.0), (1.0, -1.0, -1.0), (1.0, -1.0, 1.0), (-1.0, -1.0, 1.0),
        (-1.0, 1.0, -1.0), (1.0, 1.0, -1.0), (1.0, 1.0, 1.0), (-1.0, 1.0, 1.0),
    ];
    let corners: Vec<Option<Vec2>> = signs
        .iter()
        .map(|&(sx, sy, sz)| {
            let lp = Vec3::new(sx * half, sy * half, sz * half);
            project(m.transform_point3(lp).as_dvec3(), cam_world, vp, w, h)
        })
        .collect();
    let edges = [
        (0, 1), (1, 2), (2, 3), (3, 0),
        (4, 5), (5, 6), (6, 7), (7, 4),
        (0, 4), (1, 5), (2, 6), (3, 7),
    ];
    let mut lines = Vec::new();
    for &(a, b) in &edges {
        if let (Some(pa), Some(pb)) = (corners[a], corners[b]) {
            lines.push((pa, pb));
        }
    }
    lines
}

/// Build a rigidbody collider outline: a 3-ring wireframe sphere, or a capsule (two
/// end rings + side connectors + cap arcs). Y-up (the editor doesn't tilt the gizmo).
#[allow(clippy::too_many_arguments)]
pub(crate) fn rigidbody_lines(
    pos: DVec3,
    capsule: bool,
    radius: f32,
    height: f32,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Vec<(Vec2, Vec2)> {
    let mut lines = Vec::new();
    let r = radius.max(0.02) as f64;
    let segs = 24;
    let ring = |center: DVec3, plane: u8, out: &mut Vec<(Vec2, Vec2)>| {
        let at = |a: f64| -> DVec3 {
            let (c, s) = (a.cos() * r, a.sin() * r);
            match plane {
                0 => DVec3::new(c, 0.0, s), // XZ
                1 => DVec3::new(c, s, 0.0), // XY
                _ => DVec3::new(0.0, c, s), // YZ
            }
        };
        let mut prev = project(center + at(0.0), cam_world, vp, w, h);
        for i in 1..=segs {
            let p = project(center + at((i as f64 / segs as f64) * std::f64::consts::TAU), cam_world, vp, w, h);
            if let (Some(a), Some(b)) = (prev, p) {
                out.push((a, b));
            }
            prev = p;
        }
    };
    if capsule {
        let half = ((height.max(2.0 * radius) as f64) * 0.5 - r).max(0.0);
        let top = pos + DVec3::new(0.0, half, 0.0);
        let bot = pos - DVec3::new(0.0, half, 0.0);
        ring(top, 0, &mut lines);
        ring(bot, 0, &mut lines);
        ring(top, 1, &mut lines);
        ring(bot, 1, &mut lines);
        for (dx, dz) in [(r, 0.0), (-r, 0.0), (0.0, r), (0.0, -r)] {
            let a = project(top + DVec3::new(dx, 0.0, dz), cam_world, vp, w, h);
            let b = project(bot + DVec3::new(dx, 0.0, dz), cam_world, vp, w, h);
            if let (Some(a), Some(b)) = (a, b) {
                lines.push((a, b));
            }
        }
    } else {
        ring(pos, 0, &mut lines);
        ring(pos, 1, &mut lines);
        ring(pos, 2, &mut lines);
    }
    lines
}

// ---- particle emitter + force gizmos ------------------------------------
// Visualize the selected particle track: where particles are born (the emit shape,
// warm) and which way they head / what forces push them (arrows). Geometry mirrors
// `floptle_vfx::sim::sample_shape` exactly so the gizmo matches what emits.

/// A particle emitter's birth shape, decoupled from the scene doc types. Cone `angle`
/// is in degrees (half-angle of the spread cone about +Y), matching `EmitShape::Cone`.
pub(crate) enum EmitterViz {
    Point,
    Cone { angle: f32, radius: f32 },
    Sphere { radius: f32 },
    Edge { length: f32 },
    Ring { radius: f32 },
    Box { size: Vec3 },
}

/// A steady force on a track's particles, for the viewport arrow(s).
pub(crate) enum ForceViz {
    Directional { dir: Vec3 },
    Point { center: Vec3, attract: bool },
    Vortex { center: Vec3, axis: Vec3 },
}

const PG_SHAPE: [f32; 3] = [0.98, 0.62, 0.25]; // emitter birth shape (warm orange)
const PG_EMIT: [f32; 3] = [0.40, 0.95, 0.75]; // emit direction (cyan-green)
const PG_FORCE: [f32; 3] = [0.95, 0.50, 0.90]; // force fields (magenta)

/// Project a node-local point through world matrix `m` (camera-relative).
fn plocal(m: Mat4, p: Vec3, cam_world: DVec3, vp: Mat4, w: f32, h: f32) -> Option<Vec2> {
    project(m.transform_point3(p).as_dvec3(), cam_world, vp, w, h)
}

/// Push one local segment (a→b) if both ends project.
#[allow(clippy::too_many_arguments)]
fn seg3(
    out: &mut Vec<(Vec2, Vec2, [f32; 3])>, m: Mat4, a: Vec3, b: Vec3, col: [f32; 3],
    cam_world: DVec3, vp: Mat4, w: f32, h: f32,
) {
    if let (Some(pa), Some(pb)) = (plocal(m, a, cam_world, vp, w, h), plocal(m, b, cam_world, vp, w, h)) {
        out.push((pa, pb, col));
    }
}

/// Push a ring of `radius` in a local plane (0=XZ, 1=XY, 2=YZ) centered at local `c`.
#[allow(clippy::too_many_arguments)]
fn push_ring(
    out: &mut Vec<(Vec2, Vec2, [f32; 3])>, m: Mat4, c: Vec3, radius: f32, plane: u8, col: [f32; 3],
    cam_world: DVec3, vp: Mat4, w: f32, h: f32,
) {
    let segs = 28;
    let at = |a: f32| -> Vec3 {
        let (s, co) = (a.sin() * radius, a.cos() * radius);
        c + match plane {
            0 => Vec3::new(co, 0.0, s),
            1 => Vec3::new(co, s, 0.0),
            _ => Vec3::new(0.0, co, s),
        }
    };
    let mut prev = plocal(m, at(0.0), cam_world, vp, w, h);
    for i in 1..=segs {
        let p = plocal(m, at(i as f32 / segs as f32 * std::f32::consts::TAU), cam_world, vp, w, h);
        if let (Some(a), Some(b)) = (prev, p) {
            out.push((a, b, col));
        }
        prev = p;
    }
}

/// Push a shafted arrow from local `base` along local `dir` of `len`, with a 4-line head.
#[allow(clippy::too_many_arguments)]
fn push_arrow(
    out: &mut Vec<(Vec2, Vec2, [f32; 3])>, m: Mat4, base: Vec3, dir: Vec3, len: f32, col: [f32; 3],
    cam_world: DVec3, vp: Mat4, w: f32, h: f32,
) {
    if dir.length_squared() < 1e-10 {
        return;
    }
    let d = dir.normalize();
    let tip = base + d * len;
    let refv = if d.y.abs() > 0.9 { Vec3::X } else { Vec3::Y };
    let side = d.cross(refv).normalize();
    let up = side.cross(d);
    let barb = (len * 0.25).max(0.04);
    seg3(out, m, base, tip, col, cam_world, vp, w, h);
    for hd in [
        tip - d * barb + side * barb * 0.6,
        tip - d * barb - side * barb * 0.6,
        tip - d * barb + up * barb * 0.6,
        tip - d * barb - up * barb * 0.6,
    ] {
        seg3(out, m, tip, hd, col, cam_world, vp, w, h);
    }
}

/// Build the selected particle track's emitter-shape + emit-direction + force gizmos,
/// as colored screen-space line segments. `m_shape` is the emitter node's world matrix
/// (birth is always emitter-local); `m_force` is the frame the forces act in
/// (emitter-local for `Space::Local`, translation-only world/anchor for `Space::World`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn particle_gizmo_lines(
    shape: &EmitterViz, forces: &[ForceViz], m_shape: Mat4, m_force: Mat4,
    cam_world: DVec3, vp: Mat4, w: f32, h: f32,
) -> Vec<(Vec2, Vec2, [f32; 3])> {
    use std::f32::consts::TAU;
    let mut out = Vec::new();
    let m = m_shape;
    match *shape {
        EmitterViz::Point => {
            let s = 0.12;
            for a in [Vec3::X, Vec3::Y, Vec3::Z] {
                seg3(&mut out, m, -a * s, a * s, PG_SHAPE, cam_world, vp, w, h);
            }
            push_arrow(&mut out, m, Vec3::ZERO, Vec3::Y, 0.6, PG_EMIT, cam_world, vp, w, h);
        }
        EmitterViz::Sphere { radius } => {
            let r = radius.max(0.01);
            for plane in 0..3 {
                push_ring(&mut out, m, Vec3::ZERO, r, plane, PG_SHAPE, cam_world, vp, w, h);
            }
        }
        EmitterViz::Ring { radius } => {
            let r = radius.max(0.01);
            push_ring(&mut out, m, Vec3::ZERO, r, 0, PG_SHAPE, cam_world, vp, w, h);
            for i in 0..8 {
                let a = i as f32 / 8.0 * TAU;
                let d = Vec3::new(a.cos(), 0.0, a.sin());
                seg3(&mut out, m, d * r, d * (r + 0.2), PG_EMIT, cam_world, vp, w, h);
            }
        }
        EmitterViz::Edge { length } => {
            let hx = (length * 0.5).max(0.01);
            seg3(&mut out, m, Vec3::new(-hx, 0.0, 0.0), Vec3::new(hx, 0.0, 0.0), PG_SHAPE, cam_world, vp, w, h);
            for x in [-hx, 0.0, hx] {
                push_arrow(&mut out, m, Vec3::new(x, 0.0, 0.0), Vec3::Z, 0.35, PG_EMIT, cam_world, vp, w, h);
            }
        }
        EmitterViz::Box { size } => {
            let hx = (size * 0.5).max(Vec3::splat(0.01));
            let c = |i: u32| Vec3::new(
                if i & 1 == 0 { -hx.x } else { hx.x },
                if i & 2 == 0 { -hx.y } else { hx.y },
                if i & 4 == 0 { -hx.z } else { hx.z },
            );
            for i in 0..8u32 {
                for bit in [1u32, 2, 4] {
                    if i & bit == 0 {
                        seg3(&mut out, m, c(i), c(i | bit), PG_SHAPE, cam_world, vp, w, h);
                    }
                }
            }
            push_arrow(&mut out, m, Vec3::ZERO, Vec3::Y, (hx.y * 0.8).max(0.3), PG_EMIT, cam_world, vp, w, h);
        }
        EmitterViz::Cone { angle, radius } => {
            let r = radius.max(0.0);
            if r > 0.001 {
                push_ring(&mut out, m, Vec3::ZERO, r, 0, PG_SHAPE, cam_world, vp, w, h);
            }
            let l = (r * 2.5).max(0.7);
            let half = angle.to_radians().clamp(0.0, std::f32::consts::PI * 0.5);
            let (st, ct) = (half.sin(), half.cos());
            for i in 0..4 {
                let ph = i as f32 / 4.0 * TAU;
                let d = Vec3::new(st * ph.cos(), ct, st * ph.sin());
                seg3(&mut out, m, Vec3::ZERO, d * l, PG_EMIT, cam_world, vp, w, h);
            }
            push_ring(&mut out, m, Vec3::new(0.0, l * ct, 0.0), l * st, 0, PG_EMIT, cam_world, vp, w, h);
        }
    }
    for f in forces {
        match *f {
            ForceViz::Directional { dir } => {
                push_arrow(&mut out, m_force, Vec3::ZERO, dir, 0.9, PG_FORCE, cam_world, vp, w, h);
            }
            ForceViz::Point { center, attract } => {
                let s = 0.12;
                for a in [Vec3::X, Vec3::Y, Vec3::Z] {
                    seg3(&mut out, m_force, center - a * s, center + a * s, PG_FORCE, cam_world, vp, w, h);
                }
                for a in [Vec3::X, Vec3::NEG_X, Vec3::Z, Vec3::NEG_Z] {
                    // Attractor: arrows point in toward the center; repeller: out.
                    let (base, dir) =
                        if attract { (center + a * 0.6, -a) } else { (center + a * 0.28, a) };
                    push_arrow(&mut out, m_force, base, dir, 0.32, PG_FORCE, cam_world, vp, w, h);
                }
            }
            ForceViz::Vortex { center, axis } => {
                push_arrow(&mut out, m_force, center, axis, 0.8, PG_FORCE, cam_world, vp, w, h);
                push_ring(&mut out, m_force, center, 0.4, 0, PG_FORCE, cam_world, vp, w, h);
            }
        }
    }
    out
}

// ---- the rig, in the viewport ------------------------------------------------

/// How near the cursor has to be to a joint, in physical pixels, to pick it.
/// Roughly a fingertip at 100% scale — bones are small and often overlapping,
/// so this is the difference between "clickable" and "a game of darts".
pub(crate) const BONE_PICK_PX: f32 = 12.0;

/// The narrowest a bone's body is ever allowed to be for picking, in physical
/// pixels. A bone drawn thinner than this on screen — a finger, a far-off rig —
/// is still a thing you are entitled to click at.
pub(crate) const BONE_BODY_PX: f32 = 7.0;

/// One bone, as a Blender-style octahedron: a wide "belt" a tenth of the way
/// along, tapering to a point at each end.
///
/// Two things follow from the octahedron that do not follow from a bare line
/// between two joints. It has a width, so the whole
/// body is a target rather than a dart-board dot. And its belt is a real square
/// in the bone's own frame, so it shows the bone's roll — which way the elbow
/// bends — where a line is the same picture whatever the rotation about it.
pub(crate) struct BoneViz {
    /// The joint that drives this bone: its head, the end it pivots about.
    /// Clicking the body selects this, because rotating it is what swings the
    /// bone — the same joint whose dot sits at the wide end.
    pub head_joint: usize,
    pub head: Vec2,
    pub tail: Vec2,
    /// The belt's four corners, in ring order.
    pub belt: [Vec2; 4],
    /// Camera distance at the bone's midpoint — the tie-break for a click that
    /// lands on two overlapping bones.
    pub depth: f32,
}

/// One rigged mesh's skeleton, projected for the Scene view.
///
/// A rig is only ever drawn for a mesh you have selected (or whose bone you have
/// selected). Every rig in the scene at once would bury the picture in white
/// sticks, and the one you are posing would be the hardest of all to see.
pub(crate) struct RigViz {
    /// The mesh node the rig hangs off.
    pub mesh: floptle_core::Entity,
    /// Parent joint → joint, as octahedra. Never includes a bone whose head
    /// is the skeleton root (see [`is_root_bone`]) — that bone has no real
    /// shape (a root anchors nothing), so it never draws as one, in every
    /// selection state. Its child still gets its own dot in `joints`.
    pub bones: Vec<BoneViz>,
    /// Per joint: where it is on screen, its skeleton index, and how far it is
    /// from the camera (nearest wins a contested click). Every joint in the
    /// skeleton is here, always — the root included — regardless of `selected`.
    pub joints: Vec<(Vec2, usize, f32)>,
    /// The selected bone, when the selection is on this mesh.
    pub selected: Option<usize>,
}

/// A bone's head has no parent of its own — it is the skeleton root. A root
/// anchors nothing, so a bone hanging directly off it (`Head`, `LeftArm`, …
/// in a flat rig, which is most of them) has no meaningful shape: head and
/// tail don't bound a limb, they bound "the model's core" and one point on
/// it. Drawn as an octahedron, that reads as a starburst fanning out from
/// the model's center, competing with every real bone for clicks, whatever
/// is selected. So it is never drawn as a bone shape, in any selection
/// state; the child's own joint dot — always present in `RigViz::joints` —
/// is the handle onto it.
fn is_root_bone(skeleton: &floptle_anim::Skeleton, head_joint: usize) -> bool {
    skeleton.nodes.get(head_joint).is_some_and(|n| n.parent.is_none())
}

/// Project one mesh's rig. `pose` is the live animated pose when there is one,
/// otherwise the rig's rest pose — the same source the bone gizmo and the bone
/// Inspector read, so what you click is where the gizmo appears.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rig_viz(
    mesh: floptle_core::Entity,
    rig: &crate::anim::RigAsset,
    pose: Option<&[Mat4]>,
    mesh_world: floptle_core::math::DMat4,
    selected: Option<usize>,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> RigViz {
    let node_world = pose.filter(|p| p.len() == rig.skeleton.nodes.len()).unwrap_or(&rig.rest_world);
    // Every joint's absolute world matrix, in skeleton order (so a parent is
    // always already resolved — `Skeleton::new` guarantees parent < child). The
    // full matrix, not just the position: a bone's belt is squared to its own
    // frame, and that is where its roll comes from.
    let mut mats: Vec<floptle_core::math::DMat4> = Vec::with_capacity(rig.skeleton.nodes.len());
    for (i, n) in rig.skeleton.nodes.iter().enumerate() {
        let local = node_world.get(i).copied().unwrap_or(Mat4::IDENTITY);
        // The joint, not the node origin: for a baked object model the origin is
        // at the model root (the feet), which is exactly the wrong place to put
        // a handle for the elbow.
        mats.push(mesh_world * (local * Mat4::from_translation(n.pivot)).as_dmat4());
    }
    let world: Vec<DVec3> = mats.iter().map(|m| m.w_axis.truncate()).collect();
    let mut out = RigViz { mesh, bones: Vec::new(), joints: Vec::new(), selected };
    for (i, n) in rig.skeleton.nodes.iter().enumerate() {
        let Some(s) = project(world[i], cam_world, vp, w, h) else { continue };
        // Every joint is clickable, always — see `RigViz::joints`.
        out.joints.push((s, i, (world[i] - cam_world).length() as f32));
        if let Some(p) = n.parent
            && !is_root_bone(&rig.skeleton, p)
            && let Some(b) = octahedron(&mats, &world, p, i, cam_world, vp, w, h)
        {
            out.bones.push(b);
        }
    }
    out
}

/// Build one bone's octahedron: head at joint `p`, tail at joint `i`.
///
/// The belt is squared to the head joint's own basis rather than to anything
/// screen-derived, which is the whole reason the shape carries roll: turn the
/// joint about its bone axis and the octahedron visibly twists, where a line
/// would not move at all.
#[allow(clippy::too_many_arguments)]
fn octahedron(
    mats: &[floptle_core::math::DMat4],
    world: &[DVec3],
    p: usize,
    i: usize,
    cam_world: DVec3,
    vp: Mat4,
    w: f32,
    h: f32,
) -> Option<BoneViz> {
    let (head_w, tail_w) = (*world.get(p)?, *world.get(i)?);
    let along = tail_w - head_w;
    let len = along.length();
    if len < 1e-6 {
        return None;
    }
    let axis = along / len;
    // Seed the belt from whichever of the head joint's own basis vectors lies
    // furthest from the bone axis — using the closest one would collapse to zero
    // the moment the bone happened to run down that axis.
    let m = mats.get(p)?;
    let basis = [m.x_axis.truncate(), m.y_axis.truncate(), m.z_axis.truncate()];
    let seed = basis
        .iter()
        .filter_map(|b| b.try_normalize())
        .min_by(|a, b| a.dot(axis).abs().total_cmp(&b.dot(axis).abs()))
        .unwrap_or(if axis.x.abs() < 0.9 { DVec3::X } else { DVec3::Y });
    let u = (seed - axis * seed.dot(axis)).try_normalize()?;
    let v = axis.cross(u);

    // Blender's proportions: the belt a tenth of the way along, and as wide.
    let r = len * 0.1;
    let belt_c = head_w + axis * r;
    let corners = [belt_c + u * r, belt_c + v * r, belt_c - u * r, belt_c - v * r];
    let head = project(head_w, cam_world, vp, w, h)?;
    let tail = project(tail_w, cam_world, vp, w, h)?;
    let mut belt = [Vec2::ZERO; 4];
    for (slot, c) in belt.iter_mut().zip(corners) {
        *slot = project(c, cam_world, vp, w, h)?;
    }
    Some(BoneViz {
        head_joint: p,
        head,
        tail,
        belt,
        depth: ((head_w + tail_w) * 0.5 - cam_world).length() as f32,
    })
}

/// The bone body nearest `cursor`, when the click missed every joint dot.
///
/// Answers with the bone's head joint — the one whose rotation swings it — so
/// clicking a limb and clicking the dot at the top of that limb do the same
/// thing. Ties go to the bone nearest the camera, as with joints.
pub(crate) fn pick_bone(rigs: &[RigViz], cursor: Vec2) -> Option<(floptle_core::Entity, usize)> {
    let mut best: Option<(floptle_core::Entity, usize, f32)> = None;
    for r in rigs {
        for b in &r.bones {
            // How fat the bone actually looks from here, floored so a thin one
            // is still a target. `seg_dist` measures to the head→tail spine.
            let reach = ((b.belt[0] - b.belt[2]).length() * 0.5).max(BONE_BODY_PX);
            if crate::gizmo::seg_dist(cursor, b.head, b.tail) > reach {
                continue;
            }
            if best.is_none_or(|(_, _, bd)| b.depth < bd) {
                best = Some((r.mesh, b.head_joint, b.depth));
            }
        }
    }
    best.map(|(e, i, _)| (e, i))
}

/// The joint nearest `cursor` across every drawn rig, within [`BONE_PICK_PX`].
/// Ties go to the joint nearest the camera, which is what "the one on top"
/// means when two bones of the same rig line up.
pub(crate) fn pick_joint(rigs: &[RigViz], cursor: Vec2) -> Option<(floptle_core::Entity, usize)> {
    let mut best: Option<(floptle_core::Entity, usize, f32, f32)> = None;
    for r in rigs {
        for &(s, idx, depth) in &r.joints {
            let d = (s - cursor).length();
            if d > BONE_PICK_PX {
                continue;
            }
            // Within the radius, depth decides — so reaching for a near hand
            // never lands on the far one behind it.
            if best.is_none_or(|(_, _, _, bd)| depth < bd) {
                best = Some((r.mesh, idx, d, depth));
            }
        }
    }
    best.map(|(e, i, _, _)| (e, i))
}

#[cfg(test)]
mod rig_pick_tests {
    use super::*;
    use floptle_core::{Entity, World};

    fn viz(mesh: Entity, joints: &[(f32, f32, usize, f32)]) -> RigViz {
        RigViz {
            mesh,
            bones: Vec::new(),
            joints: joints.iter().map(|&(x, y, i, d)| (Vec2::new(x, y), i, d)).collect(),
            selected: None,
        }
    }

    /// Clicking near a joint picks that joint; clicking the empty picture picks
    /// nothing, so a click that missed the rig still reaches the node under it.
    #[test]
    fn a_click_near_a_joint_picks_it_and_a_click_away_picks_nothing() {
        let mut w = World::new();
        let mesh = w.spawn();
        let rigs = [viz(mesh, &[(100.0, 100.0, 3, 5.0), (300.0, 100.0, 7, 5.0)])];
        assert_eq!(pick_joint(&rigs, Vec2::new(104.0, 103.0)), Some((mesh, 3)));
        assert_eq!(pick_joint(&rigs, Vec2::new(296.0, 100.0)), Some((mesh, 7)));
        assert_eq!(pick_joint(&rigs, Vec2::new(200.0, 100.0)), None);
    }

    /// The radius is a real limit, not a nearest-joint search: just outside it
    /// the click belongs to whatever is behind the rig.
    #[test]
    fn the_pick_radius_is_a_limit() {
        let mut w = World::new();
        let mesh = w.spawn();
        let rigs = [viz(mesh, &[(100.0, 100.0, 0, 5.0)])];
        assert!(pick_joint(&rigs, Vec2::new(100.0 + BONE_PICK_PX - 0.5, 100.0)).is_some());
        assert!(pick_joint(&rigs, Vec2::new(100.0 + BONE_PICK_PX + 0.5, 100.0)).is_none());
    }

    /// Two joints on top of each other: the near one wins. Reaching for the hand
    /// in front must never land on the one behind it.
    #[test]
    fn the_nearer_joint_wins_a_contested_click() {
        let mut w = World::new();
        let mesh = w.spawn();
        let rigs = [viz(mesh, &[(100.0, 100.0, 1, 9.0), (102.0, 101.0, 2, 3.0)])];
        assert_eq!(pick_joint(&rigs, Vec2::new(100.0, 100.0)), Some((mesh, 2)));
    }

    /// A horizontal bone from (100,100) to (300,100), belt 20 px across.
    fn boned(mesh: Entity, head_joint: usize, depth: f32) -> RigViz {
        RigViz {
            mesh,
            bones: vec![BoneViz {
                head_joint,
                head: Vec2::new(100.0, 100.0),
                tail: Vec2::new(300.0, 100.0),
                belt: [
                    Vec2::new(120.0, 90.0),
                    Vec2::new(120.0, 100.0),
                    Vec2::new(120.0, 110.0),
                    Vec2::new(120.0, 100.0),
                ],
                depth,
            }],
            joints: Vec::new(),
            selected: None,
        }
    }

    /// **The reported problem.** Clicking the middle of a bone — nowhere near
    /// either joint — used to select nothing at all. It selects the bone now,
    /// and answers with the joint that swings it.
    #[test]
    fn clicking_the_body_of_a_bone_selects_it() {
        let mut w = World::new();
        let mesh = w.spawn();
        let rigs = [boned(mesh, 4, 5.0)];
        assert_eq!(pick_bone(&rigs, Vec2::new(200.0, 100.0)), Some((mesh, 4)));
        assert_eq!(pick_bone(&rigs, Vec2::new(200.0, 104.0)), Some((mesh, 4)));
    }

    /// Still a limit, not a nearest-bone search: well off the bone, the click
    /// belongs to whatever is behind the rig.
    #[test]
    fn a_click_well_off_the_bone_still_misses() {
        let mut w = World::new();
        let mesh = w.spawn();
        let rigs = [boned(mesh, 4, 5.0)];
        assert_eq!(pick_bone(&rigs, Vec2::new(200.0, 160.0)), None);
        assert_eq!(pick_bone(&rigs, Vec2::new(400.0, 100.0)), None);
    }

    /// A bone drawn edge-on has a belt of zero width; the floor is what keeps it
    /// clickable rather than making it vanish as a target.
    #[test]
    fn an_edge_on_bone_is_still_wide_enough_to_click() {
        let mut w = World::new();
        let mesh = w.spawn();
        let mut rig = boned(mesh, 2, 5.0);
        rig.bones[0].belt = [Vec2::new(120.0, 100.0); 4];
        let rigs = [rig];
        assert_eq!(pick_bone(&rigs, Vec2::new(200.0, 100.0)), Some((mesh, 2)));
        assert_eq!(
            pick_bone(&rigs, Vec2::new(200.0, 100.0 + BONE_BODY_PX + 1.0)),
            None,
            "the floor is a floor, not a free-for-all"
        );
    }

    /// Overlapping bones: the near one wins, as with joints.
    #[test]
    fn the_nearer_bone_wins_a_contested_click() {
        let mut w = World::new();
        let mesh = w.spawn();
        let rigs = [boned(mesh, 1, 9.0), boned(mesh, 2, 3.0)];
        assert_eq!(pick_bone(&rigs, Vec2::new(200.0, 100.0)), Some((mesh, 2)));
    }

    /// **The reported problem.** A bone whose head is the skeleton root has
    /// no shape of its own — the root anchors nothing, so `LeftArm`,
    /// `LeftLeg`, and every other bone hanging straight off "Armature" in a
    /// flat rig used to draw as a starburst of lines fanning out from the
    /// model's core, and — worse — was only muted when the "Armature" row
    /// itself was selected. Selecting an ordinary bone under it (exactly what
    /// posing a character means doing) left the starburst fully solid and
    /// pickable, competing with the real bone dots for every click. The fix
    /// is structural, not selection-dependent: a root-attached bone is never
    /// classified as drawable, in any selection state.
    #[test]
    fn a_bone_hanging_off_the_root_has_no_shape_of_its_own() {
        let nodes = vec![
            floptle_anim::SkelNode {
                name: "Armature".into(),
                parent: None,
                rest: floptle_anim::TransformTRS::IDENTITY,
                pivot: Vec3::ZERO,
            },
            floptle_anim::SkelNode {
                name: "LeftLeg".into(),
                parent: Some(0),
                rest: floptle_anim::TransformTRS::IDENTITY,
                pivot: Vec3::ZERO,
            },
            floptle_anim::SkelNode {
                name: "LeftLeg#toe".into(),
                parent: Some(1),
                rest: floptle_anim::TransformTRS::IDENTITY,
                pivot: Vec3::ZERO,
            },
        ];
        let skeleton = floptle_anim::Skeleton::new(nodes);
        // Armature → LeftLeg: the head (Armature) has no parent of its own —
        // this is the starburst edge, never drawn.
        assert!(is_root_bone(&skeleton, 0));
        // LeftLeg → LeftLeg#toe: the head (LeftLeg) has a real parent
        // (Armature) — a genuine bone, drawn as normal, whatever's selected.
        assert!(!is_root_bone(&skeleton, 1));
    }
}

#[cfg(test)]
mod drop_tests {
    use super::*;

    /// A drop through a 2D view lands on z = 0, under the cursor. Aimed at
    /// the ground, that ray never met it and the drop went six units in front
    /// of the camera.
    #[test]
    fn a_drop_in_a_2d_view_lands_under_the_cursor_on_z0() {
        let cam = DVec3::new(3.0, 2.0, 10.0);
        let rot = Quat::IDENTITY; // looking down −Z
        // Camera-relative view-projection: rotation only, as the renderer does.
        let proj = Mat4::orthographic_rh(-5.0, 5.0, -5.0, 5.0, 0.1, 100.0);
        let inv = (proj * Mat4::from_quat(rot.inverse())).inverse();
        let axis = drop_axis(floptle_render::ViewLock::Front, rot);
        assert_eq!(axis, 2);
        assert_eq!(drop_axis(floptle_render::ViewLock::Free, rot), 2, "a free camera square to XY is 2D too");
        // The right-hand quarter of a 100 px viewport is 2.5 units right of centre.
        let p = cursor_ground(cam, rot, inv, 100.0, 100.0, Some(Vec2::new(75.0, 50.0)), axis);
        assert!((p.x - 5.5).abs() < 1e-3 && (p.y - 2.0).abs() < 1e-3 && p.z == 0.0, "{p:?}");
        // A 3D view still lands on the ground.
        let down = Quat::from_rotation_x(-0.6);
        assert_eq!(drop_axis(floptle_render::ViewLock::Free, down), 1);
    }
}
