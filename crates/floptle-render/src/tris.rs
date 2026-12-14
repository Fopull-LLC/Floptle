//! Runtime 3D triangle layer — world-space filled triangles with per-vertex
//! color, drawn over the scene alongside [`crate::lines::Lines`]. This is the
//! FILLED companion to the line telegraph layer: solid gizmo arrowheads,
//! rotation discs, world-space markers and held-item highlights. Scripts queue
//! triangles via the Lua `draw.tri` / `draw.cone` / `draw.disc` API each tick
//! and the editor feeds them here per camera. Camera-relative:
//! callers pre-subtract the camera position, so the GPU never sees a large
//! coordinate.
//!
//! The same layer has a textured, depth-tested form ([`Tris::draw_textured`])
//! for things that are IN the world rather than over it — a sword trail, a
//! decal, a ground ring — fed by the Lua `draw.quad`: each [`TexTriBatch`]
//! names one registered texture for a run of [`TexTriVertex`]es.

use std::ops::Range;

use glam::Mat4;

use crate::device::Gpu;
use crate::raster::{Raster, TexId};

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct TriGlobals {
    view_proj: [[f32; 4]; 4],
}

/// One triangle vertex: camera-relative position + RGBA color. Byte-identical
/// to [`crate::lines::LineVertex`] so the two layers share a vertex shape.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct TriVertex {
    pub pos: [f32; 3],
    pub color: [f32; 4],
}

const VERTEX_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: 28,
    step_mode: wgpu::VertexStepMode::Vertex,
    attributes: &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 12,
            shader_location: 1,
        },
    ],
};

/// One textured-triangle vertex: camera-relative position, RGBA tint, UV.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct TexTriVertex {
    pub pos: [f32; 3],
    pub color: [f32; 4],
    pub uv: [f32; 2],
}

/// A run of [`TexTriVertex`]es (triples) drawn with one texture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TexTriBatch {
    pub texture: TexId,
    pub range: Range<u32>,
    /// Added to what is behind it (a glow, a beam) instead of laid over it.
    pub add: bool,
    /// UVs outside 0..1 repeat the image, whatever the texture's own wrap
    /// setting, so a strip can scroll a tiling picture along itself.
    pub wrap: bool,
}

/// Additive: the colour, weighted by its alpha, is added to what is behind;
/// the target's alpha is kept. Light builds up instead of washing out.
const ADD_BLEND: wgpu::BlendState = wgpu::BlendState {
    color: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::SrcAlpha,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
    alpha: wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    },
};

const TEX_VERTEX_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: 36,
    step_mode: wgpu::VertexStepMode::Vertex,
    attributes: &[
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x3, offset: 0, shader_location: 0 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 12, shader_location: 1 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 28, shader_location: 2 },
    ],
};

const TEX_WGSL: &str = r#"
struct Globals { view_proj: mat4x4<f32> };
@group(0) @binding(0) var<uniform> g: Globals;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) uv: vec2<f32>,
};

@vertex
fn vs(@location(0) pos: vec3<f32>, @location(1) color: vec4<f32>, @location(2) uv: vec2<f32>) -> VsOut {
    var out: VsOut;
    out.clip = g.view_proj * vec4<f32>(pos, 1.0);
    out.color = color;
    out.uv = uv;
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let c = in.color * textureSample(tex, samp, in.uv);
    if c.a <= 0.002 { discard; }
    return c;
}

// Repeats the image across UVs outside 0..1. The gradients come from the
// unwrapped UVs, so the mip level does not jump at each seam.
@fragment
fn fs_wrap(in: VsOut) -> @location(0) vec4<f32> {
    let c = in.color * textureSampleGrad(tex, samp, fract(in.uv), dpdx(in.uv), dpdy(in.uv));
    if c.a <= 0.002 { discard; }
    return c;
}
"#;

