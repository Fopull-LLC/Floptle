//! IR → WGSL. A checked shader becomes a **chunk** of WGSL that the
//! renderer concatenates onto its pass module (`raster.wgsl + field.wgsl` for
//! Fragment-stage shaders) — the same composition trick the engine already
//! uses for the shared field module. The chunk references pass symbols
//! (`VsOut`, `g`, `G`, `tex`, `samp`, `sun_shadow`, `sdf_ao`, `apply_fog`,
//! `map_d`, `point_diffuse`); [`TEST_PRELUDE`] documents that exact contract
//! and stands in for the real pass sources in headless validation/tests.
//!
//! naga (the same version wgpu 29 embeds) validates the assembled module
//! before any pipeline is built; errors map back to `.flsl` lines through the
//! chunk's line map.

use crate::ir::{self, Blend, Checked, ExprId, ExprKind, Input, ResolvedArg, ShaderIr, Span, Stage, Ty};
use crate::stdlib::{self, Emit, SigTy};

/// A transpile failure (op semantics the type checker can't see, caps, …).
#[derive(Clone, Debug)]
pub struct TranspileError {
    pub message: String,
    pub span: Span,
}

impl TranspileError {
    fn new(message: impl Into<String>, span: Span) -> Self {
        Self { message: message.into(), span }
    }
}

/// Hard caps (proposal §6.2): keeps the generated bind group comfortably under
/// every backend's per-stage limits.
pub const MAX_TEXTURE_SLOTS: usize = 8;

/// The most uniforms a shader with a param block of its own can expose: a
/// surface (its material's block), a screen pass and a UI face. A uniform is
/// one 16-byte lane, and the block is sized to the shader, so the cost is the
/// shader's own: at the cap, with every texture slot's tiling, the most array
/// elements and the water's swell, a block is 7,024 bytes, under half the
/// 16 KiB a uniform binding is guaranteed even in a browser (WebGL2's floor;
/// 64 KiB elsewhere). It was 32, which a surface with a few dozen knobs ran
/// into; a longer list of like values is a uniform array.
pub const MAX_UNIFORMS: usize = 128;

/// The most uniforms a sky or a distance-field shader can expose. Theirs
/// ride the raymarch pass's shared globals rather than a block of their own,
/// so they did not grow with [`MAX_UNIFORMS`].
pub const MAX_GLOBAL_UNIFORMS: usize = 32;

/// One uniform too many: the count, and the first that does not fit, at the
/// line that declares it rather than at the top of the file.
fn uniform_cap(ir: &ShaderIr, max: usize) -> Result<(), TranspileError> {
    let Some(first) = ir.uniforms.get(max) else { return Ok(()) };
    Err(TranspileError::new(
        format!(
            "a shader can expose at most {max} uniforms, and this one declares {}: `{}` is the first past the limit \
             (a list of like values fits in one uniform array, such as `uniform lights: vec4[8]`)",
            ir.uniforms.len(),
            first.name
        ),
        ir.decl_span(&first.name),
    ))
}

/// A fragment-stage shader compiled to a WGSL chunk, ready for the renderer.
#[derive(Clone, Debug)]
pub struct CompiledFragment {
    pub name: String,
    pub blend: Blend,
    /// The generated WGSL: param block (group(3)), texture slot bindings,
    /// `flsl_surface`, and the `fs_flsl` entry point. Concatenate as
    /// `raster.wgsl + field.wgsl + SUPPORT + chunk`.
    pub chunk: String,
    /// The shader's exposed uniforms, in param-block slot order (one vec4
    /// slot each — see [`param_block_size`]).
    pub uniforms: Vec<ir::Uniform>,
    /// Uniform arrays, in param-block order: after the uniforms and the
    /// texture slots' tiling lanes, one vec4 per element. A script fills them
    /// (`node:setShaderParam(name, { … })`); an array nobody filled is zeros.
    pub arrays: Vec<ir::UniformArray>,
    /// Texture slot names, in group(3) binding order (binding 1+2i / 2+2i).
    pub textures: Vec<String>,
    /// Each slot's default image path, aligned with [`Self::textures`] — what
    /// binds when the material leaves the slot empty (see
    /// [`ShaderIr::texture_defaults`](crate::ir::ShaderIr::texture_defaults)).
    pub texture_defaults: Vec<Option<String>>,
    /// Which slots are declared `data`, aligned with [`Self::textures`]:
    /// bound through a view that reads the bytes as stored, not as sRGB.
    pub texture_data: Vec<bool>,
    /// chunk line (0-based) → `.flsl` source span, for naga error mapping.
    pub line_map: Vec<(u32, Span)>,
    /// The shader declares `output offset`: the chunk carries the `vs_flsl`
    /// and `vs_flsl_skin` vertex entry points that move each vertex.
    pub displaced: bool,
    /// The shader reads the water's swell (`waterSwell`, `waterSwellNormal`):
    /// the byte offset in the param block of its [`SWELL_LANES`] `vec4`s,
    /// which the renderer's host fills from the water the surface is on
    /// (`floptle_core::swell::Swell::pack`). Zeros are no swell.
    pub swell_offset: Option<usize>,
}

/// `vec4`s in a param block's swell section: a header, two frames and two
/// lanes a wave. The layout is `floptle_core::swell::Swell::pack`'s.
pub const SWELL_LANES: usize = 39;

/// Does the shader read the water's swell?
fn reads_swell(ir: &ShaderIr) -> bool {
    ir.exprs.iter().any(|e| matches!(&e.kind, ExprKind::Call { op, .. } if op == "waterSwell" || op == "waterSwellNormal"))
}

/// A texture slot's tiling packed into its two param-block lanes (mirrors the
/// generated `t{i}a`/`t{i}b` fields): `a` = (count.xy, offset.xy),
/// `b` = (mode 0|1|2, rotation_radians, triplanar_scale, blend).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TilingPack {
    pub a: [f32; 4],
    pub b: [f32; 4],
}

/// vec4 lanes a fragment param block holds ahead of its swell: one per
/// uniform, two per texture slot's tiling, one per array element (never
/// zero, so an empty block still binds 16 bytes). A shader without arrays
/// lays its block out exactly as it did before there were any.
fn fragment_lanes(uniforms: usize, textures: usize, arrays: &[ir::UniformArray]) -> usize {
    (uniforms + 2 * textures + arrays.iter().map(|a| a.len as usize).sum::<usize>()).max(1)
}

impl CompiledFragment {
    /// Size in bytes of the group(3) params UBO: one vec4 slot per uniform,
    /// two per texture slot's tiling, one per array element, and the swell's
    /// lanes for a shader that reads it (never zero — an empty block still
    /// binds a 16-byte buffer).
    pub fn param_block_size(&self) -> u64 {
        let swell = if self.swell_offset.is_some() { SWELL_LANES } else { 0 };
        ((fragment_lanes(self.uniforms.len(), self.textures.len(), &self.arrays) + swell) * 16) as u64
    }

    /// Write the water's swell into packed param-block bytes: `lanes` is
    /// what `Swell::pack` gave, or all zeros for a surface on still water.
    /// Nothing to do for a shader that does not read one.
    pub fn write_swell(&self, params: &mut [u8], lanes: &[[f32; 4]; SWELL_LANES]) {
        let Some(at) = self.swell_offset else { return };
        for (i, lane) in lanes.iter().enumerate() {
            for (l, v) in lane.iter().enumerate() {
                let o = at + i * 16 + l * 4;
                if let Some(dst) = params.get_mut(o..o + 4) {
                    dst.copy_from_slice(&v.to_le_bytes());
                }
            }
        }
    }

    /// Pack this shader's uniform values (material overrides where given,
    /// declared defaults otherwise) + per-slot tiling into param-block bytes.
    /// Every array element is zero: see [`Self::pack_params_with`].
    pub fn pack_params(
        &self,
        overrides: &dyn Fn(&str) -> Option<[f32; 4]>,
        tiling: &dyn Fn(&str) -> Option<TilingPack>,
    ) -> Vec<u8> {
        self.pack_params_with(overrides, tiling, &|_| None)
    }

    /// [`Self::pack_params`], with the uniform arrays a script filled.
    /// `arrays(name)` is that array's elements in order; elements it does not
    /// reach are zero and elements past the declared length are dropped.
    pub fn pack_params_with<'a>(
        &self,
        overrides: &dyn Fn(&str) -> Option<[f32; 4]>,
        tiling: &dyn Fn(&str) -> Option<TilingPack>,
        arrays: &dyn Fn(&str) -> Option<&'a [[f32; 4]]>,
    ) -> Vec<u8> {
        let mut out = vec![0u8; self.param_block_size() as usize];
        let mut write = |slot: usize, v: [f32; 4]| {
            for (l, val) in v.iter().enumerate() {
                out[slot * 16 + l * 4..slot * 16 + l * 4 + 4]
                    .copy_from_slice(&val.to_le_bytes());
            }
        };
        for (i, u) in self.uniforms.iter().enumerate() {
            write(i, overrides(&u.name).unwrap_or(u.default));
        }
        for (i, name) in self.textures.iter().enumerate() {
            let t = tiling(name).unwrap_or_default();
            write(self.uniforms.len() + 2 * i, t.a);
            write(self.uniforms.len() + 2 * i + 1, t.b);
        }
        let mut base = self.uniforms.len() + 2 * self.textures.len();
        for a in &self.arrays {
            if let Some(vals) = arrays(&a.name) {
                for (i, v) in vals.iter().take(a.len as usize).enumerate() {
                    write(base + i, *v);
                }
            }
            base += a.len as usize;
        }
        out
    }

    /// Map a 0-based line inside the chunk to a `.flsl` span (naga errors).
    pub fn flsl_span_of_chunk_line(&self, line: u32) -> Option<Span> {
        self.line_map
            .iter()
            .rev()
            .find(|(l, _)| *l <= line)
            .map(|(_, s)| *s)
    }
}

