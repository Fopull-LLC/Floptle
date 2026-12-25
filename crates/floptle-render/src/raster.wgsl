// Forward raster: instanced, depth-tested meshes with directional diffuse light
// and a per-material base-color texture.
//
// Group 0 (shared, set once per frame): the camera/light globals.
// Group 1 (per mesh/material): the base-color texture + its sampler (so each texture
// chooses its own filtering / wrap mode). Group 2 (shared): the raymarch pass's OWN
// globals + distance atlas — the fused SDF field (see field.wgsl, concatenated onto
// this module), so mesh fragments RECEIVE field sun-shadows and true SDF AO by
// marching the very field the raymarch pass draws. Per-vertex stream (buffer 0):
// pos/normal/uv. Per-instance stream (buffer 1): camera-relative model matrix
// (locations 3..6), inverse-transpose normal matrix columns (7..9), tint (10).

struct RasterGlobals {
    view_proj: mat4x4<f32>,
    light_dir: vec4<f32>,    // xyz = normalized world-space direction TO the light
    light_color: vec4<f32>,
    ambient: vec4<f32>,
    point_count: vec4<f32>,            // x = active point-light count
    point_pos: array<vec4<f32>, 16>,   // xyz camera-relative pos, w = range
    point_color: array<vec4<f32>, 16>, // rgb = color * intensity
    point_shape: array<vec4<f32>, 16>, // the EMITTER: [kind, a, b, flags] — see area_terms()
    point_rot: array<vec4<f32>, 16>,   // the emitter's world orientation (xyzw quaternion)
    terrain_mask: vec4<f32>,           // y = triplanar scale (per-slot settings live in the slot store)
    // Each lamp's CONE: x = cos(half angle where it reaches zero), y = cos(half
    // angle where it is still full. x = -1 is NO cone. Appended at the END so
    // this struct stays byte-identical to the Rust `Globals`.
    point_cone: array<vec4<f32>, 16>,
    // The sun shadow map: camera-relative world → its clip space, then
    // [on, filter radius in texels, normal offset in world units, one texel in
    // uv], then [depth bias, -, -, -]. All zero is off.
    sun_vp: mat4x4<f32>,
    sun_map: vec4<f32>,
    sun_extra: vec4<f32>,
    // x = scene time in seconds, the same clock `time` reads in a .flsl. Here
    // because a .flsl `output offset` runs in the vertex stage, which cannot
    // see the field globals the fragment stage reads it from.
    time: vec4<f32>,
    // The near cascade: a second, smaller sun map beside the first in the
    // same texture. Its matrix, then lanes laid out like `sun_map`, then
    // [depth bias, hand-over band in its uv, the far map's share of the
    // texture's width (0 = all of it), -]. `sun_near.x` 0 is off.
    sun_near_vp: mat4x4<f32>,
    sun_near: vec4<f32>,
    sun_near_extra: vec4<f32>,
    // x = a debug view in place of the shading: 0 none, 1 world normals,
    // 2 faces (see `debug_view`). y = 1 when Physical diffuse is on
    // Classic's scale (`physical_diffuse_scale`).
    debug: vec4<f32>,
};

@group(0) @binding(0) var<uniform> g: RasterGlobals;
@group(0) @binding(12) var sun_map_tex: texture_depth_2d;
@group(0) @binding(13) var sun_map_samp: sampler_comparison;

// How much of the texture's width the far map takes: all of it, or the left
// half when the near cascade sits beside it.
fn sun_far_share() -> f32 {
    return select(1.0, g.sun_near_extra.z, g.sun_near_extra.z > 0.0);
}

// One cascade's filtered look, at `clip` (the point in its clip space, already
// offset along the normal). `lanes` is [on, filter radius in texels, normal
// offset, one texel in uv], `bias` its depth bias, and `slot` places it in the
// shared texture: x = its share of the width, y = where it starts.
fn sun_cascade_vis(vp: mat4x4<f32>, lanes: vec4<f32>, bias: f32, slot: vec2<f32>, clip: vec4<f32>, n: vec3<f32>) -> f32 {
    let uv = vec2<f32>(clip.x * 0.5 + 0.5, 0.5 - clip.y * 0.5);
    // Each tap compares against the surface's OWN plane where that tap
    // looks, not the depth at the centre (receiver-plane bias). The disc
    // reaches `lanes.y` texels out, and a surface the sun meets at a graze
    // climbs through the map's depth across that reach: with one depth for
    // every tap, the far side of the disc found the surface itself in front,
    // and a low sun drew stripes over every floor that crawled as the view
    // moved. A bias big enough for the disc's edge instead lifts shadows off
    // their casters. The plane's slope in the map comes from the sun's
    // (orthographic, affine) matrix: the rows that make u and v, and the
    // surface's normal, fix how far along the surface a step in uv is, and
    // the depth row says what depth that step adds.
    let gx = vec3<f32>(vp[0].x, vp[1].x, vp[2].x);
    let gy = vec3<f32>(vp[0].y, vp[1].y, vp[2].y);
    let gz = vec3<f32>(vp[0].z, vp[1].z, vp[2].z);
    let det = dot(gx, cross(gy, n));
    var grad = vec2<f32>(0.0);
    if (abs(det) > 1e-12) {
        grad = vec2<f32>(2.0 * dot(gz, cross(gy, n)), -2.0 * dot(gz, cross(n, gx))) / det;
        // Nearly edge-on to the sun the slope runs away; its shading is dark
        // there anyway. Capped at a 1:8 climb per texel's worth of uv.
        let cap = 8.0 * bias / max(lanes.w, 1e-6);
        let len = length(grad);
        if (len > cap) {
            grad = grad * (cap / len);
        }
    }
    // The constant part, and the half texel each hardware 2×2 compare spans.
    let depth = clip.z - bias - length(grad) * lanes.w * 0.5;
    // A rotated 12-tap disc, each tap itself a 2×2 hardware compare: soft
    // enough at the default radius that the texel grid never shows.
    let r = lanes.y * lanes.w;
    var taps = array<vec2<f32>, 12>(
        vec2<f32>(-0.326, -0.406), vec2<f32>(-0.840, -0.074), vec2<f32>(-0.696, 0.457),
        vec2<f32>(-0.203, 0.621), vec2<f32>(0.962, -0.195), vec2<f32>(0.473, -0.480),
        vec2<f32>(0.519, 0.767), vec2<f32>(0.185, -0.893), vec2<f32>(0.507, 0.064),
        vec2<f32>(0.896, 0.412), vec2<f32>(-0.322, -0.933), vec2<f32>(-0.792, -0.598),
    );
    // Kept half a texel inside its own slot, so no tap's 2×2 reaches into the
    // other cascade. Alone in the texture this is what the sampler's
    // clamp-to-edge does anyway.
    let lo = lanes.w * 0.5;
    var lit = 0.0;
    for (var i = 0; i < 12; i++) {
        let o = taps[i] * r;
        let at = vec2<f32>(clamp(uv.x + o.x, lo, 1.0 - lo) * slot.x + slot.y, uv.y + o.y);
        lit += textureSampleCompareLevel(sun_map_tex, sun_map_samp, at, depth + dot(grad, o));
    }
    return lit / 12.0;
}

// The far map's answer at `p`. A point outside it is in the sun: the map
// reaches most of the shadow distance, and past its edge the fade beats a
// hard seam.
fn sun_far_vis(p: vec3<f32>, n: vec3<f32>) -> f32 {
    let clip = g.sun_vp * vec4<f32>(p + n * g.sun_map.z, 1.0);
    let uv = vec2<f32>(clip.x * 0.5 + 0.5, 0.5 - clip.y * 0.5);
    let edge = min(min(uv.x, 1.0 - uv.x), min(uv.y, 1.0 - uv.y));
    if (edge <= 0.0 || clip.z >= 1.0) {
        return 1.0;
    }
    let vis = sun_cascade_vis(g.sun_vp, g.sun_map, g.sun_extra.x, vec2<f32>(sun_far_share(), 0.0), clip, n);
    // The last few percent of the map fade to sun, so its edge is never a line.
    return mix(1.0, vis, clamp(edge / 0.04, 0.0, 1.0));
}

// How much sun reaches `p` (camera-relative) on a surface facing `n`, from the
// sun shadow map, or -1 when the map is off and the field march decides.
//
// With the near cascade on, a point inside the near map reads it alone, and
// across the band at its edge the answer hands over to the far map, so the
// change in detail has no line. Chosen by where the point falls in the near
// map rather than by a distance from the camera: the near map is a box along
// the sun, and every point it picks is one it holds, filter taps included.
fn sun_map_vis(p: vec3<f32>, n: vec3<f32>) -> f32 {
    if (g.sun_map.x < 0.5) {
        return -1.0;
    }
    if (g.sun_near.x > 0.5) {
        let clip = g.sun_near_vp * vec4<f32>(p + n * g.sun_near.z, 1.0);
        let uv = vec2<f32>(clip.x * 0.5 + 0.5, 0.5 - clip.y * 0.5);
        let edge = min(min(uv.x, 1.0 - uv.x), min(uv.y, 1.0 - uv.y));
        if (edge > 0.0 && clip.z > 0.0 && clip.z < 1.0) {
            let share = sun_far_share();
            let near = sun_cascade_vis(g.sun_near_vp, g.sun_near, g.sun_near_extra.x, vec2<f32>(1.0 - share, share), clip, n);
            let w = clamp(edge / max(g.sun_near_extra.y, 1e-6), 0.0, 1.0);
            if (w >= 1.0) {
                return near;
            }
            return mix(sun_far_vis(p, n), near, w);
        }
    }
    return sun_far_vis(p, n);
}
// One look at the sun map for the fog's shafts (see raymarch.wgsl's
// `fog_sun_tap`): -1 with no map, and the field march decides. The far map
// only: the air needs no near detail.
fn fog_sun_tap(p: vec3<f32>) -> f32 {
    if (g.sun_map.x < 0.5) {
        return -1.0;
    }
    let clip = g.sun_vp * vec4<f32>(p, 1.0);
    let uv = vec2<f32>(clip.x * 0.5 + 0.5, 0.5 - clip.y * 0.5);
    if (any(uv < vec2<f32>(0.0)) || any(uv > vec2<f32>(1.0)) || clip.z >= 1.0) {
        return 1.0;
    }
    // Four looks over the map's blur radius, as the fog pass takes them.
    let r = g.sun_map.y * g.sun_map.w;
    let d = clip.z - g.sun_extra.x;
    let s = vec2<f32>(sun_far_share(), 1.0);
    let lo = g.sun_map.w * 0.5;
    let at = vec4<f32>(clamp(uv.x - 0.5 * r, lo, 1.0 - lo), uv.y - 0.5 * r, clamp(uv.x + 0.5 * r, lo, 1.0 - lo), uv.y + 0.5 * r);
    var lit = 0.0;
    lit += textureSampleCompareLevel(sun_map_tex, sun_map_samp, at.xy * s, d);
    lit += textureSampleCompareLevel(sun_map_tex, sun_map_samp, at.zy * s, d);
    lit += textureSampleCompareLevel(sun_map_tex, sun_map_samp, at.xw * s, d);
    lit += textureSampleCompareLevel(sun_map_tex, sun_map_samp, at.zw * s, d);
    return lit * 0.25;
}

// Vertex paint: every painted mesh's RGBA8 colors packed back to back, read as
// `vpaint[paint_base + vertex_index]`. A storage buffer rather than a vertex
// attribute because locations 0..15 are FULL (see VsIn) — and because one global
// buffer + a per-instance base offset lets painted nodes stay in their instanced
// batches. Index 0 is a reserved dummy: paint_base == 0 means "unpainted".
@group(0) @binding(1) var<storage, read> vpaint: array<u32>;
// Terrain chunk colors, read as `tpaint[n0.w + vertex_index - tpaint[n0.w - 1]]`
// (the word before a block holds the slot's first vertex in the geometry arena,
// which `vertex_index` counts from). Its own store rather
// than a region of `vpaint` because chunk meshes are re-extracted constantly (every
// sculpt dab, every LOD change): their blocks must be freeable, and `vpaint`'s never
// are. See `Raster::tpaint_buf`. Index 0 is the reserved dummy = "no terrain color".
@group(0) @binding(2) var<storage, read> tpaint: array<u32>;
// The terrain texture palette (a layer array) + its REPEAT samplers (linear + nearest),
// for meshed-terrain triplanar splatting — the raster mirror of the raymarch's palette.
//
// **The SAME texture is bound twice**, once per sampler, and that is not
// redundancy — it is what makes this shader expressible on OpenGL. GLSL has no
// separate image and sampler: `sampler2DArray` is the pair, so one image used
// with two samplers cannot be written at all, and naga refuses the whole module
// rather than the one function. Binding 11 is the same view as binding 3; the
// cost is one descriptor and the alternative was a pipeline that could not be
// created on that backend.
@group(0) @binding(3) var terrain_pal: texture_2d_array<f32>;
// Every palette slot's settings (`struct TerrainSlot` in field.wgsl).
@group(0) @binding(14) var<storage, read> terrain_slots: array<TerrainSlot>;
// Fine paint: texture slots a terrain paints finer than its voxels, in pages
// per 8³ block (`floptle_render::fine_paint`, where the layout is drawn).
// Words, so one store holds the header, the tables and the pages.
@group(0) @binding(15) var<storage, read> fine_paint: array<u32>;
@group(0) @binding(4) var terrain_pal_samp: sampler;
@group(0) @binding(11) var terrain_pal_nearest: texture_2d_array<f32>;
@group(0) @binding(5) var terrain_pal_samp_nearest: sampler;
// GPU skinning. Three stores, all read in `vs_skin` and nowhere
// else, all following the `vpaint` pattern: ONE buffer per scene, indexed by a
// per-instance base, so skinned characters stay ordinary instanced draws instead
// of each needing a bind group of its own.
//
//   skin_joints[skin_base + vertex_index]  → the four palette slots this vertex
//   skin_weights[skin_base + vertex_index]   is weighted to, and by how much.
//   skin_palette[palette_base]             → the FALLBACK matrix (the part's own
//                                            node, for zero-weight vertices).
//   skin_palette[palette_base + 1 + slot]  → that slot's `nodeWorld · inverseBind`.
//
// Both bases arrive through ONE instance lane — `n0.w`, which carries the terrain
// color base for `vs` and is free here because terrain is never skinned. It holds
// an index into `skin_meta`, whose entry says where this instance's vertex
// attributes and bone palette begin. One lane rather than two because the raster
// attribute budget is FULL at 16/16: there was no second lane to spend, and an
// indirection costs one buffer read against a table sized by the frame's skinned
// draws.
//
//   skin_meta[n0.w].x = skin_base    (into skin_joints / skin_weights)
//   skin_meta[n0.w].y = palette_base (into skin_palette)
@group(0) @binding(6) var<storage, read> skin_joints: array<vec4<u32>>;
@group(0) @binding(7) var<storage, read> skin_weights: array<vec4<f32>>;
@group(0) @binding(8) var<storage, read> skin_palette: array<mat4x4<f32>>;
@group(0) @binding(9) var<storage, read> skin_meta: array<vec4<u32>>;
// The SURFACE EXTRAS store — the per-material properties that had no instance
// attribute left to ride (the stream is FULL at 16/16). Two vec4s per entry,
// indexed by `ext_index` (which arrives packed above the modulate bit in n1.w):
//   mat_ext[i*4 + 0] = roughness, metallic, normal strength, occlusion strength
//   mat_ext[i*4 + 1] = flag bits, retro jitter, reflectivity, transmission
//   mat_ext[i*4 + 2] = ior, thickness, sway, backlight
//   mat_ext[i*4 + 3] = near fade start, near fade end (metres), unused, unused
// Entry 0 is the reserved NEUTRAL: an instance that sets none of this reads it
// and shades exactly as it did before these lanes existed.
@group(0) @binding(10) var<storage, read> mat_ext: array<vec4<f32>>;
// This surface's six maps. Slots 1..5 have NEUTRAL 1×1 defaults bound whenever
// the material names no map — a flat (0.5, 0.5, 1) normal, white for the three
// scalar maps and white for the emissive map (× the emissive colour) — so there is exactly one code path and no "is a map bound"
// flag that could disagree with what is actually bound.
//[group1-begin]
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;
@group(1) @binding(2) var normal_tex: texture_2d<f32>;
@group(1) @binding(3) var normal_samp: sampler;
@group(1) @binding(4) var rough_tex: texture_2d<f32>;
@group(1) @binding(5) var rough_samp: sampler;
@group(1) @binding(6) var metal_tex: texture_2d<f32>;
@group(1) @binding(7) var metal_samp: sampler;
@group(1) @binding(8) var ao_tex: texture_2d<f32>;
@group(1) @binding(9) var ao_samp: sampler;
@group(1) @binding(10) var emit_tex: texture_2d<f32>;
@group(1) @binding(11) var emit_samp: sampler;

// Every read of the six maps goes through `g1` / `g1_grad`, by kind (0 base,
// 1 normal, 2 roughness, 3 metallic, 4 occlusion, 5 emissive). The array build
// of this module (`raster_arrays.wgsl`, spliced over this block between the
// markers) reads the same kinds from layers of texture arrays, for a merged
// model whose slots wear different pictures; here they are the 2D maps and
// `g1_set_layers` does nothing.
fn g1_set_layers(m: vec4<u32>) {}

fn g1(k: u32, uv: vec2<f32>) -> vec4<f32> {
    switch k {
        case 0u: { return textureSample(tex, samp, uv); }
        case 1u: { return textureSample(normal_tex, normal_samp, uv); }
        case 2u: { return textureSample(rough_tex, rough_samp, uv); }
        case 3u: { return textureSample(metal_tex, metal_samp, uv); }
        case 4u: { return textureSample(ao_tex, ao_samp, uv); }
        default: { return textureSample(emit_tex, emit_samp, uv); }
    }
}

fn g1_grad(k: u32, uv: vec2<f32>, dx: vec2<f32>, dy: vec2<f32>) -> vec4<f32> {
    switch k {
        case 0u: { return textureSampleGrad(tex, samp, uv, dx, dy); }
        case 1u: { return textureSampleGrad(normal_tex, normal_samp, uv, dx, dy); }
        case 2u: { return textureSampleGrad(rough_tex, rough_samp, uv, dx, dy); }
        case 3u: { return textureSampleGrad(metal_tex, metal_samp, uv, dx, dy); }
        case 4u: { return textureSampleGrad(ao_tex, ao_samp, uv, dx, dy); }
        default: { return textureSampleGrad(emit_tex, emit_samp, uv, dx, dy); }
    }
}
//[group1-end]

// vec4s per entry. Mirrored as `EXT_LANES` in raster.rs; the two are the same
// number and the store is misread by exactly one material if they disagree.
const EXT_LANES: u32 = 4u;

// Flag bits in `mat_ext[i*4 + 1].x`. Mirrored in raster.rs (`EXT_*`) — the two
// lists are the same list and must be edited together.
const EXT_PHYSICAL: u32 = 1u;
const EXT_AFFINE_UV: u32 = 2u;
const EXT_VERTEX_LIT: u32 = 4u;
const EXT_DITHER_ALPHA: u32 = 8u;
// Set when the surface is exempt from the scene's fog. Stored INVERTED so the
// neutral entry's all-zero flags still mean "fogged", which is what every
// instance authored before this bit existed meant.
const EXT_NO_FOG: u32 = 16u;
// With EXT_DITHER_ALPHA: dither on the pattern's complement, so two surfaces
// cross-fading (a scatter prop's LOD bands) cover each pixel once between them.
const EXT_DITHER_INVERT: u32 = 32u;
// Faces seen from behind are not drawn (`Material::double_sided = false`).
const EXT_SINGLE_SIDED: u32 = 64u;
// The alpha cutoff, as `1 + cutoff × 254` in flag bits 8..16; zero there is the
// default cutoff of one half.
const EXT_CUTOFF_SHIFT: u32 = 8u;
// The surface blends (`BlendMode::Blend`): never cut out, whatever its opacity.
const EXT_BLEND: u32 = 128u;
// An LOD cross-fade: keep pixels by gradient noise against the instance's
// share, after the cutout (see raster.rs `EXT_DISSOLVE`).
const EXT_DISSOLVE: u32 = 65536u;
// Drawn by its own shader, which draws every pixel its near fade keeps: the
// prepass and the sun stand on exactly those (raster.rs `EXT_SHADED`).
const EXT_SHADED: u32 = 131072u;
// A thin sheet: the view through it comes out heading the way it went in
// (raster.rs `EXT_THIN`, `Refraction::Thin`).
const EXT_THIN: u32 = 262144u;
// Glass whose shape is read from its own surface (raster.rs `EXT_SHAPED`,
// `Refraction::Auto`); see `refracted`.
const EXT_SHAPED: u32 = 524288u;

fn ext_cutoff(e: Ext) -> f32 {
    let q = (e.flags >> EXT_CUTOFF_SHIFT) & 255u;
    return select(f32(q - 1u) / 254.0, 0.5, q == 0u);
}

struct Ext {
    rough: f32,
    metal: f32,
    nstr: f32,
    ostr: f32,
    flags: u32,
    jitter: f32,
    reflect: f32,
    transmit: f32,
    ior: f32,
    thick: f32,
    sway: f32,
    backlight: f32,
    fade_near: f32,
    fade_far: f32,
    // Where its sun shadow thins out, in metres from the camera: whole
    // nearer than `cast_near`, gone at `cast_far` (`Raster::cast_fading_extras`).
    cast_near: f32,
    cast_far: f32,
};

// Read entry `idx`, clamped into the store. The store always holds at least the
// neutral entry, so the clamp always lands on something meaningful.
fn ext_at(idx: u32) -> Ext {
    let last = (arrayLength(&mat_ext) / EXT_LANES) - 1u;
    let i = min(idx, last) * EXT_LANES;
    let a = mat_ext[i];
    let b = mat_ext[i + 1u];
    let c = mat_ext[i + 2u];
    let d = mat_ext[i + 3u];
    return Ext(a.x, a.y, a.z, a.w, u32(b.x + 0.5), b.y, b.z, b.w, c.x, c.y, c.z, c.w, d.x, d.y, d.z, d.w);
}

// NEAR FADE — whether this pixel of a surface that dissolves toward the camera
// (`Material::near_fade`) is cut: none of it nearer than `fade_near`, all of it
// beyond `fade_far`, and between them a share of pixels that follows the
// distance. Gradient noise, not a 4×4 grid, so a wall thins out rather than
// turning into a screen door. Every pass that draws the surface for the
// camera (the colour pass, the depth prepass, a `.flsl` surface) asks this
// same function with the same inputs, so they cut the same pixels; the sun's
// shadow map does not, because the wall is still there.
// 1 in the colour pipeline for buckets the depth prepass has already drawn
// (`Raster::primed_pipeline`): that pipeline tests depth EQUAL and writes
// none, so the prepass's own choice of pixels decides coverage, and `fs`
// skips its coverage discards. A shader with no discard in it keeps the
// GPU's early depth test, so a hidden layer of cut-out cards is never shaded
// at all. `fs_depth` makes the identical cuts, so the picture is the same.
override primed_depth: f32 = 0.0;

// A `.flsl` surface's near fade: its fragment entry asks this.
fn surface_fade_cut(in: VsOut, pix: vec2<u32>) -> bool {
    return near_fade_cut(ext_at(imeta_ext(in)), in.view_pos, pix);
}

