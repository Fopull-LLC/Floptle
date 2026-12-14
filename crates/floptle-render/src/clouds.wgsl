// Volumetric cloud layers (card 0589): a reduced-resolution march of every
// cloud layer, then a depth-aware upsample that lays the result over the scene.
//
// Concatenated onto the raymarch module, so group 0 is the raymarch pass's own
// bindings (`G`: the camera, the key light, the atmospheres) and the helpers in
// field.wgsl (`flsl_sun_dir`, `atmo_composite`) are this file's too. Group 1 is
// the clouds' own: the layers, the noise volumes, the weather maps and the
// scene's depth.
//
// Every layer is marched in its own frame (`rot`): a sphere layer's frame turns
// with its body, so its map and noise are body-fixed; a plane layer's is the
// world's. Positions are camera-relative, as everywhere in the renderer, and
// the noise origins are wrapped on the CPU in f64 so nothing here grows large.

struct CloudLayerU {
    // x geometry (0 sphere, 1 plane), y has map (1/0), z coverage channel,
    // w atmosphere bound (1/0)
    kind: vec4<f32>,
    // sphere: the centre in the layer frame, camera-relative; w = ground radius.
    // plane: x, z = the rect's min corner (camera-relative), y unused, w bounded (1/0)
    geo_a: vec4<f32>,
    // sphere: x base radius, y top radius, z march distance, w unused.
    // plane: x base height, y top height (camera-relative), z march distance,
    // w edge fade. Rect max corner in `geo_c.xy`.
    geo_b: vec4<f32>,
    geo_c: vec4<f32>,
    // world → layer frame, as rows
    rot0: vec4<f32>,
    rot1: vec4<f32>,
    rot2: vec4<f32>,
    // xyz wrapped origin in noise units, w = 1 / scale
    shape_o: vec4<f32>,
    detail_o: vec4<f32>,
    proc_o: vec4<f32>,
    // plane: map uv at the camera (u, v) and 1/size (x, z); sphere: x = face texels
    map_o: vec4<f32>,
    // x tile (1/0)
    map_f: vec4<f32>,
    // coverage remap lo, hi, procedural coverage, type bias
    cov: vec4<f32>,
    // type remap lo, hi, density remap lo, hi
    remap: vec4<f32>,
    // extinction per metre at density 1, edge sharpness, bottom flatness, detail strength
    shape: vec4<f32>,
    // boil phase, curl, octaves, light steps
    shape2: vec4<f32>,
    // forward g, back g, lobe mix, silver lining
    phase: vec4<f32>,
    // absorption, scattering, powder, multi scatter
    optics: vec4<f32>,
    // silver spread, darkness, light distance, unused
    light: vec4<f32>,
    tint: vec4<f32>,
    amb_top: vec4<f32>,
    amb_bot: vec4<f32>,
    // the bound atmosphere: x height, y density, z unused, w unused; colour in atmo_col
    atmo: vec4<f32>,
    atmo_col: vec4<f32>,
};

struct CloudU {
    // x layers, y view steps, z frame, w low-res scale (full / low)
    info: vec4<f32>,
    // x, y low-res size; z, w full-res size
    size: vec4<f32>,
    layers: array<CloudLayerU, 4>,
};

@group(1) @binding(0) var<uniform> CL: CloudU;
@group(1) @binding(1) var cl_shape: texture_3d<f32>;
@group(1) @binding(2) var cl_detail: texture_3d<f32>;
@group(1) @binding(3) var cl_samp: sampler;
@group(1) @binding(4) var cl_map0: texture_2d<f32>;
@group(1) @binding(5) var cl_map1: texture_2d<f32>;
@group(1) @binding(6) var cl_map2: texture_2d<f32>;
@group(1) @binding(7) var cl_map3: texture_2d<f32>;
@group(1) @binding(8) var cl_depth: texture_2d<f32>;
// The upsample's inputs: the march's colour and its distances.
@group(1) @binding(9) var cl_lo_color: texture_2d<f32>;
@group(1) @binding(10) var cl_lo_dist: texture_2d<f32>;

const CL_FAR: f32 = 1e30;

fn cl_remap(v: f32, lo: f32, hi: f32) -> f32 {
    return clamp((v - lo) / max(hi - lo, 1e-5), 0.0, 1.0);
}

