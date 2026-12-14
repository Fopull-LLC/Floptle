// Raymarched SDF matter, composited with the raster meshes.
//
// Two kinds of matter are folded into one field with smin (smooth union): the
// analytic morphing blob, and a BAKED MESH VOLUME (a 3D distance texture + a
// co-located color texture produced by mesh2sdf). Distance AND color blend by the
// same smin weight, so where the two fuse the textures crossfade across the seam.
// Rays come from inverse(view_proj) (camera-relative) and the fragment
// writes frag_depth, so this shares one depth buffer with the raster meshes.
//
// The `Globals` struct and all distance-only field machinery (`map_d`, blob/
// volume distances, SDF AO, `sun_shadow`) live in `field.wgsl`, which is
// concatenated onto this module at creation — this file keeps the COLOR-carrying
// surface path (what the hit looks like) and the primary march.

@group(0) @binding(0) var<uniform> G: Globals;
@group(0) @binding(1) var dist_tex: texture_3d<f32>;
@group(0) @binding(2) var color_tex: texture_3d<f32>;
@group(0) @binding(3) var vol_samp: sampler;
// Terrain texture palette (triplanar-mapped). The volume color's alpha selects a
// slot: 0 = untextured (flat tint), n = palette layer n-1.
@group(0) @binding(4) var terrain_tex: texture_2d_array<f32>;
// Every palette slot's settings (`struct TerrainSlot` in field.wgsl).
@group(0) @binding(14) var<storage, read> terrain_slots: array<TerrainSlot>;
// A REPEAT sampler so triplanar terrain textures tile across the surface.
@group(0) @binding(5) var terrain_samp: sampler;
// The equirectangular skybox texture (sampled for background pixels, reusing the
// REPEAT terrain sampler so it wraps seamlessly).
// The SAME terrain palette, sampled nearest. A texture_2d_array has one sampler for
// all 16 slots, so per-texture filtering can't come from the sampler alone — both are
// bound and `triplanar` picks per slot from the mask in G.terrain_tint.w. Without this
// every terrain texture was hardcoded Linear (blurry) while the identical image on a
// mesh honoured its Pixelated setting.
@group(0) @binding(8) var terrain_samp_nearest: sampler;
// …and the palette bound a SECOND time, for that nearest sampler. GLSL has no
// separate image and sampler — `sampler2DArray` is the pair — so one image used
// with two samplers cannot be written at all, and naga refuses the whole module.
// Same view as binding 4; one descriptor buys a shader OpenGL can compile.
@group(0) @binding(10) var terrain_tex_nearest: texture_2d_array<f32>;
@group(0) @binding(6) var sky_tex: texture_2d<f32>;
// The opaque-mesh depth prepass (screen-sized when primed, a 1×1 "off" fallback
// otherwise): caps the march per pixel so rays stop at the nearest mesh instead
// of marching the field behind it. Depth32Float binds as unfilterable float.
@group(0) @binding(7) var prime_tex: texture_2d<f32>;
// The half-resolution volumetric fog, packed (see `fog_cached` in field.wgsl).
@group(0) @binding(11) var<storage, read> fog_buf: array<vec4<u32>>;
// The raster pass's sun shadow map, for the fog's shafts (`fog_sun_tap`).
@group(0) @binding(12) var fog_sun_tex: texture_depth_2d;
@group(0) @binding(13) var fog_sun_samp: sampler_comparison;
// The sky cache's header and cells (see `sky_cached` in field.wgsl), which
// the fill pass reads to know which cells are stale.
@group(0) @binding(15) var<storage, read> sky_buf: array<vec4<u32>>;


// Baked GI probes (Matter::LightProbes): four texels per probe along x, holding
// SH-L1 radiance plus the probe's own clearance. `textureLoad` only — the blend
// in `gi_bounce` (field.wgsl) applies weights hardware filtering cannot.
@group(0) @binding(9) var gi_tex: texture_3d<f32>;

const PI: f32 = 3.14159265359;

// The environment color along world ray direction `dir`: a flat color, or the equirect
// sky texture (rotated by the skybox node so a script can spin it) times its tint.
//[flsl-sky-custom-begin] — the renderer splices a generated Sky shader over this block;
// the stub returns a sentinel so `sky_color` falls through to the built-in path.
fn flsl_sky(dir: vec3<f32>, t: f32) -> vec3<f32> {
    return vec3<f32>(-1.0);
}
//[flsl-sky-custom-end]

// ---- Deep-space background (the built-in flat-bg fallback) -------------------
// A procedural star vault — sparse crisp stars, a faint milky-way dust band, and
// a hint of colored nebula over a near-black void. Everything is anchored in the
// STABLE galactic frame (driven by `dir` directly, never view-space), so the sky
// holds still as the camera rotates. `sky_color` wraps the result in
// `atmo_composite`, which is what makes it context-aware: on a surface the
// atmosphere washes the stars out, from orbit you get a limb halo AND stars, and
// in deep space (no shell hit) the full starfield shows over the void. Noise
// helpers (`hash31`, `cloud_fbm`) and `sun_dir_at` come from field.wgsl, which is
// concatenated onto this module.

// A vec3 hash (Dave Hoskins) → three independent randoms in [0,1) from a cell id.
fn hash33(p3in: vec3<f32>) -> vec3<f32> {
    var p3 = fract(p3in * vec3<f32>(0.1031, 0.1030, 0.0973));
    p3 += dot(p3, p3.yxz + 33.33);
    return fract((p3.xxy + p3.yxx) * p3.zyx);
}

// One octave of point stars. Each cell of the galactic-frame grid holds at most
// one star, placed at a hashed sub-cell position and CULLED by a per-cell random
// so the field stays sparse. Coloring/brightness/twinkle all key off the cell
// that OWNS each star (looped over the 3x3x3 neighbourhood), so there is no seam
// where a star straddles a cell boundary. The star is a SOFT round core (a
// smoothstep on distance), which anti-aliases it and keeps a stable minimum
// angular size — no sub-pixel shimmer under the retro down-res path.
fn star_octave(dir: vec3<f32>, scale: f32, thresh: f32, size: f32, twk: f32, t: f32) -> vec3<f32> {
    let p = dir * scale;
    let ip = floor(p);
    let fp = fract(p);
    var acc = vec3<f32>(0.0);
    for (var z = -1; z <= 1; z = z + 1) {
        for (var y = -1; y <= 1; y = y + 1) {
            for (var x = -1; x <= 1; x = x + 1) {
                let g = vec3<f32>(f32(x), f32(y), f32(z));
                let cell = ip + g;
                let h = hash33(cell);
                if (h.x < thresh) {
                    continue; // most cells are empty void
                }
                let d = length(g + h - fp);       // distance to this cell's star
                let core = 1.0 - smoothstep(size * 0.35, size, d);
                // Magnitude distribution: a few bright, many faint.
                let mag = 0.15 + 0.85 * h.y * h.y;
                // Gentle per-star twinkle (never dims below ~0.6, off when twk=0).
                let tw = 1.0 - twk * 0.4 * (0.5 + 0.5 * sin(t * (0.6 + h.z * 2.0) + h.x * 43.0));
                let col = mix(vec3<f32>(1.0, 0.86, 0.72), vec3<f32>(0.78, 0.85, 1.0), h.z);
                acc += col * (core * mag * tw);
            }
        }
    }
    return acc;
}

// Two octaves: sparse bright twinkling stars + a denser faint dusting.
fn starfield(dir: vec3<f32>, t: f32) -> vec3<f32> {
    var s = star_octave(dir, 34.0, 0.88, 0.16, 1.0, t);
    s += star_octave(dir, 71.0, 0.85, 0.15, 0.0, t) * 0.4;
    return s;
}

// A faint domain-warped nebula — just a HINT of color in the densest cores,
// mostly invisible so the void stays black.
fn nebula(dir: vec3<f32>) -> vec3<f32> {
    let w = vec3<f32>(
        cloud_fbm(dir * 1.8 + vec3<f32>(11.3, 5.1, 7.7)),
        cloud_fbm(dir * 1.8 + vec3<f32>(27.2, 13.9, 3.4)),
        cloud_fbm(dir * 1.8 + vec3<f32>(41.6, 21.5, 9.8)),
    );
    let n = cloud_fbm(dir * 2.4 + w * 1.4);
    let m = smoothstep(0.62, 1.0, n); // only the densest cores register
    let tint = mix(vec3<f32>(0.16, 0.06, 0.24), vec3<f32>(0.05, 0.14, 0.22),
        cloud_fbm(dir * 1.1 + vec3<f32>(5.0)));
    return tint * (m * 0.22);
}