// The instance's surface extras index, and whether it is a meshed terrain
// chunk (see `VsOut.imeta`).
fn imeta_ext(in: VsOut) -> u32 {
    return in.imeta.x & 0x00ffffffu;
}
fn imeta_terrain(in: VsOut) -> bool {
    return (in.imeta.x >> 31u) != 0u;
}

// Whether a band cross-fading (EXT_DISSOLVE) drops this pixel: gradient
// noise against its share of the fade, the complement for the band leaving,
// so the two bands between them draw every pixel once.
fn dissolve_cut(e: Ext, pix: vec2<u32>, share: f32) -> bool {
    if (share >= 0.999) {
        return false;
    }
    let n = ign(pix);
    let t = select(n, 1.0 - n, ext_has(e, EXT_DITHER_INVERT));
    return t >= share;
}

// CAST FADE — whether this pixel of the sun's shadow map drops a surface whose
// shadow fades out with distance (`Raster::cast_fading_extras`): none of it
// nearer than `cast_near`, all of it at `cast_far`, and between them a share
// that follows the distance from the camera, on gradient noise over the map's
// texels. The map's filter averages the survivors, so the shadow on the ground
// and the shading a plant throws on itself both thin out over the distance,
// where a hard cut made a line of plants pop lighter as the camera moved.
fn cast_fade_cut(e: Ext, view_pos: vec3<f32>, pix: vec2<u32>) -> bool {
    if (e.cast_far <= e.cast_near) {
        return false;
    }
    let k = clamp((length(view_pos) - e.cast_near) / (e.cast_far - e.cast_near), 0.0, 1.0);
    return k > 0.0 && ign(pix) < k;
}

fn near_fade_cut(e: Ext, view_pos: vec3<f32>, pix: vec2<u32>) -> bool {
    if (e.fade_far <= e.fade_near) {
        return false;
    }
    let k = clamp((length(view_pos) - e.fade_near) / (e.fade_far - e.fade_near), 0.0, 1.0);
    return k < 1.0 && ign(pix) >= k;
}

fn ext_has(e: Ext, bit: u32) -> bool {
    return (e.flags & bit) != 0u;
}

// The scene's fog over a shaded surface, unless this surface is exempt from it
// (`Material::fog = false`). Spelled once and called from all THREE shading
// returns below — unlit, vertex-lit and the full path — because a fog opt-out
// that only held on one of them is worse than none: it would work in the frame
// somebody tested and quietly come back when the material was lit differently.
//
// Aerial perspective is deliberately still applied: `apply_fog` composites a
// planet's atmosphere before the fog, and that is a separate effect with its
// own controls on the CelestialBody. This exempts the SCENE'S FOG.
fn surface_fog(e: Ext, color: vec3<f32>, pos: vec3<f32>, pix: vec2<u32>) -> vec3<f32> {
    if (surface_fog_on < 0.5) {
        return color;
    }
    if (ext_has(e, EXT_NO_FOG)) {
        return atmo_composite(color, pos, length(pos), false);
    }
    return apply_fog(color, pos, pix);
}
// The shared SDF field (struct + all functions in field.wgsl): the raymarch
// globals buffer and distance atlas, bound read-only here.
@group(2) @binding(0) var<uniform> G: Globals;
@group(2) @binding(1) var dist_tex: texture_3d<f32>;
@group(2) @binding(2) var vol_samp: sampler;
// The field's COLOR atlas (rgba8; alpha = the voxel's palette slot byte, EXACT via
// textureLoad) — what the splat below reads so slot boundaries blend the two real
// textures instead of sweeping through every palette index in between.
@group(2) @binding(3) var field_color_tex: texture_3d<f32>;
// Baked GI probes (Matter::LightProbes) — see `gi_bounce` in field.wgsl.
@group(2) @binding(4) var gi_tex: texture_3d<f32>;
// The opaque-mesh depth prepass, for CONTACT shadows (`contact_vis` in
// field.wgsl). The raymarch pass binds the same texture at its own group(0)
// binding 7, where it caps the march instead.
@group(2) @binding(5) var prime_tex: texture_2d<f32>;
// The half-resolution volumetric fog, packed (see `fog_cached` in field.wgsl).
// A buffer and not a texture: this stage's sampled textures are all spoken
// for, and a material shader's own slots come out of the same count.
@group(2) @binding(12) var<storage, read> fog_buf: array<vec4<u32>>;
// The sky cache (see `sky_cached` in field.wgsl). A buffer for the same
// reason as the fog's.
@group(2) @binding(13) var<storage, read> sky_buf: array<vec4<u32>>;


// `PI` itself lives in raymarch.wgsl, which this module is NOT concatenated
// with — these are the raster pass's own.
const INV_PI: f32 = 0.31830988618;
const INV_TAU: f32 = 0.15915494309;
const TAU: f32 = 6.28318530718;
// Where a screen-space reflection starts giving way to the probe and the sky,
// and where it stops being traced at all. See `ssr_trace`.
const SSR_ROUGH_FADE: f32 = 0.35;
const SSR_ROUGH_MAX: f32 = 0.6;

// The captured sky (equirectangular, with a roughness mip chain) — see `env.rs`.
// A 1x1 map means "no environment this frame": offscreen previews and probes
// with no raymarch pass reflect nothing rather than reflecting a stale sky.
@group(2) @binding(6) var env_tex: texture_2d<f32>;
@group(2) @binding(7) var env_samp: sampler;

// The scene colour history: last frame's composited picture with a mip chain,
// in linear light and before any post — what a screen-space reflection reads.
// 1×1 means there is no history (an offscreen preview, a probe, the first frame
// after a load) and reflections fall back to the sky alone. See `ssr.rs`.
@group(2) @binding(8) var scene_tex: texture_2d<f32>;
@group(2) @binding(9) var scene_samp: sampler;

// Reflection probes: one equirectangular capture per probe, same projection and
// same roughness chain as the sky above, plus the box each was captured in.
// 1×1 means no probes, and every surface falls back to the sky. See `reflect.rs`.
@group(2) @binding(10) var probe_tex: texture_2d_array<f32>;
@group(2) @binding(11) var probe_samp: sampler;

// Karis' analytic stand-in for the split-sum environment BRDF, which is the
// alternative to shipping a lookup table and a pass to bake it. It answers
// "how much of the environment does a surface with this f0 and this roughness
// return at this angle", and it is what puts the grazing sheen on a rough
// surface — the thing that reads as a real reflection rather than a decal.
fn env_brdf(f0: vec3<f32>, rough: f32, ndv: f32) -> vec3<f32> {
    let c0 = vec4<f32>(-1.0, -0.0275, -0.572, 0.022);
    let c1 = vec4<f32>(1.0, 0.0425, 1.04, -0.04);
    let r = rough * c0 + c1;
    let a004 = min(r.x * r.x, exp2(-9.28 * ndv)) * r.x + r.y;
    let ab = vec2<f32>(-1.04, 1.04) * a004 + r.zw;
    return f0 * ab.x + vec3<f32>(ab.y);
}

// ---- how blurred a reflection should be -------------------------------------
//
// A GGX lobe's half-angle is very nearly its `alpha`, which is the SQUARE of the
// roughness slider, and that angle is what a blur has to match. Every chain
// below is box-filtered, so level m blurs by one texel × 2^m: the level whose
// blur matches the lobe is log2(lobe ÷ texel).
//
// Not `sqrt(roughness) × levels`: sqrt lifts small values, so roughness 0.1
// would come out at 0.32 and land three levels up the chain, an eightfold blur
// on a surface the author asked to be nearly a mirror. Only an exact 0 would
// stay sharp, and no slider sits exactly on 0.
fn lobe_alpha(rough: f32) -> f32 {
    let r = clamp(rough, 0.0, 1.0);
    return max(r * r, 1e-5);
}

// For a map that spans the whole sphere across its width — the sky, and each
// reflection probe — one texel is TAU/width radians wherever you read it.
fn equirect_mip(rough: f32, levels: f32, width: f32) -> f32 {
    let texel = TAU / max(width, 1.0);
    return clamp(log2(lobe_alpha(rough) / texel), 0.0, levels);
}

// For the screen-space chain, whose texels are not angles: take the lobe's WORLD
// radius where the ray landed and measure it in pixels by projecting it.
//
// This is the part a roughness curve cannot express on its own, because it does
// not know how far the ray went. The same polished floor should mirror a chair
// leg an inch away and blur the far wall, and the difference between those is
// entirely the ray's length.
fn screen_cone_mip(
    rough: f32,
    origin: vec3<f32>,
    at: vec3<f32>,
    axis: vec3<f32>,
    levels: f32,
    h: f32,
) -> f32 {
    let radius = lobe_alpha(rough) * length(at - origin);
    // Any direction across the ray will do — the footprint is a disc.
    var side = cross(axis, vec3<f32>(0.0, 1.0, 0.0));
    if (dot(side, side) < 1e-8) {
        side = cross(axis, vec3<f32>(1.0, 0.0, 0.0));
    }
    let off = normalize(side) * radius;
    let c0 = G.view_proj * vec4<f32>(at, 1.0);
    let c1 = G.view_proj * vec4<f32>(at + off, 1.0);
    if (c0.w <= 1e-4 || c1.w <= 1e-4) {
        return 0.0;
    }
    let px = length(ssr_uv(c1.xy / c1.w) - ssr_uv(c0.xy / c0.w)) * max(h, 1.0);
    return clamp(log2(max(px, 1.0)), 0.0, levels);
}

// What this surface reflects of the sky. `n` and `v` are camera-relative but the
// captured sky is in WORLD directions — which are the same thing here, because
// the view matrix carries no translation and no rotation into the instance data
//: a camera-relative direction IS a world direction.
fn env_radiance(r: vec3<f32>, rough: f32) -> vec3<f32> {
    let dims = textureDimensions(env_tex, 0);
    if (dims.x <= 1u || dims.y <= 1u) {
        return vec3<f32>(0.0); // no sky captured this frame
    }
    // Direction -> equirectangular uv, the exact inverse of `fs_env`'s mapping.
    let u = atan2(r.z, r.x) * INV_TAU + 0.5;
    let t = acos(clamp(r.y, -1.0, 1.0)) * INV_PI;
    let levels = f32(textureNumLevels(env_tex) - 1u);
    let mip = equirect_mip(rough, levels, f32(dims.x));
    return textureSampleLevel(env_tex, env_samp, vec2<f32>(u, t), mip).rgb;
}

// A screen-space reflection: `color` is what the ray found and `hit` is how much
// to believe it, 0..1.
struct Ssr {
    color: vec3<f32>,
    hit: f32,
};

// Camera-relative point -> the uv it lands on. `G.view_proj` carries no
// translation, so this is the same mapping the depth prepass wrote.
// Interleaved-gradient noise in (0,1) for pixel `pix`: the march's phase
// (see `ssr_trace`).
fn ssr_ign(pix: vec2<u32>) -> f32 {
    let p = vec2<f32>(f32(pix.x), f32(pix.y));
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

fn ssr_uv(ndc: vec2<f32>) -> vec2<f32> {
    return vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
}

// The camera-relative position the depth prepass recorded at `uv`, and whether
// anything was drawn there at all.
fn ssr_surface(uv: vec2<f32>, dims: vec2<u32>) -> vec4<f32> {
    let fd = vec2<f32>(dims);
    let texel = vec2<i32>(clamp(uv * fd, vec2<f32>(0.0), fd - vec2<f32>(1.0)));
    let d = textureLoad(prime_tex, texel, 0).x;
    if (d >= 1.0) {
        return vec4<f32>(0.0); // sky: nothing to hit here
    }
    let ndc = vec2<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let sp = G.inv_view_proj * vec4<f32>(ndc, d, 1.0);
    return vec4<f32>(sp.xyz / sp.w, 1.0);
}

// March the depth prepass along the reflected ray and, on a hit, read the colour
// the scene had there last frame.
//
// **Why the previous frame.** Shading is forward: when this fragment runs, most
// of the other pixels' colours do not exist yet. There is no current picture to
// sample, so the reflection reads the one that finished — see `ssr.rs` for why
// that beats the deferred rewrite. The cost is a frame of lag in the CONTENTS of
// a reflection; the geometry of it is this frame's, because the march is against
// this frame's depth.
//
// **The march is uniform in SCREEN space, not in world space.** Equal world
// steps crowd hundreds of samples into the few pixels near the surface and then
// leap whole objects in the distance, which is exactly backwards: a reflection
// is read at screen resolution. Stepping the uv line and recovering the world
// position per sample (perspective-correct, by interpolating 1/w) spends the
// budget where the pixels are.
fn ssr_trace(p: vec3<f32>, n: vec3<f32>, r: vec3<f32>, rough: f32, pix: vec2<u32>) -> Ssr {
    var out: Ssr;
    out.color = vec3<f32>(0.0);
    out.hit = 0.0;
    if (G.ssr.x < 0.5) {
        return out; // off, or no stored picture yet
    }
    let sdims = textureDimensions(scene_tex, 0);
    let ddims = textureDimensions(prime_tex, 0);
    // Either stand-in being 1×1 means the piece it stands for is absent. No flag
    // to keep in step: what is bound IS the answer.
    if (sdims.x <= 1u || sdims.y <= 1u || ddims.x <= 1u || ddims.y <= 1u) {
        return out;
    }

    // **Rough surfaces do not need the march.** Past about a quarter of the
    // roughness range the lobe is wide enough that the hit is blurred to the top
    // of the chain, where it is indistinguishable from what the probe or the sky
    // already says — so the march buys nothing and costs the most of anything in
    // the frame. Faded rather than cut, or the change of answer draws a line
    // across every surface whose roughness crosses the threshold.
    let sharp = 1.0 - smoothstep(SSR_ROUGH_FADE, SSR_ROUGH_MAX, rough);
    if (sharp <= 0.0) {
        return out;
    }

    let reach = max(G.ssr.y, 0.001);
    // Sharper surfaces get more of the budget. A mirror shows the step size as
    // banding and needs every sample; a satin one is about to blur the result
    // anyway, so the same count is spent on detail nobody can see.
    let steps = i32(clamp(G.ssr.z * mix(0.35, 1.0, sharp), 8.0, 64.0));
    let thickness = max(G.ssr.w, 0.001);
    // Start off the surface along the normal, or the first sample reads the very
    // texel this fragment is shading and every surface reflects itself. Scaled by
    // distance because a texel covers more world the further away it is.
    let bias = max(length(p) * 0.002, 0.005);
    let p0 = p + n * bias;
    let p1 = p0 + r * reach;

    let c0 = G.view_proj * vec4<f32>(p0, 1.0);
    let c1 = G.view_proj * vec4<f32>(p1, 1.0);
    // A ray that ends behind the eye has no screen line to walk. Clipping it to
    // the near plane would buy a sliver of extra reflection and a pile of
    // special cases; the environment map answers these instead.
    if (c0.w <= 1e-4 || c1.w <= 1e-4) {
        return out;
    }
    let q0 = 1.0 / c0.w;
    let q1 = 1.0 / c1.w;
    let uv0 = ssr_uv(c0.xy * q0);
    let uv1 = ssr_uv(c1.xy * q1);
    // Perspective-correct interpolation: position/w and 1/w are BOTH linear in
    // screen space, their ratio is the world point. Interpolating the position
    // alone is the classic wrong version — it is linear in world space, so the
    // samples bunch toward whichever end happens to be nearer the camera.
    let pq0 = p0 * q0;
    let pq1 = p1 * q1;

    // Dither the phase so the march's own step size stops being visible. Without
    // it a mirror shows concentric bands at the sample distances — a texture the
    // scene does not have, which reads as the reflection being broken rather
    // than as it being cheap.
    //
    // Noise, not the 4×4 grid. Where an edge in the reflection falls between
    // two steps, whether a ray hits it turns on its phase, and with phases on
    // a grid the hits and misses came out as a crosshatch: on a dark glossy
    // benchtop and at the fading end of every reflection, a woven pattern the
    // scene does not have. Spread without a period, the same misses read as
    // grain, which the reflection's own blur softens.
    let jitter = ssr_ign(pix);
    var prev_f = 0.0;
    let inv = 1.0 / f32(steps);

    for (var i = 0; i < steps; i = i + 1) {
        let f = (f32(i) + jitter) * inv;
        let uv = mix(uv0, uv1, f);
        if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
            return out; // walked off the frame: no data, and the sky takes over
        }
        let q = mix(q0, q1, f);
        if (q <= 1e-9) {
            return out;
        }
        let sample_pos = mix(pq0, pq1, f) / q;
        let surf = ssr_surface(uv, ddims);
        if (surf.w < 0.5) {
            prev_f = f;
            continue; // sky in the depth buffer — nothing here to reflect
        }
        // Positive = the ray has gone BEHIND the surface the camera can see, so
        // it crossed it somewhere between the last sample and this one.
        let dz = length(sample_pos) - length(surf.xyz);
        if (dz > 0.0) {
            // …unless it went so far behind that it is out the other side. The
            // depth buffer records one surface and says nothing about how solid
            // it is; without this window a ray that passes a metre behind a
            // railing reports the railing, and every thin object smears its
            // colour across the reflection of whatever is really there.
            if (dz > thickness + reach * inv) {
                prev_f = f;
                continue;
            }
            // Bisect between the last sample in front and this one behind. Five
            // rounds turn a step-sized error into a thirty-second of one, which
            // is what stops a reflected edge looking serrated.
            var lo = prev_f;
            var hi = f;
            for (var b = 0; b < 5; b = b + 1) {
                let mid = (lo + hi) * 0.5;
                let muv = mix(uv0, uv1, mid);
                let mq = mix(q0, q1, mid);
                let mpos = mix(pq0, pq1, mid) / max(mq, 1e-9);
                let ms = ssr_surface(muv, ddims);
                if (ms.w > 0.5 && length(mpos) - length(ms.xyz) > 0.0) {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            let hit_uv = mix(uv0, uv1, hi);
            let hq = mix(q0, q1, hi);
            let hit_pos = mix(pq0, pq1, hi) / max(hq, 1e-9);

            // Where was that point in the stored picture? The world is
            // camera-relative, so this matrix already carries how far the camera
            // moved since — see `SceneHistory::prev_view_proj`.
            let pc = G.ssr_prev_vp * vec4<f32>(hit_pos, 1.0);
            if (pc.w <= 1e-4) {
                return out; // behind the old camera: it had no picture of this
            }
            let puv = ssr_uv(pc.xy / pc.w);
            if (puv.x < 0.0 || puv.x > 1.0 || puv.y < 0.0 || puv.y > 1.0) {
                return out; // off the edge of the stored frame
            }

            // Confidence. Three ways a screen-space hit is a lie, faded rather
            // than cut so the sky takes over smoothly instead of leaving a seam:
            //
            //  1. The frame edge. There is no data past it, and a hard stop
            //     draws a bright line around the picture in every mirror.
            let e = min(min(puv.x, 1.0 - puv.x), min(puv.y, 1.0 - puv.y));
            var conf = smoothstep(0.0, 0.08, e);
            //  2. Rays pointing back at the camera. What they want to show is
            //     behind the viewer, and the screen has never held it.
            conf = conf * (1.0 - smoothstep(0.25, 0.75, dot(r, -normalize(p))));
            //  3. Distance. A long ray crosses more of the scene it cannot see
            //     around, and its hit is the more likely to be the wrong surface.
            conf = conf * (1.0 - smoothstep(0.7, 1.0, hi));
            //  4. Roughness. The crossover to the probe/sky, matching the early
            //     return above so there is no step where the march stops.
            conf = conf * sharp;

            let levels = f32(textureNumLevels(scene_tex) - 1u);
            let mip = screen_cone_mip(rough, p, hit_pos, r, levels, f32(sdims.y));
            let c = textureSampleLevel(scene_tex, scene_samp, puv, mip).rgb;

            // **Bound what one bounce may carry.** The stored picture already
            // contains last frame's reflections, so two mirrors facing each other
            // re-reflect each other's reflection every frame. With a polished
            // metal the loop barely loses anything per pass, and the pair does not
            // settle — it RAMPS, over about a second, into a white blob, which
            // reads as the renderer breaking rather than as a hall of mirrors.
            //
            // Clamping the brightest channel and scaling the others with it keeps
            // the colour and only takes the runaway: an ordinary highlight is far
            // below the cap and passes through untouched.
            //
            // Zero means NO CAP, so a globals block that never learned about this
            // field reflects exactly as it did before. Read the other way round —
            // zero as a cap of zero — an unset uniform would turn every
            // screen-space reflection black, which is the failure this engine
            // keeps meeting and the reason the harmless reading gets the 0.
            var lit = c;
            let cap = G.probe_meta.y;
            if (cap > 0.0) {
                let lum = max(max(c.r, c.g), c.b);
                lit = c * (cap / max(lum, cap));
            }
            out.color = lit;
            out.hit = clamp(conf, 0.0, 1.0);
            return out;
        }
        prev_f = f;
    }
    return out;
}

// `sceneColor` / `sceneDepth` in a surface shader (FLSL). A shader that reads
// them is drawn after the scene behind it has been captured, in the glass
// pass, so `scene_tex` holds this frame's picture without the surface itself:
// what water refracts, and what its thickness is measured against.

// Where camera-relative point `p` lands on the screen, 0..1 with y down.
fn flsl_frag_uv_of(p: vec3<f32>) -> vec2<f32> {
    let clip = G.view_proj * vec4<f32>(p, 1.0);
    let ndc = clip.xy / max(clip.w, 1e-6);
    return vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
}

// The scene behind the surface at screen `uv`, in linear light. Black where
// there is no capture (an offscreen preview, a probe).
fn flsl_frag_scene_color(uv: vec2<f32>) -> vec4<f32> {
    let dims = textureDimensions(scene_tex, 0);
    if (dims.x <= 1u || dims.y <= 1u) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    return textureSampleLevel(scene_tex, scene_samp, clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0)), 0.0);
}

// How far the camera is from the solid surface seen at screen `uv`, in world
// units: the opaque depth prepass, so water and glass are not in it. Very
// large where nothing solid is (the sky) or there is no prepass.
fn flsl_frag_scene_depth(uv: vec2<f32>) -> f32 {
    let dims = textureDimensions(prime_tex, 0);
    if (dims.x <= 1u || dims.y <= 1u) {
        return 1e9;
    }
    let fd = vec2<f32>(dims);
    let texel = vec2<i32>(clamp(uv * fd, vec2<f32>(0.0), fd - vec2<f32>(1.0)));
    let d = textureLoad(prime_tex, texel, 0).x;
    if (d >= 1.0) {
        return 1e9;
    }
    let ndc = vec2<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let sp = G.inv_view_proj * vec4<f32>(ndc, d, 1.0);
    return length(sp.xyz / sp.w);
}

