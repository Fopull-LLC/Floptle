//! 2D lighting probe: suns and spot lamps.
//!
//! * **sun** — a light travelling to the right across the whole floor, with a
//!   square that blocks light in the middle. The floor left of the square is
//!   lit, the floor to its right is in its shadow, and the same scene with a
//!   square that does not block is lit on both sides.
//! * **self** — big painted ground on a later sorting layer, with a hole in
//!   its art, in front of a background floor. Set `on`, the ground right of the
//!   hole traces back through the hole into more of itself and goes dark: the
//!   streaks a low sun drew across painted ground. Set `others`, the ground stays
//!   lit, and the background beyond it is still in its shadow.
//! * **tuft** — a thin tuft of grass on a later layer, drawn over the top
//!   edge of painted ground set to `others`, under a sun from the upper left.
//!   The tuft's trace leaves it sideways into the ground it stands on, which
//!   used to shade its lower half; it is now lit like the ground, while the
//!   background beyond the ground stays in the ground's shadow — and so it is
//!   with a pebble between the tuft and the ground.
//! * **curtain** — the same square at 30% alpha. With the project's
//!   translucent shadows on it lets 70% of the sun through; off, it stops it
//!   all, as every caster did before the setting. A 3% helper shape never
//!   casts with the setting on.
//! * **spot** — a lamp above the floor aimed straight down with a narrow cone:
//!   the floor under it is lit, the floor beside it, inside its range but
//!   outside the cone, is not.
//! * **area** — a long thin rect lamp over the floor: a point of floor beyond
//!   the lamp's range from its centre but within it of the rect's end is lit,
//!   and the same lamp packed as a point leaves it at ambient.
//!
//! Run: cargo run -p floptle-render --example light2d_sun_probe -- <outdir>

use floptle_render::{
    instance_of_mat, Casts2d, Globals, Gpu, Light2dInstance, Light2dUniform, MaterialParams, Projection,
    Raster, RenderCamera, TexId, TexSampling, TextureData, mesh,
};
use glam::{DVec3, Mat4, Quat, Vec3};

