//! 2D lighting: the deferred pass (`docs/2d.md`, step 2).
//!
//! A flat scene's surfaces are drawn a second time into a small G-buffer, and
//! one full-screen pass adds every 2D light that reaches each pixel's sorting
//! layer. Deferred because its cost is screen pixels × lights rather than
//! pixels drawn × lights, so a deep parallax stack with many lights does not
//! multiply the work.
//!
//! The price is a second draw path, and two paths drift apart unless one feeds
//! the other. So the G-buffer is filled from the list the main gather already
//! produced: the editor builds [`Light2dInstance`]s in the same loop, from the
//! same transforms, as the instances it hands the raster pass. Nothing is kept
//! in step by hand.
//!
//! A light reaches a set of sorting layers, so the accumulation has to know
//! which layer each pixel is on. The surface's rank is written into the
//! G-buffer by the geometry that produced it, as a vertex attribute of this
//! pass's own instance type — `InstanceRaw`'s sixteen attribute slots are full.

use crate::device::Gpu;

/// One flat surface in the G-buffer fill.
///
/// Deliberately small and its own type. The raster pass's `InstanceRaw` carries
/// twenty-odd lanes of material state that a deferred albedo write has no use
/// for, and its attribute budget is full at 16/16.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Light2dInstance {
    /// Camera-relative model matrix — the same one the raster pass gets, from
    /// the same gather, so a surface lands on the same pixels in both or neither.
    pub model: [[f32; 4]; 4],
    /// rgb tint × a opacity, multiplied into the sampled texture.
    pub tint: [f32; 4],
    /// x = sorting-layer rank, y = 1 when this surface blocks light,
    /// z = the raster pass's packed tiling flags (`InstanceRaw::rim.w`:
    /// `mode + round(rotation_degrees * 10) * 4`), w = 1 for an occluder (see
    /// [`Light2dInstance::occluder`]), else how the raster pass draws it:
    /// `-1 - ext_index` from [`Light2dInstance::from_raster`], which
    /// `light2d_pass` turns into `0` for a blended surface and `-1 - cutoff`
    /// for a solid one.
    pub meta: [f32; 4],
    /// The same tiling lanes the raster pass gets (`InstanceRaw::tile`):
    /// Uv mode = (count.x, count.y, offset.x, offset.y).
    ///
    /// Here because a sprite on a spritesheet *is* a UV window — one cell of
    /// the sheet across one quad — and a G-buffer that samples the whole sheet
    /// is not drawing what the raster pass drew, which is the one thing this
    /// pass promises (see the header).
    pub tile: [f32; 4],
}

impl Light2dInstance {
    /// Per-instance attributes, continuing the mesh's own pos/normal/uv at 0..2.
    const ATTRS: [wgpu::VertexAttribute; 7] = [
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 0, shader_location: 3 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 16, shader_location: 4 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 32, shader_location: 5 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 48, shader_location: 6 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 64, shader_location: 7 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 80, shader_location: 8 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 96, shader_location: 9 },
    ];

    pub const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<Light2dInstance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &Self::ATTRS,
    };

    /// Derive the G-buffer instance from the raster instance the main gather
    /// just built.
    ///
    /// The deferred pass never re-derives a transform, a tint or a tiling
    /// window: it takes everything the colour pass samples with from the very
    /// value handed to that pass, so the two cannot draw a surface differently.
    /// The tiling window counts — a spritesheet cell is nothing but a window,
    /// and without it the G-buffer draws the whole sheet across the quad. The
    /// only additions are the sorting rank and whether the surface blocks
    /// light, which the raster instance has nowhere to put.
    pub fn from_raster(raw: &crate::raster::InstanceRaw, rank: u32, casts: impl Into<Casts2d>) -> Self {
        Self {
            model: raw.model,
            tint: raw.color,
            // rim.w is the raster pass's packed tiling flags, carried across
            // whole rather than unpacked and repacked — the two passes then
            // cannot disagree about what mode this surface is sampled in.
            // Which of the raster pass's surface settings it draws with, so the
            // pass can tell a blended surface from a cut-out one: the two put
            // different shares of a soft edge on screen.
            meta: [rank as f32, casts.into().flag(), raw.rim[3], -1.0 - crate::raster::ext_index_of(raw) as f32],
            tile: raw.tile,
        }
    }

    /// Whether this surface blocks light — the flag the shadow march reads back
    /// out of the G-buffer's alpha channel.
    pub fn casts(&self) -> bool {
        self.meta[1] > 0.25
    }

    /// A shape that blocks light and is not drawn: a tilemap's solid squares,
    /// laid over the tiles after they are filled.
    ///
    /// It marks where light stops and nothing else — no colour, no depth, no
    /// rank — so the tiles under it light exactly as they did, and a decor tile
    /// beside a wall is lit without casting. The tiles themselves are filled
    /// with `casts` off, which is what makes a tilemap cast exactly where its
    /// tileset says it is solid rather than wherever its art is opaque.
    pub fn occluder(model: [[f32; 4]; 4], rank: u32) -> Self {
        Self { model, tint: [1.0; 4], meta: [rank as f32, 1.0, 0.0, 1.0], tile: [0.0; 4] }
    }

    pub fn is_occluder(&self) -> bool {
        self.meta[3] > 0.5
    }

    /// The surface extras index `ext` the raster pass draws this surface
    /// with, where none is set yet: [`crate::set_ext_index`] for the G-buffer
    /// twin of an instance.
    ///
    /// The extras say whether a surface blends and where a solid one is cut,
    /// which is what share of a soft edge the raster pass put on screen. A
    /// node's extras are stamped on its instances after they are built, so
    /// its twin here has to take the same stamp; without it a blended sprite
    /// was lit as if cut out at half, and every soft edge of one over a lit
    /// background carried a dark line just outside it with a sliver of unlit
    /// background between.
    pub fn fill_ext_index(&mut self, ext: u32) {
        if !self.is_occluder() && self.meta[3] == -1.0 {
            self.meta[3] = -1.0 - ext as f32;
        }
    }

    /// Whether this surface casts `others` ([`Casts2d::OntoOthers`]).
    pub fn casts_others(&self) -> bool {
        (self.meta[1] - Casts2d::OntoOthers.flag()).abs() < 0.125
    }

    /// The sorting rank, as the G-buffer stores it: 0 to 63.
    pub fn rank(&self) -> u32 {
        (self.meta[0].max(0.0) as u32).min(63)
    }
}

