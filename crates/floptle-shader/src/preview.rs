//! Per-node live previews for the ◈ Shaders graph — every node renders a
//! little thumbnail of its value, Unity-style, so a beginner can watch the
//! look build up stage by stage.
//!
//! One shader edit = one generated WGSL module: every preview tile lives in a
//! grid atlas and a single fullscreen pass computes the shader's `let`s once
//! per pixel, then selects the hovered tile's value. Every tile value is
//! hoisted unconditionally before the `switch` so texture sampling stays in
//! uniform control flow (naga's uniformity analysis rejects `textureSample`
//! inside a position-dependent branch).
//!
//! Fragment previews evaluate on a soft dome (tile uv, a fake sphere normal,
//! a view-space slab position), lit by the same `flsl_lit` helper the real
//! pass uses, with neutral stand-ins for the pass symbols (no shadows, no
//! fog, a ground plane for `fieldDistance`). Sdf previews draw the classic
//! 2D distance cross-section (blue inside / amber outside, iso bands, a
//! white zero line) through the z = 0 plane.
//!
//! Literal numbers ride a uniform lane array (`DynNums`) instead of being
//! baked in, so dragging any inline value repaints the preview without a
//! pipeline rebuild — the host re-uploads lanes each frame.

use crate::graph::{GNode, NodeKey, NodeKind};
use crate::ir::{self, Checked, ExprId, Input, ShaderIr, Stage, Ty};
use crate::stdlib;
use crate::transpile::{EmitCtx, TranspileError, Writer, MAX_TEXTURE_SLOTS, MAX_UNIFORMS};

/// The atlas holds at most this many tiles (a 12×11 grid). Graphs beyond it
/// drop thumbnails for their last anonymous subexpressions only — the output
/// and every named node always get a tile (see [`preview_targets`]). Sized
/// after the sky examples: a fully-exploded sky graph runs ~100 nodes.
pub const PREVIEW_MAX_TILES: usize = 128;

/// One thing a preview tile can show.
#[derive(Clone, Debug, PartialEq)]
pub enum PreviewTarget {
    /// A named let's value (`lets[i]`).
    Let(usize),
    /// An anonymous expression's value.
    Expr(ExprId),
    /// A knob's current value.
    Uniform(usize),
    /// A built-in input, visualized raw (uv gradient, time pulse…).
    Input(Input),
    /// A texture slot, sampled at tile uv.
    Texture(usize),
    /// The shader's final output (color, or the sdf cross-section).
    Output,
}

/// A compiled preview module + everything the host needs to drive it.
#[derive(Clone, Debug)]
pub struct CompiledPreview {
    /// A complete standalone WGSL module: `vs_pv` + `fs_pv` entry points.
    pub wgsl: String,
    pub stage: Stage,
    /// Uniforms in param-slot order (fragment: `P.u{i}`; sdf: the
    /// `G.shape_uniforms` array) — upload defaults every frame.
    pub uniforms: Vec<ir::Uniform>,
    /// Texture slot names in binding order (group(2), bindings 1+2i / 2+2i).
    pub textures: Vec<String>,
    /// Each slot's declared default image, aligned with [`Self::textures`] —
    /// what the host binds when no material overrides the slot.
    pub texture_defaults: Vec<Option<String>>,
    /// Live-scalar slots: `(expr, lanes)` in lane order — read the expr's
    /// current literal each frame and upload into `PV.nums`.
    pub dyn_slots: Vec<(ExprId, u8)>,
    /// Tile count and grid shape (row-major, tile i at (i % cols, i / cols)).
    pub tiles: usize,
    pub cols: u32,
    pub rows: u32,
    /// The shader reads `time` somewhere, so its tiles change on their own.
    /// A host that redraws the atlas every frame regardless is spending a
    /// render pass — and a continuous repaint of the whole editor — on a
    /// picture that cannot have changed.
    pub animates: bool,
}

/// The tiles a graph view wants, in view order: one per node that draws a
/// thumbnail. Uniform/Constant nodes skip (their value is already an editor
/// widget on the node); everything else previews.
pub fn preview_targets(ir: &ShaderIr, view: &[GNode]) -> Vec<(NodeKey, PreviewTarget)> {
    // The output and named nodes claim tiles first: when a graph outgrows the
    // tile budget, the dropped thumbnails must be trailing anonymous
    // subexpressions — never the output or a `let` someone is watching.
    let mut named = Vec::new();
    let mut anon = Vec::new();
    for n in view {
        if matches!(n.kind, NodeKind::Uniform(_) | NodeKind::Constant(_)) {
            continue;
        }
        let t = match &n.key {
            NodeKey::Out => PreviewTarget::Output,
            NodeKey::Anon(id) => PreviewTarget::Expr(*id),
            NodeKey::Let(name) => match ir.lets.iter().position(|(x, _)| x == name) {
                Some(i) => PreviewTarget::Let(i),
                None => continue,
            },
            NodeKey::Input(i) => PreviewTarget::Input(*i),
            NodeKey::Uniform(_) => continue,
            NodeKey::Texture(name) => match ir.textures.iter().position(|t| t == name) {
                Some(i) => PreviewTarget::Texture(i),
                None => continue,
            },
        };
        match &n.key {
            NodeKey::Out => named.insert(0, (n.key.clone(), t)),
            NodeKey::Anon(_) => anon.push((n.key.clone(), t)),
            _ => named.push((n.key.clone(), t)),
        }
    }
    named.extend(anon);
    named.truncate(PREVIEW_MAX_TILES);
    named
}

