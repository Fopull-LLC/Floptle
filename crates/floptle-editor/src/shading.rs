//! Gathering World state into renderer uniforms, once per render site: blob
//! materials, point lights, the Lighting node's shadow knobs, the proxy shadow
//! occluders harvested from collider shapes, the Skybox node, and the
//! PostProcess node. Pure read-the-World functions — no GPU types in here
//! beyond the plain uniform arrays they return.

use floptle_core::math::{DVec3, Mat3, Vec2, Vec3};
use floptle_core::{Entity, Light, Material, Matter, World};
use floptle_render::MaterialParams;

/// Convert a core [`Material`] into the renderer's per-instance [`MaterialParams`].
///
/// The packing itself lives in the renderer ([`MaterialParams::from_material`]) so
/// the probes exercise the same code the editor draws with — including the tiling
/// lanes, which a **spritesheet** material rides to show one cell. Geometry-owned
/// paint offsets are still filled in by the caller (it knows the mesh).
pub(crate) fn material_params(m: &Material) -> MaterialParams {
    MaterialParams::from_material(m)
}

/// Everything a draw needs from a [`Material`] that only the renderer can
/// resolve: the group(1) texture set (base colour + the four surface maps) and
/// the surface-extras index (the PBR scalars and the retro flags).
///
/// Returns `(texture, params)` — a drop-in for the pair the gather already
/// carried, so the whole downstream path keeps treating a PBR material as one
/// `TexId` and one `MaterialParams`. Both halves are cached inside the renderer,
/// so calling this per node per frame costs two hash lookups.
///
/// `fallback` is the texture to use when the material names no base colour of
/// its own (a mesh's imported texture, a tilemap's page).
pub(crate) fn material_draw(
    raster: &mut floptle_render::Raster,
    gpu: &floptle_render::Gpu,
    m: &Material,
    registry: &std::collections::HashMap<String, floptle_render::TexId>,
    fallback: Option<floptle_render::TexId>,
) -> (Option<floptle_render::TexId>, MaterialParams) {
    let look = |p: Option<&String>| p.and_then(|p| registry.get(p.as_str()).copied());
    let base = look(m.texture.as_ref()).or(fallback);
    let maps = m.has_maps().then(|| m.maps().map(look));
    material_draw_with(raster, gpu, m, base, maps)
}

/// [`material_draw`] with the images already resolved: `maps` in
/// [`Material::maps`] order, or `None` for a material that names none. What an
/// imported model part draws with, so a file's maps and the same maps set by
/// hand go through one function.
pub(crate) fn material_draw_with(
    raster: &mut floptle_render::Raster,
    gpu: &floptle_render::Gpu,
    m: &Material,
    base: Option<floptle_render::TexId>,
    maps: Option<[Option<floptle_render::TexId>; 5]>,
) -> (Option<floptle_render::TexId>, MaterialParams) {
    let mut params = material_params(m);
    params.ext_index =
        raster.push_surface_extras(floptle_render::SurfaceExtras::from_material(m));
    // A material with no maps gets its base texture back unchanged — no set is
    // built, nothing is cached, and the draw is byte-for-byte what it was.
    let Some(maps) = maps else { return (base, params) };
    (Some(raster.material_set(gpu, base, maps)), params)
}

/// The default look for a Blob with no Material: neutral tint plus the subtle blue
/// rim the blob shipped with, so material-less blobs render exactly as before while a
/// blob that does carry a Material is fully driven by it.
pub(crate) fn blob_default_material() -> MaterialParams {
    let mut m = MaterialParams::flat([1.0, 1.0, 1.0]);
    m.rim = [0.5, 0.6, 0.8];
    m.rim_strength = 0.12;
    m
}

/// Pack up to 16 blobs' materials into the raymarch uniform arrays (tint, emissive,
/// specular, params=[shininess,rim,unlit,ambient], rim), mirroring `terrain_*`.
pub(crate) type BlobMatArrays =
    ([[f32; 4]; 16], [[f32; 4]; 16], [[f32; 4]; 16], [[f32; 4]; 16], [[f32; 4]; 16]);
pub(crate) fn blob_mat_arrays(set: &[(DVec3, f32, MaterialParams)]) -> BlobMatArrays {
    let mut tint = [[1.0f32, 1.0, 1.0, 0.0]; 16];
    let mut emissive = [[0.0f32; 4]; 16];
    let mut specular = [[1.0f32, 1.0, 1.0, 0.0]; 16];
    let mut params = [[16.0f32, 0.0, 0.0, 1.0]; 16];
    let mut rim = [[0.0f32; 4]; 16];
    for (i, (_, _, m)) in set.iter().take(16).enumerate() {
        tint[i] = [m.color[0], m.color[1], m.color[2], 0.0];
        emissive[i] = [m.emissive[0], m.emissive[1], m.emissive[2], m.emissive_strength];
        specular[i] = [m.specular[0], m.specular[1], m.specular[2], m.specular_strength];
        params[i] = [m.shininess, m.rim_strength, if m.unlit { 1.0 } else { 0.0 }, m.ambient];
        rim[i] = [m.rim[0], m.rim[1], m.rim[2], 0.0];
    }
    (tint, emissive, specular, params, rim)
}

/// One side of the light split: how many, where, what colour, what surface each
/// one emits from, and — for the 2D side — which sorting layers it reaches and
/// how its falloff is shaped.
///
/// One shape for both sides is what stops the two from drifting: the 3D side
/// fills the 2D lanes and ignores them, and vice versa.
#[derive(Clone, Copy)]
pub(crate) struct LightSlots {
    pub count: usize,
    /// xyz = camera-relative position, w = range.
    pub pos: [[f32; 4]; 16],
    /// rgb = colour × intensity.
    pub color: [[f32; 4]; 16],
    /// 2D only: which sorting-layer ranks this light reaches.
    pub mask: [[u32; 4]; 16],
    /// 2D only: `[inner radius, exponent, casts-are-honoured, height above the plane]`.
    pub falloff: [[f32; 4]; 16],
    /// The emitter: `[kind, a, b, flags]` — 0 point, 1 sphere (a = radius),
    /// 2 rect (a/b = half width/height, flag 1 = two-sided), 3 disk (a = radius,
    /// flag 1 = two-sided), 4 tube (a = half length, b = radius). Sizes are in
    /// world units, with the node's scale already folded in.
    pub shape: [[f32; 4]; 16],
    /// The emitter's world orientation (xyzw quaternion) — a rect faces the
    /// node's forward, a tube lies along its local X.
    pub rot: [[f32; 4]; 16],
    /// The cone, for a lamp that is aimed: `[cos(outer half angle),
    /// cos(inner half angle), 0, 0]`. `-1` in `x` is **no cone**, which is what
    /// every omnidirectional light gets and what the default fills.
    ///
    /// Cosines rather than degrees because the shader compares them against a
    /// dot product; converting here costs two `cos` per light per frame instead
    /// of an `acos` per lit pixel per light.
    pub cone: [[f32; 4]; 16],
    /// 2D only, a light that follows the sun: `[travel x, travel y, 1, 0]`,
    /// the way the sun's light travels in the plane (or the lamp's own −Y
    /// when the scene has no 2D sun). All zero for every other light.
    pub sky: [[f32; 4]; 16],
}

impl Default for LightSlots {
    fn default() -> Self {
        Self {
            count: 0,
            pos: [[0.0; 4]; 16],
            color: [[0.0; 4]; 16],
            mask: [[0; 4]; 16],
            falloff: [[0.0; 4]; 16],
            shape: [[0.0; 4]; 16],
            rot: [[0.0, 0.0, 0.0, 1.0]; 16],
            // -1 is "no cone": every direction is inside it, so an unset slot
            // and a slot holding an omnidirectional lamp are the same value.
            cone: [[-1.0, -1.0, 0.0, 0.0]; 16],
            sky: [[0.0; 4]; 16],
        }
    }
}

/// The scene's placeable lights, separated into the two systems that light with
/// them.
pub(crate) struct SplitLights {
    /// Lights that shade meshes the way they always have.
    pub three_d: LightSlots,
    /// Lights on the 2D path, read by the accumulation pass. `masks[i]` is a
    /// bitmask over sorting-layer rank spread across four words — bit `r` of
    /// word `r / 32` set means the light reaches rank `r`. All-ones = every
    /// layer, which is what a light that named none does.
    pub two_d: LightSlots,
    /// How many lights qualified but were ranked out of the sixteen, both sides
    /// together. Reported through `perf.counts().lightsDropped`: a cap nobody
    /// can see is the whole complaint, and "my seventeenth
    /// torch does nothing" is not a thing anybody should have to guess.
    pub dropped: usize,
}

/// Split the scene's point lights by which lighting system owns them.
///
/// **A light belongs to exactly one side.** A 2D light that also lit meshes
/// would make a torch in a flat scene wash over any 3D prop that wandered into
/// it, and the whole point of the flag is that the two systems are separable.
/// The 3D array is what it always was for a scene with no 2D lights in it, so
/// nothing that exists today shades differently.
///
/// `sorting_names` is the project's layer order, so a light's named layers can
/// be turned into rank bits once here rather than per fragment. A name the
/// project no longer has contributes no bit — the light simply does not reach a
/// layer that does not exist.
///
/// **Sixteen slots a side, and the seventeenth is dropped on purpose.** A light
/// that is switched off does not take one, and when more than sixteen qualify
/// the survivors are the ones contributing most at the camera — see
/// [`contribution`]. Both matter for the same reason: the set has to hold still
/// between frames in which nothing about the lights changed, or a torch goes out
/// for no reason the room explains.
pub(crate) fn split_point_lights(
    world: &World,
    cam_world: DVec3,
    sorting_names: &[String],
    flat_camera: bool,
) -> SplitLights {
    let facts = floptle_core::Lit2DFacts { emits: true, flat_matter: false, flat_camera };
    let sun = sun_2d(world, facts);
    let mut three: Vec<Candidate> = Vec::new();
    let mut two: Vec<Candidate> = Vec::new();
    for (e, m) in world.query::<Matter>() {
        let Matter::PointLight { color, intensity, range, shape, shadows, spot_angle, spot_softness, fog } =
            m
        else {
            continue;
        };
        // A light turned off does not take a slot. Keeping N lights and parking
        // the spare ones at zero is the standard way to pool a capped resource —
        // and scripts cannot create a PointLight, so it is the only way. A
        // parked light holding a slot would mean a pool exhausts the budget and
        // lights nothing.
        if *intensity <= 0.0 || *range <= 0.0 {
            continue;
        }
        // …and neither does a light on a node that is switched off, or under
        // one that is. `Disabled` takes a node out of physics and stops its
        // scripts, and a water volume beside this one already goes with it —
        // a lamp prefab you disabled still lighting the room is the reading
        // nobody expects. It costs a slot too, which is pool exhaustion.
        if floptle_core::is_disabled(world, e) {
            continue;
        }
        let lit = world.get::<floptle_core::Lighting2D>(e).cloned().unwrap_or_default();
        let (is_2d, _) = floptle_core::resolve_2d(lit.mode, facts);
        let wt = floptle_core::world_transform(world, e);
        let c = (wt.translation - cam_world).as_vec3();
        let q = wt.rotation;
        // Sky light through a window: the sun's colour and strength times the
        // lamp's own, travelling the sun's way. A sun that is off or set
        // leaves it dark, and it gives its slot back like any parked light.
        let mut rgb = [color[0] * intensity, color[1] * intensity, color[2] * intensity];
        let mut sky = [0.0; 4];
        if is_2d && lit.follow_sun && !lit.sun {
            let travel = match sun {
                Some(s) => {
                    for (k, v) in rgb.iter_mut().enumerate() {
                        *v *= s.color[k];
                    }
                    s.travel
                }
                None => flat_down(q),
            };
            if rgb.iter().all(|v| *v <= 0.0) {
                continue;
            }
            sky = [travel.x, travel.y, 1.0, 0.0];
        }
        let side = if is_2d { &mut two } else { &mut three };
        side.push(Candidate {
            order: e.index(),
            score: contribution(c.length(), *range, rgb, 1.0),
            // A 2D sun has a direction and no position: a negative range says so.
            pos: [c.x, c.y, c.z, if is_2d && lit.sun { -1.0 } else { range.max(0.0001) }],
            // w: the lamp's share of the fog, stored as one minus it so a
            // zero there (any colour written without it) is "as before".
            color: [rgb[0], rgb[1], rgb[2], 1.0 - fog.max(0.0)],
            mask: layer_mask(&lit, sorting_names),
            falloff: lit.falloff_lane(*range),
            shape: emitter_lane(*shape, wt.scale, *shadows),
            rot: [q.x, q.y, q.z, q.w],
            cone: cone_lane(*spot_angle, *spot_softness),
            sky,
        });
    }
    let dropped = three.len().saturating_sub(16) + two.len().saturating_sub(16);
    SplitLights { three_d: fill(three), two_d: fill(two), dropped }
}

/// The scene's 2D sun, as a light that follows it sees it.
#[derive(Clone, Copy)]
struct Sun2d {
    /// Colour × intensity — zero when the sun is off, which is night.
    color: [f32; 3],
    /// The way its light travels in the plane.
    travel: Vec2,
}

/// The 2D sun a window light follows: the brightest sun on the 2D path.
///
/// A sun that is switched off still counts — it is the sun, set — so a window
/// goes dark with it rather than falling back to shining on its own. `None`
/// only when the scene has no 2D sun at all.
fn sun_2d(world: &World, facts: floptle_core::Lit2DFacts) -> Option<Sun2d> {
    let mut best: Option<(f32, u32, Sun2d)> = None;
    for (e, m) in world.query::<Matter>() {
        let Matter::PointLight { color, intensity, .. } = m else { continue };
        let Some(lit) = world.get::<floptle_core::Lighting2D>(e) else { continue };
        if !lit.sun || !floptle_core::resolve_2d(lit.mode, facts).0 {
            continue;
        }
        let on = !floptle_core::is_disabled(world, e);
        let k = if on { intensity.max(0.0) } else { 0.0 };
        let rgb = [color[0] * k, color[1] * k, color[2] * k];
        let bright = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
        let travel = flat_down(floptle_core::world_transform(world, e).rotation);
        let better = match &best {
            None => true,
            Some((b, order, _)) => bright > *b || (bright == *b && e.index() < *order),
        };
        if better {
            best = Some((bright, e.index(), Sun2d { color: rgb, travel }));
        }
    }
    best.map(|b| b.2)
}

/// The node's down arrow (−Y) flattened into the plane: the way a 2D sun
/// shines and a 2D spot aims.
fn flat_down(q: floptle_core::math::Quat) -> Vec2 {
    let d = q * Vec3::NEG_Y;
    Vec2::new(d.x, d.y).try_normalize().unwrap_or(Vec2::NEG_Y)
}

/// A light's emitter packed for the shader: `[kind, a, b, flags]`.
///
/// The node's scale is folded in here rather than in the shader, because that is
/// what dragging a scale handle on a window light is expected to do — and doing
/// it once per light per frame beats doing it once per light per fragment.
/// A lamp's cone packed for the shader: `[cos(outer half), cos(inner half), 0, 0]`.
///
/// `-1` in `x` means no cone. A cosine of −1 is the angle 180°, so "no cone" is
/// not a sentinel the shader has to remember — it is the widest cone there is,
/// and a lamp with it behaves as an omnidirectional light *by arithmetic*
/// rather than by a branch somebody could forget.
///
/// The angle is the full cone, so both are halved here. That conversion happens
/// exactly once, in this function, because a half angle and a full angle look
/// identical in a struct field and telling them apart later means measuring a
/// light in the viewport.
fn cone_lane(spot_angle: f32, spot_softness: f32) -> [f32; 4] {
    if !floptle_core::is_spot(spot_angle) {
        return [-1.0, -1.0, 0.0, 0.0];
    }
    let outer = spot_angle.clamp(floptle_core::MIN_SPOT_ANGLE, floptle_core::OMNI_ANGLE) * 0.5;
    // Softness is a fraction of the cone, so a spot keeps the edge it was given
    // when somebody widens it. Capped just below 1 so the inner and outer angles
    // can never coincide, which would make the smoothstep divide by zero and
    // put a hard ring where a soft edge was asked for.
    let inner = outer * (1.0 - spot_softness.clamp(0.0, 0.999));
    [outer.to_radians().cos(), inner.to_radians().cos(), 0.0, 0.0]
}