fn cl_remap_to(v: f32, lo: f32, hi: f32, nlo: f32, nhi: f32) -> f32 {
    return nlo + (v - lo) / max(hi - lo, 1e-5) * (nhi - nlo);
}

fn cl_to_layer(L: CloudLayerU, v: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(dot(L.rot0.xyz, v), dot(L.rot1.xyz, v), dot(L.rot2.xyz, v));
}

// The weather map at a uv, through the layer's own slot. A branch per slot:
// a texture cannot be picked by an index.
fn cl_map_at(slot: u32, uv: vec2<f32>) -> vec4<f32> {
    if (slot == 0u) {
        return textureSampleLevel(cl_map0, cl_samp, uv, 0.0);
    } else if (slot == 1u) {
        return textureSampleLevel(cl_map1, cl_samp, uv, 0.0);
    } else if (slot == 2u) {
        return textureSampleLevel(cl_map2, cl_samp, uv, 0.0);
    }
    return textureSampleLevel(cl_map3, cl_samp, uv, 0.0);
}

// A body-frame direction's uv on a `cube3x2` atlas of `f` texels a face
// (floptle_core::cloud_layer::cube_atlas_uv, mirrored).
fn cl_cube_uv(d: vec3<f32>, f: f32) -> vec2<f32> {
    let a = abs(d);
    var fi = 0.0;
    var ab = vec2<f32>(0.0);
    if (a.x >= a.y && a.x >= a.z) {
        if (d.x > 0.0) { fi = 0.0; ab = vec2<f32>(-d.z, -d.y) / a.x; } else { fi = 1.0; ab = vec2<f32>(d.z, -d.y) / a.x; }
    } else if (a.y >= a.z) {
        if (d.y > 0.0) { fi = 2.0; ab = vec2<f32>(d.x, d.z) / a.y; } else { fi = 3.0; ab = vec2<f32>(d.x, -d.z) / a.y; }
    } else {
        if (d.z > 0.0) { fi = 4.0; ab = vec2<f32>(d.x, -d.y) / a.z; } else { fi = 5.0; ab = vec2<f32>(-d.x, -d.y) / a.z; }
    }
    let s = f + 2.0;
    let col = fi - 3.0 * floor(fi / 3.0);
    let row = floor(fi / 3.0);
    let px = vec2<f32>(col, row) * s + 1.0 + (ab * 0.5 + 0.5) * f;
    return px / vec2<f32>(3.0 * s, 2.0 * s);
}

// What one sample of a layer knows besides its density: how far up the layer
// it is (0 base, 1 top) and its weather (coverage, type, wetness).
struct CloudSample {
    dens: f32,
    h: f32,
    wet: f32,
};

// How a cloud of type `t` fills the layer at height `h` (0..1): stratus a thin
// sheet low down, cumulus a rounded heap, cumulonimbus the whole depth with an
// anvil spreading at the top. `flat` sharpens the base.
fn cl_profile(t: f32, h: f32, flat: f32) -> f32 {
    let base = mix(0.12, 0.02, flat);
    let stratus = smoothstep(0.0, base, h) * (1.0 - smoothstep(0.12, 0.28, h));
    let cumulus = smoothstep(0.0, base * 1.5, h) * (1.0 - smoothstep(0.35, 0.75, h));
    let cb = smoothstep(0.0, base, h) * (1.0 - smoothstep(0.92, 1.0, h)) * (0.85 + 0.6 * smoothstep(0.7, 0.9, h));
    if (t < 0.5) {
        return mix(stratus, cumulus, t * 2.0);
    }
    return mix(cumulus, cb, t * 2.0 - 2.0 * 0.5);
}

