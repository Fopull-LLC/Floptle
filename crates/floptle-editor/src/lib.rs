// **Without the editor half, the editor's own helpers are unreachable by
// construction** — not wrong, just not compiled into a game. Several hundred
// functions, consts and types are in that position, and gating each one would
// bury the seams that actually matter (the ones marked `#[cfg(feature =
// "editor-ui")]` below) under mechanical noise. So the player configuration
// allows it, and only it: the editor build keeps every warning it ever had,
// which is the build the workspace gate compiles.
#![cfg_attr(not(feature = "editor-ui"), allow(dead_code, unused_imports))]

//! # Floptle Editor
//!
//! The authoring application — an egui shell over a live wgpu viewport
//!. It renders the World **loaded from a `.ron` scene** with the
//! engine's PS1/retro look, and lets you select an object, move it, and save.
//!
//! ## Why this is a library
//!
//! It is the editor and the engine: the World, the script host, the physics
//! sim, the renderer and the play loop all live on [`Editor`], and
//! [`Editor::play_step`] — the whole of Play mode — touches neither the GPU nor
//! egui. Three hosts drive that same code rather than reimplementing it: the
//! editor binary (`floptle`), the headless verbs (`floptle run`, `floptle
//! shot`), and the standalone player (`floptle-player`), which builds this
//! crate with `--no-default-features` so no editor UI is compiled into a
//! shipped game at all.
//!
//! A second implementation of "play the game" would drift from the one the
//! editor shows you, and the difference would only ever be found by a player.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use floptle_core::time::{Instant, SystemTime};

use floptle_core::math::{DVec3, Vec2, Vec3};
use floptle_core::transform::Transform;
use floptle_core::{Entity, Material, Matter, World};
use floptle_script::ScriptHost;
use floptle_render::{
    FlyCamera, Gpu, Grid, Input, MeshId, Outline, Raster, Raymarch, Retro,
};
use floptle_scene::{
    MatterDoc, ProjectConfigDoc, SceneDoc,
};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Window, WindowId};

// Animation: editor-side glue (registries, binding, extraction, advance) and the
// animation UI (Inspector panels, controller graph window, Animating tab). New
// subsystems live in their own modules — main.rs only wires them in.
#[cfg(feature = "editor-ui")]
mod agents_guide;
mod opening;
mod anim;
mod app_settings;
mod surface;
mod touch;
mod tick_blend;
mod frame_log;
mod frame_pace;
mod model_textures;
#[cfg(feature = "editor-ui")]
mod bake;
mod decals;
#[cfg(feature = "editor-ui")]
mod doctor;
#[cfg(feature = "editor-ui")]
mod ship;
#[cfg(feature = "editor-ui")]
mod cloud_collections;
mod cloud_layers;
#[cfg(feature = "editor-ui")]
mod cloud_layer_ui;
#[cfg(feature = "editor-ui")]
mod anim_ui;
#[cfg(feature = "editor-ui")]
mod anim_curves;
#[cfg(feature = "editor-ui")]
mod aseprite;
#[cfg(feature = "editor-ui")]
mod ase_file;
#[cfg(feature = "editor-ui")]
mod ase_sync;
#[cfg(feature = "editor-ui")]
mod level_import;
#[cfg(feature = "editor-ui")]
mod level_apply;
mod assets;
// **The machine's speakers and its microphone**, both of which a dedicated
// server has none of. Gated with `devices` rather than stubbed: a null
// AudioEngine that accepts `play` and does nothing is the silent-failure shape
// this engine keeps getting bitten by, and a server that cannot compile a call
// to it is telling the truth.
#[cfg(feature = "devices")]
mod audio;
#[cfg(feature = "devices")]
mod audio_clips;
#[cfg(feature = "editor-ui")]
mod assets_ui;
#[cfg(feature = "editor-ui")]
mod asset_thumbs;
#[cfg(feature = "editor-ui")]
mod material_view;
#[cfg(all(test, feature = "editor-ui"))]
mod ui_snapshots;
#[cfg(feature = "editor-ui")]
mod check;
#[cfg_attr(not(feature = "editor-ui"), allow(dead_code))]
mod abs_paths;
#[cfg(feature = "editor-ui")]
mod cli;
#[cfg(feature = "editor-ui")]
mod lint_vec3;
mod console;
#[cfg(feature = "editor-ui")]
mod curve_edit;
// The dedicated server. Public because the `floptle-runtime --server` binary
// is a shim over it, exactly as `floptle-player` is a shim over `player`. Its
// **loop** is gated off wasm32 inside the module — a browser tab can open
// connections but never accept them, so it has nothing to listen with — while
// the slot policy is ordinary ECS and builds everywhere.
pub mod dedicated;
mod dock;
#[cfg(feature = "editor-ui")]
mod exec;
mod export;
#[cfg(feature = "editor-ui")]
mod ext;
#[cfg(feature = "editor-ui")]
mod fonts;
#[cfg(feature = "editor-ui")]
mod ext_wire;
mod game_keys;
mod gi_bake;
mod harness;
mod nav_bake;
#[cfg(feature = "editor-ui")]
mod model_convert;
mod upgrade_models;
#[cfg(feature = "dialogs")]
mod native_dialog;
mod game_files;
mod terrain_memory;
mod reflect_capture;
mod gizmo;
#[cfg(feature = "editor-ui")]
mod hierarchy;
mod history;
#[cfg(feature = "editor-ui")]
mod icons;
#[cfg(feature = "editor-ui")]
mod ide;
#[cfg(feature = "editor-ui")]
mod layout;
#[cfg(feature = "editor-ui")]
mod eyedropper;
#[cfg(feature = "editor-ui")]
mod image_edit;
#[cfg(feature = "editor-ui")]
mod image_icons;
#[cfg(feature = "editor-ui")]
mod image_io;
#[cfg(feature = "editor-ui")]
mod image_ui;
mod input_actions;
mod input_scan;
#[cfg(feature = "editor-ui")]
mod input_ui;
#[cfg(feature = "editor-ui")]
mod input_editor;
#[cfg(feature = "editor-ui")]
mod inspect;
#[cfg(feature = "editor-ui")]
mod inspector;
#[cfg(feature = "editor-ui")]
mod learn;
#[cfg(feature = "editor-ui")]
mod learn_content;
#[cfg(feature = "editor-ui")]
mod settings_ui;
mod shadow;
mod sprite2d;
mod sprite_mask;
#[cfg(test)]
mod atmosphere_sky_tests;
#[cfg(test)]
mod merged_parts_tests;
#[cfg(test)]
mod spawn_scaling;
#[cfg(test)]
mod assembly_script_tests;
#[cfg(test)]
mod arrival_tests;
#[cfg(test)]
mod texture_stream_tests;
#[cfg(test)]
mod region_stream_tests;
#[cfg(test)]
mod quality_change_tests;
#[cfg(test)]
mod scene_texture_gate_tests;
#[cfg(test)]
mod terrain_chunk_info_tests;
#[cfg(test)]
mod tick_overload_tests;
#[cfg(test)]
mod spring_clock_tests;
#[cfg(test)]
mod movement_tests;
#[cfg(test)]
mod tick_blend_tests;
#[cfg(test)]
mod underwater_look_tests;
#[cfg(test)]
mod water_sheet_tests;
#[cfg(test)]
mod water_swell_tests;
#[cfg(test)]
mod tile_physics_tests;
#[cfg(test)]
mod platformer_tests;
#[cfg(test)]
mod water_tick_tests;
#[cfg(test)]
mod template_gen;
#[cfg(test)]
mod template_village;
#[cfg(test)]
mod vfx_frame_tests;
// Draws through `shot`, which the authoring half carries.
#[cfg(all(test, feature = "editor-ui"))]
mod billboard_texture_tests;
#[cfg(all(test, feature = "editor-ui"))]
mod imported_maps_tests;
#[cfg(all(test, feature = "editor-ui"))]
mod antitile_material_tests;
#[cfg(all(test, feature = "editor-ui"))]
mod window_light_tests;
#[cfg(all(test, feature = "editor-ui"))]
mod stacked_sprite_light_tests;
#[cfg(all(test, feature = "editor-ui"))]
mod batching_tests;
#[cfg(all(test, feature = "editor-ui"))]
mod lean_shader_tests;
#[cfg(all(test, feature = "editor-ui"))]
mod warm_tests;
#[cfg(feature = "editor-ui")]
mod lua_format;
#[cfg(feature = "editor-ui")]
mod lua_lint;
mod lua_support;
mod map_edit;
mod mesh_read;
mod map_paint;
#[cfg(feature = "editor-ui")]
mod map_ui;
mod matter_catalog;
mod multi_edit;
mod net;
mod net_identity;
#[cfg(feature = "devices")]
mod voice;
mod worker;
mod runtime_textures;
mod script_material;
mod camera_stack;
mod capture;
mod compute_jobs;
mod user_data;
mod node_bounds;
mod body_fit;
mod body_upgrade;
#[cfg(test)]
mod body_fit_tests;
mod paint_io;
mod paint_mesh;
mod paint_tex;
mod paint_tex_io;
#[cfg(feature = "editor-ui")]
mod packages_ui;
mod paint_ui;
#[cfg(feature = "editor-ui")]
mod pkg_thumbs;
mod place;
mod material_bank;
mod warm;
mod svg_textures;
mod texture_stream;
mod region_stream;
mod vertex_snap;
mod play;
mod prefab;
// The standalone player — public, because the `floptle-player` binary is a
// three-line shim over it. See `player.rs` for why it lives in this crate.
pub mod player;
mod report;
#[cfg(feature = "editor-ui")]
mod run;
#[cfg(feature = "editor-ui")]
mod responsive;
mod steam_boot;
pub(crate) use report::{open_issue_tracker, DOCS_URL, ISSUES_URL};

/// A fopull.com link from the editor, tagged with where in it it was opened
/// (`floptle_brand::site_link`), so the site can count what each one brings.
/// Anything not on fopull.com comes back as it was.
pub(crate) fn site(medium: &str, url: &str) -> String {
    floptle_brand::site_link(url, "floptle-editor", medium)
}
#[cfg(feature = "editor-ui")]
mod shader_graph;
#[cfg(feature = "editor-ui")]
mod shader_preview;
mod shaders;
mod map_keys;
mod prefs;
mod project;
mod draw_2d;
mod frame_commands;
#[cfg(feature = "editor-ui")]
mod frame_ui;
#[cfg(feature = "editor-ui")]
mod gather;
mod mesh_instances;
mod offscreen;
mod perf_readout;
mod play_step;
mod render_frame;
mod palette_cache;
mod scene_sync;
mod render_targets;
mod rollback;
mod rollback_session;
mod rig_overrides;
mod scatter_draw;
mod weather;
mod water_pose;
mod water_swell;
mod water_tiled;
mod scene_ops;
mod space;
mod script_actions;
mod script_meta;
mod art_scale;
#[cfg(feature = "editor-ui")]
mod scene_tab;
mod selection;
mod shading;
#[cfg(feature = "editor-ui")]
mod shot;
#[cfg(feature = "editor-ui")]
mod templates;
mod terrain_edit;
mod texture_registry;
#[cfg(feature = "editor-ui")]
mod terrain_ui;
mod terrain_far;
mod terrain_water;
mod tile_edit;
#[cfg(feature = "editor-ui")]
mod tile_ui;
#[cfg(feature = "editor-ui")]
mod theme;
#[cfg(feature = "editor-ui")]
mod theme_host;
#[cfg(feature = "editor-ui")]
mod ui_design;
#[cfg(feature = "editor-ui")]
mod ui_design_ui;
mod ui_game;
mod upgrade;
mod terrain_upgrade;
mod shadow_upgrade;
mod ui_input;
mod ui_nav;
mod ui_shader_lib;
#[cfg(feature = "editor-ui")]
mod ui_widgets;
#[cfg(feature = "editor-ui")]
mod timeline;
mod vertex_paint;
#[cfg(feature = "editor-ui")]
mod viewport_panel;
mod vfx;
#[cfg(feature = "editor-ui")]
mod vfx_inspector;
#[cfg(feature = "editor-ui")]
mod vfx_shot;
#[cfg(feature = "editor-ui")]
mod vfx_ui;
#[cfg(feature = "editor-ui")]
mod mixer_ui;
mod viewports;
mod viz;

use assets::*;
use console::*;
use dock::*;
use gizmo::*;
#[cfg(feature = "editor-ui")]
use ide::*;
#[cfg(feature = "editor-ui")]
use inspector::*;
use prefs::*;
use shading::*;
use paint_mesh::PaintMeshCache;
use paint_ui::VertexBrush;
#[cfg(feature = "editor-ui")]
use terrain_ui::*;
use vertex_paint::{PaintBlocks, PaintViz};
#[cfg(feature = "editor-ui")]
use theme::*;
use viz::*;

/// Deferred editor commands raised by the UI inside `run_ui`, applied after the
/// frame (so they can call `&mut self` methods the UI closure can't reach).
/// Rect-tool UI resize payload: (entity index, size delta, min-edge per axis,
/// current solved design size).
pub(crate) type UiResize = (u32, [f32; 2], [bool; 2], [f32; 2]);
/// A script's declared defaults: (numeric params, reference params + kinds).
pub(crate) type ScriptDefaults = floptle_script::ScriptDefaults;

/// What Stop restores that the scene doc doesn't carry: the terrain fields
/// (keyed by terrain id) and the terrain texture palette.
pub(crate) type PlayTerrains = (Vec<(u32, floptle_field::ChunkField)>, Vec<String>);

/// What the "name your new asset" modal is going to create once it is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewAsset {
    /// A particle effect, attached to this node once written.
    Effect(Entity),
}

impl NewAsset {
    /// (window title, prompt, hint) — the modal is generic, the words are not.
    fn words(self) -> (&'static str, &'static str, &'static str) {
        match self {
            NewAsset::Effect(_) => (
                "New particle effect",
                "Name this effect:",
                "sparks, muzzleFlash, rain…",
            ),
        }
    }
}

#[derive(Default)]
// Deferred commands the authoring UI raises and the frame applies. A build
// raises none of them: nothing in it can click.
#[cfg(feature = "editor-ui")]
struct EditorCmd {
    add: Option<MatterDoc>,
    delete: bool,
    /// Switch these nodes on/off (`floptle_core::Disabled`). The bool is the target
    /// state, decided once by the caller, so a mixed selection lands all one way
    /// instead of each node flipping to the opposite of whatever it happened to be.
    set_enabled: Option<(Vec<Entity>, bool)>,
    duplicate: bool,
    copy: bool,
    paste: bool,
    undo: bool,
    redo: bool,
    /// An inspector widget changed this frame (opens a coalesced undo step).
    inspector_changed: bool,
    /// A light-probe setting that affects the upload changed (intensity, leak,
    /// the box) — re-push the probe texture without re-baking anything.
    gi_changed: bool,
    /// Bake this scene's navmesh, or throw the bake away.
    nav_bake: bool,
    nav_clear: bool,
    /// Start / stop / throw away the GI bake.
    gi_bake: bool,
    gi_cancel: bool,
    gi_clear: bool,
    /// The two GI view toggles (`Some` = the new state).
    gi_show_only: Option<bool>,
    gi_show_probes: Option<bool>,
    /// Take every reflection probe's capture again. Moving or resizing one
    /// re-captures on its own; this is for the changes a probe cannot see — the
    /// room relit, the furniture moved.
    recapture_probes: bool,
    /// Dismiss the viewport context menu.
    close_menu: bool,
    /// Flip the selection lock (the Inspector's 🔒). A command rather than a
    /// direct write because the Inspector draws from a context holding the
    /// selection by mutable reference, and the flag lives on the editor.
    toggle_selection_lock: bool,
    /// Toggle play mode (run scripts).
    toggle_play: bool,
    /// Toggle pause (freeze the script clock while playing).
    toggle_pause: bool,
    /// Advance exactly one gameplay tick while paused (the ⏭ Step button / F3).
    step_tick: bool,
    /// Put the simulation back one gameplay tick, out of the rollback state
    /// ring (the ⏮ Back button / Shift+F3).
    step_tick_back: bool,
    /// An asset was dropped (path) — spawn a model or attach a script.
    drop_asset: Option<String>,
    /// Convert a model the engine cannot open (.fbx/.obj/.stl/.ply/.gltf) into a
    /// `.glb` beside it.
    convert_model: Option<String>,
    /// Import a map sidecar's geometry into the open scene (the Assets
    /// browser's "Add to scene" — placed in front of the camera; a viewport
    /// drop goes through `drop_asset` and lands at the cursor instead).
    import_map: Option<String>,
    /// Open a folder in the OS file manager (empty path = the project root).
    open_folder: Option<PathBuf>,
    /// Autosave recovery prompt answered: true = restore it, false = discard.
    autosave_action: Option<bool>,
    /// Crash-report prompt answered: true = open the tracker, false = dismiss.
    crash_report: Option<bool>,
    /// The trust banner's answer, if a button was pressed this frame.
    #[cfg(feature = "editor-ui")]
    project_trust: Option<ext::trust::Answer>,
    /// A script file dropped onto a specific hierarchy node (path, entity).
    drop_script_on: Option<(String, Entity)>,
    /// Give an entity a default Material component (start customizing its look).
    add_material: Option<Entity>,
    /// Put a node's Transform back to the identity (⊕ Transform ▸ … ▸ Reset).
    reset_transform: Option<Entity>,
    /// Write a model's embedded textures out as files (the model's asset path).
    /// The Inspector spells it "⬇ Extract textures", beside "⬇ Extract
    /// animations" — the same act on the other half of what a `.glb` carries.
    /// A `.glb` keeps its images inside itself, and until they are on disk
    /// nothing else can point at them — no override, no shader slot, no editor.
    extract_model_textures: Option<String>,
    /// Give one sub-object of a model its own material: (node, override key,
    /// the model's asset path). Seeded from what the part already looks like,
    /// which needs the model — hence the path.
    override_object_material: Option<(Entity, String, String)>,
    /// Add / remove a physics RigidBody on this entity.
    add_rigidbody: Option<Entity>,
    remove_rigidbody: Option<Entity>,
    /// Take the node's type off, leaving it an Empty.
    clear_type: Option<Entity>,
    /// Trace a polygon body's outline from its sprite's art.
    trace_body_outline: Option<Entity>,
    /// Give a node a Dynamic Rigidbody fitted to its mesh, that turns and
    /// weighs what its volume would (`body_fit::physics_object`).
    make_physics_object: Option<Entity>,
    add_celestial: Option<Entity>,
    remove_celestial: Option<Entity>,
    /// Add or take off a volumetric Cloud Layer.
    add_cloud_layer: Option<Entity>,
    remove_cloud_layer: Option<Entity>,
    /// Add a Networked (replication) component on this entity.
    add_networked: Option<Entity>,
    /// Multiplayer harness intents (the 🌐 panel).
    net_host_local: bool,
    net_join_local: bool,
    net_play_as_client: bool,
    net_stop_session: bool,
    /// Host a real session on this UDP port (quic — the 🌐 panel / net.host{port}).
    net_host_quic: Option<u16>,
    /// Join a real session at this address (host:port).
    net_join_quic: Option<String>,
    /// Host through a rendezvous relay at this address.
    net_host_relay: Option<String>,
    /// Re-simulate a recorded match (`docs/multiplayer.md` §5).
    net_play_replay: Option<std::path::PathBuf>,
    /// Export the project as a runnable game build: (folder, target index —
    /// see `EXPORT_TARGETS`).
    export_game: Option<(String, usize)>,
    /// Add ⏵ UI: create a game-UI node (layer/panel/text/image).
    add_ui: Option<crate::ui_game::AddUi>,
    /// UI element moves this frame: (element entity index, design-unit delta).
    /// A list, not one entry, because a multi-selection drag and every
    /// align/distribute op move several elements in a single gesture.
    ui_move: Vec<(u32, [f32; 2])>,
    /// Rect-tool resize of a UI element (Scene tab handles): entity index,
    /// size delta (design units), which edge per axis (true = min/left/top),
    /// and the element's current solved design size (for %-mode scaling).
    ui_resize: Option<UiResize>,
    /// The pointer is over an interactive Scene-view UI overlay (an element rect
    /// or a Rect-tool handle) — those egui interacts own the click, so the raw
    /// viewport press must not gizmo-grab or pick (picking can't see 2D elements
    /// and would clear the selection out from under the drag).
    ui_hot: bool,
    /// Sibling-order writes: (element index, new `ElementSpec::order`). The
    /// outline panel's z-drag and the canvas's stack re-order both renumber a
    /// whole sibling run, so this is a list.
    ui_order: Vec<(u32, i32)>,
    /// Visibility toggles from the ◫ UI tab's outline panel.
    ui_set_visible: Vec<(u32, bool)>,
    /// Inline text editing on the canvas: (element index, new string).
    ui_set_text: Option<(u32, String)>,
    /// Style assignment: (element index, style name — empty clears it).
    ui_set_style: Vec<(u32, String)>,
    /// Paste a raw look (shape/text/element properties) onto elements — what
    /// "copy style" does in a project that has no style sheet yet.
    ui_paste_look: Vec<(u32, Box<floptle_ui::ElementSpec>)>,
    /// Re-read the project's style sheets (after "make this a style" wrote one).
    ui_reload_styles: bool,
    /// Attach an AudioSource component (empty clip — picked in the Inspector).
    add_audio: Option<Entity>,
    remove_audio: Option<Entity>,
    /// Play a clip flat through the editor engine (asset-browser preview).
    preview_audio: Option<String>,
    /// The mixer graph changed (Mixer tab / rename / delete) — live-apply it
    /// to the engine and the running play session.
    mixer_changed: bool,
    /// Attach a ParticleSystem component referencing an existing effect asset.
    add_particles: Option<(Entity, String)>,
    /// Create a starter `.vfx.ron` effect and attach it to this entity.
    new_particles: Option<Entity>,
    remove_particles: Option<Entity>,
    /// Give this rigged mesh a SpringBones component (card 0693).
    add_springs: Option<Entity>,
    remove_springs: Option<Entity>,
    /// Open an effect (by key) in the Particles tab and focus it.
    open_particle_editor: Option<String>,
    /// Bring the Particles tab to the front (re-adding it if closed).
    focus_particles: bool,
    /// Glide the Scene camera until this world point sits in front of it.
    look_at: Option<floptle_core::math::DVec3>,
    /// Toggle the static MeshCollider marker on a Mesh node (`true` = add, `false` = remove).
    set_mesh_collider: Option<(Entity, bool)>,
    /// Toggle the static Collidable marker on any node (`true` = add, `false` = remove).
    set_collidable: Option<(Entity, bool)>,
    /// Add / remove the navmesh-exclude marker on a node.
    set_nav_exclude: Option<(Entity, bool)>,
    /// Give a node a Joint (true) or take it off (false).
    set_joint: Option<(Entity, bool)>,
    /// Toggle the Trigger flag on a Collidable (sensor: events, no blocking).
    set_trigger: Option<(Entity, bool)>,
    /// A structural physics edit happened (e.g. the Rigidbody mode dropdown) —
    /// rebuild the live sim so bodies/colliders re-register.
    rebuild_physics: bool,
    /// Put nodes on a named collision/query layer ("Default" removes the
    /// component). Rebuilds the sim mid-play so static colliders re-layer.
    ///
    /// **A list, not one entity.** The Inspector edits the primary selection and
    /// hands the change to the rest — that is the promise the panel makes in so
    /// many words ("an edit here applies to all of them"). The layer picker was
    /// addressing a single `Entity`, so selecting twenty crates and picking a
    /// layer moved exactly one of them, with the banner overhead still saying
    /// otherwise.
    set_layer: Option<SetLayer>,
    /// A node's sorting layer + order: what draws in front of what, for a flat
    /// scene. `(entity, layer name, order)`.
    set_sorting: Option<(Entity, String, i32)>,
    /// The Inspector changed how a node sorts inside its layer.
    set_sort_mode: Option<(Entity, floptle_core::SortMode)>,
    /// The Inspector changed a node's parallax scroll factor.
    set_parallax: Option<(Entity, floptle_core::Parallax)>,
    /// A node's 2D lighting: the three-valued flag, and — for a light — which
    /// sorting layers it reaches.
    set_lighting_2d: Option<(Entity, floptle_core::Lighting2D)>,
    /// Whether a node blocks 2D light.
    set_shadow_2d: Option<(Entity, floptle_core::Cast2D)>,
    /// Add, change or remove a node's 2D camera behaviour. `None` removes it.
    set_camera_2d: Option<(Entity, Option<floptle_core::camera2d::Camera2D>)>,
    /// Add, change or remove the camera room on a node. `None` removes it.
    set_camera_room: Option<(Entity, Option<floptle_core::camera_rooms::CameraRoom>)>,
    /// A project layer was renamed in Project Settings: (old, new). The open
    /// scene's nodes follow the rename (per keystroke, so they stay in sync).
    rename_layer: Option<(String, String)>,
    /// New accessibility settings from the ⚙ Settings tab,
    /// applied after the frame and pushed into the script host so a game's own
    /// options menu and this pane drive one set of values.
    access: Option<floptle_core::access::Accessibility>,
    /// Open (or focus) the ⚙ Settings dock tab.
    open_settings: bool,
    /// project.ron changed in the Settings tab.
    save_project: bool,
    /// ⚙ Settings ▸ Networked ▸ Ship a server build.
    #[cfg(feature = "editor-ui")]
    ship_server: bool,
    /// Edits the Settings tab's Input section collected this frame.
    input_edits: Option<crate::input_ui::InputEdits>,
    /// Change a node's "type" (its `Matter`) — geometry/camera/light/… are mutually
    /// exclusive, so picking one in "Add Component" replaces the current type.
    set_matter: Option<(Entity, Matter)>,
    /// Import (GPU-load) a model so a freshly-assigned/swapped mesh path renders.
    import_model: Option<String>,
    /// Show / hide a node's geometry (the `Visible` component).
    set_visible: Option<(Entity, bool)>,
    /// Copy a component's current values onto the editor clipboard.
    copy_component: Option<ComponentClip>,
    /// Paste the editor clipboard onto this entity (the held clip decides the kind).
    paste_component: Option<Entity>,
    /// Remove an entity's Material component (back to the default look).
    remove_material: Option<Entity>,
    /// Apply a named material preset to an entity.
    apply_preset: Option<(Entity, String)>,
    /// Extract a model's embedded textures into assets/textures/ (a model path).
    extract_textures: Option<String>,
    /// Re-parent a node: (child, new parent or None = make it a root).
    reparent: Option<(Vec<Entity>, Option<Entity>)>,
    /// Add a new node as a child of an entity (matter, parent).
    add_parented: Option<(MatterDoc, Entity)>,
    /// Open the "new terrain" size/thickness/color/texture dialog.
    open_new_terrain: bool,
    /// Flood the selected node with the brush color (🖌 Paint tab).
    paint_fill: bool,
    /// Strip all paint from the selected node (🖌 Paint tab).
    paint_clear: bool,
    /// Create a fresh flat terrain with this config (from the "New terrain" dialog).
    create_terrain: Option<NewTerrainCfg>,
    /// Remove the terrain.
    clear_terrain: bool,
    /// The terrain texture palette changed — re-upload it.
    terrain_palette_changed: bool,
    /// A palette slot's setting changed (any of them): the scene is unsaved.
    terrain_palette_edited: bool,
    /// Focus (or open) the Terrain dock tab.
    focus_terrain: bool,
    /// Focus (or open) the ◫ Tiles dock tab, and arm the tile tool.
    focus_tiles: bool,
    /// Fill the whole target terrain with a color or texture slot.
    fill_terrain: Option<TerrainFill>,
    /// The Terrain tab's Fine paint: the target terrain's new factor (0, 2, 4).
    set_fine_paint: Option<u8>,
    /// "Fill bounds" tool: lay flat ground across the active terrain (uses the brush's
    /// fill_top / fill_floor / fill_inset settings).
    fill_bounds: bool,
    /// Open this scene file (double-clicked in Assets) — prompts on unsaved changes.
    open_scene: Option<String>,
    /// Open a `.prefab.ron` for editing on its own. Goes through
    /// the same unsaved-changes gate as `open_scene`, because it replaces the
    /// world just as thoroughly.
    open_prefab: Option<String>,
    /// Confirmed scene open from the unsaved-changes modal: (path, save_first).
    do_open_scene: Option<(String, bool)>,
    /// Change a texture's sampling (filter/wrap): (image path, new setting).
    set_texture_setting: Option<(String, TexSetting)>,
    /// Give this camera node play-mode authority (clear the others).
    set_active_camera: Option<Entity>,
    /// Move this camera node to the current editor viewpoint.
    camera_from_view: Option<Entity>,
    /// Spawn a camera node, optionally parented to this entity.
    add_camera: Option<Option<Entity>>,
    /// Open the "new scene" name prompt.
    open_new_scene: bool,
    /// Run a script's editor-action function on a node (--@editorButton).
    run_editor_action: Option<(Entity, String, String)>,
    /// Create a new blank scene with this name (from Assets ⏵ New ⏵ Scene).
    new_scene: Option<String>,
    /// Switch the active tool (from the Scene-tab tool strip).
    set_tool: Option<Tool>,
    /// Spawn a new map-mesh blockout shape (▦ Model tab / Add menu).
    add_map_shape: Option<map_edit::MapShape>,
    /// A Map-tab modeling op on the current sub-object selection.
    map_op: Option<map_edit::MapOp>,
    /// ◫ Tiles tab intents, in the order they were pressed. A queue rather than
    /// an `Option` because a single frame legitimately produces several (clicking
    /// a preset assigns a group and masks), and dropping all but the last would
    /// lose the ones nobody thought to look for.
    tile_cmds: Vec<tile_ui::TileCmd>,
    /// Switch the Map tool's vertex/edge/face sub-mode.
    set_map_mode: Option<map_edit::MapSubMode>,
    /// Arm (or disarm, with `None`) a shape for interactive drawing.
    set_map_arm: Option<Option<map_edit::MapShape>>,
    /// Arm/disarm the ✂ knife.
    set_map_knife: Option<bool>,
    /// Detach the selected faces into their own map node.
    map_detach: bool,
    /// Paint the selected map faces with this project material.
    map_bank_assign: Option<String>,
    /// Open the Inspector's material view on this material.
    open_material: Option<material_bank::MaterialTarget>,
    /// Write this project material and restyle everything following it.
    bank_store: Option<(String, floptle_scene::MaterialDoc)>,
    /// Extrude the selected faces as a new map node.
    map_extrude_new: bool,
    /// Turn the selected map node by N * 90 degrees about its up axis.
    map_turn: Option<i32>,
    /// Drop stored map geometry no node references any more.
    map_prune: bool,
    /// Focus the ▦ Model dock tab (Window menu).
    focus_map: bool,
    /// Focus (or open) the 🎓 Learn dock tab (Help menu).
    focus_learn: bool,
    /// Put every dock panel back to the shipped layout (Window menu).
    reset_layout: bool,
    /// Put the window back to a size that is definitely on screen, and forget
    /// where it was — the escape hatch for a restored place that went wrong.
    reset_window: bool,
    /// Bring the 📦 Packages tab to the front, opening it if it is closed.
    focus_packages: bool,
    /// Save the current scene.
    save_scene: bool,
    /// Rescan the project asset tree.
    refresh_assets: bool,
    /// Open a script file in the Scripting IDE.
    open_script: Option<String>,
    /// Open a script in the user's preferred editor (in-engine or external).
    open_script_pref: Option<String>,
    /// Open a node's script, by the name the node gives it, in the preferred
    /// editor — found where the node finds it (nested folders, packages).
    edit_script_kind: Option<String>,
    /// Select a node's script file in the Assets tab (Inspector ⏵ … ⏵ Show
    /// in Assets), by the name the node gives it.
    show_script_in_assets: Option<String>,
    /// Open a `.flsl` in the ◈ Shaders graph tab.
    open_shader_graph: Option<String>,
    /// Focus (or open) the 🖼 Image dock tab.
    focus_image: bool,
    /// Open an image (or `.flimg`) in the 🖼 Image tab.
    open_image: Option<String>,
    /// Write a `.spriteanim.ron` beside a sliced texture: (texture path, cols,
    /// rows). One frame per cell, in reading order.
    new_sprite_anim: Option<(String, u32, u32)>,
    /// Import an Aseprite sheet JSON: its tags become clips, its grid becomes
    /// the texture's slicing.
    import_aseprite: Option<String>,
    /// Assets ▸ Import level on a `.tmx` / `.ldtk` file.
    import_level: Option<String>,
    /// Create a new image document from the New dialog.
    image_new: Option<image_edit::NewForm>,
    /// Write the open document (`.flimg` + the flattened `.png` beside it).
    image_save: bool,
    /// Save it under a new name inside `textures/`.
    image_save_as: Option<String>,
    /// Export the open document some other way (layer / selection / sheet / GIF).
    image_export: Option<image_ui::ImageExport>,
    /// Write the document's palette into `.floptle/palettes/`.
    image_save_palette: bool,
    /// Close the open document.
    image_close: bool,
    /// Make parked document `i` the live one (a click on its tab chip).
    image_activate: Option<usize>,
    /// Close parked document `i` (the ✖ on its tab chip).
    image_close_tab: Option<usize>,
    /// The close confirm answered "discard": `None` = the live document.
    image_discard: Option<Option<usize>>,
    /// The close confirm answered "save & close" (live document only).
    image_save_then_close: bool,
    /// File ⏵ New from clipboard.
    image_new_from_clipboard: bool,
    /// The name modal was answered for a new particle effect: (node, name).
    do_new_particles: Option<(Entity, String)>,
    /// The graph tab's ✚ New: after `new_shader_in` runs, open the fresh file
    /// in the graph (instead of only the text editor).
    new_shader_to_graph: bool,
    /// Jump to a Console line's source: (script name, 1-based line).
    open_log_source: Option<(String, u32)>,
    /// Focus the Scripting tab (e.g. after a double-click-to-open).
    focus_scripting: bool,
    /// A File-menu project action (New / Open / Close).
    project_action: Option<ProjectAction>,
    /// Create a new folder inside this directory (absolute path).
    new_folder_in: Option<String>,
    /// Create a new blank Lua script inside this directory (absolute path).
    new_script_in: Option<String>,
    /// Create a new `.flsl` shader inside this directory (absolute path).
    new_shader_in: Option<String>,
    /// Attach a named `.lua` script to an entity (seed params from its defaults).
    attach_named: Option<(String, Entity)>,
    /// Open this file in the user's external editor.
    open_in_editor: Option<String>,
    /// Persist a new external-editor command (user preference).
    set_external_editor: Option<String>,
    /// Persist the "prefer external editor" toggle.
    set_prefer_external: Option<bool>,
    /// Open this picture in the user's external picture editor.
    open_in_image_editor: Option<String>,
    /// Persist a new external picture editor command (user preference).
    set_external_image_editor: Option<String>,
    /// Persist the play-mode tint preference: (enabled, additive RGB offset).
    set_play_tint: Option<(bool, [u8; 3])>,
    /// Persist the grid settings (any Grid Settings control changed).
    save_grid: bool,
    /// Select + persist the code-editor theme (index into `CODE_THEMES`).
    set_code_theme: Option<usize>,
    /// Open the rename modal for this asset (absolute path).
    rename_asset: Option<String>,
    /// Commit a rename from the modal: (current path, new file/folder name).
    do_rename: Option<(String, String)>,
    /// Delete these asset files/folders (absolute paths) — opens the confirm.
    delete_asset: Option<Vec<String>>,
    /// Save these nodes (whole subtrees) as one prefab file in the folder.
    save_prefab: Option<(Vec<Entity>, PathBuf)>,
    /// Place a prefab instance: (asset path, optional parent node). No parent =
    /// spawn in front of the camera; a parent keeps the authored local offset.
    instantiate_prefab: Option<(String, Option<Entity>)>,
    /// Move these asset files/folders (absolute paths) into a destination folder.
    move_assets: Option<(Vec<String>, PathBuf)>,
    /// Import these OS files (absolute source paths) by copying them into a project
    /// folder — a native file-explorer drag-and-drop onto the Assets panel.
    import_files: Option<(Vec<PathBuf>, PathBuf)>,
    /// Open the native "Import files…" picker, importing the chosen files into this
    /// folder. The reliable cross-platform path (works on Wayland via the XDG
    /// portal, where winit delivers no drag-and-drop).
    pick_import_dir: Option<PathBuf>,
    /// Extract a model's embedded animation clips to assets/animations/ (a model path).
    extract_anims: Option<String>,
    /// Attach / change / remove a node's AnimationController: (entity, Some(key) | None).
    set_anim_controller: Option<(Entity, Option<String>)>,
    /// Open the Animation Controller graph window on this controller asset key.
    open_anim_graph: Option<String>,
    /// Open the graph window with the new-controller name prompt; the inner Entity
    /// (if any) gets the created controller attached.
    new_anim_controller: Option<Option<Entity>>,
    /// Focus (or open) the ✏ Animating dock tab.
    focus_animating: bool,
    /// Focus (or open) the ◎ Controller graph dock tab.
    focus_anim_graph: bool,
    /// Confirmed asset deletion (from the delete modal) — actually deletes.
    do_delete_asset: Option<Vec<String>>,
    /// The layer-children modal was answered — apply this set, no more asking.
    do_set_layer: Option<SetLayer>,
    /// Folder the new controller should be created in (absolute; None = default).
    new_anim_controller_dir: Option<String>,
    /// Select a model's object/bone by (rigged-mesh entity, skeleton node index) — set
    /// from the Inspector's Objects/Bones lists, applied after the world borrow ends
    /// (drives the same `bone_selection` the Hierarchy tree uses).
    select_bone: Option<(Entity, usize)>,
    /// Re-parent one object within a model to another (or to the model root =
    /// `None`): (rigged-mesh entity, child object name, new parent name). Persisted to
    /// the model's `.rig.ron` sidecar and re-applied on import, so a forearm follows a
    /// shoulder without touching the source file.
    set_object_parent: Option<(Entity, String, Option<String>)>,
    /// Run the Mirror-apply pass on this Mesh node's model — synthesize the missing
    /// mirrored half, split lateral limbs into an L/R pair, weld centerline halves —
    /// and write the result to a new `.glb` beside the source.
    mirror_model: Option<Entity>,
    /// Generate a starter hair bone-chain + auto-skin on (rigged-mesh entity, hair
    /// object name), baked into a new rigged `.glb` beside the source.
    add_hair_rig: Option<(Entity, String)>,
    /// Set an object/bone's rotation pivot (rigged-mesh entity, node name, pivot xyz in
    /// node-local space) — from the Inspector's numeric pivot fields.
    set_object_pivot: Option<(Entity, String, [f32; 3])>,
    /// Set a model asset's embedded-texture filter (`None` = as the file says),
    /// persisted in its `.rig.ron` sidecar; the model re-imports live.
    set_model_filter: Option<(String, Option<crate::assets::FilterMode>)>,
    /// Set a model asset's import origin (`None` = unset, which imports
    /// centred), persisted in its `.rig.ron` sidecar; the model re-imports
    /// live, and every cached read of its shape is dropped.
    set_model_origin: Option<(String, Option<floptle_assets::ModelOrigin>)>,
    /// Attach any scene child below a rigged mesh to one of that mesh's bones.  The
    /// apply pass reparents it directly below the mesh and preserves its world pose
    /// while deriving the bone-local attachment offset.
    attach_to_bone: Option<(Entity, Entity, String)>,
}

