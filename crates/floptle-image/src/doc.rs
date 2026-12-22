//! The document model: an [`Image`] is a stack of [`Layer`]s over a canvas size,
//! plus a mode, a frame count and an optional palette.
//!
//! **Mode is a preference, not a fork.** Pixel / Painterly / Vector set tool
//! defaults — anti-aliasing, snapping, the export sampler — and nothing
//! structural. Any document can hold any mix of layer kinds (proposal §7), which
//! is the whole reason this is one editor instead of three.
//!
//! **Layers are canvas-aligned, with an offset.** Moving a layer changes
//! `offset` rather than rewriting pixels, so dragging a sprite half off the
//! canvas and back loses nothing.

use serde::{Deserialize, Serialize};

use crate::adjust::Adjustment;
use crate::effect::Effect;
use crate::palette::Palette;
use crate::select::Mask;
use crate::tiles::TileGrid;
use crate::shape_cache::LayerRaster;
use crate::vector::{Affine, VPath};
use crate::{Blend, Rect};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Mode {
    /// Crisp: no anti-aliasing, integer zoom, nearest export sampling.
    #[default]
    Pixel,
    /// Soft: anti-aliased brushes, continuous zoom, mipmapped export.
    Painterly,
    /// Shapes first: anti-aliased, continuous zoom, vector tools to hand.
    Vector,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Pixel, Mode::Painterly, Mode::Vector];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Pixel => "Pixel",
            Mode::Painterly => "Painterly",
            Mode::Vector => "Vector",
        }
    }

    /// Whether drawing anti-aliases by default in this mode.
    pub fn antialias(self) -> bool {
        !matches!(self, Mode::Pixel)
    }
}

/// What a layer actually holds.
#[derive(Clone, Debug)]
pub enum LayerKind {
    /// Pixels — one [`TileGrid`] per animation frame (a single grid = a static
    /// layer shown on every frame).
    Raster { frames: Vec<TileGrid> },
    /// Resolution-independent shapes, rasterized at composite and at export.
    Vector { paths: Vec<VPath> },
    /// A colour operation over everything beneath it in the stack.
    Adjust(Adjustment),
}

impl LayerKind {
    pub fn is_raster(&self) -> bool {
        matches!(self, LayerKind::Raster { .. })
    }
    pub fn is_vector(&self) -> bool {
        matches!(self, LayerKind::Vector { .. })
    }
    pub fn is_adjust(&self) -> bool {
        matches!(self, LayerKind::Adjust(_))
    }
    pub fn glyph(&self) -> &'static str {
        match self {
            LayerKind::Raster { .. } => "▣",
            LayerKind::Vector { .. } => "◆",
            LayerKind::Adjust(_) => "◑",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Layer {
    pub name: String,
    pub kind: LayerKind,
    pub blend: Blend,
    /// 0..1.
    pub opacity: f32,
    pub visible: bool,
    /// Refuses edits (the "don't paint on the line art" switch).
    pub locked: bool,
    /// Clip to the alpha of the first non-clipping layer below.
    pub clip_below: bool,
    /// Per-layer 8-bit mask, painted like any other surface.
    pub mask: Option<Mask>,
    pub mask_enabled: bool,
    pub effects: Vec<Effect>,
    /// Canvas-space position of the layer's own (0, 0).
    pub offset: (i32, i32),
    /// The SVG this layer was read from, kept as the file wrote it: a part
    /// of an imported `.svg` the editor cannot carry as shapes (a mask, a
    /// filter, a pattern, text, an embedded picture…). The layer shows it as
    /// pixels, and saving writes it back as it was for as long as those
    /// pixels are the ones it was read as.
    pub svg: Option<RawSvg>,
}

/// A part of an SVG kept as written (see [`Layer::svg`]).
#[derive(Clone, Debug, PartialEq)]
pub struct RawSvg {
    /// The element and everything in it, wrapped in what it sat inside
    /// (groups, the root's viewBox) so it lands where it was.
    pub xml: String,
    /// [`pixel_stamp`] of the layer's pixels when it was read. Pixels that
    /// no longer match were painted on, and saving writes them instead.
    pub stamp: u64,
}

/// A stamp of a pixel grid's contents: equal grids have equal stamps.
pub fn pixel_stamp(g: &TileGrid) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (g.width(), g.height()).hash(&mut h);
    g.to_rgba().hash(&mut h);
    h.finish()
}

impl Layer {
    /// Everything but the pixels, the shapes and the mask: a layer to fill in.
    fn clone_header(&self) -> Layer {
        Layer {
            name: self.name.clone(),
            kind: LayerKind::Vector { paths: Vec::new() },
            blend: self.blend,
            opacity: self.opacity,
            visible: self.visible,
            locked: self.locked,
            clip_below: self.clip_below,
            mask: None,
            mask_enabled: self.mask_enabled,
            effects: self.effects.clone(),
            offset: self.offset,
            svg: None,
        }
    }

    pub fn raster(name: impl Into<String>, w: u32, h: u32) -> Self {
        Layer {
            name: name.into(),
            kind: LayerKind::Raster { frames: vec![TileGrid::new(w, h)] },
            blend: Blend::Mix,
            opacity: 1.0,
            visible: true,
            locked: false,
            clip_below: false,
            mask: None,
            mask_enabled: true,
            effects: Vec::new(),
            offset: (0, 0),
            svg: None,
        }
    }

    pub fn vector(name: impl Into<String>) -> Self {
        Layer { kind: LayerKind::Vector { paths: Vec::new() }, ..Layer::raster(name, 1, 1) }
    }

    pub fn adjust(a: Adjustment) -> Self {
        Layer { name: a.label().to_string(), kind: LayerKind::Adjust(a), ..Layer::raster("", 1, 1) }
    }

    /// The pixel grid for `frame` (static layers ignore the index).
    pub fn grid(&self, frame: usize) -> Option<&TileGrid> {
        match &self.kind {
            LayerKind::Raster { frames } => frames.get(frame.min(frames.len().saturating_sub(1))),
            _ => None,
        }
    }

    pub fn grid_mut(&mut self, frame: usize) -> Option<&mut TileGrid> {
        match &mut self.kind {
            LayerKind::Raster { frames } => {
                let i = frame.min(frames.len().saturating_sub(1));
                frames.get_mut(i)
            }
            _ => None,
        }
    }

    /// True when this layer draws its own pixels on `frame` rather than sharing
    /// one grid across all of them.
    pub fn is_animated(&self) -> bool {
        matches!(&self.kind, LayerKind::Raster { frames } if frames.len() > 1)
    }

    /// Effects can reach this far outside the layer's own pixels.
    pub fn effect_margin(&self) -> u32 {
        self.effects.iter().map(|e| e.margin()).max().unwrap_or(0)
    }