// The layer's density at layer-frame camera-relative `pl`, with the detail
// erosion when `detail`. Zero outside the layer.
// `blur` is how many metres one march texel spans where `pl` is: a cloud seen
// from far enough that its edge is thinner than that is drawn with a softer
// edge, so it reads as a rounded heap and not a stair of texels.
fn cl_density(L: CloudLayerU, pl: vec3<f32>, detail: bool, blur: f32) -> CloudSample {
    var out: CloudSample;
    out.dens = 0.0;
    out.h = 0.0;
    out.wet = 0.0;
    var h = 0.0;
    var wuv = vec3<f32>(0.0);
    var edge = 1.0;
    var mapuv = vec2<f32>(0.0);
    let sphere = L.kind.x < 0.5;
    if (sphere) {
        let o = pl - L.geo_a.xyz;
        let r = length(o);
        h = (r - L.geo_b.x) / max(L.geo_b.y - L.geo_b.x, 1e-3);
        let dir = o / max(r, 1e-6);
        wuv = L.proc_o.xyz + dir * L.proc_o.w;
        mapuv = cl_cube_uv(dir, L.map_o.x);
    } else {
        h = (pl.y - L.geo_b.x) / max(L.geo_b.y - L.geo_b.x, 1e-3);
        wuv = vec3<f32>(L.proc_o.x + pl.x * L.proc_o.w, 0.37, L.proc_o.z + pl.z * L.proc_o.w);
        mapuv = L.map_o.xy + pl.xz * L.map_o.zw;
        if (L.geo_a.w > 0.5) {
            let f = max(L.geo_b.w, 1e-3);
            let ex = min(pl.x - L.geo_a.x, L.geo_c.x - pl.x);
            let ez = min(pl.z - L.geo_a.z, L.geo_c.y - pl.z);
            edge = clamp(min(ex, ez) / f, 0.0, 1.0);
        }
    }
    if (h <= 0.0 || h >= 1.0 || edge <= 0.0) {
        return out;
    }
    out.h = h;
    // The weather: the map, or the layer's own from a slow noise.
    var cov = L.cov.z;
    var typ = L.cov.w;
    var wet = 0.0;
    if (L.kind.y > 0.5) {
        var inside = true;
        if (!sphere && L.map_f.x < 0.5) {
            inside = all(mapuv >= vec2<f32>(0.0)) && all(mapuv <= vec2<f32>(1.0));
        }
        if (inside) {
            let m = cl_map_at(u32(L.kind.y - 0.5), mapuv);
            let ch = u32(L.kind.z);
            var c = m.r;
            if (ch == 1u) { c = m.g; } else if (ch == 2u) { c = m.b; } else if (ch == 3u) { c = m.a; }
            cov = cl_remap(c, L.cov.x, L.cov.y);
            typ = cl_remap(m.g, L.remap.x, L.remap.y);
            wet = cl_remap(m.b, L.remap.z, L.remap.w);
        } else {
            cov = 0.0;
        }
    } else {
        let w = textureSampleLevel(cl_shape, cl_samp, wuv, 0.0).g * 0.65
            + textureSampleLevel(cl_shape, cl_samp, wuv * 2.7 + vec3<f32>(0.31, 0.17, 0.53), 0.0).g * 0.35;
        // The weather swings the cover either side of the layer's own, most
        // at half cover and not at all at none or full. `w` sits about
        // 0.34..0.63 (5th to 95th percentile) around a middle of 0.48.
        let c0 = L.cov.z;
        cov = clamp(c0 + (w - 0.48) * 5.0 * min(c0, 1.0 - c0), 0.0, 1.0);
    }
    if (cov <= 0.002) {
        return out;
    }
    out.wet = wet;
    let prof = cl_profile(typ, h, L.shape.z);
    if (prof <= 0.0) {
        return out;
    }
    // The base shape: Perlin-Worley worn down by as many Worley octaves as
    // the layer asks for.
    let suv = L.shape_o.xyz + pl * L.shape_o.w + vec3<f32>(0.0, L.shape2.x * 0.01, 0.0);
    let s = textureSampleLevel(cl_shape, cl_samp, suv, 0.0);
    let oct = L.shape2.z;
    var wf = 0.0;
    var wsum = 0.0;
    if (oct >= 2.0) { wf += s.g * 0.625; wsum += 0.625; }
    if (oct >= 3.0) { wf += s.b * 0.25; wsum += 0.25; }
    if (oct >= 4.0) { wf += s.a * 0.125; wsum += 0.125; }
    // Stretched over 0..1 from where the noise actually sits (about 0.69..0.87
    // worn, 0.53..0.80 bare, 5th to 95th percentile), so a cover of `c`
    // leaves about `c` of the sky cloudy instead of nearly all of it.
    var base = clamp((s.r - 0.53) / 0.27, 0.0, 1.0);
    if (wsum > 0.0) {
        let worn = clamp(cl_remap_to(s.r, wf / wsum - 1.0, 1.0, 0.0, 1.0), 0.0, 1.0);
        base = clamp((worn - 0.69) / 0.18, 0.0, 1.0);
    }
    base *= prof;
    // Coverage carves the shape: the more cover, the more of it is cloud.
    // One Perlin cell of the shape is a quarter of its tile.
    let soft = clamp(blur * L.shape_o.w * 16.0, 0.0, 1.0);
    var d = clamp(cl_remap_to(base, 1.0 - cov - soft * 0.5, 1.0 + soft, 0.0, 1.0), 0.0, 1.0) * cov;
    if (d <= 0.0) {
        return out;
    }
    if (detail && L.shape.w > 0.0) {
        var duv = L.detail_o.xyz + pl * L.detail_o.w + vec3<f32>(0.3, 1.0, 0.7) * L.shape2.x * 0.05;
        if (L.shape2.y > 0.0) {
            // A swirl: the detail read through a slower copy of itself.
            let c = textureSampleLevel(cl_detail, cl_samp, duv * 0.25, 0.0).rgb * 2.0 - 1.0;
            duv += c * L.shape2.y * 0.25;
        }
        let dn = textureSampleLevel(cl_detail, cl_samp, duv, 0.0);
        let dfbm = dn.r * 0.625 + dn.g * 0.25 + dn.b * 0.125;
        // Wispy at the base, billowing toward the top.
        let dmod = mix(dfbm, 1.0 - dfbm, clamp(h * 4.0, 0.0, 1.0));
        d = clamp(cl_remap_to(d, dmod * L.shape.w * 0.6, 1.0, 0.0, 1.0), 0.0, 1.0);
    }
    // Hard, toon edges as the sharpness rises.
    d = mix(d, smoothstep(0.0, 0.06, d), L.shape.y);
    out.dens = d * edge * mix(0.75, 1.6, wet);
    return out;
}

