//! Sky light through a window in 2D (board #70, part 2).
//!
//! A 2D light set to follow the sun, with a rect shape over the opening in an
//! interior's wall, must fall as a **shaft**: a band of light along the sun's
//! travel, as wide wherever it is measured, shaped by the wall around the
//! opening, in the sun's colour, and dark when the sun is off. All of it on
//! the real frame: the scene is a world of sprites drawn by the editor's own
//! gather and 2D light pass.
//!
//! `FLOPTLE_WINDOW_PNG=<dir>` writes each shot there.

use floptle_core::math::{DVec3, Quat, Vec3};
use floptle_core::{Matter, Transform};
use floptle_render::{Projection, RenderCamera};

const W: u32 = 256;
/// The camera's view is 16 units tall and as wide, so 16 pixels a unit.
const ORTHO: f32 = 16.0;

/// The pixel a world point lands on.
fn px_of(x: f32, y: f32) -> (u32, u32) {
    (((x + 8.0) * 16.0) as u32, ((8.0 - y) * 16.0) as u32)
}

fn rgb(px: &[u8], x: f32, y: f32) -> [f32; 3] {
    let (u, v) = px_of(x, y);
    let i = ((v * W + u) * 4) as usize;
    [px[i] as f32, px[i + 1] as f32, px[i + 2] as f32]
}

fn luma(c: [f32; 3]) -> f32 {
    c[0] * 0.3 + c[1] * 0.59 + c[2] * 0.11
}