const WGSL: &str = r#"
struct Globals { view_proj: mat4x4<f32> };
@group(0) @binding(0) var<uniform> g: Globals;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs(@location(0) pos: vec3<f32>, @location(1) color: vec4<f32>) -> VsOut {
    var out: VsOut;
    out.clip = g.view_proj * vec4<f32>(pos, 1.0);
    out.color = color;
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    return in.color;
}
"#;

pub struct Tris {
    pipeline: wgpu::RenderPipeline,
    /// The same, added to what is behind ([`ADD_BLEND`]).
    add_pipeline: wgpu::RenderPipeline,
    globals_buf: wgpu::Buffer,
    bind: wgpu::BindGroup,
    vbuf: wgpu::Buffer,
    vcap: u32,
    /// The textured, depth-tested form: its own pipelines and vertex buffer (a
    /// wider vertex), sharing the globals. Indexed by [`tex_pipeline_index`]:
    /// alpha or additive, clamped or wrapped UVs.
    tex_pipelines: [wgpu::RenderPipeline; 4],
    tex_vbuf: wgpu::Buffer,
    tex_vcap: u32,
}

impl Tris {
    pub fn new(gpu: &Gpu) -> Self {
        let device = &gpu.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tris"),
            source: wgpu::ShaderSource::Wgsl(WGSL.into()),
        });
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tris"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tris"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let make = |blend: wgpu::BlendState| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tris"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[VERTEX_LAYOUT],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                // Gizmo geometry is authored from either winding; never cull, so a
                // cone or disc reads solid from any camera angle.
                cull_mode: None,
                ..Default::default()
            },
            // Drawn over the scene like the line layer (no depth test, never
            // writes depth): a gizmo the player is manipulating must never be
            // occluded by the very part it sits on.
            depth_stencil: Some(wgpu::DepthStencilState {
                format: Gpu::DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: gpu.scene_format(),
                    blend: Some(blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let pipeline = make(wgpu::BlendState::ALPHA_BLENDING);
        let add_pipeline = make(ADD_BLEND);

        let globals_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("tris-globals"),
            size: std::mem::size_of::<TriGlobals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("tris"),
            layout: &bind_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals_buf.as_entire_binding(),
            }],
        });
        let vcap = 4096;
        let vbuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("tris-verts"),
            size: (vcap as u64) * 28,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        // Textured form. Group 1 is the raster surface layout — the same builder
        // the particle pass uses — so a texture registered once serves all three.
        let tex_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tris-textured"),
            source: wgpu::ShaderSource::Wgsl(TEX_WGSL.into()),
        });
        let tex_layout = crate::raster::surface_bind_layout(device);
        let tex_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tris-textured"),
            bind_group_layouts: &[Some(&bind_layout), Some(&tex_layout)],
            immediate_size: 0,
        });
        let make_tex = |add: bool, wrap: bool| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tris-textured"),
            layout: Some(&tex_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &tex_module,
                entry_point: Some("vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[TEX_VERTEX_LAYOUT],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                // A ribbon has no back: it reads from both sides.
                cull_mode: None,
                ..Default::default()
            },
            // In the world: tested against the scene's depth so a trail behind a
            // pillar stays behind it, and writing none so its own blended pixels
            // never cut a later quad.
            depth_stencil: Some(wgpu::DepthStencilState {
                format: Gpu::DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &tex_module,
                entry_point: Some(if wrap { "fs_wrap" } else { "fs" }),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: gpu.scene_format(),
                    blend: Some(if add { ADD_BLEND } else { wgpu::BlendState::ALPHA_BLENDING }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let tex_pipelines =
            [make_tex(false, false), make_tex(false, true), make_tex(true, false), make_tex(true, true)];
        let tex_vcap = 1024;
        let tex_vbuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("tris-textured-verts"),
            size: (tex_vcap as u64) * 36,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self { pipeline, add_pipeline, globals_buf, bind, vbuf, vcap, tex_pipelines, tex_vbuf, tex_vcap }
    }

    /// Draw textured triangles into the scene: `verts` in triples, each batch's
    /// `range` with its texture (resolved through `raster`'s registry; a batch
    /// whose texture is not registered is skipped). Depth-tested against
    /// `depth`, alpha-blended or added as each batch says, both sides drawn. No-op on fewer than one
    /// triangle.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_textured(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        view_proj: Mat4,
        verts: &[TexTriVertex],
        batches: &[TexTriBatch],
        raster: &Raster,
    ) {
        if verts.len() < 3 || batches.is_empty() {
            return;
        }
        let device = &gpu.device;
        if verts.len() as u32 > self.tex_vcap {
            self.tex_vcap = (verts.len() as u32).next_power_of_two();
            self.tex_vbuf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("tris-textured-verts"),
                size: (self.tex_vcap as u64) * 36,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        gpu.queue.write_buffer(&self.tex_vbuf, 0, bytemuck::cast_slice(verts));
        gpu.queue.write_buffer(
            &self.globals_buf,
            0,
            bytemuck::bytes_of(&TriGlobals { view_proj: view_proj.to_cols_array_2d() }),
        );
        let mut enc = device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("tris-textured") });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("tris-textured"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    resolve_target: None,
                    depth_slice: None,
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
            pass.set_bind_group(0, &self.bind, &[]);
            pass.set_vertex_buffer(0, self.tex_vbuf.slice(..));
            let n = verts.len() as u32;
            let mut bound = usize::MAX;
            for b in batches {
                let pi = tex_pipeline_index(b.add, b.wrap);
                if pi != bound {
                    pass.set_pipeline(&self.tex_pipelines[pi]);
                    bound = pi;
                }
                let Some(bind) = raster.material_bind(b.texture) else { continue };
                let end = b.range.end.min(n);
                let start = b.range.start.min(end);
                let count = ((end - start) / 3) * 3;
                if count == 0 {
                    continue;
                }
                pass.set_bind_group(1, bind, &[]);
                pass.draw(start..start + count, 0..1);
            }
        }
        gpu.queue.submit(Some(enc.finish()));
    }

    /// Draw `verts` (triples of camera-relative corners) over the already-filled
    /// color + depth targets: the first `add_from` vertices alpha-blended, the
    /// rest added to what is behind. No-op on fewer than one triangle.
    pub fn draw(
        &mut self,
        gpu: &Gpu,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        view_proj: Mat4,
        verts: &[TriVertex],
        add_from: usize,
    ) {
        if verts.len() < 3 {
            return;
        }
        let device = &gpu.device;
        if verts.len() as u32 > self.vcap {
            self.vcap = (verts.len() as u32).next_power_of_two();
            self.vbuf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("tris-verts"),
                size: (self.vcap as u64) * 28,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        gpu.queue.write_buffer(&self.vbuf, 0, bytemuck::cast_slice(verts));
        gpu.queue.write_buffer(
            &self.globals_buf,
            0,
            bytemuck::bytes_of(&TriGlobals { view_proj: view_proj.to_cols_array_2d() }),
        );
        let mut enc =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("tris") });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("tris"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    resolve_target: None,
                    depth_slice: None,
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
            pass.set_bind_group(0, &self.bind, &[]);
            pass.set_vertex_buffer(0, self.vbuf.slice(..));
            let n = (verts.len() as u32 / 3) * 3;
            let split = ((add_from.min(verts.len()) as u32) / 3 * 3).min(n);
            if split > 0 {
                pass.set_pipeline(&self.pipeline);
                pass.draw(0..split, 0..1);
            }
            if n > split {
                pass.set_pipeline(&self.add_pipeline);
                pass.draw(split..n, 0..1);
            }
        }
        gpu.queue.submit(Some(enc.finish()));
    }
}

/// Which of [`Tris`]'s textured pipelines draws a batch.
fn tex_pipeline_index(add: bool, wrap: bool) -> usize {
    (add as usize) * 2 + wrap as usize
}