/// Bytes the preview's `P` param block can need at most: every uniform, two
/// tiling lanes a texture slot and every array element, a vec4 each. The
/// editor binds one buffer this size for whatever shader it previews.
pub const PREVIEW_PARAM_BYTES: u64 =
    ((MAX_UNIFORMS + 2 * MAX_TEXTURE_SLOTS + ir::MAX_ARRAY_ELEMENTS as usize) * 16) as u64;

/// Build the preview module for a checked shader. `targets` come from
/// [`preview_targets`] (at most [`PREVIEW_MAX_TILES`]).
pub fn transpile_preview(
    ir: &ShaderIr,
    ck: &Checked,
    targets: &[PreviewTarget],
) -> Result<CompiledPreview, TranspileError> {
    let stage = ir.stage.unwrap_or(Stage::Fragment);
    if targets.len() > PREVIEW_MAX_TILES {
        return Err(TranspileError { message: "too many preview tiles".into(), span: Default::default() });
    }
    if ir.textures.len() > MAX_TEXTURE_SLOTS || ir.uniforms.len() > MAX_UNIFORMS {
        return Err(TranspileError { message: "over slot caps".into(), span: Default::default() });
    }
    let count = targets.len().max(1);
    let cols = (count as f32).sqrt().ceil() as u32;
    let rows = count.div_ceil(cols as usize) as u32;

    // Sky shaders preview through the Fragment tile path: the dome normal stands in for
    // the ray direction (tile top ≈ zenith, middle ≈ horizon), and knobs ride the same
    // `P` param block as fragment previews. The real sky still renders in the scene.
    let ctx = match stage {
        // Ui previews ride the fragment tile path too: `uv`/`instanceColor`/
        // `time` all exist there and knobs read the same `P` block.
        Stage::Fragment | Stage::Ui => EmitCtx::Fragment,
        Stage::Sky => EmitCtx::SkyPreview,
        Stage::Sdf => EmitCtx::Sdf { slot: 0 },
        // Post previews use the real post emitter — `uv`, `time` and the scene
        // ops all spell themselves the same way — over a synthetic frame
        // (POST_PREVIEW_SHIM) instead of the real one.
        Stage::Post => EmitCtx::Post,
    };
    let mut w = Writer::new(ir, ck, ctx);
    w.dyn_nums = Some(Default::default());

    match stage {
        Stage::Fragment | Stage::Sky | Stage::Ui | Stage::Post => w.raw(FRAG_PRELUDE),
        Stage::Sdf => w.raw(SDF_PRELUDE),
    }
    if stage == Stage::Post {
        w.raw(POST_PREVIEW_SHIM);
    }
    w.raw(stdlib::SUPPORT_WGSL);

    if stage != Stage::Sdf {
        // The same param block as the real material path, at group(2) — sky
        // knobs read it too (a preview has no `sky_uniforms` globals array).
        w.line("struct FlslParams {".into(), None);
        if ir.uniforms.is_empty() && ir.textures.is_empty() && ir.arrays.is_empty() {
            w.line("    _pad: vec4<f32>,".into(), None);
        }
        for (i, u) in ir.uniforms.iter().enumerate() {
            w.line(format!("    u{i}: vec4<f32>, // {}", u.name), None);
        }
        for (i, name) in ir.textures.iter().enumerate() {
            w.line(format!("    t{i}a: vec4<f32>, // {name}"), None);
            w.line(format!("    t{i}b: vec4<f32>,"), None);
        }
        // A preview has no script to fill an array: its elements read zero.
        for (i, a) in ir.arrays.iter().enumerate() {
            w.line(format!("    a{i}: array<vec4<f32>, {}>, // {}", a.len, a.name), None);
        }
        w.line("};".into(), None);
        w.line("@group(2) @binding(0) var<uniform> P: FlslParams;".into(), None);
        for (i, name) in ir.textures.iter().enumerate() {
            w.line(
                format!("@group(2) @binding({}) var flsl_tex{i}: texture_2d<f32>; // {name}", 1 + 2 * i),
                None,
            );
            w.line(format!("@group(2) @binding({}) var flsl_samp{i}: sampler;", 2 + 2 * i), None);
        }
        if stage == Stage::Fragment {
            w.raw(crate::transpile::FRAGMENT_LIT_WGSL);
        }
        w.line("fn flsl_pv(in: VsOut, tile: u32) -> vec4<f32> {".into(), None);
        // Emitted fragment code reads `front` (the primitive's winding, which
        // `facing_normal` needs). A preview tile is a synthetic dome always facing the
        // viewer, so it is front-facing by construction — there is no primitive to ask.
        // (Sky chunks never read it; naga is fine with an unused local.)
        w.line("    let front = true;".into(), None);
        if stage == Stage::Post {
            // The post emitter spells `time` as `p.e.w` and reads the chain's
            // texel from `p.a.xy`. Here `p` is a private stand-in, filled per
            // invocation so the preview's clock actually runs.
            w.line("    p.a = vec4<f32>(PV_POST_TEXEL, PV_POST_TEXEL, 0.0, 0.0);".into(), None);
            w.line("    p.e.w = G.params.x;".into(), None);
        }
    } else {
        w.line("fn flsl_pv(q: vec3<f32>, tile: u32) -> vec4<f32> {".into(), None);
    }

    // Every let once, in order (targets reference them by name).
    for (i, (name, root)) in ir.lets.iter().enumerate() {
        let expr = w.emit(*root)?;
        let ty = ck.ty(*root).wgsl();
        w.line(format!("    let l{i}_{name}: {ty} = {expr};"), None);
    }

    // Hoist every tile's visualized value before the switch (uniform control
    // flow for texture samples); the switch just selects.
    let mut vis: Vec<String> = Vec::new();
    for t in targets {
        vis.push(target_vis(&w, ir, ck, stage, t)?);
    }
    for (k, v) in vis.iter().enumerate() {
        w.line(format!("    let pv{k}: vec4<f32> = {v};"), None);
    }
    w.line("    var v = vec4<f32>(0.06, 0.06, 0.07, 1.0);".into(), None);
    w.line("    switch tile {".into(), None);
    for k in 0..vis.len() {
        w.line(format!("        case {k}u: {{ v = pv{k}; }}"), None);
    }
    w.line("        default: {}".into(), None);
    w.line("    }".into(), None);
    w.line("    return v;".into(), None);
    w.line("}".into(), None);

    w.raw(PV_VERTEX);
    match stage {
        Stage::Fragment | Stage::Sky | Stage::Ui | Stage::Post => w.raw(FRAG_MAIN),
        Stage::Sdf => w.raw(SDF_MAIN),
    }

    let dyn_slots = w.dyn_nums.take().map(|d| d.into_inner().slots).unwrap_or_default();
    Ok(CompiledPreview {
        wgsl: std::mem::take(&mut w.out),
        stage,
        uniforms: ir.uniforms.clone(),
        textures: ir.textures.clone(),
        texture_defaults: ir
            .textures
            .iter()
            .map(|t| ir.texture_defaults.get(t).cloned())
            .collect(),
        dyn_slots,
        tiles: targets.len(),
        cols,
        rows,
        // Over-reporting is the safe direction here: an unreachable leftover
        // `time` in the arena costs a redraw, a missed one freezes the tile.
        animates: ir.exprs.iter().any(|e| matches!(e.kind, ir::ExprKind::Input(Input::Time)))
            || targets.contains(&PreviewTarget::Input(Input::Time)),
    })
}

