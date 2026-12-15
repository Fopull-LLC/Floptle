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
//!
//! **Sheet cells.** A cell of a vector spritesheet shown bigger than the cap
//! allows the whole sheet to be drawn ([`SvgTextures::draw_cells`]) is drawn
//! on its own instead: just that rectangle of the picture, at the size the
//! cell covers, under a texture of its own. The cap then applies to the cell,
//! so a 4 × 4 sheet's frame is as sharp as a lone picture's would be. Cells
//! are kept per (picture, cell) at the same power-of-two steps, and one that
//! has not been drawn for a while, or past the most kept at once, is let go.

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

/// One cell of a vector sheet, drawn on its own (see the module docs).
#[derive(Default)]
struct Cell {
    /// Its texture, once it has been drawn at all.
    id: Option<TexId>,
    /// The long side of the pixels on the GPU now; zero until the first land.
    drawn: u32,
    /// This frame's largest on-screen long side, in pixels. Zero: unused.
    want: f32,
    /// Frames in a row it has wanted a smaller step.
    below: u32,
    /// Frames in a row nothing drew it.
    idle: u32,
    job: Option<(u32, Job<Option<PreparedTexture>>)>,
}

/// A cell nothing has drawn for this many frames is let go of.
const CELL_IDLE_FRAMES: u32 = 300;
/// The most cells kept at once; past it the longest unused go first. At the
/// cap's 4096 pixels a side a cell is 64 MB, but a cell is drawn at the size
/// it is shown, and few are shown at once.
const MAX_CELLS: usize = 64;

/// A cell's key: the picture's path and the cell's window, as bits.
type CellKey = (String, [u32; 4]);

/// Every vector texture loaded, by the path it was loaded under.
pub(crate) struct SvgTextures {
    entries: HashMap<String, Entry>,
    /// Texture index to path, for the gather's lookups.
    by_id: HashMap<u32, String>,
    /// Cells of sheets drawn on their own.
    cells: HashMap<CellKey, Cell>,
    /// Cell textures no cell holds now, empty, to be used again: a texture
    /// id is never handed out twice, so a released one would be a slot lost.
    spare: Vec<TexId>,
    /// Cell textures of a picture loaded afresh, to be emptied into `spare`.
    stale: Vec<TexId>,
    /// The longest side a picture is drawn at on this device.
    limit: u32,
    /// This frame's draws, by index, that [`Self::draw_cells`] gave to a
    /// cell: [`Self::note_draws`] does not count them towards their sheet,
    /// which would otherwise be drawn at the cap for nothing while the cell
    /// is on its way.
    claimed: Vec<bool>,
}

