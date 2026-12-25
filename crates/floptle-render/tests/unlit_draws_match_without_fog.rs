//! **A flat surface draws the same picture through the lean unlit pipeline as
//! through the full one.** In a frame with no fog and no air
//! (`Raster::set_surface_fog(false)`), a draw whose instances are all unlit
//! goes through `fs_unlit`, and a material shader through its build without
//! the fog compiled in: both exist so an integrated GPU does not run a flat
//! sprite at the register pressure of the lit path and the fog march. Neither
//! may change a pixel.
//!
//! Unlit squares over a picture, solid and half see-through, plain and through
//! a UV window, one glowing, and a material shader, drawn with fog compiled in
//! and out: the two frames must match.

use floptle_render::{
    instance_of_mat, pass_prelude, FlslBlend, Globals, Gpu, MaterialParams, MeshData, Raster, TextureData, Vertex,
};
use glam::{Mat4, Vec3};

const SIZE: u32 = 64;

/// A unit square in the z = 0 plane, uv over the whole picture.
fn square() -> MeshData {
    let vertices = [[-0.5, -0.5, 0.0, 1.0], [0.5, -0.5, 1.0, 1.0], [0.5, 0.5, 1.0, 0.0], [-0.5, 0.5, 0.0, 0.0]]
        .iter()
        .map(|p| Vertex { pos: [p[0], p[1], 0.0], normal: [0.0, 0.0, 1.0], uv: [p[2], p[3]] })
        .collect();
    MeshData { vertices, indices: vec![0, 1, 2, 0, 2, 3], colors: None }
}

/// An 8x8 picture with colour and alpha that change across it, so a wrong
/// uv, a lost tint or a lost alpha shows.
fn picture() -> TextureData {
    let mut pixels = Vec::new();
    for y in 0..8u32 {
        for x in 0..8u32 {
            pixels.extend_from_slice(&[(x * 32) as u8, (y * 32) as u8, 200, if (x + y) % 3 == 0 { 90 } else { 255 }]);
        }
    }
    TextureData { pixels, width: 8, height: 8 }
}

#[test]
fn unlit_surfaces_draw_the_same_with_the_fog_compiled_out() {
    let gpu = Gpu::headless(SIZE, SIZE);
    if !gpu.adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
        eprintln!("skipped — this device cannot build the raster pass, so nothing can be drawn");
        return;
    }
    let out = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("unlit-parity"),
        size: wgpu::Extent3d { width: SIZE, height: SIZE, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: gpu.config.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = out.create_view(&wgpu::TextureViewDescriptor::default());
    let mut raster = Raster::new(&gpu);
    let mesh = raster.register(&gpu, &square(), Some(&picture()));

    let src = "shader s {\n  stage fragment\n  output color = vec4(uv.x, 0.3, uv.y, 1)\n}\n";
    let compiled = floptle_shader::compile_fragment(src).unwrap_or_else(|e| panic!("{e}\n{src}"));
    floptle_shader::validate(pass_prelude(), &compiled.chunk).unwrap_or_else(|e| panic!("naga: {}", e.message));
    let chunk = format!("{}\n{}", floptle_shader::stdlib::SUPPORT_WGSL, compiled.chunk);
    let shader = raster.register_flsl_shader(&gpu, &chunk, 0, FlslBlend::Opaque, None);
    let params = compiled.pack_params(&|_| None, &|_| None);
    let bind = raster.set_flsl_binding(&gpu, None, shader, &params, &[]);

    let globals = Globals {
        view_proj: Mat4::orthographic_rh(-2.0, 2.0, -2.0, 2.0, -10.0, 10.0).to_cols_array_2d(),
        light_dir: [0.0, 0.0, 1.0, 0.0],
        light_color: [1.0, 1.0, 1.0, 0.0],
        ambient: [0.3, 0.3, 0.3, 0.0],
        ..Default::default()
    };
    let at = |x: f32, y: f32, z: f32, s: f32| Mat4::from_translation(Vec3::new(x, y, z)) * Mat4::from_scale(Vec3::splat(s));
    let unlit = |color: [f32; 3]| MaterialParams { unlit: true, ..MaterialParams::flat(color) };
    let solid = unlit([1.0, 0.8, 0.6]);
    let see_through = MaterialParams { alpha: 0.5, ..unlit([0.6, 1.0, 0.9]) };
    let window = MaterialParams { tile_mode: 1, tile: [0.5, 0.5, 0.25, 0.25], ..unlit([1.0; 3]) };
    let glowing = MaterialParams { emissive: [0.2, 0.1, 0.0], emissive_strength: 1.0, alpha: 0.7, ..unlit([0.9; 3]) };
    let surfaces = [
        (mesh, None, instance_of_mat(at(-1.0, 1.0, 0.0, 1.8), &solid)),
        (mesh, None, instance_of_mat(at(1.0, 1.0, 0.0, 1.8), &window)),
        (mesh, None, instance_of_mat(at(-0.5, 0.5, 1.0, 1.8), &see_through)),
        (mesh, None, instance_of_mat(at(1.0, -1.0, 1.0, 1.8), &glowing)),
    ];
    let shaded = [(mesh, None, bind, instance_of_mat(at(-1.0, -1.0, 0.5, 1.8), &unlit([1.0; 3])))];

    let mut frame = |fog: bool| {
        raster.set_surface_fog(fog);
        raster.draw_scene_with(&gpu, &view, gpu.depth_view(), globals, &surfaces, &shaded, &[], Some([0.1, 0.1, 0.1, 1.0]), None);
        floptle_render::probe::readback(&gpu, &out)
    };
    let full = frame(true);
    let lean = frame(false);
    let worst = full
        .iter()
        .zip(&lean)
        .flat_map(|(a, b)| a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)))
        .max()
        .unwrap_or(0);
    assert!(worst <= 1, "the lean pipelines changed a pixel by {worst} of 255");
    let lit = full.iter().filter(|p| p[0] > 40 || p[1] > 40 || p[2] > 40).count();
    assert!(lit > (SIZE * SIZE / 2) as usize, "only {lit} pixels drawn: the squares are not on screen");
}
