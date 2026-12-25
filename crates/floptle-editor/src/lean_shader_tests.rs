//! **The lean/full shader split is visible, and can be switched off.** The
//! renderer draws buckets of unlit sprites through its lean sprite shader in
//! a frame without fog on its own; `perf.counts()` says how many draws went
//! each way and why the full ones were not lean. `lean_shaders: Some(false)`
//! in project.ron, or `app.setLeanShaders(false)`, draws everything through
//! the full shaders, for comparing the two.

use floptle_core::math::{DVec3, Quat, Vec3};
use floptle_core::profile::ShaderPaths;
use floptle_core::{Matter, Transform};
use floptle_render::{Projection, RenderCamera};

const W: u32 = 64;

struct Stage {
    ed: crate::Editor,
    dir: std::path::PathBuf,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Three sprites, `unlit` or lit as asked, under an orthographic camera,
/// with collection on so the counts are kept.
fn stage(tag: &str, unlit: bool) -> Option<Stage> {
    let mut ed = crate::offscreen::test_editor_with_gpu()?;
    let dir = std::env::temp_dir().join(format!("floptle-lean-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    image::RgbaImage::from_pixel(16, 16, image::Rgba([200, 120, 60, 255])).save(dir.join("art/a.png")).unwrap();
    ed.project_root = dir.clone();
    for i in 0..3 {
        let e = ed.world.spawn();
        ed.world.insert(e, Transform { translation: DVec3::new(i as f64 * 2.0 - 2.0, 0.0, 0.0), scale: Vec3::splat(1.0), ..Transform::IDENTITY });
        ed.world.insert(e, Matter::Sprite { ppu: 16.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
        ed.world.insert(e, floptle_core::Material { texture: Some("art/a.png".into()), unlit, ..Default::default() });
    }
    let _ = ed.ensure_texture("art/a.png");
    ed.script_host.profile().borrow_mut().enable(true);
    Some(Stage { ed, dir })
}

impl Stage {
    /// Draw twice (the first compiles and uploads) and read the split.
    fn paths(&mut self) -> ShaderPaths {
        let cam = RenderCamera::new(DVec3::new(0.0, 0.0, 10.0), Quat::IDENTITY, Projection::of_camera(1.0, true, 8.0, 0.05, 100.0));
        for _ in 0..2 {
            let _ = crate::shot::render_frame_pixels(&mut self.ed, &cam, None, W, W, u32::MAX, false).expect("a frame");
        }
        self.ed.script_host.profile().borrow().counts().shader_paths
    }
}

/// **Unlit sprites draw lean; lit ones full, for being lit; the project's
/// `lean_shaders: Some(false)` makes every draw full, forced.**
#[test]
fn sprites_count_as_lean_or_full_and_the_project_can_force_full() {
    let Some(mut s) = stage("project", true) else { return };
    let p = s.paths();
    assert!(p.lean_draws >= 1 && p.lean_instances >= 3, "unlit sprites did not draw lean: {p:?}");
    assert_eq!(p.full_draws, 0, "an unlit sprite drew full: {p:?}");

    s.ed.project.lean_shaders = Some(false);
    let p = s.paths();
    assert_eq!(p.lean_draws, 0, "{p:?}");
    assert!(p.full_instances >= 3, "{p:?}");
    assert_eq!(p.full_because.forced, p.full_draws, "every full draw should be forced: {p:?}");
    assert!(p.summary().starts_with("lean 0 / full "), "{}", p.summary());

    let Some(mut lit) = stage("lit", false) else { return };
    let p = lit.paths();
    assert!(p.full_because.lit >= 1, "a lit sprite was not counted full for being lit: {p:?}");
    assert_eq!(p.full_because.forced + p.full_because.fog, 0, "{p:?}");
}

/// **`lean_shaders` reads from project.ron, and `app.setLeanShaders(false)`
/// from a script forces the full shaders for the run.**
#[test]
fn the_project_setting_parses_and_a_script_forces_full_shaders() {
    let Some(mut s) = stage("script", true) else { return };
    std::fs::write(s.dir.join("project.ron"), "(title: Some(\"l\"), lean_shaders: Some(false))").unwrap();
    assert_eq!(floptle_scene::load_project(&s.dir.join("project.ron")).lean_shaders, Some(false));
    std::fs::write(s.dir.join("project.ron"), "(title: Some(\"l\"))").unwrap();
    assert_eq!(floptle_scene::load_project(&s.dir.join("project.ron")).lean_shaders, None, "the default should be unset (on)");

    assert!(s.paths().full_draws == 0, "unlit sprites drew full before any script asked");
    std::fs::write(
        s.dir.join("scripts/ab.lua"),
        "function start() before = app.leanShaders() app.setLeanShaders(false) after = app.leanShaders() end\n",
    )
    .unwrap();
    let e = s.ed.world.spawn();
    s.ed.world.insert(e, Transform::IDENTITY);
    s.ed.world.insert(e, floptle_core::Scripts(vec![floptle_core::ScriptInst::new("ab")]));
    s.ed.push_app_info();
    let scripts = s.dir.join("scripts");
    s.ed.script_host.run(&mut s.ed.world, &scripts, 1.0 / 60.0, 0.0);
    assert!(s.ed.script_host.errors().is_empty(), "{:?}", s.ed.script_host.errors());
    s.ed.apply_app_requests();
    let env = s.ed.script_host.instance_env(e.index(), "ab").unwrap();
    let (before, after): (bool, bool) = (env.get("before").unwrap(), env.get("after").unwrap());
    assert_eq!((before, after), (true, false));
    assert_eq!(s.ed.project.lean_shaders, Some(false), "the script's switch did not reach the project for the run");
    let p = s.paths();
    assert_eq!(p.lean_draws, 0, "{p:?}");
    assert!(p.full_because.forced >= 1 && p.full_because.forced == p.full_draws, "{p:?}");
}