/// Lowercase name for a key, for the script `input` API (`input.key("w")`).
///
/// Derived from the action layer's table rather than written out again: one table answers
/// both "is this key bindable in Settings" ([`action_key`]) and "does this key have a script
/// name", so a key a script can ask for is a key the Settings tab can bind, function keys,
/// numpad and brackets included. The script spelling is the one `script_name` documents.
fn key_name(code: KeyCode) -> Option<&'static str> {
    crate::input_actions::action_key(code).map(|k| k.script_name())
}

/// Map a top-row number key to its digit (1-9), else `None`.
/// The lowercase letter a key code is, for the ◫ Tiles tool shortcuts.
///
/// Only the letters those tools use, so this cannot quietly become a second
/// keyboard map that drifts from the editor's own.
fn letter_of(code: KeyCode) -> Option<char> {
    Some(match code {
        KeyCode::KeyB => 'b',
        KeyCode::KeyE => 'e',
        KeyCode::KeyR => 'r',
        KeyCode::KeyF => 'f',
        KeyCode::KeyL => 'l',
        KeyCode::KeyG => 'g',
        KeyCode::KeyI => 'i',
        KeyCode::KeyS => 's',
        KeyCode::KeyM => 'm',
        _ => return None,
    })
}

fn digit_of(code: KeyCode) -> Option<u32> {
    match code {
        KeyCode::Digit1 => Some(1),
        KeyCode::Digit2 => Some(2),
        KeyCode::Digit3 => Some(3),
        KeyCode::Digit4 => Some(4),
        KeyCode::Digit5 => Some(5),
        KeyCode::Digit6 => Some(6),
        KeyCode::Digit7 => Some(7),
        KeyCode::Digit8 => Some(8),
        KeyCode::Digit9 => Some(9),
        KeyCode::Digit0 => Some(0),
        _ => None,
    }
}

/// Where a cursor at `cursor` (physical pixels) must be put back to stay
/// inside `rect` (points), or `None` when it's already inside. One pixel in
/// from the edge, so the next move still lands in the rect.
#[cfg(feature = "editor-ui")]
fn confine_point(cursor: Vec2, rect: egui::Rect, ppp: f32) -> Option<Vec2> {
    let (lo, hi) = (Vec2::new(rect.min.x, rect.min.y) * ppp, Vec2::new(rect.max.x, rect.max.y) * ppp - Vec2::ONE);
    if hi.x < lo.x || hi.y < lo.y {
        return None;
    }
    let q = cursor.clamp(lo, hi);
    (q != cursor).then_some(q)
}

#[cfg(all(test, feature = "editor-ui"))]
mod confine_tests {
    use super::*;

    /// A confined cursor that leaves the Game view is put back at its edge,
    /// in physical pixels at any scale; one inside is left where it is.
    #[test]
    fn a_confined_cursor_is_held_inside_the_game_view() {
        let rect = egui::Rect::from_min_max(egui::pos2(100.0, 50.0), egui::pos2(500.0, 350.0));
        assert_eq!(confine_point(Vec2::new(300.0, 200.0), rect, 1.0), None);
        assert_eq!(confine_point(Vec2::new(20.0, 200.0), rect, 1.0), Some(Vec2::new(100.0, 200.0)));
        assert_eq!(confine_point(Vec2::new(900.0, 900.0), rect, 1.0), Some(Vec2::new(499.0, 349.0)));
        // At 2x the rect is 200..1000 by 100..700 physical pixels.
        assert_eq!(confine_point(Vec2::new(150.0, 400.0), rect, 2.0), Some(Vec2::new(200.0, 400.0)));
        assert_eq!(confine_point(Vec2::new(600.0, 400.0), rect, 2.0), None);
    }
}

/// True when the cursor (physical px) is over the bare Scene viewport — inside the
/// Scene-tab rect and not under a *floating* egui area (toolbar, combo popup, the
/// context menu). egui_dock paints the panels and the Scene tab alike in the
/// Background layer, and egui registers that background as a full-window
/// interactable area, so `layer_id_at` returns `Some(Background)` over *everything*
/// in the window — never `None`. We therefore accept the Background layer (it means
/// "no float on top") and reject only Middle/Foreground areas, then use the Scene
/// rect to tell the viewport apart from the side panels (which are outside it).
#[cfg(feature = "editor-ui")]
fn scene_hit(ctx: &egui::Context, cursor: Option<Vec2>, rect: Option<egui::Rect>) -> bool {
    let (Some(cursor), Some(rect)) = (cursor, rect) else { return false };
    let ppp = ctx.pixels_per_point();
    let p = egui::pos2(cursor.x / ppp, cursor.y / ppp);
    if !rect.contains(p) {
        return false;
    }
    match ctx.layer_id_at(p) {
        None => true,
        Some(layer) => layer.order == egui::Order::Background,
    }
}

/// Distance from point `p` to segment `a`–`b` (pixel space).
fn snap_dvec3(v: DVec3, step: f64) -> DVec3 {
    if step <= 1e-6 {
        return v;
    }
    DVec3::new((v.x / step).round() * step, (v.y / step).round() * step, (v.z / step).round() * step)
}

/// A File-menu project action, applied after the frame.
#[derive(Clone)]
enum ProjectAction {
    New(String),
    Open(String),
    Close,
}


/// A layer change waiting to be applied, and to whom.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetLayer {
    /// The nodes the change was made on — the whole selection.
    pub(crate) targets: Vec<Entity>,
    /// The layer name ("Default" removes the component).
    pub(crate) layer: String,
}

/// A layer change that has children in its way, waiting on an answer.
///
/// **A collision layer is the one setting whose scope is genuinely ambiguous.**
/// A node is usually a body with its collider, its visual and its attachments
/// hanging under it, and moving only the parent leaves the pieces that actually
/// carry the colliders on the old layer — a "changed" node that still collides
/// exactly as it did, which reads as the setting not working. Assuming the other
/// way is just as wrong: a level root's children are the whole level. So the
/// editor asks, rather than guessing on the node's behalf.
#[derive(Clone, Debug)]
pub(crate) struct LayerChildrenPrompt {
    /// The nodes whose dropdown was used.
    pub(crate) targets: Vec<Entity>,
    /// Everything under them, deduped, excluding the targets themselves.
    pub(crate) children: Vec<Entity>,
    pub(crate) layer: String,
}

/// Renders each dockable tab against borrowed slices of the editor's state, and
/// records UI intents on `cmd` to be applied after the frame.
#[cfg(feature = "editor-ui")]
struct EditorTabViewer<'a> {
    world: &'a mut World,
    selection: &'a mut Vec<Entity>,
    /// Whether the selection is held (`Editor::selection_locked`). Read-only
    /// here: the Hierarchy consults it before acting on a click, and the
    /// Inspector draws its state and asks for the flip through `cmd`.
    selection_locked: bool,
    /// Map-building suite state for the ▦ Model tab (read-only; ops go via cmd).
    maps: &'a map_edit::MapStore,
    map_sel: &'a Option<map_edit::MapSel>,
    map_mode: map_edit::MapSubMode,
    map_slot_name: &'a mut String,
    map_opts: &'a mut map_edit::MapOpts,
    tiles: &'a mut tile_edit::TileStore,
    tile_tools: &'a mut tile_edit::TileTools,
    map_size_buf: &'a mut Option<Vec3>,
    map_spec_buf: &'a mut Option<floptle_map::ShapeSpec>,
    map_arm: Option<map_edit::MapShape>,
    map_knife_on: bool,
    map_orient: &'a mut map_edit::MapOrient,
    map_xform: &'a mut map_edit::MapXform,
    map_select_hidden: &'a mut bool,
    map_bevel: &'a mut map_edit::BevelWidth,
    /// True while the ▦ Map tool is active — every sub-object op needs it, so
    /// the tab offers to turn it on rather than silently greying out.
    map_tool_on: bool,
    map_playing: bool,
    /// `(lights the shader was given, lights ranked out of the sixteen)` as of
    /// the last frame, so a light's own Inspector can say where the scene stands
    /// against the cap instead of only naming it.
    light_counts: (usize, usize),
    /// The Map tool's keybinds — every hint in the UI reads its chord from
    /// here, so a rebind can never leave the labels lying.
    map_hud_open: &'a mut bool,
    map_keys: &'a mut map_keys::MapKeys,
    map_rebind: &'a mut Option<map_keys::MapCmd>,
    map_rebind_err: &'a mut Option<String>,
    /// The gizmo the Scene tab should paint (the map tool substitutes its own
    /// move/rotate/scale mode — see `Editor::gizmo_tool`).
    gizmo_tool: Tool,
    map_viz: &'a Option<map_edit::MapViz>,
    tile_viz: &'a Option<tile_edit::TileViz>,
    /// Game-UI element outlines for the Scene view (index, rect pts, scale).
    ui_overlay: &'a [(u32, [f32; 4], f32)],
    /// The selected node's reference-param kinds ((script kind, param) → kind),
    /// so ref pickers filter to valid targets.
    ref_kinds: &'a HashMap<(String, String), floptle_script::RefKind>,
    /// Script Inspector metadata (annotations + editor buttons), mtime-cached.
    script_meta: &'a mut crate::script_meta::ScriptMetaCache,
    /// Canvas bounds (4 corners per layer, Scene-tab points).
    ui_canvas: &'a [[[f32; 2]; 4]],
    /// A selected armature bone `(mesh entity, skeleton node index)` — mutually
    /// exclusive with `selection`; drives the Hierarchy highlight + Inspector bone editor.
    bone_selection: &'a mut Option<(Entity, usize)>,
    /// Pivot-edit toggle (see `Editor::pivot_edit`) — the bone Inspector flips it.
    pivot_edit: &'a mut bool,
    /// Double-clicking a tab toggles it into this slot (maximized full-window).
    fullscreen_tab: &'a mut Option<EditorTab>,
    fullscreen_shown: &'a mut Option<(EditorTab, f64)>,
    /// Which dock tab holds keyboard focus this frame (last frame's dock state —
    /// see `Editor::focused_tab`). A panel that reads raw keys out of egui has to
    /// check this or it acts on chords aimed at another panel: the Animating
    /// timeline pasting keyframes while you meant to paste a node into the
    /// scene, which is what the old "nothing is focused" gate accidentally hid.
    focused_tab: Option<EditorTab>,
    /// The Hierarchy's search box, and what it lets through.
    hier_search: &'a mut String,
    hier_scope: &'a mut floptle_script::FindScope,
    /// Folders collapsed in the Hierarchy (hide their children).
    collapsed: &'a mut std::collections::HashSet<Entity>,
    /// One-shot: fold every parent on the first draw after a scene load.
    hier_fold_pending: &'a mut bool,
    /// Per rigged-Mesh entity: its structure nodes (objects + bones), for the
    /// hierarchy's expandable Objects/Bones groups + the inspector object/rig lists
    /// and bone-attach picker.
    bone_names: &'a HashMap<Entity, Vec<RigNode>>,
    /// The engine Console (script logs / warnings / errors).
    console: &'a mut ConsoleState,
    /// The Inspector asset preview to draw (model/material render or texture image).
    preview: Option<PreviewView>,
    preview_zoom: &'a mut f32,
    preview_spin: &'a mut f32,
    preview_spinning: &'a mut bool,
    /// The material being previewed/edited when a material asset is selected.
    preview_material: &'a mut Option<(String, Material)>,
    /// The map-sidecar floor-plan cache (see `Editor::map_asset_preview`).
    map_asset_preview: &'a mut Option<map_edit::MapAssetPreview>,
    entity_names: &'a [(Entity, String)],
    /// This frame's baked-GI summary — the Light Probes section's bake button,
    /// progress bar and probe counts.
    gi: crate::gi_bake::GiStatus,
    nav: crate::nav_bake::NavStatus,
    materials: &'a [(String, floptle_scene::MaterialDoc)],
    mat_name_buf: &'a mut String,
    /// Compiled `.flsl` shaders — the Inspector's Material section reads the
    /// selected shader's uniform/texture schema (and error) from here.
    flsl_cache: &'a shaders::FlslCache,
    /// Compiled `stage ui` element shaders — the Inspector's UI Element section
    /// reads the selected shader's uniform schema (and error) from here.
    ui_flsl_cache: &'a shaders::UiFlslCache,
    /// Compiled `stage post` screen shaders — the Post Processing section reads
    /// each listed pass's knobs (and its compile error) from here.
    post_flsl_cache: &'a shaders::PostFlslCache,
    /// The project's UI style sheet — the UI Element section offers its names
    /// in a picker so a style is chosen, not typed.
    ui_styles: &'a floptle_ui::StyleSheet,
    /// The project's UI design tokens — the ◫ UI tab's snap step defaults to
    /// the project's own spacing scale rather than a number the engine picked.
    ui_tokens: &'a floptle_ui::Tokens,
    /// The ◫ UI tab's state (view, guides, snapping, selection tools).
    ui_design: &'a mut crate::ui_design::UiDesignState,
    /// Parsed SDF-stage shaders (Field Shapes) — the Material section falls
    /// back to this schema when the picked shader is `stage sdf`.
    sdf_cache: &'a shaders::SdfCache,
    /// The active Sky shader's uniform schema (empty when no sky shader) — the
    /// Inspector's Skybox section renders knob rows from it into `shader_params`.
    sky_uniforms: &'a [floptle_shader::Uniform],
    /// The component clipboard (read-only here; copy/paste route through `cmd`).
    component_clip: &'a Option<ComponentClip>,
    /// Search text for the Inspector's "➕ Add Component" menu.
    add_component_filter: &'a mut String,
    /// The project's layer names ("Default" first) — the Inspector's layer picker.
    layer_names: &'a [String],
    /// The project's sorting layers, back to front — what the node's sorting
    /// dropdown offers. Separate list from `layer_names`: collision layers
    /// answer "does this hit that", these answer "which draws in front".
    sorting_names: &'a [String],
    /// The Inspector's "add tag" text field buffer.
    tag_edit: &'a mut String,
    /// See `Editor::hier_scrolled` — scroll-to-selection bookkeeping.
    hier_scrolled: &'a mut Option<Entity>,
    /// See `Editor::hier_revealed`.
    hier_revealed: &'a mut Option<(Entity, bool)>,
    /// See `Editor::place_align`.
    place_align: &'a mut bool,
    asset_tree: &'a [AssetEntry],
    /// Per-texture sampling settings (read-only here; changes go via `cmd`).
    texture_settings: &'a HashMap<String, TexSetting>,
    /// The selected camera's live POV preview (if a camera is selected).
    cam_preview: Option<egui::TextureId>,
    /// Whether any camera holds play-mode authority (for the Game tab's warning).
    has_active_camera: bool,
    /// Vertex-paint dock-tab state.
    vertex_brush: &'a mut VertexBrush,
    /// Terrain dock-tab state.
    terrain_brush: &'a mut TerrainBrush,
    /// The cubic voxel edge (world units) new terrains are created at — the one
    /// density knob (Terrain 2.0: an honest units-per-voxel, not a cell count).
    terrain_voxel: &'a mut f32,
    terrain_textures: &'a mut Vec<String>,
    /// Per-slot glow bitmask (bit i = slot i self-lit) — the Terrain tab's ✨ toggle.
    terrain_glow: &'a mut u32,
    /// Per-slot triplanar scale multiplier — the Terrain tab's ▦ × control.
    terrain_tex_scale: &'a mut Vec<f32>,
    /// Per-slot blend width in metres and its roughness, 0..1 — the Terrain
    /// tab's blend and rough controls (`|blend=`, `|rough=`).
    terrain_tex_blend: &'a mut Vec<f32>,
    terrain_tex_rough: &'a mut Vec<f32>,
    /// Per-slot anti-tiling: `[antitile, macro, macro size]` (`|antitile=`,
    /// `|macro=`, `|macrosize=`).
    terrain_tex_tile: &'a mut Vec<[f32; 3]>,
    /// Per-slot border style and height blending (`|border=` and the rest).
    terrain_tex_border: &'a mut Vec<crate::terrain_edit::SlotBorder>,
    /// The project's border for a slot that comes into use with no settings
    /// of its own (Project Settings ▸ Terrain border).
    terrain_border_default: floptle_scene::TerrainBorderDoc,
    terrain_present: bool,
    /// Terrain stats for the tab: `(volumes, data chunks, resident bytes)`.
    terrain_stats: Option<(usize, usize, usize)>,
    /// How finely the terrain the tab paints paints (`TerrainFinePaint`), and
    /// the bytes its fine cells hold; None when no one terrain is the target.
    terrain_fine_paint: Option<(u8, usize)>,
    /// Asset browser view mode (false = tree, true = grid) + the grid's folder.
    assets_grid: &'a mut bool,
    assets_grid_dir: &'a mut PathBuf,
    /// The Assets tab's search, type filter and pending reveal.
    asset_browse: &'a mut crate::assets::AssetBrowse,
    /// Thumbnails of the project's images (see `asset_thumbs.rs`).
    asset_thumbs: &'a mut crate::asset_thumbs::AssetThumbs,
    /// The Inspector's material view, when one is open (`material_view.rs`).
    material_view: &'a mut Option<crate::material_view::MaterialView>,
    /// The project root — the directory the asset browser is rooted at.
    project_root: &'a Path,
    selected_asset: &'a mut Option<String>,
    asset_selection: &'a mut Vec<String>,
    ide: &'a mut IdeState,
    /// 🎓 Learn tab state: the open tutorial, the step, and the last snapshot
    /// its checks were answered from.
    learn: &'a mut learn::LearnState,
    /// Errors from the last script frame (shown in the Scripting tab).
    script_errors: &'a [String],
    /// Syntax diagnostic for the active IDE file (line, message) — red squiggle.
    ide_diag: Option<&'a (usize, String)>,
    gizmo: Option<&'a GizmoFrame>,
    /// The terrain brush telegraph to draw over the viewport, if sculpting.
    terrain_viz: Option<&'a TerrainViz>,
    /// The vertex-paint brush telegraph, if the Paint tool is hovering a mesh.
    paint_viz: Option<&'a PaintViz>,
    camera_gizmos: &'a [CameraGizmo],
    light_gizmos: &'a [Vec<(Vec2, Vec2)>],
    volume_gizmos: &'a [Vec<(Vec2, Vec2)>],
    /// 2D camera rooms (`false`) and where each section lets the camera's
    /// centre go (`true`).
    room_gizmos: &'a [(Vec<(Vec2, Vec2)>, bool)],
    /// The selected rigged meshes' skeletons, projected for this frame.
    rig_gizmos: &'a [crate::viz::RigViz],
    /// Baked-GI probes projected to screen: position, baked colour, and whether
    /// the leak test threw the probe away.
    gi_probe_dots: &'a [(Vec2, [f32; 3], bool)],
    body_gizmos: &'a [Vec<(Vec2, Vec2)>],
    contact_gizmos: &'a [(Vec2, Vec2)],
    /// Script `gizmo.*` debug lines (projected px + 0-1 color) — Scene view.
    script_gizmo_lines: &'a [(Vec2, Vec2, [f32; 3])],
    /// The project's package extensions — their Scene-view overlays draw over
    /// the viewport, so the host has to be reachable from the tab body.
    ext: &'a mut crate::ext::ExtHost,
    /// This frame's `handles.*`, already projected for the Scene view.
    ext_painted: &'a [crate::ext::handles::Painted],
    /// The same, projected for the Game view's camera (drawn only when `game_gizmos`).
    game_gizmo_lines: &'a [(Vec2, Vec2, [f32; 3])],
    game_gizmos: &'a mut bool,
    terrain_wire: &'a [(Vec2, Vec2)],
    nav_wire: &'a [(Vec2, Vec2, [f32; 3])],
    mesh_wire: &'a [(Vec2, Vec2)],
    /// Selected particle track's emitter/force gizmo (colored screen segments).
    particle_gizmo: &'a [(Vec2, Vec2, [f32; 3])],
    show_gizmos: &'a mut bool,
    /// Where the Scene view's floating panels sit — the tool strip and the
    /// gizmo bar. Theirs to move, collapse and dock; see `viewport_panel`.
    panels: &'a mut viewport_panel::ViewportPanels,
    /// Which plane the Scene view is locked to (2D authoring).
    view_lock: &'a mut floptle_render::ViewLock,
    /// Scene-view orthographic height, or `None` for perspective.
    view_ortho: &'a mut Option<f32>,
    gizmo_filter: &'a mut GizmoFilter,
    grabbed: Option<Handle>,
    tool: Tool,
    scene_rect: &'a mut Option<egui::Rect>,
    /// The Game tab's rect (captured each frame it draws), so the editor can size the
    /// Game viewport target to it on the next frame.
    game_rect: &'a mut Option<egui::Rect>,
    /// When true the Game tab paints its own offscreen render (`game_tex`), sized+blit to
    /// the tab rect, instead of showing the full-window surface through a transparent tab.
    /// Fires whenever a docked (non-fullscreen) Game tab is front — single-view or split —
    /// so the game view is always framed to its panel and never spills behind other tabs.
    game_offscreen: bool,
    game_tex: Option<egui::TextureId>,
    aspect: &'a mut AspectMode,
    zoom: &'a mut f32,
    scene_name: &'a str,
    /// Whether `scene_name` names a prefab being edited on its own rather than a
    /// scene. The two must not look the same — a save goes
    /// somewhere different.
    editing_prefab: bool,
    ppp: f32,
    /// The selected code-editor theme index (into `CODE_THEMES`) for the Scripting tab.
    code_theme: usize,
    /// Animation registries + live runtimes (the animation UI reads/edits them).
    anim: &'a mut anim::AnimSystem,
    /// Particle effect registry + preview (the inspector and Particles tab).
    vfx: &'a mut vfx::VfxSystem,
    /// Particles tab UI state.
    vfx_ui: &'a mut vfx_ui::VfxUiState,
    /// The audio system (clip cache, engine, meters — the Mixer tab + previews).
    audio: &'a mut audio::AudioSystem,
    /// Mixer tab UI state.
    mixer_ui: &'a mut mixer_ui::MixerUiState,
    /// The project-wide mixer graph being edited (saved with the project).
    /// The project config. Borrowed whole (rather than field-by-field) so the
    /// ⚙ Settings and 🎛 Mixer tabs can both reach it — two `&mut` borrows of
    /// different fields of the same struct can't both live in this struct.
    project: &'a mut floptle_scene::ProjectConfigDoc,
    /// The Particles tab is visible this frame — so the Inspector swaps to the
    /// selected track's settings (VFX artists edit tracks in the Inspector, not a
    /// cramped bottom panel).
    particles_active: bool,
    /// Animation UI state (graph window + Animating tab).
    anim_ui: &'a mut anim_ui::AnimUiState,
    /// The ◈ Shaders tab: the node-graph view of one `.flsl`.
    shader_graph: &'a mut shader_graph::ShaderGraphState,
    /// The 🖼 Image tab: the open image document, its view and its tools.
    image: &'a mut image_edit::ImageEditState,
    /// Tab labels for the 🖼 tab's parked documents, in stash order.
    image_parked: &'a [String],
    /// The graph's per-node preview atlas (tiles drawn on the nodes).
    shader_preview: &'a mut shader_preview::ShaderGraphPreview,
    /// Registered models — rig lookups for the animation UI.
    mesh_registry: &'a HashMap<String, MeshAsset>,
    /// A pointer button is down this frame (asset saves coalesce to release).
    pointer_down: bool,
    /// Play mode is running (the Animating tab disables preview/record).
    playing: bool,
    /// This process is a shipped game (`floptle-game.ron` beside the binary, or
    /// `--play`), not the editor. `playing` is permanently true here, so every
    /// overlay that means "the editor is in Play mode" has to say so against
    /// this as well or it becomes permanent chrome on somebody's game.
    player_mode: bool,
    /// ⚙ Settings tab state (borrows; changes report through `cmd`).
    settings: crate::settings_ui::SettingsCtx<'a>,
    /// 📦 Packages tab state (which sub-tab, the search, the catalogue).
    packages: &'a mut packages_ui::PackagesState,
    /// What the 📦 Packages tab needs to know about the project it is in.
    packages_ctx: packages_ui::PkgCtx<'a>,
    /// What the 📦 Packages tab asked the editor to do afterwards — reloading
    /// the extension host cannot happen while the host is drawing.
    packages_action: &'a mut packages_ui::PackagesAction,
    cmd: &'a mut EditorCmd,
}

#[cfg(feature = "editor-ui")]
impl egui_dock::TabViewer for EditorTabViewer<'_> {
    type Tab = EditorTab;

    fn title(&mut self, tab: &mut EditorTab) -> egui::WidgetText {
        // A package's tab is titled by the package, asked for each frame so a
        // renamed tab is renamed rather than orphaned.
        if let EditorTab::Package(key) = tab
            && let Some(t) = self.ext.tab_title(*key)
        {
            return t.to_owned().into();
        }
        tab.title().into()
    }

    fn id(&mut self, tab: &mut EditorTab) -> egui::Id {
        match tab {
            // Keyed by the package key, not the title: two packages may
            // reasonably both call a tab "Settings", and an id collision docks
            // one on top of the other.
            EditorTab::Package(key) => egui::Id::new(("editor_tab_pkg", *key)),
            _ => egui::Id::new(("editor_tab", tab.title())),
        }
    }

    // Double-click a tab to maximize it full-window; double-click again to restore.
    fn on_tab_button(&mut self, tab: &mut EditorTab, response: &egui::Response) {
        if response.double_clicked() {
            *self.fullscreen_tab =
                if *self.fullscreen_tab == Some(*tab) { None } else { Some(*tab) };
        }
    }

    // Core panels can't be closed (no way to bring them back yet). A package's
    // tab can be: its own menu is the way back, which is the thing the core
    // panels are missing.
    fn is_closeable(&self, tab: &EditorTab) -> bool {
        matches!(tab, EditorTab::Package(_))
    }

    // Closing a package tab has to tell the package, or its handle keeps
    // reporting the tab as open and `toggle()` then does nothing visible.
    fn on_close(&mut self, tab: &mut EditorTab) -> egui_dock::tab_viewer::OnCloseResponse {
        if let EditorTab::Package(key) = tab {
            self.ext.note_tab_closed(*key);
        }
        egui_dock::tab_viewer::OnCloseResponse::Close
    }

    // Keep every tab docked in the main surface: the 3D renders to the whole
    // window behind the Scene tab, so a torn-off floating Scene couldn't follow it.
    fn allowed_in_windows(&self, _tab: &mut EditorTab) -> bool {
        false
    }

    // The Scene + Game tabs are transparent so the 3D render shows through them.
    fn clear_background(&self, tab: &EditorTab) -> bool {
        !matches!(tab, EditorTab::Scene | EditorTab::Game)
    }

    // Form-style panels scroll vertically only. The dock wraps tab bodies in a
    // two-axis scroll area by default, so one over-wide row (a long script or
    // param name) grows the content region past the visible panel — and every
    // right-aligned control (the … component menus) then aligns to an edge
    // that's off-screen. Vertical-only clamps rows to the panel width, so
    // "right-aligned" always means the visible right edge and long text
    // truncates instead of pushing controls out of view.
    //
    // This is one half of "nothing goes off the edge"; `crate::responsive` is
    // the other. Vertical-only makes a `Ui`'s reported width *honest*, and the
    // responsive primitives are what then shrink, wrap and stack to fit it.
    // Either one alone leaves a hole: without this, a panel that reflows
    // correctly still hands its widgets a width the user cannot see; without
    // that, clamping the width just clips the controls instead of moving them.
    //
    // A canvas keeps both bars. A node graph, a timeline, a code editor and an
    // image are things you pan around, and their content genuinely is wider than
    // the panel — there is no reflow that would help, and taking the bar away
    // would be the bug. Everything laid out as a form is in the first arm.
    fn scroll_bars(&self, tab: &EditorTab) -> [bool; 2] {
        match tab {
            EditorTab::Hierarchy
            | EditorTab::Inspector
            | EditorTab::Terrain
            | EditorTab::Paint
            | EditorTab::Map
            | EditorTab::Tiles
            | EditorTab::Assets
            | EditorTab::Settings
            | EditorTab::Packages
            | EditorTab::Mixer
            | EditorTab::Particles
            | EditorTab::Learn => [false, true],
            // Canvases and code, which pan: ⌖ Scene, ⏵ Game, Scripting, Console,
            // ⏱ Animating, ◎ Controller, ◈ Shaders, 🖼 Image, ◫ UI — and a
            // package's own tab, whose layout is not ours to decide.
            _ => [true, true],
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, tab: &mut EditorTab) {
        // The tab's region under everything it draws: its own backdrop if the
        // theme gives it one, the panel's otherwise. The Scene and Game tabs
        // are the 3D view and get nothing.
        if !matches!(tab, EditorTab::Scene | EditorTab::Game) {
            floptle_theme::paint_region(ui, crate::theme::tab_region(*tab), ui.clip_rect());
        }
        match tab {
            EditorTab::Hierarchy => self.hierarchy_ui(ui),
            EditorTab::Inspector => self.inspector_ui(ui),
            EditorTab::Terrain => self.terrain_ui(ui),
            EditorTab::Paint => self.paint_ui(ui),
            EditorTab::Assets => self.assets_ui(ui),
            EditorTab::Console => self.console_ui(ui),
            // Scene = editor free-fly view (tools/gizmos); Game = active-camera view.
            EditorTab::Scene => self.scene_ui(ui, false),
            EditorTab::Game => self.scene_ui(ui, true),
            EditorTab::Scripting => self.scripting_ui(ui),
            EditorTab::Animation => self.animating_ui(ui),
            EditorTab::AnimGraph => self.anim_graph_tab_ui(ui),
            EditorTab::Particles => self.particles_ui(ui),
            EditorTab::Mixer => self.mixer_ui(ui),
            EditorTab::ShaderGraph => self.shader_graph_ui(ui),
            EditorTab::Image => {
                let mut cx = image_ui::ImageCtx {
                    st: self.image,
                    project_root: self.project_root,
                    cmd: self.cmd,
                    parked: self.image_parked,
                };
                cx.ui(ui);
            }
            EditorTab::Map => {
                let mut cx = map_ui::MapCtx {
                    world: self.world,
                    selection: self.selection,
                    maps: self.maps,
                    map_sel: self.map_sel,
                    map_mode: self.map_mode,
                    map_slot_name: self.map_slot_name,
                    map_opts: self.map_opts,
                    map_size_buf: self.map_size_buf,
                    map_spec_buf: self.map_spec_buf,
                    map_arm: self.map_arm,
                    map_knife_on: self.map_knife_on,
                    map_orient: self.map_orient,
                    map_xform: self.map_xform,
                    map_select_hidden: self.map_select_hidden,
                    map_bevel: self.map_bevel,
                    map_tool_on: self.map_tool_on,
                    map_playing: self.map_playing,
                    map_keys: self.map_keys,
                    map_rebind: self.map_rebind,
                    map_rebind_err: self.map_rebind_err,
                    materials: self.materials,
                    project_root: self.project_root,
                    asset_thumbs: self.asset_thumbs,
                    cmd: self.cmd,
                };
                cx.ui(ui);
            }
            EditorTab::Tiles => {
                let mut cx = tile_ui::TileCtx {
                    store: self.tiles,
                    tools: self.tile_tools,
                    world: self.world,
                    project_root: self.project_root,
                    cmds: &mut self.cmd.tile_cmds,
                    playing: self.playing,
                };
                cx.ui(ui);
            }
            EditorTab::UiDesign => self.ui_design_ui(ui),
            EditorTab::Learn => self.learn_ui(ui),
            EditorTab::Settings => {
                let out = self.settings.ui(ui, self.project);
                self.cmd.save_project |= out.save_project;
                self.cmd.ship_server |= out.ship_server;
                if out.rename_layer.is_some() {
                    self.cmd.rename_layer = out.rename_layer;
                }
                self.cmd.input_edits = Some(out.input);
                if out.access.is_some() {
                    self.cmd.access = out.access;
                }
            }
            EditorTab::Package(key) => {
                let key = *key;
                self.ext.draw_tab(key, ui);
            }
            EditorTab::Packages => {
                *self.packages_action = packages_ui::body(
                    ui,
                    packages_ui::PkgCtx { ..self.packages_ctx },
                    self.packages,
                );
            }
        }
    }
}

/// The version this distributed build reports — the authority for what a Hub-installed
/// bundle stamps into projects. A packaged bundle carries a `version.json` next to the
/// executable (written by scripts/package.sh / the release CI) whose `version` is the label
/// the Hub installed it under; a bare `cargo run` has no such file and falls back to the
/// compiled-in [`floptle_core::ENGINE_VERSION`] (`0.0.0` in-workspace). Without this, every
/// bundle would report `0.0.0` regardless of its real version — so a "0.1.0" install would
/// pin new projects to an un-installable `0.0.0`.
fn distribution_version() -> String {
    // A web template is built from a tagged release, so there the compiled-in
    // version is the distribution's: no `version.json` to consult, and no
    // executable to look beside.
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(v) = std::env::current_exe().ok().and_then(|exe| {
        let json = floptle_vfs::read_to_string(exe.with_file_name("version.json")).ok()?;
        json_string_field(&json, "version")
    }) {
        return v;
    }
    floptle_core::ENGINE_VERSION.to_string()
}

/// Pull `"<key>": "<value>"` out of a flat JSON object without pulling in a JSON parser
/// (the editor has no serde_json dep, and version.json is a tiny machine-written file).
/// Returns `None` if the key or its string value is absent/malformed.
fn json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let after = &json[json.find(&needle)? + needle.len()..];
    let after = after.trim_start().strip_prefix(':')?.trim_start();
    let rest = after.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// The window icon, decoded from the embedded brand set. `None` only if the
/// committed PNG failed to decode, which the brand crate's own test rules out.
fn brand_window_icon() -> Option<winit::window::Icon> {
    let i = floptle_brand::Icon::at(64)?;
    winit::window::Icon::from_rgba(i.rgba, i.width, i.height).ok()
}

/// The winit event loop — the default backend, except that **when Steam is
/// live on a Wayland session we force X11 (XWayland)**.
///
/// Steam's in-game overlay is drawn by the Steam client injecting into the
/// window's rendering, and it **cannot hook a native Wayland surface** — it
/// captures input and draws nothing, which is exactly the dead end the first
/// live overlay test hit: `steam.overlayActive()` read true, the
/// player's input froze, and the overlay never appeared. XWayland gives it a
/// surface it can hook. This only fires for a session that actually
/// initialized Steam (`floptle play --steam`, or a build launched through
/// Steam) — never the authoring editor, which runs no Steam — and only when
/// `DISPLAY` is present to fall back to. `FLOPTLE_NO_FORCE_X11=1` keeps
/// Wayland for anyone who would rather have it and doesn't need the overlay.
fn build_event_loop(steam_active: bool) -> EventLoop<()> {
    #[cfg(target_os = "linux")]
    if steam_active {
        let on_wayland = std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.is_empty());
        let have_x11 = std::env::var("DISPLAY").is_ok_and(|v| !v.is_empty());
        let opt_out = std::env::var("FLOPTLE_NO_FORCE_X11").is_ok_and(|v| !v.is_empty());
        if on_wayland && have_x11 && !opt_out {
            use winit::platform::x11::EventLoopBuilderExtX11;
            floptle_say::say!(
                "steam: forcing X11 (XWayland) so the overlay can hook this window — it can't \
                 attach to a native Wayland surface. FLOPTLE_NO_FORCE_X11=1 to keep Wayland."
            );
            match EventLoop::builder().with_x11().build() {
                Ok(el) => return el,
                Err(e) => floptle_say::say_err!(
                    "steam: could not force X11 ({e}) — using the default backend; the overlay \
                     may not draw on Wayland"
                ),
            }
        }
    }
    let _ = steam_active;
    EventLoop::new().expect("event loop")
}

