//! **A render target can start from transparent, and a UI image wearing it
//! shows the panel behind what it filmed.**
//!
//! A portrait camera (a face in a dialogue box, an item spinning in an
//! inventory slot) films one thing into `rt:<name>`, and the UI lays that
//! over a panel. Before a camera could choose its clear, the target always
//! started from the sky, or with the sky off from the skybox's solid colour,
//! so the portrait came out as a coloured square over the panel. With
//! `clear = (0, 0, 0, 0)` the picture keeps its alpha: the panel shows around
//! the filmed cube, and the cube itself is drawn.

// The `floptle` binary needs the authoring half; see the note at the top of
// `the_json_verbs_emit_only_json.rs`.
#![cfg(feature = "editor-ui")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_floptle")
}

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flshotrtclear-{name}-{}", std::process::id()));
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

/// The game's camera at the origin; far off to the side, a portrait camera
/// filming a small red cube into `rt:portrait` with no sky and the `clear`
/// given; and a screen UI layer (one design unit to a pixel at 320×180)
/// whose script lays the portrait over a blue panel.
fn scene(clear: &str) -> String {
    format!(
        r#"(
    name: "portrait",
    nodes: [
        (
            name: "Camera",
            transform: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
            matter: Camera(fov_y: 1.0, active: true),
            scripts: [],
        ),
        (
            name: "PortraitCam",
            transform: (translation: (100.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
            matter: Camera(fov_y: 1.0, active: false, target: "portrait", target_w: 64, target_h: 64, draws: (sky: false){clear}),
            scripts: [],
        ),
        (
            name: "Face",
            transform: (translation: (100.0, 0.0, -4.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
            matter: Primitive(shape: Cube, color: (1.0, 0.0, 0.0)),
            scripts: [],
        ),
        (
            name: "Dialogue",
            transform: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)),
            matter: Empty,
            scripts: [(kind: "dialogue", enabled: true, params: [])],
            ui_layer: Some((design_height: 180.0, reference_width: 320.0, scale_mode: MatchHeight, match_wh: 0.5, z: 0, enabled: true, space: Screen, canvas_scale: 0.01, nav_wrap: true, tooltip_delay: 0.35)),
        ),
    ],
)
"#
    )
}

const SCRIPT: &str = "function start(node)\n\
  ui.make(node, { \"box\", pin = \"topLeft\", w = 120, h = 120, pad = 0, fill = \"#0000ff\",\n\
    { \"image\", texture = \"rt:portrait\", w = 120, h = 120 } })\n\
end\n";

fn shoot(d: &Path) -> Result<image::RgbaImage, String> {
    let out = d.join("portrait.png");
    let r = Command::new(bin())
        .args(["shot", &d.to_string_lossy(), "--scene", "portrait", "--size", "320x180", "--after", "5f"])
        .args(["--out", &out.to_string_lossy()])
        .output()
        .expect("run shot");
    if !r.status.success() {
        return Err(String::from_utf8_lossy(&r.stderr).into_owned());
    }
    Ok(image::open(&out).expect("a PNG was written").to_rgba8())
}

/// True when this machine cannot render at all, said out loud. Not a failure
/// of the thing under test.
fn cannot_render(why: &str) -> bool {
    let cannot = why.contains("no GPU") || why.contains("could not build the renderer");
    if cannot {
        eprintln!("skipped — this machine cannot render:\n{why}");
    }
    cannot
}

fn is_blue(p: &image::Rgba<u8>) -> bool {
    p[2] > 180 && p[0] < 60 && p[1] < 60
}

fn is_red(p: &image::Rgba<u8>) -> bool {
    p[0] > p[1] + 60 && p[0] > p[2] + 60
}

#[test]
fn a_portrait_that_clears_to_transparent_shows_the_panel_behind_it() {
    let d = temp("clear");
    scaffold(&d);
    std::fs::write(d.join("scripts/dialogue.lua"), SCRIPT).expect("write the script");

    // As before: no clear, so the target starts from the skybox's colour and
    // the panel is covered.
    std::fs::write(d.join("scenes/portrait.ron"), scene("")).expect("write the scene");
    let before = match shoot(&d) {
        Ok(i) => i,
        Err(why) => {
            assert!(cannot_render(&why), "shot failed for a reason that is not the adapter:\n{why}");
            let _ = std::fs::remove_dir_all(&d);
            return;
        }
    };
    assert!(is_red(before.get_pixel(60, 60)), "the filmed cube is not in the portrait: {:?}", before.get_pixel(60, 60));
    assert!(
        !is_blue(before.get_pixel(6, 6)),
        "without a clear the panel already showed through: {:?}",
        before.get_pixel(6, 6)
    );

    std::fs::write(d.join("scenes/portrait.ron"), scene(", clear: Some((0.0, 0.0, 0.0, 0.0))"))
        .expect("write the scene");
    let after = shoot(&d).expect("the clear shot");
    for (x, y) in [(6, 6), (113, 6), (6, 113), (113, 113)] {
        let p = after.get_pixel(x, y);
        assert!(is_blue(p), "({x},{y}) is {p:?}: the panel does not show around the portrait");
    }
    let p = after.get_pixel(60, 60);
    assert!(is_red(p), "the filmed cube is gone from the transparent portrait: {p:?}");

    let _ = std::fs::remove_dir_all(&d);
}
