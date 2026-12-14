//! Opens SVG files the way the image editor does and draws each one three
//! ways, side by side, so a person can compare them:
//!
//! 1. **resvg**, the reference (what an SVG sprite shows in a game);
//! 2. **the editor's canvas now**: the imported shapes redrawn at the zoom;
//! 3. **the editor's canvas before**: the document's own pixels magnified.
//!
//! ```sh
//! cargo run -p floptle-image --example svg_probe -- out.png zoom file.svg [file.svg ...]
//! ```

use floptle_image::svg;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (out, zoom, files) = (&args[0], args[1].parse::<u32>().expect("zoom"), &args[2..]);
    let mut rows: Vec<(Vec<u8>, u32, u32)> = Vec::new();
    for f in files {
        let bytes = std::fs::read(f).expect("read");
        let imported = svg::import(&bytes).expect("import");
        if !imported.simplified.is_empty() {
            println!("{f}: simplified {}", imported.simplified.join(", "));
        }
        let doc = imported.image;
        let (w, h) = (doc.w * zoom, doc.h * zoom);
        // 1. resvg
        let tree = usvg_tree(&bytes);
        let mut pm = resvg::tiny_skia::Pixmap::new(w, h).expect("pixmap");
        let s = tree.size();
        resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(w as f32 / s.width(), h as f32 / s.height()), &mut pm.as_mut());
        let reference: Vec<u8> = pm.pixels().iter().flat_map(|p| { let c = p.demultiply(); [c.red(), c.green(), c.blue(), c.alpha()] }).collect();
        // 2. the new canvas
        let now = floptle_image::composite::flatten(&doc.view_of(0, doc.bounds(), w, h), 0);
        // 3. the old canvas
        let small = floptle_image::composite::flatten(&doc, 0);
        let before = floptle_image::transform::resample(&small, doc.w, doc.h, w, h, true);
        // Diff of 1 vs 2 in alpha, for the console.
        let worst = reference.as_chunks::<4>().0.iter().zip(now.as_chunks::<4>().0).filter(|(a, b)| a[3].abs_diff(b[3]) > 64).count();
        println!("{f}: {w}x{h}, {worst} pixels differ in coverage by more than a quarter");
        let mut row = vec![0u8; (w * 3 + 8) as usize * h as usize * 4];
        for (i, panel) in [reference, now, before].iter().enumerate() {
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let o = (y * (w * 3 + 8) as usize + i * (w as usize + 4) + x) * 4;
                    let p = &panel[(y * w as usize + x) * 4..][..4];
                    // over a mid grey, so both light and dark art show
                    let a = p[3] as u32;
                    for c in 0..3 {
                        row[o + c] = ((p[c] as u32 * a + 96 * (255 - a)) / 255) as u8;
                    }
                    row[o + 3] = 255;
                }
            }
        }
        rows.push((row, w * 3 + 8, h));
    }
    let width = rows.iter().map(|r| r.1).max().unwrap_or(1);
    let height: u32 = rows.iter().map(|r| r.2 + 4).sum();
    let mut img = vec![30u8; (width * height * 4) as usize];
    let mut y0 = 0;
    for (row, w, h) in rows {
        for y in 0..h {
            let dst = ((y0 + y) * width * 4) as usize;
            let src = (y * w * 4) as usize;
            img[dst..dst + (w * 4) as usize].copy_from_slice(&row[src..src + (w * 4) as usize]);
        }
        y0 += h + 4;
    }
    floptle_image::io::save_png(std::path::Path::new(out), &img, width, height).expect("write");
    println!("wrote {out}");
}

fn usvg_tree(bytes: &[u8]) -> resvg::usvg::Tree {
    resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default(), &resvg::usvg::Resolvers::default()).expect("parse")
}