// The milky-way band: a TIGHT exp() brightness ridge around a FIXED galactic-pole
// axis, broken into wisps by a dust fbm with real dark gaps so it reads as a
// subtle ribbon rather than a broad fog.
fn milkyway(dir: vec3<f32>) -> vec3<f32> {
    let pole = normalize(vec3<f32>(0.32, 0.86, -0.40));
    let off = dot(dir, pole);
    let band = exp(-off * off * 55.0);           // ~±14° ribbon
    let d = cloud_fbm(dir * 6.0);
    let wisp = smoothstep(0.4, 0.78, d);         // dark gaps between wisps
    let col = mix(vec3<f32>(0.18, 0.22, 0.34), vec3<f32>(0.42, 0.36, 0.44), d);
    return col * (band * wisp * 0.34);
}

// The full deep-space environment along `dir`: a near-black void tinted by the
// scene background, plus milky way + nebula + stars, plus a DIM glint toward the
// dominant star (kept dim: `atmo_composite` adds its own bright sun glow wherever
// a shell is actually hit, so this only fills in the airless-space case).
fn deep_space(dir: vec3<f32>) -> vec3<f32> {
    let rd = normalize(dir);
    let t = G.params.x;
    // Near-flat void with a whisper of vertical gradient (keeps a non-space flat
    // bg essentially its authored color, just darker toward the nadir).
    let void_col = G.bg.rgb * (0.82 + 0.18 * smoothstep(-1.0, 1.0, rd.y));
    // No fade of its own: `atmo_composite`, which wraps this, draws the sky
    // from inside the air over it with that air's own opacity, so the stars
    // dim by exactly the light the air puts in front of them.
    let fade = 1.0;
    // Only SPACE scenes (one with a real star casting light) get the star vault;
    // a non-space flat-bg scene keeps its plain `G.bg` background as before.
    let space = step(0.5, G.star_meta.x);
    var col = void_col;
    col += (milkyway(rd) + nebula(rd) + starfield(rd, t)) * fade * space;
    // Dim glint toward the dominant star, tinted by its color.
    let scol = G.star_color[0].rgb;
    let sd = max(dot(rd, sun_dir_at(vec3<f32>(0.0))), 0.0);
    col += scol * (pow(sd, 220.0) * 0.5) * fade * space;
    return col;
}

fn sky_color(dir: vec3<f32>) -> vec3<f32> {
    // A Sky shader (sky_meta.x = 1) overrides everything: it computes the environment color
    // per ray direction. `flsl_sky` is the spliced procedural sky (a stub otherwise).
    if (G.sky_meta.x > 0.5) {
        return atmo_composite(flsl_sky(normalize(dir), G.params.x), dir, 1e9, true);
    }
    if (G.sky_params.x < 0.5) {
        // The built-in deep-space vault (stars + milky way + nebula over the
        // G.bg void), kept dynamic by the atmosphere overlay that wraps it.
        return atmo_composite(deep_space(dir), dir, 1e9, true);
    }
    // Rotate the ray into the skybox's local frame (inverse rotation, as 3 columns).
    let r = mat3x3<f32>(G.sky_rot0.xyz, G.sky_rot1.xyz, G.sky_rot2.xyz);
    let d = normalize(r * dir);
    let u = atan2(d.z, d.x) / (2.0 * PI) + 0.5; // longitude → [0,1]
    let v = acos(clamp(d.y, -1.0, 1.0)) / PI;   // latitude  → [0,1] (top→bottom)
    let texel = textureSampleLevel(sky_tex, terrain_samp, vec2<f32>(u, v), 0.0).rgb;
    return atmo_composite(texel * G.sky_tint.rgb, dir, 1e9, true);
}

// Accumulated diffuse from the point lights at camera-relative position `p` with
// surface normal `n`. Smooth falloff to 0 at each light's range.
fn point_diffuse(p: vec3<f32>, n: vec3<f32>) -> vec3<f32> {
    var acc = vec3<f32>(0.0);
    if (G.gi_meta.y > 0.5) {
        return acc; // "show only the bounce" — see key_light() in field.wgsl
    }
    let count = min(u32(G.point_count.x), 16u);
    for (var i = 0u; i < count; i = i + 1u) {
        let lp = G.point_pos[i];
        if (lamp_out_of_reach(G.point_shape[i], lp.xyz - p, lp.w)) { continue; }
        // The emitter's SHAPE decides the direction, the softness and the
        // distance; a point light returns the same three numbers it always did.
        let a = area_terms(G.point_shape[i], G.point_rot[i], G.point_cone[i], lp.xyz - p, n, n);
        let x = clamp(1.0 - a.dist / max(lp.w, 0.0001), 0.0, 1.0);
        acc = acc + G.point_color[i].rgb * (a.ndl * x * x * a.atten);
    }
    return acc;
}

struct VOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) ndc: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VOut {
    var p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let xy = p[vi];
    var o: VOut;
    o.clip = vec4<f32>(xy, 0.0, 1.0);
    o.ndc = xy;
    return o;
}

struct Matter { d: f32, col: vec3<f32> };

// smin that blends distance AND color by the same weight h (texture crossfade).
fn smin_matter(a: Matter, b: Matter, k: f32) -> Matter {
    let h = clamp(0.5 + 0.5 * (b.d - a.d) / k, 0.0, 1.0);
    let d = mix(b.d, a.d, h) - k * h * (1.0 - h);
    let col = mix(b.col, a.col, h);
    return Matter(d, col);
}

// The analytic blob: a STATIC smooth metaball (geometry in `blob_d`, field.wgsl —
// no time morph) so it is a predictable, placeable shape whose size comes only
// from the transform — `center.w` is the scale, and the blob's radius is ≈ 0.85 *
// scale (comparable to the unit sphere). A low-frequency iridescent tint (its
// spatial period spans the whole blob, so it never aliases) gives the otherworldly
// look; the close-up "ring" artifacts came from the specular highlight (see `fs`),
// not from this color. Animation, if wanted, belongs to scripts, not the shape.
fn blob_one(p: vec3<f32>, center: vec3<f32>, s: f32) -> Matter {
    let q = (p - center) / s;
    let iri = 0.5 + 0.5 * cos(6.2831 * (q.y * 0.5 + vec3<f32>(0.0, 0.33, 0.67)));
    let col = mix(vec3<f32>(0.35, 0.16, 0.55), iri, 0.55);
    return Matter(blob_d(p, center, s), col);
}

// Every blob folded together with smin. Seeded with blob 0 (never blended against
// the 1e9 sentinel — that f32 cancellation collapses the field). Blobs far apart
// stay distinct (small smin k); close ones fuse.
fn analytic(p: vec3<f32>) -> Matter {
    let count = min(u32(G.params.y), 16u);
    if (count == 0u) {
        return Matter(1e9, vec3<f32>(0.0));
    }
    var m = blob_one(p, G.blobs[0].xyz, max(G.blobs[0].w, 0.02));
    for (var i = 1u; i < count; i = i + 1u) {
        let b = blob_one(p, G.blobs[i].xyz, max(G.blobs[i].w, 0.02));
        m = smin_matter(m, b, 0.3 * max(G.blobs[i].w, 0.05));
    }
    return m;
}

// Index of the blob whose surface is nearest `p` — so the hit point shades with that
// blob's material (the dominant one in the smin blend at a surface point).
fn nearest_blob(p: vec3<f32>) -> i32 {
    let count = min(u32(G.params.y), 16u);
    var bi = 0;
    var bd = 1e9;
    for (var i = 0u; i < count; i = i + 1u) {
        let d = blob_one(p, G.blobs[i].xyz, max(G.blobs[i].w, 0.02)).d;
        if (d < bd) { bd = d; bi = i32(i); }
    }
    return bi;
}

