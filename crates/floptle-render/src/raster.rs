//! The forward raster pass: a registry of meshes, each instanced any number of
//! times, drawn depth-tested in one render pass. Per-object data — the
//! camera-relative model matrix (`Transform::render_matrix`), its normal matrix
//! and a tint — rides a per-instance vertex buffer rewritten once per frame.
//!
//! Each registered mesh carries its own base-colour texture (group 1), so an
//! imported model's per-material textures draw as authored; a mesh registered
//! without one gets a 1×1 white so the tint shows through. The shared sampler
//! is nearest-neighbour and repeating: crisp, tiling pixel art.

use std::collections::HashMap;

use glam::Mat4;

use crate::device::Gpu;
use crate::lazy_pipeline::{LazyPipeline, PipelineBuilds};
use crate::mesh::{GpuMesh, MeshData, MeshId, TextureData, Vertex};

mod texture_pool;
mod geom_arena;
mod view_plan;

pub use view_plan::ViewPlan;
use geom_arena::{ArenaRange, GeomArena};
use view_plan::{ExtFlags, FlslClass};
pub use texture_pool::{sizes_share_an_array, PoolLayer};

/// How a texture is filtered (and, for `SmoothMipmaps`, minified). The default
/// `Pixelated` is crisp nearest-neighbor — the engine's pixel-art look.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexFilter {
    /// Nearest-neighbor — crisp pixels, no smoothing (good for pixel art).
    Pixelated,
    /// Bilinear — smooth magnification, no mipmaps.
    Smooth,
    /// Trilinear — smooth + mipmapped, so the texture doesn't shimmer/alias when
    /// minified into the distance (the quality/"compression" lever).
    SmoothMipmaps,
}

/// How a texture's coordinates wrap outside `[0,1]` (e.g. when tiled across terrain).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexWrap {
    Repeat,
    Clamp,
    Mirror,
}

/// A texture's sampling settings (filter + wrap). Default = crisp tiling pixel-art.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TexSampling {
    pub filter: TexFilter,
    pub wrap: TexWrap,
    /// How a mipmapped picture's smaller levels keep a cutout's coverage.
    /// Part of the picture's bytes on the GPU, not of its sampler: two
    /// pictures that differ only here share samplers and texture arrays.
    pub coverage: AlphaCoverage,
}

impl Default for TexSampling {
    fn default() -> Self {
        Self { filter: TexFilter::Pixelated, wrap: TexWrap::Repeat, coverage: AlphaCoverage::Auto }
    }
}

impl TexSampling {
    /// This sampling as a sampler sees it: the coverage is in the bytes.
    pub(crate) fn sampler_part(self) -> Self {
        Self { coverage: AlphaCoverage::Auto, ..self }
    }
}

/// How the smaller mip levels of a picture drawn as a cutout keep its
/// coverage. A cutout draws a pixel where the picture's alpha passes its
/// cutoff; box-filtered, thin strands average below it level by level, so
/// far away hair thins out and leaves vanish. Keeping coverage scales each
/// level's alpha so the share of pixels passing the cutoff matches the
/// full-size picture's ([`mip_levels`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum AlphaCoverage {
    /// Kept for a picture whose alpha is only ever 0 or 255, at the cutoff
    /// 0.5; a picture with any alpha in between is filtered plainly, its
    /// alpha read as a blend amount.
    #[default]
    Auto,
    /// Never kept: every level the plain filter.
    Off,
    /// Kept at this cutoff (alpha 0-255, the material's cutoff × 255), for
    /// any picture, soft alpha included.
    Cutoff(u8),
}

/// Frame-global uniform: camera view·projection and the directional light.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Globals {
    pub view_proj: [[f32; 4]; 4],
    pub light_dir: [f32; 4],
    pub light_color: [f32; 4],
    pub ambient: [f32; 4],
    /// x = active point-light count (rest pad to a vec4).
    pub point_count: [f32; 4],
    /// Up to 16 point lights: xyz = camera-relative position, w = range.
    pub point_pos: [[f32; 4]; 16],
    /// Each point light's rgb = color × intensity (w unused).
    pub point_color: [[f32; 4]; 16],
    /// Each light's EMITTER: `[kind, a, b, flags]` — 0 point, 1 sphere
    /// (a = radius), 2 rect (a/b = half width/height, flag 1 = two-sided),
    /// 3 disk (a = radius, flag 1 = two-sided), 4 tube (a = half length,
    /// b = radius). All zero (a point) unless the scene says otherwise, so a
    /// caller that never sets it gets exactly the point light it always had.
    pub point_shape: [[f32; 4]; 16],
    /// Each light's world orientation (xyzw quaternion): a rect/disk faces the
    /// node's forward, a tube lies along its local X.
    pub point_rot: [[f32; 4]; 16],
    /// Meshed-terrain splat params: y = triplanar world scale (x/z/w unused).
    /// Every per-slot setting lives in the slot store
    /// ([`Raster::set_terrain_slots`]).
    pub terrain_mask: [f32; 4],
    /// Each light's CONE, when it is aimed: x = cosine of the half angle where
    /// it reaches zero, y = cosine of the half angle where it is still full.
    /// **x = -1 is no cone**, which is what the default fills, so a caller that
    /// never sets this gets exactly the omnidirectional light it always had.
    ///
    /// Appended at the end so the WGSL struct stays byte-identical.
    pub point_cone: [[f32; 4]; 16],
    /// Camera-relative world → the sun shadow map's clip space
    /// ([`sun_shadow_matrix`]). Only read when `sun_map.x` is set.
    pub sun_vp: [[f32; 4]; 4],
    /// Sun shadow map: x = on, y = filter radius in texels, z = normal offset
    /// (world units), w = one texel in uv. All zero is off: the march decides.
    pub sun_map: [f32; 4],
    /// x = depth bias (in the map's depth units).
    pub sun_extra: [f32; 4],
    /// x = scene time in seconds, for a `.flsl` that moves its vertices.
    pub time: [f32; 4],
    /// The near cascade's matrix: a second, smaller sun map
    /// ([`sun_shadow_matrix`] at the near distance) drawn beside the first in
    /// the same texture, so a small caster near the camera keeps its detail
    /// while the far map reaches the whole shadow distance. Only read when
    /// `sun_near.x` is set.
    pub sun_near_vp: [[f32; 4]; 4],
    /// The near cascade, laid out like `sun_map`: x = on, y = filter radius
    /// in texels, z = normal offset (world units), w = one of its texels in uv.
    pub sun_near: [f32; 4],
    /// x = the near cascade's depth bias, y = the band (in its uv) over which
    /// it hands over to the far map at its edge, z = the far map's share of
    /// the texture's width: 0.5 when the texture holds both cascades, which
    /// the raster fills in itself (0 reads as the whole width).
    pub sun_near_extra: [f32; 4],
    /// x = the debug view drawn in place of the shading ([`DebugView`]), 0
    /// for none. y = 1 when Physical diffuse light is on Classic's scale, 0
    /// when it is π dimmer, as before the setting
    /// ([`Raster::set_physical_light_matched`]). The raster fills both in
    /// itself.
    pub debug: [f32; 4],
}

/// A view that draws what the surfaces are instead of how they are lit, for
/// telling a lighting fault from a geometry one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebugView {
    /// The scene as it is shaded.
    #[default]
    Off,
    /// Each surface coloured by its world normal: red +X, green +Y, blue +Z,
    /// half-grey along a negative axis.
    Normals,
    /// Which side of each triangle the camera sees: grey for a front face
    /// whose normal faces the camera, yellow for a front face whose normal
    /// points away from it, magenta for a back face.
    Faces,
}

impl DebugView {
    /// The value the shader reads (`g.debug.x`).
    pub fn lane(self) -> f32 {
        match self {
            DebugView::Off => 0.0,
            DebugView::Normals => 1.0,
            DebugView::Faces => 2.0,
        }
    }
}

impl Default for Globals {
    fn default() -> Self {
        Self {
            view_proj: [[0.0; 4]; 4],
            light_dir: [0.0; 4],
            light_color: [0.0; 4],
            ambient: [0.0; 4],
            point_count: [0.0; 4],
            point_pos: [[0.0; 4]; 16],
            point_color: [[0.0; 4]; 16],
            point_shape: [[0.0; 4]; 16],
            point_rot: [[0.0, 0.0, 0.0, 1.0]; 16],
            terrain_mask: [0.0, 0.22, 0.0, 0.0],
            // -1 is "no cone": every direction is inside it.
            point_cone: [[-1.0, -1.0, 0.0, 0.0]; 16],
            sun_vp: [[0.0; 4]; 4],
            sun_map: [0.0; 4],
            sun_extra: [0.0; 4],
            time: [0.0; 4],
            sun_near_vp: [[0.0; 4]; 4],
            sun_near: [0.0; 4],
            sun_near_extra: [0.0; 4],
            debug: [0.0; 4],
        }
    }
}

/// The sun shadow map's edge, in texels, unless the scene asks for another
/// ([`sun_map_size_for`]).
pub const SUN_MAP_SIZE: u32 = 2048;

/// The sun map size a scene's `shadow_map_size` gets: a power of two from
/// 512 to 4096.
pub fn sun_map_size_for(asked: u32) -> u32 {
    asked.clamp(512, 4096).next_power_of_two()
}

/// The sun shadow map's depth texture, `size` texels high and `cascades`
/// maps of that size wide: the near cascade sits to the right of the far map
/// in the same texture, so the lighting still binds one texture.
fn sun_depth_texture(device: &wgpu::Device, label: &str, size: u32, cascades: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: size * cascades.max(1), height: size, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: Gpu::DEPTH_FORMAT,
        // COPY_SRC so a test can read the map back.
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

/// The sun shadow map's view for a camera: an orthographic box looking along
/// the sun, centred a third of the shadow distance ahead of the camera and
/// reaching most of the distance around it, in the camera-relative frame the
/// instances are drawn in. Snapped to whole texels in the sun's own frame, so a
/// camera that moves does not make every shadow edge crawl.
///
/// `size` is the map's edge in texels. `camera` is the camera's world position:
/// the snap is to a grid fixed in the WORLD. Snapped in the camera-relative
/// frame alone, the grid rode along with the camera, every shadow edge slid by
/// the camera's fraction of a texel each frame, and driving made the shadows on
/// plants and ground shimmer. Returns the matrix and the size of one texel in
/// world units.
pub fn sun_shadow_matrix(to_sun: glam::Vec3, view_proj: Mat4, distance: f32, size: u32, camera: glam::DVec3) -> (Mat4, f32) {
    let l = to_sun.try_normalize().unwrap_or(glam::Vec3::Y);
    let inv = view_proj.inverse();
    let near = inv.project_point3(glam::Vec3::new(0.0, 0.0, 0.0));
    let far = inv.project_point3(glam::Vec3::new(0.0, 0.0, 1.0));
    let fwd = (far - near).try_normalize().unwrap_or(glam::Vec3::NEG_Z);
    let d = distance.clamp(8.0, 400.0);
    let radius = d * 0.85;
    let texel = radius * 2.0 / size.max(1) as f32;
    let up = if l.y.abs() > 0.95 { glam::Vec3::Z } else { glam::Vec3::Y };
    let view = Mat4::look_to_rh(glam::Vec3::ZERO, -l, up);
    // Snap the centre in the sun's frame to the world's texel grid: where the
    // camera sits on that grid (in f64, as a planet-sized coordinate needs) is
    // the offset the camera-relative centre is snapped against.
    let t = texel as f64;
    let at = glam::DMat4::look_to_rh(glam::DVec3::ZERO, -l.as_dvec3(), up.as_dvec3()).transform_point3(camera);
    let (ox, oy) = (at.x.rem_euclid(t) as f32, at.y.rem_euclid(t) as f32);
    let c = view.transform_point3(fwd * (d / 3.0));
    let c = glam::Vec3::new(((c.x + ox) / texel).round() * texel - ox, ((c.y + oy) / texel).round() * texel - oy, c.z);
    // Casters well above the box (a tower outside the view) still reach in.
    let reach = radius + 300.0;
    let proj = Mat4::orthographic_rh(c.x - radius, c.x + radius, c.y - radius, c.y + radius, -c.z - radius, -c.z + reach);
    (proj * view, texel)
}

/// Per-instance GPU data: model matrix, inverse-transpose normal matrix (3 padded
/// columns), and a tint color.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct InstanceRaw {
    pub model: [[f32; 4]; 4],
    /// The inverse-transpose normal matrix, as three vec4 columns whose `.w` is padding
    /// the shader's `mat3x3` never reads — except two lanes that were free (a vec3
    /// attribute still costs a vec4 slot) and the attribute budget is full at 16/16, so
    /// these are the only places a per-instance index could go without spending a slot
    /// that does not exist:
    ///   - `normal_mat[0].w` = the instance's TERRAIN color base.
    ///   - `normal_mat[1].w` = the paint-modulate flag (0/1; see `MaterialParams`).
    ///   - `normal_mat[2].w` = the terrain-splat flag (0, or 1 + the fine paint
    ///     volume + 1, [`MaterialParams::terrain_fine`]) — read on the CPU too,
    ///     by [`is_terrain`], because terrain reads its `color.a` differently.
    pub normal_mat: [[f32; 4]; 3],
    /// Base color tint (rgb) + alpha.
    ///
    /// Alpha is opacity, and below 1 routes the instance to the blended pass —
    /// EXCEPT on terrain ([`is_terrain`]), where the surface is opaque by
    /// definition and the lane carries a newly meshed chunk's dissolve-in
    /// progress instead.
    pub color: [f32; 4],
    /// Emissive color (rgb) + strength (a).
    pub emissive: [f32; 4],
    /// Specular color (rgb) + specular strength (a).
    pub specular: [f32; 4],
    /// x = shininess, y = rim strength, z = unlit (0/1), w = ambient multiplier.
    pub params: [f32; 4],
    /// Rim/fresnel color (rgb); w = packed tiling flags — an exact small int:
    /// `mode (0 off | 1 uv | 2 triplanar) + round(rotation_degrees * 10) * 4`.
    pub rim: [f32; 4],
    /// Tiling data: Uv mode = (count.x, count.y, offset.x, offset.y);
    /// Triplanar = (scale, blend, 0, 0). All-zero when tiling is off.
    pub tile: [f32; 4],
}

/// The look of a surface — the artist-facing material (retro-friendly: emissive,
/// a Blinn-Phong specular, a rim/fresnel term and an unlit toggle). Packed into the
/// per-instance stream by [`instance_of_mat`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaterialParams {
    pub color: [f32; 3],
    pub emissive: [f32; 3],
    pub emissive_strength: f32,
    pub specular: [f32; 3],
    pub shininess: f32,
    pub specular_strength: f32,
    pub rim: [f32; 3],
    pub rim_strength: f32,
    pub unlit: bool,
    pub ambient: f32,
    /// Opacity (1 = opaque). Below 1 the instance is alpha-blended over the scene.
    pub alpha: f32,
    /// Base-texture tiling: 0 = off (plain mesh UVs), 1 = UV transform,
    /// 2 = triplanar. See [`InstanceRaw::tile`] for the data lanes.
    pub tile_mode: u8,
    /// Uv: (count.x, count.y, offset.x, offset.y); Triplanar: (scale, blend, 0, 0).
    pub tile: [f32; 4],
    /// UV-mode rotation in degrees around the UV center (quantized to 0.1°).
    pub tile_rotation: f32,
    /// Hex anti-tiling amount, 0..1 (`Tiling::antitile`; quantized to 1/63).
    /// 0 is the plain tile. Applies in both tiling modes.
    pub tile_antitile: f32,
    /// Base offset of this instance's vertex-paint block in the `vpaint` store;
    /// 0 = unpainted (paint multiplies albedo, so unpainted reads as white).
    /// Usually [`Raster::mesh_paint_base`] — instances sharing a mesh share its block.
    pub paint_base: u32,
    /// Base offset of this instance's block in the TERRAIN color store; 0 = none.
    /// Set from [`Raster::dyn_paint_base`] for terrain chunk instances and left at 0 by
    /// everything else. Multiplies albedo exactly like `paint_base` (they are the same
    /// `vcolor` varying downstream) — an instance never has both.
    pub terrain_paint_base: u32,
    /// Modulate-2× the vertex paint (mid-grey = neutral, so paint carries both light and
    /// shadow) instead of the plain darken-only multiply. True for brush paint, false for
    /// imported glTF COLOR_0 (whose spec is a linear ×1 multiply). Ignored when
    /// `paint_base == 0`. Rides the free `normal_mat[1].w` instance lane.
    pub paint_modulate: bool,
    /// This instance's entry in the surface EXTRAS store — the PBR scalars and
    /// the retro flags ([`SurfaceExtras`]). `0` is the reserved neutral entry, so
    /// leaving it alone shades exactly as before v0.43. Fill it from
    /// [`Raster::push_surface_extras`], the same way `paint_base` is filled: the
    /// index is renderer state, so the value can only be resolved by the caller
    /// that has the `Raster` to hand.
    ///
    /// Rides `normal_mat[1].w` above the paint-modulate bit.
    pub ext_index: u32,
    /// Meshed-TERRAIN splat: interpret the vertex color's alpha as a 1-based palette slot
    /// and triplanar-sample the terrain palette (× the rgb tint), instead of treating alpha
    /// as opacity. True only for terrain chunk instances. Rides `normal_mat[2].w`.
    pub terrain_splat: bool,
    /// The fine paint volume a terrain instance reads, plus one; 0 reads
    /// none ([`Raster::fine_paint`]). Rides `normal_mat[2].w` with the
    /// splat flag.
    pub terrain_fine: u32,
}

impl MaterialParams {
    /// A plain matte tint — no emissive/specular/rim (what `instance_of` builds).
    pub fn flat(color: [f32; 3]) -> Self {
        Self {
            color,
            emissive: [0.0; 3],
            emissive_strength: 0.0,
            specular: [1.0; 3],
            shininess: 16.0,
            specular_strength: 0.0,
            rim: [0.0; 3],
            rim_strength: 0.0,
            unlit: false,
            ambient: 1.0,
            alpha: 1.0,
            tile_mode: 0,
            tile: [0.0; 4],
            tile_rotation: 0.0,
            tile_antitile: 0.0,
            paint_base: 0,
            terrain_paint_base: 0,
            paint_modulate: false,
            terrain_splat: false,
            terrain_fine: 0,
            ext_index: 0,
        }
    }

    /// Pack an artist-facing [`floptle_core::Material`] into per-instance params —
    /// the one conversion every render site goes through (the editor's gather, the
    /// probes), so nothing can drift from what ships.
    ///
    /// Tiling comes from [`floptle_core::Material::effective_tiling`], which is
    /// also where a **spritesheet** lands: a sheet material is a UV window onto its
    /// current cell, riding these same lanes instead of an instance attribute of
    /// its own (location 15 is the last one).
    ///
    /// `paint_base` / `terrain_paint_base` / the two paint flags stay zeroed: paint
    /// is a property of the GEOMETRY, so the caller fills them in once it knows
    /// which mesh is being drawn.
    pub fn from_material(m: &floptle_core::Material) -> Self {
        Self::from_material_inset(m, [0.0, 0.0])
    }

    /// [`from_material`](Self::from_material) with the sheet cell's UV window
    /// pulled in by half a texel, for callers that know the texture's size.
    ///
    /// `texel` is `[1/width, 1/height]`. Without it a sheet cell shares an exact
    /// edge with its neighbour and a linear sampler blends across it — a rim of
    /// the next frame around a sprite, at some scales and not others.
    pub fn from_material_inset(m: &floptle_core::Material, texel: [f32; 2]) -> Self {
        let (tile_mode, tile, tile_rotation, tile_antitile) = match m.effective_tiling_inset(texel) {
            None => (0, [0.0; 4], 0.0, 0.0),
            Some(floptle_core::Tiling::Uv { count, offset, rotation, antitile }) => {
                (1, [count[0], count[1], offset[0], offset[1]], rotation, antitile)
            }
            Some(floptle_core::Tiling::Triplanar { scale, blend, antitile }) => {
                (2, [scale, blend, 0.0, 0.0], 0.0, antitile)
            }
        };
        Self {
            color: m.color,
            emissive: m.emissive,
            emissive_strength: m.emissive_strength,
            specular: m.specular,
            shininess: m.shininess,
            specular_strength: m.specular_strength,
            rim: m.rim,
            rim_strength: m.rim_strength,
            unlit: m.unlit,
            ambient: m.ambient,
            // A solid surface is solid: its opacity reaches the picture only
            // when it blends (the one thing that decides the pass), or when a
            // retro screen door turns it into a pattern of solid pixels.
            alpha: if m.blend == floptle_core::BlendMode::Blend || m.retro.dither_alpha { m.alpha } else { 1.0 },
            tile_mode,
            tile,
            tile_rotation,
            tile_antitile,
            paint_base: 0,
            terrain_paint_base: 0,
            paint_modulate: false,
            terrain_splat: false,
            terrain_fine: 0,
            ext_index: 0,
        }
    }
}

const INSTANCE_ATTRS: [wgpu::VertexAttribute; 13] = [
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 0, shader_location: 3 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 16, shader_location: 4 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 32, shader_location: 5 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 48, shader_location: 6 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 64, shader_location: 7 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 80, shader_location: 8 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 96, shader_location: 9 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 112, shader_location: 10 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 128, shader_location: 11 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 144, shader_location: 12 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 160, shader_location: 13 },
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 176, shader_location: 14 },
    // Tiling data — location 15 (the last free slot under the 16-attribute floor).
    wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 192, shader_location: 15 },
];

/// The eight core pipelines: the four passes (opaque / transparent / silhouette
/// mask / depth prepass) in an unskinned and a GPU-skinned variant.
struct CorePipelines {
    pipeline: LazyPipeline,
    transparent_pipeline: LazyPipeline,
    mask_pipeline: wgpu::RenderPipeline,
    prepass_pipeline: wgpu::RenderPipeline,
    skin_pipeline: LazyPipeline,
    skin_transparent_pipeline: LazyPipeline,
    skin_mask_pipeline: wgpu::RenderPipeline,
    skin_prepass_pipeline: wgpu::RenderPipeline,
    primed_pipeline: LazyPipeline,
    skin_primed_pipeline: LazyPipeline,
    unlit_pipeline: wgpu::RenderPipeline,
    unlit_transparent_pipeline: wgpu::RenderPipeline,
}

fn new_fine_buffer(device: &wgpu::Device, words: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("raster-fine-paint"),
        size: (words * 4) as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// The opaque depth draws of one pass: plain buckets, skinned buckets, and
/// the buckets of shaders that move their vertices.
type DepthBuckets = (Vec<(usize, Option<u32>, u32, u32)>, Vec<(usize, Option<u32>, u32, u32)>, Vec<FlslBucket>);

/// One opaque draw a depth pass is offered: mesh, texture, instance.
type DepthDraw = (MeshId, Option<TexId>, InstanceRaw);

/// Build the group(0) bind group over the frame globals, the two paint stores,
/// the terrain palette and the three skinning stores. A free function so
/// [`Raster::new`] can call it before a `Raster` exists;
/// [`Raster::rebuild_globals_bind`] is what everything else uses.
#[allow(clippy::too_many_arguments)]
fn make_globals_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    globals_buf: &wgpu::Buffer,
    vpaint_buf: &wgpu::Buffer,
    tpaint_buf: &wgpu::Buffer,
    pal_view: &wgpu::TextureView,
    pal_samp: &wgpu::Sampler,
    pal_samp_nearest: &wgpu::Sampler,
    slots: &wgpu::Buffer,
    skin_joints: &wgpu::Buffer,
    skin_weights: &wgpu::Buffer,
    skin_palette: &wgpu::Buffer,
    skin_meta: &wgpu::Buffer,
    mat_ext: &wgpu::Buffer,
    sun_map: &wgpu::TextureView,
    sun_samp: &wgpu::Sampler,
    fine: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("raster-globals"),
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: globals_buf.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 1, resource: vpaint_buf.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 2, resource: tpaint_buf.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(pal_view) },
            wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(pal_samp) },
            wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Sampler(pal_samp_nearest) },
            wgpu::BindGroupEntry { binding: 6, resource: skin_joints.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 7, resource: skin_weights.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 8, resource: skin_palette.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 9, resource: skin_meta.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 10, resource: mat_ext.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 12, resource: wgpu::BindingResource::TextureView(sun_map) },
            wgpu::BindGroupEntry { binding: 13, resource: wgpu::BindingResource::Sampler(sun_samp) },
            // The palette again, for the nearest sampler. See `raster.wgsl`:
            // GLSL cannot express one image with two samplers, so the image is
            // what gets duplicated. Same view, so there is one texture.
            wgpu::BindGroupEntry {
                binding: 11,
                resource: wgpu::BindingResource::TextureView(pal_view),
            },
            wgpu::BindGroupEntry { binding: 14, resource: slots.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 15, resource: fine.as_entire_binding() },
        ],
    })
}

/// The six surface maps a draw binds, in group(1) order: base colour, normal,
/// roughness, metallic, occlusion, emissive. Each slot is a texture + its own sampler, so
/// a normal map can be crisp while the albedo is filtered.
///
/// Every slot has a NEUTRAL default rather than a shader branch: white for the
/// three scalar maps (× a scalar that is 1, or 0 for metallic) and a flat
/// `(0.5, 0.5, 1)` for the normal; white for the emissive map too, which
/// multiplies the material's emissive colour. A material that names no map therefore shades
/// bit-for-bit as it did before v0.43, and there is no "is a map bound" flag
/// anywhere that could disagree with what is actually bound.
const SURFACE_SLOTS: usize = 6;

/// Build a group(1) bind group from six (view, sampler) pairs.
pub(crate) fn make_surface_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    label: &str,
    slots: [(&wgpu::TextureView, &wgpu::Sampler); SURFACE_SLOTS],
) -> wgpu::BindGroup {
    let mut entries = Vec::with_capacity(SURFACE_SLOTS * 2);
    for (i, (view, samp)) in slots.iter().enumerate() {
        entries.push(wgpu::BindGroupEntry {
            binding: (i * 2) as u32,
            resource: wgpu::BindingResource::TextureView(view),
        });
        entries.push(wgpu::BindGroupEntry {
            binding: (i * 2 + 1) as u32,
            resource: wgpu::BindingResource::Sampler(samp),
        });
    }
    device.create_bind_group(&wgpu::BindGroupDescriptor { label: Some(label), layout, entries: &entries })
}

/// The group(1) layout: six texture + sampler pairs (see [`SURFACE_SLOTS`]).
pub(crate) fn surface_bind_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    surface_bind_layout_of(device, wgpu::TextureViewDimension::D2, "raster-surface")
}

/// [`surface_bind_layout`] over textures of `dim`: `D2Array` is the layout a
/// merged model whose slots wear different pictures binds, each picture a
/// layer of a pooled array (`texture_pool`).
pub(crate) fn surface_bind_layout_of(device: &wgpu::Device, dim: wgpu::TextureViewDimension, label: &str) -> wgpu::BindGroupLayout {
    let mut entries = Vec::with_capacity(SURFACE_SLOTS * 2);
    for i in 0..SURFACE_SLOTS as u32 {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: i * 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: dim,
                multisampled: false,
            },
            count: None,
        });
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: i * 2 + 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
    }
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some(label), entries: &entries })
}

/// The per-material properties that live in the surface EXTRAS store rather than
/// in an instance attribute — because there is no attribute left (the stream is
/// full at 16/16) and because these will keep arriving.
///
/// One index per distinct set, resolved by [`Raster::push_surface_extras`] and
/// carried in `normal_mat[1].w`. Instances sharing a set stay in one batch, which
/// is the reason this is an indexed store and not a uniform on group(1): two
/// untextured nodes of the same mesh have the same group(1) bind, so a roughness
/// living there would give both of them whichever one was bound last.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceExtras {
    pub roughness: f32,
    pub metallic: f32,
    pub normal_strength: f32,
    pub occlusion_strength: f32,
    /// Metal-rough GGX instead of Blinn-Phong ([`floptle_core::Shading`]).
    pub physical: bool,
    /// Does the scene's fog reach this surface? `true` is what every surface
    /// did before there was a choice ([`floptle_core::Material::fog`]).
    pub fog: bool,
    /// The deliberate PS1/N64 artefacts.
    pub retro: floptle_core::Retro,
    /// How much of the environment this surface reflects, 0..1+
    /// ([`floptle_core::Material::reflectivity`]). 1 is the physically honest
    /// answer and the default; below that is an art direction, above it is a
    /// cheat that reads well on a hero prop.
    ///
    /// Only the metal-rough model reads it — the Blinn-Phong path has no `f0`
    /// to weight an environment by, so a project that never opted into physical
    /// shading looks exactly as it did.
    pub reflectivity: f32,
    /// Glass: how much light passes through rather than stopping here
    /// ([`floptle_core::Material::transmission`]). `0` is a solid surface.
    pub transmission: f32,
    /// How sharply it bends on the way in ([`floptle_core::Material::ior`]).
    pub ior: f32,
    /// How far the bent ray travels inside the material — what turns an index of
    /// refraction into an actual displacement on screen.
    pub thickness: f32,
    /// How glass bends the view through it
    /// ([`floptle_core::Material::refraction`]); `Project` is filled in from
    /// [`Raster::set_refraction_default`] when the extras are interned.
    pub refraction: floptle_core::Refraction,
    /// How far the wind bends it ([`floptle_core::Material::sway`]), applied
    /// in the vertex stage against [`Globals::time`]`[1..4]`, the wind.
    pub sway: f32,
    /// Key light through the back ([`floptle_core::Material::backlight`]).
    pub backlight: f32,
    /// Where an opaque surface's texture alpha cuts it out
    /// ([`floptle_core::Material::alpha_cutoff`]).
    pub alpha_cutoff: f32,
    /// Faces seen from behind are drawn too
    /// ([`floptle_core::Material::double_sided`]).
    pub double_sided: bool,
    /// Drawn in the blended pass ([`floptle_core::BlendMode::Blend`]).
    pub blend: bool,
    /// Drawn by its own shader ([`floptle_core::Material::shader`]), which
    /// draws every pixel its near fade keeps, whatever the alpha: the depth
    /// prepass and the sun's shadow map stand on exactly those pixels.
    pub shaded: bool,
    /// Dissolve toward the camera ([`floptle_core::Material::near_fade`]):
    /// gone nearer than `[0]` metres, whole beyond `[1]`. Off when `[1]` is
    /// not past `[0]`.
    pub near_fade: [f32; 2],
    /// Counts as a surface the scene is seen through
    /// ([`floptle_core::Material::surface_depth`]). Only a see-through
    /// surface is ever asked.
    pub surface_depth: bool,
}

impl Default for SurfaceExtras {
    fn default() -> Self {
        Self {
            roughness: 1.0,
            metallic: 0.0,
            normal_strength: 1.0,
            occlusion_strength: 1.0,
            physical: false,
            fog: true,
            retro: floptle_core::Retro::default(),
            reflectivity: 1.0,
            transmission: 0.0,
            ior: 1.5,
            thickness: 0.5,
            refraction: floptle_core::Refraction::Project,
            sway: 0.0,
            backlight: 0.0,
            alpha_cutoff: 0.5,
            double_sided: true,
            blend: false,
            shaded: false,
            near_fade: [0.0, 0.0],
            surface_depth: true,
        }
    }
}

/// `vec4`s per entry in the surface-extras store.
///
/// Named, and named on both sides of the boundary (`EXT_LANES` in raster.wgsl),
/// because the stride is written down in six places — the packer, the dedup key,
/// the index arithmetic, the CPU-side snapshot the bucketing reads, the neutral
/// entry, and the shader's own indexing. It went from two to three the first time
/// a material needed a field that would not fit, and every one of those six is a
/// silent wrong-material-read if it is missed.
pub(crate) const EXT_LANES: usize = 4;

/// Flag bits in `mat_ext[i*4 + 1].x`. Mirrored in `raster.wgsl` — the two lists
/// are the same list and must be edited together.
pub(crate) const EXT_PHYSICAL: u32 = 1;
pub(crate) const EXT_AFFINE_UV: u32 = 2;
pub(crate) const EXT_VERTEX_LIT: u32 = 4;
pub(crate) const EXT_DITHER_ALPHA: u32 = 8;
/// Set when the surface is exempt from the scene's fog. Stored INVERTED — as
/// "no fog" rather than "fog" — so the neutral entry stays all-zero flags and
/// every existing instance keeps meaning what it meant.
pub(crate) const EXT_NO_FOG: u32 = 16;
/// With [`EXT_DITHER_ALPHA`]: dither on the complement of the pattern, so
/// two surfaces fading across each other cover every pixel exactly once.
pub(crate) const EXT_DITHER_INVERT: u32 = 32;
/// Set when faces seen from behind are not drawn. Stored as "single-sided" so
/// the neutral entry, and every surface before there was a choice, still draws
/// both sides.
pub(crate) const EXT_SINGLE_SIDED: u32 = 64;
/// The alpha cutoff rides the flags lane above the flag bits, as `1 + cutoff ×
/// 254` in bits 8..16, so it costs no lane of its own. Zero there is the
/// default cutoff of one half, which keeps the neutral entry all-zero.
pub(crate) const EXT_CUTOFF_SHIFT: u32 = 8;
/// Set when the surface blends ([`floptle_core::BlendMode::Blend`]): it is
/// drawn in the blended pass whatever its opacity, and is never cut out.
pub(crate) const EXT_BLEND: u32 = 128;
/// A cross-fade between two LOD bands: the instance's share of the fade
/// (`color.a`) decides which pixels it keeps, by gradient noise, after the
/// material's own cutout has decided which texels are surface at all. With
/// [`EXT_DITHER_INVERT`] the complementary pixels, so two bands fill each
/// other. Not the retro screen door ([`EXT_DITHER_ALPHA`]), which keeps its
/// grid. Above the cutoff's bits.
pub(crate) const EXT_DISSOLVE: u32 = 1 << 16;
/// Drawn by its own shader ([`SurfaceExtras::shaded`]): the depth prepass,
/// which draws it with the built-in shader, cuts no pixel its colour pass
/// draws.
pub(crate) const EXT_SHADED: u32 = 1 << 17;
/// A thin sheet: the view through it comes out heading the way it went in
/// ([`floptle_core::Refraction::Thin`]).
pub(crate) const EXT_THIN: u32 = 1 << 18;
/// Glass whose shape is read from its surface: bent going in and again coming
/// out of a back face inferred from the front's curvature and the thickness
/// ([`floptle_core::Refraction::Auto`]).
pub(crate) const EXT_SHAPED: u32 = 1 << 19;
/// Cast no sun shadow: left out of the sun's shadow map, drawn everywhere
/// else. Read on the CPU only ([`Raster::shadowless_extras`]).
pub(crate) const EXT_NO_CAST: u32 = 1 << 20;
/// Not a surface the scene is seen through: left out of the see-through depth
/// a screen shader reads ([`Raster::surface_depth_pass`]), drawn everywhere
/// else. Stored as "no" so the neutral entry stays all-zero. Read on the CPU
/// only.
pub(crate) const EXT_NO_SURFACE_DEPTH: u32 = 1 << 21;

impl SurfaceExtras {
    /// Read a material's extras. `Classic` still carries the normal and
    /// occlusion strengths — those describe the surface, not the shading model.
    pub fn from_material(m: &floptle_core::Material) -> Self {
        Self {
            roughness: m.roughness,
            metallic: m.metallic,
            normal_strength: m.normal_strength,
            occlusion_strength: m.occlusion_strength,
            physical: matches!(m.shading, floptle_core::Shading::Physical),
            fog: m.fog,
            retro: m.retro,
            reflectivity: m.reflectivity,
            transmission: m.transmission,
            ior: m.ior,
            thickness: m.thickness,
            refraction: m.refraction,
            sway: m.sway,
            backlight: m.backlight,
            // Opaque cuts nothing, which is a cutoff of zero. A cutout's
            // opacity multiplies its picture's alpha before the test, as
            // glTF's MASK has it; dividing the cutoff by it is the same test
            // and keeps the surface in the solid pass.
            alpha_cutoff: match m.blend {
                floptle_core::BlendMode::Opaque => 0.0,
                floptle_core::BlendMode::Cutout if m.alpha < 1.0 => (m.alpha_cutoff / m.alpha.max(1e-4)).min(1.0),
                _ => m.alpha_cutoff,
            },
            double_sided: m.double_sided,
            blend: m.blend == floptle_core::BlendMode::Blend,
            shaded: m.shader.is_some(),
            near_fade: m.near_fade,
            surface_depth: m.surface_depth,
        }
    }

    /// Does light pass through this surface? The renderer routes these into
    /// their own pass, after the scene behind them has been captured.
    pub fn is_transmissive(&self) -> bool {
        self.physical && self.transmission > 0.0
    }

    /// Does this set nothing at all? Not the same question as "is this index 0"
    /// — under project-wide retro artefacts index 0 carries those, and
    /// [`Raster::push_surface_extras`] tests against that folded neutral.
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }

    fn flags(&self) -> u32 {
        let mut f = 0;
        if self.physical {
            f |= EXT_PHYSICAL;
        }
        if self.retro.affine_uv {
            f |= EXT_AFFINE_UV;
        }
        if self.retro.vertex_lit {
            f |= EXT_VERTEX_LIT;
        }
        if self.retro.dither_alpha {
            f |= EXT_DITHER_ALPHA;
        }
        if !self.fog {
            f |= EXT_NO_FOG;
        }
        if !self.double_sided {
            f |= EXT_SINGLE_SIDED;
        }
        if self.blend {
            f |= EXT_BLEND;
        }
        if self.shaded {
            f |= EXT_SHADED;
        }
        if !self.surface_depth {
            f |= EXT_NO_SURFACE_DEPTH;
        }
        // `Project` is resolved before interning (`push_surface_extras`); one
        // that reaches here unresolved is a solid, glass's old behaviour.
        match self.refraction {
            floptle_core::Refraction::Thin => f |= EXT_THIN,
            floptle_core::Refraction::Auto => f |= EXT_SHAPED,
            floptle_core::Refraction::Solid | floptle_core::Refraction::Project => {}
        }
        if self.alpha_cutoff != 0.5 {
            let q = (self.alpha_cutoff.clamp(0.0, 1.0) * 254.0).round() as u32 + 1;
            f |= q << EXT_CUTOFF_SHIFT;
        }
        f
    }

    fn lanes(&self) -> [[f32; 4]; EXT_LANES] {
        [
            [self.roughness, self.metallic, self.normal_strength, self.occlusion_strength],
            [self.flags() as f32, self.retro.jitter, self.reflectivity, self.transmission],
            [self.ior, self.thickness, self.sway, self.backlight],
            [self.near_fade[0], self.near_fade[1], 0.0, 0.0],
        ]
    }

    /// The exact bit pattern of [`lanes`](Self::lanes) — the dedup key, so two
    /// materials that produce the same GPU bytes share one index no matter how
    /// they were spelled.
    fn key(&self) -> [u32; EXT_LANES * 4] {
        let l = self.lanes();
        let mut k = [0u32; EXT_LANES * 4];
        for (i, v) in l.iter().flatten().enumerate() {
            k[i] = v.to_bits();
        }
        k
    }
}

/// The reserved neutral entry at index 0 of the surface-extras store.
fn neutral_mat_ext() -> Vec<[f32; 4]> {
    SurfaceExtras::default().lanes().to_vec()
}

/// One of the three group(0) skinning stores: a vertex-stage read-only storage
/// buffer. Spelled once because the three differ only in their binding number.
const SKIN_STORAGE_ENTRY: wgpu::BindGroupLayoutEntry = wgpu::BindGroupLayoutEntry {
    binding: 6,
    visibility: wgpu::ShaderStages::VERTEX,
    ty: wgpu::BindingType::Buffer {
        ty: wgpu::BufferBindingType::Storage { read_only: true },
        has_dynamic_offset: false,
        min_binding_size: None,
    },
    count: None,
};

const INSTANCE_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: std::mem::size_of::<InstanceRaw>() as u64,
    step_mode: wgpu::VertexStepMode::Instance,
    attributes: &INSTANCE_ATTRS,
};

/// A mesh resident on the GPU plus the bind group holding its base-color texture.
struct RegisteredMesh {
    gpu_mesh: GpuMesh,
    tex_bind: wgpu::BindGroup,
    /// The sampling `tex_bind` samples its own picture with.
    sampling: TexSampling,
    _texture: Option<wgpu::Texture>, // kept alive for the bind group (None = default)
    /// Base offset of this mesh's vertex-paint block in `vpaint_buf`; 0 = unpainted.
    paint_base: u32,
    /// Set only for [`register_dynamic`](Raster::register_dynamic) slots — meshes whose
    /// geometry is rewritten in place. `None` = an ordinary upload-once mesh.
    dynamic: Option<DynSlot>,
    /// How far from its own origin the mesh reaches ([`mesh_reach`]): the
    /// radius of a sphere about the origin holding every vertex. Infinite for
    /// a mesh whose vertices are rewritten from the CPU (a skinned pose), so
    /// no test ever leaves it out.
    reach: f32,
}

/// The radius of a sphere about a mesh's own origin that holds every one of
/// its vertices. Zero for a mesh with none.
fn mesh_reach(vertices: &[Vertex]) -> f32 {
    vertices.iter().map(|v| glam::Vec3::from(v.pos).length_squared()).fold(0.0, f32::max).sqrt()
}

/// A dynamic mesh slot's capacity + its paired block in the terrain color store.
/// The color block travels with the slot for its whole life (allocated on register,
/// re-used by every `replace_dynamic`, handed back on `free_dynamic`) — that pairing
/// is what keeps remeshing from leaking color memory.
struct DynSlot {
    cap_verts: u32,
    cap_indices: u32,
    /// Base offset in `tpaint_buf`; 0 = this slot carries no per-vertex color.
    tpaint_base: u32,
    /// Always == `cap_verts` when `tpaint_base != 0` (the block is sized to the slot).
    tpaint_cap: u32,
    /// Its range in the shared geometry arena; `None` for a slot with
    /// buffers of its own (the arena off, or a mesh too big for a page).
    arena: Option<ArenaRange>,
    /// For a slot in the arena: the vertices its mesh has, and its indices
    /// counted from its own first vertex. What moving it to another page
    /// takes ([`Raster::maintain_geometry`]): the vertices are copied on the
    /// GPU, but the indices hold the range's first vertex, so they are
    /// written again from here. 4 bytes an index on the CPU, against 32 a
    /// vertex plus 4 an index on the GPU.
    verts: u32,
    indices: Vec<u32>,
}

/// What the raster passes put into their command encoders: draws, the state
/// commands around them, and the CPU time spent getting there.
///
/// Recording a command is not free on the CPU. Each bind group or buffer set
/// in a pass is validated and tracked when the pass ends, so a pass of a
/// thousand terrain chunks, each binding its own objects, paid for three
/// state commands per draw. These numbers say how many a pass really issued,
/// and how many it skipped because the same object was already bound.
///
/// [`Raster::take_encode_stats`] returns the totals since the last call (a
/// frame, for a caller that takes them once a frame);
/// [`Raster::last_pass_encode`] returns the last render pass alone.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EncodeStats {
    /// Render passes recorded.
    pub passes: u32,
    /// Draw calls (`draw_indexed` and `draw`).
    pub draws: u32,
    /// Pipeline sets issued.
    pub pipeline_sets: u32,
    /// Bind group sets issued, every slot.
    pub bind_sets: u32,
    /// Vertex buffer sets issued, every slot.
    pub vertex_sets: u32,
    /// Index buffer sets issued.
    pub index_sets: u32,
    /// State sets left out because the same object was already bound in
    /// that slot of the pass.
    pub skipped: u32,
    /// Queue submits.
    pub submits: u32,
    /// Draw records sorted into buckets (each one hashed by its mesh and
    /// picture), every pass.
    pub bucket_records: u32,
    /// Bytes written into the instance buffer.
    pub instance_bytes: u64,
    /// Milliseconds spent sorting the draws into buckets and uploading their
    /// instances, before a pass is recorded.
    pub bucket_ms: f32,
    /// Milliseconds spent recording render passes.
    pub record_ms: f32,
    /// Milliseconds spent finishing encoders and submitting them.
    pub submit_ms: f32,
    /// The colour pass's draws by the fragment shader they went through
    /// (lean or full) and why each full one was not lean.
    pub shader_paths: floptle_core::profile::ShaderPaths,
}

impl EncodeStats {
    fn add(&mut self, o: &EncodeStats) {
        self.passes += o.passes;
        self.draws += o.draws;
        self.pipeline_sets += o.pipeline_sets;
        self.bind_sets += o.bind_sets;
        self.vertex_sets += o.vertex_sets;
        self.index_sets += o.index_sets;
        self.skipped += o.skipped;
        self.submits += o.submits;
        self.bucket_records += o.bucket_records;
        self.instance_bytes += o.instance_bytes;
        self.bucket_ms += o.bucket_ms;
        self.record_ms += o.record_ms;
        self.submit_ms += o.submit_ms;
        self.shader_paths.add(&o.shader_paths);
    }
}

/// Why a bucket draws through the full shader ([`Raster::bucket_path`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FullWhy {
    Forced,
    Fog,
    Terrain,
    Lit,
    Skinned,
    Prepass,
    Array,
}

impl EncodeStats {
    /// A draw of `instances` through the lean sprite shader.
    fn lean(&mut self, instances: u32) {
        self.shader_paths.lean_draws += 1;
        self.shader_paths.lean_instances += instances;
    }

    /// A draw of `instances` through the full shader, for `why`.
    fn full(&mut self, instances: u32, why: FullWhy) {
        let p = &mut self.shader_paths;
        p.full_draws += 1;
        p.full_instances += instances;
        let r = &mut p.full_because;
        *match why {
            FullWhy::Forced => &mut r.forced,
            FullWhy::Fog => &mut r.fog,
            FullWhy::Terrain => &mut r.terrain,
            FullWhy::Lit => &mut r.lit,
            FullWhy::Skinned => &mut r.skinned,
            FullWhy::Prepass => &mut r.prepass,
            FullWhy::Array => &mut r.array,
        } += 1;
    }
}

/// What one render pass has bound so far, so its draw loops issue only the
/// state that changes.
///
/// Every draw loop in the raster goes through this. A set is skipped when the
/// very same object (compared as a handle, not by contents) is already bound
/// in that slot of this pass: terrain chunks sharing one bind group then bind
/// it once for the run, not once a chunk.
///
/// Skipping is sound under WebGPU's rules, which wgpu follows on every
/// backend: bind groups and vertex/index buffers stay bound for the life of
/// the pass, across pipeline changes, until set again. One is made for each
/// render pass and dropped with it, so nothing carries over between passes.
/// Nothing may bind a pipeline, bind group or buffer on a pass directly
/// while one is in use: it would bind behind the tracker's back, and a later
/// set the tracker thinks redundant would be skipped. Viewport and scissor
/// are not bindings and are set on the pass as before.
/// Which pipeline a plain blended draw goes through.
#[derive(PartialEq)]
enum BlendKind {
    Array,
    Full,
    Unlit,
}

struct Bound<'a> {
    elide: bool,
    pipeline: Option<&'a wgpu::RenderPipeline>,
    groups: [Option<&'a wgpu::BindGroup>; 4],
    vertex: [Option<&'a wgpu::Buffer>; 2],
    index: Option<&'a wgpu::Buffer>,
    n: EncodeStats,
}

impl<'a> Bound<'a> {
    fn new(elide: bool) -> Self {
        Bound { elide, pipeline: None, groups: [None; 4], vertex: [None; 2], index: None, n: EncodeStats { passes: 1, ..Default::default() } }
    }

    fn pipeline(&mut self, rp: &mut wgpu::RenderPass<'_>, p: &'a wgpu::RenderPipeline) {
        if self.elide && self.pipeline == Some(p) {
            self.n.skipped += 1;
            return;
        }
        rp.set_pipeline(p);
        self.pipeline = Some(p);
        self.n.pipeline_sets += 1;
    }

    fn group(&mut self, rp: &mut wgpu::RenderPass<'_>, slot: u32, g: &'a wgpu::BindGroup) {
        let at = &mut self.groups[slot as usize];
        if self.elide && *at == Some(g) {
            self.n.skipped += 1;
            return;
        }
        rp.set_bind_group(slot, g, &[]);
        *at = Some(g);
        self.n.bind_sets += 1;
    }

    /// Bind the whole of `b` to vertex slot `slot`.
    fn vertex(&mut self, rp: &mut wgpu::RenderPass<'_>, slot: u32, b: &'a wgpu::Buffer) {
        let at = &mut self.vertex[slot as usize];
        if self.elide && *at == Some(b) {
            self.n.skipped += 1;
            return;
        }
        rp.set_vertex_buffer(slot, b.slice(..));
        *at = Some(b);
        self.n.vertex_sets += 1;
    }

    /// Bind the whole of `b` as the index buffer (32-bit indices).
    fn index(&mut self, rp: &mut wgpu::RenderPass<'_>, b: &'a wgpu::Buffer) {
        if self.elide && self.index == Some(b) {
            self.n.skipped += 1;
            return;
        }
        rp.set_index_buffer(b.slice(..), wgpu::IndexFormat::Uint32);
        self.index = Some(b);
        self.n.index_sets += 1;
    }

    /// One bucket: `mesh` drawn with `bind` in group 1, instances
    /// `start..start + count` of the instance buffer.
    fn mesh(&mut self, rp: &mut wgpu::RenderPass<'_>, mesh: &'a GpuMesh, bind: &'a wgpu::BindGroup, start: u32, count: u32) {
        self.group(rp, 1, bind);
        self.geometry(rp, mesh, start, count);
    }

    /// [`Self::mesh`] with group 1 left as it is, for a pass that binds no
    /// picture.
    fn geometry(&mut self, rp: &mut wgpu::RenderPass<'_>, mesh: &'a GpuMesh, start: u32, count: u32) {
        self.vertex(rp, 0, &mesh.vbuf);
        self.index(rp, &mesh.ibuf);
        rp.draw_indexed(mesh.first_index..(mesh.first_index + mesh.index_count), 0, start..(start + count));
        self.n.draws += 1;
    }

    /// A non-indexed draw.
    fn draw(&mut self, rp: &mut wgpu::RenderPass<'_>, vertices: std::ops::Range<u32>, instances: std::ops::Range<u32>) {
        rp.draw(vertices, instances);
        self.n.draws += 1;
    }
}

/// Group draw items by key in one pass, preserving first-appearance order
/// (transparent draw order and bucket determinism both ride on it). Every
/// draw-list bucketization must use this: chunk-meshed terrain hands the
/// raster THOUSANDS of unique mesh ids per frame, and any scan-per-key
/// grouping goes quadratic in them.
fn group_by_key<K: Eq + std::hash::Hash + Copy, T: Copy>(
    items: impl Iterator<Item = (K, T)>,
) -> Vec<(K, Vec<T>)> {
    // Fx, not SipHash: the keys are the renderer's own small ids, nothing an
    // outsider chooses, and this runs per instance in every pass. Order comes
    // from `groups`, never the map, so the hasher cannot reorder draws.
    let mut index: rustc_hash::FxHashMap<K, usize> = rustc_hash::FxHashMap::default();
    let mut groups: Vec<(K, Vec<T>)> = Vec::new();
    for (k, v) in items {
        match index.get(&k) {
            Some(&i) => groups[i].1.push(v),
            None => {
                index.insert(k, groups.len());
                groups.push((k, vec![v]));
            }
        }
    }
    groups
}

/// How far back `r` is along the view direction `z`: the key
/// [`runs_back_to_front`] sorts by, biggest first.
///
/// **Without the row's constant term.** It is the same for every draw, so it
/// cannot change the order, and keeping it cost the order its precision:
/// under an orthographic camera spanning `±ORTHO_DEPTH` the clip depth of the
/// play plane is about 0.5, where an `f32` steps in about a thousandth of a
/// world unit, and sorting orders up to five apart came out as one depth.
/// Without it the key is as fine as the camera-relative position it is made
/// from.
fn sort_depth(r: &InstanceRaw, z: [f32; 4]) -> f32 {
    z[0] * r.model[3][0] + z[1] * r.model[3][1] + z[2] * r.model[3][2]
}

/// See-through draws in back-to-front order, as runs of one key.
///
/// `z` is the clip-space depth row of the view's projection (row 2 of
/// view × projection): it grows with distance along the view axis under a
/// perspective and an orthographic camera alike, so it orders a sprite's
/// sorting-layer nudge exactly as the depth test does, and two cards side by
/// side at one depth keep their order. Ties keep their input order. Each run
/// of neighbours sharing a key is one draw.
pub(crate) fn runs_back_to_front<K: PartialEq + Copy>(
    items: impl Iterator<Item = (K, InstanceRaw)>,
    z: [f32; 4],
) -> Vec<(K, Vec<InstanceRaw>)> {
    let depth = |r: &InstanceRaw| sort_depth(r, z);
    let mut items: Vec<(f32, K, InstanceRaw)> = items.map(|(k, r)| (depth(&r), k, r)).collect();
    items.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut runs: Vec<(K, Vec<InstanceRaw>)> = Vec::new();
    for (_, k, r) in items {
        match runs.last_mut() {
            Some((lk, members)) if *lk == k => members.push(r),
            _ => runs.push((k, vec![r])),
        }
    }
    runs
}

/// [`group_by_key`] written straight into the instance list a pass uploads:
/// appends every item to `out`, grouped by key in first-appearance order with
/// members in input order, and returns each group's `(key, start, count)` in
/// `out`.
///
/// Each record is copied once, into its final place. Grouping into a `Vec`
/// per key and then concatenating copied every 208-byte record twice, plus the
/// regrowth of each group's vector, and the passes do this for every instance
/// in the frame: three or four times over, a frame of a built base. Items may
/// be borrowed, so a caller filtering the frame's own list copies nothing
/// until the record lands. Consecutive items with the same key skip the hash
/// lookup, since a model's parts arrive together.
fn bucket_into<K, T, B>(items: impl Iterator<Item = (K, B)>, out: &mut Vec<T>) -> Vec<(K, u32, u32)>
where
    K: Eq + std::hash::Hash + Copy,
    T: Copy,
    B: std::borrow::Borrow<T>,
{
    let mut index: rustc_hash::FxHashMap<K, u32> = rustc_hash::FxHashMap::default();
    let mut keys: Vec<K> = Vec::new();
    let mut counts: Vec<u32> = Vec::new();
    let mut tagged: Vec<(u32, B)> = Vec::with_capacity(items.size_hint().0);
    let mut last: Option<(K, u32)> = None;
    for (k, v) in items {
        let g = match last {
            Some((lk, lg)) if lk == k => lg,
            _ => {
                let g = *index.entry(k).or_insert_with(|| {
                    keys.push(k);
                    counts.push(0);
                    (keys.len() - 1) as u32
                });
                last = Some((k, g));
                g
            }
        };
        counts[g as usize] += 1;
        tagged.push((g, v));
    }
    // Counting sort: each group's first slot, then every item's place.
    let base = out.len() as u32;
    let mut next: Vec<u32> = Vec::with_capacity(counts.len());
    let mut at = 0u32;
    for &c in &counts {
        next.push(at);
        at += c;
    }
    let groups: Vec<(K, u32, u32)> =
        keys.iter().zip(next.iter().zip(&counts)).map(|(&k, (&s, &c))| (k, base + s, c)).collect();
    let mut order = vec![0u32; tagged.len()];
    for (i, (g, _)) in tagged.iter().enumerate() {
        let slot = &mut next[*g as usize];
        order[*slot as usize] = i as u32;
        *slot += 1;
    }
    out.extend(order.iter().map(|&i| *tagged[i as usize].1.borrow()));
    groups
}

/// The capacity a dynamic slot gets for a mesh of `n` elements: 1.5× headroom, floored
/// at 1024 and rounded to a power of two. The rounding matters as much as the headroom:
/// the free-lists are keyed by exact capacity, so collapsing thousands of chunk sizes
/// onto a handful of size classes is what makes slot re-use actually hit.
/// How many times too big a dynamic slot is before it is made smaller
/// ([`Raster::replace_dynamic`]).
const SLOT_SHRINK: u32 = 4;

/// A dynamic slot's size while it holds nothing.
const EMPTY_SLOT_CAP: u32 = 4;

/// Bytes of slot geometry [`Raster::maintain_geometry`] moves in one call,
/// at most (it finishes the slot it is on): a few milliseconds of copying
/// spread over frames rather than a page's worth in one.
const ARENA_MOVE_BUDGET: u64 = 4 << 20;

/// What the shared geometry arena holds ([`Raster::geometry_arena_stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GeometryArenaStats {
    /// Pages in use.
    pub pages: usize,
    /// Bytes the pages hold on the GPU.
    pub bytes: u64,
    /// Bytes the slots' ranges take up in them.
    pub live: u64,
    /// Bytes written into the pages so far: slot writes, the copies a page
    /// makes when it grows, and slots moved in.
    pub written: u64,
    /// Bytes of slots moved out of emptying pages so far.
    pub moved: u64,
    /// Pages and growths the GPU refused for want of video memory so far:
    /// the slots that asked keep buffers of their own instead.
    pub refused: u64,
}

fn slot_cap(n: u32) -> u32 {
    n.saturating_mul(3).div_ceil(2).max(1024).next_power_of_two()
}

pub struct Raster {
    pipeline: LazyPipeline,
    /// Same as `pipeline` but alpha-blended with depth-write off, for instances whose
    /// material opacity is < 1. Drawn after the opaque pass so they composite over the
    /// solid scene.
    transparent_pipeline: LazyPipeline,
    /// Silhouette-mask pipeline (solid 1.0, no depth/cull) for selection outlines.
    mask_pipeline: wgpu::RenderPipeline,
    /// Depth-only prepass pipeline (see [`depth_prepass`](Self::depth_prepass)).
    prepass_pipeline: wgpu::RenderPipeline,
    /// The same four pipelines through the `vs_skin` entry point, which deforms
    /// the vertex by its bone palette before the shared shading tail.
    /// Four rather than one because the prepass must agree with
    /// the color pass about where a skinned vertex ended up, or the character
    /// depth-fails against its own prepass — and the outline must hug the POSE,
    /// which was the whole reason the CPU path needed per-entity vertex buffers.
    skin_pipeline: LazyPipeline,
    skin_transparent_pipeline: LazyPipeline,
    skin_mask_pipeline: wgpu::RenderPipeline,
    skin_prepass_pipeline: wgpu::RenderPipeline,
    /// The colour pass for opaque buckets the depth prepass drew, when it
    /// did: depth tested EQUAL and not written, and `fs` built with
    /// `primed_depth` = 1 so it makes none of the coverage cuts the prepass
    /// already made. With no discard left the GPU tests depth before
    /// shading, so each visible pixel of a stack of cut-out cards is shaded
    /// once, however many cards lie behind it. Positions are `@invariant`,
    /// so a fragment meets its own prepass depth exactly.
    primed_pipeline: LazyPipeline,
    skin_primed_pipeline: LazyPipeline,
    /// `pipeline` and `transparent_pipeline` through `fs_unlit`: what a
    /// bucket whose every instance is unlit, and none of them terrain, draws
    /// with ([`lean_blocker`]). The same picture as `fs`'s unlit return. What
    /// it saves is the lit path's register budget, which a GPU sets for the
    /// whole shader whatever branch a pixel takes: on an integrated GPU a
    /// flat sprite drawn through `fs` ran a few lanes at a time.
    unlit_pipeline: wgpu::RenderPipeline,
    unlit_transparent_pipeline: wgpu::RenderPipeline,
    /// Whether this frame has fog or air over its surfaces
    /// ([`Self::set_surface_fog`]); the unlit pipelines draw only without.
    surface_fog: bool,
    /// Whether the lean builds may be used at all ([`Self::set_lean_shaders`]):
    /// off, everything draws through the full shaders, for comparing the two.
    lean_shaders: bool,
    /// The prepass's own sampleable depth targets, one per target SIZE, and
    /// which of them the last prepass wrote.
    ///
    /// A cache and not a single slot, because a frame runs the prepass more than
    /// once at more than one size: the window surface, a docked Game panel sized
    /// to its tab, a camera's render target. A single slot keyed on "is the size
    /// different" would find it different every TIME and reallocate a full-frame
    /// depth texture twice a frame, forever — which is not a cache miss, it is a
    /// leak with extra steps.
    prepass: Vec<PrepassSlot>,
    /// Monotonic counter, doubling as the token source and the LRU clock.
    prepass_seq: u64,
    /// Index into `prepass` of the target the last [`depth_prepass_with`]
    /// (Self::depth_prepass_with) wrote, so `prepass_view` answers about that
    /// one rather than about whichever happened to be created last.
    prepass_active: Option<usize>,
    /// The module the core pipelines were built from, kept for the ones that
    /// wait for first use ([`Self::surface_pipelines`]).
    core_module: wgpu::ShaderModule,
    /// The see-through depth pass's pipelines (plain, skinned), built the
    /// first time [`Self::surface_depth_pass`] draws: a project whose screen
    /// shaders never read `sceneSurfaceDepth` builds none of them.
    surface_pipelines: std::sync::OnceLock<(wgpu::RenderPipeline, wgpu::RenderPipeline)>,
    /// The same for buckets bound to a texture-array set.
    surface_array_pipeline: std::sync::OnceLock<wgpu::RenderPipeline>,
    /// That pass's depth targets, one per target size, as [`Self::prepass`]
    /// keeps its own; empty until the pass first has something to draw.
    surface: Vec<PrepassSlot>,
    /// The target the last see-through depth pass wrote, if it drew anything.
    surface_active: Option<usize>,
    /// How many see-through depth targets were ever allocated, and how many
    /// times the pass drew (for tests and the "costs nothing unused" promise).
    surface_targets_made: u64,
    surface_passes: u64,
    /// The depth prepass copied its result over the frame's depth buffer, and
    /// the next colour pass has not run yet: that pass keeps the depth it
    /// finds (`LoadOp::Load`) even when it clears the colour, so early-z kills
    /// every hidden fragment. Taken by that one pass, so a later view drawn
    /// without a prepass clears as it always did.
    depth_primed: bool,
    /// Whether the last colour pass kept a primed depth buffer (for tests).
    last_pass_kept_primed_depth: bool,
    /// How many opaque buckets the last colour pass drew depth-Equal.
    last_pass_equal_buckets: usize,
    /// How many of those were meshed-terrain buckets ([`is_terrain`]).
    last_pass_equal_terrain_buckets: usize,
    /// Draw prepass-covered opaque buckets with [`Self::primed_pipeline`]
    /// when the depth was primed (on). Off draws them as before, testing
    /// LessEqual and cutting their own coverage: for tests to compare.
    use_primed_pipeline: bool,
    /// Physical diffuse light on Classic's scale; see
    /// [`Raster::set_physical_light_matched`].
    physical_light_matched: bool,
    /// Keep a primed depth buffer in the colour pass (on). Off clears it, as
    /// before: the same picture, every hidden layer shaded.
    keep_primed_depth: bool,
    globals_bind: wgpu::BindGroup,
    /// The same, with the 1×1 stand-in where the sun map goes: for the pass
    /// that draws the sun map.
    globals_bind_sunpass: wgpu::BindGroup,
    /// The near cascade's pass's own globals (its view from the sun) and the
    /// stand-in group over them, so both cascades record into one submit.
    sun_near_globals_buf: wgpu::Buffer,
    globals_bind_sunpass_near: wgpu::BindGroup,
    _sun_map: wgpu::Texture,
    sun_map_view: wgpu::TextureView,
    /// The sun map's edge in texels.
    sun_map_size: u32,
    /// Whether the sun map's texture is two maps wide, the far map on the
    /// left and the near cascade on the right
    /// ([`set_sun_map_layout`](Raster::set_sun_map_layout)).
    sun_map_wide: bool,
    _sun_stub: wgpu::Texture,
    sun_stub_view: wgpu::TextureView,
    sun_samp: wgpu::Sampler,
    globals_buf: wgpu::Buffer,
    /// The vertex-paint block store: every painted mesh's RGBA8 colors, packed back
    /// to back, indexed in `vs` as `vpaint[paint_base + vertex_index]`. Index 0 is a
    /// reserved dummy — `paint_base == 0` means "unpainted".
    vpaint_buf: wgpu::Buffer,
    /// CPU mirror of `vpaint_buf`, kept so blocks can be appended (and the buffer
    /// re-created when it outgrows its capacity) without a readback.
    vpaint_cpu: Vec<u32>,
    /// How many times a mesh has been rewritten in place (`rewrite_mesh`).
    mesh_rewrites: u64,
    /// The TERRAIN color store: chunk-mesh per-vertex colors, read in `vs` exactly like
    /// `vpaint` but through its own base offset. Separate from `vpaint` for two reasons,
    /// both learned rather than guessed:
    ///   1. `vpaint` is bump-allocated and never freed (its blocks are owned by meshes
    ///      and nodes for the scene's life). Remeshing churns blocks every sculpt dab,
    ///      so terrain in that store would leak without bound.
    ///   2. `vpaint` bases are packed into `params.z` beside the unlit bit, a budget of
    ///      ~8.3M vertices *shared with the user's painting*. A large LOD'd terrain would
    ///      quietly eat it and make the brush fail. Terrain bases live in `n0.w` — a lane
    ///      that was pure padding — with a full 2^24 range of their own.
    ///
    /// Index 0 is a reserved dummy, so base == 0 means "no terrain color" as with vpaint.
    tpaint_buf: wgpu::Buffer,
    /// High-water mark of `tpaint_buf`, in u32s. No CPU mirror: colors are regenerated
    /// by the mesher, never read back, and growth copies buffer-to-buffer on the GPU.
    tpaint_len: u32,
    /// Freed terrain-color blocks by exact capacity → their bases, for re-use.
    tpaint_free: HashMap<u32, Vec<u32>>,
    /// Freed dynamic mesh slots (indices into `meshes`), re-used by `register_dynamic`.
    dyn_free: Vec<u32>,
    /// GPU skinning. Per-vertex joint slots and weights for every
    /// registered skinned part, packed back to back and read as
    /// `skin_joints[skin_base + vertex_index]`. Bump-allocated like `vpaint` and
    /// never freed: a skin belongs to its mesh for the scene's life.
    skin_joints_buf: wgpu::Buffer,
    skin_weights_buf: wgpu::Buffer,
    /// Length of both stores in VERTICES (they are parallel), including the
    /// reserved slot 0 that makes `skin_base == 0` mean "not skinned".
    skin_attr_len: u32,
    /// This frame's bone palettes: for each skinned draw, its fallback matrix
    /// followed by one `nodeWorld · inverseBind` per palette slot. Rebuilt every
    /// frame from scratch — a pose is a frame's worth of data, not an asset's.
    skin_palette_buf: wgpu::Buffer,
    /// CPU staging for `skin_palette_buf`, uploaded once per frame at the start of
    /// the first pass that draws.
    skin_palette_cpu: Vec<[[f32; 4]; 4]>,
    /// One entry per skinned draw this frame: `(skin_base, palette_base, 0, 0)`.
    /// The instance's `n0.w` indexes it — one instance lane instead of two,
    /// because there was no second lane to spend.
    skin_meta_buf: wgpu::Buffer,
    skin_meta_cpu: Vec<[u32; 4]>,
    /// Whether `skin_palette_cpu` still needs uploading this frame. A frame draws
    /// into several passes (prepass, color, mask, render targets) and the palette
    /// must reach the GPU before the first of them, exactly once.
    skin_palette_dirty: bool,
    /// The terrain texture palette (a `TERRAIN_SLOTS`-layer array), bound to group(0) so
    /// meshed terrain can triplanar-splat it exactly like the raymarched terrain did. Its
    /// own copy (not shared with the raymarch's) keeps the two passes decoupled; the editor
    /// uploads the same layers to both. `terrain_pal_view` is kept for bind-group rebuilds.
    terrain_pal_view: wgpu::TextureView,
    _terrain_pal: wgpu::Texture,
    /// REPEAT samplers (linear + nearest) for the palette — triplanar tiles across the
    /// surface, and pixel-art slots pick nearest via the `terrain_mask` bitmask.
    terrain_samp: wgpu::Sampler,
    terrain_samp_nearest: wgpu::Sampler,
    /// The terrain slot store (binding 14); the raymarch is handed the same
    /// buffer ([`Self::terrain_slots_buffer`]).
    terrain_slots: wgpu::Buffer,
    /// Fine paint (binding 15) and its CPU copy ([`Self::fine_paint`]).
    fine_buf: wgpu::Buffer,
    fine: crate::fine_paint::FineMirror,
    /// Per-slot nearest bitmask, carried into every frame's `Globals.terrain_mask.x`.
    terrain_nearest_mask: u32,
    tex_layout: wgpu::BindGroupLayout,
    /// The 2D lighting pass — its own pipelines and G-buffer. Idle in a scene
    /// with nothing flat in it.
    light2d: crate::light2d::Light2d,
    /// The palette (posterize) pass. It lives next to the 2D light because it
    /// has to run immediately before it — that ordering is the whole feature,
    /// and a caller that has one to hand has the other.
    palette: crate::palette::Palette,
    /// Fallback group(2) for callers without a raymarch pass: zeroed field
    /// globals (no volumes/blobs, shadows + AO off) → the field branches skip.
    empty_field_bind: wgpu::BindGroup,
    /// One sampler per distinct [`TexSampling`], built on demand and reused (textures
    /// pick theirs by filter/wrap; samplers are cheap to share).
    samplers: HashMap<TexSampling, wgpu::Sampler>,
    /// How many samples a mipmapped picture's sampler may take along a
    /// footprint seen at an angle ([`Self::set_anisotropy`]): 1 is plain
    /// trilinear.
    anisotropy: u16,
    default_tex: wgpu::Texture,
    /// [`Self::white_texture`]'s handle, registered on first ask. One per
    /// renderer: every "draw this untextured" in the frame is the same 1×1
    /// image, and re-registering it per draw would grow `textures` without
    /// bound.
    white_tex: Option<TexId>,
    /// The neutral surface-map defaults: a 1×1 `(0.5, 0.5, 1)` flat normal, and
    /// one plain sampler for it and for `default_tex` when they stand in for a
    /// map nobody set. See [`SURFACE_SLOTS`].
    flat_normal_view: wgpu::TextureView,
    _flat_normal_tex: wgpu::Texture,
    neutral_samp: wgpu::Sampler,
    /// This frame's surface EXTRAS: two `vec4`s per distinct material, indexed
    /// by the instance's `normal_mat[1].w >> 1`.
    ///
    ///   `[i*2 + 0]` = roughness, metallic, normal strength, occlusion strength
    ///   `[i*2 + 1]` = flag bits, retro jitter, 0, 0
    ///
    /// Entry 0 is a RESERVED neutral: index 0 means "this instance sets none of
    /// this", exactly like `paint_base == 0` means unpainted, so the shader's
    /// clamped read always lands on something harmless.
    mat_ext_buf: wgpu::Buffer,
    mat_ext_cpu: Vec<[f32; 4]>,
    mat_ext_cap: u32,
    mat_ext_index: HashMap<[u32; EXT_LANES * 4], u32>,
    /// Slot tables ([`Raster::push_slot_table`]) by the bits of all their
    /// lanes: a table is several entries in a row, so it is shared whole or
    /// not at all, apart from the one-entry index above.
    slot_tables: HashMap<Vec<u32>, u32>,
    /// Texture arrays for merged models whose slots wear different pictures
    /// (`texture_pool`).
    pools: texture_pool::Pools,
    mat_ext_dirty: bool,
    /// The project's retro artefacts, folded into every pushed material.
    /// See [`Raster::set_retro_defaults`].
    retro_defaults: floptle_core::Retro,
    /// See [`Raster::set_refraction_default`].
    refraction_default: floptle_core::Refraction,
    /// Combined surface sets built by [`Raster::material_set`], keyed by the five
    /// [`TexId`]s they bind (`u32::MAX` = "use the neutral default"). Cached
    /// because a material asks for its set every frame and a fresh bind group
    /// per frame per material would be a leak with a slow fuse.
    mat_sets: HashMap<[u32; SURFACE_SLOTS], TexId>,
    instance_buf: wgpu::Buffer,
    instance_cap: u32,
    /// Bumped whenever the start of `instance_buf` is written or the buffer
    /// is made again, so a [`ViewPlan`] can tell it is no longer there.
    instances_gen: u64,
    /// The shared vertex and index buffers coloured dynamic slots take their
    /// ranges from ([`geom_arena`]), so a run of terrain chunks binds them once.
    arena: GeomArena,
    /// Bytes [`Raster::maintain_geometry`] moves a call, at most
    /// ([`ARENA_MOVE_BUDGET`] unless a test sets less).
    move_budget: u64,
    /// The arena's change count ([`GeomArena::changes`]) when compaction last
    /// found nothing to move.
    compact_idle: Option<u64>,
    /// Put new coloured dynamic slots in the arena (the default). Off gives
    /// each its own buffers, as before: a debug switch for tests that compare
    /// the two.
    use_arena: bool,
    /// One-element buffers a freed arena slot points at, so it holds no
    /// page alive.
    empty_geom: Option<(wgpu::Buffer, wgpu::Buffer)>,
    meshes: Vec<RegisteredMesh>,
    /// The last sun shadow map's opaque instances: how many it drew, and how
    /// many it was given ([`sun_map_draws`](Raster::sun_map_draws)).
    sun_map_casts: (usize, usize),
    /// The same for the near cascade's pass, (0, 0) when it did not run.
    sun_near_casts: (usize, usize),
    /// Leave out of the sun map what lies outside its box (the default).
    sun_map_cull: bool,
    /// What the opaque pass draws in place of the shading.
    debug_view: DebugView,
    /// Skip a state set in a pass when the same object is already bound
    /// there (the default; see [`Bound`]). Off is a debug switch for a test
    /// that compares the two pictures.
    elide_state: bool,
    /// What the passes encoded since the last [`Raster::take_encode_stats`].
    encode_frame: EncodeStats,
    /// What the last render pass encoded.
    encode_last: EncodeStats,
    /// The group(1) bind of the default white picture under the default
    /// sampling: what every mesh without a picture of its own binds. One
    /// shared bind, made on first use, so a run of terrain chunks binds it
    /// once rather than once a chunk.
    default_surface_bind: Option<wgpu::BindGroup>,
    /// Every model picture on the GPU, by its pixels, so a picture is put
    /// there once however many meshes wear it. Models often embed one picture
    /// per file and one material per part: a ragdoll of eleven parts, each
    /// its own file carrying the same 4096×4096 skin, was eleven copies of
    /// 64 MB. Kept as long as the meshes are, which is the session.
    mesh_textures: HashMap<u64, wgpu::Texture>,
    /// Texture quality: how many top mip levels a mipmapped picture loses
    /// on its way to the GPU (0 = all of it; see [`Self::set_texture_quality`]).
    texture_drop: u32,
    /// 2D lighting quality: 0 High, 1 Medium, 2 Low (see
    /// [`Self::set_light2d_quality`]).
    light2d_quality: u32,
    /// Material textures registered through [`Raster::register_texture_shared`],
    /// by their pixels and sampling. A kit of models pointing at one texture
    /// library binds each map once, not once per model.
    shared_textures: HashMap<(u64, TexSampling), TexId>,
    /// The size a texture says it is when that is not the size of its
    /// pixels, by texture index: a vector picture is drawn from pixels at
    /// whatever scale it is on screen, but a sprite measures it at the size
    /// it was authored ([`Self::set_texture_logical_size`]).
    logical_sizes: HashMap<u32, [u32; 2]>,
    /// Standalone material textures (decoupled from meshes), bound per-instance so
    /// a Material can re-texture any shape. Indexed by [`TexId`].
    textures: Vec<TexBind>,
    /// Compiled `.flsl` fragment pipelines, indexed by [`FlslShaderId`].
    flsl_shaders: Vec<FlslShader>,
    /// This frame's host will capture the scene and call
    /// [`Raster::draw_flsl_scene_readers`], so the main pass leaves the
    /// shaders that read `sceneColor` to it. See [`Raster::defer_scene_readers`].
    scene_readers_deferred: bool,
    /// The next main pass leaves its blended surfaces to
    /// [`Raster::draw_scene_blended`] — see [`Raster::defer_blended`].
    blended_deferred: bool,
    /// Live material bindings (group(3) params + textures), indexed by [`FlslBindingId`].
    flsl_bindings: Vec<FlslBinding>,
    /// The group-0/1/2 layouts, kept so flsl pipelines can be built later.
    globals_layout: wgpu::BindGroupLayout,
    field_layout: wgpu::BindGroupLayout,
    /// The scene's spliced Field Shape code `(field functions, support)` —
    /// every module built here includes it so meshes receive shape shadows/AO.
    custom_field: Option<(String, String)>,
    /// The pipelines a merged model whose slots wear pooled pictures draws
    /// with ([`Self::array_passes`]): made the first time one is drawn, so a
    /// project that never merges such a model never compiles them, and made
    /// again after the field shader changes.
    array_passes: std::sync::Arc<std::sync::OnceLock<ArrayPasses>>,
    /// A worker is building `array_passes` ([`Self::prewarm_arrays`]).
    array_building: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// What the last draw that needed `array_passes` waited for them, ms,
    /// not yet taken ([`Self::take_array_compile_ms`]).
    array_wait_ms: std::cell::Cell<f32>,
    /// Bumped whenever `custom_field` changes, so a shader built on another
    /// thread against the old field is not installed.
    field_rev: u64,
    /// Material-shader pipelines built so far, on any thread.
    flsl_built: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Whether a colour store the GPU could not grow has been said (once).
    tpaint_refused_said: bool,
}

/// The WGSL every raster-pass module starts from: the pass shader + the shared
/// distance-field module. Public so the editor can naga-validate a generated
/// `.flsl` chunk against the real seam before asking for a pipeline.
pub fn pass_prelude() -> &'static str {
    concat!(include_str!("raster.wgsl"), "\n", include_str!("field.wgsl"), "\n", include_str!("hex_tile.wgsl"))
}

/// Replace a marker-delimited stub block (inclusive of both marker lines) with
/// generated code — the Field Shape splice (proposal §7). Missing markers
/// return the source untouched.
pub(crate) fn splice_block(src: &str, begin: &str, end: &str, replacement: &str) -> String {
    let (Some(b), Some(e)) = (src.find(begin), src.find(end)) else {
        return src.to_string();
    };
    let e_end = src[e..].find('\n').map(|i| e + i + 1).unwrap_or(src.len());
    format!("{}{}\n{}", &src[..b], replacement, &src[e_end..])
}

/// The raster module built over texture ARRAYS (`raster_arrays.wgsl` spliced
/// over raster.wgsl's 2D group(1) block), with the same Field Shape code as
/// [`raster_custom_source`]: what a merged model whose slots wear pooled
/// pictures draws with.
pub fn array_source(code: Option<(&str, &str)>) -> String {
    splice_block(&raster_custom_source(code), "//[group1-begin]", "//[group1-end]", include_str!("raster_arrays.wgsl").trim_end())
}

/// Build the array family from `source` over the given group(0), array
/// group(1) and group(2) layouts. A free function, so a worker can run it.
fn build_array_passes(
    target: (&wgpu::Device, wgpu::TextureFormat, Option<&wgpu::PipelineCache>, bool),
    source: &str,
    (globals, arrays, field): (&wgpu::BindGroupLayout, &wgpu::BindGroupLayout, &wgpu::BindGroupLayout),
    builds: PipelineBuilds,
) -> ArrayPasses {
    let module = target.0.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("raster-arrays"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let (pipeline, transparent, _mask, prepass, primed) =
        Raster::build_pass_pipelines(target, &module, globals, arrays, field, "vs", "-array", builds);
    ArrayPasses { pipeline, primed, transparent, prepass }
}

/// The four pipelines of the array build: opaque, primed opaque, blended and
/// depth (prepass and sun map). No skinned ones: a rigged model never merges.
/// The three that carry the lit surface shader are built on first draw where
/// the device defers pipelines ([`Gpu::defers_pipelines`]).
struct ArrayPasses {
    pipeline: LazyPipeline,
    primed: LazyPipeline,
    transparent: LazyPipeline,
    prepass: wgpu::RenderPipeline,
}

/// The raster module's source with Field Shape distance code spliced into its
/// field.wgsl half: `(field_code, support)`. `None` = the baseline prelude.
pub fn raster_custom_source(code: Option<(&str, &str)>) -> String {
    match code {
        None => pass_prelude().to_string(),
        Some((field, support)) => {
            let s = splice_block(
                pass_prelude(),
                "//[flsl-field-custom-begin]",
                "//[flsl-field-custom-end]",
                field,
            );
            format!("{s}\n{support}")
        }
    }
}

/// A registered material texture: its bind group + the texture kept alive for it.
/// The view + sampling ride along so flsl material bind groups (group(3)) can
/// re-bind the same image with its own sampler.
struct TexBind {
    bind: wgpu::BindGroup,
    view: wgpu::TextureView,
    /// The same pixels, read without the sRGB decode.
    ///
    /// A base-colour image is a picture and belongs in sRGB. A normal, roughness
    /// or occlusion map is numbers stored in an image, and the display transform
    /// changes every one of them: 0.5 becomes 0.216, so the flat normal
    /// (128,128,255) decodes to a surface tilted 39°. One upload, two views —
    /// `view_formats` on the texture makes the second reading legal — so a
    /// texture serves as either without being registered twice.
    linear_view: wgpu::TextureView,
    sampling: TexSampling,
    _texture: wgpu::Texture,
    /// Bumped when the pixels are written in place, so a copy made from them
    /// (the UI's mip chain) knows it is stale.
    revision: std::cell::Cell<u32>,
}

/// A handle to a material texture registered with [`Raster::register_texture`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexId(pub u32);

/// A compiled `.flsl` fragment shader registered with
/// [`Raster::register_flsl_shader`]: one pipeline (opaque- or blended-phase)
/// whose module is `raster.wgsl + field.wgsl + the generated chunk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlslShaderId(pub u32);

/// A material's live binding of one flsl shader: its group(3) params UBO +
/// texture slots. Created per material instance by the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlslBindingId(pub u32);

/// How a Fragment-stage `.flsl` shader composites (mirror of the shader IR's
/// blend declaration — kept local so floptle-render stays decoupled).
/// One cached depth-prepass target: the size it serves, the texture, and the
/// bookkeeping that lets a caller notice it changed.
struct PrepassSlot {
    size: wgpu::Extent3d,
    tex: wgpu::Texture,
    view: wgpu::TextureView,
    /// Identifies this allocation. Handed out by `prepass_token` so a caller can
    /// tell "same texture as last frame" from "a different one" — wgpu offers no
    /// way to compare two texture views.
    token: u64,
    /// When it was last claimed, for the LRU eviction.
    used: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlslBlend {
    Opaque,
    Alpha,
    Additive,
}

struct FlslShader {
    pipeline: wgpu::RenderPipeline,
    /// `pipeline` without the scene's fog and air (`surface_fog_on` 0), for
    /// a frame with neither ([`Raster::set_surface_fog`]): built the first
    /// time such a frame draws the shader. Small beside `pipeline`, which
    /// carries the fog march and the atmosphere whether a frame has them or
    /// not: a full-screen sky shader drawn through that spilled on an
    /// integrated GPU.
    fogless_pipeline: std::sync::OnceLock<wgpu::RenderPipeline>,
    /// The same shader on GPU-skinned parts: `vs_skin` (or `vs_flsl_skin`)
    /// in front of the same fragment stage.
    skin_pipeline: std::sync::OnceLock<wgpu::RenderPipeline>,
    /// Depth-only pipelines (plain, skinned) for a shader with `output
    /// offset`. The depth prepass and the sun shadow map draw its surfaces
    /// where they have MOVED to; the built-in depth pipelines would draw them
    /// where they were, and the colour pass would then be depth-rejected
    /// behind its own unmoved silhouette. `None` for a shader that moves
    /// nothing, which the built-in ones draw correctly.
    displaced_depth: Option<(wgpu::RenderPipeline, std::sync::OnceLock<Option<wgpu::RenderPipeline>>)>,
    /// The same two for the see-through depth pass
    /// ([`Raster::surface_depth_pass`]), each built the first time that pass
    /// draws the shader: a project whose screen shaders never read
    /// `sceneSurfaceDepth` builds neither.
    displaced_surface: [std::sync::OnceLock<Option<wgpu::RenderPipeline>>; 2],
    group3_layout: wgpu::BindGroupLayout,
    tex_slots: usize,
    /// Opaque-phase shaders draw with the opaque bucket (depth write on);
    /// blended ones draw after the transparent bucket (no depth write).
    opaque: bool,
    /// The generated chunk + blend, kept so a Field Shape splice can rebuild
    /// this pipeline against the new field module.
    chunk: String,
    blend: FlslBlend,
    /// The chunk calls `flsl_surface_gap`, so it needs the opaque depth prepass
    /// to have run this frame. Recorded at compile time rather than asked of the
    /// source later: this is the one place that knows what the chunk contains.
    reads_scene_depth: bool,
    /// The chunk calls `flsl_frag_scene_color`: it shows the scene behind it,
    /// so it is drawn after that scene is captured, as glass is.
    reads_scene_color: bool,
    /// How to build the variants that wait for first use.
    recipe: FlslRecipe,
}

/// Everything building a material shader needs from the raster pass, owned,
/// so the build — the slow part of a material's first use, over a second of
/// driver time for a large shader — can run on a worker thread while the pass
/// keeps drawing. Made by [`Raster::flsl_builder`]; its result goes back
/// through [`Raster::install_flsl_shader`].
#[derive(Clone)]
pub struct FlslBuilder {
    device: wgpu::Device,
    cache: Option<wgpu::PipelineCache>,
    scene_format: wgpu::TextureFormat,
    globals_layout: wgpu::BindGroupLayout,
    tex_layout: wgpu::BindGroupLayout,
    field_layout: wgpu::BindGroupLayout,
    custom_field: Option<(String, String)>,
    field_rev: u64,
    built: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// A material shader built by [`FlslBuilder::build`], waiting to be installed.
pub struct BuiltFlsl {
    shader: FlslShader,
    field_rev: u64,
}

impl BuiltFlsl {
    /// Build the variant a frame with neither fog nor air draws with, now,
    /// on this thread: what a warm worker does, so a shader it warmed for a
    /// scene without fog is not built again on the frame that first draws
    /// it. Small beside the main pipeline. Safe to call on any thread.
    pub fn prepare_fogless(&self) {
        let _ = self.shader.fogless_pipeline();
    }
}

/// How a shader's pipelines are made, kept with the shader so a variant
/// nothing has drawn with yet is built the first time something does. Most
/// material shaders never touch a skinned mesh, and the skinned variant cost
/// as much to build as the one that draws.
struct FlslRecipe {
    device: wgpu::Device,
    cache: Option<wgpu::PipelineCache>,
    module: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    depth_layout: Option<wgpu::PipelineLayout>,
    scene_format: wgpu::TextureFormat,
    blend: FlslBlend,
    opaque: bool,
    vs_plain: &'static str,
    vs_skinned: &'static str,
    built: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl FlslRecipe {
    fn color(&self, vs_entry: &str) -> wgpu::RenderPipeline {
        self.color_fog(vs_entry, true)
    }

    /// [`Self::color`] with the scene's fog and air compiled in (`fog`), or
    /// out, for a frame with neither (`surface_fog_on`).
    fn color_fog(&self, vs_entry: &str, fog: bool) -> wgpu::RenderPipeline {
        self.built.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let opaque = self.opaque;
        self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("raster-flsl"),
            layout: Some(&self.layout),
            vertex: wgpu::VertexState {
                module: &self.module,
                entry_point: Some(vs_entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: Gpu::DEPTH_FORMAT,
                depth_write_enabled: Some(opaque),
                depth_compare: Some(if opaque {
                    wgpu::CompareFunction::LessEqual
                } else {
                    wgpu::CompareFunction::Less
                }),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &self.module,
                entry_point: Some("fs_flsl"),
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: if fog { &[] } else { &[("surface_fog_on", 0.0)] },
                    ..Default::default()
                },
                targets: &[Some(wgpu::ColorTargetState {
                    format: self.scene_format,
                    blend: match self.blend {
                        FlslBlend::Opaque => None,
                        FlslBlend::Alpha => Some(wgpu::BlendState::ALPHA_BLENDING),
                        FlslBlend::Additive => Some(wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::One,
                                operation: wgpu::BlendOperation::Add,
                            },
                            alpha: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::One,
                                operation: wgpu::BlendOperation::Add,
                            },
                        }),
                    },
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: self.cache.as_ref(),
        })
    }

    /// The depth-only pipeline for a shader that moves its vertices. Only
    /// called on a recipe that has a depth layout.
    fn depth(&self, vs_entry: &str) -> Option<wgpu::RenderPipeline> {
        self.depth_with(vs_entry, "fs_depth")
    }

    /// [`Self::depth`] through fragment entry `fs_entry`: `fs_depth` for the
    /// solid scene, `fs_surface_depth` for the see-through one.
    fn depth_with(&self, vs_entry: &str, fs_entry: &str) -> Option<wgpu::RenderPipeline> {
        let layout = self.depth_layout.as_ref()?;
        self.built.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("raster-flsl-depth"),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: &self.module,
                entry_point: Some(vs_entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: Gpu::DEPTH_FORMAT,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &self.module,
                entry_point: Some(fs_entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[],
            }),
            multiview_mask: None,
            cache: self.cache.as_ref(),
        }))
    }
}

impl FlslShader {
    /// The shader in a frame with no fog and no air, built the first time
    /// one draws it.
    fn fogless_pipeline(&self) -> &wgpu::RenderPipeline {
        self.fogless_pipeline.get_or_init(|| self.recipe.color_fog(self.recipe.vs_plain, false))
    }

    /// The shader on GPU-skinned parts, built the first time one draws.
    fn skin_pipeline(&self) -> &wgpu::RenderPipeline {
        self.skin_pipeline.get_or_init(|| self.recipe.color(self.recipe.vs_skinned))
    }

    /// The depth-only pipelines (plain, skinned) of a shader that moves its
    /// vertices; the skinned one built the first time a skinned part needs it.
    fn displaced_depth(&self, skinned: bool) -> Option<&wgpu::RenderPipeline> {
        let (plain, skin) = self.displaced_depth.as_ref()?;
        if !skinned {
            return Some(plain);
        }
        skin.get_or_init(|| self.recipe.depth(self.recipe.vs_skinned)).as_ref()
    }

    /// The see-through depth pipelines (plain, skinned) of a shader that
    /// moves its vertices, each built the first time it is asked for.
    fn displaced_surface(&self, skinned: bool) -> Option<&wgpu::RenderPipeline> {
        let vs = if skinned { self.recipe.vs_skinned } else { "vs_flsl" };
        self.displaced_surface[usize::from(skinned)].get_or_init(|| self.recipe.depth_with(vs, "fs_surface_depth")).as_ref()
    }
}

impl FlslBuilder {
    /// Build a shader's module and the pipeline it draws with. Variants for
    /// skinned parts wait until one draws. Safe to call on any thread.
    pub fn build(&self, chunk: &str, tex_slots: usize, blend: FlslBlend) -> BuiltFlsl {
        let device = &self.device;
        // The base includes any spliced Field Shape code (support arrives once,
        // inside `chunk`), so custom-material meshes see shape shadows/AO too.
        let base = match &self.custom_field {
            Some((field, _)) => splice_block(
                pass_prelude(),
                "//[flsl-field-custom-begin]",
                "//[flsl-field-custom-end]",
                field,
            ),
            None => pass_prelude().to_string(),
        };
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("raster-flsl"),
            source: wgpu::ShaderSource::Wgsl(format!("{base}\n{chunk}").into()),
        });

        // Group 3: the shader's param UBO + its declared texture slots. The
        // params are vertex-visible too: `output offset` reads its uniforms
        // per vertex.
        let mut entries = vec![wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }];
        // A shader that moves its vertices may read its textures there too (a
        // height map); the others keep them to the fragment stage.
        let tex_stages = if chunk.contains("fn vs_flsl(") {
            wgpu::ShaderStages::VERTEX_FRAGMENT
        } else {
            wgpu::ShaderStages::FRAGMENT
        };
        for i in 0..tex_slots as u32 {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: 1 + 2 * i,
                visibility: tex_stages,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: 2 + 2 * i,
                visibility: tex_stages,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            });
        }
        let group3_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("raster-flsl-material"),
            entries: &entries,
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("raster-flsl"),
            bind_group_layouts: &[
                Some(&self.globals_layout),
                Some(&self.tex_layout),
                Some(&self.field_layout),
                Some(&group3_layout),
            ],
            immediate_size: 0,
        });

        let opaque = matches!(blend, FlslBlend::Opaque);
        // The transpiler emits these entry points for `output offset` and
        // nothing else defines them, so their presence is the question.
        let displaced = chunk.contains("fn vs_flsl(");
        let (vs_plain, vs_skinned) = if displaced { ("vs_flsl", "vs_flsl_skin") } else { ("vs", "vs_skin") };
        // Groups 0, 1 and 3 for the depth pipelines: the prepass's own two,
        // and the params the offset reads. Group 2 (the field) is
        // fragment-only and unused.
        let depth_layout = displaced.then(|| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("raster-flsl-depth"),
                bind_group_layouts: &[Some(&self.globals_layout), Some(&self.tex_layout), None, Some(&group3_layout)],
                immediate_size: 0,
            })
        });
        let recipe = FlslRecipe {
            device: device.clone(),
            cache: self.cache.clone(),
            module,
            layout,
            depth_layout,
            scene_format: self.scene_format,
            blend,
            opaque,
            vs_plain,
            vs_skinned,
            built: self.built.clone(),
        };
        let pipeline = recipe.color(vs_plain);
        // Depth-only pipelines (plain, skinned) for a shader with `output
        // offset`: see `FlslShader::displaced_depth`.
        let displaced_depth = recipe.depth(vs_plain).map(|plain| (plain, std::sync::OnceLock::new()));

        let shader = FlslShader {
            pipeline,
            fogless_pipeline: std::sync::OnceLock::new(),
            skin_pipeline: std::sync::OnceLock::new(),
            displaced_depth,
            displaced_surface: Default::default(),
            group3_layout,
            tex_slots,
            opaque,
            // The transpiler emits this identifier and nothing else does, so
            // its presence in the generated chunk is the question being asked.
            reads_scene_depth: chunk.contains("flsl_surface_gap") || chunk.contains("flsl_frag_scene_depth("),
            reads_scene_color: chunk.contains("flsl_frag_scene_color("),
            chunk: chunk.to_string(),
            blend,
            recipe,
        };
        BuiltFlsl { shader, field_rev: self.field_rev }
    }
}

struct FlslBinding {
    shader: FlslShaderId,
    params_buf: wgpu::Buffer,
    bind: wgpu::BindGroup,
    /// What each slot binds and which slots are data, kept so the binding
    /// can be made again over new samplers ([`Raster::set_anisotropy`]).
    textures: Vec<Option<TexId>>,
    data: Vec<bool>,
}

/// One custom-shader draw: mesh + optional base-texture override (group(1),
/// also what the depth prepass alpha-tests) + the material's flsl binding.
pub type FlslDraw = (MeshId, Option<TexId>, FlslBindingId, InstanceRaw);

/// One bucket of `.flsl` draws: (mesh, texture, binding, skinned, first
/// instance, count).
type FlslBucket = (usize, Option<u32>, u32, bool, u32, u32);

/// One GPU-skinned draw: a mesh part whose vertices are deformed
/// in the vertex shader by the pose in `pose`, rather than on the CPU and
/// re-uploaded.
///
/// Skinned draws come in their own list rather than being detected from the
/// instance data, because the one free instance lane (`n0.w`) means the same
/// thing to two different readers — a terrain color base to `vs`, a skin table
/// index to `vs_skin` — and "which pipeline is this" must not be a guess.
#[derive(Clone, Copy)]
pub struct SkinDraw {
    pub mesh: MeshId,
    /// A material texture that overrides the mesh's own, exactly as in the
    /// unskinned instance list.
    pub tex: Option<TexId>,
    pub instance: InstanceRaw,
    /// This draw's pose, from [`Raster::push_skin_pose`]. Several instances of
    /// one character model each carry their own — same mesh, same draw call.
    pub pose: u32,
    /// A `.flsl` material this part wears. It draws through that shader's
    /// skinned pipeline, so a rigged mesh with a custom material keeps GPU
    /// skinning.
    pub flsl: Option<FlslBindingId>,
}

impl Raster {
    pub fn new(gpu: &Gpu) -> Self {
        let device = &gpu.device;

        // The shared distance-field module (field.wgsl) is concatenated on: the
        // fragment shader marches the raymarch pass's field (bound at group(2))
        // so meshes RECEIVE field sun-shadows and true SDF AO.
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("raster"),
            source: wgpu::ShaderSource::Wgsl(pass_prelude().into()),
        });

        // Group 0: frame globals (uniform) + the vertex-paint block store (storage).
        // `vpaint` is here, not on the per-mesh group(1), because it is one global
        // buffer every draw indexes with its own base offset — which is what keeps
        // painted nodes inside their instanced batches (see docs/subsystems/materials-and-textures.md
        // §2.1/§4.1). It is VERTEX-visible only: `vs` resolves paint to a varying.
        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("raster-globals"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Binding 2: the terrain color store (see `tpaint_buf`) — same shape and
                // same vertex-only visibility as vpaint, its own address space.
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Binding 3/4/5: the terrain palette array + its two REPEAT samplers
                // (linear + nearest), for meshed-terrain triplanar splatting. FRAGMENT-only.
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                // Binding 11: the palette texture a second time, so binding 5's
                // nearest sampler has an image of its own. OpenGL's combined
                // sampler type is the reason; see `raster.wgsl`.
                wgpu::BindGroupLayoutEntry {
                    binding: 11,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                // Binding 14: the terrain slot store, every palette slot's
                // settings (`terrain_slots.rs`). Storage, so it takes no
                // sampled-texture slot from custom shaders.
                crate::terrain_slots::slot_layout_entry(14),
                // Binding 15: fine paint, the pages of slots terrain paints
                // finer than its voxels (`fine_paint.rs`). Storage too.
                crate::fine_paint::layout_entry(15),
                // Bindings 6/7/8: GPU skinning — per-vertex joint
                // indices and weights, and the frame's bone palettes. Same shape and
                // same vertex-only visibility as `vpaint`, and here for the same
                // reason: one store indexed by a per-instance base keeps skinned
                // characters as ordinary instanced draws.
                SKIN_STORAGE_ENTRY,
                wgpu::BindGroupLayoutEntry { binding: 7, ..SKIN_STORAGE_ENTRY },
                wgpu::BindGroupLayoutEntry { binding: 8, ..SKIN_STORAGE_ENTRY },
                wgpu::BindGroupLayoutEntry { binding: 9, ..SKIN_STORAGE_ENTRY },
                // Binding 10: the surface EXTRAS store — see `mat_ext_buf`. The
                // third store on the `vpaint` pattern, and the one that ends the
                // instance-attribute famine for good: the vertex stream is full
                // at 16/16 attributes, so every material property invented from
                // here on lands in this buffer behind one index, instead of
                // being bit-packed into a lane meant for something else.
                // VERTEX_FRAGMENT because the retro flags are read in `vs`
                // (jitter, per-vertex lighting) and the PBR scalars in `fs`.
                wgpu::BindGroupLayoutEntry {
                    binding: 10,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                // Bindings 12/13: the sun shadow map and its comparison sampler.
                wgpu::BindGroupLayoutEntry {
                    binding: 12,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 13,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                    count: None,
                },
            ],
        });
        // The sun shadow map, its comparison sampler, and a 1×1 stand-in for
        // the pass that draws into it (a texture cannot be sampled and drawn to
        // in one pass).
        let depth_tex = |label: &str, size: u32| sun_depth_texture(device, label, size, 1);
        let sun_map = depth_tex("raster-sun-map", SUN_MAP_SIZE);
        let sun_map_view = sun_map.create_view(&wgpu::TextureViewDescriptor::default());
        let sun_stub = depth_tex("raster-sun-map-stub", 1);
        let sun_stub_view = sun_stub.create_view(&wgpu::TextureViewDescriptor::default());
        let sun_samp = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("raster-sun-samp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });
        // Group 1: this surface's five maps, each with its own sampler (so each
        // texture chooses its own filtering / wrap mode).
        let tex_layout = surface_bind_layout(device);

        // Group 2: the shared SDF field (the raymarch pass's globals + distance
        // atlas). The editor passes `Raymarch::field_bind`; standalone callers get
        // the empty fallback below (zeroed globals → every field branch skips).
        let field_layout = crate::raymarch::field_bind_layout(device);
        let core =
            Self::build_core_pipelines(gpu, &module, &globals_layout, &tex_layout, &field_layout);

        let globals_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        // Slot 0 is a RESERVED dummy: `paint_base == 0` means "unpainted", so no real
        // block ever starts there, and the vs's clamped index always has something
        // in-bounds to read even before any paint exists.
        let vpaint_cpu: Vec<u32> = vec![0xFFFF_FFFF];
        let vpaint_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-vpaint"),
            size: (vpaint_cpu.len() * 4) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(&vpaint_buf, 0, bytemuck::cast_slice(&vpaint_cpu));

        // The terrain color store starts as its lone reserved dummy slot, same rule.
        // COPY_SRC as well as COPY_DST: growth copies the live blocks across on the GPU
        // rather than keeping a CPU mirror (a big terrain's mirror would be tens of MB
        // of memory this store never reads).
        let tpaint_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-tpaint"),
            size: 4,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(&tpaint_buf, 0, bytemuck::cast_slice(&[0xFFFF_FFFFu32]));

        // The terrain palette starts all-white (no textures): meshed terrain then reads
        // white × tint = flat tint, exactly the untextured look, until a palette is set.
        let terrain_pal = crate::raymarch::make_terrain_array(gpu, &[]);
        let terrain_pal_view = terrain_pal.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        // REPEAT so triplanar tiles; one linear, one nearest (pixel-art slots).
        // The linear one reads the palette's mips trilinear and anisotropic;
        // the nearest one keeps pixel art's own pixels at every distance, the
        // full-size level only, as before the palette had mips.
        let repeat = |filter: wgpu::FilterMode| {
            let smooth = filter == wgpu::FilterMode::Linear;
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("terrain-palette-samp"),
                address_mode_u: wgpu::AddressMode::Repeat,
                address_mode_v: wgpu::AddressMode::Repeat,
                address_mode_w: wgpu::AddressMode::Repeat,
                mag_filter: filter,
                min_filter: filter,
                mipmap_filter: if smooth { wgpu::MipmapFilterMode::Linear } else { wgpu::MipmapFilterMode::Nearest },
                anisotropy_clamp: if smooth { 16 } else { 1 },
                lod_max_clamp: if smooth { 32.0 } else { 0.0 },
                ..Default::default()
            })
        };
        let terrain_samp = repeat(wgpu::FilterMode::Linear);
        let terrain_slots = crate::terrain_slots::new_slot_buffer(device);
        let mut fine = crate::fine_paint::FineMirror::new();
        fine.take_grown();
        fine.take_dirty();
        let fine_buf = new_fine_buffer(device, fine.words().len());
        gpu.queue.write_buffer(&fine_buf, 0, bytemuck::cast_slice(fine.words()));
        let terrain_samp_nearest = repeat(wgpu::FilterMode::Nearest);

        // The skinning stores start at their reserved slot 0 — `skin_base == 0`
        // means "this instance is not skinned", so no real block starts there and
        // the clamped index in `vs_skin` always has something in bounds to read.
        // COPY_SRC as well: growth copies the live blocks across on the GPU rather
        // than keeping a CPU mirror, as the terrain color store does.
        let skin_attr_usage = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC;
        let skin_joints_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-skin-joints"),
            size: 16,
            usage: skin_attr_usage,
            mapped_at_creation: false,
        });
        let skin_weights_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-skin-weights"),
            size: 16,
            usage: skin_attr_usage,
            mapped_at_creation: false,
        });
        // One identity matrix, so an empty frame still has a legal palette.
        let skin_palette_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-skin-palette"),
            size: 64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(
            &skin_palette_buf,
            0,
            bytemuck::cast_slice(&[Mat4::IDENTITY.to_cols_array_2d()]),
        );
        let skin_meta_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-skin-meta"),
            size: 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        // The surface-extras store. Slot 0 and 1 are the RESERVED neutral entry
        // (index 0): classic shading, roughness 1, metallic 0, full normal and
        // occlusion strength, no retro artefacts.
        let mat_ext_cpu = neutral_mat_ext();
        let mat_ext_cap = mat_ext_cpu.len() as u32;
        let mat_ext_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-mat-ext"),
            size: (mat_ext_cpu.len() * 16) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(&mat_ext_buf, 0, bytemuck::cast_slice(&mat_ext_cpu));

        let globals_bind = make_globals_bind(
            device,
            &globals_layout,
            &globals_buf,
            &vpaint_buf,
            &tpaint_buf,
            &terrain_pal_view,
            &terrain_samp,
            &terrain_samp_nearest,
            &terrain_slots,
            &skin_joints_buf,
            &skin_weights_buf,
            &skin_palette_buf,
            &skin_meta_buf,
            &mat_ext_buf,
            &sun_map_view,
            &sun_samp,
            &fine_buf,
        );
        let globals_bind_sunpass = make_globals_bind(
            device,
            &globals_layout,
            &globals_buf,
            &vpaint_buf,
            &tpaint_buf,
            &terrain_pal_view,
            &terrain_samp,
            &terrain_samp_nearest,
            &terrain_slots,
            &skin_joints_buf,
            &skin_weights_buf,
            &skin_palette_buf,
            &skin_meta_buf,
            &mat_ext_buf,
            &sun_stub_view,
            &sun_samp,
            &fine_buf,
        );
        let sun_near_globals_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-globals-sun-near"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let globals_bind_sunpass_near = make_globals_bind(
            device,
            &globals_layout,
            &sun_near_globals_buf,
            &vpaint_buf,
            &tpaint_buf,
            &terrain_pal_view,
            &terrain_samp,
            &terrain_samp_nearest,
            &terrain_slots,
            &skin_joints_buf,
            &skin_weights_buf,
            &skin_palette_buf,
            &skin_meta_buf,
            &mat_ext_buf,
            &sun_stub_view,
            &sun_samp,
            &fine_buf,
        );

        // 1×1 white default for meshes registered without a texture (the tint then
        // shows through unchanged).
        let default_tex = upload_texture(
            gpu,
            &TextureData { pixels: vec![255, 255, 255, 255], width: 1, height: 1 },
        );
        // 1×1 flat normal — `(0.5, 0.5, 1)` decodes to `(0, 0, 1)` in tangent
        // space, i.e. "the surface's own normal". Bound wherever a material names
        // no normal map, so the shader has one code path and no flag to get
        // out of step with what is actually bound.
        let flat_normal_tex = upload_texture(
            gpu,
            &TextureData { pixels: vec![128, 128, 255, 255], width: 1, height: 1 },
        );
        // RAW, not sRGB-decoded: (128,128,255) has to mean (0,0,1) and nothing
        // else — it is the identity normal map, and an identity that tilts the
        // surface 39° is worse than no default at all.
        let flat_normal_view = linear_view_of(&flat_normal_tex);
        let neutral_samp = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("raster-neutral-samp"),
            ..Default::default()
        });


        // The empty field fallback: a zeroed globals buffer (wgpu zero-initializes)
        // + a 1³ distance texture that's never actually sampled.
        let empty_field_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-empty-field"),
            size: std::mem::size_of::<crate::raymarch::RaymarchGlobals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        });
        let empty_dist = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("raster-empty-field-dist"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: wgpu::TextureFormat::R16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let empty_color = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("raster-empty-field-color"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let empty_field_samp = device.create_sampler(&wgpu::SamplerDescriptor::default());
        // The GI slot's stand-in. A 4x1x1 of zeroes rather than a 1x1: the probe
        // texture is four texels per probe wide, and a shader that ever did read
        // it (it cannot — `gi_meta.x` is 0 here) would read inside the texture
        // rather than off the end of it.
        let empty_gi = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("raster-empty-gi"),
            size: wgpu::Extent3d { width: 4, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        // A 1×1 stand-in for the depth prepass: the shader reads its dimensions
        // to decide whether there is a prepass this frame, so 1×1 means "no
        // contact shadows" without a flag anyone has to keep in sync.
        let empty_prime = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("raster-empty-prime"),
                size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());
        // …and a 1×1 environment, on the same principle as the prepass
        // stand-in above: shading reads the map's DIMENSIONS to decide whether
        // there is a sky to reflect, so an offscreen preview or a probe with no
        // raymarch pass simply reflects nothing rather than needing a flag.
        let (empty_env, empty_env_samp) = crate::env::EnvMap::empty(device);
        // …and a 1×1 scene history, for the same reason again: with no previous
        // frame there is nothing to reflect of the scene, and the reflection
        // falls back to the environment map on its own.
        let (empty_scene, empty_scene_samp) = crate::ssr::SceneHistory::empty(device);
        // …and 1×1 reflection probes, for the same reason a third time: no
        // probes means every surface falls back to the sky, which is what the
        // renderer did before probes existed.
        let (empty_probes, empty_probes_samp) = crate::reflect::ReflectionProbes::empty(device);
        let empty_field_bind = crate::raymarch::make_field_bind(
            device,
            &field_layout,
            &empty_field_buf,
            &empty_dist,
            &empty_color,
            &empty_field_samp,
            &empty_gi,
            &empty_prime,
            &empty_env,
            &empty_env_samp,
            &empty_scene,
            &empty_scene_samp,
            &empty_probes,
            &empty_probes_samp,
            &crate::raymarch::fog_fallback_buffer(device),
            &crate::raymarch::sky_fallback_buffer(device),
        );

        let instance_cap = 16;
        let instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-instances"),
            size: (instance_cap as u64) * std::mem::size_of::<InstanceRaw>() as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self {
            pipeline: core.pipeline,
            transparent_pipeline: core.transparent_pipeline,
            mask_pipeline: core.mask_pipeline,
            prepass_pipeline: core.prepass_pipeline,
            skin_pipeline: core.skin_pipeline,
            skin_transparent_pipeline: core.skin_transparent_pipeline,
            skin_mask_pipeline: core.skin_mask_pipeline,
            skin_prepass_pipeline: core.skin_prepass_pipeline,
            primed_pipeline: core.primed_pipeline,
            skin_primed_pipeline: core.skin_primed_pipeline,
            unlit_pipeline: core.unlit_pipeline,
            unlit_transparent_pipeline: core.unlit_transparent_pipeline,
            prepass: Vec::new(),
            prepass_seq: 0,
            prepass_active: None,
            core_module: module,
            surface_pipelines: Default::default(),
            surface_array_pipeline: Default::default(),
            surface: Vec::new(),
            surface_active: None,
            surface_targets_made: 0,
            surface_passes: 0,
            depth_primed: false,
            last_pass_kept_primed_depth: false,
            last_pass_equal_buckets: 0,
            last_pass_equal_terrain_buckets: 0,
            keep_primed_depth: true,
            use_primed_pipeline: true,
            physical_light_matched: false,
            globals_bind,
            globals_bind_sunpass,
            sun_near_globals_buf,
            globals_bind_sunpass_near,
            _sun_map: sun_map,
            sun_map_size: SUN_MAP_SIZE,
            sun_map_wide: false,
            sun_map_view,
            _sun_stub: sun_stub,
            sun_stub_view,
            sun_samp,
            globals_buf,
            vpaint_buf,
            vpaint_cpu,
            mesh_rewrites: 0,
            tpaint_buf,
            tpaint_len: 1, // slot 0 is the reserved dummy
            tpaint_refused_said: false,
            tpaint_free: HashMap::new(),
            dyn_free: Vec::new(),
            skin_joints_buf,
            skin_weights_buf,
            skin_attr_len: 1, // slot 0 is the reserved dummy
            skin_palette_buf,
            skin_palette_cpu: Vec::new(),
            skin_meta_buf,
            skin_meta_cpu: Vec::new(),
            skin_palette_dirty: false,
            terrain_pal_view,
            _terrain_pal: terrain_pal,
            terrain_samp,
            terrain_samp_nearest,
            terrain_slots,
            fine_buf,
            fine,
            terrain_nearest_mask: 0,
            light2d: crate::light2d::Light2d::new(gpu, &tex_layout, gpu.scene_format()),
            palette: crate::palette::Palette::new(gpu, gpu.scene_format()),
            tex_layout,
            empty_field_bind,
            samplers: HashMap::new(),
            anisotropy: 1,
            default_tex,
            white_tex: None,
            flat_normal_view,
            _flat_normal_tex: flat_normal_tex,
            neutral_samp,
            mat_ext_buf,
            mat_ext_cpu,
            mat_ext_cap,
            mat_ext_index: HashMap::new(),
            slot_tables: HashMap::new(),
            pools: texture_pool::Pools::new(&gpu.device),
            mat_ext_dirty: false,
            retro_defaults: floptle_core::Retro::default(),
            refraction_default: floptle_core::Refraction::Solid,
            mat_sets: HashMap::new(),
            instance_buf,
            instance_cap,
            instances_gen: 1,
            arena: GeomArena::new(gpu),
            use_arena: true,
            move_budget: ARENA_MOVE_BUDGET,
            compact_idle: None,
            empty_geom: None,
            meshes: Vec::new(),
            sun_map_casts: (0, 0),
            sun_near_casts: (0, 0),
            sun_map_cull: true,
            debug_view: DebugView::Off,
            elide_state: true,
            encode_frame: EncodeStats::default(),
            encode_last: EncodeStats::default(),
            default_surface_bind: None,
            mesh_textures: HashMap::new(),
            texture_drop: 0,
            light2d_quality: 0,
            surface_fog: true,
            lean_shaders: true,
            scene_readers_deferred: false,
            blended_deferred: false,
            shared_textures: HashMap::new(),
            logical_sizes: HashMap::new(),
            textures: Vec::new(),
            flsl_shaders: Vec::new(),
            flsl_bindings: Vec::new(),
            globals_layout,
            field_layout,
            custom_field: None,
            array_passes: Default::default(),
            array_building: Default::default(),
            array_wait_ms: Default::default(),
            field_rev: 0,
            flsl_built: Default::default(),
        }
    }


    /// The core pipelines (opaque / transparent / mask / depth-prepass, each
    /// unskinned and GPU-skinned) from one module — extracted so a Field Shape
    /// splice ([`set_custom_field`](Self::set_custom_field)) can rebuild them.
    fn build_core_pipelines(
        gpu: &Gpu,
        module: &wgpu::ShaderModule,
        globals_layout: &wgpu::BindGroupLayout,
        tex_layout: &wgpu::BindGroupLayout,
        field_layout: &wgpu::BindGroupLayout,
    ) -> CorePipelines {
        // Built twice, once per vertex entry point: `vs` for ordinary geometry and
        // `vs_skin` for GPU-skinned parts, which deform the vertex by their bone
        // palette before the identical shading tail. The four passes each need
        // their own skinned variant, because a character has to prime depth,
        // shade, blend and silhouette from the same posed vertices — a prepass
        // that used the bind pose would depth-reject the pose that shades.
        let build = |vs_entry: &'static str, tag: &str| {
            Self::build_pass_pipelines((&gpu.device, gpu.scene_format(), gpu.pipeline_cache.as_ref(), gpu.compiles_side_by_side()), module, globals_layout, tex_layout, field_layout, vs_entry, tag, gpu.pipeline_builds())
        };
        // The unlit pair first: small, and what a flat game draws with.
        let (unlit_pipeline, unlit_transparent_pipeline) = Self::build_unlit_pipelines(
            (&gpu.device, gpu.scene_format(), gpu.pipeline_cache.as_ref(), gpu.compiles_side_by_side()),
            module,
            globals_layout,
            tex_layout,
            field_layout,
        );
        let (
            (pipeline, transparent_pipeline, mask_pipeline, prepass_pipeline, primed_pipeline),
            (skin_pipeline, skin_transparent_pipeline, skin_mask_pipeline, skin_prepass_pipeline, skin_primed_pipeline),
        ) = crate::par::join2(gpu.compiles_side_by_side(), || build("vs", ""), || build("vs_skin", "-skin"));
        CorePipelines {
            pipeline,
            transparent_pipeline,
            mask_pipeline,
            prepass_pipeline,
            skin_pipeline,
            skin_transparent_pipeline,
            skin_mask_pipeline,
            skin_prepass_pipeline,
            primed_pipeline,
            skin_primed_pipeline,
            unlit_pipeline,
            unlit_transparent_pipeline,
        }
    }

    /// The opaque and the blended colour pipelines through `fs_unlit`
    /// (`Raster::unlit_pipeline`): the same states as `pipeline` and
    /// `transparent_pipeline`, a different fragment entry.
    fn build_unlit_pipelines(
        (device, scene_format, cache, side_by_side): (&wgpu::Device, wgpu::TextureFormat, Option<&wgpu::PipelineCache>, bool),
        module: &wgpu::ShaderModule,
        globals_layout: &wgpu::BindGroupLayout,
        tex_layout: &wgpu::BindGroupLayout,
        field_layout: &wgpu::BindGroupLayout,
    ) -> (wgpu::RenderPipeline, wgpu::RenderPipeline) {
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("raster-unlit"),
            bind_group_layouts: &[Some(globals_layout), Some(tex_layout), Some(field_layout)],
            immediate_size: 0,
        });
        let make = |blended: bool| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(if blended { "raster-unlit-transparent" } else { "raster-unlit" }),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("vs"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: Gpu::DEPTH_FORMAT,
                    depth_write_enabled: Some(!blended),
                    depth_compare: Some(wgpu::CompareFunction::LessEqual),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some("fs_unlit"),
                    compilation_options: wgpu::PipelineCompilationOptions { constants: &[("surface_fog_on", 0.0)], ..Default::default() },
                    targets: &[Some(wgpu::ColorTargetState {
                        format: scene_format,
                        blend: blended.then_some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache,
            })
        };
        crate::par::join2(side_by_side, || make(false), || make(true))
    }

    /// The array build's pipelines ([`ArrayPasses`]): the worker's, waiting
    /// for it if it is still building them, else made here. What the draw
    /// waited is kept for [`Self::take_array_compile_ms`].
    fn array_passes(&self, gpu: &Gpu) -> &ArrayPasses {
        if let Some(p) = self.array_passes.get() {
            return p;
        }
        let t = floptle_core::time::Instant::now();
        let p = if self.array_building.load(std::sync::atomic::Ordering::Acquire) {
            self.array_passes.wait()
        } else {
            let code = self.custom_field.as_ref().map(|(f, s)| (f.as_str(), s.as_str()));
            let made = build_array_passes(
                (&gpu.device, gpu.scene_format(), gpu.pipeline_cache.as_ref(), gpu.compiles_side_by_side()),
                &array_source(code),
                (&self.globals_layout, &self.pools.layout, &self.field_layout),
                // A draw is waiting for these: now, unless a browser's.
                if gpu.defers_pipelines() { PipelineBuilds::OnFirstDraw } else { PipelineBuilds::UpFront },
            );
            self.array_passes.get_or_init(|| made)
        };
        self.array_wait_ms.set(self.array_wait_ms.get() + t.elapsed().as_secs_f32() * 1000.0);
        p
    }

    /// Start building the pipelines a merged model whose slots wear pooled
    /// pictures draws with, on a worker thread, if nothing has yet: so the
    /// first such model drawn finds them ready instead of compiling them
    /// inside its frame (180 ms on a desktop). Call it when a model that
    /// may merge that way arrives. Built inline on first use on the web,
    /// which has no threads to build them on.
    #[cfg(target_arch = "wasm32")]
    pub fn prewarm_arrays(&self, _gpu: &Gpu) {}

    /// See the web build's twin above: on a desktop the pipelines are built on
    /// a worker thread.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn prewarm_arrays(&self, gpu: &Gpu) {
        if self.array_passes.get().is_some() || self.array_building.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let code = self.custom_field.as_ref().map(|(f, s)| (f.as_str(), s.as_str()));
        let source = array_source(code);
        let (device, format, cache, side) = (gpu.device.clone(), gpu.scene_format(), gpu.pipeline_cache.clone(), gpu.compiles_side_by_side());
        let layouts = (self.globals_layout.clone(), self.pools.layout.clone(), self.field_layout.clone());
        let slot = self.array_passes.clone();
        let spawned = std::thread::Builder::new().name("raster-array-pipelines".into()).spawn(move || {
            let made = build_array_passes((&device, format, cache.as_ref(), side), &source, (&layouts.0, &layouts.1, &layouts.2), PipelineBuilds::UpFront);
            let _ = slot.set(made);
        });
        if spawned.is_err() {
            self.array_building.store(false, std::sync::atomic::Ordering::Release);
        }
    }

    /// How many of the six core pipelines that carry the lit surface shader
    /// (opaque, blended and primed, plain and skinned) are built. All six as
    /// soon as the pass is made on a desktop; on a device that defers
    /// pipelines ([`Gpu::defers_pipelines`]) only those something has drawn
    /// with — none for a scene that is all unlit.
    pub fn lit_pipelines_built(&self) -> usize {
        [
            &self.pipeline,
            &self.transparent_pipeline,
            &self.primed_pipeline,
            &self.skin_pipeline,
            &self.skin_transparent_pipeline,
            &self.skin_primed_pipeline,
        ]
        .iter()
        .filter(|p| p.is_built())
        .count()
    }

    /// Whether the array pipelines are built ([`Self::prewarm_arrays`]).
    pub fn array_pipelines_ready(&self) -> bool {
        self.array_passes.get().is_some()
    }

    /// What draws have waited for the array pipelines since the last call,
    /// ms: compile time the frame paid, for the caller to name
    /// `pipelineCompile`. Zero once they are ready.
    pub fn take_array_compile_ms(&self) -> f32 {
        self.array_wait_ms.replace(0.0)
    }

    /// The five pipelines of one vertex entry point (`vs` or `vs_skin`):
    /// opaque, blended, silhouette mask, depth prepass and primed opaque, over
    /// group(1) `tex_layout`. The 2D maps' layout builds the core set; the
    /// array layout builds the set a merged model with pooled pictures draws
    /// with ([`Self::array_passes`]).
    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn build_pass_pipelines(
        (device, scene_format, cache, side_by_side): (&wgpu::Device, wgpu::TextureFormat, Option<&wgpu::PipelineCache>, bool),
        module: &wgpu::ShaderModule,
        globals_layout: &wgpu::BindGroupLayout,
        tex_layout: &wgpu::BindGroupLayout,
        field_layout: &wgpu::BindGroupLayout,
        vs_entry: &'static str,
        tag: &str,
        builds: PipelineBuilds,
    ) -> (LazyPipeline, LazyPipeline, wgpu::RenderPipeline, wgpu::RenderPipeline, LazyPipeline) {
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("raster"),
            bind_group_layouts: &[Some(globals_layout), Some(tex_layout), Some(field_layout)],
            immediate_size: 0,
        });

        let pipeline = {
            let (device, module, layout, cache, tag) = (device.clone(), module.clone(), layout.clone(), cache.cloned(), tag.to_string());
            LazyPipeline::new(move || {
                let (module, cache) = (&module, cache.as_ref());
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(&format!("raster{tag}")),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module,
                        entry_point: Some(vs_entry),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: Gpu::DEPTH_FORMAT,
                        depth_write_enabled: Some(true),
                        // LessEqual (not Less): when the depth prepass primed the buffer,
                        // the color pass's fragments arrive at depths EQUAL to their own
                        // prepass writes and must still shade.
                        depth_compare: Some(wgpu::CompareFunction::LessEqual),
                        stencil: wgpu::StencilState::default(),
                        bias: wgpu::DepthBiasState::default(),
                    }),
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module,
                        entry_point: Some("fs"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: scene_format,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache,
                })
            })
        };

        let primed_pipeline = {
            let (device, module, layout, cache, tag) = (device.clone(), module.clone(), layout.clone(), cache.cloned(), tag.to_string());
            LazyPipeline::new(move || {
                let (module, cache) = (&module, cache.as_ref());
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(&format!("raster-primed{tag}")),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module,
                        entry_point: Some(vs_entry),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: Gpu::DEPTH_FORMAT,
                        depth_write_enabled: Some(false),
                        depth_compare: Some(wgpu::CompareFunction::Equal),
                        stencil: wgpu::StencilState::default(),
                        bias: wgpu::DepthBiasState::default(),
                    }),
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module,
                        entry_point: Some("fs"),
                        compilation_options: wgpu::PipelineCompilationOptions { constants: &[("primed_depth", 1.0)], ..Default::default() },
                        targets: &[Some(wgpu::ColorTargetState {
                            format: scene_format,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache,
                })
            })
        };

        // Depth-only prepass (opaque instances, conservative alpha discard): primes
        // the frame's depth buffer so the color pass early-z-kills hidden fragments
        // (their shading marches the shadow field — the expensive part) and gives
        // the raymarch a per-pixel march cap. Needs only groups 0 + 1.
        let prepass_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("raster-prepass"),
            bind_group_layouts: &[Some(globals_layout), Some(tex_layout)],
            immediate_size: 0,
        });
        let prepass_pipeline = || device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&format!("raster-prepass{tag}")),
            layout: Some(&prepass_layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some(vs_entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: Gpu::DEPTH_FORMAT,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some("fs_depth"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[],
            }),
            multiview_mask: None,
            cache,
        });

        // Transparent variant: identical vertex/fragment, but alpha-blends and does not
        // write depth, so an object behind it still shows through and later opaque draws
        // aren't occluded by it. (No back-to-front sort yet, so overlapping transparent
        // surfaces are approximate — enough for the basic transparency this exposes.)
        let transparent_pipeline = {
            let (device, module, layout, cache, tag) = (device.clone(), module.clone(), layout.clone(), cache.cloned(), tag.to_string());
            LazyPipeline::new(move || {
                let (module, cache) = (&module, cache.as_ref());
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(&format!("raster-transparent{tag}")),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module,
                        entry_point: Some(vs_entry),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: Gpu::DEPTH_FORMAT,
                        depth_write_enabled: Some(false),
                        // less-equal, not Less: texture-paint overlays are COPLANAR with the mesh
                        // they decorate (identical positions through the same vertex shader, so
                        // byte-identical depth) — under Less the opaque base's prepass depth would
                        // reject every overlay fragment. Equal-depth translucents draw over the
                        // surface they sit on, which is exactly what an overlay wants.
                        depth_compare: Some(wgpu::CompareFunction::LessEqual),
                        stencil: wgpu::StencilState::default(),
                        bias: wgpu::DepthBiasState::default(),
                    }),
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module,
                        entry_point: Some("fs"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: scene_format,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache,
                })
            })
        };

        // Silhouette-mask pipeline: rasterizes a selected mesh as solid 1.0 into a
        // single-channel mask (no depth, no cull → the full screen silhouette), which
        // a post-pass edge-detects into a selection outline. Needs only the globals.
        let mask_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("raster-mask"),
            bind_group_layouts: &[Some(globals_layout)],
            immediate_size: 0,
        });
        let mask_pipeline = || device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&format!("raster-mask{tag}")),
            layout: Some(&mask_layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some(vs_entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some("fs_mask"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: crate::outline::MASK_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache,
        });
            // Compiled side by side: each is the whole ubershader, and a
            // driver compiling one at a time kept the window from opening for
            // as long as it took them all (most of a minute on a software
            // GPU, seconds on a laptop's own one without a pipeline cache).
            //
            // The three that carry the lit surface shader (`fs`) wait for
            // their first draw where the device defers pipelines — a
            // browser, whose GPU process builds them in turn on the thread its
            // watchdog guards ([`Gpu::defers_pipelines`]).
            //
            // Behind a desktop window they go to worker threads instead, and
            // the window opens while they build ([`Gpu::pipeline_builds`]).
            let ((), (), mask_pipeline, prepass_pipeline, ()) = match builds {
                PipelineBuilds::OnFirstDraw => ((), (), mask_pipeline(), prepass_pipeline(), ()),
                PipelineBuilds::Behind => {
                    crate::lazy_pipeline::build_behind(vec![pipeline.clone(), transparent_pipeline.clone(), primed_pipeline.clone()]);
                    let (mask, prepass) = crate::par::join2(side_by_side, mask_pipeline, prepass_pipeline);
                    ((), (), mask, prepass, ())
                }
                PipelineBuilds::UpFront => crate::par::join5(side_by_side, || pipeline.build(), || transparent_pipeline.build(), mask_pipeline, prepass_pipeline, || primed_pipeline.build()),
            };
            (pipeline, transparent_pipeline, mask_pipeline, prepass_pipeline, primed_pipeline)
    }

    /// How many texture slots a material shader can use on this device.
    ///
    /// The engine binds [`FLSL_ENGINE_TEXTURES`] sampled textures to every
    /// surface's fragment stage (shadows, the terrain palette, the surface's
    /// own maps, the field, GI, the sky, reflections), and a shader's own
    /// slots come on top, so what is left of the device's per-stage limit is
    /// what a shader has. Desktop GPUs are asked for enough for every slot
    /// FLSL allows; a device that offers only wgpu's default of 16 has none.
    pub fn flsl_texture_slots(gpu: &Gpu) -> usize {
        let l = gpu.device.limits();
        flsl_slots_within(l.max_sampled_textures_per_shader_stage, l.max_samplers_per_shader_stage)
    }

    /// Can a material shader with `tex_slots` texture slots be built on this
    /// device? The refusal names the numbers, so a shader that cannot build
    /// says why instead of failing pipeline validation.
    pub fn flsl_fits(gpu: &Gpu, tex_slots: usize) -> Result<(), String> {
        let l = gpu.device.limits();
        flsl_fits_within(tex_slots, l.max_sampled_textures_per_shader_stage, l.max_samplers_per_shader_stage)
    }

    /// Register (or hot-swap) a compiled `.flsl` fragment shader: `chunk` is the
    /// transpiler's generated WGSL **including its stdlib support**, concatenated
    /// onto [`pass_prelude`] here. The caller must have naga-validated the
    /// assembled source first (`floptle_shader::validate` with this prelude) —
    /// this builds the pipeline unconditionally. `replace` swaps an existing
    /// shader in place (hot reload): live bindings stay valid when the slot
    /// count is unchanged; the editor rebuilds them right after anyway.
    ///
    /// [`Self::flsl_builder`] and [`Self::install_flsl_shader`] are the same
    /// work in two halves, for building on another thread.
    pub fn register_flsl_shader(
        &mut self,
        gpu: &Gpu,
        chunk: &str,
        tex_slots: usize,
        blend: FlslBlend,
        replace: Option<FlslShaderId>,
    ) -> FlslShaderId {
        let built = self.flsl_builder(gpu).build(chunk, tex_slots, blend);
        self.install_flsl_shader(built, replace).unwrap_or_else(|built| self.install_stale(gpu, &built, replace))
    }

    /// Everything building a material shader needs from this pass, owned, so
    /// the build can run on a worker thread while the pass keeps drawing.
    pub fn flsl_builder(&self, gpu: &Gpu) -> FlslBuilder {
        FlslBuilder {
            device: gpu.device.clone(),
            cache: gpu.pipeline_cache.clone(),
            scene_format: gpu.scene_format(),
            globals_layout: self.globals_layout.clone(),
            tex_layout: self.tex_layout.clone(),
            field_layout: self.field_layout.clone(),
            custom_field: self.custom_field.clone(),
            field_rev: self.field_rev,
            built: self.flsl_built.clone(),
        }
    }

    /// Material-shader pipelines built so far, on any thread: what a test
    /// counts to see a variant wait for its first use.
    pub fn flsl_pipelines_built(&self) -> u64 {
        self.flsl_built.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Put a shader built by [`FlslBuilder::build`] into this pass, as a new
    /// shader or in place of `replace`. Handed back unchanged when the scene's
    /// Field Shape code changed after the build began: it was built against a
    /// field the pass no longer has, and must be built again.
    pub fn install_flsl_shader(&mut self, built: BuiltFlsl, replace: Option<FlslShaderId>) -> Result<FlslShaderId, Box<BuiltFlsl>> {
        if built.field_rev != self.field_rev {
            return Err(Box::new(built));
        }
        let shader = built.shader;
        Ok(match replace {
            Some(id) if (id.0 as usize) < self.flsl_shaders.len() => {
                self.flsl_shaders[id.0 as usize] = shader;
                id
            }
            _ => {
                self.flsl_shaders.push(shader);
                FlslShaderId(self.flsl_shaders.len() as u32 - 1)
            }
        })
    }

    /// A build that raced a Field Shape change, built again against the field
    /// the pass has now.
    fn install_stale(&mut self, gpu: &Gpu, built: &BuiltFlsl, replace: Option<FlslShaderId>) -> FlslShaderId {
        let s = &built.shader;
        let again = self.flsl_builder(gpu).build(&s.chunk, s.tex_slots, s.blend);
        match self.install_flsl_shader(again, replace) {
            Ok(id) => id,
            Err(_) => unreachable!("the field cannot change between two lines"),
        }
    }

    /// Splice (or clear, with `None`) the scene's Field Shape code into every
    /// module this pass owns — the core pipelines and each registered flsl
    /// shader — so meshes (built-in and custom-material alike) receive shape
    /// shadows and AO. `code` = `(field distance functions, stdlib support)`;
    /// the caller must have naga-validated [`raster_custom_source`] first.
    pub fn set_custom_field(&mut self, gpu: &Gpu, code: Option<(&str, &str)>) {
        self.custom_field = code.map(|(f, s)| (f.to_string(), s.to_string()));
        self.field_rev += 1;
        let module = gpu.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("raster"),
            source: wgpu::ShaderSource::Wgsl(raster_custom_source(code).into()),
        });
        let core = Self::build_core_pipelines(
            gpu,
            &module,
            &self.globals_layout,
            &self.tex_layout,
            &self.field_layout,
        );
        self.pipeline = core.pipeline;
        self.transparent_pipeline = core.transparent_pipeline;
        self.mask_pipeline = core.mask_pipeline;
        self.prepass_pipeline = core.prepass_pipeline;
        self.skin_pipeline = core.skin_pipeline;
        self.skin_transparent_pipeline = core.skin_transparent_pipeline;
        self.skin_mask_pipeline = core.skin_mask_pipeline;
        self.skin_prepass_pipeline = core.skin_prepass_pipeline;
        self.primed_pipeline = core.primed_pipeline;
        self.skin_primed_pipeline = core.skin_primed_pipeline;
        self.unlit_pipeline = core.unlit_pipeline;
        self.unlit_transparent_pipeline = core.unlit_transparent_pipeline;
        self.core_module = module;
        self.surface_pipelines = Default::default();
        self.surface_array_pipeline = Default::default();
        // Built from the same source, so made again (a worker still building
        // the old ones fills a slot nobody reads any more).
        self.array_passes = Default::default();
        self.array_building = Default::default();
        // Rebuild every custom-shader pipeline against the new field module.
        for i in 0..self.flsl_shaders.len() {
            let (chunk, tex_slots, blend) = {
                let s = &self.flsl_shaders[i];
                (s.chunk.clone(), s.tex_slots, s.blend)
            };
            self.register_flsl_shader(gpu, &chunk, tex_slots, blend, Some(FlslShaderId(i as u32)));
        }
    }

    /// Whether a registered flsl shader draws in the opaque phase (depth-write)
    /// — opaque flsl instances also join the depth prepass.
    pub fn flsl_shader_is_opaque(&self, id: FlslShaderId) -> bool {
        self.flsl_shaders.get(id.0 as usize).is_some_and(|s| s.opaque)
    }

    /// Does any `.flsl` draw show the scene behind it (`sceneColor`)? The
    /// host captures the scene and draws those last when it does.
    pub fn flsl_draws_read_scene(&self, draws: &[FlslDraw]) -> bool {
        draws.iter().any(|(_, _, binding, _)| {
            self.flsl_bindings
                .get(binding.0 as usize)
                .and_then(|b| self.flsl_shaders.get(b.shader.0 as usize))
                .is_some_and(|s| s.reads_scene_color)
        })
    }

    /// Will this frame capture the scene and then draw the shaders that read
    /// it ([`Self::draw_flsl_scene_readers`])? Set before the main pass. When
    /// it is not, they draw in the main pass, seeing whatever the last capture
    /// held (or black), rather than not at all.
    pub fn defer_scene_readers(&mut self, deferred: bool) {
        self.scene_readers_deferred = deferred;
    }

    /// Will the host draw something between the opaque scene and its blended
    /// surfaces — the clouds — and then call [`Self::draw_scene_blended`]?
    /// Set before the main pass; it applies to that one pass only.
    ///
    /// Blended surfaces write no depth. Drawn in the main pass, a beam of
    /// light or a glowing card was already in the colour when the clouds
    /// marched, and the march, seeing only the ground far behind it, painted
    /// cloud straight over it.
    pub fn defer_blended(&mut self, deferred: bool) {
        self.blended_deferred = deferred;
    }

    /// Does any of `draws` use a shader that reads the opaque depth prepass
    /// (`surfaceGap` — shoreline foam, soft particles, contact glow)?
    ///
    /// The host has to ask, because the prepass is otherwise only run when
    /// there is raymarched content to cap. Without this a water shader would
    /// foam correctly against terrain and do nothing at all in a scene built
    /// out of meshes — working in the author's test level and silently failing
    /// in the game, which is the worst shape a graphics feature can have.
    pub fn flsl_draws_want_depth(&self, draws: &[FlslDraw]) -> bool {
        draws.iter().any(|(_, _, binding, _)| {
            self.flsl_bindings
                .get(binding.0 as usize)
                .and_then(|b| self.flsl_shaders.get(b.shader.0 as usize))
                .is_some_and(|s| s.reads_scene_depth)
        })
    }

    /// Create (or, with `replace`, rebuild in place) a material's live binding
    /// of a compiled shader: its params UBO (packed by the transpiler's layout)
    /// and one texture per declared slot (`None` = the 1×1 white default).
    /// Every slot is read as a picture, through sRGB; see
    /// [`Self::set_flsl_binding_data`] for slots that hold numbers.
    pub fn set_flsl_binding(
        &mut self,
        gpu: &Gpu,
        replace: Option<FlslBindingId>,
        shader: FlslShaderId,
        params: &[u8],
        textures: &[Option<TexId>],
    ) -> FlslBindingId {
        self.set_flsl_binding_data(gpu, replace, shader, params, textures, &[])
    }

    /// [`Self::set_flsl_binding`], with `data[i]` saying slot `i` was declared
    /// `data`: its texture binds through the view that reads the bytes as
    /// stored (128 is 0.502), the way the built-in normal and mask maps are,
    /// instead of the sRGB view a colour picture takes (128 is 0.216). A slot
    /// past the end of `data` is a picture.
    pub fn set_flsl_binding_data(
        &mut self,
        gpu: &Gpu,
        replace: Option<FlslBindingId>,
        shader: FlslShaderId,
        params: &[u8],
        textures: &[Option<TexId>],
        data: &[bool],
    ) -> FlslBindingId {
        let params_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-flsl-params"),
            size: (params.len().max(16)) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        gpu.queue.write_buffer(&params_buf, 0, params);
        let bind = self.flsl_bind_group(gpu, shader, &params_buf, textures, data);
        let binding = FlslBinding { shader, params_buf, bind, textures: textures.to_vec(), data: data.to_vec() };
        match replace {
            Some(id) if (id.0 as usize) < self.flsl_bindings.len() => {
                self.flsl_bindings[id.0 as usize] = binding;
                id
            }
            _ => {
                self.flsl_bindings.push(binding);
                FlslBindingId(self.flsl_bindings.len() as u32 - 1)
            }
        }
    }

    /// The group(3) bind group of a shader's binding: its params, and each
    /// slot's texture with the sampler of the sampling it was registered with.
    fn flsl_bind_group(
        &mut self,
        gpu: &Gpu,
        shader: FlslShaderId,
        params_buf: &wgpu::Buffer,
        textures: &[Option<TexId>],
        data: &[bool],
    ) -> wgpu::BindGroup {
        let tex_slots = self.flsl_shaders[shader.0 as usize].tex_slots;
        // Per-slot samplers reuse the texture's own registered sampling.
        let samplers: Vec<wgpu::Sampler> = (0..tex_slots)
            .map(|i| {
                let sampling = textures
                    .get(i)
                    .copied()
                    .flatten()
                    .and_then(|t| self.textures.get(t.0 as usize))
                    .map(|t| t.sampling)
                    .unwrap_or_default();
                self.sampler_for(gpu, sampling)
            })
            .collect();
        let sh = &self.flsl_shaders[shader.0 as usize];
        let default_view = self.default_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let mut entries =
            vec![wgpu::BindGroupEntry { binding: 0, resource: params_buf.as_entire_binding() }];
        for (i, sampler) in samplers.iter().enumerate() {
            let view = textures
                .get(i)
                .copied()
                .flatten()
                .and_then(|t| self.textures.get(t.0 as usize))
                .map(|t| if data.get(i).copied().unwrap_or(false) { &t.linear_view } else { &t.view })
                .unwrap_or(&default_view);
            entries.push(wgpu::BindGroupEntry {
                binding: (1 + 2 * i) as u32,
                resource: wgpu::BindingResource::TextureView(view),
            });
            entries.push(wgpu::BindGroupEntry {
                binding: (2 + 2 * i) as u32,
                resource: wgpu::BindingResource::Sampler(sampler),
            });
        }
        gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("raster-flsl-material"),
            layout: &sh.group3_layout,
            entries: &entries,
        })
    }

    /// The shader a live binding was made for, or `None` for an id nobody
    /// handed out.
    pub fn flsl_binding_shader(&self, id: FlslBindingId) -> Option<FlslShaderId> {
        self.flsl_bindings.get(id.0 as usize).map(|b| b.shader)
    }

    /// Update a binding's param block in place — the "param edits are uniform
    /// writes, never a recompile" contract.
    pub fn write_flsl_params(&self, gpu: &Gpu, id: FlslBindingId, params: &[u8]) {
        if let Some(b) = self.flsl_bindings.get(id.0 as usize) {
            gpu.queue.write_buffer(&b.params_buf, 0, params);
        }
    }

    /// How many samples a mipmapped picture takes along a footprint seen at
    /// a grazing angle: 1 (plain trilinear), 2, 4, 8 or 16; anything else is
    /// held to the nearest of those at or below it. Ground and water seen
    /// low across keep their detail into the distance instead of smearing to
    /// the level of the footprint's longest side. Only `SmoothMipmaps`
    /// pictures take it: pixel art and plain smooth images are left as they
    /// are.
    ///
    /// The samplers live in a cache by sampling, so a change makes each one
    /// once and remakes the bind groups that hold them (every picture's, every
    /// material set's, every shader binding's), on the call that changes it.
    /// Asking for the level already set does nothing. Answers whether
    /// anything changed.
    pub fn set_anisotropy(&mut self, gpu: &Gpu, level: u32) -> bool {
        let level = anisotropy_level(level);
        if level == self.anisotropy {
            return false;
        }
        self.anisotropy = level;
        self.samplers.retain(|s, _| s.filter != TexFilter::SmoothMipmaps);
        // Each picture's own bind, but not the sets: they bind several.
        let sets: std::collections::HashSet<u32> =
            self.mat_sets.values().map(|t| t.0).chain(self.pools.array_ids.iter().copied()).collect();
        for i in 0..self.textures.len() {
            let t = &self.textures[i];
            if sets.contains(&(i as u32)) || t.sampling.filter != TexFilter::SmoothMipmaps {
                continue;
            }
            let (sampling, view) = (t.sampling, t.view.clone());
            let sampler = self.sampler_for(gpu, sampling);
            self.textures[i].bind = self.plain_surface_bind(gpu, "raster-material-tex", &view, &sampler);
        }
        let sets: Vec<([u32; SURFACE_SLOTS], TexId)> = self.mat_sets.iter().map(|(k, id)| (*k, *id)).collect();
        for (key, id) in sets {
            let bind = self.surface_set_bind(gpu, key);
            self.textures[id.0 as usize].bind = bind;
        }
        self.rebind_array_sets(gpu);
        for i in 0..self.meshes.len() {
            let m = &self.meshes[i];
            let Some(tex) = m._texture.as_ref().filter(|_| m.sampling.filter == TexFilter::SmoothMipmaps) else {
                continue;
            };
            let (sampling, view) = (m.sampling, tex.create_view(&wgpu::TextureViewDescriptor::default()));
            let sampler = self.sampler_for(gpu, sampling);
            self.meshes[i].tex_bind = self.plain_surface_bind(gpu, "raster-mesh-tex", &view, &sampler);
        }
        for i in 0..self.flsl_bindings.len() {
            let b = &self.flsl_bindings[i];
            let (shader, params_buf, textures, data) = (b.shader, b.params_buf.clone(), b.textures.clone(), b.data.clone());
            if (shader.0 as usize) >= self.flsl_shaders.len() {
                continue;
            }
            self.flsl_bindings[i].bind = self.flsl_bind_group(gpu, shader, &params_buf, &textures, &data);
        }
        true
    }

    /// The anisotropy [`Self::set_anisotropy`] set.
    pub fn anisotropy(&self) -> u32 {
        u32::from(self.anisotropy)
    }

    /// A sampler for the given settings, created on first use and cached.
    fn sampler_for(&mut self, gpu: &Gpu, s: TexSampling) -> wgpu::Sampler {
        let s = s.sampler_part();
        if let Some(samp) = self.samplers.get(&s) {
            return samp.clone();
        }
        let (mag, min, mip) = match s.filter {
            TexFilter::Pixelated => (
                wgpu::FilterMode::Nearest,
                wgpu::FilterMode::Nearest,
                wgpu::MipmapFilterMode::Nearest,
            ),
            TexFilter::Smooth => (
                wgpu::FilterMode::Linear,
                wgpu::FilterMode::Linear,
                wgpu::MipmapFilterMode::Nearest,
            ),
            TexFilter::SmoothMipmaps => (
                wgpu::FilterMode::Linear,
                wgpu::FilterMode::Linear,
                wgpu::MipmapFilterMode::Linear,
            ),
        };
        let addr = match s.wrap {
            TexWrap::Repeat => wgpu::AddressMode::Repeat,
            TexWrap::Clamp => wgpu::AddressMode::ClampToEdge,
            TexWrap::Mirror => wgpu::AddressMode::MirrorRepeat,
        };
        let samp = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("raster-samp"),
            address_mode_u: addr,
            address_mode_v: addr,
            address_mode_w: addr,
            mag_filter: mag,
            min_filter: min,
            mipmap_filter: mip,
            // Only a mipmapped sampler filters linearly at every level,
            // which anisotropic filtering requires.
            anisotropy_clamp: if s.filter == TexFilter::SmoothMipmaps { self.anisotropy } else { 1 },
            ..Default::default()
        });
        self.samplers.insert(s, samp.clone());
        samp
    }

    /// The bind group of a registered material texture — shared with the particle
    /// pass, whose group(1) layout is structurally identical, so one registry
    /// textures both meshes and billboards.
    /// A registered texture's pixels, its sampling and how many times they
    /// have been written in place: what the UI builds its mip chain from.
    pub(crate) fn texture_source(&self, id: TexId) -> Option<(&wgpu::Texture, TexSampling, u32)> {
        self.textures.get(id.0 as usize).map(|t| (&t._texture, t.sampling, t.revision.get()))
    }

    pub fn material_bind(&self, id: TexId) -> Option<&wgpu::BindGroup> {
        self.textures.get(id.0 as usize).map(|t| &t.bind)
    }

    /// A group(1) bind that puts `view`/`samp` in the base-colour slot and the
    /// neutral defaults in the other four. What every caller wants that has one
    /// image and no surface maps — a mesh's own texture, a render target, a
    /// registered image.
    fn plain_surface_bind(
        &self,
        gpu: &Gpu,
        label: &str,
        view: &wgpu::TextureView,
        samp: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        // The base-colour slot takes the caller's (sRGB) view; the four DATA
        // slots take raw ones, so a neutral 255 means 1.0 rather than 1.0 by
        // luck and a neutral 128 would mean 0.5.
        let white = linear_view_of(&self.default_tex);
        let n = (&self.flat_normal_view, &self.neutral_samp);
        let w = (&white, &self.neutral_samp);
        let srgb_white = self.default_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let e = (&srgb_white, &self.neutral_samp);
        make_surface_bind(&gpu.device, &self.tex_layout, label, [(view, samp), n, w, w, w, e])
    }

    /// The [`TexId`] whose group(1) binds all six maps at once: `base` in the
    /// colour slot and `maps` = `[normal, roughness, metallic, occlusion,
    /// emissive]`, each
    /// `None` taking its neutral default.
    ///
    /// The result is a perfectly ordinary `TexId`, so the whole draw path —
    /// bucketing, instancing, the custom-shader path, the particle pass — needs
    /// no idea that surface maps exist. Sets are cached by the ids they bind, so
    /// asking every frame (which the editor does) costs a hash lookup.
    pub fn material_set(&mut self, gpu: &Gpu, base: Option<TexId>, maps: [Option<TexId>; 5]) -> TexId {
        let key = {
            let mut k = [u32::MAX; SURFACE_SLOTS];
            k[0] = base.map_or(u32::MAX, |t| t.0);
            for (i, m) in maps.iter().enumerate() {
                k[i + 1] = m.map_or(u32::MAX, |t| t.0);
            }
            k
        };
        // No maps at all: the base texture's own bind already binds four neutral
        // defaults, so there is nothing to combine and nothing to cache.
        if key[1..].iter().all(|&v| v == u32::MAX)
            && let Some(b) = base
            && (b.0 as usize) < self.textures.len()
        {
            return b;
        }
        if let Some(&id) = self.mat_sets.get(&key) {
            return id;
        }
        let bind = self.surface_set_bind(gpu, key);
        // The set's own `view` / `_texture` mirror its BASE, so `texture_view`
        // and `texture_size` keep answering about the image an artist would
        // point at (a spritesheet's cell inset asks for exactly this).
        let (view, texture) = match self.textures.get(key[0] as usize) {
            Some(t) => (t.view.clone(), t._texture.clone()),
            None => (
                self.default_tex.create_view(&wgpu::TextureViewDescriptor::default()),
                self.default_tex.clone(),
            ),
        };
        let linear_view = linear_view_of(&texture);
        let sampling = self
            .textures
            .get(key[0] as usize)
            .map(|t| t.sampling)
            .unwrap_or_default();
        let id = TexId(self.textures.len() as u32);
        self.textures.push(TexBind { bind, view, linear_view, sampling, _texture: texture, revision: Default::default() });
        self.mat_sets.insert(key, id);
        self.pools.note_set(id, key);
        id
    }

    /// The group(1) bind of a material set over the six textures `key` names.
    fn surface_set_bind(&mut self, gpu: &Gpu, key: [u32; SURFACE_SLOTS]) -> wgpu::BindGroup {
        // Every sampler the set binds exists before the slots borrow them.
        for k in key {
            if let Some(sampling) = self.textures.get(k as usize).map(|t| t.sampling) {
                self.sampler_for(gpu, sampling);
            }
        }
        let white = linear_view_of(&self.default_tex);
        // Resolve each slot to (view, sampler), falling back to the neutral pair.
        // An unknown id falls back too rather than failing the draw: a material
        // pointing at a texture that failed to load should render untextured,
        // not disappear.
        //
        // `data` picks the RAW view. Slot 0 is the base colour — a picture, and
        // sRGB is how pictures are stored. Slots 1..4 are a normal map, a
        // roughness, a metallic and an occlusion: numbers, which must come back
        // as the numbers that were authored.
        let slot = |k: u32, flat: bool, data: bool| -> (&wgpu::TextureView, &wgpu::Sampler) {
            match self.textures.get(k as usize) {
                Some(t) => (
                    if data { &t.linear_view } else { &t.view },
                    self.samplers.get(&t.sampling.sampler_part()).unwrap_or(&self.neutral_samp),
                ),
                None if flat => (&self.flat_normal_view, &self.neutral_samp),
                None => (&white, &self.neutral_samp),
            }
        };
        make_surface_bind(
            &gpu.device,
            &self.tex_layout,
            "raster-surface-set",
            [
                slot(key[0], false, false),
                slot(key[1], true, true),
                slot(key[2], false, true),
                slot(key[3], false, true),
                slot(key[4], false, true),
                // The emissive map is a colour, stored as a picture is.
                slot(key[5], false, false),
            ],
        )
    }

    /// Whether binding `tex` draws the same as an untextured mesh's own bind:
    /// the shared one-texel white, or a material set that names no picture
    /// and no map (white base, neutral maps). A merged model's slots may mix
    /// these, since every one of them samples the same neutral values.
    pub fn is_plain_white(&self, tex: TexId) -> bool {
        Some(tex) == self.white_tex || self.mat_sets.get(&[u32::MAX; SURFACE_SLOTS]) == Some(&tex)
    }

    /// The project's retro artefacts — the era's look asked for once instead of
    /// on every material (see [`floptle_core::Retro::under`] for the precedence
    /// rule). All-default, the initial value, is the identity.
    ///
    /// Call it once per frame before gathering. A frame setting rather than a
    /// per-draw argument, so no gather can forget it: it moves the neutral
    /// entry, so index 0 means "the project's artefacts, nothing of its own",
    /// and the draws that never name a material — terrain chunks, tilemaps, map
    /// geometry, an untinted primitive — carry the look through the index they
    /// always had. Changing it resets the store, since every interned key was
    /// computed under the old look and the gather refills it this frame.
    pub fn set_retro_defaults(&mut self, retro: floptle_core::Retro) {
        if self.retro_defaults == retro {
            return;
        }
        self.retro_defaults = retro;
        self.reset_extras();
    }

    /// The project's Glass setting: what a material whose refraction is
    /// [`Project`](floptle_core::Refraction::Project) gets. `Solid` until a
    /// caller says otherwise, which is what glass did before the setting.
    /// Changing it resets the store, as [`set_retro_defaults`](Self::set_retro_defaults) does.
    pub fn set_refraction_default(&mut self, r: floptle_core::Refraction) {
        let r = floptle_core::Refraction::Project.under(r);
        if self.refraction_default == r {
            return;
        }
        self.refraction_default = r;
        self.reset_extras();
    }

    /// Empty the extras store back to its neutral entry: every interned key was
    /// computed under the project defaults that just changed, and the gather
    /// refills it this frame.
    fn reset_extras(&mut self) {
        self.mat_ext_cpu.clear();
        self.mat_ext_cpu.extend_from_slice(&self.neutral_extras().lanes());
        self.mat_ext_index.clear();
        self.slot_tables.clear();
        self.mat_ext_dirty = true;
    }

    /// What index 0 holds: a material that sets nothing of its own, under the
    /// project's artefacts.
    fn neutral_extras(&self) -> SurfaceExtras {
        let mut e = SurfaceExtras::default();
        e.retro = e.retro.under(self.retro_defaults);
        e.refraction = e.refraction.under(self.refraction_default);
        e
    }

    /// Intern a [`SurfaceExtras`] and return the index the instance must carry
    /// (see [`MaterialParams::ext_index`]). The neutral set is index 0 and costs
    /// nothing, so a caller can hand this every material unconditionally.
    ///
    /// The project's artefacts are folded in here, before the neutral test, and
    /// the test is against the folded neutral — so a material that sets nothing
    /// still lands on index 0 and still shares one entry with every other.
    /// Entry `ext` dissolving ([`EXT_DISSOLVE`]), on the noise or (`invert`)
    /// its complement: what two LOD bands cross-fading wear, so
    /// the band leaving and the band arriving dissolve into each other in the
    /// opaque pass instead of blending at half alpha each.
    pub fn dithered_extras(&mut self, ext: u32, invert: bool) -> u32 {
        let start = ext as usize * EXT_LANES;
        let Some(Ok(mut lanes)) = self.mat_ext_cpu.get(start..start + EXT_LANES).map(<[[f32; 4]; EXT_LANES]>::try_from)
        else {
            return ext;
        };
        let flags = lanes[1][0] as u32 | EXT_DISSOLVE | if invert { EXT_DITHER_INVERT } else { 0 };
        lanes[1][0] = flags as f32;
        self.push_ext_lanes(lanes)
    }

    /// The surface-extras entry `ext` with its sun shadow off: the same look,
    /// left out of the sun's shadow map. A scatter source whose props cast no
    /// shadow, or none past a distance, draws them through this.
    pub fn shadowless_extras(&mut self, ext: u32) -> u32 {
        let start = ext as usize * EXT_LANES;
        let Some(Ok(mut lanes)) = self.mat_ext_cpu.get(start..start + EXT_LANES).map(<[[f32; 4]; EXT_LANES]>::try_from)
        else {
            return ext;
        };
        lanes[1][0] = (lanes[1][0] as u32 | EXT_NO_CAST) as f32;
        self.push_ext_lanes(lanes)
    }

    /// The surface-extras entry `ext` with its sun shadow fading out between
    /// `from` and `to` metres from the camera: the same look, whole in the
    /// shadow map nearer than `from` and gone from it at `to`, and between them
    /// dropped from a share of the map's texels that follows the distance. A
    /// scatter source's `shadowFade` draws the props near its shadow distance
    /// through this, so their shadows thin out rather than stop at a line.
    /// `ext` unchanged when `to` is not past `from`.
    pub fn cast_fading_extras(&mut self, ext: u32, from: f32, to: f32) -> u32 {
        let start = ext as usize * EXT_LANES;
        let Some(Ok(mut lanes)) = self.mat_ext_cpu.get(start..start + EXT_LANES).map(<[[f32; 4]; EXT_LANES]>::try_from)
        else {
            return ext;
        };
        if to.is_nan() || from.is_nan() || to <= from {
            return ext;
        }
        lanes[3][2] = from.max(0.0);
        lanes[3][3] = to;
        self.push_ext_lanes(lanes)
    }

    pub fn push_surface_extras(&mut self, mut e: SurfaceExtras) -> u32 {
        e.retro = e.retro.under(self.retro_defaults);
        e.refraction = e.refraction.under(self.refraction_default);
        if e == self.neutral_extras() {
            return 0;
        }
        let key = e.key();
        if let Some(&i) = self.mat_ext_index.get(&key) {
            return i;
        }
        let i = (self.mat_ext_cpu.len() / EXT_LANES) as u32;
        self.mat_ext_cpu.extend_from_slice(&e.lanes());
        self.mat_ext_index.insert(key, i);
        self.mat_ext_dirty = true;
        i
    }

    /// Store a merged model's slot table in the extras store and return its
    /// base, which a slotted instance ([`instance_of_slots`]) carries as its
    /// extras index. `starts` is the first vertex of each slot after the
    /// first (so `slots.len() - 1` of them, ascending); `slots` are the slots'
    /// materials, each already holding its own extras index
    /// (`MaterialParams::ext_index`).
    ///
    /// The layout, in extras entries of four lanes:
    /// - the base: a copy of slot 0's extras entry, so every CPU check that
    ///   reads an instance's extras (blend, glass, dither, casts a shadow,
    ///   sway) reads something true for the whole model. The merge rule only
    ///   merges slots that agree on all of those;
    /// - a header: the slot count, then the slots' first vertices as exact
    ///   integers in f32;
    /// - two entries per slot: the six material lanes an instance would carry,
    ///   then the slot's own extras index and its unlit flag.
    ///
    /// `None` past [`MAX_SLOTS`] slots, a start that does not climb, or a
    /// vertex count an f32 cannot hold exactly.
    pub fn push_slot_table(&mut self, starts: &[u32], slots: &[MaterialParams]) -> Option<u32> {
        self.push_slot_table_layered(starts, slots, None)
    }

    /// [`Self::push_slot_table`] for a model drawn through a texture-array
    /// set ([`Self::array_set_for`]): each slot also names the layer each of
    /// its six pictures is in, in the order the set binds them (base,
    /// normal, roughness, metallic, occlusion, emissive). `None` writes
    /// layer 0 everywhere, which is the table `push_slot_table` makes.
    pub fn push_slot_table_layered(&mut self, starts: &[u32], slots: &[MaterialParams], layers: Option<&[[u8; SURFACE_SLOTS]]>) -> Option<u32> {
        if layers.is_some_and(|l| l.len() != slots.len()) {
            return None;
        }
        if slots.is_empty() || slots.len() > MAX_SLOTS || starts.len() + 1 != slots.len() {
            return None;
        }
        if starts.windows(2).any(|w| w[0] >= w[1]) || starts.iter().any(|&s| s == 0 || s >= 1 << 24) {
            return None;
        }
        let mut lanes: Vec<[f32; 4]> = Vec::with_capacity((2 + 2 * slots.len()) * EXT_LANES);
        let base = slots[0].ext_index as usize * EXT_LANES;
        match self.mat_ext_cpu.get(base..base + EXT_LANES) {
            Some(group) => lanes.extend_from_slice(group),
            None => lanes.extend_from_slice(&self.neutral_extras().lanes()),
        }
        let at = |i: usize| starts.get(i).map_or(0.0, |&s| s as f32);
        lanes.push([slots.len() as f32, 0.0, 0.0, 0.0]);
        lanes.push([at(0), at(1), at(2), at(3)]);
        lanes.push([at(4), at(5), at(6), 0.0]);
        lanes.push([0.0; 4]);
        for (i, m) in slots.iter().enumerate() {
            lanes.extend_from_slice(&slot_record(m, layers.map_or([0; SURFACE_SLOTS], |l| l[i])));
        }
        let key: Vec<u32> = lanes.iter().flatten().map(|v| v.to_bits()).collect();
        if let Some(&t) = self.slot_tables.get(&key) {
            return Some(t);
        }
        let t = (self.mat_ext_cpu.len() / EXT_LANES) as u32;
        self.mat_ext_cpu.extend_from_slice(&lanes);
        self.slot_tables.insert(key, t);
        self.mat_ext_dirty = true;
        Some(t)
    }

    /// Whether surfaces with these extras entries take the same road through
    /// the passes, so they can share one instance as a merged model's slots:
    /// the same blend, screen-door and dissolve, the same glass, the same
    /// part in the sun's shadow map, the same shader-surface rule for the
    /// prepass, and the same sway (the sun-map cull reads it off the
    /// instance). Everything else in an entry is read per vertex or per
    /// pixel from the slot's own entry and may differ freely.
    pub fn exts_route_alike(&self, exts: &[u32]) -> bool {
        const ROUTE: u32 = EXT_BLEND | EXT_DITHER_ALPHA | EXT_DISSOLVE | EXT_DITHER_INVERT | EXT_NO_CAST | EXT_SHADED;
        let key = |e: u32| {
            let at = e as usize * EXT_LANES;
            let c = self.mat_ext_cpu.get(at..at + EXT_LANES)?;
            let flags = c[1][0] as u32;
            let glass = c[1][3] > 0.0 && flags & EXT_PHYSICAL != 0;
            Some((flags & ROUTE, glass, c[2][2].to_bits()))
        };
        let Some(first) = exts.first().and_then(|&e| key(e)) else { return false };
        exts.iter().all(|&e| key(e) == Some(first))
    }

    /// Store raw lanes, sharing an entry that already holds the same bits.
    fn push_ext_lanes(&mut self, lanes: [[f32; 4]; EXT_LANES]) -> u32 {
        let mut key = [0u32; EXT_LANES * 4];
        for (k, v) in key.iter_mut().zip(lanes.iter().flatten()) {
            *k = v.to_bits();
        }
        if let Some(&i) = self.mat_ext_index.get(&key) {
            return i;
        }
        let i = (self.mat_ext_cpu.len() / EXT_LANES) as u32;
        self.mat_ext_cpu.extend_from_slice(&lanes);
        self.mat_ext_index.insert(key, i);
        self.mat_ext_dirty = true;
        i
    }

    /// Which surface-extras entries let light through, by index.
    ///
    /// Snapshotted into a `Vec` rather than read through `self` at each test,
    /// because every caller of this is inside a closure that already borrows
    /// `self` for something else.
    fn transmissive_extras(&self) -> Vec<bool> {
        self.mat_ext_cpu
            .as_chunks::<EXT_LANES>().0
            .iter()
            // lane 1 `.w` is transmission; lane 1 `.x` bit 0 is the physical
            // flag, and only the metal-rough model has a refraction term.
            .map(|c| c[1][3] > 0.0 && (c[1][0] as u32) & EXT_PHYSICAL != 0)
            .collect()
    }

    /// Whether surface-extras entry `ext` lets light through: glass, which
    /// its own pass draws ([`Self::draw_transmissive`]).
    pub fn is_transmissive(&self, ext: u32) -> bool {
        let at = ext as usize * EXT_LANES + 1;
        self.mat_ext_cpu.get(at).is_some_and(|c| c[3] > 0.0 && (c[0] as u32) & EXT_PHYSICAL != 0)
    }

    /// Does anything in this draw list let light through it?
    ///
    /// The caller asks before drawing, because the answer decides whether the
    /// frame pays for a refraction pass at all: a scene with no glass in it runs
    /// exactly the passes it always did, with no capture and no second draw.
    pub fn any_transmissive(&self, instances: &[(MeshId, Option<TexId>, InstanceRaw)]) -> bool {
        let t = self.transmissive_extras();
        instances
            .iter()
            .any(|(_, _, raw)| t.get(ext_index_of(raw) as usize).copied().unwrap_or(false))
    }

    /// Where to cut the glass in this frame into depth layers, far first.
    ///
    /// A pane refracts by sampling the picture of everything behind it, taken
    /// before the pane is drawn, so one capture gives one correct layer: the
    /// nearest. Glass is drawn far to near with the picture re-taken between
    /// groups, and every pane samples a scene holding the panes behind it and
    /// none in front — a fish tank's back wall shows through its front.
    ///
    /// The cuts fall at the biggest gaps in the sorted depths: the front and
    /// back of a tank land on opposite sides of a cut, and a row of bottles at
    /// one depth stays together, where their order does not matter.
    ///
    /// Returns the cut distances, descending; `cuts.len() + 1` is the layer
    /// count, and empty means one layer.
    pub fn transmissive_cuts(
        &self,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        skins: &[SkinDraw],
        max_layers: u32,
    ) -> Vec<f32> {
        let glassy = self.transmissive_extras();
        let is_glass =
            |raw: &InstanceRaw| glassy.get(ext_index_of(raw) as usize).copied().unwrap_or(false);
        let mut depths: Vec<f32> = instances
            .iter()
            .map(|(_, _, raw)| raw)
            .chain(skins.iter().map(|d| &d.instance))
            .filter(|raw| is_glass(raw))
            .map(instance_depth)
            .collect();
        let want = max_layers.clamp(1, MAX_GLASS_LAYERS) as usize;
        if want <= 1 || depths.len() < 2 {
            return Vec::new();
        }
        depths.sort_by(|a, b| b.total_cmp(a));
        // The gap below each sorted depth, paired with the midpoint that would
        // split it. Descending order, so `d[i] - d[i + 1]` is the drop.
        let mut gaps: Vec<(f32, f32)> = depths
            .windows(2)
            .map(|w| (w[0] - w[1], (w[0] + w[1]) * 0.5))
            .filter(|(g, _)| *g > 1e-4)
            .collect();
        gaps.sort_by(|a, b| b.0.total_cmp(&a.0));
        gaps.truncate(want - 1);
        let mut cuts: Vec<f32> = gaps.into_iter().map(|(_, at)| at).collect();
        cuts.sort_by(|a, b| b.total_cmp(a));
        cuts
    }

    /// Upload the surface-extras store if it grew since the last pass. Called
    /// from `begin_pass`, so a caller only ever has to `push_surface_extras`.
    fn upload_mat_ext(&mut self, gpu: &Gpu) {
        if !self.mat_ext_dirty {
            return;
        }
        self.mat_ext_dirty = false;
        let needed = self.mat_ext_cpu.len() as u32;
        if needed > self.mat_ext_cap {
            self.mat_ext_cap = needed.next_power_of_two();
            self.mat_ext_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("raster-mat-ext"),
                size: (self.mat_ext_cap as u64) * 16,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.rebuild_globals_bind(&gpu.device);
        }
        gpu.queue.write_buffer(&self.mat_ext_buf, 0, bytemuck::cast_slice(&self.mat_ext_cpu));
    }

    /// The raw texture view of a registered material texture — for editor
    /// passes (the shader-graph preview) that bind scene textures themselves.
    pub fn texture_view(&self, id: TexId) -> Option<&wgpu::TextureView> {
        self.textures.get(id.0 as usize).map(|t| &t.view)
    }

    /// A registered texture as another pass binds it: its view, and a sampler
    /// with the filter and wrap it was registered with. What a screen shader's
    /// texture slot is filled from.
    pub fn texture_binding(&mut self, gpu: &Gpu, id: TexId) -> Option<(wgpu::TextureView, wgpu::Sampler)> {
        self.texture_binding_data(gpu, id, false)
    }

    /// [`Self::texture_binding`], for a slot declared `data` when `data` is
    /// true: the view reads the texture's bytes as stored, not as sRGB.
    pub fn texture_binding_data(&mut self, gpu: &Gpu, id: TexId, data: bool) -> Option<(wgpu::TextureView, wgpu::Sampler)> {
        let t = self.textures.get(id.0 as usize)?;
        let (view, sampling) = (if data { t.linear_view.clone() } else { t.view.clone() }, t.sampling);
        Some((view, self.sampler_for(gpu, sampling)))
    }

    /// A registered texture's pixel dimensions.
    ///
    /// The UI pass needs these for the two things that can't be decided without
    /// knowing the source size: 9-slice (how big an *unstretched* corner is)
    /// and `Contain`/`Cover` aspect fitting. `floptle-ui` is renderer-agnostic
    /// and has no texture registry, so it hands those decisions here.
    /// Make the sun shadow map `size` texels square ([`sun_map_size_for`]),
    /// a settings screen's shadow quality. The map is made again only when
    /// the size changes; it covers the same ground at any size. Returns
    /// whether it was, so the fog pass can be handed the new one
    /// (`Raymarch::set_sun_map`).
    pub fn set_sun_map_size(&mut self, gpu: &Gpu, size: u32) -> bool {
        self.set_sun_map_layout(gpu, size, false)
    }

    /// [`Self::set_sun_map_size`], and room for the near cascade beside the
    /// far map when `near` asks for it (`Globals::sun_near`): the texture is
    /// then two maps wide. Once wide it stays wide until the size changes, so
    /// a frame that draws one view with the cascade and another without (a
    /// stacked layer fitted to a cockpit) does not make the map again every
    /// frame; a single map on a wide texture uses its left half. Returns
    /// whether the map was made again, for `Raymarch::set_sun_map`.
    pub fn set_sun_map_layout(&mut self, gpu: &Gpu, size: u32, near: bool) -> bool {
        let size = sun_map_size_for(size);
        let wide = near || (self.sun_map_wide && size == self.sun_map_size);
        if size == self.sun_map_size && wide == self.sun_map_wide {
            return false;
        }
        let map = sun_depth_texture(&gpu.device, "raster-sun-map", size, if wide { 2 } else { 1 });
        self.sun_map_view = map.create_view(&wgpu::TextureViewDescriptor::default());
        self._sun_map = map;
        self.sun_map_size = size;
        self.sun_map_wide = wide;
        self.rebuild_globals_bind(&gpu.device);
        true
    }

    /// Whether the sun map's texture holds the near cascade beside the far
    /// map ([`Self::set_sun_map_layout`]).
    pub fn sun_map_wide(&self) -> bool {
        self.sun_map_wide
    }

    /// The far map's share of the sun map texture's width, for a pass that
    /// reads it on its own terms (the fog's `fog_sun.w`): 0.5 when the near
    /// cascade sits beside it, else 0, which reads as all of it.
    pub fn sun_map_far_share(&self) -> f32 {
        if self.sun_map_wide { 0.5 } else { 0.0 }
    }

    /// The sun map lanes as this raster's texture can serve them: the far
    /// map's share of the width filled in, and the near cascade switched off
    /// when the texture has no room for it (a caller that never asked for
    /// the wide layout).
    fn sun_map_lanes_for_texture(&self, mut g: Globals) -> Globals {
        g.sun_near_extra[2] = self.sun_map_far_share();
        if !self.sun_map_wide {
            g.sun_near[0] = 0.0;
        }
        g
    }

    /// The sun shadow map's edge in texels.
    pub fn sun_map_size(&self) -> u32 {
        self.sun_map_size
    }

    /// The sun shadow map [`Self::sun_shadow_pass`] draws into, the same
    /// texture every frame: the fog pass reads it (`Raymarch::set_sun_map`).
    pub fn sun_map_view(&self) -> &wgpu::TextureView {
        &self.sun_map_view
    }

    /// The texture behind [`Self::sun_map_view`], for a probe that reads
    /// the map back.
    pub fn sun_map_texture(&self) -> &wgpu::Texture {
        &self._sun_map
    }

    /// The size a texture is measured at, in pixels: what pixels-per-unit
    /// divides, what an image's natural size is. The size of its pixels
    /// ([`Self::texture_pixels`]) unless a logical size was set for it.
    pub fn texture_size(&self, id: TexId) -> Option<[f32; 2]> {
        if let Some(&[w, h]) = self.logical_sizes.get(&id.0) {
            return Some([w as f32, h as f32]);
        }
        self.texture_pixels(id)
    }

    /// How many pixels a texture holds on the GPU, across and down: what a
    /// half-texel inset is measured in.
    pub fn texture_pixels(&self, id: TexId) -> Option<[f32; 2]> {
        self.textures.get(id.0 as usize).map(|t| {
            let s = t._texture.size();
            [s.width as f32, s.height as f32]
        })
    }

    /// Have texture `id` report `size` from [`Self::texture_size`] whatever
    /// its pixels are, or its pixels again with `None`. A vector picture
    /// sets its authored size here, so its pixels can follow the zoom while
    /// every sprite drawn from it keeps its size. Kept across
    /// [`Self::replace_texture`].
    pub fn set_texture_logical_size(&mut self, id: TexId, size: Option<[u32; 2]>) {
        match size {
            Some([w, h]) => {
                self.logical_sizes.insert(id.0, [w.max(1), h.max(1)]);
            }
            None => {
                self.logical_sizes.remove(&id.0);
            }
        }
    }

    /// A 1×1 **white** texture as an ordinary [`TexId`], registered once and
    /// reused.
    ///
    /// The difference between two things a draw needs to be able to say. `None`
    /// means "no override — the mesh's own texture draws", which is right for a
    /// model wearing its imported look. This is the other one: untextured, on
    /// purpose. A node-level Material that supersedes a model's own materials
    /// needs exactly that — otherwise a material with no texture falls back to
    /// the very texture it is replacing, and the model keeps the picture of a
    /// material that is not in effect.
    pub fn white_texture(&mut self, gpu: &Gpu) -> TexId {
        if let Some(id) = self.white_tex {
            return id;
        }
        let id = self.register_texture(
            gpu,
            &TextureData { pixels: vec![255, 255, 255, 255], width: 1, height: 1 },
            TexSampling::default(),
        );
        self.white_tex = Some(id);
        id
    }

    /// Register a standalone material texture (RGBA8) with the given sampling, returning
    /// its handle. Bound per-instance in `draw_scene` to re-texture a shape regardless
    /// of its mesh. Re-registering the same image with new settings returns a fresh id.
    pub fn register_texture(&mut self, gpu: &Gpu, data: &TextureData, sampling: TexSampling) -> TexId {
        let id = TexId(self.textures.len() as u32);
        let bind = self.tex_bind(gpu, data, sampling);
        self.textures.push(bind);
        id
    }

    /// [`Self::register_texture`] for a picture that many models may bring:
    /// the same pixels with the same sampling answer the same id, and the
    /// pixels go to the GPU once, shared with any mesh that wears them as its
    /// own texture. A model's maps come through here, so twenty-five models
    /// pointing at one texture library cost what one does.
    pub fn register_texture_shared(&mut self, gpu: &Gpu, data: &TextureData, sampling: TexSampling) -> TexId {
        let mips = matches!(sampling.filter, TexFilter::SmoothMipmaps);
        let key = (picture_key(data, mips, sampling.coverage), sampling);
        if let Some(&id) = self.shared_textures.get(&key) {
            return id;
        }
        let drop = self.texture_drop;
        let coverage = sampling.coverage;
        let texture = self.mesh_textures.entry(key.0).or_insert_with(|| upload_texture_mips(gpu, data, mips, drop, coverage)).clone();
        let id = TexId(self.textures.len() as u32);
        let bind = self.tex_bind_from(gpu, texture, sampling);
        self.textures.push(bind);
        self.shared_textures.insert(key, id);
        id
    }

    fn tex_bind(&mut self, gpu: &Gpu, data: &TextureData, sampling: TexSampling) -> TexBind {
        let texture = upload_texture_mips(gpu, data, matches!(sampling.filter, TexFilter::SmoothMipmaps), self.texture_drop, sampling.coverage);
        self.tex_bind_from(gpu, texture, sampling)
    }

    fn tex_bind_from(&mut self, gpu: &Gpu, texture: wgpu::Texture, sampling: TexSampling) -> TexBind {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let linear_view = linear_view_of(&texture);
        let sampler = self.sampler_for(gpu, sampling);
        let bind = self.plain_surface_bind(gpu, "raster-material-tex", &view, &sampler);
        TexBind { bind, view, linear_view, sampling, _texture: texture, revision: Default::default() }
    }

    /// Register a texture made elsewhere on the GPU (one a compute shader
    /// writes) as a material texture, drawable anywhere a texture name goes.
    /// `srgb` says the texture can be viewed as sRGB, so what a shader wrote
    /// reads as a picture's bytes do, the same colour an identical PNG would
    /// draw; without it the values are drawn as they are.
    pub fn register_gpu_texture(&mut self, gpu: &Gpu, texture: wgpu::Texture, srgb: bool, sampling: TexSampling) -> TexId {
        // Sampled only: an sRGB view of a texture a shader also writes cannot
        // carry its storage use, and a view takes every use of its texture
        // unless told otherwise.
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            format: srgb.then_some(wgpu::TextureFormat::Rgba8UnormSrgb),
            usage: Some(wgpu::TextureUsages::TEXTURE_BINDING),
            ..Default::default()
        });
        let linear_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = self.sampler_for(gpu, sampling);
        let bind = self.plain_surface_bind(gpu, "raster-gpu-tex", &view, &sampler);
        let id = TexId(self.textures.len() as u32);
        self.textures.push(TexBind { bind, view, linear_view, sampling, _texture: texture, revision: Default::default() });
        id
    }

    /// Let go of a texture's pixels: the slot now holds one transparent pixel,
    /// so anything still drawing with the id draws nothing.
    ///
    /// The id is never handed out again. Material bindings are cached by
    /// texture index, and a reused index would bring a released picture back
    /// under a new name.
    pub fn release_texture(&mut self, gpu: &Gpu, id: TexId) {
        let Some(sampling) = self.textures.get(id.0 as usize).map(|t| t.sampling) else { return };
        if self.white_tex == Some(id) {
            return;
        }
        // A shared picture released by one holder is gone for the rest too,
        // so the next model to bring it uploads it afresh.
        self.shared_textures.retain(|_, t| *t != id);
        self.logical_sizes.remove(&id.0);
        let blank = TextureData { pixels: vec![0; 4], width: 1, height: 1 };
        self.textures[id.0 as usize] = self.tex_bind(gpu, &blank, sampling);
    }

    /// Register a live RENDER-TARGET texture as a material texture (A1): a
    /// `w×h` color texture in the surface format (render attachment + sampled)
    /// with a matching depth buffer. The editor renders a target-camera into
    /// the returned views each frame; any material or UI image whose texture
    /// path resolves to the `TexId` shows the live picture (cockpit screens,
    /// monitors, mirrors). Returned views: (color attachment, depth).
    pub fn register_render_target(
        &mut self,
        gpu: &Gpu,
        w: u32,
        h: u32,
    ) -> (TexId, wgpu::TextureView, wgpu::TextureView) {
        let (w, h) = (w.max(1), h.max(1));
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("raster-render-target"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // The scene format, so every scene pipeline renders into it
            // unchanged — a render target is a second view of the world, drawn
            // by the same passes. It is sampled back as an ordinary material
            // texture, and in linear light either way (an sRGB view decodes on
            // read; a float one was never encoded).
            format: gpu.scene_format(),
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            // An sRGB scene (the headless path) is also read through a linear
            // view, which the texture has to name up front.
            view_formats: if gpu.scene_format() == wgpu::TextureFormat::Rgba8UnormSrgb {
                &[wgpu::TextureFormat::Rgba8Unorm]
            } else {
                &[]
            },
        });
        let view = color.create_view(&wgpu::TextureViewDescriptor::default());
        let attach = color.create_view(&wgpu::TextureViewDescriptor::default());
        let depth = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("raster-render-target-depth"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: Gpu::DEPTH_FORMAT,
            // TEXTURE_BINDING: a target camera draws the window's passes, and the
            // particles read the depth they test against for their soft edges.
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
        // Smooth + clamp: a live feed reads like video, and a screen quad must
        // never tile its edges.
        let sampling = TexSampling { filter: TexFilter::Smooth, wrap: TexWrap::Clamp, ..Default::default() };
        let sampler = self.sampler_for(gpu, sampling);
        let bind = self.plain_surface_bind(gpu, "raster-render-target", &view, &sampler);
        let id = TexId(self.textures.len() as u32);
        let linear_view = linear_view_of(&color);
        self.textures.push(TexBind { bind, view, linear_view, sampling, _texture: color, revision: Default::default() });
        (id, attach, depth_view)
    }

    /// Overwrite a registered texture's pixels in place (same dimensions). For a paint
    /// brush stamping into a per-node texture every dab — re-registering would leak a new
    /// `TexId` per stroke. Dimensions must match what it was registered with; a mismatch or
    /// unknown id is ignored. (No mip regen — paint textures use a plain filter.)
    pub fn update_texture(&self, gpu: &Gpu, id: TexId, data: &TextureData) {
        let Some(t) = self.textures.get(id.0 as usize) else { return };
        t.revision.set(t.revision.get().wrapping_add(1));
        let size = t._texture.size();
        if size.width != data.width || size.height != data.height {
            log::error!("update_texture size mismatch: {}×{} vs {}×{}", size.width, size.height, data.width, data.height);
            return;
        }
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &t._texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &data.pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(data.width * 4),
                rows_per_image: Some(data.height),
            },
            wgpu::Extent3d { width: data.width, height: data.height, depth_or_array_layers: 1 },
        );
    }

    /// Overwrite a rectangular sub-region of a registered texture. The paint brush touches
    /// only the texels under a dab, so re-uploading the whole (up to 2048²) atlas every dab
    /// is wasteful — this uploads just the dirty rect. `pixels` is tightly packed RGBA8,
    /// `w * h * 4` bytes, row-major. `write_texture` (unlike a buffer copy) imposes no
    /// 256-byte row alignment, so `bytes_per_row = w * 4` is fine.
    #[allow(clippy::too_many_arguments)]
    pub fn update_texture_region(&self, gpu: &Gpu, id: TexId, x: u32, y: u32, w: u32, h: u32, pixels: &[u8]) {
        let Some(t) = self.textures.get(id.0 as usize) else { return };
        t.revision.set(t.revision.get().wrapping_add(1));
        let size = t._texture.size();
        if x + w > size.width || y + h > size.height {
            log::error!("update_texture_region out of bounds: {x},{y} {w}×{h} in {}×{}", size.width, size.height);
            return;
        }
        if pixels.len() < (w * h * 4) as usize {
            return;
        }
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &t._texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
    }

    /// Rebuild the group(0) bind group from this Raster's current buffers.
    ///
    /// A bind group holds the buffers it was built from, so every store on
    /// group(0) — the paint blocks, the terrain colors, the three skinning
    /// stores — invalidates it by being re-created when it outgrows itself.
    /// Every one of those growth paths calls this, which is why it takes no
    /// arguments: forgetting one buffer in a nine-argument call is the kind of
    /// mistake that renders as another mesh's colors.
    fn rebuild_globals_bind(&mut self, device: &wgpu::Device) {
        self.globals_bind = make_globals_bind(
            device,
            &self.globals_layout,
            &self.globals_buf,
            &self.vpaint_buf,
            &self.tpaint_buf,
            &self.terrain_pal_view,
            &self.terrain_samp,
            &self.terrain_samp_nearest,
            &self.terrain_slots,
            &self.skin_joints_buf,
            &self.skin_weights_buf,
            &self.skin_palette_buf,
            &self.skin_meta_buf,
            &self.mat_ext_buf,
            &self.sun_map_view,
            &self.sun_samp,
            &self.fine_buf,
        );
        self.globals_bind_sunpass = make_globals_bind(
            device,
            &self.globals_layout,
            &self.globals_buf,
            &self.vpaint_buf,
            &self.tpaint_buf,
            &self.terrain_pal_view,
            &self.terrain_samp,
            &self.terrain_samp_nearest,
            &self.terrain_slots,
            &self.skin_joints_buf,
            &self.skin_weights_buf,
            &self.skin_palette_buf,
            &self.skin_meta_buf,
            &self.mat_ext_buf,
            &self.sun_stub_view,
            &self.sun_samp,
            &self.fine_buf,
        );
        self.globals_bind_sunpass_near = make_globals_bind(
            device,
            &self.globals_layout,
            &self.sun_near_globals_buf,
            &self.vpaint_buf,
            &self.tpaint_buf,
            &self.terrain_pal_view,
            &self.terrain_samp,
            &self.terrain_samp_nearest,
            &self.terrain_slots,
            &self.skin_joints_buf,
            &self.skin_weights_buf,
            &self.skin_palette_buf,
            &self.skin_meta_buf,
            &self.mat_ext_buf,
            &self.sun_stub_view,
            &self.sun_samp,
            &self.fine_buf,
        );
    }

    /// Upload the terrain texture palette (already resized to 256² per layer, same order
    /// as the raymarch's `set_terrain_textures`) and the per-slot nearest bitmask, so meshed
    /// terrain splats textures identically to the old raymarched path. Rebuilds the globals
    /// bind group (the palette texture is recreated).
    pub fn set_terrain_palette(&mut self, gpu: &Gpu, layers: &[TextureData], nearest_mask: u32) {
        let tex = crate::raymarch::make_terrain_array(gpu, layers);
        self.set_terrain_palette_texture(gpu, tex, nearest_mask);
    }

    /// Draw meshed terrain from a palette already on the GPU
    /// ([`crate::TerrainPalette::upload`]), the same array the raymarch is
    /// given, and the per-slot nearest bitmask.
    pub fn set_terrain_palette_texture(&mut self, gpu: &Gpu, tex: wgpu::Texture, nearest_mask: u32) {
        self._terrain_pal = tex;
        self.terrain_pal_view = self._terrain_pal.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        self.rebuild_globals_bind(&gpu.device);
        self.terrain_nearest_mask = nearest_mask;
    }

    /// Write the terrain slot store: slot `i` of the palette is `slots[i]`.
    /// The raymarch reads the same buffer when given it.
    pub fn set_terrain_slots(&self, gpu: &Gpu, slots: &[crate::terrain_slots::TerrainSlotRaw]) {
        crate::terrain_slots::write_slots(&gpu.queue, &self.terrain_slots, slots);
    }

    /// The fine paint's CPU copy: set volumes and pages here, then
    /// [`Self::upload_fine_paint`]. A terrain instance reads volume `k` with
    /// [`MaterialParams::terrain_fine`] = `k + 1`.
    pub fn fine_paint(&mut self) -> &mut crate::fine_paint::FineMirror {
        &mut self.fine
    }

    /// Send what changed in the fine paint to the GPU, making the buffer
    /// again (and the bind groups over it) when it grew.
    pub fn upload_fine_paint(&mut self, gpu: &Gpu) {
        if self.fine.take_grown() {
            self.fine_buf = new_fine_buffer(&gpu.device, self.fine.words().len());
            gpu.queue.write_buffer(&self.fine_buf, 0, bytemuck::cast_slice(self.fine.words()));
            self.rebuild_globals_bind(&gpu.device);
            return;
        }
        for (at, n) in self.fine.take_dirty() {
            gpu.queue.write_buffer(&self.fine_buf, at as u64 * 4, bytemuck::cast_slice(&self.fine.words()[at..at + n]));
        }
    }

    /// The terrain slot store's buffer, for the raymarch to share.
    pub fn terrain_slots_buffer(&self) -> &wgpu::Buffer {
        &self.terrain_slots
    }

    /// The palette texture meshed terrain draws from.
    pub fn terrain_palette_texture(&self) -> &wgpu::Texture {
        &self._terrain_pal
    }

    /// The stored per-slot nearest bitmask, folded into `Globals.terrain_mask.x` at draw
    /// time (the editor sets the palette once, then every frame's globals carry the mask).
    pub fn terrain_nearest_mask(&self) -> u32 {
        self.terrain_nearest_mask
    }

    /// Append a paint block to the store and return its `paint_base` (0 = unpainted).
    /// Blocks are bump-allocated and shared freely: any number of instances may point
    /// at the same base (proposal §9.0 — sharing is just a repeated offset).
    fn alloc_paint(&mut self, gpu: &Gpu, colors: &[[u8; 4]]) -> u32 {
        if colors.is_empty() {
            return 0;
        }
        let base = self.vpaint_cpu.len() as u32;
        // `params.z` packs the base as `base << 1` beside the unlit bit, and f32 only
        // holds integers exactly to 2^24 — past that the offset would silently decode
        // wrong and read another block's colors. Refuse instead of corrupting.
        if (base as u64 + colors.len() as u64) > (1 << 23) {
            log::error!(
                "vertex paint store full ({} verts): this mesh renders unpainted. \
                 The params.z packing holds ~8.3M painted vertices per scene.",
                base
            );
            return 0;
        }
        self.vpaint_cpu.extend(colors.iter().map(|c| u32::from_le_bytes(*c)));

        let needed = (self.vpaint_cpu.len() * 4) as u64;
        if needed > self.vpaint_buf.size() {
            // Grow by powers of two so a scene of many painted meshes doesn't
            // re-create the buffer once per mesh.
            let cap = needed.next_power_of_two();
            self.vpaint_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("raster-vpaint"),
                size: cap,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.rebuild_globals_bind(&gpu.device);
            gpu.queue.write_buffer(&self.vpaint_buf, 0, bytemuck::cast_slice(&self.vpaint_cpu));
        } else {
            // Buffer still fits: push only the new block.
            gpu.queue.write_buffer(
                &self.vpaint_buf,
                (base * 4) as u64,
                bytemuck::cast_slice(&self.vpaint_cpu[base as usize..]),
            );
        }
        base
    }

    /// Allocate a paint block of `count` vertices filled with `fill`, returning its
    /// base (0 on failure). This is how the brush gives a node its own paint, separate
    /// from whatever its mesh imported with.
    pub fn paint_alloc(&mut self, gpu: &Gpu, count: u32, fill: [u8; 4]) -> u32 {
        self.alloc_paint(gpu, &vec![fill; count as usize])
    }

    /// Allocate a paint block seeded from existing colors — the copy half of
    /// copy-on-write (proposal §9.0): forking a shared block, or duplicating a node.
    pub fn paint_alloc_from(&mut self, gpu: &Gpu, colors: &[[u8; 4]]) -> u32 {
        self.alloc_paint(gpu, colors)
    }

    /// Read one vertex's painted color out of the CPU mirror.
    pub fn paint_get(&self, base: u32, i: u32) -> [u8; 4] {
        self.vpaint_cpu
            .get((base + i) as usize)
            .map_or([255; 4], |c| c.to_le_bytes())
    }

    /// Write one vertex's color to the CPU mirror. The GPU does not see this until
    /// [`Raster::paint_flush`] — a brush dab touches many vertices, and one upload per
    /// dab beats one per vertex.
    pub fn paint_set(&mut self, base: u32, i: u32, c: [u8; 4]) {
        if let Some(slot) = self.vpaint_cpu.get_mut((base + i) as usize) {
            *slot = u32::from_le_bytes(c);
        }
    }

    /// Upload the vertex range `lo..=hi` of a block. Partial by design: re-uploading a
    /// whole 100k-vertex block per dab would be pure waste (the same reason terrain
    /// tracks a dirty sub-box).
    pub fn paint_flush(&self, gpu: &Gpu, base: u32, lo: u32, hi: u32) {
        let (s, e) = ((base + lo) as usize, (base + hi) as usize + 1);
        if s >= e || e > self.vpaint_cpu.len() {
            return;
        }
        gpu.queue.write_buffer(
            &self.vpaint_buf,
            (s * 4) as u64,
            bytemuck::cast_slice(&self.vpaint_cpu[s..e]),
        );
    }

    /// Copy a block out of the CPU mirror — the undo snapshot, and the source for a
    /// copy-on-write fork.
    pub fn paint_block(&self, base: u32, count: u32) -> Vec<[u8; 4]> {
        (0..count).map(|i| self.paint_get(base, i)).collect()
    }

    /// Overwrite a whole block and upload it — how undo/redo restores a stroke.
    pub fn paint_restore(&mut self, gpu: &Gpu, base: u32, colors: &[[u8; 4]]) {
        for (i, c) in colors.iter().enumerate() {
            self.paint_set(base, i as u32, *c);
        }
        if !colors.is_empty() {
            self.paint_flush(gpu, base, 0, colors.len() as u32 - 1);
        }
    }

    // ---- GPU skinning ---------------------------------------------
    //
    // Three moving parts, on two different clocks:
    //
    //   * per ASSET, once: `register_skin` uploads a part's per-vertex joint slots
    //     and weights. They belong to the bind pose and never change.
    //   * per frame, per skinned draw: `push_skin_pose` appends that draw's bone
    //     palette. A pose is a frame's worth of data, so the store is rebuilt from
    //     scratch each frame rather than diffed.
    //   * at draw time: `SkinDraw`s go through the `vs_skin` pipelines, which read
    //     both stores through the draw's index in the meta table.
    //
    // The bind pose is read-only and the pose is per instance, so N characters
    // of one model are one draw call; a CPU path would need a private vertex
    // buffer per entity.

    /// Upload one skinned part's per-vertex joint slots + weights and return its
    /// base in the skinning stores (0 = nothing uploaded).
    ///
    /// Call once per part when the model is imported. `joints` and `weights` are
    /// parallel to the part's vertex array, in the same order the index buffer
    /// addresses — which is what makes `skin_base + vertex_index` correct.
    pub fn register_skin(&mut self, gpu: &Gpu, joints: &[[u16; 4]], weights: &[[f32; 4]]) -> u32 {
        let n = joints.len().min(weights.len());
        if n == 0 {
            return 0;
        }
        let base = self.skin_attr_len;
        // The base rides `n0.w`, an f32 instance lane, which holds integers
        // exactly only to 2^24. Past that the offset would silently decode wrong
        // and read another mesh's weights — a character wearing another
        // character's deformation. Refuse instead.
        if base as u64 + n as u64 > (1 << 23) {
            log::error!(
                "skinning store full ({base} verts): this part falls back to the CPU skin. \
                 The n0.w instance lane holds ~8.3M skinned vertices per scene."
            );
            return 0;
        }
        let j: Vec<[u32; 4]> =
            joints[..n].iter().map(|v| [v[0] as u32, v[1] as u32, v[2] as u32, v[3] as u32]).collect();
        self.skin_attr_len += n as u32;
        let needed = self.skin_attr_len as u64 * 16;
        // Grow both stores together — they are parallel, and one base indexes both.
        if needed > self.skin_joints_buf.size() {
            let cap = needed.next_power_of_two();
            for (buf, label) in [
                (&mut self.skin_joints_buf, "raster-skin-joints"),
                (&mut self.skin_weights_buf, "raster-skin-weights"),
            ] {
                let grown = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: cap,
                    usage: wgpu::BufferUsages::STORAGE
                        | wgpu::BufferUsages::COPY_DST
                        | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                });
                let old = std::mem::replace(buf, grown);
                let mut enc = gpu.device.create_command_encoder(&Default::default());
                enc.copy_buffer_to_buffer(&old, 0, buf, 0, old.size());
                gpu.queue.submit([enc.finish()]);
            }
            self.rebuild_globals_bind(&gpu.device);
        }
        gpu.queue.write_buffer(&self.skin_joints_buf, base as u64 * 16, bytemuck::cast_slice(&j));
        gpu.queue.write_buffer(
            &self.skin_weights_buf,
            base as u64 * 16,
            bytemuck::cast_slice(&weights[..n]),
        );
        base
    }

    /// Start a fresh frame's poses. Call once per frame, before gathering draws —
    /// every pass of that frame (prepass, color, mask, render targets) then reads
    /// the same table, which is what keeps a character's silhouette and its depth
    /// agreeing with what shades.
    pub fn begin_skin_frame(&mut self) {
        self.skin_palette_cpu.clear();
        self.skin_meta_cpu.clear();
        self.skin_palette_dirty = true;
    }

    /// How many poses the table holds: one per skinned draw since the last
    /// [`begin_skin_frame`](Self::begin_skin_frame). A number that climbs from
    /// frame to frame is a host that never began one.
    pub fn skin_pose_count(&self) -> usize {
        self.skin_meta_cpu.len()
    }

    /// Append one draw's pose and return its index (what [`SkinDraw::pose`] wants).
    ///
    /// `fallback` is the part's own node matrix — what a vertex with no weights
    /// deforms by, matching the importer's zero-weight pad. `palette` is one
    /// `nodeWorld · inverseBind` per joint slot.
    pub fn push_skin_pose(&mut self, skin_base: u32, fallback: Mat4, palette: &[Mat4]) -> u32 {
        let idx = self.skin_meta_cpu.len() as u32;
        let pbase = self.skin_palette_cpu.len() as u32;
        self.skin_palette_cpu.push(fallback.to_cols_array_2d());
        self.skin_palette_cpu.extend(palette.iter().map(|m| m.to_cols_array_2d()));
        self.skin_meta_cpu.push([skin_base, pbase, 0, 0]);
        self.skin_palette_dirty = true;
        idx
    }

    /// Push this frame's poses to the GPU, at most once per frame. Called at the
    /// top of every pass that draws, so whichever runs first pays for it.
    fn upload_skin_frame(&mut self, gpu: &Gpu) {
        if !self.skin_palette_dirty {
            return;
        }
        self.skin_palette_dirty = false;
        if self.skin_palette_cpu.is_empty() {
            return;
        }
        let mut rebuild = false;
        let want = (self.skin_palette_cpu.len() * 64) as u64;
        if want > self.skin_palette_buf.size() {
            self.skin_palette_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("raster-skin-palette"),
                size: want.next_power_of_two(),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            rebuild = true;
        }
        let want_meta = (self.skin_meta_cpu.len() * 16) as u64;
        if want_meta > self.skin_meta_buf.size() {
            self.skin_meta_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("raster-skin-meta"),
                size: want_meta.next_power_of_two(),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            rebuild = true;
        }
        if rebuild {
            self.rebuild_globals_bind(&gpu.device);
        }
        gpu.queue.write_buffer(
            &self.skin_palette_buf,
            0,
            bytemuck::cast_slice(&self.skin_palette_cpu),
        );
        gpu.queue.write_buffer(&self.skin_meta_buf, 0, bytemuck::cast_slice(&self.skin_meta_cpu));
    }

    /// Open a pass: publish its globals and make sure this frame's bone palettes
    /// have reached the GPU.
    ///
    /// Every pass that binds `globals_bind` goes through here, and that is the
    /// point rather than a tidiness: the skinning stores hang off that bind
    /// group, so a pass which sets its globals without this one still draws —
    /// silently, and with the previous frame's pose. The depth prepass did
    /// exactly that: it primed depth (and the raymarch's per-pixel march cap)
    /// from where the character was last frame, so this frame's triangles
    /// depth-failed against their own stale silhouette and flickered.
    fn begin_pass(&mut self, gpu: &Gpu, globals: Globals) {
        let mut globals = self.sun_map_lanes_for_texture(globals);
        globals.debug[0] = self.debug_view.lane();
        globals.debug[1] = if self.physical_light_matched { 1.0 } else { 0.0 };
        gpu.queue.write_buffer(&self.globals_buf, 0, bytemuck::bytes_of(&globals));
        self.upload_skin_frame(gpu);
        self.upload_mat_ext(gpu);
    }

    /// A skinned draw's instance data with its pose index stamped into the lane
    /// `vs_skin` reads it from — so no caller has to know which lane that is.
    fn skin_instance(d: &SkinDraw) -> InstanceRaw {
        let mut raw = d.instance;
        raw.normal_mat[0][3] = d.pose as f32;
        raw
    }

    /// Group the skinned draws `keep` accepts by (mesh, texture), appending their
    /// instance data to `raws` — the same bucketing the unskinned lists get, so
    /// twenty copies of one character are still one draw call.
    /// `.flsl` draws, plain and skinned, whose shader passes `keep`, bucketed
    /// by (mesh, texture, binding, skinned).
    fn bucket_flsl(
        &self,
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
        raws: &mut Vec<InstanceRaw>,
        keep: impl Fn(&FlslShader) -> bool,
    ) -> Vec<FlslBucket> {
        self.bucket_flsl_where(flsl, skins, raws, |sh, _| keep(sh))
    }

    /// [`Self::bucket_flsl`], with the draw's own instance in the question.
    fn bucket_flsl_where(
        &self,
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
        raws: &mut Vec<InstanceRaw>,
        keep: impl Fn(&FlslShader, &InstanceRaw) -> bool,
    ) -> Vec<FlslBucket> {
        view_plan::bucket_flsl_by(flsl, skins, raws, |bind, raw| {
            self.flsl_bindings
                .get(bind.0 as usize)
                .and_then(|b| self.flsl_shaders.get(b.shader.0 as usize))
                .is_some_and(|sh| keep(sh, raw))
        })
    }

    /// Skinned draws that wear no `.flsl` — those go through their shader's
    /// own skinned pipeline ([`Self::bucket_flsl`]). The selection mask, which
    /// draws a silhouette and no surface, takes them all with
    /// [`Self::bucket_all_skins`].
    fn bucket_skins(
        &self,
        skins: &[SkinDraw],
        raws: &mut Vec<InstanceRaw>,
        keep: impl Fn(&InstanceRaw) -> bool,
    ) -> Vec<(usize, Option<u32>, u32, u32)> {
        self.bucket_skins_where(skins, raws, |d| d.flsl.is_none() && keep(&d.instance))
    }

    fn bucket_all_skins(
        &self,
        skins: &[SkinDraw],
        raws: &mut Vec<InstanceRaw>,
    ) -> Vec<(usize, Option<u32>, u32, u32)> {
        self.bucket_skins_where(skins, raws, |_| true)
    }

    fn bucket_skins_where(
        &self,
        skins: &[SkinDraw],
        raws: &mut Vec<InstanceRaw>,
        keep: impl Fn(&SkinDraw) -> bool,
    ) -> Vec<(usize, Option<u32>, u32, u32)> {
        view_plan::bucket_skins_by(skins, raws, keep)
    }

    /// The paint block a registered mesh owns, or 0 if it imported unpainted.
    /// Instances of the same mesh SHARE this base — one block, N instances, still
    /// one draw call.
    pub fn mesh_paint_base(&self, id: MeshId) -> u32 {
        self.meshes.get(id.0 as usize).map_or(0, |m| m.paint_base)
    }

    // ---- Dynamic meshes ------------------------------------------------------------
    //
    // Terrain chunks are the first citizen: geometry that is re-extracted (surface nets
    // over the sparse SDF) whenever a brush dirties a chunk, then again at a coarser
    // stride when it crosses an LOD ring. They are ordinary `MeshId`s on purpose — that
    // way chunks flow through the depth prepass, the instance bucketing, `.flsl`
    // materials, the selection mask and field shadows with no parallel plumbing at all.
    // The only differences live behind `RegisteredMesh::dynamic`: buffers with headroom,
    // a rewritable index count, and a paired terrain-color block.

    /// Allocate (or re-use) a terrain-color block of exactly `cap` vertices, returning
    /// its base. Growth copies the live prefix on the GPU, so nothing is mirrored on
    /// the CPU. Returns 0 if `cap` is 0 or the store's f32-exact range is exhausted.
    ///
    /// Every block has one more word in front of it, at `base - 1`: the first
    /// vertex of its slot's range in the geometry arena, which the shader takes
    /// off `vertex_index` ([`Self::write_tpaint_first`]).
    fn tpaint_alloc(&mut self, gpu: &Gpu, cap: u32) -> u32 {
        if cap == 0 {
            return 0;
        }
        // Exact-capacity re-use: freed blocks come back at the capacity they left with,
        // so this never fragments (and `slot_cap`'s size classes keep the hit rate high).
        if let Some(v) = self.tpaint_free.get_mut(&cap)
            && let Some(base) = v.pop()
        {
            return base;
        }
        // The word in front of the block, then the block.
        let base = self.tpaint_len + 1;
        // The base rides `n0.w` as a plain f32 — exact only to 2^24. Refuse rather than
        // silently decode to a neighbouring block's colors (the vpaint rule, same reason).
        if base as u64 + cap as u64 > (1 << 24) {
            log::error!(
                "terrain color store full ({base} verts): these chunks render untinted. \
                 The n0.w lane holds ~16.7M terrain vertices per scene."
            );
            return 0;
        }
        let needed = (self.tpaint_len as u64 + cap as u64 + 1) * 4;
        if needed > self.tpaint_buf.size() {
            // A card out of video memory for a bigger store keeps the one it
            // has: these chunks draw untinted, as when the store is full,
            // and it is said once rather than raised as a device error.
            let Some(new_buf) = gpu.try_create_buffer(&wgpu::BufferDescriptor {
                label: Some("raster-tpaint"),
                size: needed.next_power_of_two(),
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }) else {
                if !self.tpaint_refused_said {
                    self.tpaint_refused_said = true;
                    log::warn!(
                        "terrain colours: the GPU is out of video memory to grow the colour store past {:.1} MiB; \
                         chunks that do not fit draw untinted. Said once.",
                        self.tpaint_buf.size() as f64 / 1048576.0
                    );
                }
                return 0;
            };
            let mut enc = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("tpaint-grow") });
            enc.copy_buffer_to_buffer(&self.tpaint_buf, 0, &new_buf, 0, self.tpaint_buf.size());
            gpu.queue.submit([enc.finish()]);
            self.tpaint_buf = new_buf;
            self.rebuild_globals_bind(&gpu.device);
        }
        self.tpaint_len += cap + 1;
        base
    }

    /// The group(1) bind every mesh without a picture of its own shares:
    /// the default white picture, crisp sampling and the neutral maps. Made
    /// once. Nothing it holds is ever replaced (the default picture lives as
    /// long as the raster, and crisp sampling is not one anisotropy remakes),
    /// so one bind stays right for every such mesh.
    fn default_surface_bind(&mut self, gpu: &Gpu) -> wgpu::BindGroup {
        if let Some(b) = &self.default_surface_bind {
            return b.clone();
        }
        let view = self.default_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = self.sampler_for(gpu, TexSampling::default());
        let b = self.plain_surface_bind(gpu, "raster-default-tex", &view, &sampler);
        self.default_surface_bind = Some(b.clone());
        b
    }

    /// Write the word in front of colour block `tpaint_base`: the first vertex
    /// of the slot's arena range (0 for a slot with buffers of its own), which
    /// `vertex_index` counts from and the shader takes off it.
    fn write_tpaint_first(gpu: &Gpu, tpaint: &wgpu::Buffer, tpaint_base: u32, arena: Option<&ArenaRange>) {
        if tpaint_base == 0 {
            return;
        }
        let first = arena.map_or(0, |r| r.v_off);
        gpu.queue.write_buffer(tpaint, (tpaint_base as u64 - 1) * 4, bytemuck::bytes_of(&first));
    }

    /// Geometry for a dynamic slot of `cap_verts`/`cap_indices`: a range in
    /// the shared arena when it is on, the slot has a colour block
    /// (`tpaint_base`) and a page can hold it, else buffers of its own. When
    /// a page had to grow, every slot on it takes up the page's new buffers
    /// here.
    ///
    /// Only a slot with a colour block goes in: in the arena `vertex_index`
    /// counts from the page, and the word in front of the colour block is
    /// how the shader counts from the slot again. A slot without one (a
    /// sprite, a tile map, a painted blockout's atlas) may be drawn with
    /// vertex paint, read by `vertex_index` with nothing to correct it, so
    /// it keeps buffers of its own. Terrain chunks and decals all have one.
    fn place_dynamic(&mut self, gpu: &Gpu, cap_verts: u32, cap_indices: u32, tpaint_base: u32) -> (GpuMesh, Option<ArenaRange>) {
        if self.empty_geom.is_none() {
            let mesh = GpuMesh::with_capacity(gpu, 1, 1);
            self.empty_geom = Some((mesh.vbuf, mesh.ibuf));
        }
        let (range, grown) =
            if self.use_arena && tpaint_base != 0 { self.arena.alloc(gpu, cap_verts, cap_indices, None) } else { (None, None) };
        if let Some(page) = grown {
            self.refresh_page(page);
        }
        let Some(range) = range else {
            return (GpuMesh::with_capacity(gpu, cap_verts, cap_indices), None);
        };
        let (vbuf, ibuf) = self.arena.buffers(range.page);
        (GpuMesh { vbuf: vbuf.clone(), ibuf: ibuf.clone(), index_count: 0, first_index: range.i_off }, Some(range))
    }

    /// Every slot on arena page `page` takes up its buffers, made new when
    /// it grew.
    fn refresh_page(&mut self, page: u32) {
        let (vbuf, ibuf) = self.arena.buffers(page);
        for m in &mut self.meshes {
            if m.dynamic.as_ref().and_then(|d| d.arena).is_some_and(|r| r.page == page) {
                m.gpu_mesh.vbuf = vbuf.clone();
                m.gpu_mesh.ibuf = ibuf.clone();
            }
        }
    }

    /// Give memory back from the geometry arena: when a page has emptied
    /// to under a quarter, or the pages hold well over what is live and
    /// one page's slots fit in the others ([`geom_arena::GeomArena::victim`]),
    /// move its slots to other pages, up to [`ARENA_MOVE_BUDGET`] bytes a
    /// call, and let the page go once the last one has left. Call it once a
    /// frame; terrain streaming does. A frame after nothing in the arena
    /// changed and there was nothing to move costs one compare. Returns the
    /// bytes moved.
    ///
    /// A move is a GPU copy of the slot's vertices into its new range, its
    /// indices written again offset by the new first vertex, and the word
    /// in front of its colour block set to that vertex. The ranges are all
    /// taken before any copy is recorded, so a page that grows to take them
    /// is copied before the slots' vertices land in it.
    pub fn maintain_geometry(&mut self, gpu: &Gpu) -> u64 {
        // A page with no slot in it goes first: one left empty would read
        // as the emptiest page of all and be chosen every frame, with
        // nothing in it to move, and nothing else would ever be compacted.
        self.arena.drop_empty();
        // Nothing taken, given back or let go since the last look found
        // nothing to move: nothing to move now either. A player standing
        // still costs this compare a frame.
        if self.compact_idle == Some(self.arena.changes) {
            return 0;
        }
        // Every arena slot by page, largest first: power-of-two blocks
        // taken largest first pack a page with no gaps.
        let mut by_page: HashMap<u32, Vec<(usize, ArenaRange)>> = HashMap::new();
        for (i, m) in self.meshes.iter().enumerate() {
            if let Some(r) = m.dynamic.as_ref().and_then(|d| d.arena) {
                by_page.entry(r.page).or_default().push((i, r));
            }
        }
        for v in by_page.values_mut() {
            v.sort_by_key(|&(i, r)| (std::cmp::Reverse(r.v_cap), i));
        }
        let caps: HashMap<u32, Vec<(u32, u32)>> =
            by_page.iter().map(|(&p, v)| (p, v.iter().map(|&(_, r)| (r.v_cap, r.i_cap)).collect())).collect();
        let Some(geom_arena::Victim { page: victim, new_pages }) = self.arena.victim(&caps) else {
            self.compact_idle = Some(self.arena.changes);
            return 0;
        };
        let vb = geom_arena::VERTEX_BYTES;
        // This call's share of the victim's slots.
        let on_victim = by_page.remove(&victim).unwrap_or_default();
        let mut chosen: Vec<(usize, ArenaRange)> = Vec::new();
        let mut moved = 0u64;
        for (i, old) in on_victim {
            if moved >= self.move_budget {
                break;
            }
            let d = self.meshes[i].dynamic.as_ref().expect("a dynamic slot");
            moved += d.verts as u64 * vb + d.indices.len() as u64 * 4;
            chosen.push((i, old));
        }
        // First into pages that already have the room; then, for what is
        // left, one page sized to what is left, so a page started here
        // always takes a slot; then wherever the arena finds room. A page
        // emptied because the others can take its slots grows one of them
        // instead, as the victim's dry run did, and starts none.
        let mut moves: Vec<(usize, ArenaRange, ArenaRange)> = Vec::new();
        let mut left: Vec<(usize, ArenaRange)> = Vec::new();
        let order = self.arena.fullest_first(victim);
        for (i, old) in chosen {
            if !new_pages {
                let (new, grown) = self.arena.place(gpu, old.v_cap, old.i_cap, &order);
                if let Some(p) = grown {
                    self.refresh_page(p);
                }
                match new {
                    Some(new) => moves.push((i, old, new)),
                    None => break,
                }
                continue;
            }
            match self.arena.alloc_existing(old.v_cap, old.i_cap, &order) {
                Some(new) => moves.push((i, old, new)),
                None => left.push((i, old)),
            }
        }
        if !left.is_empty() {
            let (v, ix) = left.iter().fold((0u32, 0u32), |(v, ix), (_, r)| (v.saturating_add(r.v_cap), ix.saturating_add(r.i_cap)));
            // A card out of room for the new page leaves those slots where
            // they are: the page empties less this time, and nothing breaks.
            let page = self.arena.new_page(gpu, v, ix);
            for (i, old) in left {
                let Some(page) = page else { break };
                let new = match self.arena.alloc_in(page, old.v_cap, old.i_cap) {
                    Some(new) => Some(new),
                    None => {
                        let (new, grown) = self.arena.alloc(gpu, old.v_cap, old.i_cap, Some(victim));
                        if let Some(p) = grown {
                            self.refresh_page(p);
                        }
                        new
                    }
                };
                let Some(new) = new else { break };
                moves.push((i, old, new));
            }
        }
        // Taken now: the slots record their new ranges before any copy.
        for &(i, _, new) in &moves {
            if let Some(d) = self.meshes[i].dynamic.as_mut() {
                d.arena = Some(new);
            }
        }
        let moved: u64 = moves
            .iter()
            .map(|&(i, _, _)| {
                let d = self.meshes[i].dynamic.as_ref().expect("a dynamic slot");
                d.verts as u64 * vb + d.indices.len() as u64 * 4
            })
            .sum();
        let mut enc = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("arena-compact") });
        for &(i, old, new) in &moves {
            let d = self.meshes[i].dynamic.as_ref().expect("a dynamic slot");
            let (verts, tpaint_base) = (d.verts, d.tpaint_base);
            let indices = std::mem::take(&mut self.meshes[i].dynamic.as_mut().expect("a dynamic slot").indices);
            if verts > 0 {
                let (src, _) = self.arena.buffers(old.page);
                let (dst, _) = self.arena.buffers(new.page);
                enc.copy_buffer_to_buffer(src, old.v_off as u64 * vb, dst, new.v_off as u64 * vb, verts as u64 * vb);
            }
            self.arena.write_indices(gpu, &new, &indices);
            Self::write_tpaint_first(gpu, &self.tpaint_buf, tpaint_base, Some(&new));
            let (vbuf, ibuf) = self.arena.buffers(new.page);
            let (vbuf, ibuf) = (vbuf.clone(), ibuf.clone());
            let m = &mut self.meshes[i];
            m.gpu_mesh.vbuf = vbuf;
            m.gpu_mesh.ibuf = ibuf;
            m.gpu_mesh.first_index = new.i_off;
            if let Some(d) = m.dynamic.as_mut() {
                d.indices = indices;
            }
        }
        gpu.queue.submit([enc.finish()]);
        // The old ranges go back last: the copies above read them.
        for &(_, old, _) in &moves {
            self.arena.free(old);
        }
        self.arena.moved += moved;
        moved
    }

    /// What a dynamic slot draws with once its arena range is gone: nothing,
    /// through buffers that hold no page alive.
    fn empty_geometry(&self) -> GpuMesh {
        let (vbuf, ibuf) = self.empty_geom.as_ref().expect("made with the first dynamic slot");
        GpuMesh { vbuf: vbuf.clone(), ibuf: ibuf.clone(), index_count: 0, first_index: 0 }
    }

    /// Put new coloured dynamic slots (terrain chunks, decals) in the shared
    /// geometry arena (on by default), or give each buffers of its own as
    /// before. Slots made earlier keep what they have until they are resized.
    /// A debug switch, for tests that compare the two.
    pub fn set_geometry_arena(&mut self, on: bool) {
        self.use_arena = on;
    }

    /// Move at most `bytes` of slot geometry a [`Self::maintain_geometry`]
    /// call (it always finishes the slot it is on). For tests that want to
    /// watch compaction spread over several calls.
    pub fn set_geometry_move_budget(&mut self, bytes: u64) {
        self.move_budget = bytes;
    }

    /// Hold an arena page to at most `verts` vertices and `indices` indices
    /// (rounded up to a power of two, at least a first page's size, at most
    /// the device's). For tests that want several pages without filling a
    /// page of the usual size; pages made earlier keep their size.
    pub fn set_geometry_page_limit(&mut self, verts: u32, indices: u32) {
        self.arena.limit_pages(verts, indices);
    }

    /// The shared geometry arena: what it holds and what has moved through it.
    pub fn geometry_arena_stats(&self) -> GeometryArenaStats {
        GeometryArenaStats {
            pages: self.arena.pages(),
            bytes: self.arena.bytes(),
            live: self.arena.live_bytes(),
            written: self.arena.written,
            moved: self.arena.moved,
            refused: self.arena.refused,
        }
    }

    /// Hold the geometry arena's pages to `bytes` in all, refusing a page or
    /// a growth past it as a card out of video memory would (`None` lifts
    /// it). For tests of what a full card does: slots that do not fit keep
    /// buffers of their own and draw as before.
    pub fn set_geometry_vram_cap(&mut self, bytes: Option<u64>) {
        self.arena.cap_vram(bytes);
    }

    /// The GPU memory meshes `ids` really hold, for a memory budget: the
    /// buffers of the ones that own theirs, and for the ones in the shared
    /// arena their share of the pages, slack and fragmentation included
    /// (their ranges' share of the arena's live bytes, times what the pages
    /// hold). Counted for every mesh in the arena, the shares add up to the
    /// pages. [`Self::mesh_gpu_bytes`] is one mesh's own capacity instead.
    pub fn mesh_gpu_held(&self, ids: impl IntoIterator<Item = MeshId>) -> u64 {
        let (mut own, mut ranges) = (0u64, 0u64);
        for id in ids {
            let Some(m) = self.meshes.get(id.0 as usize) else { continue };
            match m.dynamic.as_ref().and_then(|d| d.arena) {
                Some(r) => ranges += r.v_cap as u64 * geom_arena::VERTEX_BYTES + r.i_cap as u64 * 4,
                None => own += m.gpu_mesh.vbuf.size() + m.gpu_mesh.ibuf.size(),
            }
        }
        let live = self.arena.live_bytes();
        if live == 0 {
            return own;
        }
        own + (ranges as u128 * self.arena.bytes() as u128 / live as u128) as u64
    }

    /// Create a dynamic mesh slot sized for `verts`/`indices` (with headroom) and, when
    /// `colored`, its paired terrain-color block. The slot draws nothing until
    /// [`replace_dynamic`](Self::replace_dynamic) fills it.
    pub fn register_dynamic(
        &mut self,
        gpu: &Gpu,
        verts: u32,
        indices: u32,
        colored: bool,
    ) -> MeshId {
        let cap_verts = slot_cap(verts);
        let cap_indices = slot_cap(indices);
        let tpaint_cap = if colored { cap_verts } else { 0 };
        let tpaint_base = self.tpaint_alloc(gpu, tpaint_cap);
        let (gpu_mesh, arena) = self.place_dynamic(gpu, cap_verts, cap_indices, tpaint_base);
        let slot = DynSlot { cap_verts, cap_indices, tpaint_base, tpaint_cap, arena, verts: 0, indices: Vec::new() };

        // Every slot binds the same white picture the same way, so they all
        // share one bind: a run of chunks then binds it once, not per chunk.
        let tex_bind = self.default_surface_bind(gpu);
        let mesh = RegisteredMesh {
            gpu_mesh,
            tex_bind,
            sampling: TexSampling::default(),
            _texture: None,
            paint_base: 0,
            dynamic: Some(slot),
            reach: 0.0,
        };
        match self.dyn_free.pop() {
            Some(i) => {
                self.meshes[i as usize] = mesh;
                MeshId(i)
            }
            None => {
                self.meshes.push(mesh);
                MeshId(self.meshes.len() as u32 - 1)
            }
        }
    }

    /// Rewrite a dynamic slot's geometry (and, if it has one, its terrain-color block).
    /// Returns `false` — leaving the slot untouched — when `id` is not a dynamic slot;
    /// data that outgrows the slot's capacity re-creates its buffers in place (logged,
    /// because steady-state sculpting is meant never to hit it).
    pub fn replace_dynamic(&mut self, gpu: &Gpu, id: MeshId, data: &MeshData) -> bool {
        let Some(m) = self.meshes.get(id.0 as usize) else { return false };
        let Some(slot) = m.dynamic.as_ref() else { return false };
        let (nv, ni) = (data.vertices.len() as u32, data.indices.len() as u32);
        // An empty mesh keeps a token slot: a mesh that draws nothing (a
        // chunk another draw stands in for) holds no buffers to speak of.
        let cap = |n: u32| if nv == 0 && ni == 0 { EMPTY_SLOT_CAP } else { slot_cap(n) };
        let (cap_verts, cap_indices) = (cap(nv), cap(ni));
        // A slot also shrinks once its mesh needs a quarter of it or less: a
        // terrain chunk meshed whole beside the player and coarse once they
        // have gone kept the whole one's buffers, and walking a kilometre held
        // hundreds of megabytes the ground no longer drew. The detail rings'
        // own hysteresis keeps a chunk on a ring's edge from swapping back and
        // forth, so a slot resized is a chunk that really did change detail.
        let outgrew = nv > slot.cap_verts || ni > slot.cap_indices;
        let shrinks = cap_verts.saturating_mul(SLOT_SHRINK) <= slot.cap_verts
            && cap_indices.saturating_mul(SLOT_SHRINK) <= slot.cap_indices;
        if outgrew || shrinks {
            log::debug!(
                "terrain chunk slot resized ({} → {} verts / {} → {} indices)",
                slot.cap_verts,
                cap_verts,
                slot.cap_indices,
                cap_indices
            );
            // The color block is sized to the slot, so it regrows with it: hand the old
            // one back to the free-list (it is re-usable at its own capacity) and take a
            // new one. Skipping this is exactly the leak the separate store exists to stop.
            let (old_base, old_cap, colored, old_arena) =
                (slot.tpaint_base, slot.tpaint_cap, slot.tpaint_base != 0, slot.arena);
            if old_base != 0 {
                self.tpaint_free.entry(old_cap).or_default().push(old_base);
            }
            let tpaint_cap = if colored { cap_verts } else { 0 };
            let tpaint_base = self.tpaint_alloc(gpu, tpaint_cap);
            // Its old range goes back first, so the new one can take its place.
            if let Some(r) = old_arena {
                self.arena.free(r);
            }
            let (gpu_mesh, arena) = self.place_dynamic(gpu, cap_verts, cap_indices, tpaint_base);
            let m = &mut self.meshes[id.0 as usize];
            m.gpu_mesh = gpu_mesh;
            m.dynamic = Some(DynSlot { cap_verts, cap_indices, tpaint_base, tpaint_cap, arena, verts: 0, indices: Vec::new() });
        }

        let m = &mut self.meshes[id.0 as usize];
        let arena = m.dynamic.as_ref().and_then(|d| d.arena);
        match &arena {
            // Only this slot's range is written: nothing else in the page moves.
            Some(r) => {
                if !self.arena.write(gpu, r, data) {
                    return false;
                }
                m.gpu_mesh.index_count = data.indices.len() as u32;
                if let Some(d) = m.dynamic.as_mut() {
                    d.verts = data.vertices.len() as u32;
                    d.indices.clear();
                    d.indices.extend_from_slice(&data.indices);
                }
            }
            None => {
                if !m.gpu_mesh.write(gpu, data) {
                    return false;
                }
            }
        }
        m.reach = mesh_reach(&data.vertices);
        let slot = m.dynamic.as_ref().expect("dynamic slot");
        Self::write_tpaint_first(gpu, &self.tpaint_buf, slot.tpaint_base, arena.as_ref());
        if slot.tpaint_base != 0
            && let Some(colors) = data.colors.as_ref()
        {
            // A short/long stream would tint the wrong vertices — the `register` rule.
            if colors.len() != data.vertices.len() {
                log::error!(
                    "chunk color stream is {} long but has {} vertices — ignoring the color",
                    colors.len(),
                    data.vertices.len()
                );
            } else if !colors.is_empty() {
                let packed: Vec<u32> = colors.iter().map(|c| u32::from_le_bytes(*c)).collect();
                gpu.queue.write_buffer(
                    &self.tpaint_buf,
                    (slot.tpaint_base as u64) * 4,
                    bytemuck::cast_slice(&packed),
                );
            }
        }
        true
    }

    /// Return a dynamic slot (and its color block) to the free-lists. The `MeshId` is
    /// recycled by a later `register_dynamic`, so callers must drop it here: terrain
    /// owns its chunk ids exclusively, which is what makes that safe.
    pub fn free_dynamic(&mut self, id: MeshId) {
        let Some(m) = self.meshes.get_mut(id.0 as usize) else { return };
        let Some(slot) = m.dynamic.take() else { return };
        if slot.tpaint_base != 0 {
            self.tpaint_free.entry(slot.tpaint_cap).or_default().push(slot.tpaint_base);
        }
        if let Some(r) = slot.arena {
            // Its range goes back, and it lets go of the page, so a page
            // emptied by a planet unloading is freed.
            self.arena.free(r);
            let empty = self.empty_geometry();
            self.meshes[id.0 as usize].gpu_mesh = empty;
        }
        let m = &mut self.meshes[id.0 as usize];
        m.gpu_mesh.index_count = 0; // stop drawing immediately, even before re-use
        if !self.dyn_free.contains(&id.0) {
            self.dyn_free.push(id.0);
        }
    }

    /// Let go of an upload-once mesh's vertex and index buffers. The id stays
    /// taken and draws nothing, so a stale handle is harmless; only the GPU
    /// memory comes back. Its vertex-paint block, if it had one, is not
    /// reclaimed. A dynamic slot goes back to its free-list instead.
    pub fn release_mesh(&mut self, gpu: &Gpu, id: MeshId) {
        if self.meshes.get(id.0 as usize).is_some_and(|m| m.dynamic.is_some()) {
            return self.free_dynamic(id);
        }
        let Some(m) = self.meshes.get_mut(id.0 as usize) else { return };
        m.gpu_mesh = GpuMesh::with_capacity(gpu, 1, 1);
        m.gpu_mesh.index_count = 0;
    }

    /// The terrain-color base a dynamic slot owns (0 = none) — goes in
    /// [`MaterialParams::terrain_paint_base`] for that chunk's instance.
    pub fn dyn_paint_base(&self, id: MeshId) -> u32 {
        self.meshes
            .get(id.0 as usize)
            .and_then(|m| m.dynamic.as_ref())
            .map_or(0, |s| s.tpaint_base)
    }

    /// Bytes mesh `id`'s vertex and index buffers hold on the GPU: their
    /// capacity, which for a dynamic slot is more than it draws. 0 for a mesh
    /// that is not there. For a slot in the shared arena, the range it holds
    /// there: one chunk's own capacity, which is what a chunk shrinking
    /// gives back to the arena, not what the pages hold (they keep their
    /// slack and fragmentation). A memory budget reads
    /// [`Self::mesh_gpu_held`].
    pub fn mesh_gpu_bytes(&self, id: MeshId) -> u64 {
        self.meshes.get(id.0 as usize).map_or(0, |m| match m.dynamic.as_ref().and_then(|d| d.arena) {
            // Its share of the arena: the range it holds.
            Some(r) => r.v_cap as u64 * std::mem::size_of::<Vertex>() as u64 + r.i_cap as u64 * 4,
            None => m.gpu_mesh.vbuf.size() + m.gpu_mesh.ibuf.size(),
        })
    }

    /// Bytes the terrain color store currently holds on the GPU (for budget probes).
    pub fn tpaint_bytes(&self) -> u64 {
        self.tpaint_buf.size()
    }

    /// Upload a mesh and its base-color texture (or `None` for a white default),
    /// returning its handle. The mesh's own texture uses the default (crisp) sampling.
    /// `data.colors`, if present, becomes the mesh's shared vertex-paint block.
    pub fn register(&mut self, gpu: &Gpu, data: &MeshData, texture: Option<&TextureData>) -> MeshId {
        self.register_sampled(gpu, data, texture, TexSampling::default())
    }

    /// [`Self::register`], with the mesh's own texture sampled as `sampling`.
    ///
    /// The filter has to be known here rather than set afterwards, because a
    /// trilinear filter needs a mip chain and the chain is built from the
    /// pixels at upload: [`Self::set_mesh_sampling`] can only rebind what was
    /// uploaded, and asked for mipmaps on a single-level texture it sampled the
    /// one level there was, so far textures shimmered exactly as before.
    pub fn register_sampled(
        &mut self,
        gpu: &Gpu,
        data: &MeshData,
        texture: Option<&TextureData>,
        sampling: TexSampling,
    ) -> MeshId {
        self.register_reserving(gpu, data, texture, sampling, 0)
    }

    /// Register a mesh that will be rewritten in place
    /// ([`Self::rewrite_mesh`]): as [`Self::register`], with room in its
    /// index buffer for `index_capacity` indices, so its triangle count can
    /// later rise that far without a new buffer.
    pub fn register_rewritable(&mut self, gpu: &Gpu, data: &MeshData, index_capacity: usize) -> MeshId {
        self.register_reserving(gpu, data, None, TexSampling::default(), index_capacity)
    }

    fn register_reserving(
        &mut self,
        gpu: &Gpu,
        data: &MeshData,
        texture: Option<&TextureData>,
        sampling: TexSampling,
        index_capacity: usize,
    ) -> MeshId {
        let id = MeshId(self.meshes.len() as u32);
        let gpu_mesh = GpuMesh::upload_reserving(gpu, data, index_capacity);
        // A short/long color stream would silently misalign paint against geometry —
        // drop it rather than paint the wrong vertices.
        let paint_base = match data.colors.as_ref() {
            Some(c) if c.len() == data.vertices.len() => self.alloc_paint(gpu, c),
            Some(c) => {
                log::error!(
                    "mesh color stream is {} long but has {} vertices — ignoring the paint",
                    c.len(),
                    data.vertices.len()
                );
                0
            }
            None => 0,
        };

        let mips = matches!(sampling.filter, TexFilter::SmoothMipmaps);
        let owned = texture.map(|t| self.mesh_texture(gpu, t, mips, sampling.coverage));
        // A mesh with no texture of its own keeps the shared default's crisp
        // sampling, as `set_mesh_sampling` always left it, and so binds
        // exactly what every other such mesh binds: the one shared bind.
        let sampling = if owned.is_some() { sampling } else { TexSampling::default() };
        let tex_bind = match owned.as_ref() {
            Some(tex) => {
                let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
                let sampler = self.sampler_for(gpu, sampling);
                self.plain_surface_bind(gpu, "raster-mesh-tex", &view, &sampler)
            }
            None => self.default_surface_bind(gpu),
        };

        self.meshes.push(RegisteredMesh {
            gpu_mesh,
            tex_bind,
            sampling,
            _texture: owned,
            paint_base,
            dynamic: None,
            reach: mesh_reach(&data.vertices),
        });
        id
    }

    /// The GPU copy of a model's picture: the one already there when another
    /// mesh brought the same pixels, otherwise a new one. With and without a
    /// mip chain are two copies: the same pixels sampled two ways.
    fn mesh_texture(&mut self, gpu: &Gpu, t: &TextureData, mips: bool, coverage: AlphaCoverage) -> wgpu::Texture {
        let drop = self.texture_drop;
        self.mesh_textures.entry(picture_key(t, mips, coverage)).or_insert_with(|| upload_texture_mips(gpu, t, mips, drop, coverage)).clone()
    }

    /// Texture quality, a settings screen's "texture quality": 0 keeps every
    /// picture whole, 1 halves a mipmapped picture's sides on its way to the
    /// GPU (a quarter of the memory), 2 quarters them. Only mipmapped
    /// pictures, the ones drawn smooth into the distance, are cut: a pixel-art
    /// sprite or a UI image has no smaller picture to stand for it, and is
    /// never larger than it must be. Nothing is cut below 256 texels a side.
    /// What is already on the GPU stays; pictures brought from now on use the
    /// new quality (a driver re-registers the ones it wants changed with
    /// [`Self::replace_texture`]).
    pub fn set_texture_quality(&mut self, drop: u32) {
        let drop = drop.min(2);
        if drop != self.texture_drop {
            self.texture_drop = drop;
            // The cached copies are at the old quality.
            self.mesh_textures.clear();
            self.shared_textures.clear();
            self.pools.forget_layers();
        }
    }

    /// The texture quality [`Self::set_texture_quality`] set.
    pub fn texture_quality(&self) -> u32 {
        self.texture_drop
    }

    /// 2D lighting quality, a settings screen's "lighting quality" for a flat
    /// scene: 0 High (as authored), 1 Medium, 2 Low. The G-buffer the lights
    /// are added from is peeled in up to three layers so that what a soft edge
    /// or a see-through sprite lets through is lit too: High fills all three,
    /// Medium and Low two (the third only ever shows where two soft edges
    /// overlap). Low also spaces the shadow march's samples twice as far apart
    /// as the Lighting node asks. A sprite's own colour and every light stay.
    ///
    /// **Low keeps the second layer.** With the front layer alone, the share
    /// of a pixel a soft edge lets through stayed unlit: one pixel, at the
    /// composite's resolution, round every lit sprite and along every seam
    /// where two stitched pictures overlap. Under a dark sky or a bright lamp
    /// it read as a line drawn round the art, and at a low render scale the
    /// upscale made it several screen pixels wide. The second fill costs
    /// little beside that: its shading runs only on those edge pixels.
    pub fn set_light2d_quality(&mut self, quality: u32) {
        self.light2d_quality = quality.min(2);
    }

    /// Whether the frame about to be drawn has fog or an atmosphere over its
    /// surfaces ([`crate::RaymarchGlobals::surface_fog`]). Without either,
    /// buckets whose instances are all unlit draw through the unlit pipelines
    /// (`fs_unlit`), which leave both out; with either, or until a host says,
    /// everything draws through `fs`.
    pub fn set_surface_fog(&mut self, on: bool) {
        self.surface_fog = on;
    }

    /// Whether the lean builds may draw: the sprite shader (`fs_unlit`) for
    /// buckets that qualify, and `.flsl` materials with the fog compiled out,
    /// in frames without fog. On by default; off draws everything through the
    /// full shaders, the way to compare the two or to rule the lean ones out
    /// when something looks wrong. The colour pass's counts
    /// ([`EncodeStats::shader_paths`]) give `forced` as the reason then.
    pub fn set_lean_shaders(&mut self, on: bool) {
        self.lean_shaders = on;
    }

    /// What [`Self::set_lean_shaders`] set.
    pub fn lean_shaders(&self) -> bool {
        self.lean_shaders
    }

    /// Which shader a colour-pass bucket draws through: `None` for the lean
    /// one, else why the full one. Forced, then fog, then what the bucket
    /// holds ([`lean_blocker`]).
    fn bucket_path(&self, raws: &[InstanceRaw], b: &(usize, Option<u32>, u32, u32)) -> Option<FullWhy> {
        if !self.lean_shaders {
            Some(FullWhy::Forced)
        } else if self.surface_fog {
            Some(FullWhy::Fog)
        } else {
            lean_blocker(raws, b)
        }
    }

    /// Why a bucket that cannot be lean whatever it holds (`fixed`: skinned,
    /// primed, in an array) drew full: forced or fog when either applies,
    /// else what the bucket holds would have kept it full anyway, else
    /// `fixed`.
    fn fixed_path(&self, raws: &[InstanceRaw], b: &(usize, Option<u32>, u32, u32), fixed: FullWhy) -> FullWhy {
        self.bucket_path(raws, b).unwrap_or(fixed)
    }

    /// Whether a `.flsl` material draws its build with the fog compiled out.
    fn flsl_fogless(&self) -> bool {
        self.lean_shaders && !self.surface_fog
    }

    /// The 2D lighting quality [`Self::set_light2d_quality`] set.
    pub fn light2d_quality(&self) -> u32 {
        self.light2d_quality
    }

    /// Put new pixels under texture `id`, keeping its sampling: every material
    /// and image drawing with the id draws them from the next frame. How a
    /// driver brings a picture to a new texture quality.
    pub fn replace_texture(&mut self, gpu: &Gpu, id: TexId, data: &TextureData) {
        let Some(sampling) = self.textures.get(id.0 as usize).map(|t| t.sampling) else { return };
        self.textures[id.0 as usize] = self.tex_bind(gpu, data, sampling);
        self.repool_replaced(gpu, id, data);
    }

    /// [`Self::replace_texture`] with the picture's levels worked out ahead
    /// ([`PreparedTexture`]), so the frame only hands bytes to the GPU: the
    /// way to bring many pictures to a new texture quality without stopping
    /// a frame to filter each one. The same bytes land as `replace_texture`
    /// writes. `false`, and nothing changed, when the levels were prepared
    /// for another quality or another sampling than the texture has now.
    pub fn replace_texture_prepared(&mut self, gpu: &Gpu, id: TexId, prepared: &PreparedTexture) -> bool {
        let Some(sampling) = self.textures.get(id.0 as usize).map(|t| t.sampling) else { return false };
        let mips = matches!(sampling.filter, TexFilter::SmoothMipmaps);
        if mips != prepared.mips || (mips && (prepared.drop != self.texture_drop || prepared.coverage != sampling.coverage)) {
            return false;
        }
        let Some(&(w0, h0, _)) = prepared.levels.first() else { return false };
        let texture = picture_texture(gpu, w0, h0, prepared.levels.len() as u32);
        write_levels(gpu, &texture, 0, &prepared.levels);
        self.textures[id.0 as usize] = self.tex_bind_from(gpu, texture, sampling);
        self.repool_replaced_levels(gpu, id, &prepared.levels);
        true
    }

    /// The bytes every picture on the GPU holds, mip chains included, each
    /// counted once however many materials share it: material textures,
    /// model pictures and render targets.
    // A texture hashes and compares by its id, which never changes, whatever
    // its insides do.
    #[allow(clippy::mutable_key_type)]
    pub fn texture_bytes(&self) -> u64 {
        let mut seen: std::collections::HashSet<&wgpu::Texture> = std::collections::HashSet::new();
        let mut total = 0u64;
        let all = self
            .textures
            .iter()
            .map(|t| &t._texture)
            .chain(self.mesh_textures.values())
            .chain(self.meshes.iter().filter_map(|m| m._texture.as_ref()));
        for t in all {
            if seen.insert(t) {
                total += texture_size_bytes(t);
            }
        }
        total
    }

    /// The bytes texture `id` holds on the GPU, its mip chain included.
    pub fn texture_bytes_of(&self, id: TexId) -> u64 {
        self.textures.get(id.0 as usize).map_or(0, |t| texture_size_bytes(&t._texture))
    }

    /// How many mip levels mesh `id`'s own texture has; `None` without one.
    pub fn mesh_texture_mips(&self, id: MeshId) -> Option<u32> {
        self.meshes.get(id.0 as usize)?._texture.as_ref().map(|t| t.mip_level_count())
    }

    /// How many distinct model pictures are on the GPU.
    pub fn mesh_texture_count(&self) -> usize {
        self.mesh_textures.len()
    }

    /// The bytes those pictures hold on the GPU.
    pub fn mesh_texture_bytes(&self) -> u64 {
        self.mesh_textures
            .values()
            .map(|t| {
                (0..t.mip_level_count())
                    .map(|l| u64::from((t.width() >> l).max(1)) * u64::from((t.height() >> l).max(1)) * 4)
                    .sum::<u64>()
            })
            .sum()
    }

    /// Re-derive a registered mesh's texture bind group with different sampling —
    /// how a model's EMBEDDED textures pick a filter after registration (loose
    /// image assets go through `register_texture`'s settings instead). No-op for
    /// meshes without their own texture (the shared default stays crisp).
    pub fn set_mesh_sampling(&mut self, gpu: &Gpu, id: MeshId, sampling: TexSampling) {
        let sampler = self.sampler_for(gpu, sampling);
        let Some(tex) = self.meshes.get(id.0 as usize).and_then(|m| m._texture.as_ref()) else {
            return;
        };
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bind = self.plain_surface_bind(gpu, "raster-mesh-tex", &view, &sampler);
        if let Some(m) = self.meshes.get_mut(id.0 as usize) {
            m.tex_bind = bind;
            m.sampling = sampling;
        }
    }

    /// Clone a registered mesh into a new slot with its own vertex buffer, sharing
    /// the source's index buffer, texture bind group, and paint block. Made for CPU
    /// vertex skinning: each entity instancing a skinned part gets a private buffer
    /// to bake its pose into, so two characters sharing a model never fight over
    /// one buffer. The new vertex buffer starts uninitialized — the caller must
    /// `update_mesh_vertices` before the first draw (skinning does, every frame).
    pub fn clone_mesh(&mut self, gpu: &Gpu, src: MeshId) -> Option<MeshId> {
        let m = self.meshes.get(src.0 as usize)?;
        // A slot in the shared arena has no buffer of its own to copy the
        // size of; nothing clones one (skinned parts are upload-once meshes).
        if m.dynamic.as_ref().is_some_and(|d| d.arena.is_some()) {
            return None;
        }
        let vbuf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("mesh-verts-skin-variant"),
            size: m.gpu_mesh.vbuf.size(),
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let clone = RegisteredMesh {
            gpu_mesh: GpuMesh {
                vbuf,
                ibuf: m.gpu_mesh.ibuf.clone(),
                index_count: m.gpu_mesh.index_count,
                first_index: m.gpu_mesh.first_index,
            },
            tex_bind: m.tex_bind.clone(),
            sampling: m.sampling,
            // The same picture as the source (a handle, not a copy), so the
            // clone's bind can be made again over a new sampler.
            _texture: m._texture.clone(),
            paint_base: m.paint_base,
            dynamic: None,
            // Its vertices are a pose the CPU writes every frame.
            reach: f32::INFINITY,
        };
        let id = MeshId(self.meshes.len() as u32);
        self.meshes.push(clone);
        Some(id)
    }

    /// Rewrite a registered mesh in place: new vertices, new vertex colours
    /// and new triangles, any of the three, written into the buffers the
    /// mesh already has. Nothing is allocated and nothing is rebound: the
    /// mesh keeps its id, its texture binding and its block in the colour
    /// store, and every instance drawing it draws the new values from the
    /// next pass on. The writes are queued together, so no frame sees some
    /// of them.
    ///
    /// The mesh must be able to hold what it is given, or it is left
    /// untouched and the reason is returned: `vertices` the same count it
    /// was registered with, `colors` one a vertex on a mesh registered with
    /// colours, `indices` no more than its index buffer has room for
    /// ([`Self::register_rewritable`]). No indices at all is a mesh that
    /// draws nothing for now.
    pub fn rewrite_mesh(
        &mut self,
        gpu: &Gpu,
        id: MeshId,
        vertices: Option<&[Vertex]>,
        colors: Option<&[[u8; 4]]>,
        indices: Option<&[u32]>,
    ) -> Result<(), String> {
        let Some(m) = self.meshes.get(id.0 as usize) else {
            return Err("there is no such mesh".into());
        };
        // A slot in the shared arena would be written over its page's start.
        if m.dynamic.as_ref().is_some_and(|d| d.arena.is_some()) {
            return Err("a terrain chunk slot is rewritten with replace_dynamic".into());
        }
        let held = (m.gpu_mesh.vbuf.size() / std::mem::size_of::<Vertex>() as u64) as usize;
        if let Some(v) = vertices
            && v.len() != held
        {
            return Err(format!("{} vertices for a mesh of {held}", v.len()));
        }
        if let Some(c) = colors {
            if m.paint_base == 0 {
                return Err("vertex colours for a mesh registered without any".into());
            }
            if c.len() != held {
                return Err(format!("{} vertex colours for a mesh of {held} vertices", c.len()));
            }
        }
        if let Some(i) = indices {
            let room = (m.gpu_mesh.ibuf.size() / 4) as usize;
            if i.len() > room {
                return Err(format!("{} indices for a mesh with room for {room}", i.len()));
            }
        }
        let paint_base = m.paint_base;
        if let Some(c) = colors {
            self.paint_restore(gpu, paint_base, c);
        }
        let m = &mut self.meshes[id.0 as usize];
        if let Some(v) = vertices {
            gpu.queue.write_buffer(&m.gpu_mesh.vbuf, 0, bytemuck::cast_slice(v));
            m.reach = mesh_reach(v);
        }
        if let Some(i) = indices {
            if !i.is_empty() {
                gpu.queue.write_buffer(&m.gpu_mesh.ibuf, 0, bytemuck::cast_slice(i));
            }
            m.gpu_mesh.index_count = i.len() as u32;
        }
        self.mesh_rewrites += 1;
        Ok(())
    }

    /// How many times [`Self::rewrite_mesh`] has written a mesh in place.
    pub fn mesh_rewrites(&self) -> u64 {
        self.mesh_rewrites
    }

    /// How many indices mesh `id` draws now.
    pub fn mesh_index_count(&self, id: MeshId) -> u32 {
        self.meshes.get(id.0 as usize).map_or(0, |m| m.gpu_mesh.index_count)
    }

    /// Mesh `id`'s vertex and index buffers: what a test holds "rewritten in
    /// place, nothing allocated" against.
    pub fn mesh_buffers(&self, id: MeshId) -> Option<(&wgpu::Buffer, &wgpu::Buffer)> {
        self.meshes.get(id.0 as usize).map(|m| (&m.gpu_mesh.vbuf, &m.gpu_mesh.ibuf))
    }

    /// Re-upload a registered mesh's vertex data in place (its buffer is `COPY_DST`).
    /// Used by CPU vertex skinning to push each frame's deformed vertices. `verts` must
    /// have the same length the mesh was registered with (the index buffer is unchanged);
    /// a mismatch or unknown id is ignored.
    pub fn update_mesh_vertices(&self, gpu: &Gpu, id: MeshId, verts: &[Vertex]) {
        // A slot in the shared arena would be written over its page's start.
        if let Some(m) = self.meshes.get(id.0 as usize).filter(|m| m.dynamic.as_ref().is_none_or(|d| d.arena.is_none())) {
            gpu.queue.write_buffer(&m.gpu_mesh.vbuf, 0, bytemuck::cast_slice(verts));
        }
    }

    fn ensure_instances(&mut self, gpu: &Gpu, count: u32) {
        if count <= self.instance_cap {
            return;
        }
        // A new buffer holds nothing: whatever plan was in the old one is gone.
        self.instances_gen += 1;
        let cap = count.next_power_of_two();
        self.instance_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("raster-instances"),
            size: (cap as u64) * std::mem::size_of::<InstanceRaw>() as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.instance_cap = cap;
    }

    /// Render the given instances (bucketed by mesh) into a single-channel mask as
    /// solid 1.0 — the selected object's silhouette, for the selection-outline post
    /// pass. Clears the mask first; no depth, no culling (the full screen silhouette).
    pub fn draw_mask(
        &mut self,
        gpu: &Gpu,
        mask: &wgpu::TextureView,
        globals: Globals,
        instances: &[(MeshId, InstanceRaw)],
        skins: &[SkinDraw],
    ) {
        let bucket_t = floptle_core::profile::Span::new();
        self.begin_pass(gpu, globals);

        let mut raws: Vec<InstanceRaw> = Vec::with_capacity(instances.len());
        let mut buckets: Vec<(usize, u32, u32)> = Vec::new();
        for (mesh_idx, members) in
            group_by_key(instances.iter().map(|(id, raw)| (id.0 as usize, *raw)))
        {
            let start = raws.len() as u32;
            raws.extend_from_slice(&members);
            buckets.push((mesh_idx, start, members.len() as u32));
        }
        // The silhouette must hug the POSE. Under the CPU path the outline had to
        // reach for the entity's private baked buffer to manage it; here it is the
        // same skinned pipeline the character shades with.
        let skin_buckets = self.bucket_all_skins(skins, &mut raws);
        self.ensure_instances(gpu, 1);
        self.encode_frame.bucket_records += raws.len() as u32;
        self.write_instances(gpu, &raws);
        self.note_bucket(bucket_t);

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster-mask") });
        let rec = floptle_core::profile::Span::new();
        let counts;
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("raster-mask"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: mask,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.pipeline(&mut rp, &self.mask_pipeline);
            b.group(&mut rp, 0, &self.globals_bind);
            b.vertex(&mut rp, 1, &self.instance_buf);
            // The silhouette binds no picture, so only the geometry is set.
            for (mesh_idx, start, count) in buckets {
                b.geometry(&mut rp, &self.meshes[mesh_idx].gpu_mesh, start, count);
            }
            if !skin_buckets.is_empty() {
                b.pipeline(&mut rp, &self.skin_mask_pipeline);
                for (mesh_idx, _, start, count) in skin_buckets {
                    b.geometry(&mut rp, &self.meshes[mesh_idx].gpu_mesh, start, count);
                }
            }
            counts = b.n;
        }
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
    }

    /// Clear the given color + depth targets and draw every instance, bucketed by
    /// mesh so each mesh issues one instanced `draw_indexed` with its own texture
    /// bound. The targets are passed in (rather than hard-wired to the swapchain) so
    /// the scene can render either straight to the window or into a low-res retro
    /// buffer; `color` must use the surface format and `depth` the depth format.
    /// `field`: the raymarch pass's [`field_bind`](crate::Raymarch::field_bind) so
    /// meshes receive field shadows + SDF AO — or `None` for a standalone draw
    /// (previews, probes) where every field effect is simply off.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_scene(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        globals: Globals,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        clear: Option<[f64; 4]>,
        field: Option<&wgpu::BindGroup>,
    ) {
        self.draw_scene_with(gpu, color, depth, globals, instances, &[], &[], clear, field);
    }

    /// [`draw_scene`](Self::draw_scene) plus custom-shader draws: flsl
    /// instances bucket by (mesh, texture, binding) and draw in the same pass —
    /// opaque-phase shaders right after the built-in opaque bucket (before
    /// transparency), blended ones last.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_scene_with(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        globals: Globals,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
        clear: Option<[f64; 4]>,
        field: Option<&wgpu::BindGroup>,
    ) {
        let mut plan = self.plan_view(instances, flsl, skins);
        self.draw_scene_planned(gpu, color, depth, globals, &mut plan, clear, field);
    }

    /// [`Self::draw_scene_with`] from a plan made by [`Self::plan_view`],
    /// which the sun map and the prepass may already have drawn from: the
    /// same buckets in the same order, with nothing sorted or uploaded again
    /// while the plan is still in the instance buffer.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_scene_planned(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        globals: Globals,
        plan: &mut ViewPlan,
        clear: Option<[f64; 4]>,
        field: Option<&wgpu::BindGroup>,
    ) {
        let bucket_t = floptle_core::profile::Span::new();
        self.begin_pass(gpu, globals);
        let blended_here = !std::mem::take(&mut self.blended_deferred);

        // Clear when we own the frame; Load when a prior pass (raymarch) already
        // filled the color + depth targets, so the two compose in one depth buffer.
        //
        // A frame whose depth the prepass primed keeps that depth even when it
        // clears the colour: clearing it threw the priming away, and every
        // hidden layer of a field of cut-out grass cards was shaded, however
        // many lay behind the nearest (Solar's Earth meadow: about 3 ms).
        let primed = std::mem::take(&mut self.depth_primed) && self.keep_primed_depth;
        self.last_pass_kept_primed_depth = primed && clear.is_some();
        let (color_load, depth_load) = match clear {
            Some(c) => (
                wgpu::LoadOp::Clear(wgpu::Color { r: c[0], g: c[1], b: c[2], a: c[3] }),
                if primed { wgpu::LoadOp::Load } else { wgpu::LoadOp::Clear(1.0) },
            ),
            None => (wgpu::LoadOp::Load, wgpu::LoadOp::Load),
        };

        // The plan holds the buckets (`ViewPlan::build`): opaque and
        // transparent apart, packed into one instance list, so the
        // transparent ones render last, blended, in first-appearance order.
        self.make_resident(gpu, plan, 0);
        let raws = &plan.records;
        let opaque_buckets = &plan.opaque;
        let transparent_buckets = &plan.transparent;
        let skin_opaque = &plan.skin_opaque;
        let skin_blended = &plan.skin_blended;
        // Buckets bound to a texture-array set draw through the array build
        // (`array_passes`): opaque ones after the rest, blended ones in their
        // place in the back-to-front order.
        let arrays = self.pools.array_ids.clone();
        let in_array = |b: &(usize, Option<u32>, u32, u32)| b.1.is_some_and(|t| arrays.contains(&t));
        let (array_opaque, opaque_buckets): (Vec<_>, Vec<_>) = opaque_buckets.iter().copied().partition(in_array);
        let want_arrays = !array_opaque.is_empty() || transparent_buckets.iter().any(in_array);

        // flsl buckets: (mesh, texture, binding) — phase comes from the SHADER
        // (its blend declaration), not the instance alpha.
        // A shader that shows the scene behind it waits for that scene to be
        // captured, when the host says it will be. Leaving whole buckets out
        // keeps the rest in the order they would have had alone.
        let deferred = self.scene_readers_deferred;
        let here = |b: &&FlslBucket| !(deferred && plan.class.get(b.2 as usize).copied().flatten().is_some_and(|c| c.reads_scene));
        let flsl_opaque: Vec<FlslBucket> = plan.flsl_opaque.iter().filter(here).copied().collect();
        let flsl_blended: Vec<FlslBucket> = plan.flsl_blended.iter().filter(here).copied().collect();
        self.note_bucket(bucket_t);

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster") });
        let mut equal_buckets;
        let mut equal_terrain;
        let rec = floptle_core::profile::Span::new();
        let counts;
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("raster"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: color_load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations { load: depth_load, store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.group(&mut rp, 0, &self.globals_bind);
            b.group(&mut rp, 2, field.unwrap_or(&self.empty_field_bind));
            b.vertex(&mut rp, 1, &self.instance_buf);
            let array_passes = want_arrays.then(|| self.array_passes(gpu));
            // The opaque buckets are exactly those the prepass drew (the
            // plan's depth lists start with them), so once it primed this depth they draw where it
            // stands and nowhere else, each visible pixel shaded once.
            //
            // A raymarch pass in between (this pass then loads the colour)
            // writes depth only where its matter wins the test against the
            // primed depth: in front of a mesh, the mesh is hidden and EQUAL
            // rightly fails; behind it, nothing is written and the prepass
            // depth stands. Raster terrain is no exception. Where the march
            // stored a depth nearer than the ground, the ordinary LessEqual
            // test failed the ground there too, so the two tests reject the
            // same fragments. And the field does not march meshed terrain at
            // all: its volumes are shadow and AO only (`w = 3`), so no marched
            // surface of its own lands a hair nearer than the ground.
            //
            // A chunk still dissolving in keeps the ordinary test, for the
            // 0.35 s it takes. Its holes are pixels the prepass left unprimed,
            // and the march may draw there, through the hole: matter touching
            // the ground stores, at the contact, a depth the depth buffer
            // cannot tell from the ground's own, and EQUAL, with the
            // dissolve compiled out, shades the ground back into the hole.
            // A slab of dissolving terrain with a blob sunk into it showed
            // it at one pixel. A whole generated planet, every chunk settled,
            // draws EQUAL, and its lighting pass falls from 9.3 ms to 3 ms
            // (`terrain_shades_once_under_raymarched_matter` holds both).
            let equal = primed && self.use_primed_pipeline;
            let terrain = |b: &(usize, Option<u32>, u32, u32)| raws.get(b.2 as usize).is_some_and(is_terrain);
            let is_fading = |b: &(usize, Option<u32>, u32, u32)| {
                terrain(b) && raws.get(b.2 as usize..(b.2 + b.3) as usize).is_some_and(|r| r.iter().any(|r| r.color[3] < 0.999))
            };
            let (fading, settled): (Vec<_>, Vec<_>) = if equal {
                opaque_buckets.iter().copied().partition(is_fading)
            } else {
                (Vec::new(), opaque_buckets)
            };
            if equal {
                self.count_fixed(&mut b.n, raws, &settled, FullWhy::Prepass);
                b.pipeline(&mut rp, self.primed_pipeline.get());
                self.draw_buckets(&mut rp, &mut b, &settled);
            } else {
                self.draw_buckets_split(&mut rp, &mut b, raws, &settled, &self.pipeline, &self.unlit_pipeline);
            }
            if !fading.is_empty() {
                self.count_fixed(&mut b.n, raws, &fading, FullWhy::Terrain);
                b.pipeline(&mut rp, self.pipeline.get());
                self.draw_buckets(&mut rp, &mut b, &fading);
            }
            equal_buckets = if equal { settled.len() } else { 0 };
            equal_terrain = if equal { settled.iter().filter(|b| terrain(b)).count() } else { 0 };
            if !skin_opaque.is_empty() {
                self.count_fixed(&mut b.n, raws, skin_opaque, FullWhy::Skinned);
                b.pipeline(&mut rp, if equal { self.skin_primed_pipeline.get() } else { self.skin_pipeline.get() });
                self.draw_buckets(&mut rp, &mut b, skin_opaque);
            }
            if let Some(ap) = array_passes.filter(|_| !array_opaque.is_empty()) {
                let (fading, settled): (Vec<_>, Vec<_>) =
                    if equal { array_opaque.iter().copied().partition(is_fading) } else { (Vec::new(), array_opaque) };
                self.count_fixed(&mut b.n, raws, &settled, FullWhy::Array);
                self.count_fixed(&mut b.n, raws, &fading, FullWhy::Array);
                b.pipeline(&mut rp, if equal { ap.primed.get() } else { ap.pipeline.get() });
                self.draw_buckets(&mut rp, &mut b, &settled);
                if !fading.is_empty() {
                    b.pipeline(&mut rp, ap.pipeline.get());
                    self.draw_buckets(&mut rp, &mut b, &fading);
                }
                if equal {
                    equal_buckets += settled.len();
                    equal_terrain += settled.iter().filter(|b| terrain(b)).count();
                }
            }
            self.draw_flsl_buckets(&mut rp, &mut b, &flsl_opaque);
            if blended_here {
                self.draw_blended_buckets(&mut rp, &mut b, raws, transparent_buckets, skin_blended, &flsl_blended, plan.sort, array_passes, &in_array);
            }
            counts = b.n;
        }
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
        self.last_pass_equal_buckets = equal_buckets;
        self.last_pass_equal_terrain_buckets = equal_terrain;
    }

    /// The blended half of a plan: transparent buckets in their order with
    /// the blended `.flsl` surfaces among them, blended skins, then the
    /// `.flsl` surfaces in front of every plain one.
    ///
    /// With the plan's view direction (`sort`), a shader surface draws where
    /// its depth puts it among the plain ones, a plain run split around it
    /// where it falls inside one. Drawn after every plain one, a sprite with
    /// a shader of its own covered art on a sorting layer in front of it.
    /// Without one (a plan for no camera), after them, as before.
    #[allow(clippy::too_many_arguments)]
    fn draw_blended_buckets<'a>(
        &'a self,
        rp: &mut wgpu::RenderPass<'_>,
        b: &mut Bound<'a>,
        raws: &[InstanceRaw],
        transparent: &[view_plan::Bucket],
        skin_blended: &[view_plan::Bucket],
        flsl_blended: &[FlslBucket],
        sort: Option<[f32; 4]>,
        array_passes: Option<&'a ArrayPasses>,
        in_array: &dyn Fn(&view_plan::Bucket) -> bool,
    ) {
        let mut bound: Option<BlendKind> = None;
        let mut shaders = flsl_blended;
        for t in transparent {
            let Some(z) = sort.filter(|_| !shaders.is_empty()) else {
                self.draw_plain_blended(rp, b, raws, *t, array_passes, in_array, &mut bound);
                continue;
            };
            let (mesh, tex, start, count) = *t;
            let (mut s, end) = (start, start + count);
            let depth = |i: u32| sort_depth(&raws[i as usize], z);
            while s < end {
                // The shader surfaces further back than this draw go first.
                let d = depth(s);
                let n = shaders.iter().take_while(|f| depth(f.4) > d).count();
                if n > 0 {
                    self.draw_flsl_buckets(rp, b, &shaders[..n]);
                    shaders = &shaders[n..];
                    bound = None;
                }
                // …and this run as far as the next one in front of it.
                let mut e = s + 1;
                match shaders.first() {
                    Some(f) => {
                        let next = depth(f.4);
                        while e < end && depth(e) >= next {
                            e += 1;
                        }
                    }
                    None => e = end,
                }
                self.draw_plain_blended(rp, b, raws, (mesh, tex, s, e - s), array_passes, in_array, &mut bound);
                s = e;
            }
        }
        if !skin_blended.is_empty() {
            self.count_fixed(&mut b.n, raws, skin_blended, FullWhy::Skinned);
            b.pipeline(rp, self.skin_transparent_pipeline.get());
            self.draw_buckets(rp, b, skin_blended);
        }
        self.draw_flsl_buckets(rp, b, shaders);
    }

    /// One plain blended bucket, through the pipeline its kind needs: the
    /// array build's, the full one, or the unlit one, switched only where the
    /// kind changes (`bound`).
    #[allow(clippy::too_many_arguments)]
    fn draw_plain_blended<'a>(
        &'a self,
        rp: &mut wgpu::RenderPass<'_>,
        b: &mut Bound<'a>,
        raws: &[InstanceRaw],
        t: view_plan::Bucket,
        array_passes: Option<&'a ArrayPasses>,
        in_array: &dyn Fn(&view_plan::Bucket) -> bool,
        bound: &mut Option<BlendKind>,
    ) {
        let kind = match (in_array(&t), array_passes) {
            (true, Some(_)) => {
                b.n.full(t.3, self.fixed_path(raws, &t, FullWhy::Array));
                BlendKind::Array
            }
            _ => match self.bucket_path(raws, &t) {
                None => {
                    b.n.lean(t.3);
                    BlendKind::Unlit
                }
                Some(why) => {
                    b.n.full(t.3, why);
                    BlendKind::Full
                }
            },
        };
        if bound.as_ref() != Some(&kind) {
            match (&kind, array_passes) {
                (BlendKind::Array, Some(ap)) => b.pipeline(rp, ap.transparent.get()),
                (BlendKind::Unlit, _) => b.pipeline(rp, &self.unlit_transparent_pipeline),
                _ => b.pipeline(rp, self.transparent_pipeline.get()),
            }
            *bound = Some(kind);
        }
        self.draw_buckets(rp, b, std::slice::from_ref(&t));
    }

    /// The blended surfaces a main pass left out under [`Self::defer_blended`],
    /// from the same plan, over whatever the host drew in between. Depth is
    /// tested against the scene and not written, as in the main pass.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_scene_blended(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        globals: Globals,
        plan: &mut ViewPlan,
        field: Option<&wgpu::BindGroup>,
    ) {
        let bucket_t = floptle_core::profile::Span::new();
        let deferred = self.scene_readers_deferred;
        let here = |b: &&FlslBucket| !(deferred && plan.class.get(b.2 as usize).copied().flatten().is_some_and(|c| c.reads_scene));
        let flsl_blended: Vec<FlslBucket> = plan.flsl_blended.iter().filter(here).copied().collect();
        if plan.transparent.is_empty() && plan.skin_blended.is_empty() && flsl_blended.is_empty() {
            return;
        }
        self.begin_pass(gpu, globals);
        self.make_resident(gpu, plan, 0);
        let arrays = self.pools.array_ids.clone();
        let in_array = |b: &(usize, Option<u32>, u32, u32)| b.1.is_some_and(|t| arrays.contains(&t));
        let want_arrays = plan.transparent.iter().any(in_array);
        self.note_bucket(bucket_t);
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster-blended") });
        let rec = floptle_core::profile::Span::new();
        let counts;
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("raster-blended"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.group(&mut rp, 0, &self.globals_bind);
            b.group(&mut rp, 2, field.unwrap_or(&self.empty_field_bind));
            b.vertex(&mut rp, 1, &self.instance_buf);
            let array_passes = want_arrays.then(|| self.array_passes(gpu));
            self.draw_blended_buckets(&mut rp, &mut b, &plan.records, &plan.transparent, &plan.skin_blended, &flsl_blended, plan.sort, array_passes, &in_array);
            counts = b.n;
        }
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
    }

    /// Draw the `.flsl` surfaces that read `sceneColor`, once the scene behind
    /// them has been captured into the `field` bind group's scene texture: the
    /// same terms glass gets in [`Self::draw_transmissive`]. Water refracts
    /// the ground under it this way, without seeing itself. Depth is tested
    /// and, for an opaque shader, written.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_flsl_scene_readers(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        globals: Globals,
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
        field: Option<&wgpu::BindGroup>,
    ) {
        let bucket_t = floptle_core::profile::Span::new();
        let mut raws: Vec<InstanceRaw> = Vec::new();
        let opaque = self.bucket_flsl(flsl, skins, &mut raws, |sh| sh.reads_scene_color && sh.opaque);
        let blended = self.bucket_flsl(flsl, skins, &mut raws, |sh| sh.reads_scene_color && !sh.opaque);
        if raws.is_empty() {
            return;
        }
        self.begin_pass(gpu, globals);
        self.encode_frame.bucket_records += raws.len() as u32;
        self.write_instances(gpu, &raws);
        self.note_bucket(bucket_t);
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster-scene-readers") });
        let rec = floptle_core::profile::Span::new();
        let counts;
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("raster-scene-readers"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.group(&mut rp, 0, &self.globals_bind);
            b.group(&mut rp, 2, field.unwrap_or(&self.empty_field_bind));
            b.vertex(&mut rp, 1, &self.instance_buf);
            self.draw_flsl_buckets(&mut rp, &mut b, &opaque);
            self.draw_flsl_buckets(&mut rp, &mut b, &blended);
            counts = b.n;
        }
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
    }

    /// **The refraction pass**: draw only the surfaces light passes through.
    ///
    /// Run it after the scene behind them has been composited and captured, with
    /// a `field` bind group whose scene texture is that capture. A surface cannot
    /// sample a picture it is already in: drawn with the rest of the scene, glass
    /// would read the previous frame, tint itself again every frame, and a green
    /// bottle would go black.
    ///
    /// Depth is loaded and written: glass tests against the scene in front of it
    /// and occludes glass behind it.
    ///
    /// `cuts` and `layer` draw one depth layer of the glass — see
    /// [`transmissive_cuts`](Self::transmissive_cuts). Call this once per layer,
    /// **from 0 upward** (farthest first), re-capturing the scene colour between
    /// calls, and each pane samples a picture holding the glass behind it and
    /// none of the glass in front. An empty `cuts` with `layer` 0 draws all the
    /// glass in one pass, which is the cheapest setting and the one that shows
    /// only the nearest pane.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_transmissive(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        globals: Globals,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        skins: &[SkinDraw],
        field: Option<&wgpu::BindGroup>,
        cuts: &[f32],
        layer: usize,
    ) {
        let bucket_t = floptle_core::profile::Span::new();
        self.begin_pass(gpu, globals);
        let glassy = self.transmissive_extras();
        let is_glass = |raw: &InstanceRaw| {
            glassy.get(ext_index_of(raw) as usize).copied().unwrap_or(false)
                && layer_of(instance_depth(raw), cuts) == layer
        };
        let mut raws: Vec<InstanceRaw> = Vec::new();
        let groups = group_by_key(
            instances
                .iter()
                .filter(|(_, _, raw)| is_glass(raw))
                .map(|(id, tex, raw)| ((id.0 as usize, tex.map(|t| t.0)), *raw)),
        );
        let mut buckets: Vec<(usize, Option<u32>, u32, u32)> = Vec::new();
        for ((mesh_idx, tex_key), members) in groups {
            let start = raws.len() as u32;
            raws.extend_from_slice(&members);
            buckets.push((mesh_idx, tex_key, start, members.len() as u32));
        }
        let skin_buckets = self.bucket_skins(skins, &mut raws, is_glass);
        if buckets.is_empty() && skin_buckets.is_empty() {
            return;
        }
        self.encode_frame.bucket_records += raws.len() as u32;
        self.write_instances(gpu, &raws);
        self.note_bucket(bucket_t);

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster-glass") });
        let rec = floptle_core::profile::Span::new();
        let counts;
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("raster-glass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.group(&mut rp, 0, &self.globals_bind);
            b.group(&mut rp, 2, field.unwrap_or(&self.empty_field_bind));
            b.vertex(&mut rp, 1, &self.instance_buf);
            // The OPAQUE pipeline: glass composites the scene
            // behind it itself, through `transmission`. Blending it as well
            // would mix the same background in twice and make every pane read as
            // washed out — and would drop the depth write that lets one piece of
            // glass sit in front of another.
            b.pipeline(&mut rp, self.pipeline.get());
            let mut arrayed = false;
            for bucket in &buckets {
                // A texture-array set binds only the array build's pipeline.
                let a = bucket.1.is_some_and(|t| self.pools.array_ids.contains(&t));
                if a != arrayed {
                    b.pipeline(&mut rp, if a { self.array_passes(gpu).pipeline.get() } else { self.pipeline.get() });
                    arrayed = a;
                }
                self.draw_buckets(&mut rp, &mut b, std::slice::from_ref(bucket));
            }
            if !skin_buckets.is_empty() {
                b.pipeline(&mut rp, self.skin_pipeline.get());
                self.draw_buckets(&mut rp, &mut b, &skin_buckets);
            }
            counts = b.n;
        }
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
    }

    /// The depth target the last prepass wrote (valid once one has run) — what
    /// `Raymarch::set_depth_prime` binds as the march cap.
    ///
    /// "The last one", not "the only one": a frame runs the prepass once per view
    /// it draws, and each view has its own target. Reading whichever was created
    /// most recently would hand a docked Game panel the window's depth buffer.
    pub fn prepass_view(&self) -> Option<&wgpu::TextureView> {
        self.prepass.get(self.prepass_active?).map(|s| &s.view)
    }

    /// Find (or make) the prepass target for `size` and make it the active one.
    /// Returns whether it had to be allocated, which is what tells the caller its
    /// bind group is stale.
    ///
    /// The cache is small and evicts the least recently used, because the set of
    /// sizes a frame asks for is small and stable — the window, a docked panel,
    /// a render target or two — and each entry is a full-frame depth texture.
    fn claim_prepass(&mut self, gpu: &Gpu, size: wgpu::Extent3d) -> bool {
        let (i, made) = claim_depth_slot(&mut self.prepass, &mut self.prepass_seq, gpu, size, "raster-prepass-depth");
        self.prepass_active = Some(i);
        made
    }

    /// A token identifying the target [`prepass_view`](Self::prepass_view) is
    /// currently answering with. It changes when that target is reallocated, and
    /// differs between two views of different sizes — so a caller can tell "the
    /// same texture as last time" from "a different one" without comparing
    /// texture views, which wgpu gives no way to do.
    pub fn prepass_token(&self) -> Option<u64> {
        self.prepass.get(self.prepass_active?).map(|s| s.token)
    }

    /// Depth-only prepass over the OPAQUE instances (per-texel conservative alpha
    /// discard — see `fs_depth`), rendered into the raster's own sampleable depth
    /// target and then copied over `main_depth`:
    ///
    /// - the copied depth PRIMES early-z for the color pass, so hidden opaque
    ///   fragments never run the (field-marching) fragment shader regardless of
    ///   draw order — the color pass must therefore Load, not Clear, the depth;
    /// - the sampleable copy caps the raymarch per pixel (`set_depth_prime`), so
    ///   SDF rays stop at the nearest mesh instead of marching the field behind it.
    ///
    /// **Bind the result unconditionally afterwards** — see
    /// [`depth_prepass_with`](Self::depth_prepass_with).
    pub fn depth_prepass(
        &mut self,
        gpu: &Gpu,
        globals: Globals,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        main_depth: &wgpu::Texture,
    ) {
        self.depth_prepass_with(gpu, globals, instances, &[], &[], main_depth);
    }

    /// **The palette pass**: quantize `color` in place to the
    /// scene's posterize settings.
    ///
    /// Run it after the raster and raymarch passes and immediately before
    /// [`light2d_pass`](Self::light2d_pass). Posterize quantizes the palette —
    /// the set of values the art is allowed to be — and a light is a multiplier
    /// on the palette, not a member of it. Quantizing the finished frame instead
    /// makes them one setting, and then no configuration is right: hard rings,
    /// or a stipple, or no palette at all. See [`crate::palette`].
    ///
    /// `q` comes from [`crate::PostSettings::palette`], which is `None` when the
    /// setting is off — so there is no "did I remember the `bands >= 2` check".
    pub fn quantize_palette(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        size: (u32, u32),
        q: crate::palette::PaletteQuantize,
    ) {
        self.palette.quantize(gpu, color, size, q);
    }

    /// **2D lighting** (`docs/2d.md`, step 2): fill the flat
    /// G-buffer and composite the lit result over `color`.
    ///
    /// `flat` is the same `(mesh, texture)` pairing the main gather produced —
    /// built in the same loop, so there is no second walk of the world to keep
    /// in step; see [`crate::light2d`].
    ///
    /// A no-op when nothing is flat or no light reaches it, so a 3D scene pays
    /// one branch.
    ///
    /// **Call [`quantize_palette`](Self::quantize_palette) first** when the scene
    /// posterizes. The light is added on top of the quantized palette, never
    /// quantized with it — see [`crate::palette`].
    #[allow(clippy::too_many_arguments)]
    pub fn light2d_pass(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        size: (u32, u32),
        view_proj: [[f32; 4]; 4],
        lights: &crate::light2d::Light2dUniform,
        flat: &[(MeshId, Option<TexId>, crate::light2d::Light2dInstance)],
    ) {
        self.light2d_pass_timed(gpu, color, depth, size, view_proj, lights, flat, None);
    }

    /// [`Self::light2d_pass`], calling `mark` with the label of each part as
    /// it starts ("2D lighting: G-buffer", "2D lighting: shade"), so a GPU
    /// profile can say whether the fill or the lights cost the time. The fill
    /// is submitted before the second mark, so the marks bracket it.
    #[allow(clippy::too_many_arguments)]
    pub fn light2d_pass_timed(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        size: (u32, u32),
        view_proj: [[f32; 4]; 4],
        lights: &crate::light2d::Light2dUniform,
        flat: &[(MeshId, Option<TexId>, crate::light2d::Light2dInstance)],
        mut mark: Option<&mut dyn FnMut(&str)>,
    ) {
        // Nothing flat, or nothing that can change how it looks. The gather
        // already filters by [`Light2dUniform::reach`], so this
        // is the belt to that pair of braces — and the one place a caller
        // building `flat` by hand still gets the guarantee.
        if flat.is_empty() || lights.reach() == 0 {
            return;
        }
        // Three facts about the frame rather than about a light, stamped here so
        // that no caller can build a uniform that is missing them — the two
        // gathers in the editor have drifted four times over exactly this shape
        // of "remember to also set".
        //
        // The shadow budget is `0` unless something in this frame actually
        // casts, which is what makes the whole feature free for a scene with no
        // occluders: `occluded` returns on the first line and the march is never
        // walked.
        let mut lights = *lights;
        lights.view_proj = view_proj;
        lights.viewport = [size.0.max(1) as f32, size.1.max(1) as f32, lights.viewport[2].max(1.0), 0.0];
        // An occluder casts by definition, so a frame whose only casters are a
        // tilemap's solid squares still marches.
        lights.count[2] = if flat.iter().any(|(_, _, i)| i.casts()) {
            crate::light2d::SHADOW_STEPS
        } else {
            0.0
        };
        // Which layers have anything on them that casts: a light none of whose
        // layers does is never marched for at all.
        let casters = flat.iter().filter(|(_, _, i)| i.casts()).fold(0u64, |acc, (_, _, i)| acc | (1u64 << i.rank()));
        // z = how many of the peeled layers behind the front one are left
        // out (see `set_light2d_quality`): the shading then reads none of
        // them, and their fills below are not drawn.
        let skipped = self.light2d_quality.min(1);
        lights.casters = [casters as u32, (casters >> 32) as u32, skipped, 0];
        if self.light2d_quality >= 2 {
            lights.viewport[2] = (lights.viewport[2].max(1.0) * 2.0).min(8.0);
        }
        let marches = lights.count[2] > 0.0;
        let lights = &lights;
        // Bucket by (mesh, texture) exactly as the colour pass does, and pack the
        // instances contiguously so each bucket is one draw over a slice. The
        // occluders go in their own buckets, after every surface, because they
        // mark what the fill wrote and so have to come after it.
        let mut raws: Vec<crate::light2d::Light2dInstance> = Vec::with_capacity(flat.len());
        let mut buckets: Vec<(usize, Option<u32>, u32, u32)> = Vec::new();
        let mut occluder_buckets: Vec<(usize, Option<u32>, u32, u32)> = Vec::new();
        // How the raster pass drew each surface, as the fill has to: blended by
        // its alpha (0), or solid, whole down to its cutoff and nothing below
        // it (-1 - cutoff). The colour pass's own test (`raster.wgsl`): a
        // surface blends when its material says so or its opacity is under 1.
        let ext_flags: Vec<u32> = self.mat_ext_cpu.as_chunks::<EXT_LANES>().0.iter().map(|c| c[1][0] as u32).collect();
        let drawn = |mut inst: crate::light2d::Light2dInstance| {
            if !inst.is_occluder() {
                let ext = (-inst.meta[3] - 1.0).max(0.0) as usize;
                let f = ext_flags.get(ext).copied().unwrap_or(0);
                inst.meta[3] = if f & EXT_BLEND != 0 || inst.tint[3] < 0.999 {
                    0.0
                } else {
                    let q = (f >> EXT_CUTOFF_SHIFT) & 255;
                    -1.0 - if q == 0 { 0.5 } else { (q - 1) as f32 / 254.0 }
                };
            }
            inst
        };
        for occluders in [false, true] {
            let groups = group_by_key(
                flat.iter()
                    .filter(|(_, _, inst)| inst.is_occluder() == occluders)
                    .map(|(id, tex, inst)| ((id.0 as usize, tex.map(|t| t.0)), drawn(*inst))),
            );
            for ((mesh_idx, tex_key), members) in groups {
                let start = raws.len() as u32;
                raws.extend_from_slice(&members);
                let to = if occluders { &mut occluder_buckets } else { &mut buckets };
                to.push((mesh_idx, tex_key, start, members.len() as u32));
            }
        }
        self.light2d.begin(gpu, size.0, size.1, view_proj, lights, &raws);
        let Some((albedo, surface, gdepth)) = self.light2d.views() else { return };
        if let Some(m) = mark.as_deref_mut() {
            m("2D lighting: G-buffer");
        }

        fn attach(view: &wgpu::TextureView) -> Option<wgpu::RenderPassColorAttachment<'_>> {
            Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })
        }
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("light2d") });
        let rec = floptle_core::profile::Span::new();
        let mut counts = EncodeStats::default();
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("light2d-fill"),
                color_attachments: &[attach(albedo), attach(surface)],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: gdepth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            // The G-buffer only GROWS (see `ensure_targets`), so confine the
            // fill to this frame's corner of it. Frame pixel (0,0) is then
            // G-buffer texel (0,0) and the accumulation's integer reads line up
            // whatever size the buffer happens to have grown to.
            rp.set_viewport(0.0, 0.0, size.0.max(1) as f32, size.1.max(1) as f32, 0.0, 1.0);
            let mut b = Bound::new(self.elide_state);
            b.group(&mut rp, 0, &self.light2d.fill_bind);
            b.vertex(&mut rp, 1, self.light2d.instance_buffer());
            for (pipeline, list) in [
                (&self.light2d.fill_pipeline, &buckets),
                (&self.light2d.occlude_pipeline, &occluder_buckets),
            ] {
                if list.is_empty() {
                    continue;
                }
                b.pipeline(&mut rp, pipeline);
                for &(mesh_idx, tex_key, start, count) in list {
                    let mesh = &self.meshes[mesh_idx];
                    // The material texture when one overrides, else the mesh's
                    // own — the same choice, spelled the same way, as the
                    // colour pass.
                    let bind = tex_key
                        .and_then(|t| self.textures.get(t as usize))
                        .map(|t| &t.bind)
                        .unwrap_or(&mesh.tex_bind);
                    b.mesh(&mut rp, &mesh.gpu_mesh, bind, start, count);
                }
            }
            counts.add(&b.n);
        }
        // The second layer: every surface again, keeping per pixel only the
        // nearest one behind the front layer — what an anti-aliased edge or a
        // translucent sprite lets through, so its share of the pixel is lit
        // too. Surfaces only: an occluder marks where light stops, and that
        // is read from the front layer. Then the third, the nearest behind the
        // second, the same way: where two soft edges overlap — the parts of a
        // character stacked on one layer — the background under both is that.
        for (k, (label, layer)) in [("light2d-fill-back", self.light2d.back()), ("light2d-fill-third", self.light2d.third())].into_iter().enumerate() {
            let Some((back_albedo, back_surface, back_depth, front)) = layer else { return };
            // Left out at this quality: the shading reads no layer this deep.
            if (k as u32) + skipped >= 2 {
                continue;
            }
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[attach(back_albedo), attach(back_surface)],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: back_depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_viewport(0.0, 0.0, size.0.max(1) as f32, size.1.max(1) as f32, 0.0, 1.0);
            let mut b = Bound::new(self.elide_state);
            b.group(&mut rp, 0, &self.light2d.fill_bind);
            b.group(&mut rp, 2, front);
            b.vertex(&mut rp, 1, self.light2d.instance_buffer());
            b.pipeline(&mut rp, &self.light2d.fill_back_pipeline);
            for &(mesh_idx, tex_key, start, count) in &buckets {
                let mesh = &self.meshes[mesh_idx];
                let bind = tex_key
                    .and_then(|t| self.textures.get(t as usize))
                    .map(|t| &t.bind)
                    .unwrap_or(&mesh.tex_bind);
                b.mesh(&mut rp, &mesh.gpu_mesh, bind, start, count);
            }
            counts.add(&b.n);
        }
        // Where the `others` casters lie, at any depth: a surface drawn over
        // one passes through it. Cleared every frame, drawn only when there is
        // one.
        {
            let Some(others) = self.light2d.others() else { return };
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("light2d-others"),
                color_attachments: &[attach(others)],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if raws.iter().any(|i| !i.is_occluder() && i.casts_others()) {
                rp.set_viewport(0.0, 0.0, size.0.max(1) as f32, size.1.max(1) as f32, 0.0, 1.0);
                let mut b = Bound::new(self.elide_state);
                b.group(&mut rp, 0, &self.light2d.fill_bind);
                b.vertex(&mut rp, 1, self.light2d.instance_buffer());
                b.pipeline(&mut rp, &self.light2d.others_pipeline);
                for &(mesh_idx, tex_key, start, count) in &buckets {
                    if !raws[start as usize..(start + count) as usize].iter().any(|i| i.casts_others()) {
                        continue;
                    }
                    let mesh = &self.meshes[mesh_idx];
                    let bind = tex_key
                        .and_then(|t| self.textures.get(t as usize))
                        .map(|t| &t.bind)
                        .unwrap_or(&mesh.tex_bind);
                    b.mesh(&mut rp, &mesh.gpu_mesh, bind, start, count);
                }
                counts.add(&b.n);
            }
        }
        // The fill on its own, so a profile's marks bracket it.
        if let Some(m) = mark {
            self.submit(gpu, encoder);
            encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("light2d-shade") });
            m("2D lighting: shade");
        }
        // The caster map, once for the frame: which layers cast in each square,
        // so the shadow march can step over open air a square at a time. Only
        // when something casts — otherwise no march reads it.
        if marches {
            let (Some(read), Some((near, far, near_read, _))) = (self.light2d.read_bind(), self.light2d.casters()) else {
                return;
            };
            // Near from the G-buffer, then far from near: two tiny passes.
            for (map, side, far_pass) in [(near, crate::light2d::CASTER_BLOCK, false), (far, crate::light2d::CASTER_BLOCK * crate::light2d::CASTER_FAR, true)] {
                let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("light2d-casters"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: map,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                rp.set_viewport(
                    0.0,
                    0.0,
                    size.0.max(1).div_ceil(side) as f32,
                    size.1.max(1).div_ceil(side) as f32,
                    0.0,
                    1.0,
                );
                let mut b = Bound::new(self.elide_state);
                b.group(&mut rp, 0, &self.light2d.lights_bind);
                b.group(&mut rp, 1, read);
                if far_pass {
                    b.group(&mut rp, 2, near_read);
                    b.pipeline(&mut rp, &self.light2d.casters_far_pipeline);
                } else {
                    b.pipeline(&mut rp, &self.light2d.casters_pipeline);
                }
                b.draw(&mut rp, 0..3, 0..1);
                counts.add(&b.n);
            }
        }
        {
            let (Some(read), Some((_, _, _, casters_read))) = (self.light2d.read_bind(), self.light2d.casters()) else {
                return;
            };
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("light2d-accumulate"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    depth_slice: None,
                    resolve_target: None,
                    // Load: the scene is already there and the composite only
                    // replaces the pixels a flat surface covers.
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.group(&mut rp, 0, &self.light2d.lights_bind);
            b.group(&mut rp, 1, read);
            b.group(&mut rp, 2, casters_read);
            if let Some(signed) = self.light2d.signed_pipeline.as_ref() {
                // A floating-point frame takes the signed correction whole, in
                // one draw: every light and every shadow march, once.
                b.pipeline(&mut rp, signed);
                b.draw(&mut rp, 0..3, 0..1);
            } else {
                // An 8-bit frame clamps a negative source, so the correction
                // goes in its two non-negative halves. Same attachments, same
                // bind groups, same fullscreen triangle — only the blend
                // operation differs, so this is two draws rather than two passes.
                b.pipeline(&mut rp, &self.light2d.darken_pipeline);
                b.draw(&mut rp, 0..3, 0..1);
                b.pipeline(&mut rp, &self.light2d.brighten_pipeline);
                b.draw(&mut rp, 0..3, 0..1);
            }
            counts.add(&b.n);
        }
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
    }

    /// What the passes need to know of each `.flsl` binding's shader, by
    /// binding id (`None` for a binding whose shader is gone).
    fn flsl_classes(&self) -> Vec<Option<FlslClass>> {
        self.flsl_bindings
            .iter()
            .map(|b| {
                self.flsl_shaders.get(b.shader.0 as usize).map(|sh| FlslClass {
                    opaque: sh.opaque,
                    displaced: sh.displaced_depth.is_some(),
                    reads_scene: sh.reads_scene_color,
                })
            })
            .collect()
    }

    /// Sort a view's draws into buckets once for the frame: the plan the
    /// sun map ([`Self::sun_shadow_pass_planned`]), the depth prepass
    /// ([`Self::depth_prepass_planned`]) and the colour pass
    /// ([`Self::draw_scene_planned`]) all draw from, uploaded by the first
    /// of them to run.
    ///
    /// Make it after every surface extra and `.flsl` binding the frame uses
    /// has been pushed, and draw from it in the same frame: it holds what
    /// they said when it was made.
    pub fn plan_view(
        &mut self,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
    ) -> ViewPlan {
        self.plan_view_inner(instances, flsl, skins, None)
    }

    /// [`Self::plan_view`] for a camera: the see-through draws (blended
    /// materials, blended skins, blending shaders) are sorted back to front
    /// along `view_proj`'s view axis, so they layer the way they stand —
    /// a sprite's sorting layer and order included — instead of in the order
    /// the scene lists them. Blended surfaces write no depth, so their draw
    /// order is the only thing that decides which covers which.
    pub fn plan_view_for(
        &mut self,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
        view_proj: [[f32; 4]; 4],
    ) -> ViewPlan {
        let z = [view_proj[0][2], view_proj[1][2], view_proj[2][2], view_proj[3][2]];
        self.plan_view_inner(instances, flsl, skins, Some(z))
    }

    fn plan_view_inner(
        &mut self,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
        sort: Option<[f32; 4]>,
    ) -> ViewPlan {
        let t = floptle_core::profile::Span::new();
        let plan = ViewPlan::build(instances, flsl, skins, ExtFlags::of(&self.mat_ext_cpu), &self.flsl_classes(), sort);
        self.encode_frame.bucket_records += plan.len() as u32;
        self.note_bucket(t);
        plan
    }

    /// Put `plan` at the start of the instance buffer unless it is still
    /// there, with room behind it for `behind` more records.
    fn make_resident(&mut self, gpu: &Gpu, plan: &mut ViewPlan, behind: u32) {
        self.ensure_instances(gpu, plan.len() as u32 + behind);
        if plan.uploaded == self.instances_gen {
            return;
        }
        if !plan.is_empty() {
            gpu.queue.write_buffer(&self.instance_buf, 0, bytemuck::cast_slice(&plan.records));
            self.encode_frame.instance_bytes += std::mem::size_of_val(plan.records.as_slice()) as u64;
        }
        self.instances_gen += 1;
        plan.uploaded = self.instances_gen;
    }

    /// Put `raws` in the instance buffer, from its start. Whatever plan was
    /// there is not any more.
    fn write_instances(&mut self, gpu: &Gpu, raws: &[InstanceRaw]) {
        self.ensure_instances(gpu, raws.len() as u32);
        if !raws.is_empty() {
            gpu.queue.write_buffer(&self.instance_buf, 0, bytemuck::cast_slice(raws));
            self.encode_frame.instance_bytes += std::mem::size_of_val(raws) as u64;
        }
        self.instances_gen += 1;
    }

    /// Depth for the surfaces of shaders with `output offset`, where they
    /// have moved to. The pass's group(0) is already bound.
    fn draw_displaced_depth<'a>(&'a self, rp: &mut wgpu::RenderPass<'_>, b: &mut Bound<'a>, buckets: &[FlslBucket]) {
        for &(mesh_idx, tex_key, bind_id, skinned, start, count) in buckets {
            let binding = &self.flsl_bindings[bind_id as usize];
            let Some(pipeline) = self.flsl_shaders[binding.shader.0 as usize].displaced_depth(skinned) else {
                continue;
            };
            let mesh = &self.meshes[mesh_idx];
            b.pipeline(rp, pipeline);
            b.group(rp, 3, &binding.bind);
            b.mesh(rp, &mesh.gpu_mesh, self.bucket_bind(mesh, tex_key), start, count);
        }
    }

    /// Whether an instance can put anything in the sun's shadow map: whether its
    /// bounds touch the sun's box (`g.view_proj`, the cascade being drawn). The camera's list reaches
    /// as far as it sees, terrain kilometres out and flora to its reach, and
    /// the box reaches to the shadow distance; everything outside it the GPU
    /// would transform and then clip away whole. The pass clips depth (no
    /// depth clamp), so a caster nearer the sun than the box's near plane is
    /// clipped too, and the six planes leave out nothing that drew.
    ///
    /// The bounds are the mesh's reach about its origin at the instance's
    /// largest scale, grown by the most a material's sway can bend it in this
    /// frame's wind (`vs`'s `0.1·sway·h²·|wind|·1.25`, with the height at its
    /// most, the sphere's diameter).
    fn sun_reach<'a>(&'a self, g: &Globals, ext: &'a ExtFlags) -> impl Fn(usize, &InstanceRaw) -> bool + 'a {
        let box_ = crate::cull::Frustum::from_view_proj(Mat4::from_cols_array_2d(&g.view_proj));
        let wind = glam::Vec3::new(g.time[1], g.time[2], g.time[3]).length();
        move |mesh: usize, raw: &InstanceRaw| {
            let Some(mesh_reach) = self.meshes.get(mesh).map(|m| m.reach) else { return true };
            let model = Mat4::from_cols_array_2d(&raw.model);
            let scale = model.x_axis.truncate().length().max(model.y_axis.truncate().length()).max(model.z_axis.truncate().length());
            let r = mesh_reach * scale;
            if !r.is_finite() {
                return true;
            }
            let s = ext.sway(raw);
            let bend = 0.125 * s * (2.0 * r) * (2.0 * r) * wind;
            box_.contains_sphere(model.w_axis.truncate(), r * 1.01 + bend + 0.05)
        }
    }

    /// Triangles mesh `id` draws (0 for an unknown or empty one).
    pub fn mesh_triangles(&self, id: MeshId) -> u32 {
        self.meshes.get(id.0 as usize).map_or(0, |m| m.gpu_mesh.index_count / 3)
    }

    /// The last sun shadow map's opaque instances: how many it drew, of how
    /// many the frame gave it. The rest lay outside the sun's box or cast
    /// no shadow.
    pub fn sun_map_draws(&self) -> (usize, usize) {
        self.sun_map_casts
    }

    /// The near cascade's last pass, as [`Self::sun_map_draws`]: how many
    /// opaque instances it drew of how many it was given, (0, 0) when the
    /// frame had no near cascade.
    pub fn sun_near_map_draws(&self) -> (usize, usize) {
        self.sun_near_casts
    }

    /// Draw the sun shadow map for this view: every opaque draw, depth only,
    /// from the sun ([`Globals::sun_vp`]), and again into the near cascade
    /// beside it when `globals.sun_near.x` is set and the texture has room
    /// ([`Self::set_sun_map_layout`]). A no-op unless `globals.sun_map.x` is
    /// set. Before the main pass, which samples it.
    ///
    /// Both cascades are bucketed into one instance upload and recorded into
    /// one submit, the near one through its own globals: a second submit left
    /// the GPU idle while the CPU built the near list, which cost more than
    /// the near map's drawing did.
    pub fn sun_shadow_pass(
        &mut self,
        gpu: &Gpu,
        globals: Globals,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
    ) {
        self.sun_near_casts = (0, 0);
        if globals.sun_map[0] < 0.5 {
            return;
        }
        let mut plan = self.plan_view(instances, flsl, skins);
        self.sun_shadow_pass_planned(gpu, globals, &mut plan, &[]);
    }

    /// [`Self::sun_shadow_pass`] from a plan made by [`Self::plan_view`],
    /// plus `extra` casters only the sun map draws (shadow casters the
    /// camera does not see). Each cascade keeps the members of the plan's
    /// opaque buckets its box can see, bucket by bucket, and only those go
    /// up again, behind the plan; the shader and skinned surfaces draw from
    /// the plan where they lie.
    pub fn sun_shadow_pass_planned(
        &mut self,
        gpu: &Gpu,
        globals: Globals,
        plan: &mut ViewPlan,
        extra: &[(MeshId, Option<TexId>, InstanceRaw)],
    ) {
        self.sun_near_casts = (0, 0);
        if globals.sun_map[0] < 0.5 {
            return;
        }
        let bucket_t = floptle_core::profile::Span::new();
        let globals = self.sun_map_lanes_for_texture(globals);
        let size = self.sun_map_size;
        let mut far = globals;
        far.view_proj = far.sun_vp;
        // Tells `fs_depth` this is the sun's view: what fades a surface for the
        // camera does not thin its shadow.
        far.sun_extra[1] = 1.0;
        self.begin_pass(gpu, far);
        let near = (globals.sun_near[0] > 0.5).then_some(Globals { view_proj: far.sun_near_vp, ..far });
        // The cascades' records go behind the plan in the instance buffer,
        // which keeps the plan for the prepass and the colour pass.
        let base = plan.len() as u32;
        let mut region: Vec<InstanceRaw> = Vec::with_capacity(plan.len());
        let (far_buckets, far_counts) = self.sun_cascade(&far, plan, extra, &mut region, base);
        let near_buckets = near.as_ref().map(|g| self.sun_cascade(g, plan, extra, &mut region, base));
        self.encode_frame.bucket_records += (extra.len() * (1 + near.is_some() as usize)) as u32;
        self.make_resident(gpu, plan, region.len() as u32);
        if !region.is_empty() {
            let at = base as u64 * std::mem::size_of::<InstanceRaw>() as u64;
            gpu.queue.write_buffer(&self.instance_buf, at, bytemuck::cast_slice(&region));
            self.encode_frame.instance_bytes += std::mem::size_of_val(region.as_slice()) as u64;
        }
        self.sun_map_casts = far_counts;
        if let Some(g) = &near {
            gpu.queue.write_buffer(&self.sun_near_globals_buf, 0, bytemuck::bytes_of(g));
        }
        self.note_bucket(bucket_t);
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster-sun-map") });
        let rec = floptle_core::profile::Span::new();
        let counts;
        {
            // One render pass for both, cleared once: the near cascade as a
            // second pass that loaded the cleared texture cost three to four
            // times what drawing the same texels in the first one did.
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("raster-sun-map"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.sun_map_view,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.vertex(&mut rp, 1, &self.instance_buf);
            self.record_sun_cascade(gpu, &mut rp, &mut b, &far_buckets, [0, size], &self.globals_bind_sunpass);
            if let Some((buckets, _)) = &near_buckets {
                self.record_sun_cascade(gpu, &mut rp, &mut b, buckets, [size, size], &self.globals_bind_sunpass_near);
            }
            counts = b.n;
        }
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
        if let Some((_, counts)) = near_buckets {
            self.sun_near_casts = counts;
        }
    }

    /// One cascade's depth draws inside `g.view_proj`'s box, the culled
    /// records appended to `region` (which starts at `base` in the instance
    /// buffer), and (drawn, given).
    fn sun_cascade(
        &self,
        g: &Globals,
        plan: &ViewPlan,
        extra: &[(MeshId, Option<TexId>, InstanceRaw)],
        region: &mut Vec<InstanceRaw>,
        base: u32,
    ) -> (DepthBuckets, (usize, usize)) {
        let ext = &plan.ext;
        let reach = self.sun_map_cull.then(|| self.sun_reach(g, ext));
        let keep = |mesh: usize, raw: &InstanceRaw| ext.casts(raw) && reach.as_ref().is_none_or(|r| r(mesh, raw));
        plan.cull_depth(&keep, extra, region, base)
    }

    /// Record one cascade of the sun map into the `size`-texel square that
    /// starts `x` texels across the texture (`at` = [x, size]), through
    /// `globals` (the far cascade's group over the frame's globals, or the
    /// near one's over its own).
    #[allow(clippy::too_many_arguments)]
    fn record_sun_cascade<'a>(
        &'a self,
        gpu: &Gpu,
        rp: &mut wgpu::RenderPass<'_>,
        b: &mut Bound<'a>,
        (buckets, skin_buckets, displaced): &DepthBuckets,
        at: [u32; 2],
        globals: &'a wgpu::BindGroup,
    ) {
        // Buckets bound to a texture-array set draw through the array build.
        let (array_buckets, buckets): (Vec<_>, Vec<_>) =
            buckets.iter().copied().partition(|b| b.1.is_some_and(|t| self.pools.array_ids.contains(&t)));
        let array_prepass = (!array_buckets.is_empty()).then(|| &self.array_passes(gpu).prepass);
        let [x, size] = at;
        // Viewport and scissor are pass state the tracker does not hold;
        // they leave every binding as it was.
        rp.set_viewport(x as f32, 0.0, size as f32, size as f32, 0.0, 1.0);
        rp.set_scissor_rect(x, 0, size, size);
        b.pipeline(rp, &self.prepass_pipeline);
        b.group(rp, 0, globals);
        self.draw_buckets(rp, b, &buckets);
        if let Some(pipeline) = array_prepass {
            b.pipeline(rp, pipeline);
            self.draw_buckets(rp, b, &array_buckets);
            b.pipeline(rp, &self.prepass_pipeline);
        }
        if !skin_buckets.is_empty() {
            b.pipeline(rp, &self.skin_prepass_pipeline);
            self.draw_buckets(rp, b, skin_buckets);
        }
        self.draw_displaced_depth(rp, b, displaced);
    }

    /// Returns nothing. "Was the target reallocated?" is not "does the bind
    /// group need refreshing?": a frame that draws two views claims a
    /// different cached slot for each, so after the first few frames neither
    /// is ever reallocated while every view needs binding every frame, and a
    /// caller that trusted the first answer would draw the window with the
    /// docked Game panel's depth buffer and stored picture. Run this, then
    /// bind [`prepass_view`](Self::prepass_view) unconditionally.
    pub fn depth_prepass_with(
        &mut self,
        gpu: &Gpu,
        globals: Globals,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
        main_depth: &wgpu::Texture,
    ) {
        let mut plan = self.plan_view(instances, flsl, skins);
        self.depth_prepass_planned(gpu, globals, &mut plan, main_depth);
    }

    /// [`Self::depth_prepass_with`] from a plan made by
    /// [`Self::plan_view`]: its opaque draws, where they lie in the plan.
    pub fn depth_prepass_planned(&mut self, gpu: &Gpu, globals: Globals, plan: &mut ViewPlan, main_depth: &wgpu::Texture) {
        let bucket_t = floptle_core::profile::Span::new();
        let size = main_depth.size();
        self.claim_prepass(gpu, size);
        self.begin_pass(gpu, globals);
        self.make_resident(gpu, plan, 0);
        let (buckets, skin_buckets, displaced) = &plan.depth;
        self.note_bucket(bucket_t);
        // Buckets bound to a texture-array set draw through the array build.
        let (array_buckets, buckets): (Vec<_>, Vec<_>) =
            buckets.iter().copied().partition(|b| b.1.is_some_and(|t| self.pools.array_ids.contains(&t)));
        let slot = &self.prepass[self.prepass_active.expect("claim_prepass ran")];
        let (prepass_tex, prepass_view) = (&slot.tex, &slot.view);

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster-prepass") });
        let rec = floptle_core::profile::Span::new();
        let counts;
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("raster-prepass"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: prepass_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.pipeline(&mut rp, &self.prepass_pipeline);
            b.group(&mut rp, 0, &self.globals_bind);
            b.vertex(&mut rp, 1, &self.instance_buf);
            self.draw_buckets(&mut rp, &mut b, &buckets);
            if !array_buckets.is_empty() {
                b.pipeline(&mut rp, &self.array_passes(gpu).prepass);
                self.draw_buckets(&mut rp, &mut b, &array_buckets);
                b.pipeline(&mut rp, &self.prepass_pipeline);
            }
            if !skin_buckets.is_empty() {
                b.pipeline(&mut rp, &self.skin_prepass_pipeline);
                self.draw_buckets(&mut rp, &mut b, skin_buckets);
            }
            self.draw_displaced_depth(&mut rp, &mut b, displaced);
            counts = b.n;
        }
        // Prime the frame's depth buffer with the prepass result.
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: prepass_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: main_depth,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            size,
        );
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
        self.depth_primed = true;
    }

    /// The see-through depth pass's pipelines (plain, skinned), built on
    /// first use: the prepass's layout and state, through `fs_surface_depth`.
    fn surface_pipelines(&self, gpu: &Gpu) -> &(wgpu::RenderPipeline, wgpu::RenderPipeline) {
        self.surface_pipelines.get_or_init(|| {
            let target = (&gpu.device, gpu.pipeline_cache.as_ref());
            (
                surface_depth_pipeline(target, &self.core_module, &self.globals_layout, &self.tex_layout, "vs", ""),
                surface_depth_pipeline(target, &self.core_module, &self.globals_layout, &self.tex_layout, "vs_skin", "-skin"),
            )
        })
    }

    /// The same for a bucket bound to a texture-array set, built on first use
    /// from the array build's source.
    fn surface_array_pipeline(&self, gpu: &Gpu) -> &wgpu::RenderPipeline {
        self.surface_array_pipeline.get_or_init(|| {
            let code = self.custom_field.as_ref().map(|(f, s)| (f.as_str(), s.as_str()));
            let module = gpu.device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("raster-arrays"),
                source: wgpu::ShaderSource::Wgsl(array_source(code).into()),
            });
            let target = (&gpu.device, gpu.pipeline_cache.as_ref());
            surface_depth_pipeline(target, &module, &self.globals_layout, &self.pools.layout, "vs", "-array")
        })
    }

    /// **The see-through depth pass**: the depth of every surface the scene
    /// is seen through, nearest first, into a target of its own the size of
    /// the frame's depth (`size`). A screen shader reads it as
    /// `sceneSurfaceDepth`.
    ///
    /// What it draws is what the colour passes draw see-through: glass
    /// ([`Self::draw_transmissive`]), every instance in the blended bucket
    /// (a material that blends, or a solid one faded by its node), and every
    /// surface whose own shader blends or reads the scene behind it
    /// ([`Self::draw_flsl_scene_readers`]). A material leaves itself out with
    /// [`floptle_core::Material::surface_depth`]. Particles, lines and script
    /// quads are other passes and are never in it.
    ///
    /// Depth only, over just those surfaces, so the frame pays one more
    /// vertex pass over its water and glass and no shading; the colour
    /// passes are untouched. **Run it only in a frame whose screen shaders
    /// read it** ([`crate::PostShaders::reads_surface_depth`]): nothing here
    /// is built or allocated before the first call that has something to
    /// draw. Read the result with [`Self::surface_depth_view`] straight
    /// after; `None` there is "no see-through surface in this view".
    pub fn surface_depth_pass(
        &mut self,
        gpu: &Gpu,
        globals: Globals,
        instances: &[(MeshId, Option<TexId>, InstanceRaw)],
        flsl: &[FlslDraw],
        skins: &[SkinDraw],
        size: wgpu::Extent3d,
    ) {
        self.surface_active = None;
        let bucket_t = floptle_core::profile::Span::new();
        const OPAQUE_CUTOFF: f32 = 0.999;
        // The colour pass's own split (`draw_scene_with`), from the other side.
        let flags: Vec<u32> = self.mat_ext_cpu.as_chunks::<EXT_LANES>().0.iter().map(|c| c[1][0] as u32).collect();
        let glassy = self.transmissive_extras();
        let see_through = |raw: &InstanceRaw| {
            let ext = ext_index_of(raw) as usize;
            let f = flags.get(ext).copied().unwrap_or(0);
            if is_terrain(raw) || f & (EXT_DITHER_ALPHA | EXT_DISSOLVE | EXT_NO_SURFACE_DEPTH) != 0 {
                return false;
            }
            glassy.get(ext).copied().unwrap_or(false) || raw.color[3] < OPAQUE_CUTOFF || f & EXT_BLEND != 0
        };
        let counted = |raw: &InstanceRaw| {
            flags.get(ext_index_of(raw) as usize).copied().unwrap_or(0) & EXT_NO_SURFACE_DEPTH == 0
        };
        let mut raws: Vec<InstanceRaw> = Vec::new();
        let buckets: Vec<(usize, Option<u32>, u32, u32)> = bucket_into(
            instances
                .iter()
                .filter(|(_, _, raw)| see_through(raw))
                .map(|(id, tex, raw)| ((id.0 as usize, tex.map(|t| t.0)), raw)),
            &mut raws,
        )
        .into_iter()
        .map(|((mesh_idx, tex_key), start, count)| (mesh_idx, tex_key, start, count))
        .collect();
        let skin_buckets = self.bucket_skins(skins, &mut raws, see_through);
        // A shader's phase is its own: it blends, or it shows the scene
        // behind it. One that moves its vertices is drawn where they went.
        let shows_through = |sh: &FlslShader| !sh.opaque || sh.reads_scene_color;
        let flsl_plain = self.bucket_flsl_where(flsl, skins, &mut raws, |sh, raw| {
            shows_through(sh) && sh.displaced_depth.is_none() && counted(raw)
        });
        let flsl_moved = self.bucket_flsl_where(flsl, skins, &mut raws, |sh, raw| {
            shows_through(sh) && sh.displaced_depth.is_some() && counted(raw)
        });
        if raws.is_empty() {
            return;
        }
        let (i, made) = claim_depth_slot(&mut self.surface, &mut self.prepass_seq, gpu, size, "raster-surface-depth");
        self.surface_active = Some(i);
        self.surface_targets_made += u64::from(made);
        self.surface_passes += 1;
        self.begin_pass(gpu, globals);
        self.encode_frame.bucket_records += raws.len() as u32;
        self.write_instances(gpu, &raws);
        let (array_buckets, buckets): (Vec<_>, Vec<_>) =
            buckets.into_iter().partition(|b| b.1.is_some_and(|t| self.pools.array_ids.contains(&t)));
        self.note_bucket(bucket_t);
        let (plain, skinned) = self.surface_pipelines(gpu);

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("raster-surface-depth") });
        let rec = floptle_core::profile::Span::new();
        let counts;
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("raster-surface-depth"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.surface[i].view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut b = Bound::new(self.elide_state);
            b.group(&mut rp, 0, &self.globals_bind);
            b.vertex(&mut rp, 1, &self.instance_buf);
            let flsl_as_plain = |skinned: bool| {
                flsl_plain
                    .iter()
                    .filter(move |d| d.3 == skinned)
                    .map(|&(mesh_idx, tex_key, _, _, start, count)| (mesh_idx, tex_key, start, count))
                    .collect::<Vec<_>>()
            };
            // Unmoved surfaces, shader-drawn or not, through the built-in
            // vertex stage: plain, then skinned, then the array build's.
            b.pipeline(&mut rp, plain);
            self.draw_buckets(&mut rp, &mut b, &buckets);
            self.draw_buckets(&mut rp, &mut b, &flsl_as_plain(false));
            b.pipeline(&mut rp, skinned);
            self.draw_buckets(&mut rp, &mut b, &skin_buckets);
            self.draw_buckets(&mut rp, &mut b, &flsl_as_plain(true));
            if !array_buckets.is_empty() {
                b.pipeline(&mut rp, self.surface_array_pipeline(gpu));
                self.draw_buckets(&mut rp, &mut b, &array_buckets);
            }
            for &(mesh_idx, tex_key, bind_id, is_skinned, start, count) in &flsl_moved {
                let binding = &self.flsl_bindings[bind_id as usize];
                let Some(pipeline) = self.flsl_shaders[binding.shader.0 as usize].displaced_surface(is_skinned) else {
                    continue;
                };
                b.pipeline(&mut rp, pipeline);
                b.group(&mut rp, 3, &binding.bind);
                self.draw_buckets(&mut rp, &mut b, &[(mesh_idx, tex_key, start, count)]);
            }
            counts = b.n;
        }
        self.note_pass(counts, rec);
        self.submit(gpu, encoder);
    }

    /// The target the last [`Self::surface_depth_pass`] wrote, or `None` when
    /// it had nothing to draw (or never ran).
    pub fn surface_depth_view(&self) -> Option<&wgpu::TextureView> {
        self.surface.get(self.surface_active?).map(|s| &s.view)
    }

    /// Give back the see-through depth targets: call it in a frame no screen
    /// shader reads them, so a project that stops using `sceneSurfaceDepth`
    /// stops holding a depth buffer for it.
    pub fn drop_surface_depth(&mut self) {
        self.surface.clear();
        self.surface_active = None;
    }

    /// How many see-through depth targets are held now, how many were ever
    /// allocated, and how many times the pass has drawn.
    pub fn surface_depth_stats(&self) -> (usize, u64, u64) {
        (self.surface.len(), self.surface_targets_made, self.surface_passes)
    }

    /// Whether the last colour pass kept the depth the prepass primed rather
    /// than clearing it: true for a pass drawn straight after a prepass.
    pub fn last_pass_kept_primed_depth(&self) -> bool {
        self.last_pass_kept_primed_depth
    }

    /// How many opaque buckets the last colour pass drew through the
    /// depth-Equal pipeline, each visible pixel shaded once.
    pub fn last_pass_equal_buckets(&self) -> usize {
        self.last_pass_equal_buckets
    }

    /// How many of [`Self::last_pass_equal_buckets`] were meshed terrain.
    pub fn last_pass_equal_terrain_buckets(&self) -> usize {
        self.last_pass_equal_terrain_buckets
    }

    /// Keep the depth the prepass primed in the colour pass (the default), or
    /// clear it as before: the same picture either way, which is what a test
    /// compares; only the work behind it differs.
    pub fn set_keep_primed_depth(&mut self, on: bool) {
        self.keep_primed_depth = on;
    }

    /// Draw prepass-covered opaque buckets with the depth-Equal pipeline
    /// that makes no coverage cuts of its own (the default), or as before.
    pub fn set_use_primed_pipeline(&mut self, on: bool) {
        self.use_primed_pipeline = on;
    }

    /// Draw what the surfaces are instead of how they are lit
    /// ([`DebugView`]), or the shading again with [`DebugView::Off`].
    pub fn set_debug_view(&mut self, view: DebugView) {
        self.debug_view = view;
    }

    /// The debug view drawn now.
    pub fn debug_view(&self) -> DebugView {
        self.debug_view
    }

    /// Light Physical surfaces' diffuse on the same scale as Classic ones
    /// (`true`): a sun of colour c lights a white surface facing it to c in
    /// both models, so switching a surface to Physical keeps its brightness
    /// and only adds the highlight. `false` (the default) keeps Physical
    /// diffuse π dimmer, the albedo/π of a strict Lambert term, as every
    /// surface drew before the setting. Specular and reflections are the
    /// same either way.
    pub fn set_physical_light_matched(&mut self, on: bool) {
        self.physical_light_matched = on;
    }

    /// Whether Physical diffuse is on Classic's scale
    /// ([`Self::set_physical_light_matched`]).
    pub fn physical_light_matched(&self) -> bool {
        self.physical_light_matched
    }

    /// Leave out of the sun's shadow map the instances outside its box (the
    /// default), or draw every opaque one the frame gives it, as before.
    pub fn set_sun_map_cull(&mut self, on: bool) {
        self.sun_map_cull = on;
    }

    /// Skip a state set in a render pass when the same object is already
    /// bound in that slot (the default), or issue every one as before. The
    /// same picture either way, which is what a test compares; only the
    /// commands recorded differ ([`Self::last_pass_encode`]).
    pub fn set_state_elision(&mut self, on: bool) {
        self.elide_state = on;
    }

    /// What the last render pass recorded: its draws and the state sets
    /// issued and skipped around them.
    pub fn last_pass_encode(&self) -> EncodeStats {
        self.encode_last
    }

    /// What every pass encoded since the last call, CPU times included, and
    /// start counting again. A caller that takes these once a frame reads a
    /// frame's worth.
    pub fn take_encode_stats(&mut self) -> EncodeStats {
        std::mem::take(&mut self.encode_frame)
    }

    /// A render pass is done: its counts become the last pass's and join the
    /// totals. `rec` is when its recording began.
    fn note_pass(&mut self, mut n: EncodeStats, rec: floptle_core::profile::Span) {
        n.record_ms = rec.ms();
        self.encode_last = n;
        self.encode_frame.add(&n);
    }

    /// Bucketing and uploads for a pass took the time since `t`.
    fn note_bucket(&mut self, t: floptle_core::profile::Span) {
        self.encode_frame.bucket_ms += t.ms();
    }

    /// Finish `encoder` and submit it, timed and counted.
    fn submit(&mut self, gpu: &Gpu, encoder: wgpu::CommandEncoder) {
        let t = floptle_core::profile::Span::new();
        gpu.queue.submit([encoder.finish()]);
        self.encode_frame.submits += 1;
        self.encode_frame.submit_ms += t.ms();
    }

    /// The group(1) bind a bucket draws with: the material picture when one
    /// overrides, else the mesh's own.
    fn bucket_bind<'a>(&'a self, mesh: &'a RegisteredMesh, tex_key: Option<u32>) -> &'a wgpu::BindGroup {
        match tex_key {
            Some(t) => &self.textures[t as usize].bind,
            None => &mesh.tex_bind,
        }
    }

    /// Draw `buckets` (mesh, texture, start, count) through `b` with
    /// whatever pipeline is bound.
    fn draw_buckets<'a>(&'a self, rp: &mut wgpu::RenderPass<'_>, b: &mut Bound<'a>, buckets: &[(usize, Option<u32>, u32, u32)]) {
        for &(mesh_idx, tex_key, start, count) in buckets {
            let mesh = &self.meshes[mesh_idx];
            b.mesh(rp, &mesh.gpu_mesh, self.bucket_bind(mesh, tex_key), start, count);
        }
    }

    /// [`Self::draw_buckets`] through `full`, except the runs of buckets
    /// [`Raster::bucket_path`] leaves lean, which draw through `unlit`. The buckets keep
    /// their order: only the pipeline changes, where the kind does.
    fn draw_buckets_split<'a>(
        &'a self,
        rp: &mut wgpu::RenderPass<'_>,
        b: &mut Bound<'a>,
        raws: &[InstanceRaw],
        buckets: &[(usize, Option<u32>, u32, u32)],
        full: &'a LazyPipeline,
        unlit: &'a wgpu::RenderPipeline,
    ) {
        let mut rest = buckets;
        while let Some(first) = rest.first() {
            let flat = self.bucket_path(raws, first).is_none();
            let mut run = 0;
            for t in rest {
                let why = self.bucket_path(raws, t);
                if why.is_none() != flat {
                    break;
                }
                match why {
                    None => b.n.lean(t.3),
                    Some(w) => b.n.full(t.3, w),
                }
                run += 1;
            }
            // `full` is built only for a run that needs it.
            b.pipeline(rp, if flat { unlit } else { full.get() });
            self.draw_buckets(rp, b, &rest[..run]);
            rest = &rest[run..];
        }
    }

    /// Count `buckets` as full draws, each for [`Self::fixed_path`] with
    /// `fixed`.
    fn count_fixed(&self, n: &mut EncodeStats, raws: &[InstanceRaw], buckets: &[(usize, Option<u32>, u32, u32)], fixed: FullWhy) {
        for t in buckets {
            n.full(t.3, self.fixed_path(raws, t, fixed));
        }
    }

    /// Draw `.flsl` buckets through their own pipelines and group(3).
    fn draw_flsl_buckets<'a>(&'a self, rp: &mut wgpu::RenderPass<'_>, b: &mut Bound<'a>, buckets: &[FlslBucket]) {
        for &(mesh_idx, tex_key, bind_id, skinned, start, count) in buckets {
            let binding = &self.flsl_bindings[bind_id as usize];
            let shader = &self.flsl_shaders[binding.shader.0 as usize];
            let mesh = &self.meshes[mesh_idx];
            let fogless = !skinned && self.flsl_fogless();
            let p = &mut b.n.shader_paths;
            if fogless {
                p.flsl_fogless_draws += 1;
                p.flsl_fogless_instances += count;
            } else {
                p.flsl_full_draws += 1;
                p.flsl_full_instances += count;
            }
            b.pipeline(
                rp,
                if skinned {
                    shader.skin_pipeline()
                } else if fogless {
                    shader.fogless_pipeline()
                } else {
                    &shader.pipeline
                },
            );
            b.group(rp, 3, &binding.bind);
            b.mesh(rp, &mesh.gpu_mesh, self.bucket_bind(mesh, tex_key), start, count);
        }
    }
}

/// The sampled textures the engine binds to every raster surface's fragment
/// stage before a material shader's own slots: the terrain palette twice and
/// the sun shadow map (group 0), the surface's six maps (group 1), and the
/// field, its colour, GI, the depth prepass, the sky, the scene history and
/// the reflection probes (group 2). Guarded against the layouts by
/// `tests/flsl_texture_slots.rs`, which builds a shader at exactly the limit
/// this leaves.
pub const FLSL_ENGINE_TEXTURES: u32 = 16;

/// Find (or make) the depth target for `size` in a small cache of them,
/// returning its index and whether it had to be allocated.
///
/// The cache is small and evicts the least recently used, because the set of
/// sizes a frame asks for is small and stable (the window, a docked panel, a
/// render target or two) and each entry is a full-frame depth texture.
fn claim_depth_slot(
    slots: &mut Vec<PrepassSlot>,
    seq: &mut u64,
    gpu: &Gpu,
    size: wgpu::Extent3d,
    label: &str,
) -> (usize, bool) {
    /// Enough for the window, a docked Game panel and a couple of render
    /// targets. Past that the least-used goes, which costs one reallocation
    /// on the frame a view comes back — far better than holding depth
    /// buffers for every panel size a window was ever dragged through.
    const MAX_SLOTS: usize = 4;
    *seq += 1;
    if let Some(i) = slots.iter().position(|s| s.size == size) {
        slots[i].used = *seq;
        return (i, false);
    }
    let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: Gpu::DEPTH_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    let slot = PrepassSlot { size, tex, view, token: *seq, used: *seq };
    let i = if slots.len() < MAX_SLOTS {
        slots.push(slot);
        slots.len() - 1
    } else {
        let lru = slots.iter().enumerate().min_by_key(|(_, s)| s.used).map(|(i, _)| i).unwrap_or(0);
        slots[lru] = slot;
        lru
    };
    (i, true)
}

/// One pipeline of the see-through depth pass ([`Raster::surface_depth_pass`]):
/// the depth prepass's layout (groups 0 and 1) and state, through
/// `fs_surface_depth`.
fn surface_depth_pipeline(
    (device, cache): (&wgpu::Device, Option<&wgpu::PipelineCache>),
    module: &wgpu::ShaderModule,
    globals_layout: &wgpu::BindGroupLayout,
    tex_layout: &wgpu::BindGroupLayout,
    vs_entry: &str,
    tag: &str,
) -> wgpu::RenderPipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("raster-surface-depth"),
        bind_group_layouts: &[Some(globals_layout), Some(tex_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(&format!("raster-surface-depth{tag}")),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(vs_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Vertex::LAYOUT, INSTANCE_LAYOUT],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: Gpu::DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_surface_depth"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[],
        }),
        multiview_mask: None,
        cache,
    })
}

/// Material texture slots a device with these per-stage limits leaves: each
/// slot is a texture and its sampler, and either can run out.
pub fn flsl_slots_within(textures: u32, samplers: u32) -> usize {
    textures.saturating_sub(FLSL_ENGINE_TEXTURES).min(samplers.saturating_sub(FLSL_ENGINE_SAMPLERS)) as usize
}

/// [`Raster::flsl_fits`] for a device with these per-stage limits.
pub fn flsl_fits_within(tex_slots: usize, textures: u32, samplers: u32) -> Result<(), String> {
    let free = flsl_slots_within(textures, samplers);
    if tex_slots <= free {
        return Ok(());
    }
    Err(format!(
        "uses {tex_slots} texture slot(s), and this GPU allows {free}: it binds {textures} sampled textures \
         and {samplers} samplers per fragment stage, and the engine's own lighting takes \
         {FLSL_ENGINE_TEXTURES} and {FLSL_ENGINE_SAMPLERS} of them. Drop a slot, or build the texture \
         from noise in the shader"
    ))
}

/// The samplers the engine binds beside them: the palette's two and the
/// shadow comparison (group 0), one per surface map (group 1), and the
/// field's, the sky's, the scene history's and the probes' (group 2).
pub const FLSL_ENGINE_SAMPLERS: u32 = 13;

/// A picture's identity on the GPU: its shape, its pixels, and whether it
/// carries a mip chain (the same pixels with and without are two uploads).
fn picture_key(t: &TextureData, mips: bool, coverage: AlphaCoverage) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    h.write_u32(t.width);
    h.write_u32(t.height);
    h.write_u8(mips as u8);
    // Without mips there are no smaller levels for the coverage to change.
    if mips && coverage != AlphaCoverage::Auto {
        coverage.hash(&mut h);
    }
    h.write(&t.pixels);
    h.finish()
}

/// Upload an RGBA8 image as a single-level sRGB texture (base-color data is sRGB).
/// The raw (un-decoded) view of an sRGB-uploaded image — what every surface-map
/// slot binds. Falls back to the ordinary view for a texture that was not
/// uploaded as sRGB (a render target in the float scene format), where there is
/// no decode to undo.
/// An anisotropy a sampler takes: 1, 2, 4, 8 or 16, the nearest at or
/// below `level` (0 is 1).
pub fn anisotropy_level(level: u32) -> u16 {
    match level {
        0..=1 => 1,
        2..=3 => 2,
        4..=7 => 4,
        8..=15 => 8,
        _ => 16,
    }
}

fn linear_view_of(tex: &wgpu::Texture) -> wgpu::TextureView {
    if tex.format() == wgpu::TextureFormat::Rgba8UnormSrgb {
        tex.create_view(&wgpu::TextureViewDescriptor {
            format: Some(wgpu::TextureFormat::Rgba8Unorm),
            ..Default::default()
        })
    } else {
        tex.create_view(&wgpu::TextureViewDescriptor::default())
    }
}

fn upload_texture(gpu: &Gpu, t: &TextureData) -> wgpu::Texture {
    upload_texture_mips(gpu, t, false, 0, AlphaCoverage::Auto)
}

/// The bytes texture `t` holds on the GPU, every mip level counted.
fn texture_size_bytes(t: &wgpu::Texture) -> u64 {
    let texel = u64::from(t.format().block_copy_size(None).unwrap_or(4));
    (0..t.mip_level_count())
        .map(|l| u64::from((t.width() >> l).max(1)) * u64::from((t.height() >> l).max(1)) * texel)
        .sum::<u64>()
        * u64::from(t.depth_or_array_layers())
}

/// `t` with its sides halved `drop` times, a box filter each time, while
/// both stay at least 256 texels: the top levels of the mip chain a lower
/// texture quality leaves out.
fn drop_top_mips(t: &TextureData, drop: u32) -> Option<TextureData> {
    let (mut w, mut h) = (t.width.max(1), t.height.max(1));
    let mut cur: Option<Vec<u8>> = None;
    for _ in 0..drop {
        if w.min(h) < 512 {
            break;
        }
        let src = cur.as_deref().unwrap_or(&t.pixels);
        let (nw, nh) = (w / 2, h / 2);
        let mut next = vec![0u8; (nw * nh * 4) as usize];
        for y in 0..nh {
            for x in 0..nw {
                for c in 0..4u32 {
                    let p = |px: u32, py: u32| src[((py * w + px) * 4 + c) as usize] as u32;
                    let (sx, sy) = (x * 2, y * 2);
                    let avg = (p(sx, sy) + p(sx + 1, sy) + p(sx, sy + 1) + p(sx + 1, sy + 1) + 2) / 4;
                    next[((y * nw + x) * 4 + c) as usize] = avg as u8;
                }
            }
        }
        cur = Some(next);
        (w, h) = (nw, nh);
    }
    cur.map(|pixels| TextureData { pixels, width: w, height: h })
}

/// Upload an RGBA8 image as an sRGB texture; if `gen_mips`, generate a full mip chain
/// (box-filtered on the CPU) so it can be sampled trilinearly without shimmering when
/// minified into the distance. A mipmapped picture loses its top `drop`
/// levels first ([`drop_top_mips`]).
fn upload_texture_mips(gpu: &Gpu, t: &TextureData, gen_mips: bool, drop: u32, coverage: AlphaCoverage) -> wgpu::Texture {
    let smaller = if gen_mips && drop > 0 { drop_top_mips(t, drop) } else { None };
    let t = smaller.as_ref().unwrap_or(t);
    let w0 = t.width.max(1);
    let h0 = t.height.max(1);
    let mip_count = if gen_mips { full_mip_count(w0, h0) } else { 1 };
    let texture = picture_texture(gpu, w0, h0, mip_count);
    write_mip_chain(gpu, &texture, 0, t, mip_count, coverage);
    texture
}

/// How many levels a full mip chain under a `w0` by `h0` picture has,
/// level 0 counted.
fn full_mip_count(w0: u32, h0: u32) -> u32 {
    1 + (w0.max(h0) as f32).log2().floor() as u32
}

/// An empty sRGB picture on the GPU, `mip_count` levels deep.
fn picture_texture(gpu: &Gpu, w0: u32, h0: u32, mip_count: u32) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("raster-basecolor"),
        size: wgpu::Extent3d { width: w0, height: h0, depth_or_array_layers: 1 },
        mip_level_count: mip_count.max(1),
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        // COPY_SRC: a picture a merged model's override brings is copied into
        // a texture array on the GPU at first use (`Raster::pool_registered`).
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
        // So the same pixels can also be read raw, for the surface maps that are
        // data rather than colour. See `TexBind::linear_view`.
        view_formats: &[wgpu::TextureFormat::Rgba8Unorm],
    })
}

/// A picture's levels as the GPU will hold them, worked out ahead of the
/// upload: the top levels a lower texture quality leaves out already cut,
/// and the mip chain already filtered. Needs no GPU, so a worker thread can
/// build one, and the frame that uploads it ([`Raster::replace_texture_prepared`])
/// only copies bytes. Filtering a 2048-texel picture's chain is tens of
/// milliseconds; done on the frame for every picture a game has loaded, a
/// texture-quality change stopped it for seconds.
pub struct PreparedTexture {
    /// Level 0 and, for a mipmapped picture, every level under it: width,
    /// height, RGBA8 pixels.
    levels: Vec<(u32, u32, Vec<u8>)>,
    /// What the levels were prepared for: an upload at anything else would
    /// not be the picture [`Raster::replace_texture`] makes.
    drop: u32,
    mips: bool,
    coverage: AlphaCoverage,
}

impl PreparedTexture {
    /// The levels of `data` for a texture sampled as `sampling` says, at
    /// texture quality `drop` (see [`Raster::set_texture_quality`]).
    pub fn new(data: TextureData, sampling: TexSampling, drop: u32) -> Self {
        let drop = drop.min(2);
        let mips = matches!(sampling.filter, TexFilter::SmoothMipmaps);
        let coverage = sampling.coverage;
        let t = if mips && drop > 0 { drop_top_mips(&data, drop) } else { None }.unwrap_or(data);
        let (w0, h0) = (t.width.max(1), t.height.max(1));
        let mip_count = if mips { full_mip_count(w0, h0) } else { 1 };
        let under = if mip_count > 1 { mip_levels(&t, mip_count, coverage) } else { Vec::new() };
        let mut levels = Vec::with_capacity(mip_count as usize);
        levels.push((w0, h0, t.pixels));
        levels.extend(under);
        Self { levels, drop, mips, coverage }
    }
}

/// Write ready-made `levels` (width, height, RGBA8 pixels, level 0 first)
/// into layer `layer` of `texture`.
pub(crate) fn write_levels(gpu: &Gpu, texture: &wgpu::Texture, layer: u32, levels: &[(u32, u32, Vec<u8>)]) {
    for (level, (w, h, pixels)) in levels.iter().enumerate() {
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: level as u32,
                origin: wgpu::Origin3d { x: 0, y: 0, z: layer },
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * w), rows_per_image: Some(*h) },
            wgpu::Extent3d { width: *w, height: *h, depth_or_array_layers: 1 },
        );
    }
}

/// Write `t` and, past level 0, its box-filtered mips into layer `layer` of
/// `texture`, `mip_count` levels in all. One writer for a standalone picture
/// and a layer of a pooled array, so the two hold the same bytes.
pub(crate) fn write_mip_chain(gpu: &Gpu, texture: &wgpu::Texture, layer: u32, t: &TextureData, mip_count: u32, coverage: AlphaCoverage) {
    let (w0, h0) = (t.width.max(1), t.height.max(1));
    let gen_mips = mip_count > 1;
    let write = |level: u32, w: u32, h: u32, pixels: &[u8]| {
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: level,
                origin: wgpu::Origin3d { x: 0, y: 0, z: layer },
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * w), rows_per_image: Some(h) },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
    };
    write(0, w0, h0, &t.pixels);
    if gen_mips {
        for (level, (w, h, pixels)) in mip_levels(t, mip_count, coverage).into_iter().enumerate() {
            write(level as u32 + 1, w, h, &pixels);
        }
    }
}

/// The alpha a cutout surface keeps a pixel at or above (the default cutoff,
/// 0.5), for [`mip_levels`]' coverage under [`AlphaCoverage::Auto`].
const COVERAGE_CUTOFF: u8 = 128;

/// Levels 1.. of `t`'s mip chain, `mip_count` levels in all counting level 0:
/// each a box filter of the one before.
///
/// **A cutout picture keeps its coverage** ([`AlphaCoverage`]). Under
/// `Auto` one whose alpha is only ever 0 or 255 is a cutout (hair cards,
/// leaves, a fence), drawn where its alpha passes the cutoff; box-filtered,
/// thin strands average to below the cutoff level by level, so far away the
/// hair thins out and the leaves vanish. Each of its levels has its alpha
/// scaled so the share of pixels passing the cutoff matches level 0's. A
/// picture with any alpha in between is left as it was: its alpha is a blend
/// amount, and scaling it would change its look. `Cutoff` keeps any
/// picture's coverage at its own cutoff, soft alpha included; `Off` none.
pub(crate) fn mip_levels(t: &TextureData, mip_count: u32, coverage: AlphaCoverage) -> Vec<(u32, u32, Vec<u8>)> {
    let (w0, h0) = (t.width.max(1), t.height.max(1));
    let alphas = || t.pixels.as_chunks::<4>().0.iter().map(|p| p[3]);
    let (cutout, cutoff) = match coverage {
        AlphaCoverage::Auto => (alphas().all(|a| a == 0 || a == 255) && alphas().any(|a| a == 0) && alphas().any(|a| a == 255), COVERAGE_CUTOFF),
        AlphaCoverage::Off => (false, COVERAGE_CUTOFF),
        AlphaCoverage::Cutoff(c) => (true, c.max(1)),
    };
    let passing = |px: &[u8], scale: f32| {
        let n = px.len() / 4;
        px.as_chunks::<4>().0.iter().filter(|p| (p[3] as f32 * scale).min(255.0) >= cutoff as f32).count() as f32 / n.max(1) as f32
    };
    let want = if cutout { passing(&t.pixels, 1.0) } else { 0.0 };
    let mut out = Vec::new();
    let mut cur = t.pixels.clone();
    let (mut cw, mut ch) = (w0, h0);
    for _ in 1..mip_count {
        let nw = (cw >> 1).max(1);
        let nh = (ch >> 1).max(1);
        let mut next = vec![0u8; (nw * nh * 4) as usize];
        for y in 0..nh {
            for x in 0..nw {
                let sx = (x * 2).min(cw - 1);
                let sy = (y * 2).min(ch - 1);
                let sx1 = (sx + 1).min(cw - 1);
                let sy1 = (sy + 1).min(ch - 1);
                for c in 0..4u32 {
                    let p = |px: u32, py: u32| cur[((py * cw + px) * 4 + c) as usize] as u32;
                    let avg = (p(sx, sy) + p(sx1, sy) + p(sx, sy1) + p(sx1, sy1) + 2) / 4;
                    next[((y * nw + x) * 4 + c) as usize] = avg as u8;
                }
            }
        }
        // The chain goes on from the plain box filter; only the level written
        // is scaled, so the scale does not compound down the chain.
        let mut written = next.clone();
        if cutout && want > 0.0 {
            let (mut lo, mut hi) = (0.0f32, 8.0f32);
            for _ in 0..20 {
                let mid = (lo + hi) * 0.5;
                if passing(&next, mid) < want {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            // `hi` is the least scale reaching the share; one a hair under
            // it may land closer (a level of near-equal alphas jumps from
            // none passing to all).
            let scale = if want - passing(&next, lo) < passing(&next, hi) - want { lo } else { hi };
            for p in written.as_chunks_mut::<4>().0 {
                p[3] = (p[3] as f32 * scale).min(255.0) as u8;
            }
        }
        out.push((nw, nh, written));
        cur = next;
        cw = nw;
        ch = nh;
    }
    out
}

/// Pack a model matrix + a plain matte color into an `InstanceRaw`.
pub fn instance_of(model: Mat4, color: [f32; 3]) -> InstanceRaw {
    instance_of_mat(model, &MaterialParams::flat(color))
}

/// What keeps a bucket off `fs_unlit` whatever the frame: `None` when every
/// instance is [`plain_unlit`], else the first one that is not, as terrain
/// (a chunk, or a triplanar, hex or anti-tiled surface) or lit. Stops at
/// that instance, so a lit bucket costs one look. `None` is what `fs_unlit`
/// (`Raster::unlit_pipeline`) draws exactly as `fs` would.
fn lean_blocker(raws: &[InstanceRaw], b: &(usize, Option<u32>, u32, u32)) -> Option<FullWhy> {
    let Some(r) = raws.get(b.2 as usize..(b.2 + b.3) as usize).filter(|r| !r.is_empty()) else {
        return Some(FullWhy::Lit);
    };
    let odd = r.iter().find(|r| !plain_unlit(r))?;
    Some(if is_terrain(odd) || !plain_surface(odd) { FullWhy::Terrain } else { FullWhy::Lit })
}

/// One instance `fs_unlit` draws as `fs` would: unlit, not terrain, and its
/// tiling (`tile_flags`) none or a UV window without hexagons.
fn plain_unlit(r: &InstanceRaw) -> bool {
    (r.params[2] as u32) & 1 == 1 && !is_terrain(r) && plain_surface(r)
}

/// An instance's tiling (`tile_flags`) is none or a UV window without
/// hexagons or anti-tiling: what `fs_unlit` can draw.
fn plain_surface(r: &InstanceRaw) -> bool {
    let flags = (r.rim[3] + 0.5) as u32;
    let mode = flags & 3;
    let antitile = (flags >> 14) & 63;
    mode != 2 && antitile == 0
}

/// Pack a model matrix + a full [`MaterialParams`] into an `InstanceRaw`, computing
/// the inverse-transpose normal matrix from its upper-3×3.
/// Is this instance a meshed-terrain chunk (the `terrain_splat` flag)?
///
/// The one thing the CPU-side pass routing needs to know about terrain, and it
/// needs to know it because terrain does not read `color.a` as opacity: the
/// shader forces the surface opaque (its vertex alpha is a palette slot) and
/// the instance alpha is instead the dissolve-in of a chunk that just streamed
/// in. Reading the flag back off the packed instance rather than threading a
/// parallel bool through every draw list keeps the two in step by construction.
pub fn is_terrain(raw: &InstanceRaw) -> bool {
    raw.normal_mat[2][3] > 0.5
}

/// This instance's [`SurfaceExtras`] index, unpacked from `normal_mat[1].w`
/// (which carries `modulate_bit | (ext_index << 1)`).
pub fn ext_index_of(raw: &InstanceRaw) -> u32 {
    (raw.normal_mat[1][3] as u32) >> 1
}

/// The most depth layers glass will be split into, however high the scene asks.
///
/// Each layer costs one capture of the scene colour and one more draw pass, and
/// the returns fall away fast: two covers a tank, a window with a bottle behind
/// it, a pair of doors. The number itself lives with the scene field it bounds,
/// so a `.ron` and a draw call cannot disagree about it.
pub const MAX_GLASS_LAYERS: u32 = floptle_core::Light::MAX_REFRACTION_LAYERS;

/// How far an instance's origin is from the eye.
///
/// Camera-relative rendering is what makes this a one-liner: the view
/// matrix carries no translation, so an instance's model translation already is
/// its position relative to the camera and its length is the distance. No view
/// matrix has to be threaded in to sort by depth.
fn instance_depth(raw: &InstanceRaw) -> f32 {
    let t = raw.model[3];
    (t[0] * t[0] + t[1] * t[1] + t[2] * t[2]).sqrt()
}

/// Which layer a depth falls in, given [`Raster::transmissive_cuts`]' descending
/// cuts. **0 is the farthest**, because that is the order glass draws in.
fn layer_of(depth: f32, cuts: &[f32]) -> usize {
    cuts.iter().filter(|c| depth < **c).count()
}

/// Set an already-built instance's [`SurfaceExtras`] index, leaving the
/// paint-modulate bit it shares the lane with alone.
///
/// For a caller that builds instances through helpers which have no `Raster` to
/// ask for an index — it stamps the value on afterwards instead of threading the
/// renderer through every one of them.
pub fn set_ext_index(raw: &mut InstanceRaw, ext: u32) {
    let modul = (raw.normal_mat[1][3] as u32) & 1;
    raw.normal_mat[1][3] = (modul | (ext << 1)) as f32;
}

/// The most material slots one merged model may carry in a single instance.
/// Eight keeps a table's header in one extras entry (seven slot starts).
pub const MAX_SLOTS: usize = 8;

/// `normal_mat[2].w` of an instance whose material comes from a slot table
/// ([`Raster::push_slot_table`]) picked per vertex. Plain instances hold 0
/// there and terrain chunks 1 or more, so the three never meet.
pub const SLOT_MARK: f32 = -1.0;

/// Whether an instance draws a merged model's slot table.
pub fn is_slotted(raw: &InstanceRaw) -> bool {
    raw.normal_mat[2][3] < -0.5
}

/// One slot's eight lanes in a slot table: the six material lanes an instance
/// of that material would carry (exactly what [`instance_of_mat`] packs),
/// then its extras index, unlit flag and the layers of its base and normal
/// pictures, then the layers of its other four (zero for a model drawn
/// through ordinary 2D textures).
fn slot_record(m: &MaterialParams, layers: [u8; SURFACE_SLOTS]) -> [[f32; 4]; 8] {
    let l = layers.map(f32::from);
    let raw = instance_of_mat(Mat4::IDENTITY, m);
    [
        raw.color,
        raw.emissive,
        raw.specular,
        [raw.params[0], raw.params[1], 0.0, raw.params[3]],
        raw.rim,
        raw.tile,
        [m.ext_index as f32, if m.unlit { 1.0 } else { 0.0 }, l[0], l[1]],
        [l[2], l[3], l[4], l[5]],
    ]
}

/// The instance that draws a merged model from slot table `table`: its
/// transform, and material lanes that change nothing (white, no glow, no rim,
/// ambient ×1), which a node's `Tint` then modifies exactly as it modifies
/// any instance; the shader lays them over each vertex's slot. The paint
/// base is the merged mesh's own (`paint_base`), as for a plain instance.
pub fn instance_of_slots(model: Mat4, table: u32, paint_base: u32, paint_modulate: bool) -> InstanceRaw {
    let mut raw = instance_of_mat(model, &MaterialParams::flat([1.0; 3]));
    raw.normal_mat[0][3] = 0.0;
    raw.normal_mat[1][3] = (u32::from(paint_modulate) | (table << 1)) as f32;
    raw.normal_mat[2][3] = SLOT_MARK;
    raw.color = [1.0, 1.0, 1.0, 1.0];
    raw.emissive = [0.0; 4];
    raw.specular = [0.0; 4];
    raw.params = [0.0, 0.0, (paint_base << 1) as f32, 1.0];
    raw.rim = [0.0; 4];
    raw.tile = [0.0; 4];
    raw
}

/// One mesh of a model's parts laid end to end, and the first vertex of each
/// part after the first: what a merged model registers and its slot table's
/// starts. A part's colours ride along; a part without any is painted white,
/// which multiplies by one. `None` for fewer than two parts, more than
/// [`MAX_SLOTS`], an empty part, or more vertices than an f32 holds exactly.
pub fn merge_parts(parts: &[&crate::mesh::MeshData]) -> Option<(crate::mesh::MeshData, Vec<u32>)> {
    if parts.len() < 2 || parts.len() > MAX_SLOTS || parts.iter().any(|p| p.vertices.is_empty()) {
        return None;
    }
    let total: usize = parts.iter().map(|p| p.vertices.len()).sum();
    if total >= 1 << 24 {
        return None;
    }
    let colored = parts.iter().any(|p| p.colors.as_ref().is_some_and(|c| c.len() == p.vertices.len()));
    let mut out = crate::mesh::MeshData {
        vertices: Vec::with_capacity(total),
        indices: Vec::with_capacity(parts.iter().map(|p| p.indices.len()).sum()),
        colors: colored.then(|| Vec::with_capacity(total)),
    };
    let mut starts = Vec::with_capacity(parts.len() - 1);
    for (i, p) in parts.iter().enumerate() {
        let base = out.vertices.len() as u32;
        if i > 0 {
            starts.push(base);
        }
        out.vertices.extend_from_slice(&p.vertices);
        out.indices.extend(p.indices.iter().map(|&ix| ix + base));
        if let Some(c) = out.colors.as_mut() {
            match p.colors.as_ref().filter(|c| c.len() == p.vertices.len()) {
                Some(pc) => c.extend_from_slice(pc),
                None => c.extend(std::iter::repeat_n([255u8; 4], p.vertices.len())),
            }
        }
    }
    Some((out, starts))
}

/// The packed tiling flags an instance carries in `rim.w`: bits 0-1 the mode,
/// 2-13 the UV rotation in tenths of a degree, 14-19 the anti-tiling amount in
/// 63rds. An exact small integer in f32 (well under 2^24); `hex_tile.wgsl`'s
/// `tile_flags_*` decode it. Rotation only means anything in mode 1.
pub fn tile_flags(m: &MaterialParams) -> f32 {
    let rot = ((m.tile_rotation.rem_euclid(360.0) * 10.0).round() as u32) % 3600;
    let anti = (m.tile_antitile.clamp(0.0, 1.0) * 63.0).round() as u32;
    (m.tile_mode.min(2) as u32 | (rot << 2) | (anti << 14)) as f32
}

pub fn instance_of_mat(model: Mat4, m: &MaterialParams) -> InstanceRaw {
    // The inverse-transpose is correct under rotation + non-uniform scale; guard a
    // degenerate (zero/singular) scale, whose non-invertible 3×3 would otherwise
    // emit NaN normals and blacken that object's lighting.
    let m3 = glam::Mat3::from_mat4(model);
    let nm = if m3.determinant().abs() > 1e-12 { m3.inverse().transpose() } else { m3 };
    InstanceRaw {
        model: model.to_cols_array_2d(),
        // n0.w = the terrain color base (0 = none): a plain index, not bit-packed, so
        // unlike params.z it needs no decode ceremony — but it is still read only in
        // `vs`, where it is exact off the attribute rather than interpolated.
        normal_mat: [
            [nm.x_axis.x, nm.x_axis.y, nm.x_axis.z, m.terrain_paint_base as f32],
            // n1.w packs two things, on the same rule params.z follows: bit 0 =
            // paint-modulate, bits 1.. = this instance's surface EXTRAS index
            // (0 = the neutral entry). Both are read only in `vs`, exact off the
            // attribute — a ~16.7M integer that got perspective-interpolated
            // could land one entry over and read another material's roughness.
            [
                nm.y_axis.x,
                nm.y_axis.y,
                nm.y_axis.z,
                (u32::from(m.paint_modulate) | (m.ext_index << 1)) as f32,
            ],
            // n2.w: 0 not terrain, else 1 + (the fine paint volume + 1, 0 none).
            [nm.z_axis.x, nm.z_axis.y, nm.z_axis.z, if m.terrain_splat { 1.0 + m.terrain_fine.min(crate::fine_paint::VOLUMES as u32) as f32 } else { 0.0 }],
        ],
        color: [m.color[0], m.color[1], m.color[2], m.alpha],
        emissive: [m.emissive[0], m.emissive[1], m.emissive[2], m.emissive_strength],
        specular: [m.specular[0], m.specular[1], m.specular[2], m.specular_strength],
        // params.z packs two things: bit 0 = unlit, bits 1.. = the vertex-paint base
        // (0 = unpainted). Exact in f32 up to 2^24; `alloc_paint` refuses past that.
        //
        // The fragment shader never sees this packing — `vs` decodes it and re-emits a
        // clean 0/1 into `VsOut.params.z`, because fs reads it as `> 0.5` (a THRESHOLD,
        // not a bit test): a raw packed value there would make every painted node
        // silently render unlit. Keep the decode in `vs`. See raster.wgsl's `vs`.
        params: [
            m.shininess,
            m.rim_strength,
            (u32::from(m.unlit) | (m.paint_base << 1)) as f32,
            m.ambient,
        ],
        rim: [m.rim[0], m.rim[1], m.rim[2], tile_flags(m)],
        tile: m.tile,
    }
}

impl InstanceRaw {
    /// Force this instance onto the UNLIT path, keeping whatever vertex-paint
    /// base it already carries.
    ///
    /// The 2D lighting composite corrects the frame by the difference between
    /// what the raster pass drew and what the 2D lights say, which is only
    /// right if the raster pass drew `albedo × alpha` and nothing else — so a
    /// surface on the 2D path is unlit in 3D terms.
    ///
    /// `params.z` packs `unlit | (paint_base << 1)`; setting bit 0 leaves the
    /// paint base where it is.
    pub fn force_unlit(&mut self) {
        self.params[2] = ((self.params[2] as u32) | 1) as f32;
    }
}

#[cfg(test)]
mod tests {

    /// A 64x64 picture of thin, scattered one-pixel strands, alpha 0 or 255.
    fn strands() -> super::TextureData {
        let (w, h) = (64u32, 64u32);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let mut seed = 0x2545_f491u32;
        let mut rand = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..90 {
            let (x, y0) = (rand() % w, rand() % h);
            let len = 8 + rand() % 40;
            for y in y0..(y0 + len).min(h) {
                let i = ((y * w + x) * 4) as usize;
                pixels[i..i + 4].copy_from_slice(&[90, 60, 30, 255]);
            }
        }
        super::TextureData { pixels, width: w, height: h }
    }

    fn coverage(px: &[u8]) -> f32 {
        px.as_chunks::<4>().0.iter().filter(|p| p[3] >= super::COVERAGE_CUTOFF).count() as f32 / (px.len() / 4) as f32
    }

    /// **A cutout picture's far levels keep its coverage**: thin strands,
    /// box-filtered, average below the cutoff and the hair thins out to
    /// nothing at a distance. Each level's share of pixels passing the cutoff
    /// stays near level 0's.
    #[test]
    fn a_cutout_keeps_its_coverage_down_the_mips() {
        let t = strands();
        let want = coverage(&t.pixels);
        assert!(want > 0.15 && want < 0.6, "fixture coverage {want}");
        let levels = super::mip_levels(&t, 5, super::AlphaCoverage::Auto);
        assert_eq!(levels.len(), 4);
        for (i, (w, h, px)) in levels.iter().enumerate() {
            assert_eq!(px.len() as u32, w * h * 4);
            let got = coverage(px);
            // Never thinner than level 0 (the box filter's level 4 keeps
            // about half); a near level can read thicker, a texel half on a
            // strand being as covered as one wholly on it.
            assert!(got > want - 0.1 && got < want + 0.25, "level {}: coverage {got} vs level 0's {want}", i + 1);
        }
    }

    /// **A picture told its cutoff keeps its coverage at that cutoff, soft
    /// alpha and all; one told Off is filtered plainly.** Soft strands (alpha
    /// 150 on 0, so `Auto` leaves them) keep their share above a 0.35 cutoff
    /// down the chain; the 0/255 strands under `Off` match `Auto`'s plain
    /// filter nowhere they were rescaled.
    #[test]
    fn a_cutoff_keeps_soft_alpha_coverage_and_off_keeps_none() {
        use super::AlphaCoverage;
        let mut soft = strands();
        for p in soft.pixels.as_chunks_mut::<4>().0.iter_mut() {
            if p[3] == 255 {
                p[3] = 150;
            }
        }
        let cutoff = 89u8; // 0.35
        let above = |px: &[u8]| px.as_chunks::<4>().0.iter().filter(|p| p[3] >= cutoff).count() as f32 / (px.len() / 4) as f32;
        let want = above(&soft.pixels);
        for (i, (_, _, px)) in super::mip_levels(&soft, 5, AlphaCoverage::Cutoff(cutoff)).iter().enumerate() {
            let got = above(px);
            assert!(got > want - 0.1 && got < want + 0.25, "level {}: coverage {got} above the cutoff vs level 0's {want}", i + 1);
        }
        // The plain filter, for contrast: the far levels lose it.
        let plain = super::mip_levels(&soft, 5, AlphaCoverage::Auto);
        assert!(above(&plain[3].2) < want - 0.1, "the fixture: plain mips kept the soft strands' coverage anyway");

        let t = strands();
        let off = super::mip_levels(&t, 5, AlphaCoverage::Off);
        let auto = super::mip_levels(&t, 5, AlphaCoverage::Auto);
        assert!(off[3].2 != auto[3].2, "the fixture: Auto rescaled nothing");
        assert!(coverage(&off[3].2) < coverage(&t.pixels) - 0.1, "Off kept the coverage");
    }

    /// **A picture with soft alpha is filtered as it always was**: its alpha
    /// is a blend amount, so its levels are the plain box filter.
    #[test]
    fn a_soft_alpha_picture_is_not_rescaled() {
        // Fully clear, fully solid and in between: only the in-between
        // alphas mark it as soft.
        let mut t = strands();
        for (i, p) in t.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if p[3] == 255 && i % 3 == 0 {
                p[3] = 120;
            }
        }
        let levels = super::mip_levels(&t, 5, super::AlphaCoverage::Auto);
        // Every level by hand: the rounded mean of each 2x2 block of the one
        // before.
        let (mut prev, mut pw) = (t.pixels.clone(), t.width);
        for (level, (w, _, px)) in levels.iter().enumerate() {
            for y in 0..*w {
                for x in 0..*w {
                    let a = |sx: u32, sy: u32| prev[((sy * pw + sx) * 4 + 3) as usize] as u32;
                    let mean = (a(2 * x, 2 * y) + a(2 * x + 1, 2 * y) + a(2 * x, 2 * y + 1) + a(2 * x + 1, 2 * y + 1) + 2) / 4;
                    assert_eq!(px[((y * w + x) * 4 + 3) as usize] as u32, mean, "level {} at {x},{y}", level + 1);
                }
            }
            (prev, pw) = (px.clone(), *w);
        }
    }
    use super::group_by_key;

    /// `force_unlit` sets the unlit bit and nothing else — the same lane
    /// carries the vertex-paint base, and clobbering it would silently unpaint
    /// every 2D-lit surface that had paint on it.
    #[test]
    fn forcing_unlit_keeps_the_paint_base() {
        let mut m = super::MaterialParams::flat([1.0, 1.0, 1.0]);
        m.paint_base = 1234;
        m.unlit = false;
        let mut raw = super::instance_of_mat(glam::Mat4::IDENTITY, &m);
        assert_eq!(raw.params[2] as u32, 1234 << 1, "unpacked: unlit off, base intact");
        raw.force_unlit();
        assert_eq!(raw.params[2] as u32, (1234 << 1) | 1, "unlit on, base still intact");
        // …and it is idempotent, because both gathers may reach the same value.
        raw.force_unlit();
        assert_eq!(raw.params[2] as u32, (1234 << 1) | 1);
    }

    /// The draw-list grouping contract: first-appearance bucket order (draw
    /// order determinism + transparent layering ride on it), members in input
    /// order — and O(N) by construction, because thousands of unique terrain
    /// chunk MeshIds hit this every frame (the scan-per-key version it
    /// replaced went quadratic and collapsed frame rate near big planets).
    /// **One sorting order apart is two depths under the engine's 2D camera.**
    /// The key kept the clip row's constant term, about 0.5 under `±ORTHO_DEPTH`,
    /// where an `f32` steps in about a thousandth of a world unit, and one
    /// order is a quarter of a thousandth: sprites whose orders were within
    /// about five of each other drew in list order, and a rigged character's
    /// parts overlapped wrongly.
    #[test]
    fn see_through_sprites_one_order_apart_sort_under_the_2d_camera() {
        use glam::{DVec3, Quat};
        let proj = crate::Projection::of_camera(60f32.to_radians(), true, 15.0, 0.05, 500.0);
        let cam = crate::RenderCamera::new(DVec3::new(3.0, -2.0, 10.0), Quat::IDENTITY, proj);
        let vp = cam.view_proj(16.0 / 9.0).to_cols_array_2d();
        let row = [vp[0][2], vp[1][2], vp[2][2], vp[3][2]];
        let step = floptle_core::SORT_ORDER_STEP;
        // Camera-relative, as every model matrix is (ADR-0015): the play plane
        // is 10 in front of the eye. Listed front to back, so only the key can
        // put them right.
        let at = |order: i32| {
            let mut r: super::InstanceRaw = bytemuck::Zeroable::zeroed();
            r.model[3] = [0.0, 0.0, -10.0 + order as f32 * step, 1.0];
            r
        };
        let items: Vec<(i32, super::InstanceRaw)> = (0..6).rev().map(|o| (o, at(o))).collect();
        let runs = super::runs_back_to_front(items.into_iter(), row);
        let drawn: Vec<i32> = runs.iter().map(|(k, _)| *k).collect();
        assert_eq!(drawn, vec![0, 1, 2, 3, 4, 5], "orders one apart must draw lowest first");
    }

    #[test]
    fn see_through_draws_run_far_to_near_and_ties_keep_their_order() {
        let at = |z: f32| {
            let mut r: super::InstanceRaw = bytemuck::Zeroable::zeroed();
            r.model[3] = [0.0, 0.0, z, 1.0];
            r
        };
        // Clip depth grows with -z here (a camera looking down -z).
        let row = [0.0, 0.0, -1.0, 0.0];
        let items = [('a', at(-1.0)), ('b', at(-5.0)), ('a', at(-5.0)), ('a', at(-3.0)), ('c', at(-3.0))];
        let runs = super::runs_back_to_front(items.iter().copied(), row);
        let keys: Vec<(char, usize)> = runs.iter().map(|(k, m)| (*k, m.len())).collect();
        // Farthest first; the two at -5 keep their order (b then a), and the
        // a at -5 runs on into the a at -3 as one draw.
        assert_eq!(keys, vec![('b', 1), ('a', 2), ('c', 1), ('a', 1)]);
    }

    #[test]
    fn group_by_key_preserves_first_appearance_order() {
        let items = [(7u32, 'a'), (3, 'b'), (7, 'c'), (9, 'd'), (3, 'e')];
        let groups = group_by_key(items.iter().copied());
        assert_eq!(
            groups,
            vec![(7, vec!['a', 'c']), (3, vec!['b', 'e']), (9, vec!['d'])]
        );
        // Unique-key flood (the terrain-chunk shape): every key its own bucket,
        // order intact. 20k keys must be instant — a scan-per-key version isn't.
        let many: Vec<(u32, u32)> = (0..20_000).map(|i| (i, i)).collect();
        let g = group_by_key(many.iter().copied());
        assert_eq!(g.len(), 20_000);
        assert_eq!(g[19_999], (19_999, vec![19_999]));
    }

    /// The passes' grouping writes straight into the upload list and must
    /// land exactly what [`group_by_key`] and a concatenation did: same
    /// buckets in the same order, members in input order, after whatever the
    /// list already held, and borrowed or owned items alike.
    #[test]
    fn bucket_into_lands_what_grouping_and_concatenating_did() {
        let mut seed = 7u32;
        let items: Vec<(u32, u32)> = (0..5_000)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Runs of one key, as a model's parts arrive, then a jump.
                ((seed >> 28) + (i / 7 % 3), i)
            })
            .collect();
        let mut want = vec![99u32, 98];
        let mut want_b = Vec::new();
        for (k, members) in group_by_key(items.iter().copied()) {
            want_b.push((k, want.len() as u32, members.len() as u32));
            want.extend_from_slice(&members);
        }
        let mut got = vec![99u32, 98];
        let got_b = super::bucket_into(items.iter().map(|(k, v)| (*k, v)), &mut got);
        assert_eq!(got_b, want_b);
        assert_eq!(got, want);
        let mut owned = Vec::new();
        assert_eq!(super::bucket_into(items.iter().copied(), &mut owned).len(), want_b.len());
        assert_eq!(owned[..], want[2..]);
    }

    /// **A point that stays put in the world stays put on the sun map's texel
    /// grid while the camera moves.** The map follows the camera, but only in
    /// whole texels: a point's position within its texel is the same from
    /// every camera, so a shadow edge does not slide as the view travels. Drawn
    /// camera-relative, the grid used to ride with the camera, and driving made
    /// every shadow edge on the ground and the plants shimmer. Checked near the
    /// origin and at a planet-sized coordinate, for a high sun and a low one.
    #[test]
    fn the_sun_map_grid_stays_fixed_in_the_world_as_the_camera_moves() {
        use glam::{DVec3, Mat4, Vec3};
        let size = 2048u32;
        let proj = Mat4::perspective_rh(1.0, 16.0 / 9.0, 0.1, 1000.0);
        let view_proj = proj * Mat4::look_to_rh(Vec3::ZERO, Vec3::new(0.3, -0.2, -1.0).normalize(), Vec3::Y);
        let place = |to_sun: Vec3, cam: DVec3, p: DVec3| -> (f32, f32) {
            let (vp, _) = super::sun_shadow_matrix(to_sun, view_proj, 100.0, size, cam);
            let n = vp.project_point3((p - cam).as_vec3());
            ((n.x * 0.5 + 0.5) * size as f32, (n.y * 0.5 + 0.5) * size as f32)
        };
        for to_sun in [Vec3::new(0.2, 1.0, 0.4), Vec3::new(1.0, 0.12, -0.3)] {
            for start in [DVec3::new(10.3, 2.0, -20.7), DVec3::new(1_830_412.6, 6_371_020.3, -402_117.9)] {
                let p = start + DVec3::new(3.0, -1.5, -25.0);
                let (x0, y0) = place(to_sun, start, p);
                for step in [DVec3::new(0.37, 0.0, 0.21), DVec3::new(-1.913, 0.07, 4.4), DVec3::new(0.011, 0.0, -0.006)] {
                    let (x, y) = place(to_sun, start + step, p);
                    let slip = |a: f32, b: f32| ((a - b) - (a - b).round()).abs();
                    assert!(
                        slip(x, x0) < 0.02 && slip(y, y0) < 0.02,
                        "sun {to_sun} from {start}: the point slid ({:.3}, {:.3}) of a texel when the camera moved {step}",
                        slip(x, x0),
                        slip(y, y0)
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod texture_quality_tests {
    use super::*;

    /// A lower texture quality halves a picture's sides once a level, and
    /// stops before either side falls under 256: a 1024×512 picture loses
    /// one level at Medium and no second at Low, and a 300² one none.
    #[test]
    fn a_lower_quality_halves_the_sides_and_stops_at_256() {
        let pic = |w: u32, h: u32| TextureData { pixels: vec![200; (w * h * 4) as usize], width: w, height: h };
        let one = drop_top_mips(&pic(1024, 512), 1).expect("Medium cuts a 1024×512 picture");
        assert_eq!((one.width, one.height), (512, 256));
        assert!(one.pixels.iter().all(|&p| p == 200), "a flat picture stays flat");
        let two = drop_top_mips(&pic(1024, 512), 2).unwrap();
        assert_eq!((two.width, two.height), (512, 256), "Low cut a side below 256");
        let four = drop_top_mips(&pic(2048, 2048), 2).unwrap();
        assert_eq!((four.width, four.height), (512, 512));
        assert!(drop_top_mips(&pic(300, 300), 2).is_none(), "a small picture was cut");
    }

    /// **Levels prepared ahead are the levels an upload makes.** A picture
    /// prepared for a quality holds what [`upload_texture_mips`] writes at
    /// that quality: the cut picture as level 0 and its filtered chain under
    /// it. A pixel-art picture is one level, whole, whatever the quality.
    #[test]
    fn levels_prepared_ahead_are_the_levels_an_upload_writes() {
        let mut seed = 7u32;
        let pixels: Vec<u8> = (0..1024 * 512 * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect();
        let pic = TextureData { pixels, width: 1024, height: 512 };
        let smooth = TexSampling { filter: TexFilter::SmoothMipmaps, ..Default::default() };
        for drop in 0..3 {
            let p = PreparedTexture::new(pic.clone(), smooth, drop);
            let cut = drop_top_mips(&pic, drop).unwrap_or_else(|| pic.clone());
            let count = full_mip_count(cut.width, cut.height);
            let mut want = vec![(cut.width, cut.height, cut.pixels.clone())];
            want.extend(mip_levels(&cut, count, smooth.coverage));
            assert_eq!(p.levels.len() as u32, count, "quality {drop}: the chain is not whole");
            assert!(p.levels == want, "quality {drop}: the prepared levels are not the uploaded ones");
        }
        assert_eq!(PreparedTexture::new(pic.clone(), smooth, 1).levels[0].0, 512, "Medium did not halve the picture");
        let pixel = PreparedTexture::new(pic.clone(), TexSampling::default(), 2);
        assert!(pixel.levels.len() == 1 && pixel.levels[0].2 == pic.pixels, "a pixel-art picture was cut or filtered");
    }
}

#[cfg(test)]
mod shaded_surface_tests {
    use super::*;

    /// A surface drawn by its own shader says so to the depth prepass, so the
    /// prepass and the sun stand on the pixels its colour pass draws; a
    /// surface the built-in shader draws cuts by its alpha as it always has.
    #[test]
    fn a_shader_surface_tells_the_prepass_it_is_drawn_whole() {
        let flags = |m: floptle_core::Material| SurfaceExtras::from_material(&m).flags() & EXT_SHADED != 0;
        assert!(flags(floptle_core::Material { shader: Some("shaders/face_mouth.flsl".to_string()), ..Default::default() }));
        assert!(!flags(floptle_core::Material::default()), "the built-in shader still cuts by alpha");
    }
}
