//! The in-memory shader IR — the single source of truth.
//!
//! A shader is a DAG: an arena of expressions ([`Expr`], indexed by [`ExprId`])
//! plus ordered named bindings (`lets`) and stage-defined output sinks. The
//! `.flsl` text format (text.rs) and the node graph (the editor, later) are both
//! projections of this one structure. Type checking is edge-level and happens
//! here; the WGSL emitter (transpile.rs) consumes the checked result.

use std::collections::{BTreeMap, BTreeSet};

use crate::stdlib::{self, OpSpec};

/// What kind of shader this is — which output contract it fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// A surface look: `output color` becomes the mesh's fragment color
    /// (spliced into the raster pass as `flsl_surface`).
    Fragment,
    /// A distance field: `output sdf` (+ optional `output color`) joins the
    /// scene's fused field (spliced into `map_d`/`map` — see the proposal §7).
    Sdf,
    /// A procedural sky: `output color` becomes the environment color along a
    /// ray direction (spliced into the raymarch's `sky_color`). The only input
    /// that makes sense is the ray direction (`skyDir`) + time.
    Sky,
    /// A game-UI element's face: `output color` (vec4 — alpha shapes the
    /// element) drawn by the UI pass over the finished frame. Inputs are the
    /// element's `uv` (0..1 across its rect), its tint (`instanceColor`) and
    /// `time` — procedural instruments (navballs, gauges) live here.
    Ui,
    /// A full-screen pass over the finished scene: `output color` replaces the
    /// pixel. Dropped on the PostProcess node as an ordered list, so a project
    /// adds the passes it wants instead of choosing from a fixed menu.
    ///
    /// Its inputs are the screen `uv` and `time`; everything about the scene
    /// arrives through ops — [`sceneColor`], [`sceneDepth`], [`sceneNormal`],
    /// [`screenTexel`] — because a post shader reads the frame at any pixel,
    /// not only its own, and that is what makes an edge detect (or a blur, or a
    /// warp) expressible at all.
    ///
    /// [`sceneColor`]: crate::stdlib::OPS
    /// [`sceneDepth`]: crate::stdlib::OPS
    /// [`sceneNormal`]: crate::stdlib::OPS
    /// [`screenTexel`]: crate::stdlib::OPS
    Post,
}

impl Stage {
    /// Can a shader of this stage declare uniform arrays
    /// (`uniform bodies: vec4[8]`)? Those with a param block of their own:
    /// a surface's material and a screen pass.
    pub fn has_uniform_arrays(self) -> bool {
        matches!(self, Stage::Fragment | Stage::Post)
    }
}

/// How a Fragment-stage surface composites over the scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Blend {
    /// Solid: draws in the opaque phase, writes depth.
    #[default]
    Opaque,
    /// Classic alpha blend: draws in the transparent phase, no depth write.
    Alpha,
    /// Additive glow: draws in the transparent phase, no depth write.
    Additive,
}

/// A value type flowing along an edge. `color` in `.flsl` is a `Vec4` with a
/// UI hint (see [`Uniform::is_color`]); the SDF distance itself is a `Float`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    Float,
    Vec2,
    Vec3,
    Vec4,
}

impl Ty {
    /// Component count (1, 2, 3 or 4).
    pub fn lanes(self) -> u8 {
        match self {
            Ty::Float => 1,
            Ty::Vec2 => 2,
            Ty::Vec3 => 3,
            Ty::Vec4 => 4,
        }
    }

    pub fn of_lanes(n: u8) -> Option<Ty> {
        match n {
            1 => Some(Ty::Float),
            2 => Some(Ty::Vec2),
            3 => Some(Ty::Vec3),
            4 => Some(Ty::Vec4),
            _ => None,
        }
    }

    /// The WGSL spelling of this type.
    pub fn wgsl(self) -> &'static str {
        match self {
            Ty::Float => "f32",
            Ty::Vec2 => "vec2<f32>",
            Ty::Vec3 => "vec3<f32>",
            Ty::Vec4 => "vec4<f32>",
        }
    }

    /// The `.flsl` spelling of this type.
    pub fn flsl(self) -> &'static str {
        match self {
            Ty::Float => "float",
            Ty::Vec2 => "vec2",
            Ty::Vec3 => "vec3",
            Ty::Vec4 => "vec4",
        }
    }
}

/// A shader-exposed knob: becomes a field in the material's param block
/// (group(3) UBO) and a widget row in the Inspector.
#[derive(Clone, Debug, PartialEq)]
pub struct Uniform {
    pub name: String,
    pub ty: Ty,
    /// Default value (unused lanes zero).
    pub default: [f32; 4],
    /// Declared as `color` — the Inspector shows a color picker and the
    /// printer writes the default as `#RRGGBB[AA]`. Always `ty == Vec4`.
    pub is_color: bool,
    /// Optional `range(lo, hi)` annotation — Inspector slider bounds.
    pub range: Option<(f32, f32)>,
}