// Sun gain: 4π turns the normalised phase back into "an isotropic cloud
// lit full on reads its own albedo". The multi-scatter octaves carry the
// rest, so a cloud lit from the side reads white too, not only one the sun
// stands behind; 0.75 keeps a sunlit top from clipping to flat white.
const CL_SUN_GAIN: f32 = 4.0 * PI * 0.75;

// `c` with only `keep` of its hue: the rest goes to its own grey.
fn cl_pale(c: vec3<f32>, keep: f32) -> vec3<f32> {
    let g = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    return mix(vec3<f32>(g), c, keep);
}

fn cl_hg(c: f32, g: f32) -> f32 {
    let g2 = g * g;
    return (1.0 - g2) / (4.0 * PI * pow(max(1.0 + g2 - 2.0 * g * c, 1e-4), 1.5));
}

fn cl_phase(L: CloudLayerU, c: f32, k: f32) -> f32 {
    let f = cl_hg(c, L.phase.x * k);
    let b = cl_hg(c, -L.phase.y * k);
    return mix(f, b, L.phase.z);
}

// A ray's span through a sphere of radius `r` centred at `c` (from `ro` along
// unit `rd`), or (1, 0) on a miss.
fn cl_sphere_span(ro: vec3<f32>, rd: vec3<f32>, c: vec3<f32>, r: f32) -> vec2<f32> {
    let oc = ro - c;
    let b = dot(oc, rd);
    // The rejection form, for the reason atmo_composite gives.
    let perp = oc - rd * b;
    let d2 = dot(perp, perp);
    if (d2 > r * r) {
        return vec2<f32>(1.0, 0.0);
    }
    let hh = sqrt(r * r - d2);
    return vec2<f32>(-b - hh, -b + hh);
}

// Up to two spans a ray spends inside one layer, clipped to [0, tmax].
struct CloudSpans {
    a: vec2<f32>,
    b: vec2<f32>,
};