/// Transpile a checked Fragment-stage shader into its WGSL chunk.
pub fn transpile_fragment(ir: &ShaderIr, ck: &Checked) -> Result<CompiledFragment, TranspileError> {
    if ir.stage != Some(Stage::Fragment) {
        return Err(TranspileError::new("not a fragment shader", Span::default()));
    }
    if ir.textures.len() > MAX_TEXTURE_SLOTS {
        return Err(TranspileError::new(
            format!("a shader can declare at most {MAX_TEXTURE_SLOTS} texture slots"),
            Span::default(),
        ));
    }
    uniform_cap(ir, MAX_UNIFORMS)?;

    let mut w = Writer::new(ir, ck, EmitCtx::Fragment);

    w.line(format!("// generated from shader `{}` — edit the .flsl, not this", ir.name), None);
    w.line("struct FlslParams {".into(), None);
    if ir.uniforms.is_empty() && ir.textures.is_empty() && ir.arrays.is_empty() {
        w.line("    _pad: vec4<f32>,".into(), None);
    }
    for (i, u) in ir.uniforms.iter().enumerate() {
        w.line(format!("    u{i}: vec4<f32>, // {}", u.name), None);
    }
    for (i, name) in ir.textures.iter().enumerate() {
        w.line(format!("    t{i}a: vec4<f32>, // {name} tiling: count.xy, offset.xy"), None);
        w.line(format!("    t{i}b: vec4<f32>, // {name} tiling: mode, rot, scale, blend"), None);
    }
    for (i, a) in ir.arrays.iter().enumerate() {
        w.line(format!("    a{i}: array<vec4<f32>, {}>, // {}", a.len, a.name), None);
    }
    let swell = reads_swell(ir);
    if swell {
        w.line(format!("    swell: array<vec4<f32>, {SWELL_LANES}>, // the water's waves"), None);
    }
    w.line("};".into(), None);
    w.line("@group(3) @binding(0) var<uniform> P: FlslParams;".into(), None);
    for (i, name) in ir.textures.iter().enumerate() {
        w.line(format!("@group(3) @binding({}) var flsl_tex{i}: texture_2d<f32>; // {name}", 1 + 2 * i), None);
        w.line(format!("@group(3) @binding({}) var flsl_samp{i}: sampler;", 2 + 2 * i), None);
    }
    w.line(String::new(), None);

    // The engine-lighting helper is per-chunk (it reads VsOut + the raster
    // globals `g`, which only exist in the raster module).
    w.raw(FRAGMENT_LIT_WGSL);
    if swell {
        w.raw(SWELL_WGSL);
    }

    w.line("fn flsl_surface(in: VsOut, front: bool) -> vec4<f32> {".into(), None);
    for (i, (name, root)) in ir.lets.iter().enumerate() {
        let expr = w.emit(*root)?;
        let ty = ck.ty(*root).wgsl();
        let span = ir.expr(*root).span;
        w.line(format!("    let l{i}_{name}: {ty} = {expr};"), Some(span));
    }
    let out = ir.outputs["color"];
    let expr = w.emit(out)?;
    let span = ir.expr(out).span;
    match ck.ty(out) {
        Ty::Vec4 => w.line(format!("    return {expr};"), Some(span)),
        _ => w.line(format!("    return vec4<f32>({expr}, 1.0);"), Some(span)),
    }
    w.line("}".into(), None);
    w.line(String::new(), None);

    // The entry point: scene fog + the node's own alpha compose outside the
    // authored surface, so every custom material stays scene-coherent.
    w.line("@fragment".into(), None);
    w.line("fn fs_flsl(in: VsOut, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {".into(), None);
    // The scene's debug view (`app.setDebugView`) draws this surface's faces
    // in place of its shader, as it does every other surface's.
    w.line("    if (surface_debug_on()) {".into(), None);
    w.line("        return surface_debug(in, front);".into(), None);
    w.line("    }".into(), None);
    w.line("    let c = flsl_surface(in, front);".into(), None);
    w.line("    let pix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));".into(), None);
    // The material's near fade cuts the same pixels here as in the depth
    // prepass, which draws a shader-wearing surface with the built-in one.
    w.line("    if (surface_fade_cut(in, pix)) {".into(), None);
    w.line("        discard;".into(), None);
    w.line("    }".into(), None);
    w.line("    return vec4<f32>(apply_fog(c.rgb, in.view_pos, pix), c.a * in.color.a);".into(), None);
    w.line("}".into(), None);

    let displaced = ir.outputs.contains_key("offset");
    if displaced {
        emit_offset(ir, ck, &mut w)?;
    }

    Ok(CompiledFragment {
        name: ir.name.clone(),
        blend: ir.blend,
        chunk: w.out,
        uniforms: ir.uniforms.clone(),
        arrays: ir.arrays.clone(),
        textures: ir.textures.clone(),
        texture_defaults: ir
            .textures
            .iter()
            .map(|t| ir.texture_defaults.get(t).cloned())
            .collect(),
        texture_data: ir.textures.iter().map(|t| ir.texture_data.contains(t)).collect(),
        line_map: w.line_map,
        displaced,
        swell_offset: swell.then(|| fragment_lanes(ir.uniforms.len(), ir.textures.len(), &ir.arrays) * 16),
    })
}

/// The water's swell, read from the param block's `swell` lanes: the same
/// sum `floptle_core::swell::Swell::offset` makes, wave for wave, so the
/// surface a shader draws is the one the solver floats things on.
///
/// `flsl_swell_at` works in the water's own frame; the three wrappers turn
/// its answer into the space the caller is in.
pub(crate) const SWELL_WGSL: &str = r#"struct FlslSwell {
    off: vec3<f32>,
    n: vec3<f32>,
    waves: u32,
}
fn flsl_swell_at(p: vec3<f32>) -> FlslSwell {
    var out: FlslSwell;
    let head = P.swell[0];
    out.waves = u32(head.x);
    out.off = vec3<f32>(0.0);
    out.n = vec3<f32>(0.0, 1.0, 0.0);
    if (out.waves == 0u) {
        return out;
    }
    // The vertex in the water's frame.
    let r0 = P.swell[1];
    let r1 = P.swell[2];
    let r2 = P.swell[3];
    let q = vec3<f32>(dot(r0.xyz, p) + r0.w, dot(r1.xyz, p) + r1.w, dot(r2.xyz, p) + r2.w);
    let round = head.y > 0.0;
    var up = vec3<f32>(0.0, 1.0, 0.0);
    if (round) {
        up = normalize(q);
    }
    var horiz = vec3<f32>(0.0);
    var height = 0.0;
    var jx = vec3<f32>(1.0, 0.0, 0.0);
    var jy = vec3<f32>(0.0, 1.0, 0.0);
    var jz = vec3<f32>(0.0, 0.0, 1.0);
    var slope = vec3<f32>(0.0);
    for (var i = 0u; i < out.waves; i++) {
        let a = P.swell[7u + 2u * i];
        let b = P.swell[8u + 2u * i];
        var along = dot(q, a.xyz);
        var way = a.xyz;
        var len = 1.0;
        if (round) {
            let c = clamp(dot(up, a.xyz), -1.0, 1.0);
            along = head.y * asin(c);
            way = a.xyz - up * c;
            len = sqrt(max(1.0 - c * c, 0.0));
        }
        let th = a.w * along + b.z;
        let sn = sin(th);
        let cs = cos(th);
        horiz += way * (b.y * cs);
        height += b.x * sn;
        if (len > 1e-6) {
            let squeeze = a.w * b.y * sn / len;
            jx -= way * (squeeze * way.x);
            jy -= way * (squeeze * way.y);
            jz -= way * (squeeze * way.z);
            slope += way * (a.w * b.x * cs / len);
        }
    }
    out.off = horiz + up * height;
    // Across the two ways the moved surface runs from the rest place.
    let zz = vec3<f32>(0.0, 0.0, 1.0) - up * up.z;
    var e2 = normalize(vec3<f32>(1.0, 0.0, 0.0) - up * up.x);
    if (dot(zz, zz) > 1e-6) {
        e2 = normalize(zz);
    }
    let e1 = normalize(cross(up, e2));
    let ta = jx * e1.x + jy * e1.y + jz * e1.z + up * dot(slope, e1);
    let tb = jx * e2.x + jy * e2.y + jz * e2.z + up * dot(slope, e2);
    var n = normalize(cross(ta, tb));
    if (dot(n, up) < 0.0) {
        n = -n;
    }
    out.n = n;
    return out;
}
// Back from the water's frame to the node's.
fn flsl_swell_to_node(v: vec3<f32>) -> vec3<f32> {
    return P.swell[1].xyz * v.x + P.swell[2].xyz * v.y + P.swell[3].xyz * v.z;
}
fn flsl_swell_offset(p: vec3<f32>) -> vec3<f32> {
    let s = flsl_swell_at(p);
    if (s.waves == 0u) {
        return vec3<f32>(0.0);
    }
    return flsl_swell_to_node(s.off);
}
// The normal in the node's space, for a vertex; `still` where there is no swell.
fn flsl_swell_normal_local(p: vec3<f32>, still: vec3<f32>) -> vec3<f32> {
    let s = flsl_swell_at(p);
    if (s.waves == 0u) {
        return still;
    }
    return flsl_swell_to_node(s.n);
}
// The normal in the space a pixel is lit in; `still` where there is no swell.
fn flsl_swell_normal(p: vec3<f32>, still: vec3<f32>) -> vec3<f32> {
    let s = flsl_swell_at(p);
    if (s.waves == 0u) {
        return still;
    }
    return vec3<f32>(dot(P.swell[4].xyz, s.n), dot(P.swell[5].xyz, s.n), dot(P.swell[6].xyz, s.n));
}
"#;