// What you can see THROUGH this surface: the scene behind it, bent.
//
// **Where the picture comes from.** `scene_tex` during the refraction pass holds
// THIS frame's scene with the glass itself not yet drawn — see `ssr.rs` and the
// pass split in `raster.rs`. That is the whole reason glass gets its own pass:
// the previous frame's picture already has the glass composited into it, so
// refracting that would sample the glass through the glass, and its tint would
// deepen every frame it stayed on screen.
//
// **The bend is a real ray, not a uv nudge.** `refract` gives the direction the
// view ray takes on entering the material; following it for `thick` world units
// and projecting THAT point is what makes the effect scale correctly — a
// windowpane barely shifts what is behind it, a solid ball throws it across, and
// the difference is the thickness rather than a number tuned per material.
//
// At total internal reflection `refract` returns zero, and so does this: those
// rays have nothing behind the surface to show, and the reflection term is
// already what they return.
//
// **How it leaves.** `mode` 0 is a solid that bends the view once and follows
// it, bent, all the way to the scene (glass before `Refraction` existed). The
// other two bend it a second time on the way out of a back face, and differ
// only in where that face is taken to be:
//
// - 1, a sheet: parallel to the front. Bent in and bent back by as much, the
//   view leaves heading the way it came, moved sideways by what it crossed of
//   the glass. Bent once and followed to the far wall instead, a pane across a
//   room threw the wall about by metres (0633, Solar's lab glazing).
// - 2, read from the surface: `curv` is how fast the front's normal turns per
//   metre across the screen, and `thick` how much glass is behind it. A flat
//   front is a sheet. A front curved so that `thick` reaches round to the far
//   side (a ball whose thickness is its diameter) has the back face a sphere
//   would: the front normal mirrored across the plane square to the bent ray,
//   the far end of a chord `thick · cos θ` long, which is exactly a ball's.
//   Between the two it blends, so a thin-walled beaker, curved but with little
//   glass behind the curve, stays nearly clear. Read per pixel, so panes and
//   vessels in one mesh each come out right, with no pass and no texture.
fn refracted(p: vec3<f32>, n: vec3<f32>, v: vec3<f32>, rough: f32, ior: f32, thick: f32, mode: u32, curv: f32) -> vec3<f32> {
    let dims = textureDimensions(scene_tex, 0);
    if (dims.x <= 1u || dims.y <= 1u) {
        return vec3<f32>(0.0); // no capture of what is behind: nothing to show
    }
    let t = refract(-v, n, 1.0 / max(ior, 1.0));
    if (dot(t, t) < 1e-8) {
        return vec3<f32>(0.0);
    }
    // How far the bent ray travels before we look along it: through the glass,
    // and then ON to whatever is actually behind it.
    //
    // The second half is what makes this read as glass rather than as a slight
    // smudge. A bend only displaces what you see in proportion to how far the
    // ray travels afterwards, so marching the material's own thickness and
    // stopping — the usual approximation — gives a marble on a table and a ball
    // held against a distant wall exactly the same tiny shift, when the second
    // should be throwing the wall around. The depth prepass already knows that
    // distance, and glass is deliberately absent from it, so what it reports at
    // this pixel IS the scene behind.
    var travel = max(thick, 0.0);
    let straight_clip = G.view_proj * vec4<f32>(p, 1.0);
    if (straight_clip.w > 1e-4) {
        let here = ssr_uv(straight_clip.xy / straight_clip.w);
        let ddims = textureDimensions(prime_tex, 0);
        if (ddims.x > 1u && ddims.y > 1u
            && here.x >= 0.0 && here.x <= 1.0 && here.y >= 0.0 && here.y <= 1.0) {
            let behind = ssr_surface(here, ddims);
            if (behind.w > 0.5) {
                travel = travel + max(length(behind.xyz) - length(p), 0.0);
            }
        }
    }
    var exit = p + t * travel;
    var out_dir = t;
    if (mode != 0u) {
        let th = max(thick, 0.0);
        let c = max(dot(t, -n), 0.2);
        // 0 a sheet, 1 a ball: how far round the curve the glass behind reaches.
        let shape = select(0.0, clamp(curv * th * 0.5, 0.0, 1.0), mode == 2u);
        let back = normalize(mix(-n, n - 2.0 * dot(n, t) * t, shape));
        let inside = mix(th / c, th * c, shape);
        var leave = refract(t, -back, max(ior, 1.0));
        if (dot(leave, leave) < 1e-8) {
            leave = t; // caught inside by total internal reflection: keep going
        }
        out_dir = leave;
        exit = p + t * inside + leave * max(travel - th, 0.0);
    }
    let clip = G.view_proj * vec4<f32>(exit, 1.0);
    if (clip.w <= 1e-4) {
        return vec3<f32>(0.0);
    }
    var uv = ssr_uv(clip.xy / clip.w);
    // Off the edge of the frame there is no picture of what is behind. Clamping
    // back to the border smears the edge pixel across the whole rim of a glass
    // object; falling back to the UNBENT sample keeps it showing the scene it is
    // actually in, which is wrong by a few pixels instead of wrong by a streak.
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
        let straight = G.view_proj * vec4<f32>(p, 1.0);
        if (straight.w <= 1e-4) {
            return vec3<f32>(0.0);
        }
        uv = clamp(ssr_uv(straight.xy / straight.w), vec2<f32>(0.0), vec2<f32>(1.0));
    }
    // Roughness frosts it, by the same rule the sky and the screen-space
    // reflection use — so a frosted pane blurs what is behind it by as much as it
    // blurs what it reflects, and a pane held against a wall frosts it less than
    // the same pane held across the room.
    let levels = f32(textureNumLevels(scene_tex) - 1u);
    let mip = screen_cone_mip(
        rough, p, exit, out_dir, levels, f32(textureDimensions(scene_tex, 0).y));
    return textureSampleLevel(scene_tex, scene_samp, uv, mip).rgb;
}

// What this surface reflects: the scene where a screen-space ray found it, and
// the sky everywhere else.
//
// `n` and `v` are camera-relative but the captured sky is in WORLD directions —
// which are the same thing here, because the view matrix carries no translation
// and no rotation into the instance data: a camera-relative direction
// IS a world direction.
//
// The two are mixed BEFORE the BRDF, not added after it. A reflection is one
// lobe looking in one direction; whether the thing it lands on is a wall or the
// horizon does not change how much light the surface returns, only what colour
// it is. Adding them would make any surface with a partial screen-space hit
// brighter than a mirror, which is the artefact that reads as "reflections glow".
// How much probe `i` speaks for the point `p`.
//
// 1 anywhere inside its box and fading to 0 over `probe_half.w` OUTSIDE it. The
// fade is on the outside deliberately: a surface standing against a wall is the
// one that most needs the room's reflection, so a weight that tailed off as it
// approached the wall would drop the probe exactly where it matters. Two
// overlapping rooms cross-fade instead across the strip where one box has ended
// and the other has not.
fn probe_weight(i: u32, p: vec3<f32>) -> f32 {
    let d = abs(p - G.probe_pos[i].xyz) - G.probe_half[i].xyz;
    let outside = max(max(d.x, d.y), d.z); // negative inside the box
    let fade = max(G.probe_half[i].w, 1e-3);
    return clamp((fade - outside) / fade, 0.0, 1.0);
}

// What probe `i` shows along the reflected ray `r` from `p`.
//
// **The box intersection is the whole feature.** Sampled by direction alone, an
// environment map is a picture at infinity: move the camera and every reflection
// slides with it, so a reflected wall never sits on the wall. Meeting the ray
// with the probe's box first, and then aiming from the PROBE at that meeting
// point, puts the reflection where the geometry is. It is exact when the room
// really is a box and gracefully approximate when it is not, which is why the
// box is authored rather than derived.
fn probe_radiance(i: u32, p: vec3<f32>, r: vec3<f32>, rough: f32) -> vec3<f32> {
    let c = G.probe_pos[i].xyz;
    let h = max(G.probe_half[i].xyz, vec3<f32>(1e-3));
    // Slab test against the box, taking the FAR hit: the ray starts inside, so
    // the near intersections are behind it.
    let inv = 1.0 / select(r, vec3<f32>(1e-8), abs(r) < vec3<f32>(1e-8));
    let t1 = (c + h - p) * inv;
    let t2 = (c - h - p) * inv;
    let tf = min(min(max(t1.x, t2.x), max(t1.y, t2.y)), max(t1.z, t2.z));
    // A point outside the box can produce a negative or degenerate hit; fall
    // back to the plain direction there, which is the picture-at-infinity answer
    // and the right one once you are far enough away for the box not to matter.
    let dir = select(r, normalize(p + r * tf - c), tf > 1e-4);
    let u = atan2(dir.z, dir.x) * INV_TAU + 0.5;
    let t = acos(clamp(dir.y, -1.0, 1.0)) * INV_PI;
    let levels = f32(textureNumLevels(probe_tex) - 1u);
    let mip = equirect_mip(rough, levels, f32(textureDimensions(probe_tex, 0).x));
    return textureSampleLevel(probe_tex, probe_samp, vec2<f32>(u, t), i32(i), mip).rgb
        * max(G.probe_pos[i].w, 0.0);
}

// How much of the sky a reflection toward `r` from `p` can see, where the
// scene's sky cache is on: the same cells `skyOcclusion` reads, taken as a
// cone of open sky and tested against the reflection's own cone
// (`sky_specular_visibility`), so the ground beside a reflection of the
// horizon does not dim it. 1 where the cache is off or holds nothing there.
//
// **Why.** The sky picture has no idea what stands between a surface and the
// sky. A wheel hub under a truck body reflected the whole bright sky as if it
// stood in the open, and on a world whose ambient is near black, that pale
// sheen was most of what a painted surface in shade showed: paint read washed
// out at home and right on an airless moon. Only the baked answer is read
// (eight cells, no march), so it costs next to nothing; a vehicle that parks
// is baked in after half a second.
fn env_sky_visibility(p: vec3<f32>, n: vec3<f32>, r: vec3<f32>, rough: f32) -> f32 {
    return sky_specular_visibility(p, n, r, rough);
}

// The environment this surface sits in: the probes whose rooms it stands in,
// and the sky for whatever is left over.
//
// The sky is the FALLBACK rather than an addition. Indoors it is the wrong
// answer entirely — a sealed room lit by daylight through its own ceiling — and
// outdoors there are no probes, so the weights sum to zero and this returns the
// sky exactly as it did before probes existed.
fn env_radiance_probed(p: vec3<f32>, n: vec3<f32>, r: vec3<f32>, rough: f32) -> vec3<f32> {
    // The sky alone is dimmed by what blocks it: a probe already captured its
    // room as it is.
    let sky = env_radiance(r, rough) * env_sky_visibility(p, n, r, rough);
    let dims = textureDimensions(probe_tex, 0);
    let count = min(u32(G.probe_meta.x), 4u);
    if (count == 0u || dims.x <= 1u || dims.y <= 1u) {
        return sky;
    }
    var acc = vec3<f32>(0.0);
    var wsum = 0.0;
    for (var i = 0u; i < count; i = i + 1u) {
        let w = probe_weight(i, p);
        if (w > 0.0) {
            acc = acc + probe_radiance(i, p, r, rough) * w;
            wsum = wsum + w;
        }
    }
    if (wsum <= 0.0) {
        return sky;
    }
    // Normalised, so one probe covering a room gives that room's picture at full
    // strength and two overlapping ones average rather than double. The
    // un-normalised total is what decides how much sky is left — which is how a
    // surface walking out of a doorway crosses back to the sky smoothly.
    return mix(sky, acc / wsum, min(wsum, 1.0));
}

// Specular occlusion from an ambient-occlusion value (Lagarde & de Rousiers,
// "Moving Frostbite to PBR"): how much of a reflection's lobe a crevice of
// this AO lets out. Grazing and rough lobes are damped hardest, as their wide
// cone meets more of what is around them; a mirror seen head-on keeps most.
fn specular_occlusion(ndv: f32, ao: f32, rough: f32) -> f32 {
    return clamp(pow(ndv + ao, exp2(-16.0 * rough - 1.0)) - 1.0 + ao, 0.0, 1.0);
}

// The environment's reflection: the screen where the march finds it, the
// probes or the sky where it does not. `ao` is the material's AO map (1 for
// none). It damps what the reflection could not see past a crease, as it damps
// the ambient: before, a panel's baked crevices shaded its diffuse and left its
// sheen untouched. A screen-space hit is not damped: it is what is really there.
//
// `geo_n` is the surface's own normal, before any normal map. A strong map
// tilts the normal far enough that the reflection points back THROUGH the
// surface, into the sky below the horizon or the inside of the object, which
// it cannot see. Such a reflection fades out (horizon occlusion, as Filament
// does it): `1 + r·geo_n`, squared. An unmapped surface always reflects in
// front of itself, so it reads exactly as before.
fn env_specular(p: vec3<f32>, n: vec3<f32>, geo_n: vec3<f32>, v: vec3<f32>, f0: vec3<f32>, rough: f32, pix: vec2<u32>, ao: f32) -> vec3<f32> {
    let r = reflect(-v, n);
    let ndv = max(dot(n, v), 1e-4);
    let sky = env_radiance_probed(p, n, r, rough) * specular_occlusion(ndv, ao, rough);
    let s = ssr_trace(p, n, r, rough, pix);
    let horizon = clamp(1.0 + dot(r, geo_n), 0.0, 1.0);
    let radiance = mix(sky, s.color, s.hit) * (horizon * horizon);
    return radiance * env_brdf(f0, rough, ndv);
}

// Accumulated diffuse from the point lights at camera-relative position `pos_rel`
// (same space as point_pos) with surface normal `n`. Smooth falloff to 0 at range.
fn point_diffuse(pos_rel: vec3<f32>, n: vec3<f32>) -> vec3<f32> {
    var acc = vec3<f32>(0.0);
    let count = min(u32(g.point_count.x), 16u);
    for (var i = 0u; i < count; i = i + 1u) {
        let lp = g.point_pos[i];
        if (lamp_out_of_reach(g.point_shape[i], lp.xyz - pos_rel, lp.w)) { continue; }
        // See `area_terms` in field.wgsl; an emitter with no size is exactly a
        // point light.
        let a = area_terms(g.point_shape[i], g.point_rot[i], g.point_cone[i], lp.xyz - pos_rel, n, n);
        let x = clamp(1.0 - a.dist / max(lp.w, 0.0001), 0.0, 1.0);
        acc = acc + g.point_color[i].rgb * (a.ndl * x * x * a.atten);
    }
    return acc;
}

// [`point_diffuse`] with local shadows — the FRAGMENT-stage version.
//
// Two functions rather than one with a flag, because the vertex stage calls the
// one above. `point_vis` reads the depth prepass and the field globals, which
// are bound for FRAGMENT only; reaching for them from `vs` does not fail at the
// shading site, it fails at PIPELINE CREATION, for every raster draw in the
// engine. (Per-vertex lighting has no per-pixel shadow to give anyway — the
// retro path skips the sun's shadow march for the same reason.)
fn point_diffuse_lit(pos_rel: vec3<f32>, n: vec3<f32>, pix: vec2<u32>) -> vec3<f32> {
    var acc = vec3<f32>(0.0);
    let count = min(u32(g.point_count.x), 16u);
    for (var i = 0u; i < count; i = i + 1u) {
        let lp = g.point_pos[i];
        if (lamp_out_of_reach(g.point_shape[i], lp.xyz - pos_rel, lp.w)) { continue; }
        let a = area_terms(g.point_shape[i], g.point_rot[i], g.point_cone[i], lp.xyz - pos_rel, n, n);
        let x = clamp(1.0 - a.dist / max(lp.w, 0.0001), 0.0, 1.0);
        if (x <= 0.0 || a.atten <= 0.0) { continue; }
        acc = acc + g.point_color[i].rgb * (a.ndl * x * x * a.atten) * point_vis(pos_rel, n, i, pix);
    }
    return acc;
}

// 0 while "show only the bounce" is on, 1 otherwise — the multiplier that
// switches every direct light off at once. See `key_light` in field.wgsl.
fn gi_only_gate() -> f32 {
    return select(1.0, 0.0, G.gi_meta.y > 0.5);
}

// What the placed lights (point, spot and area) give a matte surface at
// camera-relative `pos_rel` facing `n`, with their local shadows: the term a
// lit surface multiplies its albedo by, next to the ambient and the key light
// and holding neither. One function for the lit path and for a shader that
// lights itself (`localLight`), so a lamp reads the same on both.
fn local_light(pos_rel: vec3<f32>, n: vec3<f32>, pix: vec2<u32>) -> vec3<f32> {
    return point_diffuse_lit(pos_rel, n, pix) * gi_only_gate();
}

// FLSL's `localLight`: [`local_light`] as it reaches a lit surface, which
// `fs` then darkens by the scene's ambient occlusion along with everything
// else it lit. A lamp in a crevice is dimmer on the rock, and so on the water.
fn flsl_local_light(pos_rel: vec3<f32>, n: vec3<f32>, pix: vec2<u32>) -> vec3<f32> {
    return local_light(pos_rel, n, pix) * scene_ao(pos_rel, n);
}

struct VsIn {
    // Indexes this vertex's slot in the mesh's `vpaint` block. Under an indexed draw
    // with base_vertex = 0 (what this pass issues) this is the index-buffer value —
    // i.e. the same index the paint block was built against at import. A terrain
    // chunk in the shared geometry arena is the one exception: its indices count
    // from the page, and `build_vs` takes its first vertex off for `tpaint`.
    @builtin(vertex_index) vid: u32,
    @location(0) pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) m0: vec4<f32>,
    @location(4) m1: vec4<f32>,
    @location(5) m2: vec4<f32>,
    @location(6) m3: vec4<f32>,
    @location(7) n0: vec4<f32>,       // xyz = normal-matrix column 0; w = terrain color base
    @location(8) n1: vec4<f32>,
    @location(9) n2: vec4<f32>,
    @location(10) color: vec4<f32>,
    @location(11) emissive: vec4<f32>,  // rgb, a = strength
    @location(12) specular: vec4<f32>,  // rgb, a = strength
    @location(13) params: vec4<f32>,    // shininess, rim_strength, unlit, ambient_mul
    @location(14) rim: vec4<f32>,       // rgb; w = packed tiling flags (mode + rot·10·4)
    @location(15) tile: vec4<f32>,      // uv: count.xy, offset.xy | triplanar: scale, blend
};

struct VsOut {
    // `@invariant` guarantees the depth prepass and the color pass compute
    // byte-identical positions from the same inputs, so the color pass's
    // fragments always pass `LessEqual` against their own primed depth.
    @invariant @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    // The fragment's position relative to the camera (the model matrix is already
    // camera-relative), so the camera sits at the origin — view dir is
    // just -normalize(view_pos). Used for specular + rim.
    @location(3) view_pos: vec3<f32>,
    @location(4) emissive: vec4<f32>,
    @location(5) specular: vec4<f32>,
    @location(6) params: vec4<f32>,
    @location(7) rim: vec4<f32>,
    @location(8) tile: vec4<f32>,
    // Object-local position + normal: what triplanar projects along, so the
    // texture STICKS to the object (camera-relative space would swim under the
    // floating origin).
    @location(9) lpos: vec3<f32>,
    @location(10) lnorm: vec3<f32>,
    // This vertex's painted color, or white when the instance is unpainted. Unlike
    // `params`, this SHOULD interpolate — that gradient across the triangle is the
    // whole point of vertex painting.
    @location(11) vcolor: vec4<f32>,
    // Constants that must NOT interpolate, in one varying because the
    // raster's inter-stage budget is full (16 with `front_facing`):
    //  - x: this instance's SURFACE EXTRAS index, where interpolating a
    //    ~16.7M integer could land one entry over and read another
    //    material's roughness, and in its top bit the meshed-terrain splat
    //    flag (from `n2.w`), which interpolated would make the fs threshold
    //    wrong at triangle edges (`imeta_ext`, `imeta_terrain`);
    //  - yzw: on a terrain triangle where three materials meet, what its
    //    three corners baked (`floptle_field::mesher::split_junctions`), and
    //    zero on every other triangle.
    @location(12) @interpolate(flat) imeta: vec4<u32>,
    // The SAME UVs, interpolated WITHOUT the perspective divide — the PS1's
    // affine texture mapping, and the swimming it produces on big near-camera
    // polygons. Always emitted (a varying costs nothing to write); `surface_uv`
    // picks between this and `uv` per material. Two varyings rather than a
    // shader variant, because the choice is per-INSTANCE and instances batch.
    @location(13) @interpolate(linear) uv_affine: vec2<f32>,
    // Per-VERTEX lighting, interpolated across the face (the Gouraud look).
    // Computed in `vs` from the group(0) globals only — group(2)'s field is
    // fragment-visible, so a vertex-lit surface receives no SDF shadow and no
    // AO. That is not a shortcut around a limit: hardware that shaded per vertex
    // had neither, and a faceted highlight sliding across a face is the look.
    @location(14) vlit: vec3<f32>,
};

@vertex
fn vs(in: VsIn) -> VsOut {
    // `n0.w` is the terrain color base and `n2.w` the terrain-splat flag on this
    // path; `vs_skin` spends the same two lanes on skinning, which is safe
    // because terrain is never skinned.
    return build_vs(in, in.pos, in.normal, u32(in.n0.w), in.n2.w);
}

/// The skinned entry point: deform the vertex by the bone
/// palette here instead of on the CPU, then run the identical shading tail.
///
/// The arithmetic is the same as `cpu_skin_part` line for line — weights
/// normalized by their own sum, a zero-weight vertex falling back to the part's
/// node matrix (which is what the importer's zero-weight pad means) — so the two
/// paths cannot drift. What changes is where it happens: the CPU path deformed
/// every vertex of every character every frame and re-uploaded the result to a
/// PRIVATE per-entity vertex buffer, because two characters sharing one `.glb`
/// would otherwise share one buffer and the last one baked would win for both.
/// Here every instance reads the same bind-pose buffer and supplies its own
/// palette, so that whole mechanism has nothing left to do.
@vertex
fn vs_skin(in: VsIn) -> VsOut {
    let s = skin_vertex(in);
    // A skinned instance spends `n0.w` on its skin table index, so it can carry
    // no terrain color block — and terrain is never skinned, so the splat flag is
    // constant here too.
    return build_vs(in, s.pos, s.normal, 0u, 0.0);
}

struct Skinned {
    pos: vec3<f32>,
    normal: vec3<f32>,
};

/// The vertex deformed by its bone palette: `vs_skin`'s arithmetic, shared
/// with a `.flsl` that moves its vertices after skinning.
fn skin_vertex(in: VsIn) -> Skinned {
    let entry = skin_meta[min(u32(in.n0.w), arrayLength(&skin_meta) - 1u)];
    let sbase = entry.x;
    let pbase = entry.y;
    let idx = min(sbase + in.vid, arrayLength(&skin_joints) - 1u);
    let j = skin_joints[idx];
    let w = skin_weights[min(sbase + in.vid, arrayLength(&skin_weights) - 1u)];
    let wsum = w.x + w.y + w.z + w.w;
    var m = skin_palette[min(pbase, arrayLength(&skin_palette) - 1u)];
    if (wsum > 1e-4) {
        let n = arrayLength(&skin_palette) - 1u;
        let inv = 1.0 / wsum;
        m = skin_palette[min(pbase + 1u + j.x, n)] * (w.x * inv)
          + skin_palette[min(pbase + 1u + j.y, n)] * (w.y * inv)
          + skin_palette[min(pbase + 1u + j.z, n)] * (w.z * inv)
          + skin_palette[min(pbase + 1u + j.w, n)] * (w.w * inv);
    }
    let p = (m * vec4<f32>(in.pos, 1.0)).xyz;
    let raw_n = mat3x3<f32>(m[0].xyz, m[1].xyz, m[2].xyz) * in.normal;
    let len = length(raw_n);
    // `normalize_or_zero`, matching the CPU path: a fully-collapsed bone would
    // otherwise produce a NaN normal and a black — or missing — triangle.
    let n = select(vec3<f32>(0.0), raw_n / len, len > 1e-6);
    return Skinned(p, n);
}