#[cfg(not(target_arch = "wasm32"))]
pub use player::run_player;

/// Run the editor application: parse the command line, then either serve a
/// headless verb and exit, or open the window and enter the frame loop.
///
/// The binary is a three-line shim over this so that the same code can be
/// reached as a library — see the module docs.
// The authoring application's entry point. The player's is `run_player`.
#[cfg(feature = "editor-ui")]
pub fn run() {
    // The editor's internal log channel is for the editor. A command-line verb
    // reports through its own output — and two of the editor's start-up lines
    // ("adopt_paint called before gpu/raster exist") are logged at error while
    // describing exactly the state a headless verb runs in on purpose, so they
    // read as something having gone wrong when nothing has. Off by default on
    // the verb path; `RUST_LOG=error floptle run …` turns it back on.
    if std::env::args().nth(1).is_some_and(|a| cli::is_verb_head(&a)) {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("off")).init();
    } else {
        env_logger::init();
    }
    // Before anything can crash: a panic leaves a note the next launch offers to file.
    report::install_panic_hook();
    // CLI surface the Hub (docs/updating-the-hub.md) drives. --version / --new / --migrate run
    // Headless (no window or GPU) and exit; a positional path opens that project instead
    // of the default `assets/`.
    let args: Vec<String> = std::env::args().collect();
    // **Verbs first, flags after**. `cli::dispatch` claims the
    // command line only when the first argument is a verb; everything else —
    // a bare path, every flag the Hub and CI have always passed — falls through
    // to the loop below, which is the code that has always served them.
    let mut verb_launch: Option<(Option<PathBuf>, bool)> = None;
    // `floptle play --steam`: init Steam even with no App ID in the project
    // (Spacewar), same as `run --steam`. Only the verb can set it.
    let mut steam_forced = false;
    let mut launch_budget: Option<u64> = None;
    match cli::dispatch(&args) {
        cli::Outcome::Exit(code) => std::process::exit(code),
        cli::Outcome::Launch { project, player, steam, script_budget_ms } => {
            verb_launch = Some((project, player));
            steam_forced = steam;
            launch_budget = script_budget_ms;
        }
        cli::Outcome::Legacy => {}
    }
    // The version to stamp into a scaffolded/migrated project. Defaults to this build's
    // distribution version, but the Hub passes `--engine-version <v>` to pin the exact
    // install it chose (the authority is the Hub's `versions/<v>/` dir name, not the
    // binary's compiled-in version) — position-independent, so scan for it first.
    let version_override = args
        .iter()
        .position(|a| a == "--engine-version")
        .and_then(|p| args.get(p + 1))
        .filter(|v| !v.starts_with('-'))
        .cloned();
    let stamp = version_override.unwrap_or_else(distribution_version);
    // Which starter project `--new` writes. Scanned the same position-independent
    // way, so `--new x --template flappy` and `--template flappy --new x` both
    // work — `--new` acts on the spot, and an option it needs cannot depend on
    // having been typed first.
    let template = args
        .iter()
        .position(|a| a == "--template")
        .and_then(|p| args.get(p + 1))
        .filter(|v| !v.starts_with('-'))
        .cloned()
        .unwrap_or_else(|| templates::EMPTY.to_string());
    // Whether `--new` seeds the example scripts; position-independent too.
    let examples = !args.iter().any(|a| a == "--no-examples");
    if !templates::known(&template) {
        floptle_say::say_err!(
            "unknown template \"{template}\" — try one of: {}",
            templates::names().join(", ")
        );
        std::process::exit(2);
    }
    let mut project_path: Option<PathBuf> = None;
    let mut player_mode = false;
    // A verb has already said what to launch, so skip the flag loop rather than
    // let it re-read a command line it does not own.
    let mut i = if verb_launch.is_some() { args.len() } else { 1 };
    while i < args.len() {
        match args[i].as_str() {
            "--version" | "-V" => {
                floptle_say::say!("{} {}", floptle_core::ENGINE_NAME, distribution_version());
                return;
            }
            "--help" | "-h" => {
                cli::print_help_and_flags();
                return;
            }
            // Consumed by the pre-scan above; skip the flag and its value.
            "--engine-version" => {
                i += 2;
                continue;
            }
            "--new" => {
                let Some(p) = args.get(i + 1).filter(|p| !p.starts_with('-')) else {
                    floptle_say::say_err!("--new needs a <dir>");
                    std::process::exit(2);
                };
                std::process::exit(new_project(Path::new(p), &stamp, &template, examples));
            }
            // Consumed by the pre-scan above; skip the flag and its value.
            "--template" => {
                i += 2;
                continue;
            }
            // Consumed by the pre-scan above; a flag with no value.
            "--no-examples" => {
                i += 1;
                continue;
            }
            "--list-templates" => {
                print_templates();
                return;
            }
            "--migrate" => {
                let Some(p) = args.get(i + 1).filter(|p| !p.starts_with('-')) else {
                    floptle_say::say_err!("--migrate needs a <dir>");
                    std::process::exit(2);
                };
                std::process::exit(migrate_project(Path::new(p), &stamp));
            }
            // Re-bake a model's embedded glTF clips into <project>/animations/<Stem>/
            // and exit — headless. The fix for clips that went stale against a
            // replaced .glb (extracted placeholders left animating a couple of bones
            // while the real animation is full-body). Hub/CI-friendly.
            "--extract-clips" => {
                let proj = args.get(i + 1).filter(|p| !p.starts_with('-'));
                let model = args.get(i + 2).filter(|p| !p.starts_with('-'));
                let (Some(proj), Some(model)) = (proj, model) else {
                    floptle_say::say_err!("--extract-clips needs <project_dir> <model_path>");
                    std::process::exit(2);
                };
                std::process::exit(extract_clips_cmd(Path::new(proj), model));
            }
            // Headless build: no window, no GPU. Scriptable, and the path CI
            // uses to prove exporting for another platform actually works.
            "--export" => {
                let proj = args.get(i + 1).filter(|p| !p.starts_with('-'));
                let out = args.get(i + 2).filter(|p| !p.starts_with('-'));
                let plat = args.get(i + 3).filter(|p| !p.starts_with('-'));
                let (Some(proj), Some(out), Some(plat)) = (proj, out, plat) else {
                    floptle_say::say_err!("--export needs <project_dir> <out_dir> <platform>");
                    std::process::exit(2);
                };
                let title = args
                    .get(i + 4)
                    .filter(|t| !t.starts_with('-'))
                    .cloned()
                    .unwrap_or_else(|| {
                        Path::new(proj)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "game".into())
                    });
                std::process::exit(export::headless_export(
                    Path::new(proj),
                    Path::new(out),
                    plat,
                    &title,
                    None,
                    None,
                ));
            }
            "--play" => player_mode = true,
            // Scanned position-independently above; consumed here so it is not
            // an "unknown argument".
            "--bake-gi" => {}
            // Scanned position-independently below, like --bake-gi.
            "--auto-play" => {}
            s if !s.starts_with('-') => project_path = Some(PathBuf::from(s)),
            other => {
                floptle_say::say_err!("unknown argument: {other} (try --help)");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    // Bake GI on load: the `--bake-gi` flag only. The verb of that name renders
    // offscreen and exits (see `bake.rs`) — this is the shipped flag, which
    // opens the editor and bakes in it, kept behaving exactly as it always has.
    let bake_gi_on_load = args.iter().any(|a| a == "--bake-gi");
    // `--auto-play`: press Play once the scene is up — a diagnostic for driving
    // the whole editor (Scene view, docked Game view and all) from a script.
    let auto_play_on_load = args.iter().any(|a| a == "--auto-play");
    if let Some((project, player)) = verb_launch {
        project_path = project;
        player_mode = player;
    }

    // An exported build: a `floptle-game.ron` manifest next to the binary makes
    // this process a game, not an editor — the project rides alongside it.
    let mut game_title = String::new();
    let mut steam_settings: Option<floptle_scene::SteamProjectSettings> = None;
    // Only a shipped build hands its launch back to Steam when it wasn't
    // started through it — see `steam_boot::boot`.
    let mut shipped = false;
    let mut data_root: Option<PathBuf> = None;
    let mut build_id: Option<String> = None;
    if !player_mode
        && project_path.is_none()
        && let Some((manifest, dir)) = export::load_game_manifest()
    {
        player_mode = true;
        shipped = true;
        let project = dir.join(manifest.project);
        data_root = user_data::open_for_build(
            manifest.data_id.as_deref(),
            manifest.studio.as_deref(),
            &manifest.title,
            &project,
        );
        game_title = manifest.title;
        steam_settings = manifest.steam;
        build_id = manifest.build;
        project_path = Some(project);
    }
    // A player_mode launch with no manifest (`floptle play <project>`, `--play
    // <project>`) has its Steam settings in the project's own project.ron
    // instead — the manifest path above already covers an exported build.
    if player_mode
        && steam_settings.is_none()
        && let Some(p) = project_path.as_deref()
    {
        steam_settings = floptle_scene::load_project(&p.join("project.ron")).steam;
    }
    // Steam lifecycle activates only here — never for the authoring editor,
    // and never for the docked Play-mode viewport inside it, both of which
    // leave `player_mode` false. Before the event loop, so RestartAppIfNecessary
    // can exit the process before any window/GPU exists. Handed to `editor`
    // once it's constructed, below.
    let steam_platform = if player_mode {
        match crate::steam_boot::resolve_app_id(steam_settings, steam_forced) {
            Some(app_id) => crate::steam_boot::boot(app_id, shipped),
            None => {
                // Said out loud, because a session that quietly never talked
                // to Steam is indistinguishable from one where Steam's own
                // hook failed — and the second is what people are testing for.
                floptle_say::say!(
                    "steam: off — no Steam App ID in ⚙ Settings ▸ Game (pass --steam to \
                     use Spacewar 480 for testing)"
                );
                None
            }
        }
    } else {
        None
    };

    if player_mode {
        let name = if game_title.is_empty() { "game".to_string() } else { game_title.clone() };
        floptle_say::say!("{name} — {} v{}", floptle_core::ENGINE_NAME, distribution_version());
    } else {
        floptle_say::say!("{} editor v{}", floptle_core::ENGINE_NAME, distribution_version());
    }
    let event_loop = build_event_loop(steam_platform.is_some());
    event_loop.set_control_flow(ControlFlow::Poll);
    // Gizmos/overlays on by default (toggle in the viewport) — but never in a build.
    //
    // The crash note is read (and deleted) here, so one crash asks once. Not in a
    // shipped game: a player has no use for a backtrace and no tracker to file it on,
    // and the prompt would be the first thing they saw after a bad launch.
    let mut editor = Editor {
        show_gizmos: !player_mode,
        player_mode,
        http_allow_local: !player_mode,
        script_budget_override: launch_budget,
        auto_bake_gi: bake_gi_on_load.then_some(false),
        auto_play: auto_play_on_load,
        game_title,
        crash_prompt: (!player_mode).then(report::take_last_crash).flatten(),
        // No Console tab in a build, so warnings and errors go to stderr
        // instead of into a Vec nobody can read.
        console: ConsoleState { mirror_to_stderr: player_mode, ..Default::default() },
        ..Default::default()
    };
    if let Some(p) = project_path {
        editor.project_root = p;
    }
    editor.data_root = data_root;
    editor.build_id = build_id;
    if let Some(platform) = steam_platform {
        editor.script_host.set_platform(platform);
    }
    event_loop.run_app(&mut editor).expect("run editor");
}

/// The starter projects, printed once for both `floptle templates` and the
/// `--list-templates` flag it replaces — one list, so the two cannot disagree
/// about what is on offer.
#[cfg(feature = "editor-ui")]
fn print_templates() {
    floptle_say::say!("Starter projects for `floptle new <dir> --template <name>`:\n");
    floptle_say::say!("  {:<12}  a blank project (the default)", templates::EMPTY);
    for t in templates::TEMPLATES {
        floptle_say::say!("  {:<12}  {}", t.name, t.blurb);
    }
}

/// Re-bake a model's embedded glTF clips into `<project>/animations/<Stem>/`.
/// Headless. Returns the process exit code.
///
/// One function for `floptle bake clips` and the `--extract-clips` flag it
/// replaces: the flag is a shipped interface and has to keep behaving exactly
/// as it did, which is only guaranteed while there is one body to behave.
fn extract_clips_cmd(project: &Path, model: &str) -> i32 {
    let mut system = anim::AnimSystem::default();
    match anim::extract_clips(&mut system, project, model) {
        Ok(keys) => {
            for k in &keys {
                floptle_say::say!("extracted {k}");
            }
            floptle_say::say!("{} clip(s) written", keys.len());
            0
        }
        Err(e) => {
            floptle_say::say_err!("extract-clips failed: {e}");
            1
        }
    }
}

/// Headless `--new <dir>`: scaffold a project (dirs + default materials/scripts, a starter
/// scene, a `project.ron` pinned to `stamp`) without a window/GPU. `stamp` is the engine
/// version to record — the Hub's chosen install label, or this build's distribution version.
/// `examples` false leaves the example scripts out, and `project.ron` keeps them out.
/// Returns the process exit code.
#[cfg(feature = "editor-ui")]
fn new_project(path: &Path, stamp: &str, template: &str, examples: bool) -> i32 {
    // Refuse to scaffold over an existing project — that would clobber its project.ron.
    if path.join("project.ron").exists() {
        floptle_say::say_err!("{} already contains a project (project.ron); refusing to overwrite", path.display());
        return 1;
    }
    if let Err(e) = floptle_vfs::create_dir_all(path) {
        floptle_say::say_err!("could not create {}: {e}", path.display());
        return 1;
    }
    // seed_project_dirs / project_cfg_path only touch the filesystem via project_root, so a
    // Default editor (no GPU) is a valid headless context for them.
    let ed = Editor { project_root: path.to_path_buf(), ..Default::default() };
    ed.seed_project_dirs_with(examples);
    // The template goes down first, so its own `scenes/first.ron` is already
    // there and the blank starter scene below leaves it alone. Everything else
    // seeding wrote (default scripts, materials, the input map the templates'
    // named actions resolve against) is untouched.
    let chosen = templates::find(template);
    if let Some(t) = chosen
        && let Err(e) = templates::apply(t, path)
    {
        floptle_say::say_err!("could not write the {} template: {e}", t.name);
        return 1;
    }
    let scene = path.join("scenes/first.ron");
    if !scene.exists()
        && let Err(e) = floptle_scene::save(&crate::project::default_scene(), &scene)
    {
        floptle_say::say_err!("could not write starter scene: {e}");
        return 1;
    }
    let cfg = floptle_scene::ProjectConfigDoc {
        engine_version: Some(stamp.to_string()),
        title: chosen.map(|t| t.title.to_string()),
        example_scripts: examples,
        // `for_new_project`, not `default`: a project being created now starts
        // at the fast vec3. An existing one is pinned to exact on load instead.
        ..floptle_scene::ProjectConfigDoc::for_new_project()
    };
    if let Err(e) = floptle_scene::save_project(&cfg, &ed.project_cfg_path()) {
        floptle_say::say_err!("could not write project.ron: {e}");
        return 1;
    }
    // A note for whoever — or whatever — opens this folder next. Scaffold-time
    // only: it belongs to the project from here on.
    agents_guide::write(path);
    // The engine's generated scripting stubs stay out of the game's history.
    let _ = upgrade::ignore_generated_library(path, None);
    match chosen {
        Some(t) => floptle_say::say!("created the {} project at {}", t.name, path.display()),
        None => floptle_say::say!("created project at {}", path.display()),
    }
    floptle_say::say!("  {} says how to drive the engine from a terminal", agents_guide::FILE);
    if let Some(id) = chosen.and_then(|t| t.tutorial) {
        floptle_say::say!("  the 🎓 Learn tab builds this one step at a time — tutorial \"{id}\"");
    }
    0
}

/// Headless `--migrate <dir>`: re-serialize every `.vfx.ron` (so the clip-emit migration
/// persists) and stamp `project.ron`'s engine_version to `stamp` (the Hub's target install
/// label, or this build's distribution version). Best-effort — a file that fails to parse is
/// left as-is. Returns the process exit code.
fn migrate_project(path: &Path, stamp: &str) -> i32 {
    if !floptle_vfs::is_dir(path) {
        floptle_say::say_err!("{} is not a directory", path.display());
        return 1;
    }
    // The upgrade pass: every step that arrived after the version the project
    // was stamped with, in order. Each file a step changed is named, so
    // whoever upgraded can review it (the Hub's summary reads these lines).
    let cfg_path = path.join("project.ron");
    let from = floptle_scene::try_load_project(&cfg_path).ok().flatten().and_then(|c| c.engine_version);
    let done = upgrade::run(path, from.as_deref());
    let lines = upgrade::report(path, &done);
    for l in &lines {
        floptle_say::say!("{l}");
    }
    // Stamp the project's engine version — but only if project.ron exists and parses. Never
    // fabricate a missing one or overwrite an unparseable one (that would lose data).
    match floptle_scene::try_load_project(&cfg_path) {
        Ok(Some(mut cfg)) => {
            cfg.engine_version = Some(stamp.to_string());
            // An existing project keeps the vector it has always had, written
            // Down: the windowed editor pins this on open, and a project
            // upgraded from the command line alone never opens there. Left
            // implicit, it is a default a later release may change under a
            // shipped game — which is the one thing the setting exists to
            // prevent. An explicit choice is never overwritten.
            if cfg.pin_script_vec3() {
                floptle_say::say!("pinned script_vec3 to exact — the vector this project has always had");
            }
            let _ = floptle_scene::save_project(&cfg, &cfg_path);
        }
        Ok(None) => {} // no project.ron — leave it that way.
        Err(e) => floptle_say::say_err!("leaving project.ron untouched (won't parse: {e})"),
    }
    // Top up `input.ron` with any starter binding it lacks. A project made
    // before the action layer has none at all, and its shipped default scripts
    // (freelook on the default camera, first/third person) now resolve named
    // actions — so without this an upgraded project's camera would not move.
    // Gap-filling only: existing bindings and custom actions are untouched.
    let ed = Editor { project_root: path.to_path_buf(), ..Default::default() };
    ed.seed_input_map();
    floptle_say::say!(
        "upgraded {} from {} to {stamp}: {} step(s) run, {} file(s) changed",
        path.display(),
        from.as_deref().unwrap_or("an unstamped project"),
        done.len(),
        lines.iter().filter(|l| l.starts_with("rewrote ")).count()
    );
    0
}

/// Seconds an F-key focus glide takes to settle.
const FOCUS_SECS: f32 = 0.35;

/// An in-progress camera focus glide (the F key): ease the position from `from` to
/// `to` over [`FOCUS_SECS`] while the view angle is held fixed.
struct FocusAnim {
    from: DVec3,
    to: DVec3,
    t: f32,
}

/// Grab (hide + pin) or release the OS cursor. Prefers a hard lock — the cursor
/// physically can't move (Wayland/macOS/Windows) — falling back to confining it
/// to the window (X11, which has no lock). Returns true when only the confine
/// took, so the caller re-centers the cursor every frame to emulate the pin.
pub(crate) fn grab_cursor(window: &Window, want: bool) -> bool {
    // A browser without pointer lock — Safari on an iPhone — is told nothing.
    // winit calls `requestPointerLock` and `exitPointerLock` without looking
    // for them first, and calling one that is not there stops the game.
    #[cfg(target_arch = "wasm32")]
    if !web_pointer_lock_supported(window) {
        window.set_cursor_visible(!want);
        return false;
    }
    if !want {
        let _ = window.set_cursor_grab(CursorGrabMode::None);
        window.set_cursor_visible(true);
        return false;
    }
    window.set_cursor_visible(false);
    if window.set_cursor_grab(CursorGrabMode::Locked).is_ok() {
        return false;
    }
    let _ = window.set_cursor_grab(CursorGrabMode::Confined);
    true
}

/// Fill the screen with the game's window, or give it back.
///
/// Borderless on the current monitor: no mode switch, no resolution change,
/// the thing every game means by the word. In a browser the page's own hook
/// goes first, since a browser grants fullscreen only inside a tap or a click
/// and the page knows to wait for the next one. Without the hook, a browser
/// with no fullscreen for a canvas — Safari on an iPhone — is not asked:
/// winit falls back to `webkitRequestFullscreen` without looking for it, and
/// calling one that is not there stops the game.
pub(crate) fn set_fullscreen(window: &Window, on: bool) {
    #[cfg(target_arch = "wasm32")]
    if crate::player::web::page_fullscreen(on) || !web_fullscreen_supported(window) {
        return;
    }
    window.set_fullscreen(on.then_some(winit::window::Fullscreen::Borderless(None)));
}

/// Whether the game covers the screen now. In a browser that is the page's
/// own full screen, whichever element it covers with: the page's button and
/// `app.setFullscreen` cover the whole page (so its keyboard box and panels
/// stay on screen), which the window, asked, would not count as its own.
pub(crate) fn window_is_fullscreen(window: &Window) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = window;
        let Some(document) = web_sys::window().and_then(|w| w.document()) else { return false };
        ["fullscreenElement", "webkitFullscreenElement"].iter().any(|name| {
            web_sys::js_sys::Reflect::get(&document, &(*name).into()).is_ok_and(|v| !v.is_null() && !v.is_undefined())
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        window.fullscreen().is_some()
    }
}

/// Whether the game can cover the screen at all. A window of its own always
/// can. A page can where the browser has full screen for it and the page is
/// allowed to use it: an iPhone's Safari has none, and a frame the host page
/// did not allow full screen in says so in `fullscreenEnabled`.
pub(crate) fn fullscreen_available(window: &Window) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(document) = web_sys::window().and_then(|w| w.document()) else { return false };
        let enabled = ["fullscreenEnabled", "webkitFullscreenEnabled"]
            .iter()
            .any(|name| web_sys::js_sys::Reflect::get(&document, &(*name).into()).is_ok_and(|v| v.is_truthy()));
        enabled && web_fullscreen_supported(window)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = window;
        true
    }
}

/// Whether winit's fullscreen will find what it calls: the standard pair, or
/// failing that both of the prefixed ones it falls back to.
#[cfg(target_arch = "wasm32")]
fn web_fullscreen_supported(window: &Window) -> bool {
    use winit::platform::web::WindowExtWebSys;
    let Some(canvas) = window.canvas() else { return false };
    let document = web_sys::window().and_then(|w| w.document());
    let doc_has = |name: &str| document.as_ref().is_some_and(|d| web_has_method(d, name));
    (web_has_method(&canvas, "requestFullscreen") && doc_has("exitFullscreen"))
        || (web_has_method(&canvas, "webkitRequestFullscreen") && doc_has("webkitExitFullscreen"))
}

/// Whether `object.name` is a function — a browser API that is really there.
#[cfg(target_arch = "wasm32")]
fn web_has_method(object: &wasm_bindgen::JsValue, name: &str) -> bool {
    web_sys::js_sys::Reflect::get(object, &name.into()).is_ok_and(|f| f.is_function())
}

/// Whether this browser has pointer lock at all: both halves, on the canvas
/// and on the document, since winit calls each one bare. An iPad has it from
/// iPadOS 16.4; an iPhone does not.
#[cfg(target_arch = "wasm32")]
fn web_pointer_lock_supported(window: &Window) -> bool {
    use winit::platform::web::WindowExtWebSys;
    let canvas = window.canvas().is_some_and(|c| web_has_method(&c, "requestPointerLock"));
    let document = web_sys::window().and_then(|w| w.document()).is_some_and(|d| web_has_method(&d, "exitPointerLock"));
    canvas && document
}

/// One terrain's cached collider wireframe: the node, whether it was built
/// for the drawn surface (else the field), and its segments in node-local
/// coordinates.
type TerrainWire = (Entity, bool, Vec<(Vec3, Vec3)>);

