// 2D lighting — the deferred pass.
//
// Two stages:
//
//   1. `vs_fill` / `fs_fill` write a G-buffer for the flat surfaces only:
//      albedo + coverage, and a second target carrying the surface's SORTING
//      RANK (and, later, its normal). The rank rides the geometry rather than a
//      uniform because a light reaches a set of layers, and the accumulation
//      below has to know which layer each pixel belongs to.
//
//   2. `vs_full` / `fs_darken` + `fs_brighten` read it back and apply every 2D
//      light that reaches that pixel's layer — as a **difference** against what
//      the raster pass already drew, never as a redraw.
//
// Stage 2 re-emits the G-buffer's depth as `frag_depth`, so 3D geometry standing
// in front of a flat surface still occludes it. Without that the composite would
// paint lit tiles over anything drawn between them and the camera.
//
// ## Why a difference, and not `over`
//
// A composite that writes `albedo * light` over the frame at the surface's
// own alpha is exact for an opaque surface and blends a translucent one
// twice: the raster pass has already put `C·a + B·(1-a)` there, and
// compositing `C·light` over that again lands at an effective alpha of
// `1 - (1-a)²`. A sprite authored at 0.5 would reach the screen at 0.75 and
// one at 0.72 at 0.92, with the source and the Inspector both saying 0.72.
//
// So this pass never contributes colour of its own. It adds
//
//     delta = C·a·(light - 1)
//
// which is exactly the difference between the frame that exists and the frame
// that should. `a = 1` gives `C·light`, unchanged from before. `light = 1` gives
// zero — the pass is an identity wherever no light reaches, whatever the
// material was. And a translucent surface keeps the alpha its author typed.
//
// The delta is signed and a fixed-point target clamps a negative source to zero
// before blending, so it goes out as two non-negative halves: `fs_darken`
// through a `ReverseSubtract` pipeline and `fs_brighten` through an additive
// one. Per channel, because a warm light darkens blue while it brightens red.
//
// This is also why `C` and `a` in the G-buffer must be exactly what the raster
// pass drew — the gather forces every 2D-lit surface onto the raster pass's
// UNLIT path so that they are (`render_frame.rs`). A surface shaded by the 3D
// sun and then corrected by this delta would be corrected by the wrong amount.

struct Fill {
    view_proj: mat4x4<f32>,
};

@group(0) @binding(0) var<uniform> f: Fill;
@group(1) @binding(0) var albedo_tex: texture_2d<f32>;
@group(1) @binding(1) var albedo_samp: sampler;
// The material's normal map, the second of the five surface slots the raster
// pass binds. A material without one binds a flat (0.5, 0.5, 1) here, so this
// pass needs no "is there a normal map" flag that could disagree with it.
@group(1) @binding(2) var normal_tex: texture_2d<f32>;
@group(1) @binding(3) var normal_samp: sampler;

struct FillIn {
    @location(0) pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) m0: vec4<f32>,
    @location(4) m1: vec4<f32>,
    @location(5) m2: vec4<f32>,
    @location(6) m3: vec4<f32>,
    @location(7) tint: vec4<f32>,   // rgb tint, a = opacity
    @location(8) info: vec4<f32>,   // x = sorting rank, y = casts, z = tiling flags
    @location(9) tile: vec4<f32>,   // uv mode: count.xy, offset.xy
};

struct FillOut {
    // `@invariant`, and it is not optional. The composite re-emits this pass's
    // depth and depth-tests it against the depth the RASTER pass wrote for the
    // very same triangles. Without invariance the two pipelines may contract or
    // reassociate the same multiply differently, land a few ULPs apart, and
    // then `LessEqual` flips between pass and fail as the camera moves — which
    // reads as the tilemap blinking in and out. The raster pass marks its own
    // clip position invariant for exactly this reason (`raster.wgsl`), and this
    // pass has to make the same promise or the promise is worthless.
    @invariant @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) tint: vec4<f32>,
    @location(2) info: vec4<f32>,
    // How the art's own x and y axes land on screen: the model's turn and
    // mirror, then the tile's own turn. A normal map is drawn in the art's
    // axes, so its tilt has to be turned the same way the picture was.
    @location(3) axis_x: vec2<f32>,
    @location(4) axis_y: vec2<f32>,
};

@vertex
fn vs_fill(in: FillIn) -> FillOut {
    let model = mat4x4<f32>(in.m0, in.m1, in.m2, in.m3);
    // The model matrix is already camera-relative, exactly as the
    // raster pass builds it — the two are fed from ONE gather, so a flat surface
    // lands on the same pixels in both or neither.
    let world = model * vec4<f32>(in.pos, 1.0);
    var out: FillOut;
    out.clip = f.view_proj * world;
    // **The same UV window the raster pass samples through.** One cell of a
    // spritesheet IS this transform, so a G-buffer that skipped it wrote the
    // whole sheet where the colour pass had written one frame — and the delta
    // composite then subtracted one picture from a different one, which reads
    // as a squashed copy of the sheet laid over the sprite.
    //
    // Done here rather than in the fragment, which is where `raster.wgsl` does
    // it: the mode-1 window is affine in UV, so transforming the three corners
    // and interpolating is exact, and the sample keeps its implicit derivatives
    // (no `textureSampleGrad`) because the result still varies affinely.
    // Mode 2 (triplanar) needs a local position this pass does not carry and
    // never applies to a flat 2D surface, so it samples untransformed — the
    // same thing it did before this window existed.
    let flags = u32(in.info.z + 0.5);
    var ax = normalize(in.m0.xy + vec2<f32>(1e-12, 0.0));
    var ay = normalize(in.m1.xy + vec2<f32>(0.0, 1e-12));
    if ((flags & 3u) == 1u) {
        let m = tile_flags_rotation(flags);
        let c = m[0].x;
        let sn = m[0].y;
        out.uv = m * ((in.uv - 0.5) * in.tile.xy) + 0.5 + in.tile.zw;
        // The UV turned by `rot` means the art turned the other way on the
        // quad, and a negative count is a mirror.
        let inv = mat2x2<f32>(vec2<f32>(c, -sn), vec2<f32>(sn, c));
        let flip = vec2<f32>(sign(in.tile.x + 1e-12), sign(in.tile.y + 1e-12));
        let tx = inv * vec2<f32>(flip.x, 0.0);
        let ty = inv * vec2<f32>(0.0, flip.y);
        let nx = ax * tx.x + ay * tx.y;
        let ny = ax * ty.x + ay * ty.y;
        ax = nx;
        ay = ny;
    } else {
        out.uv = in.uv;
    }
    out.axis_x = ax;
    out.axis_y = ay;
    out.tint = in.tint;
    out.info = in.info;
    return out;
}