/// One target's value as a display-ready `vec4<f32>` WGSL expression.
fn target_vis(
    w: &Writer,
    ir: &ShaderIr,
    ck: &Checked,
    stage: Stage,
    t: &PreviewTarget,
) -> Result<String, TranspileError> {
    let wrap = |e: String, ty: Ty| match (stage, ty) {
        (Stage::Sdf, Ty::Float) => format!("pv_dist({e})"),
        (_, Ty::Float) => format!("vec4<f32>(vec3<f32>({e}), 1.0)"),
        (_, Ty::Vec2) => format!("vec4<f32>({e}, 0.0, 1.0)"),
        (_, Ty::Vec3) => format!("vec4<f32>({e}, 1.0)"),
        (_, Ty::Vec4) => format!("({e})"),
    };
    Ok(match t {
        PreviewTarget::Let(i) => {
            let (name, root) = ir
                .lets
                .get(*i)
                .ok_or_else(|| TranspileError { message: "stale let".into(), span: Default::default() })?;
            wrap(format!("l{i}_{name}"), ck.ty(*root))
        }
        PreviewTarget::Expr(id) => wrap(w.emit(*id)?, ck.ty(*id)),
        PreviewTarget::Uniform(u) => {
            let uni = ir.uniforms.get(*u).ok_or_else(|| TranspileError {
                message: "stale uniform".into(),
                span: Default::default(),
            })?;
            let access = match uni.ty {
                Ty::Float => ".x",
                Ty::Vec2 => ".xy",
                Ty::Vec3 => ".xyz",
                Ty::Vec4 => "",
            };
            let e = match stage {
                Stage::Fragment | Stage::Sky | Stage::Ui | Stage::Post => {
                    format!("P.u{u}{access}")
                }
                Stage::Sdf => format!("G.shape_uniforms[{u}u]{access}"),
            };
            wrap(e, uni.ty)
        }
        // Mirrors the emitter's Input arm (which needs a real expr id).
        PreviewTarget::Input(i) => {
            let e = match (stage, i) {
                // `time` first, and for every stage: it is the one input that
                // means the same thing everywhere, and each stage's catch-all
                // below is an error arm that would tell a Ui or Post shader
                // the clock does not exist.
                (_, Input::Time) => "fract(G.params.x * 0.25)",
                (Stage::Fragment | Stage::Ui | Stage::Post, Input::Uv) => "in.uv",
                (Stage::Post, _) => {
                    return Err(TranspileError {
                        message: format!("`{}` is not available in post shaders", i.name()),
                        span: Default::default(),
                    });
                }
                (Stage::Ui, Input::InstanceColor) => "in.color",
                (Stage::Ui, _) => {
                    return Err(TranspileError {
                        message: format!("`{}` is not available in ui shaders", i.name()),
                        span: Default::default(),
                    });
                }
                (Stage::Fragment, Input::Normal) => "normalize(in.normal)",
                (Stage::Fragment, Input::WorldPos) => "in.view_pos",
                (Stage::Fragment, Input::ObjectPos) => "in.lpos",
                (Stage::Fragment, Input::ViewDir) => "normalize(-in.view_pos)",
                (Stage::Fragment, Input::LightDir) => "flsl_sun_dir(in.view_pos)",
                (Stage::Fragment, Input::LightColor) => "flsl_sun_color(in.view_pos)",
                (Stage::Fragment, Input::InstanceColor) => "in.color",
                // A thumbnail's sphere has no colours of its own.
                (Stage::Fragment, Input::VertexColor) => "vec4<f32>(1.0)",
                (Stage::Sdf, Input::WorldPos) => "q",
                (Stage::Sdf, _) => {
                    return Err(TranspileError {
                        message: format!("`{}` is not available in sdf shaders", i.name()),
                        span: Default::default(),
                    });
                }
                // Sky previews through the fragment tile (dome normal ≈ ray dir).
                (Stage::Sky, Input::SkyDir) => "normalize(in.normal)",
                (Stage::Sky, _) => {
                    return Err(TranspileError {
                        message: format!("`{}` is not available in sky shaders", i.name()),
                        span: Default::default(),
                    });
                }
                (Stage::Fragment, Input::SkyDir) => {
                    return Err(TranspileError {
                        message: "`skyDir` is only for sky shaders".into(),
                        span: Default::default(),
                    });
                }
            };
            let ty = if *i == Input::Time { Ty::Float } else { i.ty() };
            wrap(e.to_string(), ty)
        }
        PreviewTarget::Texture(t) => {
            format!("textureSample(flsl_tex{t}, flsl_samp{t}, in.uv)")
        }
        PreviewTarget::Output => match stage {
            Stage::Fragment | Stage::Sky | Stage::Ui | Stage::Post => match ir.outputs.get("color") {
                Some(&out) => match ck.ty(out) {
                    Ty::Vec4 => format!("({})", w.emit(out)?),
                    _ => format!("vec4<f32>({}, 1.0)", w.emit(out)?),
                },
                None => "vec4<f32>(0.06, 0.06, 0.07, 1.0)".into(),
            },
            Stage::Sdf => match ir.outputs.get("sdf") {
                Some(&out) => format!("pv_dist({})", w.emit(out)?),
                None => "vec4<f32>(0.06, 0.06, 0.07, 1.0)".into(),
            },
        },
    })
}

