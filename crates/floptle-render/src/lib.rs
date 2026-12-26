//! # floptle-render
//!
//! Everything that defines how Floptle looks. wgpu is the portability layer;
//! the passes and the look are the engine's own. See `docs/subsystems/renderer.md`.
//!
//! - `device` — the wgpu instance, adapter, device and surface.
//! - `frame`, `camera`, `cull` — per-frame orchestration, projections, frustum culling.
//! - `raster`, `mesh`, `lines`, `tris`, `grid`, `outline` — the forward mesh pass and the editor's overlays.
//! - `raymarch` — the signed-distance-field world: terrain, blobs, the sky.
//! - `light2d`, `palette`, `retro` — the flat-scene light pass, palette quantise and low-res upscale.
//! - `env`, `reflect`, `ssr`, `gi` — the sky capture, reflection probes, the scene history, baked probes.
//! - `particles`, `post`, `ui` — billboards, the post chain, the screen-space UI.
//! - `gpu_timer`, `probe` — per-pass timing and headless readback for the probes.
//!
//! Positions reach the GPU camera-relative, so a world can be planet-sized
//! without the precision problems of large coordinates.

// Phase 1–2 modules. `material`, `raymarch`, `post`, `light` arrive in Phases 2/4.
// `mesh` is the CPU/GPU geometry seam (Phase 2); `raster` is the forward pass.
mod par;
mod lazy_pipeline;
pub use lazy_pipeline::{PipelineBuilds, pipelines_behind};
pub mod bitmap_font;
pub mod camera;
pub mod camera_stack;
pub mod clouds;
pub mod compute;
pub mod cull;
pub mod device;
pub mod env;
pub mod fine_paint;
pub mod frame;
pub mod gi;
pub mod gpu_timer;
pub mod graph;
pub mod grid;
pub mod light2d;
pub mod lines;
pub mod mesh;
pub mod outline;
pub mod palette;
pub mod particles;
pub mod post;
pub mod probe;
pub mod raster;
pub mod raymarch;
pub mod retro;
pub mod sky_cache;
pub mod reflect;
pub mod ssr;
pub mod terrain_palette;
pub mod terrain_slots;
pub mod tris;
pub mod ui;
pub mod woff;
pub mod woff2;

pub use camera::{FlyCamera, Input, ViewLock};
pub use camera_stack::{StackComposite, StackLayer};
pub use clouds::{CloudAtmo, CloudLayerGpu, CloudOptions, CloudPlace, Clouds, MAX_CLOUD_LAYERS};
pub use cull::Frustum;
pub use device::{Gpu, Vsync, present_mode_name, vsync_fallback_note, gpu_trouble, out_of_memory_events, report_gpu_error, take_gpu_errors, SAMPLED_TEXTURES_WANTED};
#[cfg(not(target_arch = "wasm32"))]
pub use device::adapter_stage_limits;
pub use env::{EnvMap, ENV_H, ENV_W};
pub use frame::{ORTHO_DEPTH, Projection, RenderCamera};
pub use gi::GiVolume;
pub use grid::Grid;
pub use light2d::{Casts2d, Light2d, Light2dInstance, Light2dUniform};
pub use lines::{LineVertex, Lines};
pub use tris::{TexTriBatch, TexTriVertex, TriVertex, Tris};
pub use mesh::{
    capsule, chunk_mesh_data, cone, cube, cylinder, plane, pyramid, uv_sphere, GpuMesh, MeshData,
    MeshId, TextureData, Vertex,
};
pub use outline::Outline;
pub use gpu_timer::{GpuTimer, Span};
pub use reflect::{MAX_PROBES, PROBE_FACE, PROBE_H, PROBE_W, ProbeDetail, ReflectionProbes};
pub use ssr::{FramePose, SceneHistory};
pub use palette::{Palette, PaletteQuantize};
pub use particles::{ParticleBatch, ParticleBlend, ParticleGlobals, ParticleInstance, Particles};
pub use post::{BuiltPostShader, PostPass, PostSettings, PostShaderBuilder, PostShaderId, PostShaders, PostStack, PostTexture, SsaoFrame, Tonemap, POST_TEXTURE_SLOTS};
pub use ui::{BuiltUiShader, Ui, UiBatch, UiBindingId, UiInstance, UiPlane, UiShaderBuilder, UiShaderId, UiTex};
pub use raster::{
    anisotropy_level, ext_index_of, instance_of, instance_of_slots, is_slotted, is_terrain, instance_of_mat, merge_parts, pass_prelude, MAX_SLOTS, SLOT_MARK, raster_custom_source, set_ext_index,
    BuiltFlsl, EncodeStats, GeometryArenaStats, ViewPlan, FlslBindingId, FlslBlend, FlslBuilder, FlslDraw, FlslShaderId, Globals, InstanceRaw, MaterialParams, Raster,
    AlphaCoverage, DebugView, PreparedTexture, SkinDraw, SurfaceExtras, TexFilter, TexId, TexSampling, TexWrap, sun_map_size_for, sun_shadow_matrix, FLSL_ENGINE_SAMPLERS, FLSL_ENGINE_TEXTURES, SUN_MAP_SIZE, flsl_fits_within, flsl_slots_within,
};
pub use terrain_palette::{terrain_layer_size, NormalLean, SlotPictures, TerrainPalette, TERRAIN_LAYER_SIZE, TERRAIN_LAYER_SIZES};
pub use raymarch::{
    AtlasRefused, AtlasVolume, Raymarch, RaymarchGlobals, MAX_BLOBS, MAX_FIELD_SHAPES, MAX_SHADOW_PROXIES, MAX_VOLUMES, SKY_EVICT, SKY_VIEWS,
    TERRAIN_SLOTS,
};
pub use retro::Retro;

/// Backends Floptle can target through wgpu. Mac uses Metal automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Vulkan,
    Metal,
    Dx12,
    Gl,
}