fn emitter_lane(shape: floptle_core::LightShape, scale: Vec3, shadows: bool) -> [f32; 4] {
    use floptle_core::LightShape as S;
    // A uniform-ish scale for the shapes that only have a radius: the largest
    // axis, so scaling a bulb up never makes it smaller in some direction.
    let s = scale.x.abs().max(scale.y.abs()).max(scale.z.abs());
    // The `w` lane is a bitmask — bit 0 two-sided, bit 1 casts shadows. It was a
    // plain 0/1 for two-sidedness until a second flag needed a home; see
    // `light_flag` in field.wgsl, where the matching read lives.
    let two = |b: bool| if b { LIGHT_TWO_SIDED } else { 0.0 };
    let sh = if shadows { LIGHT_SHADOWS } else { 0.0 };
    match shape {
        S::Point => [0.0, 0.0, 0.0, sh],
        S::Sphere { radius } => [1.0, (radius * s).max(0.0), 0.0, sh],
        S::Rect { width, height, two_sided } => [
            2.0,
            (width * 0.5 * scale.x.abs()).max(1e-4),
            (height * 0.5 * scale.y.abs()).max(1e-4),
            two(two_sided) + sh,
        ],
        S::Disk { radius, two_sided } => {
            [3.0, (radius * s).max(1e-4), 0.0, two(two_sided) + sh]
        }
        S::Tube { length, radius } => {
            [4.0, (length * 0.5 * scale.x.abs()).max(1e-4), (radius * s).max(1e-4), sh]
        }
    }
}

/// The emitter lane's flag bits, matching `LIGHT_TWO_SIDED` / `LIGHT_SHADOWS` in
/// field.wgsl. Spelled as floats because the lane is a `vec4<f32>`.
const LIGHT_TWO_SIDED: f32 = 1.0;
const LIGHT_SHADOWS: f32 = 2.0;

/// One light that qualified, before the sixteen are chosen.
struct Candidate {
    /// The node's own index, purely to break a tie between two lights that
    /// contribute exactly the same — so even that is not decided by whatever
    /// order the ECS happened to yield.
    order: u32,
    score: f32,
    pos: [f32; 4],
    color: [f32; 4],
    mask: [u32; 4],
    falloff: [f32; 4],
    shape: [f32; 4],
    rot: [f32; 4],
    cone: [f32; 4],
    sky: [f32; 4],
}

/// How much a light can matter to this frame: how bright it is, against how far
/// its reach stops short of the eye.
///
/// A light whose sphere contains the camera scores its full brightness. Beyond
/// that it falls off with the gap, so a bright distant lamp can still outrank a
/// dim near one — which is what somebody looking at the screen would expect.
///
/// It depends only on the light and the camera. That is the whole point: the
/// same scene and the same camera choose the same sixteen every frame, so a
/// torch cannot go out for four frames because an enemy died somewhere else and
/// moved the ECS's iteration order.
fn contribution(distance: f32, range: f32, color: [f32; 3], intensity: f32) -> f32 {
    let bright = (0.2126 * color[0] + 0.7152 * color[1] + 0.0722 * color[2]).max(0.0) * intensity;
    bright / (distance - range).max(1.0)
}

/// How far above the best light left out a kept light's score must be before
/// it shines at full strength, as a fraction of that light's score. See
/// [`fill`].
const CAP_FADE_BAND: f32 = 0.35;

/// Take the best sixteen, in a stable order, into the slots the shader reads.
///
/// Ranking only happens when there are more than sixteen: under the cap every
/// light gets in whatever order it was found, which is exactly what this did
/// before and what nearly every scene sees.
///
/// **Over the cap, the lights at the edge fade rather than blink.** Each kept
/// light is dimmed by how little its score clears the best light left out:
/// at the same score it is dark, and [`CAP_FADE_BAND`] above it, it is full.
/// The light about to lose its slot is therefore already at nothing when it
/// loses it, and the light taking the slot arrives at nothing, so a swap is
/// continuous however the camera moves. Driving past a base with more lamps
/// than slots used to drop one for a frame and bring it back, over and over;
/// without this, adding memory of last frame's sixteen would only move where
/// the blink happens. It needs no memory, so every view (the game's, a mirror,
/// a minimap) gets it for free.
fn fill(mut lights: Vec<Candidate>) -> LightSlots {
    if lights.len() > 16 {
        lights.sort_by(|a, b| {
            b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then(a.order.cmp(&b.order))
        });
        let edge = lights[16].score.max(0.0);
        lights.truncate(16);
        let band = (edge * CAP_FADE_BAND).max(1e-12);
        for l in &mut lights {
            let t = ((l.score - edge) / band).clamp(0.0, 1.0);
            let w = t * t * (3.0 - 2.0 * t);
            for c in &mut l.color[..3] {
                *c *= w;
            }
        }
    }
    let mut out = LightSlots { count: lights.len(), ..LightSlots::default() };
    for (i, l) in lights.iter().enumerate() {
        out.pos[i] = l.pos;
        out.color[i] = l.color;
        out.mask[i] = l.mask;
        out.falloff[i] = l.falloff;
        out.shape[i] = l.shape;
        out.rot[i] = l.rot;
        out.cone[i] = l.cone;
        out.sky[i] = l.sky;
    }
    out
}

/// A light's named sorting layers as a bitmask over their ranks, four words of
/// it — bit `r` of word `r / 32`.
///
/// Four words rather than one because a sorting layer's rank runs to 63
/// (`SORT_LAYER_STEP` is 1/64) and the shader has the space either way: a
/// single word would leave every layer past the 32nd unreachable by any light,
/// and unreachable *silently*, which is the failure shape this codebase keeps
/// paying for.
///
/// Naming no layers is every layer — all ones, not zero. A light that reached
/// nothing until a list was filled in would read as a broken light, and that
/// default has to survive the trip to the GPU as well as the trip to the
/// Inspector.
fn layer_mask(lit: &floptle_core::Lighting2D, sorting_names: &[String]) -> [u32; 4] {
    if lit.layers.is_empty() {
        return [!0; 4];
    }
    let mut mask = [0u32; 4];
    for (rank, name) in sorting_names.iter().enumerate().take(128) {
        if lit.reaches(name) {
            mask[rank / 32] |= 1 << (rank % 32);
        }
    }
    mask
}

/// The key light as the `light_dir` uniform vec4 for this camera. Directional:
/// xyz = the normalized direction, w = 0. Stars mode: xyz = the brightest
/// star's camera-relative position, w = 1 — single-light consumers (atmosphere
/// daylight, sky glow) follow it; the full per-star loop is `key_light` in the
/// shaders.
pub(crate) fn sun_vec(world: &World, l: &Light, cam_world: DVec3) -> [f32; 4] {
    if l.stars {
        let (meta, pos, _) = star_uniforms(world, l, cam_world);
        if meta[0] > 0.0 {
            return [pos[0][0], pos[0][1], pos[0][2], 1.0];
        }
    }
    let d = Vec3::from(l.direction).normalize_or_zero();
    [d.x, d.y, d.z, 0.0]
}

/// The atmospheres near this camera (S8): up to 4 celestial bodies with
/// shells, deepest-immersion first, as the `atmo_*` raymarch-globals arrays.
/// Bodies are included even from space — the shader draws their limb halo,
/// aerial haze and cloud decks from outside too.
pub(crate) type AtmoUniforms = ([f32; 4], [[f32; 4]; 4], [[f32; 4]; 4], [[f32; 4]; 4]);
pub(crate) fn atmo_uniforms(world: &World, cam_world: DVec3) -> AtmoUniforms {
    let items = atmo_items(world, cam_world);
    let mut meta = [0.0f32; 4];
    let mut color = [[0.0f32; 4]; 4];
    let mut body = [[0.0f32, 0.0, 0.0, 1.0]; 4];
    let mut params = [[0.0f32; 4]; 4];
    for (i, it) in items.iter().take(4).enumerate() {
        color[i] = it.1;
        body[i] = it.2;
        params[i] = it.3;
        meta[0] = (i + 1) as f32;
    }
    (meta, color, body, params)
}

/// One atmosphere's lanes: `(immersion, color, body, params, cloud, sun)`.
type AtmoItem = (f64, [f32; 4], [f32; 4], [f32; 4], [f32; 4], [f32; 4]);

/// Every atmosphere in the world as its uniform lanes, deepest immersion
/// first — the one order [`atmo_uniforms`] and [`atmo_style`] both index by.
fn atmo_items(world: &World, cam_world: DVec3) -> Vec<AtmoItem> {
    let mut items: Vec<AtmoItem> = Vec::new();
    // A body a volumetric cloud layer wraps draws that layer instead of its
    // flat deck: no deck in its sky and none shading its ground.
    let layered = crate::cloud_layers::bound_bodies(world);
    for (e, cb) in world.query::<floptle_core::CelestialBody>() {
        if cb.atmo_height <= 0.0 || cb.atmo_density <= 0.0 {
            continue;
        }
        let deck = if layered.contains(&e) { 0.0 } else { cb.clouds.clamp(0.0, 1.0) };
        let wp = floptle_core::world_transform(world, e).translation;
        let rel = wp - cam_world;
        let frac = (rel.length() - cb.body_radius) / cb.atmo_height;
        let air = overhead_air(cb.atmo_density.clamp(0.0, 1.0), frac);
        let r = rel.as_vec3();
        let cc = cb.cloud_color;
        items.push((
            frac,
            [
                cb.atmo_color[0],
                cb.atmo_color[1],
                cb.atmo_color[2],
                cb.atmo_density.clamp(0.0, 1.0),
            ],
            [r.x, r.y, r.z, cb.body_radius as f32],
            [cb.atmo_height as f32, deck, air, cb.cloud_height.clamp(0.01, 1.0)],
            [cc[0].max(0.0), cc[1].max(0.0), cc[2].max(0.0), cb.cloud_darkness.clamp(0.0, 1.0)],
            [cb.aureole_size.max(0.0), cb.aureole.max(0.0), 0.0, 0.0],
        ));
    }
    items.sort_by(|a, b| a.0.total_cmp(&b.0));
    items
}

/// The lanes [`atmo_uniforms`] has no room for, in its order: each
/// atmosphere's cloud deck (`rgb` = daylight colour, `w` = darkness) and its
/// star's aureole (`x` = spread, `y` = strength).
pub(crate) fn atmo_style(world: &World, cam_world: DVec3) -> ([[f32; 4]; 4], [[f32; 4]; 4]) {
    let mut cloud = [[1.0, 1.0, 1.0, 0.0]; 4];
    let mut sun = [[1.0, 1.0, 0.0, 0.0]; 4];
    for (i, it) in atmo_items(world, cam_world).iter().take(4).enumerate() {
        cloud[i] = it.4;
        sun[i] = it.5;
    }
    (cloud, sun)
}

/// The air's lanes a globals block gets on top of `atmo_uniforms`: each
/// atmosphere's cloud deck and aureole, and the flat fog's shell (`fog_extra.y`).
/// One function for both gathers, so the window and every offscreen view see
/// the same sky.
pub(crate) fn stamp_air_style(g: &mut floptle_render::RaymarchGlobals, light: &Light, world: &World, cam_world: DVec3) {
    let (cloud, sun) = atmo_style(world, cam_world);
    g.atmo_cloud = cloud;
    g.atmo_sun = sun;
    g.fog_extra[1] = fog_shell_top(light, world, cam_world);
}

/// The radius of the shell the flat fog stays inside on a round world: the
/// atmosphere's top of the body the fog follows (`fog_body_lane`'s pick), or 0
/// when there is no such body or it has no air — the ramp then runs the whole
/// distance, as it always did.
pub(crate) fn fog_shell_top(light: &Light, world: &World, cam_world: DVec3) -> f32 {
    if !light.fog_follows_body {
        return 0.0;
    }
    world
        .query::<floptle_core::CelestialBody>()
        .filter(|(_, cb)| cb.body_radius > 0.0)
        .map(|(e, cb)| {
            let rel = floptle_core::world_transform(world, e).translation - cam_world;
            (rel.length() - cb.body_radius, cb)
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, cb)| if cb.atmo_height > 0.0 { (cb.body_radius + cb.atmo_height) as f32 } else { 0.0 })
        .unwrap_or(0.0)
}

/// The optical depth of the air straight overhead, at the ground of a shell of
/// `density` 1. Sets how deep the daytime sky is from inside: about 86% of the
/// way to the air's colour overhead, and all the way along the horizon.
const AIR_DEPTH: f32 = 2.0;

/// How much air is above a camera standing `frac` of the way up its
/// atmosphere (0 = the surface, 1 = the top of the shell), as optical depth.
///
/// It thins quadratically and reaches exactly 0 at the top with a flat
/// tangent, so a climb out of the air fades the sky smoothly into space: no
/// step at the top of the shell, and none on the way up.
pub(crate) fn overhead_air(density: f32, frac: f64) -> f32 {
    let t = (1.0 - frac).clamp(0.0, 1.0) as f32;
    density * AIR_DEPTH * t * t
}

/// The body fog is measured from, for `Light::fog_follows_body`: the
/// CAMERA-RELATIVE centre and surface radius of the celestial body whose
/// surface is nearest the camera. Zero (a flat world, fog heights in world y)
/// when the flag is off or there is no body.
pub(crate) fn fog_body_lane(light: &Light, world: &World, cam_world: DVec3) -> [f32; 4] {
    if !light.fog_follows_body {
        return [0.0; 4];
    }
    world
        .query::<floptle_core::CelestialBody>()
        .filter(|(_, cb)| cb.body_radius > 0.0)
        .map(|(e, cb)| {
            let rel = floptle_core::world_transform(world, e).translation - cam_world;
            (rel.length() - cb.body_radius, rel, cb.body_radius)
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, rel, r)| {
            let c = rel.as_vec3();
            [c.x, c.y, c.z, r as f32]
        })
        .unwrap_or([0.0; 4])
}

/// A star giving less than this share of the brightest star's light at the
/// camera is left out of the lighting. At 1% it cannot be seen, and each star
/// kept costs every lit pixel a shadow march: three neighbour stars at 1e-4
/// made a room lit by one star cost four.
const FAINT_STAR: f64 = 0.01;

/// Stars mode: the luminous celestial bodies as the `star_*` uniform arrays,
/// brightest-at-camera first (irradiance = luminosity × 1e6 / d²), leaving out
/// any under [`FAINT_STAR`] of the brightest. Zero count when the Lighting
/// node isn't in stars mode.
pub(crate) fn star_uniforms(
    world: &World,
    light: &Light,
    cam_world: DVec3,
) -> ([f32; 4], [[f32; 4]; 4], [[f32; 4]; 4]) {
    let mut meta = [0.0f32; 4];
    let mut pos = [[0.0f32; 4]; 4];
    let mut col = [[0.0f32; 4]; 4];
    if !light.stars {
        return (meta, pos, col);
    }
    type StarItem = (f64, [f32; 4], [f32; 4]);
    let mut items: Vec<StarItem> = Vec::new();
    for (e, cb) in world.query::<floptle_core::CelestialBody>() {
        if cb.luminosity <= 0.0 {
            continue;
        }
        let wp = floptle_core::world_transform(world, e).translation;
        let rel = wp - cam_world;
        let d2 = rel.length_squared().max(1.0);
        let k = cb.luminosity as f64 * 1.0e6;
        let r = rel.as_vec3();
        items.push((
            k / d2,
            [r.x, r.y, r.z, 0.0],
            [cb.star_color[0], cb.star_color[1], cb.star_color[2], k as f32],
        ));
    }
    items.sort_by(|a, b| b.0.total_cmp(&a.0));
    let floor = items.first().map_or(0.0, |it| it.0 * FAINT_STAR);
    for (i, it) in items.iter().take_while(|it| it.0 >= floor).take(4).enumerate() {
        pos[i] = it.1;
        col[i] = it.2;
        meta[0] = (i + 1) as f32;
    }
    // A held key light: the brightest star stands where `direction` points,
    // at its own distance, so its falloff and the radial direction each
    // pixel reads stay a star's. Everything downstream reads this one place
    // (the key light, `light_dir`, particles, the shadow map's aim).
    if light.key_override && meta[0] > 0.0 {
        let d = Vec3::from(light.direction).normalize_or_zero();
        if d != Vec3::ZERO {
            let dist = Vec3::new(pos[0][0], pos[0][1], pos[0][2]).length();
            pos[0] = [d.x * dist, d.y * dist, d.z * dist, 0.0];
            if light.key_override_color {
                // `star_col_at` is `rgb × k / d²`: k is picked so that comes
                // to the Lighting node's own colour times its intensity.
                let k = light.intensity.max(0.0) * dist * dist;
                col[0] = [light.color[0], light.color[1], light.color[2], k];
            }
        }
    }
    (meta, pos, col)
}