/// `output offset`: the vertex half of a surface shader.
///
/// The offset is in the node's own space at world scale (the space `objectPos`
/// is in), so `normal * 0.1` pushes a surface out a tenth of a unit however
/// the node is scaled. It is applied after skinning, and `objectPos` handed on
/// to the fragment stage is the position BEFORE the move, so a pattern stays
/// stuck to the surface while it heaves.
///
/// Only the `let`s the offset reads are emitted here: the rest may read
/// things a vertex does not have, which the checker allows for the fragment
/// half.
fn emit_offset(ir: &ShaderIr, ck: &Checked, w: &mut Writer) -> Result<(), TranspileError> {
    let root = ir.outputs["offset"];
    let mut needed = std::collections::BTreeSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        match &ir.expr(id).kind {
            ExprKind::Let(l) => {
                if needed.insert(*l) {
                    stack.push(ir.lets[*l].1);
                }
            }
            ExprKind::Call { args, .. } => stack.extend(args.iter().map(|a| a.value)),
            ExprKind::Binary(_, a, b) => stack.extend([*a, *b]),
            ExprKind::Neg(a) | ExprKind::Swizzle(a, _) | ExprKind::Index(_, a) => stack.push(*a),
            _ => {}
        }
    }
    let saved = w.ctx;
    w.ctx = EmitCtx::Vertex;
    w.line(String::new(), None);
    w.line("fn flsl_offset(in: VsIn, opos: vec3<f32>, onrm: vec3<f32>) -> vec3<f32> {".into(), None);
    for &i in &needed {
        let (name, root) = &ir.lets[i];
        let expr = w.emit(*root)?;
        let ty = ck.ty(*root).wgsl();
        w.line(format!("    let l{i}_{name}: {ty} = {expr};"), Some(ir.expr(*root).span));
    }
    let expr = w.emit(root)?;
    w.line(format!("    return {expr};"), Some(ir.expr(root).span));
    w.line("}".into(), None);
    w.ctx = saved;
    w.raw(DISPLACE_WGSL);
    Ok(())
}

/// The vertex entry points of a shader with `output offset`: one for plain
/// meshes and one for skinned ones, both ending in the raster's own `build_vs`
/// so a moved surface shades exactly like an unmoved one.
const DISPLACE_WGSL: &str = r#"
fn flsl_displace(in: VsIn, pos: vec3<f32>, nrm: vec3<f32>, tbase: u32, tsplat: f32) -> VsOut {
    let mscale = max(vec3<f32>(length(in.m0.xyz), length(in.m1.xyz), length(in.m2.xyz)), vec3<f32>(1e-6));
    let off = flsl_offset(in, pos * mscale, normalize(nrm));
    var o = build_vs(in, pos + off / mscale, nrm, tbase, tsplat);
    o.lpos = pos * mscale;
    return o;
}

@vertex
fn vs_flsl(in: VsIn) -> VsOut {
    return flsl_displace(in, in.pos, in.normal, u32(in.n0.w), in.n2.w);
}

@vertex
fn vs_flsl_skin(in: VsIn) -> VsOut {
    let s = skin_vertex(in);
    return flsl_displace(in, s.pos, s.normal, 0u, 0.0);
}
"#;

/// The engine-lighting helper included in every fragment chunk: the built-in
/// surface path (raster.wgsl `fs`) refactored over an authored albedo — sun +
/// marched shadows + AO + point lights + the node Material's specular/rim.
/// must stay in sync with `fs` in raster.wgsl.
pub(crate) const FRAGMENT_LIT_WGSL: &str = r#"fn flsl_lit(in: VsOut, front: bool, albedo: vec3<f32>) -> vec3<f32> {
    return flsl_lit_n(in, front, albedo, in.normal);
}
fn flsl_lit_n(in: VsOut, front: bool, albedo: vec3<f32>, normal: vec3<f32>) -> vec3<f32> {
    let n = facing_normal(normalize(normal), front);
    let v = normalize(-in.view_pos);
    let pix = vec2<u32>(u32(in.clip.x), u32(in.clip.y));
    var occ = 1.0;
    if (G.ao_params.x > 0.5) {
        occ = sdf_ao(in.view_pos, n);
    }
    let ambient = g.ambient.rgb * in.params.w;
    let shininess = max(in.params.x, 1.0);
    let kl = key_light(in.view_pos, n, v, shininess, pix);
    var lit = albedo * (ambient + kl.diffuse);
    lit += albedo * point_diffuse(in.view_pos, n);
    lit += in.specular.rgb * kl.spec * in.specular.a;
    let rim_f = pow(1.0 - max(dot(n, v), 0.0), 2.0) * in.params.y;
    lit += in.rim.rgb * rim_f;
    return lit * occ;
}
"#;

/// What the emitter's inputs/uniforms resolve to — the stage's data source.
#[derive(Clone, Copy)]
pub(crate) enum EmitCtx {
    /// Surface shaders: `in: VsOut` varyings + the group(3) param block.
    Fragment,
    /// Field shapes: `q` = shape-local position, uniforms ride the globals'
    /// `shape_uniforms` array at this scene slot.
    Sdf { slot: usize },
    /// Sky shaders: `dir` = the ray direction, uniforms ride the globals'
    /// `sky_uniforms` array (there is at most one sky shader in a scene).
    Sky,
    /// A sky shader inside a preview module: the tile's dome normal stands in
    /// for the ray direction, and uniforms read the preview's `P` param block
    /// (`sky_uniforms` doesn't exist there).
    SkyPreview,
    /// UI-element shaders: the UI pass's `VsOut` (uv across the element rect,
    /// its tint) + a group(2) param block; time rides `globals.viewport.w`.
    Ui,
    /// The vertex half of a surface shader (`output offset`): the vertex's
    /// object-space position and normal, its uv and colour, the raster
    /// globals' clock, and the same group(3) param block.
    Vertex,
    /// Full-screen post passes: the post chain's `VsOut` (screen uv), the frame
    /// and its depth on groups 0 and 1, and the shader's own knobs in a group(2)
    /// param block. Time rides the chain's own params (`p.e.w`).
    Post,
}

/// The preview transpiler's live-scalar registry: every literal number (and
/// color literal) in the shader gets a lane in a uniform array instead of
/// being baked into the WGSL, so dragging an inline value updates the preview
/// without a pipeline rebuild. Lane order is emission order (deterministic).
#[derive(Default)]
pub(crate) struct DynNums {
    /// (expr, lanes) in allocation order; a slot's base lane is the sum of
    /// the preceding slots' lanes.
    pub(crate) slots: Vec<(ExprId, u8)>,
    by_expr: std::collections::BTreeMap<u32, usize>,
    lanes: usize,
}

/// 64 vec4s — the `PV.nums` array in the preview prelude. Literals past the
/// cap fall back to baked constants (still correct, just not live-draggable).
pub(crate) const MAX_DYN_LANES: usize = 256;

impl DynNums {
    fn alloc(&mut self, id: ExprId, lanes: u8) -> Option<usize> {
        if let Some(&b) = self.by_expr.get(&id.0) {
            return Some(b);
        }
        if self.lanes + lanes as usize > MAX_DYN_LANES {
            return None;
        }
        let base = self.lanes;
        self.lanes += lanes as usize;
        self.by_expr.insert(id.0, base);
        self.slots.push((id, lanes));
        Some(base)
    }
}

