// The cloud layers' noise volumes, made once on the GPU (card 0589).
//
// Both tile in all three axes, so a layer reads them with a repeating sampler
// at any scale and never shows a seam.
//
// - shape (`size` 96): R Perlin-Worley (billowy Perlin fbm carved by Worley),
//   G, B, A Worley fbm at 4, 8 and 16 cells a side: the octaves a layer's
//   `shapeOctaves` wears the base down with.
// - detail (`size` 32): R, G, B Worley fbm at 4, 8 and 16 cells a side, the
//   erosion that frays a cloud's edge.

struct NoiseU {
    // x size, y which (0 shape, 1 detail)
    info: vec4<u32>,
};

@group(0) @binding(0) var<uniform> NU: NoiseU;
@group(0) @binding(1) var out_tex: texture_storage_3d<rgba8unorm, write>;

fn pcg3(v_in: vec3<u32>) -> vec3<u32> {
    var v = v_in * 1664525u + 1013904223u;
    v.x += v.y * v.z;
    v.y += v.z * v.x;
    v.z += v.x * v.y;
    v = v ^ (v >> vec3<u32>(16u));
    v.x += v.y * v.z;
    v.y += v.z * v.x;
    v.z += v.x * v.y;
    return v;
}

fn hash3(c: vec3<i32>, seed: u32) -> vec3<f32> {
    let h = pcg3(vec3<u32>(c) + vec3<u32>(seed * 7919u, seed * 104729u, seed * 1299709u));
    return vec3<f32>(h) / 4294967295.0;
}

fn wrap(c: vec3<i32>, period: i32) -> vec3<i32> {
    return ((c % period) + period) % period;
}

// Worley F1 over a lattice of `freq` cells a tile, inverted (1 in a cell's
// heart, 0 at its edge).
fn worley(p: vec3<f32>, freq: i32, seed: u32) -> f32 {
    let q = p * f32(freq);
    let c = vec3<i32>(floor(q));
    let f = fract(q);
    var md = 1e9;
    for (var z = -1; z <= 1; z = z + 1) {
        for (var y = -1; y <= 1; y = y + 1) {
            for (var x = -1; x <= 1; x = x + 1) {
                let o = vec3<i32>(x, y, z);
                let fp = vec3<f32>(o) + hash3(wrap(c + o, freq), seed);
                let d = fp - f;
                md = min(md, dot(d, d));
            }
        }
    }
    return 1.0 - clamp(sqrt(md), 0.0, 1.0);
}

fn worley_fbm(p: vec3<f32>, freq: i32, seed: u32) -> f32 {
    return worley(p, freq, seed) * 0.625 + worley(p, freq * 2, seed + 1u) * 0.25 + worley(p, freq * 4, seed + 2u) * 0.125;
}

fn fade(t: vec3<f32>) -> vec3<f32> {
    return t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
}

fn grad(c: vec3<i32>, period: i32, f: vec3<f32>) -> f32 {
    let h = hash3(wrap(c, period), 17u) * 2.0 - 1.0;
    return dot(normalize(h + vec3<f32>(1e-4)), f);
}

// Gradient noise repeating every `period` cells, about −1..1.
fn perlin(p: vec3<f32>, period: i32) -> f32 {
    let q = p * f32(period);
    let c = vec3<i32>(floor(q));
    let f = fract(q);
    let u = fade(f);
    let n000 = grad(c, period, f);
    let n100 = grad(c + vec3<i32>(1, 0, 0), period, f - vec3<f32>(1.0, 0.0, 0.0));
    let n010 = grad(c + vec3<i32>(0, 1, 0), period, f - vec3<f32>(0.0, 1.0, 0.0));
    let n110 = grad(c + vec3<i32>(1, 1, 0), period, f - vec3<f32>(1.0, 1.0, 0.0));
    let n001 = grad(c + vec3<i32>(0, 0, 1), period, f - vec3<f32>(0.0, 0.0, 1.0));
    let n101 = grad(c + vec3<i32>(1, 0, 1), period, f - vec3<f32>(1.0, 0.0, 1.0));
    let n011 = grad(c + vec3<i32>(0, 1, 1), period, f - vec3<f32>(0.0, 1.0, 1.0));
    let n111 = grad(c + vec3<i32>(1, 1, 1), period, f - vec3<f32>(1.0, 1.0, 1.0));
    let x0 = mix(mix(n000, n100, u.x), mix(n010, n110, u.x), u.y);
    let x1 = mix(mix(n001, n101, u.x), mix(n011, n111, u.x), u.y);
    return mix(x0, x1, u.z);
}

fn perlin_fbm(p: vec3<f32>, period: i32) -> f32 {
    var v = 0.0;
    var amp = 0.5;
    var per = period;
    for (var i = 0; i < 4; i = i + 1) {
        v += amp * perlin(p, per);
        per *= 2;
        amp *= 0.5;
    }
    return v;
}

fn remap(v: f32, lo: f32, hi: f32, nlo: f32, nhi: f32) -> f32 {
    return nlo + (v - lo) / (hi - lo) * (nhi - nlo);
}

@compute @workgroup_size(4, 4, 4)
fn make_noise(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = NU.info.x;
    if (any(id >= vec3<u32>(n))) {
        return;
    }
    let p = (vec3<f32>(id) + 0.5) / f32(n);
    var c = vec4<f32>(0.0);
    if (NU.info.y == 0u) {
        // Billowy Perlin, carved by Worley: rounded heaps with crisp gaps.
        let pf = clamp(perlin_fbm(p, 4) * 0.5 + 0.5, 0.0, 1.0);
        let w = worley_fbm(p, 4, 3u);
        let pw = clamp(remap(pf, w - 1.0, 1.0, 0.0, 1.0), 0.0, 1.0);
        c = vec4<f32>(pw, worley_fbm(p, 4, 5u), worley_fbm(p, 8, 9u), worley_fbm(p, 16, 13u));
    } else {
        c = vec4<f32>(worley_fbm(p, 4, 21u), worley_fbm(p, 8, 25u), worley_fbm(p, 16, 29u), 1.0);
    }
    textureStore(out_tex, vec3<i32>(id), c);
}