// March bound from all blobs + every volume box (replaces the old single-blob reach).
fn march_bound() -> f32 {
    let count = min(u32(G.params.y), 16u);
    var reach = 0.0;
    var maxc = 0.0;
    let vols = min(u32(G.params.w), 32u);
    for (var i = 0u; i < vols; i = i + 1u) {
        if (G.vol_center[i].w < 0.5 || G.vol_center[i].w > 1.5) { continue; }
        reach = max(reach, length(G.vol_half[i].xyz));
        maxc = max(maxc, length(G.vol_center[i].xyz));
    }
    for (var i = 0u; i < count; i = i + 1u) {
        reach = max(reach, G.blobs[i].w);
        maxc = max(maxc, length(G.blobs[i].xyz));
    }
    let shapes = min(u32(G.shape_meta.x), 4u);
    for (var i = 0u; i < shapes; i = i + 1u) {
        reach = max(reach, G.shape_aux[i].x);
        maxc = max(maxc, length(G.shape_pos[i].xyz));
    }
    return reach * 60.0 + maxc + 100.0;
}

// One baked volume, RAW (untapered): a box SDF outside (to march toward), the
// sampled distance + albedo inside, read from this volume's slot of the shared 3D
// atlas at its NATIVE voxel resolution. The slab-edge taper is applied ONCE, after
// the fold (see `volumes`) — tapering before the smin would bulge/crease the
// under-slope at seams.
fn volume_at(i: u32, p: vec3<f32>) -> Matter {
    let vh = G.vol_half[i].xyz;
    let rel = p - G.vol_center[i].xyz;
    let q = abs(rel) - vh;
    let box_d = length(max(q, vec3<f32>(0.0))) + min(max(q.x, max(q.y, q.z)), 0.0);
    // Far from the brick: the box distance alone is a valid conservative bound
    // and the color can't reach any blend — skip both texture fetches (mirrors
    // `volume_d` in field.wgsl, including why the tight content box is NOT the
    // bound here; the cutoff scales with the fuse radius).
    if (box_d > 4.0 + 2.0 * G.vol_half[i].w) {
        return Matter(box_d, vec3<f32>(1.0));
    }
    if (box_d > 0.0) {
        // Outside the brick: CONTINUE the field, exactly like `Terrain::sample` —
        // box distance PLUS the clamped edge sample's air gap. A constant floor here
        // would read as "surface just outside the box" to the smin fuse and raise a
        // bright ridge along the face wherever another volume overlaps (the same
        // near-zero-shell lesson as the CPU combine). The 0.08 floor is still kept
        // so a ray never crawls on (or reports) the box face itself — it jumps
        // across into the volume, where the real sampled SDF takes over.
        let euvw = atlas_uvw(i, rel);
        let ed = textureSampleLevel(dist_tex, vol_samp, euvw, 0.0).r;
        let ecol = textureSampleLevel(color_tex, vol_samp, euvw, 0.0).rgb;
        return Matter(max(box_d + max(ed, 0.0), 0.08), ecol);
    }
    let uvw = atlas_uvw(i, rel);
    let d = textureSampleLevel(dist_tex, vol_samp, uvw, 0.0).r;
    let col = textureSampleLevel(color_tex, vol_samp, uvw, 0.0).rgb;
    return Matter(d, col);
}

// Every present volume folded together with smin (the SAME polynomial fuse the old
// CPU combine used, so overlapping terrains still melt into one seamless surface).
// `any` is false when no volume contributed — the caller must NOT smin the sentinel
// against a blob (f32 cancellation collapses the field; see `map`).
struct VolFold { m: Matter, any: bool };
fn volumes(p: vec3<f32>) -> VolFold {
    var m = Matter(1e9, vec3<f32>(1.0));
    var any = false;
    let vols = min(u32(G.params.w), 32u);
    for (var i = 0u; i < vols; i = i + 1u) {
        // Skip absent slots AND shadow-only occluder bakes (w = 2) — those exist
        // for `light_vis` alone; the drawn field must not contain them.
        if (G.vol_center[i].w < 0.5 || G.vol_center[i].w > 1.5) { continue; }
        let v = volume_at(i, p);
        if (!any) {
            m = v;
            any = true;
        } else {
            m = smin_matter(m, v, max(G.vol_half[i].w, 0.0001));
        }
    }
    // Taper the finite slabs' SIDE + BOTTOM faces up to air — applied ONCE to the
    // folded field, measured against the UNION of the volume boxes, so a terrain
    // doesn't render as hard dirt walls / a shell at its outer faces, while interior
    // seams (faces a neighbor continues through) stay perfectly seamless. The TOP
    // ground surface is untouched. (This mirrors what the old CPU combine + single-
    // volume taper produced, including for one isolated volume.)
    let uedge = union_edge(p);
    if (any && uedge > -1e8) {
        m.d = max(m.d, 2.0 - uedge);
    }
    return VolFold(m, any);
}

// A threshold-crossing is a REAL surface (not the shell) when there are no volumes,
// or we are strictly inside some volume's box, or an analytic blob is the matter
// here. The box test must stay STRICT: outside the bricks `volumes()` returns a
// constant floor (the box-approach step), and at a far camera the distance-relaxed
// `thr` grows past that floor — any slack here would accept a box face itself and
// re-draw the shell. Genuine terrain hits are inside a box; the grazing-gap fill
// below only records/accepts points inside a box, so it needs no slack here.
fn real_surface(p: vec3<f32>, thr: f32) -> bool {
    // Field Shapes are always real surface (their own bounding-sphere march
    // keeps rings away); checked first so shape-only scenes hit. Zero shapes
    // short-circuits before evaluating the field.
    if (G.shape_meta.x >= 0.5 && custom_d(p) < thr) { return true; }
    if (G.params.w < 0.5) { return true; }
    if (inside_volume_box_eps(p, 0.0)) { return true; }
    return G.params.y >= 0.5 && analytic_d(p) < thr;
}

//[flsl-color-custom-begin] — the renderer splices generated Field Shape color
// functions over this block; the stubs keep the surface pass unchanged.
fn custom_col(p: vec3<f32>) -> Matter {
    return Matter(1e9, vec3<f32>(0.0));
}
fn nearest_shape(p: vec3<f32>) -> i32 {
    return 0;
}
//[flsl-color-custom-end]

// The whole field: every piece of matter folded together with smin.
fn map(p: vec3<f32>) -> Matter {
    let a = analytic(p);
    let v = volumes(p);
    // Fold only the parts that exist. Blending against an "absent" sentinel (1e9)
    // is not just wasteful: f32 `mix(1e9, d, 1.0)` is evaluated as
    // `1e9 + 1.0*(d - 1e9)`, and `d - 1e9` loses `d` entirely, so the field would
    // collapse to ~0 everywhere — a surface at the camera, every ray a false hit.
    // (This was the "glitchy giant sphere".)
    var base: Matter;
    if (!v.any) {
        base = a;
    } else if (u32(G.params.y) == 0u) {
        base = v.m;
    } else {
        base = smin_matter(a, v.m, max(G.params.z, 0.0001));
    }
    // Field Shapes union in hard (min picks the nearer surface + its color;
    // exact against the 1e9 stub — no f32 cancellation).
    let c = custom_col(p);
    if (c.d < base.d) {
        return c;
    }
    return base;
}

// The camera ray of the pixel `fs` is shading, and how its direction turns
// one pixel across and one down: set at the top of `fs`, the one place a
// derivative may be taken before the march branches. A palette sample uses
// them to read the mip its footprint covers. Zero in every other entry
// point (the masks, the bakes), which samples the full-size level as the
// palette always did.
var<private> PIX_RO: vec3<f32>;
var<private> PIX_RD: vec3<f32>;
var<private> PIX_DX: vec3<f32>;
var<private> PIX_DY: vec3<f32>;

// How far the hit point `p` on a surface facing `n` moves when the ray turns
// by `d`: the neighbouring pixel's ray meets the same plane there. The raster
// gets the same from `dpdx` of its position.
fn pixel_step(p: vec3<f32>, n: vec3<f32>, d: vec3<f32>) -> vec3<f32> {
    let t = max(dot(p - PIX_RO, PIX_RD), 0.0);
    let dn = dot(n, PIX_RD);
    // A seen surface faces the ray; held off edge-on, where the step runs off
    // to infinity (anisotropic filtering covers up to 16 to 1).
    let s = select(dn, -0.05, dn > -0.05);
    return t * (d - PIX_RD * (dot(n, d) / s));
}