// Field order is drop order: every GPU-resource holder (raster/raymarch/retro/egui)
// must drop before `gpu` (the device + surface), so `gpu` is intentionally last.
#[derive(Default)]
struct Editor {
    window: Option<Arc<Window>>,
    raster: Option<Raster>,
    raymarch: Option<Raymarch>,
    /// The volumetric cloud passes, made the first frame a scene has a
    /// CloudLayer (their shaders cost nothing to a scene without one).
    clouds: Option<floptle_render::Clouds>,
    /// Per-pass GPU timings — `None` on a device without timestamp queries, so
    /// the panel says so rather than reporting zeros.
    gpu_timer: Option<floptle_render::GpuTimer>,
    /// What scripts made on the GPU with `gpu.*` and asked to run with
    /// `compute.run`. See `compute_jobs`.
    compute: compute_jobs::ComputeJobs,
    /// Frames drawn — only used to pace the `FLOPTLE_GPU_TIMING` terminal dump.
    gpu_timing_frames: u64,
    /// Is the ⏱ Frame panel open? Nothing is submitted for timing while it is
    /// shut, so a profiler that nobody is reading costs nothing at all.
    gpu_timing_open: bool,
    /// `floptle shot --timing`: mark the passes of the offscreen render
    /// (`render_world_into`) so a headless shot can report per-pass GPU cost.
    /// Separate from `gpu_timing_open`, which drives the windowed frame's
    /// panel: the offscreen path also runs inside a windowed frame (a docked
    /// Game view, a render target), and marking it there would split the
    /// window's regions into pieces the panel was not written to show.
    gpu_timing_headless: bool,
    /// The windowed frame is timing and is drawing its offscreen views (render
    /// targets, previews, a camera stack): each view marks its own passes as
    /// "views: …" and closes a gap after them, so the CPU work
    /// between views is not billed as GPU time.
    gpu_timing_offscreen: bool,
    /// Load packages the way a shipped player does: their scripts and assets,
    /// never their editor tools. `floptle run` and `shot` play the game, and a
    /// package's `editor/` Lua is an editor panel — run there it asked for
    /// permissions nobody could grant and raised on every scene.
    #[cfg(feature = "editor-ui")]
    game_packages_only: bool,
    /// `app.setFullscreen` under the editor has explained itself once.
    fullscreen_explained: bool,
    /// The monitors and their modes `app.monitors` / `app.displayModes`
    /// answer, with how many more frames they are kept before being asked
    /// again: listing video modes is a round trip to the display server.
    display_cache: Option<crate::app_settings::DisplayCache>,
    /// The window size `app.setDisplayMode` asked for and how many frames
    /// more to keep asking: see `settle_window_size`.
    window_size_wanted: Option<(winit::dpi::PhysicalSize<u32>, u32)>,
    /// How hard a render-scale upscale sharpens (`app.setRenderSharpness`);
    /// `None` until a game sets it, which reads as the default.
    render_sharpness: Option<f32>,
    /// `app.setFrameCap`, frames a second; 0 = no cap. For the run only.
    frame_cap: f32,
    /// When the next capped frame may start ([`Self::pace_frame`]).
    #[cfg(not(target_arch = "wasm32"))]
    frame_next: Option<std::time::Instant>,
    /// `app.setDynamicResolution`: the governor choosing the render scale.
    dyn_res: Option<floptle_script::app_api::DynamicResolution>,
    /// This frame's script lines are drawn over the finished picture, after
    /// post and any upscale, not in the scene pass (`draw.nativeLines`).
    pub(crate) lines_deferred: bool,
    /// While `camera.capture` renders a picture without them: skip the
    /// script's `draw.line` / `draw.tri` shapes.
    pub(crate) hide_script_shapes: bool,
    /// `camera.capture` pictures waiting for their GPU readback, and ones
    /// being encoded. See [`capture`].
    capture_jobs: Vec<capture::CaptureJob>,
    capture_encodes: Vec<capture::CaptureEncode>,
    retro: Option<Retro>,
    /// Post-processing stack (bloom + vignette), full frame res.
    post: Option<floptle_render::PostStack>,
    /// Last frame's composited scene, for screen-space reflections. Allocated
    /// lazily on the first frame a scene actually asks for reflections, so a
    /// project that never turns them on never pays the texture — and dropped
    /// again when it stops, because this is a full-frame mip chain and it is
    /// the largest thing in this list.
    scene_history: Option<floptle_render::SceneHistory>,
    /// The same, for the docked Game panel. Its own and not shared: a history
    /// carries the camera it was taken from and the size it was taken at, and
    /// the panel has a different one of each. Sharing would have each view
    /// reprojecting the other's frame, which looks like the reflection tearing.
    game_scene_history: Option<floptle_render::SceneHistory>,
    /// The same, for scripts' captures (`HistorySlot::Capture`), one per
    /// camera and size, most recently used last: never the Game panel's, or a
    /// capture from another camera at another size wipes the game's
    /// reflections for the frame it is taken, and never one another's.
    capture_histories: Vec<(u64, Option<floptle_render::SceneHistory>)>,
    /// Selection-outline post-process (silhouette mask + edge detect).
    outline: Option<Outline>,
    /// Editor reference-grid renderer.
    grid_render: Option<Grid>,
    /// The runtime 3D line layer (script `draw.line` — the map's orbit conics).
    line_layer: Option<floptle_render::Lines>,
    /// The runtime 3D filled-triangle layer (script `draw.tri/cone/disc` —
    /// solid gizmos, world markers), drawn alongside the lines.
    tri_layer: Option<floptle_render::Tris>,
    /// This tick's script-drawn line segments (world space, immediate mode).
    script_lines: Vec<floptle_script::DrawLine>,
    /// This tick's script-drawn filled triangles (world space, immediate mode).
    script_tris: Vec<floptle_script::DrawTri>,
    /// This tick's script-drawn textured quads (`draw.quad`), each with its
    /// texture resolved through the registry and sorted by texture, so the draw
    /// is one run per image.
    script_quads: Vec<(floptle_render::TexId, floptle_script::DrawQuad)>,
    /// `decals.*`: one GPU mesh per picture, rebuilt when its marks change.
    decal_batches: crate::decals::DecalBatches,
    /// Shapes drawn with a project material (`draw.quad(..., { material = })`):
    /// one GPU mesh per material, repacked every frame.
    script_mat_draws: crate::script_material::ScriptMatDraws,
    /// The water scripts declared for the engine to move (`shape = "sim"`).
    water_sims: crate::weather::WaterSims,
    /// Screen-space rectangles queued this frame (`draw.rect` / `draw.rectOutline`).
    /// Drawn through the game-UI pipeline over the HUD — see `gather_game_ui`.
    script_rects: Vec<floptle_script::DrawRect>,
    /// Screen-space strings queued this frame (`draw.text`), drawn through the
    /// same game-UI pipeline so they get the real font stack and layout.
    script_texts: Vec<floptle_script::DrawText>,
    /// The game viewport's top-left in window physical pixels — the offset that
    /// turns `input.mouse()` space (what scripts draw in) into viewport space
    /// (what the UI pass draws in). Zero when the game fills the window.
    game_view_origin: [f32; 2],
    /// Billboard particle pass (the VFX sim's draw arm).
    particles: Option<floptle_render::Particles>,
    #[cfg(feature = "editor-ui")]
    egui: Option<Egui>,
    camera: FlyCamera,
    /// The project's packages and the Lua they run in the editor. Present even
    /// with nothing installed, where every entry point is a no-op.
    #[cfg(feature = "editor-ui")]
    ext: ext::ExtHost,
    /// Whether this project's packages have the permissions they ask for —
    /// see `ext::trust`. Set on every package reload; the banner reads it.
    #[cfg(feature = "editor-ui")]
    project_trust: ext::trust::Trust,
    /// The user's list of trusted projects.
    #[cfg(feature = "editor-ui")]
    trust_store: ext::trust::TrustStore,
    /// Native file pickers a package opened, and who to hand the answer to.
    /// More than one may be in flight — they are different packages' dialogs.
    ext_picks: Vec<(std::sync::mpsc::Receiver<Vec<PathBuf>>, mlua::RegistryKey)>,
    /// Have this session's packages been loaded yet?
    ///
    /// Startup assigns `project_root` directly instead of going through
    /// `open_project`, so nothing ever called `ext_reload` for a project named
    /// on the command line — which is how the Hub starts the editor. See
    /// `ext_tick`, which does the one-shot load.
    ext_booted: bool,
    /// A project being opened a step at a time, with the progress window up —
    /// see `opening`. While this is set the window draws nothing else.
    opening: Option<opening::Opening>,
    /// Whether the Hub has been told the first project is open.
    open_signal_sent: bool,
    /// This frame's `handles.*`, projected for the Scene view.
    #[cfg(feature = "editor-ui")]
    ext_painted: Vec<ext::handles::Painted>,
    /// Seconds since the editor started — what `ed.time()` answers.
    ext_clock: f64,
    /// The selection the extensions were last told about, so `onSelectionChange`
    /// fires once per actual change rather than every frame.
    ext_last_selection: Vec<u32>,
    /// The world revision the extension host's scene mirror was built from.
    /// The mirror itself lives in the host; this says whether it is still
    /// current. Rebuilt when the scene changes, not when the editor draws —
    /// see `Editor::ext_tick`.
    ext_mirror_rev: u64,
    /// How many nodes were selected when the mirror was built. The mirror
    /// carries the selection's documents, so a pick that changes nothing else
    /// still makes it stale.
    ext_mirror_selection: usize,
    /// The last grid built for each tilemap node, so a scene revision bump
    /// from something else in the level does not cost a copy of a map that
    /// has not itself changed (the same fix the game-script mirror has).
    /// Survives a mirror rebuild — the
    /// mirror itself is rebuilt fresh every time; this is what it reuses
    /// from. Pruned in `Editor::fill_mirror_tilemaps` so a despawned map's
    /// buffer is not held forever.
    #[cfg(feature = "editor-ui")]
    ext_tilemap_cache: HashMap<Entity, std::rc::Rc<ext::scene_mirror::TilemapGrid>>,
    /// A package panel asking to be brought to the front next frame.
    ext_focus_window: Option<usize>,
    /// `ed.message(title, body)`, shown as a modal until dismissed.
    ext_message: Option<(String, String)>,
    /// The 📦 Packages TAB's own state (which sub-tab, the search, the
    /// catalogue and its thumbnails). Whether it is open is the dock's
    /// business, like every other tab.
    #[cfg(feature = "editor-ui")]
    packages_ui: packages_ui::PackagesState,
    /// The signed-in Floptle account. Shares one keyring entry with the Hub and
    /// with every game, so signing in anywhere signs you in everywhere — see
    /// `floptle_account::auth::KeyringStore`. Built on first use because
    /// constructing it reads the keyring, which is not a thing to do on every
    /// `Editor::default()` in a test.
    account: Option<floptle_account::Account>,
    input: Input,
    world: World,
    /// Mesh handles indexed by `Shape as usize` (Cube=0, Sphere=1).
    mesh_ids: Vec<MeshId>,
    /// Imported glTF models, keyed by asset path ⏵ registered mesh parts.
    mesh_registry: HashMap<String, MeshAsset>,
    /// The key each model file was first put on the GPU under, by the file it
    /// resolves to, folded (`floptle_vfs::normalize`). A game can name one file two ways (`models/a.glb`, and the
    /// `/assets/models/a.glb` that `assets.getFile` answers), and each way was
    /// imported and uploaded on its own. See `share_loaded_model`.
    model_files: HashMap<std::path::PathBuf, String>,
    /// Models being read and decoded off the main thread, by the same key —
    /// see `request_model`. Installed by `pump_model_imports`.
    model_jobs: HashMap<String, std::sync::mpsc::Receiver<Result<floptle_assets::Model, String>>>,
    /// The browser's `model_jobs`: models waiting their turn, oldest first.
    /// A page has no thread to decode on, so `pump_model_imports` imports a
    /// few of these each frame. Built for tests too, which drive it on the
    /// desktop.
    #[cfg(any(target_arch = "wasm32", test))]
    model_queue: std::collections::VecDeque<String>,
    /// Models and GPU bytes the queue has put in since it was last empty,
    /// for the line that says so when it empties.
    #[cfg(any(target_arch = "wasm32", test))]
    model_queue_done: (usize, u64),
    /// GPU bytes the queue has put in during this frame. `begin_draw_frame`
    /// resets it. The queue is pumped more than once a frame, so a budget
    /// counted per pump would be spent once per pump.
    #[cfg(any(target_arch = "wasm32", test))]
    model_queue_frame_spent: u64,
    /// A test's own per-frame budget, in place of `WEB_UPLOAD_BUDGET`.
    #[cfg(test)]
    model_queue_test_budget: Option<u64>,
    /// Runtime pictures (`assets.textureFromUrl` / `textureFromBytes`) being
    /// decoded on a worker.
    texture_jobs: Vec<crate::runtime_textures::TextureJob>,
    /// A `floptle ship` started from ⚙ Settings ▸ Networked.
    #[cfg(feature = "editor-ui")]
    ship_job: Option<crate::ship::ShipJob>,
    /// Models whose import failed this session, so a preload waiting on one
    /// is answered rather than left waiting, and a bad file is tried once.
    model_failed: std::collections::HashSet<String>,
    /// Model import failures already said on the Console, by path and reason:
    /// several callers retry a failed model every frame, and one line is the
    /// message. A different reason for the same file is said again.
    model_import_reported: std::collections::HashSet<(String, String)>,
    /// (water volume entity index, body name) pairs whose density mismatch
    /// has been said this Play. See `warn_water_density_mismatch`.
    water_ratio_warned: std::collections::HashSet<(u32, String)>,
    /// Scatter prototypes resolved to their drawable parts, by asset string —
    /// baked once (see `scatter_prototype`). An empty entry is a remembered
    /// Failure, so a prototype that cannot be drawn is reported once rather
    /// than every frame it is looked at.
    scatter_protos: HashMap<String, Vec<crate::scatter_draw::BakedPart>>,
    /// Prototypes that baked to nothing only because there was no GPU to
    /// register meshes on (`floptle run`, `check`). Cached so a long headless
    /// run asks once instead of per step, and thrown away the moment a GPU
    /// exists — the empty answer was about the process, not the asset.
    scatter_protos_gpuless: std::collections::HashSet<String>,
    /// A scatter prototype's bounding radius at scale 1, by the same asset
    /// string — measured while baking, from the same import bounds the mesh path
    /// uses. Needed so a field can be frustum-culled per prop and not just by
    /// distance, which would submit everything behind you. A prototype with no
    /// measurable size is absent here, which reads as "never cull it".
    scatter_proto_radius: HashMap<String, f32>,
    /// Per-entity vertex buffers for CPU-skinned parts (two characters sharing
    /// a model must not bake their poses into one buffer).
    skin_variants: anim::SkinVariants,
    /// Editable map-mesh geometry (the map-building suite) — the authority
    /// behind every `Matter::MapMesh { id }` node and its `@map/<id>` parts.
    maps: map_edit::MapStore,
    /// Map-mesh ids each additive layer brought into `maps`, so the layer's
    /// unload (and Stop) takes its geometry away again.
    layer_maps: HashMap<String, Vec<u32>>,
    /// Active sub-object selection of the ▦ Model tool (verts/edges/faces on
    /// the primary map-mesh node). Cleared on undo restore — see history.rs.
    map_sel: Option<map_edit::MapSel>,
    /// The Map tool's vertex/edge/face sub-mode (Tab cycles it).
    map_mode: map_edit::MapSubMode,
    /// This frame's Map-tool overlay (projected wireframe + selection).
    map_viz: Option<map_edit::MapViz>,
    /// The ◫ Tiles overlay for this frame (grid, collision, cursor, selection).
    tile_viz: Option<tile_edit::TileViz>,
    /// Live sub-object gizmo drag (pre-drag vert positions).
    map_drag: Option<map_edit::MapDrag>,
    /// Pre-gesture mesh snapshot, banked as one undo step on release.
    map_stroke: Option<(u32, floptle_map::MapMesh)>,
    /// Box-select anchor (physical px) while LMB is held. Every map press
    /// records one — the release decides whether the gesture was a click (pick
    /// what is under it) or a drag (apply the box), which is what lets a box
    /// start on the mesh instead of only on empty space.
    map_box: Option<Vec2>,
    /// ✂ Knife armed: clicks cut faces instead of selecting them.
    map_knife_on: bool,
    /// The cut waiting for its second click.
    map_knife: Option<map_edit::MapKnife>,
    /// This frame's sub-object gizmo transform (selection centroid), cached by
    /// the map driver — the render scope's borrows forbid computing it there.
    map_gizmo: Option<floptle_core::Transform>,
    /// The Map tab's new-slot name field.
    map_slot_name: String,
    /// Shape resolution + op distances for the Map tool.
    map_opts: map_edit::MapOpts,
    /// The project's tilesets (◫ Tiles): per-tile collision, tags, autotile groups.
    tiles: tile_edit::TileStore,
    /// The ◫ Tiles tool state: which layer, which tool, the armed stamp.
    tile_tools: tile_edit::TileTools,
    /// Live value of the Map tab's size fields while they are being dragged.
    /// The resize only applies on release — a per-frame resize would push one
    /// undo step per mouse move.
    map_size_buf: Option<Vec3>,
    /// Same, for the Shape panel's step/side counts.
    map_spec_buf: Option<floptle_map::ShapeSpec>,
    /// The shape armed for drawing: while set, a viewport drag lays out a new
    /// blockout shape (base rectangle, then height) instead of selecting.
    map_arm: Option<map_edit::MapShape>,
    /// The in-progress draw gesture.
    map_draw: Option<map_edit::MapDraw>,
    /// Whether the viewport's Map strip shows its shape picker (the Map panel
    /// is the full control surface; the strip states the mode).
    map_hud_open: bool,
    /// Sticky quarter-turn for drawn shapes (`,` / `.` / Z) — seeds each new
    /// draw gesture, so a run of staircases keeps the facing you chose.
    map_turns: i32,
    /// The Map tool's keybinds (loaded from prefs at startup, rebindable in
    /// the Map tab). See map_keys.rs for why they cannot collide.
    map_keys: map_keys::MapKeys,
    /// The command currently listening for its new chord, if the user is
    /// mid-rebind, plus the last refusal to show them.
    map_rebind: Option<map_keys::MapCmd>,
    map_rebind_err: Option<String>,
    /// Which frame the sub-object gizmo's handles use.
    map_orient: map_edit::MapOrient,
    /// Move / rotate / scale for the sub-object gizmo (the global tool stays
    /// on ▦ Map — switching tools would drop the sub-object selection).
    map_xform: map_edit::MapXform,
    /// Let clicks and box-select reach sub-objects hidden behind the surface.
    map_select_hidden: bool,
    /// How wide the ▦ Model tool's Bevel takes the corner off, in local units.
    /// A setting rather than a drag because a bevel is a size you decide once
    /// for a whole blockout and then apply everywhere.
    map_bevel: map_edit::BevelWidth,
    /// Pre-Play map geometry, restored on Stop (the terrain-snapshot pattern).
    play_maps: Option<HashMap<u32, floptle_map::MapMesh>>,
    /// Material textures registered on the GPU, keyed by image path ⏵ handle.
    /// Counts its own changes, so the passes that read it can tell a frame
    /// that changed nothing from one that did.
    texture_registry: texture_registry::TextureRegistry,
    /// The game-UI render pass (instanced quads + glyph atlas).
    ui_render: Option<floptle_render::Ui>,
    /// This frame's Scene-view UI overlay (projected element rects).
    ui_overlay: Vec<(u32, [f32; 4], f32)>,
    /// Canvas bounds gizmos: 4 projected corners per layer (Scene-tab points).
    ui_canvas: Vec<[[f32; 2]; 4]>,
    /// Game-UI interaction state: the element the pointer hovers / grabbed.
    ui_hover: Option<u32>,
    ui_active: Option<u32>,
    /// Does the running game have anything on screen a pointer drives — a
    /// button, a slider, a text field, a draggable? Recomputed every frame from
    /// the elements the layout actually placed, which is why it can be trusted
    /// where a raw `ElementSpec` query cannot: `visible` doesn't cascade in the
    /// ECS, so a query counts a button inside a hidden panel. This decides
    /// whether clicking into the Game view traps the cursor, and — because a
    /// menu can open two minutes into a session — whether an existing trap is
    /// handed back (see `game_trap`).
    ui_pointer_wanted: bool,
    /// The pointer is over a screen UI element that covers the world this
    /// frame (`ui.wantsPointer()`, `ui_game::spec_blocks_pointer`).
    ui_pointer_over: bool,
    /// The focused element (keyboard / gamepad). One at a time across every
    /// layer, the way focus works everywhere else. Cleared on Play start/stop
    /// so a menu never resumes with a stale ring.
    ui_focus: Option<u32>,
    /// The scrollbar being dragged (element index), and the drag-to-scroll
    /// gesture in flight: (scroll view, last pointer position in design units).
    ui_scroll_grab: Option<u32>,
    ui_scroll_drag: Option<(u32, [f32; 2])>,
    /// A press inside a pannable scroll view that landed on an element and has
    /// not yet decided whether it works that element or pans the view.
    ui_scroll_arm: Option<ui_game::ScrollArm>,
    /// One-shot effects the scripts asked for this frame, each placed against
    /// the frame it rides as of the script pass that asked (see
    /// `queue_script_effects`).
    pending_effects: Vec<(String, vfx::DetachedSpawn)>,
    /// The slider the current press grabbed and its value before the press,
    /// so a press that turns into a pan can put it back.
    ui_press_slider: Option<(u32, f32)>,
    /// Auto-repeat for a held direction (see `floptle_ui::nav::Repeat`).
    ui_nav_repeat: floptle_ui::nav::Repeat,
    /// This frame's delta, for UI navigation auto-repeat.
    ui_frame_dt: f32,
    /// Last frame's submit/cancel levels, for press edges.
    ui_submit_was: bool,
    ui_cancel_was: bool,
    /// The text field being typed into, and its caret/selection.
    ///
    /// One field at a time, and it is always the focused element — a caret in
    /// a box the player can't see the ring on is how "my typing went
    /// somewhere else" happens. Never saved: a caret position in a scene file
    /// would be nonsense.
    ui_edit: Option<floptle_ui::EditState>,
    /// Caret blink phase, in seconds. Reset on every keystroke so the caret is
    /// solid while you type and only blinks once you stop.
    ui_caret_t: f32,
    /// Editing keystrokes banked from window events this frame (arrows,
    /// backspace, clipboard), decoded into layout-independent operations.
    ui_text_ops: Vec<crate::ui_input::TextOp>,
    /// A drag in flight: the source element, the pointer position where it
    /// started, and the drop target it is currently over.
    ui_drag: Option<crate::ui_input::UiDrag>,
    /// What `ui.dragging()` / `ui.dropTarget()` report this frame. Set while a
    /// drag is live and for the one frame the `dropped` hooks run on, which is
    /// the frame that needs it most.
    ui_drag_report: Option<(u32, Option<u32>)>,
    /// The element the pointer has been resting on and for how long, plus
    /// whether its tooltip is showing — one timer, because only one tooltip
    /// can be up at a time.
    ui_tip_hover: Option<(u32, f32)>,
    /// The project's UI style sheet + tokens, merged from every
    /// `*.uistyle.ron` / `*.tokens.ron` under the project (see
    /// `ui_game::reload_ui_styles`). Empty when a project defines none — the
    /// engine ships no styles and no theme.
    ui_styles: floptle_ui::StyleSheet,
    ui_tokens: floptle_ui::Tokens,
    /// Fonts a style or a token names that are not in the project, each
    /// reported once.
    ui_font_missing: std::collections::HashSet<String>,
    /// In-flight style transitions, keyed by element. Deliberately not part of
    /// the scene: a hover that survived into a saved `.ron` would be a bug.
    ui_style_rt: floptle_ui::StyleRuntime,
    /// This frame's time for UI transitions, set once by `advance_clock` and
    /// then read — never drained — by every pass that styles a layer tree.
    ///
    /// A frame styles the same tree several times over: the hit test needs the
    /// styled geometry (padding and text size move every rect), the screen
    /// overlay draws it, and the world canvases draw it again. Each of those
    /// gets the full `dt`; `StyleRuntime::begin_frame` is what keeps an element
    /// from spending it more than once.
    ui_style_dt: f32,
    /// The player's accessibility settings: UI text scale,
    /// colour-vision filter, reduced motion, captions. Driven from Lua by a
    /// game's options menu and from the editor's ⚙ Settings, and honoured
    /// wherever the engine owns the behaviour.
    access: floptle_core::access::Accessibility,
    /// Captions queued by `caption(...)`: (text, seconds remaining). Drawn
    /// bottom-centre while `access.captions` is on, oldest first.
    captions: Vec<(String, f32)>,
    /// Style names that appeared in more than one sheet — surfaced in the
    /// Inspector so a silently shadowed style can't cost an afternoon.
    ui_style_clashes: Vec<String>,
    /// The style/token files and their mtimes — the hot-reload signature.
    ui_style_files: Vec<(std::path::PathBuf, Option<SystemTime>)>,
    /// `elapsed` at the last style-file scan (rate-limits the directory walk).
    ui_style_poll: f32,
    /// Walks the project for style files off the frame after the first scan.
    ui_style_watch: Option<ui_game::StyleWatch>,
    /// The ◫ UI tab: what's on the canvas, how it's framed, and the guides.
    #[cfg(feature = "editor-ui")]
    ui_design: ui_design::UiDesignState,
    /// The UI tab's own offscreen canvas (the real UI pipeline, rendered at the
    /// preview resolution × zoom) and its size in physical pixels.
    ui_design_vp: Option<PreviewTarget>,
    ui_design_vp_dims: (u32, u32),
    /// The UI tab's style runtime + clock, kept apart from the game's so a
    /// previewed `hover` on the canvas can't disturb a real one in the Game view.
    ui_design_rt: floptle_ui::StyleRuntime,
    ui_design_dt: f32,
    /// The scene name the tab's guides were loaded for (they follow the scene).
    ui_design_guides_scene: Option<String>,
    /// Last frame's LMB, for press/release edges in the UI interact pass.
    ui_lmb_was: bool,
    /// Fingers on the screen — `input.touches()`, and the one working the UI.
    touches: touch::Touches,
    /// The player's main pointer is a finger: a coarse-pointer page, or a
    /// screen that has been touched. `app.isTouch()`.
    touch_device: bool,
    /// Event-banked left-button edges for the game-UI pass: set by the raw
    /// mouse events, consumed once per `ui_interact`. Sampled edges alone miss
    /// a click whose press and release fit inside one slow frame.
    ui_lmb_pressed_evt: bool,
    ui_lmb_released_evt: bool,
    /// UI hook events detected this frame, dispatched after the script run.
    ui_events: Vec<(u32, &'static str)>,
    /// Last frame's `cmd.ui_hot`: the cursor sat on a Scene-view UI overlay
    /// interact (element rect / Rect handle), so LMB belongs to egui.
    ui_overlay_hot: bool,
    /// The selected node's reference-param kinds, (script kind, param) → kind —
    /// refreshed by `sync_selected_script_params`, read by the Inspector to
    /// filter ref pickers (script/component refs only list valid targets).
    ref_kinds: HashMap<(String, String), floptle_script::RefKind>,
    /// Per-script Inspector metadata parsed from the `.lua` sources (`--@header`,
    /// `--@desc`, `--@range`, `--@options`, the editor buttons), cached by mtime —
    /// the Inspector reads it every frame for the selected node's scripts.
    script_meta: crate::script_meta::ScriptMetaCache,
    /// The sampling each registered texture was last built with, so a settings change
    /// forces a re-register (with the new sampler / mips).
    texture_registry_setting: HashMap<String, TexSetting>,
    /// Per-texture sampling settings (filter + wrap), keyed by image path. Persisted to
    /// `.floptle/textures.ron`. Absent ⏵ the crisp tiling default.
    texture_settings: HashMap<String, TexSetting>,
    /// Editable terrains, keyed by their scene node Entity (each field in its node's
    /// local space). Empty until "New Terrain". Terrain 2.0: the authority is the
    /// sparse unbounded [`floptle_field::ChunkField`] (brushes, physics, save, Lua);
    /// each carries a capped-resolution dense shadow proxy feeding the SDF atlas.
    terrains: HashMap<Entity, crate::terrain_edit::EditorTerrain>,
    /// The terrain the sculpt brush currently targets (the one under the cursor),
    /// chosen each frame.
    active_terrain: Option<Entity>,
    /// Atlas slot order: the terrain entities as uploaded to the renderer (sorted by
    /// terrain id). Each volume renders at its native resolution from its own slot;
    /// placement comes from the node's f64 translation, read fresh every frame — so
    /// moving a terrain needs zero GPU work and there is no combined field at all.
    /// Each slot keeps the box of the proxy it holds, drawn until a newer one is
    /// uploaded whole.
    terrain_slots: Vec<crate::terrain_edit::TerrainSlot>,
    /// The GPU volume set needs re-uploading (a terrain was added/edited/deleted/resized).
    terrain_gpu_dirty: bool,
    /// The shadow atlas alone needs laying again, and no chunk mesh does: a
    /// world arrived whose meshes plan themselves, a proxy made off the frame
    /// landed, a body went to or from its impostor. [`Self::terrain_gpu_dirty`]
    /// also re-plans every terrain's meshes, and on the frame after a world
    /// arrived that meshed again every chunk round the player known to be empty.
    terrain_atlas_dirty: bool,
    /// Terrains whose meshes re-plan whole on their next pass, the others
    /// left as they are: a world that has just arrived.
    terrain_replan: std::collections::HashSet<Entity>,
    /// Shadow proxies being made off the frame, for terrains that landed with
    /// a stand-in ([`crate::terrain_edit::EditorTerrain::proxy_later`]).
    terrain_proxy_jobs: Vec<crate::terrain_edit::ProxyJob>,
    /// The terrain texture palette being read and sized off the frame; the
    /// palette drawn stays until it lands.
    /// The palette's layers come with their mean colours, the impostors' paint.
    terrain_palette_job: Option<std::sync::mpsc::Receiver<crate::terrain_edit::PaletteRead>>,
    /// The layer size the palette was last read at (`terrain_layer_size`):
    /// the project changing it reads the palette again. `None` until the
    /// first read.
    terrain_palette_size: Option<u32>,
    /// Each slot's mean colour as the palette in flight lands: its stand-in
    /// until its picture is in, then the picture's own.
    terrain_palette_landing: Vec<[f32; 3]>,
    /// How many palette slots the last frame wrote (see
    /// `palette_slots_per_frame`).
    terrain_palette_landed_last: usize,
    /// Each terrain's primary-ray rendering is a set of
    /// extracted chunk meshes drawn through the raster pass, instead of sphere-tracing a
    /// voxel field. Meshes extract straight from the authoritative `ChunkField`; the
    /// atlas keeps sun shadows + SDF AO through each terrain's shadow proxy (`w = 3` =
    /// in-field-but-not-drawn). This map is the per-terrain GPU slot set.
    terrain_render: HashMap<Entity, crate::terrain_edit::TerrainRender>,
    /// `app.openFile` pickers open: the request, its size cap, the picker.
    #[cfg(feature = "dialogs")]
    open_files: Vec<(u64, u64, std::sync::mpsc::Receiver<Vec<std::path::PathBuf>>)>,
    /// Files dropped on the window during Play, for the game's
    /// `filesDropped` (see `game_files`).
    dropped_for_game: Vec<std::path::PathBuf>,
    /// Seconds of Play until the terrains are counted again for
    /// `terrain.stats` (see `terrain_memory`).
    terrain_stats_in: f32,
    /// How much of its detail the terrain has given up to stay in its memory
    /// budget, 0..[`terrain_memory::MOST_SHED`] (0 = none), and whether the
    /// game has been told it is shedding.
    terrain_shed: f32,
    terrain_shed_said: bool,
    /// Whether the game has been told its budget is below what the ground
    /// round the camera needs.
    terrain_budget_floor_said: bool,
    /// Resolved scatter chunks, so props are dropped onto the
    /// real ground once per chunk instead of once per prop per frame.
    scatter_cache: crate::scatter_draw::ScatterCache,
    /// Scatter for every view that is not the game's own (see
    /// `OffscreenOpts::scatter_main`).
    scatter_side: crate::scatter_draw::ScatterCache,
    /// Chunks whose voxels changed since the last remesh, per terrain — the regional
    /// remesh queue a brush dab (or undo swap) feeds. Drained every frame by
    /// `sync_terrain_meshes`.
    terrain_chunks_dirty: HashMap<Entity, Vec<[i32; 3]>>,
    /// G1 residency (galaxy streaming): celestial terrains whose field is not in
    /// RAM — the body still orbits and draws as its impostor sphere (color from
    /// the `.meta` sidecar), it just costs nothing. Loaded in the background when
    /// the camera comes inside `RESIDENT_LOAD_RADII` body radii; residents beyond
    /// `RESIDENT_EVICT_RADII` are saved (edit mode) and dropped back here.
    terrain_cold: HashMap<Entity, crate::terrain_edit::ColdTerrain>,
    /// Terrains whose field changed since the last disk write (brush/script/undo) —
    /// what an eviction must save before dropping. Scene save clears it.
    terrain_disk_dirty: std::collections::HashSet<Entity>,
    /// In-flight background field loads/generations (entity + body name + start
    /// time + result channel). The shadow proxy derives on the thread too.
    terrain_load_jobs: Vec<crate::terrain_edit::TerrainLoadJob>,
    /// Script terrain edits taken from the scripts and not yet applied: a few
    /// milliseconds of them land each frame, in order.
    terrain_op_queue: std::collections::VecDeque<crate::terrain_edit::QueuedEdit>,
    /// A big script terrain op being made off the frame, the queue behind it.
    terrain_op_job: Option<crate::terrain_edit::OpJob>,
    /// Milliseconds of script terrain edits applied this frame so far.
    terrain_edit_ms: f64,
    /// When a game's planets draw as their impostors (`terrain.impostorAt`),
    /// by terrain id; a body not here switches at the default distance.
    terrain_impostor_rules: std::collections::HashMap<u32, floptle_script::ImpostorRule>,
    /// The water a game set for a terrain's far ground (`terrain.setWaterLevel`),
    /// by terrain id; one not here follows the water declared on it.
    terrain_water_rules: std::collections::HashMap<u32, floptle_script::TerrainWaterRule>,
    /// Ground was let go of (a world landed, far chunks were put away), and
    /// the memory it held is to go back to the system; and when it last did.
    terrain_trim_due: bool,
    terrain_trimmed: Option<floptle_core::time::Instant>,
    /// Each terrain palette layer's mean colour, linear: what a planet's
    /// impostor is drawn in, with the paint's tint.
    terrain_slot_means: Vec<[f32; 3]>,
    /// Chunks of planets put away far from the camera being made again on a
    /// worker as it comes near ([`Self::stream_far_chunks`]).
    terrain_promotions: Vec<crate::terrain_edit::PromotionJob>,
    /// Stand-in chunks a game asked for exactly (`terrain.prepare`), still to
    /// be handed to a worker, and the ones made that way: those are not put
    /// away again however far they are.
    terrain_prepare_wanted: Vec<(Entity, [i32; 3])>,
    /// `terrain.prepare` asks still to land on a world: each waits while a
    /// world not made yet reaches it, so an ask made as its world streams in
    /// lands when that world does. With the worlds each has landed on.
    terrain_prepare_asks: Vec<(floptle_script::PrepareAsk, std::collections::HashSet<Entity>)>,
    /// Spawns held for later frames by the game's `spawnBudget`, in the order
    /// they were asked for.
    spawn_backlog: std::collections::VecDeque<floptle_script::SpawnRequest>,
    /// This frame's spawning under a budget so far: milliseconds and spawns.
    spawn_frame: (f64, usize),
    /// Chunks of ground script terrain edits made on the frame rather than on
    /// the op worker, and whether that has been said.
    terrain_inline_made: usize,
    terrain_inline_warned: bool,
    /// Prefab requests resolved to their files, for the spawn drain in
    /// progress: a build of a thousand parts looked the same file up a
    /// thousand times.
    spawn_resolved: HashMap<String, Option<(PathBuf, Vec<floptle_scene::NodeDoc>)>>,
    terrain_prepared: HashMap<Entity, std::collections::HashSet<[i32; 3]>>,
    /// Frames counted for the far-chunk scan, which walks every chunk of a
    /// planet and so runs every few frames.
    terrain_far_frame: u64,
    /// Terrains that went resident during Play (cold at Play start): Stop drops
    /// the play-DUG ones back to cold (revert) and keeps clean ones resident.
    play_loaded_terrains: std::collections::HashSet<Entity>,
    /// Play is held (auto-paused) while the terrain under the player streams in
    /// — the game must never start with the spawn planet intangible. Set at
    /// Play start when a required body is still cold; released (auto-unpause)
    /// by the residency driver the moment nothing required is left cold.
    play_stream_hold: bool,
    /// Terrain ids with a `terrain.generatePlanet` fill queued or in flight —
    /// the residency driver must not also stream those bodies (the generation
    /// queue owns them until each fill lands).
    planet_gen_pending: std::collections::HashSet<u32>,
    /// The radius each queued `generatePlanet` fill makes its world to, by
    /// terrain id: how far `terrain.ready` reports its ground as not made yet.
    planet_gen_radius: HashMap<u32, f32>,
    /// Background checkpoints (`terrain.flush()`): dirty resident fields queue
    /// here (entity + when queued) and drain one at a time through
    /// `step_terrain_checkpoint` — a few chunks of encoding per frame, the file
    /// write on a thread. The old synchronous flush froze the game ~1s per
    /// autosave on a dug planet; the player must never feel a checkpoint.
    terrain_flush_queue: Vec<(Entity, floptle_core::time::Instant)>,
    /// The single in-flight checkpoint (encode → write). One at a time keeps
    /// the frame cost flat and makes exit-path settling a single join.
    terrain_save_job: Option<crate::terrain_edit::TerrainSaveJob>,
    /// `terrain.copySaveDir` calls from the slot in use: each waits for the
    /// checkpoint queue to write the edited fields back, then copies the
    /// files on a thread (the receiver).
    terrain_copies: Vec<crate::terrain_edit::PendingTerrainCopy>,
    /// Per-terrain edit stamps: (monotonic edit counter, wall time of the last
    /// edit). The counter detects a checkpoint that raced an edit (torn
    /// snapshot → the field stays dirty); the wall time defers checkpoints on
    /// fields being actively dug — saves run in the quiet moments.
    terrain_edit_stamps: HashMap<Entity, (u64, floptle_core::time::Instant)>,
    /// Monotonic source for `terrain_edit_stamps` counters.
    terrain_edit_clock: u64,
    /// The background remesh worker (P4) — spawned lazily on first terrain use.
    terrain_worker: Option<crate::terrain_edit::TerrainWorker>,
    /// Monotonic job stamp for worker remeshes: never repeats across scenes, so a
    /// stale result from a previous world can never land on a reused entity id.
    terrain_epoch: u64,
    /// The worker that builds terrain collision meshes after an edit, apart from
    /// the drawing one so a dig never waits behind a planet streaming in.
    collision_worker: Option<crate::terrain_edit::TerrainWorker>,
    /// Collision meshes in flight: (terrain, chunk) → (job stamp, the frame it
    /// is due). See `pump_collision_meshes`.
    collision_pending: HashMap<(Entity, [i32; 3]), (u64, u64)>,
    /// Frames `pump_collision_meshes` has seen.
    collision_frame: u64,
    /// Frame counter staggering the per-terrain full-chunk coverage scan (a big
    /// planet has tens of thousands of chunks — each terrain scans every 4th
    /// frame, offset by its entity index).
    terrain_scan_frame: u64,
    /// Shadow-occluder bakes for static collider meshes (Collidable / MeshCollider,
    /// no RigidBody): each level mesh is baked once into an unsigned distance
    /// volume (`bake_occluder`) and uploaded into the same 3D atlas as the
    /// terrains, flagged shadow-only (`vol_center.w = 2`) — so a map casts sun
    /// shadows with its true silhouette (dark interiors) while never being drawn
    /// or collided as SDF matter. Keyed per node; the bake is shared through
    /// `occluder_cache` when several nodes place the same asset the same way.
    mesh_occluders: HashMap<Entity, (OccKey, std::sync::Arc<floptle_field::BakedSdf>)>,
    /// Bakes by (asset path, quantized world rotation + scale) — translation is
    /// free (the anchor is read per frame), so moving a map never rebakes.
    occluder_cache: HashMap<OccKey, std::sync::Arc<floptle_field::BakedSdf>>,
    /// The occluder set asked for and not yet drawn: `mesh_occluders` is what
    /// the drawn atlas holds, and becomes this once the atlas holding it is
    /// whole.
    occluders_wanted: Option<HashMap<Entity, (OccKey, std::sync::Arc<floptle_field::BakedSdf>)>>,
    /// Where each distinct occluder bake landed in the volume atlas (after the
    /// terrains). Every node wearing that bake draws from the one region.
    occluder_regions: HashMap<OccKey, usize>,
    /// "More occluders want to cast than fit at once" has been said.
    occluder_overflow_said: bool,
    /// "The GPU refused the shadow atlas for lack of memory" has been said.
    atlas_oom_said: bool,
    /// The effect tracks whose texture would not load that the Console has
    /// been told about: (effect, track, path), each said once a session.
    vfx_missing_said: std::collections::HashSet<(String, String, String)>,
    /// A node whose rotation or scale has changed since its bake: the shape it
    /// is heading for, and for how many frames running it has held it. See
    /// [`Editor::refresh_mesh_occluders`].
    occluder_settling: HashMap<Entity, (OccKey, u32)>,
    /// Shadow-occluder bakes since the editor started, for `--timing`.
    occluder_bakes: u32,
    /// Occluder bakes being made off the frame, by shape: the model read and
    /// voxelised on a worker, a hundred milliseconds of the frame a new shape
    /// appeared in. `None` comes back for a model that would not load.
    occluder_bake_jobs: HashMap<OccKey, std::sync::mpsc::Receiver<Option<crate::terrain_edit::OccluderBake>>>,
    /// Shapes whose model would not load, not asked for again while wanted.
    occluder_failed: std::collections::HashSet<OccKey>,
    /// Static colliders rebuilt because their node turned or resized, for
    /// `--timing`. A move is a shift and is not counted.
    static_rebuilds: u32,
    /// A paint/sculpt dab or a script edit only dirties small voxel boxes of a
    /// terrain's proxy — uploaded to the GPU as those boxes (no full re-upload),
    /// within the frame's shadow upload budget, so editing a big terrain stays
    /// smooth. Per terrain; boxes that nearly overlap are merged.
    terrain_region_dirty: HashMap<Entity, crate::terrain_edit::ShadowDirty>,
    /// Monotonic id assigned to each new terrain node (stable across save/load).
    next_terrain_id: u32,
    /// LMB held with the Sculpt tool — keep brushing on mouse motion.
    sculpting: bool,
    /// Where the last brush dab landed + when — for movement-spaced, rate-limited
    /// strokes (so the brush behaves like a real paint tool, not 200 dabs/sec).
    last_dab_pos: Option<DVec3>,
    last_dab_time: Option<Instant>,
    /// Pre-stroke chunk snapshots, captured lazily as the stroke's dabs touch new
    /// chunks — pushed to the undo timeline on mouse-up if the stroke actually
    /// deformed the terrain. `None` between strokes. The whole stroke collapses to a
    /// single undo step of only the touched chunks (~MBs, not the whole field).
    stroke_snapshot: Option<(u32, floptle_field::ChunkUndo)>,
    /// At least one dab landed during the current stroke (so it's worth undoing).
    stroke_dabbed: bool,
    /// LMB held with the Paint tool — keep dabbing on mouse motion.
    painting: bool,
    /// Pre-stroke colors captured on the first dab, banked to the undo timeline on
    /// mouse-up. `(paint id, colors per part)`; the whole stroke = one undo step.
    paint_stroke_snapshot: Option<(u32, Vec<Vec<[u8; 4]>>)>,
    /// At least one dab landed during the current paint stroke.
    paint_stroke_dabbed: bool,
    /// Texture-paint stroke undo: id → pre-stroke images, captured the first time the
    /// stroke touches each node (the sphere brush can cross several). `None` = that node
    /// had no paint before, so undo removes it. Banked as one history step on mouse-up.
    tex_stroke_snapshot: std::collections::HashMap<u32, Option<Vec<Vec<u8>>>>,
    /// Vertex-paint brush settings.
    vertex_brush: VertexBrush,
    /// Retained CPU geometry + triangle grids for painted meshes (built lazily).
    paint_meshes: PaintMeshCache,
    /// paint id → its per-part blocks in the renderer's `vpaint` store.
    paint_data: std::collections::HashMap<u32, PaintBlocks>,
    /// Saved vertex-paint entries the last `adopt_paint` could not apply (the node
    /// exists but its mesh wasn't loadable, or the re-import guard refused) — carried
    /// through saves untouched, so a session with broken asset resolution can never
    /// destroy paint it couldn't even load.
    paint_orphans: Vec<crate::paint_io::StoredPaint>,
    /// texture painting (the ▦ Texture brush target): per-node paint images + atlas meshes,
    /// keyed by the stable `TexturePaint` id so undo survives a World rebuild (see `paint_tex`).
    paint_tex: std::collections::HashMap<u32, crate::paint_tex::PaintTex>,
    /// Texture-paint twin of `paint_orphans`: saved entries `adopt_tex_paint` couldn't apply.
    paint_tex_orphans: Vec<crate::paint_tex_io::StoredTexPaint>,
    /// Bumped on every vertex-paint mutation (dab, fill, clear, undo, reload). Texture-painted
    /// nodes mirror their vertex paint into atlas-ordered blocks; `sync_tex_paint_mirrors`
    /// compares this against each mirror's epoch to rebuild only when something changed.
    vpaint_epoch: u64,
    /// The paint brush telegraph for this frame (projected ring).
    paint_viz: Option<PaintViz>,
    /// Terrain brush settings.
    #[cfg(feature = "editor-ui")]
    terrain_brush: TerrainBrush,
    /// New-terrain resolution along the long axis (user-controllable detail).
    /// Cubic voxel edge for new terrains, world units (the Terrain tab's density knob).
    terrain_voxel: f32,
    /// Terrain texture palette — image paths per slot (empty = unused).
    terrain_textures: Vec<String>,
    /// Bit i = palette slot i glows (self-lit albedo, bypasses lighting + AO — how
    /// magma veins and cave crystals stay visible underground). Persisted in the
    /// `.palette` sidecar as a `|glow` suffix on the slot's line.
    terrain_glow_mask: u32,
    /// Per-palette-slot triplanar scale multiplier (1.0 = the palette's base
    /// tiling). One entry per slot, same length as `terrain_textures`.
    ///
    /// Per slot because a palette's textures are not authored at one detail
    /// level: fine gravel and a broad rock face tile correctly at very different
    /// world sizes, and with a single scale for the whole palette the only way
    /// to match them was to go back to the image editor. Persisted beside the
    /// palette (see `save_terrain_palette`).
    terrain_tex_scale: Vec<f32>,
    /// Per palette slot, how wide in world units its boundary with another
    /// slot blends (`|blend=` in the palette file; 0 = across one triangle,
    /// as before), and how much noise breaks that edge up (`|rough=`, 0..1).
    terrain_tex_blend: Vec<f32>,
    terrain_tex_rough: Vec<f32>,
    /// Per palette slot, what breaks its repeat up, `[antitile, macro, macro
    /// size]`: hex-tiling strength 0..1 (`|antitile=`), the strength of a slow
    /// brightness variation 0..1 (`|macro=`), and that variation's size in
    /// world units (`|macrosize=`, 0 = 60). All zero is the plain tile, as
    /// before. Short of the palette, a slot reads as all zero.
    terrain_tex_tile: Vec<[f32; 3]>,
    /// Per palette slot, how it meets its neighbours: border style and
    /// height blending (`|border=`, `|heightblend=` and the rest). Short of
    /// the palette, the soft fade.
    terrain_tex_border: Vec<crate::terrain_edit::SlotBorder>,
    /// Per palette slot, a pixel-art picture's own width in texels (0 for a
    /// smooth slot or one whose width is not known): the grid a pixel
    /// border steps on.
    terrain_slot_texels: Vec<u32>,
    /// Per palette slot, its surface maps (`|normal=`, `|orm=`, `|height=`).
    /// Short of the palette, a slot has none.
    terrain_tex_maps: Vec<crate::terrain_edit::SlotMaps>,
    /// Per palette slot, its own Material, if it has one (the versioned
    /// palette file, `terrain_edit::PaletteDoc`). Short of the palette, none.
    terrain_tex_materials: Vec<Option<floptle_scene::MaterialDoc>>,
    /// Which slots' normal and ORM maps loaded, bit per slot, as the
    /// palette on the GPU has them: the shader's `terrain_bits` z and w.
    terrain_surface_bits: [u32; 2],
    /// Each palette slot's normal-map lean, as its pictures land: what hex
    /// anti-tiling turns the bumps about (`TerrainSlotRaw::lean`).
    terrain_slot_lean: Vec<[f32; 2]>,
    /// The terrain palette needs re-uploading to the GPU.
    terrain_textures_dirty: bool,
    /// The skybox texture path currently uploaded to the GPU (`None` = solid/white), so
    /// we only re-upload when the skybox node's texture actually changes.
    sky_texture_loaded: Option<String>,
    /// The active Sky shader: `(project-relative path, file mtime, uniform SCHEMA)`.
    /// Recompiled + re-spliced only when the path or mtime changes. `None` = built-in sky.
    /// The schema (name/type/range/default per uniform) both drives the Skybox
    /// Inspector's knob rows and, resolved against the node's `shader_params` each
    /// frame (`sky_uniform_values`), fills `RaymarchGlobals.sky_uniforms` — so a knob
    /// drag takes effect immediately, no recompile.
    sky_shader: Option<(String, u64, Vec<floptle_shader::Uniform>)>,
    /// The brush telegraph for this frame (projected ring + normal).
    terrain_viz: Option<TerrainViz>,
    /// Camera frustums to draw in the viewport this frame (so cameras are visible).
    camera_gizmos: Vec<CameraGizmo>,
    /// Projected point-light gizmos (cross + range ring) for this frame.
    light_gizmos: Vec<Vec<(Vec2, Vec2)>>,
    /// The areas of effect nothing else draws: probe boxes, navmesh bounds,
    /// audio ranges.
    volume_gizmos: Vec<Vec<(Vec2, Vec2)>>,
    /// 2D camera rooms, and each section's bounds shrunk by half the view:
    /// `(lines, shrunk)`.
    room_gizmos: Vec<(Vec<(Vec2, Vec2)>, bool)>,
    /// The projected skeletons of the selected rigged meshes — drawn, and the
    /// thing a viewport click tests against to select a bone.
    rig_gizmos: Vec<crate::viz::RigViz>,
    /// Where the game camera was last frame, for motion blur. `None` on the
    /// first frame and after a cut, which reads as a still camera — see
    /// `shading::motion_frame`.
    motion_prev: Option<crate::shading::MotionHistory>,
    /// Motion blur across a `shot --frames` sequence: set by the sequence,
    /// `None` for every other picture (see `capture::ShotMotion`).
    shot_motion: Option<crate::capture::ShotMotion>,
    /// This frame's projected GI probes (see `gi_show_probes`).
    gi_probe_dots: Vec<(Vec2, [f32; 3], bool)>,
    /// Projected rigidbody collider outlines (sphere/capsule) for this frame.
    body_gizmos: Vec<Vec<(Vec2, Vec2)>>,
    /// Projected collision-contact crosses (telegraphed during Play).
    contact_gizmos: Vec<(Vec2, Vec2)>,
    /// Script debug-draw commands from this frame's `gizmo.*` calls (world space).
    script_gizmos: Vec<floptle_script::GizmoCmd>,
    /// Their projected viewport segments (physical px) + color, rebuilt per frame.
    script_gizmo_lines: Vec<(Vec2, Vec2, [f32; 3])>,
    /// The same commands projected through the gameplay camera into the Game tab's rect
    /// — a second set, because the Scene view's projection is a different camera.
    game_gizmo_lines: Vec<(Vec2, Vec2, [f32; 3])>,
    /// Draw script `gizmo.*` shapes in the game view as well. Off by default: the game
    /// view is meant to show what a player sees. On, because checking whether a hitbox
    /// reaches is something you do while playing, not instead of it. Persisted.
    game_gizmos: bool,
    /// Master toggle for all viewport gizmos/overlays (a button at the viewport's top
    /// right, or the H key). Off = a clean view; the selected node's collider still
    /// hides too.
    show_gizmos: bool,
    /// **This engine is a dedicated server: nobody is sitting at it.**
    ///
    /// The only thing it changes is who owns an authored `Predicted` slot. A
    /// hosted session reserves slot #1 for the host, because that slot's driver
    /// is at the keyboard; here there is no keyboard, so reserving it would put
    /// an avatar in the world that nobody controls and no client predicts, and
    /// the first joiner would spectate their own body. Set, every authored slot
    /// starts unowned, is handed out from #1 in node order as peers arrive, and
    /// comes back when its player drops — and a slot nobody owns stays out of
    /// the script passes, because nothing is driving it. See `dedicated.rs`.
    dedicated: bool,
    /// Per-category gizmo visibility (the ⏷ menu beside the master toggle) —
    /// tune what draws without giving up the rest.
    gizmo_filter: GizmoFilter,
    /// Where the Scene view's two floating panels sit, and whether they are
    /// folded away. Loaded from prefs at startup and written back whenever it
    /// changes, so a layout somebody arranged survives the session.
    #[cfg(feature = "editor-ui")]
    panels: viewport_panel::ViewportPanels,
    /// The last placement written to disk, so the save only happens on a real
    /// change rather than every frame of a drag.
    #[cfg(feature = "editor-ui")]
    panels_saved: viewport_panel::ViewportPanels,
    /// Show the terrain's collision surface as a wireframe overlay (View menu toggle).
    show_terrain_collider: bool,
    /// Show every mesh collider's wireframe (View menu). The selected mesh-collider node
    /// always shows its wireframe regardless (as long as `show_gizmos` is on).
    show_mesh_colliders: bool,
    /// Cached world-space wireframe of the combined terrain's collision surface; rebuilt
    /// when the terrain changes (cleared on `terrain_gpu_dirty`), projected each frame.
    /// Per terrain entity, in the node's local frame (the f64 anchor is added at
    /// projection, so a moved terrain's wireframe follows for free).
    /// (terrain, built for the drawn surface?, local segments)
    terrain_wire_world: Vec<TerrainWire>,
    /// This frame's projected terrain-collider wireframe segments (screen space).
    terrain_wire_gizmo: Vec<(Vec2, Vec2)>,
    /// The baked navmesh, projected to screen space — one coloured outline per
    /// polygon. Rebuilt per frame like every other gizmo, because the camera
    /// moves and the projection is what changes.
    nav_gizmo: Vec<(Vec2, Vec2, [f32; 3])>,
    /// The navmesh's filled surface for this frame — world-space triangles,
    /// camera-relative, handed to the `Tris` layer. A wireframe alone reads as
    /// scaffolding; the fill is what makes a room look like a floor.
    nav_surface: Vec<floptle_render::TriVertex>,
    /// The drawable form of the current bake, built once and kept until the
    /// bake changes. Rebuilding it per frame would walk every polygon and every
    /// link sixty times a second to produce the same answer.
    nav_overlay: Option<std::rc::Rc<floptle_nav::Overlay>>,
    /// Draw every rectangle the bake cut, faintly, under the surface — the
    /// bake's working rather than its result. Off by default: it is the view
    /// that made the navmesh unreadable in the first place, and it is a
    /// debugging question, not the everyday one.
    nav_cells: bool,
    /// Draw the navmesh even when its node is not selected.
    show_navmesh: bool,
    /// Model-local deduped triangle edges per mesh asset path (built once on demand),
    /// transformed by each node's world matrix + projected per frame for collider wires.
    mesh_wire_cache: HashMap<String, Vec<(Vec3, Vec3)>>,
    /// Where each static collider was baked: node index → the world
    /// translation, rotation and scale it was built at. A `RefCell` because
    /// the bake runs from `&self` paths. See `follow_static_colliders`.
    static_baked: std::cell::RefCell<HashMap<u32, crate::play::BakedStatic>>,
    /// Which nodes are switched off, kept from the change log: what the
    /// per-frame systems here ask instead of walking every node's ancestors.
    switch_index: std::cell::RefCell<floptle_core::SwitchIndex>,
    /// Each colliding tilemap's cells as of its last collider build, as a
    /// fingerprint: a script's `tm:set` changes them, and the colliders are
    /// rebuilt to match. See `Editor::follow_tile_colliders`.
    tile_sigs: HashMap<u32, u64>,
    /// The pieces `follow_static_colliders` is working through, and where it
    /// is in them.
    follow_keys: Vec<u32>,
    follow_cursor: usize,
    /// Static pieces that have moved this play session, by node index: not
    /// ground that stays put, so a scatter prop set to settle on static
    /// ground passes through them (see `scatter_draw::settles_on`).
    moved_statics: std::collections::HashSet<u32>,
    /// This frame's projected mesh-collider wireframe segments (screen space).
    mesh_wire_gizmo: Vec<(Vec2, Vec2)>,
    /// This frame's projected particle-emitter gizmo: the selected track's birth shape,
    /// emit-direction and force arrows, as colored `(a, b, rgb)` screen segments.
    particle_gizmo: Vec<(Vec2, Vec2, [f32; 3])>,
    /// Project-wide render settings (retro / matter), edited in Project Settings.
    project: ProjectConfigDoc,
    /// The open project's root folder (holds `scenes/`, `models/`, `scripts/`…).
    project_root: PathBuf,
    /// An exported build's per-user data folder: where `save.*`, `replays/`,
    /// `user://` and a crash report go instead of the install folder. `None`
    /// everywhere else (the editor, `run`, `shot`, `play`, a browser), which
    /// keeps them in the project. See [`user_data`].
    data_root: Option<PathBuf>,
    /// Whether the Project Settings window is open.
    show_project_settings: bool,
    /// Whether the Preferences (user-wide editor settings) window is open.
    show_preferences: bool,
    /// Whether the New/Open Project window is open, + its path text field.
    show_project_mgr: bool,
    project_path_buf: String,
    /// Dockable panel layout (Hierarchy / Inspector / Assets / Scene / Scripting).
    #[cfg(feature = "editor-ui")]
    dock_state: Option<egui_dock::DockState<EditorTab>>,
    /// When set, that one tab is shown maximized full-window (double-click a tab to
    /// toggle, F11 for the Game tab, Escape to restore); the dock layout is
    /// bypassed until it's restored.
    fullscreen_tab: Option<EditorTab>,
    /// The tab that was maximized last frame, and the UI clock when it was
    /// maximized: the "how to get back" hint shows for a moment after that and
    /// then fades, so nothing stays over the top of the view.
    #[cfg(feature = "editor-ui")]
    fullscreen_shown: Option<(EditorTab, f64)>,
    /// This frame's Escape went to taking the pointer back from the game, so it
    /// is spent: a maximized Game tab stays maximized until a second Escape.
    escape_freed_cursor: bool,
    /// The in-engine Scripting IDE (open files + Docs page).
    #[cfg(feature = "editor-ui")]
    ide: IdeState,
    /// 🎓 Learn tab state (see `learn.rs`).
    #[cfg(feature = "editor-ui")]
    learn: learn::LearnState,
    /// Uploaded tilemap geometry, keyed by node. Rebuilt only
    /// when a grid or its sheet actually changes — see `sprite2d.rs`.
    tilemaps: HashMap<Entity, sprite2d::TileGpu>,
    /// The asset selected in the browser (shown in the Inspector); `None` = a node.
    selected_asset: Option<String>,
    /// The full multi-selection in the browser (Ctrl/Shift-click); the primary is
    /// `selected_asset`. Used for bulk move/delete.
    asset_selection: Vec<String>,
    /// Resolution-simulator framing for the Scene tab.
    aspect_mode: AspectMode,
    viewport_zoom: f32,
    /// The Scene tab's rect (logical points), captured each frame — gates picking.
    #[cfg(feature = "editor-ui")]
    scene_rect: Option<egui::Rect>,
    scene_name: String,
    /// The prefab being edited on its own, if any.
    ///
    /// A prefab is a reusable subtree, and reusable things get edited in
    /// isolation — so double-clicking one loads it into the world by itself and
    /// sets this. While it is set, saving writes the world back to this file as
    /// a prefab, not to a scene, and the viewport says so. Opening a scene
    /// clears it, which is the only way out and is what makes "am I editing a
    /// prefab" a question with one answer.
    editing_prefab: Option<PathBuf>,
    /// Selected entities (multi-select); the gizmo/inspector act on the last one.
    selection: Vec<Entity>,
    /// The selection is held: clicks in the Scene viewport and the Hierarchy,
    /// and the arrow-key step, all leave it exactly as it is.
    ///
    /// For the ordinary case of editing one node's fields while clicking around
    /// the rest of the scene — reading a value off another node, dragging a
    /// light to see the effect on the node you are tuning. Toggled from the
    /// Inspector's name row (🔒), which is also the one place that can always
    /// see it.
    ///
    /// **It never locks the selection empty.** The lock's only switch lives on
    /// the name row, and that row is drawn for the selected node — so a lock
    /// held over nothing would hide the control that releases it. Locking
    /// requires a selection, and `enforce_selection_lock` releases the lock if
    /// the world takes one away (the node deleted, the scene switched).
    selection_locked: bool,
    /// A selected armature bone `(rigged-mesh entity, skeleton node index)` — clicked in
    /// the Hierarchy's bone tree. Bones aren't ECS entities, so this rides alongside
    /// `selection` (they're mutually cleared) and drives the Inspector's bone editor.
    bone_selection: Option<(Entity, usize)>,
    /// Pivot-edit mode: while on, a bone/object gizmo drag moves that object's rotation
    /// Pivot (its joint) instead of posing it — set from the bone Inspector.
    pivot_edit: bool,
    /// Folder nodes collapsed in the Hierarchy (their children are hidden). Toggle
    /// with the triangle or Enter on a selected folder.
    collapsed: std::collections::HashSet<Entity>,
    /// Set by `set_scene_file`; the Hierarchy folds every parent once and clears it.
    /// See the note there — a freshly opened scene should not be a wall of rows.
    hier_fold_pending: bool,
    /// A new asset is waiting for its name — the modal is up, holding what has
    /// been typed so far.
    ///
    /// Asked before the file is written, so the asset is born with the name you
    /// gave it and nothing ever points at a placeholder. Creating first and
    /// renaming after is how `NewEffect3` ends up shipping in a game.
    new_asset_prompt: Option<(NewAsset, String)>,
    /// The Hierarchy's search text (empty = draw the tree).
    hier_search: String,
    /// Whether that search reaches switched-off nodes. Enabled-only by default,
    /// which is the same rule `find()` follows in a script — one answer to "does
    /// off mean off", wherever you do the looking.
    hier_scope: floptle_script::FindScope,
    /// The engine Console: captured script logs/warnings/errors + its view filters.
    console: ConsoleState,
    /// Player-input state fed to scripts (the Lua `input` API), accumulated from
    /// window events. Edge sets + deltas are cleared each frame after scripts run.
    input_keys: std::collections::HashSet<String>,
    input_keys_pressed: std::collections::HashSet<String>,
    input_keys_released: std::collections::HashSet<String>,
    input_buttons: [bool; 3],
    input_buttons_pressed: [bool; 3],
    input_mouse_delta: (f32, f32),
    input_scroll: f32,
    /// Characters typed this frame, resolved by the OS keyboard layout — the
    /// Lua `input.typed()` and what a focused UI text field consumes.
    ///
    /// Separate from the key sets because they answer different questions:
    /// `input.pressed("q")` is a physical key (azerty types `q` and gets `a`),
    /// and this is what the player meant to write. A paste arrives through
    /// here too, so a game never has to special-case Ctrl-V.
    input_typed: String,
    /// The per-tick twin, drained by `fixedUpdate` like every other edge.
    tick_typed: String,
    /// Per-gameplay-tick input accumulators (docs/multiplayer.md §3): edges and
    /// deltas bank here in parallel with the per-frame sets above, and are consumed
    /// by each `fixedUpdate` tick — so a key pressed between ticks is never lost,
    /// and the per-tick snapshot is exactly what netcode input commands will carry.
    tick_keys_pressed: std::collections::HashSet<String>,
    tick_keys_released: std::collections::HashSet<String>,
    tick_buttons_pressed: [bool; 3],
    tick_mouse_delta: (f32, f32),
    /// Wall seconds of input the tick accumulators hold: every frame's input
    /// interval since a tick last read them. What the next tick's `inputDt`
    /// reads, beside the mouse motion it drains.
    tick_input_span: f32,
    /// The measured wall time between the starts of the last two frames,
    /// before `smooth_dt` snaps it to the display: the span this frame's
    /// input was gathered over. Taken by the frame pass as `inputDt`; `None`
    /// where nothing measured it (a test stepping play directly), and the
    /// frame's `dt` stands in.
    frame_input_dt: Option<f32>,
    tick_scroll: f32,
    /// The action layer's device truth: physical key levels, mouse, and per-slot
    /// pad state. Filled from the same winit events as the string sets above
    /// (both, so raw-key scripts and action scripts always agree), plus the
    /// gamepad pump. See `crate::input_actions`.
    raw_input: floptle_input::RawInput,
    /// Source edges banked since the last tick resolve — the action-layer twin
    /// of `tick_keys_pressed`. Drained per gameplay tick so a button tapped
    /// between two ticks still reaches `fixedUpdate`.
    tick_input_edges: (
        std::collections::HashSet<floptle_input::Source>,
        std::collections::HashSet<floptle_input::Source>,
    ),
    /// The gamepad backend. Polled once per frame; absent hardware is fine.
    /// Absent *hardware support* is a different thing — a dedicated server does
    /// not compile gilrs at all, because it links libudev at load time.
    #[cfg(feature = "devices")]
    pads: floptle_input::Pads,
    /// `input.ron`'s last-seen mtime, so an external edit hot-reloads the map
    /// exactly once (the same trick the shader and script watchers use).
    input_map_mtime: Option<SystemTime>,
    /// Which actions the project's scripts actually reference, deduped — the
    /// Input settings list is driven by this rather than by memory.
    input_scan: crate::input_scan::InputScan,
    /// "new action…" text in the Input settings.
    /// The Input settings' open entry and half-typed name.
    #[cfg(feature = "editor-ui")]
    input_ui_state: crate::input_editor::InputUiState,
    /// Where an armed press-to-bind will put what is pressed.
    #[cfg(feature = "editor-ui")]
    input_capture: Option<crate::input_editor::CaptureTarget>,
    /// Which ⚙ Settings section is showing, and the cross-section search box.
    #[cfg(feature = "editor-ui")]
    settings_section: crate::settings_ui::SettingsSection,
    settings_search: String,
    /// A live resolve of the current devices for the Input settings' tester,
    /// independent of the gameplay one: you edit bindings with the
    /// game view unfocused, which is exactly when gameplay input reads neutral,
    /// so a tester sharing that state would always look dead.
    input_test_rt: floptle_input::ActionRuntime,
    input_test_state: floptle_input::ActionState,
    /// The 60 Hz gameplay-tick accumulator driving `fixedUpdate` + physics, and the
    /// tick counter (the netcode timebase). Reset on Play.
    game_tick: floptle_core::FixedTimestep,
    game_tick_no: u64,
    /// What a tick really costs, and whether the game has fallen behind real
    /// time. Reset on Play. See `Editor::note_tick_load`.
    tick_load: floptle_core::TickLoad,
    /// The overload has been reported this Play session — or, while `Some`,
    /// will be once the profiler has this many more frames to name the costs.
    tick_overload_said: bool,
    /// The catch-up budget's first dropped ticks this Play were reported.
    tick_budget_said: bool,
    tick_overload_report_in: Option<u32>,
    /// Frame-step: while `paused` freezes the gameplay tick, this releases exactly this
    /// many ticks — scripts, physics and animation each advancing one step. A fighter is
    /// authored in single frames, and "is this jab 4 frames of startup or 5" cannot be
    /// answered by watching it at full speed.
    tick_steps: u32,
    /// Said once, if a scene render ever finds its device incomplete. See the
    /// `else` at the end of `render_world_into`'s six-way bind.
    warned_incomplete_device: bool,
    /// The in-editor multiplayer session (docs/multiplayer.md §12 2b): the play
    /// world hosts, an optional ghost-client world joins over the in-process hub
    /// with simulated latency/loss, and cyan gizmos show its view. Torn down on Stop.
    net_hub: Option<floptle_net::MemoryHub>,
    net_server: Option<floptle_net::NetSession>,
    net_client: Option<(floptle_net::NetSession, floptle_core::World)>,
    /// The scene doc captured at host time — the baseline any ghost client loads
    /// (exactly what a remote client would load from disk).
    net_scene_doc: Option<floptle_scene::SceneDoc>,
    /// Harness link conditions: one-way latency in ticks + unreliable-drop chance.
    net_latency_ticks: u64,
    net_loss: f32,
    /// Draw the ghost client's replicated positions as cyan gizmo spheres.
    net_ghosts: bool,
    show_net_panel: bool,
    /// "Test as remote player" (2c): the play world's client session (the play
    /// world predicts) + the hidden authoritative server behind the link.
    net_play_client: Option<floptle_net::NetSession>,
    net_hidden: Option<net::HiddenServer>,
    /// The play world's predicted node + its rewind-replay bookkeeping.
    net_predictor: Option<(Entity, floptle_net::Predictor)>,
    /// Once-per-play warning that the local test harness drops `terrain.*` edits.
    net_terrain_warned: bool,
    /// Once-per-play warning that a terrain edit couldn't reach the sim's
    /// collider copy (no matching terrain collider) — a silent miss here reads
    /// as "standing on an invisible old surface" and is unfindable later.
    terrain_mirror_warned: bool,
    /// The "rebuilding the script mirror every frame" warning has been said
    /// this Play session.
    pub(crate) mirror_churn_warned: bool,
    /// Space time (solar demo S2): seconds of on-rails celestial time, advanced
    /// each gameplay tick by `space_warp × tick_dt`. Drives every
    /// `CelestialBody` node's Kepler position.
    space_time: f64,
    /// Current time-warp multiplier (`space.warp(m)` requests land here).
    space_warp: f64,
    /// `physics.pause(on)`: while true the sim's step is skipped entirely each
    /// tick (scripts, rails, streaming all keep running) — loading screens,
    /// cutscenes, pause menus. Reset to false when Play starts.
    physics_paused: bool,
    /// Warp-coasting rails (S4): body eid → (dominant celestial eid, captured
    /// Kepler conic). While warp > 1 each in-flight body is driven analytically
    /// from its cached conic — drift-free at any warp; cleared at warp 1.
    space_coast: std::collections::HashMap<u32, (Entity, floptle_core::frames::Kepler)>,
    /// A1 render targets: target name → its allocated texture + views.
    /// Registered in the raster texture table as `rt:<name>` so materials/UI
    /// images sample the live feed; rendered by `update_render_targets` at the
    /// camera's own size and refresh rate.
    render_targets: std::collections::HashMap<String, crate::render_targets::RenderTarget>,
    /// When each render target last redrew (the elapsed clock), which is what
    /// turns a camera's `target_hz` into skipped frames.
    render_target_last: std::collections::HashMap<String, f32>,
    /// Target names already warned about (over the limit, or claimed twice), so
    /// a scene-authoring mistake is reported once and not every frame.
    render_target_warned: std::collections::HashSet<String>,
    /// The layers stacked cameras draw into, and the pass that lays them over
    /// a frame. See [`crate::camera_stack`].
    camera_stacks: crate::camera_stack::CameraStacks,
    /// How many stack layers the fullscreen Game frame has ready this frame,
    /// at what size: rendered in `render` before the surface is borrowed and
    /// laid over in `draw_frame`.
    surface_stack: Option<((u32, u32), usize)>,
    /// Each dynamic body's current dominant celestial (sim body eid → celestial
    /// node index): the carried patched-conic frame. On a dominance change the
    /// body's sim velocity is re-expressed in the new frame so its world
    /// velocity stays continuous across the SOI seam (see space.rs).
    ///
    /// A script writing a body's position or velocity, or `assembly.teleport`,
    /// drops the body's entry. A teleport is not a flight across a boundary,
    /// and the velocity a script gives is already in the frame the body is in
    /// now. With the entry kept, the next carry read the jump as a crossing and
    /// added the old frame's velocity minus the new one's: a crew put down at
    /// rest on a moon inside its planet's sphere was handed the moon's orbital
    /// speed backwards and flew off it.
    space_frame: std::collections::HashMap<u32, Entity>,
    /// Each celestial's rails position as of the last tick: the "before" of
    /// the carry's per-tick delta. Empty at Play start.
    space_rails_prev: std::collections::HashMap<Entity, DVec3>,
    /// The statics the rails carry, each with the celestial it rides, as of
    /// a point in the change log (see `Editor::carried_statics`).
    carried_statics: Option<space::CarriedStatics>,
    /// Physics LOD for distant compound craft (root eid → state): far from the
    /// camera, landed craft freeze in the carried frame and in-flight craft
    /// coast on analytic Kepler rails; both wake on approach (see space.rs).
    compound_lod: std::collections::HashMap<u32, crate::space::CompoundLod>,
    /// `node.carry` for this tick (body or assembly root eid → the world
    /// displacement of the frame it rides in), and summed over the frame's
    /// ticks for the next frame pass (see space.rs, play_step.rs).
    tick_carry: std::collections::HashMap<u32, [f64; 3]>,
    frame_carry: std::collections::HashMap<u32, [f64; 3]>,
    /// Every celestial's rails move this tick, for the frame a node the
    /// tick's scripts moved is drawn in (see `tick_blend::frame_carry`).
    tick_frames: Vec<tick_blend::TickFrame>,
    /// Every terrain collider's query-meshing totals as of the last frame
    /// (see `publish_query_meshing`).
    query_meshing_totals: (u64, f64, u64),
    /// Models whose refused texture-array merge the Console has named.
    merge_refusals_said: std::collections::HashSet<String>,
    /// Each rigged model's default spring bones, from a `.springs.ron` beside
    /// it, by asset path: what a node with none of its own swings by.
    spring_defaults: HashMap<String, floptle_core::SpringBones>,
    /// Kinematic bodies on a moving world as the last tick left their nodes,
    /// with that tick's carry: a node found elsewhere when the next tick
    /// starts was moved outside `fixedUpdate`. See `warn_kinematic_moved_between_ticks`.
    kin_tick_poses: Vec<(Entity, DVec3, f64)>,
    /// What the fixed step moved, drawn blended between ticks: see
    /// `tick_blend`.
    tick_blend: tick_blend::TickBlend,
    /// Kinematic bodies told so this Play, by entity index.
    kin_between_ticks_warned: std::collections::HashSet<u32>,
    /// Compounds exempt from distant-craft LOD (`assembly.keepLive`): they stay
    /// in full physics however far the camera roams — the piloted vessel sets
    /// this while the map view is open so it remains controllable (see space.rs).
    lod_keep_live: std::collections::HashSet<u32>,
    /// Compounds a script took off the warp rails (`assembly.coast(node,
    /// false)`): time warp leaves them in realtime physics (see space.rs).
    coast_off: std::collections::HashSet<u32>,
    /// Compounds a script has pushed lately (root eid → seconds of grace
    /// left): far from the camera they stay live until a second after the
    /// last push, rather than being re-filed as frozen between one tick's
    /// thrust and the next.
    lod_woken: std::collections::HashMap<u32, f64>,
    /// Warp-coasting rails for live compounds (root eid → dominant celestial
    /// eid + captured conic): while warp > 1 an in-flight vessel is driven
    /// analytically, exactly like single bodies' `space_coast` (see space.rs).
    compound_coast: std::collections::HashMap<u32, (u32, floptle_core::frames::Kepler)>,
    /// Real hosting (quic): Predicted nodes owned by remote peers — each runs
    /// its scripts with its owner's replayed input in the tick loop (the
    /// one-script model, server side). Empty on the loopback harness.
    net_remote_predicted: Vec<(Entity, u64)>,
    /// Real hosting: the lag-comp history ring (the hidden harness server
    /// keeps its own inside `HiddenServer`).
    net_history: floptle_net::LagHistory,
    /// The rollback session's driver, when the scene has `Rollback` nodes and a
    /// session is running (`docs/multiplayer.md`). `None` offline
    /// and in an `Authority`/`Predicted`-only session — a Rollback node with no
    /// driver behind it is just a local node, which is exactly what local versus
    /// wants.
    net_rollback: Option<rollback::RollbackDriver>,
    /// Host: the referee (`docs/multiplayer.md` §5) — a second,
    /// headless simulation of the same match advanced only to the confirmed
    /// frontier. It never guesses and never rolls back, so its state is the
    /// authoritative one and every peer's checksum is judged against it.
    net_referee: Option<shadow::ShadowSim>,
    /// The newest tick the referee has published a verdict for.
    net_referee_reported: u64,
    /// The game tick a rollback stall was last reported to the Console at
    /// (0 = not stalled). Rate-limits the flow diagnostic to once a second, and
    /// swallows the first second so ordinary jitter absorption stays silent.
    net_flow_reported: u64,
    /// Has this match's "is anything actually running the fighters?" check run?
    /// Structural, so it is answered once per session rather than per tick.
    net_rollback_orphans_checked: bool,
    /// Nodes already reported for "a snapshot got past the ingest guard for a
    /// driver-owned node". Once per node per session: it is a
    /// structural disagreement, and repeating it every frame would bury the
    /// Console under the same line.
    net_driven_drop_reported: std::collections::HashSet<u32>,
    /// The rollback input delay the game chose (`net.host{ inputDelay = n }` or
    /// `net.setInputDelay(n)`), in ticks. `None` = derive it from the worst
    /// peer's measured RTT at match start.
    ///
    /// Two ticks was a hard-coded constant, which is right only for peers in
    /// the same building. Past 33 ms one-way the driver mispredicts on
    /// essentially every tick and re-simulates six times the work, correctly
    /// and unplayably.
    net_input_delay: Option<u8>,
    /// The collision layer that blocks line of sight for interest management
    /// (`net.host{ interestOcclusion = "Level" }`). `None` = distance alone
    /// decides, which is the default and the right answer for most games.
    ///
    /// Held here rather than in [`floptle_net::InterestConfig`] because it is a
    /// name, and that config is `Copy` and lives on the wire side of the fence;
    /// resolving a name to a layer bit needs the project's table, which is the
    /// editor's.
    net_occlusion_layer: Option<String>,
    /// Voice chat: the microphone, the encoder, and one stream per remote
    /// speaker. Lives with the session rather than the scene —
    /// a server switching maps must not cut a conversation off mid-sentence.
    #[cfg(feature = "devices")]
    voice: voice::VoiceChat,
    /// A pending "test voice from a WAV" file pick. Async,
    /// through `native_dialog`, because rfd's blocking picker kills the editor
    /// on Linux — no picker in this editor reaches rfd directly.
    #[cfg(feature = "editor-ui")]
    voice_test_pick: Option<std::sync::mpsc::Receiver<Vec<PathBuf>>>,
    /// Values already reported by the replay audit, once per
    /// session. A script that reads an un-restored value reads it every
    /// correction, and the same line sixty times a second is a diagnostic
    /// nobody reads.
    net_replay_audit_reported: std::collections::HashSet<String>,
    /// The most recently played-back replay, kept so its world can be inspected
    /// after the run (and so it isn't dropped mid-frame).
    net_replay: Option<shadow::ShadowSim>,
    /// 🌐 panel text buffers: the LAN host port, the join address, the relay.
    net_host_port: String,
    net_join_addr: String,
    net_relay_addr: String,
    /// The join-by-code buffer (a lobby code: six characters on Floptle
    /// Cloud, five on a self-hosted relay).
    net_join_code: String,
    /// The live lobby code while hosting via a relay.
    net_lobby_code: Option<String>,
    /// **The lobby code this server should reclaim rather than be given a new
    /// one**. Set by `floptle serve --lobby-code` or
    /// `FLOPTLE_LOBBY_CODE`; `None` for every player-hosted session, which is
    /// every session in the editor.
    ///
    /// It survives a re-host, so a relay restart returns the same six
    /// characters rather than stranding everybody holding them.
    pub(crate) net_reclaim_code: Option<String>,
    /// The managed deployment a fleet server is (`FLOPTLE_DEPLOYMENT_ID`),
    /// told to the relay with every host request. `None` outside the fleet.
    pub(crate) net_deployment: Option<String>,
    /// The exported build this is (`floptle-game.ron`'s `build`), told to the
    /// relay with every keyed host request. `None` outside an exported build.
    pub(crate) build_id: Option<String>,
    /// `net.join(addr, {timeout = …})` — how long the next join waits on a
    /// waking server. Applied when the client session is created.
    pub(crate) net_join_timeout: Option<f32>,
    /// Join tokens: the client's held Hello, the server's token check.
    pub(crate) net_ident: net_identity::NetIdentity,
    /// The relay address this session is actually hosted through, when it is.
    ///
    /// Distinct from `net_relay_addr`, which is the 🌐 panel's text buffer. It
    /// exists so the engine can tell "no code because this is not a relay host"
    /// from "no code because the relay went away" — the same `None`, and very
    /// different situations.
    net_relay_hosting: Option<String>,

    /// The last thing a managed relay said to this host about the session —
    /// today, that the account is at its player ceiling.
    ///
    /// Kept rather than only printed, because the people it concerns are the
    /// friends who cannot get in, and they are looking at the game's own lobby
    /// screen rather than at the developer's console. `net.notice()` is how a
    /// game puts it there.
    net_notice: Option<String>,
    /// `maxPlayers` of the session being hosted: what its listing says it
    /// takes.
    net_listing_max: u32,
    /// Why the last listing could not even be asked for — no session, or one
    /// that is not on a relay — for `net.listing()`. `None` once the transport
    /// has the listing and answers for it.
    net_listing_refused: Option<String>,
    /// player mode (`--play`, or a `floptle-game.ron` manifest next to the
    /// binary — what File ⏵ Export Game… produces): boot straight into Play,
    /// Game view fullscreen, no editor chrome. F1 = the multiplayer menu.
    player_mode: bool,
    /// The window title in player mode (the export manifest's `title`).
    game_title: String,
    /// May a script's `http.*` reach loopback and private addresses? Only the
    /// interactive editor says yes — a developer hitting `localhost:3000`
    /// during Play is the ordinary case. A shipped game, a dedicated server
    /// and `floptle run` leave it at the default, which refuses; the policy
    /// is `floptle_script::http_policy`, and it is applied at Play start.
    http_allow_local: bool,
    /// `--script-budget-ms` for this run (`floptle run`, `floptle play`):
    /// beats the project's `script_budget_ms`. Applied at Play start.
    script_budget_override: Option<u64>,
    /// The engine version an older project is upgraded to when it opens, for
    /// tests: an in-workspace build reports 0.0.0 and upgrades nothing.
    #[cfg(test)]
    upgrade_to_for_test: Option<String>,
    /// The retro target's dimensions as last applied, so any change to them —
    /// Project Settings, a window resize, or a script's `app.setRetroHeight` —
    /// is noticed by one comparison rather than by whichever watcher happened to
    /// be looking.
    retro_applied: (u32, u32),
    /// The project settings as they were when Play started, restored on Stop.
    ///
    /// `app.setVsync` and the retro knobs write the live `ProjectConfigDoc`, and
    /// that same doc is what `save_project` writes to `project.ron` — so a
    /// player-facing setting changed during a playtest would otherwise be
    /// written into the file that ships. `None` outside Play.
    play_project: Option<floptle_scene::ProjectConfigDoc>,
    /// File ⏵ Export Game… dialog state: visibility, target folder, the game
    /// title to stamp, the build-target index (`EXPORT_TARGETS`), and the
    /// last result line.
    show_export: bool,
    export_dir: String,
    export_title: String,
    export_target: usize,
    export_status: Option<String>,
    /// The last successful export's folder — powers the dialog's "Open folder".
    export_done: Option<PathBuf>,
    /// When the last crash-recovery autosave was written (see `autosave_tick`).
    last_autosave: Option<Instant>,
    /// An autosave newer than the scene file was found at load — the recovery
    /// prompt is up ("restore unsaved work?"); holds the autosave path.
    autosave_prompt: Option<PathBuf>,
    /// A crash note the previous run left behind (see `report.rs`). Shown once, at
    /// startup, because the moment a report is worth most is the one where the window
    /// that would have asked for it no longer exists.
    crash_prompt: Option<String>,
    /// An export waiting on a background job — fetching a published engine
    /// template, or (source checkouts only) building one. Polled each frame;
    /// the export finishes when its binary lands.
    #[cfg(feature = "editor-ui")]
    export_job: Option<export::ExportJob>,
    /// Desynced ticks whose per-value breakdowns have not all arrived yet —
    /// the reports cross the wire after the desync itself.
    net_desync_pending: Vec<u64>,
    /// The tick input snapshot most recently fed to `fixedUpdate` — cloned so
    /// prediction can record + ship exactly what the scripts saw.
    last_tick_input: floptle_script::InputSnapshot,
    /// A script asked (via `input.lockMouse()`) to hold the cursor grabbed + hidden for
    /// free-look. This is the game's standing wish, not the state of the OS grab — see
    /// `cursor_freed`, which defers it. Reset when play ends.
    script_mouse_lock: bool,
    /// The editor has taken the pointer back from a running game (Escape). The
    /// game's `script_mouse_lock` wish is remembered but not applied, so the
    /// cursor stays yours until you click back into the Game view.
    ///
    /// Without this, Escape was useless against the game that needs it most: a
    /// first-person camera calls `setMouseLocked(true)` from `update`, every
    /// frame, so the grab it released came straight back on the next one. The
    /// only way out was to defocus the whole window at the OS level, which is
    /// what people were actually doing.
    cursor_freed: bool,
    /// The active cursor grab is only a confine (X11 has no OS-level lock): the
    /// cursor can still wander inside the window, so we re-center it every frame.
    cursor_lock_soft: bool,
    /// The Game viewport has trapped the cursor (clicked into it while playing):
    /// the OS cursor is grabbed+hidden and confined to the Game rect, all input goes
    /// to the game, and only Escape (or Stop) releases it. Prevents the mouse from
    /// wandering onto editor panels while you play.
    game_trap: bool,
    /// A middle-mouse pan drag is in progress over the Scene viewport (cursor grabbed
    /// so the raw delta never hits a window edge); `pan_press` restores the pointer
    /// to where the drag began on release.
    panning: bool,
    pan_press: Option<Vec2>,
    /// Offscreen target for the Inspector's spinning model / material preview.
    preview: Option<PreviewTarget>,
    /// Offscreen 16:9 target for the Inspector's selected-camera POV preview.
    cam_preview: Option<PreviewTarget>,
    /// Offscreen target for the Game viewport, used only when the Scene and Game tabs are
    /// both visible (split) so each renders an independent camera view. Sized to the Game
    /// tab; `game_vp_dims` tracks its pixel size so it's only rebuilt on resize.
    game_vp: Option<PreviewTarget>,
    game_vp_dims: (u32, u32),
    /// The split Game viewport's own PostStack (sized with `game_vp`), so the scene's
    /// PostProcess node applies there exactly like in the full-window view.
    game_post: Option<floptle_render::PostStack>,
    /// The docked/split Game viewport's own retro pass, sized to the panel's aspect (the
    /// shared `retro` is sized to the window). Lets a docked Game tab pixelate + dither
    /// exactly like the fullscreen view instead of rendering crisp.
    game_retro: Option<Retro>,
    /// The Game tab's screen rect (points), captured each frame it draws, used to size
    /// `game_vp` on the next frame.
    #[cfg(feature = "editor-ui")]
    game_rect: Option<egui::Rect>,
    /// Preview orbit angle (radians), whether it auto-spins, and the zoom (camera
    /// distance multiplier — smaller = closer).
    preview_spin: f32,
    preview_spinning: bool,
    preview_zoom: f32,
    /// Cached image for a selected texture asset: (path, egui handle, dims).
    #[cfg(feature = "editor-ui")]
    preview_image: Option<(String, egui::TextureHandle, [usize; 2])>,
    /// The material being previewed/edited when a material asset is selected:
    /// (path, editable Material).
    preview_material: Option<(String, Material)>,
    /// Parsed floor-plan preview of the selected `maps/*.map.ron` (cached by
    /// path + mtime; rebuilt by the Inspector's map-asset panel on demand).
    map_asset_preview: Option<map_edit::MapAssetPreview>,
    /// Active editing tool (keys 1-4); drives which gizmo handles are shown.
    tool: Tool,
    /// Cursor position in physical pixels (cached from `CursorMoved`).
    cursor: Option<Vec2>,
    /// Gizmo geometry + hover state, rebuilt every frame.
    gizmo: Option<GizmoFrame>,
    /// The gizmo handle currently being dragged, if any.
    grabbed: Option<Handle>,
    /// Start-of-drag snapshot for the grabbed handle.
    drag: Option<DragState>,
    /// Start transforms of the other selected entities in a multi-select gizmo
    /// drag (primary excluded; so is any node whose ancestor is also selected —
    /// the parent's move already carries it). The whole selection moves together.
    drag_group: Vec<(Entity, Transform)>,
    /// A press on an already-selected node with the Select or Move tool: the
    /// node and where the press was. Past a few pixels of travel it becomes
    /// a free move of the node itself; released before that, it was a click.
    body_arm: Option<(Entity, Vec2)>,
    /// A Place-tool drag in progress (see `place.rs`).
    place_drag: Option<place::PlaceDrag>,
    /// The Place tool turns what it places to follow the surface's normal.
    place_align: bool,
    /// The Model tool's drag is pulling a block it grew with Shift (see
    /// `map_extrude_to_new`): released without moving, the block is undone.
    map_extrude_drag: bool,
    /// A vertex-snap drag in progress (see `vertex_snap.rs`).
    vertex_drag: Option<vertex_snap::VertexDrag>,
    /// V is held over the viewport with the Move, Place or Model tool: a press
    /// grabs the selection by a corner.
    vsnap_held: bool,
    /// This V hold has snapped something, so it is not a tap.
    vsnap_used: bool,
    /// The Model tool's command on plain V, held until V is released.
    map_v_deferred: Option<map_keys::MapCmd>,
    /// Seconds since editor start, sampled each frame — drifts the volumetric
    /// fog's noise in every view (main + offscreen share one clock).
    fog_time: f32,
    /// Modifier key state (tracked from key events).
    ctrl: bool,
    shift: bool,
    alt: bool,
    /// Undo/redo history of whole-scene snapshots.
    history: History,
    /// Copied nodes (Ctrl+C), re-spawned by Ctrl+V.
    clipboard: Vec<floptle_scene::NodeDoc>,
    /// The OS clipboard (lazy) — node copies also land here as tagged RON, so
    /// paste works across scene switches, editor instances, and projects.
    #[cfg(feature = "editor-ui")]
    os_clipboard: Option<egui_winit::clipboard::Clipboard>,
    /// A build's own system clipboard, kept alive for the session so a game's
    /// text fields can copy and cut. See `Editor::os_clipboard_set`.
    #[cfg(all(not(feature = "editor-ui"), not(target_arch = "wasm32")))]
    player_clipboard: Option<arboard::Clipboard>,
    /// The last text a package put on the clipboard, so an identical repeat is
    /// skipped. A package calling `ed.copy` every frame would otherwise take the
    /// system selection sixty times a second.
    last_ext_copy: Option<String>,
    /// An inspector/gizmo edit session is open — coalesces a drag into one undo step.
    editing: bool,
    /// The pre-edit scene snapshot captured at the start of this frame.
    frame_snapshot: Option<floptle_scene::SceneDoc>,
    /// The selection as of the last history-frame boundary. A change against
    /// this baseline (with no other undo step minted in between) becomes a
    /// [`Snapshot::Selection`] step — see [`Editor::begin_history_frame`].
    sel_baseline: Vec<Entity>,
    /// Swallow the next boundary's selection diff: set whenever selection moved
    /// for a reason that is already on the history (an edit's own snapshot) or
    /// must never be one (undo/redo/restore/scene loads/Play).
    suppress_sel_step: bool,
    /// The dock tab the user is focused in (updated each frame from the dock's
    /// focused leaf). Global scene shortcuts (Delete, arrows, F, Ctrl+C/V/D…) are
    /// suppressed while a timeline tab holds focus so it owns those keys for its
    /// own keyframes — see the key handler and `focused_in_timeline`.
    focused_tab: Option<EditorTab>,
    /// RMB press position + accumulated motion — distinguishes a look-drag from a
    /// context-menu click.
    rmb_press: Option<Vec2>,
    rmb_moved: f32,
    /// A pending viewport context menu at (screen-point, entity-under-cursor).
    #[cfg(feature = "editor-ui")]
    context_menu: Option<(egui::Pos2, Option<Entity>)>,
    /// Reference grid + snap settings.
    grid: GridConfig,
    show_grid_settings: bool,
    /// Project asset tree shown in the bottom file browser.
    asset_tree: Vec<AssetEntry>,
    /// Asset browser view mode: false = file tree, true = icon grid.
    assets_grid: bool,
    /// The folder the icon grid is currently showing (grid view only).
    assets_grid_dir: PathBuf,
    /// The Assets tab's search, type filter and pending reveal.
    #[cfg(feature = "editor-ui")]
    asset_browse: crate::assets::AssetBrowse,
    /// Thumbnails of the project's images, for the Assets tab and swatches.
    #[cfg(feature = "editor-ui")]
    asset_thumbs: crate::asset_thumbs::AssetThumbs,
    /// The Inspector's material view, when one is open (`material_view.rs`).
    #[cfg(feature = "editor-ui")]
    material_view: Option<crate::material_view::MaterialView>,
    /// In-flight native "Import files…" dialog: the picked files arrive on the
    /// channel, paired here with the destination folder chosen when it opened.
    /// `Some` while a dialog is open (button disabled). Works on Wayland via the
    /// XDG portal, where drag-and-drop from the file manager isn't delivered.
    import_rx: Option<(std::sync::mpsc::Receiver<Vec<PathBuf>>, PathBuf)>,
    /// Model conversions: the background search for models the engine
    /// cannot open, and the one being converted (see `model_convert`).
    #[cfg(feature = "editor-ui")]
    convert: crate::model_convert::ModelConverts,
    /// Named material presets loaded from assets/materials/.
    materials: Vec<(String, floptle_scene::MaterialDoc)>,
    /// Scratch buffer for the "save material" name field.
    mat_name_buf: String,
    /// The component clipboard — values copied from one component, pasteable onto
    /// another of the same kind (Inspector ⎘ / 📋).
    #[cfg(feature = "editor-ui")]
    component_clip: Option<ComponentClip>,
    /// Search text for the Inspector's "➕ Add Component" menu.
    add_component_filter: String,
    /// Text being typed into the Inspector's "add tag" field.
    tag_edit: String,
    /// The last selection primary the Hierarchy auto-scrolled to (so a viewport
    /// pick scrolls the tree exactly once, not every frame).
    hier_scrolled: Option<Entity>,
    /// The node (a selected node, or the model a selected bone belongs to) the
    /// Hierarchy last unfolded its parents for — once per selection, so a
    /// parent folded again afterwards stays folded.
    hier_revealed: Option<(Entity, bool)>,
    /// Text being typed into Project Settings' "new layer" field.
    layer_new: String,
    /// Play mode: scripts run; the pre-play authored scene is restored on stop.
    playing: bool,
    /// The physics sim while playing (built on Play, dropped on Stop).
    sim: Option<floptle_physics::Sim>,
    /// Paused (in play mode): the script clock freezes.
    paused: bool,
    /// Accumulated play-mode seconds (advances only while playing and not paused).
    play_t: f32,
    /// The simulation time (`simTime`) the frame pass and the late pass last
    /// read, so each pass's `simDt` is what the simulation advanced since that
    /// pass last ran. See `Self::sim_clock_for`.
    sim_t_update: f64,
    sim_t_late: f64,
    /// How far the drawn world moved between the last two frames drawn: the
    /// late pass's step of the smooth simulation clock, which is what bodies'
    /// interpolated poses advance by, or the frame's own step with no
    /// simulation. Scripts read it as `drawDt`; spring bones measure motion
    /// over it. Set by `Self::sim_clock_for`.
    draw_dt: f32,
    play_snapshot: Option<SceneDoc>,
    /// The open scene file as a project-root-relative path ("scenes/first.ron")
    /// — what multiplayer sessions name scenes by on the wire. Kept in lockstep
    /// with `scene_name` by [`Self::set_scene_file`].
    scene_rel: String,
    /// (name, rel) when Play started. A mid-play `scene.load(...)` renames the
    /// scene for the session; Stop restores both alongside the snapshot so the
    /// editor's scene saves back to its own file, not the played one's.
    play_scene_name: Option<(String, String)>,
    /// What an additive layer owning the world's environment borrowed, so
    /// `scene.unload` can give it back: `(the layer's tag, the base scene's
    /// Skybox/PostProcess nodes it put to sleep, the base scene's sun + fog)`.
    ///
    /// The sleeper list rather than "wake every environment node": that would
    /// also undo one the author disabled on purpose. And the `Light` by value
    /// because the base scene's file is not a reliable copy of it — a scene
    /// edited since Play began, or one the session switched to, would restore
    /// something the player never saw.
    env_layer: Option<(String, Vec<Entity>, floptle_core::Light)>,
    /// Parsed prefab files by path (mtime-validated) — `spawn("…")` every tick
    /// must not re-read + re-parse the asset.
    prefab_cache: HashMap<std::path::PathBuf, (Option<SystemTime>, Vec<floptle_scene::NodeDoc>)>,
    /// Compiled `.flsl` shaders by project-relative path (mtime hot reload).
    flsl_cache: shaders::FlslCache,
    /// Live group(3) material bindings per shader-material entity.
    flsl_binds: shaders::FlslBinds,
    /// The mask shader's group(3) binding per masked sprite
    /// ([`floptle_core::SpriteMask`]), refreshed each frame: see `sprite_mask`.
    mask_binds: shaders::FlslBinds,
    /// The live group(3) bindings themselves, one per distinct content
    /// (shader, params, textures), shared by every material made of the same —
    /// so a thousand parts with one look keep one batch — plus retired slots.
    flsl_pool: shaders::FlslPool,
    /// When the per-frame material walk last ran, and what it saw: a frame
    /// that changed no material, shader or texture skips the walk.
    flsl_gate: shaders::FlslGate,
    /// Live group(3) material bindings per (entity, part) — an `ObjectMaterials`
    /// override that names its own shader, distinct from the node's `flsl_binds`
    /// entry because a part's override is a whole material that can pick a
    /// different shader than the rest of the model, or none at all.
    obj_flsl_binds: shaders::ObjFlslBinds,
    /// Live group(3) bindings of the materials scripts draw shapes with.
    script_mat_flsl_binds: shaders::ScriptMatFlslBinds,
    /// Compiled `stage ui` `.flsl` shaders by path (mtime hot reload).
    ui_flsl_cache: shaders::UiFlslCache,
    /// Live UI-shader param bindings per element (keyed by entity index —
    /// the id the UI draw list carries).
    ui_flsl_binds: shaders::UiFlslBinds,
    /// Retired UI binding slots, reused before growing the registry.
    ui_flsl_free: Vec<floptle_render::UiBindingId>,
    /// `assets.warm`: images and material shaders being prepared ahead of
    /// their first use.
    warm: warm::Warm,
    /// Vector textures, drawn again at the size they cover on screen.
    svg_textures: svg_textures::SvgTextures,
    /// The scene's pictures loaded off the frame, for the switched-on nodes
    /// near the camera only (`texture_streaming`).
    texture_stream: texture_stream::TextureStream,
    /// The region streaming (`stream_region` nodes, `stream.*`).
    region_stream: region_stream::RegionStreamer,
    /// Compiled `stage post` `.flsl` screen shaders by path (mtime hot reload).
    post_flsl_cache: shaders::PostFlslCache,
    /// The pipelines behind them, and this frame's ordered pass list. one
    /// registry for the whole editor, not one per viewport: the scene's screen
    /// shaders belong to the scene, and the surface view and the docked Game
    /// view have to run the same list.
    post_shaders: Option<floptle_render::PostShaders>,
    /// The scene's baked global illumination, loaded from its `.fgi` — `None`
    /// until a volume is baked. Held here rather than in the renderer because
    /// the editor also draws it (the probe gizmo) and writes it (the bake).
    gi_baked: Option<floptle_gi::BakedGi>,
    /// The scene's baked navmesh, loaded from its `.fnav` — `None` until the
    /// volume is baked. Held here for the same reasons the GI bake is: the
    /// editor draws it, writes it, and hands it to a running game.
    nav_baked: Option<floptle_nav::NavMesh>,
    /// The running game's navmesh, with its `nav.obstacle` holes in it — what
    /// the overlay draws while playing, so it shows the surface the units are
    /// actually using rather than the bake they started from. `None` when
    /// nothing is carved, and dropped on Stop along with the holes themselves.
    nav_carved: Option<floptle_nav::NavMesh>,
    /// The carve count the snapshot above was taken at.
    nav_carved_rev: u64,
    /// How long the last navmesh bake took, and how many triangles went into
    /// it, so the Inspector can say without gathering geometry every frame.
    nav_seconds: f32,
    nav_triangles: usize,
    /// Which file the bake in hand came off disk from, if it was loaded rather
    /// than just made. Shown in the Inspector: "my bake vanished" is a report
    /// nobody can act on until they can see whether one was found and where it
    /// was looked for.
    nav_loaded_from: Option<std::path::PathBuf>,
    /// Which scene's sidecar bakes — the `.fnav` and the `.fgi` — are the ones
    /// currently in hand.
    ///
    /// **The backstop for `adopt_scene_bakes`.** Five separate places open a
    /// scene, and the bakes were missing from two of them for months: the boot
    /// path (which assigns `project_root` directly rather than going through
    /// `open_project`, so a Hub-launched editor never loaded either file) and a
    /// `scene.load` during Play. Both failed silently — a level with no navmesh
    /// looks exactly like a level nobody baked — so the reasonable conclusion
    /// was that baking does not stick, and the reasonable response was to bake
    /// again every single session.
    ///
    /// Remembering which scene the bakes belong to turns "every entry point has
    /// to remember to call this" into something the editor can check for itself:
    /// `tick_nav_autobake` compares this against the open scene every frame and
    /// loads them if they disagree. A sixth entry point cannot reintroduce the
    /// bug.
    bakes_loaded_scene: Option<std::path::PathBuf>,
    /// A navmesh bake running on another thread.
    nav_job: Option<nav_bake::NavJob>,
    /// The level's shape as of the last sample.
    nav_watch_stamp: u64,
    /// What the bake in hand was made from, so an automatic rebake asks for a
    /// bake that would be different rather than one it already has.
    nav_baked_stamp: u64,
    /// The world revision the nav watch stamp was computed at. While the world
    /// has not been written to, re-hashing the level cannot change the answer —
    /// see `tick_nav_autobake`.
    nav_watch_rev: u64,
    /// Seconds since the last time `tick_nav_autobake` actually sampled the
    /// level. The hash is throttled to this, not to
    /// `World::revision()` deltas — a streamed level moves the revision on
    /// nearly every frame, which left the old revision-only gate barely
    /// throttling anything during exactly the period it most needed to.
    nav_watch_elapsed: f32,
    /// The stamp of the level shape that most recently gathered no geometry
    /// to bake. An empty gather is a real, storable result —
    /// without recording it, `tick_nav_autobake` retried the (main-thread,
    /// O(scene)) gather forever on any level whose ground genuinely has not
    /// arrived yet, logging "nothing to bake" every settle cycle.
    nav_empty_stamp: Option<u64>,
    /// The `.fnav` beside this scene could not be read, so it wants making
    /// again. Set when the scene loads and acted on a frame later, once the
    /// scene has finished arriving.
    nav_heal: bool,
    /// What the last bake's box left out of the level, if anything — see
    /// [`nav_bake::coverage_warning`].
    nav_coverage: Option<String>,
    /// A bake in progress, advanced a slice per frame.
    gi_bake: Option<gi_bake::GiBake>,
    /// Force the next `refresh_gi` to re-upload even if nothing looks changed
    /// (a fresh scene load, a cleared bake).
    gi_dirty: bool,
    /// `--bake-gi`: bake the open scene's light probes and quit.
    ///
    /// A batch bake is a real thing to want — re-light a dozen scenes after
    /// moving the sun, or bake on a build machine so the `.fgi` ships without
    /// anyone having remembered to press the button. It is also the only way to
    /// exercise the bake end to end without a hand on the mouse, which is why it
    /// exists at all rather than after somebody asked.
    ///
    /// `None` = the ordinary editor. `Some(false)` = asked for, not yet started.
    /// `Some(true)` = running; quit when it finishes.
    auto_bake_gi: Option<bool>,
    /// `--auto-play`: still to press Play on the first frame the GPU exists.
    auto_play: bool,
    /// What the probe texture currently on the GPU was built from.
    gi_uploaded: Option<gi_bake::GiKey>,
    /// The captured reflection probes, allocated on the frame a scene first
    /// places one and dropped when the last one goes.
    reflection_probes: Option<floptle_render::ReflectionProbes>,
    /// Which probe is in which slot, and what its capture was taken from.
    /// The index is the array layer the shader samples.
    probe_slots: Vec<(Entity, reflect_capture::ProbeKey)>,
    /// Bumped to invalidate every capture at once — a scene load, or the
    /// Inspector's recapture button.
    probe_epoch: u64,
    /// True only while the six face renders of a capture are running. A capture
    /// must not contain its own reflections, or each one folds the last one in
    /// and the room's reflections compound frame after frame.
    capturing_probes: bool,
    /// Bumped once per window frame. `ensure_scene_textures` uses it to run at
    /// most once per frame however many views ask: a GI bake or a reflection
    /// capture calls `render_world_into` six times for six cube faces, and the
    /// pre-warm's four full-world queries have exactly the same answer all six
    /// times.
    frame_no: u64,
    /// The frame `ensure_scene_textures` last ran on.
    textures_warmed_frame: u64,
    /// What `ensure_scene_textures` last saw: a frame where no material, model
    /// override, patch or tilemap changed and no texture was dropped asks
    /// only about the paths still missing.
    scene_tex_gate: scene_sync::SceneTexGate,
    /// The tuning view: show only the baked bounce, with every direct light
    /// switched off. A view flag rather than a scene setting — like the ortho
    /// grid or the gizmo filter, it is about what you are looking at, not about
    /// what the game looks like.
    gi_show_only: bool,
    /// Draw the probes themselves in the Scene view.
    gi_show_probes: bool,
    /// Parsed SDF-stage shaders by material path (Field Shapes, mtime-cached).
    sdf_cache: shaders::SdfCache,
    /// Live Field Shape entities → their splice slot (0..4).
    flsl_shape_slots: HashMap<Entity, usize>,
    /// The (entity, shader, generation) set the current splice was built from.
    flsl_field_key: Vec<(Entity, String, u64)>,
    /// Field Shapes past the field's slots, left out (`perf.counts().fieldShapes.dropped`).
    field_shapes_dropped: usize,
    /// The ◈ Shaders tab: the node-graph view of one `.flsl`.
    #[cfg(feature = "editor-ui")]
    shader_graph: shader_graph::ShaderGraphState,
    /// The 🖼 Image tab: the open `.flimg`, its view state and its undo stack.
    /// Tab-local by design — image edits are not scene edits (proposal §11.4).
    #[cfg(feature = "editor-ui")]
    image: image_edit::ImageEditState,
    /// Last-seen mtime per registered texture, for the hot-reload poll. This is
    /// what makes an external Aseprite save show up on the mesh.
    texture_mtime: HashMap<String, SystemTime>,
    /// Textures already said in the Console to not load, so a broken file is
    /// one line however many frames draw it. A path leaves when its file
    /// changes on disk, so a second mistake is said too.
    texture_load_warned: std::collections::HashSet<String>,
    /// When the mtime poll last ran (it stats files at most twice a second).
    texture_poll_at: Option<Instant>,
    /// When the `.aseprite` poll last ran — see `ase_sync.rs`.
    #[cfg(feature = "editor-ui")]
    ase_poll_at: Option<Instant>,
    /// Documents open in the 🖼 tab but not on screen — see `park_image_doc`.
    ///
    /// Each entry is a whole `ImageEditState`: its pixels, its path, its undo
    /// stack, its zoom, its selection. Switching documents swaps one of these
    /// with `image`, so a parked document's undo history cannot be applied to a
    /// different document's pixels — the failure the obvious "share one undo
    /// stack" design invites.
    #[cfg(feature = "editor-ui")]
    image_stash: Vec<image_edit::ImageEditState>,
    /// A close is waiting on the unsaved-changes confirm: `None` = the live
    /// document, `Some(i)` = stash entry `i`.
    image_close_confirm: Option<Option<usize>>,
    /// The graph's live per-node preview atlas (pipeline + egui texture).
    #[cfg(feature = "editor-ui")]
    shader_preview: shader_preview::ShaderGraphPreview,
    /// The terrain fields (id-keyed) + texture palette when Play started.
    /// Terrain lives outside the scene doc, so `play_snapshot` doesn't carry
    /// it — Stop restores from here so unsaved sculpts survive Play and a
    /// mid-play scene switch can't leak another scene's terrain into this one.
    play_terrains: Option<PlayTerrains>,
    /// The palette slots' Materials when Play started: what a run's
    /// `terrain.setSlotMaterial` calls are undone to on Stop.
    play_slot_materials: Option<Vec<Option<floptle_scene::MaterialDoc>>>,
    /// The `scene.load` / `scene.unload` calls scripts queued this frame —
    /// performed at the top of the next frame, in order (never mid-frame under
    /// the running scripts).
    pending_scene: Vec<floptle_script::SceneRequest>,
    /// A `scene.load{ fade = … }` in progress — see `play_step.rs`.
    scene_fade: Option<play_step::SceneFadeRun>,
    /// The display's refresh period, seconds (0 = unknown) — dt snaps to whole
    /// multiples of it so scheduler noise never reaches the simulation clock.
    refresh_period: f32,
    /// The GPU's out-of-memory count as of the last frame's end: a frame that
    /// sees it move names its unnamed `untimed` as `gpuOutOfMemory`.
    gpu_oom_seen: u64,
    /// Frames until the refresh rate is re-queried (the window can change
    /// monitors). Every frame until the read is confirmed, and at once when
    /// the window moves, resizes or changes scale.
    refresh_poll: u32,
    /// Where `refresh_period` came from: the output, and whether it was read
    /// from the output the window is on or held over a non-answer.
    refresh: perf_readout::RefreshRead,
    /// Every output as of the last refresh read, so a frame held to another
    /// output's clock can be named.
    refresh_outputs: Vec<perf_readout::OutputInfo>,
    /// Reads the outputs off the frame once the refresh is settled; see
    /// [`perf_readout::RefreshWatch`]. Started with the first window.
    refresh_watch: Option<perf_readout::RefreshWatch>,
    /// Banked (raw − snapped) dt, folded back ≤0.25 ms/frame — keeps long-term
    /// time wall-clock exact under dt snapping.
    dt_snap_error: f32,
    /// The Lua VM that runs node scripts in play mode.
    script_host: ScriptHost,
    /// Animation: clip/controller registries + live per-entity runtimes.
    anim: anim::AnimSystem,
    /// Particles: effect registry + live play-mode instances.
    vfx: vfx::VfxSystem,
    /// Audio: the sound engine, clip cache, play-mode voices, mixer state.
    #[cfg(feature = "devices")]
    audio: audio::AudioSystem,
    /// `(lights handed to the shader, lights ranked out of the sixteen)`, from
    /// this frame's light split — recorded where the split already happens and
    /// read a few hundred lines later where the frame's counts are assembled.
    light_counts: (usize, usize),
    /// How many Lighting nodes the last warning was about, so a scene with two
    /// of them says so once rather than sixty times a second.
    ///
    /// The loader spawns exactly one and an additive load brings no
    /// second, so more than one means a script or a hand-edited scene made it —
    /// and then "the" ambient a script writes and "the" ambient the renderer
    /// reads are whichever the ECS yielded first, which is precisely the
    /// order-dependence the light list no longer has. Nothing is guessed on the game's behalf; it is told.
    lighting_nodes_warned: usize,
    /// How many point lights the last warning was about, so a scene past the
    /// sixteen-light cap says so once per count rather than every frame — the
    /// same latch as `lighting_nodes_warned` just above, for the cap. Reset to `0` once the
    /// scene drops back under the cap, so going over it again re-warns.
    lights_dropped_warned: usize,
    /// The `frame_no` the light-cap check last ran for. `render_world_into`
    /// runs several times in one `render()` — the docked Game view, camera
    /// previews, a GI bake — and each is a different camera, which can see a
    /// different `dropped` count (an orthographic minimap camera routes its
    /// lights through the 2D split; a perspective one doesn't). Without this,
    /// two cameras disagreeing every frame would look like the count
    /// "changing" and re-warn every frame — the exact spam the latch above
    /// exists to prevent. Only the first gather to run in a frame checks;
    /// every later one this same frame is a no-op.
    lights_dropped_checked_frame: u64,
    /// Which multiple `display_pacing` last warned about in the Console,
    /// so a session pinned at "every 3rd refresh" says so once rather than
    /// every 0.4s the title bar refreshes. `0` = not warned;
    /// resets when the condition clears, so it re-warns if it comes back.
    fifo_pacing_warned: u32,
    /// Mixer tab UI state (selected track/effect, meters).
    #[cfg(feature = "editor-ui")]
    mixer_ui: mixer_ui::MixerUiState,
    /// Particles tab UI state (open effect, playhead, selections).
    #[cfg(feature = "editor-ui")]
    vfx_ui: vfx_ui::VfxUiState,
    /// Animation UI state (graph window + Animating tab).
    #[cfg(feature = "editor-ui")]
    anim_ui: anim_ui::AnimUiState,
    /// Errors from the most recent script frame, shown in the Scripting tab.
    script_errors: Vec<String>,
    /// Cache of each script file's declared `defaults` keyed by path, with the file's
    /// mtime so we only re-parse when it changes — drives live inspector param sync.
    script_defaults_cache: HashMap<String, (Option<SystemTime>, ScriptDefaults)>,
    /// Syntax diagnostic (line, message) for the active IDE file, for red squiggles.
    ide_diag: Option<(usize, String)>,
    /// The external editor command for "Open in IDE"; a user preference.
    external_editor: String,
    /// Prefer the external editor over the in-engine IDE for opening scripts.
    prefer_external_editor: bool,
    /// The command pictures open in outside the engine; empty for the
    /// system's choice. A user preference.
    external_image_editor: String,
    /// Whether to tint the editor chrome while in play mode (a user preference).
    play_tint_enabled: bool,
    /// Additive RGB offset applied to the chrome bg in play mode (a user preference).
    play_tint: [u8; 3],
    /// The editor's theme: the chosen one, the library of them, and their
    /// settings. Shared with the Hub through `floptle-theme`.
    #[cfg(feature = "editor-ui")]
    themes: theme_host::ThemeHost,
    /// The theme fonts last given to egui ([`theme_host::ThemeHost::fonts_fingerprint`]).
    #[cfg(feature = "editor-ui")]
    themes_fonts_set: u64,
    /// Selected code-editor theme — index into `CODE_THEMES` (a user preference).
    code_theme: usize,
    /// Smoothed frames-per-second + a throttle so the window title isn't rewritten
    /// every frame.
    ///
    /// **Derived from [`Editor::frame_ms`], never smoothed itself.** The mean of
    /// a reciprocal is not the reciprocal of a mean: an EMA over instantaneous
    /// fps is dragged toward the fast frames, and the more bimodal the frame
    /// times the harder it is flattered. On a real capture of frames arriving in
    /// bursts of 0.08 ms separated by 16 ms blocks — 144 fps of true throughput —
    /// that formula read **4312 fps**. It is the number that
    /// told somebody their choppy scene was fine.
    fps: f32,
    fps_timer: f32,
    /// Smoothed frame time in milliseconds — the quantity that is actually
    /// linear in what it measures, and so the one that can be averaged.
    frame_ms: f32,
    /// The last couple of seconds of raw frame times, milliseconds, as a ring.
    ///
    /// A mean cannot show a hitch, which is the whole reason the ⏱ panel reports
    /// a worst column beside its average. The title bar was the one readout with
    /// no such column, and it is the one everybody looks at — so it carries a
    /// 1% low off this buffer.
    frame_log: Vec<f32>,
    /// Where the next frame time goes in `frame_log`.
    frame_log_at: usize,
    /// How much of `frame_log` has been written (it starts empty).
    frame_log_len: usize,
    /// The last computed 1% low, milliseconds.
    ///
    /// Refreshed on the title-bar throttle rather than per frame: it costs a
    /// sort of the log, and nobody can read a number that changes 144 times a
    /// second anyway.
    frame_low_ms: f32,
    /// How often the dt snap is actually applying, 0..1, smoothed.
    ///
    /// Snapping goes inert whenever the measured frame time stops landing near a
    /// whole multiple of the reported refresh period — a window on a different
    /// output than the one `current_monitor()` names, or a present mode that
    /// isn't pacing to vblank. The ⏱ panel reads this, so a load-bearing
    /// anti-jitter path cannot be switched off for a whole session with
    /// nothing to notice.
    dt_snap_rate: f32,
    /// Smoothed milliseconds spent blocked waiting for a display image, kept
    /// apart from the frame's own cost so the title can report the two
    /// separately. A frame that costs 8 ms and presents at 20 fps is a display
    /// path pacing the engine, not an engine that is slow — and with only an fps
    /// number to go on there is no way to tell those apart.
    present_wait_ms: f32,
    /// Smoothed time blocked in `present`, the same way: where a driver
    /// waits for the GPU there instead (dynamic resolution's estimate).
    present_block_ms: f32,
    /// The marker submitted at the end of the last frame a build presented
    /// (`Editor::hold_frames_in_flight`): the next frame waits for it.
    frame_fence: Option<wgpu::SubmissionIndex>,
    /// Is the ⏱ frame-cost panel open? Opening it starts collecting and closing
    /// it stops, so the profiler costs nothing when nobody is looking.
    show_perf_panel: bool,
    /// True once a script called `perf.enable(true)`, so closing the panel does
    /// not switch collection off underneath a game's own budget check.
    perf_enabled_by_script: bool,
    /// What the last gather actually submitted.
    ///
    /// A frame rate on its own says a scene is slow and nothing about why, which
    /// is how four separate "the engine is slow" tickets turned out to be four
    /// different counts nobody could read. These are the two numbers the cull
    /// moves, in the title beside the fps.
    render_counts: crate::node_bounds::Counts,
    /// Active camera focus glide (F), or `None`.
    focus_anim: Option<FocusAnim>,
    /// Asset pending rename: (current path, edited new-name buffer). Drives a modal.
    rename_target: Option<(String, String)>,
    /// New-scene name buffer (Some = the prompt is open).
    new_scene_buf: Option<String>,
    /// New-terrain size/thickness/color/texture buffer (Some = the dialog is open).
    #[cfg(feature = "editor-ui")]
    new_terrain_cfg: Option<NewTerrainCfg>,
    /// A running background `terrain.generatePlanet` batch (editor actions).
    planet_gen_job:
        Option<std::sync::mpsc::Receiver<(u32, crate::terrain_edit::EditorTerrain, u64)>>,
    /// The scene has unsaved edits (drives the "save before opening?" prompt).
    scene_dirty: bool,
    /// A scene the user asked to open while there were unsaved changes — the
    /// confirm modal is shown until they Save / Discard / Cancel.
    pending_open_scene: Option<String>,
    /// Quit was requested with unsaved changes — the confirm modal is up.
    show_quit_confirm: bool,
    /// A close was decided (Save & Quit / Quit without saving): the winit loop exits on
    /// the next `about_to_wait`. A plain flag — not `ViewportCommand::Close`, which is an
    /// eframe/multi-viewport command this raw winit + egui-winit app never acts on (that
    /// was the "click Save & Exit, nothing closes" bug).
    pending_exit: bool,
    /// A short-lived on-screen confirmation (message, seconds remaining) — so a save is
    /// visibly acknowledged instead of only whispering to the Console.
    toast: Option<(String, f32)>,
    /// Seconds left of the save-status chip's "✔ saved" glow (set by a
    /// successful save, counts down to the chip's quiet resting state). The
    /// chip itself lives at the right end of the menu bar, so the confirmation
    /// is visible whatever tab you're in — see the menu-bar draw.
    save_flash: f32,
    /// An asset delete awaiting confirmation (absolute path).
    delete_confirm: Option<Vec<String>>,
    /// A layer change whose targets have children — the modal is up asking
    /// whether the children come along. See [`LayerChildrenPrompt`].
    layer_children_confirm: Option<LayerChildrenPrompt>,
    last: Option<Instant>,
    started: Option<Instant>,
    gpu: Option<Gpu>,
}

/// One reversible step on the unified timeline. Scene edits store a whole-scene
/// doc; terrain strokes store the field's serialized bytes. Keeping both kinds on
/// one stack means Ctrl+Z walks back through scene + terrain edits in true order.
enum Snapshot {
    /// A whole-scene snapshot plus the selection that existed with it, as node
    /// indices in `query::<Matter>()` order — the order `to_doc` serializes, so
    /// the refs survive the world respawn `restore` performs (Entities don't).
    /// Undoing an edit therefore leaves you holding the node you were editing
    /// instead of deselecting it.
    Scene(floptle_scene::SceneDoc, Vec<usize>),
    /// A selection change on its own (same node-index refs as `Scene`). Minted
    /// once per frame when the selection moved and nothing else entered the
    /// history — so Ctrl+Z steps back through picks as well as edits, and never
    /// jumps further than the last thing you did. Costs bytes, not a scene doc,
    /// and does not mark the scene unsaved.
    Selection(Vec<usize>),
    /// A terrain stroke snapshot: `(terrain id, the touched chunks' pre-stroke
    /// contents)` — keyed by the stable id (not Entity) so it survives scene
    /// restores. Undo/redo swaps the chunks back through the live field.
    Terrain(u32, floptle_field::ChunkUndo),
    /// A vertex-paint snapshot: `(paint id, colors per part)`. Keyed by the stable
    /// paint id for the same reason terrain is — `restore()` respawns the World, so an
    /// Entity here would dangle. Undo/redo is a colors swap that never touches the ECS.
    VertexPaint(u32, Vec<Vec<[u8; 4]>>),
    /// A texture-paint stroke: per touched node, `(tex-paint id, pre-stroke images per
    /// part)`. `None` images = that node had no paint before this stroke, so undo removes
    /// its paint. A Vec because the world-space brush sphere paints every surface it
    /// touches (that's how you shade a wall-floor corner in one stroke) — and one stroke
    /// must be one undo step, however many nodes it crossed. Keyed by the stable id.
    TexPaint(Vec<(u32, Option<Vec<Vec<u8>>>)>),
    /// A map-mesh edit: `(map id, the whole pre-edit mesh)`. Map meshes are a
    /// few hundred faces, so whole-mesh swaps are cheap and exact — keyed by
    /// the stable map id like terrain/paint (the store, not the ECS).
    /// The paint that lived on the geometry is carried with it: an edit that
    /// renames surfaces (an extrude, a cut, a delete) costs them their paint,
    /// and an undo that brought the shape back but not the shading was the
    /// one place in the editor where Ctrl+Z did not fully undo.
    MapMesh(u32, floptle_map::MapMesh, Option<Box<crate::map_paint::MapPaintStash>>),
    /// A tileset as it was before an edit in the Tiles tab: `(path, set)`.
    /// On the same history as the tiles painted with it, so Ctrl+Z steps back
    /// through both in the order they happened. Undo swaps the set back and
    /// saves it.
    Tileset(String, Box<floptle_tiles::TileSet>),
}

/// Undo/redo stack of whole-scene + terrain snapshots (simple + robust here).
struct History {
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// Max retained undo steps (a user preference later).
    max: usize,
}

impl Editor {
    pub(crate) fn render_sharpness(&self) -> f32 {
        self.render_sharpness.unwrap_or(floptle_render::retro::DEFAULT_SHARPNESS)
    }
}

impl History {
    /// Bytes the undo and redo snapshots of terrain `id`'s edits hold.
    fn terrain_undo_bytes(&self, id: u32) -> u64 {
        self.undo
            .iter()
            .chain(&self.redo)
            .map(|s| match s {
                Snapshot::Terrain(tid, u) if *tid == id => u.memory_bytes() as u64,
                _ => 0,
            })
            .sum()
    }
}

impl Default for History {
    fn default() -> Self {
        Self { undo: Vec::new(), redo: Vec::new(), max: 32 }
    }
}

#[cfg(feature = "editor-ui")]
struct Egui {
    #[cfg(feature = "editor-ui")]
    ctx: egui::Context,
    #[cfg(feature = "editor-ui")]
    state: egui_winit::State,
    #[cfg(feature = "editor-ui")]
    renderer: egui_wgpu::Renderer,
    /// The theme's moving backdrops, drawn before egui each frame.
    #[cfg(feature = "editor-ui")]
    backdrop: floptle_theme::BackdropRenderer,
}

/// An imported model's registered GPU mesh parts + its rough world size.
/// Rigged models (any glTF with animations) also carry their skeleton/clips
/// and each part's node binding, so the draw arm can pose parts per frame.
struct MeshAsset {
    parts: Vec<MeshId>,
    /// Per-part import metadata, parallel to `parts` (material name, base-color
    /// factor, whether the material carried a texture) — drives the Inspector's
    /// embedded-materials list and per-object material overrides.
    part_meta: Vec<PartMeta>,
    /// The model's embedded-texture filter as chosen in the Inspector (from
    /// its `.rig.ron` sidecar); `None` = each texture as the file says.
    tex_filter: Option<crate::assets::FilterMode>,
    size: f32,
    rig: Option<anim::RigAsset>,
    /// The parts laid end to end as one mesh, for a model whose parts can
    /// draw as one instance with a material per slot (card 0685): they share
    /// one texture and maps and none of them blends. `None` draws the parts
    /// one instance each, as every model did.
    merged: Option<MergedMesh>,
}

/// A model's parts as one registered mesh, and where each part after the
/// first starts in it (the slot table's starts).
pub(crate) struct MergedMesh {
    pub(crate) mesh: MeshId,
    pub(crate) starts: Vec<u32>,
    /// The pictures the file embeds differ between parts, but every kind
    /// fits one texture array (card 0690): they were written into the pools
    /// at import. A model whose parts differ only by the pictures overrides
    /// bring merges through the arrays too, its pictures pooled at first use.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) arrays: bool,
    /// Each part's own base picture as a texture id, for a part that draws
    /// "the mesh's texture" (its look names none): what its slot binds.
    pub(crate) own_tex: Vec<Option<floptle_render::TexId>>,
}

/// One part's import-time material facts (see [`MeshAsset::part_meta`]).
#[derive(Clone)]
pub(crate) struct PartMeta {
    pub(crate) material: String,
    pub(crate) base_color: [f32; 3],
    pub(crate) textured: bool,
    /// The part's imported surface when its file names more than a base
    /// colour — maps, a glow. `None` draws the part as base colour × its
    /// texture, as every model drew before imports kept their maps.
    pub(crate) imported: Option<ImportedLook>,
}

/// A part's surface as its model file describes it: the material those maps
/// and factors make, and the images bound for it. Drawn through the same
/// function a hand-set material is, so the two cannot disagree.
#[derive(Clone)]
pub(crate) struct ImportedLook {
    pub(crate) material: floptle_core::Material,
    pub(crate) base: Option<floptle_render::TexId>,
    /// Normal, roughness, metallic, occlusion, emissive — `Material::maps` order.
    pub(crate) maps: [Option<floptle_render::TexId>; 5],
}

impl MeshAsset {
    /// The override key a part answers to in [`floptle_core::ObjectMaterials`]:
    /// its owning object's name on a structured model, else its material name
    /// (a flattened single-object prop has no per-object identity).
    fn override_key(&self, part: usize) -> Option<&str> {
        if let Some(rig) = &self.rig
            && let Some(&node) = rig.part_nodes.get(part)
            && let Some(n) = rig.skeleton.nodes.get(node)
        {
            return Some(&n.name);
        }
        self.part_meta.get(part).map(|m| m.material.as_str())
    }
}

/// One selectable node of a model's structure, for the Hierarchy tree + Inspector
/// lists. A model's nodes split into **objects** (mesh sub-objects you can pose —
/// Sae's `Forearm`) and **bones** (the rig's armature joints/empties); `is_object`
/// says which. `parent` indexes into the same per-model `Vec<RigNode>` (for tree
/// indentation), mirroring `Skeleton::nodes`.
#[derive(Clone)]
pub(crate) struct RigNode {
    pub(crate) name: String,
    pub(crate) parent: Option<usize>,
    pub(crate) is_object: bool,
}

/// Which gizmo categories draw while the master ◎ toggle is on — the ⏷ menu
/// beside it. Everything defaults on; the filter narrows, never adds.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct GizmoFilter {
    /// Camera frusta.
    pub(crate) cameras: bool,
    /// Point-light ranges, gravity volumes, the sun-direction arrow.
    pub(crate) lights: bool,
    /// Rigidbody outlines + contact crosses.
    pub(crate) physics: bool,
    /// Terrain / mesh / primitive collider wireframes.
    pub(crate) colliders: bool,
    /// Particle emitter shapes + force arrows.
    pub(crate) particles: bool,
    /// Lua `gizmo.*` debug draws.
    pub(crate) script: bool,
    /// The skeleton of a selected rigged mesh.
    pub(crate) bones: bool,
    /// The boxes that decide where an effect applies — reflection probes, light
    /// probes, navmesh bounds. Every one of them is a size you would otherwise
    /// type into a panel and hope about.
    pub(crate) volumes: bool,
    /// How far a sound carries, and where it starts to fade.
    pub(crate) audio: bool,
}

