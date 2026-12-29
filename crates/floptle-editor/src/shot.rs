//! `floptle shot`: what does it look like?
//!
//! Renders a scene to a PNG with no window, through the editor's own
//! offscreen path. The other half of `run`: one says whether the project
//! works, this one says what it looks like.
//!
//! It is `Editor::render_world_into`, the path every view that is not the
//! Scene view comes through: the docked Game panel, camera previews, render
//! targets, the GI bake. `offscreen_draws_the_same_world` holds the editor's
//! two gathers to the same world, since a `shot` that drew a slightly
//! different one would be worse than none; its entire value is being
//! believed.
//!
//! The whole post chain, not the tonemap alone, because post-processing is
//! the project's look: the scene's own `PostProcess` node, the depth-of-field
//! focus resolved against the scene, screen ambient occlusion, any
//! `stage post` shaders it compiled, and the retro presentation, since a
//! pixel-art project composites at its own resolution and upscales. Motion
//! blur needs a previous frame, so a lone picture is left sharp and a
//! `--frames` sequence carries it from its second frame on; the accessibility
//! filters are left out, being one person's display setting.
//!
//! It shows the scene's active camera, the view the game has, or a different
//! one by name with `--camera`. A scene with no camera has no view and says
//! so rather than inventing one; an angle picked by a tool is a picture of the
//! tool's opinion.
//!
//! It renders one frame of an unplayed scene: nothing has moved, no `start`
//! has run. That is the right answer to "what did my edit do", and it is why
//! this is a separate verb from `run`.

use std::path::{Path, PathBuf};

use floptle_core::Matter;
use floptle_render::{Gpu, Projection, RenderCamera};

/// Pick the camera to look through.
fn find_camera(
    ed: &crate::Editor,
    named: Option<&str>,
) -> Option<(floptle_core::Entity, f32, u32, bool, f32)> {
    let mut best: Option<(floptle_core::Entity, f32, u32, bool, f32)> = None;
    for (e, m) in ed.world.query::<Matter>() {
        let Matter::Camera { fov_y, cull_mask, ortho, ortho_height, active, .. } = m else {
            continue;
        };
        let this = (e, *fov_y, *cull_mask, *ortho, *ortho_height);
        match named {
            // By name: an exact match, and nothing else will do.
            Some(want) => {
                if ed.world.get::<floptle_core::Name>(e).is_some_and(|n| n.0 == want) {
                    return Some(this);
                }
            }
            // Otherwise the active one, falling back to the first camera there
            // is — a scene with one inactive camera still has an obvious view,
            // and refusing it would be pedantry.
            None => {
                if *active {
                    return Some(this);
                }
                best.get_or_insert(this);
            }
        }
    }
    // Only the unnamed path ever fills `best` — a named camera either matched
    // above or is not here — so this is the fallback and nothing else.
    best
}

/// Play an already-opened project for `seconds`, and leave it playing.
///
/// `None` means it never entered Play at all. Otherwise the answer is `play_t`
/// — the clock the scripts read, not `steps × DT`, because a step is not a
/// promise that anything moved: a session held at the Play-start terrain hold
/// steps happily with `dt = 0`, and reporting the span that was asked for is
/// how `run` once published sixty seconds of simulation it had not done.
///
/// It does **not** stop afterwards. `toggle_play` restores the
/// scene to how it was authored, which would undo the entire point: the picture
/// is of the live session.
/// Tell the scripts what they are drawing into: the active game camera as it
/// stands this step, projected at the picture's own aspect, in a viewport of
/// the picture's size at the origin. What the Game view feeds every frame —
/// `camera.exists()`, `camera.screenSize()`, `camera.screenRect()` and
/// `camera.worldToScreen` all read it — and what a headless play left unfed,
/// so every HUD that sizes itself from the screen fell back to a guess and a
/// shot could not say whether a layout survives 1440p. `input.mouse()` shares
/// the space by construction: the rect's origin is 0, 0.
pub(crate) fn feed_view(ed: &mut crate::Editor, named: Option<&str>, w: u32, h: u32) {
    let Some((e, fov_y, _, ortho, ortho_height)) = find_camera(ed, named) else { return };
    let wt = floptle_core::world_transform(&ed.world, e);
    let cam = RenderCamera::new(
        wt.translation,
        wt.rotation,
        crate::Editor::camera_projection(&ed.world, e).unwrap_or_else(|| Projection::of_camera(fov_y, ortho, ortho_height, floptle_core::Matter::CAMERA_NEAR, floptle_core::Matter::CAMERA_FAR)),
    );
    let aspect = ed.project.render_aspect(w.max(1) as f32 / h.max(1) as f32);
    ed.game_view_origin = [0.0, 0.0];
    ed.script_host.set_view(floptle_script::ViewInfo {
        view_proj: cam.view_proj(aspect).to_cols_array(),
        cam_world: [cam.world_position.x, cam.world_position.y, cam.world_position.z],
        vp_x: 0.0,
        vp_y: 0.0,
        vp_w: w as f32,
        vp_h: h as f32,
        fov_y: cam.projection.fov_y(),
        ortho_height: cam.projection.ortho_height().unwrap_or(0.0),
        valid: true,
        camera: Some(e.index()),
        proj: cam.proj_matrix(aspect).to_cols_array(),
    });
}

/// Bring the terrain's chunk meshes up to date, as the frame loop does before
/// it draws anything: the field changes, the LOD rings follow the camera, and
/// finished meshes reach the GPU.
///
/// A headless play has no frame loop, so without this every `camera.capture`
/// and render target drawn during `--after` showed the chunks as they were
/// when Play began — coarse rings near the camera, or none — and a planet's
/// sea showed through where the window drew ground. The final picture never
/// showed it, because it settles the meshes on its own before drawing.
fn pump_terrain_meshes(ed: &mut crate::Editor) {
    let full = ed.terrain_gpu_dirty;
    ed.sync_terrain_gpu();
    ed.sync_terrain_palette(false);
    let at = floptle_core::active_camera(&ed.world)
        .map(|e| floptle_core::world_transform(&ed.world, e).translation)
        .unwrap_or(ed.camera.position);
    let at = ed.lod_center(at);
    ed.sync_terrain_meshes(full, at);
}

fn play_for(
    ed: &mut crate::Editor,
    seconds: f32,
    view: (Option<&str>, u32, u32),
    pace: crate::run::Pace,
) -> Option<f32> {
    // How long this is allowed to spend waiting on the background terrain
    // threads, in total: `run`'s budget, so the two hold for the same world.
    // A smaller one ran out on a game that loads a scene mid-play and streams
    // its terrain afresh, and the picture was the loading screen `run` never
    // stops on. A world that never finishes streaming still ends in a picture
    // and a warning rather than in a hang.
    let deadline = floptle_core::time::Instant::now() + crate::run::TERRAIN_BUDGET;

    // **Press Play on a cold world, exactly as `run` does.** Loading the
    // ground around the view first looked like a kindness, but it made a
    // different game: Play's terrain hold never engaged, a script's first
    // ground probe answered a frame or more earlier than under `run`, and a
    // game that sites things off that probe sited them against a world `run`
    // never shows it (a launch pad spawned before its planet was listed in
    // `space.*`, unparented, and the craft fell through). The loop below pumps
    // streaming and waits for the workers each step, so the hold lifts here
    // the same way it lifts there.

    ed.toggle_play();
    if !ed.playing {
        return None;
    }
    // Rounded and never zero: `--after 0.001` asking for no simulation at all
    // would be a confusing way to spell `shot`.
    let steps = crate::run::Span::Seconds(seconds).steps(pace.fps);
    for step in 0..steps {
        // In the loop for the reason `run` documents at length: without it the
        // Play-start terrain hold never lifts, and a held session is a paused
        // one — no fixed tick, so no rails, no physics, and a `dt` of zero
        // handed to every script.
        ed.pump_world_streaming();
        // A headless loop has no wall clock, and the terrain workers need one:
        // without the wait, a world streamed or generated during Play never
        // finishes and the picture is of the loading screen.
        ed.wait_for_terrain_workers(deadline);
        // Before the step, so the first `update` already sees the viewport —
        // and every step, so a camera a script moves is what the next one
        // projects through.
        feed_view(ed, view.0, view.1, view.2);
        let dt = pace.dt(step);
        ed.tick_headless_ui_clock(dt);
        // The frame's input opened and (below) closed as `run` and the
        // windowed frame do it, so a simulated press is `justPressed` for one
        // frame rather than for the rest of the span.
        ed.begin_input_frame(false);
        ed.play_step(dt, true);
        pump_terrain_meshes(ed);
        // Render targets before captures, in the frame loop's order: a capture
        // of a screen wearing `rt:<name>` shows that camera's picture.
        ed.update_render_targets(ed.play_t);
        // `camera.capture` asked for in a shot is answered like in a game,
        // on the next step: the loop has no wall clock, so it waits for the
        // readback as it waits for the terrain workers.
        ed.pump_captures();
        ed.wait_for_captures(deadline);
        // Clears the frame's input edges and drains the script log.
        ed.finish_input_frame();
        // Fold the step into the profiler's history, as `run` does: without
        // it every `perf` reading in a shot was "no frame has completed yet",
        // so `perf.scriptMs` read 0 for every script however long it played.
        ed.end_profile_frame();
        // A script that asked to quit has said the session is over, and stepping
        // past it would photograph a world nobody is in.
        if !ed.playing {
            break;
        }
    }
    Some(ed.play_t)
}