/// Incremental chunk writer that records the line map.
pub(crate) struct Writer<'a> {
    pub(crate) ir: &'a ShaderIr,
    pub(crate) ck: &'a Checked,
    ctx: EmitCtx,
    pub(crate) out: String,
    lines: u32,
    line_map: Vec<(u32, Span)>,
    /// When set, literal numbers/colors emit as `pvn(lane)` reads (preview).
    pub(crate) dyn_nums: Option<std::cell::RefCell<DynNums>>,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(ir: &'a ShaderIr, ck: &'a Checked, ctx: EmitCtx) -> Self {
        Self { ir, ck, ctx, out: String::new(), lines: 0, line_map: Vec::new(), dyn_nums: None }
    }

    pub(crate) fn line(&mut self, s: String, span: Option<Span>) {
        if let Some(span) = span {
            self.line_map.push((self.lines, span));
        }
        self.out.push_str(&s);
        self.out.push('\n');
        self.lines += 1;
    }

    pub(crate) fn raw(&mut self, s: &str) {
        self.out.push_str(s);
        self.lines += s.matches('\n').count() as u32;
    }

    /// Allocate live-scalar lanes for `id` when in preview mode.
    fn dyn_lane(&self, id: ExprId, lanes: u8) -> Option<usize> {
        self.dyn_nums.as_ref().and_then(|d| d.borrow_mut().alloc(id, lanes))
    }

    /// Emit one expression as a WGSL expression string.
    pub(crate) fn emit(&self, id: ExprId) -> Result<String, TranspileError> {
        let e = self.ir.expr(id);
        Ok(match &e.kind {
            ExprKind::Num(n) => match self.dyn_lane(id, 1) {
                Some(b) => format!("pvn({b}u)"),
                None => wgsl_num(*n),
            },
            ExprKind::ColorLit(c) => match self.dyn_lane(id, 4) {
                Some(b) => format!(
                    "vec4<f32>(pvn({b}u), pvn({}u), pvn({}u), pvn({}u))",
                    b + 1,
                    b + 2,
                    b + 3
                ),
                None => format!(
                    "vec4<f32>({}, {}, {}, {})",
                    wgsl_num(c[0] as f64),
                    wgsl_num(c[1] as f64),
                    wgsl_num(c[2] as f64),
                    wgsl_num(c[3] as f64)
                ),
            },
            ExprKind::Str(_) | ExprKind::Texture(_) => {
                // Only reachable as resolved call params, which never emit here.
                return Err(TranspileError::new("internal: bare texture/string", e.span));
            }
            ExprKind::Input(i) => match (self.ctx, i) {
                (EmitCtx::Vertex, Input::ObjectPos) => "opos".into(),
                (EmitCtx::Vertex, Input::Normal) => "onrm".into(),
                (EmitCtx::Vertex, Input::Uv) => "in.uv".into(),
                (EmitCtx::Vertex, Input::Time) => "g.time.x".into(),
                (EmitCtx::Vertex, Input::InstanceColor) => "in.color".into(),
                (EmitCtx::Vertex, _) => {
                    return Err(TranspileError::new(
                        format!("`{}` is not known per vertex, so `output offset` cannot read it", i.name()),
                        e.span,
                    ));
                }
                (EmitCtx::Fragment, Input::Uv) => "in.uv".into(),
                (EmitCtx::Fragment, Input::Normal) => {
                    "facing_normal(normalize(in.normal), front)".into()
                }
                (EmitCtx::Fragment, Input::WorldPos) => "in.view_pos".into(),
                // Object-local position scaled to world units — surface-locked
                // (the same varying triplanar rides), so it doesn't swim under
                // the floating origin the way `worldPos`/`view_pos` does.
                (EmitCtx::Fragment, Input::ObjectPos) => "in.lpos".into(),
                (EmitCtx::Fragment, Input::ViewDir) => "normalize(-in.view_pos)".into(),
                (EmitCtx::Fragment, Input::LightDir) => "flsl_sun_dir(in.view_pos)".into(),
                (EmitCtx::Fragment, Input::LightColor) => "flsl_sun_color(in.view_pos)".into(),
                // The UI pass has no field globals `G`; time rides its own
                // globals' spare lane (see UiGlobals in floptle-render/ui.rs).
                (EmitCtx::Ui, Input::Time) => "globals.viewport.w".into(),
                (EmitCtx::Ui, Input::Uv) => "flsl_uv(in)".into(),
                (EmitCtx::Ui, Input::InstanceColor) => "in.color".into(),
                (EmitCtx::Ui, _) => {
                    return Err(TranspileError::new(
                        format!(
                            "`{}` is not available in ui shaders (use `uv`, `instanceColor`, `time`)",
                            i.name()
                        ),
                        e.span,
                    ));
                }
                // A post pass owns the whole screen: `uv` is 0..1 across the
                // frame, and time comes from the chain's params rather than the
                // field globals (the post module has no field).
                (EmitCtx::Post, Input::Uv) => "in.uv".into(),
                (EmitCtx::Post, Input::Time) => "p.e.w".into(),
                (EmitCtx::Post, _) => {
                    return Err(TranspileError::new(
                        format!(
                            "`{}` is not available in post shaders — a full-screen pass has no \
                             surface. Read the frame with sceneColor/sceneDepth/sceneNormal.",
                            i.name()
                        ),
                        e.span,
                    ));
                }
                (_, Input::Time) => "G.params.x".into(),
                (EmitCtx::Fragment, Input::InstanceColor) => "in.color".into(),
                (EmitCtx::Fragment, Input::VertexColor) => "in.vcolor".into(),
                // Sky shaders read the ray direction (`dir`, the fn's parameter).
                (EmitCtx::Sky, Input::SkyDir) => "dir".into(),
                // In a preview tile the dome normal is the stand-in ray.
                (EmitCtx::SkyPreview, Input::SkyDir) => "normalize(in.normal)".into(),
                (EmitCtx::Sky | EmitCtx::SkyPreview, _) => {
                    return Err(TranspileError::new(
                        format!("`{}` is not available in sky shaders (use `skyDir`, `time`)", i.name()),
                        e.span,
                    ));
                }
                // Sdf shaders author in shape-local space (the node's transform
                // is applied by shape_local; distances scale back after).
                (EmitCtx::Sdf { .. }, Input::WorldPos) => "q".into(),
                (EmitCtx::Sdf { .. }, _) => {
                    return Err(TranspileError::new(
                        format!("`{}` is not available in sdf shaders", i.name()),
                        e.span,
                    ));
                }
                (EmitCtx::Fragment, Input::SkyDir) => {
                    return Err(TranspileError::new("`skyDir` is only for sky shaders", e.span));
                }
            },
            ExprKind::Uniform(u) => {
                let access = match self.ir.uniforms[*u].ty {
                    Ty::Float => ".x",
                    Ty::Vec2 => ".xy",
                    Ty::Vec3 => ".xyz",
                    Ty::Vec4 => "",
                };
                match self.ctx {
                    // Previews bind knobs at `P` for sky too (no globals array there).
                    // Ui and Post shaders bind their own `P` param block at group(2).
                    EmitCtx::Fragment | EmitCtx::Vertex | EmitCtx::SkyPreview | EmitCtx::Ui | EmitCtx::Post => {
                        format!("P.u{u}{access}")
                    }
                    EmitCtx::Sdf { slot } => {
                        format!("G.shape_uniforms[{}u]{access}", slot * 16 + u)
                    }
                    // Sky uniforms ride the raymarch globals' dedicated `sky_uniforms` array.
                    EmitCtx::Sky => format!("G.sky_uniforms[{u}u]{access}"),
                }
            }
            ExprKind::Index(a, i) => {
                // The stages whose param block is the shader's own (`P`): a
                // surface, in both its stages, and a screen pass. A preview
                // binds its knobs at `P` too.
                if !matches!(self.ctx, EmitCtx::Post | EmitCtx::Fragment | EmitCtx::Vertex) {
                    return Err(TranspileError::new(
                        "uniform arrays are for surface and screen shaders (`stage fragment`, `stage post`)",
                        e.span,
                    ));
                }
                let arr = &self.ir.arrays[*a];
                let access = match arr.ty {
                    Ty::Float => ".x",
                    Ty::Vec2 => ".xy",
                    Ty::Vec3 => ".xyz",
                    Ty::Vec4 => "",
                };
                // Rounded down and held inside the array: an index a shader
                // worked out can be off the end, and reading past a uniform
                // block is a different answer on every backend.
                format!(
                    "P.a{a}[u32(clamp({}, 0.0, {}.0))]{access}",
                    self.emit(*i)?,
                    arr.len.saturating_sub(1)
                )
            }
            ExprKind::Let(l) => format!("l{l}_{}", self.ir.lets[*l].0),
            ExprKind::Binary(op, a, b) => {
                format!("({} {} {})", self.emit(*a)?, op.symbol(), self.emit(*b)?)
            }
            ExprKind::Neg(a) => format!("(-{})", self.emit(*a)?),
            ExprKind::Swizzle(a, sw) => format!("{}.{sw}", self.emit(*a)?),
            ExprKind::Call { .. } => self.emit_call(id)?,
        })
    }

    fn emit_call(&self, id: ExprId) -> Result<String, TranspileError> {
        let e = self.ir.expr(id);
        let call = &self.ck.calls[&id];
        let op = call.op;

        // Constructors: emit components verbatim (WGSL has the same overloads).
        if matches!(op.name, "vec2" | "vec3" | "vec4") {
            let parts = self.emit_plain_args(&call.args)?;
            return Ok(format!("{}<f32>({})", op.name, parts.join(", ")));
        }

        match op.emit {
            Emit::Fn(name) => {
                let parts = self.emit_sig_args(call, id)?;
                Ok(format!("{name}({})", parts.join(", ")))
            }
            Emit::FnByLanes(base) => {
                let lanes = call.generic.map(|t| t.lanes()).unwrap_or(2);
                let parts = self.emit_sig_args(call, id)?;
                Ok(format!("{base}{lanes}({})", parts.join(", ")))
            }
            Emit::Special => match op.name {
                "sample" => {
                    let ResolvedArg::Texture(slot) = call.args[0] else {
                        return Err(TranspileError::new("internal: sample slot", e.span));
                    };
                    let uv = self.emit_resolved(&call.args[1], Some(Ty::Vec2))?;
                    // A vertex has no derivatives, so `output offset` reads
                    // the largest level: a height map displacing a surface.
                    let f = if matches!(self.ctx, EmitCtx::Vertex) { "flsl_tiled_sample_level" } else { "flsl_tiled_sample" };
                    Ok(format!("{f}(flsl_tex{slot}, flsl_samp{slot}, {uv}, P.t{slot}a, P.t{slot}b)"))
                }
                "sampleTriplanar" => {
                    let ResolvedArg::Texture(slot) = call.args[0] else {
                        return Err(TranspileError::new("internal: sample slot", e.span));
                    };
                    let p = self.emit_resolved(&call.args[1], Some(Ty::Vec3))?;
                    let n = self.emit_resolved(&call.args[2], Some(Ty::Vec3))?;
                    Ok(format!(
                        "flsl_triplanar(flsl_tex{slot}, flsl_samp{slot}, {p}, {n}, P.t{slot}b.z, P.t{slot}b.w)"
                    ))
                }
                "baseTexture" => {
                    match &call.args[0] {
                        // Omitted → the element/node's own texture. In a material
                        // that's the raster helper (instance-driven tiling); in a
                        // UI shader it's the element's image at the rect UV.
                        ResolvedArg::Default(_) => match self.ctx {
                            EmitCtx::Ui => Ok("textureSample(tex, samp, flsl_uv(in))".to_string()),
                            _ => Ok("base_texel(in)".to_string()),
                        },
                        a => {
                            let uv = self.emit_resolved(a, Some(Ty::Vec2))?;
                            Ok(format!("textureSample(tex, samp, {uv})"))
                        }
                    }
                }
                "backdrop" => {
                    // Default → the scene directly behind this pixel; an arg is a
                    // screen-uv offset (refraction / distortion).
                    match &call.args[0] {
                        ResolvedArg::Default(_) => Ok(
                            "textureSample(flsl_backdrop, flsl_backdrop_samp, flsl_screen_uv(in))"
                                .to_string(),
                        ),
                        a => {
                            let off = self.emit_resolved(a, Some(Ty::Vec2))?;
                            Ok(format!(
                                "textureSample(flsl_backdrop, flsl_backdrop_samp, flsl_screen_uv(in) + {off})"
                            ))
                        }
                    }
                }
                // The screen ops. Each takes an optional uv defaulting to this
                // pixel's, so `sceneColor()` is the whole of a colour grade and
                // `sceneColor(uv + off)` is the whole of a warp.
                // On a surface: the scene captured behind it, at a screen uv
                // (this pixel's when omitted).
                "sceneColor" | "sceneDepth" if matches!(self.ctx, EmitCtx::Fragment) => {
                    let uv = match &call.args[0] {
                        ResolvedArg::Default(_) => "flsl_frag_uv_of(in.view_pos)".to_string(),
                        a => self.emit_resolved(a, Some(Ty::Vec2))?,
                    };
                    let f = if op.name == "sceneColor" { "flsl_frag_scene_color" } else { "flsl_frag_scene_depth" };
                    Ok(format!("{f}({uv})"))
                }
                "sceneColor" | "sceneDepth" | "sceneNormal" | "sceneRay" | "sceneSurfaceDepth" | "scenePosition"
                | "sceneDistance" => {
                    let uv = match &call.args[0] {
                        ResolvedArg::Default(_) => "in.uv".to_string(),
                        a => self.emit_resolved(a, Some(Ty::Vec2))?,
                    };
                    let f = match op.name {
                        "sceneColor" => "flsl_post_color",
                        "sceneDepth" => "flsl_post_depth",
                        "sceneSurfaceDepth" => "flsl_post_surface_depth",
                        "scenePosition" => "flsl_post_position",
                        "sceneDistance" => "flsl_post_distance",
                        "sceneRay" => "flsl_post_ray",
                        _ => "flsl_post_normal",
                    };
                    Ok(format!("{f}({uv})"))
                }
                "waterSwell" => {
                    let p = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    Ok(format!("flsl_swell_offset({p})"))
                }
                // A vertex has its normal in the node's space, a pixel in
                // the space it is lit in.
                "waterSwellNormal" => {
                    let p = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    Ok(match self.ctx {
                        EmitCtx::Vertex => format!("flsl_swell_normal_local({p}, onrm)"),
                        _ => format!("flsl_swell_normal({p}, in.normal)"),
                    })
                }
                "litSurface" => {
                    let albedo = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    match call.args.get(1) {
                        Some(n @ ResolvedArg::Expr(_)) => {
                            let n = self.emit_resolved(n, Some(Ty::Vec3))?;
                            Ok(format!("flsl_lit_n(in, front, {albedo}, {n})"))
                        }
                        _ => Ok(format!("flsl_lit(in, front, {albedo})")),
                    }
                }
                // The built-in Physical path on the shader's albedo, with the
                // Material's own normal and ORM maps (raster.wgsl `surface_pbr`).
                "litPbr" => {
                    let albedo = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    let n = match call.args.get(1) {
                        Some(n @ ResolvedArg::Expr(_)) => self.emit_resolved(n, Some(Ty::Vec3))?,
                        _ => "in.normal".to_string(),
                    };
                    Ok(format!("surface_pbr(in, front, {albedo}, {n})"))
                }
                "sunShadow" => {
                    let p = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    let n = self.emit_resolved(&call.args[1], Some(Ty::Vec3))?;
                    Ok(format!(
                        "sun_shadow({p}, {n}, vec2<u32>(u32(in.clip.x), u32(in.clip.y)))"
                    ))
                }
                // The lit path's own two functions (field.wgsl `sky_visibility`,
                // raster.wgsl `flsl_local_light`), so neither can drift from it.
                "skyVisibility" => {
                    let p = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    let n = match call.args.get(1) {
                        Some(n @ ResolvedArg::Expr(_)) => format!("normalize({})", self.emit_resolved(n, Some(Ty::Vec3))?),
                        _ => "facing_normal(normalize(in.normal), front)".to_string(),
                    };
                    Ok(format!("sky_visibility({p}, {n}, g.ambient.rgb)"))
                }
                // field.wgsl `sky_occlusion`: the sun-shadow march aimed at the sky.
                "skyOcclusion" => {
                    let p = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    let n = self.emit_resolved(&call.args[1], Some(Ty::Vec3))?;
                    let reach = self.emit_resolved(&call.args[2], Some(Ty::Float))?;
                    Ok(format!("sky_occlusion({p}, normalize({n}), {reach})"))
                }
                // Lamps on a lit surface are darkened by the scene's ambient
                // occlusion too (`fs` multiplies everything it lit by it), so
                // the op carries the same factor (raster.wgsl `flsl_local_light`).
                "localLight" => {
                    let p = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    let n = self.emit_resolved(&call.args[1], Some(Ty::Vec3))?;
                    Ok(format!("flsl_local_light({p}, normalize({n}), vec2<u32>(u32(in.clip.x), u32(in.clip.y)))"))
                }
                "applyFog" => {
                    let c = self.emit_resolved(&call.args[0], Some(Ty::Vec3))?;
                    let p = self.emit_resolved(&call.args[1], Some(Ty::Vec3))?;
                    Ok(format!(
                        "apply_fog({c}, {p}, vec2<u32>(u32(in.clip.x), u32(in.clip.y)))"
                    ))
                }
                "palette" => {
                    let t = self.emit_resolved(&call.args[0], Some(Ty::Float))?;
                    let ResolvedArg::Str(name) = &call.args[1] else {
                        return Err(TranspileError::new("internal: palette name", e.span));
                    };
                    let co = stdlib::palette_coeffs(name).ok_or_else(|| {
                        TranspileError::new(
                            format!(
                                "unknown palette \"{name}\" (try {})",
                                stdlib::PALETTE_NAMES.join(", ")
                            ),
                            e.span,
                        )
                    })?;
                    let v = |c: [f32; 3]| {
                        format!(
                            "vec3<f32>({}, {}, {})",
                            wgsl_num(c[0] as f64),
                            wgsl_num(c[1] as f64),
                            wgsl_num(c[2] as f64)
                        )
                    };
                    Ok(format!(
                        "flsl_palette({t}, {}, {}, {}, {})",
                        v(co[0]),
                        v(co[1]),
                        v(co[2]),
                        v(co[3])
                    ))
                }
                other => Err(TranspileError::new(format!("internal: special op `{other}`"), e.span)),
            },
        }
    }

    /// Emit constructor args (no signature — shapes checked structurally).
    fn emit_plain_args(&self, args: &[ResolvedArg]) -> Result<Vec<String>, TranspileError> {
        args.iter().map(|a| self.emit_resolved(a, None)).collect()
    }

    /// Emit an op's slot-ordered args, splatting scalars into vector slots
    /// where WGSL's builtins demand matching shapes (clamp/pow/min/…).
    fn emit_sig_args(
        &self,
        call: &ir::ResolvedCall,
        _id: ExprId,
    ) -> Result<Vec<String>, TranspileError> {
        let mut out = Vec::with_capacity(call.args.len());
        for (sig, arg) in call.op.inputs.iter().zip(&call.args) {
            let want = match sig.ty {
                SigTy::Exact(t) => Some(t),
                SigTy::Generic => call.generic,
                SigTy::GenericVec => call.generic,
                SigTy::Texture | SigTy::Str => None,
            };
            // Generic scalar-flexible slots: `mix`'s t and fbm's octaves stay
            // scalar in WGSL, so only splat where the actual overload needs it.
            let want = if scalar_ok(call.op.name, sig.name) { None } else { want };
            out.push(self.emit_resolved(arg, want)?);
        }
        Ok(out)
    }

    /// Emit a resolved arg, widening a scalar to `want` when needed.
    fn emit_resolved(&self, arg: &ResolvedArg, want: Option<Ty>) -> Result<String, TranspileError> {
        match arg {
            ResolvedArg::Default(d) => Ok(wgsl_num(*d)),
            ResolvedArg::Str(_) | ResolvedArg::Texture(_) => {
                Err(TranspileError::new("internal: const param as value", Span::default()))
            }
            ResolvedArg::Expr(id) => {
                let s = self.emit(*id)?;
                let actual = self.ck.ty(*id);
                match want {
                    Some(w) if w != Ty::Float && actual == Ty::Float => {
                        Ok(format!("{}({s})", w.wgsl()))
                    }
                    _ => Ok(s),
                }
            }
        }
    }
}

