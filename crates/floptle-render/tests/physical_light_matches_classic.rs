//! **With Physical light matched, a rough Physical surface is lit as brightly
//! as a Classic one.**
//!
//! Two grey squares side by side, facing the camera: the left Classic with no
//! highlight, the right Physical (roughness 1, metal 0). Under a key light in
//! front of them, their lit faces must match within the 4 % a dielectric
//! reflects instead of scattering; with the light
//! behind them, only the ambient lights them, and that is the same in both
//! models. Before the setting, Physical diffuse was π dimmer: the lit face
//! was about a third as bright, and so it stays with the setting off.

use floptle_core::Material;
use floptle_render::{instance_of_mat, plane, Globals, Gpu, MaterialParams, MeshData, Raster, Raymarch, RaymarchGlobals, SurfaceExtras};
use glam::Mat4;

const SIZE: u32 = 96;

fn square(x: f32) -> MeshData {
    let mut m = plane(0.3);
    for v in &mut m.vertices {
        v.pos[0] += x;
    }
    m
}

/// sRGB byte → linear light, so the 2 % is of the light, not of the code.
fn linear(b: u8) -> f32 {
    let c = b as f32 / 255.0;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

/// The mean linear grey of a 16² patch at the centre of the left and the
/// right square.
fn faces(px: &[[u8; 4]]) -> [f32; 2] {
    let at = |cx: u32| {
        let mut sum = 0.0;
        for y in SIZE / 2 - 8..SIZE / 2 + 8 {
            for x in cx - 8..cx + 8 {
                sum += linear(px[(y * SIZE + x) as usize][1]);
            }
        }
        sum / 256.0
    };
    // The squares sit at x = ∓0.4 in clip space: pixels 29 and 67.
    [at(29), at(67)]
}

fn draw(gpu: &Gpu, raster: &mut Raster, light: &Raymarch, color: &wgpu::Texture, key: glam::Vec3) -> [f32; 2] {
    light.upload_globals(
        gpu,
        RaymarchGlobals { light_dir: [key.x, key.y, key.z, 0.0], light_color: [0.5, 0.5, 0.5, 0.0], ambient: [0.1, 0.1, 0.1, 0.0], ..Default::default() },
    );
    let grey = [0.5, 0.5, 0.5];
    let classic = Material { color: grey, specular_strength: 0.0, ..Default::default() };
    let physical = Material { color: grey, shading: floptle_core::Shading::Physical, roughness: 1.0, metallic: 0.0, ..Default::default() };
    // In front of the eye, which looks down −Z, and facing it (+Z). With an
    // identity camera the squares sit behind the eye, and a Physical
    // surface's Fresnel then reads a grazing view and dims its diffuse for a
    // reason no real view has.
    let model = Mat4::from_translation(glam::Vec3::new(0.0, 0.0, -0.5));
    let mut list = Vec::new();
    for (x, m) in [(-0.4, &classic), (0.4, &physical)] {
        let mut p = MaterialParams::from_material(m);
        p.ext_index = raster.push_surface_extras(SurfaceExtras::from_material(m));
        let id = raster.register(gpu, &square(x), None);
        list.push((id, None, instance_of_mat(model, &p)));
    }
    let globals = Globals {
        view_proj: Mat4::orthographic_rh(-1.0, 1.0, -1.0, 1.0, 0.1, 10.0).to_cols_array_2d(),
        light_dir: [key.x, key.y, key.z, 0.0],
        light_color: [0.5, 0.5, 0.5, 0.0],
        ambient: [0.1, 0.1, 0.1, 0.0],
        ..Default::default()
    };
    let view = color.create_view(&wgpu::TextureViewDescriptor::default());
    raster.draw_scene(gpu, &view, gpu.depth_view(), globals, &list, Some([0.0, 0.0, 0.0, 1.0]), Some(light.field_bind()));
    faces(&floptle_render::probe::readback(gpu, color))
}

#[test]
fn physical_diffuse_matches_classic_when_the_project_says_so() {
    let gpu = Gpu::headless(SIZE, SIZE);
    if !gpu.adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
        eprintln!("skipped — this device cannot build the raster pass, so nothing can be drawn");
        return;
    }
    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("physical-light"),
        size: wgpu::Extent3d { width: SIZE, height: SIZE, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: gpu.config.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let mut raster = Raster::new(&gpu);
    let light = Raymarch::new(&gpu);
    // In front of the squares (on the eye's side, +Z), a little off axis;
    // and behind.
    let front = glam::Vec3::new(0.2, 0.3, 0.93).normalize();
    let behind = -front;
    assert!(!raster.physical_light_matched(), "a raster starts with Physical lit as before the setting");

    raster.set_physical_light_matched(true);
    let [c, p] = draw(&gpu, &mut raster, &light, &color, front);
    let [cs, ps] = draw(&gpu, &mut raster, &light, &color, behind);
    // The fixture: the key light lights the faces well above the ambient and
    // well below white, so a difference can show.
    assert!(c > cs * 2.0 && c < 0.8, "the key light should light the Classic face: lit {c:.3}, shaded {cs:.3}");
    assert!((ps - cs).abs() <= cs * 0.02 + 0.002, "the shaded faces should be alike: Physical {ps:.3}, Classic {cs:.3}");
    // Within 4 %, and never brighter: a dielectric reflects 4 % at normal
    // incidence (`f0`), and what it reflects cannot also come back diffusely
    // (`kd = 1 − F`), so its diffuse is 0.96 of Classic's and the rough
    // highlight adds back a little. Before the setting it was a third.
    assert!(p <= c * 1.005 && p >= c * 0.96, "matched, a rough Physical face lit {p:.3} against Classic's {c:.3} (shaded {ps:.3} and {cs:.3})");

    // Off, as an old project has it: the Physical face is π dimmer in its
    // direct light, and its shade is the same.
    raster.set_physical_light_matched(false);
    let [c0, p0] = draw(&gpu, &mut raster, &light, &color, front);
    let [_, ps0] = draw(&gpu, &mut raster, &light, &color, behind);
    assert!((c0 - c).abs() <= c * 0.01, "the setting changed a Classic face: {c0:.3} against {c:.3}");
    let direct = (p0 - ps0) / (c0 - cs);
    assert!((direct - 1.0 / std::f32::consts::PI).abs() < 0.06, "off, Physical direct light should be about 1/π of Classic's: {direct:.3}");
    assert!((ps0 - ps).abs() <= ps * 0.01 + 0.002, "the setting changed the shade: {ps0:.3} against {ps:.3}");
}
