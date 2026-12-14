//! **A soft edge is lit for both of its shares**.
//!
//! An anti-aliased edge is a blend: the raster pass puts `C·a + B·(1-a)` on
//! screen, the sprite's colour over the background's. The 2D light pass
//! corrects the frame by what the light does to each surface, and when its
//! G-buffer held only the front surface the background's share was never
//! corrected. Under a dim base light every lit sprite over a lit floor kept a
//! pale rim of unlit floor; under a bright light, a dark one.
//!
//! A floor, and a disc with a wide soft edge on a later layer in front of it,
//! lit evenly: once by a dim base light alone (0.3) and once by a base of 1
//! plus a sun of 1 (2 in all). An even light scales every pixel by the same
//! amount, the edge band included, so the lit frame must be the unlit one
//! times the light, in linear terms, everywhere — and each edge pixel then
//! lies between the lit disc and the lit floor.
//!
//! * **rim** — a translucent disc (35%) over the floor: the floor under it is
//!   lit for its 65% too, rather than showing through unlit.
//! * **cutout** — the soft disc on a solid material, cut out at half alpha:
//!   its edge is hard on screen, and the light follows the edge that was
//!   drawn rather than the art's soft one.
//!
//! Run: cargo run -p floptle-render --example light2d_edge_probe -- <outdir>

use floptle_render::probe::readback;
use floptle_render::{
    Globals, Gpu, Light2dInstance, Light2dUniform, MaterialParams, MeshId, Projection, Raster, RenderCamera, SurfaceExtras,
    TexId, TexSampling, TextureData, instance_of_mat, mesh,
};
use glam::{DVec3, Mat4, Quat, Vec3};