/// WGSL builtin slots where a scalar is a legal overload alongside vectors —
/// don't splat these (everything else same-shapes its args).
fn scalar_ok(op: &str, slot: &str) -> bool {
    matches!(
        (op, slot),
        ("mix", "t")
            | ("fbm", "octaves")
            | ("fbm", "lacunarity")
            | ("fbm", "gain")
            | ("domainWarp", "scale")
            | ("domainWarp", "time")
            | ("domainWarp", "strength")
            | ("smoothMin", "k")
            | ("sphere", "radius")
            | ("box", "rounding")
            | ("torus", "major")
            | ("torus", "minor")
            | ("plane", "offset")
            | ("twist", "amount")
            | ("posterize", "steps")
            | ("hueShift", "shift")
            | ("gamma", "g")
            | ("contrast", "amount")
    )
}

/// A number as a WGSL f32 literal (`5` → `5.0`).
fn wgsl_num(n: f64) -> String {
    let s = format!("{n:?}");
    if s.contains('.') || s.contains('e') || s.contains("inf") || s.contains("NaN") {
        s
    } else {
        format!("{s}.0")
    }
}

/// An SDF-stage shader compiled for one scene slot (0..4): a distance function
/// for the shared field module and a color function for the raymarch surface
/// pass. The node's transform/scale/bounding radius and the shader's uniform
/// values ride the raymarch globals (`shape_pos/rot/aux/uniforms` arrays), so
/// param edits are uniform writes — the code only changes when the shader or
/// its slot does.
#[derive(Clone, Debug)]
pub struct CompiledSdf {
    pub name: String,
    pub uniforms: Vec<ir::Uniform>,
    /// `fn flsl_shape{slot}_d(p: vec3<f32>) -> f32` — world-space distance,
    /// bounding-sphere early-out included. For field.wgsl's custom block.
    pub dist_fn: String,
    /// `fn flsl_shape{slot}_col(p: vec3<f32>) -> vec3<f32>` — the surface
    /// albedo (the shader's `output color`, or a neutral default). For
    /// raymarch.wgsl's custom block.
    pub col_fn: String,
}