/// A list of values a script fills: `uniform bodies: vec4[8]`, read in the
/// shader as `bodies[i]`. It has no default (every element starts at zero) and
/// no Inspector row; a script writes it whole with `node:setShaderParam`.
#[derive(Clone, Debug, PartialEq)]
pub struct UniformArray {
    pub name: String,
    /// What one element is.
    pub ty: Ty,
    /// How many elements, 1..=[`MAX_ARRAY_LEN`].
    pub len: u32,
}

/// The longest a uniform array can be, and the most elements a shader's
/// arrays can hold between them: together they keep the param block a few
/// kilobytes at its largest.
pub const MAX_ARRAY_LEN: u32 = 64;
pub const MAX_ARRAY_ELEMENTS: u32 = 256;

/// The built-in values a shader can read (stage-dependent availability).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Input {
    /// Mesh UV (`vec2`). Fragment only.
    Uv,
    /// Surface normal, normalized (`vec3`). Fragment only.
    Normal,
    /// Camera-relative position (`vec3`) — the engine's floating-origin space
    ///: the camera sits at the origin. Both stages.
    WorldPos,
    /// Surface-locked object position (`vec3`) — the mesh-local position scaled
    /// to world units (`in.pos * modelScale`), the same coordinate triplanar
    /// projects along. Unlike `worldPos` it does not ride the floating origin,
    /// so procedural detail (panel seams, rivets, weathering) sticks to the
    /// surface instead of swimming/rescaling as the camera moves. Fragment only.
    ObjectPos,
    /// Unit vector from the surface toward the camera (`vec3`). Fragment only.
    ViewDir,
    /// Scene time in seconds (`float`). Both stages.
    Time,
    /// The node's own Material tint + alpha (`vec4`) — so one shader composes
    /// with per-node coloring. Fragment only.
    InstanceColor,
    /// `lightDir`: unit vector from the surface toward the key light (`vec3`): the sun, or in
    /// a scene lit by stars the dominant one. Same space as `normal`. Fragment only.
    LightDir,
    /// `lightColor`: the key light's colour times its intensity (`vec3`), as `litSurface`
    /// lights with it. Fragment only.
    LightColor,
    /// The world-space RAY direction (`vec3`, normalized) for a Sky shader — the
    /// direction the camera ray travels toward the horizon/zenith. Sky only.
    SkyDir,
    /// `vertexColor`: the mesh's own per-vertex colour (`vec4`), interpolated
    /// across the face: `mesh.build`'s `colors`, a glTF's COLOR_0, vertex
    /// paint. White on a mesh that has none. Fragment only. Data a game bakes
    /// into a mesh (a river's flow, a lake's depth, foam) rides it.
    VertexColor,
}

impl Input {
    pub fn name(self) -> &'static str {
        match self {
            Input::Uv => "uv",
            Input::Normal => "normal",
            Input::WorldPos => "worldPos",
            Input::ObjectPos => "objectPos",
            Input::ViewDir => "viewDir",
            Input::Time => "time",
            Input::InstanceColor => "instanceColor",
            Input::LightDir => "lightDir",
            Input::LightColor => "lightColor",
            Input::SkyDir => "skyDir",
            Input::VertexColor => "vertexColor",
        }
    }

    pub fn ty(self) -> Ty {
        match self {
            Input::Uv => Ty::Vec2,
            Input::Normal
            | Input::WorldPos
            | Input::ObjectPos
            | Input::ViewDir
            | Input::LightDir
            | Input::LightColor
            | Input::SkyDir => Ty::Vec3,
            Input::Time => Ty::Float,
            Input::InstanceColor | Input::VertexColor => Ty::Vec4,
        }
    }

    pub fn all() -> &'static [Input] {
        &[
            Input::Uv,
            Input::Normal,
            Input::WorldPos,
            Input::ObjectPos,
            Input::ViewDir,
            Input::Time,
            Input::InstanceColor,
            Input::LightDir,
            Input::LightColor,
            Input::SkyDir,
            Input::VertexColor,
        ]
    }

    pub fn by_name(name: &str) -> Option<Input> {
        Input::all().iter().copied().find(|i| i.name() == name)
    }

    /// Which inputs exist per stage: SDF shaders run at arbitrary field points
    /// (no surface yet), so only position + time make sense there.
    pub fn in_stage(self, stage: Stage) -> bool {
        match stage {
            Stage::Fragment => !matches!(self, Input::SkyDir),
            Stage::Sdf => matches!(self, Input::WorldPos | Input::Time),
            Stage::Sky => matches!(self, Input::SkyDir | Input::Time),
            Stage::Ui => matches!(self, Input::Uv | Input::InstanceColor | Input::Time),
            // A post pass has no surface and no instance — it has a screen. The
            // frame itself comes through `sceneColor`/`sceneDepth`/`sceneNormal`
            // rather than as varyings, because those are sampled at an arbitrary
            // uv and a varying can only ever describe this pixel.
            Stage::Post => matches!(self, Input::Uv | Input::Time),
        }
    }
}

/// A byte span into the `.flsl` source, for error reporting. Zero for
/// graph-authored nodes that never came from text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
        }
    }
}