impl Default for GizmoFilter {
    fn default() -> Self {
        Self {
            cameras: true,
            lights: true,
            physics: true,
            colliders: true,
            particles: true,
            script: true,
            bones: true,
            volumes: true,
            audio: true,
        }
    }
}

impl GizmoFilter {
    /// Every category off — the "All off" counterpart to `default()`'s "All on".
    pub(crate) fn all_off() -> Self {
        Self {
            cameras: false,
            lights: false,
            physics: false,
            colliders: false,
            particles: false,
            script: false,
            bones: false,
            volumes: false,
            audio: false,
        }
    }
}

/// An offscreen target the Inspector renders an asset preview into (a spinning
/// model or a material sphere), exposed to egui as a texture id.
struct PreviewTarget {
    color_view: wgpu::TextureView,
    depth_view: wgpu::TextureView,
    /// The texture behind `depth_view`. Kept because the opaque depth prepass
    /// copies into it, and a view cannot be copied into — without this a docked
    /// Game panel could not run the prepass, and every effect that reads it
    /// would be missing from the one offscreen view that is actually the game.
    depth_tex: wgpu::Texture,
    #[cfg(feature = "editor-ui")]
    tex_id: egui::TextureId,
    /// Present when the scene is drawn into this target, rather than a finished
    /// picture being blitted into it.
    ///
    /// Scene passes render in the floating-point scene format and `color_view`
    /// is the 8-bit sRGB texture egui shows, so something has to map between
    /// them — and that something is the same terminal pass the main frame uses,
    /// tonemap included. Which is also why a material preview can be trusted:
    /// it lands on the display through exactly the path the scene does.
    post: Option<floptle_render::PostStack>,
}