/// Transpile a checked SDF-stage shader for scene slot `slot`.
pub fn transpile_sdf(ir: &ShaderIr, ck: &Checked, slot: usize) -> Result<CompiledSdf, TranspileError> {
    if ir.stage != Some(Stage::Sdf) {
        return Err(TranspileError::new("not an sdf shader", Span::default()));
    }
    if !ir.textures.is_empty() {
        return Err(TranspileError::new(
            "sdf shaders can't declare texture slots (distance is pure math)",
            Span::default(),
        ));
    }
    uniform_cap(ir, MAX_GLOBAL_UNIFORMS)?;

    let mut w = Writer::new(ir, ck, EmitCtx::Sdf { slot });
    let lets = |w: &mut Writer| -> Result<(), TranspileError> {
        for (i, (name, root)) in ir.lets.iter().enumerate() {
            let expr = w.emit(*root)?;
            let ty = ck.ty(*root).wgsl();
            w.line(format!("    let l{i}_{name}: {ty} = {expr};"), Some(ir.expr(*root).span));
        }
        Ok(())
    };

    w.line(format!("fn flsl_shape{slot}_d(p: vec3<f32>) -> f32 {{"), None);
    // The bounding sphere both skips distant evaluation and is a valid
    // conservative distance for the march (a lower bound of the true field).
    w.line(format!(
        "    let bound = length(p - G.shape_pos[{slot}].xyz) - G.shape_aux[{slot}].x;"
    ), None);
    w.line("    if (bound > 0.5) { return bound; }".into(), None);
    w.line(format!("    let q = shape_local({slot}u, p);"), None);
    lets(&mut w)?;
    let sdf = ir.outputs["sdf"];
    let expr = w.emit(sdf)?;
    // Distances were authored in shape-local units — scale back to world.
    w.line(
        format!("    return ({expr}) * max(G.shape_pos[{slot}].w, 1e-6);"),
        Some(ir.expr(sdf).span),
    );
    w.line("}".into(), None);
    let dist_fn = std::mem::take(&mut w.out);

    w.line(format!("fn flsl_shape{slot}_col(p: vec3<f32>) -> vec3<f32> {{"), None);
    w.line(format!("    let q = shape_local({slot}u, p);"), None);
    lets(&mut w)?;
    match ir.outputs.get("color") {
        Some(&col) => {
            let expr = w.emit(col)?;
            w.line(format!("    return {expr};"), Some(ir.expr(col).span));
        }
        None => w.line("    return vec3<f32>(0.85, 0.85, 0.85);".into(), None),
    }
    w.line("}".into(), None);
    let col_fn = w.out;

    Ok(CompiledSdf { name: ir.name.clone(), uniforms: ir.uniforms.clone(), dist_fn, col_fn })
}

/// A compiled Sky-stage shader: `fn flsl_sky(dir, t) -> vec3` spliced into the raymarch's
/// `sky_color`. Its uniforms ride the raymarch globals' `sky_uniforms` array.
#[derive(Clone, Debug)]
pub struct CompiledSky {
    pub name: String,
    pub uniforms: Vec<ir::Uniform>,
    /// `fn flsl_sky(dir: vec3<f32>, t: f32) -> vec3<f32>` — the environment color.
    pub sky_fn: String,
}

/// Transpile a checked Sky-stage shader.
pub fn transpile_sky(ir: &ShaderIr, ck: &Checked) -> Result<CompiledSky, TranspileError> {
    if ir.stage != Some(Stage::Sky) {
        return Err(TranspileError::new("not a sky shader", Span::default()));
    }
    if !ir.textures.is_empty() {
        return Err(TranspileError::new(
            "sky shaders can't declare texture slots yet (procedural only)",
            Span::default(),
        ));
    }
    uniform_cap(ir, MAX_GLOBAL_UNIFORMS)?;
    let mut w = Writer::new(ir, ck, EmitCtx::Sky);
    w.line("fn flsl_sky(dir: vec3<f32>, t: f32) -> vec3<f32> {".into(), None);
    for (i, (name, root)) in ir.lets.iter().enumerate() {
        let expr = w.emit(*root)?;
        let ty = ck.ty(*root).wgsl();
        w.line(format!("    let l{i}_{name}: {ty} = {expr};"), Some(ir.expr(*root).span));
    }
    let out = ir.outputs["color"];
    let expr = w.emit(out)?;
    let span = ir.expr(out).span;
    match ck.ty(out) {
        Ty::Vec4 => w.line(format!("    return ({expr}).rgb;"), Some(span)),
        _ => w.line(format!("    return {expr};"), Some(span)),
    }
    w.line("}".into(), None);
    Ok(CompiledSky { name: ir.name.clone(), uniforms: ir.uniforms.clone(), sky_fn: w.out })
}

/// A compiled UI-stage shader: a `fs_flsl_ui` entry point over the UI pass's
/// `VsOut` + a group(2) params UBO. Concatenate as `ui.wgsl + SUPPORT + chunk`.
#[derive(Clone, Debug)]
pub struct CompiledUi {
    pub name: String,
    pub chunk: String,
    /// Exposed uniforms in param-block slot order (one vec4 each).
    pub uniforms: Vec<ir::Uniform>,
    /// chunk line (0-based) → `.flsl` source span, for naga error mapping.
    pub line_map: Vec<(u32, Span)>,
}

impl CompiledUi {
    /// Size in bytes of the group(2) params UBO (never zero).
    pub fn param_block_size(&self) -> u64 {
        (self.uniforms.len().max(1) * 16) as u64
    }

    /// Pack uniform values (overrides where given, defaults otherwise).
    pub fn pack_params(&self, overrides: &dyn Fn(&str) -> Option<[f32; 4]>) -> Vec<u8> {
        let mut out = vec![0u8; self.param_block_size() as usize];
        for (i, u) in self.uniforms.iter().enumerate() {
            let v = overrides(&u.name).unwrap_or(u.default);
            for (l, val) in v.iter().enumerate() {
                out[i * 16 + l * 4..i * 16 + l * 4 + 4].copy_from_slice(&val.to_le_bytes());
            }
        }
        out
    }

    /// Map a 0-based chunk line to a `.flsl` span (naga errors).
    pub fn flsl_span_of_chunk_line(&self, line: u32) -> Option<Span> {
        self.line_map.iter().rev().find(|(l, _)| *l <= line).map(|(_, s)| *s)
    }
}