    /// Render this layer's own pixels for `rect` (canvas space) into a fresh
    /// buffer. Adjustment layers render nothing. `slot` is the layer's place
    /// in the stack, which is how `vcache` keeps one layer's shapes apart
    /// from another's.
    pub fn render_rect(
        &self,
        rect: Rect,
        frame: usize,
        canvas: (u32, u32),
        aa: bool,
        vcache: &mut VectorCache,
        slot: usize,
    ) -> Vec<u8> {
        let mut out = vec![0u8; rect.w as usize * rect.h as usize * 4];
        match &self.kind {
            LayerKind::Raster { .. } => {
                if let Some(g) = self.grid(frame) {
                    let local = Rect::new(rect.x - self.offset.0, rect.y - self.offset.1, rect.w, rect.h);
                    out = g.read_rect(local);
                }
            }
            LayerKind::Vector { paths } => {
                let (full, off) = vcache.pixels(slot, paths, self.offset, canvas.0, canvas.1, aa);
                // Crop the cached full-canvas render (plus the layer offset).
                for y in 0..rect.h as i32 {
                    let sy = rect.y + y - off.1;
                    if sy < 0 || sy >= canvas.1 as i32 {
                        continue;
                    }
                    // The run of this row that lands on the cached canvas.
                    let x0 = (off.0 - rect.x).max(0);
                    let x1 = (canvas.0 as i32 + off.0 - rect.x).min(rect.w as i32);
                    if x0 >= x1 {
                        continue;
                    }
                    let so = (sy as usize * canvas.0 as usize + (rect.x + x0 - off.0) as usize) * 4;
                    let o = (y as usize * rect.w as usize + x0 as usize) * 4;
                    let n = (x1 - x0) as usize * 4;
                    out[o..o + n].copy_from_slice(&full[so..so + n]);
                }
            }
            LayerKind::Adjust(_) => {}
        }
        out
    }
}

/// One cached render: the paths it came from, the anti-alias flag and canvas
/// size it was rendered for, and the pixels.
type VectorEntry = (Vec<VPath>, bool, u32, u32, std::sync::Arc<Vec<u8>>);

/// Renders of vector layers, kept between composites.
///
/// Two ways of keeping them. The default keeps whole-canvas renders keyed by
/// the paths themselves: right for a one-off composite (an export, a
/// thumbnail). [`VectorCache::incremental`] keeps every shape of every layer
/// as a tile of its own ([`LayerRaster`]), so an edit redraws the shapes it
/// touched and nothing else: what the canvas wants while you work.
///
/// Either way, an entry is matched by comparing the shapes rather than by a
/// revision counter, which cannot go stale when some new edit path forgets to
/// bump it.
#[derive(Default)]
pub struct VectorCache {
    entries: Vec<VectorEntry>,
    /// One per layer slot, when incremental.
    layers: Option<Vec<LayerRaster>>,
    /// Canvas → target, when the target is a view of the canvas rather than
    /// the canvas itself (see [`ViewRender`]). Layer offsets are drawn into
    /// the shapes then, instead of being cropped out afterwards.
    view: Option<Affine>,
}

impl VectorCache {
    /// A cache that keeps each shape's pixels and redraws only what changed.
    pub fn incremental() -> Self {
        VectorCache { layers: Some(Vec::new()), ..Default::default() }
    }

    /// The full-target pixels of the vector layer at `slot`, and the offset
    /// still to apply when cropping them (the layer's own offset, or none
    /// when it is already drawn in).
    pub fn pixels(
        &mut self,
        slot: usize,
        paths: &[VPath],
        offset: (i32, i32),
        w: u32,
        h: u32,
        aa: bool,
    ) -> (&[u8], (i32, i32)) {
        if let Some(layers) = self.layers.as_mut() {
            if layers.len() <= slot {
                layers.resize_with(slot + 1, LayerRaster::default);
            }
            let (m, off) = match self.view {
                Some(v) => (v.then_after(&Affine::translate(offset.0 as f32, offset.1 as f32)), (0, 0)),
                None => (Affine::IDENTITY, offset),
            };
            layers[slot].update(paths, m, w, h, aa);
            return (layers[slot].pixels(), off);
        }
        let i = match self.entries.iter().position(|(p, a, cw, ch, _)| p == paths && *a == aa && *cw == w && *ch == h) {
            Some(i) => i,
            None => {
                let buf = std::sync::Arc::new(crate::vector::render(paths, w, h, aa));
                self.entries.push((paths.to_vec(), aa, w, h, buf));
                // A handful of vector layers is the realistic case; keep the newest few.
                if self.entries.len() > 8 {
                    self.entries.remove(0);
                }
                self.entries.len() - 1
            }
        };
        (&self.entries[i].4[..], offset)
    }

