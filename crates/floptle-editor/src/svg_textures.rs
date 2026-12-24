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

use floptle_core::time::Instant;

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
    /// Frames in a row nothing has drawn it.
    idle: u32,
    /// When something last drew it; `None` since it was loaded.
    seen: Option<Instant>,
    /// Whether anything that measures its draws (a sprite, a quad, a UI
    /// image, a particle) has ever drawn it. Only such a picture is cut
    /// below its authored size under the memory budget: a picture drawn only
    /// by something that does not say how big it is (a decal, a tile page, a
    /// model) would have no way to ask for its pixels back.
    measured: bool,
    /// The bytes its pixels hold on the GPU now, mips included.
    bytes: u64,
    /// The step being drawn, and the work drawing it.
    job: Option<(u32, Job<Option<PreparedTexture>>)>,
}

impl Entry {
    /// The long side it rests at once nothing draws it: its authored size,
    /// what it was loaded at and what a PNG exported at 1x would hold.
    fn rest(&self, limit: u32) -> u32 {
        self.natural.0.max(self.natural.1).clamp(1, limit.max(1))
    }

    /// The long side the memory budget may cut it to while nothing draws
    /// it: a quarter of its authored size (at least [`floptle_assets::svg::MIN_BUCKET`]),
    /// or its authored size when nothing that measures it has drawn it.
    fn floor(&self, limit: u32) -> u32 {
        let rest = self.rest(limit);
        if self.measured { (rest / 4).max(floptle_assets::svg::MIN_BUCKET).min(rest) } else { rest }
    }

    /// The bytes its pixels will hold once the work in flight lands.
    fn bytes_after(&self) -> u64 {
        match &self.job {
            Some((step, _)) if self.drawn > 0 => {
                let k = *step as f64 / self.drawn as f64;
                (self.bytes as f64 * k * k) as u64
            }
            _ => self.bytes,
        }
    }
}

/// Seconds a vector picture may go undrawn before it drops back to its
/// authored size, unless the project says otherwise (`svg_idle_seconds`).
pub(crate) const DEFAULT_IDLE_SECONDS: f32 = 5.0;
/// The memory budget for vector pictures' pixels, in MiB, unless the project
/// says otherwise (`svg_budget_mb`).
pub(crate) const DEFAULT_BUDGET_MB: u32 = 512;
/// The fewest frames in a row a picture must go undrawn before it is let go
/// of, however long they took: one slow frame (a load) is not "a while".
const IDLE_MIN_FRAMES: u32 = 30;
/// The most pictures the memory budget starts cutting in one frame.
const BUDGET_CUTS_PER_FRAME: usize = 4;

/// What the vector picture cache holds and has done, for `app.svgCache()`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SvgCacheStats {
    /// Vector pictures loaded.
    pub pictures: usize,
    /// How many of them are drawn bigger than their authored size now.
    pub enlarged: usize,
    /// Sheet cells drawn on their own.
    pub cells: usize,
    /// The bytes all their pixels hold on the GPU, cells included.
    pub bytes: u64,
    /// Pictures drawn again at a new size and put on the GPU, since start.
    pub rerasters: u64,
    /// Pictures let go of for going undrawn or for the budget, since start.
    pub evictions: u64,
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
    /// The bytes its pixels hold on the GPU now.
    bytes: u64,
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
    /// Seconds undrawn before a picture rests at its authored size; zero:
    /// never. Set from the project each frame.
    idle_seconds: f32,
    /// The memory budget in bytes; zero: none. Set from the project.
    budget: u64,
    /// Pictures and cells drawn again and put on the GPU, since start.
    rerasters: u64,
    /// Pictures let go of, since start.
    evictions: u64,
    /// Whether anything was drawn (measured) since the last pump. A frame
    /// can pump more than once (a build's frame and its gather each begin a
    /// draw frame, and a screenshot pumps again before it is taken): only a
    /// pump after a draw counts a frame, so the wants of one frame are read
    /// once and the frames a picture goes undrawn are counted once each.
    drew: bool,
    /// Textures of pictures loaded afresh under a new id, to be let go of.
    replaced: Vec<TexId>,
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
            idle_seconds: DEFAULT_IDLE_SECONDS,
            budget: u64::from(DEFAULT_BUDGET_MB) << 20,
            rerasters: 0,
            evictions: 0,
            drew: false,
            replaced: Vec::new(),
        }
    }
}