/// Everything after the vertex has its final object-space position and normal:
/// clip position, the material varyings, triplanar space and the vertex-paint
/// unpack. Shared by `vs` and `vs_skin` so a skinned mesh cannot shade
/// differently from an unskinned one.
// ---- Merged models: one instance, a material per slot ------------------------
// A model whose parts differ only in material numbers draws as one mesh and
// one instance (`n2.w` = -1, `SLOT_MARK`). Its extras index points at a slot
// table in `mat_ext` (`Raster::push_slot_table`): the base entry is slot 0's
// extras, then a header (the slot count and the first vertex of each slot
// after the first), then two entries per slot (its six material lanes, then
// its own extras index and unlit flag). A vertex's slot is how many slot
// starts its index has passed: indexed draws use base vertex 0, so
// `vertex_index` is the mesh's own vertex, as `vpaint` already relies on.

struct SlotLanes {
    color: vec4<f32>,
    emissive: vec4<f32>,
    specular: vec4<f32>,
    params: vec4<f32>,
    rim: vec4<f32>,
    tile: vec4<f32>,
    ext: u32,
    unlit: bool,
    // The layers of its six pictures in the model's texture arrays, packed
    // as `imeta.y/z` carries them (`g1_set_layers`): zero on a model drawn
    // through 2D textures.
    layers: vec2<u32>,
};

fn slot_of(t: u32, vid: u32) -> u32 {
    let last = arrayLength(&mat_ext) - 1u;
    let h = (t + 1u) * EXT_LANES;
    let k = u32(mat_ext[min(h, last)].x + 0.5);
    let b0 = mat_ext[min(h + 1u, last)];
    let b1 = mat_ext[min(h + 2u, last)];
    let v = f32(vid);
    var s = 0u;
    s += u32(k > 1u && v >= b0.x);
    s += u32(k > 2u && v >= b0.y);
    s += u32(k > 3u && v >= b0.z);
    s += u32(k > 4u && v >= b0.w);
    s += u32(k > 5u && v >= b1.x);
    s += u32(k > 6u && v >= b1.y);
    s += u32(k > 7u && v >= b1.z);
    return s;
}

fn slot_lanes(t: u32, s: u32) -> SlotLanes {
    let last = arrayLength(&mat_ext) - 1u;
    let r = (t + 2u + 2u * s) * EXT_LANES;
    let sm = mat_ext[min(r + 6u, last)];
    return SlotLanes(
        mat_ext[min(r, last)], mat_ext[min(r + 1u, last)], mat_ext[min(r + 2u, last)],
        mat_ext[min(r + 3u, last)], mat_ext[min(r + 4u, last)], mat_ext[min(r + 5u, last)],
        u32(sm.x + 0.5), sm.y > 0.5,
        layer_words(sm.zw, mat_ext[min(r + 7u, last)]),
    );
}

// A slot's six layers (base and normal in `bn`, the other four in `rmae`)
// packed eight bits each: `y` = base | normal | roughness | metallic, `z` =
// occlusion | emissive.
fn layer_words(bn: vec2<f32>, rmae: vec4<f32>) -> vec2<u32> {
    let l = vec4<u32>(vec4<f32>(bn, rmae.xy) + 0.5);
    let m = vec2<u32>(rmae.zw + 0.5);
    return vec2<u32>(l.x | (l.y << 8u) | (l.z << 16u) | (l.w << 24u), m.x | (m.y << 8u));
}

fn build_vs(in: VsIn, pos: vec3<f32>, normal: vec3<f32>, tbase_in: u32, tsplat_in: f32) -> VsOut {
    let model = mat4x4<f32>(in.m0, in.m1, in.m2, in.m3);
    let nmat = mat3x3<f32>(in.n0.xyz, in.n1.xyz, in.n2.xyz);
    var out: VsOut;

    // --- The surface extras, decoded ONCE, here. ---------------------------
    // `n1.w` packs `modulate_bit | (ext_index << 1)` on the same rule params.z
    // follows, and for the same reason: read off the attribute it is exact,
    // read off a varying it has been interpolated.
    let nw = u32(in.n1.w);
    let modul = (nw & 1u) != 0u;
    var ext_index = nw >> 1u;
    // The material lanes: the instance's own, or, on a merged model, this
    // vertex's slot with the instance's lanes laid over it as a node's Tint
    // lays them over any instance (they are white / none / ×1 unless tinted):
    // colour and alpha multiply, a rim or a glow with strength replaces, the
    // ambient multiplies. Every other instance keeps exactly what it had.
    var m_color = in.color;
    var m_emissive = in.emissive;
    var m_specular = in.specular;
    var m_params = in.params;
    var m_rim = in.rim;
    var m_tile = in.tile;
    var slot_unlit = false;
    var slot_layers = vec2<u32>(0u, 0u);
    let slotted = tsplat_in < -0.5;
    if (slotted) {
        let sl = slot_lanes(ext_index, slot_of(ext_index, in.vid));
        ext_index = sl.ext;
        m_color = vec4<f32>(sl.color.rgb * in.color.rgb, sl.color.a * in.color.a);
        m_emissive = select(sl.emissive, in.emissive, in.emissive.a > 0.0);
        m_specular = sl.specular;
        m_rim = vec4<f32>(select(sl.rim.rgb, in.rim.rgb, in.params.y > 0.0), sl.rim.w);
        m_params = vec4<f32>(sl.params.x, select(sl.params.y, in.params.y, in.params.y > 0.0), in.params.z, sl.params.w * in.params.w);
        m_tile = sl.tile;
        slot_unlit = sl.unlit;
        slot_layers = sl.layers;
    }
    let ext = ext_at(ext_index);
    // A terrain chunk's `n2.w` is 1 + its fine paint volume (0 none, k for
    // volume k − 1), which rides bits 24..30 above the extras index (that
    // came off an f32 lane, so it is under 2²³).
    let fine = select(0u, min(u32(round(tsplat_in)) - 1u, FINE_VOLUMES), tsplat_in > 0.5);
    out.imeta = vec4<u32>(ext_index | (fine << 24u) | select(0u, 0x80000000u, tsplat_in > 0.5), slot_layers.x, slot_layers.y, 0u);

    var view_pos = model * vec4<f32>(pos, 1.0);
    // SWAY — the game's wind bends the surface. Measured from the node's own
    // origin in metres, as the square of the height, so a stem stays rooted
    // and its tip swings; a little flutter along the mesh keeps a field from
    // moving as one sheet. Every pass that draws the surface (the depth
    // prepass, the sun's shadow map) runs this same function, so the bent
    // surface is the one that is depth-tested and shadowed.
    if (ext.sway > 0.0) {
        let wind = g.time.yzw;
        let up = normalize(in.m1.xyz);
        let h = max(dot(view_pos.xyz - in.m3.xyz, up), 0.0);
        let flutter = 1.0 + 0.25 * sin(g.time.x * 2.7 + dot(pos, vec3<f32>(1.7, 2.3, 1.1)) * 3.0);
        let bend = wind * (0.1 * ext.sway * h * h * flutter);
        // No push along the stem: a bent blade is no taller than a still one.
        view_pos = vec4<f32>(view_pos.xyz + bend - up * dot(bend, up), 1.0);
    }
    var clip = g.view_proj * view_pos;

    // RETRO — vertex jitter. The PS1 had no fractional vertex coordinates: it
    // snapped to a screen grid, and geometry near the camera wobbled between
    // grid cells as it moved. `jitter` is that grid's steps across the viewport.
    //
    // Snapping in NDC and scaling back by w keeps the perspective divide honest.
    // A vertex at or behind the eye plane (w ≈ 0) is left alone — dividing there
    // sends it to infinity, which shows up as a triangle stretched across the
    // whole screen rather than as a subtle wobble.
    if (ext.jitter > 0.0 && abs(clip.w) > 1e-4) {
        let ndc = clip.xy / clip.w;
        clip = vec4<f32>(round(ndc * ext.jitter) / ext.jitter * clip.w, clip.z, clip.w);
    }
    out.clip = clip;
    out.uv = in.uv;
    out.uv_affine = in.uv;
    out.normal = normalize(nmat * normal);
    out.color = m_color;
    out.view_pos = view_pos.xyz;
    out.emissive = m_emissive;
    out.specular = m_specular;
    out.rim = m_rim;
    out.tile = m_tile;
    // Triplanar space is SCALE-AWARE object-local: multiply the mesh-local
    // position by the model's per-axis scale so texture density stays in
    // WORLD units. Without this, a unit cube stretched to a 48-unit wall
    // spreads ONE tile across the whole wall (Triplanar `scale` reads as
    // "world units per tile"). Terrain chunks bake at scale 1, so their
    // splat path (which shares lpos) is unchanged.
    let mscale = vec3<f32>(length(in.m0.xyz), length(in.m1.xyz), length(in.m2.xyz));
    out.lpos = pos * mscale;
    out.lnorm = normal;

    // --- Vertex paint: unpack params.z, and let the packing DIE HERE. -------------
    // params.z arrives packed as `unlit_bit | (paint_base << 1)`. Two reasons the
    // decode belongs in the vertex shader and nowhere else:
    //   1. fs tests `params.z > 0.5` as a THRESHOLD, so a packed value there would
    //      make every painted node render unlit. We re-emit a clean 0/1 below.
    //   2. `in.params` is read here straight off the INSTANCE ATTRIBUTE — exact.
    //      `VsOut.params` is perspective-interpolated, and interpolating a ~16.7M
    //      integer-as-float can land off-by-one and read another block's colors.
    //      Decoding pre-interpolation makes that impossible rather than unlikely.
    let pz = u32(in.params.z);
    let unlit = (pz & 1u) != 0u || slot_unlit;
    let pbase = pz >> 1u;                       // 0 = this instance has no paint
    out.params = vec4<f32>(m_params.x, m_params.y, select(0.0, 1.0, unlit), m_params.w);

    // `select` evaluates BOTH arms, so the index must be in bounds even when unpainted
    // (pbase = 0, vid unbounded). Clamp rather than lean on driver robustness.
    let idx = min(pbase + in.vid, arrayLength(&vpaint) - 1u);
    let raw = unpack4x8unorm(vpaint[idx]);
    // MODULATE 2× (n1.w flag): brush paint is LIGHT, not just shadow. The multiply in `fs`
    // can only ever darken (white = ×1 = no effect), so "paint white" did nothing — the
    // exact complaint. Doubling the paint here makes mid-grey (0.5) the neutral point:
    // below grey darkens, above grey brightens up to 2×, so an artist paints baked light
    // and shadow in one stroke. Imported glTF COLOR_0 keeps the plain multiply (flag off),
    // because the glTF spec defines COLOR_0 as a linear ×1 multiply and doubling it would
    // silently over-brighten every imported vertex-coloured mesh. Alpha is never doubled —
    // it stays opacity.
    let prgb = select(raw.rgb, raw.rgb * 2.0, modul);
    var vc = select(vec4<f32>(1.0), vec4<f32>(prgb, raw.a), pbase != 0u);

    // Terrain chunk color rides the SAME varying from its own store (n0.w, no packing —
    // the lane is not shared with anything). An instance never has both bases, so the
    // order of these two only decides which wins in a case that cannot arise.
    let tbase = tbase_in;
    // A slot in the shared geometry arena (`geom_arena.rs`) has its indices
    // offset by its first vertex there, so `vid` counts from the page, not
    // the chunk. The word before every colour block holds that first vertex
    // (0 for a mesh with buffers of its own), and the block is read from its
    // own first vertex all the same. Unsigned arithmetic wraps, and the
    // index is clamped: an uncoloured instance (tbase 0) reads a word it
    // never uses.
    let tlast = arrayLength(&tpaint) - 1u;
    let tfirst = tpaint[min(max(tbase, 1u) - 1u, tlast)];
    let tidx = min(tbase + in.vid - tfirst, tlast);
    out.vcolor = select(vc, unpack4x8unorm(tpaint[tidx]), tbase != 0u);
    // A vertex of a triangle where three materials meet: its edge lane points
    // at the triangle's three words in the same store and says which corner
    // it is (`split_junctions`). The words go to every pixel of the triangle
    // unchanged, and the lane becomes the pixel's place in the triangle.
    if (tbase != 0u && in.uv.y < -0.5) {
        let corner = u32(round(-in.uv.y)) - 1u;
        let at = u32(max(i32(tidx) + i32(round(in.uv.x)), 0));
        let last = arrayLength(&tpaint) - 1u;
        out.imeta = vec4<u32>(out.imeta.x, tpaint[min(at, last)], tpaint[min(at + 1u, last)], tpaint[min(at + 2u, last)]);
        out.uv = vec2<f32>(select(0.0, 1.0, corner == 0u), select(0.0, 1.0, corner == 1u));
    }

    // RETRO — per-vertex (Gouraud) lighting. Only the group(0) globals are
    // vertex-visible, so this is the key light + the placeable point lights and
    // nothing else: no shadow march, no SDF AO. See `VsOut.vlit`.
    out.vlit = vec3<f32>(0.0);
    if (ext_has(ext, EXT_VERTEX_LIT)) {
        let n = out.normal;
        let ndl = max(dot(n, g.light_dir.xyz), 0.0);
        out.vlit = g.light_color.rgb * ndl + point_diffuse(view_pos.xyz, n);
    }
    return out;
}

// ---- Surface maps -----------------------------------------------------------

// The UVs this material actually samples with: affine (no perspective divide) on
// a retro surface, perspective-correct everywhere else.
fn surface_uv(in: VsOut) -> vec2<f32> {
    let ext = ext_at(imeta_ext(in));
    return select(in.uv, in.uv_affine, ext_has(ext, EXT_AFFINE_UV));
}

// A tangent frame built from SCREEN-SPACE DERIVATIVES rather than from a stored
// tangent attribute.
//
// This is a deliberate choice, not a shortcut. The raster vertex stream is FULL
// at 16 attributes, so there is no room for a tangent — but more to the point,
// most of what this engine draws could never carry one: SDF terrain is extracted
// by surface nets every time it is sculpted, primitives and Model-tool meshes are
// generated, tilemaps are built per frame. A per-pixel frame works on all of them
// and on skinned characters too, because it reads the position AFTER skinning.
//
// The frame is re-orthogonalised against the interpolated normal, so the smooth
// shading normal still wins and only the tangent DIRECTION comes from the
// derivatives. `p` is camera-relative position; `n` the (already flipped)
// shading normal.
fn tangent_frame(p: vec3<f32>, n: vec3<f32>, uv: vec2<f32>) -> mat3x3<f32> {
    let dp1 = dpdx(p);
    let duv1 = dpdx(uv);
    // NEGATED, both of them, and that is the whole difference between a normal
    // map that reads as bumps and one that reads as dents.
    //
    // The standard cotangent-frame derivation assumes screen +y points UP (the
    // OpenGL convention it was written for). Here it points DOWN — the same fact
    // ssao.wgsl relies on when it says `ddy × ddx` faces the camera. Under a
    // downward y, `dpdy` of both position and UV come back with the opposite
    // sign, which negates T and B together: every tangent-space normal ends up
    // tilted the wrong way in BOTH axes. Nothing looks broken — the surface is
    // lit, the highlight moves — it is just inside out, and the `pbr_probe`
    // caught it as "the half tilted toward the light is the DARK one".
    //
    // Taking the derivative with respect to an upward y is one negation each and
    // leaves the rest of the formula exactly as published.
    let dp2 = -dpdy(p);
    let duv2 = -dpdy(uv);
    let dp2perp = cross(dp2, n);
    let dp1perp = cross(n, dp1);
    var t = dp2perp * duv1.x + dp1perp * duv2.x;
    var b = dp2perp * duv1.y + dp1perp * duv2.y;
    // A face with no UV variation (an untextured primitive, a degenerate island)
    // gives a zero tangent — normalizing that is a NaN and a black triangle. Fall
    // back to any frame perpendicular to n: with a flat normal map bound it
    // produces the geometric normal either way, so the fallback is invisible.
    let len2 = max(dot(t, t), dot(b, b));
    if (len2 < 1e-20) {
        let up = select(vec3<f32>(0.0, 1.0, 0.0), vec3<f32>(1.0, 0.0, 0.0), abs(n.y) > 0.9);
        t = normalize(cross(up, n));
        b = cross(n, t);
        return mat3x3<f32>(t, b, n);
    }
    let inv = inverseSqrt(len2);
    return mat3x3<f32>(t * inv, b * inv, n);
}

// The UVs the four SURFACE MAPS sample with: `surface_uv` put through the same
// UV-tiling transform the base colour takes, so a tiled brick wall's normal map
// tiles WITH its albedo instead of stretching once across the whole surface.
//
// Triplanar (mode 2) is the exception: the maps fall back to plain mesh UVs,
// because a triplanar normal map has to be projected and re-oriented per axis —
// its own piece of work, not a line here.
fn map_uv(in: VsOut) -> vec2<f32> {
    let uv0 = surface_uv(in);
    let flags = u32(in.rim.w + 0.5);
    if ((flags & 3u) == 1u) {
        let m = tile_flags_rotation(flags);
        return m * ((uv0 - 0.5) * in.tile.xy) + 0.5 + in.tile.zw;
    }
    return uv0;
}

// A UV-tiled material's hex tiling (`Tiling::Uv { antitile }`), worked out
// ONCE per pixel: the hexagons, the base colour's three taps, and the blend
// weights weighed on them. The surface maps then reuse the same taps and the
// same weights (`hex_map`, `hex_normal`), so a brick's normal map turns and
// shifts WITH its colour and every map's seams fall in one place.
//
// `on` is false (and nothing is sampled) for anything else: no tiling,
// triplanar (which hex-tiles inside `base_texel_hex`), or antitile 0. No early
// return, so the caller's control flow stays uniform after the call.
struct MatHex {
    on: bool,
    h: HexTaps,
    ww: vec3<f32>,
    gx: vec2<f32>,
    gy: vec2<f32>,
    base: vec4<f32>,
};

fn mat_hex(in: VsOut, uv0: vec2<f32>, duvdx: vec2<f32>, duvdy: vec2<f32>) -> MatHex {
    var o: MatHex;
    o.on = false;
    let flags = u32(in.rim.w + 0.5);
    let amount = tile_flags_antitile(flags);
    if ((flags & 3u) == 1u && amount > 0.0) {
        let m = tile_flags_rotation(flags);
        let uv = m * ((uv0 - 0.5) * in.tile.xy) + 0.5 + in.tile.zw;
        o.gx = m * (duvdx * in.tile.xy);
        o.gy = m * (duvdy * in.tile.xy);
        o.h = hex_taps(uv, amount);
        let c1 = g1_grad(0u, o.h.uv1, o.h.r1 * o.gx, o.h.r1 * o.gy);
        let c2 = g1_grad(0u, o.h.uv2, o.h.r2 * o.gx, o.h.r2 * o.gy);
        let c3 = g1_grad(0u, o.h.uv3, o.h.r3 * o.gx, o.h.r3 * o.gy);
        o.ww = hex_weights(c1, c2, c3, o.h.w);
        o.base = c1 * o.ww.x + c2 * o.ww.y + c3 * o.ww.z;
        o.on = true;
    }
    return o;
}

// A surface map read through `mh`'s taps and weights.
fn hex_map(k: u32, mh: MatHex) -> vec4<f32> {
    let c1 = g1_grad(k, mh.h.uv1, mh.h.r1 * mh.gx, mh.h.r1 * mh.gy);
    let c2 = g1_grad(k, mh.h.uv2, mh.h.r2 * mh.gx, mh.h.r2 * mh.gy);
    let c3 = g1_grad(k, mh.h.uv3, mh.h.r3 * mh.gx, mh.h.r3 * mh.gy);
    return c1 * mh.ww.x + c2 * mh.ww.y + c3 * mh.ww.z;
}

// The normal map read through `mh`, decoded to -1..1 as `mapped_normal` takes
// it. A hexagon that shows its tile turned by `a` shows the tile's bumps
// turned by `a` too, so each tap's tilt is turned back by `a` into the
// surface's own UV axes before the three blend. That turn is made in the
// frame where +y is +v; `green` is the map's handedness (`mapped_normal`'s
// sign of strength), undone around the turn and put back after it.
fn hex_normal(mh: MatHex, green: f32) -> vec3<f32> {
    let f = vec2<f32>(1.0, green);
    var s1 = g1_grad(1u, mh.h.uv1, mh.h.r1 * mh.gx, mh.h.r1 * mh.gy).xyz * 2.0 - 1.0;
    var s2 = g1_grad(1u, mh.h.uv2, mh.h.r2 * mh.gx, mh.h.r2 * mh.gy).xyz * 2.0 - 1.0;
    var s3 = g1_grad(1u, mh.h.uv3, mh.h.r3 * mh.gx, mh.h.r3 * mh.gy).xyz * 2.0 - 1.0;
    s1 = vec3<f32>(f * (transpose(mh.h.r1) * (f * s1.xy)), s1.z);
    s2 = vec3<f32>(f * (transpose(mh.h.r2) * (f * s2.xy)), s2.z);
    s3 = vec3<f32>(f * (transpose(mh.h.r3) * (f * s3.xy)), s3.z);
    return s1 * mh.ww.x + s2 * mh.ww.y + s3 * mh.ww.z;
}

// The base texture with explicit gradients, hex-tiled at `amount`: the
// triplanar projections' version of `mat_hex` (each projection blends on its
// own taps, as the terrain palette does).
fn tex_hex(uv: vec2<f32>, dx: vec2<f32>, dy: vec2<f32>, amount: f32) -> vec4<f32> {
    let h = hex_taps(uv, amount);
    let c1 = g1_grad(0u, h.uv1, h.r1 * dx, h.r1 * dy);
    let c2 = g1_grad(0u, h.uv2, h.r2 * dx, h.r2 * dy);
    let c3 = g1_grad(0u, h.uv3, h.r3 * dx, h.r3 * dy);
    return hex_blend(c1, c2, c3, h.w);
}

// The shading normal after the normal map. `strength` scales the tilt; NEGATIVE
// flips the green channel, which is the one-knob fix for a map authored in the
// other handedness (the difference that makes every dent read as a bump).
//
// `s` is the map's texel decoded to -1..1: `textureSample(normal_tex, ..) * 2 - 1`,
// or `hex_normal` for a hex-tiled material.
fn mapped_normal(in: VsOut, n: vec3<f32>, uv: vec2<f32>, strength: f32, s: vec3<f32>) -> vec3<f32> {
    // A flat map is exactly (0, 0, 1) and this whole function is then the
    // identity — which is why an unmapped material needs no branch anywhere.
    let tilt = vec2<f32>(s.x, s.y * sign(strength)) * abs(strength);
    let tn = normalize(vec3<f32>(tilt, max(s.z, 1e-3)));
    let tbn = tangent_frame(in.view_pos, n, uv);
    return normalize(tbn * tn);
}

// ---- Metal-rough (Cook-Torrance GGX) ---------------------------------------
//
// The `Shading::Physical` half of the two lighting models. The other half stays
// exactly the Blinn-Phong it always was: this is an alternative, not a
// replacement, because a stylised surface wants a highlight set by hand and a
// realistic one wants a highlight that falls out of a measured roughness.

fn d_ggx(ndh: f32, a: f32) -> f32 {
    let a2 = a * a;
    let d = ndh * ndh * (a2 - 1.0) + 1.0;
    return a2 / max(3.14159265 * d * d, 1e-7);
}