/// The Lighting node's light as lit particles see it, for this camera.
pub(crate) fn particle_light(world: &World, light: &Light, cam_world: DVec3) -> crate::vfx::ParticleLight {
    let dir = sun_vec(world, light, cam_world);
    let mut color = Vec3::from(light.color) * light.intensity;
    if light.stars {
        let (meta, _, col) = star_uniforms(world, light, cam_world);
        if meta[0] > 0.0 {
            color *= Vec3::new(col[0][0], col[0][1], col[0][2]);
        }
    }
    let a = light.ambient;
    crate::vfx::ParticleLight { dir, color: color.extend(0.0).to_array(), ambient: [a[0], a[1], a[2], 0.0] }
}

/// The Lighting node's shadow knobs as the raymarch-globals uniform vec4s
/// (`shadow_params` / `shadow_tint` / `shadow_extra`). Softness 0..1 maps to the
/// penumbra sharpness `k` on a log ramp (0 → 64 razor-hard, 1 → 2 dreamy-soft) so
/// the slider feels perceptually even.
pub(crate) fn shadow_uniforms(l: &Light) -> ([f32; 4], [f32; 4], [f32; 4]) {
    let k = 64.0 * (2.0f32 / 64.0).powf(l.shadow_softness.clamp(0.0, 1.0));
    (
        [
            if l.shadows { 1.0 } else { 0.0 },
            k,
            l.shadow_strength.clamp(0.0, 1.0),
            l.shadow_distance.max(1.0),
        ],
        [l.shadow_tint[0], l.shadow_tint[1], l.shadow_tint[2], l.shadow_quantize as f32],
        [if l.shadow_dither { 1.0 } else { 0.0 }, l.shadow_steps.clamp(8, 64) as f32, 0.0, 0.0],
    )
}

/// The sun shadow map's lanes for one view, as the raster globals carry them
/// ([`SunMapLanes::apply`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SunMapLanes {
    /// The far map's matrix, then [on, filter radius in texels, normal
    /// offset, one texel in uv], then [depth bias].
    pub vp: [[f32; 4]; 4],
    pub map: [f32; 4],
    pub extra: [f32; 4],
    /// The near cascade's, laid out the same, then [depth bias, hand-over
    /// band]. All zero when the view has no near cascade.
    pub near_vp: [[f32; 4]; 4],
    pub near: [f32; 4],
    pub near_extra: [f32; 4],
}

impl SunMapLanes {
    /// Write these lanes into a frame's raster globals.
    pub(crate) fn apply(&self, g: &mut floptle_render::Globals) {
        g.sun_vp = self.vp;
        g.sun_map = self.map;
        g.sun_extra = self.extra;
        g.sun_near_vp = self.near_vp;
        g.sun_near = self.near;
        g.sun_near_extra = self.near_extra;
    }
}

/// How far into the near cascade, in its uv, it hands over to the far map:
/// a band a fifth of its half-width wide (about 7 m at the default 40 m), so
/// the change in detail is a blend rather than a line.
const SUN_NEAR_BAND: f32 = 0.1;

/// The near cascade's reach for this Lighting node, or `None` for one map:
/// `shadow_near_distance` is 0, or not under half the shadow reach (the near
/// map would cover most of what the far one does), or the reach is within
/// `Light::SHADOW_NEAR_FROM_DISTANCE` and the scene did not ask for the
/// cascade always.
pub(crate) fn sun_near_distance(l: &Light) -> Option<f32> {
    // NaN (a script's 0/0) is off too.
    if l.shadow_near_distance.is_nan() || l.shadow_near_distance <= 0.0 {
        return None;
    }
    let near = l.shadow_near_distance.clamp(8.0, 400.0);
    let reach = l.shadow_distance.clamp(8.0, 400.0);
    if near * 2.0 > reach {
        return None;
    }
    if !l.shadow_near_always && reach <= Light::SHADOW_NEAR_FROM_DISTANCE {
        return None;
    }
    Some(near)
}

/// The direction the sun map is drawn toward: `to_sun` (a unit vector)
/// rounded to the centre of its cell on a fixed grid of directions about
/// `step` degrees across ([`Light::shadow_sun_step`]); 0 is `to_sun` itself.
///
/// The cells are rings of equal elevation, each ring cut into as many equal
/// arcs as fit around it, so a cell is about `step` across in both directions
/// at any elevation. No state: the same sun gives the same map on every frame
/// and in every view, and the map moves only when the sun crosses into the next
/// cell.
///
/// Why it is needed: [`floptle_render::sun_shadow_matrix`] snaps the map to
/// a texel grid fixed in the world, measured from the world's origin. When the
/// sun turns by an angle, that grid moves by the angle times the camera's
/// distance from the origin. A planet's spin turns the sun by about a
/// thousandth of a degree a frame; ten thousand kilometres from the origin,
/// that is a couple of hundred metres a frame, so the grid lands somewhere new
/// within a texel every frame, and with texels of a few tens of centimetres
/// every shadow edge jittered while the camera stood still.
pub(crate) fn sun_step_direction(to_sun: floptle_core::math::Vec3, step: f32) -> floptle_core::math::Vec3 {
    use std::f32::consts::{FRAC_PI_2, PI, TAU};
    let step = if step.is_nan() { Light::SHADOW_SUN_STEP } else { step.clamp(0.0, 5.0) };
    if step <= 0.0 {
        return to_sun;
    }
    let ring = PI / (PI / step.to_radians()).round().max(1.0);
    let el = to_sun.y.clamp(-1.0, 1.0).asin();
    let el = (((el + FRAC_PI_2) / ring).floor().min(PI / ring - 1.0) + 0.5) * ring - FRAC_PI_2;
    let arc = TAU / (TAU * el.cos() / ring).round().max(1.0);
    let az = to_sun.z.atan2(to_sun.x);
    let az = ((az / arc).floor() + 0.5) * arc;
    floptle_core::math::Vec3::new(el.cos() * az.cos(), el.sin(), el.cos() * az.sin())
}

/// The sun shadow map's lanes for this view (`Light::shadow_map`): the far
/// map, and the near cascade when [`sun_near_distance`] asks for one. All
/// zero, and the march decides, unless the sun casts and the map is asked
/// for.
///
/// In stars mode the map is drawn toward the brightest star at the camera,
/// `star0` (its position relative to the camera, from [`star_uniforms`]), and
/// only that star reads it; the others keep the march. A system has several
/// stars, but one lights the ground at a time, and marching it for every lit
/// pixel cost a room three times what the same view cost outdoors.
pub(crate) fn sun_map_lanes(
    l: &Light,
    sun: [f32; 4],
    star0: Option<[f32; 4]>,
    view_proj: floptle_core::math::Mat4,
    camera: floptle_core::math::DVec3,
) -> SunMapLanes {
    let off = SunMapLanes::default();
    if !(l.shadows && l.shadow_map) {
        return off;
    }
    let toward = if l.stars {
        match star0 {
            Some(s) => s,
            None => return off,
        }
    } else {
        sun
    };
    let to_sun = floptle_core::math::Vec3::new(toward[0], toward[1], toward[2]).normalize_or_zero();
    if to_sun == floptle_core::math::Vec3::ZERO {
        return off;
    }
    let to_sun = sun_step_direction(to_sun, l.shadow_sun_step);
    let size = floptle_render::sun_map_size_for(l.shadow_map_size);
    // Softness widens the filter: 1.5 texels hard, about 7.5 at full softness.
    let radius = 1.5 + 6.0 * l.shadow_softness.clamp(0.0, 1.0);
    let offset = l.shadow_normal_offset.clamp(0.0, 16.0);
    let bias = l.shadow_depth_bias.clamp(0.0, 16.0);
    // One cascade's lanes over `distance`: its matrix, texel and lanes. The
    // map's depth runs over the box's whole reach toward the sun, and the
    // offset and bias are in its own texels.
    let cascade = |distance: f32| {
        let (vp, texel) = floptle_render::sun_shadow_matrix(to_sun, view_proj, distance, size, camera);
        let range = texel * size as f32 + 300.0;
        (vp.to_cols_array_2d(), texel, [1.0, radius, texel * offset, 1.0 / size as f32], texel * bias / range)
    };
    let (vp, _, map, far_bias) = cascade(l.shadow_distance);
    let mut lanes = SunMapLanes { vp, map, extra: [far_bias, 0.0, 0.0, 0.0], ..off };
    if let Some(near) = sun_near_distance(l) {
        let (near_vp, _, near_map, near_bias) = cascade(near);
        lanes.near_vp = near_vp;
        lanes.near = near_map;
        lanes.near_extra = [near_bias, SUN_NEAR_BAND, 0.0, 0.0];
    }
    lanes
}

/// The contact-shadow lane. Reported off when the sun's shadows are off, because
/// a contact shadow is the same shadow: leaving it running under a scene whose
/// shadows are switched off would mean "shadows off" did not mean off.
pub(crate) fn contact_uniform(l: &Light) -> [f32; 4] {
    [
        if l.contact_shadows && l.shadows { 1.0 } else { 0.0 },
        l.contact_length.clamp(0.01, 20.0),
        l.contact_steps.clamp(2, 32) as f32,
        l.contact_strength.clamp(0.0, 1.0),
    ]
}

/// The screen-space-reflection lane, `[on, reach, steps, thickness]`.
///
/// **`primed` is what makes the first frame right.** With no stored picture the
/// march has nothing to sample, and reporting "on" would have every mirror in
/// the scene read a black texture and go dark for a frame — at a load, at a
/// scene switch, at every window resize. Off until there is something to
/// reflect, and the environment map covers the gap, which is the same answer
/// the effect gives for a ray that leaves the screen.
pub(crate) fn ssr_uniform(l: &Light, primed: bool) -> [f32; 4] {
    [
        if l.reflections && primed { 1.0 } else { 0.0 },
        l.reflection_distance.clamp(0.1, 500.0),
        l.reflection_steps.clamp(8, 64) as f32,
        l.reflection_thickness.clamp(0.01, 20.0),
    ]
}

/// The ceiling on one reflected bounce — see [`Light::reflection_clamp`]. Rides
/// the probe lane rather than [`ssr_uniform`] because that vector is full.
///
/// **0 means no ceiling**, and that reading is deliberate: it is the value a
/// globals block that never heard of this field already holds, and it has to
/// mean "reflect as before" rather than "clamp everything to nothing".
pub(crate) fn reflection_clamp(l: &Light) -> f32 {
    l.reflection_clamp.clamp(0.0, 10_000.0)
}

/// The depth-fog uniforms for the Lighting node: `(fog_color, fog_params)` where
/// `fog_params = [start, end, on, dither_mode]` and the spare `fog_color.w` carries
/// the effective dither strength (0 = off). Fed to the raymarch/raster field globals
/// and the particle globals so meshes, matter, terrain and particles fog together —
/// and band-break identically. Packing into the two already-spare `.w` lanes keeps
/// the uniform layout (and its byte-sync with the WGSL structs) unchanged.
/// Volumetric-fog uniform lanes (`vol_fog_a/b`): densities/heights straight off
/// the Lighting node, `time` drifting the noise, and the camera's world height
/// so the shader can map camera-relative positions back to world y.
/// The third lane carries the light injection: amount, phase anisotropy, march
/// steps, and whether each step marches the sun shadow (the shafts). `fog_shafts`
/// is reported as off when the amount is 0 — with no light to inject there is
/// nothing for a shadow to darken, and a scene left on the flat look should not
/// be paying for a shadow march per step to reach it.
pub(crate) fn vol_fog_uniforms(l: &Light, time: f32, cam_y: f32) -> ([f32; 4], [f32; 4], [f32; 4]) {
    let amount = l.fog_light.max(0.0);
    (
        [
            l.fog_density.max(0.0),
            l.fog_height,
            l.fog_falloff.max(1e-3),
            l.fog_noise.clamp(0.0, 1.0),
        ],
        [
            l.fog_noise_scale.max(1e-3),
            time,
            cam_y,
            if l.fog && l.fog_volumetric { 1.0 } else { 0.0 },
        ],
        [
            amount,
            l.fog_anisotropy.clamp(-0.95, 0.95),
            l.fog_steps.clamp(2, 64) as f32,
            // 2: the shafts may read the sun shadow map (`fog_sun_tap`).
            match (l.fog_shafts && amount > 0.0, l.fog_shafts_map) {
                (false, _) => 0.0,
                (true, false) => 1.0,
                (true, true) => 2.0,
            },
        ],
    )
}

/// The lit fog's strengths lane (`vol_fog_d`): the sun, the lamps and the
/// ambient each stored as one minus its multiplier, so a Lighting node at its
/// defaults packs all zeros (exactly what a globals block that never heard of
/// the lane holds), and the ceiling in `w` (0 = none).
pub(crate) fn fog_strengths(l: &Light) -> [f32; 4] {
    [1.0 - l.fog_sun.max(0.0), 1.0 - l.fog_lamps.max(0.0), 1.0 - l.fog_ambient.max(0.0), l.fog_clamp.max(0.0)]
}

/// The third lane carries what did not fit: `x` = how much of the flat ramp the
/// SKY takes at the horizon. Reported as 0 whenever the fog is volumetric — that
/// mode reaches the sky by marching it, and applying the flat blend on top would
/// fog the same air twice.
/// The three uniform lanes depth fog occupies: `(fog_color, fog_params,
/// fog_extra)`.
pub(crate) type FogLanes = ([f32; 4], [f32; 4], [f32; 4]);

pub(crate) fn fog_uniforms(l: &Light) -> FogLanes {
    let dither = if l.fog_dither { l.fog_dither_strength.clamp(0.0, 1.0) } else { 0.0 };
    let sky = if l.fog_volumetric { 0.0 } else { l.fog_sky.clamp(0.0, 1.0) };
    (
        [l.fog_color[0], l.fog_color[1], l.fog_color[2], dither],
        [l.fog_start, l.fog_end.max(l.fog_start + 1e-3), if l.fog { 1.0 } else { 0.0 }, 0.0],
        [sky, 0.0, 0.0, 0.0],
    )
}

/// The water the point `p` is in: how deep, and the look it paints.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WaterAt {
    /// Metres under the surface of the deepest water `p` is in, whether or
    /// not that water has an underwater look; 0 in air. What a screen shader
    /// reads as `sceneWaterDepth()`.
    pub depth: f32,
    /// `(tint, visibility)` of the deepest water with a look that `p` is in:
    /// the engine's own underwater fog.
    pub look: Option<([f32; 3], f32)>,
}

/// The WaterVolume (or water a script declared, with an underwater look) the
/// point `p` is inside, if any: `(tint, visibility)`.
///
/// Deliberately computed from the ECS rather than from the physics sim, so it
/// answers in the editor viewport too — you can see what a sea looks like from
/// inside without entering Play, which is the only way tuning the tint is not
/// guesswork. Deepest volume wins, matching the physics rule exactly. With
/// nothing roofed over: the draw always asks [`underwater_at_open`].
#[cfg(test)]
pub(crate) fn underwater_at(
    world: &floptle_core::World,
    declared: &[floptle_core::water::DeclaredWater],
    p: floptle_core::math::DVec3,
) -> Option<([f32; 3], f32)> {
    underwater_at_open(world, declared, p, &|_, _, _| false)
}

/// [`underwater_at`], answering no where `roofed(p, up, depth)` says solid
/// ground stands between `p` and the surface straight above it: a sealed
/// cave below sea level is a cave, not the sea.
pub(crate) fn underwater_at_open(
    world: &floptle_core::World,
    declared: &[floptle_core::water::DeclaredWater],
    p: floptle_core::math::DVec3,
    roofed: &dyn Fn(floptle_core::math::DVec3, floptle_core::math::DVec3, f64) -> bool,
) -> Option<([f32; 3], f32)> {
    water_at_open(world, declared, p, roofed).look
}

