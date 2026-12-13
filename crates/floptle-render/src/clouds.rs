//! Volumetric cloud layers (card 0589): every [`floptle_core::CloudLayer`] in
//! view marched once at reduced resolution, then laid over the scene by a
//! depth-aware upsample.
//!
//! Two passes, each its own submission so the GPU timer can name them:
//!
//! 1. **`clouds`** ([`Clouds::march`]): one fragment a low-resolution texel
//!    (half the view's size by default) marches every layer the texel's ray
//!    crosses, nearest first, from the camera to the scene's depth. It writes
//!    the light the cloud scatters toward the camera (premultiplied) and what
//!    it lets through, and beside them how far away the cloud began and how far
//!    away the scene was.
//! 2. **`cloud upsample`** ([`Clouds::composite`]): one fragment a pixel takes
//!    the texels around it that looked at about its own distance, so a ridge in
//!    front of cloudy sky keeps its edge, and blends the clouds over the frame.
//!
//! It runs after the opaque scene and before the glass, so what is seen through
//! a pane or the water has the clouds in it, and particles draw over them.
//!
//! The march reads the raymarch pass's globals (group 0) for the camera, the
//! key light and the atmospheres, so the clouds are lit by the scene's own sun
//! and sit in its air. The noise volumes are made once on the GPU
//! (`clouds_noise.wgsl`): 96³ and 32³ RGBA8, 3.5 MiB together.

use glam::{DQuat, DVec3};

use crate::device::Gpu;
use crate::raymarch::Raymarch;

/// How many layers one frame marches. More are left out (nearest kept).
pub const MAX_CLOUD_LAYERS: usize = 4;

/// The shape noise's edge in texels, and the detail noise's.
pub const CLOUD_SHAPE_SIZE: u32 = 96;
pub const CLOUD_DETAIL_SIZE: u32 = 32;

const LO_COLOR: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const LO_DIST: wgpu::TextureFormat = wgpu::TextureFormat::Rg32Float;

/// One layer as the shader reads it (`CloudLayerU` in `clouds.wgsl`): every
/// position camera-relative and in the layer's own frame, every noise origin
/// wrapped. Built by [`pack_layer`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CloudLayerGpu {
    pub kind: [f32; 4],
    pub geo_a: [f32; 4],
    pub geo_b: [f32; 4],
    pub geo_c: [f32; 4],
    pub rot0: [f32; 4],
    pub rot1: [f32; 4],
    pub rot2: [f32; 4],
    pub shape_o: [f32; 4],
    pub detail_o: [f32; 4],
    pub proc_o: [f32; 4],
    pub map_o: [f32; 4],
    pub map_f: [f32; 4],
    pub cov: [f32; 4],
    pub remap: [f32; 4],
    pub shape: [f32; 4],
    pub shape2: [f32; 4],
    pub phase: [f32; 4],
    pub optics: [f32; 4],
    pub light: [f32; 4],
    pub tint: [f32; 4],
    pub amb_top: [f32; 4],
    pub amb_bot: [f32; 4],
    pub atmo: [f32; 4],
    pub atmo_col: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CloudUniform {
    meta: [f32; 4],
    size: [f32; 4],
    layers: [CloudLayerGpu; MAX_CLOUD_LAYERS],
}

/// The atmosphere a sphere layer sits in, for the sunset on its clouds and
/// the sky's light on them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudAtmo {
    pub height: f64,
    pub density: f32,
    pub color: [f32; 3],
}

/// Where a layer is this frame, as the host resolved it from the scene.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudPlace {
    /// The body's centre (sphere) or the node's position (plane), in the world.
    pub anchor: DVec3,
    /// The layer's frame in the world: the body's turn for a sphere (so its
    /// map and shapes turn with it), none for a plane.
    pub rotation: DQuat,
    /// Sphere: the body's ground radius.
    pub ground: f64,
    /// The layer's base and top in metres: over the ground (sphere) or the
    /// anchor (plane), `units` already applied.
    pub bottom: f64,
    pub top: f64,
    pub atmo: Option<CloudAtmo>,
}

