//! Times what the Image tab does per frame while a shape is dragged across a
//! heavy vector document, so a change to the vector renderer can be judged by
//! numbers rather than by feel.
//!
//! ```sh
//! cargo run --release -p floptle-image --example vector_drag_probe -- file.svg [zoom]
//! cargo run --release -p floptle-image --example vector_drag_probe -- gen:400 [zoom]
//! ```
//!
//! `gen:N` draws N overlapping blobs instead of reading a file. Two views are
//! timed: the document at its own size (zoomed out), and a 1600×1000 screen of
//! it at `zoom` (zoomed in, where a vector document is drawn at the screen's
//! own resolution).

use std::time::Instant;

use floptle_image::doc::{Image, LayerKind, Mode, VectorCache};
use floptle_image::vector::{Paint, Stroke, VPath};
use floptle_image::{composite, Rect};

fn generated(n: usize) -> Image {
    let mut img = Image::new(1024, 1024, Mode::Vector);
    let mut paths = Vec::new();
    let mut seed = 7u32;
    let mut rnd = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as f32 / (1u32 << 24) as f32
    };
    for i in 0..n {
        let (cx, cy) = (rnd() * 1024.0, rnd() * 1024.0);
        let r = 20.0 + rnd() * 90.0;
        let mut p = if i % 3 == 0 {
            VPath::polygon(cx, cy, r, 5 + i % 6)
        } else {
            VPath::ellipse(cx, cy, r, r * (0.5 + rnd()))
        };
        p.fill = Some(Paint::Solid([(rnd() * 255.0) as u8, (rnd() * 255.0) as u8, 120, 255]));
        if i % 2 == 0 {
            p.stroke = Some(Stroke { width: 3.0, ..Default::default() });
        }
        paths.push(p);
    }
    img.layers = vec![floptle_image::doc::Layer::vector("Shapes")];
    img.layers[0].kind = LayerKind::Vector { paths };
    img
}

fn paths_mut(img: &mut Image) -> &mut Vec<VPath> {
    match &mut img.layers[0].kind {
        LayerKind::Vector { paths } => paths,
        _ => unreachable!(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let src = args.first().map(String::as_str).unwrap_or("gen:400");
    let zoom: f32 = args.get(1).and_then(|z| z.parse().ok()).unwrap_or(3.0);
    let mut doc = if let Some(n) = src.strip_prefix("gen:") {
        generated(n.parse().unwrap_or(400))
    } else {
        floptle_image::svg::import(&std::fs::read(src).expect("read")).expect("import").image
    };
    // One layer of everything, as an imported SVG is.
    let n = paths_mut(&mut doc).len();
    // The shape nearest the middle, so it is in view zoomed in as well.
    let (mx, my) = (doc.w as f32 / 2.0, doc.h as f32 / 2.0);
    let pick = paths_mut(&mut doc)
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.extent().map(|e| (i, ((e.0 + e.2) / 2.0 - mx).hypot((e.1 + e.3) / 2.0 - my))))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(0, |(i, _)| i);
    println!("{src}: {}x{} canvas, {n} shapes, dragging shape {pick}", doc.w, doc.h);
    const FRAMES: usize = 60;

    // --- zoomed out: the document's own pixels ---
    let mut cache = VectorCache::incremental();
    let _ = composite::composite_rect(&doc, 0, doc.bounds(), &mut cache);
    let mut d = doc.clone();
    let t = Instant::now();
    for _ in 0..FRAMES {
        paths_mut(&mut d)[pick].translate(1.0, 0.5);
        let dirty = cache.refresh(&d, d.w, d.h);
        let r = dirty.intersect(d.bounds());
        if !r.is_empty() {
            let _ = composite::composite_rect(&d, 0, r, &mut cache);
        }
    }
    let own = t.elapsed().as_secs_f64() * 1000.0 / FRAMES as f64;

    // --- zoomed in: a 1600×1000 screen at `zoom` ---
    let (vw, vh) = (1600u32, 1000u32);
    let rw = ((vw as f32 / zoom) as u32).min(doc.w);
    let rh = ((vh as f32 / zoom) as u32).min(doc.h);
    let region = Rect::new(((doc.w - rw) / 2) as i32, ((doc.h - rh) / 2) as i32, rw, rh);
    let (w, h) = ((rw as f32 * zoom) as u32, (rh as f32 * zoom) as u32);
    let mut view = floptle_image::doc::ViewRender::default();
    let _ = view.render(&doc, 0, region, w, h);
    let mut d = doc.clone();
    let t = Instant::now();
    for _ in 0..FRAMES {
        paths_mut(&mut d)[pick].translate(1.0, 0.5);
        let _ = view.render(&d, 0, region, w, h);
    }
    let screen = t.elapsed().as_secs_f64() * 1000.0 / FRAMES as f64;

    // --- the old way, for comparison: everything redrawn every frame ---
    let mut d = doc.clone();
    let t = Instant::now();
    for _ in 0..FRAMES / 6 {
        paths_mut(&mut d)[pick].translate(1.0, 0.5);
        let _ = composite::flatten(&d.view_of(0, region, w, h), 0);
    }
    let old_screen = t.elapsed().as_secs_f64() * 1000.0 / (FRAMES / 6) as f64;
    let mut d = doc.clone();
    let t = Instant::now();
    for _ in 0..FRAMES / 6 {
        paths_mut(&mut d)[pick].translate(1.0, 0.5);
        let _ = composite::flatten(&d, 0);
    }
    let old_own = t.elapsed().as_secs_f64() * 1000.0 / (FRAMES / 6) as f64;

    // --- hit-testing every shape at one point, top first ---
    let paths = paths_mut(&mut doc).clone();
    let t = Instant::now();
    let mut hits = 0;
    for i in 0..1000 {
        let x = (i * 37 % doc.w as usize) as f32;
        let y = (i * 91 % doc.h as usize) as f32;
        hits += usize::from(floptle_image::vector::hit_shape(&paths, x, y, 2.0).is_some());
    }
    let hit = t.elapsed().as_secs_f64() * 1000.0 / 1000.0;

    println!("per frame while dragging, ms:");
    println!("  zoomed out ({}x{}):   before {old_own:7.2}   after {own:7.2}", doc.w, doc.h);
    println!("  zoomed in  ({w}x{h}): before {old_screen:7.2}   after {screen:7.2}");
    println!("one hit test: {hit:.4} ms ({hits} of 1000 landed)");
}
