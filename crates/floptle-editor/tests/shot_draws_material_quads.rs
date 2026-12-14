//! **A shape a script draws with a material is a surface in the world.**
//!
//! `draw.quad(..., { material = "Stripes" })` and `draw.tri(..., { material =
//! "Glow" })` are drawn through the ordinary mesh path, by the project
//! material named: its `.flsl` surface shader paints them, and the scene's
//! depth test still stands in front of them. Guarded on pixels of a real
//! `floptle shot`:
//!
//! - a quad whose material's shader paints blue where `u < 0.5` and red past
//!   it: both colours are in the picture, each on its own half, which nothing
//!   but the shader reading the quad's own UVs can produce;
//! - a green block standing in front of the red half stays green;
//! - a triangle drawn with an unlit yellow material with no shader is yellow.

// The `floptle` binary needs the authoring half; see the note at the top of
// `the_json_verbs_emit_only_json.rs`.
#![cfg(feature = "editor-ui")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_floptle")
}

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flshotmatquad-{name}-{}", std::process::id()));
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

/// Blue where u is under a half, red past it.
const STRIPES: &str = "shader stripes {\n  stage fragment\n  let s = step(0.5, uv.x)\n  output color = vec4(s, 0, 1 - s, 1)\n}\n";

/// A camera at the origin looking down −Z, a green block 3 units out in front
/// of the right of the view, and an empty node carrying the script.
const SCENE: &str = r#"(
    name: "matquad",
    nodes: [
        (
            name: "Camera",
            transform: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
            matter: Camera(fov_y: 1.0, active: true),
            scripts: [],
        ),
        (
            name: "Block",
            transform: (translation: (1.5, -0.5, -3.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (0.6, 2.0, 0.2)),
            matter: Primitive(shape: Cube, color: (0.0, 1.0, 0.0)),
            scripts: [],
        ),
        (
            name: "Puddle",
            transform: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
            matter: Empty,
            scripts: [(kind: "puddle", enabled: true, params: [])],
        ),
    ],
)
"#;

/// Five units out a unit is ~16.5 px on a 160×90, fov 1.0 picture: the quad
/// spans x −4..4 (about 14..146 px) and y −2..1 (about 78..29 px), its u
/// running 0..1 left to right; the triangle sits above it around y = 2
/// (about 12 px).
const SCRIPT: &str = "function lateUpdate(node, dt)\n\
  draw.quad('', -4,-2,-5,  4,-2,-5,  4,1,-5,  -4,1,-5,  1,1,1, 1, { material = 'Stripes' })\n\
  draw.tri(-1,1.5,-5,  1,1.5,-5,  0,2.6,-5,  1,1,1, { material = 'materials/Glow.ron', uv = { 0,0, 1,0, 0.5,1 } })\n\
end\n";

fn shoot(d: &Path, extra: &[&str]) -> Result<image::RgbaImage, String> {
    let out = d.join(format!("matquad{}.png", extra.join("")));
    let r = Command::new(bin())
        .args(["shot", &d.to_string_lossy(), "--scene", "matquad", "--size", "160x90", "--out", &out.to_string_lossy()])
        .args(extra)
        .output()
        .expect("run shot");
    if !r.status.success() {
        return Err(String::from_utf8_lossy(&r.stderr).into_owned());
    }
    if let Ok(keep) = std::env::var("FLOPTLE_KEEP_SHOT") {
        let _ = std::fs::copy(&out, keep);
    }
    Ok(image::open(&out).expect("a PNG was written").to_rgba8())
}

fn is_red(p: &image::Rgba<u8>) -> bool {
    p[0] > 200 && p[1] < 60 && p[2] < 60
}

fn is_blue(p: &image::Rgba<u8>) -> bool {
    p[2] > 200 && p[0] < 60 && p[1] < 60
}

fn is_green(p: &image::Rgba<u8>) -> bool {
    p[1] > 100 && p[1] > p[0] + 40 && p[1] > p[2] + 40
}

fn is_yellow(p: &image::Rgba<u8>) -> bool {
    p[0] > 200 && p[1] > 200 && p[2] < 60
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

#[test]
fn a_quad_drawn_with_a_material_wears_its_shader_and_stays_behind_what_is_in_front() {
    let d = temp("stripes");
    scaffold(&d);
    std::fs::write(d.join("scenes/matquad.ron"), SCENE).expect("write the scene");
    std::fs::write(d.join("scripts/puddle.lua"), SCRIPT).expect("write the script");
    std::fs::create_dir_all(d.join("shaders")).expect("shaders dir");
    std::fs::write(d.join("shaders/stripes.flsl"), STRIPES).expect("write the shader");
    std::fs::create_dir_all(d.join("materials")).expect("materials dir");
    std::fs::write(d.join("materials/Stripes.ron"), "(shader: Some(\"shaders/stripes.flsl\"))\n")
        .expect("write the material");
    std::fs::write(d.join("materials/Glow.ron"), "(color: (1.0, 1.0, 0.0), unlit: true)\n").expect("write the material");

    // Scripts run only under --after: the unplayed picture has no quad.
    let unplayed = match shoot(&d, &[]) {
        Ok(i) => i,
        Err(why) => {
            assert!(cannot_render(&why), "shot failed for a reason that is not the adapter:\n{why}");
            let _ = std::fs::remove_dir_all(&d);
            return;
        }
    };
    for (x, y) in [(40, 60), (100, 60)] {
        let p = unplayed.get_pixel(x, y);
        assert!(!is_red(p) && !is_blue(p), "({x},{y}) is {p:?} without the script running");
    }

    let played = shoot(&d, &["--after", "5f"]).expect("the played shot");
    // The shader, reading the quad's UVs: blue on the left half, red on the right.
    for (x, y) in [(25, 40), (50, 70), (70, 35)] {
        let p = played.get_pixel(x, y);
        assert!(is_blue(p), "({x},{y}) is {p:?} — the quad's left half is not its shader's blue");
    }
    for (x, y) in [(90, 40), (100, 70), (140, 35)] {
        let p = played.get_pixel(x, y);
        assert!(is_red(p), "({x},{y}) is {p:?} — the quad's right half is not its shader's red");
    }
    // Off the quad, the picture is the scene's.
    for (x, y) in [(5, 45), (155, 45), (40, 85)] {
        assert_eq!(played.get_pixel(x, y), unplayed.get_pixel(x, y), "({x},{y}) changed off the quad");
    }
    // The depth test: the green block stands 2 units in front of the red half.
    let p = played.get_pixel(121, 55);
    assert!(is_green(p), "(121,55) is {p:?} — the quad painted over the block standing in front of it");
    // The triangle, by the unlit yellow material named by its path.
    let p = played.get_pixel(80, 14);
    assert!(is_yellow(p), "(80,14) is {p:?} — the triangle is not its material's yellow");

    let _ = std::fs::remove_dir_all(&d);
}