/// What the verb was asked for. A struct rather than eight positional
/// arguments, the same shape `vfx_shot::Args` uses and for the same reason.
pub(crate) struct Args<'a> {
    pub(crate) root: &'a Path,
    pub(crate) scene: Option<&'a str>,
    pub(crate) camera: Option<&'a str>,
    pub(crate) size: (u32, u32),
    pub(crate) out: &'a Path,
    pub(crate) json: bool,
    pub(crate) timing: bool,
    /// `--after`: play the project for this many seconds before drawing.
    ///
    /// `None` is the authored frame — nothing has moved and no `start` has run,
    /// which is the right answer to "what did my edit do". `Some` is the frame a
    /// player would be looking at, which for a game that builds its world at
    /// Runtime is the only one worth photographing: the solar project's scene
    /// file holds a generator, a camera and some UI, so every shot of it was a
    /// bare sphere under a black sky — a true picture of the file and a picture
    /// of nothing anybody plays.
    pub(crate) after: Option<f32>,
    /// `--seed`: pin the game's randomness, so a project that generates its
    /// world produces the same picture twice.
    pub(crate) seed: Option<u32>,
    /// `--no-ui`: the world alone, with no UI layer over it — for a lighting
    /// comparison or a GI preview, where a HUD would be in the way. The
    /// default draws every enabled layer, because a scene whose whole point is
    /// a screen is otherwise photographed as its backdrop.
    pub(crate) no_ui: bool,
    /// `--frames N`: after the first picture, keep playing and draw N−1 more,
    /// one fixed step apart, as `<out stem>-0001.png` … A single frame cannot
    /// show a thing that flickers; a sequence with the world stepping and the
    /// camera moving between frames can, and can be scanned for it.
    pub(crate) frames: u32,
    /// `--every N`: of the sequence, draw and write only every Nth frame;
    /// the world plays every frame between. 1 draws them all.
    pub(crate) every: u32,
    /// `--fps` / `--frame-jitter`: the display the frames are stepped for.
    pub(crate) pace: crate::run::Pace,
    /// `--turn DEG`: yaw the camera by this much over the whole sequence, with
    /// a pitch nod on top — "looking around", which is when the sky flickers
    /// were reported. See `sequence_rotation`. Zero draws the scene's camera.
    pub(crate) turn: f32,
}

/// Run the verb. Returns the process exit code.
/// The editor a shot plays and draws with: the game as a player runs it (no
/// editor tools from packages, no gizmos), its console mirrored to stderr.
pub(crate) fn shot_editor() -> crate::Editor {
    crate::Editor {
        // The game, as a player runs it: no editor tools from packages.
        game_packages_only: true,
        show_gizmos: false,
        console: crate::console::ConsoleState { mirror_to_stderr: true, ..Default::default() },
        // The picture is the game's whole screen, as the player's window is:
        // the game owns the surface, so a simulated pointer or finger
        // (`input.simulate{ mouse | touch }`) lands on its UI. Without it the
        // game had no surface, the pointer was nowhere, and a played shot
        // could lay a menu out at a phone's size but never press a button on it.
        fullscreen_tab: Some(crate::dock::EditorTab::Game),
        ..Default::default()
    }
}