impl PreviewTarget {
    /// Where the scene draws — the post input when there is one, else the
    /// display texture itself (a target that only receives finished pictures).
    fn scene_view(&self) -> &wgpu::TextureView {
        self.post.as_ref().map_or(&self.color_view, |p| p.input_view())
    }

    /// Land what was drawn onto the display texture. A no-op for a target that
    /// never held a scene.
    fn resolve(&self, gpu: &floptle_render::Gpu, s: &floptle_render::PostSettings) {
        if let Some(p) = &self.post {
            p.run(gpu, s, None, &self.color_view);
        }
    }
}

/// What the Inspector preview shows this frame (built from the selected asset).
#[derive(Clone)]
#[cfg(feature = "editor-ui")]
enum PreviewView {
    /// A GPU-rendered spinning subject (model or material sphere).
    Rendered(egui::TextureId),
    /// A loaded image + its pixel dimensions (texture asset).
    Image(egui::TextureHandle, [usize; 2]),
}

impl Editor {
    /// Everything the GPU side of start-up sets up, once a device exists.
    ///
    /// Shared, because there are two ways in now: the window handler, and
    /// `floptle shot`, which makes a headless device and never opens one. The
    /// part that must not be duplicated is the primitive registration — the
    /// `Shape → MeshId` mapping is positional (`Shape as usize`), so a second
    /// copy that registered them in a different order, or missed one somebody
    /// added, would draw the wrong primitive rather than fail.
    fn init_gpu_side(&mut self, gpu: &Gpu, raster: &mut Raster) {
        use crate::matter_catalog::primitive_mesh;
        use floptle_core::Shape;
        let cube_id = raster.register(gpu, &primitive_mesh(Shape::Cube), None);
        let sphere_id = raster.register(gpu, &primitive_mesh(Shape::Sphere), None);
        let capsule_id = raster.register(gpu, &primitive_mesh(Shape::Capsule), None);
        let plane_id = raster.register(gpu, &primitive_mesh(Shape::Plane), None);
        self.mesh_ids = vec![cube_id, sphere_id, capsule_id, plane_id];
        let mut raymarch = Raymarch::new(gpu);
        // The fog pass reads the raster's sun shadow map for its shafts.
        raymarch.set_sun_map(gpu, Some(raster.sun_map_view()));
        // One terrain slot store for both passes, so the near and far ground
        // draw every slot alike.
        raymarch.set_terrain_slots_buffer(gpu, raster.terrain_slots_buffer().clone());
        self.raymarch = Some(raymarch);
        // **Everything `render_world_into` needs, in one place.** That function
        // binds gpu, raster, raymarch, particles, lines and tris as a single
        // six-way `if let`, and does nothing at all if one of them is missing —
        // no panic, no message, just a black frame. `floptle shot` was written
        // against a copy of this setup that stopped after the raymarch, and it
        // reported success while writing 960x540 of pure black. Anything a
        // scene render binds is set up here so a second entry point cannot get
        // a partial device again.
        self.line_layer = Some(floptle_render::Lines::new(gpu));
        self.tri_layer = Some(floptle_render::Tris::new(gpu));
        self.particles = Some(floptle_render::Particles::new(gpu));
        self.ui_render = Some(floptle_render::Ui::new(gpu));
        self.gpu_timer = floptle_render::GpuTimer::new(gpu);
        // `FLOPTLE_GPU_TIMING=1` opens the ⏱ panel on startup and repeats its
        // numbers to the terminal — the form a measurement has to take when the
        // person reading it is not the person at the window.
        self.gpu_timing_open = std::env::var("FLOPTLE_GPU_TIMING").is_ok();

        // Built-in primitive meshes for particle mesh-render tracks (see vfx.rs). Reserved
        // `builtin://…` keys in mesh_registry so the VFX picker offers stock shapes and
        // resolve_mesh_particles finds them by key like any imported model.
        for (key, _) in crate::vfx::BUILTIN_PARTICLE_MESHES {
            if let Some(data) = crate::vfx::builtin_particle_mesh_data(key) {
                let id = raster.register(gpu, &data, None);
                self.mesh_registry.insert(
                    (*key).to_string(),
                    MeshAsset { merged: None,
                        parts: vec![id],
                        part_meta: Vec::new(),
                        tex_filter: None,
                        size: 1.0,
                        rig: None,
                    },
                );
            }
        }

    }