    /// Bring every visible vector layer of `img` up to date and say which
    /// part of the target changed: the rect to composite again. Only an
    /// incremental cache can tell; the default says everything.
    pub fn refresh(&mut self, img: &Image, w: u32, h: u32) -> Rect {
        if self.layers.is_none() {
            return Rect::size(w, h);
        }
        let aa = img.mode.antialias();
        let view = self.view;
        let layers = self.layers.as_mut().expect("incremental");
        if layers.len() < img.layers.len() {
            layers.resize_with(img.layers.len(), LayerRaster::default);
        }
        layers.truncate(img.layers.len());
        let mut dirty = Rect::EMPTY;
        for (slot, l) in img.layers.iter().enumerate() {
            let LayerKind::Vector { paths } = &l.kind else { continue };
            if !l.visible {
                continue;
            }
            let (m, off) = match view {
                Some(v) => (v.then_after(&Affine::translate(l.offset.0 as f32, l.offset.1 as f32)), (0, 0)),
                None => (Affine::IDENTITY, l.offset),
            };
            let d = layers[slot].update(paths, m, w, h, aa);
            if !d.is_empty() {
                dirty = dirty.union(Rect::new(d.x + off.0, d.y + off.1, d.w, d.h));
            }
        }
        // A layer's effects reach past its own pixels.
        let margin = img.layers.iter().map(|l| l.effect_margin()).max().unwrap_or(0) as i32;
        dirty.expand(margin)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        if let Some(l) = self.layers.as_mut() {
            l.clear();
        }
    }
}

/// What a layer looks like in the stack apart from its contents: when any of
/// it changes, a view of the document is drawn again from scratch.
#[derive(Clone, PartialEq)]
struct LayerLook {
    visible: bool,
    opacity: f32,
    blend: Blend,
    clip_below: bool,
    effects: Vec<Effect>,
    offset: (i32, i32),
    vector: bool,
}

/// A region of the document drawn at a size of its own: what the canvas shows
/// of a vector document zoomed in, every shape drawn again at the screen's
/// resolution. Kept between frames, so after an edit only the shapes that
/// changed are drawn and only the pixels they cross are composited.
///
/// A document with a visible pixel layer, a layer mask or an adjustment that
/// needs the whole canvas is drawn whole every time, through
/// [`Image::view_of`]; those are rare in vector work, and each would need a
/// resampled copy of its own kept in step.
#[derive(Default)]
pub struct ViewRender {
    cache: VectorCache,
    key: Option<(Rect, u32, u32)>,
    looks: Vec<LayerLook>,
    buf: Vec<u8>,
}

impl ViewRender {
    /// The view's pixels (straight RGBA, `w`×`h`) and the part of them that
    /// changed since the last call.
    pub fn render(&mut self, img: &Image, frame: usize, region: Rect, w: u32, h: u32) -> (&[u8], Rect) {
        let (w, h) = (w.max(1), h.max(1));
        let all = Rect::size(w, h);
        let simple = !crate::composite::needs_full_canvas(img)
            && img.layers.iter().all(|l| !l.visible || ((l.kind.is_vector() || l.kind.is_adjust()) && !(l.mask_enabled && l.mask.is_some())));
        if !simple {
            self.key = None;
            self.buf = crate::composite::flatten(&img.view_of(frame, region, w, h), 0);
            return (&self.buf, all);
        }
        let (rw, rh) = (region.w.max(1), region.h.max(1));
        let view = Affine::scaling(w as f32 / rw as f32, h as f32 / rh as f32)
            .then_after(&Affine::translate(-region.x as f32, -region.y as f32));
        let looks: Vec<LayerLook> = img
            .layers
            .iter()
            .map(|l| LayerLook {
                visible: l.visible,
                opacity: l.opacity,
                blend: l.blend,
                clip_below: l.clip_below,
                effects: l.effects.clone(),
                offset: l.offset,
                vector: l.kind.is_vector(),
            })
            .collect();
        let fresh = self.key == Some((region, w, h)) && self.looks == looks && self.cache.layers.is_some();
        if !fresh {
            self.cache = VectorCache { view: Some(view), ..VectorCache::incremental() };
            self.key = Some((region, w, h));
            self.looks = looks;
            self.buf = vec![0u8; w as usize * h as usize * 4];
        }
        let dirty = if fresh { self.cache.refresh(img, w, h).intersect(all) } else { all };
        if !dirty.is_empty() {
            let px = crate::composite::composite_in(img, frame, dirty, (w, h), &mut self.cache);
            for y in 0..dirty.h as usize {
                let o = ((dirty.y as usize + y) * w as usize + dirty.x as usize) * 4;
                let n = dirty.w as usize * 4;
                self.buf[o..o + n].copy_from_slice(&px[y * n..y * n + n]);
            }
        }
        (&self.buf, dirty)
    }
}

#[derive(Clone, Debug)]
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub mode: Mode,
    /// Bottom-first.
    pub layers: Vec<Layer>,
    pub active: usize,
    /// Animation frame count (1 = a still image).
    pub frames: usize,
    pub fps: f32,
    /// The document's palette, embedded so a `.flimg` is self-contained.
    pub palette: Option<Palette>,
    /// Every colour placed snaps to the palette.
    pub palette_lock: bool,
    /// The live selection — clips every operation while set.
    pub selection: Option<Mask>,
    /// Editing wraps at the canvas edges (tiling mode).
    pub tiling: bool,
    /// The uniform cell grid this image is cut into, if it is a sheet —
    /// `(cols, rows)`, the one layout the engine can address.
    ///
    /// A property of the image and not of the view, because it is a fact about
    /// the art: a 16x16 tileset is 16x16 whoever opens it. Kept here so the
    /// grid you drew against is the grid you get back, and so a material and a
    /// tileset can be told the numbers rather than have them re-typed (and
    /// mistyped) in three places. `None` = an ordinary image, no cell grid.
    pub sheet: Option<(u32, u32)>,
    /// How long each frame shows, in frame slots at `fps`: `2.0` is a frame
    /// held twice as long. Empty means every frame is one slot; otherwise
    /// there is one per frame, kept in step by every frame operation.
    pub holds: Vec<f32>,
    /// Named runs of frames — the animations in this sheet. A sheet export
    /// writes one sprite animation per tag.
    pub tags: Vec<AnimTag>,
    /// What an imported SVG defined for the parts of it kept as written
    /// ([`Layer::svg`]): its `<defs>`, `<style>` and the gradients, masks,
    /// filters and patterns they use, as the file wrote them. Written into
    /// the SVG saved, so those parts draw as they did. Empty for anything
    /// else.
    pub svg_defs: String,
}

/// A named run of frames, `from` to `to` inclusive.
#[derive(Clone, Debug, PartialEq)]
pub struct AnimTag {
    pub name: String,
    pub from: usize,
    pub to: usize,
    /// 0 forward, 1 reverse, 2 ping-pong, 3 ping-pong reversed — Aseprite's
    /// numbering, so a tag means the same in both.
    pub direction: u8,
}

impl Image {
    /// A new document with one empty raster layer.
    pub fn new(w: u32, h: u32, mode: Mode) -> Self {
        let (w, h) = (w.clamp(1, 16384), h.clamp(1, 16384));
        Image {
            w,
            h,
            mode,
            layers: vec![Layer::raster("Layer 1", w, h)],
            active: 0,
            frames: 1,
            fps: 12.0,
            palette: None,
            palette_lock: false,
            selection: None,
            tiling: false,
            sheet: None,
            holds: Vec::new(),
            tags: Vec::new(),
            svg_defs: String::new(),
        }
    }

    /// How many slots frame `f` shows for.
    pub fn hold(&self, f: usize) -> f32 {
        self.holds.get(f).copied().filter(|h| h.is_finite() && *h > 0.0).unwrap_or(1.0)
    }

    /// Set how many slots frame `f` shows for.
    pub fn set_hold(&mut self, f: usize, hold: f32) {
        if f >= self.frames {
            return;
        }
        if self.holds.len() != self.frames {
            self.holds = vec![1.0; self.frames];
        }
        self.holds[f] = if hold.is_finite() { hold.clamp(0.1, 100.0) } else { 1.0 };
        if self.holds.iter().all(|h| *h == 1.0) {
            self.holds.clear();
        }
    }

    /// The pixel size of one cell, when this image is a sheet. `None` when it is
    /// not one, or when the grid does not divide the canvas evenly — a cell that
    /// is 10.6 px wide is a mistake to draw against, not a number to round.
    pub fn cell_size(&self) -> Option<(u32, u32)> {
        let (c, r) = self.sheet?;
        (c > 0 && r > 0 && self.w.is_multiple_of(c) && self.h.is_multiple_of(r))
            .then(|| (self.w / c, self.h / r))
    }

    /// Wrap a flat RGBA8 image (an opened PNG) as a one-layer document.
    pub fn from_rgba(w: u32, h: u32, px: &[u8], mode: Mode) -> Self {
        let mut img = Image::new(w, h, mode);
        if let Some(g) = img.layers[0].grid_mut(0) {
            *g = TileGrid::from_rgba(w, h, px);
        }
        img.layers[0].name = "Background".into();
        img
    }

    pub fn bounds(&self) -> Rect {
        Rect::size(self.w, self.h)
    }

    pub fn active_layer(&self) -> Option<&Layer> {
        self.layers.get(self.active)
    }

    pub fn active_layer_mut(&mut self) -> Option<&mut Layer> {
        let i = self.active;
        self.layers.get_mut(i)
    }