const S: u32 = 256;
const ORTHO_HEIGHT: f32 = 16.0;
const RANK: u32 = 1;

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    let gpu = Gpu::headless(S, S);
    let mut raster = Raster::new(&gpu);
    let n = 8u32;
    let grey: Vec<u8> = (0..n * n).flat_map(|_| [150u8, 150, 150, 255]).collect();
    let tex = raster.register_texture(&gpu, &TextureData { pixels: grey, width: n, height: n }, TexSampling::default());

    let floor_md = mesh::tilemap(16, 16, 1.0, 1, 1, [0.0, 0.0], &vec![0; 256]);
    let floor = raster.register(&gpu, &floor_md, None);
    let block_md = mesh::tilemap(2, 2, 1.0, 1, 1, [0.0, 0.0], &[0; 4]);
    let block = raster.register(&gpu, &block_md, None);
    let mat = MaterialParams { unlit: true, ..MaterialParams::flat([1.0, 1.0, 1.0]) };
    let raw = instance_of_mat(Mat4::IDENTITY, &mat);
    let block_raw = instance_of_mat(Mat4::from_translation(Vec3::new(0.0, 0.0, 0.1)), &mat);

    let cam = RenderCamera::new(
        DVec3::new(0.0, 0.0, 10.0),
        Quat::IDENTITY,
        Projection::of_camera(1.05, true, ORTHO_HEIGHT, 0.05, 300_000.0),
    );
    let view_proj = cam.view_proj(1.0);
    let base = Light2dUniform {
        count: [1.0, 0.0, 0.0, 0.0],
        ambient: [0.2, 0.2, 0.25, 0.0],
        inv_view_proj: view_proj.inverse().to_cols_array_2d(),
        ..Default::default()
    };
    let px_of = |wx: f32, wy: f32| (((wx + 8.0) * 16.0) as u32, ((8.0 - wy) * 16.0) as u32);

    // ---- sun ----
    let mut sun = base;
    sun.pos[0] = [0.0, 0.0, 0.0, -1.0];
    sun.color[0] = [1.2, 1.1, 0.9, 0.0];
    sun.mask[0] = [1 << RANK, 0, 0, 0];
    sun.falloff[0] = [0.0, 2.0, 1.0, 0.0];
    sun.aim[0] = [1.0, 0.0, -1.0, -1.0];
    let mut results = Vec::new();
    for casts in [false, true] {
        let flat = [
            (floor, Some::<TexId>(tex), Light2dInstance::from_raster(&raw, RANK, false)),
            (block, Some::<TexId>(tex), Light2dInstance::from_raster(&block_raw, RANK, casts)),
        ];
        let px = shot(&gpu, &mut raster, S, view_proj, floor, tex, &raw, &flat, Some(&sun));
        let (lx, ly) = px_of(-2.5, 0.5);
        let (rx, ry) = px_of(2.5, 0.5);
        let (l, r) = (luma(&px, S, lx, ly), luma(&px, S, rx, ry));
        save_png(&px, S, &format!("{dir}/light2d_sun_{}.png", if casts { "blocked" } else { "open" }));
        println!("sun, square {}: left {l:.3}, right {r:.3}", if casts { "blocks" } else { "does not block" });
        results.push((l, r));
    }
    let ((ol, or), (bl, br)) = (results[0], results[1]);
    assert!((ol - or).abs() < 0.01, "a sun lights evenly with nothing in the way: {ol:.3} vs {or:.3}");
    assert!((bl - ol).abs() < 0.01, "the side the sun comes from stays lit: {bl:.3} vs {ol:.3}");
    assert!(br < or - 0.15, "the square must shadow the floor beyond it: {br:.3} vs open {or:.3}");

    // ---- self ----
    // 12×4 texels of grey with one transparent column: a gap in painted art.
    let (gw, gh) = (12u32, 4u32);
    let holed: Vec<u8> = (0..gw * gh)
        .flat_map(|i| if i % gw == 5 { [0u8, 0, 0, 0] } else { [150u8, 150, 150, 255] })
        .collect();
    let holed_tex = raster.register_texture(
        &gpu,
        &TextureData { pixels: holed, width: gw, height: gh },
        TexSampling::default(),
    );
    let ground_md = mesh::tilemap(1, 1, 1.0, 1, 1, [0.0, 0.0], &[0]);
    let ground = raster.register(&gpu, &ground_md, None);
    // x -3..3, y -1..1; the hole spans x -0.5..0.
    let ground_raw = instance_of_mat(
        Mat4::from_scale_rotation_translation(Vec3::new(6.0, 2.0, 1.0), Quat::IDENTITY, Vec3::new(0.0, 0.0, 0.1)),
        &mat,
    );
    const BACK: u32 = 1;
    const LEVEL: u32 = 2;
    let mut low_sun = sun;
    low_sun.mask[0] = [(1 << BACK) | (1 << LEVEL), 0, 0, 0];
    let mut seen = Vec::new();
    for (name, casts) in [("on", Casts2d::Yes), ("others", Casts2d::OntoOthers)] {
        let flat = [
            (floor, Some::<TexId>(tex), Light2dInstance::from_raster(&raw, BACK, false)),
            (ground, Some::<TexId>(holed_tex), Light2dInstance::from_raster(&ground_raw, LEVEL, casts)),
        ];
        let px = shot(&gpu, &mut raster, S, view_proj, floor, tex, &raw, &flat, Some(&low_sun));
        save_png(&px, S, &format!("{dir}/light2d_self_{name}.png"));
        let at = |wx, wy| {
            let (x, y) = px_of(wx, wy);
            luma(&px, S, x, y)
        };
        let (inside, behind, before) = (at(1.5, 0.0), at(5.0, 0.0), at(-5.0, 0.0));
        println!("self, ground {name}: inside past the hole {inside:.3}, background behind {behind:.3}, before {before:.3}");
        seen.push((inside, behind, before));
    }
    let ((on_in, on_behind, _), (oth_in, oth_behind, oth_before)) = (seen[0], seen[1]);
    assert!(on_in < oth_in - 0.15, "`on` shades its own art past a hole: {on_in:.3} vs others {oth_in:.3}");
    assert!(oth_behind < oth_before - 0.15, "`others` still shadows the layer behind it: {oth_behind:.3} vs {oth_before:.3}");
    assert!((on_behind - oth_behind).abs() < 0.01, "and as darkly as `on`: {on_behind:.3} vs {oth_behind:.3}");

    // ---- tuft ----
    // Ground x -3..3, y -4..0, and a tuft x 0..0.5, y -1.5..0.5 in front of
    // its top edge. The sun travels down and to the right.
    const FRONT: u32 = 4;
    const PEBBLE: u32 = 3;
    let solid_ground = mesh::tilemap(1, 1, 1.0, 1, 1, [0.0, 0.0], &[0]);
    let slab = raster.register(&gpu, &solid_ground, None);
    let slab_raw = instance_of_mat(
        Mat4::from_scale_rotation_translation(Vec3::new(6.0, 4.0, 1.0), Quat::IDENTITY, Vec3::new(0.0, -2.0, 0.1)),
        &mat,
    );
    let tuft_raw = instance_of_mat(
        Mat4::from_scale_rotation_translation(Vec3::new(0.5, 2.0, 1.0), Quat::IDENTITY, Vec3::new(0.25, -0.5, 0.2)),
        &mat,
    );
    let mut slant = sun;
    slant.aim[0] = [std::f32::consts::FRAC_1_SQRT_2, -std::f32::consts::FRAC_1_SQRT_2, -1.0, -1.0];
    slant.mask[0] = [(1 << BACK) | (1 << LEVEL) | (1 << FRONT), 0, 0, 0];
    // A pebble on a layer between, under the tuft's foot: the ground is then
    // two surfaces down, and the tuft still stands on it.
    let pebble_raw = instance_of_mat(
        Mat4::from_scale_rotation_translation(Vec3::new(1.0, 0.6, 1.0), Quat::IDENTITY, Vec3::new(0.25, -1.2, 0.15)),
        &mat,
    );
    slant.mask[0][0] |= 1 << PEBBLE;
    let mut tuft = Vec::new();
    for (name, casts, pebble) in [
        ("ground-open", Casts2d::No, false),
        ("ground-others", Casts2d::OntoOthers, false),
        ("ground-others-pebble", Casts2d::OntoOthers, true),
    ] {
        let mut flat = vec![
            (floor, Some::<TexId>(tex), Light2dInstance::from_raster(&raw, BACK, false)),
            (slab, Some::<TexId>(tex), Light2dInstance::from_raster(&slab_raw, LEVEL, casts)),
            (slab, Some::<TexId>(tex), Light2dInstance::from_raster(&tuft_raw, FRONT, false)),
        ];
        if pebble {
            flat.push((slab, Some::<TexId>(tex), Light2dInstance::from_raster(&pebble_raw, PEBBLE, false)));
        }
        let px = shot(&gpu, &mut raster, S, view_proj, floor, tex, &raw, &flat, Some(&slant));
        save_png(&px, S, &format!("{dir}/light2d_tuft_{name}.png"));
        let at = |wx, wy| {
            let (x, y) = px_of(wx, wy);
            luma(&px, S, x, y)
        };
        let (low, high, behind, ground) = (at(0.25, -1.2), at(0.25, 0.3), at(4.5, -2.5), at(-1.5, -2.0));
        println!("tuft, {name}: tuft over the ground {low:.3}, above it {high:.3}, background behind {behind:.3}, ground {ground:.3}");
        tuft.push((low, high, behind, ground));
    }
    let ((open_low, open_high, open_behind, _), (low, high, behind, ground)) = (tuft[0], tuft[1]);
    let stacked = tuft[2].0;
    assert!(
        (stacked - open_low).abs() < 0.01,
        "a tuft over a pebble over `others` ground still stands on the ground: {stacked:.3} vs {open_low:.3}"
    );
    assert!(
        (low - open_low).abs() < 0.01,
        "a tuft drawn over `others` ground is lit like it, not shaded by it: {low:.3} vs {open_low:.3} with the ground not casting"
    );
    assert!((high - open_high).abs() < 0.01, "…and so is the part above the ground: {high:.3} vs {open_high:.3}");
    assert!((ground - low).abs() < 0.02, "the ground itself is lit as brightly as the tuft: {ground:.3} vs {low:.3}");
    assert!(behind < open_behind - 0.15, "the background beyond the ground is still in its shadow: {behind:.3} vs {open_behind:.3}");

    // ---- curtain ----
    let tinted = |a: u8| -> Vec<u8> { (0..n * n).flat_map(|_| [150u8, 150, 150, a]).collect() };
    let curtain_tex = raster.register_texture(&gpu, &TextureData { pixels: tinted(77), width: n, height: n }, TexSampling::default());
    let faint_tex = raster.register_texture(&gpu, &TextureData { pixels: tinted(8), width: n, height: n }, TexSampling::default());
    let mut curtain = Vec::new();
    for (name, translucent, block_tex) in
        [("opaque-rule", false, curtain_tex), ("curtain", true, curtain_tex), ("faint", true, faint_tex)]
    {
        let mut l = sun;
        l.count[3] = if translucent { 1.0 } else { 0.0 };
        let flat = [
            (floor, Some::<TexId>(tex), Light2dInstance::from_raster(&raw, RANK, false)),
            (block, Some::<TexId>(block_tex), Light2dInstance::from_raster(&block_raw, RANK, true)),
        ];
        let px = shot(&gpu, &mut raster, S, view_proj, floor, tex, &raw, &flat, Some(&l));
        save_png(&px, S, &format!("{dir}/light2d_{name}.png"));
        let (rx, ry) = px_of(2.5, 0.5);
        let r = luma(&px, S, rx, ry);
        println!("{name}: beyond the square {r:.3} (open {or:.3}, blocked {br:.3})");
        curtain.push(r);
    }
    let (rule, through, faint) = (curtain[0], curtain[1], curtain[2]);
    assert!((rule - br).abs() < 0.01, "without the setting a 30% square stops the sun like a solid one: {rule:.3} vs {br:.3}");
    // In linear light: the picture is sRGB-encoded, and 70% of a light is 70%
    // before the encoding, not after it.
    let lin = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    let share = (lin(through) - lin(br)) / (lin(or) - lin(br));
    assert!((share - 0.7).abs() < 0.03, "a 30% curtain lets 70% of the sun through: {:.0}%", share * 100.0);
    assert!((faint - or).abs() < 0.01, "a 3% helper shape never casts: {faint:.3} vs open {or:.3}");

    // ---- spot ----
    let mut spot = base;
    spot.pos[0] = [0.0, 4.0, 0.0, 9.0];
    spot.color[0] = [1.4, 1.2, 0.9, 0.0];
    spot.mask[0] = [1 << RANK, 0, 0, 0];
    spot.aim[0] = [0.0, -1.0, (25f32).to_radians().cos(), (15f32).to_radians().cos()];
    let flat = [(floor, Some::<TexId>(tex), Light2dInstance::from_raster(&raw, RANK, false))];
    let px = shot(&gpu, &mut raster, S, view_proj, floor, tex, &raw, &flat, Some(&spot));
    save_png(&px, S, &format!("{dir}/light2d_spot.png"));
    let (ux, uy) = px_of(0.0, 1.0);
    let (sx, sy) = px_of(3.5, 4.0);
    let (under, side) = (luma(&px, S, ux, uy), luma(&px, S, sx, sy));
    let mut none = base;
    none.count = [0.0; 4];
    let dark = shot(&gpu, &mut raster, S, view_proj, floor, tex, &raw, &flat, Some(&none));
    let ambient = luma(&dark, S, sx, sy);
    println!("spot: under {under:.3}, beside {side:.3}, ambient {ambient:.3}");
    assert!(under > ambient + 0.15, "the floor under the lamp is lit: {under:.3} vs ambient {ambient:.3}");
    assert!((side - ambient).abs() < 0.01, "outside the cone is ambient, inside the range or not: {side:.3} vs {ambient:.3}");

    // ---- area ----
    // A 6 × 0.2 strip light at y = 4, reach 3.5, full out to 2. The floor at
    // (2.8, 1.5) is 3.75 from its centre and 2.4 from its nearest part.
    let mut area = base;
    area.pos[0] = [0.0, 4.0, 0.0, 3.5];
    area.falloff[0] = [2.0, 2.0, 0.0, 0.0];
    area.color[0] = [1.4, 1.2, 0.9, 0.0];
    area.mask[0] = [1 << RANK, 0, 0, 0];
    area.shape[0] = [3.0, 0.1, 0.0, 1.0];
    let px = shot(&gpu, &mut raster, S, view_proj, floor, tex, &raw, &flat, Some(&area));
    save_png(&px, S, &format!("{dir}/light2d_area.png"));
    let (ex, ey) = px_of(2.8, 1.5);
    let strip = luma(&px, S, ex, ey);
    let mut as_point = area;
    as_point.shape[0] = [0.0; 4];
    let px = shot(&gpu, &mut raster, S, view_proj, floor, tex, &raw, &flat, Some(&as_point));
    let point = luma(&px, S, ex, ey);
    println!("area: past the strip's end {strip:.3}, the same lamp as a point {point:.3}, ambient {ambient:.3}");
    assert!(strip > ambient + 0.1, "a strip light lights from its whole length: {strip:.3} vs ambient {ambient:.3}");
    assert!((point - ambient).abs() < 0.01, "a point there is out of reach: {point:.3} vs {ambient:.3}");
}

