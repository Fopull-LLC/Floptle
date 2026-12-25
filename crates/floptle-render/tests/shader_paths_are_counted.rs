//! **The colour pass says which fragment shader each draw went through.**
//! A bucket of unlit sprites draws through the lean sprite shader (`fs_unlit`)
//! in a frame without fog or air, and everything else through the full one
//! (`fs`); a material shader through its build with the fog compiled out, or
//! its full build. The choice is automatic, so it is counted
//! (`EncodeStats::shader_paths`, `perf.counts().leanDraws` and the rest) with
//! the reason for every full draw: lit, terrain, fog, or forced by
//! `Raster::set_lean_shaders(false)`.

use floptle_core::profile::ShaderPaths;
use floptle_render::{
    instance_of_mat, pass_prelude, FlslBlend, Globals, Gpu, InstanceRaw, MaterialParams, MeshData, MeshId, Raster,
    TextureData, Vertex,
};
use glam::{Mat4, Vec3};

const SIZE: u32 = 32;

fn square() -> MeshData {
    let vertices = [[-0.5, -0.5, 0.0, 1.0], [0.5, -0.5, 1.0, 1.0], [0.5, 0.5, 1.0, 0.0], [-0.5, 0.5, 0.0, 0.0]]
        .iter()
        .map(|p| Vertex { pos: [p[0], p[1], 0.0], normal: [0.0, 0.0, 1.0], uv: [p[2], p[3]] })
        .collect();
    MeshData { vertices, indices: vec![0, 1, 2, 0, 2, 3], colors: None }
}

fn picture(shade: u8) -> TextureData {
    TextureData { pixels: [shade, 120, 200, 255].repeat(16), width: 4, height: 4 }
}

#[test]
fn lean_and_full_draws_are_counted_with_their_reasons() {
    let gpu = Gpu::headless(SIZE, SIZE);
    if !gpu.adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
        eprintln!("skipped — this device cannot build the raster pass, so nothing can be drawn");
        return;
    }
    let out = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("shader-paths"),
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
    // Two sprites with pictures of their own: two buckets.
    let a = raster.register(&gpu, &square(), Some(&picture(40)));
    let b = raster.register(&gpu, &square(), Some(&picture(220)));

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
    let at = |x: f32, y: f32, z: f32| Mat4::from_translation(Vec3::new(x, y, z)) * Mat4::from_scale(Vec3::splat(1.5));
    let unlit = MaterialParams { unlit: true, ..MaterialParams::flat([1.0; 3]) };
    let see_through = MaterialParams { alpha: 0.5, ..unlit };
    let lit = MaterialParams::flat([1.0; 3]);
    let shaded = [(a, None, bind, instance_of_mat(at(-1.0, -1.0, 0.5), &unlit))];

    let frame = |raster: &mut Raster, surfaces: &[(MeshId, Option<floptle_render::TexId>, InstanceRaw)]| -> ShaderPaths {
        let _ = raster.take_encode_stats();
        raster.draw_scene_with(&gpu, &view, gpu.depth_view(), globals, surfaces, &shaded, &[], Some([0.0, 0.0, 0.0, 1.0]), None);
        raster.take_encode_stats().shader_paths
    };

    // Unlit sprites, one solid and two see-through, in a frame without fog:
    // every bucket lean, the material shader fogless.
    let sprites = [
        (a, None, instance_of_mat(at(-1.0, 1.0, 0.0), &unlit)),
        (b, None, instance_of_mat(at(1.0, 1.0, 0.0), &unlit)),
        (b, None, instance_of_mat(at(1.0, -1.0, 1.0), &see_through)),
        (a, None, instance_of_mat(at(0.0, 0.0, 1.5), &see_through)),
    ];
    raster.set_surface_fog(false);
    let p = frame(&mut raster, &sprites);
    assert!(p.lean_draws >= 3, "unlit sprites drew lean {} times: {p:?}", p.lean_draws);
    assert_eq!(p.lean_instances, 4, "{p:?}");
    assert_eq!((p.full_draws, p.full_instances), (0, 0), "an unlit sprite drew through the full shader: {p:?}");
    assert_eq!((p.flsl_fogless_draws, p.flsl_full_draws), (1, 0), "{p:?}");

    // One sprite lit: its bucket full, for being lit; the rest stay lean.
    let mixed = [
        (a, None, instance_of_mat(at(-1.0, 1.0, 0.0), &lit)),
        (b, None, instance_of_mat(at(1.0, 1.0, 0.0), &unlit)),
    ];
    let p = frame(&mut raster, &mixed);
    assert_eq!((p.full_draws, p.full_instances, p.full_because.lit), (1, 1, 1), "{p:?}");
    assert_eq!((p.lean_draws, p.lean_instances), (1, 1), "{p:?}");
    assert_eq!(p.full_because.fog + p.full_because.forced + p.full_because.terrain, 0, "{p:?}");
    assert_eq!(p.summary(), "lean 1 / full 1 (lit 1); shaders fogless 1 / full 0");

    // Fog over the frame: everything full, for the fog, the lit sprite too
    // (fog is the reason that applies first); the material shader full.
    raster.set_surface_fog(true);
    let p = frame(&mut raster, &sprites);
    assert_eq!(p.lean_draws, 0, "{p:?}");
    assert_eq!(p.full_instances, 4, "{p:?}");
    assert_eq!(p.full_because.fog, p.full_draws, "{p:?}");
    assert_eq!((p.flsl_fogless_draws, p.flsl_full_draws), (0, 1), "{p:?}");

    // Lean shaders switched off, fog or not: everything full, forced.
    raster.set_surface_fog(false);
    raster.set_lean_shaders(false);
    assert!(!raster.lean_shaders());
    let p = frame(&mut raster, &sprites);
    assert_eq!(p.lean_draws, 0, "{p:?}");
    assert_eq!(p.full_instances, 4, "{p:?}");
    assert_eq!(p.full_because.forced, p.full_draws, "{p:?}");
    assert_eq!((p.flsl_fogless_draws, p.flsl_full_draws), (0, 1), "forcing left the material shader fogless: {p:?}");

    // …and back on, lean again.
    raster.set_lean_shaders(true);
    let p = frame(&mut raster, &sprites);
    assert_eq!((p.full_draws, p.lean_instances), (0, 4), "{p:?}");
}
