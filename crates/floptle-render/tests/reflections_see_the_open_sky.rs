//! **A reflection reads the sky cache by its own narrow lobe.**
//!
//! The cache's cells answer for a wide cone, a diffuse surface's view of the
//! sky. Read straight toward a reflected direction, that cone takes in the
//! ground beside it: over open flat ground a reflection 20 degrees above the
//! horizon read 0.77 where the direction is wide open, and every car door on
//! a flat world lost a quarter of the horizon's band. `sky_specular_visibility`
//! reads the six answers as a cap of open sky instead. These check it against
//! a single ray along each direction, on flat ground with a truck body parked
//! on it: open ground reads open, the ground below an open sky keeps the sky
//! picture's ground, and the point under the truck is no brighter than the
//! cache's own answer.

mod beach;

use beach::*;
use floptle_core::math::DVec3;
use floptle_field::BakedSdf;
use glam::Vec3;

/// Flat ground 0.8 under the water sheet, and a truck body (4 by 2.4 by 2)
/// whose underside is 0.3 over it, in sixteenth-unit cells.
fn lot() -> BakedSdf {
    let (dims, center, half) = ([128u32, 40, 128], [0.0f32, -0.5, 0.0], [8.0f32, 2.5, 8.0]);
    let n = (dims[0] * dims[1] * dims[2]) as usize;
    let mut distance = Vec::with_capacity(n);
    for iz in 0..dims[2] {
        for iy in 0..dims[1] {
            for ix in 0..dims[0] {
                let at = |i: u32, a: usize| center[a] - half[a] + (i as f32 + 0.5) / dims[a] as f32 * 2.0 * half[a];
                let p = Vec3::new(at(ix, 0), at(iy, 1), at(iz, 2));
                let q = (p - Vec3::new(0.0, 0.9, 0.0)).abs() - Vec3::new(2.0, 0.6, 1.0);
                let truck = q.max(Vec3::ZERO).length() + q.max_element().min(0.0);
                distance.push((p.y + 0.8).min(truck));
            }
        }
    }
    BakedSdf { dims, center, half_extent: half, distance, color: vec![[120, 110, 90, 0]; n] }
}

/// The reads, each taking the place of `sky_occlusion(p, n, reach)` in a
/// water shader with `n` as the reflected direction: the cache's own answer
/// toward it, the reflection's (a glossy 0.2, off a level surface), and one
/// ray along it.
const READS: &str = r#"
fn read_cached(p: vec3<f32>, n: vec3<f32>, reach: f32) -> f32 {
    let c = sky_cached(p, n);
    return select(0.77, c.x, c.y > 0.0);
}
fn read_spec(p: vec3<f32>, n: vec3<f32>, reach: f32) -> f32 {
    return sky_specular_visibility(p, vec3<f32>(0.0, 1.0, 0.0), n, 0.2);
}
fn read_ray(p: vec3<f32>, n: vec3<f32>, reach: f32) -> f32 {
    let base = shadow_lift_base(p);
    let ro = p + n * base;
    return field_march(ro, n, 64.0, base * 3.0, base, base, 48, field_sweep(ro, n, reach, 64.0, FIELD_ALL));
}
"#;

#[test]
fn a_reflection_over_open_ground_sees_the_sky_and_one_under_a_truck_does_not_gain_it() {
    let Some(mut beach) = Beach::new(lot()) else { return };
    beach.raymarch.set_sky_cache(&beach.gpu, Some(6.0));
    let (globals, eye, rm) = beach.stage_with(View::Knolls, Layout::Empty, DVec3::ZERO);
    beach.settle(rm, eye);
    let mut read = |call: &str, f: &str| {
        let b = beach.shader_with(call, Some(("sky_occlusion(", f)), READS);
        beach.draw(globals, eye, b);
        beach.read()
    };
    // Under the truck: where a ray straight up meets it.
    let up = read("skyOcclusion(worldPos, vec3(0, 1, 0), 6)", "read_ray(");
    for deg in [-20.0f32, 10.0, 20.0, 35.0, 90.0] {
        let (s, c) = deg.to_radians().sin_cos();
        let call = format!("skyOcclusion(worldPos, vec3({:.4}, {s:.4}, {:.4}), 6)", c * std::f32::consts::FRAC_1_SQRT_2, c * std::f32::consts::FRAC_1_SQRT_2);
        let (cached, spec, ray) = (read(&call, "read_cached("), read(&call, "read_spec("), read(&call, "read_ray("));
        let mut sums = [[0.0f64; 3]; 2];
        let mut count = [0usize; 2];
        for k in 0..up.len() {
            let (Some(a), Some(b), Some(r), Some(u)) = (cached[k], spec[k], ray[k], up[k]) else { continue };
            if (a - 0.77).abs() < 0.004 {
                continue; // not served by the cache
            }
            let under = usize::from(u < 0.5);
            sums[under][0] += a as f64;
            sums[under][1] += b as f64;
            sums[under][2] += r as f64;
            count[under] += 1;
        }
        let mean = |i: usize, j: usize| sums[i][j] / count[i].max(1) as f64;
        println!(
            "{deg:>4} deg: open {} px: cache {:.3}, reflection {:.3}, ray {:.3}; under {} px: cache {:.3}, reflection {:.3}, ray {:.3}",
            count[0], mean(0, 0), mean(0, 1), mean(0, 2), count[1], mean(1, 0), mean(1, 1), mean(1, 2)
        );
        assert!(count[0] > 100_000 && count[1] > 5_000, "the fixture: {count:?} pixels open and under the truck");
        if deg < 0.0 {
            // Below the horizon of open ground: the sunlit ground, which the
            // sky picture's lower half stands in for, not darkness.
            assert!(mean(0, 1) >= 0.9, "{deg} deg over open ground: the reflection reads {:.3}, darkening the sky picture's ground", mean(0, 1));
            continue;
        }
        assert!(
            mean(0, 1) >= mean(0, 2) - 0.05,
            "{deg} deg over open ground: the reflection reads {:.3} of the sky where the ray along it reads {:.3}",
            mean(0, 1),
            mean(0, 2)
        );
        if deg >= 90.0 {
            assert!(
                mean(1, 1) <= mean(1, 0) + 0.02,
                "straight up under the truck: the reflection reads {:.3}, brighter than the cache's own {:.3}",
                mean(1, 1),
                mean(1, 0)
            );
        }
    }
}