struct GBuffer {
    @location(0) albedo: vec4<f32>,
    @location(1) surface: vec4<f32>,
};

@fragment
fn fs_fill(in: FillOut) -> GBuffer {
    return fill(in);
}

// The front layer's depth, for the second fill below.
@group(2) @binding(2) var front_depth: texture_2d<f32>;

/// The **second** layer: for each pixel, the nearest surface behind the one
/// `fs_fill` kept there — the background an anti-aliased edge or a
/// translucent sprite lets through.
///
/// The raster pass put `C·a + B·(1-a)` on screen at such a pixel, and the
/// front layer alone holds only `C` and `a`: the background's share `B·(1-a)`
/// would never be lit, and every soft edge over a lit surface would keep a
/// rim of unlit background — pale in a dark scene, dark under a bright
/// light. A depth peel: the same geometry again, keeping only what lies
/// strictly behind the front layer.
@fragment
fn fs_fill_back(in: FillOut) -> GBuffer {
    // Sampled first, in uniform control flow: the discard below would make
    // every implicit-derivative sample after it non-uniform.
    let g = fill(in);
    // The front surface itself lands on exactly its own depth (both passes
    // are `@invariant`), and anything nearer is not behind it. Nor is a
    // solid surface's cut-out texel: the raster pass drew nothing there.
    if (in.clip.z <= textureLoad(front_depth, vec2<i32>(in.clip.xy), 0).x || g.albedo.a < 0.0) {
        discard;
    }
    return g;
}

/// Where the `others` casters are: each pixel the latest-layer `others` caster
/// drawn there, whatever is in front of it, through a `Max` blend.
@fragment
fn fs_others(in: FillOut) -> @location(0) vec4<f32> {
    let g = fill(in);
    if (!is_others(in.info.y) || g.albedo.a < 0.0) {
        discard;
    }
    return vec4<f32>((clamp(in.info.x, 0.0, 63.0) + 1.0) / 64.0, 0.0, 0.0, 0.0);
}

/// What a surface writes into the G-buffer at one pixel.
fn fill(in: FillOut) -> GBuffer {
    var tex = textureSample(albedo_tex, albedo_samp, in.uv);
    var nt = textureSample(normal_tex, normal_samp, in.uv).xy * 2.0 - 1.0;
    // A hex-tiled UV material (`Tiling::Uv { antitile }`): the same taps and
    // weights the raster pass blends (`mat_hex` there), so the G-buffer holds
    // the picture the colour pass drew. Each tap's normal tilt is turned back
    // into the surface's own UV axes before the blend (`hex_normal` there).
    let flags = u32(in.info.z + 0.5);
    let amount = tile_flags_antitile(flags);
    let gx = dpdx(in.uv);
    let gy = dpdy(in.uv);
    if ((flags & 3u) == 1u && amount > 0.0) {
        let h = hex_taps(in.uv, amount);
        let c1 = textureSampleGrad(albedo_tex, albedo_samp, h.uv1, h.r1 * gx, h.r1 * gy);
        let c2 = textureSampleGrad(albedo_tex, albedo_samp, h.uv2, h.r2 * gx, h.r2 * gy);
        let c3 = textureSampleGrad(albedo_tex, albedo_samp, h.uv3, h.r3 * gx, h.r3 * gy);
        let ww = hex_weights(c1, c2, c3, h.w);
        tex = c1 * ww.x + c2 * ww.y + c3 * ww.z;
        let n1 = transpose(h.r1) * (textureSampleGrad(normal_tex, normal_samp, h.uv1, h.r1 * gx, h.r1 * gy).xy * 2.0 - 1.0);
        let n2 = transpose(h.r2) * (textureSampleGrad(normal_tex, normal_samp, h.uv2, h.r2 * gx, h.r2 * gy).xy * 2.0 - 1.0);
        let n3 = transpose(h.r3) * (textureSampleGrad(normal_tex, normal_samp, h.uv3, h.r3 * gx, h.r3 * gy).xy * 2.0 - 1.0);
        nt = n1 * ww.x + n2 * ww.y + n3 * ww.z;
    }
    let c = tex * in.tint;
    // How the raster pass drew this texel: a blended surface by its alpha, a
    // solid one (`w` = -1 - its cutoff) whole where its alpha reaches the
    // cutoff and not at all below it — and at a cutoff of 0 whole everywhere.
    let solid_cut = -in.info.w - 1.0;
    let solid = in.info.w < -0.5;
    // A tilemap is mostly holes. Discarding rather than writing a transparent
    // pixel keeps the empty squares out of the G-buffer's depth as well as its
    // colour, so a light shining through a gap is not stopped by the gap.
    if (c.a < 0.004 && !(solid && solid_cut <= 0.0)) {
        discard;
    }
    var g: GBuffer;
    // `a` carries both the share of the pixel the raster pass gave this
    // surface and the art's own alpha, which is what a translucent caster
    // stops light by — see `coverage` and `art_alpha`.
    var a = c.a;
    if (solid) {
        a = select(-c.a, 2.0 + c.a, c.a >= solid_cut);
    }
    g.albedo = vec4<f32>(c.rgb, a);
    // The normal map's tilt, in screen x/y. Texture v runs down the art while
    // the art's y axis runs up, hence the minus.
    let n = in.axis_x * nt.x - in.axis_y * nt.y;
    // r = rank, quantized to the 64 ranks a sorting layer can have (the layer
    // step is 1/64 — see `floptle_core::SORT_LAYER_STEP`). gb = the surface
    // normal, flat until normal maps land: (0.5, 0.5) decodes to +Z. a = does
    // this surface block light, which is what the shadow march reads.
    //
    // It matters that this is written by the geometry and cleared to zero: the
    // holes in a tilemap never reach here at all (the discard above), so "no
    // surface" and "a surface that does not cast" are the same answer and
    // neither stops a light.
    g.surface = vec4<f32>(clamp(in.info.x, 0.0, 63.0) / 63.0, clamp(n * 0.5 + 0.5, vec2<f32>(0.0), vec2<f32>(1.0)), in.info.y);
    return g;
}

