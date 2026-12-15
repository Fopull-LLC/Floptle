//! A vector layer drawn one shape at a time, and kept.
//!
//! Each shape is rasterized into a tile of its own, just big enough for it,
//! and the layer is those tiles laid over one another in order. When the
//! shapes change, only the shapes that changed are drawn again, and only the
//! pixels they covered (before and after) are laid again. Dragging one shape
//! across a drawing of hundreds therefore costs that shape and the patch of
//! canvas it crosses, not the drawing.
//!
//! A shape is matched to its tile by value, not by a revision number: an edit
//! that forgets to say it changed something cannot leave a stale tile behind,
//! and comparing a shape's nodes is far cheaper than drawing them.

use crate::vector::{draw_path, reach_box, Affine, PixBox, VPath};
use crate::Rect;

struct Tile {
    /// The shape as it was given (before the target's transform).
    path: VPath,
    /// Where the tile sits on the target, `None` when the shape draws nothing there.
    area: Option<PixBox>,
    /// Straight RGBA over `area`.
    px: Vec<u8>,
}

impl Tile {
    fn rect(&self) -> Rect {
        self.area.map_or(Rect::EMPTY, |a| {
            Rect::new(a.x0 as i32, a.y0 as i32, (a.x1 - a.x0) as u32, (a.y1 - a.y0) as u32)
        })
    }
}

/// One vector layer's pixels on a `w`×`h` target, shapes drawn through `m`.
pub struct LayerRaster {
    m: Affine,
    w: u32,
    h: u32,
    aa: bool,
    built: bool,
    tiles: Vec<Tile>,
    buf: Vec<u8>,
    scratch: Vec<f32>,
}

impl Default for LayerRaster {
    fn default() -> Self {
        LayerRaster {
            m: Affine::IDENTITY,
            w: 0,
            h: 0,
            aa: true,
            built: false,
            tiles: Vec::new(),
            buf: Vec::new(),
            scratch: Vec::new(),
        }
    }
}

impl LayerRaster {
    /// The layer's pixels, straight RGBA, `w`×`h`.
    pub fn pixels(&self) -> &[u8] {
        &self.buf
    }

    /// Bring the pixels up to date with `paths`. Returns the part of the
    /// target that changed (empty when nothing did).
    pub fn update(&mut self, paths: &[VPath], m: Affine, w: u32, h: u32, aa: bool) -> Rect {
        if !self.built || self.m != m || self.w != w || self.h != h || self.aa != aa {
            self.m = m;
            (self.w, self.h, self.aa) = (w, h, aa);
            self.built = true;
            self.tiles = paths.iter().map(|p| self.draw(p)).collect();
            self.buf = vec![0u8; w as usize * h as usize * 4];
            let all = Rect::size(w, h);
            self.lay(all);
            return all;
        }
        // The common case, every frame nothing is being edited: all the same.
        if paths.len() == self.tiles.len() && paths.iter().zip(&self.tiles).all(|(p, t)| t.path == *p) {
            return Rect::EMPTY;
        }
        let mut old: Vec<Option<Tile>> = std::mem::take(&mut self.tiles).into_iter().map(Some).collect();
        let mut tiles = Vec::with_capacity(paths.len());
        let mut dirty = Rect::EMPTY;
        // The furthest-up old tile reused so far. A reused tile from below it
        // has changed places in the stack (arrange), so where it overlaps the
        // others has to be laid again.
        let mut highest: Option<usize> = None;
        for (i, p) in paths.iter().enumerate() {
            let same = |t: &Option<Tile>| t.as_ref().is_some_and(|t| t.path == *p);
            let found = if old.get(i).is_some_and(same) { Some(i) } else { old.iter().position(same) };
            match found.and_then(|j| old[j].take().map(|t| (j, t))) {
                Some((j, t)) => {
                    if highest.is_some_and(|h| j < h) {
                        dirty = dirty.union(t.rect());
                    }
                    highest = Some(highest.map_or(j, |h| h.max(j)));
                    tiles.push(t);
                }
                None => {
                    let t = self.draw(p);
                    dirty = dirty.union(t.rect());
                    tiles.push(t);
                }
            }
        }
        // Shapes gone (or changed): what they covered is uncovered.
        for t in old.into_iter().flatten() {
            dirty = dirty.union(t.rect());
        }
        self.tiles = tiles;
        let dirty = dirty.intersect(Rect::size(w, h));
        self.lay(dirty);
        dirty
    }