/// Index of an expression in [`ShaderIr::exprs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExprId(pub u32);

/// A call argument as authored: positional or named. Resolution against the
/// op's signature happens in [`check`].
#[derive(Clone, Debug, PartialEq)]
pub struct CallArg {
    pub name: Option<String>,
    pub value: ExprId,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExprKind {
    /// A number literal.
    Num(f64),
    /// A `#RRGGBB` / `#RRGGBBAA` color literal (sRGB floats).
    ColorLit([f32; 4]),
    /// A string literal — only valid as a constant op param (palette names).
    Str(String),
    /// A built-in input value.
    Input(Input),
    /// A shader uniform, by index into [`ShaderIr::uniforms`].
    Uniform(usize),
    /// A texture slot, by index into [`ShaderIr::textures`] — only valid as an
    /// argument to texture ops (`sample`).
    Texture(usize),
    /// A named `let` binding, by index into [`ShaderIr::lets`].
    Let(usize),
    /// One element of a uniform array (`bodies[i]`): the array, by index into
    /// [`ShaderIr::arrays`], and the element to read. The element is a float;
    /// it is rounded down and held inside the array, so no index reads
    /// outside it.
    Index(usize, ExprId),
    /// A stdlib op call.
    Call { op: String, args: Vec<CallArg> },
    Binary(BinOp, ExprId, ExprId),
    /// Unary minus.
    Neg(ExprId),
    /// Component selection / rearrangement (`v.xyz`, `c.rgb`, `p.x`).
    Swizzle(ExprId, String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

/// One shader — the single source of truth both views project.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ShaderIr {
    pub name: String,
    pub stage: Option<Stage>,
    pub blend: Blend,
    pub uniforms: Vec<Uniform>,
    /// Uniform arrays, in declaration order.
    pub arrays: Vec<UniformArray>,
    /// Texture slot names, in declaration order (= group(3) binding order).
    pub textures: Vec<String>,
    /// Per-slot default image (`texture ramp = "art/ramp.png"`), keyed by slot
    /// name. Semantic, not cosmetic: a slot with a default binds that image
    /// everywhere the material leaves the slot empty — which is what makes a
    /// texture shader show its art in the graph's previews (and on a fresh
    /// material) instead of a checkerboard nobody can read.
    pub texture_defaults: BTreeMap<String, String>,
    /// Slots declared `data` (or `linear`): `texture flow = "flow.png" data`.
    /// Their bytes are numbers, not colours (a normal map, a flow map, a mask,
    /// a lookup table), so they are read as stored, 128 as 0.502, and never
    /// through the sRGB curve that turns 128 into 0.216.
    pub texture_data: BTreeSet<String>,
    /// The expression arena. `lets` and `outputs` index into it.
    pub exprs: Vec<Expr>,
    /// Ordered named bindings — each is a graph node the artist named.
    pub lets: Vec<(String, ExprId)>,
    /// Stage-defined sinks: Fragment wants `color`; Sdf wants `sdf` and
    /// optionally `color`.
    pub outputs: BTreeMap<String, ExprId>,
    /// Cosmetic graph-editor node positions (`//@layout`), keyed by let name.
    /// Never semantic: [`ShaderIr::same_shader`] ignores it.
    pub layout: BTreeMap<String, (f32, f32)>,
    /// Where each uniform and uniform array was declared, by name, for the
    /// errors that are about a declaration rather than an expression (one
    /// uniform too many, an array too long). Filled by the parser; a shader
    /// a graph built has none, and those errors fall back to the top of the
    /// file. Source positions only: [`ShaderIr::same_shader`] ignores it.
    pub decl_spans: BTreeMap<String, Span>,
}

impl ShaderIr {
    /// Where `name` was declared, or the top of the file when nobody said.
    pub fn decl_span(&self, name: &str) -> Span {
        self.decl_spans.get(name).copied().unwrap_or_default()
    }
}

impl ShaderIr {
    pub fn expr(&self, id: ExprId) -> &Expr {
        &self.exprs[id.0 as usize]
    }

    pub fn push(&mut self, kind: ExprKind, span: Span) -> ExprId {
        self.exprs.push(Expr { kind, span });
        ExprId(self.exprs.len() as u32 - 1)
    }

    /// Structural equality ignoring the cosmetic layout block, source spans and
    /// arena ordering — the round-trip contract (`parse(print(ir))` must be
    /// `same_shader`). Expressions compare recursively; `Let` references
    /// compare by binding name so two arenas laid out differently still match.
    pub fn same_shader(&self, other: &ShaderIr) -> bool {
        if self.name != other.name
            || self.stage != other.stage
            || self.blend != other.blend
            || self.uniforms != other.uniforms
            || self.arrays != other.arrays
            || self.textures != other.textures
            || self.texture_defaults != other.texture_defaults
            || self.texture_data != other.texture_data
            || self.lets.len() != other.lets.len()
            || self.outputs.len() != other.outputs.len()
        {
            return false;
        }
        for ((na, ea), (nb, eb)) in self.lets.iter().zip(&other.lets) {
            if na != nb || !same_expr(self, *ea, other, *eb) {
                return false;
            }
        }
        for (name, ea) in &self.outputs {
            match other.outputs.get(name) {
                Some(eb) if same_expr(self, *ea, other, *eb) => {}
                _ => return false,
            }
        }
        true
    }
}

/// Recursive structural expression equality across two arenas (see
/// [`ShaderIr::same_shader`]). `Uniform`/`Texture` indices compare directly
/// (both shaders passed the header equality check) and `Let` references by
/// index too (let order is part of the header comparison).
fn same_expr(a: &ShaderIr, ea: ExprId, b: &ShaderIr, eb: ExprId) -> bool {
    match (&a.expr(ea).kind, &b.expr(eb).kind) {
        (ExprKind::Num(x), ExprKind::Num(y)) => x == y,
        (ExprKind::ColorLit(x), ExprKind::ColorLit(y)) => x == y,
        (ExprKind::Str(x), ExprKind::Str(y)) => x == y,
        (ExprKind::Input(x), ExprKind::Input(y)) => x == y,
        (ExprKind::Uniform(x), ExprKind::Uniform(y)) => x == y,
        (ExprKind::Texture(x), ExprKind::Texture(y)) => x == y,
        (ExprKind::Let(x), ExprKind::Let(y)) => x == y,
        (ExprKind::Index(x, ix), ExprKind::Index(y, iy)) => x == y && same_expr(a, *ix, b, *iy),
        (ExprKind::Neg(x), ExprKind::Neg(y)) => same_expr(a, *x, b, *y),
        (ExprKind::Swizzle(x, sx), ExprKind::Swizzle(y, sy)) => {
            sx == sy && same_expr(a, *x, b, *y)
        }
        (ExprKind::Binary(ox, xa, xb), ExprKind::Binary(oy, ya, yb)) => {
            ox == oy && same_expr(a, *xa, b, *ya) && same_expr(a, *xb, b, *yb)
        }
        (ExprKind::Call { op: ox, args: xs }, ExprKind::Call { op: oy, args: ys }) => {
            ox == oy
                && xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys)
                    .all(|(x, y)| x.name == y.name && same_expr(a, x.value, b, y.value))
        }
        _ => false,
    }
}

/// A type/shape error found by [`check`], anchored to a source span.
#[derive(Clone, Debug)]
pub struct IrError {
    pub message: String,
    pub span: Span,
}

impl IrError {
    fn new(message: impl Into<String>, span: Span) -> Self {
        Self { message: message.into(), span }
    }
}

/// A call argument after resolution against the op's signature, in signature
/// slot order. What the emitter consumes.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ResolvedArg {
    Expr(ExprId),
    /// An omitted optional input, filled from the signature default.
    Default(f64),
    /// A compile-time string param (palette names).
    Str(String),
    /// A texture slot index.
    Texture(usize),
}

