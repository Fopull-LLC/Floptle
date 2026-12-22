//! Vector pictures: an `.svg` drawn to pixels at whatever size it is wanted.
//!
//! An SVG has no pixels of its own, so it is measured by the size it was
//! authored at, its `width` and `height` (its `viewBox` when it gives neither),
//! in CSS pixels. That is what a texture's "size" means for one everywhere a
//! PNG's pixel count would be read: pixels-per-unit, a sheet's cells, an
//! image's natural size. A PNG exported from the same file at 1x is the same
//! size on screen.
//!
//! What is drawn is another matter. [`rasterize`] draws the picture at any
//! size, and the editor asks for the size the picture actually covers on
//! screen, in power-of-two steps ([`next_bucket`]), so it stays sharp at
//! every zoom.
//!
//! Drawn by resvg: gradients, opacity, masks and clip paths all work. Text
//! is not drawn (no font database is carried): convert text to paths before
//! exporting, as most tools offer. Pictures embedded in an SVG are not drawn
//! either.

use std::path::Path;

use floptle_render::TextureData;
use resvg::{tiny_skia, usvg};

/// The longest side a vector picture is ever drawn at, in pixels, where the
/// GPU allows it (the device's own texture limit caps it further: 4096 or
/// 8192 on most phones and browsers). A room picture larger than a 4K
/// screen, of which the screen shows a part, needs more than 4096; a picture
/// this size is 357 MB with its mip chain, so only one on screen is.
pub const MAX_SIDE: u32 = 8192;

/// The smallest step a picture is drawn at on its long side. Below it the
/// saving is nothing and a tiny sprite would be re-drawn at every zoom.
pub const MIN_BUCKET: u32 = 32;

/// Whether `path` names a vector picture, by its extension.
pub fn is_svg_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

/// Whether `bytes` read as an SVG document: XML whose root is `<svg`. Read
/// from the content, as every other picture is, so an SVG saved under the
/// wrong extension still loads.
pub fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(4096)];
    let text = String::from_utf8_lossy(head);
    let t = text.trim_start_matches('\u{feff}').trim_start();
    t.starts_with('<') && t.contains("<svg")
}

/// Parse an SVG document.
///
/// A well-formed document of no size (`width="0" height="0"`, or a zero
/// `viewBox`) is an empty picture, not a broken one: Scratch exports a blank
/// costume that way. It parses as one transparent pixel, so it draws nothing
/// and nothing reports it. The parser itself refuses such a document, saying
/// only that its size is invalid.
pub fn parse(bytes: &[u8]) -> Result<usvg::Tree, String> {
    let opts = usvg::Options::default();
    match usvg::Tree::from_data(bytes, &opts, &usvg::Resolvers::default()) {
        Err(usvg::Error::InvalidSize) => {
            const EMPTY: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#;
            usvg::Tree::from_str(EMPTY, &opts, &usvg::Resolvers::default()).map_err(|e| e.to_string())
        }
        r => r.map_err(|e| e.to_string()),
    }
}

/// The size `tree` was authored at, in whole pixels, at least one each way:
/// the texture size a sprite measures it by.
pub fn natural_size(tree: &usvg::Tree) -> (u32, u32) {
    let s = tree.size();
    let side = |v: f32| (v.round().max(1.0) as u32).min(16384);
    (side(s.width()), side(s.height()))
}

/// `natural` scaled so its long side is `long`, the short side in proportion
/// and at least one pixel.
pub fn size_for_long_edge(natural: (u32, u32), long: u32) -> (u32, u32) {
    let (w, h) = (natural.0.max(1) as f64, natural.1.max(1) as f64);
    let k = long.max(1) as f64 / w.max(h);
    (((w * k).round() as u32).max(1), ((h * k).round() as u32).max(1))
}

/// Draw `tree` to exactly `w`×`h` straight-alpha RGBA8, the picture stretched
/// to fill it. A transparent picture when `w` or `h` is zero.
pub fn rasterize(tree: &usvg::Tree, w: u32, h: u32) -> TextureData {
    rasterize_region(tree, [0.0, 0.0, 1.0, 1.0], w, h)
}