/// Stand-ins for every raster-pass symbol a fragment chunk references — the
/// preview's own bind groups. must declare the same names/shapes as
/// [`crate::transpile::TEST_PRELUDE`] (the seam contract).
const FRAG_PRELUDE: &str = r#"
struct RasterGlobals {
    view_proj: mat4x4<f32>,
    light_dir: vec4<f32>,
    light_color: vec4<f32>,
    ambient: vec4<f32>,
    point_count: vec4<f32>,
    point_pos: array<vec4<f32>, 16>,
    point_color: array<vec4<f32>, 16>,
};
@group(0) @binding(0) var<uniform> g: RasterGlobals;
struct Globals {
    params: vec4<f32>,
    ao_params: vec4<f32>,
};
@group(0) @binding(1) var<uniform> G: Globals;
struct PvGlobals {
    grid: vec4<f32>,
    nums: array<vec4<f32>, 64>,
};
@group(0) @binding(2) var<uniform> PV: PvGlobals;
fn pvn(i: u32) -> f32 { return PV.nums[i / 4u][i % 4u]; }
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    @location(3) view_pos: vec3<f32>,
    @location(4) emissive: vec4<f32>,
    @location(5) specular: vec4<f32>,
    @location(6) params: vec4<f32>,
    @location(7) rim: vec4<f32>,
    @location(8) tile: vec4<f32>,
    @location(9) lpos: vec3<f32>,
    @location(10) lnorm: vec3<f32>,
};
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;
fn point_diffuse(pos_rel: vec3<f32>, n: vec3<f32>) -> vec3<f32> { return vec3<f32>(0.0); }
struct KeyLight { diffuse: vec3<f32>, spec: vec3<f32> }
fn key_light(p: vec3<f32>, n: vec3<f32>, v: vec3<f32>, shininess: f32, pix: vec2<u32>) -> KeyLight {
    var out: KeyLight;
    let l = normalize(g.light_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    out.diffuse = g.light_color.rgb * ndl;
    out.spec = g.light_color.rgb * pow(max(dot(n, normalize(l + v)), 0.0), shininess) * select(0.0, 1.0, ndl > 0.0);
    return out;
}
fn sun_dir_at(p: vec3<f32>) -> vec3<f32> { return normalize(g.light_dir.xyz); }
fn flsl_sun_dir(p: vec3<f32>) -> vec3<f32> { return normalize(g.light_dir.xyz); }
fn flsl_sun_color(p: vec3<f32>) -> vec3<f32> { return g.light_color.rgb; }
fn sun_shadow(p: vec3<f32>, n: vec3<f32>, pix: vec2<u32>) -> vec3<f32> { return vec3<f32>(1.0); }
fn sdf_ao(p: vec3<f32>, n: vec3<f32>) -> f32 { return 1.0; }
fn apply_fog(color: vec3<f32>, pos: vec3<f32>, pix: vec2<u32>) -> vec3<f32> { return color; }
// A thumbnail stands in the open with no lamp near it: all of the sky for
// skyVisibility and skyOcclusion, and nothing for localLight (as
// `point_diffuse` above).
fn sky_visibility(p: vec3<f32>, n: vec3<f32>, flat_ambient: vec3<f32>) -> f32 { return 1.0; }
fn sky_occlusion(p: vec3<f32>, n: vec3<f32>, reach: f32) -> f32 { return 1.0; }
fn flsl_local_light(pos_rel: vec3<f32>, n: vec3<f32>, pix: vec2<u32>) -> vec3<f32> { return vec3<f32>(0.0); }
fn surface_fade_cut(in: VsOut, pix: vec2<u32>) -> bool { return false; }
fn surface_debug_on() -> bool { return false; }
fn surface_debug(in: VsOut, front: bool) -> vec4<f32> { return vec4<f32>(0.0); }
// A "ground" below the tile's lower third, so fieldDistance-driven looks
// (shoreline foam, contact glows) show a gradient instead of a constant.
fn map_d(p: vec3<f32>) -> f32 { return p.y + 0.55; }
// The same ground for surfaceGap: a thumbnail has no scene behind it, and the
// honest answer ("nothing is behind this") would draw every foam shader as a
// flat swatch — which tells you nothing about the one thing you opened the
// preview to look at.
fn flsl_surface_gap(p: vec3<f32>) -> f32 { return max(p.y + 0.55, 0.0); }
// A thumbnail has no scene behind a surface either: a dim backdrop for
// sceneColor, and the same ground for sceneDepth.
fn flsl_frag_uv_of(p: vec3<f32>) -> vec2<f32> { return vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5); }
fn flsl_frag_scene_color(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(vec3<f32>(0.12 + 0.1 * uv.y), 1.0); }
fn flsl_frag_scene_depth(uv: vec2<f32>) -> f32 { return 3.0 + uv.y; }
// …and no sky captured: a plain horizon-to-zenith gradient for skyRadiance.
fn env_radiance(r: vec3<f32>, rough: f32) -> vec3<f32> {
    return mix(vec3<f32>(0.75, 0.82, 0.9), vec3<f32>(0.3, 0.5, 0.85), clamp(r.y, 0.0, 1.0));
}
// A thumbnail lies on no water: a small fixed swell stands in, so a node
// reading waterSwell shows waves rather than a flat swatch.
fn flsl_swell_offset(p: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(0.0, 0.08 * sin(p.x * 6.0) + 0.04 * sin(p.z * 9.0 + 1.0), 0.0);
}
fn flsl_swell_normal(p: vec3<f32>, still: vec3<f32>) -> vec3<f32> {
    return normalize(still + vec3<f32>(-0.48 * cos(p.x * 6.0), 0.0, -0.36 * cos(p.z * 9.0 + 1.0)));
}
fn flsl_swell_normal_local(p: vec3<f32>, still: vec3<f32>) -> vec3<f32> { return flsl_swell_normal(p, still); }
fn base_texel(in: VsOut) -> vec4<f32> { return textureSample(tex, samp, in.uv); }
fn facing_normal(n: vec3<f32>, front: bool) -> vec3<f32> { return select(-n, n, front); }
// A thumbnail has no Material maps or sky to reflect: `litPbr` previews as the
// plain key light on its albedo.
fn surface_pbr(in: VsOut, front: bool, albedo: vec3<f32>, normal: vec3<f32>) -> vec3<f32> {
    let n = facing_normal(normalize(normal), front);
    return albedo * (g.ambient.rgb + key_light(in.view_pos, n, normalize(-in.view_pos), 32.0, vec2<u32>(0u)).diffuse);
}
"#;