fn cl_spans(L: CloudLayerU, ro: vec3<f32>, rd: vec3<f32>, tmax_in: f32, terr: f32) -> CloudSpans {
    var out: CloudSpans;
    out.a = vec2<f32>(1.0, 0.0);
    out.b = vec2<f32>(1.0, 0.0);
    var tmax = min(tmax_in, L.geo_b.z);
    if (L.kind.x < 0.5) {
        let c = L.geo_a.xyz;
        // The ground stops the ray even where nothing drew it — seen from
        // outside the ground sphere. A camera inside it (a valley, a basin, a
        // base dug in below the body's nominal radius) is on real ground the
        // depth buffer already holds: stopping its rays where they entered the
        // sphere, behind the camera, stopped every one of them at 0 and the
        // whole layer vanished.
        let g = cl_sphere_span(ro, rd, c, L.geo_a.w);
        if (g.x <= g.y && g.x > 0.0) {
            // A depth the buffer cannot tell from the ground is the ground,
            // and the sphere knows exactly where that is.
            if (tmax_in + terr >= g.x) {
                tmax = min(L.geo_b.z, g.x);
            }
        }
        let top = cl_sphere_span(ro, rd, c, L.geo_b.y);
        if (top.x > top.y || top.y <= 0.0) {
            return out;
        }
        let bot = cl_sphere_span(ro, rd, c, L.geo_b.x);
        if (bot.x > bot.y || bot.y <= 0.0) {
            out.a = vec2<f32>(max(top.x, 0.0), min(top.y, tmax));
        } else {
            out.a = vec2<f32>(max(top.x, 0.0), min(bot.x, tmax));
            out.b = vec2<f32>(max(bot.y, 0.0), min(top.y, tmax));
        }
        return out;
    }
    // A slab between two heights, inside the rect when it has one.
    var lo = 0.0;
    var hi = tmax;
    if (abs(rd.y) < 1e-6) {
        if (ro.y < L.geo_b.x || ro.y > L.geo_b.y) {
            return out;
        }
    } else {
        let t0 = (L.geo_b.x - ro.y) / rd.y;
        let t1 = (L.geo_b.y - ro.y) / rd.y;
        lo = max(lo, min(t0, t1));
        hi = min(hi, max(t0, t1));
    }
    if (L.geo_a.w > 0.5) {
        let inv = 1.0 / select(rd.xz, vec2<f32>(1e-6), abs(rd.xz) < vec2<f32>(1e-6));
        let ta = (vec2<f32>(L.geo_a.x, L.geo_a.z) - ro.xz) * inv;
        let tb = (L.geo_c.xy - ro.xz) * inv;
        let tn = min(ta, tb);
        let tf = max(ta, tb);
        lo = max(lo, max(tn.x, tn.y));
        hi = min(hi, min(tf.x, tf.y));
    }
    out.a = vec2<f32>(lo, hi);
    return out;
}

// What reaches a sample from the sun: the self-shadow march toward it, the
// planet's shadow, and the air it crossed. `sh` is (sun light, optical depth
// toward the sun).
fn cl_sun_at(L: CloudLayerU, pl: vec3<f32>, ll: vec3<f32>) -> vec2<f32> {
    let n = max(L.shape2.w, 1.0);
    let dist = L.light.z;
    let ds = dist / n;
    var tau = 0.0;
    for (var i = 0.0; i < n; i = i + 1.0) {
        let s = cl_density(L, pl + ll * ((i + 0.5) * ds), false, 0.0);
        tau += s.dens * ds;
    }
    var vis = 1.0;
    if (L.kind.x < 0.5) {
        let o = pl - L.geo_a.xyz;
        let b = dot(o, ll);
        if (b < 0.0) {
            let perp = o - ll * b;
            let r = L.geo_a.w;
            vis = smoothstep(r * r * 0.985, r * r * 1.015, dot(perp, perp));
        }
    }
    return vec2<f32>(vis, tau * L.shape.x);
}

struct CloudMarch {
    scat: vec3<f32>,
    trans: f32,
    front: f32,
    // Σ t · (light taken out), for the mean distance the atmosphere covers
    wt: f32,
    wsum: f32,
};

