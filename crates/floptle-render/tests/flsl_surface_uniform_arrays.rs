//! **A surface shader with more than 32 uniforms and a uniform array draws.**
//!
//! A material shader once stopped at 32 uniforms, and only a screen shader
//! could take a list. This one exposes 40 uniforms and two arrays, reads one
//! array per pixel and the other per vertex (`output offset`), and is built
//! into the real raster pipeline: a quad wearing it paints the element of the
//! list a script would fill, scaled by its 40th uniform, and paints black
//! when the list is left empty.

use floptle_render::{instance_of_mat, pass_prelude, FlslBlend, Globals, Gpu, MaterialParams, MeshData, Raster, Vertex};
use glam::Mat4;

const SIZE: u32 = 32;

fn target(gpu: &Gpu) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("surface-array-out"),
        size: wgpu::Extent3d { width: SIZE, height: SIZE, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: gpu.config.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

#[test]
fn a_surface_shader_with_forty_uniforms_paints_the_array_element_a_script_set() {
    let gpu = Gpu::headless(SIZE, SIZE);
    if !gpu.adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
        eprintln!("skipped — this device cannot build the raster pass");
        return;
    }
    let out = target(&gpu);
    let view = out.create_view(&wgpu::TextureViewDescriptor::default());
    let mut raster = Raster::new(&gpu);
    let quad = MeshData {
        vertices: [[-1.0, -1.0], [1.0, -1.0], [-1.0, 1.0], [1.0, 1.0]]
            .iter()
            .map(|p| Vertex { pos: [p[0], p[1], 0.5], normal: [0.0, 0.0, 1.0], uv: [0.5, 0.5] })
            .collect(),
        indices: vec![0, 1, 2, 1, 3, 2],
        colors: None,
    };
    let mesh = raster.register(&gpu, &quad, None);

    // k0..k38 are 0 and k39 is 1: the colour is lights[2] as the list has it.
    let knobs: String = (0..40).map(|i| format!("  uniform k{i}: float = {}\n", if i == 39 { 1 } else { 0 })).collect();
    let src = format!(
        "shader lamps {{\n  stage fragment\n{knobs}  uniform lights: vec4[4]\n  uniform lift: float[2]\n  \
         output color = lights[2].rgb * k39 + vec3(k0)\n  output offset = normal * lift[0]\n}}\n"
    );
    let compiled = floptle_shader::compile_fragment(&src).expect("40 uniforms and two arrays compile");
    assert!(compiled.displaced, "the offset reads an array per vertex");
    floptle_shader::validate(pass_prelude(), &compiled.chunk).unwrap_or_else(|e| panic!("naga: {}", e.message));
    let chunk = format!("{}\n{}", floptle_shader::stdlib::SUPPORT_WGSL, compiled.chunk);
    let id = raster.register_flsl_shader(&gpu, &chunk, 0, FlslBlend::Opaque, None);

    let mut paint = |lights: Option<&[[f32; 4]]>| {
        let params = compiled.pack_params_with(&|_| None, &|_| None, &|name| if name == "lights" { lights } else { None });
        let bind = raster.set_flsl_binding(&gpu, None, id, &params, &[]);
        let globals = Globals { view_proj: Mat4::IDENTITY.to_cols_array_2d(), ambient: [1.0, 1.0, 1.0, 0.0], ..Default::default() };
        let mut m = MaterialParams::flat([1.0; 3]);
        m.unlit = true;
        let draws = [(mesh, None, bind, instance_of_mat(Mat4::IDENTITY, &m))];
        raster.draw_scene_with(&gpu, &view, gpu.depth_view(), globals, &[], &draws, &[], Some([0.0, 0.0, 0.0, 1.0]), None);
        let px = floptle_render::probe::readback(&gpu, &out);
        px[(SIZE as usize / 2) * SIZE as usize + SIZE as usize / 2]
    };
    let set = [[0.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 1.0]];
    let lit = paint(Some(&set));
    assert!(lit[1] > 200 && lit[0] < 40 && lit[2] < 40, "the element the list set reads green: {lit:?}");
    let dark = paint(None);
    assert!(dark[0] < 40 && dark[1] < 40 && dark[2] < 40, "an empty list reads zero: {dark:?}");
}