/// A synthetic frame for post-shader previews: a lit ball on a flat wall, with
/// depth and normals to match.
///
/// A post pass has nothing of its own to look at — it is a transform of whatever
/// the camera drew — so the preview supplies a scene: a sphere at 4 units in
/// front of a wall at 9, against sky beyond the tile's disc. That gives every
/// feature a post shader hunts for, all in one tile: a hard depth step at the
/// ball's silhouette, a smooth depth ramp across the wall (an edge detect must
/// not fire there), a normal crease where they meet, and colour to grade.
///
/// The names below are exactly the ones [`crate::transpile::POST_PRELUDE`]
/// declares — that is the contract, and it is what lets the real emitter run
/// unchanged into a preview tile.
const POST_PREVIEW_SHIM: &str = r#"
struct PvPostParams {
    a: vec4<f32>,
    b: vec4<f32>,
    c: vec4<f32>,
    d: vec4<f32>,
    e: vec4<f32>,
    f: vec4<f32>,
    g: vec4<f32>,
};
var<private> p: PvPostParams;
const PV_POST_TEXEL: f32 = 0.008;
const FLSL_SKY_DEPTH: f32 = 1.0e6;
const PV_BALL_R: f32 = 0.62;
const PV_BALL_Z: f32 = 4.0;
const PV_WALL_Z: f32 = 9.0;

fn flsl_post_texel() -> vec2<f32> { return p.a.xy; }

// The tile's camera: at the origin of the world, looking down -z through a
// 60° lens, in air.
fn flsl_post_ray(uv: vec2<f32>) -> vec3<f32> {
    return normalize(vec3<f32>((uv.x * 2.0 - 1.0) * 0.577, (1.0 - uv.y * 2.0) * 0.577, -1.0));
}
fn flsl_post_camera() -> vec3<f32> { return vec3<f32>(0.0); }
fn flsl_post_water_depth() -> f32 { return 0.0; }