    /// Give this editor a device and bring up everything that needs one.
    ///
    /// The headless entry point. The window handler does the same work inline
    /// because it has an egui pass to interleave; both go through
    /// [`init_gpu_side`](Self::init_gpu_side) for the part that would be a bug
    /// to copy.
    pub(crate) fn attach_gpu(&mut self, gpu: Gpu) {
        self.attach_gpu_raster(gpu);
        self.attach_gpu_rest();
    }

    /// [`attach_gpu`](Self::attach_gpu)'s first half: the device, its
    /// pipeline cache and the raster pass. A desktop player's window takes
    /// the halves a frame apart, so it answers between them.
    pub(crate) fn attach_gpu_raster(&mut self, mut gpu: Gpu) {
        if let Some(dir) = prefs::pipeline_cache_dir() {
            gpu.use_pipeline_cache(&dir);
        }
        let raster = Raster::new(&gpu);
        self.gpu = Some(gpu);
        self.raster = Some(raster);
    }

    /// [`attach_gpu`](Self::attach_gpu)'s second half: every other pass.
    pub(crate) fn attach_gpu_rest(&mut self) {
        let (Some(gpu), Some(mut raster)) = (self.gpu.take(), self.raster.take()) else { return };
        self.init_gpu_side(&gpu, &mut raster);
        self.gpu = Some(gpu);
        self.raster = Some(raster);
    }
}

#[cfg(feature = "editor-ui")]
impl Editor {
    /// Opening the project the editor was started with, in order. Not
    /// `open_project_steps`: startup has a fresh editor to fill rather than
    /// another project's state to clear, and it makes the render targets the
    /// project's settings size.
    fn boot_steps() -> Vec<opening::Step> {
        use opening::Step;
        vec![
            Step::new("Reading the scene", 2.0, |ed, op| {
                // Seed the project folder structure + default assets, then load the scene,
                // project settings, materials and asset tree from `project_root`.
                ed.seed_project_dirs();
                let (scene_file, doc) = ed.load_active_scene();
                ed.set_scene_file(&scene_file);
                floptle_scene::spawn_into(&doc, &mut ed.world);
                ed.report_scene_wiring(&doc);
                op.doc = Some(doc);
            }),
            Step::new("Building terrain", 3.0, |ed, _| {
                ed.adopt_terrain();
                ed.adopt_tilesets();
            }),
            Step::new("Reading project settings", 1.0, |ed, op| {
                if !ed.player_mode {
                    ed.check_autosave(); // offer crash recovery if an autosave is newer
                }
                ed.project = ed.read_project_config();
                ed.apply_script_vec3_mode();
                // The action map, on the same boot path an exported game takes — the
                // File ⏵ Open route loads it too, but a launched build never goes
                // through that, so without this every shipped game would start with no
                // actions bound and nothing would respond.
                ed.load_input_map();
                if let Some(doc) = op.doc.as_ref() {
                    ed.migrate_legacy_post(doc);
                }
            }),
            Step::new("Scanning assets", 2.0, |ed, _| {
                ed.asset_tree = build_assets(&ed.project_root);
                ed.materials = ed.load_materials();
                // Materials that follow a project material wear its current look.
                ed.sync_linked_materials();
                ed.anim.rescan(&ed.project_root);
                ed.vfx.rescan(&ed.project_root);
                ed.load_texture_settings();
            }),
            Step::new("Preparing the renderer", 1.0, |ed, _| {
                let Some(gpu) = ed.gpu.as_ref() else { return };
                let mut retro = Retro::new(gpu, ed.project.retro_height.max(80));
                // …then size it the way every other retro target is sized (the project
                // may pin the width, in which case the window's aspect has no say).
                let (w, h) = ed
                    .project
                    .retro_size(gpu.config.width as f32 / gpu.config.height.max(1) as f32);
                retro.resize_to(gpu, w, h);
                // Recorded, so the frame loop's own check starts in agreement rather
                // than resizing the target again on the first frame.
                ed.retro_applied = (w, h);
                ed.retro = Some(retro);
                ed.post = Some(floptle_render::PostStack::new(gpu, gpu.config.width, gpu.config.height));
                ed.outline = Some(Outline::new(gpu));
                ed.grid_render = Some(Grid::new(gpu));
            }),
            Step::new("Loading models", 6.0, |ed, op| {
                // Register any imported meshes the loaded scene references, one step each.
                let models = ed
                    .scene_mesh_paths()
                    .into_iter()
                    .map(|p| {
                        let name = project::model_display_name(&p);
                        (name, Step::new("Loading models", 0.0, move |ed: &mut Editor, _| {
                            ed.import_model(&p);
                        }))
                    })
                    .collect();
                op.run_next_as(6.0, models);
            }),
            Step::new("Restoring paint and bakes", 2.0, |ed, _| {
                // Saved paint comes back only now that gpu/raster live in `self` (vertex blocks +
                // texture-paint atlases are GPU allocations).
                // Maps first: a blockout node's paint is keyed to its triangulation,
                // and the triangulation comes out of the map store — loading paint
                // before the geometry it belongs to would find nothing to attach to
                // and quietly drop it.
                ed.adopt_maps();
                ed.adopt_paint();
                ed.adopt_tex_paint();
                // **The sidecar bakes, exactly as opening a scene loads them.** Booting
                // is a scene load in every way that matters, and it was one of the two
                // that skipped this: startup assigns `project_root` directly rather than
                // going through `open_project` (see `ext_booted`), so the editor the Hub
                // launches — which is how a project actually gets opened — came up with
                // no navmesh and no baked light every single time, with both files
                // sitting beside the scene and nothing saying so. Baking looked like
                // something that does not stick.
                ed.adopt_scene_bakes();
            }),
            Step::new("Loading packages", 2.0, |ed, _| {
                // The project's packages, here rather than on the first frame, so
                // the time they take is on the progress bar too. A game loads its
                // packages' game half on its first frame, as it always has.
                if !ed.player_mode && !ed.ext_booted && !ed.project_root.as_os_str().is_empty() {
                    ed.ext_booted = true;
                    ed.ext_reload();
                }
            }),
            Step::new("Opening the scene", 0.25, |ed, op| {
                op.doc = None;
                let now = Instant::now();
                ed.last = Some(now);
                ed.started = Some(now);
                // Player mode boots straight into the game: Game view fullscreen (no
                // dock chrome renders around it) and Play running from frame one.
                if ed.player_mode {
                    ed.fullscreen_tab = Some(EditorTab::Game);
                    ed.toggle_play();
                    ed.console.push(
                        floptle_script::LogLevel::Debug,
                        "🎮 player mode — F1 opens the multiplayer menu".into(),
                        None,
                    );
                }
            }),
        ]
    }
}