fn cl_march_span(L: CloudLayerU, ro: vec3<f32>, rd: vec3<f32>, span: vec2<f32>, steps: f32, jit: f32, pix: f32, acc_in: CloudMarch) -> CloudMarch {
    var acc = acc_in;
    let len = span.y - span.x;
    if (len <= 0.0 || acc.trans < 0.01) {
        return acc;
    }
    let rl = cl_to_layer(L, ro);
    let dl = cl_to_layer(L, rd);
    let n = max(steps, 2.0);
    // From inside the layer, steps start short and grow: the cloud at arm's
    // length is drawn as finely as the march can afford.
    let inside = span.x <= 0.0;
    let ext = L.shape.x;
    let absorb = L.optics.x;
    let scatter = L.optics.y;
    let sig_t = ext * (absorb + scatter);
    for (var k = 0.0; k < n; k = k + 1.0) {
        var t0 = 0.0;
        var t1 = 0.0;
        if (inside) {
            let u0 = (k + jit) / n;
            let u1 = (k + 1.0 + jit) / n;
            t0 = span.x + len * u0 * u0;
            t1 = span.x + len * min(u1 * u1, 1.0);
        } else {
            t0 = span.x + len * (k + jit) / n;
            t1 = span.x + len * min((k + 1.0 + jit) / n, 1.0);
        }
        let dt = max(t1 - t0, 0.0);
        let t = t0;
        if (t > span.y) {
            break;
        }
        let pl = rl + dl * t;
        let s = cl_density(L, pl, true, t * pix);
        if (s.dens <= 1e-4) {
            continue;
        }
        let p = ro + rd * t;
        let lw = flsl_sun_dir(p);
        let ll = cl_to_layer(L, lw);
        let sun = flsl_sun_color(p);
        let sv = cl_sun_at(L, pl, ll);
        let cth = dot(rd, lw);
        // The air between the star and this sample: deeper and redder the
        // lower the star stands over it (the same air mass as the sky's disc).
        var up = vec3<f32>(0.0, 1.0, 0.0);
        if (L.kind.x < 0.5) {
            up = normalize(pl - L.geo_a.xyz);
        }
        let mu = dot(up, ll);
        var t_sun = vec3<f32>(1.0);
        var day = smoothstep(-0.25, 0.2, mu);
        // The light the sky and ground throw on a cloud: the scene's ambient,
        // but only half its hue. Skylight on a cloud is pale, and the full
        // colour washes the whole body blue.
        let amb = cl_pale(G.ambient.rgb, 0.5);
        var amb_sky = amb * 1.6;
        var amb_gnd = amb * 0.5 + sun * 0.04 * max(mu, 0.0);
        if (L.kind.w > 0.5) {
            let H = max(L.atmo.x, 1e-3);
            let alt = clamp((length(pl - L.geo_a.xyz) - L.geo_a.w) / H, 0.0, 1.0);
            let air = L.atmo.y * 2.0 * (1.0 - alt) * (1.0 - alt);
            let mass = 1.0 / (max(mu, 0.0) + 0.12);
            t_sun = exp(-vec3<f32>(0.03, 0.05, 0.09) * air * mass * 2.0);
            // The air's colour tints the skylight, faintly: the blue a
            // camera sees through the air is the composite's, not the cloud's.
            let air_c = cl_pale(L.atmo_col.rgb, 0.3);
            amb_sky = air_c * (0.04 + 0.4 * day);
            amb_gnd = air_c * 0.12 * day + sun * 0.06 * max(mu, 0.0);
        } else {
            day = 1.0;
        }
        let tau = sv.y;
        // Multiple scattering, a few octaves of ever weaker, wider, deeper
        // light (Wrenninge); the first is single scattering.
        var ms = 0.0;
        var a = 1.0;
        var bk = 1.0;
        var ck = 1.0;
        let oct = 1 + i32(round(min(L.optics.w, 0.5) * 4.0));
        for (var o = 0; o < 3; o = o + 1) {
            if (o >= oct) {
                break;
            }
            ms += a * cl_phase(L, cth, ck) * exp(-tau * bk);
            a *= max(L.optics.w, 0.05);
            bk *= 0.35;
            ck *= 0.5;
        }
        // The silver lining: a tight forward lobe through thin cloud.
        ms += L.phase.w * cl_hg(cth, 0.99 - 0.5 * L.light.x) * exp(-tau) * 0.15;
        // Beer-Powder: the dark rim of a heap seen away from the sun.
        let pw = 1.0 - exp(-s.dens * 8.0);
        let pw_eff = mix(pw, 1.0, 0.5 + 0.5 * cth);
        let powder = mix(1.0, pw_eff, L.optics.z);
        let dark = (1.0 - 0.85 * L.light.y) * (1.0 - 0.5 * s.wet);
        let sun_in = sun * t_sun * sv.x * ms * powder * dark * CL_SUN_GAIN;
        let amb_in = mix(L.amb_bot.rgb * amb_gnd, L.amb_top.rgb * amb_sky, sqrt(s.h)) * dark;
        let src = (sun_in + amb_in) * L.tint.rgb * scatter * ext * s.dens;
        let st = max(sig_t * s.dens, 1e-7);
        let tr = exp(-st * dt);
        // Energy-conserving integration over the step (Hillaire).
        let integ = (src - src * tr) / st;
        acc.scat += acc.trans * integ;
        let took = acc.trans * (1.0 - tr);
        acc.wt += took * t;
        acc.wsum += took;
        if (acc.front >= CL_FAR && acc.trans * tr < 0.97) {
            acc.front = t;
        }
        acc.trans *= tr;
        if (acc.trans < 0.01) {
            break;
        }
    }
    return acc;
}