thread_local! {
    /// The simulation time the frame is drawn at, for the swells on Water
    /// Volume nodes: [`set_swell_clock`].
    static SWELL_CLOCK: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// Say what simulation time this frame is drawn at (`Editor::swell_draw_time`),
/// once a frame before anything asks whether the camera is under water: a
/// node's waves stand where they are drawn.
pub(crate) fn set_swell_clock(t: f64) {
    SWELL_CLOCK.set(t);
}

fn swell_clock() -> f64 {
    SWELL_CLOCK.get()
}

/// Everything the draw asks about the water at `p`, from one walk of the
/// scene: the depth a screen shader reads, and the look the fog takes.
///
/// The two can come from different water. A volume with its `underwater` look
/// switched off still counts for the depth (a game drawing its own underwater
/// pass needs to know it is under), and never for the look.
pub(crate) fn water_at_open(
    world: &floptle_core::World,
    declared: &[floptle_core::water::DeclaredWater],
    p: floptle_core::math::DVec3,
    roofed: &dyn Fn(floptle_core::math::DVec3, floptle_core::math::DVec3, f64) -> bool,
) -> WaterAt {
    use floptle_core::math::DVec3;
    use floptle_core::{Matter, WaterKind};
    // The deepest water of any kind, and the deepest that paints a look.
    let mut deepest: Option<(f64, DVec3)> = None;
    let mut best: Option<(f64, [f32; 3], f32, DVec3)> = None;
    for (e, m) in world.query::<Matter>() {
        let Matter::WaterVolume {
            kind, radius, half_extents, frozen, tint, visibility, underwater, waves, ..
        } = m
        else {
            continue;
        };
        // A node with waves is under water where its moving surface is, as
        // the frame draws it.
        let swell = floptle_core::water::Swell::new(waves, DVec3::Y);
        let over = |local: DVec3, lay: floptle_core::water::Lay| swell.as_ref().map(|s| -s.over(local, lay, swell_clock()).above);
        // A frozen sea has no inside to be in, and a switched-off node is off
        // for the look as well as for the physics.
        if *frozen || floptle_core::is_disabled(world, e) {
            continue;
        }
        let wt = floptle_core::world_transform(world, e);
        let (depth, up) = match kind {
            WaterKind::Sea => {
                let r = (*radius * wt.scale.max_element().max(1e-4)) as f64;
                let local = wt.rotation.inverse().as_dquat() * (p - wt.translation);
                let depth = over(local, floptle_core::water::Lay::Round { radius: r }).unwrap_or(r - (p - wt.translation).length());
                (depth, (p - wt.translation).normalize_or_zero())
            }
            WaterKind::Pool => {
                let half = floptle_core::math::Vec3::new(
                    half_extents[0] * wt.scale.x,
                    half_extents[1] * wt.scale.y,
                    half_extents[2] * wt.scale.z,
                )
                .abs()
                .as_dvec3();
                let local = wt.rotation.inverse().as_dquat() * (p - wt.translation);
                if local.x.abs() > half.x || local.z.abs() > half.z || local.y < -half.y {
                    continue;
                }
                let depth = over(local, floptle_core::water::Lay::Flat { level: half.y }).unwrap_or(half.y - local.y);
                (depth, wt.rotation.as_dquat() * DVec3::Y)
            }
        };
        if depth <= 0.0 {
            continue;
        }
        if deepest.is_none_or(|(d, _)| depth > d) {
            deepest = Some((depth, up));
        }
        if *underwater && best.is_none_or(|(d, ..)| depth > d) {
            best = Some((depth, *tint, visibility.max(0.5), up));
        }
    }
    // Water a script declared looks the same from inside, unless it was
    // declared with no look at all.
    for w in declared {
        let at = w.at(p);
        if at.depth <= 0.0 {
            continue;
        }
        if deepest.is_none_or(|(d, _)| at.depth > d) {
            deepest = Some((at.depth, at.up));
        }
        if let Some(look) = w.look
            && best.is_none_or(|(d, ..)| at.depth > d)
        {
            best = Some((at.depth, look.tint, look.visibility.max(0.5), at.up));
        }
    }
    // Usually one body of water answers both, and the ray that looks for a
    // roof over it is cast once.
    let open_depth = deepest.filter(|(depth, up)| !roofed(p, *up, *depth)).map(|(d, _)| d);
    let look = best.and_then(|(depth, tint, vis, up)| {
        let open = match deepest {
            Some((d, _)) if d == depth => open_depth.is_some(),
            _ => !roofed(p, up, depth),
        };
        open.then_some((tint, vis))
    });
    WaterAt { depth: open_depth.unwrap_or(0.0) as f32, look }
}

/// Is there solid, drawn ground between `p` and the water's surface `depth`
/// metres straight up? What keeps a sealed cave under the sea dry to look at.
pub(crate) fn roofed_by(
    sim: Option<&floptle_physics::Sim>,
) -> impl Fn(floptle_core::math::DVec3, floptle_core::math::DVec3, f64) -> bool + '_ {
    move |p, up, depth| {
        let Some(sim) = sim else { return false };
        if sim.world.colliders.is_empty() || depth <= 0.0 {
            return false;
        }
        let from = (p - sim.world.origin).as_vec3();
        sim.world.raycast(from, up.as_vec3(), depth as f32).is_some()
    }
}

/// Mirror the scene's WaterVolume nodes for scripts, in world coordinates.
///
/// The transform is folded in here rather than in Lua so the script answer and
/// the solver's come from the same geometry — a scaled or rotated tank is one
/// shape, not two that have to be kept in step.
pub(crate) fn water_infos(
    world: &floptle_core::World,
) -> Vec<floptle_script::water_api::WaterInfo> {
    use floptle_core::{Matter, WaterKind};
    let mut out = Vec::new();
    for (e, m) in world.query::<Matter>() {
        let Matter::WaterVolume { kind, radius, half_extents, density, frozen, .. } = m else {
            continue;
        };
        if floptle_core::is_disabled(world, e) {
            continue;
        }
        let wt = floptle_core::world_transform(world, e);
        let q = wt.rotation.as_dquat();
        out.push(floptle_script::water_api::WaterInfo {
            entity: e.index(),
            sea: *kind == WaterKind::Sea,
            center: wt.translation.to_array(),
            radius: (*radius * wt.scale.max_element().max(1e-4)) as f64,
            half: [
                (half_extents[0] * wt.scale.x).abs().max(1e-4) as f64,
                (half_extents[1] * wt.scale.y).abs().max(1e-4) as f64,
                (half_extents[2] * wt.scale.z).abs().max(1e-4) as f64,
            ],
            rot: [q.x, q.y, q.z, q.w],
            density: *density,
            frozen: *frozen,
        });
    }
    out
}

/// The swell on each Water Volume node that has waves, with the node's
/// rotation: what `water.at` reads the moving surface from.
pub(crate) fn water_swells(
    world: &floptle_core::World,
) -> std::collections::HashMap<u32, floptle_script::water_api::NodeSwell> {
    let mut out = std::collections::HashMap::new();
    for (e, m) in world.query::<floptle_core::Matter>() {
        let floptle_core::Matter::WaterVolume { waves, .. } = m else { continue };
        if waves.is_empty() || floptle_core::is_disabled(world, e) {
            continue;
        }
        if let Some(swell) = floptle_core::water::Swell::new(waves, floptle_core::math::DVec3::Y) {
            let rot = floptle_core::world_transform(world, e).rotation.as_dquat();
            out.insert(e.index(), floptle_script::water_api::NodeSwell { swell: std::sync::Arc::new(swell), rot });
        }
    }
    out
}

/// [`fog_uniforms`], overridden while the camera is under water — plus the
/// `fog_params` the particle pass should use.
///
/// The scene's own fog is replaced rather than added to: underwater is a
/// different medium, not the same air with more of it. Going through the one
/// fog channel every draw path already reads is what makes meshes, terrain, SDF
/// matter and particles go murky *together* — a separate underwater pass would
/// have had to be taught about each of them, and would have missed one.
///
/// The two sets of params differ in volumetric mode and only there. Particles
/// fade on a plain distance ramp — they don't march the media — so handing them the volumetric
/// lane's `y` would hand them the sky-ray *fence*, a number an artist raises for
/// distant sky quality and which would then silently stop particles fading at
/// all. Instead the ramp is derived from the density itself: `2.3/σ` is where
/// the marched layer reaches ~90% coverage, so a particle disappears roughly
/// where the fog behind it does.
pub(crate) fn fog_uniforms_and_particles_at(
    l: &Light,
    world: &floptle_core::World,
    declared: &[floptle_core::water::DeclaredWater],
    roofed: &dyn Fn(floptle_core::math::DVec3, floptle_core::math::DVec3, f64) -> bool,
    cam: floptle_core::math::DVec3,
) -> (FogLanes, [f32; 4]) {
    fog_uniforms_and_particles_in(l, underwater_at_open(world, declared, cam, roofed))
}

/// [`fog_uniforms_and_particles_at`], for a camera already known to be under
/// water with the look `under` (or in air).
fn fog_uniforms_and_particles_in(l: &Light, under: Option<([f32; 3], f32)>) -> (FogLanes, [f32; 4]) {
    if let Some((tint, vis)) = under {
        let dither = if l.fog_dither { l.fog_dither_strength.clamp(0.0, 1.0) } else { 0.0 };
        // Start close to the eye: water attenuates from the first centimetre,
        // and a start distance would give you a crisp bubble of clear water
        // around the camera that moves with you.
        let params = [vis * 0.05, vis, 1.0, 0.0];
        // Under water the sky is water too — there is no horizon down here and
        // nothing to preserve overhead, so the background takes the tint in
        // full rather than by the scene's setting.
        return (([tint[0], tint[1], tint[2], dither], params, [1.0, 0.0, 0.0, 0.0]), params);
    }
    let (color, params, extra) = fog_uniforms(l);
    let particles = if l.fog && l.fog_volumetric {
        let full = 2.3 / l.fog_density.max(1e-4);
        [full * 0.15, full, 1.0, params[3]]
    } else {
        params
    };
    ((color, params, extra), particles)
}

/// The fog the screen-space AO pass fades out under, as a linear ramp
/// `[start, end, on, _]` over view distance, and how far under water the
/// camera is (`sceneWaterDepth` in a screen shader), from one walk of the
/// scene's water: what a view's post chain is handed each frame.
///
/// The fog is the particle pass's lanes, because they are already the one
/// linear answer for every fog the scene can have: the flat ramp, the
/// volumetric fog's equivalent, and the water the camera is under.
pub(crate) fn ao_fog_and_water_depth(
    world: &floptle_core::World,
    declared: &[floptle_core::water::DeclaredWater],
    roofed: &dyn Fn(floptle_core::math::DVec3, floptle_core::math::DVec3, f64) -> bool,
    cam: floptle_core::math::DVec3,
) -> ([f32; 4], f32) {
    let light = world.query::<Light>().next().map(|(_, l)| *l).unwrap_or_default();
    let water = water_at_open(world, declared, cam, roofed);
    (fog_uniforms_and_particles_in(&light, water.look).1, water.depth)
}

/// Harvest up to 32 proxy shadow occluders from the world's collider shapes —
/// how dynamic raster meshes cast sun shadows without being in the SDF field.
/// Mirrors the physics build: a RigidBody node casts its body shape; a Collidable
/// primitive casts the static shape `add_static_colliders` gives it (Cube →
/// 0.7·scale box, Sphere → 0.85·max-scale, Capsule → 0.5-sized). Static collider
/// Meshes don't proxy — they bake real shadow-only occluder volumes instead
/// (`refresh_mesh_occluders`), so a level casts with its true silhouette. Skips
/// switched-off nodes, bodies that draw nothing (every mesh under them hidden)
/// and `CastShadow(false)` opt-outs, and keeps the 32 nearest the camera;
/// returns zeros when shadows are off.
/// The proxy-occluder uniform block: `[count, 0, 0, 0]` plus the `prox_a` /
/// `prox_b` / `prox_rot` arrays the shadow march reads (see `field.wgsl`).
pub(crate) type ShadowProxies = ([f32; 4], [[f32; 4]; 32], [[f32; 4]; 32], [[f32; 4]; 32]);

pub(crate) fn collect_shadow_proxies(world: &World, cam_world: DVec3, enabled: bool) -> ShadowProxies {
    let mut a = [[0.0f32; 4]; 32];
    let mut b = [[0.0f32; 4]; 32];
    let mut r = [[0.0f32, 0.0, 0.0, 1.0]; 32];
    if !enabled {
        return ([0.0; 4], a, b, r);
    }
    // Every caster first, then the nearest 32 to the camera. Taking the first
    // 32 in scene order let bodies 300 m away cast while the enemies in front
    // of the player did not.
    let mut children: std::collections::HashMap<u32, Vec<Entity>> = std::collections::HashMap::new();
    for (e, p) in world.query::<floptle_core::Parent>() {
        children.entry(p.0.index()).or_default().push(e);
    }
    // A proxy stands in for what the body draws, so a body whose meshes are
    // all hidden (its model hidden past the fog, say) has no shadow to cast.
    // A body with no mesh under it at all still casts: that is a physics body
    // standing in for something drawn elsewhere, a first-person player's own.
    // `(has a mesh, has a visible mesh)`.
    fn meshes(world: &World, children: &std::collections::HashMap<u32, Vec<Entity>>, e: Entity, depth: u32) -> (bool, bool) {
        let hidden = matches!(world.get::<floptle_core::Visible>(e), Some(floptle_core::Visible(false)));
        let mut out = match world.get::<Matter>(e) {
            Some(Matter::Mesh { .. } | Matter::Primitive { .. }) => (true, !hidden),
            _ => (false, false),
        };
        if depth < 16 {
            for &c in children.get(&e.index()).map(Vec::as_slice).unwrap_or(&[]) {
                let (has, shown) = meshes(world, children, c, depth + 1);
                out = (out.0 || has, out.1 || (shown && !hidden));
            }
        }
        out
    }
    let casts = |e: Entity| {
        let (has, shown) = meshes(world, &children, e, 0);
        world.get::<floptle_core::CastShadow>(e).map(|c| c.0).unwrap_or(true)
            && !floptle_core::is_disabled(world, e)
            && !floptle_core::is_hidden(world, e)
            && (shown || !has)
    };
    // (distance to the camera past its reach, a, b, rot)
    type Found = (f32, [f32; 4], [f32; 4], [f32; 4]);
    let mut found: Vec<Found> = Vec::new();
    let no_rot = [0.0, 0.0, 0.0, 1.0];
    for (e, rb) in world.query::<floptle_core::RigidBody>() {
        if !casts(e) {
            continue;
        }
        let wt = floptle_core::world_transform(world, e);
        let c = (wt.translation - cam_world).as_vec3();
        let q = wt.rotation;
        let (pa, pb, rot, reach) = match rb.kind {
            floptle_core::BodyKind::Sphere => {
                let r = rb.world_radius(wt.scale);
                ([c.x, c.y, c.z, r], [0.0; 4], no_rot, r)
            }
            floptle_core::BodyKind::Capsule => {
                let up = wt.rotation * Vec3::Y;
                let r = rb.world_radius(wt.scale);
                let half = (0.5 * rb.world_height(wt.scale) - r).max(0.0);
                let (p0, p1) = (c - up * half, c + up * half);
                ([p0.x, p0.y, p0.z, r], [p1.x, p1.y, p1.z, 1.0], no_rot, half + r)
            }
            // At the size the body collides at: physics scales every body's
            // size by the node's world scale. Raw, a box under a scaled parent cast a shadow a sixth
            // of its size and the sun lit the inside of the building.
            // A mesh body as the box of its mesh (`half_extents` holds the
            // mesh's half-size once fitted).
            floptle_core::BodyKind::Box | floptle_core::BodyKind::Mesh => {
                let h = Vec3::from(rb.half_extents) * wt.scale;
                ([c.x, c.y, c.z, 0.0], [h.x, h.y, h.z, 2.0], [q.x, q.y, q.z, q.w], h.length())
            }
            // The box around its outline: the occluder field has boxes,
            // spheres and capsules, and a 2D body's shadow in a 3D sun is a
            // rare enough sight that its corners do not show.
            floptle_core::BodyKind::Polygon => {
                let [hx, hy] = rb.outline.half_extents();
                let [hx, hy] = if rb.outline.is_empty() { [rb.half_extents[0], rb.half_extents[1]] } else { [hx, hy] };
                let h = Vec3::new(hx, hy, rb.half_extents[2]) * wt.scale;
                ([c.x, c.y, c.z, 0.0], [h.x, h.y, h.z, 2.0], [q.x, q.y, q.z, q.w], h.length())
            }
        };
        found.push(((c.length() - reach).max(0.0), pa, pb, rot));
    }
    for (e, _) in world.query::<floptle_core::Collidable>() {
        if world.get::<floptle_core::RigidBody>(e).is_some() || !casts(e) {
            continue;
        }
        let wt = floptle_core::world_transform(world, e);
        let c = (wt.translation - cam_world).as_vec3();
        let s = wt.scale;
        let q = wt.rotation;
        let rot = [q.x, q.y, q.z, q.w];
        let (pa, pb, rot, reach) = match world.get::<Matter>(e) {
            Some(Matter::Primitive { shape, .. }) => match shape {
                floptle_core::Shape::Cube => {
                    let h = 0.7 * s;
                    ([c.x, c.y, c.z, 0.0], [h.x, h.y, h.z, 2.0], rot, h.length())
                }
                // Flat in Z → a thin oriented box occluder (w = 2.0 = box).
                floptle_core::Shape::Plane => {
                    let h = Vec3::new(0.7 * s.x, 0.7 * s.y, 0.02 * s.z.max(1.0));
                    ([c.x, c.y, c.z, 0.0], [h.x, h.y, h.z, 2.0], rot, h.length())
                }
                floptle_core::Shape::Sphere => {
                    let rad = 0.85 * s.max_element();
                    ([c.x, c.y, c.z, rad], [0.0; 4], no_rot, rad)
                }
                floptle_core::Shape::Capsule => {
                    let up = wt.rotation * Vec3::Y;
                    let radius = 0.5 * s.x.max(s.z);
                    let half = (0.5 * s.y).max(0.0);
                    let (p0, p1) = (c - up * half, c + up * half);
                    ([p0.x, p0.y, p0.z, radius], [p1.x, p1.y, p1.z, 1.0], no_rot, half + radius)
                }
            },
            _ => continue, // trimesh colliders don't proxy (see doc comment)
        };
        found.push(((c.length() - reach).max(0.0), pa, pb, rot));
    }
    // Stable, so equal distances keep scene order and a frame is repeatable.
    found.sort_by(|x, y| x.0.total_cmp(&y.0));
    let n = found.len().min(floptle_render::MAX_SHADOW_PROXIES);
    // The shader reads `x`; `y` is how many qualified, for `perf.counts()`.
    let candidates = found.len();
    for (i, (_, pa, pb, rot)) in found.into_iter().take(n).enumerate() {
        a[i] = pa;
        b[i] = pb;
        r[i] = rot;
    }
    ([n as f32, candidates as f32, 0.0, 0.0], a, b, r)
}