/// An occluder's mark: "light stops here" in the surface target's alpha, and
/// nothing else — the pipeline's write masks keep every other channel as the
/// fill left it.
@fragment
fn fs_occlude(in: FillOut) -> GBuffer {
    var g: GBuffer;
    g.albedo = vec4<f32>(0.0);
    g.surface = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    return g;
}

// ---- accumulation -----------------------------------------------------------

struct Lights {
    // x = how many lights, y = 1 when the pass should run at all, z = the most
    // steps the shadow march may take (0 = nothing in this frame casts, so the
    // march never runs and the pass costs what it did before shadows existed),
    // w = 1 when casters stop light by their alpha (the project's setting).
    count: vec4<f32>,
    // rgb = the flat ambient every 2D surface gets. Without it an unlit scene
    // with no lights in it would come out black, which reads as the feature
    // having broken the game rather than as "there are no lights".
    ambient: vec4<f32>,
    // Clip → camera-relative world, to put a G-buffer pixel back in the scene.
    inv_view_proj: mat4x4<f32>,
    // …and back, to find where a light IS on screen for the shadow march.
    view_proj: mat4x4<f32>,
    // xy = the viewport in pixels. Not the G-buffer's size — that only ever
    // grows, and one renderer serves several viewports in a frame.
    viewport: vec4<f32>,
    // xy = the sorting ranks with a caster anywhere in the frame, a bit each;
    // z = how many peeled layers behind the front one are left out (0..2).
    casters: vec4<u32>,
    // xyz = camera-relative position, w = range.
    pos: array<vec4<f32>, 16>,
    // rgb = colour × intensity.
    color: array<vec4<f32>, 16>,
    // x = inner radius, y = exponent, z = how much of the light a caster stops
    // (0 = it passes through), w = how far above the plane it sits, for normal maps.
    falloff: array<vec4<f32>, 16>,
    // A bitmask over sorting-layer RANK: bit r of word r/32 set = this light
    // reaches rank r. All four words are used, because a uniform array's stride
    // is 16 bytes whatever we put in it and one word would cover only 32 of the
    // 64 ranks a sorting layer can have.
    mask: array<vec4<u32>, 16>,
    // xy = the way the light travels, in the plane (a sun's direction, a spot
    // lamp's aim); z/w = cos of the cone's outer/inner half-angle, z = -1 for
    // no cone.
    aim: array<vec4<f32>, 16>,
    // What the light shines from: xy = half size along its own axes, z = a
    // radius it is swollen by (a disk, a tube), w = 0 a point, 1 an area,
    // 2 a window shaft along aim.xy.
    shape: array<vec4<f32>, 16>,
    // xy = the shape's own x axis in the plane.
    axis: array<vec4<f32>, 16>,
};

@group(0) @binding(0) var<uniform> L: Lights;
@group(1) @binding(0) var g_albedo: texture_2d<f32>;
@group(1) @binding(1) var g_surface: texture_2d<f32>;
@group(1) @binding(2) var g_depth: texture_2d<f32>; // the depth, bound as a float: GLSL cannot fetch from a depth sampler
// The second layer (`fs_fill_back`): the nearest surface behind each pixel's
// front one, in the same three shapes. `fs_fill_back` also fills the third,
// peeled against this one's depth instead of the front's.
@group(1) @binding(3) var b_albedo: texture_2d<f32>;
@group(1) @binding(4) var b_surface: texture_2d<f32>;
@group(1) @binding(5) var b_depth: texture_2d<f32>;
// The `others` caster under each pixel, at any depth: (rank + 1) / 64 of the
// latest layer's, 0 for none (`fs_others`).
@group(1) @binding(6) var g_others: texture_2d<f32>;
// The third layer: the nearest surface behind the second, the same peel again.
@group(1) @binding(7) var c_albedo: texture_2d<f32>;
@group(1) @binding(8) var c_surface: texture_2d<f32>;
@group(1) @binding(9) var c_depth: texture_2d<f32>;
// Which sorting ranks have a caster anywhere in each BLOCK × BLOCK square of
// the frame, as a 64-bit set — written by `fs_casters` from `g_surface`, read
// by the march to step over whole squares nothing in can stop the light.
@group(2) @binding(0) var g_casters: texture_2d<u32>;
// The same, a level up: each texel the union of FAR × FAR of the squares above,
// so open air is crossed a big square at a time (`fs_casters_far`).
@group(2) @binding(1) var g_casters_far: texture_2d<u32>;