pub(crate) fn run(args: Args) -> i32 {
    let Args { root, scene, camera, size, out, json, timing, after, seed, no_ui, frames, every, turn, pace } = args;
    if !root.join("project.ron").is_file() {
        floptle_say::say_err!("{} is not a project directory (no project.ron)", root.display());
        return 2;
    }
    let (w, h) = (size.0.max(1), size.1.max(1));

    // The GPU first, then the project. The windowed editor loads the scene
    // before it has a device and adopts the GPU-side halves afterwards; here
    // there is no such ordering to satisfy, and doing it this way round means
    // `open_project`'s own model import and paint adoption find a device
    // instead of bailing.
    let gpu = Gpu::headless_hdr(w, h);
    // **A driver that cannot run the engine's shaders is not a defect in the
    // engine, and must not be reported as one.**
    //
    // Without a handler, wgpu's validation failures reach the default one,
    // which panics — and this binary writes a crash report on panic, so a
    // machine whose adapter simply cannot build the renderer told its owner to
    // open a GitHub issue. That is the same shape as `inspect | head` and
    // `--size 20000x20000`, and the third time it has come up.
    //
    // It **exits** rather than recording and carrying on, which is the opposite
    // of what the windowed editor's handler does and is deliberate: there, a
    // person is looking at a window and one bad pass should not take the
    // session down. Here the only output is a picture, and a picture made after
    // a pass failed is a picture that lies. See `Gpu::headless_with`, which
    // installs no handler at all for the same reason in reverse — a probe must
    // never swallow one.
    //
    // **Except when it IS the engine.** A shader that does not parse is broken on
    // every adapter, and on Vulkan, Metal or DirectX 12 the renderer is expected
    // to build: a validation error there is a bug in floptle. Reported in the
    // driver's words, it read to every render test as "this machine cannot
    // render" and they skipped themselves, green, on a renderer that could not
    // draw a line.
    exit_on_render_error(&gpu, "no picture to write");
    // **The Console has to go somewhere.** `run` and `exec` publish theirs as
    // the report; this verb's answer is a picture, so anything the editor says
    // while making it — a scene that failed to load, a device missing the
    // pieces a scene render binds — would be written into a buffer nobody ever
    // reads. That last one is the diagnostic added *because* this verb once
    // wrote a black PNG and exited 0. stderr, so `--json` still owns stdout.
    let mut ed = shot_editor();
    ed.attach_gpu(gpu);
    // `--timing` on a device with no timestamp queries is a request that
    // cannot be met, and saying so beats a PNG with no numbers beside it.
    if timing && ed.gpu_timer.is_none() {
        floptle_say::say_err!(
            "this device has no GPU timestamp queries, so --timing has nothing to measure; \
             the picture is still rendered"
        );
    }
    ed.gpu_timing_headless = timing && ed.gpu_timer.is_some();
    ed.open_project(root.to_path_buf());
    if let Some(s) = scene {
        let Some(path) = crate::inspect::resolve_scene(root, s) else {
            floptle_say::say_err!("no scene called {s} under {}", root.join("scenes").display());
            return 1;
        };
        ed.open_scene_file(&path.to_string_lossy());
    }

    // **Baked global illumination is uploaded by the frame loop, and this has
    // no frame loop.** `open_project` reads the `.fgi` beside the scene and
    // marks it dirty; the upload happens on the next frame the editor draws, so
    // a one-shot render skipped it entirely and photographed a scene with its
    // bounced light missing. That is the same shape as the post chain: an
    // effect absent from a picture whose whole promise is being the editor's.
    ed.refresh_gi();

    // **`--after`: play the world, then photograph it.**
    //
    // `run` has the played world and writes no picture; `shot` writes a picture
    // and has no played world. Neither half was missing — they were just not
    // joined, and a game that builds its world on the first frames of play could
    // therefore not be looked at at all. That matters more than a missing
    // convenience: this project's own working rule is to verify anything visual
    // by rendering a PNG and looking at it, and a runtime-generated game could
    // not follow it.
    //
    // The same fixed `DT` `run` steps by, off the wall clock, so two runs of one
    // project produce the same picture. `pump_world_streaming` is in the loop
    // for the reason `run` documents at length: without it the Play-start
    // terrain hold never lifts, and a held session is a paused one that steps
    // happily with `dt = 0` — it would report the span and simulate none of it.
    if let Some(seconds) = after {
        if let Some(seed) = seed {
            ed.script_host.set_seed(seed);
        }
        let Some(played) = play_for(&mut ed, seconds, (camera, w, h), pace) else {
            floptle_say::say_err!("the project did not enter play mode, so there is nothing to photograph");
            return 1;
        };
        // The clock the scripts themselves read, so the line cannot disagree
        // with them about how much of the span actually ran.
        if !json {
            floptle_say::say_err!("played {played:.2}s before drawing");
        }
        // A prefab spawned late in the span asked for its model on a worker;
        // the picture waits for it rather than leaving the prefab out.
        if !ed.settle_model_imports(std::time::Duration::from_secs(45)) {
            floptle_say::say_err!(
                "warning: models were still importing after 45s — some spawned nodes are \
                 missing from this shot"
            );
        }
    }

    // **After the play span.** A game that switches its own active
    // camera during play must be photographed through the one the game chose,
    // not the one the file did — for a runtime-built world that is the whole
    // point, since the camera that takes over does so on the first frame.
    // `--camera` still names one and still wins.
    let Some((e, fov_y, cull_mask, ortho, ortho_height)) = find_camera(&ed, camera) else {
        match camera {
            Some(name) => floptle_say::say_err!("this scene has no camera called {name}"),
            None => floptle_say::say_err!(
                "this scene has no camera, so there is no view to render — add one, or name \
                 another scene with --scene"
            ),
        }
        return 1;
    };

    let wt = floptle_core::world_transform(&ed.world, e);
    let cam = RenderCamera::new(
        wt.translation,
        wt.rotation,
        crate::Editor::camera_projection(&ed.world, e).unwrap_or_else(|| Projection::of_camera(fov_y, ortho, ortho_height, floptle_core::Matter::CAMERA_NEAR, floptle_core::Matter::CAMERA_FAR)),
    );

    // **Stream the world in before photographing it.** Celestial terrain loads
    // on a background thread and meshes on the frame that follows, and this verb
    // has neither — so every planet drew as its impostor sphere: a smooth ball
    // where the ground, the scattered rock and the base were meant to be. It is
    // the failure this verb can least afford, because the picture still looks
    // like a picture. Anchored on the camera being photographed, since that is
    // the presence in the world here.
    if !ed.settle_world_streaming(wt.translation, std::time::Duration::from_secs(45)) {
        floptle_say::say_err!(
            "warning: the world was still streaming after 45s — some terrain in this \
             shot is drawn as its impostor sphere rather than its surface"
        );
    }
    ed.settle_terrain_gpu();
    // **The fields are resident; now the triangles.** Chunk meshes reach the
    // GPU through the pump the frame loop runs before every draw, and this verb
    // has no frame loop: the collider was live, the character stood on the
    // ground, and the picture showed it standing on the sky — not one chunk had
    // been meshed. Anchored where the frame loop centres terrain detail: the
    // game's `terrain.lodAnchor` when a script named one, else the camera.
    if !ed.settle_terrain_meshes(ed.lod_center(wt.translation), std::time::Duration::from_secs(45)) {
        floptle_say::say_err!(
            "warning: the terrain was still meshing after 45s — some ground in this \
             shot is missing"
        );
    }
    // **Map geometry is authored, not generated — but it still has to reach the
    // GPU somehow.** `sync_map_meshes` (self-heal + triangulate + upload) and
    // `sync_map_paint` (re-attach paint to whatever survived the last edit) are
    // both per-frame housekeeping the windowed editor's `render()` runs before
    // every draw. This verb has no such frame, so without them a level's every
    // `MapMesh` node points at a mesh registry entry that was never built: the
    // walls, floor and ceiling are silently absent and the shot is the props and
    // the character floating over flat grey.
    ed.sync_map_meshes();
    ed.sync_map_paint();
    // **The sky, too.** A Skybox node's `.flsl` is compiled — and its texture
    // uploaded — by the frame loop, on the frame after the scene loads. With
    // no frame loop the sky shader was never compiled, so every shot of a
    // project with a procedural sky photographed the Skybox's plain base
    // colour instead: a flat grey where the game shows clouds, which was
    // indistinguishable from "the sky shader broke". Same shape as the terrain
    // meshes, the map meshes and the baked GI above.
    ed.sync_sky_shader();
    ed.sync_sky_texture();
    // ⏱ `--timing` measures frames the game would actually draw: the first
    // frames pay once for pipeline builds, bakes and uploads, so they are drawn
    // untimed, and the report is each pass's median over several after them.
    let mut timed: Vec<(f32, Vec<(String, f32)>)> = Vec::new();
    // …and the CPU's side of the same frames: what building and submitting
    // them cost, from the profile the game's `perf` reads.
    let mut cpu_timed: Vec<(f32, Vec<(String, f32)>)> = Vec::new();
    // …and what the last of them drew: draws, instances, lights, the
    // textures held, so a benchmark can tell a pass that got slower from one
    // that was handed more to do.
    let mut frame_counts: Option<floptle_core::profile::Counts> = None;
    if ed.gpu_timing_headless {
        ed.gpu_timing_headless = false;
        for _ in 0..TIMING_WARMUP {
            if render_frame_pixels(&mut ed, &cam, Some(e), w, h, cull_mask, !no_ui).is_none() {
                floptle_say::say_err!("no GPU: this machine has no adapter floptle can render on");
                return 1;
            }
        }
        ed.gpu_timing_headless = true;
        ed.script_host.profile().borrow_mut().enable(true);
        for _ in 1..TIMING_FRAMES {
            ed.script_host.profile().borrow_mut().begin_frame();
            if render_frame_pixels(&mut ed, &cam, Some(e), w, h, cull_mask, !no_ui).is_none() {
                return 1;
            }
            cpu_timed.push(cpu_frame(&ed));
            timed.extend(landed_timing(&mut ed));
            frame_counts = Some(ed.script_host.profile().borrow().counts());
        }
        ed.script_host.profile().borrow_mut().enable(false);
    }
    // A sequence is frames a player would see one after another, so it
    // carries motion blur from its second frame on, as the game does.
    if frames > 1 {
        ed.shot_motion = Some(crate::capture::ShotMotion::default());
    }
    let Some(pixels) = render_frame_pixels(&mut ed, &cam, Some(e), w, h, cull_mask, !no_ui) else {
        floptle_say::say_err!("no GPU: this machine has no adapter floptle can render on");
        return 1;
    };
    if ed.gpu_timing_headless {
        timed.extend(landed_timing(&mut ed));
        // The sequence below is pictures, not measurements.
        ed.gpu_timing_headless = false;
    }
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty())
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        floptle_say::say_err!("could not create {}: {e}", parent.display());
        return 1;
    }
    let Some(buf) = image::RgbaImage::from_raw(w, h, pixels) else {
        floptle_say::say_err!("the render came back the wrong size");
        return 1;
    };
    if let Err(e) = buf.save(out) {
        floptle_say::say_err!("could not write {}: {e}", out.display());
        return 1;
    }

    // **The sequence.** The world keeps playing one fixed step per frame and
    // the camera turns, exactly as a player looking around; every frame goes
    // through the same path the first one did, housekeeping included, because
    // the frame loop would have run it and a frame drawn without it is a
    // picture of a different engine.
    let before = (ed.static_rebuilds, ed.occluder_bakes);
    if frames > 1 {
        let stem = out.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let dir = out.parent().map(Path::to_path_buf).unwrap_or_default();
        for i in 1..frames {
            if after.is_some() && ed.playing {
                ed.pump_world_streaming();
                feed_view(&mut ed, camera, w, h);
                // One display frame per picture, so at --fps 144 the sequence
                // is 144 pictures a second of game time.
                let dt = pace.dt(i);
                ed.tick_headless_ui_clock(dt);
                ed.begin_input_frame(false);
                ed.play_step(dt, true);
                pump_terrain_meshes(&mut ed);
                ed.update_render_targets(ed.play_t);
                ed.pump_captures();
                // Clears the frame's input edges and drains the script log.
                ed.finish_input_frame();
            }
            if i % every.max(1) != 0 && i + 1 != frames {
                continue;
            }
            let f = i as f32 / (frames - 1).max(1) as f32;
            // The pose the scene holds THIS frame, so a camera the game moves
            // is photographed where the game put it.
            let live = floptle_core::world_transform(&ed.world, e);
            let pos = live.translation;
            let cam_i = RenderCamera::new(
                pos,
                sequence_rotation(live.rotation, turn, f),
                crate::Editor::camera_projection(&ed.world, e).unwrap_or_else(|| Projection::of_camera(fov_y, ortho, ortho_height, floptle_core::Matter::CAMERA_NEAR, floptle_core::Matter::CAMERA_FAR)),
            );
            ed.settle_terrain_gpu();
            // Centred where the frame loop centres terrain detail, as the first
            // picture is: the game's `terrain.lodAnchor` when it names one.
            ed.settle_terrain_meshes(ed.lod_center(pos), std::time::Duration::from_secs(5));
            ed.sync_map_meshes();
            ed.sync_map_paint();
            ed.sync_sky_shader();
            ed.sync_sky_texture();
            let Some(px) = render_frame_pixels(&mut ed, &cam_i, Some(e), w, h, cull_mask, !no_ui) else {
                return 1;
            };
            let Some(buf) = image::RgbaImage::from_raw(w, h, px) else { return 1 };
            let path = dir.join(format!("{stem}-{i:04}.png"));
            if let Err(e) = buf.save(&path) {
                floptle_say::say_err!("could not write {}: {e}", path.display());
                return 1;
            }
        }
        if !json {
            let drawn = (1..frames).filter(|i| i % every.max(1) == 0 || i + 1 == frames).count();
            floptle_say::say_err!("wrote {drawn} more frames beside it");
        }
    }

    // Per-pass GPU cost, when asked. Absent — not zeroed — when it was not: a
    // `gpu_ms: 0` would read as "free", which is the wrong answer in exactly
    // the shape the `perf` API exists to refuse.
    let gpu_timing: Option<(f32, Vec<(String, f32)>)> = if timing { median_timing(&timed) } else { None };
    let cpu_timing: Option<(f32, Vec<(String, f32)>)> = if timing { median_timing(&cpu_timed) } else { None };
    let measured = format!(
        "median of {} frames, after {TIMING_WARMUP} untimed warm-up frames",
        timed.len()
    );
    // What the sequence rebuilt after the first picture: the work a script
    // can cause per frame that no GPU pass timing shows. Only a sequence has
    // frames after the first to count over.
    let rebuilt = (timing && frames > 1)
        .then(|| (ed.static_rebuilds - before.0, ed.occluder_bakes - before.1));
    if json {
        floptle_say::say!(
            "{}",
            serde_json::json!({
                "ok": true,
                "path": out.to_string_lossy(),
                "width": w,
                "height": h,
                "camera": ed.world.get::<floptle_core::Name>(e).map(|n| n.0.clone()),
                "timing": gpu_timing.as_ref().map(|(total, passes)| serde_json::json!({
                    "measured": measured,
                    "frames": timed.len(),
                    "warmup": TIMING_WARMUP,
                    "gpu_ms": total,
                    "passes": passes
                        .iter()
                        .map(|(l, ms)| serde_json::json!({ "label": l, "ms": ms }))
                        .collect::<Vec<_>>(),
                    "cpu": cpu_timing.as_ref().map(|(total, parts)| serde_json::json!({
                        "cpu_ms": total,
                        "parts": parts
                            .iter()
                            .map(|(l, ms)| serde_json::json!({ "label": l, "ms": ms }))
                            .collect::<Vec<_>>(),
                    })),
                })),
                "counts": frame_counts.filter(|_| timing).map(|c| {
                    let svg = ed.svg_cache_info();
                    serde_json::json!({
                        "nodes": c.nodes,
                        "culled": c.culled,
                        "instances": c.instances,
                        "draws": c.draws,
                        "flat2d": c.flat2d,
                        "lights": c.lights,
                        "lights_dropped": c.lights_dropped,
                        "particles": c.particles,
                        "effects": c.effects,
                        "triangles": c.triangles,
                        "texture_bytes": c.texture_bytes,
                        "encode_passes": c.encode_passes,
                        "encode_draws": c.encode_draws,
                        "lean_draws": c.shader_paths.lean_draws,
                        "full_draws": c.shader_paths.full_draws,
                        "shaders": c.shader_paths.summary(),
                        "svg": {
                            "pictures": svg.pictures,
                            "enlarged": svg.enlarged,
                            "cells": svg.cells,
                            "bytes": svg.bytes,
                            "rerasters": svg.rerasters,
                            "evictions": svg.evictions,
                            "detail": svg.detail,
                        },
                    })
                }),
                "rebuilt": rebuilt.map(|(c, o)| serde_json::json!({
                    "frames": frames - 1,
                    "static_colliders": c,
                    "shadow_occluders": o,
                })),
            })
        );
    } else {
        floptle_say::say!("wrote {} ({w}x{h})", out.display());
        if let Some((total, passes)) = &gpu_timing {
            floptle_say::say!("gpu {total:.2} ms across {} passes at {w}x{h} ({measured}):", passes.len());
            for (label, ms) in passes {
                floptle_say::say!("  {label:<20} {ms:7.3} ms");
            }
        }
        if let Some(c) = frame_counts.filter(|_| timing) {
            let svg = ed.svg_cache_info();
            floptle_say::say!(
                "drew {} draws of {} instances ({} lit in 2D, {} lights, {} particles); textures {:.1} MiB, of them vector pictures {:.1} MiB in {} ({} enlarged, {} redrawn since start)",
                c.draws,
                c.instances,
                c.flat2d,
                c.lights,
                c.particles,
                c.texture_bytes as f64 / 1048576.0,
                svg.bytes as f64 / 1048576.0,
                svg.pictures,
                svg.enlarged,
                svg.rerasters
            );
            floptle_say::say!("shaders: {}", c.shader_paths.summary());
        }
        if let Some((total, parts)) = &cpu_timing {
            floptle_say::say!("cpu {total:.2} ms building and submitting the frame:");
            for (label, ms) in parts {
                floptle_say::say!("  {label:<20} {ms:7.3} ms");
            }
        }
        if let Some((c, o)) = rebuilt {
            floptle_say::say!(
                "over the {} frames after the first: {c} static collider rebuild(s), {o} shadow-occluder \
                 bake(s) (a turned or resized Collidable mesh rebakes its shadow once it holds still)",
                frames - 1
            );
        }
    }
    0
}