/// One resolved call: the op plus its slot-ordered args and the concrete type
/// its generic (if any) resolved to.
#[derive(Clone, Debug)]
pub struct ResolvedCall {
    pub op: &'static OpSpec,
    pub args: Vec<ResolvedArg>,
    /// The concrete type the op's `Generic` inputs unified to (if the op is
    /// generic) — drives type-directed WGSL emission (fbm2 vs fbm3, …).
    pub generic: Option<Ty>,
}

/// The result of type-checking: per-expression types + per-call resolutions.
#[derive(Clone, Debug, Default)]
pub struct Checked {
    /// Type of every expression, parallel to [`ShaderIr::exprs`].
    pub types: Vec<Option<Ty>>,
    /// Resolved signature info for every `Call` expression.
    pub calls: BTreeMap<ExprId, ResolvedCall>,
}

impl Checked {
    pub fn ty(&self, id: ExprId) -> Ty {
        self.types[id.0 as usize].expect("checked expr has a type")
    }
}

/// Type-check the whole shader: every let, every output, every edge. Returns
/// the per-node types + resolved calls, or every error found (not just the
/// first — the IDE squiggles want them all).
pub fn check(ir: &ShaderIr) -> Result<Checked, Vec<IrError>> {
    let Some(stage) = ir.stage else {
        return Err(vec![IrError::new("shader is missing a `stage` declaration", Span::default())]);
    };
    let mut ck = Checked { types: vec![None; ir.exprs.len()], calls: BTreeMap::new() };
    let mut errors = Vec::new();

    // A uniform array lives in a param block of the shader's own, which a
    // surface shader (its material's) and a screen shader (its pass's) have.
    // A sky or a distance field reads its knobs out of the engine's shared
    // globals, which have no room for one; a UI face has not needed one yet.
    if let Some(a) = ir.arrays.first()
        && !stage.has_uniform_arrays()
    {
        errors.push(IrError::new(
            format!(
                "`uniform {}: {}[{}]`: uniform arrays are for surface and screen shaders (`stage fragment`, `stage post`)",
                a.name,
                a.ty.flsl(),
                a.len
            ),
            ir.decl_span(&a.name),
        ));
    }
    for a in &ir.arrays {
        if a.len == 0 || a.len > MAX_ARRAY_LEN {
            errors.push(IrError::new(
                format!("`{}` must hold 1 to {MAX_ARRAY_LEN} elements (got {})", a.name, a.len),
                ir.decl_span(&a.name),
            ));
        }
    }
    // Named at the first array that does not fit, where the fix is.
    let mut held = 0u32;
    for a in &ir.arrays {
        held += a.len.min(MAX_ARRAY_LEN);
        if held > MAX_ARRAY_ELEMENTS {
            errors.push(IrError::new(
                format!(
                    "a shader's uniform arrays can hold at most {MAX_ARRAY_ELEMENTS} elements between them, \
                     and these hold {} by the end of `{}`",
                    ir.arrays.iter().map(|a| a.len.min(MAX_ARRAY_LEN)).sum::<u32>(),
                    a.name
                ),
                ir.decl_span(&a.name),
            ));
            break;
        }
    }

    // Lets are ordered and may only reference earlier lets (the parser
    // guarantees it by construction; graph edits must too), so one pass in
    // order types everything.
    let mut let_ty: Vec<Option<Ty>> = vec![None; ir.lets.len()];
    for (i, (_, root)) in ir.lets.iter().enumerate() {
        let t = infer(ir, stage, *root, &let_ty, &mut ck, &mut errors);
        let_ty[i] = t;
    }

    // Stage output contract.
    match stage {
        Stage::Fragment => {
            expect_output(ir, "color", &[Ty::Vec3, Ty::Vec4], &let_ty, &mut ck, &mut errors);
            if let Some(&off) = ir.outputs.get("offset") {
                expect_output(ir, "offset", &[Ty::Vec3], &let_ty, &mut ck, &mut errors);
                check_per_vertex(ir, off, &mut errors);
            }
            for name in ir.outputs.keys() {
                if name != "color" && name != "offset" {
                    errors.push(IrError::new(
                        format!("fragment shaders output `color` (and optionally `offset`), got `{name}`"),
                        ir.expr(ir.outputs[name]).span,
                    ));
                }
            }
        }
        Stage::Sdf => {
            expect_output(ir, "sdf", &[Ty::Float], &let_ty, &mut ck, &mut errors);
            if ir.outputs.contains_key("color") {
                expect_output(ir, "color", &[Ty::Vec3], &let_ty, &mut ck, &mut errors);
            }
            for name in ir.outputs.keys() {
                if name != "sdf" && name != "color" {
                    errors.push(IrError::new(
                        format!("sdf shaders output `sdf` (and optionally `color`), got `{name}`"),
                        ir.expr(ir.outputs[name]).span,
                    ));
                }
            }
            if ir.blend != Blend::Opaque {
                errors.push(IrError::new("`blend` only applies to fragment shaders", Span::default()));
            }
        }
        Stage::Sky => {
            expect_output(ir, "color", &[Ty::Vec3, Ty::Vec4], &let_ty, &mut ck, &mut errors);
            for name in ir.outputs.keys() {
                if name != "color" {
                    errors.push(IrError::new(
                        format!("sky shaders output `color` only (got `{name}`)"),
                        ir.expr(ir.outputs[name]).span,
                    ));
                }
            }
            if ir.blend != Blend::Opaque {
                errors.push(IrError::new("`blend` only applies to fragment shaders", Span::default()));
            }
        }
        Stage::Ui => {
            expect_output(ir, "color", &[Ty::Vec3, Ty::Vec4], &let_ty, &mut ck, &mut errors);
            for name in ir.outputs.keys() {
                if name != "color" {
                    errors.push(IrError::new(
                        format!("ui shaders output `color` only (got `{name}`)"),
                        ir.expr(ir.outputs[name]).span,
                    ));
                }
            }
            if ir.blend != Blend::Opaque {
                errors.push(IrError::new("`blend` only applies to fragment shaders", Span::default()));
            }
        }
        Stage::Post => {
            expect_output(ir, "color", &[Ty::Vec3, Ty::Vec4], &let_ty, &mut ck, &mut errors);
            for name in ir.outputs.keys() {
                if name != "color" {
                    errors.push(IrError::new(
                        format!("post shaders output `color` only (got `{name}`)"),
                        ir.expr(ir.outputs[name]).span,
                    ));
                }
            }
            if ir.blend != Blend::Opaque {
                errors.push(IrError::new("`blend` only applies to fragment shaders", Span::default()));
            }
        }
    }

    if errors.is_empty() { Ok(ck) } else { Err(errors) }
}