/// The side of one square of the caster map, in pixels.
const BLOCK: i32 = 8;
/// The side of one square of the far map, in squares of the near one.
const FAR: i32 = 8;

struct FullOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

/// One triangle covering the screen — the same trick every full-screen pass in
/// this renderer uses, so there is no quad seam down the middle.
@vertex
fn vs_full(@builtin(vertex_index) vid: u32) -> FullOut {
    var out: FullOut;
    let x = f32((vid << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vid & 2u) * 2.0 - 1.0;
    out.clip = vec4<f32>(x, -y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, (y + 1.0) * 0.5);
    return out;
}

struct LitOut {
    @location(0) color: vec4<f32>,
    // Re-emitting the flat surface's own depth is what lets 3D geometry in front
    // of it win the depth test. A composite that wrote no depth would paint over
    // anything between the tiles and the camera.
    @builtin(frag_depth) depth: f32,
};

/// The signed correction this pixel needs, and the depth to emit with it.
///
/// `C·a·(light - 1)`: what the frame should hold, minus what the raster pass put
/// there. Zero wherever no light reaches — see the header.
struct Delta {
    rgb: vec3<f32>,
    depth: f32,
};

/// Does light `i` reach a surface on sorting rank `r`?
///
/// Split across the mask's four words: a rank of 40 is bit 8 of word 1, and
/// shifting by 40 would be an out-of-range shift rather than a big number.
fn reaches(i: u32, r: u32) -> bool {
    return (L.mask[i][r >> 5u] & (1u << (r & 31u))) != 0u;
}

/// Rank `r` as a bit of a 64-bit set held in two words, the shape the caster
/// map and a light's mask share.
fn rank_bit(r: u32) -> vec2<u32> {
    let b = 1u << (r & 31u);
    return select(vec2<u32>(b, 0u), vec2<u32>(0u, b), r >= 32u);
}

/// The caster map: one texel per BLOCK × BLOCK square, the set of sorting
/// ranks with a surface that casts anywhere in it. Built once per frame from
/// the G-buffer, for every light and every pixel to share.
///
/// Conservative by construction: a rank is in a square's set if any texel of
/// it casts at all, whatever its alpha, so the march can only ever skip a
/// square in which every sample would have read "nothing here".
@fragment
fn fs_casters(in: FullOut) -> @location(0) vec4<u32> {
    let base = vec2<i32>(in.clip.xy) * BLOCK;
    let dims = vec2<i32>(textureDimensions(g_surface));
    var bits = vec2<u32>(0u);
    for (var y = 0; y < BLOCK; y = y + 1) {
        for (var x = 0; x < BLOCK; x = x + 1) {
            let p = base + vec2<i32>(x, y);
            if (p.x < dims.x && p.y < dims.y) {
                let g = textureLoad(g_surface, p, 0);
                if (g.a > 0.25) {
                    bits = bits | rank_bit(u32(round(g.r * 63.0)));
                }
            }
        }
    }
    return vec4<u32>(bits, 0u, 0u);
}

/// The far map: the near map's sets OR-ed over FAR × FAR of its squares.
@fragment
fn fs_casters_far(in: FullOut) -> @location(0) vec4<u32> {
    let base = vec2<i32>(in.clip.xy) * FAR;
    let dims = vec2<i32>(textureDimensions(g_casters));
    var bits = vec2<u32>(0u);
    for (var y = 0; y < FAR; y = y + 1) {
        for (var x = 0; x < FAR; x = x + 1) {
            let p = base + vec2<i32>(x, y);
            if (p.x < dims.x && p.y < dims.y) {
                bits = bits | textureLoad(g_casters, p, 0).xy;
            }
        }
    }
    return vec4<u32>(bits, 0u, 0u);
}

/// How bright light `i` is at distance `d` — the authorable ramp.
///
/// Full brightness out to the inner radius, then falling to exactly zero at the
/// range. A real edge and not an inverse-square tail that never quite ends and
/// quietly costs every pixel on screen.
///
/// The `exp == 2` branch is not an optimization, it is the compatibility
/// promise: `pow(x, 2.0)` and `x * x` are allowed to land a ULP apart, and every
/// light written before this was authorable arrives here with an exponent of 2.
fn falloff_at(i: u32, d: f32) -> f32 {
    let range = max(L.pos[i].w, 1e-4);
    let inner = clamp(L.falloff[i].x, 0.0, range * 0.999);
    let x = clamp((range - d) / (range - inner), 0.0, 1.0);
    let e = max(L.falloff[i].y, 0.01);
    if (e == 2.0) {
        return x * x;
    }
    return pow(x, e);
}

/// The point of light `i`'s shape nearest `p`, in the plane: `p` itself when
/// it is inside. The shape is a box along the light's own axes, swollen by a
/// radius — a rect, a disk and a tube are all this one thing.
fn nearest_on_shape(i: u32, p: vec2<f32>) -> vec2<f32> {
    let ax = L.axis[i].xy;
    let ay = vec2<f32>(-ax.y, ax.x);
    let rel = p - L.pos[i].xy;
    let o = vec2<f32>(dot(rel, ax), dot(rel, ay));
    var q = clamp(o, -L.shape[i].xy, L.shape[i].xy);
    let off = o - q;
    let len = length(off);
    let r = L.shape[i].z;
    if (len > r) {
        q = q + off * (r / len);
    } else {
        q = o;
    }
    return L.pos[i].xy + ax * q.x + ay * q.y;
}

/// A window's shaft at `p`: `x` = how far past the window `p` is along the
/// light's travel (0 inside it), `y` = how far back towards the sun the far
/// side of the window is, and `z` = 1 when `p` is in the shaft at all.
///
/// The shaft is every point whose line back towards the sun crosses the
/// shape. Its width is exact for the swollen box (the box's shadow on the
/// perpendicular, plus the radius); the distances treat the radius as part of
/// the box, which only moves where a round window's falloff starts.
fn window_shaft(i: u32, p: vec2<f32>, travel: vec2<f32>) -> vec3<f32> {
    let ax = L.axis[i].xy;
    let ay = vec2<f32>(-ax.y, ax.x);
    let rel = p - L.pos[i].xy;
    let h = L.shape[i].xy;
    let r = L.shape[i].z;
    let n = vec2<f32>(-travel.y, travel.x);
    let half_width = h.x * abs(dot(n, ax)) + h.y * abs(dot(n, ay)) + r;
    // Back along the ray, in the shape's own frame: a slab test against the
    // box, swollen by the radius.
    let o = vec2<f32>(dot(rel, ax), dot(rel, ay));
    var dir = -vec2<f32>(dot(travel, ax), dot(travel, ay));
    dir = select(dir, vec2<f32>(1e-6), abs(dir) < vec2<f32>(1e-6));
    let hb = h + vec2<f32>(r);
    let t1 = (-hb - o) / dir;
    let t2 = (hb - o) / dir;
    let near = max(min(t1.x, t2.x), min(t1.y, t2.y));
    let far = min(max(t1.x, t2.x), max(t1.y, t2.y));
    let inside = abs(dot(rel, n)) <= half_width && far >= max(near, 0.0);
    return vec3<f32>(max(near, 0.0), max(far, 0.0), select(0.0, 1.0, inside));
}

/// Where a camera-relative point lands on screen, in pixels, and whether it
/// is in front of the eye at all (`z` = 1).
fn to_screen(at: vec3<f32>) -> vec3<f32> {
    let lc = L.view_proj * vec4<f32>(at, 1.0);
    if (lc.w <= 0.0) {
        return vec3<f32>(0.0);
    }
    let lndc = lc.xy / lc.w;
    return vec3<f32>((lndc.x * 0.5 + 0.5) * L.viewport.x, (0.5 - lndc.y * 0.5) * L.viewport.y, 1.0);
}

/// Is light `i` stopped by something between it and this pixel?
///
/// The G-buffer already holds every flat surface in the frame, and its `a`
/// channel says which of them cast — so occlusion is a walk along the segment
/// from this pixel to the light's own pixel, sampling that channel. **Nothing is
/// built per light**, which is the property this had to have: every light in a
/// game moves, and a design that re-baked geometry when one did would be
/// unusable however fast it was standing still.
///
/// Three things it has to get right:
///
/// * **The layer mask applies to the occluder too.** A light that skips a
///   background must not be *blocked* by it — that would be the worst of both,
///   an unlit surface throwing a shadow.
/// * **A caster does not shadow itself.** The march leaves the run of solid
///   pixels it starts inside before it begins testing, so the face of a wall
///   turned towards a light is lit and only what is behind it goes dark.
/// * **It never marches past the light.** The segment ends there, so a caster
///   on the far side of a lamp does not shade the near side.
///
/// `ignore` is a set of sorting ranks (one bit per rank, the caster map's
/// shape) whose casters this receiver is never shaded by. It holds the
/// receiver's own layer when it casts `others`: every caster on that layer is
/// then passed through, the surface's own body among them, so a big painted
/// surface does not shade itself in streaks wherever its art has a soft-edged
/// detail line to "leave" through.
///
/// ## What it costs
///
/// One sample per pixel of the segment is the rule the picture depends on, but
/// most of a long segment crosses open air — a sun's shadow is traced a
/// quarter of the screen, from every lit pixel. So the walk reads the caster
/// maps first: a square with nothing in it this light could be stopped by is
/// stepped over whole, to the first sample past it — a 64-pixel one where the
/// far map allows, else an 8-pixel one. Every sample skipped is
/// one that would have read "nothing here", and the march does for a run of
/// those exactly what it does for one, so the answer is the same to the bit
/// and only the work changes. A light with no caster it can meet at all, and a
/// segment that leaves the frame, stop there.
fn occluded(i: u32, origin_px: vec2<f32>, light_px: vec2<f32>, steps: f32, self_casts: bool, ignore: vec2<u32>) -> f32 {
    if (steps < 1.0 || L.falloff[i].z <= 0.0) {
        return 0.0;
    }
    // The ranks that can stop this light for this receiver: on a layer it
    // reaches, not ignored, and with a caster somewhere in the frame.
    let want = L.mask[i].xy & frame_casters() & ~ignore;
    if (all(want == vec2<u32>(0u))) {
        return 0.0;
    }
    let seg = light_px - origin_px;
    // One sample per pixel of the segment, up to the budget. A fixed count
    // spread over the whole length sampled a far light's segment every dozen
    // pixels, so neighbouring pixels disagreed about a thin wall and the floor
    // streaked in lines fanning out from the lamp.
    // `viewport.z` spaces the samples that many pixels apart: the Lighting
    // node's 2D shadow quality, 1 (every pixel) unless it was turned down.
    let n = i32(min(ceil(length(seg) / max(L.viewport.z, 1.0)), steps));
    let per = 1.0 / f32(n + 1);
    let frame = vec2<i32>(L.viewport.xy);
    let translucent = L.count.w > 0.5;
    var left_self = !self_casts;
    // What gets through, and the most opaque texel of the caster being
    // crossed: a caster stops light once, by its densest part, so a solid
    // wall stops it all however thick, a curtain stops its alpha's share, and
    // two curtains one after the other stop more than one.
    var through = 1.0;
    var run = 0.0;
    var s = 1;
    loop {
        if (s > n) {
            break;
        }
        let p = vec2<i32>(floor(origin_px + seg * (f32(s) * per)));
        // Off the frame: the G-buffer holds nothing there, and a straight
        // segment that has left a rectangle does not come back into it.
        if (any(p < vec2<i32>(0)) || any(p >= frame)) {
            break;
        }
        // The biggest square around this sample with nothing in it that can
        // stop the light: a far one, else a near one, else none.
        var size = 0;
        var corner = vec2<i32>(0);
        let far_blk = p / (BLOCK * FAR);
        if (all((textureLoad(g_casters_far, far_blk, 0).xy & want) == vec2<u32>(0u))) {
            size = BLOCK * FAR;
            corner = far_blk * size;
        } else {
            let blk = p / BLOCK;
            if (all((textureLoad(g_casters, blk, 0).xy & want) == vec2<u32>(0u))) {
                size = BLOCK;
                corner = blk * BLOCK;
            }
        }
        if (size > 0) {
            // Nothing in this square can stop the light. Every sample in it
            // reads empty, so jump to the first one past it and do once what
            // an empty sample does.
            let lo = vec2<f32>(corner);
            let hi = lo + f32(size);
            var t = 2.0;
            if (seg.x > 0.0) {
                t = min(t, (hi.x - origin_px.x) / seg.x);
            } else if (seg.x < 0.0) {
                t = min(t, (lo.x - origin_px.x) / seg.x);
            }
            if (seg.y > 0.0) {
                t = min(t, (hi.y - origin_px.y) / seg.y);
            } else if (seg.y < 0.0) {
                t = min(t, (lo.y - origin_px.y) / seg.y);
            }
            var next = i32(ceil(t * f32(n + 1)));
            // A rounding error can put the boundary one sample late; the
            // sample before it is the one to land on if it is already out.
            if (next - 1 > s) {
                let q = vec2<i32>(floor(origin_px + seg * (f32(next - 1) * per)));
                if (any(q < corner) || any(q >= corner + size)) {
                    next = next - 1;
                }
            }
            s = max(next, s + 1);
            left_self = true;
            through = through * (1.0 - run);
            run = 0.0;
            continue;
        }
        s = s + 1;
        let g = textureLoad(g_surface, p, 0);
        // `a` is set only where a surface that casts was written. Empty space —
        // the holes a tilemap is mostly made of — never blocks anything,
        // because `fs_fill` discards there rather than writing a clear pixel.
        let r = u32(round(g.r * 63.0));
        var solid = g.a > 0.25 && any((rank_bit(r) & want) != vec2<u32>(0u));
        // A tilemap's solid square (a full 1) stops light whatever is drawn
        // under it; anything else, under the setting, by its own alpha.
        var alpha = 1.0;
        if (solid && translucent && g.a < 0.875) {
            alpha = art_alpha(textureLoad(g_albedo, p, 0).a);
            solid = alpha >= 0.05;
        }
        if (!left_self) {
            // Still inside our own body. Everything up to leaving it is ours.
            left_self = !solid;
            continue;
        }
        if (solid) {
            if (alpha >= 0.996) {
                return 1.0;
            }
            run = max(run, alpha);
        } else if (run > 0.0) {
            through = through * (1.0 - run);
            run = 0.0;
        }
    }
    through = through * (1.0 - run);
    return 1.0 - through;
}

/// The share of a pixel the raster pass gave a G-buffer surface, from its
/// albedo's `a`: a blended surface's alpha as it is (0..1); a solid one drawn
/// whole (2 + its alpha, 2..3); a solid one cut out there (minus its alpha).
fn coverage(a: f32) -> f32 {
    return select(clamp(a, 0.0, 1.0), 1.0, a > 1.5);
}

/// The art's own alpha at a G-buffer texel, whichever way it was drawn: what
/// a translucent caster stops light by.
fn art_alpha(a: f32) -> f32 {
    return select(abs(a), a - 2.0, a > 1.5);
}

/// `shadow_2d: others`, as the G-buffer's surface alpha stores it: a half.
fn is_others(a: f32) -> bool {
    return a > 0.375 && a < 0.625;
}

/// The ranks with any caster in this frame, stamped by `light2d_pass`.
fn frame_casters() -> vec2<u32> {
    return L.casters.xy;
}

fn shade(in: FullOut) -> Delta {
    let px = vec2<i32>(in.clip.xy);
    let alb = textureLoad(g_albedo, px, 0);
    let cov = coverage(alb.a);
    var out: Delta;
    if (art_alpha(alb.a) < 0.004 && cov < 0.004) {
        // No flat surface here. Depth 1.0 puts the fragment behind everything,
        // so the depth test rejects it and the scene underneath is untouched.
        out.rgb = vec3<f32>(0.0);
        out.depth = 1.0;
        return out;
    }
    let surf = textureLoad(g_surface, px, 0);
    let depth = textureLoad(g_depth, px, 0).x;
    let back_surf = textureLoad(b_surface, px, 0);
    // Standing on an `others` caster: a tuft of grass drawn over painted
    // ground, a sign on a wall. The surface's trace starts inside that
    // caster's body, hidden behind it however many layers down, and leaves
    // through it — so it passes through that caster's layer exactly as the
    // caster itself does, and is lit like the ground it stands on. Whatever
    // lies behind the ground is still in its shadow: the ground covers it, so
    // it is never the surface in front here.
    var under = vec2<u32>(0u);
    let others = u32(round(textureLoad(g_others, px, 0).r * 64.0));
    if (others > 0u) {
        under = rank_bit(others - 1u);
    }
    let acc = light_on(in.clip.xy, in.uv, surf, depth, under, false);
    // Premultiplied by the surface's own alpha, because that is exactly the
    // share of this pixel the raster pass gave it.
    var rgb = alb.rgb * cov * (acc - vec3<f32>(1.0));
    // The other `1 - a` is whatever the front surface lets through. When that
    // is another flat surface — the background behind an anti-aliased edge,
    // the floor under a translucent sprite — it is lit for its share too, by
    // its own layer's lights, or the edge keeps a rim of unlit background.
    // Nothing flat behind (the sky, a 3D model) and it is left alone.
    // `casters.z` is how many of the layers behind the front one the quality
    // leaves out (Raster::set_light2d_quality): their targets were not filled.
    if (cov < 0.996 && L.casters.z < 2u) {
        let back = textureLoad(b_albedo, px, 0);
        let back_cov = coverage(back.a);
        if (back_cov >= 0.004) {
            // Its shadow trace starts under the front surface, which hangs in
            // front of it rather than between it and the light: when that
            // casts, the trace leaves it first, as a caster leaves its own body.
            let bacc = light_on(in.clip.xy, in.uv, back_surf, textureLoad(b_depth, px, 0).x, vec2<u32>(0u), surf.a > 0.25);
            rgb = rgb + back.rgb * back_cov * (1.0 - cov) * (bacc - vec3<f32>(1.0));
            // And what the back surface lets through in turn. Two soft edges
            // overlapping over a background — the parts of a character on one
            // layer — leave most of the pixel to the background, and lit for
            // only two of the three shares the background kept its unlit
            // colour there, a bright speck in the dark. Only these pixels pay
            // for the third light.
            if (back_cov < 0.996 && L.casters.z < 1u) {
                let third = textureLoad(c_albedo, px, 0);
                let third_cov = coverage(third.a);
                if (third_cov >= 0.004) {
                    let cacc = light_on(in.clip.xy, in.uv, textureLoad(c_surface, px, 0), textureLoad(c_depth, px, 0).x, vec2<u32>(0u), surf.a > 0.25 || back_surf.a > 0.25);
                    rgb = rgb + third.rgb * third_cov * (1.0 - back_cov) * (1.0 - cov) * (cacc - vec3<f32>(1.0));
                }
            }
        }
    }
    out.rgb = rgb;
    out.depth = depth;
    return out;
}

/// The light a G-buffer surface ends up under — the base light plus every 2D
/// light that reaches its layer and is not stopped on the way — at screen
/// pixel `px` (`uv` the same point in 0..1). `under` is a set of ranks whose
/// casters it passes through besides its own layer's when it casts `others`;
/// `inside` that its trace starts inside a caster it is not, to be left first.
fn light_on(px: vec2<f32>, uv: vec2<f32>, surf: vec4<f32>, depth: f32, under: vec2<u32>, inside: bool) -> vec3<f32> {
    let rank = u32(round(surf.r * 63.0));

    // Put the pixel back in the world so distance to a light means something.
    let ndc = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, depth, 1.0);
    let p = L.inv_view_proj * ndc;
    let world = p.xyz / p.w;

    // The surface's tilt, from its normal map. Flat — every surface without a
    // normal map — is (0, 0, 1).
    // An 8-bit target stores the flat 0.5 as 128/255, a hair off centre, so
    // anything within one step of flat is flat: exactly, so the relief below is
    // exactly 1 and a surface without a normal map is untouched.
    var nxy = surf.gb * 2.0 - 1.0;
    let flat = dot(nxy, nxy) < 2.0e-4;
    if (flat) {
        nxy = vec2<f32>(0.0);
    }
    let normal = vec3<f32>(nxy, sqrt(max(1.0 - dot(nxy, nxy), 0.0)));

    var acc = L.ambient.rgb;
    let n = min(u32(L.count.x), 16u);
    let self_casts = surf.a > 0.25 || inside;
    // `shadow_2d: others`, stored as a half: nothing on this layer shades it.
    var ignore = under;
    if (is_others(surf.a)) {
        ignore = ignore | rank_bit(rank);
    }
    for (var i = 0u; i < n; i = i + 1u) {
        // A light that does not reach this pixel's sorting layer contributes
        // nothing — this is how a torch passes over a background without
        // lighting it, which is the single most-asked-for thing in 2D lighting.
        if (!reaches(i, rank)) {
            continue;
        }
        var x = 1.0;
        var to_light = vec3<f32>(0.0, 0.0, 1.0);
        var light_px = px;
        var steps = L.count.z;
        let travel = L.aim[i].xy / max(length(L.aim[i].xy), 1e-6);
        let mode = L.shape[i].w;
        if (L.pos[i].w < 0.0) {
            // A sun: everywhere at full strength, from one direction, at 45°
            // above the plane for normal maps. Its shadows run a quarter of the
            // screen away from it, one sample a pixel like a lamp's.
            to_light = normalize(vec3<f32>(-travel, 1.0));
            light_px = px + vec2<f32>(-travel.x, travel.y) * length(L.viewport.xy) * 0.25;
        } else if (mode > 1.5) {
            // A window: sky light falling through the shape along the sun's
            // travel, fading over the range past it. The march runs back
            // through the window and on towards the sun as far as a sun's
            // shadow reaches, so the wall around the opening shapes the shaft
            // (even a ray that only grazes the wall's corner inside the
            // window's rect) and a tree outside shades it, as either would
            // stop the sun.
            let shaft = window_shaft(i, world.xy, travel);
            if (shaft.z < 0.5) {
                continue;
            }
            x = falloff_at(i, shaft.x);
            if (x <= 0.0) {
                continue;
            }
            let s = to_screen(vec3<f32>(world.xy - travel * shaft.y, L.pos[i].z));
            if (s.z < 0.5) {
                steps = 0.0;
            } else {
                light_px = s.xy + vec2<f32>(-travel.x, travel.y) * length(L.viewport.xy) * 0.25;
            }
            to_light = normalize(vec3<f32>(-travel, 1.0));
        } else {
            // Where the light comes from: its position, or — for a lamp
            // with a shape — the nearest part of that shape. A point skips
            // the search, so its arithmetic is exactly what it always was.
            var src = L.pos[i].xyz;
            if (mode > 0.5) {
                src = vec3<f32>(nearest_on_shape(i, world.xy), L.pos[i].z);
            }
            let d = distance(src, world);
            x = falloff_at(i, d);
            // A cone, when the lamp has one: full inside the inner angle,
            // nothing outside the outer, a smooth edge between.
            if (L.aim[i].z > -1.0) {
                let v = world.xy - L.pos[i].xy;
                let c = dot(v / max(length(v), 1e-6), travel);
                x = x * smoothstep(L.aim[i].z, max(L.aim[i].w, L.aim[i].z + 1e-4), c);
            }
            // Out of range already: no contribution, and — the part that pays
            // for shadows — nothing to march. Only pixels actually inside a
            // light's reach ever walk the G-buffer, so the cost follows the lit
            // area rather than the screen.
            if (x <= 0.0) {
                continue;
            }
            // Where the light is on screen. `w <= 0` puts it behind the eye,
            // which for a flat scene means there is no segment to walk.
            let lc = L.view_proj * vec4<f32>(src, 1.0);
            if (lc.w <= 0.0) {
                steps = 0.0;
            } else {
                let lndc = lc.xy / lc.w;
                light_px = vec2<f32>((lndc.x * 0.5 + 0.5) * L.viewport.x, (0.5 - lndc.y * 0.5) * L.viewport.y);
            }
            to_light = normalize(vec3<f32>(src.xy - world.xy, max(L.falloff[i].w, 1e-3)));
        }
        // In shadow: what the light's shadow strength lets through, which is
        // nothing at the default of 1.
        let blocked = occluded(i, px, light_px, steps, self_casts, ignore);
        if (blocked > 0.0) {
            x = x * (1.0 - L.falloff[i].z * blocked);
            if (x <= 0.0) {
                continue;
            }
        }
        // Relief: how much more or less this texel faces the light than a flat
        // one would. A flat texel gets exactly 1, so a surface without a
        // normal map lights precisely as it always has, and a bump is
        // brighter on the side towards the light and darker away from it.
        var relief = 1.0;
        if (!flat) {
            relief = clamp(dot(normal, to_light) / max(to_light.z, 0.05), 0.0, 2.0);
        }
        acc = acc + L.color[i].rgb * x * relief;
    }
    return acc;
}