fn sprite(ed: &mut crate::Editor, at: DVec3, scale: Vec3, grey: f32, casts: bool) {
    let e = ed.world.spawn();
    ed.world.insert(e, Transform { translation: at, scale, ..Transform::IDENTITY });
    ed.world.insert(e, Matter::Sprite { ppu: 32.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
    ed.world.insert(e, floptle_core::Material {
        texture: Some("textures/white.png".into()),
        color: [grey; 3],
        ..Default::default()
    });
    if casts {
        ed.world.insert(e, floptle_core::Shadow2D(floptle_core::Cast2D::Yes));
    }
}

/// The room: a grey backdrop, a wall at x = -4 half a unit thick with an
/// opening from y = 2 to 4, a sun outside (on a layer the room does not use,
/// so only the window brings its light in), and the window light: a 0.5 × 3
/// rect over the opening, bigger than it, following the sun. `open` = the
/// opening is there at all; [`Room::sun`] sets the sun's colour, strength
/// and turn about Z (45° travels down and to the right).
struct Room {
    ed: crate::Editor,
    sun: floptle_core::Entity,
    dir: std::path::PathBuf,
}

fn room(open: bool) -> Option<Room> {
    let mut ed = crate::offscreen::test_editor_with_gpu()?;
    let dir = std::env::temp_dir().join(format!("floptle-window-light-{}-{}", open, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("textures")).unwrap();
    image::RgbaImage::from_pixel(32, 32, image::Rgba([255, 255, 255, 255])).save(dir.join("textures/white.png")).unwrap();
    ed.project_root = dir.clone();

    let lighting = ed.world.spawn();
    ed.world.insert(lighting, floptle_core::Light { ambient_2d: [0.15, 0.15, 0.15], shadows: false, ..Default::default() });

    sprite(&mut ed, DVec3::ZERO, Vec3::new(20.0, 20.0, 1.0), 0.7, false);
    if open {
        // Below the opening (y -8..2) and above it (y 4..10).
        sprite(&mut ed, DVec3::new(-4.0, -3.0, 0.1), Vec3::new(0.5, 10.0, 1.0), 0.3, true);
        sprite(&mut ed, DVec3::new(-4.0, 7.0, 0.1), Vec3::new(0.5, 6.0, 1.0), 0.3, true);
    } else {
        sprite(&mut ed, DVec3::new(-4.0, 0.0, 0.1), Vec3::new(0.5, 20.0, 1.0), 0.3, true);
    }

    let c = ed.world.spawn();
    ed.world.insert(c, Transform::from_translation(DVec3::new(0.0, 0.0, 10.0)));
    ed.world.insert(c, Matter::Camera {
        fov_y: 1.0,
        active: true,
        target: String::new(),
        cull_mask: u32::MAX,
        target_w: 0,
        target_h: 0,
        target_hz: 0.0,
        ortho: true,
        ortho_height: ORTHO,
        stack: Vec::new(),
        draws: floptle_core::CameraDraws::default(),
        post_after: false,
        near: 0.05,
        far: 1000.0,
    });

    let lamp = |color: [f32; 3], range: f32, shape: floptle_core::LightShape| Matter::PointLight {
        color,
        intensity: 1.0,
        range,
        shadows: Default::default(),
        shape,
        spot_angle: floptle_core::OMNI_ANGLE,
        spot_softness: 0.25,
        fog: 1.0,
    };
    let sun = ed.world.spawn();
    ed.world.insert(sun, Transform::IDENTITY);
    ed.world.insert(sun, lamp([1.0; 3], 10.0, Default::default()));
    ed.world.insert(sun, floptle_core::Lighting2D {
        mode: floptle_core::Lit2D::Yes,
        sun: true,
        layers: vec!["Outside".into()],
        ..Default::default()
    });

    let window = ed.world.spawn();
    ed.world.insert(window, Transform::from_translation(DVec3::new(-4.0, 3.0, 0.5)));
    ed.world.insert(window, lamp([1.0; 3], 30.0, floptle_core::LightShape::Rect { width: 0.5, height: 3.0, two_sided: false }));
    ed.world.insert(window, floptle_core::Lighting2D { mode: floptle_core::Lit2D::Yes, follow_sun: true, ..Default::default() });
    let _ = ed.ensure_texture("textures/white.png");
    Some(Room { ed, sun, dir })
}

impl Room {
    fn sun(&mut self, color: [f32; 3], intensity: f32, degrees: f32) {
        let s = self.sun;
        if let Some(Matter::PointLight { color: c, intensity: k, .. }) = self.ed.world.get_mut::<Matter>(s) {
            *c = color;
            *k = intensity;
        }
        self.ed.world.insert(s, Transform { rotation: Quat::from_rotation_z(degrees.to_radians()), ..Transform::IDENTITY });
    }

    fn shot(&mut self, tag: &str) -> Vec<u8> {
        let cam = RenderCamera::new(DVec3::new(0.0, 0.0, 10.0), Quat::IDENTITY, Projection::of_camera(1.0, true, ORTHO, 0.05, 1000.0));
        let _ = crate::shot::render_frame_pixels(&mut self.ed, &cam, None, W, W, u32::MAX, false).expect("a frame");
        let px = crate::shot::render_frame_pixels(&mut self.ed, &cam, None, W, W, u32::MAX, false).expect("a frame");
        if let Ok(out) = std::env::var("FLOPTLE_WINDOW_PNG") {
            let _ = image::RgbaImage::from_raw(W, W, px.clone()).map(|im| im.save(format!("{out}/window_{tag}.png")));
        }
        px
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// How many pixels along the row at height `y`, right of the wall, are lit
/// well above the room's ambient `floor`.
fn lit_run(px: &[u8], y: f32, floor: f32) -> usize {
    let (_, v) = px_of(0.0, y);
    let (from, _) = px_of(-3.5, y);
    (from..W)
        .filter(|&u| {
            let i = ((v * W + u) * 4) as usize;
            luma([px[i] as f32, px[i + 1] as f32, px[i + 2] as f32]) > floor + 20.0
        })
        .count()
}

/// **A window lets the sun in as a shaft.** Under a sun travelling down and
/// to the right, the floor of the room along the line back through the
/// opening is lit and the floor beside it is at ambient; the lit band is as
/// wide near the window as far from it (a shaft, not a lamp's cone); the wall
/// the window rect overlaps stops the part of it that would pass through
/// brick; it is the sun's colour, warm or blue; it goes dark when the sun is
/// off; it turns when the sun turns; and a wall with no opening lets nothing
/// in.
#[test]
fn a_window_lets_the_sun_in_as_a_shaft() {
    let Some(mut r) = room(true) else { return };
    // A warm afternoon sun at 45°.
    r.sun([1.0, 0.55, 0.25], 1.0, 45.0);
    let warm = r.shot("warm");
    let (shaft, beside, through_wall) = (rgb(&warm, -1.0, 0.0), rgb(&warm, -1.0, -3.0), rgb(&warm, -1.0, -1.3));
    let far = rgb(&warm, 2.0, -3.0);
    let (near_run, far_run) = (lit_run(&warm, 0.0, luma(beside)), lit_run(&warm, -4.0, luma(beside)));
    floptle_say::say!(
        "warm: shaft {shaft:?}, far down it {far:?}, beside {beside:?}, behind the wall {through_wall:?}; \
         lit run {near_run} px at y=0, {far_run} px at y=-4"
    );
    assert!(luma(shaft) > luma(beside) + 40.0, "the shaft is lit: {shaft:?} vs beside {beside:?}");
    assert!(luma(far) > luma(beside) + 20.0, "and still lit further down it: {far:?} vs {beside:?}");
    assert!(
        (luma(through_wall) - luma(beside)).abs() < 3.0,
        "the wall the window rect overlaps stops it: {through_wall:?} vs ambient {beside:?}"
    );
    // The opening is 2 tall and the wall 0.5 thick, so a 45° shaft crosses
    // any row 1.5 units (24 px) wide, near the window or far from it.
    assert!((18..=30).contains(&near_run), "a band one opening wide: {near_run} px");
    assert!(near_run.abs_diff(far_run) <= 3, "as wide far from the window as near it: {near_run} vs {far_run} px");
    assert!(shaft[0] > shaft[2] + 40.0, "a warm sun makes a warm shaft: {shaft:?}");

    // A blue sky instead: the same shaft, the other colour.
    r.sun([0.3, 0.5, 1.0], 1.0, 45.0);
    let blue = r.shot("blue");
    let b = rgb(&blue, -1.0, 0.0);
    floptle_say::say!("blue: shaft {b:?}");
    assert!(b[2] > b[0] + 40.0, "a blue sun makes a blue shaft: {b:?}");

    // Night: the sun off.
    r.sun([1.0, 0.55, 0.25], 0.0, 45.0);
    let night = r.shot("night");
    let (n, nb) = (rgb(&night, -1.0, 0.0), rgb(&night, -1.0, -3.0));
    floptle_say::say!("night: shaft {n:?}, beside {nb:?}");
    assert!((luma(n) - luma(nb)).abs() < 3.0, "the window is dark with the sun off: {n:?} vs {nb:?}");

    // The sun higher, 30° off straight down: the shaft turns with it. The
    // line back from (-1.69, -1) meets the opening at 30° and the wall at 45°.
    r.sun([1.0, 0.55, 0.25], 1.0, 30.0);
    let high = r.shot("high");
    let h = rgb(&high, -1.69, -1.0);
    let was = rgb(&warm, -1.69, -1.0);
    floptle_say::say!("turned: at (-1.69, -1) {h:?} under a 30° sun, {was:?} under 45°");
    assert!(luma(h) > luma(was) + 40.0, "the shaft follows the sun round: {h:?} vs {was:?}");
    drop(r);

    // Shutters closed: the same window light over a wall with no opening.
    let Some(mut shut) = room(false) else { return };
    shut.sun([1.0, 0.55, 0.25], 1.0, 45.0);
    let closed = shut.shot("closed");
    let (c, cb) = (rgb(&closed, -1.0, 0.0), rgb(&closed, -1.0, -3.0));
    floptle_say::say!("closed: where the shaft was {c:?}, beside {cb:?}");
    assert!((luma(c) - luma(cb)).abs() < 3.0, "a wall with no opening lets nothing in: {c:?} vs {cb:?}");
}

impl Room {
    /// The Lighting node's 2D shadow settings.
    fn lighting_2d(&mut self, shadows: bool, step: f32) {
        let e = self.ed.world.query::<floptle_core::Light>().next().map(|(e, _)| e).expect("a Lighting node");
        if let Some(l) = self.ed.world.get_mut::<floptle_core::Light>(e) {
            l.shadows_2d = shadows;
            l.shadow_step_2d = step;
        }
    }

    /// Make every caster `thick` units wide.
    fn walls(&mut self, thick: f32) {
        let casters: Vec<_> = self.ed.world.query::<floptle_core::Shadow2D>().map(|(e, _)| e).collect();
        for e in casters {
            if let Some(t) = self.ed.world.get_mut::<Transform>(e) {
                t.scale.x = thick;
            }
        }
    }
}

/// **The Lighting node's 2D shadows switch and step reach every 2D light.**
/// Behind a wall with no opening, the window light is stopped by the wall's
/// shadow; with the Lighting node's 2D shadows off, no light marches a
/// shadow, so the same light comes through the brick. The step spaces the
/// march's samples: a wall thinner than it is stepped over and leaks, and
/// the same wall at one pixel a sample holds.
#[test]
fn the_lighting_nodes_2d_shadow_settings_reach_every_light() {
    let Some(mut r) = room(false) else { return };
    r.sun([1.0, 0.55, 0.25], 1.0, 45.0);
    let on = r.shot("shadows_on");
    let (c, cb) = (rgb(&on, -1.0, 0.0), rgb(&on, -1.0, -3.0));
    assert!((luma(c) - luma(cb)).abs() < 3.0, "with 2D shadows on the wall stops the light: {c:?} vs {cb:?}");

    r.lighting_2d(false, 1.0);
    let off = r.shot("shadows_off");
    let (o, ob) = (rgb(&off, -1.0, 0.0), rgb(&off, -1.0, -3.0));
    floptle_say::say!("2D shadows off: behind the wall {o:?}, beside {ob:?}");
    assert!(luma(o) > luma(ob) + 40.0, "with 2D shadows off nothing is stopped: {o:?} vs {ob:?}");

    // A wall a pixel and a half thick: held at one pixel a sample, stepped
    // over at eight.
    r.walls(0.1);
    r.lighting_2d(true, 1.0);
    let fine = r.shot("step_1");
    let floor = luma(rgb(&fine, -1.0, -3.0));
    let held = lit_run(&fine, 0.0, floor);
    r.lighting_2d(true, 8.0);
    let coarse = r.shot("step_8");
    let leaked = lit_run(&coarse, 0.0, floor);
    floptle_say::say!("thin wall: {held} px lit at a 1 px step, {leaked} px at an 8 px step");
    assert!(held <= 2, "a thin wall holds at one pixel a sample: {held} px lit");
    assert!(leaked >= 10, "the step spaces the samples, so a thin wall leaks at eight: {leaked} px lit");
}
