//! Vector textures (`.svg`) kept sharp at the size they are drawn.
//!
//! A vector picture has no pixels of its own, so every frame's gather measures
//! how many screen pixels each one covers ([`SvgTextures::note_draws`]), and
//! once a frame ([`crate::Editor::pump_svg_textures`]) a picture whose
//! on-screen size has moved to another power-of-two step is drawn again at
//! that step, on a worker, and put back under its own texture id. Nothing that
//! draws with it is bound again, and nothing waits: until the new pixels land
//! the old ones draw.
//!
//! The texture keeps reporting its **authored** size
//! ([`floptle_render::Raster::set_texture_logical_size`]), so pixels-per-unit,
//! sheet cells and an image's natural size read exactly what a PNG exported
//! from the same file at 1x would, whatever the pixels are this frame.
//!
//! Steps change with hysteresis ([`floptle_assets::svg::next_bucket`]): a
//! picture grows the frame it is wanted bigger, shrinks only once it has
//! been wanted much smaller for a while, and never passes
//! [`floptle_assets::svg::MAX_SIDE`] on its long side. At most two copies of
//! a picture exist at once: the one on the GPU, and the one being drawn.
//!
//! Measured on quads (sprites, sprite batches, a plane with the texture on
//! its material), from each draw's own matrix and UV window, so a sheet's
//! cell, a 9-slice piece and a tiled plane all ask for the size the whole
//! picture would be at their scale. A vector texture on any other mesh draws
//! at its authored size.

use std::collections::HashMap;

use floptle_core::math::{Mat4, Vec4};
use floptle_render::{InstanceRaw, MeshId, PreparedTexture, TexId};

use crate::warm::Job;

/// One vector texture on the GPU.
struct Entry {
    id: TexId,
    /// Its authored size, in pixels.
    natural: (u32, u32),
    /// The long side of the pixels on the GPU now.
    drawn: u32,
    /// This frame's largest on-screen size, as the long side in pixels the
    /// whole picture would cover. Zero: nothing drew it.
    want: f32,
    /// Frames in a row it has wanted a smaller step.
    below: u32,
    /// The step being drawn, and the work drawing it.
    job: Option<(u32, Job<Option<PreparedTexture>>)>,
}

/// Every vector texture loaded, by the path it was loaded under.
#[derive(Default)]
pub(crate) struct SvgTextures {
    entries: HashMap<String, Entry>,
    /// Texture index to path, for the gather's lookups.
    by_id: HashMap<u32, String>,
}

impl SvgTextures {
    /// Texture `id` was just loaded from the SVG at `path`, drawn at its
    /// authored size `natural`.
    fn loaded(&mut self, path: &str, id: TexId, natural: (u32, u32)) {
        if let Some(old) = self.entries.remove(path) {
            self.by_id.remove(&old.id.0);
        }
        let drawn = natural.0.max(natural.1);
        self.entries.insert(path.to_string(), Entry { id, natural, drawn, want: 0.0, below: 0, job: None });
        self.by_id.insert(id.0, path.to_string());
    }

    /// The long side the texture loaded from `path` as `id` is drawn at now,
    /// if it is a vector texture.
    pub(crate) fn drawn_long(&self, path: &str, id: TexId) -> Option<u32> {
        self.entries.get(path).filter(|e| e.id == id).map(|e| e.drawn)
    }