struct CloudOut {
    @location(0) color: vec4<f32>,
    @location(1) dist: vec4<f32>,
};

// The full-res pixel a low-res texel stands for: the one at the texel's
// centre, so the march and the upsample agree on where it looked.
fn cl_full_px(lo: vec2<u32>) -> vec2<u32> {
    let full = vec2<u32>(CL.size.zw);
    let s = CL.info.w;
    let px = vec2<u32>((vec2<f32>(lo) + 0.5) * s);
    return min(px, full - vec2<u32>(1u));
}

fn cl_ndc(px: vec2<u32>) -> vec2<f32> {
    let full = CL.size.zw;
    return vec2<f32>(
        (f32(px.x) + 0.5) / full.x * 2.0 - 1.0,
        1.0 - (f32(px.y) + 0.5) / full.y * 2.0,
    );
}

// The scene's distance at a full-res pixel along its ray, CL_FAR for the sky.
// The distance to what the scene drew at `px`, and how far that distance
// could be off. The depth buffer keeps far less than a metre's worth of
// precision at a planet's distance: one step of it can span kilometres, so a
// march clipped at the raw value would cut a shell into rings.
fn cl_scene_dist(px: vec2<u32>, ro: vec3<f32>, rd: vec3<f32>) -> vec2<f32> {
    let d = textureLoad(cl_depth, px, 0).x;
    if (d >= 1.0) {
        return vec2<f32>(CL_FAR, 0.0);
    }
    let ndc = cl_ndc(px);
    let wp = G.inv_view_proj * vec4<f32>(ndc, d, 1.0);
    let t = max(dot(wp.xyz / wp.w - ro, rd), 0.0);
    // A few steps of the buffer's own precision further on.
    let d2 = min(d + 4.8e-7, 0.99999994);
    let wq = G.inv_view_proj * vec4<f32>(ndc, d2, 1.0);
    let t2 = max(dot(wq.xyz / wq.w - ro, rd), 0.0);
    return vec2<f32>(t, abs(t2 - t));
}