    /// The active layer's pixel grid for `frame`, if it's a raster layer and not
    /// locked. This is the one door every pixel edit goes through.
    pub fn paint_target(&mut self, frame: usize) -> Option<(&mut TileGrid, (i32, i32))> {
        let i = self.active;
        let layer = self.layers.get_mut(i)?;
        if layer.locked || !layer.visible {
            return None;
        }
        let off = layer.offset;
        layer.grid_mut(frame).map(|g| (g, off))
    }

    // --- layer stack ops --------------------------------------------------

    /// Insert `layer` above the active one and select it. Returns its index.
    pub fn add_layer(&mut self, layer: Layer) -> usize {
        let at = (self.active + 1).min(self.layers.len());
        self.layers.insert(at, layer);
        self.active = at;
        at
    }

    pub fn add_raster_layer(&mut self) -> usize {
        let n = self.next_layer_name();
        let (w, h, frames) = (self.w, self.h, self.frames);
        let mut l = Layer::raster(n, w, h);
        // Match the document's frame count so painting on frame 3 doesn't
        // silently land on frame 0.
        if frames > 1
            && let LayerKind::Raster { frames: f } = &mut l.kind
        {
            *f = (0..frames).map(|_| TileGrid::new(w, h)).collect();
        }
        self.add_layer(l)
    }

    fn next_layer_name(&self) -> String {
        let mut n = self.layers.len() + 1;
        loop {
            let name = format!("Layer {n}");
            if !self.layers.iter().any(|l| l.name == name) {
                return name;
            }
            n += 1;
        }
    }

    pub fn delete_layer(&mut self, i: usize) {
        if self.layers.len() <= 1 || i >= self.layers.len() {
            return;
        }
        self.layers.remove(i);
        self.active = self.active.min(self.layers.len() - 1);
    }

    pub fn duplicate_layer(&mut self, i: usize) {
        let Some(l) = self.layers.get(i).cloned() else { return };
        let mut copy = l;
        copy.name = format!("{} copy", copy.name);
        self.layers.insert(i + 1, copy);
        self.active = i + 1;
    }

    /// Move a layer one slot up (`+1`) or down (`-1`) the stack.
    pub fn move_layer(&mut self, i: usize, delta: i32) {
        let j = i as i32 + delta;
        if i >= self.layers.len() || j < 0 || j as usize >= self.layers.len() {
            return;
        }
        self.layers.swap(i, j as usize);
        if self.active == i {
            self.active = j as usize;
        } else if self.active == j as usize {
            self.active = i;
        }
    }

    /// Merge layer `i` down into `i-1`, rasterizing whatever it was.
    pub fn merge_down(&mut self, i: usize, frame: usize) {
        if i == 0 || i >= self.layers.len() {
            return;
        }
        // Composite exactly these two layers, then replace the lower one with the
        // result — so blend modes, opacity, masks and effects all bake correctly.
        let mut pair = self.clone();
        pair.layers = vec![self.layers[i - 1].clone(), self.layers[i].clone()];
        pair.active = 0;
        pair.selection = None;
        let flat = crate::composite::flatten(&pair, frame);
        let mut merged = Layer::raster(self.layers[i - 1].name.clone(), self.w, self.h);
        if let Some(g) = merged.grid_mut(0) {
            *g = TileGrid::from_rgba(self.w, self.h, &flat);
        }
        self.layers[i - 1] = merged;
        self.layers.remove(i);
        self.active = (i - 1).min(self.layers.len() - 1);
    }

    /// Collapse the whole stack to one raster layer — **per frame**, so
    /// flattening an animation doesn't quietly throw away every frame but the
    /// one you happened to be looking at.
    pub fn flatten_all(&mut self, _frame: usize) {
        let grids: Vec<TileGrid> = (0..self.frames.max(1))
            .map(|f| {
                let flat = crate::composite::flatten(self, f);
                TileGrid::from_rgba(self.w, self.h, &flat)
            })
            .collect();
        let mut l = Layer::raster("Flattened", self.w, self.h);
        l.kind = LayerKind::Raster { frames: grids };
        self.layers = vec![l];
        self.active = 0;
    }

    // --- canvas ops -------------------------------------------------------

    /// Resize the canvas without resampling (crop / extend), anchoring existing
    /// content at (`dx`, `dy`).
    pub fn resize_canvas(&mut self, w: u32, h: u32, dx: i32, dy: i32) {
        let (w, h) = (w.clamp(1, 16384), h.clamp(1, 16384));
        for l in &mut self.layers {
            match &mut l.kind {
                LayerKind::Raster { frames } => {
                    for g in frames.iter_mut() {
                        *g = g.recanvased(w, h, dx + l.offset.0, dy + l.offset.1);
                    }
                    l.offset = (0, 0);
                }
                LayerKind::Vector { paths } => {
                    for p in paths.iter_mut() {
                        p.translate(dx as f32, dy as f32);
                    }
                }
                LayerKind::Adjust(_) => {}
            }
            if let Some(m) = &l.mask {
                l.mask = Some(m.recanvased(w, h, dx, dy));
            }
        }
        if let Some(s) = &self.selection {
            self.selection = Some(s.recanvased(w, h, dx, dy));
        }
        self.w = w;
        self.h = h;
    }

    /// Move each vector layer's offset into its shapes, leaving the offset at
    /// zero. A vector layer moved by the Move tool used to keep the move as an
    /// offset that the picture honoured and the node handles did not, so the
    /// handles sat away from the shape they edit.
    pub fn fold_vector_offsets(&mut self) {
        for l in &mut self.layers {
            if let LayerKind::Vector { paths } = &mut l.kind
                && l.offset != (0, 0)
            {
                for p in paths.iter_mut() {
                    p.translate(l.offset.0 as f32, l.offset.1 as f32);
                }
                l.offset = (0, 0);
            }
        }
    }