/// What the shadow march is given this frame, into the counts a game reads
/// (`perf.counts()`): proxies sent and left out, and the volumes it reads.
/// After the frame's other counts, because the volumes are only known once
/// the raymarch globals are filled.
pub(crate) fn note_shadow_casters(
    prof: &mut floptle_core::profile::FrameProfile,
    prox_count: [f32; 4],
    rm: &floptle_render::RaymarchGlobals,
) {
    let mut c = prof.counts();
    c.shadow_proxies = prox_count[0] as usize;
    c.shadow_proxies_dropped = (prox_count[1] as usize).saturating_sub(c.shadow_proxies);
    c.shadow_volumes = rm.vol_center.iter().filter(|v| v[3] >= 0.5).count();
    prof.set_counts(c);
}

/// How many of each field slot the scene asked for this frame, beside what
/// the raymarch globals hold, for [`note_field_slots`].
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FieldAsked {
    /// Volumes `fill_terrain_volumes` had no slot for.
    pub volumes_dropped: usize,
    /// Blobs the frame would draw, before the slot cap.
    pub blobs: usize,
    /// Field Shapes past the slot cap (`sync_field_shapes`).
    pub shapes_dropped: usize,
}

/// What the SDF field holds this frame, into the counts a game reads
/// (`perf.counts()`): its volume, blob and Field Shape slots used, and what
/// each ceiling left out. Read from the globals the frame uploads, so the
/// numbers are what the GPU was given.
pub(crate) fn note_field_slots(
    prof: &mut floptle_core::profile::FrameProfile,
    rm: &floptle_render::RaymarchGlobals,
    asked: FieldAsked,
) {
    let mut c = prof.counts();
    // Kinds as `field.wgsl` names them: 1 drawn and 3 meshed terrain are
    // matter in the field; 2 is an occluder bake that only casts.
    let kind = |w: f32| if w < 0.5 { 0 } else if (w - 2.0).abs() < 0.5 { 2 } else { 1 };
    c.field_volumes_terrain = rm.vol_center.iter().filter(|v| kind(v[3]) == 1).count();
    c.field_volumes_shadow_only = rm.vol_center.iter().filter(|v| kind(v[3]) == 2).count();
    c.field_volumes_dropped = asked.volumes_dropped;
    c.blobs = (rm.params[1] as usize).min(floptle_render::MAX_BLOBS);
    c.blobs_dropped = asked.blobs.saturating_sub(c.blobs);
    c.field_shapes = (rm.shape_meta[0] as usize).min(floptle_render::MAX_FIELD_SHAPES);
    c.field_shapes_dropped = asked.shapes_dropped;
    prof.set_counts(c);
}

/// What the raster passes were given this frame, into the counts a game reads
/// (`perf.counts()`): the sun map's casters drawn and left out, and the
/// triangles the colour pass was handed. After `sun_shadow_pass`.
pub(crate) fn note_raster_counts(
    prof: &mut floptle_core::profile::FrameProfile,
    raster: &floptle_render::Raster,
    instances: &[ShadowDraw],
    flsl: &[floptle_render::FlslDraw],
    skins: &[floptle_render::SkinDraw],
) {
    let mut c = prof.counts();
    let (drawn, given) = raster.sun_map_draws();
    c.sun_map_draws = drawn;
    c.sun_map_culled = given.saturating_sub(drawn);
    let tris = |id| raster.mesh_triangles(id) as u64;
    c.triangles = instances.iter().map(|d| tris(d.0)).sum::<u64>()
        + flsl.iter().map(|d| tris(d.0)).sum::<u64>()
        + skins.iter().map(|d| tris(d.mesh)).sum::<u64>();
    prof.set_counts(c);
}

/// The renderPasses span's own pieces, as parts a game reads in
/// `perf.parts()`, and what the raster passes encoded, into `perf.counts()`.
/// `phases` is the CPU time of the sun map, the depth prepass, the opaque
/// pass, the glass and the post chain, 0 for one that did not run. Takes the
/// raster's encode totals, so they start again from here.
pub(crate) fn note_render_parts(
    prof: &mut floptle_core::profile::FrameProfile,
    raster: &mut floptle_render::Raster,
    phases: [f32; 5],
) {
    let e = raster.take_encode_stats();
    let names = ["renderSunMap", "renderPrepass", "renderOpaque", "renderGlass", "renderPost"];
    for (name, ms) in names.into_iter().zip(phases) {
        if ms > 0.0 {
            prof.record_part(name, ms);
        }
    }
    prof.record_part("renderBucket", e.bucket_ms);
    prof.record_part("renderRecord", e.record_ms);
    prof.record_part("renderSubmit", e.submit_ms);
    let mut c = prof.counts();
    c.encode_passes = e.passes;
    c.encode_draws = e.draws;
    c.encode_pipeline_sets = e.pipeline_sets;
    c.encode_bind_sets = e.bind_sets;
    c.encode_vertex_sets = e.vertex_sets;
    c.encode_index_sets = e.index_sets;
    c.encode_skipped = e.skipped;
    c.encode_submits = e.submits;
    c.shader_paths = e.shader_paths;
    prof.set_counts(c);
}

/// Cache key for a mesh shadow-occluder bake: the asset path + the node's world
/// rotation and scale quantized to 1e-3. Translation is absent —
/// the volume anchors on the node's f64 translation per frame, so moving a map
/// never rebakes; only re-orienting or rescaling it does.
pub(crate) type OccKey = (String, [i32; 4], [i32; 3]);

/// Resolve the scene's Skybox node into raymarch uniform fields:
/// `(sky_params [mode, size, _, _], sky_tint rgba, sky_rot 3 columns, solid_color rgb)`.
/// Falls back to the default dark background when there's no Skybox node.
pub(crate) fn skybox_uniforms(
    world: &floptle_core::World,
) -> ([f32; 4], [f32; 4], [[f32; 4]; 3], [f32; 3]) {
    // A disabled Skybox is not the scene's sky. That matters beyond the
    // Inspector's checkbox: it is how an additive layer loaded with
    // `{ environment = true }` takes the environment over — the base scene's
    // node steps aside rather than racing the layer's for this first match.
    let found = world.query::<Matter>().find_map(|(e, m)| match m {
        Matter::Skybox { color, size, texture, tint, .. }
            if world.get::<floptle_core::Disabled>(e).is_none() =>
        {
            Some((e, *color, *size, texture.is_some(), *tint))
        }
        _ => None,
    });
    match found {
        Some((e, color, size, textured, tint)) => {
            let rot = floptle_core::world_transform(world, e).rotation;
            let m = Mat3::from_quat(rot.inverse());
            let rot_cols = [
                [m.x_axis.x, m.x_axis.y, m.x_axis.z, 0.0],
                [m.y_axis.x, m.y_axis.y, m.y_axis.z, 0.0],
                [m.z_axis.x, m.z_axis.y, m.z_axis.z, 0.0],
            ];
            (
                [if textured { 1.0 } else { 0.0 }, size, 0.0, 0.0],
                [tint[0], tint[1], tint[2], 1.0],
                rot_cols,
                color,
            )
        }
        None => (
            [0.0; 4],
            [1.0; 4],
            [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]],
            [0.02, 0.02, 0.05],
        ),
    }
}

/// Resolve the scene's PostProcess node for the renderer: the PostStack settings
/// (bloom / vignette / SSAO) plus the raymarch SDF-ao params `[on, strength,
/// radius, _]`. A disabled chain — or a node deleted mid-session — turns
/// everything off (it self-heals back on the next scene load).
/// The sky cache's view on the window path: the Scene view, or a game's
/// own window.
pub(crate) const SKY_VIEW_WINDOW: u64 = 0;
/// …on the offscreen path, the game's own view (a docked Game panel, a
/// build's frame, `floptle shot`).
pub(crate) const SKY_VIEW_GAME: u64 = 1;
/// …and every other view (a render target, a reflection probe, a stacked
/// layer), which share one name: one view keeps the cache, so these march
/// while the game's view is drawing.
pub(crate) const SKY_VIEW_SIDE: u64 = 2;

/// The scene's sky cache, brought up to date for one view before its passes
/// shade: turned on, off or to a new reach when the Lighting node's
/// `sky_cache_reach` changed (only then, as it allocates), then refreshed
/// for this view, which binds the view's cache or, for a view that keeps
/// none, unbinds the last one so its `skyOcclusion` calls march. Call it
/// after the frame's globals are uploaded. The lattice is anchored to the
/// world the camera stands on ([`camera_frame`]), so a world moving along
/// its orbit carries its cells with it.
pub(crate) fn sync_sky_cache(
    gpu: &floptle_render::Gpu,
    raymarch: &mut floptle_render::Raymarch,
    light: &Light,
    rm: floptle_render::RaymarchGlobals,
    cam_world: DVec3,
    frame: Option<floptle_render::FramePose>,
    view: u64,
) {
    let want = light.sky_cache();
    if raymarch.sky_cache() != want {
        raymarch.set_sky_cache(gpu, want);
    }
    if want.is_none() {
        return;
    }
    // No world to stand on: the lattice holds still at the origin, under an
    // id no entity's can be.
    let (anchor, anchor_id) = frame.map_or((DVec3::ZERO, u64::MAX), |f| (f.pos, f.id));
    let at = floptle_render::sky_cache::SkyView { cam: cam_world, anchor, anchor_id };
    raymarch.refresh_sky_cache(gpu, rm, at, view);
}

/// The camera history motion blur reprojects against: the previous frame's
/// view-projection, where the camera was when it was taken, and the frame it
/// rode ([`camera_frame`]).
pub(crate) type MotionHistory = (floptle_core::math::Mat4, DVec3, Option<floptle_render::FramePose>);

/// The frame the camera rides: the world it stands on, if it stands on one
/// (within [`crate::terrain_edit::ON_BODY_RADII`] of a celestial body's
/// radius, the same rule the terrain meshes by), the nearest of them by
/// radii. What stands still for the player is what stands still in it, so
/// the effects that compare this frame with the last (reflections, motion
/// blur) compare in it: see [`floptle_render::FramePose`]. `None` in a world
/// with no bodies, where absolute space is the frame.
pub(crate) fn camera_frame(world: &World, cam_world: DVec3) -> Option<floptle_render::FramePose> {
    let mut best: Option<(f64, floptle_render::FramePose)> = None;
    for (e, cb) in world.query::<floptle_core::CelestialBody>() {
        if cb.body_radius <= 0.0 {
            continue;
        }
        let wt = floptle_core::world_transform(world, e);
        let radii = (wt.translation - cam_world).length() / cb.body_radius;
        if radii < crate::terrain_edit::ON_BODY_RADII && best.is_none_or(|(r, _)| radii < r) {
            let id = (u64::from(e.generation()) << 32) | u64::from(e.index());
            best = Some((radii, floptle_render::FramePose { id, pos: wt.translation, rot: wt.rotation.normalize().as_dquat() }));
        }
    }
    best.map(|(_, f)| f)
}

/// Fill in the per-frame half of motion blur and return the history to keep.
///
/// The scene owns the shutter; the frame owns the two matrices and the streak
/// ceiling, because only the frame knows which camera is rendering and how many
/// pixels tall it is.
///
/// **The world is camera-relative**, so the previous view-projection
/// cannot be used as it was taken: a point sitting still in the world has a
/// different relative position in each frame's coordinates. Shifting by how far
/// the camera itself moved is what turns "where was this pixel" into a question
/// about the scene rather than about the origin.
///
/// With no history — the first frame after a load, a scene switch, a camera cut
/// — the previous matrix is the current one, so every pixel reports zero motion
/// and the frame is left sharp. That is the right answer for a cut, and the only
/// safe one: the alternative is one frame smeared by whatever the camera used to
/// be looking at.
pub(crate) fn motion_frame(
    s: &mut floptle_render::PostSettings,
    prev: Option<MotionHistory>,
    view_proj: floptle_core::math::Mat4,
    cam_world: DVec3,
    frame: Option<floptle_render::FramePose>,
    height: u32,
) -> MotionHistory {
    // The ceiling scales with the frame, because the same streak in uv is twice
    // as long on a 2160-tall picture as on a 1080-tall one — a fixed pixel cap
    // would be a different look at every window size.
    s.motion_max = (height.max(1) as f32 * 0.05).clamp(8.0, 96.0);
    s.motion_inv_view_proj = view_proj.inverse().to_cols_array_2d();
    // Motion relative to the frame the camera rides: on a world carried
    // round its orbit, a wall beside the player has not moved.
    s.motion_prev_view_proj = match prev {
        Some((vp, at, then)) => floptle_render::ssr::reproject_in_frame(vp, at, then, cam_world, frame).to_cols_array_2d(),
        None => view_proj.to_cols_array_2d(),
    };
    (view_proj, cam_world, frame)
}

/// Resolve the PostProcess node's **focus node** into a focus distance for one
/// camera, or `None` when the scene isn't using one.
///
/// Separate from [`post_process_uniforms`] because it is the one post setting
/// that depends on where the camera is, and the editor renders the same scene
/// from more than one — the Scene view, the Game view, a camera preview. Folding
/// it into the settings would pick one of those cameras and be wrong in the
/// others: the Scene view would show the game camera's focus while you fly
/// around, which reads as the effect being broken.
///
/// A name that resolves to nothing returns `None`, so the authored `dof_focus`
/// stands. Renaming a node must not silently soften the whole frame.
pub(crate) fn dof_focus_distance(
    world: &floptle_core::World,
    cam_pos: floptle_core::math::DVec3,
) -> Option<f32> {
    let name = world.query::<Matter>().find_map(|(e, m)| match m {
        Matter::PostProcess { dof_focus_node, enabled, .. }
            if *enabled
                && !dof_focus_node.is_empty()
                && world.get::<floptle_core::Disabled>(e).is_none() =>
        {
            Some(dof_focus_node.clone())
        }
        _ => None,
    })?;
    let target = world
        .query::<floptle_core::Name>()
        .find(|(e, n)| n.0 == name && world.get::<floptle_core::Disabled>(*e).is_none())
        .map(|(e, _)| e)?;
    let p = floptle_core::world_transform(world, target).translation;
    Some((p - cam_pos).length() as f32)
}

/// Whether the project's edges are smoothed (FXAA). Never in retro mode: its
/// chunky pixels are the look, and smoothing them before the upscale would
/// blur every one.
pub(crate) fn fxaa_on(project: &floptle_scene::ProjectConfigDoc) -> bool {
    !project.retro && project.antialias_resolved() == floptle_scene::AntialiasDoc::Fxaa
}

