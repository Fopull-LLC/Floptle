//! A model's own maps draw as authored.
//!
//! glTF import used to keep the base colour alone, so every metal-rough,
//! normal, occlusion and emissive map in the file was dropped, and a game had
//! to repeat each one by hand in `object_materials`. The part now draws its
//! file's maps through the same function a hand-set material does.

use floptle_core::math::{DVec3, Quat};
use floptle_core::{Matter, Transform};
use floptle_render::{Projection, RenderCamera};

/// Five 16×16 images — base colour, metal-rough, normal, occlusion, emissive —
/// each with a pattern that shows if it is dropped or swapped.
pub(crate) fn write_maps(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("textures")).unwrap();
    let img = |name: &str, f: &dyn Fn(u32, u32) -> [u8; 4]| {
        let mut im = image::RgbaImage::new(16, 16);
        for (x, y, p) in im.enumerate_pixels_mut() {
            *p = image::Rgba(f(x, y));
        }
        im.save(dir.join("textures").join(name)).unwrap();
    };
    img("base.png", &|x, y| if (x / 4 + y / 4) % 2 == 0 { [200, 180, 150, 255] } else { [90, 110, 160, 255] });
    // Roughness in green, metallic in blue, glTF's packing.
    img("mr.png", &|x, _| [0, 40 + (x * 13) as u8, if x < 8 { 255 } else { 0 }, 255]);
    // Ridges across x: the normal leans left, then right.
    img("normal.png", &|x, _| if (x / 2) % 2 == 0 { [40, 128, 220, 255] } else { [215, 128, 220, 255] });
    img("ao.png", &|_, y| [if y < 8 { 255 } else { 70 }, 0, 0, 255]);
    // A red glow in one corner only.
    img("emit.png", &|x, y| if x >= 10 && y >= 10 { [255, 40, 20, 255] } else { [0, 0, 0, 255] });
}

/// A 2×2 quad facing +Z, its one material naming all five maps.
pub(crate) fn write_gltf(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("models")).unwrap();
    let mut bin: Vec<u8> = Vec::new();
    for p in [[-1.0f32, -1.0, 0.0], [1.0, -1.0, 0.0], [1.0, 1.0, 0.0], [-1.0, 1.0, 0.0]] {
        p.iter().for_each(|v| bin.extend(v.to_le_bytes()));
    }
    for _ in 0..4 {
        [0.0f32, 0.0, 1.0].iter().for_each(|v| bin.extend(v.to_le_bytes()));
    }
    for uv in [[0.0f32, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]] {
        uv.iter().for_each(|v| bin.extend(v.to_le_bytes()));
    }
    for i in [0u16, 1, 2, 0, 2, 3] {
        bin.extend(i.to_le_bytes());
    }
    std::fs::write(dir.join("models/panel.bin"), &bin).unwrap();
    let json = format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],
"nodes":[{{"name":"Panel","mesh":0}}],
"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"NORMAL":1,"TEXCOORD_0":2}},"indices":3,"material":0}}]}}],
"materials":[{{"name":"Hull","pbrMetallicRoughness":{{"baseColorTexture":{{"index":0}},"metallicRoughnessTexture":{{"index":1}},"metallicFactor":0.8,"roughnessFactor":0.9}},
 "normalTexture":{{"index":2,"scale":1.0}},"occlusionTexture":{{"index":3,"strength":1.0}},"emissiveTexture":{{"index":4}},"emissiveFactor":[1.0,1.0,1.0]}}],
"textures":[{{"source":0}},{{"source":1}},{{"source":2}},{{"source":3}},{{"source":4}}],
"images":[{{"uri":"../textures/base.png"}},{{"uri":"../textures/mr.png"}},{{"uri":"../textures/normal.png"}},{{"uri":"../textures/ao.png"}},{{"uri":"../textures/emit.png"}}],
"buffers":[{{"byteLength":{len},"uri":"panel.bin"}}],
"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":48}},{{"buffer":0,"byteOffset":48,"byteLength":48}},{{"buffer":0,"byteOffset":96,"byteLength":32}},{{"buffer":0,"byteOffset":128,"byteLength":12}}],
"accessors":[{{"bufferView":0,"componentType":5126,"count":4,"type":"VEC3","min":[-1,-1,0],"max":[1,1,0]}},
 {{"bufferView":1,"componentType":5126,"count":4,"type":"VEC3"}},
 {{"bufferView":2,"componentType":5126,"count":4,"type":"VEC2"}},
 {{"bufferView":3,"componentType":5123,"count":6,"type":"SCALAR"}}]}}"#,
        len = bin.len()
    );
    std::fs::write(dir.join("models/panel.gltf"), json).unwrap();
}