/// Draw one rectangle of `tree` to exactly `w`×`h` straight-alpha RGBA8: the
/// window `[x0, y0, x1, y1]`, in fractions of the whole picture (0 to 1,
/// down from the top left), stretched to fill it.
///
/// This is how one cell of a vector spritesheet is drawn at the size it is
/// shown: the long-side cap ([`MAX_SIDE`]) then applies to the cell rather
/// than to the whole sheet, so a 4 × 4 sheet's cell is not drawn at a
/// quarter of the cap and magnified.
pub fn rasterize_region(tree: &usvg::Tree, window: [f32; 4], w: u32, h: u32) -> TextureData {
    let (w, h) = (w.max(1), h.max(1));
    let Some(mut pixmap) = tiny_skia::Pixmap::new(w, h) else {
        return TextureData { pixels: vec![0; (w * h * 4) as usize], width: w, height: h };
    };
    let s = tree.size();
    let [x0, y0, x1, y1] = window;
    let (rw, rh) = (((x1 - x0) * s.width()).max(1e-6), ((y1 - y0) * s.height()).max(1e-6));
    let (sx, sy) = (w as f32 / rw, h as f32 / rh);
    let ts = tiny_skia::Transform::from_row(sx, 0.0, 0.0, sy, -x0 * s.width() * sx, -y0 * s.height() * sy);
    resvg::render(tree, ts, &mut pixmap.as_mut());
    // tiny-skia holds premultiplied colour; a texture is straight alpha.
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for p in pixmap.pixels() {
        let c = p.demultiply();
        pixels.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    bleed(&mut pixels, w, h, BLEED_PX);
    TextureData { pixels, width: w, height: h }
}

/// How far, in pixels, [`bleed`] carries colour out into the clear pixels
/// round a picture's shapes: enough for the filtering of the picture and of
/// its first four mip levels.
pub const BLEED_PX: u32 = 16;

/// Give the fully clear pixels within `reach` of a shape the colour of the
/// nearest pixel that is not clear, keeping them clear.
///
/// A straight-alpha texture is filtered colour and alpha apart. A clear
/// pixel drawn by a vector renderer is black, so the filtering between a
/// shape's edge and the clear pixels beside it blended its colour with black:
/// a thin dark line round every shape where it lay over other art, and a
/// darker fringe on every soft edge and in every mip level. With the clear
/// pixels holding the colour beside them, the filtering blends the edge with
/// its own colour, which is what a premultiplied texture would have drawn.
pub fn bleed(pixels: &mut [u8], w: u32, h: u32, reach: u32) {
    let (w, h) = (w as usize, h as usize);
    if w == 0 || h == 0 || pixels.len() < w * h * 4 {
        return;
    }
    // `ready`: holds a colour to give (not clear, or coloured by a pass).
    // `queued`: ready, or in the ring being coloured now.
    let mut ready: Vec<bool> = (0..w * h).map(|i| pixels[i * 4 + 3] != 0).collect();
    let mut queued = ready.clone();
    let neighbours = |i: usize| {
        let (x, y) = (i % w, i / w);
        let mut out = [usize::MAX; 4];
        if x > 0 {
            out[0] = i - 1;
        }
        if x + 1 < w {
            out[1] = i + 1;
        }
        if y > 0 {
            out[2] = i - w;
        }
        if y + 1 < h {
            out[3] = i + w;
        }
        out
    };
    let mut frontier: Vec<usize> =
        (0..w * h).filter(|&i| ready[i] && neighbours(i).iter().any(|&j| j != usize::MAX && !ready[j])).collect();
    let mut ring: Vec<usize> = Vec::new();
    for _ in 0..reach {
        ring.clear();
        for &i in &frontier {
            for j in neighbours(i) {
                if j != usize::MAX && !queued[j] {
                    queued[j] = true;
                    ring.push(j);
                }
            }
        }
        if ring.is_empty() {
            break;
        }
        // Each pixel of the ring takes the average colour of the pixels
        // round it that already have one.
        for &j in &ring {
            let (x, y) = ((j % w) as i64, (j / w) as i64);
            let (mut sum, mut n) = ([0u32; 3], 0u32);
            for (dx, dy) in [(-1i64, 0i64), (1, 0), (0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)] {
                let (nx, ny) = (x + dx, y + dy);
                if nx < 0 || ny < 0 || nx >= w as i64 || ny >= h as i64 {
                    continue;
                }
                let k = ny as usize * w + nx as usize;
                if ready[k] {
                    sum[0] += u32::from(pixels[k * 4]);
                    sum[1] += u32::from(pixels[k * 4 + 1]);
                    sum[2] += u32::from(pixels[k * 4 + 2]);
                    n += 1;
                }
            }
            if let Some(n) = std::num::NonZeroU32::new(n) {
                pixels[j * 4] = (sum[0] / n) as u8;
                pixels[j * 4 + 1] = (sum[1] / n) as u8;
                pixels[j * 4 + 2] = (sum[2] / n) as u8;
            }
        }
        for &j in &ring {
            ready[j] = true;
        }
        std::mem::swap(&mut frontier, &mut ring);
    }
}

/// Read and draw the SVG at `path` at its authored size.
pub fn load(path: &Path) -> Option<TextureData> {
    let bytes = floptle_vfs::read(path).ok()?;
    let tree = parse(&bytes).ok()?;
    let (w, h) = natural_size(&tree);
    Some(rasterize(&tree, w, h))
}

/// Read and draw the SVG at `path` so its long side is `long` pixels.
pub fn load_long_edge(path: &Path, long: u32) -> Option<TextureData> {
    let bytes = floptle_vfs::read(path).ok()?;
    let tree = parse(&bytes).ok()?;
    let (w, h) = size_for_long_edge(natural_size(&tree), long);
    Some(rasterize(&tree, w, h))
}

/// The authored size of the SVG at `path`, without drawing it.
pub fn file_size(path: &Path) -> Option<(u32, u32)> {
    let bytes = floptle_vfs::read(path).ok()?;
    Some(natural_size(&parse(&bytes).ok()?))
}

/// The sizes a picture is drawn at on its long side: [`MIN_BUCKET`] times
/// the powers of the square root of two (32, 45, 64, 91, 128, 181, 256 …
/// 4096, 5793, 8192). Each step is about 1.41 times the last, so a picture
/// is drawn at most 1.41 times longer than it is shown, twice the pixels,
/// where powers of two drew it at up to four times the pixels it covered.
pub fn bucket_step(k: u32) -> u32 {
    (MIN_BUCKET as f64 * 2f64.powf(f64::from(k) / 2.0)).round() as u32
}

/// The step a picture `want` pixels long on screen is drawn at: the first
/// [`bucket_step`] at or above it, kept between [`MIN_BUCKET`] and `max`.
pub fn bucket_for(want: f32, max: u32) -> u32 {
    let max = max.clamp(MIN_BUCKET, MAX_SIDE);
    if !want.is_finite() || want <= MIN_BUCKET as f32 {
        return MIN_BUCKET;
    }
    let want = want.ceil() as u32;
    (0..64).map(bucket_step).find(|&s| s >= want || s >= max).unwrap_or(max).min(max)
}

/// How many frames in a row a picture must want a smaller step before it is
/// drawn smaller. Growing is at once: a blurry sprite is the bug this whole
/// module exists for, and a sharp one a little too big costs only memory.
pub const SHRINK_FRAMES: u32 = 30;

/// A picture is drawn smaller only once it is wanted at under this share of
/// its size: three quarters of the step below it.
pub const SHRINK_BELOW: f32 = 0.75 / std::f32::consts::SQRT_2;

/// The step a picture drawn at `current` pixels should be drawn at next,
/// given that it covers `want` pixels on screen this frame, or `None` to
/// keep it. `below` counts the frames it has wanted less in a row, and is
/// kept here.
///
/// **Hysteresis**, so a zoom that hovers about a step does not re-draw the
/// picture every frame: it grows as soon as it is wanted bigger than it is,
/// but shrinks only once it has been wanted at under 0.53 of its size (three
/// quarters of the next step down) for
/// [`SHRINK_FRAMES`] frames. `want` of zero means nothing drew it this frame
/// and changes nothing.
pub fn next_bucket(current: u32, want: f32, max: u32, below: &mut u32) -> Option<u32> {
    if want.is_nan() || want <= 0.0 {
        return None;
    }
    let target = bucket_for(want, max);
    if target > current {
        *below = 0;
        return Some(target);
    }
    if want <= current as f32 * SHRINK_BELOW && target < current {
        *below += 1;
        if *below >= SHRINK_FRAMES {
            *below = 0;
            return Some(target);
        }
        return None;
    }
    *below = 0;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A blank Scratch costume, `width="0" height="0"`, parses as an empty
    /// picture that draws nothing, where the parser alone refused it.
    #[test]
    fn a_zero_size_svg_is_an_empty_picture() {
        let empty = r#"<svg version="1.1" xmlns="http://www.w3.org/2000/svg" width="0" height="0" viewBox="0,0,0,0"><g fill="none" stroke="none"/></svg>"#;
        let tree = parse(empty.as_bytes()).expect("an empty costume was refused");
        let t = rasterize(&tree, 4, 4);
        assert!(t.pixels.chunks(4).all(|p| p[3] == 0), "an empty picture drew something");
        assert!(parse(b"<svg xmlns=\"http://www.w3.org/2000/svg\"><!-- a -- b --></svg>").is_err(), "a broken SVG parsed");
    }

    fn px(t: &TextureData, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * t.width + x) * 4) as usize;
        [t.pixels[i], t.pixels[i + 1], t.pixels[i + 2], t.pixels[i + 3]]
    }

    /// The authored size is the picture's `width`/`height`, and its `viewBox`
    /// when it has neither: what a PNG exported at 1x would measure.
    #[test]
    fn the_size_is_the_authored_width_and_height_or_the_viewbox() {
        let sized = parse(br#"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="20" viewBox="0 0 4 2"/>"#).unwrap();
        assert_eq!(natural_size(&sized), (48, 20));
        let boxed = parse(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 32"><rect width="64" height="32"/></svg>"#).unwrap();
        assert_eq!(natural_size(&boxed), (64, 32));
        assert_eq!(size_for_long_edge((64, 32), 256), (256, 128));
        assert_eq!(size_for_long_edge((20, 48), 96), (40, 96));
        assert_eq!(size_for_long_edge((1000, 1), 32), (32, 1));
    }

    #[test]
    fn an_svg_is_recognised_by_its_content() {
        assert!(looks_like_svg(b"\xef\xbb\xbf<?xml version=\"1.0\"?>\n<!-- x -->\n<svg width=\"1\"/>"));
        assert!(looks_like_svg(b"  <svg/>"));
        assert!(!looks_like_svg(b"\x89PNG\r\n\x1a\n"));
        assert!(!looks_like_svg(b"<html><body/></html>"));
        assert!(is_svg_path(Path::new("art/Hero.SVG")));
        assert!(!is_svg_path(Path::new("art/hero.png")));
    }

    /// Steps are powers of two of the on-screen long side, at least
    /// [`MIN_BUCKET`] and at most the cap.
    #[test]
    fn the_step_is_the_root_two_step_at_or_above_the_screen_size() {
        let steps: Vec<u32> = (0..15).map(bucket_step).collect();
        assert_eq!(steps, [32, 45, 64, 91, 128, 181, 256, 362, 512, 724, 1024, 1448, 2048, 2896, 4096]);
        assert_eq!(bucket_step(16), 8192);
        assert_eq!(bucket_for(1.0, 4096), MIN_BUCKET);
        assert_eq!(bucket_for(64.0, 4096), 64);
        assert_eq!(bucket_for(65.0, 4096), 91);
        assert_eq!(bucket_for(1000.0, 4096), 1024);
        assert_eq!(bucket_for(2100.0, 8192), 2896, "not 4096: half the pixels");
        assert_eq!(bucket_for(90_000.0, 4096), 4096);
        assert_eq!(bucket_for(90_000.0, 16384), MAX_SIDE);
        assert_eq!(bucket_for(5900.0, 6000), 6000, "a device limit off the ladder caps it");
        assert_eq!(bucket_for(90_000.0, 2048), 2048, "the GPU's own limit caps it too");
        assert_eq!(bucket_for(f32::INFINITY, 4096), MIN_BUCKET);
    }

    /// Growing is at once; shrinking waits for a much smaller want held for
    /// [`SHRINK_FRAMES`] frames; a want just under the step, or a frame that
    /// did not draw the picture, changes nothing.
    #[test]
    fn zooming_back_and_forth_about_a_step_does_not_redraw() {
        let mut below = 0;
        assert_eq!(next_bucket(256, 300.0, 4096, &mut below), Some(362), "grows the frame it is wanted bigger");
        // Hovering about the step below: 512 is kept.
        for w in [350.0, 370.0, 340.0, 300.0, 280.0] {
            for _ in 0..100 {
                assert_eq!(next_bucket(512, w, 4096, &mut below), None, "{w} redrew a 512 picture");
            }
        }
        // Nothing drew it: kept, and the count does not move.
        assert_eq!(next_bucket(512, 0.0, 4096, &mut below), None);
        // Far smaller, but only for a moment: kept.
        for _ in 0..SHRINK_FRAMES - 1 {
            assert_eq!(next_bucket(512, 100.0, 4096, &mut below), None);
        }
        assert_eq!(next_bucket(512, 360.0, 4096, &mut below), None);
        assert_eq!(below, 0, "a frame back near the step starts the count again");
        // Far smaller and held there: shrinks.
        let mut got = None;
        for _ in 0..SHRINK_FRAMES {
            got = got.or(next_bucket(512, 100.0, 4096, &mut below));
        }
        assert_eq!(got, Some(128));
    }

    /// A linear gradient runs from one stop's colour to the other's across
    /// the picture, and a radial one from its centre out.
    #[test]
    fn gradients_draw_their_stops() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="10">
            <defs><linearGradient id="g"><stop offset="0" stop-color="#ff0000"/><stop offset="1" stop-color="#0000ff"/></linearGradient></defs>
            <rect width="100" height="10" fill="url(#g)"/></svg>"##;
        // Drawn at twice its size, so the stops land at the new edges.
        let t = rasterize(&parse(svg).unwrap(), 200, 20);
        let (l, m, r) = (px(&t, 0, 10), px(&t, 100, 10), px(&t, 199, 10));
        assert!(l[0] > 245 && l[2] < 10 && l[3] == 255, "left is the first stop: {l:?}");
        assert!(r[2] > 245 && r[0] < 10, "right is the last stop: {r:?}");
        assert!((100..=155).contains(&m[0]) && (100..=155).contains(&m[2]), "the middle is half of each: {m:?}");

        let radial = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
            <defs><radialGradient id="r"><stop offset="0" stop-color="#ffffff"/><stop offset="1" stop-color="#000000"/></radialGradient></defs>
            <rect width="40" height="40" fill="url(#r)"/></svg>"##;
        let t = rasterize(&parse(radial).unwrap(), 40, 40);
        let (c, e) = (px(&t, 20, 20), px(&t, 20, 1));
        assert!(c[0] > 230, "the centre is the first stop: {c:?}");
        assert!(e[0] < 40, "the edge is the last stop: {e:?}");
    }

    /// A clip path cuts the shape it clips, and opacity comes through as
    /// straight alpha: half-transparent white is (255, 255, 255, 128), not
    /// the premultiplied grey tiny-skia holds.
    #[test]
    fn a_clip_path_cuts_and_opacity_is_straight_alpha() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
            <defs><clipPath id="c"><circle cx="20" cy="20" r="10"/></clipPath></defs>
            <rect width="40" height="40" fill="#00ff00" clip-path="url(#c)"/>
            <rect x="0" y="0" width="4" height="4" fill="#ffffff" opacity="0.5"/></svg>"##;
        let t = rasterize(&parse(svg).unwrap(), 40, 40);
        assert_eq!(px(&t, 20, 20), [0, 255, 0, 255], "inside the clip");
        assert_eq!(px(&t, 36, 36)[3], 0, "outside the clip, where the rect alone would have drawn");
        assert_eq!(px(&t, 20, 4)[3], 0, "above the circle");
        let half = px(&t, 1, 1);
        assert!(half[0] == 255 && half[1] == 255 && (126..=130).contains(&half[3]), "{half:?}");
    }

    /// The clear pixels round a shape hold the shape's colour, still clear,
    /// so filtering its edge does not blend in black; far from any shape
    /// they are left alone.
    #[test]
    fn clear_pixels_round_a_shape_take_its_colour() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect x="24" y="24" width="16" height="16" fill="#ff8000"/></svg>"##;
        let t = rasterize(&parse(svg).unwrap(), 64, 64);
        let beside = px(&t, 22, 30);
        assert_eq!(beside[3], 0, "still clear");
        assert_eq!(&beside[..3], &[255, 128, 0], "the colour beside it");
        let corner = px(&t, 20, 20);
        assert_eq!((corner[3], corner[0]), (0, 255), "the corner diagonal from it too");
        assert_eq!(px(&t, 0, 0), [0, 0, 0, 0], "past the reach nothing changes");
    }

    /// Drawn bigger, a vector edge stays one pixel wide: the point of an SVG.
    #[test]
    fn drawn_at_eight_times_an_edge_is_still_one_pixel_wide() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16">
            <circle cx="8" cy="8" r="6" fill="#000"/></svg>"##;
        let tree = parse(svg).unwrap();
        for side in [16, 128] {
            let t = rasterize(&tree, side, side);
            // Across the middle row, count pixels that are neither empty nor solid.
            let y = side / 2;
            let soft = (0..side).filter(|&x| (8..248).contains(&px(&t, x, y)[3])).count();
            assert!(soft <= 4, "{side}px: {soft} part-covered pixels across one row");
            // …and the disc is drawn at that size: 12 of every 16 pixels across.
            let solid = (0..side).filter(|&x| px(&t, x, y)[3] >= 128).count() as i64;
            assert!((solid - (side * 3 / 4) as i64).abs() <= 1, "{side}px: the disc is {solid} pixels across");
        }
    }
}
