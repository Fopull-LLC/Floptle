//! **A flat scene draws what its nodes say, in the order they say it.**
//!
//! Three things a 2D game reported, each photographed with `floptle shot`
//! under an orthographic camera three units tall on a 400×300 picture: a
//! hundred pixels to a unit, the middle of the view at (200, 150).
//!
//! - A sprite with a shader of its own sorts by its sorting layer and order,
//!   as any sprite does, rather than drawing over everything; and a shader
//!   that writes nothing (alpha 0) leaves what is behind it as it was.
//! - An SVG whose `width`/`height` is not its `viewBox` is measured by its
//!   `width`/`height` from a scene file, sheet cells included.
//! - Where nothing draws, a frame shows the clear colour, not the frames
//!   before it: a sprite moved across an empty view leaves no trail.

// The `floptle` binary needs the authoring half; see the note at the top of
// `the_json_verbs_emit_only_json.rs`.
#![cfg(feature = "editor-ui")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_floptle")
}

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flflat-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

const W: u32 = 400;
const H: u32 = 300;

/// A platformer project at full resolution, with `files` written into it.
fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let d = temp(name);
    let out = Command::new(bin())
        .args(["new", &d.to_string_lossy(), "--template", "platformer"])
        .output()
        .expect("run floptle new");
    assert!(out.status.success(), "scaffold failed: {}", String::from_utf8_lossy(&out.stderr));
    let p = std::fs::read_to_string(d.join("project.ron")).expect("read project.ron");
    std::fs::write(d.join("project.ron"), p.replace("retro: true", "retro: false")).expect("write project.ron");
    for (path, body) in files {
        let at = d.join(path);
        std::fs::create_dir_all(at.parent().unwrap()).expect("make the folder");
        std::fs::write(at, body).expect("write a project file");
    }
    d
}

/// The shot, or None when this machine cannot render at all (said out loud).
fn shoot(d: &Path, extra: &[&str]) -> Option<image::RgbaImage> {
    let out = d.join(format!("shot{}.png", extra.join("")));
    let r = Command::new(bin())
        .args(["shot", &d.to_string_lossy(), "--scene", "flat", "--size", &format!("{W}x{H}"), "--out", &out.to_string_lossy()])
        .args(extra)
        .output()
        .expect("run shot");
    if !r.status.success() {
        let why = String::from_utf8_lossy(&r.stderr);
        let cannot = why.contains("no GPU") || why.contains("could not build the renderer");
        assert!(cannot, "shot failed for a reason that is not the adapter:\n{why}");
        eprintln!("skipped — this machine cannot render:\n{why}");
        return None;
    }
    Some(image::open(&out).expect("a PNG was written").to_rgba8())
}

fn scene(nodes: &[String]) -> String {
    format!(
        "(name: \"flat\", nodes: [(name: \"Camera\", transform: (translation: (0.0, 0.0, 10.0)), \
         matter: Camera(fov_y: 1.0, active: true, ortho: true, ortho_height: 3.0)), {}])",
        nodes.join(", ")
    )
}

/// A sprite at `x` drawn from `texture` at a hundred pixels per unit, on the
/// Default layer at `order`, with `material` added to its material.
fn sprite(name: &str, x: f32, texture: &str, order: i32, material: &str) -> String {
    sprite_at_ppu(name, x, texture, order, material, 100.0)
}

fn sprite_at_ppu(name: &str, x: f32, texture: &str, order: i32, material: &str, ppu: f32) -> String {
    format!(
        "(name: \"{name}\", transform: (translation: ({x}, 0.0, 0.0)), \
         matter: Sprite(ppu: {ppu:.1}, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: (0.5, 0.5)), \
         material: Some((texture: Some(\"art/{texture}\"), unlit: true{material})), sorting: Some((\"Default\", {order})))"
    )
}

/// A white square a unit across at a hundred pixels per unit.
const WHITE: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><rect width="100" height="100" fill="#ffffff"/></svg>"##;

fn shader(name: &str, color: &str) -> String {
    format!("shader {name} {{\n  stage fragment\n  blend alpha\n  output color = {color}\n}}\n")
}

fn px(img: &image::RgbaImage, x: u32, y: u32) -> [u8; 3] {
    let p = img.get_pixel(x, y);
    [p[0], p[1], p[2]]
}