/// Frames drawn and thrown away before `--timing` measures anything.
const TIMING_WARMUP: usize = 3;
/// Frames measured; the report is the median of each.
const TIMING_FRAMES: usize = 5;

/// What the CPU spent on the frame just drawn, from the profile: the frame's
/// drawing (`render`, which holds the parts below it) and its scatter, and
/// the parts each names. `total` is the two buckets.
fn cpu_frame(ed: &crate::Editor) -> (f32, Vec<(String, f32)>) {
    use floptle_core::profile::Bucket;
    let mut p = ed.script_host.profile().borrow_mut();
    p.end_frame();
    let Some(f) = p.recent_frames(1).next() else { return (0.0, Vec::new()) };
    let (render, scatter) = (f.bucket(Bucket::Render), f.bucket(Bucket::Scatter));
    let mut out = vec![("render".to_string(), render), ("scatter".to_string(), scatter)];
    out.extend(f.parts.iter().map(|(n, ms)| (n.to_string(), *ms)));
    (render + scatter, out)
}

/// The frame the GPU timer just finished, if its readback has landed (the
/// picture's readback waits on the device, so it has).
fn landed_timing(ed: &mut crate::Editor) -> Option<(f32, Vec<(String, f32)>)> {
    let t = ed.gpu_timer.as_mut()?;
    t.poll();
    Some((t.total_ms(), t.spans().iter().map(|s| (s.label.clone(), s.ms)).collect()))
}

/// The camera rotation for frame fraction `f` (0..=1) of a `--frames` sequence.
/// Without `--turn` it is the scene's own rotation, untouched. With it, a yaw of
/// `turn * f` degrees about world up, and a pitch nod about the camera's own
/// right axis between 10° below and 60° above its forward, three sweeps over the
/// sequence, so the sky and the horizon cross every part of the frame.
fn sequence_rotation(scene: floptle_core::math::Quat, turn: f32, f: f32) -> floptle_core::math::Quat {
    use floptle_core::math::Quat;
    if turn == 0.0 {
        return scene;
    }
    let yaw = Quat::from_rotation_y((turn * f).to_radians());
    let pitch = Quat::from_rotation_x((25.0 + 35.0 * (f * std::f32::consts::TAU * 1.5).sin()).to_radians());
    yaw * scene * pitch
}

/// Each pass's median across the timed frames, in the order the passes ran,
/// and the median total. A pass missing from some frames is the median of the
/// frames it ran in.
fn median_timing(frames: &[(f32, Vec<(String, f32)>)]) -> Option<(f32, Vec<(String, f32)>)> {
    fn median(mut v: Vec<f32>) -> f32 {
        v.sort_by(f32::total_cmp);
        match v.len() {
            0 => 0.0,
            n if n % 2 == 1 => v[n / 2],
            n => 0.5 * (v[n / 2 - 1] + v[n / 2]),
        }
    }
    let first = frames.first()?;
    let total = median(frames.iter().map(|(t, _)| *t).collect());
    let mut labels: Vec<&str> = first.1.iter().map(|(l, _)| l.as_str()).collect();
    for (_, passes) in frames {
        for (l, _) in passes {
            if !labels.contains(&l.as_str()) {
                labels.push(l);
            }
        }
    }
    let passes = labels
        .into_iter()
        .map(|label| {
            let ms = frames.iter().flat_map(|(_, p)| p.iter().filter(|(l, _)| l == label).map(|(_, ms)| *ms));
            (label.to_string(), median(ms.collect()))
        })
        .collect();
    Some((total, passes))
}