/// Whether a flat surface blocks 2D light, as the G-buffer stores it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Casts2d {
    /// Light passes.
    #[default]
    No,
    /// Blocks light, its own body's face lit (`shadow_2d: on`).
    Yes,
    /// Blocks light for other sorting layers only: no surface on its own layer
    /// is shaded by it, or by anything else on that layer
    /// (`shadow_2d: others`).
    OntoOthers,
}

impl Casts2d {
    /// The G-buffer's surface alpha: 0 passes, ¾ casts, ½ casts but not onto
    /// its own layer. A full 1 is kept for a tilemap's solid squares
    /// ([`Light2dInstance::occluder`]), which stop light whatever the art
    /// under them looks like. The shader reads the levels in bands a quarter
    /// wide, so an 8-bit target's rounding cannot move one into the next.
    pub fn flag(self) -> f32 {
        match self {
            Casts2d::No => 0.0,
            Casts2d::Yes => 0.75,
            Casts2d::OntoOthers => 0.5,
        }
    }

    pub fn any(self) -> bool {
        self != Casts2d::No
    }
}

impl From<bool> for Casts2d {
    fn from(b: bool) -> Self {
        if b { Casts2d::Yes } else { Casts2d::No }
    }
}

/// The 2D lights reaching one frame, in the shape the accumulation shader reads.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Light2dUniform {
    /// x = how many lights are live. z = how many steps the shadow march may
    /// take, and `0` switches shadowing off for the whole frame — the gather
    /// sets it only when something in the G-buffer actually casts, so a scene
    /// with no casters pays exactly what it paid before shadows existed.
    pub count: [f32; 4],
    /// rgb = the flat ambient every 2D surface gets.
    ///
    /// Not optional. A scene whose lights you have not placed yet would
    /// otherwise composite to black, which reads as the feature having broken
    /// the game rather than as "there are no lights here".
    pub ambient: [f32; 4],
    /// Clip → camera-relative world, to put a G-buffer pixel back in the scene.
    pub inv_view_proj: [[f32; 4]; 4],
    /// …and back again, to find where a light *is on screen*. The shadow march
    /// walks the G-buffer in screen space, so it needs the light's pixel and not
    /// only its world position.
    pub view_proj: [[f32; 4]; 4],
    /// xy = the viewport being drawn, in pixels. The G-buffer only ever grows
    /// and one renderer serves several viewport sizes, so its dimensions are the
    /// wrong answer for "how big is this frame" — and the march converts between
    /// UV and texel with it.
    pub viewport: [f32; 4],
    /// xy = the sorting ranks with a caster anywhere in the frame, a bit each
    /// (bit `r` of word `r / 32`). Stamped by `light2d_pass` from the surfaces
    /// it fills, like `viewport`: the shadow march never walks for a light
    /// none of whose layers has anything on it that casts. z = how many of
    /// the peeled layers behind the front one the quality leaves out
    /// (`Raster::set_light2d_quality`), also stamped by the pass.
    pub casters: [u32; 4],
    /// xyz = camera-relative position, w = range. A negative range marks a
    /// sun, which has no position.
    pub pos: [[f32; 4]; 16],
    /// rgb = colour × intensity.
    pub color: [[f32; 4]; 16],
    /// Per light: `[inner radius, exponent, shadow strength (0 = casters do not stop it), height above the plane]`.
    ///
    /// `[0, 2, …]` is the default: a ramp that starts at the light and falls
    /// as `x²`, so a scene that never set a falloff looks as it always did.
    pub falloff: [[f32; 4]; 16],
    /// A bitmask over sorting-layer RANK, one `vec4` per light: bit `r` of word
    /// `r / 32` set means this light reaches rank `r`.
    ///
    /// All four words, not just `x`. A uniform array's stride is 16 bytes on
    /// every backend, so the space is paid for whether or not it is used — and a
    /// single word would cover only 32 of the 64 ranks a sorting layer can have
    /// (`SORT_LAYER_STEP` is 1/64), leaving every layer past the 32nd silently
    /// unlit by every light.
    pub mask: [[u32; 4]; 16],
    /// Where each light points, in the plane: `xy` = the way its light travels
    /// (a sun's direction, a spot lamp's aim), `z` = the cosine of the cone's
    /// outer half-angle, `w` = of its inner one. `z = -1` is no cone, so a lamp
    /// shines all round by arithmetic rather than by a branch.
    pub aim: [[f32; 4]; 16],
    /// What each light shines from, in the plane: `[half x, half y, radius,
    /// mode]` — a box along [`axis`](Self::axis) and its perpendicular, swollen
    /// by `radius`, which covers a rect, a disk and a tube alike. Mode 0 is a
    /// point and runs exactly the arithmetic it always did; 1 lights from the
    /// nearest part of the shape; 2 is a **window**: a shaft through the
    /// shape along `aim.xy` (the sun's travel), `range` past its far side.
    pub shape: [[f32; 4]; 16],
    /// xy = the shape's own x axis in the plane (the node's local X).
    pub axis: [[f32; 4]; 16],
}