/// The shape noise's tile, in metres, for a layer `thickness` metres deep:
/// its features (a quarter of the tile) are the layer's `shape_scale`, or
/// one and a half times its thickness when that is 0.
pub fn cloud_scales(layer: &floptle_core::CloudLayer, thickness: f64) -> (f64, f64, f64) {
    let feature = if layer.shape_scale > 0.0 { f64::from(layer.shape_scale) } else { thickness * 1.5 };
    let detail = if layer.detail_scale > 0.0 { f64::from(layer.detail_scale) } else { feature / 6.0 };
    let weather = if layer.weather_scale > 0.0 { f64::from(layer.weather_scale) } else { feature * 4.0 };
    (feature.max(1e-3) * 4.0, detail.max(1e-3) * 4.0, weather.max(1e-3) * 4.0)
}

fn wrap3(v: DVec3) -> [f32; 3] {
    let f = v - v.floor();
    [f.x as f32, f.y as f32, f.z as f32]
}

/// A layer as the shader reads it, for a camera at `cam` (world). `map` is
/// the weather map's pixel size when there is one bound.
pub fn pack_layer(layer: &floptle_core::CloudLayer, place: &CloudPlace, cam: DVec3, map: Option<(u32, u32)>) -> CloudLayerGpu {
    let sphere = layer.geometry == floptle_core::CloudGeometry::Sphere;
    let rot = if sphere { place.rotation } else { DQuat::IDENTITY };
    let inv = rot.inverse();
    // The camera in the layer's frame, from its anchor.
    let xc = inv * (cam - place.anchor);
    let thickness = (place.top - place.bottom).max(1e-3);
    let (shape_tile, detail_tile, weather_tile) = cloud_scales(layer, thickness);
    let offset = DVec3::from(layer.offset);
    let m = glam::DMat3::from_quat(inv);
    let row = |i: usize| {
        let r = m.row(i);
        [r.x as f32, r.y as f32, r.z as f32, 0.0]
    };
    let mut g = CloudLayerGpu {
        kind: [if sphere { 0.0 } else { 1.0 }, 0.0, f32::from(layer.coverage_channel.min(3)), 0.0],
        rot0: row(0),
        rot1: row(1),
        rot2: row(2),
        ..Default::default()
    };
    let so = wrap3((xc - offset) / shape_tile);
    g.shape_o = [so[0], so[1], so[2], (1.0 / shape_tile) as f32];
    let dso = wrap3((xc - offset * 1.15) / detail_tile);
    g.detail_o = [dso[0], dso[1], dso[2], (1.0 / detail_tile) as f32];
    let far = if layer.max_distance > 0.0 { f64::from(layer.max_distance) } else { 0.0 };
    if sphere {
        let c = -xc;
        g.geo_a = [c.x as f32, c.y as f32, c.z as f32, place.ground as f32];
        let far = if far > 0.0 { far } else { 1e20 };
        g.geo_b = [(place.ground + place.bottom) as f32, (place.ground + place.top) as f32, far as f32, 0.0];
        let po = wrap3(-offset / weather_tile);
        let mid = place.ground + 0.5 * (place.bottom + place.top);
        g.proc_o = [po[0], po[1], po[2], (mid / weather_tile) as f32];
        if let Some((w, _)) = map {
            g.map_o = [(w / 3).saturating_sub(2).max(1) as f32, 0.0, 0.0, 0.0];
        }
    } else {
        let far = if far > 0.0 { far } else { (place.top * 40.0).max(thickness * 20.0).max(1000.0) };
        g.geo_b = [(place.bottom - xc.y) as f32, (place.top - xc.y) as f32, far as f32, layer.edge_fade.max(1e-3) as f32];
        let bounded = layer.size[0] > 0.0 && layer.size[1] > 0.0;
        if bounded {
            let hx = layer.size[0] * 0.5;
            let hz = layer.size[1] * 0.5;
            g.geo_a = [(-hx - xc.x) as f32, 0.0, (-hz - xc.z) as f32, 1.0];
            g.geo_c = [(hx - xc.x) as f32, (hz - xc.z) as f32, 0.0, 0.0];
        }
        let po = wrap3(DVec3::new(xc.x - offset.x, 0.0, xc.z - offset.z) / weather_tile);
        g.proc_o = [po[0], 0.0, po[2], (1.0 / weather_tile) as f32];
        let size = [layer.map_size[0].max(1e-3), layer.map_size[1].max(1e-3)];
        let mut u = (cam.x - layer.map_origin[0]) / size[0];
        let mut v = (cam.z - layer.map_origin[1]) / size[1];
        if layer.map_tile {
            u -= u.floor();
            v -= v.floor();
        }
        g.map_o = [u as f32, v as f32, (1.0 / size[0]) as f32, (1.0 / size[1]) as f32];
        g.map_f = [if layer.map_tile { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0];
    }
    g.cov = [layer.coverage_remap[0], layer.coverage_remap[1], layer.coverage.clamp(0.0, 1.0), layer.type_bias.clamp(0.0, 1.0)];
    g.remap = [layer.type_remap[0], layer.type_remap[1], layer.density_remap[0], layer.density_remap[1]];
    // Extinction scaled to the layer: a heap of it as deep as the layer is
    // opaque, at any size of world.
    let ext = (f64::from(layer.density.max(0.0)) * 30.0 / thickness) as f32;
    g.shape = [ext, layer.edge_sharpness, layer.bottom_flatness, layer.detail_strength];
    g.shape2 = [(layer.phase % 10000.0) as f32, layer.curl, f32::from(layer.shape_octaves.clamp(1, 4)), f32::from(layer.light_steps.clamp(1, 16))];
    g.phase = [layer.forward_g, layer.back_g, layer.lobe_mix, layer.silver_lining];
    g.optics = [layer.absorption, layer.scattering, layer.powder, layer.multi_scatter];
    let ld = if layer.light_distance > 0.0 { f64::from(layer.light_distance) } else { thickness * 0.5 };
    g.light = [layer.silver_spread, layer.darkness, ld as f32, 0.0];
    g.tint = [layer.tint[0], layer.tint[1], layer.tint[2], 0.0];
    g.amb_top = [layer.ambient_top[0], layer.ambient_top[1], layer.ambient_top[2], 0.0];
    g.amb_bot = [layer.ambient_bottom[0], layer.ambient_bottom[1], layer.ambient_bottom[2], 0.0];
    if let (true, Some(a)) = (sphere, place.atmo) {
        g.kind[3] = 1.0;
        g.atmo = [a.height as f32, a.density, 0.0, 0.0];
        g.atmo_col = [a.color[0], a.color[1], a.color[2], 0.0];
    }
    g
}

/// What one frame of clouds is marched with: its steps along a view ray,
/// the share of the view's size it is marched at (0.5 = half), and the frame
/// number the step jitter turns with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudOptions {
    pub steps: u32,
    pub scale: f32,
    pub frame: u32,
}