pub(crate) fn post_process_uniforms(world: &floptle_core::World) -> (floptle_render::PostSettings, [f32; 4]) {
    use floptle_core::AoMode;
    // `PostSettings::default()` is off, and is the one definition of what the
    // identity values are — half of them are 1.0, and writing them out a second
    // time here is how the two drift.
    let off = floptle_render::PostSettings::default();
    for (e, m) in world.query::<Matter>() {
        // Same rule as the skybox above: a disabled chain is not the scene's
        // chain, so it is skipped rather than returning `off` — which would let
        // a base scene's sleeping node veto the layer that replaced it.
        if world.get::<floptle_core::Disabled>(e).is_some() {
            continue;
        }
        if let Matter::PostProcess {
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
            sharpen,
            denoise,
            grain,
            grain_size,
            dof_focus,
            dof_range,
            dof_near_range,
            dof_max_blur,
            dof_blades,
            dof_blade_rotation,
            dof_highlight,
            dof_quality,
            motion_blur,
            motion_samples,
            dof_show_focus,
            // Resolved per viewport, against that viewport's own camera —
            // see `dof_focus_distance`. It cannot be folded in here: this
            // function does not know which eye is about to render.
            dof_focus_node: _,
            screen_shaders: _,
        } = m
        {
            if !enabled {
                return (off, [0.0; 4]);
            }
            let s = floptle_render::PostSettings {
                bloom: *bloom,
                bloom_threshold: *bloom_threshold,
                bloom_intensity: *bloom_intensity,
                vignette: *vignette,
                vignette_strength: *vignette_strength,
                vignette_radius: *vignette_radius,
                // No strength is no pass: a settings screen's "AO off" that
                // only zeroed the strength still paid the whole pass.
                ssao: *ao == AoMode::ScreenSpace && *ao_strength > 0.0,
                ssao_strength: *ao_strength,
                ssao_radius: *ao_radius,
                posterize_bands: *posterize_bands,
                posterize_dither: *posterize_dither,
                posterize_chroma: *posterize_chroma,
                // A tonemap the scene never chose falls back to Clip, which is
                // what the pipeline did before there was a choice.
                tonemap: floptle_render::Tonemap::ALL
                    .get(*tonemap as usize)
                    .copied()
                    .unwrap_or_default(),
                exposure: *exposure,
                contrast: *contrast,
                saturation: *saturation,
                temperature: *temperature,
                tint: *tint,
                lift: *lift,
                grade_gamma: *grade_gamma,
                gain: *gain,
                aberration: *aberration,
                distortion: *distortion,
                sharpen: *sharpen,
                denoise: *denoise,
                grain: *grain,
                grain_size: *grain_size,
                dof_focus: *dof_focus,
                dof_range: *dof_range,
                dof_near_range: *dof_near_range,
                dof_max_blur: *dof_max_blur,
                dof_blades: *dof_blades,
                dof_blade_rotation: dof_blade_rotation.to_radians(),
                dof_highlight: *dof_highlight,
                dof_quality: *dof_quality,
                dof_show_focus: *dof_show_focus,
                // The shutter comes from the scene; the two matrices and the
                // streak ceiling come from the frame (and only the game view
                // fills them — see `motion_frame`).
                motion_blur: *motion_blur,
                motion_samples: *motion_samples,
                // The accessibility filter is a preference, not a scene
                // setting — the caller folds it in after this,
                // and `time` likewise comes from the frame, not the node.
                ..floptle_render::PostSettings::default()
            };
            let ao_p =
                if *ao == AoMode::Sdf && *ao_strength > 0.0 { [1.0, *ao_strength, *ao_radius, 0.0] } else { [0.0; 4] };
            return (s, ao_p);
        }
    }
    (off, [0.0; 4])
}

#[cfg(test)]
mod motion_frame_tests {
    use super::*;
    use floptle_core::math::{DQuat, Mat4, Vec4};

    /// Where a ground point is on screen this frame, and where the blur reads
    /// it was a frame ago, for a camera driving 0.4 m across a planet whose
    /// pose goes from `a` to `b` between the two frames.
    fn streak(a: (DVec3, DQuat), b: (DVec3, DQuat)) -> Vec<(f32, f32, f32, f32)> {
        let proj = Mat4::perspective_rh(1.0, 1.333, 0.1, 1000.0);
        let look = DQuat::from_rotation_x(-0.35);
        let cam = |pose: (DVec3, DQuat), local: DVec3| (pose.0 + pose.1 * local, pose.1 * look);
        let vp = |rot: DQuat| proj * Mat4::from_quat(rot.inverse().as_quat());
        let pose = |p: (DVec3, DQuat)| Some(floptle_render::FramePose { id: 7, pos: p.0, rot: p.1 });
        let (c0, r0) = cam(a, DVec3::new(0.0, 32.0, 6.0));
        let (c1, r1) = cam(b, DVec3::new(0.4, 32.0, 6.0));
        let mut s = floptle_render::PostSettings::default();
        let prev = (vp(r0), c0, pose(a));
        let _ = motion_frame(&mut s, Some(prev), vp(r1), c1, pose(b), 240);
        let prev_vp = Mat4::from_cols_array_2d(&s.motion_prev_view_proj);
        let mut out = Vec::new();
        for gx in [-6.0, 0.0, 6.0] {
            for gz in [-4.0, -10.0] {
                let g = b.0 + b.1 * DVec3::new(gx, 30.0, gz);
                let rel = (g - c1).as_vec3();
                let ndc = |c: Vec4| (c.x / c.w, c.y / c.w);
                let (nx, ny) = ndc(vp(r1) * rel.extend(1.0));
                let (px, py) = ndc(prev_vp * rel.extend(1.0));
                out.push((nx, ny, px, py));
            }
        }
        out
    }

    /// **Motion blur on a world that moves every tick streaks along the
    /// camera's own motion over it.** A player driving across a planet on its
    /// orbit, the planet turning, must see the same streaks as on a planet
    /// standing still.
    #[test]
    fn motion_blur_on_a_moving_world_streaks_as_on_a_still_one() {
        let still = (DVec3::new(4.0e6, 0.0, -2.0e6), DQuat::IDENTITY);
        let calm = streak(still, still);
        let turned = DQuat::from_rotation_y(0.4) * DQuat::from_rotation_z(0.2);
        let from = (DVec3::new(4.0e6, 0.0, -2.0e6), turned);
        let to = (from.0 + DVec3::new(6.0, 0.5, -3.0), DQuat::from_rotation_y(0.003) * turned);
        let moving = streak(from, to);
        // The fixture: the drive streaks the ground.
        assert!(calm.iter().any(|(nx, _, px, _)| (nx - px).abs() > 0.01), "the fixture: the drive moves nothing on screen: {calm:?}");
        for (c, m) in calm.iter().zip(&moving) {
            let (dc, dm) = ((c.0 - c.2, c.1 - c.3), (m.0 - m.2, m.1 - m.3));
            assert!((dc.0 - dm.0).abs() < 1e-3 && (dc.1 - dm.1).abs() < 1e-3, "a streak on the moving world {dm:?} is not the still world's {dc:?}");
        }
    }
}

#[cfg(test)]
mod star_tests {
    use super::*;
    use floptle_core::{CelestialBody, World};

    fn star(world: &mut World, at: DVec3, luminosity: f32) {
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform { translation: at, ..Default::default() });
        world.insert(e, CelestialBody { luminosity, ..Default::default() });
    }

    /// Three neighbour stars at about 1e-4 of the home star's light at the
    /// camera are left out, so a room lit by one star marches one shadow ray.
    #[test]
    fn a_star_too_faint_to_see_is_left_out_of_the_lighting() {
        let mut world = World::default();
        star(&mut world, DVec3::new(10_000.0, 0.0, 0.0), 1.0);
        for i in 0..3 {
            // 100x the distance at the same luminosity: 1e-4 of the light.
            star(&mut world, DVec3::new(0.0, 1.0e6, 1.0e5 * i as f64), 1.0);
        }
        let light = Light { stars: true, ..Default::default() };
        let (meta, pos, _) = star_uniforms(&world, &light, DVec3::ZERO);
        assert_eq!(meta[0], 1.0, "only the home star should light the scene");
        assert!(pos[0][0] > 9_000.0, "and it is the home star: {:?}", pos[0]);

        // A neighbour bright enough to see (a tenth of the home star) stays.
        star(&mut world, DVec3::new(0.0, 0.0, 31_623.0), 1.0);
        let (meta, ..) = star_uniforms(&world, &light, DVec3::ZERO);
        assert_eq!(meta[0], 2.0, "a star at a tenth of the light must still be drawn");
    }

    /// Holding the key light moves the brightest star's light to the Lighting
    /// node's direction, at the star's own distance, and every single-light
    /// reader follows: `light_dir`, particles, the shadow map's aim. A second
    /// star stays where it is, and releasing the hold puts the first back.
    #[test]
    fn a_held_key_light_moves_the_brightest_star_and_nothing_else() {
        let mut world = World::default();
        star(&mut world, DVec3::new(10_000.0, 0.0, 0.0), 1.0);
        star(&mut world, DVec3::new(0.0, 0.0, -31_623.0), 1.0);
        let free = Light { stars: true, direction: [0.0, 1.0, 0.0], ..Default::default() };
        let held = Light { key_override: true, ..free };
        let (_, p0, c0) = star_uniforms(&world, &free, DVec3::ZERO);
        let (meta, p1, c1) = star_uniforms(&world, &held, DVec3::ZERO);
        assert_eq!(meta[0], 2.0);
        let d = Vec3::new(p1[0][0], p1[0][1], p1[0][2]);
        assert!((d.length() - 10_000.0).abs() < 0.5, "the held star keeps its distance: {d:?}");
        assert!(d.normalize().dot(Vec3::Y) > 0.9999, "and stands where the direction points: {d:?}");
        assert_eq!(p1[1], p0[1], "the second star moved");
        assert_eq!(c1[0], c0[0], "the held star's colour and strength are still its own");
        let sun = sun_vec(&world, &held, DVec3::ZERO);
        assert!(Vec3::new(sun[0], sun[1], sun[2]).normalize().dot(Vec3::Y) > 0.9999, "light_dir still follows the star: {sun:?}");
        let pl = particle_light(&world, &held, DVec3::ZERO);
        assert!(pl.dir[1] > 0.0 && pl.dir[0].abs() < 1.0, "particles still follow the star: {:?}", pl.dir);

        // With the light's own colour: rgb × k / d² comes to colour × intensity.
        let tinted = Light { key_override_color: true, color: [1.0, 0.5, 0.25], intensity: 2.0, ..held };
        let (_, _, c) = star_uniforms(&world, &tinted, DVec3::ZERO);
        let strength = c[0][3] / (10_000.0f32 * 10_000.0);
        assert_eq!(&c[0][..3], &[1.0, 0.5, 0.25]);
        assert!((strength - 2.0).abs() < 1e-3, "the held star shines at {strength}, not the light's 2.0");
        assert_eq!(c[1], c0[1], "the second star's colour changed");
    }
}

#[cfg(test)]
mod light_split_tests {
    use super::*;
    use floptle_core::{Lighting2D, Lit2D, Matter, World};

    fn light_at(world: &mut World, x: f64, mode: Option<Lighting2D>) -> floptle_core::Entity {
        let e = world.spawn();
        world.insert(e, Matter::PointLight { color: [1.0, 0.5, 0.25], intensity: 2.0, range: 8.0, shape: Default::default() , shadows: false, spot_angle: floptle_core::OMNI_ANGLE, spot_softness: 0.25, fog: 1.0});
        world.insert(
            e,
            floptle_core::transform::Transform {
                translation: DVec3::new(x, 0.0, 0.0),
                ..Default::default()
            },
        );
        if let Some(l) = mode {
            world.insert(e, l);
        }
        e
    }

    fn layers() -> Vec<String> {
        vec!["Default".into(), "Terrain".into(), "Characters".into()]
    }

