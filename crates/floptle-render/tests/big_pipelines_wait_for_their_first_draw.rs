//! **On a device that defers pipelines, the big ones wait for their first
//! draw, and draw the same picture when they come.** A browser builds every
//! pipeline in its GPU process on the one thread its watchdog guards; a
//! game's boot asked it for the raster's six lit-surface pipelines and the
//! raymarch's two all at once (100 of 105 s on a software GPU), and a GPU
//! process held that long is ended, device and all. A 2D title screen draws
//! with none of them. (`Gpu::defers_pipelines`, `lazy_pipeline.rs`.)
//!
//! Here a desktop device stands where a browser does
//! (`set_defers_pipelines(true)`): the passes are made with none of those
//! pipelines built, unlit squares draw without building one, a lit square
//! builds the one it needs, and its picture matches a pass that built
//! everything up front.

use floptle_render::{instance_of_mat, Globals, Gpu, MaterialParams, MeshData, Raster, Raymarch, Vertex};
use glam::{Mat4, Vec3};

const SIZE: u32 = 48;

fn square() -> MeshData {
    let vertices = [[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]]
        .iter()
        .map(|p| Vertex { pos: [p[0], p[1], 0.0], normal: [0.0, 0.0, 1.0], uv: [p[0] + 0.5, 0.5 - p[1]] })
        .collect();
    MeshData { vertices, indices: vec![0, 1, 2, 0, 2, 3], colors: None }
}

fn target(gpu: &Gpu) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("deferred-pipelines"),
        size: wgpu::Extent3d { width: SIZE, height: SIZE, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: gpu.config.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

fn globals() -> Globals {
    Globals {
        view_proj: Mat4::orthographic_rh(-2.0, 2.0, -2.0, 2.0, -10.0, 10.0).to_cols_array_2d(),
        light_dir: [0.3, 0.4, 1.0, 0.0],
        light_color: [1.0, 0.9, 0.8, 0.0],
        ambient: [0.2, 0.2, 0.25, 0.0],
        ..Default::default()
    }
}

#[test]
fn big_pipelines_wait_for_the_first_draw_that_needs_them() {
    let mut gpu = Gpu::headless(SIZE, SIZE);
    if !gpu.adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
        eprintln!("skipped — this device cannot build the raster pass, so nothing can be drawn");
        return;
    }
    assert!(!gpu.defers_pipelines(), "a desktop device builds up front unless told otherwise");
    let eager = Raster::new(&gpu);
    assert_eq!(eager.lit_pipelines_built(), 6, "a desktop pass builds every lit pipeline when it is made");
    assert_eq!(Raymarch::new(&gpu).march_pipelines_built(), 2);

    gpu.set_defers_pipelines(true);
    let mut raster = Raster::new(&gpu);
    assert_eq!(raster.lit_pipelines_built(), 0, "a deferring pass built a lit pipeline nothing drew with");
    assert_eq!(Raymarch::new(&gpu).march_pipelines_built(), 0, "a deferring march built its big pipelines up front");

    let out = target(&gpu);
    let view = out.create_view(&wgpu::TextureViewDescriptor::default());
    let mesh = raster.register(&gpu, &square(), None);
    let at = |x: f32, y: f32| Mat4::from_translation(Vec3::new(x, y, 0.0)) * Mat4::from_scale(Vec3::splat(1.8));
    let unlit = MaterialParams { unlit: true, ..MaterialParams::flat([1.0, 0.7, 0.4]) };
    let flat = [(mesh, None, instance_of_mat(at(-1.0, 1.0), &unlit))];
    raster.set_surface_fog(false);
    raster.draw_scene_with(&gpu, &view, gpu.depth_view(), globals(), &flat, &[], &[], Some([0.0, 0.0, 0.0, 1.0]), None);
    let _ = floptle_render::probe::readback(&gpu, &out);
    assert_eq!(raster.lit_pipelines_built(), 0, "an unlit square built a lit pipeline");

    let lit = MaterialParams::flat([0.4, 0.8, 1.0]);
    let scene = [(mesh, None, instance_of_mat(at(-1.0, 1.0), &unlit)), (mesh, None, instance_of_mat(at(1.0, -1.0), &lit))];
    let draw = |r: &mut Raster| {
        r.set_surface_fog(false);
        r.draw_scene_with(&gpu, &view, gpu.depth_view(), globals(), &scene, &[], &[], Some([0.0, 0.0, 0.0, 1.0]), None);
        floptle_render::probe::readback(&gpu, &out)
    };
    let late = draw(&mut raster);
    let built = raster.lit_pipelines_built();
    assert!((1..6).contains(&built), "a lit square built {built} of the six lit pipelines (want the one or two it draws with)");

    let mut eager = eager;
    let mesh_e = eager.register(&gpu, &square(), None);
    assert_eq!(mesh_e, mesh, "both passes number their first mesh alike");
    let early = draw(&mut eager);
    let worst = early.iter().zip(&late).flat_map(|(a, b)| a.iter().zip(b).map(|(x, y)| x.abs_diff(*y))).max().unwrap_or(0);
    assert_eq!(worst, 0, "a pipeline built on first draw changed a pixel by {worst} of 255");
    let drawn = late.iter().filter(|p| p[2] > 60).count();
    assert!(drawn > (SIZE * SIZE / 8) as usize, "only {drawn} pixels drawn: the lit square is not on screen");
}
