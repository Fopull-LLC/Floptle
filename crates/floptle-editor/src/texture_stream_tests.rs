//! Texture streaming (`texture_stream`): only what switched-on nodes wear is
//! loaded, off the frame, and what nothing wears any more is let go of.

use floptle_core::math::DVec3;
use floptle_core::transform::Transform;
use floptle_core::{Disabled, Material, Matter, Name};

fn svg(color: &str) -> String {
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"64\" height=\"32\">\
         <rect width=\"64\" height=\"32\" fill=\"{color}\"/></svg>"
    )
}

fn node(ed: &mut crate::Editor, name: &str, x: f64, texture: &str) -> floptle_core::Entity {
    let e = ed.world.spawn();
    ed.world.insert(e, Transform::from_translation(DVec3::new(x, 0.0, 0.0)));
    ed.world.insert(e, Name(name.into()));
    ed.world.insert(e, Matter::Empty);
    ed.world.insert(e, Material { texture: Some(texture.into()), ..Material::default() });
    e
}

/// One frame's worth of streaming: what is wanted read, decodes collected and
/// uploaded.
fn frame(ed: &mut crate::Editor) {
    ed.frame_no += 1;
    ed.ensure_scene_textures();
    ed.pump_warm();
}

/// Frames until `done` holds, up to ten seconds of workers.
fn until(ed: &mut crate::Editor, what: &str, done: impl Fn(&crate::Editor) -> bool) {
    let t = std::time::Instant::now();
    while !done(ed) {
        assert!(t.elapsed().as_secs() < 10, "timed out waiting for: {what}");
        frame(ed);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn streams_only_switched_on_nodes_and_lets_go_of_the_rest() {
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle_texstream_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    floptle_vfs::create_dir_all(dir.join("art")).unwrap();
    floptle_vfs::write(dir.join("art/a.svg"), svg("#c33")).unwrap();
    floptle_vfs::write(dir.join("art/b.svg"), svg("#3c3")).unwrap();
    ed.project_root = dir.clone();
    ed.project.texture_streaming = Some(true);
    ed.project.texture_unload_seconds = Some(0.0);
    ed.playing = true;
    assert!(ed.texture_streaming(), "on, playing, with a GPU: it streams");

    let a = node(&mut ed, "A", 0.0, "art/a.svg");
    let b = node(&mut ed, "B", 2.0, "art/b.svg");
    ed.world.insert(b, Disabled);

    // The first frame asks for A on a worker and loads nothing itself.
    frame(&mut ed);
    let info = ed.texture_stream_info();
    assert!(info.active && info.on);
    assert_eq!(info.wanted, 1, "only the switched-on node's picture is wanted");
    until(&mut ed, "A's picture to land", |ed| ed.texture_registry.contains_key("art/a.svg"));
    assert!(!ed.texture_registry.contains_key("art/b.svg"), "a switched-off node's picture is never loaded");
    let info = ed.texture_stream_info();
    assert_eq!(info.pending, 0);
    assert_eq!(info.resident, 1);
    assert!(info.resident_bytes > 0);
    assert_eq!(info.loads, 1);
    let a_id = ed.texture_registry["art/a.svg"];

    // Swap which one is on: B comes in, A is let go of (unload after 0 s).
    ed.world.remove::<Disabled>(b);
    ed.world.insert(a, Disabled);
    frame(&mut ed);
    assert!(
        ed.texture_stream.waits_for("art/b.svg", ed.texture_registry.contains_key("art/b.svg")),
        "a node whose picture is on its way waits for it rather than drawing white"
    );
    until(&mut ed, "B's picture to land and A's to go", |ed| {
        ed.texture_registry.contains_key("art/b.svg") && !ed.texture_registry.contains_key("art/a.svg")
    });
    let info = ed.texture_stream_info();
    assert_eq!(info.unloads, 1);
    assert_eq!(info.resident, 1, "only B is held now");

    // A back on: its picture is read again and goes back into the slot it left.
    ed.world.remove::<Disabled>(a);
    until(&mut ed, "A's picture to come back", |ed| ed.texture_registry.contains_key("art/a.svg"));
    assert_eq!(ed.texture_registry["art/a.svg"], a_id, "a returning picture reuses its texture slot");

    // Off again: everything is loaded the ordinary way, and kept.
    ed.project.texture_streaming = Some(false);
    ed.world.insert(b, Disabled);
    frame(&mut ed);
    frame(&mut ed);
    assert!(ed.texture_registry.contains_key("art/b.svg"), "streaming off: nothing is let go of");
    assert!(!ed.texture_stream_info().active);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_radius_keeps_far_nodes_out() {
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle_texstream_r_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    floptle_vfs::create_dir_all(dir.join("art")).unwrap();
    floptle_vfs::write(dir.join("art/near.svg"), svg("#33c")).unwrap();
    floptle_vfs::write(dir.join("art/far.svg"), svg("#cc3")).unwrap();
    ed.project_root = dir.clone();
    ed.project.texture_streaming = Some(true);
    ed.project.texture_stream_radius = Some(20.0);
    ed.playing = true;
    let cam = ed.world.spawn();
    ed.world.insert(cam, Transform::from_translation(DVec3::new(0.0, 0.0, 10.0)));
    ed.world.insert(cam, Name("Camera".into()));
    ed.world.insert(
        cam,
        Matter::Camera {
            fov_y: 1.0,
            active: true,
            target: String::new(),
            cull_mask: u32::MAX,
            target_w: 0,
            target_h: 0,
            target_hz: 0.0,
            ortho: true,
            ortho_height: 10.0,
            stack: Vec::new(),
            draws: floptle_core::CameraDraws::default(),
            post_after: false,
            near: 0.05,
            far: 1000.0,
        },
    );
    node(&mut ed, "Near", 5.0, "art/near.svg");
    let far = node(&mut ed, "Far", 200.0, "art/far.svg");
    until(&mut ed, "the near picture", |ed| ed.texture_registry.contains_key("art/near.svg"));
    for _ in 0..5 {
        frame(&mut ed);
    }
    assert!(!ed.texture_registry.contains_key("art/far.svg"), "beyond the radius: not loaded");
    // The camera jumps beside the far node: it is read at once, not at the next quarter second.
    ed.world.insert(cam, Transform::from_translation(DVec3::new(200.0, 0.0, 10.0)));
    frame(&mut ed);
    assert!(ed.texture_stream_info().wanted >= 1);
    until(&mut ed, "the far picture once the camera is there", |ed| ed.texture_registry.contains_key("art/far.svg"));
    let _ = far;
    let _ = std::fs::remove_dir_all(&dir);
}