    /// **A window follows the sun.** Its slot carries the sun's colour ×
    /// strength times its own and the sun's travel; with the sun off it takes
    /// no slot at all, and with no 2D sun in the scene it shines as itself,
    /// down its own −Y arrow.
    #[test]
    fn a_window_light_takes_the_suns_colour_and_way() {
        let window = |world: &mut World| {
            light_at(world, 0.0, Some(Lighting2D { mode: Lit2D::Yes, follow_sun: true, ..Default::default() }))
        };
        let mut alone = World::default();
        window(&mut alone);
        let s = split_point_lights(&alone, DVec3::ZERO, &layers(), true);
        assert_eq!(s.two_d.count, 1);
        assert_eq!(&s.two_d.color[0][..3], &[2.0, 1.0, 0.5], "no sun: its own colour × intensity");
        assert_eq!(s.two_d.sky[0], [0.0, -1.0, 1.0, 0.0], "no sun: down its own arrow");

        let mut world = World::default();
        window(&mut world);
        let sun = light_at(&mut world, 5.0, Some(Lighting2D { mode: Lit2D::Yes, sun: true, ..Default::default() }));
        world.insert(sun, floptle_core::transform::Transform {
            rotation: floptle_core::math::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            ..Default::default()
        });
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), true);
        let w = (0..s.two_d.count).find(|&i| s.two_d.sky[i][2] > 0.5).expect("the window's slot");
        // The sun is (1, 0.5, 0.25) × 2; the window the same again.
        assert_eq!(&s.two_d.color[w][..3], &[4.0, 1.0, 0.25], "the sun's colour times its own");
        // Turned a quarter about Z, the sun's −Y points along +X.
        assert!((s.two_d.sky[w][0] - 1.0).abs() < 1e-5 && s.two_d.sky[w][1].abs() < 1e-5, "the sun's way: {:?}", s.two_d.sky[w]);

        if let Some(Matter::PointLight { intensity, .. }) = world.get_mut::<Matter>(sun) {
            *intensity = 0.0;
        }
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), true);
        assert_eq!(s.two_d.count, 0, "night: the window is dark and gives its slot back");
    }

    /// A light belongs to exactly one system. A 2D torch that also lit meshes
    /// would wash over any 3D prop that wandered into a flat scene, and the
    /// whole point of the flag is that the two are separable.
    #[test]
    fn a_light_lands_on_one_side_and_only_one() {
        let mut world = World::default();
        light_at(&mut world, 0.0, None); // auto
        light_at(&mut world, 1.0, Some(Lighting2D { mode: Lit2D::No, ..Default::default() }));

        // Flat scene: auto is 2D, the stated 3D one is not.
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), true);
        assert_eq!((s.two_d.count, s.three_d.count), (1, 1));
        // Perspective scene: both are 3D and nothing is on the 2D side.
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
        assert_eq!((s.two_d.count, s.three_d.count), (0, 2));
    }

    /// A scene with no 2D lights in it must hand the 3D shader exactly what it
    /// always got — same count, same slots, same numbers.
    #[test]
    fn a_scene_with_no_2d_lights_shades_as_it_always_did() {
        let mut world = World::default();
        light_at(&mut world, 3.0, None);
        light_at(&mut world, -2.0, None);
        let s = split_point_lights(&world, DVec3::new(1.0, 0.0, 0.0), &layers(), false);
        let (count, pos, col) = (s.three_d.count, s.three_d.pos, s.three_d.color);
        assert_eq!(count, 2, "both lights are 3D in a perspective scene");
        assert_eq!(pos[0], [2.0, 0.0, 0.0, 8.0], "camera-relative, range in w");
        assert_eq!(col[0], [2.0, 1.0, 0.5, 0.0], "colour times intensity");
    }

    /// Naming no layers is every layer, all the way to the GPU. A default that
    /// arrived as a zero mask would light nothing, which is the same bug as a
    /// light that lit nothing until a list was filled in — just further away
    /// from where anybody would look for it.
    #[test]
    fn a_light_that_names_no_layers_arrives_reaching_all_of_them() {
        let mut world = World::default();
        light_at(&mut world, 0.0, Some(Lighting2D { mode: Lit2D::Yes, ..Default::default() }));
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
        assert_eq!(s.two_d.count, 1);
        assert_eq!(s.two_d.mask[0], [!0u32; 4], "the mask must be all-ones, never zero");
    }

    /// Named layers become rank bits, so the shader compares a number rather
    /// than a string. A name the project no longer has contributes no bit — the
    /// light does not reach a layer that does not exist.
    #[test]
    fn named_layers_become_rank_bits() {
        let mut world = World::default();
        light_at(
            &mut world,
            0.0,
            Some(Lighting2D {
                mode: Lit2D::Yes,
                layers: vec!["Characters".into(), "Gone".into()],
                ..Default::default()
            }),
        );
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
        assert_eq!(s.two_d.mask[0], [1 << 2, 0, 0, 0], "only Characters, which is rank 2");
    }

    /// A rank past the 32nd has to land in a later word, not fall off the end of
    /// the first one. A project with that many sorting layers would otherwise
    /// find every layer past the 32nd unlit by every light, with nothing said.
    #[test]
    fn a_layer_past_the_thirty_second_still_gets_a_bit() {
        let mut world = World::default();
        let names: Vec<String> = (0..40).map(|i| format!("layer{i}")).collect();
        light_at(
            &mut world,
            0.0,
            Some(Lighting2D { mode: Lit2D::Yes, layers: vec!["layer35".into()], ..Default::default() }),
        );
        let s = split_point_lights(&world, DVec3::ZERO, &names, false);
        assert_eq!(s.two_d.mask[0], [0, 1 << 3, 0, 0], "rank 35 is bit 3 of word 1");
    }

    /// A light turned off must not hold a slot. Scripts cannot create a
    /// `PointLight`, so authoring N and parking the spare ones at zero is the
    /// only pool available — and a parked light that consumed the budget would
    /// mean the pool exhausts all sixteen and lights nothing.
    #[test]
    fn a_light_switched_off_does_not_hold_a_slot() {
        let mut world = World::default();
        let dark = light_at(&mut world, 0.0, None);
        world.insert(
            dark,
            Matter::PointLight { color: [1.0; 3], intensity: 0.0, range: 8.0, shape: Default::default() , shadows: false, spot_angle: floptle_core::OMNI_ANGLE, spot_softness: 0.25, fog: 1.0},
        );
        let spent = light_at(&mut world, 1.0, None);
        world.insert(spent, Matter::PointLight { color: [1.0; 3], intensity: 1.0, range: 0.0, shape: Default::default() , shadows: false, spot_angle: floptle_core::OMNI_ANGLE, spot_softness: 0.25, fog: 1.0});
        light_at(&mut world, 2.0, None); // the only one actually lighting anything

        let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
        assert_eq!(s.three_d.count, 1, "a parked light took a slot");
        assert_eq!(s.three_d.pos[0][0], 2.0, "…and the wrong one survived");
    }

    /// A node you switched off is off. `Disabled` already takes a node out of
    /// physics, stops its scripts and stops it drawing — a lamp prefab you
    /// disabled that still lit the room is the one reading nobody expects, and
    /// it spent a slot doing it.
    ///
    /// The subtree counts, because that is what `Disabled` means everywhere
    /// else: disabling the lamp disables the bulb hanging off it.
    #[test]
    fn a_switched_off_node_does_not_light_the_scene() {
        let mut world = World::default();
        let off = light_at(&mut world, 0.0, None);
        world.insert(off, floptle_core::Disabled);
        // A child of a disabled node, which is how a prefab actually carries
        // its light.
        let child = light_at(&mut world, 1.0, None);
        world.insert(child, floptle_core::Parent(off));
        light_at(&mut world, 2.0, None); // the one still switched on

        let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
        assert_eq!(s.three_d.count, 1, "a disabled node's light still lit the scene");
        assert_eq!(s.three_d.pos[0][0], 2.0, "…and it was the wrong one that survived");
        assert_eq!(s.dropped, 0, "nothing was dropped — they never qualified");
    }

    /// Which sixteen survive must depend on the lights and the camera, and on
    /// nothing else. The bug this guards is the nastiest kind: ECS iteration
    /// order moves as things spawn and despawn, so an order-dependent choice
    /// would drop a different light from frame to frame with nothing in the
    /// scene having changed — a torch that goes out when an enemy dies
    /// somewhere else, which a player reads as a tell.
    #[test]
    fn the_chosen_sixteen_do_not_depend_on_iteration_order() {
        let build = |near_first: bool| {
            let mut world = World::default();
            let xs: Vec<i32> = if near_first { (0..24).collect() } else { (0..24).rev().collect() };
            for x in xs {
                light_at(&mut world, x as f64 * 10.0, None);
            }
            let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
            let mut got: Vec<i32> =
                (0..s.three_d.count).map(|i| s.three_d.pos[i][0].round() as i32).collect();
            got.sort_unstable();
            got
        };
        let near_first = build(true);
        assert_eq!(near_first.len(), 16, "the cap still caps");
        assert_eq!(near_first, build(false), "the same scene chose a different sixteen");
        // …and it kept the ones nearest the camera, not the first it happened
        // to walk over.
        assert_eq!(near_first, (0..16).map(|i| i * 10).collect::<Vec<_>>());
    }

    /// A light crossing the edge of the sixteen must fade across it, not blink.
    /// The camera walks past seventeen lamps in a row; at every step, every
    /// lamp's brightness in the slots must move only a little, including the
    /// steps where one lamp loses its slot to another.
    #[test]
    fn a_light_crossing_the_cap_fades_instead_of_blinking() {
        let mut world = World::default();
        for i in 0..17 {
            light_at(&mut world, i as f64 * 6.0, None);
        }
        // A lamp's red channel in the slots, by its x, or 0 when it has none.
        let shine = |cam: f64| -> Vec<f32> {
            let s = split_point_lights(&world, DVec3::new(cam, 0.0, 0.0), &layers(), false);
            (0..17)
                .map(|k| {
                    (0..s.three_d.count)
                        .find(|&i| (s.three_d.pos[i][0] as f64 + cam - k as f64 * 6.0).abs() < 1e-3)
                        .map_or(0.0, |i| s.three_d.color[i][0])
                })
                .collect()
        };
        let full = 2.0; // colour 1.0 × intensity 2.0
        let mut prev = shine(-40.0);
        let mut swaps = 0;
        let mut cam = -40.0;
        while cam < 140.0 {
            cam += 0.25;
            let now = shine(cam);
            for k in 0..17 {
                if (prev[k] == 0.0) != (now[k] == 0.0) {
                    swaps += 1;
                }
                assert!(
                    (now[k] - prev[k]).abs() < full * 0.2,
                    "lamp {k} jumped from {:.3} to {:.3} as the camera moved 0.25 m to {cam}",
                    prev[k],
                    now[k]
                );
            }
            prev = now;
        }
        assert!(swaps >= 2, "the walk never moved a lamp across the cap, so it proved nothing ({swaps} swaps)");
        // …and a lamp well inside the sixteen still shines at full strength.
        let s = shine(0.0);
        assert!((s[0] - full).abs() < 1e-4, "the nearest lamp was dimmed: {}", s[0]);
    }

    /// Sixteen slots per side, and running out of one must not spill into the
    /// other or drop the side that had room.
    #[test]
    fn each_side_fills_its_own_sixteen() {
        let mut world = World::default();
        for i in 0..20 {
            light_at(&mut world, i as f64, Some(Lighting2D { mode: Lit2D::Yes, ..Default::default() }));
        }
        for i in 0..3 {
            light_at(&mut world, i as f64, Some(Lighting2D { mode: Lit2D::No, ..Default::default() }));
        }
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
        assert_eq!(s.two_d.count, 16, "the 2D side fills up");
        assert_eq!(s.three_d.count, 3, "…and the 3D side still gets all of its own");
    }

    // ---- spot lights -------------------------------------------------------

    /// The whole promise of the design: a lamp nobody aimed is packed exactly as
    /// it was before spots existed, and the shader's "no cone" branch is the one
    /// it takes.
    #[test]
    fn a_lamp_nobody_aimed_packs_as_no_cone_at_all() {
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, floptle_core::Transform::IDENTITY);
        world.insert(
            e,
            Matter::PointLight {
                color: [1.0; 3],
                intensity: 1.0,
                range: 10.0,
                shape: Default::default(),
                shadows: false,
                spot_angle: floptle_core::OMNI_ANGLE,
                spot_softness: 0.25,
                fog: 1.0,
            },
        );
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
        assert_eq!(s.three_d.count, 1);
        assert_eq!(
            s.three_d.cone[0][0], -1.0,
            "an omnidirectional lamp must pack the no-cone sentinel"
        );
    }

    /// The full angle is halved exactly once, and the cosine runs the right way
    /// round. Both are invisible mistakes: a spot twice as wide as its number
    /// still looks like a spot, and an inverted cosine lights everything the
    /// cone should have excluded.
    #[test]
    fn a_cone_is_packed_as_the_cosine_of_its_half_angle() {
        // A 60° cone reaches zero 30° off axis.
        let c = cone_lane(60.0, 0.0);
        assert!((c[0] - 30f32.to_radians().cos()).abs() < 1e-6, "{c:?}");
        // Zero softness: full brightness right up to the edge, so both angles
        // coincide.
        assert!((c[1] - c[0]).abs() < 1e-6, "a hard edge has no falloff band: {c:?}");

        // A narrower cone has a larger cosine. Getting this backwards is the
        // one error `smoothstep(outer, inner, …)` would hide by simply
        // inverting the beam.
        let narrow = cone_lane(20.0, 0.25);
        let wide = cone_lane(120.0, 0.25);
        assert!(narrow[0] > wide[0], "narrow {narrow:?} vs wide {wide:?}");

        // Softness is a fraction of the cone: the inner angle is inside the
        // outer one, never outside it.
        let soft = cone_lane(60.0, 0.5);
        assert!(soft[1] > soft[0], "the full-brightness angle is the narrower one: {soft:?}");

        // …and it can never make the two coincide, which would divide by zero
        // in the shader and put a hard ring where a soft edge was asked for.
        let softest = cone_lane(60.0, 1.0);
        assert!(softest[1] > softest[0], "{softest:?}");
    }

    /// A spot is packed through the same path as every other lamp — same slot,
    /// same budget, same emitter shape. That is the point of it being a field
    /// rather than a second node type.
    #[test]
    fn a_spot_is_an_ordinary_lamp_that_also_carries_a_cone() {
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, floptle_core::Transform::IDENTITY);
        world.insert(
            e,
            Matter::PointLight {
                color: [1.0, 0.5, 0.25],
                intensity: 2.0,
                range: 8.0,
                shape: floptle_core::LightShape::Sphere { radius: 0.3 },
                shadows: true,
                spot_angle: 45.0,
                spot_softness: 0.25,
                fog: 1.0,
            },
        );
        let s = split_point_lights(&world, DVec3::ZERO, &layers(), false);
        assert_eq!(s.three_d.count, 1);
        assert_eq!(s.three_d.pos[0][3], 8.0, "range is untouched by the cone");
        assert_eq!(s.three_d.shape[0][0], 1.0, "and so is the emitter shape");
        assert!(s.three_d.cone[0][0] > -1.0, "but it is aimed: {:?}", s.three_d.cone[0]);
        assert!(
            (s.three_d.cone[0][0] - 22.5f32.to_radians().cos()).abs() < 1e-6,
            "{:?}",
            s.three_d.cone[0]
        );
    }
}

/// The sun shadow map's frustum, when the frame draws one: what picks the
/// casters the camera culled ([`push_shadow_caster`]).
pub(crate) fn sun_caster_frustum(globals: &floptle_render::Globals) -> Option<floptle_render::Frustum> {
    (globals.sun_map[0] >= 0.5)
        .then(|| floptle_render::Frustum::from_view_proj(floptle_core::math::Mat4::from_cols_array_2d(&globals.sun_vp)))
}

/// The world and the registries [`push_shadow_caster`] reads, borrowed
/// field by field, so the node walk can hold the renderer while it asks.
pub(crate) struct CasterWorld<'a> {
    pub(crate) world: &'a floptle_core::World,
    pub(crate) mesh_registry: &'a std::collections::HashMap<String, crate::MeshAsset>,
    pub(crate) poses: &'a std::collections::HashMap<Entity, Vec<floptle_core::math::Mat4>>,
    pub(crate) mesh_ids: &'a [floptle_render::MeshId],
}

/// An opaque mesh the node walk did not draw that the sun shadow map can
/// still see: the roof over a camera looking at a wall, a tower behind it.
/// The map is drawn from the camera's own draw list, so without these
/// anything out of view cast nothing, and a room lit by the map had sun on
/// its floor. Drawn into the map only, never into the picture.
///
/// Asked by the walk itself for every node it leaves out, past the hidden
/// and switched-off ones, so the scene is walked once a frame rather than
/// twice. `t` is the node's world transform as the scene has it (with no
/// sorting nudge), and `camera_off` whether the camera culls it at that
/// transform when the walk already knows (`None`: work it out).
///
/// Static models, map meshes and primitives. A rigged model out of view (a
/// character behind the camera) is left out: posing it costs a skin update
/// for a shadow that is rarely in the frame.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_shadow_caster(
    w: &CasterWorld,
    e: Entity,
    matter: &Matter,
    t: &floptle_core::transform::Transform,
    cam_world: DVec3,
    camera: &floptle_render::Frustum,
    camera_off: Option<bool>,
    sun: &floptle_render::Frustum,
    out: &mut Vec<ShadowDraw>,
) {
    if !matches!(matter, Matter::Mesh { .. } | Matter::MapMesh { .. } | Matter::Primitive { .. })
        || w.world.get::<floptle_core::CastShadow>(e).is_some_and(|c| !c.0)
    {
        return;
    }
    let off = |f: &floptle_render::Frustum| {
        crate::node_bounds::node_is_off_screen(w.world, w.mesh_registry, w.poses, e, matter, t, cam_world, f, None)
    };
    // On screen it is in the camera's list already; outside the map it
    // casts on nothing the camera can see.
    if !camera_off.unwrap_or_else(|| off(camera)) || off(sun) {
        return;
    }
    let model = t.render_matrix(cam_world);
    let mat = w.world.get::<floptle_core::Material>(e);
    match matter {
        Matter::Primitive { shape, color } => {
            if let Some((mesh, raw)) = crate::draw_2d::primitive_draw(*shape, *color, mat, model, w.mesh_ids, None, None) {
                out.push((mesh, None, raw));
            }
        }
        Matter::Mesh { asset_path } => {
            if let Some(asset) = w.mesh_registry.get(asset_path).filter(|a| a.rig.is_none()) {
                let raw = shadow_instance(model, mat);
                out.extend(asset.parts.iter().map(|&mid| (mid, None, raw)));
            }
        }
        Matter::MapMesh { id } => {
            if let Some(asset) = w.mesh_registry.get(&crate::map_edit::map_key(*id)) {
                let raw = shadow_instance(model, mat);
                out.extend(asset.parts.iter().map(|&mid| (mid, None, raw)));
            }
        }
        _ => {}
    }
}

/// A depth-only stand-in for a model drawn into the sun shadow map: its
/// placement and its opacity, which decides whether the map takes it at all.
fn shadow_instance(model: floptle_core::math::Mat4, mat: Option<&floptle_core::Material>) -> floptle_render::InstanceRaw {
    let mut mp = floptle_render::MaterialParams::flat([1.0; 3]);
    if let Some(m) = mat {
        mp.alpha = material_params(m).alpha;
    }
    floptle_render::instance_of_mat(model, &mp)
}

/// One raster draw: mesh, texture, instance.
pub(crate) type ShadowDraw = (floptle_render::MeshId, Option<floptle_render::TexId>, floptle_render::InstanceRaw);

#[cfg(test)]
mod proxy_tests {
    use super::*;

    fn body(world: &mut World, z: f64) -> Entity {
        let e = world.spawn();
        world.insert(e, floptle_core::Transform::from_translation(DVec3::new(0.0, 1.0, z)));
        world.insert(e, floptle_core::RigidBody { kind: floptle_core::BodyKind::Capsule, radius: 0.4, height: 1.8, ..Default::default() });
        e
    }

    /// `perf.counts()` says how many casters the shadow march was given, how
    /// many were left out past its 32 slots, and how many baked volumes it
    /// reads. Forty bodies: thirty-two sent, eight dropped.
    #[test]
    fn the_shadow_counts_are_what_the_march_was_given() {
        let mut world = World::default();
        for i in 0..40 {
            body(&mut world, 5.0 + i as f64);
        }
        let (count, ..) = collect_shadow_proxies(&world, DVec3::ZERO, true);
        let mut rm = floptle_render::RaymarchGlobals::default();
        rm.vol_center[0][3] = 1.0; // a drawn terrain volume
        rm.vol_center[3][3] = 2.0; // a mesh occluder bake
        let mut prof = floptle_core::profile::FrameProfile::default();
        prof.enable(true);
        note_shadow_casters(&mut prof, count, &rm);
        let c = prof.counts();
        assert_eq!((c.shadow_proxies, c.shadow_proxies_dropped, c.shadow_volumes), (32, 8, 2));

        let (none, ..) = collect_shadow_proxies(&world, DVec3::ZERO, false);
        note_shadow_casters(&mut prof, none, &floptle_render::RaymarchGlobals::default());
        let c = prof.counts();
        assert_eq!((c.shadow_proxies, c.shadow_proxies_dropped, c.shadow_volumes), (0, 0, 0), "shadows off sends nothing");
    }