/// Transpile a checked UI-stage shader into its WGSL chunk.
pub fn transpile_ui(ir: &ShaderIr, ck: &Checked) -> Result<CompiledUi, TranspileError> {
    if ir.stage != Some(Stage::Ui) {
        return Err(TranspileError::new("not a ui shader", Span::default()));
    }
    if !ir.textures.is_empty() {
        return Err(TranspileError::new(
            "ui shaders can't declare texture slots yet (procedural only)",
            Span::default(),
        ));
    }
    uniform_cap(ir, MAX_UNIFORMS)?;

    let mut w = Writer::new(ir, ck, EmitCtx::Ui);
    w.line(format!("// generated from shader `{}` — edit the .flsl, not this", ir.name), None);
    w.line("struct FlslUiParams {".into(), None);
    if ir.uniforms.is_empty() {
        w.line("    _pad: vec4<f32>,".into(), None);
    }
    for (i, u) in ir.uniforms.iter().enumerate() {
        w.line(format!("    u{i}: vec4<f32>, // {}", u.name), None);
    }
    w.line("};".into(), None);
    w.line("@group(2) @binding(0) var<uniform> P: FlslUiParams;".into(), None);
    // The backdrop: the (blurred) composited scene behind this UI layer, always
    // bound at group(3) (a 1×1 clear texture when no capture is active) so every
    // UI pipeline shares one layout. `backdrop()` reads it for frosted glass.
    w.line("@group(3) @binding(0) var flsl_backdrop: texture_2d<f32>;".into(), None);
    w.line("@group(3) @binding(1) var flsl_backdrop_samp: sampler;".into(), None);
    w.line(String::new(), None);
    // `uv` spans 0..1 across the element's rect, derived from the rect geometry
    // (the instance's uv_rect belongs to image atlas coords, not the shader).
    w.line("fn flsl_uv(in: VsOut) -> vec2<f32> {".into(), None);
    w.line("    return in.local / max(in.half_size, vec2<f32>(0.0001)) * 0.5 + vec2<f32>(0.5);".into(), None);
    w.line("}".into(), None);
    // Screen UV of this pixel (0..1 across the window) — the backdrop is a
    // full-screen capture, so this samples the scene directly behind the pixel.
    w.line("fn flsl_screen_uv(in: VsOut) -> vec2<f32> {".into(), None);
    w.line("    return in.px / max(globals.viewport.xy, vec2<f32>(1.0));".into(), None);
    w.line("}".into(), None);

    w.line("fn flsl_ui_surface(in: VsOut) -> vec4<f32> {".into(), None);
    for (i, (name, root)) in ir.lets.iter().enumerate() {
        let expr = w.emit(*root)?;
        let ty = ck.ty(*root).wgsl();
        w.line(format!("    let l{i}_{name}: {ty} = {expr};"), Some(ir.expr(*root).span));
    }
    let out = ir.outputs["color"];
    let expr = w.emit(out)?;
    let span = ir.expr(out).span;
    match ck.ty(out) {
        Ty::Vec4 => w.line(format!("    return {expr};"), Some(span)),
        _ => w.line(format!("    return vec4<f32>({expr}, 1.0);"), Some(span)),
    }
    w.line("}".into(), None);
    w.line(String::new(), None);

    // Entry point: the authored color × the element's opacity, still honoring
    // the layer's UI mask clip exactly like the built-in fs_main.
    w.line("@fragment".into(), None);
    w.line("fn fs_flsl_ui(in: VsOut) -> @location(0) vec4<f32> {".into(), None);
    w.line("    var cmask = 1.0;".into(), None);
    w.line("    if in.clip.z > 0.0 {".into(), None);
    w.line("        let chalf = in.clip.zw * 0.5;".into(), None);
    w.line("        let ccenter = in.clip.xy + chalf;".into(), None);
    w.line("        let cr = min(in.params.w, min(chalf.x, chalf.y));".into(), None);
    w.line("        let cd = sd_round_rect(in.px - ccenter, chalf, cr);".into(), None);
    w.line("        cmask = clamp(0.5 - cd, 0.0, 1.0) * clip_fade(in.px, in.clip, in.fade);".into(), None);
    w.line("    }".into(), None);
    // Clip the shader to the element's own rounded rect too, so effects (gloss,
    // gradient, glow) never spill past a rounded panel's corners. `params.x` is the
    // element's corner radius in px (the draw list forwards the shape's radius to
    // the shader quad); radius 0 = a plain rectangle, unchanged.
    w.line("    let er = min(in.params.x, min(in.half_size.x, in.half_size.y));".into(), None);
    w.line("    let ed = sd_round_rect(in.local, in.half_size, er);".into(), None);
    w.line("    let shapemask = clamp(0.5 - ed, 0.0, 1.0);".into(), None);
    w.line("    let c = flsl_ui_surface(in);".into(), None);
    w.line("    return vec4<f32>(c.rgb, c.a * in.color.a * cmask * shapemask);".into(), None);
    w.line("}".into(), None);

    Ok(CompiledUi {
        name: ir.name.clone(),
        chunk: w.out,
        uniforms: ir.uniforms.clone(),
        line_map: w.line_map,
    })
}

/// A compiled Post-stage shader: a `fs_flsl_post` entry point over the post
/// chain's full-screen `VsOut` + a group(2) params UBO and the shader's
/// texture slots. Concatenate as `POST_PRELUDE + POST_FIELD_SHIM + SUPPORT +
/// chunk`.
#[derive(Clone, Debug)]
pub struct CompiledPost {
    pub name: String,
    pub chunk: String,
    /// Exposed uniforms in param-block slot order (one vec4 each).
    pub uniforms: Vec<ir::Uniform>,
    /// Texture slot names, in group(2) binding order (binding 1+2i / 2+2i).
    pub textures: Vec<String>,
    /// Each slot's default image path, aligned with [`Self::textures`]: what
    /// binds when the scene's pass leaves the slot alone.
    pub texture_defaults: Vec<Option<String>>,
    /// Which slots are declared `data`, aligned with [`Self::textures`].
    pub texture_data: Vec<bool>,
    /// Uniform arrays, in param-block order: after the uniforms and the
    /// texture slots' tiling lanes, one vec4 per element.
    pub arrays: Vec<ir::UniformArray>,
    /// chunk line (0-based) → `.flsl` source span, for naga error mapping.
    pub line_map: Vec<(u32, Span)>,
}

/// The tiling a screen pass samples its slots with: the image as it is, and a
/// triplanar projection one world unit a tile. (A screen pass has no Material
/// whose slots could say otherwise; scale the coordinate in the shader.)
const POST_TILING: TilingPack = TilingPack { a: [1.0, 1.0, 0.0, 0.0], b: [0.0, 0.0, 1.0, 4.0] };

impl CompiledPost {
    /// vec4 lanes ahead of the arrays: the uniforms and two per texture slot.
    fn array_base(&self) -> usize {
        self.uniforms.len() + 2 * self.textures.len()
    }

    /// Size in bytes of the group(2) params UBO (never zero — an empty block
    /// still binds 16 bytes).
    pub fn param_block_size(&self) -> u64 {
        let lanes = self.array_base() + self.arrays.iter().map(|a| a.len as usize).sum::<usize>();
        (lanes.max(1) * 16) as u64
    }

    /// Pack uniform values (overrides where given, declared defaults otherwise).
    /// Every array element is zero: see [`Self::pack_params_with`].
    pub fn pack_params(&self, overrides: &dyn Fn(&str) -> Option<[f32; 4]>) -> Vec<u8> {
        self.pack_params_with(overrides, &|_| None)
    }

    /// [`Self::pack_params`], with the uniform arrays a script filled.
    /// `arrays(name)` is that array's elements in order; elements it does not
    /// reach are zero and elements past the declared length are dropped.
    pub fn pack_params_with<'a>(
        &self,
        overrides: &dyn Fn(&str) -> Option<[f32; 4]>,
        arrays: &dyn Fn(&str) -> Option<&'a [[f32; 4]]>,
    ) -> Vec<u8> {
        let mut out = vec![0u8; self.param_block_size() as usize];
        let mut write = |slot: usize, v: [f32; 4]| {
            for (l, val) in v.iter().enumerate() {
                out[slot * 16 + l * 4..slot * 16 + l * 4 + 4].copy_from_slice(&val.to_le_bytes());
            }
        };
        for (i, u) in self.uniforms.iter().enumerate() {
            write(i, overrides(&u.name).unwrap_or(u.default));
        }
        for i in 0..self.textures.len() {
            write(self.uniforms.len() + 2 * i, POST_TILING.a);
            write(self.uniforms.len() + 2 * i + 1, POST_TILING.b);
        }
        let mut base = self.array_base();
        for a in &self.arrays {
            if let Some(vals) = arrays(&a.name) {
                for (i, v) in vals.iter().take(a.len as usize).enumerate() {
                    write(base + i, *v);
                }
            }
            base += a.len as usize;
        }
        out
    }

    /// Map a 0-based chunk line to a `.flsl` span (naga errors).
    pub fn flsl_span_of_chunk_line(&self, line: u32) -> Option<Span> {
        self.line_map.iter().rev().find(|(l, _)| *l <= line).map(|(_, s)| *s)
    }
}

/// Transpile a checked Post-stage shader into its WGSL chunk.
pub fn transpile_post(ir: &ShaderIr, ck: &Checked) -> Result<CompiledPost, TranspileError> {
    if ir.stage != Some(Stage::Post) {
        return Err(TranspileError::new("not a post shader", Span::default()));
    }
    if ir.textures.len() > MAX_TEXTURE_SLOTS {
        return Err(TranspileError::new(
            format!("a shader can declare at most {MAX_TEXTURE_SLOTS} texture slots"),
            Span::default(),
        ));
    }
    uniform_cap(ir, MAX_UNIFORMS)?;

    let mut w = Writer::new(ir, ck, EmitCtx::Post);
    w.line(format!("// generated from shader `{}` — edit the .flsl, not this", ir.name), None);
    w.line("struct FlslPostParams {".into(), None);
    if ir.uniforms.is_empty() && ir.textures.is_empty() && ir.arrays.is_empty() {
        w.line("    _pad: vec4<f32>,".into(), None);
    }
    for (i, u) in ir.uniforms.iter().enumerate() {
        w.line(format!("    u{i}: vec4<f32>, // {}", u.name), None);
    }
    for (i, name) in ir.textures.iter().enumerate() {
        w.line(format!("    t{i}a: vec4<f32>, // {name} tiling: count.xy, offset.xy"), None);
        w.line(format!("    t{i}b: vec4<f32>, // {name} tiling: mode, rot, scale, blend"), None);
    }
    for (i, a) in ir.arrays.iter().enumerate() {
        w.line(format!("    a{i}: array<vec4<f32>, {}>, // {}", a.len, a.name), None);
    }
    w.line("};".into(), None);
    w.line("@group(2) @binding(0) var<uniform> P: FlslPostParams;".into(), None);
    // One sampler a slot, never one shared between them: the OpenGL backend
    // pairs each texture with a single sampler.
    for (i, name) in ir.textures.iter().enumerate() {
        w.line(format!("@group(2) @binding({}) var flsl_tex{i}: texture_2d<f32>; // {name}", 1 + 2 * i), None);
        w.line(format!("@group(2) @binding({}) var flsl_samp{i}: sampler;", 2 + 2 * i), None);
    }
    w.line(String::new(), None);

    w.line("fn flsl_post_surface(in: VsOut) -> vec4<f32> {".into(), None);
    for (i, (name, root)) in ir.lets.iter().enumerate() {
        let expr = w.emit(*root)?;
        let ty = ck.ty(*root).wgsl();
        w.line(format!("    let l{i}_{name}: {ty} = {expr};"), Some(ir.expr(*root).span));
    }
    let out = ir.outputs["color"];
    let expr = w.emit(out)?;
    let span = ir.expr(out).span;
    match ck.ty(out) {
        Ty::Vec4 => w.line(format!("    return {expr};"), Some(span)),
        _ => w.line(format!("    return vec4<f32>({expr}, 1.0);"), Some(span)),
    }
    w.line("}".into(), None);
    w.line(String::new(), None);

    // The entry point. Alpha is forced to 1: a post pass replaces the pixel (it
    // writes into the chain's next scratch target, not over the old one), so a
    // shader that forgot about alpha would otherwise hand the rest of the chain
    // a transparent frame and every later pass would read it as black.
    w.line("@fragment".into(), None);
    w.line("fn fs_flsl_post(in: VsOut) -> @location(0) vec4<f32> {".into(), None);
    w.line("    let c = flsl_post_surface(in);".into(), None);
    w.line("    return vec4<f32>(c.rgb, 1.0);".into(), None);
    w.line("}".into(), None);

    Ok(CompiledPost {
        name: ir.name.clone(),
        chunk: w.out,
        uniforms: ir.uniforms.clone(),
        textures: ir.textures.clone(),
        texture_defaults: ir.textures.iter().map(|t| ir.texture_defaults.get(t).cloned()).collect(),
        texture_data: ir.textures.iter().map(|t| ir.texture_data.contains(t)).collect(),
        arrays: ir.arrays.clone(),
        line_map: w.line_map,
    })
}