impl Default for CloudOptions {
    fn default() -> Self {
        Self { steps: 64, scale: 0.5, frame: 0 }
    }
}

/// One view size's low-resolution targets.
struct CloudTargets {
    full: (u32, u32),
    lo: (u32, u32),
    color: wgpu::TextureView,
    dist: wgpu::TextureView,
}

impl CloudTargets {
    fn new(device: &wgpu::Device, full: (u32, u32), lo: (u32, u32)) -> Self {
        let make = |format, label| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d { width: lo.0, height: lo.1, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        Self { full, lo, color: make(LO_COLOR, "clouds-lo-color"), dist: make(LO_DIST, "clouds-lo-dist") }
    }
}

pub struct Clouds {
    march_pipeline: wgpu::RenderPipeline,
    composite_pipeline: wgpu::RenderPipeline,
    march_layout: wgpu::BindGroupLayout,
    composite_layout: wgpu::BindGroupLayout,
    uniform: wgpu::Buffer,
    shape_view: wgpu::TextureView,
    detail_view: wgpu::TextureView,
    sampler: wgpu::Sampler,
    blank_map: wgpu::TextureView,
    slots: Vec<CloudTargets>,
    /// The slot the last march drew into, for the composite after it.
    active: Option<usize>,
}

fn tex_entry(binding: u32, dim: wgpu::TextureViewDimension, sample_type: wgpu::TextureSampleType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture { sample_type, view_dimension: dim, multisampled: false },
        count: None,
    }
}