// Triplanar-sample a terrain palette layer at a box-relative position (world-stable,
// since `rel` cancels the camera offset), blended by the surface normal. `dpx`
// and `dpy` are how far the point moves one pixel across and down: they pick
// the mip level and the anisotropy.
fn triplanar(slot: i32, rel: vec3<f32>, n: vec3<f32>, dpx_in: vec3<f32>, dpy_in: vec3<f32>) -> vec3<f32> {
    let scale = 0.22 * terrain_slot_scale(slot); // 0.22 ≈ 4.5 world units per tile
    let an = abs(n) + vec3<f32>(0.0001);
    let w = an / (an.x + an.y + an.z);
    // Bit `slot` of the mask = this slot's texture asked for Pixelated/Nearest filtering
    // (the Assets panel setting). Both samplers are read and one result is selected:
    // WGSL has no sampler arrays, and `select` keeps this uniform-safe.
    let nearest = slot_has(slot, SLOT_NEAREST);
    let anti = terrain_slot_tile(slot).x;
    // Only a slot that reads its mips (`SmoothMipmaps`) samples by its
    // footprint; a zero gradient is the full-size level, as before mips.
    let mips = terrain_slot_tile(slot).w > 0.5;
    let dpx = select(vec3<f32>(0.0), dpx_in, mips);
    let dpy = select(vec3<f32>(0.0), dpy_in, mips);
    if (anti > 0.0) {
        // Hex-tiled (palette `|antitile=`): the same hexagons as the
        // raster's, so near and far ground agree.
        let gx = dpx * scale;
        let gy = dpy * scale;
        var cx: vec3<f32>;
        var cy: vec3<f32>;
        var cz: vec3<f32>;
        if (nearest) {
            cx = pal_sample(terrain_tex_nearest, terrain_samp_nearest, rel.zy * scale, slot, gx.zy, gy.zy, anti);
            cy = pal_sample(terrain_tex_nearest, terrain_samp_nearest, rel.xz * scale, slot, gx.xz, gy.xz, anti);
            cz = pal_sample(terrain_tex_nearest, terrain_samp_nearest, rel.xy * scale, slot, gx.xy, gy.xy, anti);
        } else {
            cx = pal_sample(terrain_tex, terrain_samp, rel.zy * scale, slot, gx.zy, gy.zy, anti);
            cy = pal_sample(terrain_tex, terrain_samp, rel.xz * scale, slot, gx.xz, gy.xz, anti);
            cz = pal_sample(terrain_tex, terrain_samp, rel.xy * scale, slot, gx.xy, gy.xy, anti);
        }
        return (cx * w.x + cy * w.y + cz * w.z) * terrain_macro(slot, rel);
    }
    let gx = dpx * scale;
    let gy = dpy * scale;
    // The full-size level is asked for by level, not by a zero gradient: a
    // zero gradient is level 0 by the spec, but not on every software
    // rasteriser, and a slot without mips read blurred there.
    var lx: vec3<f32>;
    var ly: vec3<f32>;
    var lz: vec3<f32>;
    if (mips) {
        lx = textureSampleGrad(terrain_tex, terrain_samp, rel.zy * scale, slot, gx.zy, gy.zy).rgb;
        ly = textureSampleGrad(terrain_tex, terrain_samp, rel.xz * scale, slot, gx.xz, gy.xz).rgb;
        lz = textureSampleGrad(terrain_tex, terrain_samp, rel.xy * scale, slot, gx.xy, gy.xy).rgb;
    } else {
        lx = textureSampleLevel(terrain_tex, terrain_samp, rel.zy * scale, slot, 0.0).rgb;
        ly = textureSampleLevel(terrain_tex, terrain_samp, rel.xz * scale, slot, 0.0).rgb;
        lz = textureSampleLevel(terrain_tex, terrain_samp, rel.xy * scale, slot, 0.0).rgb;
    }
    let nx = textureSampleLevel(terrain_tex_nearest, terrain_samp_nearest, rel.zy * scale, slot, 0.0).rgb;
    let ny = textureSampleLevel(terrain_tex_nearest, terrain_samp_nearest, rel.xz * scale, slot, 0.0).rgb;
    let nz = textureSampleLevel(terrain_tex_nearest, terrain_samp_nearest, rel.xy * scale, slot, 0.0).rgb;
    let cx = select(lx, nx, nearest);
    let cy = select(ly, ny, nearest);
    let cz = select(lz, nz, nearest);
    return (cx * w.x + cy * w.y + cz * w.z) * terrain_macro(slot, rel);
}

// One painted slot's contribution at `rel` (slot index is 0-based; < 0 = untextured,
// which is just the flat tint).
fn terrain_slot_color(slot: i32, rel: vec3<f32>, n: vec3<f32>, tint: vec3<f32>, dpx: vec3<f32>, dpy: vec3<f32>) -> vec3<f32> {
    if (slot < 0) {
        return tint;
    }
    return triplanar(slot, rel, n, dpx, dpy) * tint * 1.6; // texture modulates the painted tint
}

// The terrain texture (if any) at a hit point `p`, multiplied into the tint. The painted
// slot lives in the volume color's alpha (0 = untextured). The alpha is sampled LINEARLY,
// so at a boundary between two painted slots it reads a fractional value — we blend the
// two neighbouring slots by that fraction instead of snapping (round()), which gives a
// smooth crossfade between textures instead of a hard, jarring seam.
fn terrain_albedo(p: vec3<f32>, n: vec3<f32>, tint: vec3<f32>) -> vec3<f32> {
    // The DOMINANT volume at p (nearest surface) provides the painted slot — same
    // rule as the old CPU combine ("slot from the nearer surface, never blended").
    let ci = containing_volume(p, 0.0);
    if (ci < 0) {
        return tint; // not inside any terrain box
    }
    let i = u32(ci);
    let rel = p - G.vol_center[i].xyz;
    // The slot only transitions over ONE voxel, so a single linear tap gives a narrow
    // seam. Average a few taps in the surface PLANE (so we widen along the ground, not
    // into it) → a soft, several-voxel crossfade. `a` is the 1-based slot (0 = untextured).
    var t1 = cross(n, vec3<f32>(0.0, 1.0, 0.0));
    if (dot(t1, t1) < 0.01) { t1 = cross(n, vec3<f32>(1.0, 0.0, 0.0)); }
    t1 = normalize(t1);
    let t2 = normalize(cross(n, t1));
    // Offsets of 1.5 voxels along each tangent, expressed in world units per axis.
    let voxel = 2.0 * G.vol_half[i].xyz / max(G.vol_dims[i].xyz, vec3<f32>(1.0));
    let o1 = t1 * voxel * 1.5;
    let o2 = t2 * voxel * 1.5;
    let a = (
        textureSampleLevel(color_tex, vol_samp, atlas_uvw(i, rel), 0.0).a
        + textureSampleLevel(color_tex, vol_samp, atlas_uvw(i, rel + o1), 0.0).a
        + textureSampleLevel(color_tex, vol_samp, atlas_uvw(i, rel - o1), 0.0).a
        + textureSampleLevel(color_tex, vol_samp, atlas_uvw(i, rel + o2), 0.0).a
        + textureSampleLevel(color_tex, vol_samp, atlas_uvw(i, rel - o2), 0.0).a
    ) * (255.0 / 5.0);
    if (a < 0.5 || a > 254.5) {
        return tint; // fully untextured here (255 = the legacy no-slot sentinel)
    }
    let lo = floor(a);
    let f = a - lo;
    let dpx = pixel_step(p, n, PIX_DX);
    let dpy = pixel_step(p, n, PIX_DY);
    let c_lo = terrain_slot_color(i32(lo) - 1, rel, n, tint, dpx, dpy);
    let c_hi = terrain_slot_color(i32(ceil(a)) - 1, rel, n, tint, dpx, dpy);
    return mix(c_lo, c_hi, f);
}

fn calc_normal(p: vec3<f32>) -> vec3<f32> {
    // For TERRAIN (a sampled voxel field) `field_eps` is ~one voxel, so the central
    // difference spans cell boundaries and low-passes residual grid/f16 noise instead
    // of reporting a single cell's facet (the grain). Analytic blobs have a continuous
    // gradient and want a small epsilon for crisp edges.
    let h = field_eps(p);
    // Tetrahedron offsets: 4 taps, isotropic (no axis-aligned facet bias), cheaper
    // than the 6-tap central cross.
    let k0 = vec3<f32>(1.0, -1.0, -1.0);
    let k1 = vec3<f32>(-1.0, -1.0, 1.0);
    let k2 = vec3<f32>(-1.0, 1.0, -1.0);
    let k3 = vec3<f32>(1.0, 1.0, 1.0);
    return normalize(
        k0 * map_d(p + k0 * h) + k1 * map_d(p + k1 * h) + k2 * map_d(p + k2 * h)
            + k3 * map_d(p + k3 * h),
    );
}