    /// Whether any vector texture is loaded: when none is, a frame does no
    /// work here at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether any vector texture is being drawn at a new size now.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn is_drawing(&self) -> bool {
        self.entries.values().any(|e| e.job.is_some())
    }

    /// Measure this frame's draws: for each quad (`plane`) drawn with a
    /// vector texture, how big the whole picture is on a `viewport`-pixel
    /// target through `view_proj`, kept if it is the largest so far.
    pub(crate) fn note_draws<'a>(
        &mut self,
        plane: Option<MeshId>,
        view_proj: Mat4,
        viewport: [f32; 2],
        draws: impl Iterator<Item = (MeshId, Option<TexId>, &'a InstanceRaw)>,
    ) {
        let Some(plane) = plane else { return };
        if self.by_id.is_empty() {
            return;
        }
        for (mesh, tex, raw) in draws {
            let (true, Some(tex)) = (mesh == plane, tex) else { continue };
            let Some(path) = self.by_id.get(&tex.0) else { continue };
            let Some(e) = self.entries.get_mut(path) else { continue };
            let [px, py] = quad_picture_px(raw, view_proj, viewport);
            let (nw, nh) = (e.natural.0.max(1) as f32, e.natural.1.max(1) as f32);
            let scale = (px / nw).max(py / nh);
            let want = scale * nw.max(nh);
            if want.is_finite() && want > e.want {
                e.want = want;
            }
        }
    }
}

/// How many target pixels across and down the **whole picture** would cover
/// at the scale `raw` draws its quad: the quad's own size on screen, over the
/// share of the picture its UV window shows.
pub(crate) fn quad_picture_px(raw: &InstanceRaw, view_proj: Mat4, viewport: [f32; 2]) -> [f32; 2] {
    let model = Mat4::from_cols_array_2d(&raw.model);
    let half = crate::matter_catalog::PRIMITIVE_HALF;
    let c = model.w_axis;
    let ax = model.x_axis * half;
    let ay = model.y_axis * half;
    let project = |p: Vec4| -> Option<[f32; 2]> {
        let clip = view_proj * Vec4::new(p.x, p.y, p.z, 1.0);
        (clip.w > 1e-6).then(|| [clip.x / clip.w * 0.5 * viewport[0], clip.y / clip.w * 0.5 * viewport[1]])
    };
    let span = |a: Vec4| -> f32 {
        match (project(c + a), project(c - a)) {
            (Some(p), Some(q)) => ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)).sqrt(),
            _ => 0.0,
        }
    };
    let (sx, sy) = (span(ax), span(ay));
    // A UV window (a sheet's cell, a slice, tiling): `tile` holds its size
    // in picture widths when the mode lane says UV.
    let mode = (raw.rim[3].round() as i64).rem_euclid(4);
    let (uw, uh) = if mode == 1 {
        let f = |v: f32| if v.abs() > 1e-6 { v.abs() } else { 1.0 };
        (f(raw.tile[0]), f(raw.tile[1]))
    } else {
        (1.0, 1.0)
    };
    [sx / uw, sy / uh]
}

impl crate::Editor {
    /// Note that the picture just put on the GPU as `id` under `path` is a
    /// vector picture, if it is one: it reports `data`'s size, its authored
    /// one, from now on, and follows the zoom.
    pub(crate) fn note_svg_texture(&mut self, path: &str, id: TexId, data: &floptle_render::TextureData) {
        if !floptle_assets::svg::is_svg_path(std::path::Path::new(path)) {
            return;
        }
        if let Some(raster) = self.raster.as_mut() {
            raster.set_texture_logical_size(id, Some([data.width, data.height]));
        }
        self.svg_textures.loaded(path, id, (data.width, data.height));
    }