fn uniform_entry(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
        count: None,
    }
}

impl Clouds {
    pub fn new(gpu: &Gpu, raymarch: &Raymarch) -> Self {
        let device = &gpu.device;
        let filt = wgpu::TextureSampleType::Float { filterable: true };
        let unfilt = wgpu::TextureSampleType::Float { filterable: false };
        let d2 = wgpu::TextureViewDimension::D2;
        let d3 = wgpu::TextureViewDimension::D3;
        let march_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("clouds-march"),
            entries: &[
                uniform_entry(0, wgpu::ShaderStages::FRAGMENT),
                tex_entry(1, d3, filt),
                tex_entry(2, d3, filt),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                tex_entry(4, d2, filt),
                tex_entry(5, d2, filt),
                tex_entry(6, d2, filt),
                tex_entry(7, d2, filt),
                tex_entry(8, d2, unfilt),
            ],
        });
        let composite_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("clouds-composite"),
            entries: &[
                uniform_entry(0, wgpu::ShaderStages::FRAGMENT),
                tex_entry(8, d2, unfilt),
                tex_entry(9, d2, unfilt),
                tex_entry(10, d2, unfilt),
            ],
        });
        let (rm_layout, _) = raymarch.pass_bind();
        let src = source();
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("clouds"),
            source: wgpu::ShaderSource::Wgsl(src.into()),
        });
        let pipeline = |label, layout: &wgpu::BindGroupLayout, entry, targets: &[Option<wgpu::ColorTargetState>]| {
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(rm_layout), Some(layout)],
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets,
                }),
                multiview_mask: None,
                cache: gpu.pipeline_cache.as_ref(),
            })
        };
        let march_pipeline = pipeline(
            "clouds-march",
            &march_layout,
            "fs_cloud_march",
            &[
                Some(wgpu::ColorTargetState { format: LO_COLOR, blend: None, write_mask: wgpu::ColorWrites::ALL }),
                Some(wgpu::ColorTargetState { format: LO_DIST, blend: None, write_mask: wgpu::ColorWrites::ALL }),
            ],
        );
        // Premultiplied over the scene: colour + scene × transmittance, the
        // scene's own alpha kept.
        let composite_pipeline = pipeline(
            "clouds-composite",
            &composite_layout,
            "fs_cloud_composite",
            &[Some(wgpu::ColorTargetState {
                format: gpu.scene_format(),
                blend: Some(wgpu::BlendState {
                    color: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::One,
                        dst_factor: wgpu::BlendFactor::SrcAlpha,
                        operation: wgpu::BlendOperation::Add,
                    },
                    alpha: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::Zero,
                        dst_factor: wgpu::BlendFactor::One,
                        operation: wgpu::BlendOperation::Add,
                    },
                }),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        );
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("clouds-uniform"),
            size: std::mem::size_of::<CloudUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("clouds-noise"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let (shape_view, detail_view) = make_noise(gpu);
        let blank = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("clouds-blank-map"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        gpu.queue.write_texture(
            blank.as_image_copy(),
            &[0, 0, 0, 0],
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: Some(1) },
            wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
        );
        Self {
            march_pipeline,
            composite_pipeline,
            march_layout,
            composite_layout,
            uniform,
            shape_view,
            detail_view,
            sampler,
            blank_map: blank.create_view(&wgpu::TextureViewDescriptor::default()),
            slots: Vec::new(),
            active: None,
        }
    }

    /// March `layers` for a view `size` pixels across whose depth is `depth`
    /// (the frame's depth buffer, everything opaque already in it). `maps`
    /// holds each layer's weather map, by index, `None` for a procedural one.
    /// Returns whether there is anything for [`Self::composite`] to lay down.
    #[allow(clippy::too_many_arguments)]
    pub fn march(
        &mut self,
        gpu: &Gpu,
        raymarch: &Raymarch,
        depth: &wgpu::TextureView,
        size: (u32, u32),
        layers: &[CloudLayerGpu],
        maps: &[Option<wgpu::TextureView>],
        opts: CloudOptions,
    ) -> bool {
        self.active = None;
        if layers.is_empty() || size.0 == 0 || size.1 == 0 {
            return false;
        }
        let scale = opts.scale.clamp(0.125, 1.0);
        let lo = (((size.0 as f32) * scale).ceil().max(1.0) as u32, ((size.1 as f32) * scale).ceil().max(1.0) as u32);
        let slot = match self.slots.iter().position(|s| s.full == size && s.lo == lo) {
            Some(i) => i,
            None => {
                if self.slots.len() >= 4 {
                    self.slots.remove(0);
                }
                self.slots.push(CloudTargets::new(&gpu.device, size, lo));
                self.slots.len() - 1
            }
        };
        let n = layers.len().min(MAX_CLOUD_LAYERS);
        let mut u = CloudUniform {
            meta: [n as f32, opts.steps.clamp(4, 512) as f32, (opts.frame % 1024) as f32, size.0 as f32 / lo.0 as f32],
            size: [lo.0 as f32, lo.1 as f32, size.0 as f32, size.1 as f32],
            layers: [CloudLayerGpu::default(); MAX_CLOUD_LAYERS],
        };
        for (i, l) in layers.iter().take(n).enumerate() {
            u.layers[i] = *l;
            let has = maps.get(i).is_some_and(|m| m.is_some());
            u.layers[i].kind[1] = if has { i as f32 + 1.0 } else { 0.0 };
        }
        gpu.queue.write_buffer(&self.uniform, 0, bytemuck::bytes_of(&u));
        let map = |i: usize| maps.get(i).and_then(|m| m.as_ref()).unwrap_or(&self.blank_map);
        let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("clouds-march"),
            layout: &self.march_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: self.uniform.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&self.shape_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&self.detail_view) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(map(0)) },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(map(1)) },
                wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(map(2)) },
                wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::TextureView(map(3)) },
                wgpu::BindGroupEntry { binding: 8, resource: wgpu::BindingResource::TextureView(depth) },
            ],
        });
        let t = &self.slots[slot];
        let (_, rm_bind) = raymarch.pass_bind();
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("clouds-march") });
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("clouds-march"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: &t.color,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }), store: wgpu::StoreOp::Store },
                    }),
                    Some(wgpu::RenderPassColorAttachment {
                        view: &t.dist,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                    }),
                ],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(&self.march_pipeline);
            rp.set_bind_group(0, rm_bind, &[]);
            rp.set_bind_group(1, &bind, &[]);
            rp.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
        self.active = Some(slot);
        true
    }

    /// Lay the last [`Self::march`] over `color`, a view whose depth is
    /// `depth` (the same buffer the march read). Nothing when that march had
    /// nothing to draw.
    pub fn composite(&mut self, gpu: &Gpu, raymarch: &Raymarch, color: &wgpu::TextureView, depth: &wgpu::TextureView) {
        let Some(slot) = self.active.take() else { return };
        let t = &self.slots[slot];
        let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("clouds-composite"),
            layout: &self.composite_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: self.uniform.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 8, resource: wgpu::BindingResource::TextureView(depth) },
                wgpu::BindGroupEntry { binding: 9, resource: wgpu::BindingResource::TextureView(&t.color) },
                wgpu::BindGroupEntry { binding: 10, resource: wgpu::BindingResource::TextureView(&t.dist) },
            ],
        });
        let (_, rm_bind) = raymarch.pass_bind();
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("clouds-composite") });
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("clouds-composite"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(&self.composite_pipeline);
            rp.set_bind_group(0, rm_bind, &[]);
            rp.set_bind_group(1, &bind, &[]);
            rp.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }

    /// Bytes the noise volumes take on the GPU.
    pub fn noise_bytes() -> u64 {
        u64::from(CLOUD_SHAPE_SIZE.pow(3) + CLOUD_DETAIL_SIZE.pow(3)) * 4
    }
}