/// Draw one frame of `ed`'s world from `cam` and read it back as RGBA8,
/// waiting on the device. The frame itself is [`crate::capture::render_frame_texture`],
/// shared with `camera.capture` and `floptle vfx` so there is one picture of
/// the editor's, not three that drift apart.
///
/// `ui` draws the game's UI as the Game view does: world canvases into the
/// scene before post, every screen-space layer over the finished picture.
/// `false` is the world alone — `shot --no-ui`, and `vfx`,
/// which photographs an effect and has no screen to show.
///
/// `None` means no device — this machine has no adapter floptle can render on.
pub(crate) fn render_frame_pixels(
    ed: &mut crate::Editor,
    cam: &RenderCamera,
    stack_of: Option<floptle_core::Entity>,
    w: u32,
    h: u32,
    cull_mask: u32,
    ui: bool,
) -> Option<Vec<u8>> {
    // Every live render target first, as the window's frame does: without
    // them a material or UI image wearing `rt:<name>` drew white, because the
    // texture was never made.
    ed.update_render_targets(ed.play_t);
    // A frame to the UI as well: its glyph atlas grows and makes room once a
    // frame, and `stage ui` shaders read the time.
    if let Some(uir) = ed.ui_render.as_mut() {
        uir.set_time(ed.play_t);
    }
    // The project's look (era artefacts, Glass), which the window's frame sets
    // and this verb has no frame to set it.
    ed.apply_project_look();
    // A picture has no later frames for a scatter field to fill in over: the
    // frames `--after` played were never drawn, and drawing is when props
    // settle, so the field is settled whole for this one.
    ed.scatter_cache.settle_all = true;
    // …and none for a texture-quality change to finish over either, nor for
    // a streamed picture to arrive on.
    ed.finish_texture_requality();
    ed.ensure_scene_textures();
    ed.finish_texture_stream();
    let mut color = crate::capture::render_frame_texture(ed, cam, stack_of, w, h, cull_mask, ui, true);
    // A vector texture is drawn at the size a frame shows it, which takes a
    // frame to measure. That frame is this one: a scene's textures are first
    // read while it draws, so asking before it whether there are any found
    // none, and the picture showed every SVG at its authored size, magnified.
    // When it asked for any SVG to be drawn bigger, that is done now and the
    // picture taken again.
    if !ed.svg_textures.is_empty() {
        ed.pump_svg_textures();
        if ed.svg_textures.is_drawing() {
            ed.finish_svg_textures();
            color = crate::capture::render_frame_texture(ed, cam, stack_of, w, h, cull_mask, ui, true);
        }
    }
    ed.scatter_cache.settle_all = false;
    let color = color?;
    // The readback waits on the device, which is also what lands the timing
    // query's own readback — `run` polls it after this returns.
    Some(readback(ed.gpu.as_ref()?, &color, w, h))
}

/// Copy the rendered texture back into RGBA8, un-swizzling if the adapter's
/// surface format is bgra.
fn readback(gpu: &Gpu, tex: &wgpu::Texture, w: u32, h: u32) -> Vec<u8> {
    // A texture copy's rows are aligned; the image's are not, so the padding
    // has to come off on the way out or every row after the first lands shifted.
    let padded =
        (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("shot-readback"),
        size: (padded * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("shot-readback") });
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    gpu.queue.submit(Some(enc.finish()));
    buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
    let view = buf.slice(..).get_mapped_range();
    let bgra = matches!(
        gpu.surface_format(),
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    );
    let out = crate::capture::unpad_rgba(&view, w, h, padded, bgra);
    drop(view);
    buf.unmap();
    out
}

/// The largest frame this can render.
///
/// `Gpu::headless_with` asks for `wgpu::Limits::default()`, and that is exactly
/// where the ceiling comes from — so this is the real number for the device this
/// verb creates, not a guess at one.
fn max_side() -> u32 {
    wgpu::Limits::default().max_texture_dimension_2d
}

/// Parse `--size` as `WxH`, or a single number meaning a square.
///
/// The bounds are checked here, not at the texture: `--size 20000x20000`
/// reaching `create_texture` is a wgpu validation panic, and a crash report
/// asking the caller to open a GitHub issue about having asked for a big
/// picture is a mistake in the command line reported as a defect in the
/// engine — the same shape as `inspect | head` panicking on SIGPIPE.
/// `--after`: how long to play before drawing, in seconds.
///
/// `30s`, `1.5s` or a bare `30` are seconds; `900f` is frames, converted at the
/// same fixed rate `run` steps by. Frames are offered because a game tuned to
/// the tick thinks in them, and "the 900th frame" is a more exact thing to ask
/// for than "fifteen seconds" when a step is what moved.
///
/// **Every rejected value is rejected loudly.** A float that is not a number is
/// the shape that costs a session: `nan` passes any comparison written against
/// it and casts to 0, so the verb would play nothing and exit 0 with a picture
/// of the unplayed scene — a confident wrong answer, which is the failure this
/// verb set was built to refuse.
pub(crate) fn parse_after(s: &str) -> Result<f32, String> {
    let t = s.trim();
    let (num, frames) = match t.strip_suffix(['f', 'F']) {
        Some(n) => (n, true),
        None => (t.strip_suffix(['s', 'S']).unwrap_or(t), false),
    };
    let n: f32 = num
        .trim()
        .parse()
        .map_err(|_| format!("--after wants a span like 30s, 1.5s or 900f — not {s:?}"))?;
    if !n.is_finite() || n <= 0.0 {
        return Err(format!(
            "--after {s:?} is not a length of time to play for; ask for something above zero"
        ));
    }
    Ok(if frames { n * crate::run::DT } else { n })
}

pub(crate) fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let bad = || format!("--size wants WxH (say 960x540), not {s:?}");
    let (w, h) = match s.split_once(['x', 'X']) {
        Some((w, h)) => {
            let (Ok(w), Ok(h)) = (w.trim().parse(), h.trim().parse()) else { return Err(bad()) };
            (w, h)
        }
        None => s.trim().parse().map(|n: u32| (n, n)).map_err(|_| bad())?,
    };
    if w == 0 || h == 0 {
        return Err(format!("--size {w}x{h} has no picture in it"));
    }
    let max = max_side();
    if w > max || h > max {
        return Err(format!(
            "--size {w}x{h} is larger than this machine can render — {max} is the limit on \
             either side"
        ));
    }
    Ok((w, h))
}

/// Where a shot lands when the caller did not say.
pub(crate) fn default_out(root: &Path, scene: Option<&str>) -> PathBuf {
    let stem = scene
        .map(|s| Path::new(s).file_stem().map(|f| f.to_string_lossy().into_owned()))
        .unwrap_or_default()
        .unwrap_or_else(|| "scene".into());
    root.join(format!("{stem}.png"))
}