@fragment
fn fs_cloud_march(in: VOut) -> CloudOut {
    let lo = vec2<u32>(in.clip.xy);
    let px = cl_full_px(lo);
    let ndc = cl_ndc(px);
    let ro = camera_ray_origin(ndc);
    let rd = camera_ray_dir(ndc, ro);
    let sd = cl_scene_dist(px, ro, rd);
    let tscene = sd.x;
    var acc: CloudMarch;
    acc.scat = vec3<f32>(0.0);
    acc.trans = 1.0;
    acc.front = CL_FAR;
    acc.wt = 0.0;
    acc.wsum = 0.0;
    // Every layer's spans, nearest first.
    var st: array<vec2<f32>, 8>;
    var sl: array<u32, 8>;
    var ns = 0u;
    var total = 0.0;
    let nl = min(u32(CL.info.x), 4u);
    for (var i = 0u; i < nl; i = i + 1u) {
        let sp = cl_spans(CL.layers[i], ro, rd, tscene, sd.y);
        if (sp.a.y > sp.a.x) {
            st[ns] = sp.a;
            sl[ns] = i;
            ns += 1u;
            total += sp.a.y - sp.a.x;
        }
        if (sp.b.y > sp.b.x) {
            st[ns] = sp.b;
            sl[ns] = i;
            ns += 1u;
            total += sp.b.y - sp.b.x;
        }
    }
    for (var i = 1u; i < ns; i = i + 1u) {
        var j = i;
        while (j > 0u && st[j - 1u].x > st[j].x) {
            let ts = st[j];
            st[j] = st[j - 1u];
            st[j - 1u] = ts;
            let tl = sl[j];
            sl[j] = sl[j - 1u];
            sl[j - 1u] = tl;
            j -= 1u;
        }
    }
    let budget = max(CL.info.y, 4.0);
    // The angle one march texel spans: a full pixel's, times the full
    // pixels a texel covers (`info.w`).
    let pix = length(camera_ray_dir(cl_ndc(px + vec2<u32>(1u, 0u)), ro) - rd) * max(CL.info.w, 1.0);
    let jit = fract(ign(lo) + CL.info.z * 0.61803398875);
    for (var i = 0u; i < ns; i = i + 1u) {
        let len = st[i].y - st[i].x;
        let steps = clamp(ceil(budget * len / max(total, 1e-3)), 4.0, budget);
        acc = cl_march_span(CL.layers[sl[i]], ro, rd, st[i], steps, jit, pix, acc);
    }
    var out: CloudOut;
    var col = acc.scat;
    let alpha = 1.0 - acc.trans;
    if (alpha > 1e-4) {
        // The air between the camera and the cloud, as a surface there sees it.
        let tm = acc.wt / max(acc.wsum, 1e-6);
        let unpre = col / alpha;
        col = atmo_composite(unpre, rd, tm, false) * alpha;
    }
    if (!all(col == col)) {
        col = vec3<f32>(0.0);
    }
    out.color = vec4<f32>(col, acc.trans);
    out.dist = vec4<f32>(acc.front, tscene, 0.0, 0.0);
    return out;
}

// The upsample: each full-res pixel takes the low-res texels around it that
// looked at about the same distance it did, so a mountain's edge against
// cloudy sky stays the mountain's, then lays the clouds over the scene
// (premultiplied: colour + scene × transmittance).
@fragment
fn fs_cloud_composite(in: VOut) -> @location(0) vec4<f32> {
    let px = vec2<u32>(in.clip.xy);
    let ndc = cl_ndc(px);
    let ro = camera_ray_origin(ndc);
    let rd = camera_ray_dir(ndc, ro);
    let sd = cl_scene_dist(px, ro, rd);
    let d = sd.x;
    let lo_size = vec2<i32>(CL.size.xy);
    let lp = (vec2<f32>(px) + 0.5) / CL.info.w - 0.5;
    let b = vec2<i32>(floor(lp));
    let f = lp - vec2<f32>(b);
    var sum = vec4<f32>(0.0);
    var wsum = 0.0;
    var front = 0.0;
    var best = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    var best_front = CL_FAR;
    var best_err = CL_FAR;
    for (var k = 0; k < 4; k = k + 1) {
        let o = vec2<i32>(k & 1, k >> 1u);
        let q = clamp(b + o, vec2<i32>(0), lo_size - vec2<i32>(1));
        let c = textureLoad(cl_lo_color, q, 0);
        let dd = textureLoad(cl_lo_dist, q, 0).xy;
        let wb = select(1.0 - f.x, f.x, o.x == 1) * select(1.0 - f.y, f.y, o.y == 1);
        var err = 0.0;
        if (d < CL_FAR * 0.5 || dd.y < CL_FAR * 0.5) {
            // Within what the depth buffer can tell apart, two distances are
            // the same surface: at a planet's range that is kilometres, and
            // reading it as an edge left each pixel to one texel's colour.
            let gap = max(abs(min(d, 1e7) - min(dd.y, 1e7)) - 2.0 * sd.y, 0.0);
            err = gap / max(min(d, dd.y), 1.0);
        }
        let w = wb * exp(-err * 12.0) + 1e-6 * wb;
        sum += c * w;
        front += min(dd.x, 1e7) * w;
        wsum += w;
        if (err < best_err) {
            best_err = err;
            best = c;
            best_front = dd.x;
        }
    }
    var c = best;
    var fr = best_front;
    if (wsum > 1e-3) {
        c = sum / wsum;
        fr = front / wsum;
    }
    // A surface in front of every cloud this pixel's texels found keeps its
    // own colour.
    if (d + sd.y < fr && d < CL_FAR * 0.5) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    return c;
}