// How far into the ball this uv lands (negative = outside), in tile units.
fn pv_ball(uv: vec2<f32>) -> f32 {
    let q = uv * 2.0 - 1.0;
    return PV_BALL_R * PV_BALL_R - dot(q, q);
}

fn flsl_post_depth(uv: vec2<f32>) -> f32 {
    let b = pv_ball(uv);
    if (b > 0.0) {
        return PV_BALL_Z - sqrt(b) * 1.4;
    }
    // The wall recedes with height, so a depth-difference edge detect has a
    // gradient to correctly ignore.
    if (uv.y < 0.94 && uv.x > 0.06 && uv.x < 0.94) {
        return PV_WALL_Z - uv.y * 3.0;
    }
    return FLSL_SKY_DEPTH;
}

// The tile's camera is at the origin, so the point is the ray scaled out to
// the depth along its axis.
fn flsl_post_position(uv: vec2<f32>) -> vec3<f32> {
    let r = flsl_post_ray(uv);
    return r * (flsl_post_depth(uv) / max(-r.z, 1e-4));
}
fn flsl_post_distance(uv: vec2<f32>) -> f32 {
    let d = flsl_post_depth(uv);
    if (d >= FLSL_SKY_DEPTH) {
        return FLSL_SKY_DEPTH;
    }
    return d / max(-flsl_post_ray(uv).z, 1e-4);
}

// A sheet of water across the tile's lower third, nearer than the ball, so
// `sceneSurfaceDepth` shows both of its answers in one tile.
fn flsl_post_surface_depth(uv: vec2<f32>) -> f32 {
    if (uv.y > 0.66) {
        return min(3.0, flsl_post_depth(uv));
    }
    return 2.0e6;
}

fn flsl_post_normal(uv: vec2<f32>) -> vec3<f32> {
    let b = pv_ball(uv);
    if (b > 0.0) {
        let q = uv * 2.0 - 1.0;
        return normalize(vec3<f32>(q.x, -q.y, sqrt(b) * 1.4));
    }
    if (uv.y < 0.94 && uv.x > 0.06 && uv.x < 0.94) {
        return normalize(vec3<f32>(0.0, 0.42, 1.0));
    }
    return vec3<f32>(0.0, 0.0, 1.0);
}

fn flsl_post_color(uv: vec2<f32>) -> vec4<f32> {
    let n = flsl_post_normal(uv);
    let l = normalize(vec3<f32>(-0.4, 0.6, 0.7));
    let lit = 0.22 + 0.9 * max(dot(n, l), 0.0);
    let d = flsl_post_depth(uv);
    if (d >= FLSL_SKY_DEPTH) {
        return vec4<f32>(0.42, 0.56, 0.78, 1.0);
    }
    if (pv_ball(uv) > 0.0) {
        return vec4<f32>(vec3<f32>(0.85, 0.34, 0.26) * lit, 1.0);
    }
    return vec4<f32>(vec3<f32>(0.30, 0.34, 0.30) * lit, 1.0);
}
"#;

/// Stand-ins for the field/raymarch symbols an sdf chunk references, plus the
/// 2D cross-section colorizer.
const SDF_PRELUDE: &str = r#"
struct Globals {
    params: vec4<f32>,
    ao_params: vec4<f32>,
    shape_uniforms: array<vec4<f32>, 64>,
};
@group(0) @binding(0) var<uniform> G: Globals;
struct PvGlobals {
    grid: vec4<f32>,
    nums: array<vec4<f32>, 64>,
};
@group(0) @binding(1) var<uniform> PV: PvGlobals;
fn pvn(i: u32) -> f32 { return PV.nums[i / 4u][i % 4u]; }
fn map_d(p: vec3<f32>) -> f32 { return p.y + 0.55; }
fn sdf_ao(p: vec3<f32>, n: vec3<f32>) -> f32 { return 1.0; }
// The classic 2D sdf debug view: blue inside / amber outside, distance
// bands, a bright zero line.
fn pv_dist(d: f32) -> vec4<f32> {
    var col = vec3<f32>(1.0) - sign(d) * vec3<f32>(0.1, 0.4, 0.7);
    col *= 1.0 - exp(-4.0 * abs(d));
    col *= 0.8 + 0.2 * cos(64.0 * d);
    col = mix(col, vec3<f32>(1.0), 1.0 - smoothstep(0.0, 0.02, abs(d)));
    return vec4<f32>(col, 1.0);
}
"#;

/// The shared fullscreen-triangle vertex stage.
const PV_VERTEX: &str = r#"
struct PvVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) suv: vec2<f32>,
};
@vertex
fn vs_pv(@builtin(vertex_index) vi: u32) -> PvVsOut {
    var p = array<vec2<f32>, 3>(vec2<f32>(-1.0, -3.0), vec2<f32>(3.0, 1.0), vec2<f32>(-1.0, 1.0));
    var out: PvVsOut;
    let xy = p[vi];
    out.clip = vec4<f32>(xy, 0.0, 1.0);
    out.suv = vec2<f32>(xy.x * 0.5 + 0.5, 0.5 - xy.y * 0.5);
    return out;
}
"#;