#[test]
fn a_sprite_with_its_own_shader_sorts_and_blends_like_any_sprite() {
    let red = shader("red", "vec4(1, 0, 0, 1)");
    let nothing = shader("nothing", "vec4(1, 0, 0, 0)");
    // Unlit, and in 2D lighting under a white ambient: the game reported it lit.
    let sun = "(name: \"Sun\", transform: (translation: (0.0, 5.0, 0.0)), \
               matter: PointLight(color: (1.0, 1.0, 1.0), intensity: 1.0, range: 10.0), \
               lit_2d: Some(\"2d\"), light_sun: Some(true), light_shadows: Some(false))";
    for (lit, art_blend) in [("", ""), (", lit_2d: Some(\"2d\")", ""), ("", ", blend: Some(Blend)"), (", lit_2d: Some(\"2d\")", ", blend: Some(Blend)")] {
        let lit = &format!("{lit}{art_blend}");
        // Behind: a red shader sprite under the white art. In front: one that
        // writes nothing, over the art. Both should leave the art white.
        let with = |mut n: String| {
            n.insert_str(n.len() - 1, lit);
            n
        };
        let mut nodes = vec![
            with(sprite("Behind", -1.1, "white.svg", 0, ", shader: Some(\"shaders/red.flsl\")")),
            with(sprite("Art", -1.1, "white.svg", 1, art_blend)),
            // The art alone, to hold the other two to.
            with(sprite("Ref", 0.0, "white.svg", 1, art_blend)),
            with(sprite("Art2", 1.1, "white.svg", 1, art_blend)),
            with(sprite("Over", 1.1, "white.svg", 2, ", shader: Some(\"shaders/nothing.flsl\")")),
        ];
        if lit.contains("lit_2d") {
            nodes.push(sun.to_string());
        }
        let s = scene(&nodes);
        let d = project("shader", &[("art/white.svg", WHITE), ("shaders/red.flsl", &red), ("shaders/nothing.flsl", &nothing), ("scenes/flat.ron", &s)]);
        let Some(img) = shoot(&d, &[]) else { return };
        let (behind, art, over) = (px(&img, 90, 150), px(&img, 200, 150), px(&img, 310, 150));
        eprintln!("lit{lit}: the art {art:?}; over a red shader sprite {behind:?}; under a shader that writes nothing {over:?}");
        let same = |a: [u8; 3]| a.iter().zip(art).all(|(x, y)| x.abs_diff(y) <= 6);
        assert!(art[0] > 60 && !same(px(&img, 2, 2)), "lit{lit}: the art does not show: {art:?}");
        assert!(same(behind), "lit{lit}: a shader sprite on a lower order drew over the art: {behind:?}, the art {art:?}");
        assert!(same(over), "lit{lit}: a shader writing alpha 0 changed the art behind it: {over:?}, the art {art:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// Whether a pixel is the white art, on a background that is not.
fn white(p: [u8; 3]) -> bool {
    p.iter().all(|&c| c > 240)
}

/// How many pixels across the middle row are the white art.
fn lit_run(img: &image::RgbaImage) -> u32 {
    assert!(!white(px(img, 2, 2)), "the background is white: nothing to measure against");
    (0..W).filter(|&x| white(px(img, x, H / 2))).count() as u32
}

#[test]
fn an_svg_from_a_scene_file_is_measured_by_its_width_and_height() {
    // 60×20 as authored, its viewBox a quarter of that: three 20-pixel
    // cells, each a unit at twenty pixels per unit, and drawn five times
    // their authored size (a hundred screen pixels to the unit), so the
    // texture is drawn again bigger than the picture measures.
    let sheet = r##"<svg xmlns="http://www.w3.org/2000/svg" width="60" height="20" viewBox="0 0 15 5"><rect width="15" height="5" fill="#ffffff"/></svg>"##;
    for (cells, want) in [("", 300), (", sheet_cols: 3, sheet_rows: 1", 100)] {
        let s = scene(&[sprite_at_ppu("Sheet", 0.0, "sheet.svg", 0, cells, 20.0)]);
        let d = project("svgsize", &[("art/sheet.svg", sheet), ("scenes/flat.ron", &s)]);
        let Some(img) = shoot(&d, &["--after", "5f"]) else { return };
        let run = lit_run(&img);
        eprintln!("sheet{cells}: {run} pixels across, {want} wanted");
        assert!(run.abs_diff(want) <= 3, "the SVG{cells} drew {run} pixels across where its width/height says {want}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn a_sprite_moved_across_an_empty_view_leaves_no_trail() {
    // Starts at -1.4 and moves a twentieth of a unit a frame: thirty frames
    // on, it is a unit and a half to the right, and where it started is empty.
    let mover = "function update(node, dt)\n  node.x = node.x + 0.05\nend\n";
    for (lit, retro) in [("", false), (", lit_2d: Some(\"2d\")", false), ("", true), (", lit_2d: Some(\"2d\")", true)] {
        let mut n = sprite("Mover", -1.4, "white.svg", 0, "");
        n.insert_str(n.len() - 1, &format!(", scripts: [(kind: \"mover\")]{lit}"));
        let s = scene(&[n]);
        let d = project("trail", &[("art/white.svg", WHITE), ("scripts/mover.lua", mover), ("scenes/flat.ron", &s)]);
        if retro {
            // The template's own pixel-art look: drawn small, scaled up.
            let p = std::fs::read_to_string(d.join("project.ron")).expect("read project.ron");
            std::fs::write(d.join("project.ron"), p.replace("retro: false", "retro: true")).expect("write project.ron");
        }
        let lit = &format!("{lit}{}", if retro { " retro" } else { "" });
        let Some(img) = shoot(&d, &["--after", "30f"]) else { return };
        let bg = px(&img, 2, 2);
        let started = px(&img, 60, 150);
        assert!(!white(bg), "the background is white: nothing to measure against");
        let moved = (150..W).any(|x| white(px(&img, x, H / 2)));
        eprintln!("lit{lit}: background {bg:?}, where it started {started:?}");
        assert!(moved, "the sprite is not where thirty frames took it");
        assert!(
            started.iter().zip(bg).all(|(a, b)| a.abs_diff(b) <= 4),
            "where the sprite started still shows it thirty frames later: {started:?} on {bg:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
