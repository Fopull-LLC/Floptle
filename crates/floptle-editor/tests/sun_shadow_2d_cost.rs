//! **A 2D sun's shadows cost about what a lamp's do.**
//!
//! A sun reaches every pixel, and its shadow is traced a quarter of the
//! screen towards it from each one, one G-buffer read per pixel of the way.
//! Open air never meets a caster, so nearly every pixel walked the whole
//! length: a sun with shadows cost a painted level forty times its lighting
//! without them. The march now steps over squares of the frame with nothing
//! in them that can stop the light, which gives the same answer for far
//! less work.
//!
//! These time the "2D lighting" region of `shot --timing` at 1920×1080 for a
//! level shaped like a real one — a sky, painted ground set to `others`,
//! scattered decoration, rocks that cast, translucent mist, two unshadowed
//! lamps — with the sun's shadows on and off, in the same run, and hold the
//! ratio to a budget, never a duration.
//!
//! Needs a GPU with timestamp queries; without one the test says so and
//! passes, as the other render probes do.

// The `floptle` binary needs the authoring half; see the note at the top of
// `the_json_verbs_emit_only_json.rs`.
#![cfg(feature = "editor-ui")]

use std::path::{Path, PathBuf};
use std::process::Command;

/// Pictures with soft edges, drawn blended as an all-vector game draws its
/// art: a round blob,
/// ground with a wavy top, flat sky and a 35% mist.
fn art(d: &Path) {
    std::fs::create_dir_all(d.join("art")).unwrap();
    let save = |name: &str, w: u32, h: u32, f: &dyn Fn(u32, u32) -> [u8; 4]| {
        image::RgbaImage::from_fn(w, h, |x, y| image::Rgba(f(x, y))).save(d.join("art").join(name)).unwrap();
    };
    save("blob.png", 64, 64, &|x, y| {
        let r = ((x as f32 + 0.5 - 32.0).powi(2) + (y as f32 + 0.5 - 32.0).powi(2)).sqrt();
        [200, 170, 120, ((30.0 - r) / 2.0).clamp(0.0, 1.0).mul_add(255.0, 0.0) as u8]
    });
    save("ground.png", 128, 64, &|x, y| {
        let top = 10.0 + 4.0 * (x as f32 / 9.0).sin();
        [110, 140, 80, ((y as f32 - top) / 2.0).clamp(0.0, 1.0).mul_add(255.0, 0.0) as u8]
    });
    save("sky.png", 8, 8, &|_, _| [120, 150, 200, 255]);
    save("mist.png", 8, 8, &|_, _| [220, 220, 230, 90]);
}

/// A small deterministic generator, so the level is the same in both shots.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, lo: f32, hi: f32) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        lo + (hi - lo) * ((self.0 >> 40) as f32 / (1u64 << 24) as f32)
    }
}