struct FsOut {
    @location(0) color: vec4<f32>,
    @builtin(frag_depth) depth: f32,
};

// ---- the camera ray for a screen position ----------------------------------
//
// The origin is the near-plane point; the direction is the line from it to a
// point HALFWAY down the depth range, not the far-plane point. Mathematically
// the two directions are the same line. Numerically they are not: unprojecting
// depth 1.0 lands on the far plane, whose homogeneous `w` is 1/far — with a
// 300000-unit far plane that is 3e-6, formed as the difference of two ~20-sized
// terms at the very edge of f32 precision. The f32 inverse of the view
// projection carries stray x/y coefficients in that row of a similar size, so
// for a fraction of camera poses the sign of `w` flips along a straight line
// across the screen; beyond that line the far point overflows, the direction
// becomes NaN, and a sky shader's `saturate(NaN)` collapses to 0 — a wedge of
// the horizon colour with a dead-straight edge, one frame long, wherever the
// camera happened to stop. The mid-depth point's `w` is ~10, and the stray
// terms are noise on the tenth digit of it.
fn camera_ray_origin(ndc: vec2<f32>) -> vec3<f32> {
    let near = G.inv_view_proj * vec4<f32>(ndc, 0.0, 1.0);
    return near.xyz / near.w;
}

fn camera_ray_dir(ndc: vec2<f32>, ro: vec3<f32>) -> vec3<f32> {
    let mid = G.inv_view_proj * vec4<f32>(ndc, 0.5, 1.0);
    return normalize(mid.xyz / mid.w - ro);
}

// The direction the sky is seen in at a screen position.
//
// A perspective camera's own ray. An orthographic camera's rays all point the
// same way, so a sky shader would see one direction and paint the whole
// background one colour; it is drawn instead as the same camera would see it
// in perspective, its rays fanned out by its field of view (`sky_params.z` =
// tan of half of it, 0 for perspective). The camera's right and up come from
// the unprojection itself, so a turned or tilted orthographic camera turns its
// sky too.
fn sky_ray(ndc: vec2<f32>, rd: vec3<f32>) -> vec3<f32> {
    let spread = G.sky_params.z;
    if (spread <= 0.0) {
        return rd;
    }
    let o = camera_ray_origin(vec2<f32>(0.0, 0.0));
    let right = camera_ray_origin(vec2<f32>(1.0, 0.0)) - o;
    let up = camera_ray_origin(vec2<f32>(0.0, 1.0)) - o;
    let aspect = length(right) / max(length(up), 1e-6);
    let r = right / max(length(right), 1e-6);
    let u = up / max(length(up), 1e-6);
    return normalize(rd + (r * ndc.x * aspect + u * ndc.y) * spread);
}