/// Inputs `output offset` can read: the ones that exist for a vertex before
/// it is placed. Everything else in a fragment shader describes a lit pixel.
pub const OFFSET_INPUTS: &[Input] = &[Input::ObjectPos, Input::Normal, Input::Uv, Input::Time, Input::InstanceColor];

/// Stdlib categories `output offset` can call: pure functions of their
/// arguments. The screen and the engine's lighting are not there for a vertex.
pub const OFFSET_CATEGORIES: &[&str] = &["math", "noise", "color", "sdf"];

/// Texture ops `output offset` can call on top of those: `sample` reads a
/// slot's largest level, since a vertex has no derivatives to choose a smaller
/// one with. That is what a height map displacing a surface needs.
pub const OFFSET_TEXTURE_OPS: &[&str] = &["sample"];

/// Engine ops `output offset` can call: the water's swell is a rule over the
/// vertex's own position, and moving a water surface by it is what it is for.
pub const OFFSET_ENGINE_OPS: &[&str] = &["waterSwell", "waterSwellNormal"];

/// `output offset` runs in the vertex shader, once per vertex, so it may only
/// reach what a vertex has: see [`OFFSET_INPUTS`] and [`OFFSET_CATEGORIES`].
/// Walks the expression and every `let` it reads.
fn check_per_vertex(ir: &ShaderIr, root: ExprId, errors: &mut Vec<IrError>) {
    let mut stack = vec![root];
    let mut seen_lets = std::collections::BTreeSet::new();
    while let Some(id) = stack.pop() {
        let e = ir.expr(id);
        match &e.kind {
            ExprKind::Num(_) | ExprKind::ColorLit(_) | ExprKind::Str(_) | ExprKind::Uniform(_) => {}
            ExprKind::Input(i) => {
                if !OFFSET_INPUTS.contains(i) {
                    errors.push(IrError::new(
                        format!(
                            "`output offset` moves vertices, and `{}` is not known per vertex. It can \
                             read objectPos, normal, uv, time, instanceColor and the shader's uniforms",
                            i.name()
                        ),
                        e.span,
                    ));
                }
            }
            // A slot handle on its own reads nothing; the op it is handed to
            // is what is checked below.
            ExprKind::Texture(_) => {}
            ExprKind::Let(l) => {
                if seen_lets.insert(*l) {
                    stack.push(ir.lets[*l].1);
                }
            }
            ExprKind::Call { op, args } => {
                if let Some(spec) = crate::stdlib::op(op)
                    && !OFFSET_CATEGORIES.contains(&spec.category)
                    && !OFFSET_TEXTURE_OPS.contains(&op.as_str())
                    && !OFFSET_ENGINE_OPS.contains(&op.as_str())
                    && !matches!(op.as_str(), "vec2" | "vec3" | "vec4")
                {
                    errors.push(IrError::new(
                        format!(
                            "`output offset` cannot call `{op}` ({} ops run per pixel). Math, noise, \
                             colour and sdf functions work per vertex, `sample` reads a texture's \
                             largest level, and `waterSwell` is the water's waves",
                            spec.category
                        ),
                        e.span,
                    ));
                }
                stack.extend(args.iter().map(|a| a.value));
            }
            ExprKind::Binary(_, a, b) => stack.extend([*a, *b]),
            ExprKind::Neg(a) | ExprKind::Swizzle(a, _) | ExprKind::Index(_, a) => stack.push(*a),
        }
    }
}