    /// Once a frame, before the gather: put finished pictures on the GPU,
    /// and start drawing any picture whose on-screen size last frame moved
    /// to another step. Nothing here waits for a worker.
    pub(crate) fn pump_svg_textures(&mut self) {
        if self.svg_textures.is_empty() {
            return;
        }
        let Some(max) = self.gpu.as_ref().map(|g| g.device.limits().max_texture_dimension_2d) else { return };
        let max = max.min(floptle_assets::svg::MAX_SIDE);
        // A texture loaded afresh (its settings changed) or let go since.
        let registry = &self.texture_registry;
        let gone: Vec<String> = self
            .svg_textures
            .entries
            .iter()
            .filter(|(p, e)| registry.get(*p) != Some(&e.id))
            .map(|(p, _)| p.clone())
            .collect();
        for p in gone {
            if let Some(e) = self.svg_textures.entries.remove(&p) {
                self.svg_textures.by_id.remove(&e.id.0);
            }
        }
        // Work with no thread to run on (a browser): one picture a frame.
        let mut inline = 1usize;
        let mut landed = false;
        let paths: Vec<String> = self.svg_textures.entries.keys().cloned().collect();
        for path in paths {
            let Some(e) = self.svg_textures.entries.get_mut(&path) else { continue };
            let want = std::mem::take(&mut e.want);
            if let Some((step, job)) = e.job.as_mut() {
                let step = *step;
                // One upload a frame: a 4096-pixel picture and its mips is
                // a real copy.
                if landed {
                    continue;
                }
                let Some(out) = job.poll(&mut inline) else { continue };
                e.job = None;
                let id = e.id;
                if let (Some(prepared), Some(gpu), Some(raster)) = (out.flatten(), self.gpu.as_ref(), self.raster.as_mut())
                    && raster.replace_texture_prepared(gpu, id, &prepared)
                {
                    e.drawn = step;
                }
                landed = true;
            }
            if e.job.is_some() {
                continue;
            }
            let Some(step) = floptle_assets::svg::next_bucket(e.drawn, want, max, &mut e.below) else { continue };
            let (id, natural) = (e.id, e.natural);
            let Some(sampling) = self.texture_registry_setting.get(&path).map(|s| s.to_sampling()) else { continue };
            let Some(drop) = self.raster.as_ref().map(|r| r.texture_quality()) else { continue };
            let file = self.resolve_asset_path(&path);
            let work = move || {
                let bytes = floptle_vfs::read(&file).ok()?;
                let tree = floptle_assets::svg::parse(&bytes).ok()?;
                let (w, h) = floptle_assets::svg::size_for_long_edge(natural, step);
                Some(PreparedTexture::new(floptle_assets::svg::rasterize(&tree, w, h), sampling, drop))
            };
            let job = crate::warm::start(&self.warm.images, work);
            if let Some(e) = self.svg_textures.entries.get_mut(&path) {
                debug_assert_eq!(e.id, id);
                e.job = job.map(|j| (step, j));
            }
        }
    }