@fragment
fn fs(in: VOut) -> FsOut {
    let ro = camera_ray_origin(in.ndc);
    let rd = camera_ray_dir(in.ndc, ro);
    PIX_RO = ro;
    PIX_RD = rd;
    PIX_DX = dpdx(rd);
    PIX_DY = dpdy(rd);

    let max_t = march_bound();
    // Everything drawable lives inside the volume boxes + blob spheres: march
    // only the ray's span through those bounds. Rays that miss every bound are
    // provably sky (zero steps); rays toward distant matter skip the empty air.
    var span = field_span(ro, rd, max_t);
    // Opaque-mesh cap (the depth prepass): never march past the nearest mesh —
    // its fragment would lose the depth test anyway. A small forward bias keeps
    // mesh↔field contact edges hole-free (those hits still depth-resolve right).
    let pdims = textureDimensions(prime_tex);
    if (pdims.x > 1u) {
        let pix = min(vec2<u32>(in.clip.xy), pdims - vec2<u32>(1u));
        let dmesh = textureLoad(prime_tex, pix, 0).x;
        if (dmesh < 1.0) {
            let wp = G.inv_view_proj * vec4<f32>(in.ndc, dmesh, 1.0);
            let t_mesh = dot(wp.xyz / wp.w - ro, rd);
            span.y = min(span.y, t_mesh + max(0.05, 0.005 * t_mesh));
        }
    }
    var t = span.x;
    var prev_t = span.x;
    // The field value at `prev_t` / at the coarse hit — carried out of the loop so
    // the refine below starts from an already-sampled bracket instead of paying
    // fresh evaluations for values the march just computed.
    var prev_d = 1e9;
    var hit_d = 0.0;
    var hit = false;
    // Closest approach to a real surface, so a grazing ray that never quite trips the
    // coarse threshold — the silhouette of a hill/ravine, where the step shrinks and
    // the iteration budget runs out — can be accepted below instead of leaving a
    // transparent hole. (Those holes are what the low-res retro filter blew up into
    // visible blocky gaps along terrain edges.)
    var min_d = 1e9;
    var min_t = 0.0;
    var min_prev = 0.0;
    var min_prev_d = 1e9;
    for (var i = 0; i < 256; i = i + 1) {
        if (t > span.y) {
            break;
        }
        let p = ro + rd * t;
        // Distance-only sampling in the hot loop (map_d, field.wgsl) — the color
        // atlas is read once, at the refined hit, not per step.
        let d = map_d(p);
        // Distance-relaxed threshold for the COARSE hit (the precise surface is then
        // found by the refine below). A gentle t-growth still helps grazing rays
        // converge without exhausting the step budget, but it's kept small so the far
        // silhouette stays sharp (the old larger growth left a fuzzy wispy horizon).
        let thr = 0.0006 * t + 0.002;
        if (d < min_d && real_surface(p, 0.08)) {
            min_d = d;
            min_t = t;
            min_prev = prev_t;
            min_prev_d = prev_d;
        }
        if (d < thr && real_surface(p, thr)) {
            hit_d = d;
            hit = true;
            break;
        }
        prev_t = t;
        prev_d = d;
        // Conservative step (0.85): the smin-blended + trilinear-sampled field is
        // not a perfectly exact SDF, so understep to avoid overshoot cracks when
        // the camera is close to the surface.
        t = t + max(d, 0.003) * 0.85;
    }
    // Grazing-silhouette fill: no clean hit, but the ray passed within ~a voxel of a
    // real surface → accept that closest approach (refined below).
    if (!hit && min_d < 0.06 + 0.0015 * min_t) {
        hit = true;
        t = min_t;
        hit_d = min_d;
        prev_t = min_prev;
        prev_d = min_prev_d;
    }

    // Refine the loose threshold hit to the TRUE surface (where the field crosses
    // zero). The relaxed threshold above hits at a t that varies with distance,
    // which on a grazing surface produced visible depth BANDING; refining to d≈0
    // gives a consistent surface depth + cleaner normals (no banding/grain).
    if (hit) {
        var a = prev_t; // outside (d > 0)
        var da = prev_d;
        var b = t;      // at/just inside the threshold
        var db = hit_d;
        // Walk `b` until it's truly inside (d < 0) so [a,b] brackets the crossing.
        var bracketed = db < 0.0;
        for (var k = 0; k < 10; k = k + 1) {
            if (bracketed) { break; }
            a = b;
            da = db;
            b = b + 0.02;
            db = map_d(ro + rd * b);
            bracketed = db < 0.0;
        }
        // Only refine when we actually bracket a zero crossing. A grazing silhouette
        // ray that never goes inside keeps its (smooth) threshold hit instead of a
        // bogus refined result — that was the wispy far-horizon edge.
        if (bracketed) {
            // Bracketed secant (regula falsi, Illinois-damped) instead of plain
            // bisection: the field is close to linear across the tiny bracket, so
            // a couple of evaluations land within ~1e-4 — the consistency the old
            // 14-step bisection bought with 14 evaluations. This refine runs for
            // EVERY hit pixel (it was ~a third of the terrain frame); it must
            // stay cheap.
            var tm = b;
            for (var j = 0; j < 5; j = j + 1) {
                tm = a + da * (b - a) / max(da - db, 1e-9);
                let dm = map_d(ro + rd * tm);
                if (abs(dm) < 3e-4) {
                    break;
                }
                if (dm < 0.0) {
                    b = tm;
                    db = dm;
                    da = da * 0.5; // damp the kept side so the secant keeps moving
                } else {
                    a = tm;
                    da = dm;
                    db = db * 0.5;
                }
            }
            t = tm;
        }
    }

    var out: FsOut;
    var drawn = false;
    if (hit) {
        let p = ro + rd * t;
        let m = map(p); // the hit's blended surface color (one color fetch per ray)
        let clip = G.view_proj * vec4<f32>(p, 1.0);
        let ndc_z = clip.z / clip.w;
        if (clip.w > 0.0 && ndc_z >= 0.0 && ndc_z <= 1.0) {
            let n = calc_normal(p);
            let v = -rd; // toward the camera (the camera sits at the ray origin)
            // The terrain palette texture (if painted) modulates the per-voxel tint.
            let albedo = terrain_albedo(p, n, m.col);
            // SDF AO (PostProcess node, `Sdf` mode): darkens all received light
            // below, but never emissive — a glowing surface stays glowing.
            let occ = scene_ao(p, n);
            let pix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));
            var col: vec3<f32>;
            if (G.shape_meta.x >= 0.5 && custom_d(p) <= m.d + 1e-4) {
                // FIELD SHAPE: the hit is on an authored SDF shader — shade its
                // albedo (`output color`) with the node Material's response,
                // the same lighting model as terrain/blobs/meshes.
                let si = clamp(nearest_shape(p), 0, 3);
                let tinted = m.col * G.shape_tint[si].rgb;
                let emissive = G.shape_emissive[si].rgb * G.shape_emissive[si].a;
                let spar = G.shape_params[si];
                if (spar.z > 0.5) {
                    col = tinted + emissive; // unlit / fullbright
                } else {
                    let ambient = gi_ambient(p, n, G.ambient.rgb) * spar.w;
                    let kl = key_light(p, n, v, max(spar.x, 1.0), pix);
                    col = tinted * (ambient + kl.diffuse);
                    col = col + tinted * point_diffuse(p, n);
                    col = col + G.shape_specular[si].rgb * kl.spec * G.shape_specular[si].a;
                    let rim_f = pow(1.0 - max(dot(n, v), 0.0), 2.0) * spar.y;
                    col = (col + G.shape_rim[si].rgb * rim_f) * occ + emissive;
                }
            } else if (inside_volume_box_eps(p, 0.06)) {
                // TERRAIN: shade with its Material using the SAME model as the raster
                // meshes (ambient×mul + diffuse, Blinn-Phong specular, rim, emissive,
                // unlit), so terrain sits consistently next to everything else instead
                // of the old hardcoded look with a fixed blue rim. Defaults (no/neutral
                // material) give plain matte — no specular, no rim.
                let tinted = albedo * G.terrain_tint.rgb;
                let emissive = G.terrain_emissive.rgb * G.terrain_emissive.a;
                if (G.terrain_params.z > 0.5) {
                    col = tinted + emissive; // unlit / fullbright
                } else {
                    let ambient = gi_ambient(p, n, G.ambient.rgb) * G.terrain_params.w;
                    let kl = key_light(p, n, v, max(G.terrain_params.x, 1.0), pix);
                    col = tinted * (ambient + kl.diffuse);
                    col = col + tinted * point_diffuse(p, n); // placeable point lights
                    col = col + G.terrain_specular.rgb * kl.spec * G.terrain_specular.a;
                    let rim_f = pow(1.0 - max(dot(n, v), 0.0), 2.0) * G.terrain_params.y;
                    col = (col + G.terrain_rim.rgb * rim_f) * occ + emissive;
                }
            } else {
                // BLOB: shade with the hit blob's Material (same lighting model as the
                // meshes/terrain) so an assigned Material actually changes its look.
                // The default (material-less) blob is fed neutral tint + a subtle blue
                // rim by the editor, reproducing the old matte-with-rim appearance.
                let bi = clamp(nearest_blob(p), 0, 15);
                let tinted = albedo * G.blob_tint[bi].rgb;
                let emissive = G.blob_emissive[bi].rgb * G.blob_emissive[bi].a;
                let bpar = G.blob_params[bi];
                if (bpar.z > 0.5) {
                    col = tinted + emissive; // unlit / fullbright
                } else {
                    let ambient = gi_ambient(p, n, G.ambient.rgb) * bpar.w;
                    let kl = key_light(p, n, v, max(bpar.x, 1.0), pix);
                    col = tinted * (ambient + kl.diffuse);
                    col = col + tinted * point_diffuse(p, n); // placeable point lights
                    col = col + G.blob_specular[bi].rgb * kl.spec * G.blob_specular[bi].a;
                    let rim_f = pow(1.0 - max(dot(n, v), 0.0), 2.0) * bpar.y;
                    col = (col + G.blob_rim[bi].rgb * rim_f) * occ + emissive;
                }
            }
            // Fog by camera-relative distance (p is camera-relative). The sky
            // branch below takes both modes; how much of the flat ramp it takes
            // is the scene's `fog_sky`, weighted to the horizon so a textured
            // skybox still reads crisp overhead.
            let fogged = apply_fog(clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)), p, pix);
            out.color = vec4<f32>(fogged, 1.0);
            out.depth = ndc_z;
            drawn = true;
        }
    }
    if (!drawn && pdims.x > 1u && textureLoad(prime_tex, min(vec2<u32>(in.clip.xy), pdims - vec2<u32>(1u)), 0).x < 1.0) {
        // A mesh is in front of this pixel: the sky drawn here loses the depth
        // test to it whatever its colour, so its atmosphere and its fog are not
        // worth working out. Writing the depth turns off the early test that
        // would have skipped this fragment on its own.
        out.color = background_or(vec4<f32>(G.bg.rgb, 1.0));
        out.depth = 1.0;
        drawn = true;
    }
    if (!drawn && G.sky_params.w > 0.5) {
        // A render target that clears: the background is its colour, alpha
        // and all, with no sky behind it and no fog laid over it — fogging a
        // transparent pixel would give it a colour and the composite would
        // lay that over whatever the picture is shown on.
        out.color = G.clear;
        out.depth = 1.0;
        drawn = true;
    }
    if (!drawn) {
        // Sanitize the sky: a NaN from a grazing-ray edge in the atmosphere math
        // resolves to 0 (black) in the attachment and flickers the sky. Any NaN
        // component falls back to the sky void colour, and negatives are clamped.
        let srd = sky_ray(in.ndc, rd);
        var sky = sky_color(srd);
        sky = select(G.bg.rgb, sky, sky == sky);
        // Fog reaches the sky — the volumetric layer by marching it, the flat
        // ramp by `fog_sky`'s horizon-weighted blend (see the note there on why
        // stopping at the geometry made every dark fog colour look like no fog).
        let spix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));
        out.color = vec4<f32>(fog_sky(max(sky, vec3<f32>(0.0)), srd, spix), 1.0);
        out.depth = 1.0;
    }
    return out;
}

// What the background is where nothing was hit: `sky` as the scene draws
// it, or a render target's clear (`sky_params.w`), which replaces it.
fn background_or(sky: vec4<f32>) -> vec4<f32> {
    return select(sky, G.clear, G.sky_params.w > 0.5);
}

// Silhouette mask: 1.0 where the matter field is hit and in front of the camera,
// discarded elsewhere. A post-pass edge-detects this into a selection outline that
// hugs the true SDF silhouette (not a bounding circle).
// The fog pass: the volumetric fog marched once per half-resolution texel
// for each of two surfaces, the nearest and the farthest the depth prepass
// has among the texel's four pixels (or out through the sky where it has
// none). What every surface and the sky then read (`fog_cached`). Two
// layers, because a block of foliage or an edge holds a leaf and what is
// behind it, and a texel marched to only one of them served the other none.
// Where the four agree, the far layer is the near one, marched once.
struct FogOut {
    @location(0) near: vec4<u32>,
    @location(1) far: vec4<u32>,
};