/// Fragment-stage tile shader: synthesize plausible varyings per tile (tile
/// uv, a soft dome normal, a view-space slab), evaluate, composite over a
/// checkerboard by alpha.
const FRAG_MAIN: &str = r#"
@fragment
fn fs_pv(pin: PvVsOut) -> @location(0) vec4<f32> {
    let cols = max(PV.grid.x, 1.0);
    let rows = max(PV.grid.y, 1.0);
    let count = u32(PV.grid.z);
    let cell = vec2<f32>(floor(min(pin.suv.x * cols, cols - 1.0)), floor(min(pin.suv.y * rows, rows - 1.0)));
    let tile = u32(cell.y) * u32(cols) + u32(cell.x);
    let tuv = clamp(pin.suv * vec2<f32>(cols, rows) - cell, vec2<f32>(0.0), vec2<f32>(1.0));
    let q = vec2<f32>(tuv.x * 2.0 - 1.0, 1.0 - tuv.y * 2.0);
    let r2 = min(dot(q, q), 1.0);
    var vin: VsOut;
    vin.clip = pin.clip;
    vin.uv = tuv;
    vin.normal = normalize(vec3<f32>(q.x * 0.8, q.y * 0.8, sqrt(max(1.0 - r2 * 0.64, 0.05))));
    vin.color = vec4<f32>(1.0);
    vin.view_pos = vec3<f32>(q * 1.2, -2.5);
    vin.emissive = vec4<f32>(0.0);
    vin.specular = vec4<f32>(1.0, 1.0, 1.0, 0.35);
    vin.params = vec4<f32>(24.0, 0.15, 0.0, 1.0);
    vin.rim = vec4<f32>(1.0, 1.0, 1.0, 0.0);
    vin.tile = vec4<f32>(0.0);
    vin.lpos = vin.view_pos;
    vin.lnorm = vin.normal;
    let v = flsl_pv(vin, tile);
    let ch = f32((u32(tuv.x * 8.0) + u32(tuv.y * 8.0)) % 2u);
    let bg = mix(vec3<f32>(0.13, 0.13, 0.15), vec3<f32>(0.18, 0.18, 0.20), ch);
    let a = clamp(v.a, 0.0, 1.0);
    var rgb = mix(bg, clamp(v.rgb, vec3<f32>(0.0), vec3<f32>(1.0)), a);
    if (tile >= count) { rgb = bg * 0.6; }
    return vec4<f32>(rgb, 1.0);
}
"#;