/// Stop the process when the renderer fails validation, saying whose fault it
/// is. `nothing` finishes "so there is …" (`"no picture to write"`).
///
/// On an OpenGL-only adapter some of the engine's pipelines cannot be built at
/// all, and that is the machine, not a defect: exit 1, in the words every
/// render test reads as "skip, this machine cannot render". A shader that does
/// not parse is broken everywhere, and on Vulkan, Metal or DirectX 12 the
/// renderer is expected to build, so there any validation error is a bug in
/// floptle: exit 2, in words no test mistakes for a missing GPU. Reported the
/// first way, a broken shader turned every render test green.
pub(crate) fn exit_on_render_error(gpu: &Gpu, nothing: &'static str) {
    let opengl = gpu.adapter.get_info().backend == wgpu::Backend::Gl;
    gpu.device.on_uncaptured_error(std::sync::Arc::new(move |e: wgpu::Error| {
        if !opengl || e.to_string().contains("parsing error") {
            floptle_say::say_err!(
                "floptle's renderer failed its own validation, so there is {nothing}. This is a \
                 bug in floptle, not in this machine:\n  {e}"
            );
            std::process::exit(2);
        }
        floptle_say::say_err!(
            "this machine's graphics driver could not build the renderer, so there is {nothing}:\n  {e}"
        );
        // A guess, offered as one. It is the cause on every machine this has
        // been seen on — the raster pipeline binds one palette texture to a
        // filtering sampler and a nearest one, which OpenGL forbids — but the
        // handler cannot know that from here, and a confident wrong cause is
        // worse than a hint.
        floptle_say::say_err!(
            "if this machine has only an OpenGL adapter, that is the likely cause: floptle's \
             shaders need Vulkan, Metal or DirectX 12."
        );
        std::process::exit(1);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A hidden root hides the model under it.** A prefab whose model is a
    /// child, hidden by its root, drew the model anyway.
    #[test]
    fn a_hidden_roots_child_model_is_not_drawn() {
        use floptle_core::math::{DVec3, Vec3};
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let root = ed.world.spawn();
        ed.world.insert(root, floptle_core::Transform { translation: DVec3::new(0.0, 0.0, -3.0), ..Default::default() });
        let model = ed.world.spawn();
        ed.world.insert(model, floptle_core::Transform { scale: Vec3::splat(2.0), ..Default::default() });
        ed.world.insert(model, floptle_core::Parent(root));
        ed.world.insert(model, Matter::Primitive { shape: floptle_core::Shape::Cube, color: [0.0, 1.0, 0.0] });
        let cam = RenderCamera::new(DVec3::ZERO, Default::default(), Projection::of_camera(1.0, false, 1.0, 0.05, 300000.0));
        let (w, h) = (64u32, 36u32);
        let centre = |ed: &mut crate::Editor| {
            let px = render_frame_pixels(ed, &cam, None, w, h, u32::MAX, false).expect("no device");
            let i = ((h / 2 * w + w / 2) * 4) as usize;
            (px[i], px[i + 1], px[i + 2])
        };
        let (r, g, b) = centre(&mut ed);
        assert!(g > r + 60 && g > b + 60, "the shown model should be green, got r{r} g{g} b{b}");
        ed.world.insert(root, floptle_core::Visible(false));
        let (r, g, b) = centre(&mut ed);
        assert!(g < r + 30, "hiding the root left its model drawn: r{r} g{g} b{b}");
    }

    /// **A screen wearing a render target shows that camera's picture.** A
    /// camera films a green cube into `rt:mon`; a white-lit quad in front of
    /// the shot's camera wears it. Before render targets were drawn here the
    /// texture never existed and the quad came out white.
    #[test]
    fn a_shot_draws_render_targets() {
        use floptle_core::math::{DVec3, Vec3};
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let camera = |ed: &mut crate::Editor, at: DVec3, target: &str, active: bool| {
            let e = ed.world.spawn();
            ed.world.insert(e, floptle_core::Transform { translation: at, ..Default::default() });
            ed.world.insert(
                e,
                Matter::Camera {
                    fov_y: 1.0,
                    active,
                    target: target.into(),
                    cull_mask: u32::MAX,
                    target_w: 64,
                    target_h: 64,
                    target_hz: 0.0,
                    ortho: false,
                    ortho_height: Matter::ORTHO_HEIGHT,
                    stack: Vec::new(),
                    draws: floptle_core::CameraDraws::default(),
                    post_after: false,
                    near: 0.05,
                    far: 300_000.0,
                },
            );
            e
        };
        // The filmed cube, far off to the side where the shot cannot see it.
        let cube = ed.world.spawn();
        ed.world.insert(
            cube,
            floptle_core::Transform {
                translation: DVec3::new(100.0, 0.0, -3.0),
                scale: Vec3::splat(4.0),
                ..Default::default()
            },
        );
        ed.world.insert(cube, Matter::Primitive { shape: floptle_core::Shape::Cube, color: [0.0, 1.0, 0.0] });
        camera(&mut ed, DVec3::new(100.0, 0.0, 0.0), "mon", false);
        // The screen, filling the shot.
        let screen = ed.world.spawn();
        ed.world.insert(
            screen,
            floptle_core::Transform {
                translation: DVec3::new(0.0, 0.0, -2.0),
                scale: Vec3::new(6.0, 6.0, 0.1),
                ..Default::default()
            },
        );
        ed.world.insert(screen, Matter::Primitive { shape: floptle_core::Shape::Cube, color: [1.0, 1.0, 1.0] });
        ed.world.insert(
            screen,
            floptle_core::Material {
                texture: Some("rt:mon".into()),
                unlit: true,
                ..Default::default()
            },
        );
        let main = camera(&mut ed, DVec3::ZERO, "", true);
        let wt = floptle_core::world_transform(&ed.world, main);
        let cam = RenderCamera::new(wt.translation, wt.rotation, Projection::of_camera(1.0, false, 1.0, 0.05, 300000.0));
        let (w, h) = (64u32, 36u32);
        let px = render_frame_pixels(&mut ed, &cam, Some(main), w, h, u32::MAX, false).expect("no device");
        let i = ((h / 2 * w + w / 2) * 4) as usize;
        let (r, g, b) = (px[i], px[i + 1], px[i + 2]);
        assert!(g > r + 60 && g > b + 60, "the screen shows r{r} g{g} b{b}, not the green its camera films");
    }

    #[test]
    fn a_span_to_play_is_seconds_or_frames_and_never_a_quiet_zero() {
        assert_eq!(parse_after("30"), Ok(30.0), "a bare number is seconds");
        assert_eq!(parse_after("30s"), Ok(30.0));
        assert_eq!(parse_after("1.5S"), Ok(1.5));
        assert_eq!(parse_after(" 30s "), Ok(30.0));
        // Frames, at the same rate `run` steps by.
        assert_eq!(parse_after("60f"), Ok(1.0), "60 frames is a second");
        // 900 × (1/60) does not land exactly on 15 in f32, and pretending it
        // does is how a parser test starts asserting the float's rounding.
        assert!((parse_after("900F").unwrap() - 15.0).abs() < 1e-3);

        // **The values that would otherwise be a confident wrong answer.**
        // `nan` passes every comparison written against it and casts to 0, so
        // the verb would play nothing, photograph the unplayed scene and exit 0
        // — a picture of an empty room presented as a picture of the game.
        for bad in ["nan", "inf", "-inf", "-5", "0", "0s", "soon", "", "30ms"] {
            assert!(parse_after(bad).is_err(), "--after {bad:?} must be refused, not guessed");
        }
        assert!(
            parse_after("soon").unwrap_err().contains("30s"),
            "and the refusal has to show what a span looks like"
        );
    }

    /// **`perf` reads what the played span cost.** `run` folds each step into
    /// the profiler's history; `shot --after` did not, so every reading was
    /// "no frame has completed yet" and `perf.scriptMs` answered 0 for every
    /// script after seconds of play. No GPU, for the reason the test below
    /// gives.
    #[test]
    fn a_played_shot_measures_its_scripts() {
        let d = std::env::temp_dir().join(format!(
            "flshot-perf-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scenes")).unwrap();
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("project.ron"), "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))").unwrap();
        std::fs::write(
            d.join("scripts/busy.lua"),
            "function start() perf.enable(true) end\n\
             function update(node, dt)\n\
             \x20 local s = 0\n\
             \x20 for i = 1, 20000 do s = s + math.sin(i) end\n\
             \x20 total = s\n\
             end\n",
        )
        .unwrap();
        std::fs::write(
            d.join("scenes/first.ron"),
            "(name: \"s\", nodes: [(name: \"Cam\", matter: Camera(active: true)), (name: \"Busy\", scripts: [(kind: \"busy\")])])",
        )
        .unwrap();
        let mut ed = crate::Editor::default();
        ed.open_project(d.clone());
        ed.open_scene_file(&d.join("scenes/first.ron").to_string_lossy());
        play_for(&mut ed, 0.25, (None, 160, 90), crate::run::Pace::default()).expect("the project must enter play mode");
        let cost = ed.script_host.profile().borrow().script("busy");
        assert!(cost.is_some_and(|c| c.ms > 0.0), "perf saw nothing of a script that ran every step: {cost:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `run` had the played world and wrote no picture; `shot`
    /// wrote a picture and had no played world. This is the join.
    ///
    /// The fixture is the case that made the card: a project whose scene file
    /// holds a camera and a generator, and whose world does not exist until it
    /// has run. Photographed as authored it is an empty room — a true picture
    /// of the file and a picture of nothing anybody plays.
    ///
    /// No GPU here on purpose. `shot::run` installs an uncaptured-error handler
    /// that exits the process, which on a machine with only an OpenGL adapter
    /// (CI has one) would take the whole test binary down with it. What is
    /// under test is the join — play first, then look — and that needs no
    /// renderer.
    #[test]
    fn playing_first_is_what_makes_a_generated_world_photographable() {
        let d = std::env::temp_dir().join(format!(
            "flshot-after-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scenes")).unwrap();
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        // Naming the entry scene matters: opening a project that names none
        // builds the starter scene, and the fixture would then be testing the
        // crate-and-ball demo rather than this one.
        std::fs::write(
            d.join("project.ron"),
            "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))",
        )
        .unwrap();
        // The generator: the world it makes does not exist in the file at all,
        // and it hands the view to a camera of its own on the first frame —
        // which is exactly what the reporting project's `planet_camera` does.
        std::fs::write(
            d.join("scripts/gen.lua"),
            "function start()\n\
             \x20 createNode(\"Rock\")\n\
             \x20 createNode(\"Chosen\", function(c)\n\
             \x20   c.position = vec3(0, 2, 9)\n\
             \x20   c:setCamera{ fovY = 1.0, active = true }\n\
             \x20 end)\n\
             end\n",
        )
        .unwrap();
        std::fs::write(
            d.join("scenes/first.ron"),
            "(name: \"s\", nodes: [\
               (name: \"Authored\", matter: Camera(active: true)), \
               (name: \"Gen\", scripts: [(kind: \"gen\")])\
             ])",
        )
        .unwrap();

        let mut ed = crate::Editor::default();
        ed.open_project(d.clone());
        ed.open_scene_file(&d.join("scenes/first.ron").to_string_lossy());

        // As authored: the generated world is simply not there.
        assert!(
            ed.world.query::<floptle_core::Name>().all(|(_, n)| n.0 != "Rock"),
            "the fixture is wrong — the rock must not exist before anything runs"
        );
        let (authored, ..) = find_camera(&ed, None).expect("the file's own camera");

        let played =
            play_for(&mut ed, 0.25, (None, 160, 90), crate::run::Pace::default()).expect("the project must enter play mode");
        assert!(played > 0.0, "the span has to actually simulate — a held session steps at dt=0");

        // …and after playing it is, which is the whole card.
        assert!(
            ed.world.query::<floptle_core::Name>().any(|(_, n)| n.0 == "Rock"),
            "the world a script builds must exist by the time the picture is taken"
        );

        // The camera the game chose, not the one the file did.
        let (chosen, ..) = find_camera(&ed, None).expect("a camera after play");
        assert_ne!(
            chosen, authored,
            "a game that takes over the view must be photographed through its own camera"
        );
        assert_eq!(
            ed.world.get::<floptle_core::Name>(chosen).map(|n| n.0.clone()),
            Some("Chosen".into())
        );

        // …unless --camera names one, which still wins outright.
        let (named, ..) = find_camera(&ed, Some("Authored")).expect("--camera still selects");
        assert_eq!(named, authored);

        // Still playing: stopping would restore the scene and throw away the
        // world that was just built.
        assert!(ed.playing, "the session must be live when the picture is taken");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// **A shot tells its scripts the picture is the viewport.** From the
    /// first `update`, `camera.exists()` is true and `camera.screenRect()` is
    /// `0, 0, W, H` for the `--size` asked — what a HUD sizes itself from, and
    /// what a headless play used to leave at zeros, so no layout could be
    /// checked at 1440p without a window. And `run` still reports none: it
    /// renders nothing, so a camera would be a lie there.
    #[test]
    fn a_shots_play_reports_its_size_as_the_viewport_from_the_first_update() {
        let d = std::env::temp_dir().join(format!(
            "flshot-view-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scenes")).unwrap();
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(
            d.join("project.ron"),
            "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))",
        )
        .unwrap();
        std::fs::write(
            d.join("scripts/hud.lua"),
            "local n = 0\n\
             function update()\n\
             \x20 n = n + 1\n\
             \x20 if n > 2 then return end\n\
             \x20 local x, y, w, h = camera.screenRect()\n\
             \x20 local sw, sh = camera.screenSize()\n\
             \x20 print(\"rect \" .. tostring(camera.exists()) .. \" \" .. x .. \",\" .. y .. \",\" .. w .. \",\" .. h .. \" size \" .. sw .. \",\" .. sh)\n\
             end\n",
        )
        .unwrap();
        std::fs::write(
            d.join("scenes/first.ron"),
            "(name: \"s\", nodes: [\
               (name: \"Cam\", matter: Camera(active: true)), \
               (name: \"Hud\", scripts: [(kind: \"hud\")])\
             ])",
        )
        .unwrap();

        let mut ed = crate::Editor::default();
        ed.open_project(d.clone());
        ed.open_scene_file(&d.join("scenes/first.ron").to_string_lossy());
        play_for(&mut ed, 0.1, (None, 1920, 1080), crate::run::Pace::default()).expect("the project must enter play mode");
        let said: Vec<String> = ed
            .console
            .entries
            .iter()
            .filter(|e| e.msg.starts_with("rect "))
            .map(|e| e.msg.clone())
            .collect();
        assert!(!said.is_empty(), "the script never ran: {:?}", ed.console.entries.iter().map(|e| &e.msg).collect::<Vec<_>>());
        assert_eq!(
            said[0], "rect true 0,0,1920,1080 size 1920,1080",
            "the FIRST update must already see the picture as its viewport"
        );
        if ed.playing {
            ed.toggle_play();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// **A shot's game owns its picture, so a simulated pointer lands on its
    /// UI.** The game had no surface in a shot, the pointer was nowhere, and a
    /// played shot could lay a menu out at a phone's size but never press a
    /// button on it.
    #[test]
    fn a_shots_game_owns_the_picture_so_the_pointer_reaches_its_ui() {
        let ed = shot_editor();
        assert!(ed.game_fullscreen(), "the shot's game is its whole picture");
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        assert!(ed.game_surface_px().is_none(), "an editor with no Game view has no surface");
        ed.fullscreen_tab = shot_editor().fullscreen_tab;
        let (origin, size) = ed.game_surface_px().expect("…and the shot's has one: the whole target");
        assert_eq!(origin, [0.0, 0.0]);
        assert_eq!(size, [64.0, 64.0]);
    }

    /// **One expensive frame does not move the report.** The first frame a
    /// device draws pays for pipeline builds and bakes that no later frame pays;
    /// a median of several, after a warm-up, is what the game costs.
    #[test]
    fn timing_reports_each_passs_median_so_a_one_off_frame_cannot_move_it() {
        let f = |total: f32, opaque: f32, post: Option<f32>| {
            let mut p = vec![("opaque + lighting".to_string(), opaque)];
            p.extend(post.map(|ms| ("post".to_string(), ms)));
            (total, p)
        };
        let frames =
            [f(9.0, 7.0, Some(2.0)), f(180.0, 170.0, Some(10.0)), f(8.0, 6.0, Some(2.0)), f(9.5, 7.5, None), f(8.5, 6.5, Some(2.0))];
        let (total, passes) = median_timing(&frames).unwrap();
        assert_eq!(total, 9.0);
        assert_eq!(passes, vec![("opaque + lighting".to_string(), 7.0), ("post".to_string(), 2.0)]);
        assert!(median_timing(&[]).is_none(), "no frames is no report, not zeros");
    }

    /// **Without `--turn`, a sequence is drawn from the scene's camera.** The
    /// nod used to ride every `--frames` run, so a static camera swung ~40°
    /// between frames and read as a game bug.
    #[test]
    fn a_sequence_without_turn_keeps_the_scenes_camera() {
        use floptle_core::math::{Quat, Vec3};
        let scene = Quat::from_rotation_y(0.7) * Quat::from_rotation_x(-0.2);
        for i in 0..=10 {
            let f = i as f32 / 10.0;
            let r = sequence_rotation(scene, 0.0, f);
            assert!(r.dot(scene).abs() > 1.0 - 1e-6, "frame {f}: turned off the scene camera without --turn");
        }
        // With --turn the nod reaches 60° above the camera's forward.
        let fwd = |q: Quat| q * Vec3::NEG_Z;
        let most = (0..=100)
            .map(|i| fwd(sequence_rotation(Quat::IDENTITY, 90.0, i as f32 / 100.0)).y.asin().to_degrees())
            .fold(f32::MIN, f32::max);
        assert!((most - 60.0).abs() < 0.5, "the documented nod peaks at 60°, got {most}");
    }

    #[test]
    fn a_size_is_wide_by_high_or_a_single_square() {
        assert_eq!(parse_size("960x540"), Ok((960, 540)));
        assert_eq!(parse_size("960X540"), Ok((960, 540)));
        assert_eq!(parse_size(" 512 "), Ok((512, 512)));
        assert!(parse_size("960*540").is_err());
        assert!(parse_size("wide").is_err());
        // A picture with no pixels in it is a typo, not a request.
        assert!(parse_size("0x540").is_err());
        assert!(parse_size("0").is_err());
        // The error names the flag and shows the shape, because the caller that
        // typed this cannot see the source.
        assert!(parse_size("960by540").unwrap_err().contains("960x540"));
    }

    /// **A number too big is a wrong command line, not a crash.**
    ///
    /// It reached `create_texture` before this, and wgpu answers a texture it
    /// cannot make with a panic — which the editor turns into a crash report
    /// asking the caller to file a GitHub issue. Somebody who typed a large
    /// number would have been told the engine was broken.
    #[test]
    fn a_frame_bigger_than_the_device_is_refused_by_name() {
        let max = max_side();
        assert!(parse_size(&format!("{max}x{max}")).is_ok(), "the limit itself is renderable");
        let over = format!("{}x{}", max + 1, max + 1);
        let err = parse_size(&over).unwrap_err();
        assert!(err.contains(&max.to_string()), "the refusal did not say what the limit is: {err}");
        // …and one side over is enough.
        assert!(parse_size(&format!("{}x64", max + 1)).is_err());
        assert!(parse_size(&format!("64x{}", max + 1)).is_err());
    }

    /// A scene holding nothing but a
    /// `MapMesh` box and a camera renders, unfixed, as a perfectly flat clear
    /// color: nothing else in the frame varies it, so "not one uniform color"
    /// is exactly the pixel-coverage floor the card asked for — any pixel that
    /// differs from the corner is the box, and their total absence is the bug.
    /// Built by hand (no project on disk) the way `map_edit`'s own tests build
    /// a `MapMesh` node, so this exercises the same `sync_map_meshes` +
    /// `render_world_into` path `shot::run` does without needing a fixture
    /// project.
    #[test]
    fn a_shot_draws_map_mesh_geometry() {
        let gpu = Gpu::headless_hdr(64, 64);
        // Same skip-gracefully idiom `retro_exempt_water_does_not_share_the_
        // projects_dithered_neutral_entry` uses: a device that cannot build the
        // raster pipeline has nothing to say about whether this test's box drew.
        let failed = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = failed.clone();
        gpu.device.on_uncaptured_error(std::sync::Arc::new(move |e: wgpu::Error| {
            if let Ok(mut s) = sink.lock()
                && s.is_empty()
            {
                *s = e.to_string();
            }
        }));

        let mut ed = crate::Editor::default();
        ed.attach_gpu(gpu);
        if let Some(g) = ed.gpu.as_ref() {
            let _ = g.device.poll(wgpu::PollType::wait_indefinitely());
        }

        fn blank_node() -> floptle_scene::NodeDoc {
            floptle_scene::NodeDoc {
                spring_bones: None,
                cloud_layer: None,
                name: String::new(),
                transform: Default::default(),
                matter: floptle_scene::MatterDoc::Empty,
                scripts: Vec::new(),
                material: None,
                object_materials: Default::default(),
                tint: None,
                tint_rim: None,
                tint_ambient: None,
                rigidbody: None,
                celestial: None,
                mesh_collider: false,
                disabled: false,
                paint: None,
                tex_paint: None,
                terrain_gen: None,
                terrain_fine_paint: None,
                collidable: false,
                trigger: false,
                nav_exclude: false,
                visible: true,
                cast_shadow: true,
                surface_friction: None,
                anim_controller: None,
                particles: None,
                id: None,
                parent_id: None,
                parent: None,
                attachment: None,
                net: None,
                ui_layer: None,
                ui: None,
                audio: None,
                layer: None,
                tags: Vec::new(),
                sorting: None,
                sort_mode: None,
                parallax: None,
                camera_2d: None,
                camera_room: None,
                stream_region: None,
                joint: None,
                lit_2d: None,
                light_layers: Vec::new(),
                shadow_2d: None,
                mask: None,
                light_inner: None,
                light_falloff: None,
                light_shadows: None,
                light_sun: None,
                light_shadow_strength: None,
                light_height: None,
                light_follow_sun: None,
            }
        }

        // The box, dead centre.
        let geo = crate::map_edit::MapShape::Box.mesh(crate::map_edit::MapOpts::default());
        ed.spawn_node(&floptle_scene::NodeDoc {
            matter: floptle_scene::MatterDoc::MapMesh { id: 0, geo: Some(geo) },
            ..blank_node()
        });
        // A camera looking straight down -Z at it.
        ed.spawn_node(&floptle_scene::NodeDoc {
            transform: floptle_scene::TransformDoc {
                translation: [0.0, 0.0, 8.0],
                ..Default::default()
            },
            matter: floptle_scene::MatterDoc::Camera {
                fov_y: 1.0,
                active: true,
                target: String::new(),
                cull_mask: u32::MAX,
                target_w: floptle_core::Matter::TARGET_W,
                target_h: floptle_core::Matter::TARGET_H,
                target_hz: 0.0,
                ortho: false,
                ortho_height: floptle_core::Matter::ORTHO_HEIGHT,
                stack: Vec::new(),
                draws: Default::default(),
                clear: None,
                post_after: false,
                near: floptle_core::Matter::CAMERA_NEAR,
                far: floptle_core::Matter::CAMERA_FAR,
            },
            ..blank_node()
        });
        // Light it — no ambient/intensity means every surface shades to the
        // same black the empty background would already be, which would make
        // this test pass even on the bug it exists to catch.
        let light_e = ed.world.spawn();
        ed.world.insert(
            light_e,
            floptle_core::Light {
                color: [1.0, 1.0, 1.0],
                ambient: [0.6, 0.6, 0.6],
                intensity: 1.5,
                direction: [0.3, -0.7, 0.2],
                ..Default::default()
            },
        );

        // The fix under test: without these, the box's node exists but its
        // geometry was never uploaded to the registry `render_world_into` reads
        // from — see `sync_map_meshes`'s own doc comment.
        ed.sync_map_meshes();
        ed.sync_map_paint();

        if let Ok(why) = failed.lock()
            && !why.is_empty()
        {
            eprintln!("skipped — this machine cannot build the raster pipeline:\n{why}");
            return;
        }
        let Some(gpu_ref) = ed.gpu.as_ref() else { return };
        let (w, h) = (64u32, 64u32);
        // `render_world_into` draws into an HDR target — the raster pipeline is
        // built for one — so this mirrors `shot::run` exactly: an HDR input
        // through `PostStack`, tonemapped down into the sRGB texture that gets
        // read back, rather than drawing straight into an sRGB target the
        // pipeline was never built to hit (a format mismatch, not the bug this
        // test is about).
        let (color, depth) = crate::viewports::offscreen_textures(
            gpu_ref,
            w,
            h,
            "shot-test",
            wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let color_view = color.create_view(&wgpu::TextureViewDescriptor::default());
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
        let mut post = floptle_render::PostStack::new(gpu_ref, w, h);
        post.configure(gpu_ref, w, h, false);
        let cam = RenderCamera::new(
            floptle_core::math::DVec3::new(0.0, 0.0, 8.0),
            floptle_core::math::Quat::IDENTITY,
            Projection::of_camera(1.0, false, floptle_core::Matter::ORTHO_HEIGHT, 0.05, 300_000.0),
        );
        ed.render_world_into(
            post.input_view(),
            &depth_view,
            &cam,
            1.0,
            0.0,
            u32::MAX,
            None,
            (w, h),
            crate::offscreen::OffscreenOpts::default(),
        );
        let look = crate::shading::post_process_uniforms(&ed.world).0;

        let Some(gpu_ref) = ed.gpu.as_ref() else { return };
        if let Ok(why) = failed.lock()
            && !why.is_empty()
        {
            eprintln!("skipped — this machine cannot build the raster pipeline:\n{why}");
            return;
        }
        post.run_with(gpu_ref, &look, None, &color_view, None);
        let pixels = readback(gpu_ref, &color, w, h);
        let (chunks, _) = pixels.as_chunks::<4>();
        let corner = chunks[0];
        let differs = chunks
            .iter()
            .filter(|p| {
                p[0].abs_diff(corner[0]) > 6 || p[1].abs_diff(corner[1]) > 6 || p[2].abs_diff(corner[2]) > 6
            })
            .count();
        assert!(
            differs > 16,
            "the frame is {differs} pixels different from its own corner out of {} — a scene \
             with nothing in it but a MapMesh box and a camera photographed as an empty room \
            ",
            pixels.len() / 4
        );
    }

    #[test]
    fn a_shot_is_named_after_the_scene_it_shows() {
        let root = Path::new("/p");
        assert_eq!(default_out(root, Some("scenes/arena.ron")), root.join("arena.png"));
        assert_eq!(default_out(root, Some("arena")), root.join("arena.png"));
        assert_eq!(default_out(root, None), root.join("scene.png"));
    }
}