const S: u32 = 128;
const FLOOR: u32 = 1;
const FRONT: u32 = 2;

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    let gpu = Gpu::headless(S, S);
    let mut raster = Raster::new(&gpu);
    // Dim enough that twice as bright still fits under 1.
    let grey: Vec<u8> = (0..64).flat_map(|_| [90u8, 90, 90, 255]).collect();
    let floor_tex = raster.register_texture(&gpu, &TextureData { pixels: grey, width: 8, height: 8 }, TexSampling::default());
    // A 64-texel disc whose alpha ramps over its outer twelve texels.
    let n = 64u32;
    let disc = |opacity: f32| -> Vec<u8> {
        (0..n * n)
            .flat_map(|i| {
                let (x, y) = ((i % n) as f32 + 0.5 - 32.0, (i / n) as f32 + 0.5 - 32.0);
                let a = ((30.0 - (x * x + y * y).sqrt()) / 12.0).clamp(0.0, 1.0) * opacity;
                [150u8, 110, 60, (a * 255.0).round() as u8]
            })
            .collect()
    };
    let soft = raster.register_texture(&gpu, &TextureData { pixels: disc(1.0), width: n, height: n }, TexSampling::default());
    let veil = raster.register_texture(&gpu, &TextureData { pixels: disc(0.35), width: n, height: n }, TexSampling::default());

    let floor = raster.register(&gpu, &mesh::tilemap(8, 8, 1.0, 1, 1, [0.0, 0.0], &[0; 64]), None);
    let quad = raster.register(&gpu, &mesh::tilemap(1, 1, 1.0, 1, 1, [0.0, 0.0], &[0]), None);
    let opaque = MaterialParams { unlit: true, ..MaterialParams::flat([1.0, 1.0, 1.0]) };
    // A blended material, as every sprite with soft art is drawn: the raster
    // pass mixes the disc over the floor by its picture's alpha rather than
    // cutting it out at half.
    let ext = raster.push_surface_extras(SurfaceExtras { blend: true, ..Default::default() });
    let blended = MaterialParams { alpha: 0.999, ext_index: ext, ..opaque };
    let floor_raw = instance_of_mat(Mat4::IDENTITY, &opaque);
    let disc_at = |m: &MaterialParams| instance_of_mat(
        Mat4::from_scale_rotation_translation(Vec3::new(5.0, 5.0, 1.0), Quat::IDENTITY, Vec3::new(0.0, 0.0, 0.1)),
        m,
    );
    // The same disc on a solid material, cut out at half alpha: the default,
    // and what pixel art draws with. Its edge is hard on screen, so its
    // light must be too — the art's soft alpha below the cutoff is nothing
    // the raster pass drew.
    let cut_raw = disc_at(&opaque);
    let disc_raw = instance_of_mat(
        Mat4::from_scale_rotation_translation(Vec3::new(5.0, 5.0, 1.0), Quat::IDENTITY, Vec3::new(0.0, 0.0, 0.1)),
        &blended,
    );

    let cam = RenderCamera::new(DVec3::new(0.0, 0.0, 10.0), Quat::IDENTITY, Projection::of_camera(1.0, true, 8.0, 0.05, 300_000.0));
    let view_proj = cam.view_proj(1.0);

    let shoot = |raster: &mut Raster, disc_tex: TexId, disc_raw: floptle_render::InstanceRaw, lights: Option<&Light2dUniform>| {
        let size = wgpu::Extent3d { width: S, height: S, depth_or_array_layers: 1 };
        let make = |format: wgpu::TextureFormat, extra: wgpu::TextureUsages| {
            gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("edge"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | extra,
                view_formats: &[],
            })
        };
        let color = make(gpu.surface_format(), wgpu::TextureUsages::COPY_SRC);
        let depth = make(Gpu::DEPTH_FORMAT, wgpu::TextureUsages::empty());
        let (view, dview) = (
            color.create_view(&wgpu::TextureViewDescriptor::default()),
            depth.create_view(&wgpu::TextureViewDescriptor::default()),
        );
        let scene: Vec<(MeshId, Option<TexId>, floptle_render::InstanceRaw)> =
            vec![(floor, Some(floor_tex), floor_raw), (quad, Some(disc_tex), disc_raw)];
        let globals = Globals { view_proj: view_proj.to_cols_array_2d(), ..Default::default() };
        raster.draw_scene(&gpu, &view, &dview, globals, &scene, Some([0.0, 0.0, 0.0, 1.0]), None);
        if let Some(l) = lights {
            let flat = [
                (floor, Some(floor_tex), Light2dInstance::from_raster(&floor_raw, FLOOR, false)),
                (quad, Some(disc_tex), Light2dInstance::from_raster(&disc_raw, FRONT, false)),
            ];
            raster.light2d_pass(&gpu, &view, &dview, (S, S), view_proj.to_cols_array_2d(), l, &flat);
        }
        readback(&gpu, &color)
    };

    let base = Light2dUniform { inv_view_proj: view_proj.inverse().to_cols_array_2d(), ..Default::default() };
    let dim = Light2dUniform { ambient: [0.3, 0.3, 0.3, 0.0], ..base };
    let mut bright = Light2dUniform { count: [1.0, 0.0, 0.0, 0.0], ..base };
    bright.pos[0] = [0.0, 0.0, 0.0, -1.0];
    bright.color[0] = [1.0, 1.0, 1.0, 0.0];
    bright.mask[0] = [(1 << FLOOR) | (1 << FRONT), 0, 0, 0];

    let lin = |c: u8| {
        let v = c as f32 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    let enc = |l: f32| {
        let v = if l <= 0.0031308 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
        v * 255.0
    };
    let mut failures = Vec::new();
    for (case, disc_tex, raw) in [("edge", soft, disc_raw), ("rim", veil, disc_raw), ("cutout", soft, cut_raw)] {
        let unlit = shoot(&mut raster, disc_tex, raw, None);
        for (name, light, k) in [("dim", &dim, 0.3f32), ("bright", &bright, 2.0)] {
            let lit = shoot(&mut raster, disc_tex, raw, Some(light));
            save_png(&lit, &format!("{dir}/light2d_{case}_{name}.png"));
            // The worst pixel along the row through the disc's centre: how far,
            // in 8-bit steps, it is from the unlit one times the light.
            let y = S / 2;
            let at = |px: &[[u8; 4]], x: u32| px[(y * S + x) as usize];
            let mut worst = (0.0f32, 0u32);
            for x in 0..S {
                for ch in 0..3 {
                    let err = (at(&lit, x)[ch] as f32 - enc(lin(at(&unlit, x)[ch]) * k)).abs();
                    if err > worst.0 {
                        worst = (err, x);
                    }
                }
            }
            let x = worst.1;
            println!(
                "{case} {name}: worst x={x}: lit {:?} want {:?} ({:.0} steps off); disc {:?}, floor {:?}",
                &at(&lit, x)[..3],
                [0, 1, 2].map(|ch| enc(lin(at(&unlit, x)[ch]) * k).round() as u8),
                worst.0,
                &at(&lit, S / 2)[..3],
                &at(&lit, 2)[..3],
            );
            if worst.0 > 4.0 {
                failures.push(format!(
                    "{case} under the {name} light: pixel x={x} is {:.0} steps off the unlit frame times the light — \
                     the background's share of a soft edge went unlit",
                    worst.0
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    println!("2D light on soft edges OK — LOOK at light2d_edge_*.png and light2d_rim_*.png");
}

fn save_png(px: &[[u8; 4]], path: &str) {
    let flat: Vec<u8> = px.iter().flat_map(|p| *p).collect();
    let file = std::fs::File::create(path).expect("create png");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), S, S);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&flat).unwrap();
}