// The fog to one pixel `px` of the depth prepass: to its surface, or out
// through the sky.
// The camera-relative point a prepass texel's depth `d` puts its surface at.
fn fog_world_at(px: vec2<u32>, pdims: vec2<u32>, d: f32) -> vec3<f32> {
    let ndc = vec2<f32>(
        (f32(px.x) + 0.5) / f32(pdims.x) * 2.0 - 1.0,
        1.0 - (f32(px.y) + 0.5) / f32(pdims.y) * 2.0,
    );
    let wp = G.inv_view_proj * vec4<f32>(ndc, d, 1.0);
    return wp.xyz / wp.w;
}

fn fog_to_pixel(px: vec2<u32>, pdims: vec2<u32>) -> vec4<u32> {
    let ndc = vec2<f32>(
        (f32(px.x) + 0.5) / f32(pdims.x) * 2.0 - 1.0,
        1.0 - (f32(px.y) + 0.5) / f32(pdims.y) * 2.0,
    );
    let d = textureLoad(prime_tex, px, 0).x;
    if (d < 1.0) {
        let p = fog_world_at(px, pdims, d);
        let dist = length(p);
        return fog_pack(fog_march(p / max(dist, 1e-4), dist, px), dist);
    }
    let ro = camera_ray_origin(ndc);
    let srd = sky_ray(ndc, camera_ray_dir(ndc, ro));
    return fog_pack(fog_sky_march(srd, px), -1.0);
}

// One cell of the froxel fog grid (`Raymarch::set_fog_froxels`): the atlas
// is the grid's cells across by its rows times its slices, slice by slice.
// The cell's slab of air along its ray, from the near side of its slice to
// the far side, lit once: the media's density and noise at the slab's
// middle, and the light reaching it there (`fog_inscatter`, the sun, its
// shafts and the lamps), where the march lit every step of every pixel.
// What the slab scatters and lets through; `froxel_scan.wgsl` sums the
// slabs front to back into what the camera sees to each slice.
// ---- The sky cache's fill (`Raymarch::refresh_sky_cache`) --------------------
//
// Two passes. The first shades the cells due side by side into a small
// target, six texels a cell (one a lobe) in the order the header's runs
// number them, so every lane of a wave is a lobe due and a cell's six cones
// march at once: a frame's few hundred cells fill a sliver of the GPU, and
// the pass lasts as long as its slowest lane. The second runs over the atlas, one
// texel a cell, level by level in the same order as the buffer the atlas is
// copied into: a cell due takes its answer from the first pass's texels
// (copied behind the cells), a stale cell (filled for another place, or
// never) that is not due is written empty, and everything else is left as
// it was.

// The atlas's width, texels (`SKY_ATLAS_W`), and the compact target's.
const SKYC_ATLAS_W: u32 = 1536u;
const SKYC_COMPACT_W: u32 = 64u;

// Run `r`'s size along each axis.
fn skyc_run_dims(r: u32) -> vec3<u32> {
    let w = skyc_word(SKYC_RUN + r * SKYC_RUN_WORDS + 1u);
    return vec3<u32>(w & 63u, (w >> 6u) & 63u, (w >> 12u) & 63u);
}

// Run `r`'s first lattice cell, the low ten bits on each axis.
fn skyc_run_lo(r: u32) -> vec3<u32> {
    let w = skyc_word(SKYC_RUN + r * SKYC_RUN_WORDS);
    return vec3<u32>(w & 1023u, (w >> 10u) & 1023u, (w >> 20u) & 1023u);
}

// A level's window corner's lattice cell, the low ten bits on each axis.
fn skyc_low(l: u32) -> vec3<u32> {
    let w = skyc_word(SKYC_LEVEL + l * SKYC_LEVEL_WORDS + 7u);
    return vec3<u32>(w & 1023u, (w >> 10u) & 1023u, (w >> 20u) & 1023u);
}

@fragment
fn fs_sky_fill_compact(in: VOut) -> @location(0) vec4<u32> {
    let px = vec2<u32>(in.clip.xy);
    let t = px.y * SKYC_COMPACT_W + px.x;
    let k = t / 6u;
    if (k >= skyc_word(SKYC_DUE)) {
        discard;
    }
    let nr = min(skyc_word(SKYC_RUNS), 64u);
    for (var r = 0u; r < nr; r = r + 1u) {
        let o = SKYC_RUN + r * SKYC_RUN_WORDS;
        let k0 = skyc_word(o + 4u);
        if (k < k0 || k >= k0 + skyc_word(o + 5u)) {
            continue;
        }
        let dims = skyc_run_dims(r);
        let l = skyc_word(o + 1u) >> 24u;
        let j = skyc_word(o + 3u) + (k - k0) * skyc_word(o + 2u);
        let d = vec3<u32>(j % dims.x, (j / dims.x) % dims.y, j / (dims.x * dims.y));
        // Where the cell is in its level's window now, which may have
        // scrolled on since the run started.
        let off = (skyc_run_lo(r) + d + vec3<u32>(1024u) - skyc_low(l)) & vec3<u32>(1023u);
        if (any(off >= vec3<u32>(SKYC_DIMS))) {
            return vec4<u32>(0u);
        }
        let lo = SKYC_LEVEL + l * SKYC_LEVEL_WORDS;
        let cell = skyc_f(lo + 3u);
        let c = skyc_corner(l) + (vec3<f32>(off) + vec3<f32>(0.5)) * cell;
        let lobe = skyc_fill_lobe(c, cell, t % 6u, skyc_f(SKYC_REACH));
        return vec4<u32>(lobe, skyc_place(skyc_word(lo + 7u), skyc_word(lo + 8u), off));
    }
    return vec4<u32>(0u);
}

@fragment
fn fs_sky_fill(in: VOut) -> @location(0) vec4<u32> {
    let px = vec2<u32>(in.clip.xy);
    let i = px.y * SKYC_ATLAS_W + px.x;
    let per = SKYC_DIMS * SKYC_DIMS * SKYC_DIMS;
    if (i >= per * SKYC_LEVELS) {
        discard;
    }
    let l = i / per;
    let r = i % per;
    let s = vec3<u32>(r % SKYC_DIMS, (r / SKYC_DIMS) % SKYC_DIMS, r / (SKYC_DIMS * SKYC_DIMS));
    let o = SKYC_LEVEL + l * SKYC_LEVEL_WORDS;
    let off = (s + vec3<u32>(SKYC_DIMS) - skyc_mod(l)) % vec3<u32>(SKYC_DIMS);
    let lat = (skyc_low(l) + off) & vec3<u32>(1023u);
    // The run holding this cell with it due this frame, and its texel in
    // the first pass's: the inverse of `fs_sky_fill_compact`'s numbering.
    let nr = min(skyc_word(SKYC_RUNS), 64u);
    for (var q = 0u; q < nr; q = q + 1u) {
        let b = SKYC_RUN + q * SKYC_RUN_WORDS;
        if ((skyc_word(b + 1u) >> 24u) != l) {
            continue;
        }
        let dims = skyc_run_dims(q);
        let d = (lat + vec3<u32>(1024u) - skyc_run_lo(q)) & vec3<u32>(1023u);
        if (any(d >= dims)) {
            continue;
        }
        let j = (d.z * dims.y + d.y) * dims.x + d.x;
        let period = skyc_word(b + 2u);
        let phase = skyc_word(b + 3u);
        if (j % period != phase) {
            continue;
        }
        // The cell's six lobes, as the first pass left them.
        let at = (SKYC_HEADER_WORDS / 4u) + per * SKYC_LEVELS + 6u * (skyc_word(b + 4u) + (j - phase) / period);
        var x = 0u;
        var y = 0u;
        for (var a = 0u; a < 6u; a = a + 1u) {
            let v = sky_buf[at + a];
            if (a < 4u) {
                x = x | (v.x << (8u * a));
            } else {
                y = y | (v.x << (8u * (a - 4u)));
            }
        }
        let v = sky_buf[at];
        return vec4<u32>(x, y | ((v.y & 255u) << 16u) | ((v.y >> 8u) << 24u), v.zw);
    }
    let place = skyc_place(skyc_word(o + 7u), skyc_word(o + 8u), off);
    let old = sky_buf[SKYC_HEADER_WORDS / 4u + i];
    if (any(old.zw != place) && any(old != vec4<u32>(0u))) {
        return vec4<u32>(0u);
    }
    discard;
    return old;
}