#[allow(clippy::too_many_arguments)]
fn shot(
    gpu: &Gpu,
    raster: &mut Raster,
    s: u32,
    view_proj: glam::Mat4,
    map: floptle_render::MeshId,
    tex: TexId,
    raw: &floptle_render::InstanceRaw,
    flat: &[(floptle_render::MeshId, Option<TexId>, Light2dInstance)],
    lights: Option<&Light2dUniform>,
) -> Vec<[u8; 4]> {
    let size = wgpu::Extent3d { width: s, height: s, depth_or_array_layers: 1 };
    let make = |label: &str, format: wgpu::TextureFormat, extra: wgpu::TextureUsages| {
        gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | extra,
            view_formats: &[],
        })
    };
    let color = make("light2d-color", gpu.surface_format(), wgpu::TextureUsages::COPY_SRC);
    // Its own depth, because every attachment in a pass must be the same size.
    let depth = make("light2d-probe-depth", Gpu::DEPTH_FORMAT, wgpu::TextureUsages::empty());
    let view = color.create_view(&wgpu::TextureViewDescriptor::default());
    let dview = depth.create_view(&wgpu::TextureViewDescriptor::default());
    let globals = Globals { view_proj: view_proj.to_cols_array_2d(), ..Default::default() };
    raster.draw_scene(
        gpu,
        &view,
        &dview,
        globals,
        &[(map, Some::<TexId>(tex), *raw)],
        Some([0.02, 0.02, 0.04, 1.0]),
        None,
    );
    if let Some(l) = lights {
        raster.light2d_pass(gpu, &view, &dview, (s, s), view_proj.to_cols_array_2d(), l, flat);
    }
    readback(gpu, &color, s)
}

