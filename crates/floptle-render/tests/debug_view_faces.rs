//! **The debug view says which side of a surface the camera sees**
//! (`app.setDebugView`): grey for a front face whose normal faces the camera,
//! yellow for a front face whose normal points away, and magenta for a back
//! face. A surface its own shader draws shows the same, so water and glass
//! cannot hide a wrong face behind their look.
//!
//! One square fills the frame in front of a perspective camera, wound three
//! ways: as its normal says (grey), wound backwards (magenta), and with its
//! normal turned away from the camera (yellow). Each is drawn by the built-in
//! surface and by a shader of its own.

use floptle_render::{
    instance_of, instance_of_mat, pass_prelude, DebugView, FlslBlend, Globals, Gpu, MaterialParams, MeshData, Raster,
    Vertex,
};
use glam::Mat4;

const SIZE: u32 = 32;

/// The square 2 m in front of the camera, its corners counter-clockwise seen
/// from in front when `ccw`, and its normal along `nz`.
fn square(ccw: bool, nz: f32) -> MeshData {
    let vertices = [[-2.0, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]
        .iter()
        .map(|p| Vertex { pos: [p[0], p[1], -2.0], normal: [0.0, 0.0, nz], uv: [0.5, 0.5] })
        .collect();
    let indices = if ccw { vec![0, 1, 2, 0, 2, 3] } else { vec![0, 2, 1, 0, 3, 2] };
    MeshData { vertices, indices, colors: None }
}

/// The middle pixel, as written (sRGB bytes on an sRGB target).
fn middle(gpu: &Gpu, tex: &wgpu::Texture) -> [u8; 3] {
    let px = floptle_render::probe::readback(gpu, tex);
    let p = px[(SIZE / 2 * SIZE + SIZE / 2) as usize];
    [p[0], p[1], p[2]]
}

fn kind(c: [u8; 3]) -> &'static str {
    let [r, g, b] = c.map(|v| v as i32);
    if r > 150 && b > 150 && g < 60 {
        "magenta"
    } else if r > 150 && g > 150 && b < 60 {
        "yellow"
    } else if r > 100 && (r - g).abs() < 20 && (g - b).abs() < 20 {
        "grey"
    } else {
        "something else"
    }
}

#[test]
fn the_faces_view_tells_front_from_back_on_every_surface() {
    let gpu = Gpu::headless(SIZE, SIZE);
    if !gpu.adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
        eprintln!("skipped — this device cannot build the raster pass, so nothing can be drawn");
        return;
    }
    let out = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("debug-faces"),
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
    // A shader that draws flat red: under the debug view it must not show.
    let src = "shader s {\n  stage fragment\n  output color = vec4(1, 0, 0, 1)\n}\n";
    let compiled = floptle_shader::compile_fragment(src).unwrap_or_else(|e| panic!("{e}\n{src}"));
    floptle_shader::validate(pass_prelude(), &compiled.chunk).unwrap_or_else(|e| panic!("naga: {}", e.message));
    let chunk = format!("{}\n{}", floptle_shader::stdlib::SUPPORT_WGSL, compiled.chunk);
    let shader = raster.register_flsl_shader(&gpu, &chunk, 0, FlslBlend::Opaque, None);
    let params = compiled.pack_params(&|_| None, &|_| None);
    let bind = raster.set_flsl_binding(&gpu, None, shader, &params, &[]);
    // The camera at the origin looking down -z, as every view is drawn.
    let globals = Globals {
        view_proj: Mat4::perspective_rh(1.2, 1.0, 0.1, 100.0).to_cols_array_2d(),
        light_dir: [0.0, 0.0, 1.0, 0.0],
        light_color: [1.0, 1.0, 1.0, 0.0],
        ambient: [0.5, 0.5, 0.5, 0.0],
        ..Default::default()
    };

    raster.set_debug_view(DebugView::Faces);
    for (what, ccw, nz, want) in [
        ("wound as its normal says", true, 1.0, "grey"),
        ("wound backwards", false, 1.0, "magenta"),
        ("with its normal turned away", true, -1.0, "yellow"),
    ] {
        let mesh = raster.register(&gpu, &square(ccw, nz), None);
        raster.draw_scene(&gpu, &view, gpu.depth_view(), globals, &[(mesh, None, instance_of(Mat4::IDENTITY, [1.0; 3]))], Some([0.0, 0.0, 0.0, 1.0]), None);
        let c = middle(&gpu, &out);
        assert_eq!(kind(c), want, "the built-in surface {what} drew {c:?}");

        let draws = [(mesh, None, bind, instance_of_mat(Mat4::IDENTITY, &MaterialParams::flat([1.0; 3])))];
        raster.draw_scene_with(&gpu, &view, gpu.depth_view(), globals, &[], &draws, &[], Some([0.0, 0.0, 0.0, 1.0]), None);
        let c = middle(&gpu, &out);
        assert_eq!(kind(c), want, "a surface with its own shader {what} drew {c:?}");
    }

    // Off again, the shader draws its own red.
    raster.set_debug_view(DebugView::Off);
    let mesh = raster.register(&gpu, &square(true, 1.0), None);
    let draws = [(mesh, None, bind, instance_of_mat(Mat4::IDENTITY, &MaterialParams::flat([1.0; 3])))];
    raster.draw_scene_with(&gpu, &view, gpu.depth_view(), globals, &[], &draws, &[], Some([0.0, 0.0, 0.0, 1.0]), None);
    let c = middle(&gpu, &out);
    assert!(c[0] > 200 && c[1] < 40 && c[2] < 40, "with the view off the shader drew {c:?}, not its red");
}