impl Light2dUniform {
    /// Which sorting **ranks** anything in this frame can change the look of,
    /// as a 64-bit set — the union of every live light's layer mask, and every
    /// rank at once when the base light is not white.
    ///
    /// The gather filters on this before it builds a single instance:
    /// `Lit2D::Auto` is true for every tilemap and sprite batch, and without
    /// the filter a flat scene with no light in reach is instanced, uploaded
    /// and rasterized a second time each frame only to be discarded in
    /// `fs_light`.
    ///
    /// The base light is not a light — it has no mask and reaches everything —
    /// so a base turned down means every rank, and a dimmed room stays dim
    /// after its last torch is deleted. A parked light (`intensity = 0`) holds
    /// no slot and adds no rank, so a pool of spares stays free. `0` means the
    /// pass has nothing to do: a scene with no light placed does no 2D lighting
    /// work.
    pub fn reach(&self) -> u64 {
        // Not white: the base alone changes every flat surface in the scene.
        if self.ambient[..3] != [1.0, 1.0, 1.0] {
            return u64::MAX;
        }
        let n = (self.count[0].max(0.0) as usize).min(16);
        // Words 0 and 1 only — a sorting rank runs to 63 (`SORT_LAYER_STEP` is
        // 1/64), and words 2 and 3 are the padding a uniform array's 16-byte
        // stride pays for either way.
        self.mask[..n].iter().fold(0u64, |acc, m| acc | m[0] as u64 | ((m[1] as u64) << 32))
    }
}

impl Default for Light2dUniform {
    fn default() -> Self {
        Self {
            count: [0.0; 4],
            // White, so a scene that turns 2D lighting on without placing a
            // light looks exactly as it did rather than going dark.
            ambient: [1.0, 1.0, 1.0, 0.0],
            inv_view_proj: [[0.0; 4]; 4],
            view_proj: [[0.0; 4]; 4],
            viewport: [1.0, 1.0, 0.0, 0.0],
            casters: [0; 4],
            pos: [[0.0; 4]; 16],
            color: [[0.0; 4]; 16],
            // `[0, 2]` is the ramp every light had before it was authorable, so
            // a caller that fills nothing here gets the old curve rather than a
            // flat disc. `z = 0` leaves shadowing off until a gather asks.
            falloff: [[0.0, 2.0, 0.0, 0.0]; 16],
            mask: [[0; 4]; 16],
            aim: [[0.0, -1.0, -1.0, -1.0]; 16],
            // Points, every one: what every 2D light was before shapes.
            shape: [[0.0; 4]; 16],
            axis: [[1.0, 0.0, 0.0, 0.0]; 16],
        }
    }
}

/// The most samples the shadow march may take along one pixel-to-light segment.
///
/// The march steps one pixel at a time, so a segment shorter than this is
/// walked in full and a wall one pixel thick cannot be stepped over. A fixed
/// count spread over whatever length the segment had was what streaked: a
/// light 400 pixels away sampled every 14, and whether a pixel was shadowed
/// depended on where its samples happened to land. Past this many pixels the
/// steps spread out again, which only a light with a reach of more than half
/// the screen ever meets.
///
/// A ceiling, not a cost: the march stops the moment it hits something, and it
/// only runs for pixels inside a light's radius.
pub const SHADOW_STEPS: f32 = 512.0;

/// The G-buffer's albedo format. Linear rather than the surface's sRGB format
/// because the value written is a *material* colour the accumulation does
/// arithmetic on — going through an sRGB encode and decode between the two
/// stages would darken every lit pixel by the gamma curve.
///
/// Half-float and not `Rgba8Unorm`, because the composite is a *difference*
/// rather than a redraw. Eight linear bits put a 0.004 floor under
/// every value, which is nothing when you multiply by it and a visible step when
/// you subtract it back out of a dark pixel — linear 8-bit has ~1/255 of its
/// range between "black" and "the darkest thing you can see", and a dark room
/// with a torch in it is the whole point of the feature.
const ALBEDO_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// r = sorting rank / 63, gb = the surface normal (flat until step 3).
const SURFACE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// `(rank + 1) / 64` of the `others` caster under each pixel, 0 for none.
const OTHERS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
/// The caster map: per square of [`CASTER_BLOCK`] pixels, the sorting ranks
/// with anything that casts in it, as a 64-bit set over two words.
const CASTERS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg32Uint;
/// The side of one square of the caster map, in pixels — `BLOCK` in the shader.
///
/// The march steps over a square with nothing in it that could stop the light
/// in one go, so open air costs one read per square rather than one per pixel.
/// Smaller squares hug a caster more closely and cost more reads across open
/// air; eight measured best on a sun over a level's worth of casters.
pub const CASTER_BLOCK: u32 = 8;
/// The side of one square of the far caster map, in near squares — `FAR` in
/// the shader. Open air is crossed 64 pixels at a time where the far map says
/// nothing in a square can stop the light.
pub const CASTER_FAR: u32 = 8;