/// The negative half, through a `ReverseSubtract` pipeline (`dst - src`).
///
/// Never larger than what is there: `dst >= C·a` and the factor is at most 1, so
/// the subtraction cannot underflow into a clamp.
@fragment
fn fs_darken(in: FullOut) -> LitOut {
    let d = shade(in);
    var out: LitOut;
    out.color = vec4<f32>(max(-d.rgb, vec3<f32>(0.0)), 0.0);
    out.depth = d.depth;
    return out;
}

/// …and the positive half, through an additive one.
@fragment
fn fs_brighten(in: FullOut) -> LitOut {
    let d = shade(in);
    var out: LitOut;
    out.color = vec4<f32>(max(d.rgb, vec3<f32>(0.0)), 0.0);
    out.depth = d.depth;
    return out;
}

/// Both halves at once, through an additive pipeline, for a frame held in
/// floating point (the windowed path's `Rgba16Float`): such a target neither
/// clamps a negative source nor the sum, so the signed delta goes out as it
/// is. Half the work of the pair above, which each run the whole of `shade` —
/// every light, every shadow march — for one sign of the same answer.
@fragment
fn fs_signed(in: FullOut) -> LitOut {
    let d = shade(in);
    var out: LitOut;
    out.color = vec4<f32>(d.rgb, 0.0);
    out.depth = d.depth;
    return out;
}