    /// `region` of the document as a document of its own, `w`×`h` pixels:
    /// what the canvas shows of a vector document zoomed in. Every shape is
    /// drawn again at the new size (sharp, not magnified); pixel layers and
    /// masks are resampled smoothly, and only `frame` is kept. The selection
    /// is left out.
    pub fn view_of(&self, frame: usize, region: Rect, w: u32, h: u32) -> Image {
        use crate::vector::Affine;
        let (w, h) = (w.max(1), h.max(1));
        let (rw, rh) = (region.w.max(1), region.h.max(1));
        let (sx, sy) = (w as f32 / rw as f32, h as f32 / rh as f32);
        let to_view = Affine::scaling(sx, sy).then_after(&Affine::translate(-region.x as f32, -region.y as f32));
        let mut out = Image { w, h, selection: None, layers: Vec::with_capacity(self.layers.len()), ..self.clone_empty() };
        for l in &self.layers {
            let mut v = Layer { kind: LayerKind::Vector { paths: Vec::new() }, mask: None, ..l.clone_header() };
            v.kind = match &l.kind {
                LayerKind::Raster { .. } => {
                    let Some(g) = l.grid(frame) else { continue };
                    let local = Rect::new(region.x - l.offset.0, region.y - l.offset.1, rw, rh);
                    let px = crate::transform::resample(&g.read_rect(local), rw, rh, w, h, false);
                    LayerKind::Raster { frames: vec![TileGrid::from_rgba(w, h, &px)] }
                }
                LayerKind::Vector { paths } => {
                    let m = to_view.then_after(&Affine::translate(l.offset.0 as f32, l.offset.1 as f32));
                    LayerKind::Vector {
                        paths: paths
                            .iter()
                            .map(|p| {
                                let mut p = p.clone();
                                p.transform(&m);
                                p
                            })
                            .collect(),
                    }
                }
                LayerKind::Adjust(a) => LayerKind::Adjust(a.clone()),
            };
            v.offset = (0, 0);
            if let Some(m) = &l.mask {
                // Masks are canvas-sized: crop the region, resample as grey.
                let mut grey = vec![0u8; rw as usize * rh as usize * 4];
                for y in 0..rh as i32 {
                    for x in 0..rw as i32 {
                        let (mx, my) = (region.x + x, region.y + y);
                        let k = if mx >= 0 && my >= 0 && (mx as u32) < m.w && (my as u32) < m.h {
                            m.data[my as usize * m.w as usize + mx as usize]
                        } else {
                            0
                        };
                        let o = (y as usize * rw as usize + x as usize) * 4;
                        grey[o..o + 4].copy_from_slice(&[k, k, k, 255]);
                    }
                }
                let big = crate::transform::resample(&grey, rw, rh, w, h, false);
                v.mask = Some(Mask { w, h, data: big.as_chunks::<4>().0.iter().map(|c| c[0]).collect() });
            }
            out.layers.push(v);
        }
        out.active = self.active.min(out.layers.len().saturating_sub(1));
        out.frames = 1;
        out
    }

    /// Every field but the layers and the selection: a template for a document
    /// built from this one.
    fn clone_empty(&self) -> Image {
        Image {
            w: self.w,
            h: self.h,
            mode: self.mode,
            layers: Vec::new(),
            active: 0,
            frames: self.frames,
            fps: self.fps,
            palette: self.palette.clone(),
            palette_lock: self.palette_lock,
            selection: None,
            tiling: false,
            sheet: None,
            holds: Vec::new(),
            tags: Vec::new(),
            svg_defs: String::new(),
        }
    }

    /// Resample every layer to a new pixel size. `nearest` keeps pixel art crisp.
    pub fn scale_to(&mut self, w: u32, h: u32, nearest: bool) {
        let (w, h) = (w.clamp(1, 16384), h.clamp(1, 16384));
        let (sx, sy) = (w as f32 / self.w as f32, h as f32 / self.h as f32);
        for l in &mut self.layers {
            match &mut l.kind {
                LayerKind::Raster { frames } => {
                    for g in frames.iter_mut() {
                        let src = g.to_rgba();
                        let out = crate::transform::resample(
                            &src,
                            g.width(),
                            g.height(),
                            w,
                            h,
                            nearest,
                        );
                        *g = TileGrid::from_rgba(w, h, &out);
                    }
                    l.offset = ((l.offset.0 as f32 * sx) as i32, (l.offset.1 as f32 * sy) as i32);
                }
                LayerKind::Vector { paths } => {
                    // Through the one transform, so gradients and compound
                    // rings scale with the shape (they used to stay put), and
                    // the layer's offset is folded in at the new scale.
                    let m = crate::vector::Affine::scaling(sx, sy)
                        .then_after(&crate::vector::Affine::translate(l.offset.0 as f32, l.offset.1 as f32));
                    for p in paths.iter_mut() {
                        p.transform(&m);
                    }
                    l.offset = (0, 0);
                }
                LayerKind::Adjust(_) => {}
            }
            l.mask = None; // a resampled mask is rarely what anyone wanted
        }
        self.selection = None;
        self.w = w;
        self.h = h;
    }

    /// Mirror the whole document — every layer, every frame, every mask, the
    /// selection and any vector paths.
    ///
    /// This lives in the kernel rather than in the tab because the tab's version
    /// only knew about raster pixels: flipping an image silently threw away its
    /// layer masks, and a mask you didn't know you'd lost is the worst kind.
    pub fn flip(&mut self, horizontal: bool) {
        let (cw, ch) = (self.w, self.h);
        for l in &mut self.layers {
            let off = l.offset;
            match &mut l.kind {
                LayerKind::Raster { frames } => {
                    for g in frames.iter_mut() {
                        let (gw, gh) = (g.width(), g.height());
                        let mut buf = g.to_rgba();
                        if horizontal {
                            crate::transform::flip_h(&mut buf, gw, gh);
                        } else {
                            crate::transform::flip_v(&mut buf, gw, gh);
                        }
                        *g = TileGrid::from_rgba(gw, gh, &buf);
                    }
                    // An offset layer has to move to the other side too, or its
                    // content flips inside a box that didn't.
                    let (gw, gh) = frames
                        .first()
                        .map(|g| (g.width() as i32, g.height() as i32))
                        .unwrap_or((cw as i32, ch as i32));
                    l.offset = if horizontal {
                        (cw as i32 - (off.0 + gw), off.1)
                    } else {
                        (off.0, ch as i32 - (off.1 + gh))
                    };
                }
                LayerKind::Vector { paths } => {
                    for p in paths.iter_mut() {
                        for n in &mut p.nodes {
                            if horizontal {
                                n.p[0] = cw as f32 - n.p[0];
                                n.h_in[0] = -n.h_in[0];
                                n.h_out[0] = -n.h_out[0];
                            } else {
                                n.p[1] = ch as f32 - n.p[1];
                                n.h_in[1] = -n.h_in[1];
                                n.h_out[1] = -n.h_out[1];
                            }
                        }
                    }
                }
                LayerKind::Adjust(_) => {}
            }
            if let Some(m) = &mut l.mask {
                m.flip(horizontal);
            }
        }
        if let Some(s) = &mut self.selection {
            s.flip(horizontal);
        }
    }

    /// Rotate the whole document by `turns` quarter-turns clockwise — pixels,
    /// masks, the selection and vector paths together.
    pub fn rotate(&mut self, turns: i32) {
        let t = turns.rem_euclid(4);
        if t == 0 {
            return;
        }
        let (cw, ch) = (self.w as f32, self.h as f32);
        for l in &mut self.layers {
            match &mut l.kind {
                LayerKind::Raster { frames } => {
                    for g in frames.iter_mut() {
                        let (buf, nw, nh) =
                            crate::transform::rotate_quarter(&g.to_rgba(), g.width(), g.height(), t);
                        *g = TileGrid::from_rgba(nw, nh, &buf);
                    }
                    // Rotating a partially-offset layer is not expressible as an
                    // offset in general; bake it flat first would cost the whole
                    // canvas, so keep the common case exact: an unoffset layer.
                    l.offset = (0, 0);
                }
                LayerKind::Vector { paths } => {
                    for p in paths.iter_mut() {
                        for n in &mut p.nodes {
                            let (x, y) = (n.p[0], n.p[1]);
                            n.p = rot_point(x, y, cw, ch, t);
                            n.h_in = rot_vec(n.h_in, t);
                            n.h_out = rot_vec(n.h_out, t);
                        }
                    }
                }
                LayerKind::Adjust(_) => {}
            }
            if let Some(m) = &l.mask {
                l.mask = Some(m.rotated(t));
            }
        }
        if let Some(s) = &self.selection {
            self.selection = Some(s.rotated(t));
        }
        if t % 2 == 1 {
            std::mem::swap(&mut self.w, &mut self.h);
        }
    }