fn luma(px: &[[u8; 4]], s: u32, x: u32, y: u32) -> f32 {
    let p = px[(y * s + x) as usize];
    (0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32) / 255.0
}

fn readback(gpu: &Gpu, tex: &wgpu::Texture, s: u32) -> Vec<[u8; 4]> {
    let bpp = 4u32;
    let padded = (s * bpp).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: (padded * s) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("readback") });
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(s),
            },
        },
        wgpu::Extent3d { width: s, height: s, depth_or_array_layers: 1 },
    );
    gpu.queue.submit(Some(enc.finish()));
    buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    gpu.device.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    let view = buf.slice(..).get_mapped_range();
    let bgra = matches!(
        gpu.surface_format(),
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    );
    let mut o = Vec::with_capacity((s * s) as usize);
    for y in 0..s {
        let row = (y * padded) as usize;
        for x in 0..s {
            let i = row + (x * bpp) as usize;
            let p = [view[i], view[i + 1], view[i + 2], view[i + 3]];
            o.push(if bgra { [p[2], p[1], p[0], p[3]] } else { p });
        }
    }
    drop(view);
    buf.unmap();
    o
}

fn save_png(px: &[[u8; 4]], s: u32, path: &str) {
    let flat: Vec<u8> = px.iter().flat_map(|p| *p).collect();
    let file = std::fs::File::create(path).expect("create png");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), s, s);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&flat).unwrap();
}