/// The post pass's module preamble — bind groups, the full-screen vertex stage,
/// and the `sceneColor`/`sceneDepth`/`sceneNormal`/`screenTexel` helpers.
///
/// This is the real source, not a mirror: `PostStack` builds every custom post
/// pipeline from `POST_PRELUDE + POST_FIELD_SHIM + SUPPORT + chunk` and the
/// editor validates against the same text, so there is no second copy to drift.
/// (`TEST_PRELUDE` and `UI_TEST_PRELUDE` are mirrors only because the raster and
/// UI passes have a real module of their own that a chunk splices onto.)
pub const POST_PRELUDE: &str = include_str!("post_prelude.wgsl");

/// Field-symbol stand-ins the post module must append before the shared stdlib
/// Support, for the same reason the UI pass needs [`UI_FIELD_SHIM`]: the
/// support's engine-hook wrapper reads `G.ao_params`/`sdf_ao`, and a full-screen
/// pass has no field bound. The hooks read as "off".
pub const POST_FIELD_SHIM: &str = r#"
struct PostFieldShim {
    params: vec4<f32>,
    ao_params: vec4<f32>,
};
var<private> G: PostFieldShim;
fn sdf_ao(p: vec3<f32>, n: vec3<f32>) -> f32 { return 1.0; }
"#;

/// A naga diagnostic mapped back toward the `.flsl` source.
#[derive(Clone, Debug)]
pub struct WgslDiag {
    pub message: String,
    /// 0-based line within the chunk (None = the error is in the prelude or
    /// support — an engine bug, not the artist's).
    pub chunk_line: Option<u32>,
}

/// Assemble `prelude + SUPPORT + chunk` and validate with naga (parse +
/// full validation) — the same naga wgpu embeds, so passing here means the
/// pipeline build will accept it. The renderer calls this with its real pass
/// sources as `prelude`; tests use [`TEST_PRELUDE`].
pub fn validate(prelude: &str, chunk: &str) -> Result<(), WgslDiag> {
    let support = stdlib::SUPPORT_WGSL;
    let src = format!("{prelude}\n{support}\n{chunk}");
    let chunk_first_line =
        (prelude.matches('\n').count() + 1 + support.matches('\n').count() + 1 + 1) as u32;
    let to_chunk = |line1: u32| line1.checked_sub(chunk_first_line);

    let module = match naga::front::wgsl::parse_str(&src) {
        Ok(m) => m,
        Err(e) => {
            let line = e.location(&src).map(|l| l.line_number);
            return Err(WgslDiag {
                message: e.message().to_string(),
                chunk_line: line.and_then(to_chunk),
            });
        }
    };
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    match validator.validate(&module) {
        Ok(_) => Ok(()),
        Err(e) => {
            let line = e.spans().next().map(|(span, _)| span.location(&src).line_number);
            Err(WgslDiag {
                message: format!("{e}"),
                chunk_line: line.and_then(to_chunk),
            })
        }
    }
}

/// Validate an already-assembled WGSL module (the renderer's spliced pass
/// sources) with naga — parse + full validation, 1-based error line included.
pub fn validate_module(src: &str) -> Result<(), WgslDiag> {
    let module = match naga::front::wgsl::parse_str(src) {
        Ok(m) => m,
        Err(e) => {
            return Err(WgslDiag {
                message: e.message().to_string(),
                chunk_line: e.location(src).map(|l| l.line_number),
            });
        }
    };
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    match validator.validate(&module) {
        Ok(_) => Ok(()),
        Err(e) => Err(WgslDiag {
            message: format!("{e}"),
            chunk_line: e.spans().next().map(|(span, _)| span.location(src).line_number),
        }),
    }
}

/// A minimal stand-in for the raster pass module, declaring exactly the
/// symbols a generated fragment chunk may reference. This is the seam
/// contract: if raster.wgsl / field.wgsl rename or reshape any of these, this
/// prelude (and the emitter) must follow. Used by headless validation/tests;
/// the renderer validates against its real sources instead.
pub const TEST_PRELUDE: &str = r#"
struct RasterGlobals {
    view_proj: mat4x4<f32>,
    light_dir: vec4<f32>,
    light_color: vec4<f32>,
    ambient: vec4<f32>,
    point_count: vec4<f32>,
    point_pos: array<vec4<f32>, 16>,
    point_color: array<vec4<f32>, 16>,
    terrain_mask: vec4<f32>,
};
@group(0) @binding(0) var<uniform> g: RasterGlobals;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;
struct Globals {
    params: vec4<f32>,
    ao_params: vec4<f32>,
};
@group(2) @binding(0) var<uniform> G: Globals;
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
    @location(11) vcolor: vec4<f32>,
    @location(12) @interpolate(flat) tsplat: f32,
};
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
fn sky_visibility(p: vec3<f32>, n: vec3<f32>, flat_ambient: vec3<f32>) -> f32 { return 1.0; }
fn sky_occlusion(p: vec3<f32>, n: vec3<f32>, reach: f32) -> f32 { return 1.0; }
fn flsl_local_light(pos_rel: vec3<f32>, n: vec3<f32>, pix: vec2<u32>) -> vec3<f32> { return vec3<f32>(0.0); }
fn surface_fade_cut(in: VsOut, pix: vec2<u32>) -> bool { return false; }
fn surface_debug_on() -> bool { return false; }
fn surface_debug(in: VsOut, front: bool) -> vec4<f32> { return vec4<f32>(0.0); }
fn map_d(p: vec3<f32>) -> f32 { return 1e9; }
fn flsl_surface_gap(p: vec3<f32>) -> f32 { return 1e9; }
fn base_texel(in: VsOut) -> vec4<f32> { return textureSample(tex, samp, in.uv); }
fn facing_normal(n: vec3<f32>, front: bool) -> vec3<f32> { return select(-n, n, front); }
fn surface_pbr(in: VsOut, front: bool, albedo: vec3<f32>, normal: vec3<f32>) -> vec3<f32> {
    let n = facing_normal(normalize(normal), front);
    return albedo * (g.ambient.rgb + key_light(in.view_pos, n, normalize(-in.view_pos), 32.0, vec2<u32>(0u)).diffuse);
}
"#;

/// A minimal stand-in for the UI pass module (floptle-render/ui.wgsl),
/// declaring exactly what a generated Ui chunk may reference. Same seam
/// contract as [`TEST_PRELUDE`]: if ui.wgsl reshapes Globals/VsOut, this
/// must follow.
pub const UI_TEST_PRELUDE: &str = r#"
struct UiGlobals {
    viewport: vec4<f32>,
    plane_origin: vec4<f32>,
    plane_right: vec4<f32>,
    plane_down: vec4<f32>,
    view_proj: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> globals: UiGlobals;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) border_color: vec4<f32>,
    @location(2) params: vec4<f32>,
    @location(3) uv: vec2<f32>,
    @location(4) local: vec2<f32>,
    @location(5) half_size: vec2<f32>,
    @location(6) px: vec2<f32>,
    @location(7) @interpolate(flat) clip: vec4<f32>,
    @location(8) @interpolate(flat) radius: vec4<f32>,
    @location(9) @interpolate(flat) border: vec4<f32>,
    @location(10) @interpolate(flat) grad_to: vec4<f32>,
    @location(11) @interpolate(flat) grad_cfg: vec4<f32>,
    @location(12) @interpolate(flat) fx: vec4<f32>,
    @location(13) @interpolate(flat) inset: vec4<f32>,
    @location(14) @interpolate(flat) fade: vec4<f32>,
};
fn sd_round_rect(p: vec2<f32>, half: vec2<f32>, r: f32) -> f32 { return 0.0; }
fn clip_fade(px: vec2<f32>, clip: vec4<f32>, fade: vec4<f32>) -> f32 { return 1.0; }
fn corner_radius(p: vec2<f32>, half: vec2<f32>, r: vec4<f32>) -> f32 { return 0.0; }
fn gradient_t(p: vec2<f32>, half: vec2<f32>, cfg: vec4<f32>) -> f32 { return 0.0; }
fn hash21(p: vec2<f32>) -> f32 { return 0.0; }
"#;

/// Field-symbol stand-ins the UI module must append before the shared stdlib
/// Support: the support's engine-hook wrapper reads `G.ao_params`/`sdf_ao`,
/// which only exist in the raster/raymarch passes. In the UI pass the field
/// is absent, so the hooks read as "off". The renderer concatenates
/// `ui.wgsl + UI_FIELD_SHIM + SUPPORT + chunk`; tests do the same.
pub const UI_FIELD_SHIM: &str = r#"
struct UiFieldShim {
    params: vec4<f32>,
    ao_params: vec4<f32>,
};
var<private> G: UiFieldShim;
fn sdf_ao(p: vec3<f32>, n: vec3<f32>) -> f32 { return 1.0; }
"#;