    /// Finish every picture being drawn and put it on the GPU now, for a
    /// single picture (`floptle shot`, a test) that has no later frames.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn finish_svg_textures(&mut self) {
        let paths: Vec<String> = self.svg_textures.entries.keys().cloned().collect();
        for path in paths {
            let Some(e) = self.svg_textures.entries.get_mut(&path) else { continue };
            let Some((step, job)) = e.job.take() else { continue };
            if let (Some(prepared), Some(gpu), Some(raster)) = (job.wait().flatten(), self.gpu.as_ref(), self.raster.as_mut())
                && raster.replace_texture_prepared(gpu, e.id, &prepared)
            {
                e.drawn = step;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floptle_core::math::Vec3;
    use floptle_render::{MaterialParams, instance_of_mat};

    fn ortho(height: f32, aspect: f32) -> Mat4 {
        let h = height * 0.5;
        Mat4::orthographic_rh(-h * aspect, h * aspect, -h, h, -100.0, 100.0)
    }

    /// A quad one world unit wide under a camera ten units tall on a
    /// 1000-pixel-tall target covers a hundred pixels, and a sheet cell a
    /// quarter of the picture wide asks for the picture four times that.
    #[test]
    fn a_quad_is_measured_in_target_pixels_through_its_uv_window() {
        let unit = 2.0 * crate::matter_catalog::PRIMITIVE_HALF;
        let model = Mat4::from_scale(Vec3::new(1.0 / unit, 2.0 / unit, 1.0));
        let vp = ortho(10.0, 1.0);
        let raw = instance_of_mat(model, &MaterialParams::flat([1.0; 3]));
        let [w, h] = quad_picture_px(&raw, vp, [1000.0, 1000.0]);
        assert!((w - 100.0).abs() < 0.5 && (h - 200.0).abs() < 0.5, "{w} x {h}");
        let mut cell = MaterialParams::flat([1.0; 3]);
        cell.tile_mode = 1;
        cell.tile = [0.25, 0.5, 0.0, 0.0];
        let raw = instance_of_mat(model, &cell);
        let [w, h] = quad_picture_px(&raw, vp, [1000.0, 1000.0]);
        assert!((w - 400.0).abs() < 1.0 && (h - 400.0).abs() < 1.0, "{w} x {h}");
        // Zoomed in eight times: eight times the pixels.
        let [w8, _] = quad_picture_px(&raw, ortho(10.0 / 8.0, 1.0), [1000.0, 1000.0]);
        assert!((w8 - 3200.0).abs() < 8.0, "{w8}");
    }

    /// The largest use in a frame wins, a draw with another texture or mesh
    /// counts for nothing, and the want is the picture's long side.
    #[test]
    fn the_largest_use_this_frame_is_the_want() {
        let mut s = SvgTextures::default();
        s.loaded("art/a.svg", TexId(3), (50, 100));
        let unit = 2.0 * crate::matter_catalog::PRIMITIVE_HALF;
        let raw = |k: f32| instance_of_mat(Mat4::from_scale(Vec3::new(k / unit, 2.0 * k / unit, 1.0)), &MaterialParams::flat([1.0; 3]));
        let (small, big, other) = (raw(1.0), raw(3.0), raw(9.0));
        let draws = [
            (MeshId(1), Some(TexId(3)), &big),
            (MeshId(1), Some(TexId(3)), &small),
            (MeshId(1), Some(TexId(4)), &other),
            (MeshId(2), Some(TexId(3)), &other),
        ];
        s.note_draws(Some(MeshId(1)), ortho(10.0, 1.0), [1000.0, 1000.0], draws.into_iter());
        let want = s.entries["art/a.svg"].want;
        assert!((want - 600.0).abs() < 1.0, "{want}");
    }
}

/// **An SVG sprite stays sharp from a quarter size to eight times, and is the
/// size its PNG is.** One disc, 24 pixels across in a 32-pixel picture, drawn
/// as a 32-pixels-per-unit sprite under an orthographic camera at 0.25x, 1x
/// and 8x: once from the `.svg`, once from a PNG of it baked at 1x (smooth
/// filtering, the way a non-pixel-art PNG is set). Across the middle row the
/// disc is as wide either way at every zoom; at 8x the PNG's edge is a ramp
/// eight pixels long and the SVG's is a pixel or two, because the SVG was
/// drawn again at 256 pixels while still reporting 32.
#[cfg(all(test, feature = "editor-ui"))]
#[test]
fn an_svg_sprite_is_sharp_at_every_zoom_and_the_size_of_its_png() {
    use floptle_core::math::{DVec3, Quat};
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle-svgsprite-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><circle cx="16" cy="16" r="12" fill="#ffffff"/></svg>"##;
    std::fs::write(dir.join("art/disc.svg"), svg).unwrap();
    let baked = floptle_assets::svg::rasterize(&floptle_assets::svg::parse(svg).unwrap(), 32, 32);
    std::fs::write(dir.join("art/disc.png"), floptle_assets::encode_png(&baked).unwrap()).unwrap();
    ed.project_root = dir.clone();
    ed.texture_settings.insert(
        "art/disc.png".into(),
        crate::assets::TexSetting { filter: crate::assets::FilterMode::Smooth, ..Default::default() },
    );
    let e = ed.world.spawn();
    ed.world.insert(e, floptle_core::transform::Transform::IDENTITY);
    ed.world.insert(e, floptle_core::Matter::Sprite { ppu: 32.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
    let (w, h) = (256u32, 256u32);
    // Brightness 0..1 from the background to the disc's middle; from the
    // middle row, how wide the disc is (pixels over half way) and how long
    // its left edge's ramp is (pixels between a tenth and nine tenths); and
    // how far, at most, the left edge's half-way crossing on any row strays
    // from the true circle, in pixels. Sprites cut their edge at an alpha
    // threshold, so a picture magnified too far shows less as a soft ramp
    // than as a lumpy, polygonal outline: that is what the last number sees.
    let measure = |px: &[u8], radius: f32| -> (usize, usize, f32) {
        let at = |x: u32, y: u32| px[((y * w + x) * 4) as usize] as f32;
        let (bg, fg) = (at(0, h / 2), at(w / 2, h / 2));
        let t = |v: f32| (v - bg) / (fg - bg).max(1.0);
        let row: Vec<f32> = (0..w).map(|x| t(at(x, h / 2))).collect();
        let wide = row.iter().filter(|v| **v > 0.5).count();
        let ramp = row[..(w / 2) as usize].iter().filter(|v| (0.1..0.9).contains(*v)).count();
        let c = w as f32 / 2.0;
        let mut worst = 0.0f32;
        for y in 0..h {
            let dy = y as f32 + 0.5 - c;
            if dy.abs() > radius * 0.9 {
                continue;
            }
            let ideal = c - (radius * radius - dy * dy).sqrt();
            if let Some(x) = (1..w / 2).find(|&x| t(at(x - 1, y)) < 0.5 && t(at(x, y)) >= 0.5) {
                let (a, b) = (t(at(x - 1, y)), t(at(x, y)));
                let cross = x as f32 - 0.5 + (0.5 - a) / (b - a).max(1e-6);
                worst = worst.max((cross - ideal).abs());
            }
        }
        (wide, ramp, worst)
    };
    let mut seen = Vec::new();
    for zoom in [0.25f32, 1.0, 8.0] {
        // 32 screen pixels to a world unit at 1x.
        let cam = floptle_render::RenderCamera::new(
            DVec3::new(0.0, 0.0, 10.0),
            Quat::IDENTITY,
            floptle_render::Projection::of_camera(1.0, true, h as f32 / (32.0 * zoom), 0.05, 1000.0),
        );
        let mut got = Vec::new();
        for tex in ["art/disc.svg", "art/disc.png"] {
            ed.world.insert(e, floptle_core::Material { texture: Some(tex.into()), unlit: true, ..Default::default() });
            let _ = ed.ensure_texture(tex);
            let px = crate::shot::render_frame_pixels(&mut ed, &cam, None, w, h, u32::MAX, false).expect("device");
            if let Ok(out) = std::env::var("SVG_OUT") {
                let name = format!("{out}/{}_{zoom}x.png", tex.replace(['/', '.'], "_"));
                floptle_image::io::save_png(std::path::Path::new(&name), &px, w, h).unwrap();
            }
            got.push(measure(&px, 12.0 * zoom));
        }
        let id = ed.texture_registry["art/disc.svg"];
        let raster = ed.raster.as_ref().unwrap();
        assert_eq!(raster.texture_size(id), Some([32.0, 32.0]), "the SVG reports its authored size at {zoom}x");
        let pixels = raster.texture_pixels(id).unwrap()[0] as u32;
        seen.push((zoom, got.clone(), pixels));
        let (svg, png) = (got[0], got[1]);
        let disc = (24.0 * zoom).round() as usize;
        assert!(svg.0.abs_diff(png.0) <= 1, "{zoom}x: the SVG disc is {} wide, its PNG {}", svg.0, png.0);
        assert!(svg.0.abs_diff(disc) <= 1, "{zoom}x: the disc should be about {disc} wide: {seen:?}");
        if zoom >= 8.0 {
            assert!(pixels >= 256, "at 8x the SVG is drawn at 256 pixels or more, not {pixels}");
            assert!(svg.1 <= 1 && svg.2 <= 1.5, "at 8x the SVG's edge is soft or off the circle: {seen:?}");
            // The test's own control: the 1x PNG is visibly worse here.
            assert!(png.1 >= 2 && png.2 >= 1.8, "the 1x PNG should be soft and lumpy at 8x: {seen:?}");
            assert!(svg.2 < png.2 * 0.75, "the SVG's outline is no truer than the PNG's: {seen:?}");
        } else {
            assert!(svg.1 <= 1 && svg.2 <= 1.0, "{zoom}x: the SVG's edge is soft or off the circle: {seen:?}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