@fragment
fn fs_froxel_inject(in: VOut) -> @location(0) vec4<u32> {
    let g = vec3<u32>(G.fog_froxel.xyz);
    let c = vec2<u32>(in.clip.xy);
    let z = c.y / g.y;
    let y = c.y % g.y;
    let ndc = vec2<f32>(
        (f32(c.x) + 0.5) / f32(g.x) * 2.0 - 1.0,
        1.0 - (f32(y) + 0.5) / f32(g.y) * 2.0,
    );
    let wp = G.inv_view_proj * vec4<f32>(ndc, 0.5, 1.0);
    let rd = normalize(wp.xyz / wp.w);
    let near = max(G.fog_range.x, 1e-3);
    let far = max(G.fog_range.y, near * 1.001);
    let t0 = near * pow(far / near, f32(z) / f32(g.z));
    let t1 = near * pow(far / near, f32(z + 1u) / f32(g.z));
    let dt = t1 - t0;
    let p = rd * (0.5 * (t0 + t1));
    // The cell's own position stands in for a pixel wherever the light asks
    // for one (its shadow dither).
    let pix = vec2<u32>(c.x, y);
    let layer = vol_fog_layer(p);
    var sigma = 0.0;
    if (layer > 1e-5) {
        sigma = layer * vol_fog_noise(p, dt);
    }
    var radiance = G.fog_color.rgb;
    let amt = clamp(G.vol_fog_c.x, 0.0, 1.0);
    let gain = max(G.vol_fog_c.x, 1.0);
    if (sigma > 1e-5 && amt > 0.0 && G.gi_meta.y < 0.5) {
        let amb = gi_ambient(p, -rd, G.ambient.rgb);
        radiance = G.fog_color.rgb * mix(vec3<f32>(1.0), fog_light_in(p, rd, amb, pix, gain), amt);
    }
    let a = 1.0 - exp(-sigma * dt);
    let sc = radiance * a;
    return vec4<u32>(bitcast<u32>(sc.r), bitcast<u32>(sc.g), bitcast<u32>(sc.b), bitcast<u32>(1.0 - a));
}

@fragment
fn fs_fog(in: VOut) -> FogOut {
    let pdims = textureDimensions(prime_tex);
    let base = vec2<u32>(in.clip.xy) * 2u;
    var near_px = min(base, pdims - vec2<u32>(1u));
    var far_px = near_px;
    var near_d = textureLoad(prime_tex, near_px, 0).x;
    var far_d = near_d;
    for (var k = 1u; k < 4u; k = k + 1u) {
        let px = min(base + vec2<u32>(k & 1u, k >> 1u), pdims - vec2<u32>(1u));
        let d = textureLoad(prime_tex, px, 0).x;
        if (d < near_d) {
            near_d = d;
            near_px = px;
        }
        if (d > far_d) {
            far_d = d;
            far_px = px;
        }
    }
    var out: FogOut;
    if (far_px.x == near_px.x && far_px.y == near_px.y) {
        out.near = fog_to_pixel(near_px, pdims);
        out.far = out.near;
        return out;
    }
    // Two surfaces not far apart (sloping ground, most of a picture): one
    // march along the near pixel's ray gives both, the far one carried on
    // from where the near one stopped. A leaf in front of distant ground or
    // the sky keeps a march of its own each.
    if (far_d < 1.0) {
        let pn = fog_world_at(near_px, pdims, near_d);
        let pf = fog_world_at(far_px, pdims, far_d);
        let dn = length(pn);
        let df = length(pf);
        if (df <= dn * 1.5) {
            let m = fog_march_pair(pn / max(dn, 1e-4), dn, df, near_px);
            out.near = fog_pack(m.near, dn);
            out.far = fog_pack(m.far, df);
            return out;
        }
    }
    out.near = fog_to_pixel(near_px, pdims);
    out.far = fog_to_pixel(far_px, pdims);
    return out;
}

@fragment
fn fs_mask(in: VOut) -> @location(0) vec4<f32> {
    let ro = camera_ray_origin(in.ndc);
    let rd = camera_ray_dir(in.ndc, ro);

    let max_t = march_bound();
    let span = field_span(ro, rd, max_t);
    var t = span.x;
    var masked = 0.0;
    for (var i = 0; i < 160; i = i + 1) {
        if (t > span.y) {
            break;
        }
        let p = ro + rd * t;
        let d = map_d(p);
        let thr = 0.0015 * t + 0.0025;
        if (d < thr && real_surface(p, thr)) {
            let clip = G.view_proj * vec4<f32>(p, 1.0);
            let ndc_z = clip.z / clip.w;
            if (clip.w > 0.0 && ndc_z >= 0.0 && ndc_z <= 1.0) {
                masked = 1.0;
            }
            break;
        }
        t = t + max(d, 0.003) * 0.8;
    }
    if (masked < 0.5) {
        discard;
    }
    return vec4<f32>(1.0, 0.0, 0.0, 1.0);
}

// ---- environment capture --------------------------------------------------
//
// The sky, written into an equirectangular texture so every OTHER pass has
// something for surfaces to reflect (see `env.rs`). It runs through `sky_color`
// rather than duplicating any of it, which is the point: the solid vault, a
// skybox image and a `stage sky` shader all arrive here already resolved, and a
// sky that animates animates in the reflection too.
//
// The direction below is the exact inverse of the mapping `sky_color` uses to
// sample an equirectangular skybox, so capture and lookup share one formula.
@fragment
fn fs_env(in: VOut) -> @location(0) vec4<f32> {
    let uv = vec2<f32>(in.ndc.x * 0.5 + 0.5, 0.5 - in.ndc.y * 0.5);
    let phi = (uv.x - 0.5) * 2.0 * PI;
    let theta = uv.y * PI;
    let st = sin(theta);
    let dir = vec3<f32>(st * cos(phi), cos(theta), st * sin(phi));
    // A NaN out of a grazing atmosphere ray would poison every reflection in
    // the scene, not just one pixel — the same guard the sky branch of `fs` has.
    var c = sky_color(dir);
    c = select(G.bg.rgb, c, c == c);
    return vec4<f32>(max(c, vec3<f32>(0.0)), 1.0);
}

// The raster pass's sun shadow map is not used for surfaces here: the field
// march decides.
fn sun_map_vis(p: vec3<f32>, n: vec3<f32>) -> f32 {
    return -1.0;
}

// How much sun reaches the air at `p` (camera-relative), from one look at the
// raster pass's shadow map, or -1 when there is no map and the field march
// decides. One look a step is enough for fog: the steps' jitter averages it,
// and the shaft's edge is a blur in the air anyway. Off the map is lit, as it
// is for surfaces.
fn fog_sun_tap(p: vec3<f32>) -> f32 {
    if (G.fog_sun.x < 0.5) {
        return -1.0;
    }
    let clip = G.fog_sun_vp * vec4<f32>(p, 1.0);
    let uv = vec2<f32>(clip.x * 0.5 + 0.5, 0.5 - clip.y * 0.5);
    if (any(uv < vec2<f32>(0.0)) || any(uv > vec2<f32>(1.0)) || clip.z >= 1.0) {
        return 1.0;
    }
    // Four looks over the map's own blur radius: one hard look a step
    // printed the steps' per-pixel jitter into the air as a fine hatch.
    let r = G.fog_sun.z;
    let d = clip.z - G.fog_sun.y;
    // `fog_sun.w` is the far map's share of the texture's width: half when
    // the near cascade sits beside it (0 reads as all of it). The x of each
    // look stays inside that share.
    let s = vec2<f32>(select(1.0, G.fog_sun.w, G.fog_sun.w > 0.0), 1.0);
    let at = vec4<f32>(clamp(uv.x - 0.5 * r, 0.0, 1.0), uv.y - 0.5 * r, clamp(uv.x + 0.5 * r, 0.0, 1.0), uv.y + 0.5 * r);
    var lit = 0.0;
    lit += textureSampleCompareLevel(fog_sun_tex, fog_sun_samp, at.xy * s, d);
    lit += textureSampleCompareLevel(fog_sun_tex, fog_sun_samp, at.zy * s, d);
    lit += textureSampleCompareLevel(fog_sun_tex, fog_sun_samp, at.xw * s, d);
    lit += textureSampleCompareLevel(fog_sun_tex, fog_sun_samp, at.zw * s, d);
    return lit * 0.25;
}