/// SDF-stage tile shader: each tile is a z = 0 cross-section, ±1.6 units.
const SDF_MAIN: &str = r#"
@fragment
fn fs_pv(pin: PvVsOut) -> @location(0) vec4<f32> {
    let cols = max(PV.grid.x, 1.0);
    let rows = max(PV.grid.y, 1.0);
    let count = u32(PV.grid.z);
    let cell = vec2<f32>(floor(min(pin.suv.x * cols, cols - 1.0)), floor(min(pin.suv.y * rows, rows - 1.0)));
    let tile = u32(cell.y) * u32(cols) + u32(cell.x);
    let tuv = clamp(pin.suv * vec2<f32>(cols, rows) - cell, vec2<f32>(0.0), vec2<f32>(1.0));
    let q2 = vec2<f32>(tuv.x * 2.0 - 1.0, 1.0 - tuv.y * 2.0);
    let v = flsl_pv(vec3<f32>(q2 * 1.6, 0.0), tile);
    let ch = f32((u32(tuv.x * 8.0) + u32(tuv.y * 8.0)) % 2u);
    let bg = mix(vec3<f32>(0.13, 0.13, 0.15), vec3<f32>(0.18, 0.18, 0.20), ch);
    let a = clamp(v.a, 0.0, 1.0);
    var rgb = mix(bg, clamp(v.rgb, vec3<f32>(0.0), vec3<f32>(1.0)), a);
    if (tile >= count) { rgb = bg * 0.6; }
    return vec4<f32>(rgb, 1.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::build_view;
    use crate::text::parse;
    use crate::transpile::validate_module;

    fn preview_of(src: &str) -> CompiledPreview {
        let ir = parse(src).expect("parses");
        let ck = ir::check(&ir).expect("checks");
        let view = build_view(&ir, Some(&ck));
        let targets: Vec<PreviewTarget> =
            preview_targets(&ir, &view).into_iter().map(|(_, t)| t).collect();
        transpile_preview(&ir, &ck, &targets).expect("preview transpiles")
    }

    #[test]
    fn every_example_builds_a_valid_preview_module() {
        for (name, src) in crate::examples::EXAMPLES {
            let pv = preview_of(src);
            assert!(pv.tiles > 0, "{name} has tiles");
            if let Err(d) = validate_module(&pv.wgsl) {
                panic!("{name}: preview module rejected: {} \n---\n{}", d.message, pv.wgsl);
            }
        }
    }

    /// A graph can outgrow the tile budget, but the tiles it drops must be
    /// anonymous subexpressions — the output and every named `let` always
    /// preview (the sky examples run ~100 nodes; the first sight of them was
    /// a graph whose output tile was silently over budget).
    #[test]
    fn the_output_and_named_lets_always_get_tiles() {
        for (name, src) in crate::examples::EXAMPLES {
            let ir = parse(src).expect("parses");
            let ck = ir::check(&ir).expect("checks");
            let view = build_view(&ir, Some(&ck));
            let targets = preview_targets(&ir, &view);
            assert!(
                targets.iter().any(|(_, t)| *t == PreviewTarget::Output),
                "{name}: the output lost its preview tile"
            );
            for (i, (lname, _)) in ir.lets.iter().enumerate() {
                assert!(
                    targets.iter().any(|(_, t)| *t == PreviewTarget::Let(i)),
                    "{name}: let `{lname}` lost its preview tile"
                );
            }
        }
    }

    /// **A screen shader can read the sky.** `skyRadiance` in a `stage post`
    /// shader compiles against the real screen prelude, which binds the
    /// frame's sky, and against the preview's, which stands a gradient in for
    /// it (as it stands in a camera for `sceneRay`, `cameraPosition` and
    /// `sceneWaterDepth`, which the preview once lacked); a UI shader still
    /// has no sky to read.
    #[test]
    fn a_screen_shader_reads_the_sky_in_the_frame_and_in_its_preview() {
        let src = "shader sheen {\n  stage post\n  let sky = skyRadiance(sceneRay(), 0.3) + skyRadiance(vec3(0, 1, 0))\n  \
                   output color = sceneColor().rgb + sky * 0.1 + cameraPosition() * sceneWaterDepth()\n}\n";
        let compiled = crate::compile_post(src).expect("skyRadiance is allowed in a screen shader");
        let prelude = format!("{}\n{}", crate::transpile::POST_PRELUDE, crate::transpile::POST_FIELD_SHIM);
        crate::transpile::validate(&prelude, &compiled.chunk).unwrap_or_else(|e| panic!("naga rejects: {}", e.message));
        assert!(compiled.chunk.contains("env_radiance("), "{}", compiled.chunk);
        let pv = preview_of(src);
        if let Err(d) = validate_module(&pv.wgsl) {
            panic!("the preview module is rejected: {}", d.message);
        }
        let ui = "shader u {\n  stage ui\n  output color = vec4(skyRadiance(vec3(0, 1, 0)), 1)\n}\n";
        assert!(crate::compile_ui(ui).is_err(), "a UI shader read the sky");
    }

    /// **The preview has every screen op.** `sceneSurfaceDepth` compiles
    /// against the real screen prelude and against the preview's, which lays
    /// a sheet of water across the tile's lower third; a shader that reads it
    /// keeps its preview tile in the graph.
    #[test]
    fn a_screen_shader_reads_what_a_pixel_is_seen_through_in_its_preview() {
        let src = "shader wet {\n  stage post\n  let through = step(sceneSurfaceDepth(), sceneDepth())\n  \
                   let p = scenePosition() + scenePosition(uv + screenTexel()) * sceneDistance()\n  \
                   output color = mix(sceneColor().rgb, vec3(0, 0.3, 0.6), through * 0.5 + sceneSurfaceDepth(uv + screenTexel()) * 0) + p * 0\n}\n";
        let compiled = crate::compile_post(src).expect("sceneSurfaceDepth is a screen op");
        let prelude = format!("{}\n{}", crate::transpile::POST_PRELUDE, crate::transpile::POST_FIELD_SHIM);
        crate::transpile::validate(&prelude, &compiled.chunk).unwrap_or_else(|e| panic!("naga rejects: {}", e.message));
        assert!(compiled.chunk.contains("flsl_post_surface_depth(in.uv)"), "{}", compiled.chunk);
        assert!(compiled.chunk.contains("flsl_post_position(in.uv)") && compiled.chunk.contains("flsl_post_distance(in.uv)"), "{}", compiled.chunk);
        let pv = preview_of(src);
        if let Err(d) = validate_module(&pv.wgsl) {
            panic!("the preview module is rejected: {}", d.message);
        }
    }

    #[test]
    fn literals_ride_live_lanes() {
        let pv = preview_of(
            "shader s {\n  stage fragment\n  let n = fbm(uv, octaves: 4, gain: 0.55)\n  output color = vec4(n, n, n, 1)\n}\n",
        );
        assert!(pv.wgsl.contains("pvn("), "literals read lanes:\n{}", pv.wgsl);
        assert!(!pv.dyn_slots.is_empty());
        assert!(validate_module(&pv.wgsl).is_ok());
    }

    /// A surface that reads `skyVisibility` and `localLight` previews: the
    /// thumbnail stands in the open, with no lamp.
    #[test]
    fn a_surface_that_reads_its_sky_share_previews() {
        let pv = preview_of(
            "shader pool {\n  stage fragment\n  let sky = skyRadiance(reflect(-viewDir, normal)) * skyVisibility(worldPos)\n  \
             output color = vec4(sky * skyVisibility(worldPos, normal) * skyOcclusion(worldPos, normal) + localLight(worldPos, normal), 1)\n}\n",
        );
        assert!(
            pv.wgsl.contains("sky_visibility(") && pv.wgsl.contains("local_light(") && pv.wgsl.contains("sky_occlusion("),
            "the preview leaves an op out"
        );
        if let Err(d) = validate_module(&pv.wgsl) {
            panic!("the preview module is rejected: {}\n---\n{}", d.message, pv.wgsl);
        }
    }

    #[test]
    fn sdf_previews_cross_section() {
        let pv = preview_of(
            "shader s {\n  stage sdf\n  uniform bulge: float = 0.2\n  let d = sphere(worldPos, radius: 1)\n  output sdf = d - bulge\n}\n",
        );
        assert_eq!(pv.stage, Stage::Sdf);
        if let Err(d) = validate_module(&pv.wgsl) {
            panic!("sdf preview rejected: {}\n{}", d.message, pv.wgsl);
        }
        assert!(pv.wgsl.contains("pv_dist("));
    }
}
