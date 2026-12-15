//! Stacked 2D-lit sprites keep a clean edge.
//!
//! A character built from several sprites on one sorting layer — a body, an
//! arm, a sword, each with a dark outline — overlaps its own soft edges and
//! the background behind them. Under a dim base light and a bright 2D lamp,
//! the edge of each part must still ramp from the background into the
//! outline the way a lone sprite's does: no dark line just outside it with
//! a sliver of background between.
//!
//! `FLOPTLE_STACKED_PNG=<dir>` writes each shot there.

use floptle_core::math::{DVec3, Quat, Vec3};
use floptle_core::{Matter, Transform};
use floptle_render::{Projection, RenderCamera};

const W: u32 = 256;
/// The camera's view is 16 units tall and as wide, so 16 pixels a unit.
const ORTHO: f32 = 16.0;

/// A disc with a thick black outline, 64 pixels square.
const PART_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><circle cx="32" cy="32" r="26" fill="#d08850" stroke="#000000" stroke-width="5"/></svg>"##;

fn rgb(px: &[u8], u: u32, v: u32) -> [f32; 3] {
    let i = ((v * W + u) * 4) as usize;
    [px[i] as f32, px[i + 1] as f32, px[i + 2] as f32]
}

fn luma(c: [f32; 3]) -> f32 {
    c[0] * 0.3 + c[1] * 0.59 + c[2] * 0.11
}

