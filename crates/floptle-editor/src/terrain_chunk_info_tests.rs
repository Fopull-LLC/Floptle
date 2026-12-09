//! `terrain.chunkInfo` and `terrain.remeshChunk` through the whole editor:
//! a script asks about the chunk under a point while the game digs it, and
//! reads back whether what is drawn there is older than the ground.

use floptle_core::math::{DVec3, Vec3};
use floptle_core::{Entity, Matter, Name, ScriptInst, Scripts, Transform};

/// Where the probe looks and digs: the top of the mound.
const TOP: [f64; 3] = [2.0, 5.0, 2.0];

const PROBE: &str = r#"
info, want, dig, remesh = nil, false, false, false
function update(node, dt)
  local ground = find("Ground")
  local p = vec3(TOP[1], TOP[2], TOP[3])
  if dig then terrain.dig(p.x, p.y, p.z, 1.5) dig = false end
  if remesh then terrain.remeshChunk(ground, p) remesh = false end
  if want then terrain.chunkInfo(ground, p, function(i) info = i end) end
end
"#;

/// A GPU editor in Play with a mound of terrain named Ground and a probe
/// script, settled: every chunk drawn and nothing left to mesh.
fn mound(tag: &str) -> Option<(crate::Editor, Entity, Entity, std::path::PathBuf)> {
    use floptle_field::{Brush, BrushProfile};
    let mut ed = crate::offscreen::test_editor_with_gpu()?;
    let dir = std::env::temp_dir().join(format!("floptle-chunk-info-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
    let script = format!("TOP = {{ {}, {}, {} }}\n{PROBE}", TOP[0], TOP[1], TOP[2]);
    floptle_vfs::write(dir.join("scripts/probe.lua"), script).unwrap();
    ed.project_root = dir.clone();
    let mut field = floptle_field::ChunkField::new(0.5);
    for _ in 0..20 {
        field.sculpt(Brush::Raise, Vec3::new(2.0, 0.0, 2.0), 5.0, 1.0, BrushProfile::default());
    }
    let ground = ed.world.spawn();
    ed.world.insert(ground, Transform::IDENTITY);
    ed.world.insert(ground, Name("Ground".into()));
    ed.world.insert(ground, Matter::Terrain { id: 5, collision: Default::default() });
    ed.terrains.insert(ground, crate::terrain_edit::EditorTerrain::new(field));
    let probe = ed.world.spawn();
    ed.world.insert(probe, Transform::IDENTITY);
    ed.world.insert(probe, Name("Probe".into()));
    ed.world.insert(probe, Matter::Empty);
    ed.world.insert(probe, Scripts(vec![ScriptInst::new("probe")]));
    ed.toggle_play();
    for _ in 0..600 {
        frame(&mut ed);
        if ed.terrain_render.get(&ground).is_some_and(|r| !r.slots.is_empty() && r.pending.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(ed.terrain_render[&ground].pending.is_empty(), "the mound never finished meshing");
    Some((ed, ground, probe, dir))
}

/// One frame as a game has it: the scripts and the tick, then the terrain's
/// meshing, which answers what the scripts asked.
fn frame(ed: &mut crate::Editor) {
    ed.play_step(1.0 / 60.0, true);
    assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
    ed.sync_terrain_meshes(false, DVec3::new(2.0, 9.0, 2.0));
}

/// The probe's last answer: `(drawn, stale, remesh pending or queued)`.
fn answer(ed: &crate::Editor, probe: Entity) -> Option<(bool, bool, bool)> {
    let env = ed.script_host.instance_env(probe.index(), "probe")?;
    let info: mlua::Table = env.get("info").ok()?;
    let b = |k: &str| info.get::<bool>(k).unwrap();
    Some((b("drawn"), b("stale"), b("remeshPending") || b("queued")))
}

fn set(ed: &crate::Editor, probe: Entity, key: &str) {
    ed.script_host.instance_env(probe.index(), "probe").unwrap().set(key, true).unwrap();
}

/// Frames until `want` holds of the probe's answer, at most a few seconds.
fn until(ed: &mut crate::Editor, probe: Entity, what: &str, want: impl Fn((bool, bool, bool)) -> bool) -> (bool, bool, bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        frame(ed);
        if let Some(a) = answer(ed, probe)
            && want(a)
        {
            return a;
        }
        assert!(std::time::Instant::now() < deadline, "{what}: the probe last read {:?}", answer(ed, probe));
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// **A dug chunk reads stale until its new mesh lands, then current.** In
/// Play a dig goes to the meshing worker and the chunk draws its old mesh
/// meanwhile: `terrain.chunkInfo` says so (stale, a remesh on its way), and
/// once the new mesh is drawn it reads current, with nothing left to come.
#[test]
fn a_dug_chunk_reads_stale_until_its_remesh_lands() {
    let Some((mut ed, ground, probe, dir)) = mound("dig") else { return };
    set(&ed, probe, "want");
    let (drawn, ..) = until(&mut ed, probe, "the settled mound reads current", |(d, s, p)| d && !s && !p);
    assert!(drawn);
    let c = ed.terrain_chunk_info(ground, DVec3::from(TOP)).chunk;
    let mesh_before = ed.terrain_render[&ground].made_at[&c];
    set(&ed, probe, "dig");
    let stale = until(&mut ed, probe, "the dig reads stale", |(_, s, _)| s);
    assert!(stale.2, "a stale chunk with no remesh on its way: the dig's remesh was dropped");
    until(&mut ed, probe, "the remesh lands and the chunk reads current", |(d, s, p)| d && !s && !p);
    assert!(ed.terrain_render[&ground].made_at[&c] > mesh_before, "the chunk read current on the mesh from before the dig");
    let info = ed.terrain_chunk_info(ground, DVec3::from(TOP));
    assert!(info.collider && !info.collision_stale(), "the collider is older than the ground: {info:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A chunk the engine has stopped meaning to mesh reads stale for good,
/// and `terrain.remeshChunk` brings it current.** The voxels under a drawn
/// chunk are written with no remesh asked for, the shape of a bug that
/// leaves old ground drawn: it reads stale with nothing on its way, frame
/// after frame, until the script asks for the chunk again.
#[test]
fn a_forced_remesh_brings_a_forgotten_chunk_current() {
    use floptle_field::{Brush, BrushProfile};
    let Some((mut ed, ground, probe, dir)) = mound("forced") else { return };
    set(&ed, probe, "want");
    until(&mut ed, probe, "the settled mound reads current", |(d, s, p)| d && !s && !p);
    let top = Vec3::new(TOP[0] as f32, TOP[1] as f32, TOP[2] as f32);
    // Written past the record the engine re-meshes from, as a write that
    // forgets to ask for its chunks would be.
    let field = &mut ed.terrains.get_mut(&ground).unwrap().field;
    field.track_writes(false);
    let touched = field.sculpt(Brush::Lower, top, 1.5, 1.0, BrushProfile::default());
    field.take_fresh_writes();
    assert!(!touched.is_empty(), "the fixture: the write changed nothing");
    until(&mut ed, probe, "the unmeshed write reads stale", |(_, s, _)| s);
    for _ in 0..30 {
        frame(&mut ed);
    }
    assert_eq!(answer(&ed, probe), Some((true, true, false)), "the forgotten chunk should stay stale with nothing coming");
    set(&ed, probe, "remesh");
    until(&mut ed, probe, "the forced remesh lands and the chunk reads current", |(d, s, p)| d && !s && !p);
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A dig near a chunk's face re-meshes the neighbour that reads it.** A
/// script digs in chunk 0 a few voxels from its face with chunk -1, writing
/// chunk 0 alone; chunk -1's mesh reads those voxels, so it is meshed again
/// too, and once the meshing settles no drawn chunk is older than the ground.
#[test]
fn a_dig_near_a_face_remeshes_the_neighbour_that_reads_it() {
    let Some((mut ed, ground, probe, dir)) = mound("face") else { return };
    // Seven voxels in from x = 0, on the mound's slope.
    let hit = ed.terrains[&ground].field.raycast(Vec3::new(3.5, 20.0, 3.5), Vec3::NEG_Y, 40.0).expect("the fixture: no ground under the dig");
    let env = ed.script_host.instance_env(probe.index(), "probe").unwrap();
    let top: mlua::Table = env.get("TOP").unwrap();
    for (k, v) in [hit.x, hit.y, hit.z].into_iter().enumerate() {
        top.set(k + 1, v as f64).unwrap();
    }
    let at = DVec3::new(hit.x as f64, hit.y as f64, hit.z as f64);
    let c = ed.terrain_chunk_info(ground, at).chunk;
    let next = [c[0] - 1, c[1], c[2]];
    assert_eq!(c[0], 0, "the fixture: the dig is not in chunk 0");
    let r = &ed.terrain_render[&ground];
    let (dug_before, next_before) = (r.made_at[&c], *r.made_at.get(&next).expect("the fixture: the neighbour is not drawn"));
    let written_before = ed.terrains[&ground].field.chunk_stamp(next);
    set(&ed, probe, "want");
    set(&ed, probe, "dig");
    for _ in 0..600 {
        frame(&mut ed);
        let r = &ed.terrain_render[&ground];
        if r.made_at.get(&c).is_some_and(|&m| m > dug_before) && r.pending.is_empty() && ed.terrain_chunks_dirty.get(&ground).is_none_or(|d| d.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let r = &ed.terrain_render[&ground];
    let field = &ed.terrains[&ground].field;
    assert!(r.made_at[&c] > dug_before, "the dug chunk was not meshed again");
    assert_eq!(field.chunk_stamp(next), written_before, "the fixture: the dig wrote the neighbour too");
    let stale: Vec<_> = r.slots.iter().filter(|(n, (_, lod))| field.mesh_inputs_stamp(**n, 1 << lod) > r.made_at[*n]).map(|(n, _)| *n).collect();
    assert!(stale.is_empty(), "drawn older than the ground after the dig: {stale:?}");
    assert!(r.made_at[&next] > next_before, "the neighbour reading the dig was not meshed again");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A dig a frame meshes its chunks about once, not once a frame.** Each
/// dig asks for the chunks it bit again, and a job a newer one has replaced
/// is dropped where it waits rather than meshed: the workers make about one
/// mesh per chunk for the run of digs, and the last ones land promptly once
/// the digging stops.
#[test]
fn a_dig_every_frame_meshes_its_chunks_about_once() {
    use crate::terrain_edit::{DRAWN_GATHERS, DRAWN_SENT};
    use std::sync::atomic::Ordering::Relaxed;
    let Some((mut ed, ground, probe, dir)) = mound("every-frame") else { return };
    let (sent0, made0) = (DRAWN_SENT.load(Relaxed), DRAWN_GATHERS[0].load(Relaxed));
    let frames = 60;
    for _ in 0..frames {
        set(&ed, probe, "dig");
        frame(&mut ed);
    }
    let stopped = std::time::Instant::now();
    loop {
        frame(&mut ed);
        let r = &ed.terrain_render[&ground];
        if r.pending.is_empty() && ed.terrain_chunks_dirty.get(&ground).is_none_or(|d| d.is_empty()) && ed.terrain_op_job.is_none() {
            break;
        }
        assert!(stopped.elapsed().as_secs() < 30, "the digs' meshes never all landed: {} pending", r.pending.len());
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let landed = stopped.elapsed();
    let (sent, made) = (DRAWN_SENT.load(Relaxed) - sent0, DRAWN_GATHERS[0].load(Relaxed) - made0);
    let c = ed.terrain_chunk_info(ground, DVec3::from(TOP)).chunk;
    let field = &ed.terrains[&ground].field;
    let r = &ed.terrain_render[&ground];
    assert!(field.mesh_inputs_stamp(c, 1) <= r.made_at[&c], "the dug chunk was left older than the ground");
    floptle_say::say_err!("{frames} digs: {sent} drawn jobs sent, {made} meshed; the last landed {landed:?} after the digging stopped");
    assert!(sent >= frames, "the fixture: only {sent} jobs sent for {frames} digs");
    assert!(made * 3 < sent, "{made} of {sent} jobs meshed for {frames} digs: replaced jobs were meshed anyway");
    assert!(landed.as_secs_f32() < 2.0, "the last meshes landed {landed:?} after the digging stopped");
    let _ = std::fs::remove_dir_all(&dir);
}