// Smith height-correlated visibility (the G term already divided by 4·NdV·NdL).
fn v_smith(ndv: f32, ndl: f32, a: f32) -> f32 {
    let a2 = a * a;
    let gv = ndl * sqrt(ndv * ndv * (1.0 - a2) + a2);
    let gl = ndv * sqrt(ndl * ndl * (1.0 - a2) + a2);
    return 0.5 / max(gv + gl, 1e-7);
}

fn f_schlick(f0: vec3<f32>, vdh: f32) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0) - f0) * pow(clamp(1.0 - vdh, 0.0, 1.0), 5.0);
}

// One light's contribution: `.xyz` = the specular lobe, `.w` = the diffuse
// weight the caller multiplies by albedo. Split that way so the caller can keep
// applying AO and vertex paint to the diffuse half only.
fn ggx_light(n: vec3<f32>, v: vec3<f32>, l: vec3<f32>, f0: vec3<f32>, rough: f32) -> vec4<f32> {
    let ndl = max(dot(n, l), 0.0);
    if (ndl <= 0.0) {
        return vec4<f32>(0.0);
    }
    let h = normalize(l + v);
    let ndv = max(dot(n, v), 1e-4);
    let ndh = max(dot(n, h), 0.0);
    let vdh = max(dot(v, h), 0.0);
    // Perceptual roughness squared — the mapping that makes a 0..1 slider feel
    // linear. Floored so a mirror still has a highlight with an area, instead of
    // a single blindingly bright pixel that aliases into sparkle.
    let a = max(rough * rough, 1e-3);
    let f = f_schlick(f0, vdh);
    let spec = f * (d_ggx(ndh, a) * v_smith(ndv, ndl, a) * ndl);
    // Energy conservation: whatever the surface reflects specularly cannot also
    // come back diffusely. This is what stops "add a highlight" from also
    // meaning "make the surface brighter overall".
    let kd = (1.0 - max(max(f.r, f.g), f.b));
    return vec4<f32>(spec, kd * ndl * physical_diffuse_scale());
}

// What a Physical surface's diffuse is multiplied by: 1/π, a strict Lambert
// term against a sun given as radiance, as before the project setting; or 1
// (`g.debug.y`), so the sun's colour means the light falling on the surface
// and a Physical surface's lit side matches a Classic one's.
fn physical_diffuse_scale() -> f32 {
    return select(0.3183098862, 1.0, g.debug.y > 0.5);
}

/// The key light(s) under the metal-rough model — the GGX twin of field.wgsl's
/// `key_light`, and deliberately its mirror image: the same star loop, the same
/// `star_shadow` / `sun_shadow` calls in the same places, so a Physical surface
/// receives EXACTLY the shadows a Classic one does and the two models can only
/// differ in the BRDF. It lives here rather than in field.wgsl because the
/// raymarch pass includes field.wgsl too and has no `ggx_light`.
fn key_light_ggx(p: vec3<f32>, n: vec3<f32>, v: vec3<f32>, f0: vec3<f32>, rough: f32, pix: vec2<u32>) -> KeyLight {
    var out: KeyLight;
    out.diffuse = vec3<f32>(0.0);
    out.spec = vec3<f32>(0.0);
    if (G.gi_meta.y > 0.5) {
        return out; // "show only the bounce" — see key_light() in field.wgsl
    }
    // **A key light that emits nothing still cast a shadow.** The march below is
    // gated on the BRDF, which is geometry and is nonzero almost everywhere, so
    // an interior with the sun turned down to zero — every indoor scene — paid
    // for a 64-step shadow trace per pixel and multiplied the result by black.
    // Intensity is already folded into `light_color`, so this one test is the
    // whole saving.
    let ns = u32(G.star_meta.x);
    if (ns == 0u && dot(G.light_color.rgb, G.light_color.rgb) <= 1e-8) {
        return out;
    }
    if (ns == 0u) {
        let l = sun_dir_at(p);
        let r = ggx_light(n, v, l, f0, rough);
        var sh = vec3<f32>(1.0);
        if (r.w > 0.0 || dot(r.xyz, r.xyz) > 0.0) {
            sh = sun_shadow(p, n, pix);
        }
        out.diffuse = G.light_color.rgb * r.w * sh;
        out.spec = G.light_color.rgb * r.xyz * sh;
        return out;
    }
    // One star: straight-line code, as `key_light` does (see there).
    if (ns == 1u) {
        let l = star_dir_at(0u, p);
        let scol = star_col_at(0u, p);
        let r = ggx_light(n, v, l, f0, rough);
        var sh = vec3<f32>(1.0);
        if (r.w > 0.0 || dot(r.xyz, r.xyz) > 0.0) {
            sh = star_shadow(0u, p, n, pix);
        }
        out.diffuse = scol * r.w * sh;
        out.spec = scol * r.xyz * sh;
        return out;
    }
    for (var i = 0u; i < min(ns, 4u); i++) {
        let l = star_dir_at(i, p);
        let scol = star_col_at(i, p);
        let r = ggx_light(n, v, l, f0, rough);
        var sh = vec3<f32>(1.0);
        if (r.w > 0.0 || dot(r.xyz, r.xyz) > 0.0) {
            sh = star_shadow(i, p, n, pix);
        }
        out.diffuse += scol * r.w * sh;
        out.spec += scol * r.xyz * sh;
    }
    return out;
}

/// The placeable point lights under the metal-rough model — the GGX twin of
/// [`point_diffuse`]. Same lights, same smooth falloff to zero at range; the
/// difference is that the highlight now comes from the roughness rather than
/// from a hand-set exponent. Returned split so the caller multiplies only the
/// diffuse half by albedo.
fn point_ggx(pos_rel: vec3<f32>, n: vec3<f32>, v: vec3<f32>, f0: vec3<f32>, rough: f32, pix: vec2<u32>) -> KeyLight {
    var out: KeyLight;
    out.diffuse = vec3<f32>(0.0);
    out.spec = vec3<f32>(0.0);
    if (G.gi_meta.y > 0.5) {
        return out; // "show only the bounce" — see key_light() in field.wgsl
    }
    let count = min(u32(g.point_count.x), 16u);
    for (var i = 0u; i < count; i = i + 1u) {
        let lp = g.point_pos[i];
        if (lamp_out_of_reach(g.point_shape[i], lp.xyz - pos_rel, lp.w)) { continue; }
        let a = area_terms(g.point_shape[i], g.point_rot[i], g.point_cone[i], lp.xyz - pos_rel, n, v);
        let x = clamp(1.0 - a.dist / max(lp.w, 0.0001), 0.0, 1.0);
        // The cone rides the SAME factor the range falloff does, so it dims the
        // diffuse and the highlight together. A spot whose highlight stayed
        // outside its own cone would be the tell that this was bolted on.
        let atten = x * x * a.atten;
        if (atten <= 0.0) { continue; }
        // A wide emitter smears its own highlight: the lobe is widened by how
        // big the light looks from here, and re-normalised so growing a light
        // spreads its highlight rather than adding energy to it.
        let wide = clamp(rough + a.spread * 0.5, 0.0, 1.0);
        let norm = (rough * rough + 1e-4) / (wide * wide + 1e-4);
        let r = ggx_light(n, v, a.l, f0, wide);
        let col = g.point_color[i].rgb * atten;
        // The DIFFUSE takes the area response (`a.ndl`), not the representative
        // point's cosine — the representative point exists for the highlight and
        // is in the wrong place for anything else. What it must NOT drop is
        // `ggx_light`'s Fresnel energy split: whatever a surface reflects
        // specularly cannot also come back diffusely, and without it a metal
        // grows a Lambertian term it is not supposed to have.
        let fr = f_schlick(f0, max(dot(n, v), 1e-4));
        let kd = 1.0 - max(max(fr.r, fr.g), fr.b);
        // Local shadows. One factor over BOTH halves: a lamp behind a wall
        // stops lighting a surface and stops putting a highlight on it, and
        // shadowing only the diffuse leaves a floating specular dot in the
        // dark — the giveaway that a shadow is being faked.
        let sh = point_vis(pos_rel, n, i, pix);
        out.diffuse += col * (kd * a.ndl * physical_diffuse_scale()) * sh;
        out.spec += col * r.xyz * min(norm, 1.0) * sh;
    }
    return out;
}

// Triplanar-sample one terrain palette layer at object-space position `p`, blended by the
// object normal. Explicit-gradient sampling (`dpx`/`dpy` = dpdx/dpdy of `p`, computed by
// the caller BEFORE any branching) so this is legal inside data-dependent loops — the
// weight-blended splat below samples a variable number of slots per fragment. `slot` is
// the 0-based palette layer; per-slot nearest filtering comes from the slot store.
// What the slots a terrain fragment blends say about its surface, summed by
// their weights as `terrain_splat` reads them: the normal in the terrain's
// own space, the maps' occlusion, roughness, metalness and height, and the
// material values each slot shades with (its own Material's, or the
// terrain's). Zero at the start of every fragment; `TS_ANY` is set only when
// a blended slot has a map or a Material of its own, so a palette with
// neither leaves the surface exactly as it was.
var<private> TS_N: vec3<f32>;
var<private> TS_ORM: vec4<f32>;
var<private> TS_W: f32;
var<private> TS_ANY: bool;
// Roughness, metalness, occlusion (its strength applied), physical (0 or 1).
var<private> TS_PBR: vec4<f32>;
// Emissive rgb (strength applied), and how much of the slot is unlit.
var<private> TS_EMIT: vec4<f32>;
// Classic specular rgb (strength applied), shininess.
var<private> TS_SPEC: vec4<f32>;
// Rim rgb (strength applied), ambient multiplier.
var<private> TS_RIM: vec4<f32>;
// The terrain Material's own values in the same lanes, which a slot without
// a Material of its own shades with. `fs` sets them before the splat.
var<private> TSB_PBR: vec4<f32>;
var<private> TSB_SPEC: vec4<f32>;
var<private> TSB_RIM: vec4<f32>;

const SLOT_SHADING_PHYSICAL: u32 = 16u;
const SLOT_UNLIT: u32 = 32u;
const SLOT_OWN_MATERIAL: u32 = 64u;

// One slot's material values at weight `wt`, `orm` its maps' occlusion,
// roughness and metalness (1, 1, 1 without). A slot with a Material of its own
// shades with that Material's values; one without, with the terrain's, the
// slot's multipliers (1 unless set) on them.
fn slot_knobs(rec: TerrainSlot, orm: vec4<f32>, wt: f32) {
    let own = (rec.flags.x & SLOT_OWN_MATERIAL) != 0u;
    let rough = select(TSB_PBR.x * rec.pbr.x, rec.pbr.x, own) * orm.g;
    let metal = select(TSB_PBR.y * rec.pbr.y, rec.pbr.y, own) * orm.b;
    let ostr = clamp(select(TSB_PBR.z * rec.pbr.w, rec.pbr.w, own), 0.0, 1.0);
    let phys = select(TSB_PBR.w, select(0.0, 1.0, (rec.flags.x & SLOT_SHADING_PHYSICAL) != 0u), own);
    TS_PBR += vec4<f32>(rough, metal, mix(1.0, orm.r, ostr), phys) * wt;
    let unlit = select(0.0, 1.0, own && (rec.flags.x & SLOT_UNLIT) != 0u);
    TS_EMIT += vec4<f32>(rec.emissive.rgb * rec.emissive.w, unlit) * wt;
    TS_SPEC += select(TSB_SPEC, vec4<f32>(rec.specular.rgb * max(rec.specular.w, 0.0), rec.classic.x), own) * wt;
    TS_RIM += select(TSB_RIM, vec4<f32>(rec.rim_wet.rgb * rec.classic.y, rec.classic.z), own) * wt;
}

// An untextured stretch of ground, at weight `wt`: the surface's own normal
// and the terrain's own material values.
fn terrain_surface_plain(n: vec3<f32>, wt: f32) {
    TS_N += normalize(n) * wt;
    TS_ORM += vec4<f32>(1.0, 1.0, 1.0, 0.5) * wt;
    TS_W += wt;
    TS_PBR += vec4<f32>(TSB_PBR.x, TSB_PBR.y, 1.0, TSB_PBR.w) * wt;
    TS_SPEC += TSB_SPEC * wt;
    TS_RIM += TSB_RIM * wt;
}

// A normal-map texel as a tangent-space normal in the frame where +y runs
// along +v. The map is OpenGL's (+Y up the picture), and the picture's up is
// toward smaller v.
fn pal_tangent(s: vec4<f32>) -> vec3<f32> {
    let t = s.xyz * 2.0 - 1.0;
    return vec3<f32>(t.x, -t.y, t.z);
}

// One triplanar projection of a slot with surface maps: its colour, the
// tangent-space normal and the ORM-and-height. Hex-tiled, every map is read
// through the colour's taps and blended with the colour's weights, so the
// seams of all three fall in one place, and each tap's normal is turned back
// by the turn its texture was given.
struct PalSurface {
    col: vec3<f32>,
    n: vec3<f32>,
    orm: vec4<f32>,
};

// One read of the palette array, through the binding a pixel-art slot
// reads (nearest, its own copy of the image for OpenGL's one image, one
// sampler rule) or the smooth one. Every map of a slot reads the way its
// colour does, so a pixel-art slot's bumps are as crisp as its pixels.
fn pal_read(nearest: bool, uv: vec2<f32>, layer: i32, dx: vec2<f32>, dy: vec2<f32>) -> vec4<f32> {
    if (nearest) {
        return textureSampleGrad(terrain_pal_nearest, terrain_pal_samp_nearest, uv, layer, dx, dy);
    }
    return textureSampleGrad(terrain_pal, terrain_pal_samp, uv, layer, dx, dy);
}

fn pal_surface(uv: vec2<f32>, layer: i32, nl: i32, ol: i32, dx: vec2<f32>, dy: vec2<f32>, amount: f32, has_n: bool, has_o: bool, nearest: bool, lean: vec2<f32>) -> PalSurface {
    var out: PalSurface;
    out.n = vec3<f32>(0.0, 0.0, 1.0);
    out.orm = vec4<f32>(1.0, 1.0, 1.0, 0.5);
    // The palette's own array carries the surface maps past its colours, at
    // the layers the slot store names (`nl` normal, `ol` ORM and height),
    // stored so the array's sRGB decode gives back the map's own values.
    if (amount <= 0.0) {
        out.col = pal_read(nearest, uv, layer, dx, dy).rgb;
        if (has_n) {
            out.n = pal_tangent(pal_read(nearest, uv, nl, dx, dy));
        }
        if (has_o) {
            out.orm = pal_read(nearest, uv, ol, dx, dy);
        }
        return out;
    }
    let h = hex_taps(uv, clamp(amount, 0.0, 1.0));
    let c1 = pal_read(nearest, h.uv1, layer, h.r1 * dx, h.r1 * dy);
    let c2 = pal_read(nearest, h.uv2, layer, h.r2 * dx, h.r2 * dy);
    let c3 = pal_read(nearest, h.uv3, layer, h.r3 * dx, h.r3 * dy);
    let ww = hex_weights(c1, c2, c3, h.w);
    out.col = (c1 * ww.x + c2 * ww.y + c3 * ww.z).rgb;
    if (has_n) {
        let s1 = pal_tangent(pal_read(nearest, h.uv1, nl, h.r1 * dx, h.r1 * dy));
        let s2 = pal_tangent(pal_read(nearest, h.uv2, nl, h.r2 * dx, h.r2 * dy));
        let s3 = pal_tangent(pal_read(nearest, h.uv3, nl, h.r3 * dx, h.r3 * dy));
        // Only the bumps turn back: a map's mean lean (`lean`, measured at
        // load) turned with them would point a different way in every
        // hexagon, a honeycomb under a low sun. Kept, it leans every hexagon
        // alike, as the map does without anti-tiling.
        out.n = vec3<f32>(transpose(h.r1) * (s1.xy - lean) + lean, s1.z) * ww.x
            + vec3<f32>(transpose(h.r2) * (s2.xy - lean) + lean, s2.z) * ww.y
            + vec3<f32>(transpose(h.r3) * (s3.xy - lean) + lean, s3.z) * ww.z;
    }
    if (has_o) {
        let o1 = pal_read(nearest, h.uv1, ol, h.r1 * dx, h.r1 * dy);
        let o2 = pal_read(nearest, h.uv2, ol, h.r2 * dx, h.r2 * dy);
        let o3 = pal_read(nearest, h.uv3, ol, h.r3 * dx, h.r3 * dy);
        out.orm = o1 * ww.x + o2 * ww.y + o3 * ww.z;
    }
    return out;
}

// Triplanar-sample one terrain palette layer at object-space position `p`, blended by the
// object normal. Explicit-gradient sampling (`dpx`/`dpy` = dpdx/dpdy of `p`, computed by
// the caller BEFORE any branching) so this is legal inside data-dependent loops — the
// weight-blended splat below samples a variable number of slots per fragment. `slot` is
// the 0-based palette layer; per-slot nearest filtering comes from the slot store.
// `wt` is the slot's share of the fragment: its surface maps (or the plain
// surface, without any) go into `TS_*` at that weight.
fn terrain_triplanar(slot: i32, p: vec3<f32>, n: vec3<f32>, dpx_in: vec3<f32>, dpy_in: vec3<f32>, wt: f32) -> vec3<f32> {
    let scale = g.terrain_mask.y * terrain_slot_scale(slot);
    let an = abs(normalize(n)) + vec3<f32>(0.0001);
    let w = an / (an.x + an.y + an.z);
    let rec = slot_rec(slot);
    let nearest = slot >= 0 && (rec.flags.x & SLOT_NEAREST) != 0u;
    // Anti-tiling (palette `|antitile=`, `|macro=`): see `pal_sample` and
    // `terrain_macro` in field.wgsl. Both zero samples exactly as before.
    let tile = terrain_slot_tile(slot);
    let anti = tile.x;
    let mac = terrain_macro(slot, p);
    // A slot that reads its mips (`SmoothMipmaps`) samples by its footprint;
    // any other reads the full-size picture at every distance, as before the
    // palette had mips: a zero gradient is level 0.
    let mips = tile.w > 0.5;
    let dpx = select(vec3<f32>(0.0), dpx_in, mips);
    let dpy = select(vec3<f32>(0.0), dpy_in, mips);
    // The slot's surface maps (palette `|normal=`, `|orm=`), filtered as
    // its colour is: smooth, or nearest for pixel art. The normal is whiteout-blended
    // across the three projections: each tangent normal is added to the
    // surface normal's components in its plane.
    let has_n = slot >= 0 && rec.layers.y != SLOT_NONE;
    let has_o = slot >= 0 && rec.layers.z != SLOT_NONE;
    if (has_n || has_o) {
        let nl = i32(rec.layers.y);
        let ol = i32(rec.layers.z);
        let sx = pal_surface(p.zy * scale, slot, nl, ol, dpx.zy * scale, dpy.zy * scale, anti, has_n, has_o, nearest, rec.lean.xy);
        let sy = pal_surface(p.xz * scale, slot, nl, ol, dpx.xz * scale, dpy.xz * scale, anti, has_n, has_o, nearest, rec.lean.xy);
        let sz = pal_surface(p.xy * scale, slot, nl, ol, dpx.xy * scale, dpy.xy * scale, anti, has_n, has_o, nearest, rec.lean.xy);
        // The normal map's strength: the slot's Material's (a negative one
        // turns every bump into a dent), else as drawn.
        let k = rec.pbr.z;
        let nn = normalize(n);
        let tx = vec3<f32>(sx.n.xy * k + nn.zy, abs(sx.n.z) * nn.x);
        let ty = vec3<f32>(sy.n.xy * k + nn.xz, abs(sy.n.z) * nn.y);
        let tz = vec3<f32>(sz.n.xy * k + nn.xy, abs(sz.n.z) * nn.z);
        TS_N += normalize(tx.zyx * w.x + ty.xzy * w.y + tz.xyz * w.z) * wt;
        let orm = sx.orm * w.x + sy.orm * w.y + sz.orm * w.z;
        TS_ORM += orm * wt;
        TS_W += wt;
        slot_knobs(rec, orm, wt);
        TS_ANY = true;
        return (sx.col * w.x + sy.col * w.y + sz.col * w.z) * mac * rec.tint_scale.rgb;
    } else if (slot < 0) {
        terrain_surface_plain(n, wt);
    } else {
        TS_N += normalize(n) * wt;
        TS_ORM += vec4<f32>(1.0, 1.0, 1.0, 0.5) * wt;
        TS_W += wt;
        slot_knobs(rec, vec4<f32>(1.0), wt);
        if ((rec.flags.x & SLOT_OWN_MATERIAL) != 0u) {
            TS_ANY = true;
        }
    }
    let tint = select(vec3<f32>(1.0), rec.tint_scale.rgb, slot >= 0);
    if (nearest) {
        let nx = pal_sample(terrain_pal_nearest, terrain_pal_samp_nearest, p.zy * scale, slot, dpx.zy * scale, dpy.zy * scale, anti);
        let ny = pal_sample(terrain_pal_nearest, terrain_pal_samp_nearest, p.xz * scale, slot, dpx.xz * scale, dpy.xz * scale, anti);
        let nz = pal_sample(terrain_pal_nearest, terrain_pal_samp_nearest, p.xy * scale, slot, dpx.xy * scale, dpy.xy * scale, anti);
        return (nx * w.x + ny * w.y + nz * w.z) * mac * tint;
    }
    let lx = pal_sample(terrain_pal, terrain_pal_samp, p.zy * scale, slot, dpx.zy * scale, dpy.zy * scale, anti);
    let ly = pal_sample(terrain_pal, terrain_pal_samp, p.xz * scale, slot, dpx.xz * scale, dpy.xz * scale, anti);
    let lz = pal_sample(terrain_pal, terrain_pal_samp, p.xy * scale, slot, dpx.xy * scale, dpy.xy * scale, anti);
    return (lx * w.x + ly * w.y + lz * w.z) * mac * tint;
}

// The terrain's surface normal the slots' maps make, in the world: `nl` in
// the terrain's own space, turned by the rotation that takes its own frame
// (its normal and the way its position moves across the screen) to the
// world's (the same normal there and the same move of the view position).
// Exact for any turn of the terrain, and `geo` where the move is too small
// to tell.
fn terrain_world_normal(nl: vec3<f32>, lnorm: vec3<f32>, wnorm: vec3<f32>, dl: vec3<f32>, dw: vec3<f32>, geo: vec3<f32>) -> vec3<f32> {
    let a = normalize(lnorm);
    let b = normalize(wnorm);
    let ta = dl - a * dot(dl, a);
    let tb = dw - b * dot(dw, b);
    if (dot(ta, ta) < 1e-14 || dot(tb, tb) < 1e-14) {
        return geo;
    }
    let ua = normalize(ta);
    let ub = normalize(tb);
    let c = vec3<f32>(dot(nl, ua), dot(nl, cross(a, ua)), dot(nl, a));
    let w = normalize(ub * c.x + cross(b, ub) * c.y + b * c.z);
    // On the face the camera sees, as `geo` is.
    return select(w, -w, dot(geo, b) < 0.0);
}