struct Stage {
    ed: crate::Editor,
    dir: std::path::PathBuf,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A backdrop, and `parts` sprites of `art` stacked on the default layer by
/// order, each 4 units (64 px) across, offset so their edges overlap; a dim
/// base light and a bright lamp beside them.
fn stage(tag: &str, art: &str, blend: floptle_core::BlendMode, parts: &[(f64, f64)], lamp_k: f32) -> Option<Stage> {
    let mut ed = crate::offscreen::test_editor_with_gpu()?;
    let dir = std::env::temp_dir().join(format!("floptle-stacked-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();
    image::RgbaImage::from_pixel(32, 32, image::Rgba([255, 255, 255, 255])).save(dir.join("art/white.png")).unwrap();
    std::fs::write(dir.join("art/part.svg"), PART_SVG).unwrap();
    let baked = floptle_assets::svg::rasterize(&floptle_assets::svg::parse(PART_SVG).unwrap(), 64, 64);
    std::fs::write(dir.join("art/part.png"), floptle_assets::encode_png(&baked).unwrap()).unwrap();
    ed.project_root = dir.clone();
    ed.texture_settings.insert(
        "art/part.png".into(),
        crate::assets::TexSetting { filter: crate::assets::FilterMode::Smooth, ..Default::default() },
    );

    let lighting = ed.world.spawn();
    ed.world.insert(lighting, floptle_core::Light { ambient_2d: [0.25, 0.25, 0.3], shadows: false, ..Default::default() });

    let back = ed.world.spawn();
    ed.world.insert(back, Transform { scale: Vec3::new(20.0, 20.0, 1.0), ..Transform::IDENTITY });
    ed.world.insert(back, Matter::Sprite { ppu: 32.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
    ed.world.insert(back, floptle_core::Material { texture: Some("art/white.png".into()), color: [0.5, 0.3, 0.45], ..Default::default() });
    ed.world.insert(back, floptle_core::Sorting { layer: String::new(), order: -10, ..Default::default() });

    for (i, &(x, y)) in parts.iter().enumerate() {
        let e = ed.world.spawn();
        ed.world.insert(e, Transform::from_translation(DVec3::new(x, y, 0.0)));
        ed.world.insert(e, Matter::Sprite { ppu: 16.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
        ed.world.insert(e, floptle_core::Material { texture: Some(art.into()), blend, ..Default::default() });
        ed.world.insert(e, floptle_core::Sorting { layer: String::new(), order: i as i32, ..Default::default() });
        ed.world.insert(e, floptle_core::Shadow2D(floptle_core::Cast2D::No));
    }

    let c = ed.world.spawn();
    ed.world.insert(c, Transform::from_translation(DVec3::new(0.0, 0.0, 10.0)));
    ed.world.insert(c, Matter::Camera {
        fov_y: 1.0,
        active: true,
        target: String::new(),
        cull_mask: u32::MAX,
        target_w: 0,
        target_h: 0,
        target_hz: 0.0,
        ortho: true,
        ortho_height: ORTHO,
        stack: Vec::new(),
        draws: floptle_core::CameraDraws::default(),
        post_after: false,
        near: 0.05,
        far: 1000.0,
    });
    let lamp = ed.world.spawn();
    ed.world.insert(lamp, Transform::from_translation(DVec3::new(-2.0, 4.0, 0.5)));
    ed.world.insert(lamp, Matter::PointLight {
        color: [1.0, 0.7, 0.45],
        intensity: lamp_k,
        range: 12.0,
        shadows: Default::default(),
        shape: Default::default(),
        spot_angle: floptle_core::OMNI_ANGLE,
        spot_softness: 0.25,
        fog: 1.0,
    });
    ed.world.insert(lamp, floptle_core::Lighting2D { mode: floptle_core::Lit2D::Yes, ..Default::default() });
    let _ = ed.ensure_texture("art/white.png");
    let _ = ed.ensure_texture(art);
    Some(Stage { ed, dir })
}

impl Stage {
    fn shot(&mut self, tag: &str) -> Vec<u8> {
        let cam = RenderCamera::new(DVec3::new(0.0, 0.0, 10.0), Quat::IDENTITY, Projection::of_camera(1.0, true, ORTHO, 0.05, 1000.0));
        let _ = crate::shot::render_frame_pixels(&mut self.ed, &cam, None, W, W, u32::MAX, false).expect("a frame");
        let px = crate::shot::render_frame_pixels(&mut self.ed, &cam, None, W, W, u32::MAX, false).expect("a frame");
        if let Ok(out) = std::env::var("FLOPTLE_STACKED_PNG") {
            let _ = image::RgbaImage::from_raw(W, W, px.clone()).map(|im| im.save(format!("{out}/stacked_{tag}.png")));
        }
        px
    }
}

/// The worst rise in brightness walking from the backdrop at `(u, from)`
/// straight down into a part's outline at `(u, to)`: a clean edge only gets
/// darker on the way in, and a ghost line is a dark pixel followed by a
/// brighter one.
fn worst_rise(px: &[u8], u: u32, from: u32, to: u32) -> (f32, Vec<[f32; 3]>) {
    let walk: Vec<[f32; 3]> = (from..=to).map(|v| rgb(px, u, v)).collect();
    let mut low = f32::MAX;
    let mut worst = 0.0f32;
    for c in &walk {
        let l = luma(*c);
        worst = worst.max(l - low);
        low = low.min(l);
    }
    (worst, walk)
}

#[test]
fn stacked_lit_sprites_keep_a_clean_edge() {
    use floptle_core::BlendMode;
    // Three parts, each 64 px across, overlapping: centres at (0,0), (1.5,-1)
    // and (-1.2,-1.6), in order back to front.
    let parts = [(0.0, 0.0), (1.5, -1.0), (-1.2, -1.6)];
    let mut report = Vec::new();
    // At night (the base light alone, dim) and under a bright lamp.
    for (light, lamp_k) in [("night", 0.0f32), ("lamp", 1.5)] {
        for (art_tag, art, blend) in [
            ("svg_cutout", "art/part.svg", BlendMode::Cutout),
            ("svg_blend", "art/part.svg", BlendMode::Blend),
            ("png_cutout", "art/part.png", BlendMode::Cutout),
            ("png_blend", "art/part.png", BlendMode::Blend),
        ] {
            let tag = format!("{art_tag}_{light}");
            let Some(mut s) = stage(&tag, art, blend, &parts, lamp_k) else { return };
            let px = s.shot(&tag);
            // Down each column across the top of the stack, from well above it
            // to inside the outline.
            let mut worst = (0.0f32, 0u32, Vec::new());
            for u in 96..176 {
                // The first pixel from the top that is near black is the outline.
                let bg = luma(rgb(&px, u, 40));
                let Some(v_out) = (40..200).find(|&v| luma(rgb(&px, u, v)) < bg * 0.1) else { continue };
                let (rise, walk) = worst_rise(&px, u, v_out.saturating_sub(8), v_out);
                if rise > worst.0 {
                    worst = (rise, u, walk);
                }
            }
            floptle_say::say!("{tag}: worst rise {:.1} at column {}: {:?}", worst.0, worst.1, worst.2);
            report.push((tag, worst.0, worst.2));
        }
    }
    let bad: Vec<_> = report.iter().filter(|r| r.1 > 2.0).collect();
    assert!(bad.is_empty(), "a stacked sprite's edge is not a clean ramp from the background into its outline: {bad:?}");
}