impl SvgTextures {
    /// Texture `id` was just loaded from the SVG at `path`, drawn at its
    /// authored size `natural`.
    fn loaded(&mut self, path: &str, id: TexId, natural: (u32, u32), bytes: u64) {
        if let Some(old) = self.entries.remove(path) {
            self.by_id.remove(&old.id.0);
            // Loaded afresh under a new id (its file changed): everything
            // that draws it looks it up by path, so the old pixels are held
            // for nothing. Let go of at the next pump.
            if old.id != id {
                self.replaced.push(old.id);
            }
        }
        let drawn = natural.0.max(natural.1);
        let e = Entry { id, natural, drawn, want: 0.0, below: 0, idle: 0, seen: None, measured: false, bytes, job: None };
        self.entries.insert(path.to_string(), e);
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

    /// Whether something drew the picture at `path` within `secs` of `now`.
    pub(crate) fn seen_within(&self, path: &str, now: Instant, secs: f32) -> bool {
        self.entries
            .get(path)
            .and_then(|e| e.seen)
            .is_some_and(|t| now.duration_since(t).as_secs_f32() < secs)
    }

    /// Forget the picture at `path` and its cells: its texture was let go of
    /// by whoever loaded it (texture streaming), which frees it.
    pub(crate) fn forget(&mut self, path: &str) {
        if let Some(e) = self.entries.remove(path) {
            self.by_id.remove(&e.id.0);
        }
        self.drop_cells_of(path);
    }

    /// Whether any vector texture is loaded: when none is, a frame does no
    /// work here at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// What the cache holds and has done.
    pub(crate) fn stats(&self) -> SvgCacheStats {
        SvgCacheStats {
            pictures: self.entries.len(),
            enlarged: self.entries.values().filter(|e| e.drawn > e.natural.0.max(e.natural.1)).count(),
            cells: self.cells.values().filter(|c| c.id.is_some()).count(),
            bytes: self.entries.values().map(|e| e.bytes).sum::<u64>() + self.cells.values().map(|c| c.bytes).sum::<u64>(),
            rerasters: self.rerasters,
            evictions: self.evictions,
        }
    }

    /// The authored size of the vector picture behind texture `id`.
    pub(crate) fn natural_of(&self, id: TexId) -> Option<(u32, u32)> {
        self.entries.get(self.by_id.get(&id.0)?).map(|e| e.natural)
    }

    /// Something drew texture `id` this frame at `scale` target pixels to
    /// one of the picture's authored pixels: a UI image, a particle, any
    /// draw that is not a quad of the scene's gather. Kept if it is the
    /// largest use so far. A texture that is not a vector picture is passed
    /// over.
    pub(crate) fn note_scale(&mut self, id: TexId, scale: f32) {
        let Some(path) = self.by_id.get(&id.0) else { return };
        let Some(e) = self.entries.get_mut(path) else { return };
        let want = scale * e.natural.0.max(e.natural.1).max(1) as f32;
        if want.is_finite() && want > e.want {
            e.want = want;
        }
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
        self.drew = true;
        let Some(plane) = plane else { return };
        if self.by_id.is_empty() {
            return;
        }
        for (i, (mesh, tex, raw)) in draws.enumerate() {
            if self.claimed.get(i).copied().unwrap_or(false) {
                continue;
            }
            let Some(tex) = tex else { continue };
            let Some(path) = self.by_id.get(&tex.0) else { continue };
            let Some(e) = self.entries.get_mut(path) else { continue };
            // On any other mesh (a model, a tilemap, a primitive) it draws at
            // its authored size: in use, so not let go of.
            if mesh != plane {
                e.want = e.want.max(e.natural.0.max(e.natural.1) as f32);
                continue;
            }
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

/// The project's `svg_detail`, held to 0.25..=1 (1 when unset): the share of
/// its on-screen size a vector picture in the scene is drawn at.
pub(crate) fn svg_detail_of(project: &floptle_scene::ProjectConfigDoc) -> f32 {
    let d = project.svg_detail.unwrap_or(1.0);
    if d.is_finite() { d.clamp(floptle_script::app_api::SVG_DETAIL_MIN, 1.0) } else { 1.0 }
}

/// The target size the scene's vector pictures are measured against: the
/// size the scene is drawn at (`w × h`, the composite's own size already),
/// times the project's detail.
pub(crate) fn svg_viewport_for(project: &floptle_scene::ProjectConfigDoc, w: u32, h: u32) -> [f32; 2] {
    let d = svg_detail_of(project);
    [w.max(1) as f32 * d, h.max(1) as f32 * d]
}

/// How many target pixels one of a picture's authored pixels covers in UI
/// quad `q`, laid out at `layer_scale` target pixels to a design unit: its
/// rect over the share of the picture its UV window shows, the larger way
/// (an image fitted to cover its rect is drawn that big). A 9-slice is
/// measured by its corners, which are drawn at `slice_ppu` picture pixels to
/// a design unit whatever the rect's size, rather than by the stretched
/// middle. The element's own visual scale counts too.
pub(crate) fn ui_quad_scale(q: &floptle_ui::Quad, layer_scale: f32, natural: (u32, u32)) -> f32 {
    let grow = q.xform.scale[0].abs().max(q.xform.scale[1].abs()).max(1e-3);
    if q.slice.iter().any(|v| *v > 0.0) {
        let ppu = if q.slice_ppu > 0.0 { q.slice_ppu } else { 1.0 };
        return layer_scale * grow / ppu;
    }
    let span = |a: f32, b: f32| (b - a).abs().max(1e-4);
    let (nw, nh) = (natural.0.max(1) as f32, natural.1.max(1) as f32);
    let sx = q.rect[2].abs() * layer_scale / (span(q.uv[0], q.uv[2]) * nw);
    let sy = q.rect[3].abs() * layer_scale / (span(q.uv[1], q.uv[3]) * nh);
    sx.max(sy) * grow
}

/// How many target pixels one of a picture's authored pixels covers on
/// the biggest particle of `range` in `instances`, through `view_proj` on a
/// `viewport`-pixel target, for a track whose texture is a `grid` flipbook
/// (each particle shows one cell, so the whole picture is `grid` times its
/// size).
pub(crate) fn particle_scale(
    instances: &[floptle_render::ParticleInstance],
    range: std::ops::Range<u32>,
    grid: [u32; 2],
    view_proj: Mat4,
    viewport: [f32; 2],
    natural: (u32, u32),
) -> f32 {
    let project = |p: Vec4| -> Option<[f32; 2]> {
        let clip = view_proj * Vec4::new(p.x, p.y, p.z, 1.0);
        (clip.w > 1e-6).then(|| [clip.x / clip.w * 0.5 * viewport[0], clip.y / clip.w * 0.5 * viewport[1]])
    };
    let span = |c: Vec4, a: Vec4| -> f32 {
        match (project(c + a), project(c - a)) {
            (Some(p), Some(q)) => ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)).sqrt(),
            _ => 0.0,
        }
    };
    let (nw, nh) = (natural.0.max(1) as f32, natural.1.max(1) as f32);
    let (cols, rows) = (grid[0].max(1) as f32, grid[1].max(1) as f32);
    let mut best = 0.0f32;
    let end = (range.end as usize).min(instances.len());
    for p in instances.get(range.start as usize..end).unwrap_or(&[]) {
        let c = Vec4::new(p.pos_rot[0], p.pos_rot[1], p.pos_rot[2], 0.0);
        let r = Vec4::new(p.basis_right[0], p.basis_right[1], p.basis_right[2], 0.0) * (p.size[0] * 0.5);
        let u = Vec4::new(p.basis_up[0], p.basis_up[1], p.basis_up[2], 0.0) * (p.size[1] * 0.5);
        let s = (span(c, r) * cols / nw).max(span(c, u) * rows / nh);
        if s.is_finite() && s > best {
            best = s;
        }
    }
    best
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
        let mut bytes = 0;
        if let Some(raster) = self.raster.as_mut() {
            raster.set_texture_logical_size(id, Some([data.width, data.height]));
            bytes = raster.texture_bytes_of(id);
        }
        self.svg_textures.loaded(path, id, (data.width, data.height), bytes);
    }

    /// How sharp vector pictures in the scene are drawn, as a share of the
    /// pixels they cover on screen: the project's `svg_detail` (1 unless a
    /// settings screen turned it down), held to 0.25..=1.
    pub(crate) fn svg_detail(&self) -> f32 {
        svg_detail_of(&self.project)
    }

    /// What `app.svgCache()` reads: the cache's settings as the project has
    /// them now, and what it holds.
    pub(crate) fn svg_cache_info(&self) -> floptle_script::app_api::SvgCacheInfo {
        let s = self.svg_textures.stats();
        floptle_script::app_api::SvgCacheInfo {
            idle_seconds: self.project.svg_idle_seconds.unwrap_or(DEFAULT_IDLE_SECONDS).max(0.0),
            budget_mb: self.project.svg_budget_mb.unwrap_or(DEFAULT_BUDGET_MB),
            detail: self.svg_detail(),
            pictures: s.pictures,
            enlarged: s.enlarged,
            cells: s.cells,
            bytes: s.bytes,
            rerasters: s.rerasters,
            evictions: s.evictions,
        }
    }

    /// Measure this frame's screen-space UI images that draw a vector
    /// picture: each list with the target pixels its layer lays a design
    /// unit out at.
    pub(crate) fn note_svg_ui<'a>(&mut self, lists: impl Iterator<Item = (&'a floptle_ui::DrawList, f32)>) {
        if self.svg_textures.is_empty() {
            return;
        }
        for (dl, scale) in lists {
            for q in dl.quads.iter().filter(|q| !q.texture.is_empty()) {
                let Some(&id) = self.texture_registry.get(&q.texture) else { continue };
                let Some(natural) = self.svg_textures.natural_of(id) else { continue };
                self.svg_textures.note_scale(id, ui_quad_scale(q, scale, natural));
            }
        }
    }

    /// Measure this frame's particles that draw a vector picture: the
    /// biggest one of each batch, through `view_proj` on a `viewport`-pixel
    /// target. `grids` holds each batch's flipbook grid, by index.
    pub(crate) fn note_svg_particles(
        &mut self,
        instances: &[floptle_render::ParticleInstance],
        batches: &[floptle_render::ParticleBatch],
        grids: &[[u32; 2]],
        view_proj: Mat4,
        viewport: [f32; 2],
    ) {
        if self.svg_textures.is_empty() {
            return;
        }
        for (i, b) in batches.iter().enumerate() {
            let Some(id) = b.texture else { continue };
            let Some(natural) = self.svg_textures.natural_of(id) else { continue };
            let grid = grids.get(i).copied().unwrap_or([1, 1]);
            let s = particle_scale(instances, b.range.clone(), grid, view_proj, viewport, natural);
            self.svg_textures.note_scale(id, s);
        }
    }

    /// Once a frame, before the gather: put finished pictures on the GPU,
    /// start drawing any picture whose on-screen size last frame moved to
    /// another step, and let go of the pixels of pictures nothing has drawn
    /// for a while. Nothing here waits for a worker.
    ///
    /// **Letting go.** A picture drawn big for the screen keeps those pixels
    /// only while something draws it. Once nothing has for
    /// `svg_idle_seconds` (and at least [`IDLE_MIN_FRAMES`] frames), it is
    /// drawn again at its authored size, which is what it was loaded at, so
    /// a long walk through a world of vector art holds what the rooms in view
    /// need, not every room ever seen. Past `svg_budget_mb`, pictures nothing
    /// draws are cut further, longest unused first ([`Entry::floor`]). A
    /// picture back in view grows again at once, on a worker; until it
    /// lands it draws from the smaller pixels, never from nothing.
    pub(crate) fn pump_svg_textures(&mut self) {
        if self.svg_textures.is_empty() {
            return;
        }
        let Some(max) = self.gpu.as_ref().map(|g| g.device.limits().max_texture_dimension_2d) else { return };
        let max = max.min(floptle_assets::svg::MAX_SIDE);
        self.svg_textures.limit = max;
        self.svg_textures.idle_seconds = self.project.svg_idle_seconds.unwrap_or(DEFAULT_IDLE_SECONDS).max(0.0);
        self.svg_textures.budget = u64::from(self.project.svg_budget_mb.unwrap_or(DEFAULT_BUDGET_MB)) << 20;
        // A texture loaded afresh (its file changed, or its settings) or let
        // go since. One loaded afresh under a new id holds the old pixels
        // for nothing (everything that draws it looks it up by path), so a
        // picture saved again and again while the game runs does not keep
        // every version on the GPU.
        let gone: Vec<(String, TexId, bool)> = self
            .svg_textures
            .entries
            .iter()
            .filter_map(|(p, e)| match self.texture_registry.get(p) {
                Some(id) if *id == e.id => None,
                now => Some((p.clone(), e.id, now.is_some())),
            })
            .collect();
        for (p, old, replaced) in gone {
            if let Some(e) = self.svg_textures.entries.remove(&p) {
                self.svg_textures.by_id.remove(&e.id.0);
            }
            self.svg_textures.drop_cells_of(&p);
            if replaced && let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) {
                raster.release_texture(gpu, old);
            }
        }
        for old in std::mem::take(&mut self.svg_textures.replaced) {
            if let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) {
                raster.release_texture(gpu, old);
            }
        }
        // Work with no thread to run on (a browser): one picture a frame.
        let mut inline = 1usize;
        // One upload a frame: a 4096-pixel picture and its mips is a real
        // copy. A picture growing for the screen goes before one being let
        // go of.
        let mut landed = self.land_svg_job(true, &mut inline);
        if !landed {
            landed = self.land_svg_job(false, &mut inline);
        }
        // Nothing drawn since the last pump: the same frame pumping again.
        // Its wants are still to come, so finished work is put on the GPU
        // and nothing else.
        if !std::mem::take(&mut self.svg_textures.drew) {
            self.pump_svg_cells(max, &mut inline, landed, false);
            return;
        }
        let now = Instant::now();
        let idle_seconds = self.svg_textures.idle_seconds;
        let paths: Vec<String> = self.svg_textures.entries.keys().cloned().collect();
        for path in &paths {
            let Some(e) = self.svg_textures.entries.get_mut(path) else { continue };
            let want = std::mem::take(&mut e.want);
            if want > 0.0 {
                e.idle = 0;
                e.seen = Some(now);
                e.measured = true;
            } else {
                e.idle = e.idle.saturating_add(1);
            }
            if let Some((step, _)) = &e.job {
                // Being let go of, but wanted again: keep what it has.
                if want > 0.0 && *step < e.drawn {
                    e.job = None;
                } else {
                    continue;
                }
            }
            let resize = floptle_assets::svg::next_bucket(e.drawn, want, max, &mut e.below);
            let idle_for = e.seen.map_or(f32::INFINITY, |t| now.duration_since(t).as_secs_f32());
            let rest = e.rest(max);
            let evict = resize.is_none()
                && want <= 0.0
                && idle_seconds > 0.0
                && e.idle >= IDLE_MIN_FRAMES
                && idle_for >= idle_seconds
                && e.drawn > rest;
            let Some(step) = resize.or(evict.then_some(rest)) else { continue };
            if evict {
                self.svg_textures.evictions += 1;
            }
            self.start_svg_job(path, step);
        }
        self.cut_svg_to_budget();
        self.pump_svg_cells(max, &mut inline, landed, true);
    }

    /// Put the first finished picture on the GPU, of those growing
    /// (`growing`) or of the rest. Whether one landed.
    fn land_svg_job(&mut self, growing: bool, inline: &mut usize) -> bool {
        let paths: Vec<String> = self
            .svg_textures
            .entries
            .iter()
            .filter(|(_, e)| e.job.as_ref().is_some_and(|(step, _)| (*step > e.drawn) == growing))
            .map(|(p, _)| p.clone())
            .collect();
        for path in paths {
            let Some(e) = self.svg_textures.entries.get_mut(&path) else { continue };
            let Some((step, job)) = e.job.as_mut() else { continue };
            let step = *step;
            let Some(out) = job.poll(inline) else { continue };
            e.job = None;
            if let Some(prepared) = out.flatten() {
                self.place_svg_picture(&path, step, &prepared);
            }
            return true;
        }
        false
    }

    /// Put a finished picture under its own texture id, counting the upload
    /// as the asset upload it is (`perf` `assetUpload`).
    fn place_svg_picture(&mut self, path: &str, step: u32, prepared: &PreparedTexture) {
        let upload = floptle_core::profile::Span::new();
        let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) else { return };
        let Some(e) = self.svg_textures.entries.get_mut(path) else { return };
        if raster.replace_texture_prepared(gpu, e.id, prepared) {
            e.drawn = step;
            e.bytes = raster.texture_bytes_of(e.id);
            self.svg_textures.rerasters += 1;
            self.note_asset(path, "assetUpload", upload.ms());
        }
    }

    /// Start drawing the picture at `path` at `step` pixels on its long
    /// side, on a worker.
    fn start_svg_job(&mut self, path: &str, step: u32) {
        let Some(e) = self.svg_textures.entries.get(path) else { return };
        let (id, natural) = (e.id, e.natural);
        let Some(sampling) = self.texture_registry_setting.get(path).map(|s| s.to_sampling()) else { return };
        let Some(drop) = self.raster.as_ref().map(|r| r.texture_quality()) else { return };
        let file = self.resolve_asset_path(path);
        let work = move || {
            let bytes = floptle_vfs::read(&file).ok()?;
            let tree = floptle_assets::svg::parse(&bytes).ok()?;
            let (w, h) = floptle_assets::svg::size_for_long_edge(natural, step);
            Some(PreparedTexture::new(floptle_assets::svg::rasterize(&tree, w, h), sampling, drop))
        };
        let job = crate::warm::start(&self.warm.images, work);
        if let Some(e) = self.svg_textures.entries.get_mut(path) {
            debug_assert_eq!(e.id, id);
            e.job = job.map(|j| (step, j));
        }
    }

    /// Past the memory budget: cut pictures nothing has drawn for at least
    /// [`IDLE_MIN_FRAMES`] frames down to their floor ([`Entry::floor`]),
    /// longest unused first, a few a frame, until what they will hold fits.
    /// A picture on screen is never cut.
    fn cut_svg_to_budget(&mut self) {
        let budget = self.svg_textures.budget;
        if budget == 0 {
            return;
        }
        let limit = self.svg_textures.limit;
        let mut total: u64 = self.svg_textures.entries.values().map(Entry::bytes_after).sum::<u64>()
            + self.svg_textures.cells.values().map(|c| c.bytes).sum::<u64>();
        if total <= budget {
            return;
        }
        let mut idle: Vec<(u32, u64, String)> = self
            .svg_textures
            .entries
            .iter()
            .filter(|(_, e)| e.job.is_none() && e.idle >= IDLE_MIN_FRAMES && e.drawn > e.floor(limit))
            .map(|(p, e)| (e.idle, e.bytes, p.clone()))
            .collect();
        // Longest unused first; of those, the biggest.
        idle.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        for (_, _, path) in idle.into_iter().take(BUDGET_CUTS_PER_FRAME) {
            if total <= budget {
                break;
            }
            let Some(e) = self.svg_textures.entries.get(&path) else { continue };
            let floor = e.floor(limit);
            let before = e.bytes;
            self.start_svg_job(&path, floor);
            if let Some(e) = self.svg_textures.entries.get(&path)
                && e.job.is_some()
            {
                total = total.saturating_sub(before.saturating_sub(e.bytes_after()));
                self.svg_textures.evictions += 1;
            }
        }
    }

    /// [`Self::pump_svg_textures`] for sheet cells drawn on their own: put
    /// finished cells on the GPU, start drawing any wanted at a new step, and
    /// let go of those unused for a while or past the most kept.
    /// `frame`: whether this pump ends a frame that drew (see
    /// [`SvgTextures::drew`]); without, finished cells are only put on the GPU.
    fn pump_svg_cells(&mut self, max: u32, inline: &mut usize, mut landed: bool, frame: bool) {
        for id in std::mem::take(&mut self.svg_textures.stale) {
            self.empty_svg_cell(id);
        }
        let keys: Vec<CellKey> = self.svg_textures.cells.keys().cloned().collect();
        for key in &keys {
            let Some(c) = self.svg_textures.cells.get_mut(key) else { continue };
            let want = if frame { std::mem::take(&mut c.want) } else { 0.0 };
            if frame {
                c.idle = if want > 0.0 { 0 } else { c.idle.saturating_add(1) };
            }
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
            if c.job.is_some() || !frame {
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
        let upload = floptle_core::profile::Span::new();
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
        c.bytes = placed.map_or(0, |id| raster.texture_bytes_of(id));
        if placed.is_some() {
            self.svg_textures.rerasters += 1;
            self.note_asset(&key.0, "assetUpload", upload.ms());
        }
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
            if let Some(prepared) = job.wait().flatten() {
                self.place_svg_picture(&path, step, &prepared);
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

    /// The largest use in a frame wins, a draw with another texture counts
    /// for nothing, one on another mesh counts at the authored size, and the
    /// want is the picture's long side.
    #[test]
    fn the_largest_use_this_frame_is_the_want() {
        let mut s = SvgTextures::default();
        s.loaded("art/a.svg", TexId(3), (50, 100), 0);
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
        // Drawn only on another mesh: its authored long side.
        s.entries.get_mut("art/a.svg").unwrap().want = 0.0;
        s.note_draws(Some(MeshId(1)), ortho(10.0, 1.0), [1000.0, 1000.0], [(MeshId(2), Some(TexId(3)), &other)].into_iter());
        assert_eq!(s.entries["art/a.svg"].want, 100.0);
    }

    /// A 9-slice UI image is measured by its corners, a plain one by its rect
    /// over the share of the picture it shows.
    #[test]
    fn a_ui_image_is_measured_by_its_rect_or_its_corners() {
        let q = floptle_ui::Quad { rect: [0.0, 0.0, 200.0, 100.0], texture: "a.svg".into(), ..Default::default() };
        // A 100 x 50 picture stretched over 200 x 100 design units at 1.5x.
        assert!((ui_quad_scale(&q, 1.5, (100, 50)) - 3.0).abs() < 1e-4);
        // One cell of a 4 x 1 sheet: the whole picture is four times as wide.
        let cell = floptle_ui::Quad { uv: [0.0, 0.0, 0.25, 1.0], ..q.clone() };
        assert!((ui_quad_scale(&cell, 1.0, (400, 100)) - 2.0).abs() < 1e-4);
        // Sliced at 2 picture pixels a unit: the corners are drawn at half size.
        let sliced = floptle_ui::Quad { slice: [0.25; 4], slice_ppu: 2.0, ..q };
        assert!((ui_quad_scale(&sliced, 1.0, (100, 50)) - 0.5).abs() < 1e-4);
    }

    /// A particle's want is its on-screen size, and a flipbook's the whole
    /// sheet's: cols x rows cells.
    #[test]
    fn a_particle_is_measured_by_its_size_on_screen() {
        let p = floptle_render::ParticleInstance {
            pos_rot: [0.0, 0.0, 0.0, 0.0],
            size: [1.0, 1.0, 0.0, 0.0],
            basis_right: [1.0, 0.0, 0.0, 0.0],
            basis_up: [0.0, 1.0, 0.0, 0.0],
            ..Default::default()
        };
        // One unit is 100 pixels: a 50-pixel picture is drawn at 2x.
        let s = particle_scale(&[p], 0..1, [1, 1], ortho(10.0, 1.0), [1000.0, 1000.0], (50, 50));
        assert!((s - 2.0).abs() < 0.01, "{s}");
        let s = particle_scale(&[p], 0..1, [4, 2], ortho(10.0, 1.0), [1000.0, 1000.0], (50, 50));
        assert!((s - 8.0).abs() < 0.05, "{s}");
    }
}

/// **An SVG sprite stays sharp from a quarter size to eight times, and is the
/// size its PNG is.** One disc, 24 pixels across in a 32-pixel picture, drawn
/// as a 32-pixels-per-unit sprite under an orthographic camera at 0.25x, 1x
/// and 8x: once from the `.svg`, once from a PNG of it baked at 1x (smooth
/// filtering, the way a non-pixel-art PNG is set). Across the middle row the
/// disc is as wide either way at every zoom; at 8x the PNG's outline is
/// lumpy, polygonal, and the SVG's is true to a pixel or so, because the SVG
/// was drawn again at 256 pixels while still reporting 32.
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
            // The test's own control: the 1x PNG is visibly worse here. Its
            // edge is lumpy, not soft: the clear pixels round the disc carry
            // the disc's colour (`floptle_assets::svg::bleed`), so the edge
            // no longer fades through black.
            assert!(png.2 >= 1.8, "the 1x PNG should be lumpy at 8x: {seen:?}");
            assert!(svg.2 < png.2 * 0.75, "the SVG's outline is no truer than the PNG's: {seen:?}");
        } else {
            assert!(svg.1 <= 1 && svg.2 <= 1.0, "{zoom}x: the SVG's edge is soft or off the circle: {seen:?}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A cell of a vector spritesheet is sharp at the size it is shown, not
/// cut down to its share of the capped sheet.** A 64 × 64 sheet of 8-pixel
/// cells (512 pixels in all), each a disc, drawn as a one-cell sprite about
/// 430 pixels across: the whole sheet would have to be drawn well past the
/// cap, so from the sheet the cell would be magnified and its edge a ramp
/// several pixels long. Drawn on its own it is drawn at the size it is shown and its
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
    let (n, side) = (64u32, 8u32);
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

/// **A vector picture nothing draws lets go of the pixels it was drawn at for
/// the screen, and gets them back the moment it is in view again.** One
/// 32-pixel disc sprite drawn at 8x (256 pixels), then the camera looks away
/// for longer than the idle time and IDLE_MIN_FRAMES frames: the picture rests at its authored 32
/// pixels and the GPU holds a sixty-fourth of what it did. Looked at again,
/// it is drawn at 256 once more. With idle seconds 0 it is never let go.
#[cfg(all(test, feature = "editor-ui"))]
#[test]
fn an_svg_nothing_draws_drops_to_its_authored_size_and_comes_back_sharp() {
    use floptle_core::math::{DVec3, Quat};
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle-svgevict-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><circle cx="16" cy="16" r="12" fill="#ffffff"/></svg>"##;
    std::fs::write(dir.join("art/disc.svg"), svg).unwrap();
    ed.project_root = dir.clone();
    ed.project.svg_idle_seconds = Some(0.001);
    let e = ed.world.spawn();
    ed.world.insert(e, floptle_core::transform::Transform::IDENTITY);
    ed.world.insert(e, floptle_core::Matter::Sprite { ppu: 32.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
    ed.world.insert(e, floptle_core::Material { texture: Some("art/disc.svg".into()), unlit: true, ..Default::default() });
    let _ = ed.ensure_texture("art/disc.svg");
    let (w, h) = (128u32, 128u32);
    // 8x: a world unit is 256 screen pixels.
    let cam_at = |x: f64| {
        floptle_render::RenderCamera::new(
            DVec3::new(x, 0.0, 10.0),
            Quat::IDENTITY,
            floptle_render::Projection::of_camera(1.0, true, h as f32 / 256.0, 0.05, 1000.0),
        )
    };
    let pixels = |ed: &crate::Editor| {
        let id = ed.texture_registry["art/disc.svg"];
        ed.raster.as_ref().unwrap().texture_pixels(id).unwrap()[0] as u32
    };
    let frame = |ed: &mut crate::Editor, x: f64| {
        crate::shot::render_frame_pixels(ed, &cam_at(x), None, w, h, u32::MAX, false).expect("device");
    };
    // A frame that draws nothing, without the cost of drawing it: the
    // frame's (empty) draws measured, then the pump that begins the next.
    let empty = |ed: &mut crate::Editor| {
        ed.svg_textures.note_draws(None, Mat4::IDENTITY, [w as f32, h as f32], std::iter::empty());
        ed.pump_svg_textures();
        ed.finish_svg_textures();
    };
    frame(&mut ed, 0.0);
    assert!(pixels(&ed) >= 256, "drawn for 8x: {}", pixels(&ed));
    let big = ed.svg_textures.stats().bytes;
    // Looking away, but not for IDLE_MIN_FRAMES frames yet: kept.
    frame(&mut ed, 1000.0);
    for _ in 0..IDLE_MIN_FRAMES - 3 {
        empty(&mut ed);
    }
    frame(&mut ed, 1000.0);
    assert!(pixels(&ed) >= 256, "let go of too soon");
    // A frame pumping twice (a build's frame and its gather) is one frame.
    for _ in 0..3 {
        ed.pump_svg_textures();
    }
    assert!(pixels(&ed) >= 256, "a second pump in one frame counted as a frame");
    for _ in 0..3 {
        empty(&mut ed);
    }
    frame(&mut ed, 1000.0);
    assert_eq!(pixels(&ed), 32, "rests at its authored size once nothing draws it");
    let s = ed.svg_textures.stats();
    assert!(s.bytes * 16 <= big, "the GPU still holds {} of {big} bytes", s.bytes);
    assert_eq!(s.evictions, 1);
    // The sprite still measures its authored size, whatever its pixels.
    let id = ed.texture_registry["art/disc.svg"];
    assert_eq!(ed.raster.as_ref().unwrap().texture_size(id), Some([32.0, 32.0]));
    // Back in view: sharp again.
    frame(&mut ed, 0.0);
    frame(&mut ed, 0.0);
    assert!(pixels(&ed) >= 256, "not drawn sharp again: {}", pixels(&ed));
    // Never let go with idle seconds 0.
    ed.project.svg_idle_seconds = Some(0.0);
    for _ in 0..IDLE_MIN_FRAMES * 2 {
        empty(&mut ed);
    }
    frame(&mut ed, 1000.0);
    assert!(pixels(&ed) >= 256, "idle seconds 0 let it go");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **Past the memory budget, pictures nothing draws are cut below their
/// authored size, and a picture on screen never is.** Two 512-pixel
/// pictures drawn 1536 pixels wide (so at the 2048 step or above), a budget
/// of 1 MiB, no idle time: the one looked away from is cut to a quarter of
/// its authored size (128) once it has gone undrawn for IDLE_MIN_FRAMES
/// frames, the one in view keeps its size.
#[cfg(all(test, feature = "editor-ui"))]
#[test]
fn past_the_budget_an_unseen_svg_is_cut_and_a_seen_one_is_not() {
    use floptle_core::math::{DVec3, Quat};
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle-svgbudget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512"><rect x="64" y="64" width="384" height="384" fill="#ff8800"/></svg>"##;
    std::fs::write(dir.join("art/a.svg"), svg).unwrap();
    std::fs::write(dir.join("art/b.svg"), svg).unwrap();
    ed.project_root = dir.clone();
    ed.project.svg_idle_seconds = Some(0.0);
    ed.project.svg_budget_mb = Some(1);
    // One world unit is 512 authored pixels; `a` at x 0, `b` at x 2 (far
    // off the 0.06-unit-wide view of either).
    for (x, tex) in [(0.0f64, "art/a.svg"), (2.0, "art/b.svg")] {
        let e = ed.world.spawn();
        ed.world.insert(e, floptle_core::transform::Transform::from_translation(DVec3::new(x, 0.0, 0.0)));
        ed.world.insert(e, floptle_core::Matter::Sprite { ppu: 512.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
        ed.world.insert(e, floptle_core::Material { texture: Some(tex.into()), unlit: true, ..Default::default() });
        let _ = ed.ensure_texture(tex);
    }
    let (w, h) = (128u32, 128u32);
    // A world unit is 1536 screen pixels: each picture is drawn at the
    // step above, 2048.
    let cam_at = |x: f64| {
        floptle_render::RenderCamera::new(
            DVec3::new(x, 0.0, 10.0),
            Quat::IDENTITY,
            floptle_render::Projection::of_camera(1.0, true, h as f32 / 1536.0, 0.05, 1000.0),
        )
    };
    let pixels = |ed: &crate::Editor, tex: &str| {
        let id = ed.texture_registry[tex];
        ed.raster.as_ref().unwrap().texture_pixels(id).unwrap()[0] as u32
    };
    let frame = |ed: &mut crate::Editor, x: f64| {
        crate::shot::render_frame_pixels(ed, &cam_at(x), None, w, h, u32::MAX, false).expect("device");
    };
    frame(&mut ed, 0.0);
    // The step it is drawn at: 2048, or the next when the target is drawn
    // finer than its size.
    let top = pixels(&ed, "art/a.svg");
    assert!(top >= 2048, "drawn for the screen: {top}");
    frame(&mut ed, 2.0);
    assert_eq!(pixels(&ed, "art/b.svg"), top);
    // `b` stays in view by being measured just under that step each frame,
    // without the cost of drawing it.
    let b_only = |ed: &mut crate::Editor| {
        let id = ed.texture_registry["art/b.svg"];
        ed.svg_textures.note_draws(None, Mat4::IDENTITY, [w as f32, h as f32], std::iter::empty());
        ed.svg_textures.note_scale(id, top as f32 * 0.9 / 512.0);
        ed.pump_svg_textures();
        ed.finish_svg_textures();
    };
    // Undrawn for fewer than IDLE_MIN_FRAMES frames: not cut yet.
    for _ in 0..IDLE_MIN_FRAMES - 4 {
        b_only(&mut ed);
    }
    assert_eq!(pixels(&ed, "art/a.svg"), top, "cut the moment it left the screen");
    for _ in 0..8 {
        b_only(&mut ed);
    }
    frame(&mut ed, 2.0);
    assert_eq!(pixels(&ed, "art/a.svg"), 128, "the picture nothing draws is cut to its floor");
    assert_eq!(pixels(&ed, "art/b.svg"), top, "the picture on screen was cut");
    // No budget: nothing more is cut.
    ed.project.svg_budget_mb = Some(0);
    frame(&mut ed, 0.0);
    frame(&mut ed, 0.0);
    for _ in 0..4 {
        frame(&mut ed, 0.0);
    }
    assert_eq!(pixels(&ed, "art/b.svg"), top, "cut with no budget");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **An SVG saved again while the game runs is redrawn in the running game,
/// sharp.** Ty's loop: click a thing, edit its SVG in any editor, save, and
/// see it change in the game at once. A red disc drawn at 8x in Play; the
/// file is rewritten blue; the next texture poll (the editor's, which a game
/// run from it shares) drops the old upload, and the next frame draws the
/// blue disc at 8x again, not at its authored size. The old texture's pixels
/// are let go of rather than kept for nothing.
#[cfg(all(test, feature = "editor-ui"))]
#[test]
fn an_svg_saved_while_playing_is_redrawn_live_and_sharp() {
    use floptle_core::math::{DVec3, Quat};
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle-svglive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();
    let disc = |c: &str| format!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><circle cx="16" cy="16" r="12" fill="{c}"/></svg>"##);
    let file = dir.join("art/disc.svg");
    std::fs::write(&file, disc("#ff0000")).unwrap();
    ed.project_root = dir.clone();
    let e = ed.world.spawn();
    ed.world.insert(e, floptle_core::transform::Transform::IDENTITY);
    ed.world.insert(e, floptle_core::Matter::Sprite { ppu: 32.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
    ed.world.insert(e, floptle_core::Material { texture: Some("art/disc.svg".into()), unlit: true, ..Default::default() });
    let _ = ed.ensure_texture("art/disc.svg");
    ed.toggle_play();
    assert!(ed.playing, "in Play");
    let (w, h) = (128u32, 128u32);
    let cam = floptle_render::RenderCamera::new(
        DVec3::new(0.0, 0.0, 10.0),
        Quat::IDENTITY,
        floptle_render::Projection::of_camera(1.0, true, h as f32 / 256.0, 0.05, 1000.0),
    );
    let middle = |ed: &mut crate::Editor| -> [u8; 4] {
        let px = crate::shot::render_frame_pixels(ed, &cam, None, w, h, u32::MAX, false).expect("device");
        let i = (((h / 2) * w + w / 2) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    };
    let red = middle(&mut ed);
    assert!(red[0] > 200 && red[2] < 60, "red first: {red:?}");
    let old = ed.texture_registry["art/disc.svg"];
    let sharp = ed.raster.as_ref().unwrap().texture_pixels(old).unwrap()[0];
    assert!(sharp >= 256.0, "drawn for 8x: {sharp}");
    // Saved blue from another editor.
    ed.poll_texture_hot_reload();
    std::fs::write(&file, disc("#0000ff")).unwrap();
    ed.texture_mtime.insert("art/disc.svg".into(), std::time::SystemTime::UNIX_EPOCH);
    ed.texture_poll_at = None;
    ed.poll_texture_hot_reload();
    let _ = middle(&mut ed);
    let blue = middle(&mut ed);
    assert!(blue[2] > 200 && blue[0] < 60, "the saved colour is in the running game: {blue:?}");
    let new = ed.texture_registry["art/disc.svg"];
    assert_ne!(new, old, "loaded afresh");
    let px = ed.raster.as_ref().unwrap().texture_pixels(new).unwrap()[0];
    assert!(px >= 256.0, "drawn sharp again after the reload, not at its authored size: {px}");
    assert!(ed.raster.as_ref().unwrap().texture_bytes_of(old) <= 64, "the old pixels are kept for nothing");
    assert!(ed.playing, "still in Play");
    let _ = std::fs::remove_dir_all(&dir);
}