impl Default for SvgTextures {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            by_id: HashMap::new(),
            cells: HashMap::new(),
            spare: Vec::new(),
            stale: Vec::new(),
            limit: floptle_assets::svg::MAX_SIDE,
            claimed: Vec::new(),
        }
    }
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
        self.drop_cells_of(path);
    }

    /// Let go of every cell drawn from the picture at `path`: it was loaded
    /// afresh, or let go of itself.
    fn drop_cells_of(&mut self, path: &str) {
        let gone: Vec<CellKey> = self.cells.keys().filter(|k| k.0 == path).cloned().collect();
        for k in gone {
            if let Some(id) = self.cells.remove(&k).and_then(|c| c.id) {
                self.stale.push(id);
            }
        }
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
        self.entries.values().any(|e| e.job.is_some()) || self.cells.values().any(|c| c.job.is_some())
    }

    /// Draw each sheet cell that is shown bigger than the whole sheet can be
    /// drawn from a texture of its own: the draw (and its twin in the 2D
    /// lighting list, `flat`) binds the cell's texture and shows all of it.
    /// A cell not drawn yet is asked for, and draws from the sheet until it
    /// lands. Run on the frame's draws before [`Self::note_draws`], so a
    /// sheet whose cells are drawn on their own is not also wanted at the cap.
    pub(crate) fn draw_cells(
        &mut self,
        plane: Option<MeshId>,
        view_proj: Mat4,
        viewport: [f32; 2],
        draws: &mut [(MeshId, Option<TexId>, InstanceRaw)],
        flat: &mut [(MeshId, Option<TexId>, floptle_render::Light2dInstance)],
    ) {
        self.claimed.clear();
        let Some(plane) = plane else { return };
        if self.by_id.is_empty() {
            return;
        }
        self.claimed.resize(draws.len(), false);
        let mut moved: HashMap<(u32, [u32; 4]), TexId> = HashMap::new();
        for (i, (mesh, tex, raw)) in draws.iter_mut().enumerate() {
            let (true, Some(sheet)) = (*mesh == plane, *tex) else { continue };
            let Some(path) = self.by_id.get(&sheet.0) else { continue };
            let Some(e) = self.entries.get(path) else { continue };
            let Some(window) = cell_window(raw.tile, raw.rim[3]) else { continue };
            let [px, py] = quad_picture_px(raw, view_proj, viewport);
            let (nw, nh) = (e.natural.0.max(1) as f32, e.natural.1.max(1) as f32);
            let held = floptle_assets::svg::size_for_long_edge(e.natural, e.drawn);
            let window = whole_cell_window(window, [1.0 / held.0.max(1) as f32, 1.0 / held.1.max(1) as f32]);
            let scale = (px / nw).max(py / nh);
            // Within the cap the whole sheet is drawn as sharp as the cell
            // would be, and one texture serves every cell.
            let whole = scale * nw.max(nh);
            if whole.is_nan() || whole <= self.limit as f32 {
                continue;
            }
            let long = scale * ((window[2] - window[0]) * nw).max((window[3] - window[1]) * nh);
            self.claimed[i] = true;
            let cell = self.cells.entry((path.clone(), window.map(f32::to_bits))).or_default();
            if long.is_finite() && long > cell.want {
                cell.want = long;
            }
            let (Some(id), true) = (cell.id, cell.drawn > 0) else { continue };
            moved.insert((sheet.0, raw.tile.map(f32::to_bits)), id);
            raw.tile = whole_cell(raw.tile);
            *tex = Some(id);
        }
        if moved.is_empty() {
            return;
        }
        for (mesh, tex, inst) in flat.iter_mut() {
            let (true, Some(sheet)) = (*mesh == plane, *tex) else { continue };
            if let Some(&id) = moved.get(&(sheet.0, inst.tile.map(f32::to_bits))) {
                inst.tile = whole_cell(inst.tile);
                *tex = Some(id);
            }
        }
    }

    /// Measure this frame's draws: for each quad (`plane`) drawn with a
    /// vector texture, how big the whole picture is on a `viewport`-pixel
    /// target through `view_proj`, kept if it is the largest so far. The
    /// draws come in the order [`Self::draw_cells`] saw them, so the ones it
    /// gave to a cell are passed over.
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
        for (i, (mesh, tex, raw)) in draws.enumerate() {
            if self.claimed.get(i).copied().unwrap_or(false) {
                continue;
            }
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

/// The rectangle of a picture a quad's UV window shows, `[x0, y0, x1, y1]`
/// in fractions of the picture, when it is one part of it shown once — a
/// sheet's cell — rather than the whole or a tiling. `flags` is the draw's
/// packed tiling lane (`InstanceRaw::rim[3]`): UV mode, quarter turns only,
/// no anti-tiling.
pub(crate) fn cell_window(tile: [f32; 4], flags: f32) -> Option<[f32; 4]> {
    let f = flags.round();
    if !(0.0..16_777_216.0).contains(&f) {
        return None;
    }
    let f = f as u32;
    let (mode, tenths, antitile) = (f & 3, (f >> 2) & 4095, (f >> 14) & 63);
    if mode != 1 || antitile != 0 || tenths % 900 != 0 {
        return None;
    }
    let (mut w, mut h) = (tile[0].abs(), tile[1].abs());
    if (tenths / 900) % 2 == 1 {
        std::mem::swap(&mut w, &mut h);
    }
    if w < 1e-6 || h < 1e-6 || w > 1.0 + 1e-4 || h > 1.0 + 1e-4 || (w > 0.999 && h > 0.999) {
        return None;
    }
    let (cx, cy) = (0.5 + tile[2], 0.5 + tile[3]);
    let r = [cx - w * 0.5, cy - h * 0.5, cx + w * 0.5, cy + h * 0.5];
    let inside = |v: f32| (-1e-4..=1.0 + 1e-4).contains(&v);
    r.iter().all(|v| inside(*v)).then(|| r.map(|v| v.clamp(0.0, 1.0)))
}

/// The whole cell a sprite's UV `window` shows. A sprite pulls its cell in by
/// half a `texel` of the sheet on the GPU, so its edges do not catch the
/// next cell's; a cell drawn on its own has no neighbour to catch, and is
/// drawn whole. Which it is shows in the window's size: a cell of a grid is
/// a whole fraction of the picture and starts on a whole cell, and a window
/// pulled in is that less a texel. A window that is neither is kept as is.
fn whole_cell_window(window: [f32; 4], texel: [f32; 2]) -> [f32; 4] {
    let axis = |lo: f32, hi: f32, t: f32| -> (f32, f32) {
        let fits = |a: f32, b: f32| {
            let size = b - a;
            let n = 1.0 / size;
            let k = a / size;
            size > 0.0 && (n - n.round()).abs() < 1e-3 * n.max(1.0) && (k - k.round()).abs() < 1e-3
        };
        let (a, b) = (lo - t * 0.5, hi + t * 0.5);
        if !fits(lo, hi) && fits(a, b) {
            // Snapped to the grid, so every frame finds the same cell.
            let size = 1.0 / (1.0 / (b - a)).round();
            let k = (a / size).round();
            (k * size, (k + 1.0) * size)
        } else {
            (lo, hi)
        }
    };
    let (x0, x1) = axis(window[0], window[2], texel[0]);
    let (y0, y1) = axis(window[1], window[3], texel[1]);
    [x0, y0, x1, y1]
}

/// How a cell's own texture is sampled: as its sheet is, but clamped at the
/// edges, since the cell is the whole texture and its far edge is not what
/// lies next to it.
fn cell_sampling(sheet: floptle_render::TexSampling) -> floptle_render::TexSampling {
    floptle_render::TexSampling { wrap: floptle_render::TexWrap::Clamp, ..sheet }
}

/// The tiling lanes that show the whole of a cell's own texture, the same
/// way round (a negative count is a mirror) as `tile` showed the cell.
fn whole_cell(tile: [f32; 4]) -> [f32; 4] {
    let side = |v: f32| if v < 0.0 { -1.0 } else { 1.0 };
    [side(tile[0]), side(tile[1]), 0.0, 0.0]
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
        self.svg_textures.limit = max;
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
            self.svg_textures.drop_cells_of(&p);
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
        self.pump_svg_cells(max, &mut inline, landed);
    }

    /// [`Self::pump_svg_textures`] for sheet cells drawn on their own: put
    /// finished cells on the GPU, start drawing any wanted at a new step, and
    /// let go of those unused for a while or past the most kept.
    fn pump_svg_cells(&mut self, max: u32, inline: &mut usize, mut landed: bool) {
        for id in std::mem::take(&mut self.svg_textures.stale) {
            self.empty_svg_cell(id);
        }
        let keys: Vec<CellKey> = self.svg_textures.cells.keys().cloned().collect();
        for key in &keys {
            let Some(c) = self.svg_textures.cells.get_mut(key) else { continue };
            let want = std::mem::take(&mut c.want);
            c.idle = if want > 0.0 { 0 } else { c.idle.saturating_add(1) };
            if let Some((step, job)) = c.job.as_mut() {
                let step = *step;
                if landed {
                    continue;
                }
                let Some(out) = job.poll(inline) else { continue };
                c.job = None;
                if let Some(prepared) = out.flatten() {
                    self.place_svg_cell(key, step, &prepared);
                }
                landed = true;
            }
            let Some(c) = self.svg_textures.cells.get_mut(key) else { continue };
            if c.job.is_some() {
                continue;
            }
            if c.idle > CELL_IDLE_FRAMES {
                self.drop_svg_cell(key);
                continue;
            }
            let Some(step) = floptle_assets::svg::next_bucket(c.drawn, want, max, &mut c.below) else { continue };
            let Some(e) = self.svg_textures.entries.get(&key.0) else { continue };
            let Some(sampling) = self.texture_registry_setting.get(&key.0).map(|s| cell_sampling(s.to_sampling())) else { continue };
            let Some(drop) = self.raster.as_ref().map(|r| r.texture_quality()) else { continue };
            let window = key.1.map(f32::from_bits);
            let (nw, nh) = (e.natural.0.max(1) as f32, e.natural.1.max(1) as f32);
            let cell = (((window[2] - window[0]) * nw).round().max(1.0) as u32, ((window[3] - window[1]) * nh).round().max(1.0) as u32);
            let file = self.resolve_asset_path(&key.0);
            let work = move || {
                let bytes = floptle_vfs::read(&file).ok()?;
                let tree = floptle_assets::svg::parse(&bytes).ok()?;
                let (w, h) = floptle_assets::svg::size_for_long_edge(cell, step);
                Some(PreparedTexture::new(floptle_assets::svg::rasterize_region(&tree, window, w, h), sampling, drop))
            };
            let job = crate::warm::start(&self.warm.images, work);
            if let Some(c) = self.svg_textures.cells.get_mut(key) {
                c.job = job.map(|j| (step, j));
            }
        }
        // Past the most kept: the longest unused go first, never one being
        // drawn or drawn from this frame.
        while self.svg_textures.cells.len() > MAX_CELLS {
            let Some(key) = self
                .svg_textures
                .cells
                .iter()
                .filter(|(_, c)| c.job.is_none() && c.idle > 0)
                .max_by_key(|(_, c)| c.idle)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.drop_svg_cell(&key);
        }
    }

    /// Put a finished cell on the GPU: under its own texture, or a spare one,
    /// or a new one.
    fn place_svg_cell(&mut self, key: &CellKey, step: u32, prepared: &PreparedTexture) {
        let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) else { return };
        let Some(c) = self.svg_textures.cells.get_mut(key) else { return };
        let mut placed = c.id.filter(|&id| raster.replace_texture_prepared(gpu, id, prepared));
        if placed.is_none()
            && let Some(id) = self.svg_textures.spare.pop()
        {
            placed = raster.replace_texture_prepared(gpu, id, prepared).then_some(id);
            if placed.is_none() {
                self.svg_textures.spare.push(id);
            }
        }
        if placed.is_none() {
            // A new texture with the cell's sampling: one empty pixel, at
            // once replaced by the levels made on the worker.
            let sampling = self.texture_registry_setting.get(&key.0).map(|s| cell_sampling(s.to_sampling())).unwrap_or_default();
            let id = raster.register_texture(gpu, &floptle_render::TextureData { pixels: vec![0; 4], width: 1, height: 1 }, sampling);
            placed = raster.replace_texture_prepared(gpu, id, prepared).then_some(id);
            if placed.is_none() {
                self.svg_textures.spare.push(id);
            }
        }
        if let Some(old) = c.id.filter(|old| Some(*old) != placed) {
            self.svg_textures.stale.push(old);
        }
        c.id = placed;
        c.drawn = if placed.is_some() { step } else { 0 };
    }

    /// Let go of one cell; its texture is emptied and kept for the next.
    fn drop_svg_cell(&mut self, key: &CellKey) {
        if let Some(id) = self.svg_textures.cells.remove(key).and_then(|c| c.id) {
            self.empty_svg_cell(id);
        }
    }

    /// Empty a cell texture down to one pixel and keep its id for reuse.
    fn empty_svg_cell(&mut self, id: TexId) {
        if let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) {
            raster.replace_texture(gpu, id, &floptle_render::TextureData { pixels: vec![0; 4], width: 1, height: 1 });
        }
        self.svg_textures.spare.push(id);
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
        let keys: Vec<CellKey> = self.svg_textures.cells.keys().cloned().collect();
        for key in &keys {
            let Some(c) = self.svg_textures.cells.get_mut(key) else { continue };
            let Some((step, job)) = c.job.take() else { continue };
            if let Some(prepared) = job.wait().flatten() {
                self.place_svg_cell(key, step, &prepared);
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

/// **A cell of a vector spritesheet is sharp at the size it is shown, not
/// cut down to its share of the capped sheet.** A 32 × 32 sheet of 8-pixel
/// cells (256 pixels in all), each a disc, drawn as a one-cell sprite about
/// 430 pixels across: the whole sheet would have to be drawn 13,700 pixels
/// wide, four times the cap, so from the sheet the cell is 128 pixels
/// magnified more than three times and its edge is a ramp three or four
/// pixels long. Drawn on its own it is drawn at the size it is shown and its
/// edge is a pixel or so. A cell under the cap draws from the sheet as it
/// always did.
#[cfg(all(test, feature = "editor-ui"))]
#[test]
fn a_vector_sheet_cell_is_sharp_at_its_on_screen_size() {
    use floptle_core::math::{DVec3, Quat};
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle-svgcell-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();
    let (n, side) = (32u32, 8u32);
    let mut svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{0}" height="{0}">"#, n * side);
    for r in 0..n {
        for c in 0..n {
            svg += &format!(r##"<circle cx="{}" cy="{}" r="3" fill="#ffffff"/>"##, c * side + side / 2, r * side + side / 2);
        }
    }
    svg += "</svg>";
    std::fs::write(dir.join("art/sheet.svg"), svg).unwrap();
    ed.project_root = dir.clone();
    ed.texture_settings.insert(
        "art/sheet.svg".into(),
        crate::assets::TexSetting { filter: crate::assets::FilterMode::Smooth, sheet_cols: n, sheet_rows: n, ..Default::default() },
    );
    let cell = n + 1;
    let e = ed.world.spawn();
    ed.world.insert(e, floptle_core::transform::Transform::IDENTITY);
    ed.world.insert(e, floptle_core::Matter::Sprite { ppu: side as f32, size: 1.0, cell, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
    ed.world.insert(e, floptle_core::Material {
        texture: Some("art/sheet.svg".into()),
        unlit: true,
        // Blended, so the edge shows as the ramp the texture has rather
        // than cut at half.
        blend: floptle_core::BlendMode::Blend,
        sheet_cols: n,
        sheet_rows: n,
        cell,
        ..Default::default()
    });
    let _ = ed.ensure_texture("art/sheet.svg");
    let w = 512u32;
    // The disc's edge along the middle row: how many pixels lie between a
    // tenth and nine tenths of the way from the background to its middle,
    // and how wide it is.
    let measure = |px: &[u8]| -> (usize, usize) {
        let at = |x: u32| px[(((w / 2) * w + x) * 4) as usize] as f32;
        let (bg, fg) = (at(0), at(w / 2));
        let t = |v: f32| (v - bg) / (fg - bg).max(1.0);
        let row: Vec<f32> = (0..w).map(|x| t(at(x))).collect();
        let ramp = row[..(w / 2) as usize].iter().filter(|v| (0.1..0.9).contains(*v)).count();
        (ramp, row.iter().filter(|v| **v > 0.5).count())
    };
    let mut seen = Vec::new();
    // A world unit (one cell) is `w / units` pixels: about 430, then 51.
    for units in [1.2f32, 10.0] {
        let cam = floptle_render::RenderCamera::new(
            DVec3::new(0.0, 0.0, 10.0),
            Quat::IDENTITY,
            floptle_render::Projection::of_camera(1.0, true, units, 0.05, 1000.0),
        );
        let px = crate::shot::render_frame_pixels(&mut ed, &cam, None, w, w, u32::MAX, false).expect("device");
        if let Ok(out) = std::env::var("SVG_OUT") {
            floptle_image::io::save_png(std::path::Path::new(&format!("{out}/sheet_cell_{units}.png")), &px, w, w).unwrap();
        }
        let (ramp, wide) = measure(&px);
        let disc = (6.0 / side as f32 * w as f32 / units).round() as usize;
        seen.push((units, ramp, wide, disc, ed.svg_textures.cells.len()));
        floptle_say::say!("{units} units tall: edge ramp {ramp} px, disc {wide} px wide (about {disc}), {} cells", ed.svg_textures.cells.len());
        assert!(wide.abs_diff(disc) <= 2, "the cell shows its disc at the size it is drawn: {seen:?}");
        if units < 2.0 {
            assert!(ramp <= 1, "the big cell's edge is soft: {seen:?}");
        }
    }
    assert!(seen[0].4 == 1, "the big cell is drawn on its own: {seen:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
