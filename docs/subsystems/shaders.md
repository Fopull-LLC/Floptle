# Floptle — Shader IR (`floptle-shader`)

> One shader, one source of truth — editable as a node graph *and* as readable
> text (`.flsl`), transpiled to WGSL. See
> ADR-0007,
> the "Open in VSCode" workflow
> ADR-0011,
> [`../ARCHITECTURE.md`](../ARCHITECTURE.md) §5, the renderer in
> [`./renderer.md`](./renderer.md), and materials in
> [`./materials-and-textures.md`](./materials-and-textures.md).

> **STATUS (2026-07-15): text core SHIPPED — phases 1–4 of the shader plan.**
> What's live:
> `floptle-shader` (IR arena + checker, round-trippable `.flsl` parse/print,
> WGSL transpile, naga validation with `.flsl` line mapping, stdlib v1);
> **Fragment stage** — `Material.shader` names a `.flsl`, one pipeline per
> shader with a generated group(3) param UBO + up to 8 texture slots, drawn
> beside the built-in look (which stays byte-identical when unused); **Sdf
> stage** — a **Field Shape** node's shader IS its geometry, spliced into
> `map_d`/`map` (renders, casts/receives shadows + AO, up to 4 per scene,
> visual-only until the CPU evaluator); the **tiling block** (UV
> count/offset/rotation + triplanar, per binding, both paths); Inspector rows
> generated from `uniform`/`texture` declarations; mtime hot reload with
> last-good-pipeline fallback; `.flsl` syntax highlighting, live squiggles and
> a stdlib Docs section in the Scripting tab; `◈ New Shader` in Assets.
> Two names below differ from what shipped: stdlib identifiers are
> **camelCase**, and the stage is named `sdf` rather than raymarch. The
> light stage is reserved and not built. Moving vertices is not a stage of its
> own: a fragment shader's optional `output offset` (§4.5) is transpiled into
> its vertex entry points. Probes: `shader_probe`, `field_shape_probe`,
> `vertex_offset_probe`.
>
> **`stage post` is live** (v0.44): full-screen passes over the finished frame,
> carried as an ORDERED LIST on the PostProcess node rather than as one slot, so
> a project stacks its own looks instead of choosing from a fixed menu. Its
> `screen`-category ops — `sceneColor` / `sceneDepth` / `sceneNormal` /
> `sceneRay` / `screenTexel` — each take an OPTIONAL uv, and that optionality is the design:
> the default makes a colour grade a one-liner, and passing another pixel's uv
> is what makes an edge detect, a blur or a warp expressible at all. Normals are
> reconstructed from depth, so every kind of geometry has one with nothing to
> author. Shipped examples: `inkOutline.flsl` (the comic-book look) and
> `crtScanlines.flsl` (the short one to read first). Full description, the pass
> ORDER and why it is that order: [`./post-processing.md`](./post-processing.md).
> Probe: `post_shader_probe`.
>
> **Phase 5 — the ◈ Shaders GRAPH EDITOR — is live too** (this doc's §2
> two-view diagram, realized): a pan/zoom node canvas (`floptle-shader::graph`
> projects the same IR; the editor's `shader_graph.rs` renders it). Every
> call/operator is a node, literal args edit inline on the port, named `let`s
> keep their names, and anything anonymous is promoted to a `let` the moment
> you drag it. Wires type-check on connect (a bad wire bounces with the
> checker's message); node positions ride the `//@layout` trailing annotation
> (lets by name, sources as `in.uv` / `u.speed` / `tex.slot`, the sink as
> `out`). Right-click = a searchable palette built from the stdlib registry +
> knobs (uniforms), texture slots, constants, combine/split and inputs. Edits
> re-print the `.flsl` to disk (graph-local undo), the Scripting-tab buffer
> follows, external text edits re-sync the graph by mtime, and hot reload
> shows every change live in the scene. Double-clicking a `.flsl` opens the
> graph; `</>` jumps to text. Navigation is the node-editor standard (wheel
> zooms about the pointer, middle-drag pans, left-drag box-selects) with full
> multi-select: ctrl/shift-click, group move, group delete, Ctrl+D duplicate
> (intra-selection wires follow the copies). Positions are STABLE — layout
> entries plus a session cache keyed by two reparse-stable identities mean a
> node only ever moves when dragged. Eighteen commented example shaders
> (`floptle-shader::examples`, incl. `water.flsl`, whose shoreline foam takes
> whichever is nearer of `surfaceGap` (the MESH behind the surface, read from
> the opaque depth prepass) and `fieldDistance` (terrain + SDF blobs), so
> nothing in a scene is invisible to the waterline) seed into
> `shaders/examples/` per project (missing ones fill in on
> open; deleting the folder opts out) and are compile-tested against the REAL
> pass sources. Eight of them are `stage sky` skyboxes — dayBreeze /
> sunsetStreaks / stormNight (per-cycle randomized lightning) / starryNight
> (wheeling worley star field + milky way) / moonlitClouds / auroraVeil /
> retroSun (synthwave grid floor) / nebulaDream — all animated (scrolling
> decks, twinkle, sway, hue drift), all verified by
> `sky_examples_probe` (a contact sheet at three times that also asserts each
> one moves).
>
> **LIVE PER-NODE PREVIEWS** (§6's "live preview", realized Unity-style):
> every node draws a thumbnail of its own value, updating in real time as the
> graph is edited. One generated WGSL module per shader
> (`floptle-shader::preview`) renders every tile into a grid atlas in a single
> pass — fragment values on a lit soft dome (floats grayscale, vec2/vec3 as
> color, vec4 alpha-composited over a checker; engine hooks get neutral
> stand-ins, and `fieldDistance`/`surfaceGap` a ground plane so foam/contact
> looks read),
> sdf values as the classic 2D distance cross-section (iso bands + zero
> line). Literal numbers ride a uniform lane array instead of being baked in,
> so DRAGGING any inline value or knob repaints thumbnails without a pipeline
> rebuild (the pipeline only rebuilds when the generated WGSL changes).
> Texture slots bind the textures of the first scene material using the
> shader (checker fallback). 👁 in the header toggles all previews;
> right-click a node to hide just its own. Auto-layout spaces columns for the
> thumbnail strip, and the header's ⇅ **Arrange** re-lays-out the whole graph
> (one undoable commit) — the fix for graphs saved before previews existed.
> Editor side: `shader_preview.rs`;
> probe: `preview_tiles_probe`. Also fixed: adding a knob/texture slot from
> the palette now shows its node immediately (the view includes DECLARED
> uniforms/textures, not just referenced ones), and the criss-cross triangle
> glitch on `.flsl` materials — the Plane primitive's coplanar double face
> z-fighting itself — is gone (single-face plane; all fragment paths flip the
> shading normal toward the viewer via `facing_normal`; probe:
> `flsl_prepass_probe`).

This is Floptle's biggest lever for visuals nobody else can make. We *own the
representation*, so we can add
non-standard nodes — raymarch/SDF warps, feedback, impossible color transport —
that drive the otherworldly look. We start with a usable subset and grow the
stdlib.

## 1. The IR is the single source of truth

A shader is a graph of **nodes** connected by **edges** through **typed ports**.
Every authoring view is a projection of this one structure; nothing lives only in
the graph or only in the text.

```rust
enum PortType { Float, Vec2, Vec3, Vec4, Color, Sampler, Sdf }

struct Port { name: String, ty: PortType }

struct Node {
    id:     NodeId,
    op:     OpKind,                 // "noise.fbm", "sdf.mandelbox", "color.palette", ...
    params: BTreeMap<String, Const>,// inline constants (RON-serialized)
    inputs: Vec<Port>,
    outputs: Vec<Port>,
}

struct Edge { from: (NodeId, PortIdx), to: (NodeId, PortIdx) }

struct ShaderIr {
    stage:    Stage,                // Fragment | Vertex | Raymarch
    uniforms: Vec<Uniform>,         // time, params, exposed material knobs
    inputs:   Vec<VertexInput>,     // uv, world_pos, normal, ...
    nodes:    Vec<Node>,
    edges:    Vec<Edge>,
    output:   NodeId,               // the single Output node (sink)
}
```

The graph is a **DAG** with one **Output** node as the sink. Type-checking is
edge-level: a `Color` output may feed a `Vec4` input (widening), an `Sdf` port
only connects to SDF-aware inputs. The IR is RON-serialized like everything else
authored in Floptle.

## 2. Two synchronized views

```
   ┌─────────────┐   print (.flsl)   ┌──────────────┐
   │  NODE GRAPH │ ────────────────▶ │  .flsl  TEXT │
   │  (in editor)│ ◀──────────────── │  (in VSCode) │
   └──────┬──────┘   parse (.flsl)   └──────┬───────┘
          │                                 │
          └──────────────┬──────────────────┘
                   same  ShaderIr
                         │
                     transpile → WGSL → naga validate → renderer
```

Both views are lossless projections of `ShaderIr`. Press **Open in VSCode**
(ADR-0011: `code <projectRoot> --goto <file>.flsl`) and the graph is *printed* to
`.flsl`; edit and save and it's *parsed* back into the identical IR. Round-trip
is structural, not textual: we print from the IR, parse into the IR, and the
graph re-lays out — so AI/manual text edits and graph edits are interchangeable.

### A small `.flsl` example

A swirling, palette-cycled plasma over UV space:

```flsl
shader plasma {
  stage fragment
  uniform time: float
  in uv: vec2

  let warped = domain_warp(uv, scale: 3.0, time: time);     // space-melt
  let n      = fbm(warped, octaves: 5);                      // noise field
  let hue    = hue_shift(palette(n, "sunset"), time * 0.1);  // nostalgic cycle
  let final  = posterize(hue, steps: 6);                     // retro quantize

  output color = final;
}
```

`let` bindings are nodes; named arguments (`scale:`, `octaves:`) are params or
edges; `output` is the sink node. The printer emits this from the graph; the
parser rebuilds the graph from it. Both reduce to the same `ShaderIr`.

## 3. Transpile to WGSL

`ShaderIr` → **WGSL** in one pass: topo-sort the DAG, emit each node's WGSL
snippet binding its inputs to upstream SSA temporaries, declare uniforms/inputs,
write the Output node to the stage's return. The result is handed to **naga** for
validation (ADR-0002 ships it) before the renderer builds a pipeline. naga errors
map back to node ids / `.flsl` lines for in-editor diagnostics.

```
ShaderIr ─▶ topo sort ─▶ emit WGSL per node ─▶ naga validate ─▶ pipeline/material
                                                    │
                                              errors → node id / .flsl:line
```

Raymarch-stage shaders emit a `map(p, t)` distance function consumed by the
renderer's raymarch pass ([`./renderer.md`](./renderer.md) §3) rather than a
fragment color — same IR, different output contract.

## 4. Stdlib node categories

Start small (the ADR-0007 subset), grow over time. Categories, with examples:

- **Inputs / uniforms** — `time`, `uv`, `world_pos`, `normal`, `camera_pos`,
  `camera_dir`, `resolution`, plus material-exposed knobs.
- **Math / vector ops** — `add/mul/mix`, `dot/cross/normalize`, `length`,
  `clamp/smoothstep`, `sin/cos`, swizzles, splits/combines.
- **Noise** — `perlin`, `simplex`, `worley`, `fbm` (octaves/lacunarity/gain).
- **SDF** — primitives (`sphere`, `box`, `torus`) and fractals (`mandelbulb`,
  `mandelbox`, `menger`, `kleinian`); operators `union`/`subtract`/`intersect`,
  `smooth_min`, and **domain warps** (`twist`, `bend`, `repeat`, `domain_warp`).
  These let shaders **author raymarched looks**, feeding §5's raymarch hook.
- **Color** — `hue_shift`, `palette` (named/LUT), `posterize`, `gamma`,
  `contrast`, `to_hsv`/`from_hsv`.
- **Texture sampling** — `sample(tex, uv)` honoring the material's **tiling
  options** (repeat/clamp/flip/count) so "drag on and tile" needs no shader edit;
  see [`./materials-and-textures.md`](./materials-and-textures.md).
- **Screen** (`stage post` only) — `sceneColor`, `sceneDepth`, `sceneNormal`,
  `sceneRay`, `cameraPosition`, `screenTexel`: the finished frame, readable at any pixel rather than only this
  one, `scenePosition`, the world point a pixel shows, and `sceneDistance`, how
  far along its ray that is (`sceneDepth` here is depth along the camera's
  axis, and `1e6` on sky), `sceneWaterDepth`, how far under water the camera is, and
  `sceneSurfaceDepth`, how far away the nearest see-through surface over a
  pixel is (water, glass, any blended material; `2e6` where there is none, past the sky's `1e6`), so
  `step(sceneSurfaceDepth(), sceneDepth())` tells ground under water from bare
  ground. A material leaves itself out with `surfaceDepth = false`. A screen
  shader also declares texture slots (`sample`, `sampleTriplanar`) and
  **uniform arrays**, `uniform bodies: vec4[8]` read as `bodies[i]`, which a
  script fills in one call. See [`./post-processing.md`](./post-processing.md).
- **The mesh and the sky** (`stage fragment`) — `vertexColor` is the colour
  each vertex carries (`mesh.build`'s `colors`, a glTF's COLOR_0, vertex paint;
  white where a mesh has none), so data a game bakes into a mesh, such as a
  river's flow or a lake's depth, reaches the shader. `skyRadiance(dir
  [, roughness])` is the sky the engine captured this frame along a world
  direction, in real light: water reflects `skyRadiance(reflect(-viewDir, n))`
  rather than a gradient of its own. A screen shader reads it too, for a wet
  sheen or the sky seen up through a water surface.
  **A shader's surface is drawn whole.** Alpha is yours to read: a vertex or
  texture alpha under the material's cutoff cuts no hole in a surface a shader
  draws, so it can carry a mask, a blend weight or a shading channel. Its
  depth and its sun shadow cover the same pixels. Only the material's near
  fade drops pixels; a see-through look is `blend = "blend"`.
- **Behind a surface** (`stage fragment`) — `sceneColor(uv)` and `sceneDepth(uv)`
  read the scene behind the surface at a screen position, and `screenUv(p)` is
  where a point lands on the screen (`screenUv(worldPos)` is this pixel). A
  shader that reads `sceneColor` is drawn after the rest of the scene is
  captured, as glass is, so it sees what is behind it and never itself; that is
  refraction. `sceneDepth` is the solid scene's distance from the camera along
  the view ray (water and glass are not in it; `1e9` where there is only sky,
  or no depth to read), so `sceneDepth(uv) - length(worldPos)` is how much
  water a view ray crosses: what depth colour and absorption are made of.

  ```
  let suv = screenUv(worldPos) + bend
  let thick = max(sceneDepth(suv) - length(worldPos), 0)
  let absorb = vec3(exp(-thick * 0.9), exp(-thick * 0.25), exp(-thick * 0.15))
  output color = vec4(sceneColor(suv).rgb * absorb + deep * (vec3(1) - absorb), 1)
  ```

`stdlib::CATEGORIES` is the one list of these, and both palettes (the graph tab's
node menu, the IDE's autocomplete) walk it. They used to hold a hardcoded copy
each, which meant an op in a new category compiled, documented and worked — and
was never offered to anybody. A test keeps the list exhaustive.

### 4.1 Angles, and working in polar coordinates

`atan2(y, x)` gives the angle of a vector over the **full** circle, in radians
from -π to π. It is the coordinate you want for anything that goes *around*
something: a radial wipe, a cooldown dial, a radar sweep, a swirl, a skyline
laid out around the horizon, hand-rolled equirectangular sampling.

```flsl
let p = uv * 2 - 1
let az = atan2(p.y, p.x) / 6.2831853 + 0.5   // 0..1, once around
let sweep = step(az, fill)                    // a cooldown dial
```

`atan`, `asin` and `acos` are there too. `atan` covers only half the circle —
reach for `atan2` unless you know you want that.

**`mod(x, y)` wraps at any period**, where `fract` only ever wraps at 1. It is
*floored*, so a negative `x` wraps to a positive result — which matters because
half the angles `atan2` hands back are negative, and that is precisely when you
want to wrap one.

`exp2` and `log2` round out the set.

### 4.2 What space a `color` uniform is in

`uniform tint: color = #0B0A16` becomes `(0.043, 0.039, 0.086)` — **the raw hex
bytes over 255, with no sRGB decode.** The frame buffer is sRGB, so the encode
happens on the way *out*, and 0.043 leaves the shader as roughly 0.22 on screen.

The practical consequence: **dark colours render lighter than the swatch you
picked.** A very dark violet paints as a mid grey-brown, around five times
lighter than it looks in the Inspector. The fix in a shader is to square the
value (or scale it down by hand), and the numbers in the `.flsl` will not match
the hex you started from.

This is not specific to shaders — it is what every colour in the engine does,
including a Material's and a UI element's, so a shader's `#0B0A16` and a
material's `#0B0A16` agree with each other. Making them all correct is a
colour-management change across the whole engine, not a shader one, and it would
shift the look of every project that exists; it is on the list, deliberately not
done quietly.

Textures are the other way round: a slot reads its picture through the sRGB
curve, so a stored 128 samples as about 0.216. A slot that holds numbers (a
normal map, a flow map, a mask, a lookup table) says so with `data` (or
`linear`): `texture flow = "textures/flow.png" data` samples 128 as 0.502, in a
material shader and in a `stage post` screen shader alike.

### 4.3 Hooks into the raymarch pass

A `Raymarch` output node packages an `Sdf` graph as the `map()` function the
renderer marches, plus optional shade/normal hooks. This is how a shader authored
in the editor becomes a fly-through fractal: the SDF subgraph *is* the world.

```flsl
shader inside_box {
  stage raymarch
  uniform time: float

  let f = smooth_min(mandelbox(world_pos, power: 8.0, time: time),
                     sphere(world_pos, r: 2.0), k: 0.3);
  output sdf = f;          // becomes map(p, t) for the raymarch pass
}
```

### 4.4 Lighting a normal of your own

`litSurface(albedo)` lights the mesh's own normal. Give it a second argument,
`litSurface(albedo, n)`, and it lights `n` instead, through the same key light,
shadows, ambient occlusion and point lights: waves on a flat sea, bumps on a
flat panel, anything a normal map would do. `n` is in the same space as
`normal`, so the usual move is to bend `normal`:

```
let n = normalize(normal + vec3(dx, 0, dz))
output color = vec4(litSurface(albedo.rgb, n), 1)
```

`litSurface` is the classic (Blinn-Phong) model and ignores the Material's
surface maps. `litPbr(albedo)` / `litPbr(albedo, n)` is the built-in Physical
path instead, exactly as a Physical material with no shader draws: the
Material's normal map tilts `n` (or the mesh normal), its roughness, metallic
and occlusion maps scale its `roughness`, `metallic` and `occlusion_strength`,
and the light is the same GGX sun and point lights, sky reflection, AO and rim.
So a damage or scorch shader can darken a normal-mapped hull and keep its
panels:

```
let scorch = smoothstep(0.4, 0.6, noise(worldPos * 2))
output color = vec4(litPbr(baseTexture().rgb * mix(1, 0.2, scorch)), 1)
```

Glass (`transmission`) is left out of `litPbr`. `dpdx(x)`, `dpdy(x)` and
`fwidth(x)` are the screen-space derivatives, fragment stage only: with
`worldPos` and `uv` they build a tangent frame of your own, and
`smoothstep(0, fwidth(d), d)` antialiases a procedural edge to one pixel.

For light the engine does not do for you, such as a glint or a subsurface glow,
`lightDir` is the unit vector toward the key light (the sun, or in a scene lit
by stars the dominant one) and `lightColor` is its colour times its intensity.
Both are fragment-stage inputs, in the same space as `normal`.

**Under cover.** `skyRadiance` is the open sky whatever stands over a surface,
so water that lights itself with it glows pale at the bottom of a shaft while
the lit rock beside it is dark. Three ops give such a shader the parts of the
engine's own lighting it is missing, in the same units as `skyRadiance` and
`litSurface`:

- `skyVisibility(worldPos [, n])`, 0..1, is how much of the sky's ambient
  reaches that point facing `n` (the surface's own normal when omitted): 1 in
  the open, toward 0 in a cave, a shaft or a room a light probe volume baked
  dark. Never more than 1 (a probe volume baked brighter than the open sky
  gives 1).
- `skyOcclusion(worldPos, n [, reach])`, 0..1, is the share of a small cone
  of sky rays around `n` that get away: four fixed directions, cosine-weighted,
  each marched up to `reach` units (32 when omitted) against exactly what a
  sun shadow marches (terrain, blobs, Field Shapes, baked mesh occluders and
  collider proxies). Cover past `reach` does not count. It needs no setting
  and no bake, so a cave in a streamed terrain lit with screen-space AO reads
  dark. Where anything is within reach it is four shadow rays a pixel; where
  nothing is (open water over a deep bed, open ground), one sweep of the
  field's pieces and one read of the field at the point settle it and
  nothing is marched. Shallow water whose bed is a few units down, with the
  sky clear above, is settled by two more reads above the point, which the
  bed below is outside of.
- `localLight(worldPos, n)` is the placed lights alone (point, spot and area
  lamps, with their shadows and the same ambient occlusion the lit path puts
  on them) on a matte surface: no sun, no sky. `albedo * localLight(worldPos,
  n)` is a lamp on your surface exactly as on a matte lit material beside it.

**Where `skyVisibility`'s answer comes from.** Where the engine darkens its own
lit surfaces' ambient, it is exactly the share they get: the scene's SDF
ambient occlusion (PostProcess AO `Sdf`) times what the probe volumes give
against the flat ambient, from the same functions the lit path calls, so the
water and the lit rock beside it cannot disagree. Where the engine has no such
term, the lit rock is not darkened at all (screen-space AO darkens it on the
screen, but that is not something a shader can ask about a point), and
`skyVisibility` falls back to `skyOcclusion` with its default reach. How much
the engine's own term covers a point is the larger of the SDF AO's trust there
(the AO fades out where the field's voxels are too coarse for its radius, as
on a planet seen through its proxy) and the probe volumes' coverage: fully
covered, the built-in share and no march; not covered at all, the cone; in
between, the cone fills only the part the engine leaves out. So
`skyVisibility` is the one to call; reach for `skyOcclusion` when you want the
cone everywhere, or a reach of your own.

```
let open = skyVisibility(worldPos, n)
let sky = skyRadiance(reflect(-viewDir, n)) * open
let amb = deep * skyRadiance(n, 1) * open
output color = vec4(amb + sky * fresnel + deep * localLight(worldPos, n), 1)
```

All three are surface (`stage fragment`) ops. A screen shader (`stage post`)
does not get them: the post chain binds neither the scene's field, its probes
nor its lamps, and a post pass relighting the frame would light what is
already lit. The names were added after shaders existed, so a shader that
already used `skyVisibility`, `skyOcclusion` or `localLight` as a name of its
own still compiles and reads its own value. A shader that calls none of them
is unchanged.

What they cost, measured in `cave_water_probe` with `FLOPTLE_GPU_TIMING=1`
(2560x1440 on an RTX 4060, the water filling the frame under an overhang,
beside a lamp): `skyVisibility` where the scene has SDF AO and a probe volume
about 0.9 ms a frame, `localLight` about 0.4 ms more; `skyVisibility` falling
back in a scene with neither, or `skyOcclusion` itself, about 2.3 ms. A pool
covers far less of a real frame than that, and the cone's cost grows with
what its rays pass near (a terrain volume costs more per step than the
probe's blobs and one box).

Where nothing is within reach the cone is nearly free. The guard in
`crates/floptle-render/tests/sky_occlusion_costs_little_in_the_open.rs` draws
a 1280x720 frame of open sea inside a terrain volume, with a row of collider
boxes far off, and holds `skyOcclusion(worldPos, up, 0.05)` to within 0.1 ms
of the same shader without it (on an RTX 4060, about 0.02 ms with one
terrain volume alone and 0.08 ms with eight boxes, where it was 0.4 and
0.9 ms). What is left grows with how many field volumes and collider
proxies the scene has, since every pixel still checks each one's bound
once: with all 32 of each in use it is still 0.7 to 1 ms, about a fifth
of what it was.
At a reach that gets to the bed the rays march, as under cover.

Shallow water by a shore is the harder case: the bed is within reach, and
collider proxies stand around. `sky_occlusion_by_a_beach.rs` draws a
generated beach with thirty proxies from eye level and from 18 units up, and
holds `skyOcclusion(worldPos, up, 24)` to within nine times the cost of six
`fieldDistance` reads on the same frame (it measures 4 to 7 times on an RTX
4060, where it was 17 to 23). Three quarters to nine tenths of that sea is
settled by the two reads above the point; what is left marches, mostly
water within reach of the land, the overhang and the proxies. The same file
checks the answers against the four rays marched with no early outs at all:
within 0.15 everywhere, and within 0.02 on all but about one pixel in a hundred thousand,
where a march started past a stretch already proved clear samples its
penumbra at other places.

**The sky cache.** Where nearly every pixel of a sea is near a collider
proxy (a beach full of crew, crates, a dock and boats), the early outs
settle little and the cone marches. The renderer can instead keep the
cone's answer in a grid round the camera (`crates/floptle-render/src/sky_cache.rs`):
four nested cubes of 48 cells, 1 to 8 units across, each cell holding the
cone along the six axis directions, refilled on the GPU only where
something changed (a scroll, an edit, a volume or blob that moved, a proxy
that came to rest or started moving), never more than a budget of 2048
cells a frame, so even starting again costs no frame more than any other.
One view keeps a cache (the first to ask for it); any other camera's
passes march, as without it. A pixel then reads the eight cells round it. It answers one reach (calls at any
other reach march), holds the terrain, the volumes, the blobs and the
proxies that have held still for half a second (still against where they
were baked in, so a slow drift adds up and is caught); a proxy that moves is read
per pixel through a short-range term instead, approximate by design. A
scene with Field Shapes is not cached. Where a cell centre sits too near
matter for its own rays (just under a plank, inside rock) it is not read,
and where too few of the eight can answer the op marches, so cover does not
leak. Cover's edges come out softer than four hard rays: on the beach the
mean difference from the march is under 0.01 and 95% of the sea is within
0.03. It is off by default, so a project looks exactly as it did; a
scene turns it on with the Lighting node's **sky cache reach** (the
reach its shaders pass, 0 = off), and a script with `skyCacheReach` on
the Lighting node's `Light` component (`env.skyCacheReach` in the API
reference). `sky_occlusion_from_the_cache.rs` holds its
answers against the march (still terrain, a thin plank, the crowded beach,
a deck pushed along) and its cost against six field reads: no more than
two and a half times with the camera still, where the march on the crowded
beach costs six to eight times, and no more than three and a quarter times
with the camera walking, the refills of the cells it walks into counted in.
The fill shades the cells due side by side, a GPU lane for each of a cell's
six cones, so a frame's few hundred cells cost about as long as one cone
takes to march.

### 4.5 Moving the surface: `output offset`

A surface shader can move the geometry it is on. `output offset` is a `vec3`
added to each vertex, in the node's own space at world scale (the space
`objectPos` is in), so `normal * 0.1` pushes the surface out a tenth of a unit
however the node is scaled. Flesh that breathes, a flag that ripples, a heart
that throbs, with nothing else set up:

```
shader flesh {
  stage fragment
  uniform swell: float = 0.08
  let beat = sin(time * 5.0) * 0.5 + 0.5
  output color = vec4(litSurface(vec3(0.6, 0.15, 0.2)), 1)
  output offset = normal * fbm(objectPos * 2.0) * beat * swell
}
```

It runs once per vertex, before the vertex is placed, so it can read only what
a vertex has: `objectPos`, `normal` (in the same space as the offset), `uv`,
`time`, `instanceColor`, the shader's uniforms, and math, noise, colour and sdf
functions. It can also `sample` a texture slot, which reads the texture's
largest level (a vertex has no neighbours to choose a smaller one with), so a
height map can displace a surface:

```
shader dunes {
  stage fragment
  texture height = "art/dunes_height.png"
  output color = vec4(litSurface(vec3(0.8, 0.7, 0.5)), 1)
  output offset = normal * sample(height, uv).r * 0.5
}
```

The surface moves only at its vertices, so a height map needs a mesh with
enough of them to show its detail. The other texture ops, the screen and the
engine's lighting are per pixel; the checker refuses them in an offset and says
why. `let`s the colour reads are not restricted, only the ones the offset reads.

- **`objectPos` in the colour stays where it was.** The colour half reads the
  position before the move, so a pattern stays stuck to the surface while it
  heaves instead of sliding across it.
- **The surface moves after skinning.** A rigged mesh wearing the shader keeps
  GPU skinning, and the offset is added to the posed vertex.
- **The depth prepass and the sun shadow map follow the moved surface.**
- **Lighting uses the unmoved normal.** A bulge is lit as if it were not
  there. Bend the normal yourself with `litSurface(albedo, n)` (§4.4) where it
  matters.
- **What does not follow:** a mesh collider, the distance-field shadow a
  collidable model casts, and the selection outline all keep the unmoved
  shape.

The ◈ graph shows `offset` as a second port on the output node; unwiring it
removes it.

### 4.6 A surface a script moves: `mesh.update` and water's vertex colours

`output offset` moves vertices by a rule. When the *data* moves (a water
surface following a simulation, cloth, a cable's tube) the script rewrites the
mesh instead, and the shader reads what it wrote through `vertexColor`.

```lua
-- once
local sheet = mesh.build{ positions = p, indices = i, colors = c, dynamic = true, indexCapacity = most }
node.model = sheet
node:setMaterial{ shader = "shaders/water.flsl" }

-- whenever it changes
mesh.update(sheet, { positions = p2, colors = c2, indices = wetNow })
```

- **`dynamic = true`** at the build is what allows it. The engine keeps the
  mesh's vertices, so an update gives only what changed: any of `positions`,
  `normals`, `uvs`, `colors`, `indices`, as lists or buffers. Normals the
  engine worked out at the build are worked out again when the surface moves;
  normals a script gave are kept until it gives new ones.
- **The vertex count is fixed; the triangle count is not.** `indices` may be
  any length up to `indexCapacity` (the count at the build unless given), or
  empty for a sheet that is dry for now. A surface whose cells wet and dry
  keeps one vertex per grid point and changes only its triangles: no
  degenerate quads, and no fill spent on water that is not there.
- **Nothing is allocated and nothing is rebound.** The values are written
  into the mesh's own vertex, index and colour storage: the name, the node,
  the material and its shader binding all stay, and `perf.counts()`'s
  `scriptMeshes` does not move. Updates of one mesh in one frame are one
  write. A 49 × 49 sheet's positions and colours, from buffers, cost about
  0.1 ms of script time, less than building it.
- **It shows in the frame it was made in.** Scripts run, the driver writes,
  the frame is drawn. Until the write the mesh draws what it held, so there
  is never a frame with neither.
- A count that does not fit (a list for another vertex count, more indices
  than the capacity, colours for a mesh built without any) raises at the
  call, naming the mesh and the list, and changes nothing.

**Water's surface arrives with its data.** `water.surface(id, { colors = true })`
adds per-vertex colours in the layout a water shader wants:

| lane | holds | scale |
|---|---|---|
| `vertexColor.r` | the water's depth over its bed | metres / 16 (16 m and deeper is 1) |
| `vertexColor.g`, `.b` | its flow along the parent's x and z | m/s / 4 about 0.5: 0.5 is still, 0 and 1 are −4 and +4 m/s |
| `vertexColor.a` | foam | 0 glassy … 1 white water |

For water the engine simulates (`shape = "sim"`) these are the solver's own:
its depth, its velocity, and foam where the flow runs faster than its own
waves (a Froude number past about 1) and at the lip and foot of every fall.
For a lake or a heightfield the depth is measured down to the ground and the
flow is the volume's `current`. For a river (`shape = "ribbon"`) the depth is
its bed's, shallowing to the banks, the flow is its current down the channel
at each point, and `uv` is metres down the channel (`uv.x`) and across it
from the middle (`uv.y`), so ripples scroll along the flow by `uv.x`. In the
shader:

```
let depth = vertexColor.r * 16
let flow  = (vertexColor.gb - 0.5) * 8      // m/s along x and z
let foam  = vertexColor.a
```

`fixed = true` makes every grid point a vertex, wet or dry, in the same order
each time, and marks the answer `dynamic` with room for every cell, so the
same call feeds `mesh.build` once and `mesh.update` after. `buffers = true`
hands the arrays over as buffers. `water.surfaceChanged(id)` says whether the
surface is different from the one last taken, so a still lake costs nothing:

```lua
local opts = { fixed = true, colors = true, buffers = true }
local sheet = mesh.build(water.surface(id, opts))
function update(node, dt)
  if water.surfaceChanged(id) then
    mesh.update(sheet, water.surface(id, opts))
  end
end
```

### 4.7 The water's own waves: `waterSwell`

A body of water can carry a swell: a list of Gerstner waves the solver floats
things on (`water.setSwell`, or a Water Volume's swell in the Inspector; see
the scripting reference, §22a). A shader on that water's surface reads the
same waves from the volume, rather than typing them again and hoping the two
stay in step:

```
shader sea {
  stage fragment
  let n = waterSwellNormal(objectPos)
  output color = vec4(litSurface(vec3(0.05, 0.25, 0.35), n), 1)
  output offset = waterSwell(objectPos)
}
```

- **`waterSwell(p)`** is how far the swell has moved the point of the still
  surface at `p`, a `vec3` in the space `output offset` takes. Give it
  `objectPos`. It is the full Gerstner motion, up and along the wave, so
  crests sharpen as the solver's do.
- **`waterSwellNormal(p)`** is the surface's normal there, in the same space
  as `normal`: the node's in an offset, the lit one in the colour. It is exact
  per pixel, however coarse the mesh.
- **Which water.** The Water Volume the node is or is under; else the
  declared water lying on the node or one above it, whichever's surface the
  node is nearest; or the one `water.bindSwell(node, water)` names. On no
  water, or still water, `waterSwell` is zero and `waterSwellNormal` is the
  mesh's normal, so the shader draws a flat sea rather than failing.
- **The same clock as the physics.** The waves run on the simulation's time,
  not `time`, and are drawn at the moment the frame's bodies are drawn at.
  Paused, they hold.
- **What it costs.** A loop over the volume's waves (16 at most) per vertex
  for the offset, and per pixel for the normal. A shader that calls neither
  pays nothing; one that does adds 624 bytes to its material's parameters,
  rewritten each frame while the game plays.
- Both are fragment-stage ops, and the two engine ops an `output offset` may
  call. They are functions rather than raw uniforms because a shader has no
  loops to sum a wave list with.

## 5. Materials reference a compiled shader

A **material** binds a compiled shader plus its **param block** (uniform values,
texture slots, tiling). Many materials can share one shader with different params;
changing a param is a uniform write, not a recompile. Full design and the RON
shape live in [`./materials-and-textures.md`](./materials-and-textures.md).

**Uniform arrays.** A surface shader takes a list a script fills, as a screen
shader does ([`./post-processing.md`](./post-processing.md)), with the same
syntax: `uniform lights: vec4[4]` declares one, `lights[i]` reads an element in
the colour and in an `output offset`, and the index is any number, rounded down
and held inside the array.

```
shader lamps {
  stage fragment
  uniform lights: vec4[4]          // xyz = position, w = reach, from the script
  let d0 = length(worldPos - lights[0].xyz) / lights[0].w
  let d1 = length(worldPos - lights[1].xyz) / lights[1].w
  output color = litSurface(vec3(0.8), normal) + vec3(1.0, 0.8, 0.5) * saturate(1 - min(d0, d1))
}
```

```lua
wall:setShaderParam("lights", { {x, y, z, r}, {x2, y2, z2, r2} })
wall:material("Head#2"):setShaderParam("lights", { {x, y, z, r} })  -- one part
```

The element type is `float`, `vec2`, `vec3` or `vec4`; an array is 1 to 64
long, and a shader's arrays hold at most 256 elements between them. Every
element starts at zero and has no Inspector row; a script passes a list of
numbers for a `float[n]` or a list of `{x, y, z, w}` lists, and lanes and
elements it leaves out are zero. The list lands on the node's Material (on a
model with no node Material, on every part wearing a shader), or on one part
through its handle. Writing it every frame is one uniform buffer write. A sky
or a distance-field shader cannot declare one: their knobs ride the engine's
shared globals.

**Limits.** A surface shader exposes up to 128 uniforms (so do screen and UI
shaders; a sky or a distance-field shader, 32) and 8 texture slots. A uniform
is one 16-byte lane of the material's block, which is sized to the shader, so
a shader with few pays for few; at the most it holds, every uniform, slot,
array element and the water's swell, a block is 7,024 bytes, under half the
16 KiB a browser guarantees. One uniform too many is an error at the line that
declares it, naming how many the shader declares. Each slot
is a texture and a sampler in the fragment stage, on top of the 16 textures and
13 samplers the engine binds there for its own lighting (shadows, the terrain
palette, the surface's maps, the field, GI, the sky, reflections). Desktop GPUs
are asked for room for all 8; a GPU that offers only wgpu's floor of 16 sampled
textures per stage, as many browsers do, has room for none, and a textured
material draws its fallback look there. The editor's Console and `floptle
check` name the numbers when a shader does not fit (`Raster::flsl_fits`), rather
than leaving it to fail pipeline validation.

```
material "lava.ron" ─▶ shader "plasma.flsl" (compiled WGSL)
                    └▶ params { time: <driven>, palette: "sunset", tex: lava.png ×3 }
```

## 6. Editor UX

- **Graph editor** — drag nodes from a categorized palette, wire typed ports
  (type-checked, colored by `PortType`), edit inline constants. Same dark /
  high-contrast / retro theme as the rest of the editor (VISION §6).
- **Open in VSCode** — a button at the top of the graph prints the current IR to
  `.flsl` and opens it in VSCode at the project root (ADR-0011). Edit with AI or
  by hand; on save the graph re-syncs from the file.
- **Live preview** — a preview viewport (quad, mesh, or a small raymarch volume)
  recompiles on edit and shows the result immediately; naga errors surface inline
  on the offending node / `.flsl` line.

## 7. Out of scope (day one)

- Full **GLSL/HLSL feature parity** — we ship a usable subset and grow the stdlib.
- Geometry/tessellation/mesh shaders, arbitrary compute kernels authored in-graph
  (the renderer's compute passes are hand-written for now).
- Multi-pass shader *graphs* spanning render targets — that's the render graph's
  job ([`./renderer.md`](./renderer.md) §1), not a single shader's.

If a node doesn't help make something nobody's seen, it waits.