// The terrain volume containing camera-relative `p` — like field.wgsl's
// `containing_volume`, but accepting kind 3 (meshed terrain, the raster's whole
// reason to ask) as well as kind 1. −1 = none (not resident / off the atlas).
fn splat_volume(p: vec3<f32>) -> i32 {
    var best = -1;
    var bd = 1e9;
    let vols = min(u32(G.params.w), 32u);
    for (var i = 0u; i < vols; i = i + 1u) {
        if (!vol_in_field(i)) { continue; }
        let q = abs(p - G.vol_center[i].xyz) - G.vol_half[i].xyz;
        if (max(q.x, max(q.y, q.z)) < 0.5) {
            let d = volume_d(i, p);
            if (d < bd) { bd = d; best = i32(i); }
        }
    }
    return best;
}

// The voxel's palette slot at integer atlas texel `c` (volume-local, clamped),
// read EXACTLY — textureLoad, no filtering, so a slot index can never come back
// fractional. 0 = untextured; 255 = the legacy "no slot" sentinel (reads as 0).
fn splat_slot_at(vi: u32, c: vec3<i32>) -> u32 {
    let dims = vec3<i32>(G.vol_dims[vi].xyz);
    let cc = clamp(c, vec3<i32>(0), dims - 1);
    let texel = vec3<i32>(G.vol_atlas[vi].xyz) + cc;
    let a = textureLoad(field_color_tex, texel, 0).a * 255.0;
    let slot = u32(round(a));
    return select(slot, 0u, slot > 254u);
}

// WEIGHT-BLENDED terrain splat: albedo (rgb) + glow weight (w).
//
// The old path crossfaded palette layers `floor(a)`↔`ceil(a)` of the INTERPOLATED
// vertex slot — correct only for adjacent slots; a slot-2↔slot-7 boundary swept
// through layers 3–6 ("two other textures transitioning between them"). Indices
// are identities, not quantities: never interpolate them. Instead, read the 8
// surrounding voxels' exact slots from the field's color atlas and blend each
// DISTINCT slot's triplanar sample by its trilinear weight — smooth transitions
// between ANY two slots, at any palette size. Fragments outside any resident
// volume (a skirt sliver, an evicted terrain) fall back to the old behavior.
// A slot's height at `p`, from the alpha of its ORM-and-height layer (its
// `|height=` map, or 0.5 where it has none), projected and anti-tiled as its
// colour is (`pal_surface`): the same hex taps and weights, so on an
// `|antitile=` slot the border weighs the stones that are drawn, not the
// picture they were tiled from.
fn terrain_height(slot: i32, p: vec3<f32>, n: vec3<f32>, dpx_in: vec3<f32>, dpy_in: vec3<f32>) -> f32 {
    let rec = slot_rec(slot);
    if (slot < 0 || rec.layers.z == SLOT_NONE) {
        return 0.5;
    }
    let scale = g.terrain_mask.y * terrain_slot_scale(slot);
    let an = abs(normalize(n)) + vec3<f32>(0.0001);
    let w = an / (an.x + an.y + an.z);
    let nearest = (rec.flags.x & SLOT_NEAREST) != 0u;
    let mips = (rec.flags.x & SLOT_MIPS) != 0u;
    let dpx = select(vec3<f32>(0.0), dpx_in, mips) * scale;
    let dpy = select(vec3<f32>(0.0), dpy_in, mips) * scale;
    let ol = i32(rec.layers.z);
    let anti = terrain_slot_tile(slot).x;
    let hx = pal_height(nearest, p.zy * scale, slot, ol, dpx.zy, dpy.zy, anti);
    let hy = pal_height(nearest, p.xz * scale, slot, ol, dpx.xz, dpy.xz, anti);
    let hz = pal_height(nearest, p.xy * scale, slot, ol, dpx.xy, dpy.xy, anti);
    return hx * w.x + hy * w.y + hz * w.z;
}

// The height `pal_surface` would give at `uv`: one read, or with anti-tiling
// the three hex taps weighed by the colour they draw (`hex_weights` reads the
// colour), so the height follows the picture on screen.
fn pal_height(nearest: bool, uv: vec2<f32>, layer: i32, ol: i32, dx: vec2<f32>, dy: vec2<f32>, amount: f32) -> f32 {
    if (amount <= 0.0) {
        return pal_read(nearest, uv, ol, dx, dy).a;
    }
    let h = hex_taps(uv, clamp(amount, 0.0, 1.0));
    let c1 = pal_read(nearest, h.uv1, layer, h.r1 * dx, h.r1 * dy);
    let c2 = pal_read(nearest, h.uv2, layer, h.r2 * dx, h.r2 * dy);
    let c3 = pal_read(nearest, h.uv3, layer, h.r3 * dx, h.r3 * dy);
    let ww = hex_weights(c1, c2, c3, h.w);
    let o1 = pal_read(nearest, h.uv1, ol, h.r1 * dx, h.r1 * dy).a;
    let o2 = pal_read(nearest, h.uv2, ol, h.r2 * dx, h.r2 * dy).a;
    let o3 = pal_read(nearest, h.uv3, ol, h.r3 * dx, h.r3 * dy).a;
    return o1 * ww.x + o2 * ww.y + o3 * ww.z;
}

// Height-aware blending: given `t`, how far a border has come from `lo` to
// `hi`, each slot pushes up by its height (centred on 0.5, times its
// contrast, plus its bias) times the pair's height blend `k`, and the higher
// one shows. `k` 0 is `t` as given. The sharper the larger `k`; `pixel` steps
// rather than fading.
fn terrain_height_t(lo: i32, hi: i32, t: f32, k: f32, pixel: bool, p: vec3<f32>, n: vec3<f32>, dpx: vec3<f32>, dpy: vec3<f32>) -> f32 {
    if (k <= 0.0) {
        return t;
    }
    let rl = slot_rec(lo);
    let rh = slot_rec(hi);
    let h_lo = (terrain_height(lo, p, n, dpx, dpy) - 0.5) * rl.tile.w + rl.blend.w;
    let h_hi = (terrain_height(hi, p, n, dpx, dpy) - 0.5) * rh.tile.w + rh.blend.w;
    let diff = (t + h_hi * k) - ((1.0 - t) + h_lo * k);
    if (pixel) {
        return step(0.0, diff);
    }
    let s = 0.5 * (1.0 - min(k, 1.0)) + 0.02;
    return smoothstep(-s, s, diff);
}

// The border between slots `lo` and `hi` (0-based) at a pixel the baked edge
// distance `d` reaches, `dd` its change across the pixel: how far it has come
// from `lo` to `hi`, 0 to 1. The slot with the wider blend decides the style,
// its roughness and wobble (equal widths: `lo`):
//  - soft (0): a fade the width `w` wide, broken up by world noise;
//  - sharp (1): one pixel wide, anti-aliased, wobbled by `wobble` metres of
//    noise `wobble size` across;
//  - pixel (2): on the slot's texel grid, stepped, a dither of up to `dither`
//    of the width breaking the line into texels.
// Then the two slots' heights, when the pair blends by height.
fn terrain_edge_t(lo: i32, hi: i32, d: f32, dd: vec2<f32>, w: f32, p: vec3<f32>, n: vec3<f32>, dpx: vec3<f32>, dpy: vec3<f32>) -> f32 {
    let rl = slot_rec(lo);
    let rh = slot_rec(hi);
    let rule = select(lo, hi, rh.blend.x > rl.blend.x);
    let r = slot_rec(rule);
    let style = r.flags.w;
    let k = max(rl.blend.z, rh.blend.z);
    var t = 0.0;
    if (style == 1u) {
        let ws = select(max(w, 0.05), r.border.y, r.border.y > 0.0);
        let wob = (vnoise(p / ws) - 0.5) * r.border.x;
        let e = max(abs(dd.x) + abs(dd.y), 1e-4);
        t = smoothstep(-e, e, d + wob);
    } else if (style == 2u) {
        // The texel the pixel is in, on the slot's own grid, and the edge's
        // distance there: what the whole texel shows.
        // The art's own texels a tile when the slot knows them (a pixel-art
        // picture is resized up into the palette's layer), else the layer's.
        let art = select(f32(textureDimensions(terrain_pal).x), r.classic.w, r.classic.w > 0.0);
        let texels = art * g.terrain_mask.y * terrain_slot_scale(rule);
        let pc = (floor(p * texels) + vec3<f32>(0.5)) / texels;
        // The distance's slope along the surface, from its change across the
        // pixel and the position's.
        let a11 = dot(dpx, dpx);
        let a12 = dot(dpx, dpy);
        let a22 = dot(dpy, dpy);
        let det = a11 * a22 - a12 * a12;
        var grad = vec3<f32>(0.0);
        if (abs(det) > 1e-12) {
            let a = (dd.x * a22 - dd.y * a12) / det;
            let b = (dd.y * a11 - dd.x * a12) / det;
            grad = dpx * a + dpy * b;
        }
        let dc = d + dot(grad, pc - p);
        let an = abs(n);
        var cell = vec2<f32>(pc.x, pc.y);
        if (an.x >= an.y && an.x >= an.z) {
            cell = pc.zy;
        } else if (an.y >= an.z) {
            cell = pc.xz;
        }
        let ci = vec2<i32>(floor(cell * texels));
        let dither = (bayer4(vec2<u32>(bitcast<u32>(ci.x), bitcast<u32>(ci.y))) - 0.5) * r.border.z * w;
        t = step(0.0, dc + dither);
    } else {
        let rough = clamp(max(rl.blend.y, rh.blend.y), 0.0, 1.0);
        // Two octaves of world noise on the scale of the width, so a wide
        // seam meanders widely and a narrow one in small steps.
        let q = p / max(w, 0.05);
        let nz = vnoise(q) * 0.65 + vnoise(q * 2.7 + vec3<f32>(17.0)) * 0.35 - 0.5;
        t = smoothstep(-0.5 * w, 0.5 * w, d + nz * rough * 1.5 * w);
    }
    return terrain_height_t(lo, hi, t, k, style == 2u, p, n, dpx, dpy);
}

// A slot's colour for the splat (before the tint), its knobs weighed in by
// `wt`: plain white for untextured ground (slot 0).
fn terrain_slot_color(slot: u32, p: vec3<f32>, n: vec3<f32>, dpx: vec3<f32>, dpy: vec3<f32>, wt: f32) -> vec3<f32> {
    if (slot == 0u || slot > 32u) {
        terrain_surface_plain(n, wt);
        return vec3<f32>(1.0);
    }
    return terrain_triplanar(i32(slot) - 1, p, n, dpx, dpy, wt) * 1.6;
}

// `n` bits of the 96 a junction triangle carries in `imeta.yzw`, from `at`.
fn junction_bits(in: VsOut, at: u32, n: u32) -> u32 {
    let words = array<u32, 3>(in.imeta.y, in.imeta.z, in.imeta.w);
    let w = at / 32u;
    let o = at % 32u;
    var v = words[w] >> o;
    if (o + n > 32u && w < 2u) {
        v = v | (words[w + 1u] << (32u - o));
    }
    return v & ((1u << n) - 1u);
}

// A junction distance: an f16 without its three lowest mantissa bits,
// decoded by hand (`unpack2x16float` is GLSL 4.20, past the GL floor), as
// the mesher's own test reads it. Only positive normals are ever written.
fn junction_half(q: u32) -> f32 {
    let h = q << 3u;
    let e = (h >> 10u) & 31u;
    if (e == 0u) {
        return 0.0;
    }
    return (1.0 + f32(h & 1023u) / 1024.0) * exp2(f32(e) - 15.0);
}

// A triangle where three materials meet (`VsOut.imeta`, `split_junctions`):
// its corners baked different pairs, so no one border is the triangle's.
// It carries its materials (up to three) and each corner's distance to
// each; interpolated (`in.uv` is where the pixel lies in the triangle,
// perspective-correct, `duvx`/`duvy` its change across the pixel) they give
// the pixel's distance to each material. The border of each two is drawn
// from the difference, as a triangle between that pair draws it from the
// distance it baked, and each material shows by how far it wins against
// both others. Two materials are exactly the pair's border; along an edge
// whose corners lie far from the third, that is what the triangle beyond
// draws, and the borders run through and meet inside.
fn terrain_junction(in: VsOut, dpx: vec3<f32>, dpy: vec3<f32>, duvx: vec2<f32>, duvy: vec2<f32>) -> vec4<f32> {
    let slots = array<u32, 3>(junction_bits(in, 0u, 6u), junction_bits(in, 6u, 6u), junction_bits(in, 12u, 6u));
    let n = select(2, 3, slots[2] != 0u);
    let b = array<f32, 3>(in.uv.x, in.uv.y, 1.0 - in.uv.x - in.uv.y);
    let bx = array<f32, 3>(duvx.x, duvx.y, -duvx.x - duvx.y);
    let by = array<f32, 3>(duvy.x, duvy.y, -duvy.x - duvy.y);
    // Each material's distance at the pixel, and its change across it.
    var dm = array<f32, 3>(0.0, 0.0, 0.0);
    var dmx = array<f32, 3>(0.0, 0.0, 0.0);
    var dmy = array<f32, 3>(0.0, 0.0, 0.0);
    for (var k = 0u; k < 3u; k = k + 1u) {
        let stand = junction_bits(in, 18u + 2u * k, 2u);
        var at = 24u + 24u * k;
        for (var j = 0u; j < 3u; j = j + 1u) {
            if (j == stand || i32(j) >= n) {
                continue;
            }
            let d = junction_half(junction_bits(in, at, 12u));
            at = at + 12u;
            dm[j] += b[k] * d;
            dmx[j] += bx[k] * d;
            dmy[j] += by[k] * d;
        }
    }
    // How far each pair's higher slot shows over its lower.
    var t = array<f32, 3>(0.0, 0.0, 0.0); // pairs (0,1), (0,2), (1,2)
    for (var q = 0; q < 3; q = q + 1) {
        let i = select(0, 1, q == 2);
        let j = select(1, 2, q != 0);
        if (j >= n) {
            continue;
        }
        let a = i32(slots[i]) - 1;
        let z = i32(slots[j]) - 1;
        // Positive on the higher slot's side, as `ChunkMesh::edges` bakes it.
        let d = dm[i] - dm[j];
        let dd = vec2<f32>(dmx[i] - dmx[j], dmy[i] - dmy[j]);
        let w = max(slot_rec(a).blend.x, slot_rec(z).blend.x);
        if (w > 0.0) {
            t[q] = terrain_edge_t(a, z, d, dd, w, in.lpos, in.lnorm, dpx, dpy);
        } else {
            let e = max(abs(dd.x) + abs(dd.y), 1e-4);
            t[q] = smoothstep(-e, e, d);
        }
    }
    var wt = array<f32, 3>((1.0 - t[0]) * (1.0 - t[1]), t[0] * (1.0 - t[2]), t[1] * t[2]);
    if (n == 2) {
        wt = array<f32, 3>(1.0 - t[0], t[0], 0.0);
    }
    let ws = wt[0] + wt[1] + wt[2];
    var c = vec3<f32>(0.0);
    var glow = 0.0;
    for (var k = 0; k < 3; k = k + 1) {
        // Three borders that disagree (each slot beaten by another) leave no
        // winner: the three share it.
        let w = select(1.0 / f32(n), wt[k] / ws, ws > 1e-4);
        if (k >= n || w < 1e-4) {
            continue;
        }
        c += terrain_slot_color(slots[k], in.lpos, in.lnorm, dpx, dpy, w) * w;
        glow += slot_glow(i32(slots[k]) - 1) * w;
    }
    return vec4<f32>(c * in.vcolor.rgb, glow);
}

// FINE PAINT. The layout is `floptle_render::fine_paint`'s, word for word.
const FINE_VOLUMES: u32 = 32u;
const FINE_VOL_WORDS: u32 = 12u;
const FINE_NONE: u32 = 0xffffffffu;

fn fine_word(i: u32) -> u32 {
    return fine_paint[min(i, arrayLength(&fine_paint) - 1u)];
}

// Where global sub-voxel `s` of the volume whose header is at `h` lives:
// x its block's page, y its place in the page; x FINE_NONE when its block
// has no page.
fn fine_locate(h: u32, s: vec3<i32>, f: i32) -> vec2<u32> {
    let n = 32 * f;
    let bw = 8 * f;
    let c = (s - select(vec3<i32>(0), vec3<i32>(n - 1), s < vec3<i32>(0))) / n;
    let sub = s - c * n;
    let lo = vec3<i32>(bitcast<i32>(fine_word(h)), bitcast<i32>(fine_word(h + 1u)), bitcast<i32>(fine_word(h + 2u)));
    let dims = vec3<i32>(i32(fine_word(h + 4u)), i32(fine_word(h + 5u)), i32(fine_word(h + 6u)));
    let l = c - lo;
    if (any(l < vec3<i32>(0)) || any(l >= dims)) {
        return vec2<u32>(FINE_NONE, 0u);
    }
    let bt = fine_word(fine_word(h + 7u) + u32((l.z * dims.y + l.y) * dims.x + l.x));
    if (bt == FINE_NONE) {
        return vec2<u32>(FINE_NONE, 0u);
    }
    let b = sub / bw;
    let page = fine_word(bt + u32((b.z * 4 + b.y) * 4 + b.x));
    let q = sub - b * bw;
    return vec2<u32>(page, u32((q.z * bw + q.y) * bw + q.x));
}

// The slot a page holds at `at`; 255 where fine paint left the sub-voxel
// as its voxel says (`ChunkField::fine_overlay`).
fn fine_slot(at: vec2<u32>) -> u32 {
    return (fine_word(at.x + at.y / 4u) >> ((at.y % 4u) * 8u)) & 255u;
}

struct FineSplat {
    // The share of the pixel fine paint covers, 0 to 1...
    w: f32,
    // ...and what it draws there.
    color: vec4<f32>,
};

// Path (0): fine paint, drawn over the voxels. A sub-voxel a terrain painted
// finer than its voxels holds its slot in its block's page; the eight round
// a pixel are weighed as the voxels are below, and the share that is fine
// paint draws its slots while the rest is the voxel paths' picture. A
// sub-voxel that says what its voxel says, or is in a block with no page,
// is the voxels' share: so a stroke narrower than a voxel keeps its shape,
// fades out across a block face, and nothing else changes.
// The share's half-way line is the stroke's outline, and the slot painted
// most draws it in its own border style, as a border between voxels is:
// soft fades across a sub-voxel; sharp is one anti-aliased pixel, wobbled;
// pixel steps on the slot's texel grid with its dither. Derivatives are not
// to be had in here, so the share's slope is worked out from the corners.
fn fine_splat(in: VsOut, k: u32, tint: vec3<f32>, dpx: vec3<f32>, dpy: vec3<f32>) -> FineSplat {
    var out: FineSplat;
    out.w = 0.0;
    let h = k * FINE_VOL_WORDS;
    let f = i32(fine_word(h + 3u));
    if (f == 0) {
        return out;
    }
    let per_m = bitcast<f32>(fine_word(h + 8u));
    let gs = in.lpos * per_m;
    let s0 = vec3<i32>(floor(gs));
    let fw = gs - floor(gs);
    let bw = 8 * f;
    // The block of the pixel's nearest sub-voxel. Without a page, and with
    // every corner in it, no corner is fine paint.
    let home = vec3<i32>(round(gs));
    let cp = fine_locate(h, home, f);
    let cb = home - ((home % bw) + bw) % bw;
    if (cp.x == FINE_NONE) {
        let q = home - cb;
        if (all(q > vec3<i32>(0)) && all(q < vec3<i32>(bw - 1))) {
            return out;
        }
    }
    var slots: array<u32, 8>;
    var wts: array<f32, 8>;
    var n_slots = 0;
    var wp = 0.0;
    // The share's slope, per sub-voxel.
    var grad = vec3<f32>(0.0);
    for (var corner = 0u; corner < 8u; corner = corner + 1u) {
        let o = vec3<i32>(i32(corner & 1u), i32((corner >> 1u) & 1u), i32((corner >> 2u) & 1u));
        let wv = mix(vec3<f32>(1.0) - fw, fw, vec3<f32>(o));
        let w = wv.x * wv.y * wv.z;
        if (w < 1e-4) { continue; }
        let s = s0 + o;
        let q = s - cb;
        var at: vec2<u32>;
        if (all(q >= vec3<i32>(0)) && all(q < vec3<i32>(bw))) {
            at = vec2<u32>(cp.x, u32((q.z * bw + q.y) * bw + q.x));
        } else {
            at = fine_locate(h, s, f);
        }
        if (at.x == FINE_NONE) { continue; }
        let sl = fine_slot(at);
        if (sl == 255u) { continue; }
        wp = wp + w;
        let sg = vec3<f32>(o) * 2.0 - vec3<f32>(1.0);
        grad = grad + sg * vec3<f32>(wv.y * wv.z, wv.x * wv.z, wv.x * wv.y);
        var found = false;
        for (var j = 0; j < n_slots; j = j + 1) {
            if (slots[j] == sl) { wts[j] = wts[j] + w; found = true; }
        }
        if (!found) { slots[n_slots] = sl; wts[n_slots] = w; n_slots = n_slots + 1; }
    }
    if (wp < 1e-4) {
        return out;
    }
    // The outline in the style of the slot painted most.
    var top = 0;
    for (var j = 1; j < n_slots; j = j + 1) {
        if (wts[j] > wts[top]) { top = j; }
    }
    let t = fine_outline(i32(slots[top]) - 1, wp, grad * per_m, in.lpos, in.lnorm, dpx, dpy);
    if (t < 1e-4) {
        return out;
    }
    // The surface maps are weighed by what each part covers; the voxels'
    // part adds its own at a total weight of one, so scale ours to match.
    let cover = select(t, 1.0, t > 0.999);
    let scale = select(1.0 / (1.0 - cover), 1.0, cover >= 1.0) * cover / wp;
    for (var j = 0; j < n_slots; j = j + 1) {
        wts[j] = wts[j] * scale;
    }
    out.w = cover;
    out.color = splat_weighted(in, slots, wts, n_slots, tint, dpx, dpy);
    return out;
}

// How much of a pixel fine paint covers, from `wp`, the share its corners
// give it, and `grad`, that share's slope per metre: in the border style of
// palette slot `slot` (0-based; untextured ground, -1, is soft). See
// `fine_splat`.
fn fine_outline(slot: i32, wp: f32, grad: vec3<f32>, p: vec3<f32>, n: vec3<f32>, dpx: vec3<f32>, dpy: vec3<f32>) -> f32 {
    if (slot < 0) {
        return wp;
    }
    let r = slot_rec(slot);
    let style = r.flags.w;
    if (style == 1u) {
        // The wobble is metres of noise; the slope turns it into share.
        let ws = select(0.25, r.border.y, r.border.y > 0.0);
        let wob = (vnoise(p / ws) - 0.5) * r.border.x * length(grad);
        let e = max(abs(dot(grad, dpx)) + abs(dot(grad, dpy)), 1e-4);
        return smoothstep(-e, e, wp - 0.5 + wob);
    }
    if (style == 2u) {
        // The share at the centre of the slot's texel the pixel is in, so
        // the whole texel shows one or the other.
        let art = select(f32(textureDimensions(terrain_pal).x), r.classic.w, r.classic.w > 0.0);
        let texels = art * g.terrain_mask.y * terrain_slot_scale(slot);
        let pc = (floor(p * texels) + vec3<f32>(0.5)) / texels;
        let an = abs(n);
        var cell = vec2<f32>(pc.x, pc.y);
        if (an.x >= an.y && an.x >= an.z) {
            cell = pc.zy;
        } else if (an.y >= an.z) {
            cell = pc.xz;
        }
        let ci = vec2<i32>(floor(cell * texels));
        let dither = (bayer4(vec2<u32>(bitcast<u32>(ci.x), bitcast<u32>(ci.y))) - 0.5) * r.border.z;
        return step(0.5, wp + dot(grad, pc - p) + dither);
    }
    return wp;
}