fn expect_output(
    ir: &ShaderIr,
    name: &str,
    allowed: &[Ty],
    let_ty: &[Option<Ty>],
    ck: &mut Checked,
    errors: &mut Vec<IrError>,
) {
    let Some(stage) = ir.stage else { return };
    match ir.outputs.get(name) {
        None => errors.push(IrError::new(format!("missing `output {name} = …`"), Span::default())),
        Some(&id) => {
            if let Some(t) = infer(ir, stage, id, let_ty, ck, errors)
                && !allowed.contains(&t)
            {
                let want =
                    allowed.iter().map(|t| t.flsl()).collect::<Vec<_>>().join(" or ");
                errors.push(IrError::new(
                    format!("`output {name}` must be {want}, got {}", t.flsl()),
                    ir.expr(id).span,
                ));
            }
        }
    }
}

/// Infer (and memoize) the type of one expression. Pushes errors and returns
/// `None` when the subtree is unwell — parents then skip their own check.
fn infer(
    ir: &ShaderIr,
    stage: Stage,
    id: ExprId,
    let_ty: &[Option<Ty>],
    ck: &mut Checked,
    errors: &mut Vec<IrError>,
) -> Option<Ty> {
    if let Some(t) = ck.types[id.0 as usize] {
        return Some(t);
    }
    let e = ir.expr(id);
    let t = match &e.kind {
        ExprKind::Num(_) => Some(Ty::Float),
        ExprKind::ColorLit(_) => Some(Ty::Vec4),
        ExprKind::Str(_) => {
            errors.push(IrError::new(
                "a string is only valid as a named op parameter (e.g. palette(n, \"sunset\"))",
                e.span,
            ));
            None
        }
        ExprKind::Input(i) => {
            if !i.in_stage(stage) {
                errors.push(IrError::new(
                    format!("`{}` is not available in {} shaders", i.name(), stage_name(stage)),
                    e.span,
                ));
                None
            } else {
                Some(i.ty())
            }
        }
        ExprKind::Uniform(u) => Some(ir.uniforms[*u].ty),
        ExprKind::Texture(_) => {
            errors.push(IrError::new(
                "a texture slot is only valid as the first argument of sample()",
                e.span,
            ));
            None
        }
        ExprKind::Index(a, i) => {
            let ti = infer(ir, stage, *i, let_ty, ck, errors);
            if ti.is_some_and(|t| t != Ty::Float) {
                errors.push(IrError::new(
                    format!("`{}[…]` takes one number: which element to read", ir.arrays[*a].name),
                    ir.expr(*i).span,
                ));
                None
            } else {
                ti.map(|_| ir.arrays[*a].ty)
            }
        }
        ExprKind::Let(l) => {
            let t = let_ty[*l];
            if t.is_none() {
                // The binding itself already errored; stay quiet here.
            }
            t
        }
        ExprKind::Binary(op, a, b) => {
            let ta = infer(ir, stage, *a, let_ty, ck, errors);
            let tb = infer(ir, stage, *b, let_ty, ck, errors);
            match (ta, tb) {
                (Some(ta), Some(tb)) => {
                    if ta == tb {
                        Some(ta)
                    } else if ta == Ty::Float {
                        Some(tb) // scalar op vector: splat-widen
                    } else if tb == Ty::Float {
                        Some(ta)
                    } else {
                        errors.push(IrError::new(
                            format!(
                                "can't `{}` a {} and a {}",
                                op.symbol(),
                                ta.flsl(),
                                tb.flsl()
                            ),
                            e.span,
                        ));
                        None
                    }
                }
                _ => None,
            }
        }
        ExprKind::Neg(a) => infer(ir, stage, *a, let_ty, ck, errors),
        ExprKind::Swizzle(a, sw) => {
            let ta = infer(ir, stage, *a, let_ty, ck, errors)?;
            check_swizzle(sw, ta, e.span, errors)
        }
        ExprKind::Call { op, args } => {
            resolve_call(ir, stage, id, op, args, let_ty, ck, errors)
        }
    };
    ck.types[id.0 as usize] = t;
    t
}

fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Fragment => "fragment",
        Stage::Sdf => "sdf",
        Stage::Sky => "sky",
        Stage::Ui => "ui",
        Stage::Post => "post",
    }
}

/// Validate a swizzle string against the source type; result type = its length.
fn check_swizzle(sw: &str, src: Ty, span: Span, errors: &mut Vec<IrError>) -> Option<Ty> {
    let lanes = src.lanes();
    if sw.is_empty() || sw.len() > 4 {
        errors.push(IrError::new(format!("bad swizzle `.{sw}`"), span));
        return None;
    }
    for c in sw.chars() {
        let lane = match c {
            'x' | 'r' => 0,
            'y' | 'g' => 1,
            'z' | 'b' => 2,
            'w' | 'a' => 3,
            _ => {
                errors.push(IrError::new(format!("bad swizzle component `{c}`"), span));
                return None;
            }
        };
        if lane >= lanes {
            errors.push(IrError::new(
                format!("swizzle `.{sw}` reads component `{c}` of a {}", src.flsl()),
                span,
            ));
            return None;
        }
    }
    Ty::of_lanes(sw.len() as u8)
}

/// Resolve a call's authored args against its signature (positional then
/// named), fill defaults, and unify generic input types.
#[allow(clippy::too_many_arguments)]
fn resolve_call(
    ir: &ShaderIr,
    stage: Stage,
    id: ExprId,
    op_name: &str,
    args: &[CallArg],
    let_ty: &[Option<Ty>],
    ck: &mut Checked,
    errors: &mut Vec<IrError>,
) -> Option<Ty> {
    let span = ir.expr(id).span;

    // vecN constructors are shape-polymorphic (vec3(1), vec3(uv, 0), …) and
    // handled structurally instead of via a signature.
    if let Some(target) = match op_name {
        "vec2" => Some(Ty::Vec2),
        "vec3" => Some(Ty::Vec3),
        "vec4" => Some(Ty::Vec4),
        _ => None,
    } {
        let mut lanes = 0u8;
        let mut resolved = Vec::new();
        for a in args {
            if a.name.is_some() {
                errors.push(IrError::new("vector constructors take positional arguments", span));
                return None;
            }
            let t = infer(ir, stage, a.value, let_ty, ck, errors)?;
            lanes += t.lanes();
            resolved.push(ResolvedArg::Expr(a.value));
        }
        // Single-scalar splat (vec3(0.5)) or exact component count.
        let ok = (args.len() == 1 && lanes == 1) || lanes == target.lanes();
        if !ok {
            errors.push(IrError::new(
                format!("{op_name}(…) needs {} components, got {lanes}", target.lanes()),
                span,
            ));
            return None;
        }
        ck.calls.insert(
            id,
            ResolvedCall { op: stdlib::constructor_spec(op_name), args: resolved, generic: None },
        );
        return Some(target);
    }

    let Some(op) = stdlib::op(op_name) else {
        errors.push(IrError::new(format!("unknown op `{op_name}`"), span));
        return None;
    };
    if !op.stages.contains(&stage) {
        errors.push(IrError::new(
            format!("`{op_name}` is not available in {} shaders", stage_name(stage)),
            span,
        ));
        return None;
    }

    // Fill signature slots: positionals in order, then named.
    let mut slots: Vec<Option<&CallArg>> = vec![None; op.inputs.len()];
    let mut positional = true;
    for a in args {
        match &a.name {
            None => {
                if !positional {
                    errors.push(IrError::new(
                        "positional arguments can't follow named ones",
                        ir.expr(a.value).span,
                    ));
                    return None;
                }
                match slots.iter_mut().find(|s| s.is_none()) {
                    Some(slot) => *slot = Some(a),
                    None => {
                        errors.push(IrError::new(
                            format!("too many arguments for `{op_name}`"),
                            ir.expr(a.value).span,
                        ));
                        return None;
                    }
                }
            }
            Some(name) => {
                positional = false;
                match op.inputs.iter().position(|i| i.name == name) {
                    Some(idx) => {
                        if slots[idx].is_some() {
                            errors.push(IrError::new(
                                format!("`{name}` given twice"),
                                ir.expr(a.value).span,
                            ));
                            return None;
                        }
                        slots[idx] = Some(a);
                    }
                    None => {
                        errors.push(IrError::new(
                            format!("`{op_name}` has no parameter `{name}`"),
                            ir.expr(a.value).span,
                        ));
                        return None;
                    }
                }
            }
        }
    }

    // Type each slot against the signature, unifying generics.
    let mut generic: Option<Ty> = None;
    let mut resolved = Vec::with_capacity(op.inputs.len());
    for (sig, slot) in op.inputs.iter().zip(&slots) {
        match slot {
            None => match sig.default {
                Some(d) => resolved.push(ResolvedArg::Default(d)),
                None => {
                    errors.push(IrError::new(
                        format!("`{op_name}` is missing `{}`", sig.name),
                        span,
                    ));
                    return None;
                }
            },
            Some(a) => {
                // Texture and string params are compile-time, not edges.
                match (&sig.ty, &ir.expr(a.value).kind) {
                    (stdlib::SigTy::Texture, ExprKind::Texture(slot_idx)) => {
                        resolved.push(ResolvedArg::Texture(*slot_idx));
                        continue;
                    }
                    (stdlib::SigTy::Texture, _) => {
                        errors.push(IrError::new(
                            format!("`{}` must be a declared texture slot", sig.name),
                            ir.expr(a.value).span,
                        ));
                        return None;
                    }
                    (stdlib::SigTy::Str, ExprKind::Str(s)) => {
                        resolved.push(ResolvedArg::Str(s.clone()));
                        continue;
                    }
                    (stdlib::SigTy::Str, _) => {
                        errors.push(IrError::new(
                            format!("`{}` must be a string literal", sig.name),
                            ir.expr(a.value).span,
                        ));
                        return None;
                    }
                    _ => {}
                }
                let t = infer(ir, stage, a.value, let_ty, ck, errors)?;
                let ok = match sig.ty {
                    stdlib::SigTy::Exact(want) => {
                        // A scalar splats into any vector slot.
                        t == want || (t == Ty::Float && want != Ty::Float)
                    }
                    stdlib::SigTy::Generic => match generic {
                        None => {
                            generic = Some(t);
                            true
                        }
                        // Scalars mix freely with the resolved generic, and a
                        // vector arg widens a scalar-so-far generic (so
                        // `smoothstep(0, 1, someVec3)` resolves to vec3).
                        Some(g) => {
                            if t == g || t == Ty::Float {
                                true
                            } else if g == Ty::Float {
                                generic = Some(t);
                                true
                            } else {
                                false
                            }
                        }
                    },
                    stdlib::SigTy::GenericVec => {
                        let ok =
                            matches!(t, Ty::Vec2 | Ty::Vec3) && generic.is_none_or(|g| g == t);
                        if ok {
                            generic = Some(t);
                        }
                        ok
                    }
                    stdlib::SigTy::Texture | stdlib::SigTy::Str => unreachable!(),
                };
                if !ok {
                    errors.push(IrError::new(
                        format!(
                            "`{}` of `{op_name}` can't take a {}",
                            sig.name,
                            t.flsl()
                        ),
                        ir.expr(a.value).span,
                    ));
                    return None;
                }
                resolved.push(ResolvedArg::Expr(a.value));
            }
        }
    }

    let out = match op.output {
        stdlib::SigTy::Exact(t) => t,
        stdlib::SigTy::Generic | stdlib::SigTy::GenericVec => match generic {
            Some(g) => g,
            None => {
                errors.push(IrError::new(
                    format!("can't infer the type of `{op_name}` here"),
                    span,
                ));
                return None;
            }
        },
        stdlib::SigTy::Texture | stdlib::SigTy::Str => unreachable!("ops never output textures"),
    };
    ck.calls.insert(id, ResolvedCall { op, args: resolved, generic });
    Some(out)
}