// The editor's window loop. A build has its own in `player.rs`, which owns
// the window outright rather than sharing it with panels.
#[cfg(feature = "editor-ui")]
impl ApplicationHandler for Editor {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // A project path from the CLI (the Hub launches `floptle-editor <project>`) wins;
        // otherwise default to the repo's `assets/` folder. File ⏵ Open/New re-points it.
        if self.project_root.as_os_str().is_empty() {
            self.project_root = PathBuf::from("assets");
        }
        // Where you left it, not where it starts. A layout that will not read
        // falls back to the default without saying anything — see `layout`.
        self.dock_state = Some(crate::layout::load_dock());
        self.viewport_zoom = 0.9;
        self.terrain_voxel = 1.5;
        self.terrain_textures = vec![String::new(); floptle_render::TERRAIN_SLOTS as usize];
        self.terrain_tex_scale = vec![1.0; floptle_render::TERRAIN_SLOTS as usize];
        self.external_editor = load_external_editor();
        self.prefer_external_editor = load_prefer_external();
        self.external_image_editor = crate::prefs::load_external_image_editor();
        let (tint_on, tint_rgb) = load_play_tint();
        self.play_tint_enabled = tint_on;
        self.play_tint = tint_rgb;
        self.grid = load_grid();
        self.game_gizmos = prefs::load_game_gizmos();
        self.panels = prefs::load_viewport_panels();
        self.panels_saved = self.panels;
        self.map_keys = map_keys::load_map_keys();
        self.themes = theme_host::ThemeHost::load();
        self.code_theme =
            prefs::load_code_theme(&CODE_THEMES.iter().map(|t| t.name).collect::<Vec<_>>());
        self.preview_spinning = true;
        self.preview_zoom = 1.0;
        self.assets_grid_dir = self.project_root.clone();
        let title = if self.player_mode {
            if self.game_title.is_empty() {
                // Fall back to the project folder's name.
                self.project_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Floptle Game".into())
            } else {
                self.game_title.clone()
            }
        } else {
            "Floptle Editor".into()
        };
        // The size and place it was closed at. A position that no longer lands
        // on a monitor is dropped rather than restored — see `layout` — because
        // a window opening off-screen reads as an editor that will not start.
        let monitors: Vec<(f64, f64, f64, f64)> = event_loop
            .available_monitors()
            .map(|m| {
                let scale = m.scale_factor();
                let pos = m.position().to_logical::<f64>(scale);
                let size = m.size().to_logical::<f64>(scale);
                (pos.x, pos.y, size.width, size.height)
            })
            .collect();
        // A game is not the editor: it opens at its own default size, as an
        // exported build does on a machine that has never run the editor.
        // Taking the editor's place opened `floptle play` maximised whenever
        // the editor had been, and a game's resolution setting then could
        // not shrink it.
        let place = if self.player_mode {
            crate::layout::WindowPlace::default()
        } else {
            crate::layout::load_window().sane_on(&monitors)
        };
        let mut attrs = Window::default_attributes()
            .with_title(&title)
            .with_inner_size(LogicalSize::new(place.width, place.height))
            .with_maximized(place.maximized)
            // The app icon, for the taskbar and title bar where the window
            // system takes one (Windows, X11). Wayland does not: it shows the
            // icon of the `.desktop` entry named by the window's app_id, which
            // is what `with_name` below is for — see `floptle_brand`.
            .with_window_icon(brand_window_icon());
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            attrs = winit::platform::wayland::WindowAttributesExtWayland::with_name(
                attrs,
                floptle_brand::APP_ID,
                floptle_brand::APP_ID,
            );
            attrs = winit::platform::x11::WindowAttributesExtX11::with_name(
                attrs,
                floptle_brand::APP_ID,
                floptle_brand::APP_ID,
            );
        }
        if let (Some(x), Some(y)) = (place.x, place.y) {
            attrs = attrs.with_position(winit::dpi::LogicalPosition::new(x, y));
        }
        let window = Arc::new(event_loop.create_window(attrs).expect("window"));
        let mut gpu = Gpu::new(window.clone());
        if let Some(dir) = prefs::pipeline_cache_dir() {
            gpu.use_pipeline_cache(&dir);
        }
        let mut raster = Raster::new(&gpu);
        // Registration order defines the Shape→MeshId mapping (Shape as usize):
        // Cube=0, Sphere=1, Capsule=2, Plane=3.
        // Geometry comes from matter_catalog::primitive_mesh so the paint brush's CPU
        // cache raycasts the exact mesh drawn here — paint is indexed by vertex_index,
        // so a divergence would paint the wrong vertices.
        self.init_gpu_side(&gpu, &mut raster);

        let ctx = egui::Context::default();
        // No package has loaded yet, so this is the theme's stack alone. Any
        // package faces are merged in and `set_fonts` called again after the
        // package pass — see `fonts.rs`.
        ctx.set_fonts(fonts::definitions(&self.themes.theme, &[]));
        self.themes_fonts_set = self.themes.fonts_fingerprint;
        let state = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let renderer = egui_wgpu::Renderer::new(
            &gpu.device,
            gpu.surface_format(),
            egui_wgpu::RendererOptions {
                msaa_samples: 1,
                depth_stencil_format: None,
                dithering: false,
                predictable_texture_filtering: false,
            },
        );
        let backdrop = floptle_theme::BackdropRenderer::new(&gpu.device, &gpu.queue);
        self.egui = Some(Egui { ctx, state, renderer, backdrop });

        self.gpu = Some(gpu);
        self.raster = Some(raster);
        self.window = Some(window);
        // The project itself, a step at a time, with "Opening your project"
        // on screen between steps — see `opening`. A game has no one to show
        // a progress window to and opens straight through, as it always has.
        let root = self.project_root.clone();
        self.opening = Some(opening::Opening::new(&root, Self::boot_steps()));
        if self.player_mode {
            self.finish_opening();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // Always feed egui so its widgets stay live. We ignore the
        // returned `consumed` flag: egui_dock paints the whole editor in the
        // Background layer, which makes egui report `consumed == true` for mouse
        // input even over the *transparent* Scene tab — so trusting it would (and
        // previously did) kill viewport look / pick / context-menu entirely. We
        // instead gate viewport actions geometrically via `cursor_over_scene()`,
        // and gate keyboard shortcuts on `typing`, so panels and viewport coexist.
        if let (Some(egui), Some(window)) = (self.egui.as_mut(), self.window.as_ref()) {
            let _ = egui.state.on_window_event(window, &event);
        }
        self.note_window_moved(&event);
        // While a project opens the window is its progress window: keys and
        // clicks reach nothing, since a shortcut acting on a half-loaded
        // scene could save it half-loaded.
        if self.opening.is_some()
            && !matches!(
                event,
                WindowEvent::CloseRequested | WindowEvent::Resized(_) | WindowEvent::RedrawRequested
            )
        {
            return;
        }

        match event {
            WindowEvent::CloseRequested => {
                if self.unsaved_work() && !self.player_mode {
                    self.show_quit_confirm = true;
                } else {
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                    if let Some(retro) = self.retro.as_mut() {
                        let (rw, rh) = self
                            .project
                            .retro_size(size.width as f32 / size.height.max(1) as f32);
                        retro.resize_to(gpu, rw, rh);
                        // Recorded, so the frame loop's own check agrees with
                        // what the target now is rather than resizing it again.
                        self.retro_applied = (rw, rh);
                    }
                    if let Some(outline) = self.outline.as_mut() {
                        outline.resize(gpu, size.width, size.height);
                    }
                    if let Some(post) = self.post.as_mut() {
                        post.resize(gpu, size.width, size.height);
                    }
                }
            }
            WindowEvent::RedrawRequested => self.render(),
            // Always cache the cursor (even over the panel) so hit-testing and the
            // over-UI gate stay correct; device_event only gives deltas.
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some(Vec2::new(position.x as f32, position.y as f32));
                // A cursor confined to the Game view (Project Settings ▸ Game ▸
                // Cursor in play) is put back at its edge when it leaves: the
                // OS can hold it in the window, but not in one panel of it.
                #[cfg(feature = "editor-ui")]
                if self.playing
                    && self.game_trap
                    && self.project.play_cursor_resolved() == floptle_scene::PlayCursorDoc::Confine
                    && let (Some(p), Some(rect), Some(eg)) = (self.cursor, self.game_rect, self.egui.as_ref())
                    && let Some(q) = confine_point(p, rect, eg.ctx.pixels_per_point())
                {
                    if let Some(window) = self.window.as_ref() {
                        let _ = window.set_cursor_position(winit::dpi::PhysicalPosition::new(q.x as f64, q.y as f64));
                    }
                    self.cursor = Some(q);
                }
                // Sculpting is driven each frame in `terrain_frame_update` (which
                // spaces the dabs by cursor movement), so motion needs nothing here.
            }
            // Modifier state, tracked separately so Ctrl/Shift combos work even while
            // a field is focused (this event isn't gated by `consumed`).
            WindowEvent::ModifiersChanged(mods) => {
                self.ctrl = mods.state().control_key();
                self.shift = mods.state().shift_key();
                self.alt = mods.state().alt_key();
                self.input.boost = self.shift;
            }
            // Losing focus releases everything.
            //
            // A key held when the window goes away sends its release to whoever took
            // focus, not to us — hold Ctrl and alt-tab, or press a compositor shortcut,
            // or click a link that opens a browser (which signing in to Foverse does),
            // and `self.ctrl` stays true forever. After that the editor reads plain keys
            // as Ctrl chords: `V` pastes, the map tool's keys (gated on `!ctrl`) do
            // nothing, and the fly camera (same gate) stops moving — until a restart.
            //
            // egui already does exactly this for its own copy of the keyboard, with a
            // comment describing the same failure, which is why menus and text fields
            // keep working while our shortcuts do not. We keep a second copy — these
            // modifiers, the raw key set scripts read, and the fly-camera booleans — and
            // it needs the same treatment or the two disagree until the process ends.
            WindowEvent::Focused(false) => {
                self.ctrl = false;
                self.shift = false;
                self.alt = false;
                // Publish the releases rather than dropping them: a running game polling
                // `input.released("w")` must see the edge, and one polling `input.key("w")`
                // must stop seeing it held. Silently clearing would stick a script's
                // character in a permanent walk.
                for name in std::mem::take(&mut self.input_keys) {
                    self.input_keys_released.insert(name.clone());
                    self.tick_keys_released.insert(name);
                }
                self.reset_action_state();
                self.input = Default::default();
                // Leaving the window is the other way people ask for their
                // cursor back — and the one they found on their own, because
                // the compositor drops a pointer grab on focus loss whether the
                // app agrees or not. Honour it: come back to a usable pointer,
                // and give it to the game again with a click, rather than
                // re-grabbing the instant the window lights up.
                if self.playing && (self.game_trap || self.script_mouse_lock) {
                    self.set_cursor_freed(true);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => self.keyboard_input(event_loop, event),
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.left_mouse_input(state == ElementState::Pressed);
            }
            WindowEvent::MouseInput { state, button: MouseButton::Middle, .. } => {
                let pressed = state == ElementState::Pressed;
                self.track_mouse_button(2, pressed);
                if pressed {
                    self.viewport_press_ends_typing();
                }
                // MMB drag over the Scene viewport pans the fly camera. Grab the cursor
                // (raw delta, so panning never freezes at a window edge) and restore it
                // to the press point on release. Editor Scene view only.
                let editor_scene = !self.game_view() && self.cursor_over_scene();
                if pressed && editor_scene {
                    self.panning = true;
                    self.pan_press = self.cursor;
                    if let Some(window) = self.window.as_ref() {
                        self.cursor_lock_soft = grab_cursor(window, true);
                    }
                    self.cursor = None;
                } else if !pressed && self.panning {
                    self.panning = false;
                    if !self.game_holds_cursor() && !self.input.looking && !self.game_trap
                        && let Some(window) = self.window.as_ref()
                    {
                        self.cursor_lock_soft = grab_cursor(window, false);
                    }
                    self.cursor = self.pan_press.take().or(self.cursor);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let d = match delta {
                    winit::event::MouseScrollDelta::LineDelta(_, y) => y,
                    winit::event::MouseScrollDelta::PixelDelta(p) => p.y as f32 / 40.0,
                };
                self.input_scroll += d;
                self.tick_scroll += d;
            }
            WindowEvent::MouseInput { state, button: MouseButton::Right, .. } => {
                let pressed = state == ElementState::Pressed;
                self.track_mouse_button(1, pressed);
                if pressed {
                    self.viewport_press_ends_typing();
                }
                let over_scene = self.cursor_over_scene();
                // In the Game view, RMB still grabs the cursor for mouse-look (the game
                // reads the button + raw delta), but it drives no editor camera and opens
                // no context menu.
                let editor = !self.game_view();
                if pressed {
                    // Begin a possible look; if the cursor barely moves before release
                    // it's a click ⏵ open a context menu instead.
                    self.rmb_press = self.cursor;
                    self.rmb_moved = 0.0;
                    self.context_menu = None;
                    if over_scene {
                        if editor {
                            self.input.looking = true;
                        }
                        if let Some(window) = self.window.as_ref() {
                            self.cursor_lock_soft = grab_cursor(window, true);
                        }
                        self.cursor = None;
                    }
                } else {
                    let was_looking = self.input.looking;
                    self.input.looking = false;
                    // Don't release the grab if a script is holding the mouse locked, the
                    // Game view has it trapped, or an MMB pan is still dragging.
                    if !self.game_holds_cursor() && !self.game_trap && !self.panning
                        && let Some(window) = self.window.as_ref() {
                            self.cursor_lock_soft = grab_cursor(window, false);
                        }
                    // A click (negligible motion) over the viewport ⏵ context menu (editor only).
                    if editor && was_looking && self.rmb_moved < 6.0
                        && let Some(p) = self.rmb_press {
                            self.cursor = Some(p);
                            let ppp = self
                                .egui
                                .as_ref()
                                .map(|e| e.ctx.pixels_per_point())
                                .unwrap_or(1.0);
                            let hit = self.pick(p);
                            if let Some(e) = hit {
                                if self.shift {
                                    self.select_toggle(e);
                                } else if !self.selection.contains(&e) {
                                    self.select_single(e);
                                }
                            }
                            self.context_menu =
                                Some((egui::Pos2::new(p.x / ppp, p.y / ppp), hit));
                        }
                }
            }
            _ => {}
        }
    }

    /// Remember how the editor was arranged, on the way out.
    ///
    /// Here rather than at any of the three places that call `exit()`, because
    /// this is the one winit guarantees runs whichever of them did — and a
    /// workspace that is only saved when you quit *the right way* is a workspace
    /// people quietly stop trusting.
    ///
    /// Nothing here may fail loudly: this runs while the editor is closing, and
    /// there is no useful way to report a preference that would not write.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // A game leaves the editor's arrangement alone: closing one rewrote
        // the editor's window with the game's.
        if self.player_mode {
            return;
        }
        if let Some(dock) = self.dock_state.as_ref() {
            crate::layout::save_dock(dock);
        }
        if let Some(window) = self.window.as_ref() {
            let scale = window.scale_factor();
            let size = window.inner_size().to_logical::<f64>(scale);
            // A maximised or minimised window reports the size it is on screen,
            // not the size to restore it to — so the *place* is only taken from
            // a window that is actually in its normal state, while the flag is
            // taken always. Otherwise maximising once permanently overwrites the
            // size you had.
            let maximized = window.is_maximized();
            let mut place = crate::layout::load_window();
            place.maximized = maximized;
            if !maximized && size.width >= 320.0 && size.height >= 240.0 {
                place.width = size.width;
                place.height = size.height;
                if let Ok(pos) = window.outer_position() {
                    let pos = pos.to_logical::<f64>(scale);
                    place.x = Some(pos.x);
                    place.y = Some(pos.y);
                }
            }
            crate::layout::save_window(&place);
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta } = event {
            // Accumulate raw mouse delta for the script `input` API (frame + tick).
            self.input_mouse_delta.0 += delta.0 as f32;
            self.input_mouse_delta.1 += delta.1 as f32;
            self.tick_mouse_delta.0 += delta.0 as f32;
            self.tick_mouse_delta.1 += delta.1 as f32;
            // Priority: RMB-look > MMB-pan > grabbed gizmo handle > a press on a
            // selected node becoming a move of it (only once it travels, and
            // only for a node selected before the press: see `body_arm`).
            if self.input.looking {
                self.camera.look(delta.0 as f32, delta.1 as f32);
                self.rmb_moved += (delta.0.abs() + delta.1.abs()) as f32;
            } else if self.panning {
                self.camera.pan(delta.0 as f32, delta.1 as f32);
            } else if self.grabbed.is_some() {
                self.gizmo_drag();
            } else if self.body_arm.is_some() {
                self.body_drag_start();
            } else if self.vertex_drag.is_some() {
                self.vertex_drag_update();
            } else if self.place_drag.is_some() {
                self.place_drag_update();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // A quit-modal decision (Save & Quit / Quit without saving) sets `pending_exit`;
        // the save already ran during the frame, so now actually leave. Doing it here (not
        // inside the egui closure, which has no `event_loop`) is what makes the button close
        // the app for real.
        if self.take_exit() {
            event_loop.exit();
            return;
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }
}

/// The window events too big to read inline in `window_event`.
#[cfg(feature = "editor-ui")]
impl Editor {
    /// A key went down or up: fly-camera keys, raw key state for scripts,
    /// typed text for the game, map keybind recording, and the commands.
    fn keyboard_input(&mut self, event_loop: &ActiveEventLoop, event: winit::event::KeyEvent) {
        let pressed = event.state == ElementState::Pressed;
        // Don't trigger shortcuts/tools (or fly the camera) while typing
        // into a field. `typing` is read live each event.
        //
        // **A text field, not any focused widget.** This was
        // `egui_wants_keyboard_input()`, which is literally
        // `memory.focused().is_some()` — and in egui every clickable
        // widget takes focus when you click it. So one click on a
        // toolbar button, a checkbox, a slider or a combo left `typing`
        // stuck true, and from that moment Ctrl+C / Ctrl+V / Ctrl+D /
        // Delete / F silently did nothing until you happened to click
        // some non-interactive background that surrendered focus. That
        // is the "copy between scenes just stops working" report, and it
        // is why it looked random: the trigger was the last thing you
        // clicked, not anything about the copy.
        //
        // `text_edit_focused()` is egui's own answer to "is the user
        // typing" — it loads the focused id's `TextEditState` and is
        // true for exactly the widgets that want the letters.
        let typing = self.egui.as_ref().is_some_and(|e| e.ctx.text_edit_focused());
        // The Game view plays like a build: no editor free-fly camera, no editor
        // shortcuts — only raw key state is tracked (below) for the game's scripts.
        let game_view = self.game_view();
        if let PhysicalKey::Code(code) = event.physical_key {
            // Held movement keys. The bit is `pressed && !typing && !ctrl`:
            // a release (pressed == false) always clears it, so a key can
            // never stick on if the release lands while a field is focused
            // (e.g. hold W, click into the IDE, release W). C moves down.
            // Fly-camera keys arm while the pointer is over the Scene
            // viewport or while RMB mouse-look is active — wasd in the
            // Animating tab (or any other panel) must not drive the editor
            // camera. The `looking` clause is load-bearing: entering look
            // grabs+hides the cursor and nulls `self.cursor`, so
            // `cursor_over_scene()` can no longer see it. Without it the
            // classic hold-RMB + wasd fly combo is impossible and the two
            // inputs silently cancel each other (the "camera freezes" bug).
            let mv =
                pressed && !typing && !game_view && (self.input.looking || self.cursor_over_scene());
            match code {
                KeyCode::KeyW => self.input.forward = mv && !self.ctrl,
                KeyCode::KeyS => self.input.back = mv && !self.ctrl,
                KeyCode::KeyA => self.input.left = mv && !self.ctrl,
                KeyCode::KeyD => self.input.right = mv && !self.ctrl,
                KeyCode::Space => self.input.up = mv,
                KeyCode::KeyC => self.input.down = mv && !self.ctrl,
                _ => {}
            }
            // Track raw key state for the script `input` API (works in play
            // mode regardless of which panel has focus). Edges land in both
            // the per-frame sets (for `update`) and the per-tick accumulators
            // (for `fixedUpdate` — consumed tick by tick, never lost).
            if let Some(name) = key_name(code) {
                if pressed {
                    if self.input_keys.insert(name.to_string()) {
                        self.input_keys_pressed.insert(name.to_string());
                        self.tick_keys_pressed.insert(name.to_string());
                    }
                } else if self.input_keys.remove(name) {
                    self.input_keys_released.insert(name.to_string());
                    self.tick_keys_released.insert(name.to_string());
                }
            }
            // What the player typed, as opposed to which key they hit.
            // Layout-resolved by the OS, so an azerty `a` is an `a`.
            // Only while the game owns the keyboard: typing into the
            // Inspector must not also type into a menu behind it.
            if pressed && !typing && self.playing && !self.ctrl {
                if let Some(text) = event.text.as_ref() {
                    // Control characters stay actions: Enter submits,
                    // Backspace deletes, Tab moves — none of them is a
                    // glyph, and a game that received one as text would
                    // print a box.
                    let typed: String = text.chars().filter(|c| !c.is_control()).collect();
                    self.input_typed.push_str(&typed);
                    self.tick_typed.push_str(&typed);
                }
                self.note_ui_text_key(code);
            }
            // The clipboard chords, which are the same keys with Ctrl
            // held and so are excluded above.
            if pressed && !typing && self.playing && self.ctrl {
                match code {
                    KeyCode::KeyV => {
                        self.ensure_os_clipboard();
                        if let Some(t) = self.os_clipboard.as_mut().and_then(|c| c.get()) {
                            // A paste is typing that happens to be
                            // fast, so it arrives the same way — a game
                            // never special-cases Ctrl-V.
                            let t: String = t.chars().filter(|c| !c.is_control()).collect();
                            self.input_typed.push_str(&t);
                            self.tick_typed.push_str(&t);
                        }
                    }
                    KeyCode::KeyA | KeyCode::KeyC | KeyCode::KeyX
                    | KeyCode::ArrowLeft | KeyCode::ArrowRight
                    | KeyCode::Backspace => self.note_ui_text_key(code),
                    _ => {}
                }
            }
            // …and the same event into the action layer. Both views of
            // the keyboard are filled here so they can never disagree
            // within a frame.
            self.note_action_key(code, pressed);
            // A Map keybind being re-recorded swallows the next key.
            if pressed && !typing && self.map_rebind.is_some() {
                self.capture_map_rebind(code);
                return;
            }
            // ▦ Model tool keybinds. They run before the editor's own
            // shortcuts but only inside the map context (tool active,
            // not typing, no Ctrl), and map_keys.rs refuses to bind
            // anything the editor answers in that same context — so
            // this can shadow nothing. A command that declines (delete
            // with no faces selected) falls through untouched.
            // V is also hold-to-snap in the Model tool, so a map command on
            // plain V runs when V comes back up — and only if it was a tap,
            // not a hold that snapped something.
            if !pressed
                && code == KeyCode::KeyV
                && let Some(cmd) = self.map_v_deferred.take()
                && !self.vsnap_used
                && self.tool == Tool::MapEdit
            {
                self.run_map_command(cmd);
            }
            if pressed
                && !typing
                && !game_view
                && !self.ctrl
                && !self.shift
                && code == KeyCode::KeyV
                && self.tool == Tool::MapEdit
                && !self.playing
                && let Some(cmd) = self.map_keys.command(code, false)
            {
                self.map_v_deferred = Some(cmd);
                self.vsnap_used = false;
                return;
            }
            if pressed
                && !typing
                && !game_view
                && !self.ctrl
                && self.tool == Tool::MapEdit
                && !self.playing
                // A focused timeline (Animating / Graph / Particles /
                // Shaders) owns its own keys — the map stays out of it,
                // exactly as the editor's other shortcuts do.
                && !matches!(
                    self.focused_tab,
                    Some(
                        EditorTab::Animation
                            | EditorTab::AnimGraph
                            | EditorTab::Particles
                            | EditorTab::ShaderGraph
                            | EditorTab::Image
                    )
                )
                && let Some(cmd) = self.map_keys.command(code, self.shift)
                && self.run_map_command(cmd)
            {
                return;
            }
            // Ctrl+S saves from wherever you are. The gate below withholds
            // every shortcut while a field has focus or the Game view does,
            // and that took save with it: with the script editor, a search
            // box or a number field focused, or the Game tab in front, Ctrl+S
            // did nothing at all, so saving only worked from the Scene view.
            // A Ctrl chord is never text, and outside Play no game is
            // listening. The script editor still saves its own file on the
            // same chord; this saves everything else beside it.
            if pressed
                && self.ctrl
                && code == KeyCode::KeyS
                && (typing || game_view)
                && !self.playing
                && !self.player_mode
            {
                self.save_all();
                return;
            }
            // Discrete commands fire on press only.
            if pressed && !typing {
                self.key_command(event_loop, code, game_view);
            }
        }
    }

    /// A key that fires a command on press — Play, Pause, Quit, the tool
    /// shortcuts, the clipboard, and the view keys. `game_view` withholds the
    /// editor-only ones.
    fn key_command(&mut self, event_loop: &ActiveEventLoop, code: KeyCode, game_view: bool) {
        // Engine controls work in any view (Play/Pause/Quit).
        match code {
            KeyCode::Escape => {
                // Escape is a "cancel" gesture first: free a trapped Game
                // cursor, back out of an in-progress transition drag or the
                // graph window, and never silently discard unsaved work.
                // A build (player mode) only ever frees the cursor — games
                // don't quit on Escape.
                if matches!(self.focused_tab, Some(EditorTab::Image))
                    && self.image.cancel_pen()
                {
                    // Backed out of an in-progress vector path.
                } else if self.map_knife_cancel()
                    || self.map_draw_cancel()
                    || self.map_arm.take().is_some()
                {
                    // Back out of a pending cut / a draw gesture,
                    // then disarm the knife or the shape, before
                    // anything else claims Escape.
                } else if self.game_trap || self.game_holds_cursor() {
                    // Free both lock owners — a script that holds the
                    // mouse (setMouseLocked) must not survive Escape,
                    // or the cursor stays gone with no way back.
                    //
                    // And it has to stay free. Clearing the script's
                    // flag was not enough: a first-person camera calls
                    // setMouseLocked(true) every frame from `update`,
                    // so the grab came back on the very next one and
                    // Escape looked like it did nothing at all. The
                    // editor now holds the pointer until you click
                    // back into the Game view.
                    self.set_cursor_freed(true);
                    self.escape_freed_cursor = true;
                } else if self.player_mode {
                    // nothing else to cancel in a build
                } else if self.anim_ui.drag_from.is_some() {
                    self.anim_ui.drag_from = None;
                }
                // …and when there is nothing to cancel, Escape does
                // nothing. Every tool binds it to "back out of this", so
                // a stray press must never close the app. Quitting lives
                // where quitting belongs — the window's close button,
                // File ⏵ Exit, Ctrl+Q.

            }
            // Ctrl+Q — the deliberate quit, now that Escape isn't
            // one. Two keys together can't be pressed by accident
            // the way a lone Escape can, and it still routes through
            // the unsaved-changes confirm. Editor only: a build has
            // no editor to leave (its window close / Alt+F4 quit it).
            KeyCode::KeyQ if self.ctrl && !self.player_mode => {
                if self.unsaved_work() {
                    self.show_quit_confirm = true;
                } else {
                    event_loop.exit();
                }
            }
            // In a build, Play is the program — F1 opens the
            // multiplayer menu instead, and pause is editor-only.
            KeyCode::F1 if self.player_mode => {
                self.show_net_panel = !self.show_net_panel;
            }
            // F11, and Alt+Enter: the two spellings of
            // "fullscreen" a player will try without reading
            // anything. A build answers both itself, so a game
            // has it even when its menu forgot.
            KeyCode::F11 if self.player_mode => {
                let on = self.window.as_ref().is_some_and(|w| window_is_fullscreen(w));
                self.app_set_fullscreen(!on);
            }
            // In the editor, F11 is the playtest switch: the Game tab over the
            // whole window, and back to the layout exactly as it was. Any other
            // maximized tab is put back too, so the key always lands somewhere
            // predictable.
            #[cfg(feature = "editor-ui")]
            KeyCode::F11 => self.toggle_game_fullscreen(),
            KeyCode::Enter if self.player_mode && self.alt => {
                let on = self.window.as_ref().is_some_and(|w| window_is_fullscreen(w));
                self.app_set_fullscreen(!on);
            }
            KeyCode::F1 => self.toggle_play(),
            KeyCode::F2 if self.player_mode => {}
            KeyCode::F2 => self.toggle_pause(),
            KeyCode::F3 if self.shift => self.step_tick_back(),
            KeyCode::F3 => self.step_tick(1),
            // Everything else is an editor shortcut — suppressed in the
            // Game view so it behaves like a real build.
            _ if !game_view => {
                // A focused timeline tab (Animating/Graph/Particles) owns
                // Delete, the arrows, F, Space, Home/End for its own
                // keyframes/events — so suppress the scene versions here,
                // letting the panel's own egui handlers run. App-wide
                // controls (undo/redo/save) still fire everywhere.
                // …or, for the dopesheet, the pointer is simply
                // over it. Dock focus is not set by every click
                // that plainly means "I am working in here"
                // (egui_dock skips it when another layer is over
                // the point), and the panel's own handler reads
                // the same two flags — so exactly one of the two
                // acts on the chord, never both and never neither.
                let in_timeline = matches!(
                    self.focused_tab,
                    Some(
                        EditorTab::Animation
                            | EditorTab::AnimGraph
                            | EditorTab::Particles
                            | EditorTab::ShaderGraph
                            | EditorTab::Image
                    )
                ) || self.anim_ui.sheet_hovered;
                // The 🖼 Image canvas keeps its own undo stack —
                // a scene snapshot per brush stroke would be
                // absurd, and image edits aren't scene edits
                // (image-editor proposal §11.4).
                let in_image =
                    matches!(self.focused_tab, Some(EditorTab::Image));
                // The ◈ Shaders canvas has its own undo stack
                // (printed sources) — scene undo stays out.
                let in_graph =
                    matches!(self.focused_tab, Some(EditorTab::ShaderGraph));
                // Posing a model object/bone happens through the scene
                // viewport (so focus isn't the Animating tab), but the
                // Context is the animator: route undo/redo to the open clip
                // and keep scene-destructive keys (Delete, copy/paste/dup)
                // out — else Ctrl+Z respawns the World (breaking the rig you
                // selected) and Delete removes the node you're animating.
                let posing_bone = self.bone_selection.is_some();
                // Shapes picked in the 🖼 tab take the chords that mean
                // something for shapes (copy, paste, duplicate, group,
                // arrange) before the tab's pixel meanings below.
                if self.ctrl
                    && in_image
                    && crate::image_edit::image_ctrl_key(&mut self.image, code, self.shift)
                {
                } else if self.ctrl {
                    match code {
                        KeyCode::KeyZ if posing_bone => {
                            if crate::anim_ui::clip_undo_redo(&mut self.anim_ui, false) {
                                self.anim_ui.clip_dirty = true;
                            }
                        }
                        KeyCode::KeyY if posing_bone => {
                            if crate::anim_ui::clip_undo_redo(&mut self.anim_ui, true) {
                                self.anim_ui.clip_dirty = true;
                            }
                        }
                        // The Animating panel owns its clip history.  Do not
                        // let these raw window events fall through to scene
                        // history: egui receives the same key event and applies
                        // the clip undo below during its frame.  Routing it here
                        // used to restore a scene snapshot while editing keys.
                        KeyCode::KeyZ
                            if matches!(self.focused_tab, Some(EditorTab::Animation)) => {}
                        KeyCode::KeyY
                            if matches!(self.focused_tab, Some(EditorTab::Animation)) => {}
                        KeyCode::KeyZ if in_image => self.image.undo(),
                        KeyCode::KeyY if in_image => self.image.redo(),
                        // The ✨ Particles editor keeps its effect's history.
                        KeyCode::KeyZ if matches!(self.focused_tab, Some(EditorTab::Particles)) => {
                            self.vfx_ui.undo();
                        }
                        KeyCode::KeyY if matches!(self.focused_tab, Some(EditorTab::Particles)) => {
                            self.vfx_ui.redo();
                        }
                        // Ctrl+A and Ctrl+D both mean "stop
                        // clipping me": with no selection the
                        // whole canvas is editable.
                        KeyCode::KeyA | KeyCode::KeyD if in_image => {
                            self.image.deselect()
                        }
                        // …and a copy goes out to the OS
                        // clipboard too, so the 🖼 tab is a
                        // participant in the system clipboard
                        // rather than an island.
                        KeyCode::KeyC if in_image => {
                            self.image.copy_selection(false);
                            self.image_clip_to_os();
                        }
                        KeyCode::KeyX if in_image => {
                            self.image.copy_selection(true);
                            self.image_clip_to_os();
                        }
                        // Whatever is on the OS clipboard first
                        // — a browser image, a screenshot —
                        // then the tab's own copy buffer.
                        KeyCode::KeyV if in_image => {
                            self.image_paste();
                        }
                        KeyCode::KeyT if in_image => {
                            self.image.tool = crate::image_edit::ImgTool::Transform;
                            self.image.begin_transform();
                        }
                        // Duplicate the selection in place, the
                        // universal binding for it, and one that
                        // does not go through the clipboard.
                        KeyCode::KeyJ if in_image => {
                            self.image.duplicate_selection();
                        }
                        KeyCode::KeyZ if !in_graph => self.undo(),
                        KeyCode::KeyY if !in_graph => self.redo(),
                        KeyCode::KeyS => self.save_all(),
                        // Scene-mutating — not while a timeline has focus or
                        // while posing a bone in the viewport.
                        KeyCode::KeyC if !in_timeline && !posing_bone => self.copy_selected(),
                        KeyCode::KeyV if !in_timeline && !posing_bone => self.paste(),
                        KeyCode::KeyD if !in_timeline && !posing_bone => self.duplicate_selected(),
                        // ▦ Model tool: Ctrl+A selects every
                        // vertex/edge/face of the mesh you are
                        // editing, not every node in the scene.
                        //
                        // The map's own bind list cannot express
                        // this: Ctrl chords are reserved for the
                        // application by design, and plain A is
                        // the fly camera. So "select all" ended up
                        // on U, which is the one key nobody
                        // guesses — the tool had the feature and
                        // no way to reach it. U still works.
                        KeyCode::KeyA
                            if !in_timeline
                                && !posing_bone
                                && self.tool == Tool::MapEdit
                                && self.run_map_command(
                                    crate::map_keys::MapCmd::SelectAll,
                                ) => {}
                        KeyCode::KeyA if !in_timeline && !posing_bone => self.select_all(),
                        _ => {}
                    }
                } else if in_image {
                    crate::image_edit::image_key(&mut self.image, code, self.shift);
                } else if !in_timeline {
                    // ◫ Tiles letter shortcuts claim their key while the
                    // tile tool is held, and fall through otherwise. Two
                    // of them (F, G) are the editor's frame-selection and
                    // grid toggle everywhere else — claiming beats doing
                    // both, which is what running after the match would
                    // do. The Tiles tab has its own Grid checkbox, and
                    // switching tools hands F back.
                    // , and . turn what you are drawing a quarter-turn
                    // anticlockwise and clockwise, [ and ] mirror it left to
                    // right and top to bottom: one tile drawn once becomes
                    // the eight ways it can face.
                    if self.tool == Tool::Tiles
                        && !self.playing
                        && let Some((turns, fx, fy)) = crate::tile_edit::reorient_key(code)
                    {
                        self.tile_reorient_selection(turns, fx, fy);
                        return;
                    }
                    let claimed = self.tool == Tool::Tiles
                        && !self.playing
                        && letter_of(code)
                            .and_then(|c| {
                                crate::tile_edit::TileTool::ALL
                                    .into_iter()
                                    .find(|t| t.key() == c)
                            })
                            .map(|t| self.tile_tools.tool = t)
                            .is_some();
                    if claimed {
                        return;
                    }
                    match code {
                        // Never delete a scene node while an object/bone is
                        // selected for animation (there's no scene selection
                        // to delete anyway — this just prevents accidents).
                        KeyCode::Delete | KeyCode::Backspace if posing_bone => {}
                        // (the ▦ Model tool's delete-faces bind runs
                        // before this and only claims the key while
                        // faces are selected — see the dispatch above)
                        KeyCode::Delete | KeyCode::Backspace => self.delete_selected(),
                        KeyCode::KeyF => self.focus_selected(),
                        KeyCode::KeyQ => self.selection.clear(), // unselect
                        KeyCode::KeyG => self.grid.show = !self.grid.show, // toggle grid
                        // Gizmos master toggle — H, beside G like the grid.
                        KeyCode::KeyH => self.show_gizmos = !self.show_gizmos,
                        KeyCode::ArrowUp => self.step_selection(-1),
                        KeyCode::ArrowDown => self.step_selection(1),
                        KeyCode::Enter | KeyCode::NumpadEnter => {
                            self.toggle_folder_selected()
                        }
                        _ => {
                            if let Some(t) = digit_of(code).and_then(Tool::from_digit) {
                                self.set_tool(t);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The left button over the viewport: pick, start or end a gizmo drag,
    /// paint, or drive the map tool. A press on a panel falls through to egui.
    fn left_mouse_input(&mut self, pressed: bool) {
        // Gated geometrically: `cursor_over_scene()` is true only over the bare
        // viewport, so a press on a panel/toolbar falls through to egui untouched.
        self.track_mouse_button(0, pressed);
        if pressed {
            // Before the Game-view trap below, which nulls the cursor the
            // over-viewport test reads.
            self.viewport_press_ends_typing();
            // Clicking into the Game view while playing traps the cursor there
            // (Escape or Stop releases it) so playing doesn't let the mouse
            // wander onto editor panels. `cursor_over_game()` gates it to the
            // Game rect, so a click on any panel never grabs. A cursor-driven
            // game must keep its cursor: while any interactive game-UI is on
            // screen (a main menu's slot buttons, the ship's SAS cluster) the
            // pointer is the gameplay — trapping it froze the menu dead.
            // Scripts still grab for free-look via input.setMouseLocked.
            let ui_interactive = self.ui_hover.is_some() || self.ui_pointer_wanted;
            if self.playing && self.cursor_over_game() {
                // Clicking back into the Game view is how you hand the
                // pointer over after Escape took it — the same gesture
                // that focuses a game in any other window, and the
                // counterpart to Escape being what takes it away.
                //
                if self.click_hands_pointer_back(ui_interactive) {
                    self.set_cursor_freed(false);
                }
                // The project says what a click takes (Project Settings ▸
                // Game ▸ Cursor in play): a game aimed with the cursor keeps
                // it visible and read by `input.mouse()`, held inside the
                // Game view; one that never wants it taken is left alone.
                let mode = self.project.play_cursor_resolved();
                if !self.game_trap
                    && !self.cursor_freed
                    && !ui_interactive
                    && mode != floptle_scene::PlayCursorDoc::Free
                {
                    self.game_trap = true;
                    if mode == floptle_scene::PlayCursorDoc::Confine {
                        if let Some(window) = self.window.as_ref() {
                            let _ = window.set_cursor_grab(CursorGrabMode::Confined);
                            window.set_cursor_visible(true);
                        }
                        self.cursor_lock_soft = false;
                    } else {
                        if let Some(window) = self.window.as_ref() {
                            self.cursor_lock_soft = grab_cursor(window, true);
                        }
                        self.cursor = None;
                    }
                }
            }
            // In the Game view a left click is a game input only — never an editor
            // pick/sculpt/gizmo-grab (it plays like a build), so treat it as not
            // over the scene for editor purposes.
            let over_scene = self.cursor_over_scene() && !self.game_view();
            let hovered = self.gizmo.as_ref().and_then(|g| g.hovered);
            if self.alt && self.game_view() && self.cursor.is_some_and(|c| self.open_picture_in_game(c)) {
                // Alt-click in the Game view, playing or not: the picture
                // under the cursor opened in the Image tab, its node selected.
                // The click still reaches the game, as every click there does.
                self.context_menu = None;
            } else if over_scene && self.vsnap_held && !self.playing && self.vertex_snap_press() {
                // V held: the selection was grabbed by the corner under the
                // cursor; the drag snaps it onto another's (vertex_snap.rs).
                self.context_menu = None;
            } else if over_scene && self.tool == Tool::Paint && !self.playing {
                // Paint tool takes the whole click — no pick, no gizmo grab.
                // The dab lands next frame in vertex_paint_frame_update, once
                // the cursor ray has told us which node is under it.
                self.context_menu = None;
                self.painting = true;
                self.last_dab_pos = None; // first dab fires immediately
                self.last_dab_time = None;
                self.paint_stroke_snapshot = None;
                self.paint_stroke_dabbed = false;
            } else if over_scene && self.tool == Tool::Tiles && !self.playing {
                // The tile tools take the whole click: painting a square is
                // not a pick, and a stray pick mid-stroke would swap the
                // layer out from under the brush.
                self.context_menu = None;
                if let Some(cursor) = self.cursor {
                    self.tile_press(cursor);
                }
            } else if over_scene && self.tool == Tool::Place && !self.playing {
                // Place tool: pick up what is under the cursor; the drag sets it
                // down on the surface under the cursor (see `place.rs`). A held
                // selection can still be placed, but nothing else is taken.
                self.context_menu = None;
                if let Some(cursor) = self.cursor {
                    let held_elsewhere = self.selection_locked
                        && self.pick(cursor).is_none_or(|e| !self.selection.contains(&e));
                    if !held_elsewhere && !self.place_press(cursor) && !self.shift && !self.ctrl {
                        self.clear_selection();
                        self.bone_selection = None;
                    }
                }
            } else if over_scene && self.tool == Tool::Sculpt {
                // Sculpt tool: start a brush stroke on the terrain (applied
                // next frame in terrain_frame_update).
                self.context_menu = None;
                if !self.terrains.is_empty() {
                    self.sculpting = true;
                    self.last_dab_pos = None; // first dab fires immediately
                    self.last_dab_time = None;
                    // The pre-stroke field is captured on the first dab (once
                    // we know which terrain is under the cursor).
                    self.stroke_snapshot = None;
                    self.stroke_dabbed = false;
                }
            } else if over_scene {
                // Clicking the viewport dismisses an open context menu (but
                // clicking a panel/menu, which isn't over_scene, keeps it).
                self.context_menu = None;
                if self.alt && self.cursor.is_some_and(|c| self.open_picture_under(c)) {
                    // Alt-click: the picture under the cursor opened in the
                    // Image tab (`open_picture_under`), its node selected.
                } else if self.ui_overlay_hot {
                    // On a UI-overlay interact (element rect / Rect handle):
                    // egui owns this press — selecting or dragging happens
                    // there. Picking here would miss (elements are 2D) and
                    // clear the selection, killing the handle mid-grab.
                } else if self.tool == Tool::MapEdit && self.playing {
                    // Play owns the viewport; map editing resumes on Stop.
                } else if self.tool == Tool::MapEdit && self.map_draw.is_some() {
                    // Second click of a draw gesture: commit the height.
                    self.map_draw_commit();
                } else if self.tool == Tool::MapEdit && self.map_arm.is_some() {
                    // A shape is armed: this press starts laying out its base.
                    self.context_menu = None;
                    if let Some(cursor) = self.cursor {
                        self.map_draw_begin(cursor);
                    }
                } else if self.tool == Tool::MapEdit
                    && self.map_knife_on
                    && self.map_target().is_some()
                {
                    // ✂ armed: the click is a cut, not a selection. With
                    // no map node targeted yet it is not — the knife has
                    // nothing to cut, and swallowing the click would
                    // leave no way to pick the node you meant to cut.
                    self.context_menu = None;
                    if let Some(cursor) = self.cursor {
                        self.map_knife_click(cursor);
                    }
                } else if self.tool == Tool::MapEdit {
                    // Map tool: a gizmo grab drags the sub-object selection;
                    // otherwise the press only anchors, and the release decides
                    // whether the gesture was a click (pick what's under it) or
                    // a drag (box-select). Selecting on press is what used to
                    // confine box-select to empty space — and a blockout that
                    // fills the screen has none, which is what made picking a
                    // row of faces a click-at-a-time job.
                    //
                    // Shift on a face's move handle grows a new block out of
                    // the faces first, and the drag pulls that instead.
                    if hovered.is_some()
                        && self.shift
                        && self.map_xform == map_edit::MapXform::Move
                        && self.map_mode == map_edit::MapSubMode::Face
                        && self.map_sel.as_ref().is_some_and(|s| !s.faces.is_empty())
                        && self.map_extrude_to_new(0.0).is_some()
                    {
                        self.map_extrude_drag = true;
                    }
                    if let (Some(h), Some(e), Some(start_xf)) =
                        (hovered, self.primary(), self.map_gizmo_xf())
                    {
                        if self.map_begin_drag() {
                            self.drag_group.clear();
                            self.grabbed = Some(h);
                            self.drag = Some(DragState {
                                handle: h,
                                entity: e,
                                bone: None,
                                start_xf,
                                cursor_start: self.cursor.unwrap_or(Vec2::ZERO),
                                body: false,
                            });
                        }
                    } else if let Some(cursor) = self.cursor {
                        self.map_box = Some(cursor);
                    }
                } else if let (Some(h), Some(e)) = (hovered, self.primary()) {
                    // On a gizmo handle ⏵ start an undoable edit and grab it.
                    // start_xf is the world transform; gizmo math runs in world
                    // space and is converted back to local on write (parenting).
                    if self.world.get::<Transform>(e).is_some() {
                        let start_xf = floptle_core::world_transform(&self.world, e);
                        self.begin_edit();
                        self.grabbed = Some(h);
                        self.drag = Some(DragState {
                            handle: h,
                            entity: e,
                            bone: None,
                            start_xf,
                            cursor_start: self.cursor.unwrap_or(Vec2::ZERO),
                            body: false,
                        });
                        self.drag_group = self.drag_group_for(e);
                    }
                } else if let (Some(h), Some((mesh, idx, start_xf))) =
                    (hovered, self.bone_gizmo_target())
                {
                    // On a gizmo handle while an armature bone is selected: grab
                    // it to pose the bone. No begin_edit — the clip has its own
                    // coalesced save (clip_dirty), bones aren't scene undo.
                    self.drag_group.clear(); // bones never group-drag
                    self.grabbed = Some(h);
                    self.drag = Some(DragState {
                        handle: h,
                        entity: mesh,
                        bone: Some(idx),
                        start_xf,
                        cursor_start: self.cursor.unwrap_or(Vec2::ZERO),
                        body: false,
                    });
                } else if let Some(cursor) = self.cursor {
                    // A drawn joint wins over the body behind it: the
                    // rig is only on screen for a mesh you already
                    // selected, and it is drawn over the model, so a
                    // click that lands on a joint meant the joint.
                    // …and when it missed every joint dot, the bone body
                    // is still a target. A rig is mostly bone and very
                    // little joint, so requiring the dot made posing a
                    // game of darts.
                    if let Some((mesh, idx)) =
                        crate::viz::pick_joint(&self.rig_gizmos, cursor)
                            .or_else(|| crate::viz::pick_bone(&self.rig_gizmos, cursor))
                            .filter(|&(mesh, idx)| self.select_bone(mesh, idx))
                    {
                        // Taken — `select_bone` has already done the
                        // swap (or kept the locked model selected and
                        // just moved the bone). Nothing left to do but
                        // stop the node pick below from also running.
                        let _ = (mesh, idx);
                    } else if self.selection_locked {
                        // A held selection still refuses everything
                        // else a viewport click could mean.
                    } else {
                        // Empty viewport ⏵ pick: single-select, or Shift/Ctrl to add
                        // (Ctrl matches the Hierarchy's toggle-select).
                        match self.pick(cursor) {
                            Some(e) if self.shift || self.ctrl => self.select_toggle(e),
                            // Already selected: keep the whole selection (a
                            // group moves together) and arm a move of it.
                            // Only a node selected before this press, so a
                            // click that picks something never also moves it.
                            Some(e)
                                if self.selection.contains(&e)
                                    && matches!(self.tool, Tool::Select | Tool::Move) =>
                            {
                                self.body_arm = Some((e, cursor));
                            }
                            Some(e) => self.select_single(e),
                            None if !self.shift && !self.ctrl => {
                                self.clear_selection();
                                // Empty space clears the bone too, or a
                                // rig with nothing selected stays lit.
                                self.bone_selection = None;
                            }
                            None => {}
                        }
                    }
                }
            }
        } else {
            // Released without travelling: it was a click on a selected node,
            // which selects it alone, as any click on a node does.
            if let Some((e, _)) = self.body_arm.take()
                && self.drag.is_none()
            {
                self.select_single(e);
            }
            self.grabbed = None;
            self.drag = None;
            self.place_drag = None;
            self.vertex_drag = None;
            self.drag_group.clear();
            // End of a tile gesture: a rubber-band tool commits here (the
            // rectangle is not known until the release), and a stroke's
            // writes were already coalesced into one `begin_edit` step.
            // Before `self.editing = false`, because committing needs the
            // step still open.
            self.tile_release(self.cursor);
            self.editing = false;
            self.sculpting = false;
            // End of a paint stroke: bank the whole stroke as one undo step.
            if self.painting {
                self.painting = false;
                self.end_paint_stroke();
            }
            // End of a sculpt stroke: bank one undo step if it changed anything,
            // and re-derive the shadow proxy if the stroke outgrew its box.
            if let Some((id, snap)) = self.stroke_snapshot.take()
                && self.stroke_dabbed {
                    self.push_history(Snapshot::Terrain(id, snap));
                    self.end_sculpt_stroke();
                }
            // End of a Map-tool gesture: a sub-object drag banks its
            // pre-drag mesh as one step (only if it actually moved);
            // a box-select applies its rect to the selection.
            let extruded = std::mem::take(&mut self.map_extrude_drag);
            if self.map_drag.take().is_some()
                && let Some((id, pre)) = self.map_stroke.take()
            {
                if self.maps.meshes.get(&id) != Some(&pre) {
                    self.push_map_history(id, pre);
                } else if extruded {
                    // A Shift+press that never moved grew a block of no
                    // thickness: take it back rather than leave it lying there.
                    self.undo();
                }
            }
            self.map_stroke = None;
            if let (Some(anchor), Some(cursor)) = (self.map_box.take(), self.cursor)
                && self.tool == Tool::MapEdit
            {
                // One place reads the modifiers, but a box and a click do
                // not mean the same thing by them: Ctrl+click takes the
                // shortest path (as it does in Blender), while Ctrl+box
                // keeps subtracting, which is what a box is for.
                let drag = (cursor - anchor).length() > map_edit::MAP_DRAG_PX;
                let how = if drag {
                    map_edit::SelectMode::of_drag(self.shift, self.ctrl)
                } else {
                    map_edit::SelectMode::of(self.shift, self.ctrl)
                };
                if drag {
                    self.map_box_apply(anchor, cursor, how);
                } else if !self.map_click(cursor, how) {
                    // A click that hit no sub-object: re-pick the node, so
                    // clicking another map mesh starts editing it and
                    // clicking empty space steps out. Without this the map
                    // tool was a one-way street into the first node you
                    // selected.
                    match self.pick(cursor) {
                        Some(e) if how.keeps_existing() => self.select_toggle(e),
                        Some(e) => self.select_single(e),
                        None if !how.keeps_existing() => self.clear_selection(),
                        None => {}
                    }
                }
            }
            // A drawn footprint finishes on release (flat shapes commit,
            // solids move on to their height).
            if self.tool == Tool::MapEdit && self.map_draw.is_some() {
                self.map_draw_release();
            }
        }
    }
}

#[cfg(test)]
mod cli_tests {
    use super::json_string_field;

    #[test]
    fn reads_version_from_bundle_json() {
        let json = r#"{ "version": "0.1.0", "target": "linux-x86_64", "commit": "abc1234" }"#;
        assert_eq!(json_string_field(json, "version").as_deref(), Some("0.1.0"));
        assert_eq!(json_string_field(json, "target").as_deref(), Some("linux-x86_64"));
        // Whitespace-tolerant and prerelease-safe.
        assert_eq!(
            json_string_field("{\n  \"version\"  :   \"1.2.0-rc.3\"\n}", "version").as_deref(),
            Some("1.2.0-rc.3")
        );
    }

    #[test]
    fn missing_or_malformed_fields_are_none() {
        assert_eq!(json_string_field(r#"{ "target": "x" }"#, "version"), None);
        assert_eq!(json_string_field("{ \"version\": 3 }", "version"), None); // not a string
        assert_eq!(json_string_field("", "version"), None);
    }
}


#[cfg(test)]
mod migrate_tests {
    /// **A new project keeps the engine's generated stubs out of git.**
    /// `.floptle/library/` is written by the editor from the engine that opens
    /// the project; a game committing it commits the engine's copy.
    #[cfg(feature = "editor-ui")]
    #[test]
    fn a_new_project_ignores_the_generated_library() {
        let dir = std::env::temp_dir().join(format!("floptle_new_ignore_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(super::new_project(&dir, "0.118.0", "", false), 0);
        let ignore = std::fs::read_to_string(dir.join(".gitignore")).expect("a .gitignore");
        assert!(ignore.lines().any(|l| l == crate::upgrade::LIBRARY_IGNORE), "{ignore}");
        assert!(ignore.lines().any(|l| l == crate::upgrade::CACHE_IGNORE), "{ignore}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **Upgrading a project leaves its current effects alone.** The upgrade
    /// re-saved every `.vfx.ron` it found, so a project with nothing to
    /// migrate lost its effects' comments and layout to an engine version
    /// bump.
    #[test]
    fn migrate_leaves_a_current_commented_effect_untouched() {
        let dir = std::env::temp_dir().join(format!("floptle_migrate_vfx_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("vfx")).unwrap();
        let fx = dir.join("vfx/Spark.vfx.ron");
        let authored = "// Sparks off a grinder. Kept short on purpose.\n(name: \"Spark\", tracks: [(name: \"A\", \
                        clips: [(start: 0.0, end: 0.2, emit: Some(Rate(rate: 40.0)))])])\n";
        floptle_vfs::write(&fx, authored).unwrap();
        assert_eq!(super::migrate_project(&dir, "0.118.0"), 0);
        assert_eq!(floptle_vfs::read_to_string(&fx).unwrap(), authored);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **`floptle migrate` records an existing project's `vec3` choice.** The
    /// windowed editor pins it on open; a project upgraded from the command
    /// line alone never opened in the editor, and left unpinned it carries the
    /// implicit default the release notes warn a later release may change.
    /// The Forgery migration to 0.84.0 had to write the line by hand.
    #[test]
    fn migrate_pins_an_existing_projects_vec3_and_keeps_an_explicit_one() {
        let dir = std::env::temp_dir().join(format!("floptle_migrate_pin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        let cfg = dir.join("project.ron");
        floptle_vfs::write(&cfg, "(retro: true, retro_height: 240)").unwrap();
        assert_eq!(super::migrate_project(&dir, "0.84.0"), 0);
        let back = floptle_scene::load_project(&cfg);
        assert_eq!(back.engine_version.as_deref(), Some("0.84.0"));
        assert!(
            floptle_vfs::read_to_string(&cfg).unwrap().contains("script_vec3: Some(Exact)"),
            "migrate must write the pin, not leave the default implicit"
        );

        // An explicit `fast` is a choice, and migrate must not overwrite it.
        let chosen = floptle_scene::ProjectConfigDoc {
            script_vec3: Some(floptle_scene::ScriptVec3Doc::Fast),
            ..Default::default()
        };
        floptle_scene::save_project(&chosen, &cfg).unwrap();
        assert_eq!(super::migrate_project(&dir, "0.84.1"), 0);
        assert_eq!(floptle_scene::load_project(&cfg).script_vec3, Some(floptle_scene::ScriptVec3Doc::Fast));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod scene_param_tests {
    /// **A seed in a scene reaches its script with every digit.** Script
    /// params were f32, so 1911564384 in a scene file arrived as 1911564416
    /// and a game seeded from it built a different world from the one its
    /// save named. Through a scene file, a save of it, and into Lua.
    #[test]
    fn a_seed_in_a_scene_param_reads_back_exactly() {
        let dir = std::env::temp_dir().join(format!("floptle_seed_param_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("seeded.lua"), "defaults = { seed = 0 }\nfunction update(node, dt) seen = string.format('%d', params.seed) end\n").unwrap();
        let ron = r#"(name: "s", nodes: [(name: "World", transform: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)), matter: Empty, scripts: [(kind: "seeded", params: [("seed", 1911564384.0)])])])"#;
        let doc = floptle_scene::from_ron(ron).expect("the scene parses");
        let mut world = floptle_core::World::new();
        floptle_scene::spawn_into(&doc, &mut world);
        // …and saved again, the number is still whole.
        let saved = floptle_scene::to_ron(&floptle_scene::to_doc("s", &world)).unwrap();
        assert!(saved.contains("1911564384"), "the saved scene rounded the seed:\n{saved}");
        let mut host = floptle_script::ScriptHost::new();
        host.run(&mut world, &dir, 1.0 / 60.0, 0.0);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let e = world.query::<floptle_core::Name>().find(|(_, n)| n.0 == "World").unwrap().0;
        let seen: String = host.instance_env(e.index(), "seeded").unwrap().get("seen").unwrap();
        assert_eq!(seen, "1911564384");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod script_budget_tests {
    /// **A game sets its scripts' watchdog for `run` and `play`.** Only a
    /// dedicated server could; a game whose scripts generate a world in one
    /// pass had 2 s and no say. The project's setting applies at Play, and a
    /// run's `--script-budget-ms` beats it.
    #[test]
    fn the_project_and_the_run_set_the_script_budget() {
        let dir = std::env::temp_dir().join(format!("floptle_budget_play_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut ed = super::Editor { project_root: dir.clone(), ..Default::default() };
        ed.toggle_play();
        assert_eq!(ed.script_host.script_budget(), floptle_script::budget::DEFAULT_BUDGET);
        ed.toggle_play();
        ed.project.script_budget_ms = Some(9000);
        ed.toggle_play();
        assert_eq!(ed.script_host.script_budget(), std::time::Duration::from_secs(9));
        ed.toggle_play();
        ed.script_budget_override = Some(250);
        ed.toggle_play();
        assert_eq!(ed.script_host.script_budget(), std::time::Duration::from_millis(250));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