/// The cloud passes' module: the raymarch module (its globals and helpers)
/// with `clouds.wgsl` on the end.
pub fn source() -> String {
    format!("{}\n{}", Raymarch::base_source(), include_str!("clouds.wgsl"))
}

/// Make the two noise volumes on the GPU, once (`clouds_noise.wgsl`).
fn make_noise(gpu: &Gpu) -> (wgpu::TextureView, wgpu::TextureView) {
    let device = &gpu.device;
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("clouds-noise"),
        entries: &[
            uniform_entry(0, wgpu::ShaderStages::COMPUTE),
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::WriteOnly,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    view_dimension: wgpu::TextureViewDimension::D3,
                },
                count: None,
            },
        ],
    });
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("clouds-noise"),
        source: wgpu::ShaderSource::Wgsl(include_str!("clouds_noise.wgsl").into()),
    });
    let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("clouds-noise"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("clouds-noise"),
        layout: Some(&pl),
        module: &module,
        entry_point: Some("make_noise"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: gpu.pipeline_cache.as_ref(),
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("clouds-noise") });
    let mut views = Vec::new();
    // The buffers live until the submit below.
    let mut keep = Vec::new();
    for (which, n) in [(0u32, CLOUD_SHAPE_SIZE), (1u32, CLOUD_DETAIL_SIZE)] {
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(if which == 0 { "clouds-shape" } else { "clouds-detail" }),
            size: wgpu::Extent3d { width: n, height: n, depth_or_array_layers: n },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("clouds-noise"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: true,
        });
        buf.slice(..).get_mapped_range_mut().copy_from_slice(bytemuck::cast_slice(&[n, which, 0u32, 0u32]));
        buf.unmap();
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("clouds-noise"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&view) },
            ],
        });
        {
            let mut cp = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("clouds-noise"), timestamp_writes: None });
            cp.set_pipeline(&pipeline);
            cp.set_bind_group(0, &bind, &[]);
            let g = n.div_ceil(4);
            cp.dispatch_workgroups(g, g, g);
        }
        views.push(view);
        keep.push((tex, buf));
    }
    gpu.queue.submit([encoder.finish()]);
    let detail = views.pop().expect("two volumes");
    let shape = views.pop().expect("two volumes");
    (shape, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layer uniform is the size the shader's struct is: 24 vec4s.
    #[test]
    fn the_layer_block_matches_the_shader() {
        assert_eq!(std::mem::size_of::<CloudLayerGpu>(), 24 * 16);
        let src = include_str!("clouds.wgsl");
        let start = src.find("struct CloudLayerU {").expect("the struct is there");
        let body = &src[start..start + src[start..].find("};").unwrap()];
        assert_eq!(body.matches(": vec4<f32>,").count(), 24, "CloudLayerU and CloudLayerGpu disagree");
    }

    /// The noise volumes stay inside the card's 8 MiB.
    #[test]
    fn the_noise_volumes_stay_small() {
        assert!(Clouds::noise_bytes() <= 8 << 20, "{} bytes of cloud noise", Clouds::noise_bytes());
    }

    /// A camera anywhere in a huge world reads the noise at a small, wrapped
    /// origin, and moving the wind offset by exactly one tile reads the same.
    #[test]
    fn noise_origins_wrap_and_the_wind_moves_them() {
        let layer = floptle_core::CloudLayer::default();
        let place = CloudPlace { anchor: DVec3::ZERO, rotation: DQuat::IDENTITY, ground: 0.0, bottom: 1500.0, top: 3500.0, atmo: None };
        let far = pack_layer(&layer, &place, DVec3::new(9.0e6, 120.0, -7.0e6), None);
        for v in far.shape_o[..3].iter().chain(&far.detail_o[..3]) {
            assert!((0.0..=1.0).contains(v), "a noise origin of {v} far from the world's origin");
        }
        let (tile, _, _) = cloud_scales(&layer, 2000.0);
        let mut moved = layer.clone();
        moved.offset = [tile, 0.0, 0.0];
        let a = pack_layer(&layer, &place, DVec3::new(10.0, 0.0, 0.0), None);
        let b = pack_layer(&moved, &place, DVec3::new(10.0, 0.0, 0.0), None);
        assert!((a.shape_o[0] - b.shape_o[0]).abs() < 1e-5);
        let mut half = layer.clone();
        half.offset = [tile * 0.5, 0.0, 0.0];
        let c = pack_layer(&half, &place, DVec3::new(10.0, 0.0, 0.0), None);
        assert!((a.shape_o[0] - c.shape_o[0]).abs() > 0.4, "the wind offset did not move the shapes");
    }
}