struct Targets {
    width: u32,
    height: u32,
    albedo: wgpu::TextureView,
    surface: wgpu::TextureView,
    depth: wgpu::TextureView,
    /// The second layer: the nearest surface behind each front one.
    back_albedo: wgpu::TextureView,
    back_surface: wgpu::TextureView,
    back_depth: wgpu::TextureView,
    /// The third: the nearest surface behind the second. Where two soft
    /// edges overlap over a background, the background is this one.
    third_albedo: wgpu::TextureView,
    third_surface: wgpu::TextureView,
    third_depth: wgpu::TextureView,
    others: wgpu::TextureView,
    casters: wgpu::TextureView,
    casters_far: wgpu::TextureView,
    /// group(1) for the accumulation: both layers' three targets.
    read: wgpu::BindGroup,
    /// group(2) for the back fill: the front layer's depth.
    front: wgpu::BindGroup,
    /// group(2) for the third fill: the back layer's depth.
    behind_back: wgpu::BindGroup,
    /// group(2) for the accumulation: the caster maps.
    casters_read: wgpu::BindGroup,
    /// group(2) for building the far map: the near one.
    near_read: wgpu::BindGroup,
}

/// Pipelines and per-frame targets for the 2D lighting pass.
pub struct Light2d {
    pub(crate) fill_pipeline: wgpu::RenderPipeline,
    /// The second layer: the same geometry again, keeping only what lies
    /// behind the front layer (`fs_fill_back`).
    pub(crate) fill_back_pipeline: wgpu::RenderPipeline,
    /// Marks under each pixel the `others` caster drawn there at any depth
    /// (`fs_others`), so a surface standing on one passes through it.
    pub(crate) others_pipeline: wgpu::RenderPipeline,
    /// Draws [`Light2dInstance::occluder`]s after the fill: the surface
    /// target's alpha only, depth-tested and never depth-written.
    pub(crate) occlude_pipeline: wgpu::RenderPipeline,
    /// The two halves of the signed correction: `dst - src` for
    /// where a light darkens, `dst + src` for where it brightens. Two pipelines
    /// and not two passes — they share every attachment and bind group, so they
    /// run back to back in one render pass.
    pub(crate) darken_pipeline: wgpu::RenderPipeline,
    pub(crate) brighten_pipeline: wgpu::RenderPipeline,
    /// Both halves in one draw, when the frame is held in floating point and
    /// so neither clamps a negative source nor needs the pair above. `None`
    /// for an 8-bit frame.
    pub(crate) signed_pipeline: Option<wgpu::RenderPipeline>,
    /// Builds the caster map from the G-buffer, once a frame, for every light.
    pub(crate) casters_pipeline: wgpu::RenderPipeline,
    /// …and the far map from that.
    pub(crate) casters_far_pipeline: wgpu::RenderPipeline,
    fill_buf: wgpu::Buffer,
    pub(crate) fill_bind: wgpu::BindGroup,
    lights_buf: wgpu::Buffer,
    pub(crate) lights_bind: wgpu::BindGroup,
    read_layout: wgpu::BindGroupLayout,
    casters_layout: wgpu::BindGroupLayout,
    near_layout: wgpu::BindGroupLayout,
    front_layout: wgpu::BindGroupLayout,
    instances: wgpu::Buffer,
    instance_cap: u32,
    targets: Option<Targets>,
}

fn uniform_layout(device: &wgpu::Device, label: &str, vertex: bool) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: if vertex {
                wgpu::ShaderStages::VERTEX_FRAGMENT
            } else {
                wgpu::ShaderStages::FRAGMENT
            },
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    })
}

/// The 2D lighting module as the pipeline builds it: the pass shader plus the
/// shared hex-tiling helpers (`hex_tile.wgsl`), so a hex-tiled surface lands
/// in the G-buffer exactly as the raster pass drew it.
pub fn source() -> &'static str {
    concat!(include_str!("light2d.wgsl"), "\n", include_str!("hex_tile.wgsl"))
}

