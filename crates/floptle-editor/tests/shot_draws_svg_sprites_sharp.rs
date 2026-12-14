//! **`floptle shot` draws an SVG sprite sharp, however far it is zoomed in.**
//!
//! A vector texture is drawn again at the size a frame shows it. A shot has
//! no frame before its own, and the sprite's texture is first read during
//! that frame, so the picture was taken with the SVG still at its authored
//! size and magnified: an edge eight pixels soft where it should be one.
//!
//! The scene is one 480×360 SVG at 30 pixels per unit (a 16×12-unit level
//! layer), black with a white triangle whose long edge crosses the middle of
//! the view, under an orthographic camera 3 units tall on a 720-pixel-tall
//! picture: 240 screen pixels to a unit, eight per SVG pixel. Across the rows
//! round the middle, the edge's ramp (pixels between a tenth and nine tenths
//! of the way from black to white) is counted, with and without `--after`.

// The `floptle` binary needs the authoring half; see the note at the top of
// `the_json_verbs_emit_only_json.rs`.
#![cfg(feature = "editor-ui")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_floptle")
}

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flshotsvg-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn scaffold(dir: &Path) {
    let out = Command::new(bin())
        .args(["new", &dir.to_string_lossy(), "--template", "platformer"])
        .output()
        .expect("run floptle new");
    assert!(out.status.success(), "scaffold failed: {}", String::from_utf8_lossy(&out.stderr));
}

const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="480" height="360"><rect width="480" height="360" fill="#000000"/><polygon points="0,360 480,0 480,360" fill="#ffffff"/></svg>"##;

const SCENE: &str = r#"(
    name: "level",
    nodes: [
        (
            name: "Camera",
            transform: (translation: (0.0, 0.0, 10.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
            matter: Camera(fov_y: 1.0, active: true, ortho: true, ortho_height: 3.0),
            scripts: [],
        ),
        (
            name: "Level",
            transform: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
            matter: Sprite(ppu: 30.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: (0.5, 0.5)),
            material: Some((texture: Some("art/level.svg"), unlit: true)),
            scripts: [],
        ),
    ],
)
"#;

const W: u32 = 1280;
const H: u32 = 720;

fn shoot(d: &Path, extra: &[&str]) -> Result<image::RgbaImage, String> {
    let out = d.join(format!("level{}.png", extra.join("")));
    let size = format!("{W}x{H}");
    let r = Command::new(bin())
        .args(["shot", &d.to_string_lossy(), "--scene", "level", "--size", &size, "--out", &out.to_string_lossy()])
        .args(extra)
        .output()
        .expect("run shot");
    if !r.status.success() {
        return Err(String::from_utf8_lossy(&r.stderr).into_owned());
    }
    Ok(image::open(&out).expect("a PNG was written").to_rgba8())
}

/// True when this machine cannot render at all, said out loud — no adapter,
/// or one that cannot build the renderer (CI's is OpenGL). Not a failure of
/// the thing under test.
fn cannot_render(why: &str) -> bool {
    let cannot = why.contains("no GPU") || why.contains("could not build the renderer");
    if cannot {
        eprintln!("skipped — this machine cannot render:\n{why}");
    }
    cannot
}

/// The edge's ramp across the 41 rows round the middle: the widest, and the
/// mean, in pixels. Each row has one black-to-white crossing.
fn ramp(img: &image::RgbaImage) -> (usize, f32) {
    let luma = |x: u32, y: u32| img.get_pixel(x, y)[0] as f32;
    let (black, white) = (luma(W / 4, H / 4), luma(W * 3 / 4, H * 3 / 4));
    assert!(white - black > 100.0, "no black and white halves to measure: {black} and {white}");
    let rows: Vec<usize> = (H / 2 - 20..=H / 2 + 20)
        .map(|y| {
            (0..W)
                .filter(|&x| (0.1..0.9).contains(&((luma(x, y) - black) / (white - black))))
                .count()
        })
        .collect();
    let widest = rows.iter().copied().max().unwrap_or(0);
    (widest, rows.iter().sum::<usize>() as f32 / rows.len() as f32)
}

#[test]
fn a_zoomed_in_svg_sprite_is_shot_sharp() {
    let d = temp("level");
    scaffold(&d);
    // The template is pixel art, drawn at 240 rows and scaled up: this is
    // a picture at full resolution, as a vector-art game draws.
    let project = std::fs::read_to_string(d.join("project.ron")).expect("read project.ron");
    assert!(project.contains("retro: true"), "the template is no longer retro; drop this edit");
    std::fs::write(d.join("project.ron"), project.replace("retro: true", "retro: false")).expect("write project.ron");
    std::fs::write(d.join("scenes/level.ron"), SCENE).expect("write the scene");
    std::fs::create_dir_all(d.join("art")).expect("art dir");
    std::fs::write(d.join("art/level.svg"), SVG).expect("write the SVG");

    let still = match shoot(&d, &[]) {
        Ok(i) => i,
        Err(why) => {
            assert!(cannot_render(&why), "shot failed for a reason that is not the adapter:\n{why}");
            let _ = std::fs::remove_dir_all(&d);
            return;
        }
    };
    let played = shoot(&d, &["--after", "5f"]).expect("the played shot");
    for (what, img) in [("the shot", &still), ("the shot --after 5f", &played)] {
        let (widest, mean) = ramp(img);
        eprintln!("{what}: the edge's ramp is {mean:.2} pixels on average, {widest} at most");
        // Drawn at eight times its authored size, the edge is three or so
        // pixels of ramp on a row (the edge leans, and the project smooths
        // edges); magnified from 1x it is over ten.
        assert!(
            mean <= 5.0 && widest <= 7,
            "{what}: the SVG's edge is soft ({mean:.2} pixels on average, {widest} at most) — drawn at its \
             authored size and magnified, not at the size it is shown"
        );
    }
    let _ = std::fs::remove_dir_all(&d);
}