    /// `perf.counts()` says what each of the SDF field's fixed slots holds and
    /// what its ceiling left out. One terrain, two blobs and a Field Shape
    /// read as just that; a seventeenth blob, or a fifth Field Shape, reads as
    /// one dropped rather than as a thing that silently is not there.
    #[cfg(feature = "editor-ui")]
    #[test]
    fn the_field_slot_counts_are_what_the_frame_was_given() {
        use floptle_core::Transform;
        use floptle_render::{Projection, RenderCamera};
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let dir = std::env::temp_dir().join(format!("floptle-field-slots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shaders")).unwrap();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/shaders/examples/wobbleOrb.flsl");
        std::fs::copy(&src, dir.join("shaders/wobbleOrb.flsl")).unwrap();
        ed.project_root = dir.clone();
        ed.script_host.profile().borrow_mut().enable(true);

        let ground = ed.world.spawn();
        ed.world.insert(ground, Transform::IDENTITY);
        ed.world.insert(ground, Matter::Terrain { id: 1, collision: Default::default() });
        let mut field = floptle_field::ChunkField::new(1.0);
        field.fill_slab(Vec3::new(-8.0, -4.0, -8.0), Vec3::new(8.0, 0.0, 8.0), 0.0, [0.4, 0.5, 0.3]);
        ed.terrains.insert(ground, crate::terrain_edit::EditorTerrain::new(field));
        ed.terrain_gpu_dirty = true;
        let blob = |ed: &mut crate::Editor, x: f64| {
            let e = ed.world.spawn();
            ed.world.insert(e, Transform::from_translation(DVec3::new(x, 2.0, 0.0)));
            ed.world.insert(e, Matter::Blob { scale: 0.5 });
        };
        let shape = |ed: &mut crate::Editor, x: f64| {
            let e = ed.world.spawn();
            ed.world.insert(e, Transform::from_translation(DVec3::new(x, 2.0, -3.0)));
            ed.world.insert(e, Matter::FieldShape { radius: 1.5 });
            ed.world.insert(e, Material { shader: Some("shaders/wobbleOrb.flsl".into()), ..Default::default() });
        };
        blob(&mut ed, -1.0);
        blob(&mut ed, 1.0);
        shape(&mut ed, 0.0);
        let cam = RenderCamera::new(DVec3::new(0.0, 4.0, 12.0), floptle_core::math::Quat::IDENTITY, Projection::of_camera(1.0, false, 6.0, 0.05, 1000.0));
        // The terrain's shadow volume lands over frames; settle it first.
        for _ in 0..20_000 {
            ed.sync_terrain_gpu();
            let g = ed.gpu.as_ref().unwrap();
            g.queue.submit(None);
            let _ = g.device.poll(wgpu::PollType::wait_indefinitely());
            if !ed.raymarch.as_ref().unwrap().atlas_building() && !ed.terrain_gpu_dirty && !ed.terrain_slots.is_empty() {
                break;
            }
        }
        let counts = |ed: &mut crate::Editor| {
            for _ in 0..2 {
                crate::shot::render_frame_pixels(ed, &cam, None, 32, 32, !0, false).expect("a frame");
            }
            let c = ed.script_host.profile().borrow().counts();
            (
                (c.field_volumes_terrain, c.field_volumes_shadow_only, c.field_volumes_dropped),
                (c.blobs, c.blobs_dropped),
                (c.field_shapes, c.field_shapes_dropped),
            )
        };
        assert_eq!(counts(&mut ed), ((1, 0, 0), (2, 0), (1, 0)), "one terrain, two blobs, one Field Shape");

        for i in 0..15 {
            blob(&mut ed, -8.0 + i as f64);
        }
        for i in 0..4 {
            shape(&mut ed, -6.0 + 3.0 * i as f64);
        }
        let (_, blobs, shapes) = counts(&mut ed);
        assert_eq!(blobs, (floptle_render::MAX_BLOBS, 1), "seventeen blobs: sixteen in the field, one dropped");
        assert_eq!(shapes, (floptle_render::MAX_FIELD_SHAPES, 1), "five Field Shapes: four in the field, one dropped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A box body casts at the size it collides at. Physics scales its half
    /// extents by the world scale, so a building's wall under a parent at scale
    /// 6 must cast six times larger than its raw half extents say.
    #[test]
    fn a_box_body_casts_at_the_size_physics_gives_it() {
        let mut world = World::default();
        let parent = world.spawn();
        world.insert(parent, floptle_core::Transform { scale: Vec3::splat(6.0), ..floptle_core::Transform::IDENTITY });
        let wall = world.spawn();
        world.insert(wall, floptle_core::Transform::from_translation(DVec3::new(0.0, 0.0, 3.0)));
        world.insert(wall, floptle_core::Parent(parent));
        world.insert(
            wall,
            floptle_core::RigidBody {
                kind: floptle_core::BodyKind::Box,
                half_extents: [1.0, 0.5, 0.25],
                ..Default::default()
            },
        );
        let (count, _, b, _) = collect_shadow_proxies(&world, DVec3::ZERO, true);
        assert_eq!(count[0], 1.0);
        let sim = floptle_physics::Sim::build(&world, &[], Default::default(), DVec3::ZERO);
        let floptle_physics::BodyShape::Box { half } = sim.world.bodies[0].shape else {
            panic!("physics built a box: {:?}", sim.world.bodies[0].shape)
        };
        assert_eq!([b[0][0], b[0][1], b[0][2]], [half.x, half.y, half.z], "the shadow and the collider are one size");
        assert_eq!(half, Vec3::new(6.0, 3.0, 1.5));
    }

    /// **The bodies that cast are the ones near the camera.** Sixty
    /// bodies listed far-to-near used to give the march the first 32 in scene
    /// order, the ones hundreds of metres away. A body whose model is hidden
    /// casts nothing; a body with nothing drawn under it at all (a physics
    /// stand-in) still does; `CastShadow(false)` opts out.
    #[test]
    fn the_nearest_casters_get_the_proxy_slots() {
        let mut world = World::default();
        for i in (0..60).rev() {
            body(&mut world, 5.0 + i as f64 * 10.0);
        }
        let hidden = body(&mut world, 1.0);
        let model = world.spawn();
        world.insert(model, floptle_core::Transform::IDENTITY);
        world.insert(model, Matter::Mesh { asset_path: "m.glb".into() });
        world.insert(model, floptle_core::Parent(hidden));
        world.insert(model, floptle_core::Visible(false));
        let opted = body(&mut world, 2.0);
        world.insert(opted, floptle_core::CastShadow(false));

        let (count, a, _, _) = collect_shadow_proxies(&world, DVec3::ZERO, true);
        assert_eq!(count[0] as usize, 32);
        let mut zs: Vec<f32> = a.iter().map(|p| p[2]).collect();
        zs.sort_by(|x, y| x.total_cmp(y));
        assert!(zs.iter().all(|z| *z > 4.0), "the hidden-model and opted-out bodies are not in: {zs:?}");
        assert!(zs[31] < 320.0, "the 32 nearest, not the first 32 listed: farthest chosen at {}", zs[31]);
        assert!((zs[0] - (5.0 - 0.5)).abs() < 1.0, "the nearest body is in: {zs:?}");
    }
}

#[cfg(test)]
mod antialias_tests {
    use floptle_scene::{AntialiasDoc, ProjectConfigDoc};

    /// FXAA follows the project's choice, and retro mode keeps its pixels
    /// whatever that is.
    #[test]
    fn fxaa_follows_the_project_and_never_smooths_retro_pixels() {
        let mut p = ProjectConfigDoc { retro: false, antialias: Some(AntialiasDoc::Fxaa), ..Default::default() };
        assert!(super::fxaa_on(&p));
        p.antialias = Some(AntialiasDoc::Off);
        assert!(!super::fxaa_on(&p));
        p.antialias = None;
        assert!(!super::fxaa_on(&p), "a project from before the setting is not smoothed");
        p.antialias = Some(AntialiasDoc::Fxaa);
        p.retro = true;
        assert!(!super::fxaa_on(&p), "retro pixels were smoothed");
    }
}

#[cfg(test)]
mod ao_tests {
    use floptle_core::{AoMode, Matter};

    /// **AO with no strength costs nothing.** The SSAO pass ran whenever the
    /// scene's mode was screen space, whatever the strength, so a settings
    /// screen's "AO off" that zeroed the strength paid for the whole pass;
    /// the SDF mode marched its occlusion the same way. Off, or a strength of
    /// 0, now asks for neither.
    #[test]
    fn ao_off_or_at_no_strength_runs_no_pass() {
        let wants = |mode: AoMode, strength: f32| {
            let mut world = floptle_core::World::default();
            let e = world.spawn();
            let mut m = Matter::default_post_process();
            if let Matter::PostProcess { ao, ao_strength, .. } = &mut m {
                *ao = mode;
                *ao_strength = strength;
            }
            world.insert(e, m);
            let (s, sdf) = super::post_process_uniforms(&world);
            (s.ssao, sdf[0] > 0.5)
        };
        assert_eq!(wants(AoMode::ScreenSpace, 0.6), (true, false));
        assert_eq!(wants(AoMode::ScreenSpace, 0.0), (false, false), "screen-space AO at no strength still ran its pass");
        assert_eq!(wants(AoMode::Sdf, 0.6), (false, true));
        assert_eq!(wants(AoMode::Sdf, 0.0), (false, false), "SDF AO at no strength still marched");
        assert_eq!(wants(AoMode::Off, 0.6), (false, false));
    }
}

#[cfg(test)]
mod sun_cascade_tests {
    use super::*;

    fn lit(distance: f32, size: u32) -> Light {
        Light { shadows: true, shadow_map: true, shadow_distance: distance, shadow_map_size: size, ..Light::default() }
    }

    /// **The near cascade is drawn past a long reach, at any map size, and
    /// never at the default reach.** A scene at 150 m keeps its one map
    /// whether the map is 512 or 4096 texels; Solar's 178 m and 364 m get the
    /// cascade; 0 turns it off; `shadow_near_always` draws it at 150 m; and a
    /// near distance not under half the reach is no cascade.
    #[test]
    fn the_near_cascade_is_drawn_past_a_long_reach_only() {
        for size in [512, 1024, 2048, 4096] {
            assert_eq!(sun_near_distance(&lit(150.0, size)), None, "150 m at {size}");
            assert_eq!(sun_near_distance(&lit(178.0, size)), Some(Light::SHADOW_NEAR_DISTANCE), "178 m at {size}");
            assert_eq!(sun_near_distance(&lit(364.0, size)), Some(Light::SHADOW_NEAR_DISTANCE), "364 m at {size}");
        }
        assert_eq!(sun_near_distance(&Light { shadow_near_distance: 0.0, ..lit(364.0, 2048) }), None);
        assert_eq!(sun_near_distance(&Light { shadow_near_always: true, ..lit(150.0, 2048) }), Some(Light::SHADOW_NEAR_DISTANCE));
        assert_eq!(sun_near_distance(&Light { shadow_near_always: true, ..lit(60.0, 2048) }), None, "40 m is not under half of 60 m");
        assert_eq!(sun_near_distance(&Light { shadow_near_distance: 200.0, ..lit(364.0, 2048) }), None);
    }

    /// **A turning sun does not move the map until it crosses a cell, even far
    /// from the origin.** Solar's report: in the VAB, with the camera still,
    /// shadow edges (and the sun's highlight on metal, which the shadow
    /// dims) flickered every frame. The camera is planet-far from the origin,
    /// so the world-fixed snap moved by many texels on the smallest turn of
    /// the sun. With the step, frames whose sun turns a thousandth of a degree
    /// draw the same map; at 0 they do not (what this guards against).
    #[test]
    fn a_slowly_turning_sun_holds_the_map_still_far_from_the_origin() {
        let vp = floptle_core::math::Mat4::perspective_rh(1.0, 1.6, 0.1, 1000.0);
        let camera = DVec3::new(6.4e6, 1.2e5, -3.1e6);
        let l = Light { shadow_near_distance: Light::SHADOW_NEAR_DISTANCE, shadow_sun_step: 0.25, ..lit(400.0, 4096) };
        let sun_at = |deg: f32| {
            let a = deg.to_radians();
            [a.cos() * 0.8, a.sin() * 0.8 + 0.2, 0.55, 0.0]
        };
        let frames = |l: &Light| (0..30).map(|f| sun_map_lanes(l, sun_at(31.0 + f as f32 * 0.001), None, vp, camera)).collect::<Vec<_>>();
        let held = frames(&l);
        let moved = held.windows(2).filter(|w| w[0].vp != w[1].vp || w[0].near_vp != w[1].near_vp).count();
        assert!(moved <= 1, "{moved} of 29 frames moved the map");
        let every = frames(&Light { shadow_sun_step: 0.0, ..l });
        let moved = every.windows(2).filter(|w| w[0].vp != w[1].vp).count();
        assert!(moved >= 25, "with no step the map follows the sun: only {moved} of 29 frames moved it");
    }

    /// The rounded direction is a unit vector within about a step of the sun,
    /// at every elevation (overhead and straight below included), and 0 or a
    /// still sun leaves it as it was.
    #[test]
    fn the_stepped_sun_stays_within_a_step_of_the_sun() {
        let v = floptle_core::math::Vec3::new;
        for step in [0.1f32, 0.25, 1.0, 5.0] {
            for i in 0..2000 {
                let t = i as f32 * 0.618_034;
                let y = (i as f32 / 1999.0) * 2.0 - 1.0;
                let r = (1.0 - y * y).max(0.0).sqrt();
                let d = v(r * (t * TAU_F).cos(), y, r * (t * TAU_F).sin());
                let q = sun_step_direction(d, step);
                assert!((q.length() - 1.0).abs() < 1e-4, "step {step}: |{q:?}| for {d:?}");
                let off = d.dot(q).clamp(-1.0, 1.0).acos().to_degrees();
                assert!(off <= step * 1.5, "step {step}: {off}° off for {d:?}");
            }
        }
        let d = v(0.48, 0.8, 0.36);
        assert_eq!(sun_step_direction(d, 0.0), d);
        assert_eq!(sun_step_direction(d, 0.25), sun_step_direction(d, 0.25));
        assert_eq!(sun_step_direction(d, f32::NAN), sun_step_direction(d, Light::SHADOW_SUN_STEP));
    }
    const TAU_F: f32 = std::f32::consts::TAU;

    /// The far map's lanes are what they always were at the default offset
    /// and bias, a scene without the cascade has its near lanes zero, and
    /// the two knobs scale the offset and the bias in texels.
    #[test]
    fn the_sun_map_lanes_keep_their_old_values_and_take_the_knobs() {
        let vp = floptle_core::math::Mat4::perspective_rh(1.0, 1.0, 0.1, 1000.0);
        let sun = [0.5, 0.8, 0.3, 0.0];
        let at = |l: &Light| sun_map_lanes(l, sun, None, vp, DVec3::ZERO);
        let plain = at(&lit(150.0, 2048));
        let texel = 150.0 * 0.85 * 2.0 / 2048.0;
        assert!((plain.map[2] - texel * 1.5).abs() < 1e-6, "normal offset {} for a texel of {texel}", plain.map[2]);
        assert!((plain.extra[0] - texel * 2.0 / (texel * 2048.0 + 300.0)).abs() < 1e-9);
        assert_eq!((plain.near, plain.near_extra), ([0.0; 4], [0.0; 4]), "no cascade at 150 m");
        let tuned = at(&Light { shadow_normal_offset: 3.0, shadow_depth_bias: 1.0, ..lit(150.0, 2048) });
        assert!((tuned.map[2] - plain.map[2] * 2.0).abs() < 1e-6 && (tuned.extra[0] - plain.extra[0] * 0.5).abs() < 1e-9);
        let far = at(&lit(364.0, 2048));
        assert_eq!(far.near[0], 1.0, "the cascade is on at 364 m");
        let near_texel = 40.0 * 0.85 * 2.0 / 2048.0;
        assert!((far.near[2] - near_texel * 1.5).abs() < 1e-6, "the near map's offset is in its own texels");
        assert_eq!(far.near_extra[1], SUN_NEAR_BAND);
    }
}