    /// Crop the canvas to the selection's bounding box. Returns false when
    /// there's nothing selected to crop to.
    pub fn crop_to_selection(&mut self) -> bool {
        let Some(b) = self.selection.as_ref().map(|s| s.selected_bounds()) else { return false };
        if b.is_empty() || (b.w == self.w && b.h == self.h) {
            return false;
        }
        self.resize_canvas(b.w, b.h, -b.x, -b.y);
        true
    }

    /// Trim the canvas to the union of every layer's opaque pixels.
    pub fn trim(&mut self, frame: usize) {
        let mut b = Rect::EMPTY;
        for l in &self.layers {
            if let Some(g) = l.grid(frame) {
                let lb = g.opaque_bounds();
                if !lb.is_empty() {
                    b = b.union(Rect::new(lb.x + l.offset.0, lb.y + l.offset.1, lb.w, lb.h));
                }
            }
        }
        if b.is_empty() {
            return;
        }
        self.resize_canvas(b.w, b.h, -b.x, -b.y);
    }

    // --- frames -----------------------------------------------------------

    /// Set the frame count, extending animated layers with copies of their last
    /// frame (the onion-skin-friendly default) and truncating when shrinking.
    pub fn set_frames(&mut self, n: usize) {
        let n = n.clamp(1, 512);
        for l in &mut self.layers {
            if let LayerKind::Raster { frames } = &mut l.kind
                && frames.len() > 1
            {
                while frames.len() < n {
                    let last = frames.last().cloned().unwrap_or_else(|| TileGrid::new(self.w, self.h));
                    frames.push(last);
                }
                frames.truncate(n.max(1));
            }
        }
        if !self.holds.is_empty() {
            self.holds.resize(n, 1.0);
        }
        self.tags.retain(|t| t.from < n);
        for t in &mut self.tags {
            t.to = t.to.min(n - 1);
        }
        self.frames = n;
    }

    /// Give a layer its own pixels per frame (or collapse back to one).
    pub fn set_layer_animated(&mut self, i: usize, animated: bool) {
        let frames_n = self.frames;
        let (w, h) = (self.w, self.h);
        let Some(l) = self.layers.get_mut(i) else { return };
        if let LayerKind::Raster { frames } = &mut l.kind {
            if animated && frames.len() == 1 {
                let base = frames[0].clone();
                *frames = (0..frames_n.max(1)).map(|_| base.clone()).collect();
            } else if !animated && frames.len() > 1 {
                frames.truncate(1);
            } else if animated {
                while frames.len() < frames_n {
                    let last = frames.last().cloned().unwrap_or_else(|| TileGrid::new(w, h));
                    frames.push(last);
                }
                frames.truncate(frames_n.max(1));
            }
        }
    }

    /// Insert a copy of `frame` after it, on every animated layer.
    pub fn duplicate_frame(&mut self, frame: usize) {
        for l in &mut self.layers {
            if let LayerKind::Raster { frames } = &mut l.kind
                && frames.len() > 1
                && frame < frames.len()
            {
                let copy = frames[frame].clone();
                frames.insert(frame + 1, copy);
            }
        }
        // The copy holds as long as its original, and a tag the frame is in
        // grows to take it.
        if frame < self.holds.len() {
            let h = self.holds[frame];
            self.holds.insert(frame + 1, h);
        }
        for t in &mut self.tags {
            if t.from > frame {
                t.from += 1;
            }
            if t.to >= frame {
                t.to += 1;
            }
        }
        self.frames = (self.frames + 1).min(512);
    }

    pub fn delete_frame(&mut self, frame: usize) {
        if self.frames <= 1 {
            return;
        }
        for l in &mut self.layers {
            if let LayerKind::Raster { frames } = &mut l.kind
                && frames.len() > 1
                && frame < frames.len()
            {
                frames.remove(frame);
            }
        }
        if frame < self.holds.len() {
            self.holds.remove(frame);
        }
        // A tag of just this frame goes with it; the rest close up.
        self.tags.retain(|t| !(t.from == frame && t.to == frame));
        for t in &mut self.tags {
            if t.from > frame {
                t.from -= 1;
            }
            if t.to >= frame && t.to > 0 {
                t.to -= 1;
            }
        }
        self.frames -= 1;
    }

    /// Memory actually resident, in bytes (the status bar's honesty check).
    pub fn resident_bytes(&self) -> usize {
        let mut n = 0;
        for l in &self.layers {
            if let LayerKind::Raster { frames } = &l.kind {
                for g in frames {
                    n += g.resident_tiles() * crate::tiles::TILE * crate::tiles::TILE * 4;
                }
            }
            if let Some(m) = &l.mask {
                n += m.data.len();
            }
        }
        n
    }
}

/// A point rotated `t` quarter-turns clockwise inside a `w`×`h` canvas.
fn rot_point(x: f32, y: f32, w: f32, h: f32, t: i32) -> [f32; 2] {
    match t {
        1 => [h - y, x],
        2 => [w - x, h - y],
        _ => [y, w - x],
    }
}