// The slots round a pixel blended by their weights: untextured (slot 0)
// toward the flat tint, the rest by their pictures.
fn splat_weighted(in: VsOut, slots: array<u32, 8>, wts: array<f32, 8>, n_slots: i32, tint: vec3<f32>, dpx: vec3<f32>, dpy: vec3<f32>) -> vec4<f32> {
    var albedo = vec3<f32>(0.0);
    var glow = 0.0;
    var wsum = 0.0;
    for (var k = 0; k < n_slots; k = k + 1) {
        let w = wts[k];
        wsum = wsum + w;
        if (slots[k] == 0u) {
            albedo = albedo + tint * w;
            terrain_surface_plain(in.lnorm, w);
        } else {
            let layer = i32(slots[k]) - 1;
            albedo = albedo + terrain_triplanar(layer, in.lpos, in.lnorm, dpx, dpy, w) * tint * 1.6 * w;
            glow = glow + slot_glow(layer) * w;
        }
    }
    if (wsum < 1e-4) {
        return vec4<f32>(tint, 0.0);
    }
    return vec4<f32>(albedo / wsum, glow / wsum);
}

fn terrain_splat(in: VsOut, dpx: vec3<f32>, dpy: vec3<f32>, aw: f32, ew: f32, dd: vec2<f32>, duvx: vec2<f32>, duvy: vec2<f32>) -> vec4<f32> {
    let fk = (in.imeta.x >> 24u) & 127u;
    if (fk != 0u) {
        let fine = fine_splat(in, fk - 1u, in.vcolor.rgb, dpx, dpy);
        if (fine.w >= 1.0) {
            return fine.color;
        }
        if (fine.w > 0.0) {
            return mix(terrain_splat_voxels(in, dpx, dpy, aw, ew, dd, duvx, duvy), fine.color, fine.w);
        }
    }
    return terrain_splat_voxels(in, dpx, dpy, aw, ew, dd, duvx, duvy);
}

// The voxel paths: the slots the mesh and the shadow atlas carry.
fn terrain_splat_voxels(in: VsOut, dpx: vec3<f32>, dpy: vec3<f32>, aw: f32, ew: f32, dd: vec2<f32>, duvx: vec2<f32>, duvy: vec2<f32>) -> vec4<f32> {
    if (in.imeta.y != 0u) {
        return terrain_junction(in, dpx, dpy, duvx, duvy);
    }
    let tint = in.vcolor.rgb;
    let av = in.vcolor.a * 255.0; // vertex slot: 1-based; 0 untextured, 255 legacy sentinel
    if (av < 0.5 || av > 254.5) {
        return vec4<f32>(tint, 0.0);
    }
    // A material edge baked into the mesh (`ChunkMesh::edges`, carried in
    // `uv`): x the signed distance to the ground of the other material, y
    // the pair, `lo + hi * 256`. Where the palette gives either slot a blend
    // width the two blend over that width in world units, centred where the
    // distance crosses zero (inside triangles, wherever it falls, not along
    // their edges) and broken up by world noise. `ew`, the pair's change
    // across the pixel, is zero inside a triangle whose corners agree on the
    // pair; anywhere else the code is two codes interpolated and means
    // nothing, and the blend below stands.
    let pair = in.uv.y;
    if (pair > 0.5 && ew < 0.01) {
        let code = u32(round(pair));
        let lo = code & 255u;
        let hi = code >> 8u;
        if (lo >= 1u && hi >= 1u && hi <= 32u) {
            let w = max(slot_rec(i32(lo) - 1).blend.x, slot_rec(i32(hi) - 1).blend.x);
            if (w > 0.0) {
                let t = terrain_edge_t(i32(lo) - 1, i32(hi) - 1, in.uv.x, dd, w, in.lpos, in.lnorm, dpx, dpy);
                var c = vec3<f32>(0.0);
                var glow = 0.0;
                if (t < 0.999) {
                    c += terrain_triplanar(i32(lo) - 1, in.lpos, in.lnorm, dpx, dpy, 1.0 - t) * (1.0 - t);
                    glow += slot_glow(i32(lo) - 1) * (1.0 - t);
                }
                if (t > 0.001) {
                    c += terrain_triplanar(i32(hi) - 1, in.lpos, in.lnorm, dpx, dpy, t) * t;
                    glow += slot_glow(i32(hi) - 1) * t;
                }
                return vec4<f32>(c * tint * 1.6, glow);
            }
        }
    }
    // All three corners carry one slot (`aw`, the slot's change across the
    // pixel, is nil and the slot whole): the triangle is that material, read
    // from the voxels at its own corners. The atlas below is a cell of two or
    // three voxels, and on undug ground its cells reached the subsoil a voxel
    // down and blotched it through. Only a triangle whose corners differ is
    // blended from the atlas.
    //
    // Whole means the corners agree, so the slot is constant and its change
    // across the pixel nil, not merely small: up close, a triangle blending
    // slot 4 into slot 10 changes by a few thousandths a pixel, and the old
    // bounds took every pixel where it passed 5, 6, 7, 8 or 9 for that slot
    // alone, a thin line of each across the triangle.
    let whole = round(av);
    if (aw < 1e-4 && abs(av - whole) < 1e-3) {
        let layer = i32(whole) - 1;
        let c = terrain_triplanar(layer, in.lpos, in.lnorm, dpx, dpy, 1.0) * tint * 1.6;
        return vec4<f32>(c, slot_glow(max(layer, 0)));
    }
    let vi = splat_volume(in.view_pos);
    if (vi < 0) {
        // Fallback: the old adjacent-layer crossfade on the vertex slot.
        let lo = floor(av);
        let f = av - lo;
        let c_lo = terrain_triplanar(i32(lo) - 1, in.lpos, in.lnorm, dpx, dpy, 1.0 - f) * tint * 1.6;
        let c_hi = terrain_triplanar(i32(ceil(av)) - 1, in.lpos, in.lnorm, dpx, dpy, f) * tint * 1.6;
        let g_lo = slot_glow(max(i32(lo) - 1, 0));
        let g_hi = slot_glow(max(i32(ceil(av)) - 1, 0));
        return vec4<f32>(mix(c_lo, c_hi, f), mix(g_lo, g_hi, f));
    }
    let uvi = u32(vi);
    // Continuous voxel coordinate (voxel centers at i+0.5 — the same mapping as
    // `atlas_uvw`), shifted so corner 0 is the voxel at/below the sample point.
    let dims = G.vol_dims[uvi].xyz;
    let frac = clamp((in.view_pos - G.vol_center[uvi].xyz) / (2.0 * G.vol_half[uvi].xyz) + 0.5,
                     vec3<f32>(0.0), vec3<f32>(1.0));
    let c = clamp(frac * dims - 0.5, vec3<f32>(0.0), dims - 1.0);
    let i0 = vec3<i32>(floor(c));
    let fw = c - floor(c);
    // Accumulate trilinear weight per DISTINCT slot (8 corners → usually 1–2 slots).
    var slots: array<u32, 8>;
    var wts: array<f32, 8>;
    var n_slots = 0;
    for (var corner = 0u; corner < 8u; corner = corner + 1u) {
        let o = vec3<i32>(i32(corner & 1u), i32((corner >> 1u) & 1u), i32((corner >> 2u) & 1u));
        let wv = mix(vec3<f32>(1.0) - fw, fw, vec3<f32>(o));
        let w = wv.x * wv.y * wv.z;
        if (w < 1e-4) { continue; }
        let s = splat_slot_at(uvi, i0 + o);
        var found = false;
        for (var k = 0; k < n_slots; k = k + 1) {
            if (slots[k] == s) { wts[k] = wts[k] + w; found = true; }
        }
        if (!found) { slots[n_slots] = s; wts[n_slots] = w; n_slots = n_slots + 1; }
    }
    // A triangle between two materials: the slot its corners carry runs from
    // one to the other across it, so the two are weighed by where `av` lies
    // between them, and the blend follows the triangle (a voxel or so, in
    // step with the tint) rather than the atlas cell's two or three voxels.
    // The pair is the two slots of the atlas round here that `av` lies
    // between, the one holding most of the weight; with none, the atlas.
    var pa = 0u;
    var pb = 0u;
    var most = -1.0;
    for (var k = 0; k < n_slots; k = k + 1) {
        for (var j = 0; j < n_slots; j = j + 1) {
            let a = f32(slots[k]);
            let b = f32(slots[j]);
            if (a < b && av >= a - 0.01 && av <= b + 0.01 && wts[k] + wts[j] > most) {
                most = wts[k] + wts[j];
                pa = slots[k];
                pb = slots[j];
            }
        }
    }
    if (most > 0.0) {
        var t = clamp((av - f32(pa)) / (f32(pb) - f32(pa)), 0.0, 1.0);
        // A border with no width takes its style across the triangle: sharp
        // or pixel is a crisp line where the triangle is halfway between the
        // two, and a pair that blends by height lets the higher one through.
        if (pa > 0u) {
            let ra = slot_rec(i32(pa) - 1);
            let rb = slot_rec(i32(pb) - 1);
            let style = select(ra.flags.w, rb.flags.w, rb.blend.x > ra.blend.x);
            if (style != 0u) {
                let e = max(aw / max(f32(pb) - f32(pa), 1.0), 1e-4);
                t = smoothstep(0.5 - e, 0.5 + e, t);
            }
            t = terrain_height_t(i32(pa) - 1, i32(pb) - 1, t, max(ra.blend.z, rb.blend.z), style == 2u, in.lpos, in.lnorm, dpx, dpy);
        }
        // Untextured (slot 0) blends toward the flat tint, as below.
        var ca = vec3<f32>(1.0);
        var ga = 0.0;
        if (pa > 0u) {
            ca = terrain_triplanar(i32(pa) - 1, in.lpos, in.lnorm, dpx, dpy, 1.0 - t) * 1.6;
            ga = slot_glow(i32(pa) - 1);
        } else {
            terrain_surface_plain(in.lnorm, 1.0 - t);
        }
        let cb = terrain_triplanar(i32(pb) - 1, in.lpos, in.lnorm, dpx, dpy, t) * 1.6;
        let gb = slot_glow(i32(pb) - 1);
        return vec4<f32>(mix(ca, cb, t) * tint, mix(ga, gb, t));
    }
    return splat_weighted(in, slots, wts, n_slots, tint, dpx, dpy);
}

// The base texture sampled through the material's tiling block (rim.w flags +
// the tile lanes). Mode 0 is EXACTLY the pre-tiling `textureSample` — sampled
// first, unconditionally, which also satisfies WGSL's uniform-control-flow rule
// for implicit derivatives; the tiled paths use explicit gradients because the
// mode comes from per-instance data (not provably uniform).
fn base_texel(in: VsOut) -> vec4<f32> {
    let uv0 = surface_uv(in);
    let base = g1(0u, uv0);
    return base_texel_hex(in, mat_hex(in, uv0, dpdx(uv0), dpdy(uv0)), base);
}

// `base_texel` for a caller that already has the pixel's `MatHex` (and the
// plain sample, taken in uniform control flow), so the hex taps are paid once.
fn base_texel_hex(in: VsOut, mh: MatHex, base: vec4<f32>) -> vec4<f32> {
    // Everything needing uniform control flow (the explicit derivatives) runs
    // BEFORE any branching on instance data.
    let uv0 = surface_uv(in);
    let duvdx = dpdx(uv0);
    let duvdy = dpdy(uv0);
    let dlx = dpdx(in.lpos);
    let dly = dpdy(in.lpos);
    let flags = u32(in.rim.w + 0.5);
    let mode = flags & 3u;
    if (mode == 1u) {
        if (mh.on) {
            return mh.base;
        }
        // Rotate around the UV center, repeat `count` times, scroll by offset.
        let m = tile_flags_rotation(flags);
        let uv = m * ((uv0 - 0.5) * in.tile.xy) + 0.5 + in.tile.zw;
        return g1_grad(0u, uv, m * (duvdx * in.tile.xy), m * (duvdy * in.tile.xy));
    }
    if (mode == 2u) {
        // Triplanar: three object-axis projections blended by the local normal.
        let s = max(in.tile.x, 1e-4);
        let sharp = max(in.tile.y, 0.5);
        let p = in.lpos / s;
        let dx = dlx / s;
        let dy = dly / s;
        var w = pow(abs(normalize(in.lnorm)), vec3<f32>(sharp));
        w = w / (w.x + w.y + w.z);
        let amount = tile_flags_antitile(flags);
        if (amount > 0.0) {
            let hx = tex_hex(p.zy, dx.zy, dy.zy, amount);
            let hy = tex_hex(p.xz, dx.xz, dy.xz, amount);
            let hz = tex_hex(p.xy, dx.xy, dy.xy, amount);
            return hx * w.x + hy * w.y + hz * w.z;
        }
        let cx = g1_grad(0u, p.zy, dx.zy, dy.zy);
        let cy = g1_grad(0u, p.xz, dx.xz, dy.xz);
        let cz = g1_grad(0u, p.xy, dx.xy, dy.xy);
        return cx * w.x + cy * w.y + cz * w.z;
    }
    return base;
}

// The shading normal, flipped when the surface is seen from BEHIND. Nothing culls, so
// single-face geometry (the Plane primitive, open meshes) rasterizes from both sides —
// this keeps its lighting right from either one.
//
// "From behind" is decided by the PRIMITIVE's winding (`@builtin(front_facing)`), NOT by
// the interpolated normal's own sign — a distinction with teeth. On any smooth closed
// mesh the interpolated normal rotates past 90° from the view direction slightly BEFORE
// the geometry actually ends, so a `dot(n, -view_pos) >= 0` test flips the normal across
// a band of genuinely front-facing pixels hugging every silhouette, and those pixels
// collapse to ambient — a black outline. On low-poly props it hides in a pixel or two;
// meshed terrain is nothing but smooth silhouette, and it drew a hard black rim around
// every hill (found by the P2 parity probe: `unlit` rendered clean, normals rendered
// clean, so only the flip was left). Winding has no such band: it is exact.
fn facing_normal(n: vec3<f32>, front: bool) -> vec3<f32> {
    return select(-n, n, front);
}

// What a surface is, drawn instead of how it is lit (`g.debug.x`). Normals:
// the world normal as a colour. Faces: grey for a front face whose normal
// faces the camera, yellow for a front face whose normal points away, and
// magenta for a back face, each shaded by how squarely it faces the camera.
fn debug_view(mode: f32, n: vec3<f32>, front: bool, view_pos: vec3<f32>) -> vec4<f32> {
    if (mode < 1.5) {
        return vec4<f32>(n * 0.5 + 0.5, 1.0);
    }
    let to_eye = normalize(-view_pos);
    let facing = dot(n, to_eye);
    let shade = 0.35 + 0.65 * abs(facing);
    var c = vec3<f32>(0.8, 0.8, 0.8);
    if (!front) {
        c = vec3<f32>(1.0, 0.0, 1.0);
    } else if (facing < 0.0) {
        c = vec3<f32>(1.0, 0.9, 0.0);
    }
    return vec4<f32>(c * shade, 1.0);
}

// The debug view for a surface its own shader draws (`fs_flsl`), so a water
// or glass shader shows its faces too. Asked first, from the globals alone, so
// the branch on it stays uniform for the shader's texture reads after it.
fn surface_debug_on() -> bool {
    return g.debug.x > 0.5;
}
fn surface_debug(in: VsOut, front: bool) -> vec4<f32> {
    return debug_view(g.debug.x, normalize(in.normal), front, in.view_pos);
}