impl Light2d {
    /// `tex_layout` is the raster pass's own `{ texture, sampler }` group, reused
    /// verbatim so the fill can bind the very same texture bind groups the main
    /// pass draws with — a second, parallel texture registry is exactly the kind
    /// of thing that goes out of step.
    pub fn new(gpu: &Gpu, tex_layout: &wgpu::BindGroupLayout, color_format: wgpu::TextureFormat) -> Self {
        let device = &gpu.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("light2d"),
            source: wgpu::ShaderSource::Wgsl(source().into()),
        });

        let fill_layout = uniform_layout(device, "light2d-fill", true);
        let lights_layout = uniform_layout(device, "light2d-lights", false);
        // Every G-buffer target is read by integer texel as an unfilterable
        // float. The depths too, not as depth textures: GLSL has no texelFetch
        // for a depth sampler, and the GL backend would refuse the pipeline.
        let gbuffer_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        // 0..2 the front layer's albedo, surface and depth; 3..5 the back's;
        // 6 the `others` casters under each pixel; 7..9 the third layer's.
        let read_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("light2d-gbuffer"),
            entries: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9].map(gbuffer_entry),
        });
        let front_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("light2d-front-depth"),
            entries: &[gbuffer_entry(2)],
        });
        let caster_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        // 0 the near caster map, 1 the far one; the far map is built from the
        // near one alone.
        let casters_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("light2d-casters"),
            entries: &[caster_entry(0), caster_entry(1)],
        });
        let near_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("light2d-casters-near"),
            entries: &[caster_entry(0)],
        });

        let fill_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("light2d-fill"),
            bind_group_layouts: &[Some(&fill_layout), Some(tex_layout)],
            immediate_size: 0,
        });
        let fill_back_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("light2d-fill-back"),
            bind_group_layouts: &[Some(&fill_layout), Some(tex_layout), Some(&front_layout)],
            immediate_size: 0,
        });
        let fill = |label: &str, layout: &wgpu::PipelineLayout, entry: &str| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_fill"),
                buffers: &[crate::mesh::Vertex::LAYOUT, Light2dInstance::LAYOUT],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(entry),
                targets: &[
                    Some(wgpu::ColorTargetState {
                        format: ALBEDO_FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    }),
                    Some(wgpu::ColorTargetState {
                        format: SURFACE_FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    }),
                ],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                cull_mode: None, // a flat quad may face either way; never cull one out
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: Gpu::DEPTH_FORMAT,
                depth_write_enabled: Some(true),
                // The colour pass's own test. Two surfaces in one plane — the tiles
                // of an isometric map, say — resolve the same way in both
                // passes, last drawn wins, or this pass would correct a pixel
                // for a surface the colour pass did not draw there.
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let fill_pipeline = fill("light2d-fill", &fill_pl, "fs_fill");
        let others_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("light2d-others"),
            layout: Some(&fill_pl),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_fill"),
                buffers: &[crate::mesh::Vertex::LAYOUT, Light2dInstance::LAYOUT],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_others"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: OTHERS_FORMAT,
                    // The latest layer's wins, whatever order they are drawn in.
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Max,
                        },
                        alpha: wgpu::BlendComponent::REPLACE,
                    }),
                    write_mask: wgpu::ColorWrites::RED,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState { cull_mode: None, ..Default::default() },
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let fill_back_pipeline = fill("light2d-fill-back", &fill_back_pl, "fs_fill_back");

        let occlude_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("light2d-occlude"),
            layout: Some(&fill_pl),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_fill"),
                buffers: &[crate::mesh::Vertex::LAYOUT, Light2dInstance::LAYOUT],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_occlude"),
                targets: &[
                    Some(wgpu::ColorTargetState {
                        format: ALBEDO_FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::empty(),
                    }),
                    // Alpha only: the rank and the normal under it belong to
                    // whatever surface was filled there, and the shading reads
                    // them.
                    Some(wgpu::ColorTargetState {
                        format: SURFACE_FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALPHA,
                    }),
                ],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState { cull_mode: None, ..Default::default() },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: Gpu::DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                // Level with its own tiles, which it is drawn at the depth of —
                // nudged a hair towards the eye so the plane it shares with
                // them always passes — and behind anything in front of them,
                // so a sprite standing before a wall is not marked as wall.
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: Default::default(),
                bias: wgpu::DepthBiasState { constant: -8, slope_scale: 0.0, clamp: 0.0 },
            }),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });

        let light_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("light2d-accumulate"),
            bind_group_layouts: &[Some(&lights_layout), Some(&read_layout), Some(&casters_layout)],
            immediate_size: 0,
        });
        // The caster map reads the G-buffer only; it is the target, so it
        // cannot also be bound.
        let casters_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("light2d-casters"),
            bind_group_layouts: &[Some(&lights_layout), Some(&read_layout)],
            immediate_size: 0,
        });
        let far_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("light2d-casters-far"),
            bind_group_layouts: &[Some(&lights_layout), Some(&read_layout), Some(&near_layout)],
            immediate_size: 0,
        });
        let caster_map = |label: &str, layout: &wgpu::PipelineLayout, entry: &str| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_full"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(entry),
                targets: &[Some(wgpu::ColorTargetState {
                    format: CASTERS_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let casters_pipeline = caster_map("light2d-casters", &casters_pl, "fs_casters");
        let casters_far_pipeline = caster_map("light2d-casters-far", &far_pl, "fs_casters_far");
        // The two halves of the signed delta. Identical but for the
        // entry point and the blend operation — both take the source as-is
        // (`One`/`One`), one subtracting it from the frame and one adding it.
        //
        // Not one pipeline with a signed source: a fixed-point colour target
        // clamps the source to `[0, 1]` *before* blending, so a negative delta
        // would arrive as zero and a dark room would never get dark.
        let accumulate = |label: &str, entry: &str, op: wgpu::BlendOperation| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&light_pl),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_full"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: color_format,
                        blend: Some(wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::One,
                                operation: op,
                            },
                            // Never touched — `write_mask` is COLOR — but a
                            // component is required, so keep the frame's own.
                            alpha: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::Zero,
                                dst_factor: wgpu::BlendFactor::One,
                                operation: wgpu::BlendOperation::Add,
                            },
                        }),
                        write_mask: wgpu::ColorWrites::COLOR,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: Gpu::DEPTH_FORMAT,
                    // The composite must not write depth: it re-emits the flat
                    // surface's own depth only so that anything already in front
                    // of it wins. Writing would re-prime depth the main pass has
                    // already settled.
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::LessEqual),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let darken_pipeline = accumulate(
            "light2d-darken",
            "fs_darken",
            wgpu::BlendOperation::ReverseSubtract,
        );
        let brighten_pipeline =
            accumulate("light2d-brighten", "fs_brighten", wgpu::BlendOperation::Add);
        let signed_pipeline = matches!(
            color_format,
            wgpu::TextureFormat::Rgba16Float | wgpu::TextureFormat::Rgba32Float
        )
        .then(|| accumulate("light2d-signed", "fs_signed", wgpu::BlendOperation::Add));

        let fill_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("light2d-fill"),
            size: std::mem::size_of::<[[f32; 4]; 4]>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let lights_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("light2d-lights"),
            size: std::mem::size_of::<Light2dUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let fill_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("light2d-fill"),
            layout: &fill_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: fill_buf.as_entire_binding() }],
        });
        let lights_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("light2d-lights"),
            layout: &lights_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: lights_buf.as_entire_binding() }],
        });
        let instances = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("light2d-instances"),
            size: (std::mem::size_of::<Light2dInstance>() * 256) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self {
            fill_pipeline,
            fill_back_pipeline,
            others_pipeline,
            occlude_pipeline,
            darken_pipeline,
            brighten_pipeline,
            signed_pipeline,
            casters_pipeline,
            casters_far_pipeline,
            fill_buf,
            fill_bind,
            lights_buf,
            lights_bind,
            read_layout,
            casters_layout,
            near_layout,
            front_layout,
            instances,
            instance_cap: 256,
            targets: None,
        }
    }

    /// Make sure the G-buffer is at least as big as the frame being drawn.
    /// Returns whether the targets were rebuilt.
    ///
    /// **Grows, never shrinks**, and the fill pass draws into the top-left
    /// `width × height` of it via a viewport. One `Raster` serves several
    /// viewports of different sizes in one frame — the Scene view, a docked Game
    /// view, camera previews, render targets — so sizing exactly to the frame
    /// would tear down and rebuild three textures and a bind group *between*
    /// every pair of them, every frame, for the whole session. The accumulation
    /// reads by integer texel, so a larger buffer costs nothing but the memory.
    fn ensure_targets(&mut self, gpu: &Gpu, width: u32, height: u32) -> bool {
        let (mut w, mut h) = (width.max(1), height.max(1));
        if let Some(t) = self.targets.as_ref() {
            if t.width >= w && t.height >= h {
                return false;
            }
            w = w.max(t.width);
            h = h.max(t.height);
        }
        let size = wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 };
        let make = |label: &str, format: wgpu::TextureFormat| {
            gpu.device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        let albedo = make("light2d-albedo", ALBEDO_FORMAT);
        let surface = make("light2d-surface", SURFACE_FORMAT);
        let depth = make("light2d-depth", Gpu::DEPTH_FORMAT);
        let back_albedo = make("light2d-back-albedo", ALBEDO_FORMAT);
        let back_surface = make("light2d-back-surface", SURFACE_FORMAT);
        let back_depth = make("light2d-back-depth", Gpu::DEPTH_FORMAT);
        let third_albedo = make("light2d-third-albedo", ALBEDO_FORMAT);
        let third_surface = make("light2d-third-surface", SURFACE_FORMAT);
        let third_depth = make("light2d-third-depth", Gpu::DEPTH_FORMAT);
        let others = make("light2d-others", OTHERS_FORMAT);
        let map = |label: &str, side: u32| {
            gpu.device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: w.div_ceil(side),
                        height: h.div_ceil(side),
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: CASTERS_FORMAT,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        let casters = map("light2d-casters", CASTER_BLOCK);
        let casters_far = map("light2d-casters-far", CASTER_BLOCK * CASTER_FAR);
        let casters_read = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("light2d-casters"),
            layout: &self.casters_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&casters) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&casters_far) },
            ],
        });
        let near_read = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("light2d-casters-near"),
            layout: &self.near_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&casters) }],
        });
        let read = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("light2d-gbuffer"),
            layout: &self.read_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&albedo) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&surface) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&depth) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&back_albedo) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&back_surface) },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&back_depth) },
                wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(&others) },
                wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::TextureView(&third_albedo) },
                wgpu::BindGroupEntry { binding: 8, resource: wgpu::BindingResource::TextureView(&third_surface) },
                wgpu::BindGroupEntry { binding: 9, resource: wgpu::BindingResource::TextureView(&third_depth) },
            ],
        });
        let front = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("light2d-front-depth"),
            layout: &self.front_layout,
            entries: &[wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&depth) }],
        });
        let behind_back = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("light2d-back-depth"),
            layout: &self.front_layout,
            entries: &[wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&back_depth) }],
        });
        self.targets = Some(Targets {
            width: w,
            height: h,
            albedo,
            surface,
            depth,
            back_albedo,
            back_surface,
            back_depth,
            third_albedo,
            third_surface,
            third_depth,
            others,
            casters,
            casters_far,
            read,
            front,
            behind_back,
            casters_read,
            near_read,
        });
        true
    }

    /// Publish this frame's camera and lights, and grow the instance buffer to
    /// fit. Returns the G-buffer views the pass draws into and reads back.
    #[allow(clippy::type_complexity)]
    pub(crate) fn begin(
        &mut self,
        gpu: &Gpu,
        width: u32,
        height: u32,
        view_proj: [[f32; 4]; 4],
        lights: &Light2dUniform,
        instances: &[Light2dInstance],
    ) {
        self.ensure_targets(gpu, width, height);
        gpu.queue.write_buffer(&self.fill_buf, 0, bytemuck::bytes_of(&view_proj));
        gpu.queue.write_buffer(&self.lights_buf, 0, bytemuck::bytes_of(lights));
        let want = instances.len().max(1) as u32;
        if want > self.instance_cap {
            let cap = want.next_power_of_two();
            self.instances = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("light2d-instances"),
                size: (std::mem::size_of::<Light2dInstance>() as u64) * cap as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.instance_cap = cap;
        }
        if !instances.is_empty() {
            gpu.queue.write_buffer(&self.instances, 0, bytemuck::cast_slice(instances));
        }
    }

    /// The instance buffer, bound whole.
    pub(crate) fn instance_buffer(&self) -> &wgpu::Buffer {
        &self.instances
    }

    pub(crate) fn views(&self) -> Option<(&wgpu::TextureView, &wgpu::TextureView, &wgpu::TextureView)> {
        self.targets.as_ref().map(|t| (&t.albedo, &t.surface, &t.depth))
    }

    /// The second layer's targets, and the front depth it is peeled against.
    #[allow(clippy::type_complexity)]
    pub(crate) fn back(
        &self,
    ) -> Option<(&wgpu::TextureView, &wgpu::TextureView, &wgpu::TextureView, &wgpu::BindGroup)> {
        self.targets.as_ref().map(|t| (&t.back_albedo, &t.back_surface, &t.back_depth, &t.front))
    }

    /// The third layer's targets, and the back depth it is peeled against.
    #[allow(clippy::type_complexity)]
    pub(crate) fn third(
        &self,
    ) -> Option<(&wgpu::TextureView, &wgpu::TextureView, &wgpu::TextureView, &wgpu::BindGroup)> {
        self.targets.as_ref().map(|t| (&t.third_albedo, &t.third_surface, &t.third_depth, &t.behind_back))
    }

    /// The `others` footprint target.
    pub(crate) fn others(&self) -> Option<&wgpu::TextureView> {
        self.targets.as_ref().map(|t| &t.others)
    }

    pub(crate) fn read_bind(&self) -> Option<&wgpu::BindGroup> {
        self.targets.as_ref().map(|t| &t.read)
    }

    /// The caster maps as render targets (near, far), the near one bound to
    /// build the far one from, and both as group(2) for the accumulation.
    #[allow(clippy::type_complexity)]
    pub(crate) fn casters(
        &self,
    ) -> Option<(&wgpu::TextureView, &wgpu::TextureView, &wgpu::BindGroup, &wgpu::BindGroup)> {
        self.targets.as_ref().map(|t| (&t.casters, &t.casters_far, &t.near_read, &t.casters_read))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The uniform's layout is a contract with the WGSL, and `std140` alignment
    /// is the part nobody notices being wrong until one backend renders black.
    /// Every member starts on a 16-byte boundary and the whole thing is a
    /// multiple of 16.
    #[test]
    fn the_light_uniform_is_std140_shaped() {
        assert_eq!(std::mem::align_of::<Light2dUniform>() % 4, 0);
        assert_eq!(std::mem::size_of::<Light2dUniform>() % 16, 0);
        // count + ambient + viewport + casters, two 4x4 matrices, seven
        // 16-element vec4 arrays (pos, colour, falloff, mask, aim, shape, axis).
        assert_eq!(std::mem::size_of::<Light2dUniform>(), 16 * 4 + 64 * 2 + 16 * 16 * 7);
    }

    /// The defaults are what a light did before any of this was authorable: a
    /// caller that fills only what it always filled gets the old picture.
    #[test]
    fn an_unfilled_light_keeps_the_curve_it_always_had() {
        let u = Light2dUniform::default();
        assert_eq!(u.falloff[0][0], 0.0, "the ramp starts at the light");
        assert_eq!(u.falloff[0][1], 2.0, "…and falls as x², which is what it always did");
        assert_eq!(u.falloff[0][2], 0.0, "and nothing casts until a gather says so");
        assert_eq!(u.count[2], 0.0, "so the march is off");
    }

    /// The caster map's square is one number in two languages: the pass sizes
    /// the map by [`CASTER_BLOCK`] and the shader reads it by `BLOCK`. Out of
    /// step, the march would look up the wrong square and step over casters.
    #[test]
    fn the_caster_map_square_is_the_shaders_square() {
        for want in [format!("const BLOCK: i32 = {CASTER_BLOCK};"), format!("const FAR: i32 = {CASTER_FAR};")] {
            assert!(source().contains(&want), "light2d.wgsl must declare `{want}`");
        }
    }

    /// A scene that turns 2D lighting on without placing a light must look
    /// exactly as it did, not go black. White ambient is what guarantees that,
    /// and it is the kind of default that gets "tidied" to zero.
    #[test]
    fn no_lights_means_unchanged_rather_than_dark() {
        let u = Light2dUniform::default();
        assert_eq!(u.count[0], 0.0);
        assert_eq!(u.ambient[..3], [1.0, 1.0, 1.0]);
    }

    /// what the pass can reach decides what is gathered for it,
    /// so an empty reach has to mean *nothing at all*, and a base light that has
    /// been turned down has to mean *everything*.
    #[test]
    fn reach_is_the_union_of_the_masks_and_the_base_is_not_a_light() {
        let u = Light2dUniform::default();
        assert_eq!(u.reach(), 0, "no lights and a white base reaches nothing — and costs nothing");

        // Two lights, two layers. Only the ranks they name are in the set.
        let mut two = Light2dUniform { count: [2.0, 0.0, 0.0, 0.0], ..Default::default() };
        two.mask[0] = [1 << 2, 0, 0, 0];
        two.mask[1] = [1 << 5, 0, 0, 0];
        assert_eq!(two.reach(), (1 << 2) | (1 << 5));
        // …and a rank past the 32nd lives in word 1, which is exactly the half
        // that would go missing if this only read `m[0]`.
        two.mask[1] = [0, 1 << 8, 0, 0];
        assert_eq!(two.reach(), (1 << 2) | (1u64 << 40));

        // A light beyond `count` is a parked spare and holds nothing open
        // — a pool at intensity 0 must stay free.
        let mut parked = Light2dUniform { count: [1.0, 0.0, 0.0, 0.0], ..Default::default() };
        parked.mask[0] = [1 << 3, 0, 0, 0];
        parked.mask[1] = [u32::MAX, u32::MAX, 0, 0];
        assert_eq!(parked.reach(), 1 << 3, "a parked light put its layers back in the set");

        // A base turned down for a dark room changes every flat surface there
        // is, with or without a light to carve it.
        let dim = Light2dUniform { ambient: [0.4, 0.4, 0.45, 0.0], ..Default::default() };
        assert_eq!(dim.reach(), u64::MAX, "a dimmed room stopped being dim with no lights in it");
    }

    /// A light that names no layers reaches all of them (`Lighting2D::reaches`),
    /// which arrives here as an all-ones mask — so this optimization correctly
    /// does nothing for the ordinary light somebody just dropped into a scene.
    /// Worth its own test so nobody later "fixes" the empty case into zero.
    #[test]
    fn an_unrestricted_light_reaches_everything() {
        let mut u = Light2dUniform { count: [1.0, 0.0, 0.0, 0.0], ..Default::default() };
        u.mask[0] = [u32::MAX, u32::MAX, u32::MAX, u32::MAX];
        assert_eq!(u.reach(), u64::MAX);
    }

    /// The instance attributes have to continue where the mesh's own stop, or
    /// the model matrix arrives in the slots holding UVs.
    #[test]
    fn the_instance_attributes_follow_the_meshs_own() {
        let mesh_last =
            crate::mesh::Vertex::ATTRS.iter().map(|a| a.shader_location).max().unwrap();
        let first = Light2dInstance::ATTRS.iter().map(|a| a.shader_location).min().unwrap();
        assert_eq!(first, mesh_last + 1, "the instance stream must start after the vertex one");
        // …and every attribute lands where the struct actually put its field.
        assert_eq!(Light2dInstance::ATTRS[4].offset as usize, std::mem::offset_of!(Light2dInstance, tint));
        assert_eq!(Light2dInstance::ATTRS[5].offset as usize, std::mem::offset_of!(Light2dInstance, meta));
        assert_eq!(Light2dInstance::ATTRS[6].offset as usize, std::mem::offset_of!(Light2dInstance, tile));
        assert_eq!(Light2dInstance::LAYOUT.array_stride, 112);
    }

    /// The G-buffer draws the cell the raster pass drew, not the whole sheet.
    ///
    /// A sprite on a spritesheet is drawn through a UV window — the material's
    /// tiling lanes are how one cell becomes one quad — and that window is part
    /// of the colour the composite subtracts. `C` and `a` in the G-buffer must
    /// be exactly what the raster pass drew, or the difference the composite
    /// takes is the difference between two different pictures.
    #[test]
    fn the_g_buffer_samples_the_cell_the_raster_pass_drew() {
        // One cell of a 16x2 sheet: a sixteenth across, a half down, scrolled to
        // cell 3 — the shape `MaterialParams::from_material_inset` hands over.
        let mp = crate::MaterialParams {
            tile_mode: 1,
            tile: [1.0 / 16.0, 0.5, 3.0 / 16.0, 0.0],
            ..crate::MaterialParams::flat([1.0, 1.0, 1.0])
        };
        let raw = crate::instance_of_mat(glam::Mat4::IDENTITY, &mp);
        let g = Light2dInstance::from_raster(&raw, 0, true);
        assert_eq!(g.tile, raw.tile, "the G-buffer sampled the whole sheet instead of the cell");
        assert_eq!(
            g.meta[2], raw.rim[3],
            "…and could not have windowed it anyway: the tiling MODE never arrived"
        );
    }
}