/// The same five maps, set by hand the way a prefab's `object_materials` sets them.
fn by_hand() -> floptle_core::Material {
    floptle_core::Material {
        texture: Some("textures/base.png".into()),
        shading: floptle_core::Shading::Physical,
        metallic: 0.8,
        roughness: 0.9,
        metallic_map: Some("textures/mr.png".into()),
        roughness_map: Some("textures/mr.png".into()),
        normal_map: Some("textures/normal.png".into()),
        ao_map: Some("textures/ao.png".into()),
        emissive: [1.0, 1.0, 1.0],
        emissive_strength: 1.0,
        emissive_map: Some("textures/emit.png".into()),
        ..Default::default()
    }
}

/// The panel lit from the side, photographed head on, with `override_mat` on its
/// one material (or none: the file's own look).
fn photograph(tag: &str, override_mat: Option<floptle_core::Material>) -> Option<Vec<u8>> {
    let mut ed = crate::offscreen::test_editor_with_gpu()?;
    let dir = std::env::temp_dir().join(format!("floptle-imported-maps-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_maps(&dir);
    write_gltf(&dir);
    ed.project_root = dir.clone();
    assert!(ed.import_model("models/panel.gltf"), "the fixture model did not import");
    let panel = ed.world.spawn();
    ed.world.insert(panel, Transform::IDENTITY);
    ed.world.insert(panel, Matter::Mesh { asset_path: "models/panel.gltf".into() });
    if let Some(m) = override_mat {
        let mut om = std::collections::BTreeMap::new();
        om.insert("Hull".to_string(), m);
        ed.world.insert(panel, floptle_core::ObjectMaterials(om));
    }
    let sun = ed.world.spawn();
    let turn = Quat::from_rotation_y(0.9) * Quat::from_rotation_x(-0.5);
    ed.world.insert(sun, Transform { rotation: turn, ..Transform::IDENTITY });
    ed.world.insert(sun, floptle_core::Light { intensity: 1.2, ..Default::default() });
    let cam = RenderCamera::new(DVec3::new(0.0, 0.0, 2.6), Quat::IDENTITY, Projection::of_camera(1.0, false, 6.0, 0.05, 1000.0));
    // Twice: the first frame uploads the hand-set material's textures.
    let _ = crate::shot::render_frame_pixels(&mut ed, &cam, None, 96, 96, !0, false)?;
    let px = crate::shot::render_frame_pixels(&mut ed, &cam, None, 96, 96, !0, false)?;
    if let Ok(out) = std::env::var("IMPORTED_MAPS_PNG") {
        let _ = image::RgbaImage::from_raw(96, 96, px.clone()).map(|im| im.save(format!("{out}_{tag}.png")));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Some(px)
}

fn mean_diff(a: &[u8], b: &[u8]) -> f64 {
    let sum: u64 = a.iter().zip(b).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64).sum();
    sum as f64 / a.len() as f64
}

/// **A glTF with all five maps draws exactly as the same maps set by hand.**
/// And it is the maps that make the picture: the base colour alone, set by
/// hand, comes out clearly different.
#[test]
fn a_gltfs_own_maps_draw_like_the_same_maps_set_by_hand() {
    let Some(file) = photograph("file", None) else { return };
    let Some(hand) = photograph("hand", Some(by_hand())) else { return };
    let base_only = floptle_core::Material { texture: Some("textures/base.png".into()), ..Default::default() };
    let Some(plain) = photograph("plain", Some(base_only)) else { return };
    let same = mean_diff(&file, &hand);
    let apart = mean_diff(&hand, &plain);
    assert!(apart > 6.0, "the fixture: the maps should change the picture (base colour alone differs by {apart:.2})");
    assert!(same < 0.5, "the file's maps differ from the same maps set by hand by {same:.2} a channel");
    // The emissive map's corner glows red on the panel's lower right (uv 10..16
    // is the right and bottom of the image).
    let at = |px: &[u8], x: usize, y: usize| {
        let i = (y * 96 + x) * 4;
        [px[i], px[i + 1], px[i + 2]]
    };
    let corner = at(&file, 64, 64);
    assert!(corner[0] > corner[1].saturating_add(60), "no red glow where the emissive map has it: {corner:?}");
}

/// **A material's AO map shades its reflection, not only its ambient.** Lit by
/// the sky alone (no sun, no ambient), a rough painted panel shows nothing but
/// its reflection. Its AO map is full in the top half and 70/255 in the bottom
/// half. Before, the map multiplied only the ambient, which is zero here, so
/// both halves reflected the whole bright sky alike: a crease or a shaded
/// recess wore the open sky's sheen, the "washed-out paint" of Solar's home
/// world. Now the occluded half reflects less.
#[test]
fn an_ao_map_damps_the_sky_reflection() {
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle-ao-reflection-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_maps(&dir);
    write_gltf(&dir);
    ed.project_root = dir.clone();
    assert!(ed.import_model("models/panel.gltf"), "the fixture model did not import");
    let panel = ed.world.spawn();
    ed.world.insert(panel, Transform::IDENTITY);
    ed.world.insert(panel, Matter::Mesh { asset_path: "models/panel.gltf".into() });
    let mut om = std::collections::BTreeMap::new();
    om.insert(
        "Hull".to_string(),
        floptle_core::Material {
            shading: floptle_core::Shading::Physical,
            color: [0.8, 0.8, 0.8],
            metallic: 0.0,
            roughness: 0.5,
            ao_map: Some("textures/ao.png".into()),
            ..Default::default()
        },
    );
    ed.world.insert(panel, floptle_core::ObjectMaterials(om));
    // No sun and no ambient: the sky's reflection is the only light.
    let sun = ed.world.spawn();
    ed.world.insert(sun, Transform::IDENTITY);
    ed.world.insert(sun, floptle_core::Light { intensity: 0.0, ambient: [0.0; 3], ..Default::default() });
    let sky = ed.world.spawn();
    ed.world.insert(sky, Transform::IDENTITY);
    ed.world.insert(
        sky,
        Matter::Skybox { color: [0.9, 0.95, 1.0], size: 500.0, texture: None, tint: [1.0; 3], shader: None, shader_params: Default::default() },
    );
    // Seen at a slant, where a reflection is strongest.
    let cam = RenderCamera::new(
        DVec3::new(0.0, 0.0, 2.6),
        Quat::from_rotation_y(0.0),
        Projection::of_camera(1.0, false, 6.0, 0.05, 1000.0),
    );
    let _ = crate::shot::render_frame_pixels(&mut ed, &cam, None, 96, 96, !0, false);
    let Some(px) = crate::shot::render_frame_pixels(&mut ed, &cam, None, 96, 96, !0, false) else { return };
    if let Ok(out) = std::env::var("IMPORTED_MAPS_PNG") {
        let _ = image::RgbaImage::from_raw(96, 96, px.clone()).map(|im| im.save(format!("{out}_ao_reflection.png")));
    }
    let _ = std::fs::remove_dir_all(&dir);
    // The panel fills the middle of the frame; its texture's top rows (full AO)
    // are the upper half on screen.
    let mean = |y0: u32, y1: u32| {
        let mut sum = 0.0;
        let mut n = 0.0;
        for y in y0..y1 {
            for x in 36..60u32 {
                let i = ((y * 96 + x) * 4) as usize;
                sum += px[i] as f64 + px[i + 1] as f64 + px[i + 2] as f64;
                n += 3.0;
            }
        }
        sum / n
    };
    let (open, creased) = (mean(30, 44), mean(52, 66));
    assert!(open > 4.0, "the fixture: the panel reflects no sky at all ({open:.1})");
    assert!(
        creased < open * 0.85,
        "the AO map's occluded half reflected {creased:.1} against {open:.1} for the open half: the map leaves the reflection untouched"
    );
}


/// **A normal map cannot make a surface reflect through itself.** Tilted far
/// enough, a mapped normal reflects the view back behind the panel, into a sky
/// the panel cannot see. A mirror-white metal panel, seen head-on under a
/// bright sky with no other light: its map's left half leans 64 degrees, so
/// the reflection points behind the surface, and its right half leans 20, so
/// the reflection stays in front. Before, the two halves reflected the sky
/// alike.
#[test]
fn a_normal_map_cannot_reflect_through_its_own_surface() {
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle-horizon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_maps(&dir);
    write_gltf(&dir);
    let enc = |n: [f32; 3]| {
        let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        n.map(|c| ((c / l * 0.5 + 0.5) * 255.0).round() as u8)
    };
    let (steep, gentle) = (enc([0.9, 0.0, 0.44]), enc([0.34, 0.0, 0.94]));
    let mut im = image::RgbaImage::new(16, 16);
    for (x, _, p) in im.enumerate_pixels_mut() {
        let c = if x < 8 { steep } else { gentle };
        *p = image::Rgba([c[0], c[1], c[2], 255]);
    }
    im.save(dir.join("textures/tilt.png")).unwrap();
    ed.project_root = dir.clone();
    assert!(ed.import_model("models/panel.gltf"), "the fixture model did not import");
    let panel = ed.world.spawn();
    ed.world.insert(panel, Transform::IDENTITY);
    ed.world.insert(panel, Matter::Mesh { asset_path: "models/panel.gltf".into() });
    let mut om = std::collections::BTreeMap::new();
    om.insert(
        "Hull".to_string(),
        floptle_core::Material {
            shading: floptle_core::Shading::Physical,
            color: [1.0, 1.0, 1.0],
            metallic: 1.0,
            roughness: 0.1,
            normal_map: Some("textures/tilt.png".into()),
            ..Default::default()
        },
    );
    ed.world.insert(panel, floptle_core::ObjectMaterials(om));
    let sun = ed.world.spawn();
    ed.world.insert(sun, Transform::IDENTITY);
    ed.world.insert(sun, floptle_core::Light { intensity: 0.0, ambient: [0.0; 3], ..Default::default() });
    let sky = ed.world.spawn();
    ed.world.insert(sky, Transform::IDENTITY);
    ed.world.insert(
        sky,
        Matter::Skybox { color: [0.9, 0.95, 1.0], size: 500.0, texture: None, tint: [1.0; 3], shader: None, shader_params: Default::default() },
    );
    let cam = RenderCamera::new(DVec3::new(0.0, 0.0, 2.6), Quat::IDENTITY, Projection::of_camera(1.0, false, 6.0, 0.05, 1000.0));
    let _ = crate::shot::render_frame_pixels(&mut ed, &cam, None, 96, 96, !0, false);
    let Some(px) = crate::shot::render_frame_pixels(&mut ed, &cam, None, 96, 96, !0, false) else { return };
    if let Ok(out) = std::env::var("IMPORTED_MAPS_PNG") {
        let _ = image::RgbaImage::from_raw(96, 96, px.clone()).map(|im| im.save(format!("{out}_horizon.png")));
    }
    let _ = std::fs::remove_dir_all(&dir);
    let mean = |x0: u32, x1: u32| {
        let mut sum = 0.0;
        let mut n = 0.0;
        for y in 30..66u32 {
            for x in x0..x1 {
                let i = ((y * 96 + x) * 4) as usize;
                sum += px[i] as f64 + px[i + 1] as f64 + px[i + 2] as f64;
                n += 3.0;
            }
        }
        sum / n
    };
    let (left, right) = (mean(20, 42), mean(54, 76));
    let (through, front) = (left.min(right), left.max(right));
    assert!(front > 40.0, "the fixture: the panel's gentle half reflects no sky ({front:.1})");
    assert!(
        through < front * 0.75,
        "the half whose map points the reflection behind the panel reflected {through:.1} against {front:.1} for the half that reflects in front"
    );
}