/// The same for a direction (a bezier handle) — no canvas offset involved.
fn rot_vec(v: [f32; 2], t: i32) -> [f32; 2] {
    match t {
        1 => [-v[1], v[0]],
        2 => [-v[0], -v[1]],
        _ => [v[1], -v[0]],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A zoomed view redraws only what moved.** Dragging one shape of many
    /// recomposites the strip it crossed, an untouched frame recomposites
    /// nothing, and the result matches the view drawn from scratch.
    #[test]
    fn a_zoomed_view_redraws_only_the_shape_that_moved() {
        use crate::vector::{Paint, VPath};
        let mut img = Image::new(64, 64, Mode::Vector);
        let mut back = Layer::vector("back");
        let mut front = Layer::vector("front");
        let mut paths = Vec::new();
        for i in 0..12 {
            let mut p = VPath::ellipse(6.0 + (i % 4) as f32 * 16.0, 8.0 + (i / 4) as f32 * 18.0, 6.0, 5.0);
            p.fill = Some(Paint::Solid([40 * (i % 6) as u8, 200, 90, 200]));
            paths.push(p);
        }
        back.kind = LayerKind::Vector { paths: paths.clone() };
        front.kind = LayerKind::Vector { paths: vec![VPath::rect(20.0, 20.0, 12.0, 30.0)] };
        front.opacity = 0.7;
        img.layers = vec![back, front];
        let region = Rect { x: 8, y: 4, w: 48, h: 40 };
        let (w, h) = (192, 160);
        let mut vr = ViewRender::default();
        let (_, first) = vr.render(&img, 0, region, w, h);
        assert_eq!(first, Rect::size(w, h), "the first frame is drawn whole");
        let (_, still) = vr.render(&img, 0, region, w, h);
        assert!(still.is_empty(), "nothing changed, nothing drawn: {still:?}");
        // Drag one shape a little, the way a drag does frame by frame.
        if let LayerKind::Vector { paths } = &mut img.layers[0].kind {
            paths[5].transform(&crate::vector::Affine::translate(3.0, 2.0));
        }
        let (px, dirty) = vr.render(&img, 0, region, w, h);
        let px = px.to_vec();
        assert!(!dirty.is_empty() && (dirty.w as u64 * dirty.h as u64) * 4 < (w as u64 * h as u64), "{dirty:?} is a small part");
        let fresh = crate::composite::flatten(&img.view_of(0, region, w, h), 0);
        let off = px.iter().zip(&fresh).filter(|(a, b)| a.abs_diff(**b) > 2).count();
        assert!(off <= 4, "{off} channels differ from a fresh render");
    }

    /// **A zoomed view of a vector document is drawn, not magnified.** A
    /// circle 10 pixels across, viewed eight times larger, has an edge one
    /// screen pixel wide all the way round; the document's own pixels blown up
    /// would show a staircase of 8×8 blocks, each soft along its whole width.
    /// The view also keeps a moved layer where it is drawn.
    #[test]
    fn a_vector_view_is_redrawn_at_its_own_size() {
        let mut img = Image::new(16, 16, Mode::Vector);
        let mut l = Layer::vector("shapes");
        l.kind = LayerKind::Vector { paths: vec![crate::vector::VPath::ellipse(8.0, 8.0, 5.0, 5.0)] };
        img.layers = vec![l];
        let view = img.view_of(0, img.bounds(), 128, 128);
        let px = crate::composite::flatten(&view, 0);
        let soft = px.as_chunks::<4>().0.iter().filter(|p| p[3] > 8 && p[3] < 247).count();
        // The circumference is about 2π·40 ≈ 250 screen pixels.
        assert!(soft < 450, "{soft} soft pixels: the edge is magnified, not redrawn");
        assert!(soft > 100, "{soft} soft pixels: no anti-aliased edge at all");
        // A region: the right half, at 8×, puts the circle's centre on the left edge.
        let half = img.view_of(0, Rect::new(8, 0, 8, 16), 64, 128);
        let hp = crate::composite::flatten(&half, 0);
        assert_eq!(hp[((64 * 64 + 2) * 4 + 3) as usize], 255, "the circle's middle is at the view's left edge");
        // A vector layer with an offset is shown where the offset puts it.
        img.layers[0].offset = (-4, 0);
        let moved = crate::composite::flatten(&img.view_of(0, img.bounds(), 16, 16), 0);
        let direct = crate::composite::flatten(&img, 0);
        assert_eq!(moved, direct, "a 1:1 view of a moved layer is the document itself");
    }

    /// A canvas flip takes the layer's mask with it. The tab used to flip only
    /// the pixels and drop every mask on the floor — silently.
    #[test]
    fn flipping_carries_masks_and_the_selection() {
        let mut img = Image::new(8, 4, Mode::Pixel);
        img.layers[0].grid_mut(0).unwrap().edit_rect(Rect::new(0, 0, 2, 4), |_, _, p| {
            *p = [255, 0, 0, 255]
        });
        let mut m = crate::select::Mask::new(8, 4, 0);
        m.set(0, 0, 255);
        img.layers[0].mask = Some(m);
        img.selection = Some(crate::select::rect_mask(8, 4, Rect::new(0, 0, 2, 4)));

        img.flip(true);
        assert_eq!(img.layers[0].grid(0).unwrap().get(7, 0), [255, 0, 0, 255], "pixels mirrored");
        assert_eq!(img.layers[0].grid(0).unwrap().get(0, 0)[3], 0);
        assert_eq!(img.layers[0].mask.as_ref().unwrap().get(7, 0), 255, "the mask mirrored too");
        assert_eq!(
            img.selection.as_ref().unwrap().selected_bounds(),
            Rect::new(6, 0, 2, 4),
            "and so did the selection"
        );
    }

    #[test]
    fn rotating_turns_the_canvas_masks_and_vectors_together() {
        let mut img = Image::new(8, 4, Mode::Pixel);
        img.layers[0]
            .grid_mut(0)
            .unwrap()
            .edit_rect(Rect::new(0, 0, 1, 1), |_, _, p| *p = [1, 2, 3, 255]);
        let mut m = crate::select::Mask::new(8, 4, 0);
        m.set(0, 0, 255);
        img.layers[0].mask = Some(m);
        let mut l = Layer::vector("v");
        l.kind = LayerKind::Vector { paths: vec![crate::vector::VPath::rect(0.0, 0.0, 2.0, 2.0)] };
        img.add_layer(l);

        img.rotate(1);
        assert_eq!((img.w, img.h), (4, 8), "the canvas turned");
        // (0,0) rotates clockwise to the top-right corner.
        assert_eq!(img.layers[0].grid(0).unwrap().get(3, 0), [1, 2, 3, 255]);
        assert_eq!(img.layers[0].mask.as_ref().unwrap().get(3, 0), 255);
        let pts: Vec<[f32; 2]> = match &img.layers[1].kind {
            LayerKind::Vector { paths } => paths[0].nodes.iter().map(|n| n.p).collect(),
            _ => unreachable!(),
        };
        // (0,0)→(4,0), (2,0)→(4,2), (2,2)→(2,2), (0,2)→(2,0) in the turned canvas.
        assert_eq!(pts, vec![[4.0, 0.0], [4.0, 2.0], [2.0, 2.0], [2.0, 0.0]], "the path turned too");
        // Four turns is the identity.
        img.rotate(3);
        assert_eq!((img.w, img.h), (8, 4));
        assert_eq!(img.layers[0].grid(0).unwrap().get(0, 0), [1, 2, 3, 255]);
    }

    #[test]
    fn cropping_to_the_selection_keeps_what_was_selected() {
        let mut img = Image::new(16, 16, Mode::Pixel);
        img.layers[0].grid_mut(0).unwrap().edit_rect(Rect::new(4, 4, 4, 4), |_, _, p| {
            *p = [9, 9, 9, 255]
        });
        img.selection = Some(crate::select::rect_mask(16, 16, Rect::new(4, 4, 4, 4)));
        assert!(img.crop_to_selection());
        assert_eq!((img.w, img.h), (4, 4));
        assert_eq!(img.layers[0].grid(0).unwrap().get(0, 0), [9, 9, 9, 255]);
        // Nothing selected, nothing to crop to.
        img.selection = None;
        assert!(!img.crop_to_selection());
    }

    #[test]
    fn new_document_has_one_empty_layer() {
        let img = Image::new(32, 32, Mode::Pixel);
        assert_eq!(img.layers.len(), 1);
        assert!(img.layers[0].grid(0).unwrap().is_blank());
        assert_eq!(img.active, 0);
    }

    #[test]
    fn layer_stack_ops_keep_the_active_index_sane() {
        let mut img = Image::new(8, 8, Mode::Pixel);
        img.add_raster_layer();
        img.add_raster_layer();
        assert_eq!(img.layers.len(), 3);
        assert_eq!(img.active, 2);
        img.move_layer(2, -1);
        assert_eq!(img.active, 1, "the active layer follows the move");
        img.delete_layer(1);
        assert_eq!(img.layers.len(), 2);
        assert!(img.active < img.layers.len());
        // The last layer can never be deleted out from under the document.
        img.delete_layer(0);
        img.delete_layer(0);
        assert_eq!(img.layers.len(), 1);
    }

    #[test]
    fn locked_and_hidden_layers_refuse_paint() {
        let mut img = Image::new(8, 8, Mode::Pixel);
        assert!(img.paint_target(0).is_some());
        img.layers[0].locked = true;
        assert!(img.paint_target(0).is_none());
        img.layers[0].locked = false;
        img.layers[0].visible = false;
        assert!(img.paint_target(0).is_none());
    }

    #[test]
    fn adjustment_layers_are_not_paint_targets() {
        let mut img = Image::new(8, 8, Mode::Pixel);
        img.add_layer(Layer::adjust(Adjustment::Invert));
        assert!(img.paint_target(0).is_none(), "you can't brush on an adjustment");
    }

    #[test]
    fn resize_canvas_keeps_content_at_the_anchor() {
        let mut img = Image::new(8, 8, Mode::Pixel);
        img.layers[0].grid_mut(0).unwrap().set(0, 0, [255, 0, 0, 255]);
        img.resize_canvas(16, 16, 4, 4);
        assert_eq!(img.w, 16);
        assert_eq!(img.layers[0].grid(0).unwrap().get(4, 4), [255, 0, 0, 255]);
    }

    #[test]
    fn scale_resamples_every_layer() {
        let mut img = Image::new(8, 8, Mode::Pixel);
        img.layers[0].grid_mut(0).unwrap().fill([1, 2, 3, 255]);
        img.scale_to(16, 16, true);
        assert_eq!((img.w, img.h), (16, 16));
        assert_eq!(img.layers[0].grid(0).unwrap().get(15, 15), [1, 2, 3, 255]);
    }

    #[test]
    fn trim_crops_to_the_painted_box() {
        let mut img = Image::new(32, 32, Mode::Pixel);
        img.layers[0].grid_mut(0).unwrap().edit_rect(Rect::new(10, 12, 4, 5), |_, _, p| {
            *p = [9, 9, 9, 255]
        });
        img.trim(0);
        assert_eq!((img.w, img.h), (4, 5));
        assert_eq!(img.layers[0].grid(0).unwrap().get(0, 0), [9, 9, 9, 255]);
    }

    #[test]
    fn frames_extend_only_animated_layers() {
        let mut img = Image::new(8, 8, Mode::Pixel);
        img.set_frames(4);
        assert_eq!(img.frames, 4);
        assert!(!img.layers[0].is_animated(), "a static layer stays static");
        img.set_layer_animated(0, true);
        assert!(img.layers[0].is_animated());
        match &img.layers[0].kind {
            LayerKind::Raster { frames } => assert_eq!(frames.len(), 4),
            _ => panic!(),
        }
        img.duplicate_frame(0);
        assert_eq!(img.frames, 5);
        img.delete_frame(0);
        assert_eq!(img.frames, 4);
    }

    #[test]
    fn a_new_layer_matches_the_document_frame_count_when_animated_work_exists() {
        let mut img = Image::new(8, 8, Mode::Pixel);
        img.set_frames(3);
        let i = img.add_raster_layer();
        match &img.layers[i].kind {
            LayerKind::Raster { frames } => assert_eq!(frames.len(), 3),
            _ => panic!(),
        }
    }

    #[test]
    fn merge_down_bakes_opacity_and_blend() {
        let mut img = Image::new(4, 4, Mode::Pixel);
        img.layers[0].grid_mut(0).unwrap().fill([0, 0, 0, 255]);
        img.add_raster_layer();
        img.layers[1].grid_mut(0).unwrap().fill([255, 255, 255, 255]);
        img.layers[1].opacity = 0.5;
        img.merge_down(1, 0);
        assert_eq!(img.layers.len(), 1);
        let px = img.layers[0].grid(0).unwrap().get(1, 1);
        assert!((px[0] as i32 - 128).abs() <= 2, "half-opacity white over black: {px:?}");
    }

    /// Flattening an animation keeps every frame — losing all but the visible
    /// one would be a silent, unrecoverable data loss.
    #[test]
    fn flatten_keeps_every_frame() {
        let mut img = Image::new(4, 4, Mode::Pixel);
        img.set_frames(3);
        img.set_layer_animated(0, true);
        img.layers[0].grid_mut(0).unwrap().fill([255, 0, 0, 255]);
        img.layers[0].grid_mut(2).unwrap().fill([0, 0, 255, 255]);
        img.add_raster_layer();
        img.flatten_all(0);
        assert_eq!(img.layers.len(), 1);
        assert!(img.layers[0].is_animated());
        assert_eq!(img.layers[0].grid(0).unwrap().get(1, 1), [255, 0, 0, 255]);
        assert_eq!(img.layers[0].grid(2).unwrap().get(1, 1), [0, 0, 255, 255]);
    }

    #[test]
    fn resident_memory_tracks_what_is_painted() {
        let mut img = Image::new(1024, 1024, Mode::Painterly);
        assert_eq!(img.resident_bytes(), 0);
        img.layers[0].grid_mut(0).unwrap().set(5, 5, [1, 1, 1, 255]);
        assert_eq!(img.resident_bytes(), 128 * 128 * 4);
    }
}

#[cfg(test)]
mod anim_tests {
    use super::*;

    /// Holds and tags stay on the frames they belong to through duplicating
    /// and deleting — a hold parallel to the frames that did not move with
    /// them would land on the wrong frame.
    #[test]
    fn holds_and_tags_follow_their_frames() {
        let mut img = Image::new(2, 2, Mode::Pixel);
        img.set_frames(4);
        img.set_hold(2, 5.0);
        img.tags.push(AnimTag { name: "idle".into(), from: 0, to: 1, direction: 0 });
        img.tags.push(AnimTag { name: "hit".into(), from: 2, to: 3, direction: 0 });
        img.duplicate_frame(0);
        assert_eq!(img.holds, vec![1.0, 1.0, 1.0, 5.0, 1.0]);
        assert_eq!((img.tags[0].from, img.tags[0].to), (0, 2), "the tag grows to take the copy");
        assert_eq!((img.tags[1].from, img.tags[1].to), (3, 4), "the later tag moves along");
        img.delete_frame(1);
        assert_eq!(img.holds, vec![1.0, 1.0, 5.0, 1.0]);
        assert_eq!((img.tags[1].from, img.tags[1].to), (2, 3));
        img.set_frames(3);
        assert_eq!(img.holds.len(), 3);
        assert_eq!((img.tags[1].from, img.tags[1].to), (2, 2), "clipped to the frames left");
        img.set_hold(2, 1.0);
        assert!(img.holds.is_empty(), "all ones is no holds at all");
    }
}