@fragment
fn fs(in: VsOut, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    if (g.debug.x > 0.5) {
        return debug_view(g.debug.x, normalize(in.normal), front, in.view_pos);
    }
    // Which layers this surface reads, on the array build (nothing on this one).
    g1_set_layers(in.imeta);
    // Everything that needs implicit derivatives happens up here, in uniform
    // control flow, BEFORE any discard or branch on per-instance data: the
    // surface maps, the tangent frame, and `base_texel`'s own sampling.
    let ext = ext_at(imeta_ext(in));
    let muv = map_uv(in);
    let geo_n = facing_normal(normalize(in.normal), front);
    // How fast the surface turns, per metre, for glass that reads its own
    // shape (`refracted`): the geometric normal's change across a pixel over
    // the position's. Taken from the normal before any normal map, which
    // ripples a surface's light and not the shape of the glass, and here,
    // where derivatives are allowed. Flat is 0, a ball of radius r is 1/r.
    let glass_curv = (length(dpdx(geo_n)) + length(dpdy(geo_n)))
        / max(length(dpdx(in.view_pos)) + length(dpdy(in.view_pos)), 1e-6);
    let glass_mode = select(select(0u, 2u, ext_has(ext, EXT_SHAPED)), 1u, ext_has(ext, EXT_THIN));
    // With no normal map bound this samples the flat 1×1 default and returns
    // `geo_n` unchanged, so an unmapped surface is bit-identical to before.
    // A vertex-lit surface skips it: there is no per-pixel lighting to perturb.
    let uv0 = surface_uv(in);
    let base_s = g1(0u, uv0);
    var nmap_s = g1(1u, muv).xyz * 2.0 - 1.0;
    var rough_s = g1(2u, muv).g;
    var metal_s = g1(3u, muv).b;
    var ao_s = g1(4u, muv).r;
    var emit_s = g1(5u, muv).rgb;
    // A hex-tiled material reads every map through the base colour's taps.
    let mh = mat_hex(in, uv0, dpdx(uv0), dpdy(uv0));
    if (mh.on) {
        nmap_s = hex_normal(mh, select(1.0, -1.0, ext.nstr < 0.0));
        rough_s = hex_map(2u, mh).g;
        metal_s = hex_map(3u, mh).b;
        ao_s = hex_map(4u, mh).r;
        emit_s = hex_map(5u, mh).rgb;
    }
    let terrain = imeta_terrain(in);
    // Vertex paint MULTIPLIES — it tints the textured surface rather than replacing
    // it, which is what lets painted color stand in for baked lighting/AO. "Replace"
    // needs no mode of its own: it's this multiply against a white texture.
    // Albedo + glow in ONE splat evaluation (both need the same voxel weights).
    // Gradients are taken HERE, in uniform control flow, so the guarded call below
    // only uses grad-sampling + textureLoad (legal in non-uniform flow) — and
    // non-terrain fragments skip the splat's voxel reads entirely.
    let tp_dpx = dpdx(in.lpos);
    let tp_dpy = dpdy(in.lpos);
    let tp_aw = fwidth(in.vcolor.a * 255.0);
    let tp_ew = fwidth(in.uv.y);
    // How the baked edge distance changes across the pixel, for the sharp
    // and pixel borders.
    let tp_duvx = dpdx(in.uv);
    let tp_duvy = dpdy(in.uv);
    let tp_dd = vec2<f32>(tp_duvx.x, tp_duvy.x);
    var tsplat_val = vec4<f32>(0.0);
    // The terrain Material's own values, which a palette slot without a
    // Material of its own shades with.
    TSB_PBR = vec4<f32>(ext.rough, ext.metal, ext.ostr, select(0.0, 1.0, ext_has(ext, EXT_PHYSICAL)));
    TSB_SPEC = vec4<f32>(in.specular.rgb * in.specular.a, in.params.x);
    TSB_RIM = vec4<f32>(in.rim.rgb * in.params.y, in.params.w);
    if (terrain) {
        tsplat_val = terrain_splat(in, tp_dpx, tp_dpy, tp_aw, tp_ew, tp_dd, tp_duvx, tp_duvy);
    }
    // The palette slots' surface maps, where the terrain's blended slots
    // have any: their normal and their occlusion, roughness and metalness
    // stand in for the material's maps. Its view-position derivative is
    // taken here, beside the terrain's own, where derivatives are allowed.
    let tp_vdx = dpdx(in.view_pos);
    let terrain_surfaced = terrain && TS_ANY && !ext_has(ext, EXT_VERTEX_LIT);
    // What the blended slots shade with: their maps and their Materials
    // (each its own, or the terrain's), averaged by their weights.
    let tw = max(TS_W, 1e-6);
    let t_pbr = TS_PBR / tw;
    let t_emit = TS_EMIT / tw;
    let t_spec = TS_SPEC / tw;
    let t_rim = TS_RIM / tw;
    let mapped_n = mapped_normal(in, geo_n, muv, ext.nstr, nmap_s);
    var n = select(mapped_n, geo_n, ext_has(ext, EXT_VERTEX_LIT));
    if (terrain_surfaced) {
        n = terrain_world_normal(normalize(TS_N), in.lnorm, in.normal, tp_dpx, tp_vdx, geo_n);
    }
    let v = normalize(-in.view_pos);
    let texel = base_texel_hex(in, mh, base_s);
    // MESHED TERRAIN (tsplat flag): the vertex color's alpha is a palette SLOT, not opacity,
    // and albedo comes from triplanar-splatting the palette. Terrain is always opaque, so it
    // bypasses both the alpha multiply and the cutout below (whose test would otherwise
    // discard it — a slot index reads as a near-zero alpha). Everything else takes the
    // normal vertex-paint multiply.
    let albedo = select(texel.rgb * in.color.rgb * in.vcolor.rgb, tsplat_val.rgb * in.color.rgb, terrain);
    let emissive = in.emissive.rgb * in.emissive.a * emit_s + select(vec3<f32>(0.0), t_emit.rgb, terrain_surfaced);
    // Opacity: the material's alpha (in.color.a) times the texture's own alpha,
    // times painted alpha. Terrain is forced opaque (its vcolor.a is a slot).
    // Terrain is opaque: its dissolve is the discard below, not a blend, so its
    // alpha out is a flat 1.0 rather than the instance's dissolve progress.
    let alpha = select(in.color.a * texel.a * in.vcolor.a, 1.0, terrain);

    // ALPHA CUTOUT for OPAQUE materials: a transparent-background texture (a PNG with an
    // alpha channel) shows through as actual holes, not black. Without this the opaque
    // pass — which does not blend — wrote the transparent texels straight to the target,
    // and a transparent PNG's see-through pixels are usually black RGB, so the "clear"
    // background rendered solid black. Discarding them is the retro-correct answer (PS1/N64
    // alpha test, crisp edges, no depth sorting). Genuinely TRANSLUCENT materials set
    // `color.a < 1` and route to the blended pass, which must NOT hard-cut — so this only
    // fires for opaque instances. The depth prepass already discards these (`fs_depth`),
    // so depth stays consistent. Terrain never cuts out.
    // The cutoff is the material's own (0.5 unless a model's MASK cutoff, or
    // 0 for a model that says OPAQUE, set it). A strict `<` so a cutoff of 0
    // cuts nothing at all.
    // A band cross-fading (EXT_DISSOLVE) is cut on its picture's own alpha
    // first, its share of the fade left to the dissolve below: multiplied in,
    // the share let the soft texels round a leaf through, as dots outside it.
    let dissolving = !terrain && ext_has(ext, EXT_DISSOLVE);
    let cut_a = select(alpha, texel.a * in.vcolor.a, dissolving);
    // Every cut below is one `fs_depth` makes too; under a primed depth
    // buffer (`primed_depth`) the prepass has made it already.
    let cover = primed_depth < 0.5;
    if (cover && !terrain && !ext_has(ext, EXT_BLEND) && (in.color.a >= 0.999 || dissolving) && cut_a < ext_cutoff(ext)) {
        discard;
    }
    // A single-sided surface is not drawn from behind. Nothing culls in the
    // pipeline, so the face is dropped here — after every sample above, which
    // keeps those in uniform control flow.
    if (cover && ext_has(ext, EXT_SINGLE_SIDED) && !front) {
        discard;
    }

    // Screen pixel index — drives the optional fog/shadow dither. Needed by the
    // unlit early-return's fog too, so it's computed before that branch.
    let pix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));

    // A newly meshed terrain chunk dissolves in rather than popping:
    // the streamer ramps `color.a` 0 → 1 over its first
    // moments and the fraction of pixels that survive follows it.
    //
    // A dissolve and not a blend, because terrain is opaque and must stay in
    // the opaque pass: an alpha-blended chunk would need sorting against every
    // other chunk, and a half-transparent hillside shows the sky through the
    // hill behind it. Discarding is order-independent and free. The threshold
    // is `ign` rather than 4×4 Bayer for the same reason the fog uses it — a
    // regular grid across a whole hillside reads as a screen door, where the
    // gradient noise reads as the thing appearing.
    //
    // `fs_depth` runs the IDENTICAL test, so a fading chunk primes depth for
    // exactly the pixels it will shade. Both derive the threshold from
    // `in.clip` (invariant between the passes) and the same instance alpha.
    if (cover && terrain && in.color.a < 0.999 && ign(pix) > in.color.a) {
        discard;
    }

    // RETRO — screen-door transparency. Partial opacity becomes an ordered 4×4
    // dither of fully-opaque pixels, so the surface stays in the OPAQUE pass and
    // needs no sorting at all. (`is_opaque` on the CPU side keeps it there; a
    // dithered surface in the blended pass would dither AND blend.)
    let door = select(bayer4(pix), 1.0 - bayer4(pix), ext_has(ext, EXT_DITHER_INVERT));
    if (cover && ext_has(ext, EXT_DITHER_ALPHA) && alpha < 0.999 && door >= alpha) {
        discard;
    }
    // Two LOD bands dissolve into each other by gradient noise, which reads
    // as the one becoming the other; a 4×4 grid read as a screen door over
    // every tree mid-fade. The arriving band keeps `n < share`, the leaving
    // one its complement, so between them every pixel is drawn once.
    if (cover && dissolving && dissolve_cut(ext, pix, in.color.a)) {
        discard;
    }
    if (cover && near_fade_cut(ext, in.view_pos, pix)) {
        discard;
    }
    // Once it dithers, what survives is fully opaque — anything less would blend
    // the surviving pixels on top of the screen door.
    let out_a = select(alpha, 1.0, ext_has(ext, EXT_DITHER_ALPHA) || dissolving);

    // Unlit (fullbright/flat) — pure albedo + emissive, the classic retro look.
    if (in.params.z > 0.5) {
        return vec4<f32>(surface_fog(ext, albedo + emissive, in.view_pos, pix), out_a);
    }

    // Field sun-shadows + true SDF AO, received from the fused field at group(2).
    // `in.view_pos` is camera-relative — the same space the field lives in
    // — so the mesh fragment marches it directly. Both gate to zero
    // work when their Lighting/PostProcess switches are off; only the DIRECTIONAL
    // terms are shadowed (ambient + point lights stay as fill), matching the
    // raymarch pass exactly. (`pix` was computed above the unlit branch.)
    let occ = scene_ao(in.view_pos, n);

    // The AO map: baked contact shading. It multiplies AMBIENT (and, once there
    // is bounce, indirect) and NEVER the key light — occlusion darkens the light
    // that arrives from everywhere, not the light that arrives from one place.
    // Applying it to everything is the usual mistake, and it reads as a surface
    // covered in grey smudges.
    // The baked bounce, where a light probe volume covers this fragment; the
    // scene's flat ambient where none does.
    let ao_mat = select(mix(1.0, ao_s, clamp(ext.ostr, 0.0, 1.0)), t_pbr.z, terrain_surfaced);
    let ambient = gi_ambient(in.view_pos, n, g.ambient.rgb) * select(in.params.w, t_rim.w, terrain_surfaced) * ao_mat;

    // RETRO — per-vertex (Gouraud) lighting: use what `vs` interpolated and stop.
    // No shadow march, no SDF AO, no normal map; see `VsOut.vlit`.
    if (ext_has(ext, EXT_VERTEX_LIT)) {
        // `gi_only` is applied HERE and not inside `point_diffuse`, because the
        // per-vertex path calls that from the VERTEX stage — and the field group
        // (where `G` lives) is bound for FRAGMENT only. Reaching for `G` in `vs`
        // does not fail at the shading site; it fails at pipeline creation, for
        // every raster draw in the engine.
        let vl = albedo * (ambient + max(in.vlit, vec3<f32>(0.0)) * gi_only_gate());
        return vec4<f32>(surface_fog(ext, vl + emissive, in.view_pos, pix), out_a);
    }

    var lit: vec3<f32>;
    if (select(ext_has(ext, EXT_PHYSICAL), t_pbr.w > 0.5, terrain_surfaced)) {
        // --- Metal-rough. -------------------------------------------------
        // Roughness reads the GREEN channel and metallic the BLUE, so a glTF
        // packed occlusion/roughness/metallic image drops in unmodified — and
        // the AO map above reads RED from the same image for the same reason.
        let rough = clamp(select(ext.rough * rough_s, t_pbr.x, terrain_surfaced), 0.045, 1.0);
        let metal = clamp(select(ext.metal * metal_s, t_pbr.y, terrain_surfaced), 0.0, 1.0);
        // 4% normal-incidence reflectance is what every dielectric does; a metal
        // reflects its own colour and has no diffuse at all.
        let f0 = mix(vec3<f32>(0.04), albedo, metal);
        // Light that passes THROUGH a surface is not also scattering off it, so
        // the diffuse term fades out as transmission rises. Without this a glass
        // ball is a lit ball with a picture of the room added on top, which
        // reads as a glowing marble rather than as glass.
        let trans = clamp(ext.transmit, 0.0, 1.0);
        let diffuse_albedo = albedo * (1.0 - metal) * (1.0 - trans);
        let kl = key_light_ggx(in.view_pos, n, v, f0, rough, pix);
        lit = diffuse_albedo * (ambient + kl.diffuse) + kl.spec;
        let pl = point_ggx(in.view_pos, n, v, f0, rough, pix);
        lit += diffuse_albedo * pl.diffuse + pl.spec;
        // …and the sky. Without this a metal has a correct specular lobe and
        // nothing to put in it: at roughness 0 it was a sun dot on black, which
        // is exactly why a mirror could not be made. `ext.reflect` scales it,
        // and the AO map damps it like any other ambient term.
        //
        // **Tested before it is computed, not after.** `env_specular` contains
        // the screen-space march — up to sixty-nine depth samples — and
        // multiplying its result by a zero `reflect` afterwards still pays for
        // every one of them. A scene with two mirrors in it was marching every
        // wall, floor and ceiling pixel it had.
        let refl = ext.reflect * gi_only_gate();
        if (refl > 0.0) {
            lit += env_specular(in.view_pos, n, geo_n, v, f0, rough, pix, ao_mat) * refl;
        }
        // …and what comes through from behind. Weighted by what the surface did
        // NOT reflect: a pane seen face-on is mostly window, the same pane seen
        // edge-on is mostly mirror, and that swap is Fresnel doing its job
        // rather than a second slider. Tinted by the material's own colour, so
        // green glass makes what is behind it green.
        if (trans > 0.0) {
            let fr = f_schlick(f0, max(dot(n, v), 1e-4));
            let kt = (1.0 - max(max(fr.r, fr.g), fr.b)) * trans;
            lit += refracted(in.view_pos, n, v, rough, ext.ior, ext.thick, glass_mode, glass_curv) * albedo * kt;
        }
    } else {
        // --- Blinn-Phong, exactly as it was. ------------------------------
        // Key light(s): the shared multi-star model — Σ color·NdotL·shadow per
        // star (or the one legacy directional/positional sun), plus its specular.
        let shininess = max(select(in.params.x, t_spec.w, terrain_surfaced), 1.0);
        let kl = key_light(in.view_pos, n, v, shininess, pix);
        lit = albedo * (ambient + kl.diffuse);
        // Placeable point lights (camera-relative; in.view_pos is in the same space).
        lit += albedo * local_light(in.view_pos, n, pix);
        lit += select(in.specular.rgb * in.specular.a, t_spec.rgb, terrain_surfaced) * kl.spec;
    }

    // BACKLIGHT — the key light on the far side of a thin surface, coming
    // through: a leaf against the sun glows, and it is shadowed exactly as the
    // back face would be. Asked only of surfaces that let light through, so
    // every other surface pays nothing for it.
    if (ext.backlight > 0.0) {
        let behind = key_light(in.view_pos, -n, v, 1.0, pix);
        lit += albedo * behind.diffuse * clamp(ext.backlight, 0.0, 1.0);
    }

    // Rim / fresnel — a cheap stylized edge glow. Available under BOTH models:
    // it is an art direction, not a physical term.
    let rim_f = pow(1.0 - max(dot(n, v), 0.0), 2.0);
    lit += select(in.rim.rgb * in.params.y, t_rim.rgb, terrain_surfaced) * rim_f;

    // Glowing terrain slots: their albedo bypasses lighting AND the AO multiply —
    // the cave-readability channel (per-voxel emissive without a new vertex stream).
    var glow = vec3<f32>(0.0);
    if (terrain) {
        glow = albedo * tsplat_val.w * 0.9;
    }

    // An unlit slot shows its colour as it is, whatever falls on it.
    let shaded = lit * occ + emissive + glow;
    let shown = select(shaded, mix(shaded, albedo + emissive, clamp(t_emit.w, 0.0, 1.0)), terrain_surfaced);
    return vec4<f32>(surface_fog(ext, shown, in.view_pos, pix), out_a);
}

// `fs` for a draw whose instances are all unlit, none of them terrain and
// none tiled triplanar or in hexagons (`Raster::unlit_pipeline`, built with
// `surface_fog_on` 0 and drawn only in a frame with no fog and no air): the
// same picture and the same cuts as `fs`'s unlit return, without the lit
// path behind it. A GPU budgets its registers for the whole shader, whatever
// branch a pixel takes: an integrated GPU ran every pixel of a flat sprite at
// the lit path's and the fog march's register pressure, a few lanes at a time
// and spilling. Change the two together.
@fragment
fn fs_unlit(in: VsOut, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    if (g.debug.x > 0.5) {
        return debug_view(g.debug.x, normalize(in.normal), front, in.view_pos);
    }
    g1_set_layers(in.imeta);
    let ext = ext_at(imeta_ext(in));
    // `base_texel_hex` for the two tilings `unlit_bucket` lets through: none,
    // and a UV window (a sheet's cell, a tiled plane) without hexagons.
    let uv0 = surface_uv(in);
    let base_s = g1(0u, uv0);
    let emit_s = g1(5u, map_uv(in)).rgb;
    let duvdx = dpdx(uv0);
    let duvdy = dpdy(uv0);
    let flags = u32(in.rim.w + 0.5);
    var texel = base_s;
    if ((flags & 3u) == 1u) {
        let m = tile_flags_rotation(flags);
        let uv = m * ((uv0 - 0.5) * in.tile.xy) + 0.5 + in.tile.zw;
        texel = g1_grad(0u, uv, m * (duvdx * in.tile.xy), m * (duvdy * in.tile.xy));
    }
    let albedo = texel.rgb * in.color.rgb * in.vcolor.rgb;
    let emissive = in.emissive.rgb * in.emissive.a * emit_s;
    let alpha = in.color.a * texel.a * in.vcolor.a;
    let dissolving = ext_has(ext, EXT_DISSOLVE);
    let cut_a = select(alpha, texel.a * in.vcolor.a, dissolving);
    let cover = primed_depth < 0.5;
    if (cover && !ext_has(ext, EXT_BLEND) && (in.color.a >= 0.999 || dissolving) && cut_a < ext_cutoff(ext)) {
        discard;
    }
    if (cover && ext_has(ext, EXT_SINGLE_SIDED) && !front) {
        discard;
    }
    let pix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));
    let door = select(bayer4(pix), 1.0 - bayer4(pix), ext_has(ext, EXT_DITHER_INVERT));
    if (cover && ext_has(ext, EXT_DITHER_ALPHA) && alpha < 0.999 && door >= alpha) {
        discard;
    }
    if (cover && dissolving && dissolve_cut(ext, pix, in.color.a)) {
        discard;
    }
    if (cover && near_fade_cut(ext, in.view_pos, pix)) {
        discard;
    }
    let out_a = select(alpha, 1.0, ext_has(ext, EXT_DITHER_ALPHA) || dissolving);
    return vec4<f32>(surface_fog(ext, albedo + emissive, in.view_pos, pix), out_a);
}

// `fs`'s Physical shading over a custom shader's own albedo and normal — what
// FLSL's `litPbr` calls. The Material's normal map tilts `normal`, its
// roughness / metallic / occlusion maps scale its scalars, and the light is
// the same GGX key and point lights, sky reflection, SDF AO and rim. Kept to
// the same recipe as the Physical branch in `fs` above; change the two
// together. Glass (transmission) is left out: a custom surface draws in the
// pass it asks for, not the refraction pass.
fn surface_pbr(in: VsOut, front: bool, albedo: vec3<f32>, normal: vec3<f32>) -> vec3<f32> {
    let ext = ext_at(imeta_ext(in));
    let muv = map_uv(in);
    let geo_n = facing_normal(normalize(normal), front);
    let uv0 = surface_uv(in);
    var nmap_s = g1(1u, muv).xyz * 2.0 - 1.0;
    var rough_s = g1(2u, muv).g;
    var metal_s = g1(3u, muv).b;
    var ao_s = g1(4u, muv).r;
    // The same hex tiling `fs` reads its maps through (see `mat_hex`).
    let mh = mat_hex(in, uv0, dpdx(uv0), dpdy(uv0));
    if (mh.on) {
        nmap_s = hex_normal(mh, select(1.0, -1.0, ext.nstr < 0.0));
        rough_s = hex_map(2u, mh).g;
        metal_s = hex_map(3u, mh).b;
        ao_s = hex_map(4u, mh).r;
    }
    let n = mapped_normal(in, geo_n, muv, ext.nstr, nmap_s);
    let rough = clamp(ext.rough * rough_s, 0.045, 1.0);
    let metal = clamp(ext.metal * metal_s, 0.0, 1.0);
    let v = normalize(-in.view_pos);
    let pix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));
    let occ = scene_ao(in.view_pos, n);
    let ao_mat = mix(1.0, ao_s, clamp(ext.ostr, 0.0, 1.0));
    let ambient = gi_ambient(in.view_pos, n, g.ambient.rgb) * in.params.w * ao_mat;
    let f0 = mix(vec3<f32>(0.04), albedo, metal);
    let diffuse_albedo = albedo * (1.0 - metal);
    let kl = key_light_ggx(in.view_pos, n, v, f0, rough, pix);
    var lit = diffuse_albedo * (ambient + kl.diffuse) + kl.spec;
    let pl = point_ggx(in.view_pos, n, v, f0, rough, pix);
    lit += diffuse_albedo * pl.diffuse + pl.spec;
    let refl = ext.reflect * gi_only_gate();
    if (refl > 0.0) {
        lit += env_specular(in.view_pos, n, geo_n, v, f0, rough, pix, ao_mat) * refl;
    }
    let rim_f = pow(1.0 - max(dot(n, v), 0.0), 2.0) * in.params.y;
    lit += in.rim.rgb * rim_f;
    return lit * occ;
}

// Silhouette mask: solid 1.0 wherever the mesh covers a pixel. Rendered into a
// single-channel target; a post-pass edge-detects this into a selection outline
// that hugs the true silhouette (works for any shape).
@fragment
fn fs_mask(in: VsOut) -> @location(0) vec4<f32> {
    return vec4<f32>(1.0, 0.0, 0.0, 1.0);
}

// The see-through surfaces, depth only, into a target of their own: what a
// screen shader reads as `sceneSurfaceDepth`. The complement of `fs_depth`,
// which draws only what is solid. It writes where the surface's colour pass
// draws something: every pixel of a surface its own shader draws (as that pass
// does), every texel of glass its cutoff keeps, and every texel of a blended
// surface with any opacity at all, so a blended picture's empty border is not
// a surface.
@fragment
fn fs_surface_depth(in: VsOut, @builtin(front_facing) front: bool) {
    g1_set_layers(in.imeta);
    // The texel first: see `fs_depth` on uniform control flow.
    let texel_a = base_texel(in).a;
    let ext = ext_at(imeta_ext(in));
    let pix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));
    if (near_fade_cut(ext, in.view_pos, pix)) {
        discard;
    }
    if (ext_has(ext, EXT_SHADED)) {
        return;
    }
    if (ext_has(ext, EXT_SINGLE_SIDED) && !front) {
        discard;
    }
    let a = texel_a * in.color.a * in.vcolor.a;
    let blended = ext_has(ext, EXT_BLEND) || in.color.a < 0.999;
    if (a < select(ext_cutoff(ext), 0.004, blended)) {
        discard;
    }
}

// Depth-only prepass: writes depth for texels that are CERTAINLY opaque and
// discards the rest — conservative, so cutout/blended texels never wrongly
// occlude what's behind them (they simply don't prime the depth buffer). The
// primed depth early-z-kills hidden fragments in the color pass (whose shading
// marches the shadow field — the expensive part) and caps the raymarch per pixel.
@fragment
fn fs_depth(in: VsOut, @builtin(front_facing) front: bool) {
    // Which layers this surface reads, on the array build (nothing on this one).
    g1_set_layers(in.imeta);
    // The texel FIRST, before the terrain test below returns early. Sampling
    // with implicit derivatives is only legal in uniform control flow, and a
    // return taken on per-instance data makes everything after it non-uniform.
    // Native drivers never minded; a browser's WGSL compiler refuses the whole
    // module ("'textureSample' must only be called from uniform control flow"),
    // and it was the first shader the web build was refused on. Terrain pays
    // one sample of the default texture for it, and nothing changes in `fs`'s
    // own ordering — see the same rule spelled out at the top of `fs`.
    // Same tiled sampling as the color pass, so the conservative alpha test
    // sees the texels that will actually shade — INCLUDING painted alpha, or the
    // prepass would prime depth for fragments the color pass then blends away.
    let texel_a = base_texel(in).a;
    // Terrain is always opaque and its vcolor.a is a SLOT, not opacity — prime depth for it
    // unconditionally (else a hill wouldn't cap the raymarch and blobs would show through it).
    // The one exception is a chunk still dissolving in: priming depth for a
    // pixel the color pass then discards would punch a hole in whatever is behind it, so the
    // SAME test runs here. Identical inputs, identical result — see `fs`.
    if (imeta_terrain(in)) {
        if (in.color.a < 0.999 && ign(vec2<u32>(u32(in.clip.x), u32(in.clip.y))) > in.color.a) {
            discard;
        }
        return;
    }
    let a = texel_a * in.color.a * in.vcolor.a;
    let ext = ext_at(imeta_ext(in));
    let pix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));
    // The sun's shadow map draws through here too (`sun_extra.y` set). What
    // fades a surface for the CAMERA, its screen door and its near fade, does
    // not apply there: a wall faded so the player can see past it still
    // stands in the sunlight and still shades the room.
    let sun_view = g.sun_extra.y > 0.5;
    // Only the sun's view thins a shadow that fades with distance; the
    // surface itself is drawn whole for the camera.
    if (sun_view && cast_fade_cut(ext, in.view_pos, pix)) {
        discard;
    }
    // A surface its own shader draws is drawn whole, its alpha, its sides and
    // its screen door notwithstanding: the colour pass (`fs_flsl`) drops only
    // what its near fade cuts. So depth and the sun's shadow stand on the
    // same pixels, or a mouth whose vertex alpha carried shading drew but
    // primed no depth and cast no shadow.
    if (ext_has(ext, EXT_SHADED) && !ext_has(ext, EXT_BLEND)) {
        if (!sun_view && near_fade_cut(ext, in.view_pos, pix)) {
            discard;
        }
        return;
    }
    if (ext_has(ext, EXT_DISSOLVE)) {
        if (sun_view) {
            // The sun sees the band whole, as for a screen door below.
            let whole = texel_a * in.vcolor.a;
            if (!(whole >= 0.99 || (ext_cutoff(ext) == 0.0 && !ext_has(ext, EXT_BLEND))) || (ext_has(ext, EXT_SINGLE_SIDED) && !front)) {
                discard;
            }
            return;
        }
        // The colour pass's tests, in its order: cut on the picture's alpha,
        // then dissolve on the share.
        if (!ext_has(ext, EXT_BLEND) && texel_a * in.vcolor.a < ext_cutoff(ext)) {
            discard;
        }
        if (ext_has(ext, EXT_SINGLE_SIDED) && !front) {
            discard;
        }
        if (dissolve_cut(ext, pix, in.color.a)) {
            discard;
        }
        if (near_fade_cut(ext, in.view_pos, pix)) {
            discard;
        }
        return;
    }
    if (ext_has(ext, EXT_DITHER_ALPHA)) {
        if (sun_view) {
            // The whole surface, as if it were not fading: its picture's own
            // alpha still decides.
            let whole = texel_a * in.vcolor.a;
            if (!(whole >= 0.99 || (ext_cutoff(ext) == 0.0 && !ext_has(ext, EXT_BLEND))) || (ext_has(ext, EXT_SINGLE_SIDED) && !front)) {
                discard;
            }
            return;
        }
        // For the camera, the colour pass's own tests in its own order, so a
        // dithered surface primes depth for exactly the pixels it draws; every
        // pixel that survives them is drawn solid.
        if (!ext_has(ext, EXT_BLEND) && in.color.a >= 0.999 && a < ext_cutoff(ext)) {
            discard;
        }
        if (ext_has(ext, EXT_SINGLE_SIDED) && !front) {
            discard;
        }
        let door = select(bayer4(pix), 1.0 - bayer4(pix), ext_has(ext, EXT_DITHER_INVERT));
        if (a < 0.999 && door >= a) {
            discard;
        }
        if (near_fade_cut(ext, in.view_pos, pix)) {
            discard;
        }
        return;
    }
    // For the camera, the colour pass's own cut: an opaque instance draws
    // solid every texel at or past its material's cutoff (all of them at
    // cutoff 0), so it primes depth for exactly those, and the colour pass
    // can test depth EQUAL against them (`primed_depth`). The sun keeps the
    // certainly-opaque texels, as ever. A face the colour pass will drop
    // from behind must not prime depth either, or it would hide what is
    // behind it and draw nothing in its place.
    let drawn = in.color.a >= 0.999 && !ext_has(ext, EXT_BLEND) && a >= ext_cutoff(ext);
    let solid = select(a >= 0.99 || (in.color.a >= 0.999 && ext_cutoff(ext) == 0.0 && !ext_has(ext, EXT_BLEND)), drawn, !sun_view);
    if (!solid || (ext_has(ext, EXT_SINGLE_SIDED) && !front)) {
        discard;
    }
    if (!sun_view && near_fade_cut(ext, in.view_pos, pix)) {
        discard;
    }
}