    /// Rasterize one shape into a tile of its own.
    fn draw(&mut self, p: &VPath) -> Tile {
        let mut q = p.clone();
        if self.m != Affine::IDENTITY {
            q.transform(&self.m);
        }
        let Some(area) = reach_box(&q, self.w, self.h) else {
            return Tile { path: p.clone(), area: None, px: Vec::new() };
        };
        let (aw, ah) = ((area.x1 - area.x0) as u32, (area.y1 - area.y0) as u32);
        // Drawn at the tile's own origin: a whole-pixel move, so the samples
        // land exactly where they would on the full target.
        q.translate(-(area.x0 as f32), -(area.y0 as f32));
        let n = aw as usize * ah as usize;
        let mut px = vec![0u8; n * 4];
        if self.scratch.len() < n {
            self.scratch.resize(n, 0.0);
        }
        draw_path(&q, &mut px, &mut self.scratch[..n], aw, ah, self.aa);
        Tile { path: p.clone(), area: Some(area), px }
    }

    /// Lay every tile that reaches into `r` over a cleared `r`, bottom first.
    fn lay(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        let w = self.w as usize;
        let (rx0, ry0, rx1, ry1) = (r.x as usize, r.y as usize, r.right() as usize, r.bottom() as usize);
        for y in ry0..ry1 {
            self.buf[(y * w + rx0) * 4..(y * w + rx1) * 4].fill(0);
        }
        for t in &self.tiles {
            let Some(a) = t.area else { continue };
            let (x0, y0, x1, y1) = (a.x0.max(rx0), a.y0.max(ry0), a.x1.min(rx1), a.y1.min(ry1));
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let tw = a.x1 - a.x0;
            for y in y0..y1 {
                let src = &t.px[((y - a.y0) * tw + (x0 - a.x0)) * 4..((y - a.y0) * tw + (x1 - a.x0)) * 4];
                let dst = &mut self.buf[(y * w + x0) * 4..(y * w + x1) * 4];
                for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    match s[3] {
                        0 => {}
                        255 => *d = *s,
                        _ => *d = crate::blend::over(*d, *s, crate::Blend::Mix, 1.0),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{render, Paint, Stroke};

    fn shapes() -> Vec<VPath> {
        let mut a = VPath::rect(4.0, 4.0, 20.0, 14.0);
        a.fill = Some(Paint::Solid([200, 40, 40, 255]));
        let mut b = VPath::ellipse(20.0, 16.0, 9.0, 7.0);
        b.fill = Some(Paint::Solid([40, 200, 40, 160]));
        b.stroke = Some(Stroke { width: 2.0, ..Default::default() });
        let mut c = VPath::polygon(12.0, 22.0, 8.0, 5);
        c.fill = Some(Paint::Linear { a: [4.0, 0.0], b: [20.0, 0.0], stops: vec![(0.0, [0, 0, 255, 255]), (1.0, [255, 255, 0, 120])] });
        vec![a, b, c]
    }

    fn worst(a: &[u8], b: &[u8]) -> u8 {
        a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
    }

    /// Kept tiles laid again must look like the shapes drawn from scratch,
    /// after every kind of edit: a move, a reorder, a deletion, an insertion.
    #[test]
    fn an_edited_layer_matches_a_fresh_render() {
        let mut paths = shapes();
        let mut lr = LayerRaster::default();
        let full = lr.update(&paths, Affine::IDENTITY, 40, 32, true);
        assert_eq!(full, Rect::size(40, 32));
        assert!(worst(lr.pixels(), &render(&paths, 40, 32, true)) <= 1);
        assert!(lr.update(&paths, Affine::IDENTITY, 40, 32, true).is_empty(), "nothing changed, nothing redrawn");

        paths[1].translate(5.0, 3.0);
        let d = lr.update(&paths, Affine::IDENTITY, 40, 32, true);
        assert!(!d.is_empty() && d.w < 40, "a move redraws the patch it crossed, not the layer: {d:?}");
        assert!(worst(lr.pixels(), &render(&paths, 40, 32, true)) <= 1);

        paths.swap(0, 2);
        lr.update(&paths, Affine::IDENTITY, 40, 32, true);
        assert!(worst(lr.pixels(), &render(&paths, 40, 32, true)) <= 1, "a reorder restacks the overlap");

        paths.remove(1);
        lr.update(&paths, Affine::IDENTITY, 40, 32, true);
        assert!(worst(lr.pixels(), &render(&paths, 40, 32, true)) <= 1, "a deleted shape leaves nothing behind");

        paths.insert(0, VPath::rect(0.0, 0.0, 8.0, 8.0));
        lr.update(&paths, Affine::IDENTITY, 40, 32, true);
        assert!(worst(lr.pixels(), &render(&paths, 40, 32, true)) <= 1);
    }

    /// Through a transform the tiles are the shapes drawn at the new size.
    #[test]
    fn a_scaled_target_draws_the_shapes_at_its_size() {
        let paths = shapes();
        let m = Affine::scaling(2.0, 2.0).then_after(&Affine::translate(-3.0, -2.0));
        let mut lr = LayerRaster::default();
        lr.update(&paths, m, 64, 48, true);
        let moved: Vec<VPath> = paths
            .iter()
            .map(|p| {
                let mut p = p.clone();
                p.transform(&m);
                p
            })
            .collect();
        assert!(worst(lr.pixels(), &render(&moved, 64, 48, true)) <= 1);
    }
}