fn level(name: &str, sun_shadows: bool) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flsun2dcost-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("scenes")).unwrap();
    art(&d);
    std::fs::write(
        d.join("project.ron"),
        "(title: Some(\"s\"), entry_scene: Some(\"scenes/first.ron\"), retro: false, \
         translucent_shadows_2d: Some(true), \
         sorting_layers: [\"Default\", \"Sky\", \"Back\", \"Level\", \"Props\", \"Front\"])",
    )
    .unwrap();
    let mut nodes = vec![
        "(name: \"Camera\", transform: (translation: (0.0, 0.0, 10.0)), \
         matter: Camera(fov_y: 1.0, active: true, ortho: true, ortho_height: 20.0))"
            .to_string(),
    ];
    let mut sprite = |name: String, (x, y): (f32, f32), (sx, sy): (f32, f32), tex: &str, layer: &str, order: i32, cast: &str| {
        nodes.push(format!(
            "(name: \"{name}\", transform: (translation: ({x}, {y}, 0.0), scale: ({sx}, {sy}, 1.0)), matter: Sprite(), \
             material: Some((color: (1.0, 1.0, 1.0), texture: Some(\"art/{tex}\"), unlit: true, blend: Some(Blend))), \
             lit_2d: Some(\"2d\"), sorting: Some((\"{layer}\", {order})), shadow_2d: Some(\"{cast}\"))"
        ));
    };
    sprite("Sky".into(), (0.0, 0.0), (40.0, 22.0), "sky.png", "Sky", 0, "off");
    for i in 0..33 {
        let (x, y) = (-18.0 + (i % 11) as f32 * 3.6, -9.0 + (i / 11) as f32 * 4.0);
        sprite(format!("Ground{i}"), (x, y), (4.0, 2.0), "ground.png", "Level", i, "others");
    }
    let mut r = Lcg(7);
    for i in 0..117 {
        let layer = ["Back", "Props", "Front"][i % 3];
        let at = (r.next(-18.0, 18.0), r.next(-10.0, 10.0));
        let size = (r.next(0.6, 2.0), r.next(0.6, 2.0));
        sprite(format!("Deco{i}"), at, size, "blob.png", layer, i as i32, "off");
    }
    for i in 0..20 {
        let at = (r.next(-18.0, 18.0), r.next(-10.0, 10.0));
        sprite(format!("Rock{i}"), at, (1.5, 1.5), "blob.png", "Props", 200 + i, "on");
    }
    for i in 0..4 {
        sprite(format!("Mist{i}"), (-12.0 + i as f32 * 8.0, 4.0), (3.0, 3.0), "mist.png", "Front", 300 + i, "on");
    }
    // Half a radian off noon, so the shadows run on a slant across the frame.
    let (s, c) = (0.25f32.sin(), 0.25f32.cos());
    nodes.push(format!(
        "(name: \"Sun\", transform: (translation: (0.0, 5.0, 0.0), rotation: (0.0, 0.0, {s}, {c})), \
         matter: PointLight(color: (1.0, 0.95, 0.85), intensity: 0.55, range: 10.0), \
         lit_2d: Some(\"2d\"), light_sun: Some(true), light_shadows: Some({sun_shadows}))"
    ));
    for (i, (x, y)) in [(-6.0, -2.0), (7.0, 3.0)].into_iter().enumerate() {
        nodes.push(format!(
            "(name: \"Lamp{i}\", transform: (translation: ({x}, {y}, 0.0)), \
             matter: PointLight(color: (1.0, 0.7, 0.4), intensity: 1.5, range: 6.0), \
             lit_2d: Some(\"2d\"), light_shadows: Some(false))"
        ));
    }
    std::fs::write(
        d.join("scenes/first.ron"),
        format!(
            "(name: \"s\", lighting: (direction: (0.3, 0.8, 0.4), ambient: (0.2, 0.2, 0.2), \
             ambient_2d: (0.35, 0.35, 0.4)), nodes: [{}])",
            nodes.join(",\n")
        ),
    )
    .unwrap();
    d
}

/// The 2D lighting pass's GPU milliseconds, the fastest of three shots: other
/// work on a shared card only ever adds time. `None` when this machine cannot
/// render or cannot time.
fn lighting_ms(d: &Path) -> Option<f64> {
    let one = || -> Option<f64> {
        let r = Command::new(env!("CARGO_BIN_EXE_floptle"))
            .args(["shot", &d.to_string_lossy(), "--size", "1920x1080", "--timing", "--json"])
            .args(["--out", &d.join("shot.png").to_string_lossy()])
            .output()
            .expect("run shot");
        if !r.status.success() {
            let why = String::from_utf8_lossy(&r.stderr);
            assert!(
                why.contains("no GPU") || why.contains("could not build the renderer"),
                "shot failed for a reason that is not the adapter:\n{why}"
            );
            eprintln!("skipped — this machine cannot render:\n{why}");
            return None;
        }
        let out = String::from_utf8_lossy(&r.stdout);
        let v: serde_json::Value = serde_json::from_str(out.trim().lines().last()?).expect("shot --json");
        let Some(passes) = v["timing"]["passes"].as_array() else {
            eprintln!("skipped — this GPU reports no timestamps");
            return None;
        };
        let ms = passes.iter().find(|p| p["label"] == "2D lighting").and_then(|p| p["ms"].as_f64());
        assert!(ms.is_some(), "no \"2D lighting\" region in the timing: {passes:?}");
        ms
    };
    Some(one()?.min(one()?).min(one()?))
}

/// Measured on an RTX 4060 at 1920×1080: the old march ran the sun's shadows
/// at about 18 ms against 0.34 ms without them (over 50x); the skipping march
/// runs them at about 4.1 ms against 0.53 ms (about 8x), most of what is left
/// being traces through the mist.
#[test]
fn a_2d_suns_shadows_cost_about_what_a_lamps_do() {
    let (on, off) = (level("on", true), level("off", false));
    let Some(shadowed) = lighting_ms(&on) else { return };
    let Some(plain) = lighting_ms(&off) else { return };
    for d in [&on, &off] {
        let _ = std::fs::remove_dir_all(d);
    }
    eprintln!("2D lighting: sun shadows on {shadowed:.3} ms, off {plain:.3} ms ({:.1}x)", shadowed / plain.max(0.05));
    assert!(
        shadowed < plain.max(0.05) * BUDGET,
        "a 2D sun's shadows cost {shadowed:.3} ms against {plain:.3} ms without them ({:.1}x)",
        shadowed / plain.max(0.05)
    );
}

/// The growth allowed for the sun's shadows over the same lighting without
/// them: twice the measured ratio, and a third of the old one.
const BUDGET: f64 = 16.0;
