//! A node's surface look — the artist-facing material.
//!
//! Plain data (no GPU here): the renderer reads a [`Material`] component off an
//! entity and packs it into its instance stream. The property set is tuned for a
//! customizable PS1/PS2/N64 aesthetic — a base color, an emissive glow, a cheap
//! Blinn-Phong specular (color + shininess + strength), a rim/fresnel edge term,
//! an **unlit** (fullbright/flat) toggle, and an ambient-light multiplier.

/// How a texture binding tiles across a surface — per binding (this material's
/// use of the image), while wrap/filter stay per-texture settings. The
/// "drag on and tile, no shader required" block (proposal §8).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tiling {
    /// Transform the mesh UVs: `count` repeats across the 0..1 span, scrolled
    /// by `offset`, rotated by `rotation` degrees around the UV center.
    /// `antitile` (0..1, 0 = off) hides the repeat: see [`Tiling::antitile`].
    Uv { count: [f32; 2], offset: [f32; 2], rotation: f32, antitile: f32 },
    /// Project from the three object axes and blend by the surface normal —
    /// clean tiling on shapes with stretched or absent UVs. `scale` = tile
    /// size in object units, `blend` = axis-edge sharpness. `antitile` as for
    /// [`Uv`](Tiling::Uv).
    Triplanar { scale: f32, blend: f32, antitile: f32 },
}

impl Tiling {
    pub fn uv() -> Self {
        Tiling::Uv { count: [1.0, 1.0], offset: [0.0, 0.0], rotation: 0.0, antitile: 0.0 }
    }
    pub fn triplanar() -> Self {
        Tiling::Triplanar { scale: 1.0, blend: 4.0, antitile: 0.0 }
    }

    /// How much the tile's repeat is hidden, 0..1 (0 = the plain tile,
    /// exactly as before the setting existed).
    ///
    /// Above 0 the surface is laid with hexagons about a tile across, each
    /// reading the tile at its own random offset and turned by up to
    /// ±180° × `antitile`, blended across their edges (hex tiling, Mikkelsen
    /// 2022). Three texture reads where there was one, for each map the
    /// material has. The normal map's bumps turn with the colour. The cost is
    /// paid only by materials that turn it on.
    pub fn antitile(&self) -> f32 {
        match *self {
            Tiling::Uv { antitile, .. } | Tiling::Triplanar { antitile, .. } => antitile,
        }
    }
}

/// Which lighting model a surface answers to.
///
/// Two models, not one, because the engine serves two looks equally
/// (the engine roadmap): a stylised/retro surface wants a highlight it can
/// dial by hand, and a realistic one wants a highlight that falls out of a
/// measured roughness. Neither is a degraded version of the other, so neither is
/// simulated with the other's knobs.
///
/// **A normal map, an AO map and the retro flags apply to both** — they describe
/// the surface, not the shading model. Only roughness and metallic are
/// [`Physical`](Shading::Physical)-only, because only there do they mean
/// anything.
/// How a surface's alpha is drawn.
///
/// The pass a surface is drawn in comes from this and nothing else: a
/// material's `alpha` below 1 fades it only when it blends. A node's Tint can
/// still fade anything, which is a fade of the node, not the material.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlendMode {
    /// Solid: alpha, the material's and its picture's, is ignored.
    Opaque,
    /// Solid with holes: texels whose alpha is below
    /// [`Material::alpha_cutoff`] are not drawn. What every surface did before
    /// there was a choice, so it is the default.
    #[default]
    Cutout,
    /// See-through: alpha blends the surface over what is behind it.
    Blend,
}

impl BlendMode {
    /// The setting a material made before there was one meant: below full
    /// opacity it blended, otherwise its cutoff decided whether it had holes.
    pub fn implied_by(alpha: f32, alpha_cutoff: f32) -> Self {
        if alpha < 1.0 {
            BlendMode::Blend
        } else if alpha_cutoff <= 0.0 {
            BlendMode::Opaque
        } else {
            BlendMode::Cutout
        }
    }

    /// The name `setMaterial{ blend = … }` and the scene format use.
    pub fn name(self) -> &'static str {
        match self {
            BlendMode::Opaque => "opaque",
            BlendMode::Cutout => "cutout",
            BlendMode::Blend => "blend",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "opaque" => Some(BlendMode::Opaque),
            "cutout" | "mask" | "clip" => Some(BlendMode::Cutout),
            "blend" | "transparent" => Some(BlendMode::Blend),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shading {
    /// Blinn-Phong: `specular` colour, a `shininess` exponent and a strength,
    /// all set by hand. Every material authored before v0.43 is this, and the
    /// default, so no existing scene changes look.
    #[default]
    Classic,
    /// Metal-rough (Cook-Torrance GGX): `roughness` and `metallic` describe the
    /// microsurface and the specular colour follows from them — white-ish for a
    /// dielectric, the base colour itself for a metal.
    Physical,
}

impl Shading {
    /// The spelling used in scene files and in Lua (`shading = "physical"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Shading::Classic => "classic",
            Shading::Physical => "physical",
        }
    }
    /// Parse [`as_str`](Self::as_str). `None` for anything else, so a caller can
    /// report the typo rather than silently pick a model.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "classic" | "blinnPhong" | "blinn_phong" => Some(Shading::Classic),
            "physical" | "pbr" | "metalRough" | "metal_rough" => Some(Shading::Physical),
            _ => None,
        }
    }
}

/// How glass bends the view through it ([`Material::refraction`]).
///
/// Light bends going into glass and again coming out of it, and which way it
/// leaves depends on the shape of the far side: a pane's back face is parallel
/// to its front, so the view leaves heading the way it came and the room
/// behind shows straight through; a ball's back face curves the other way, and
/// the ball is a lens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Refraction {
    /// Whatever the project's Glass setting says (Project Settings → Rendering).
    /// The default, so a project's glass changes together.
    #[default]
    Project,
    /// Read the shape from the surface itself, pixel by pixel: a flat surface
    /// is a sheet and shows straight through, a curved one is a lens, and
    /// [`thickness`](Material::thickness) says how much glass is behind the
    /// curve, so a thin-walled beaker stays nearly clear while a solid ball
    /// turns the room upside down. Works on any mix of panes and vessels in
    /// one mesh.
    Auto,
    /// A solid that bends the view once and keeps it bent all the way to the
    /// scene behind. What glass did before the setting existed.
    Solid,
    /// A sheet, always: what is behind shows straight through, shifted by no
    /// more than `thickness`, whatever the surface's shape.
    Thin,
}

impl Refraction {
    /// The spelling used in scene files, Project Settings and Lua
    /// (`setMaterial{ refraction = "auto" }`).
    pub fn as_str(self) -> &'static str {
        match self {
            Refraction::Project => "project",
            Refraction::Auto => "auto",
            Refraction::Solid => "solid",
            Refraction::Thin => "thin",
        }
    }
    /// Parse [`as_str`](Self::as_str). `None` for anything else, so a caller
    /// can report the typo instead of quietly choosing for it.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "project" | "default" => Some(Refraction::Project),
            "auto" | "automatic" => Some(Refraction::Auto),
            "solid" | "lens" => Some(Refraction::Solid),
            "thin" | "sheet" | "pane" => Some(Refraction::Thin),
            _ => None,
        }
    }
    /// This material's choice with the project's filled in. A project that
    /// itself says `Project` (which means nothing at that level) reads as
    /// `Auto`.
    pub fn under(self, project: Refraction) -> Refraction {
        match (self, project) {
            (Refraction::Project, Refraction::Project) => Refraction::Auto,
            (Refraction::Project, p) => p,
            (m, _) => m,
        }
    }
}

/// The PS1/N64-era rendering artefacts, per material.
///
/// These are **deliberate** — the era's hardware limits, offered as choices. All
/// four are off by default and each is independent: a wall can affine-map its
/// texture without jittering, a character can jitter without dithering.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Retro {
    /// Snap the vertex to a screen-space grid of this many steps across the
    /// viewport — the PS1's integer vertex coordinates, and the "wobble" of
    /// geometry near the camera. `0` = off. Typical: 80–320 (lower = coarser).
    pub jitter: f32,
    /// Interpolate UVs **without** the perspective divide — the era's warping,
    /// swimming textures on large near-camera polygons. Correct perspective is
    /// the default.
    pub affine_uv: bool,
    /// Light per vertex and interpolate the result, instead of lighting per
    /// pixel. Highlights become faceted and slide across a face as it turns —
    /// the Gouraud look. Normal maps are ignored while this is on (there is no
    /// per-pixel normal to map).
    pub vertex_lit: bool,
    /// Render partial opacity as an ordered 4×4 dither of fully-opaque pixels
    /// instead of blending — the era's screen-door transparency. Keeps the
    /// surface in the opaque pass, so it needs no sorting and never shows the
    /// sky through the hill behind it.
    pub dither_alpha: bool,
    /// Take **none** of the project's artefacts (Project Settings → Rendering).
    /// The surface then shows exactly what is set above and nothing else.
    ///
    /// The escape hatch a project-wide setting needs: a game can ask for the
    /// whole world to wobble and still hold one thing steady — a first-person
    /// weapon, a screen-facing card, a sky shell whose seams the snap would
    /// tear open.
    pub exempt: bool,
}

impl Retro {
    /// Is any artefact asked for? All-off is the default and costs nothing.
    pub fn any(&self) -> bool {
        self.jitter > 0.0 || self.affine_uv || self.vertex_lit || self.dither_alpha
    }

    /// This material's artefacts once the project's are folded in.
    ///
    /// The rule, in one place because it is the kind of rule that otherwise
    /// gets written twice and drifts:
    ///
    /// * [`exempt`](Self::exempt) takes nothing — the material stands alone.
    /// * A jitter the material asked for wins; `0` means "whatever the project
    ///   says", so an untouched material follows the project and a material
    ///   that was dialled in by hand keeps the number that was dialled.
    /// * The three switches are ORs. A project switch turns the whole world on;
    ///   a material switch still turns itself on inside a project that left it
    ///   off.
    ///
    /// With an all-default project this returns `self` unchanged, so nothing
    /// that exists today shades differently.
    pub fn under(self, project: Retro) -> Retro {
        if self.exempt {
            return self;
        }
        Retro {
            jitter: if self.jitter > 0.0 { self.jitter } else { project.jitter.max(0.0) },
            affine_uv: self.affine_uv || project.affine_uv,
            vertex_lit: self.vertex_lit || project.vertex_lit,
            dither_alpha: self.dither_alpha || project.dither_alpha,
            exempt: false,
        }
    }
}

/// A multiplier over whatever this node already draws.
///
/// A [`Material`] replaces: every part of a model draws with it. A Tint leaves
/// the model's own materials and textures alone and multiplies over the result —
/// the tool for a hit flash, a team colour, a selection highlight, a placement
/// ghost, a fade-out. White at full alpha is the identity; a Tint put back to
/// the identity is dropped rather than stored.
///
/// A multiply can only take light away, so a team colour on a mid-toned model
/// would read as grey. A Tint therefore also carries the two knobs that add
/// light, and neither replaces anything:
///
///   * [`rim`](Self::rim) — an additive fresnel edge in its own colour, visible
///     on dark and bright costumes alike.
///   * [`ambient`](Self::ambient) — a multiplier on this node's ambient term.
///
/// The rim lane is singular: a Tint's rim supersedes a Material's rather than
/// blending with it. Imported glTF carries no rim, so this only arises when
/// both are authored on purpose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tint {
    /// Multiplied into the surface's colour, after everything else has decided
    /// what that colour is.
    pub color: [f32; 3],
    /// …and into its opacity, so fading a whole model out is one number rather
    /// than one per material.
    pub alpha: f32,
    /// An additive fresnel edge, in its own colour — see the note above on why
    /// a multiply alone could not do this component's main job. Black (the
    /// default) with `rim_strength` 0 is no rim.
    pub rim: [f32; 3],
    /// How strong that edge is. 0 = none, and the rim lane is left alone
    /// entirely, so a node that does not ask for one keeps whatever its own
    /// material had.
    pub rim_strength: f32,
    /// Multiplier on this node's ambient term. 1.0 changes nothing; above 1
    /// lifts the surface out of the room's shadow, which is what a Material
    /// with nothing but `ambient: 1.6` on it was always being used for.
    pub ambient: f32,
    /// A glow over whatever the node draws, in its own colour, replacing the
    /// surface's own emissive while `emissive_strength` is above 0. 0 (the
    /// default) leaves every part's own glow alone.
    pub emissive: [f32; 3],
    pub emissive_strength: f32,
}

impl Default for Tint {
    fn default() -> Self {
        Self {
            color: [1.0, 1.0, 1.0],
            alpha: 1.0,
            rim: [0.0, 0.0, 0.0],
            rim_strength: 0.0,
            ambient: 1.0,
            emissive: [0.0, 0.0, 0.0],
            emissive_strength: 0.0,
        }
    }
}

impl Tint {
    /// Does this tint do nothing? White at full opacity, no rim and the room's
    /// own ambient — every lane at the value that leaves the surface as it was.
    pub fn is_identity(&self) -> bool {
        self.color == [1.0, 1.0, 1.0]
            && self.alpha >= 1.0
            && self.rim_strength == 0.0
            && self.ambient == 1.0
            && self.emissive_strength == 0.0
    }

    /// Apply it to a colour + alpha, in place.
    ///
    /// The colour half only — this is what the paths that carry nothing BUT a
    /// colour get (the 2D lighting G-buffer's tint lane, for one). The lanes
    /// that need a rim or an ambient use [`apply_light`] alongside it.
    pub fn apply(&self, rgba: &mut [f32; 4]) {
        rgba[0] *= self.color[0];
        rgba[1] *= self.color[1];
        rgba[2] *= self.color[2];
        rgba[3] *= self.alpha;
    }

    /// This tint's rim over the one a surface already had.
    ///
    /// Returns rather than writing through a reference because the renderer
    /// keeps a rim's colour and its strength in two lanes of two different
    /// arrays — and `floptle-core` sits under the renderer and should not know
    /// that anyway. The caller does the assigning.
    ///
    /// A `rim_strength` of 0 gives the surface's own rim back untouched rather
    /// than black: "I did not ask for a rim" and "I asked for no rim" have to
    /// stay different, or every tinted node would quietly strip the rim off its
    /// own material. Above 0 this one wins outright — the lane is singular, as
    /// the note on the struct explains.
    pub fn rim_over(&self, rim: [f32; 3], strength: f32) -> ([f32; 3], f32) {
        if self.rim_strength > 0.0 {
            (self.rim, self.rim_strength)
        } else {
            (rim, strength)
        }
    }

    /// This tint's ambient multiplier over the one a surface already had. A
    /// multiply, so a node's own `ambient` and a tint's compose rather than one
    /// silently discarding the other.
    pub fn ambient_over(&self, ambient: f32) -> f32 {
        ambient * self.ambient
    }
}

/// A script's `setMaterial{...}` on a model that has no node Material: the
/// keys it named and their values, laid over each part's own material when
/// the part is drawn (a component).
///
/// A whole node Material supersedes every part's look, textures, cut-out
/// alpha and shader included, so `setMaterial{ color = … }` on an imported
/// plant used to draw it in one flat colour with no leaves, and on a prefab
/// whose parts wear a custom shader it lost the shader's textures. A patch
/// changes only what it names; everything else stays the part's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaterialPatch {
    /// Holds the values; only the fields `keys` names are read.
    pub mat: Material,
    /// The `setMaterial` keys given so far, in the order first given.
    pub keys: Vec<String>,
}

impl MaterialPatch {
    /// `base` with this patch's keys laid over it.
    pub fn over(&self, base: &Material) -> Material {
        let mut m = base.clone();
        for k in &self.keys {
            m.take_key(&self.mat, k);
        }
        m
    }

    /// Does the patch name `key`?
    pub fn names(&self, key: &str) -> bool {
        self.keys.iter().any(|k| k == key)
    }
}

impl Material {
    /// Copy the field(s) `setMaterial` key `key` writes from `src`. An unknown
    /// key copies nothing. The key list is the scripting API's
    /// (`MATERIAL_KEYS` in floptle-script), and a test there keeps the two in
    /// step.
    pub fn take_key(&mut self, src: &Material, key: &str) -> bool {
        match key {
            "color" => self.color = src.color,
            "emissive" => self.emissive = src.emissive,
            "emissiveStrength" => self.emissive_strength = src.emissive_strength,
            "specular" => self.specular = src.specular,
            "shininess" => self.shininess = src.shininess,
            "specularStrength" => self.specular_strength = src.specular_strength,
            "rim" => self.rim = src.rim,
            "rimStrength" => self.rim_strength = src.rim_strength,
            "unlit" => self.unlit = src.unlit,
            "fog" => self.fog = src.fog,
            "ambient" => self.ambient = src.ambient,
            "alpha" => self.alpha = src.alpha,
            "alphaCutoff" => self.alpha_cutoff = src.alpha_cutoff,
            "blend" => self.blend = src.blend,
            "doubleSided" => self.double_sided = src.double_sided,
            "surfaceDepth" => self.surface_depth = src.surface_depth,
            "texture" => self.texture = src.texture.clone(),
            "cell" => self.cell = src.cell,
            "sheetCols" => self.sheet_cols = src.sheet_cols,
            "sheetRows" => self.sheet_rows = src.sheet_rows,
            "slice" => self.slice = src.slice,
            "normalMap" => self.normal_map = src.normal_map.clone(),
            "normalStrength" => self.normal_strength = src.normal_strength,
            "roughnessMap" => self.roughness_map = src.roughness_map.clone(),
            "roughness" => self.roughness = src.roughness,
            "metallicMap" => self.metallic_map = src.metallic_map.clone(),
            "metallic" => self.metallic = src.metallic,
            "occlusionMap" => self.ao_map = src.ao_map.clone(),
            "occlusionStrength" => self.occlusion_strength = src.occlusion_strength,
            "emissiveMap" => self.emissive_map = src.emissive_map.clone(),
            "reflectivity" => self.reflectivity = src.reflectivity,
            "transmission" => self.transmission = src.transmission,
            "ior" => self.ior = src.ior,
            "thickness" => self.thickness = src.thickness,
            "refraction" => self.refraction = src.refraction,
            "sway" => self.sway = src.sway,
            "backlight" => self.backlight = src.backlight,
            "nearFadeStart" => self.near_fade[0] = src.near_fade[0],
            "nearFadeEnd" => self.near_fade[1] = src.near_fade[1],
            "shading" => self.shading = src.shading,
            "jitter" => self.retro.jitter = src.retro.jitter,
            "affineUv" => self.retro.affine_uv = src.retro.affine_uv,
            "vertexLit" => self.retro.vertex_lit = src.retro.vertex_lit,
            "ditherAlpha" => self.retro.dither_alpha = src.retro.dither_alpha,
            "retroExempt" => self.retro.exempt = src.retro.exempt,
            _ => return false,
        }
        true
    }
}

/// The surface look attached to a node (a component). Default is a plain white
/// matte — applying it changes nothing until the artist dials in properties.
#[derive(Clone, Debug, PartialEq)]
pub struct Material {
    /// A base-color texture (project-relative path), sampled over the shape and
    /// multiplied by `color`. `None` = use the shape's own texture / flat color.
    pub texture: Option<String>,
    /// Base color tint (multiplies any texture).
    pub color: [f32; 3],
    /// Emissive color and its strength (glow that ignores lighting).
    pub emissive: [f32; 3],
    pub emissive_strength: f32,
    /// Specular highlight color, its Blinn-Phong exponent, and strength.
    pub specular: [f32; 3],
    pub shininess: f32,
    pub specular_strength: f32,
    /// Rim/fresnel edge color and strength.
    pub rim: [f32; 3],
    pub rim_strength: f32,
    /// Ignore scene lighting entirely (flat fullbright — the classic retro look).
    pub unlit: bool,
    /// Whether the scene's fog reaches this surface. `true` (fogged) is the
    /// default and is what every surface did before there was a choice.
    ///
    /// Turning it off exempts the surface from both fog modes — the distance
    /// ramp and the marched volumetric layer — so it draws at its own colour
    /// however far away it is. What it is for: the things that are not really
    /// in the world at that distance. A first-person weapon sits a metre from
    /// the eye and a hundred metres from the level's origin; a sky shell or a
    /// backdrop card is painted at its own depth and greying it out fogs the
    /// horizon twice; a marker or an interface prop has to stay readable
    /// through the weather that is the point of the scene.
    ///
    /// Aerial perspective from a [`CelestialBody`](crate::CelestialBody)'s
    /// atmosphere is a separate effect with its own controls and is not
    /// affected — a planet seen from orbit still hazes.
    pub fog: bool,
    /// Multiplier on the scene ambient term (0 = pure black shadows).
    pub ambient: f32,
    /// Opacity (1 = fully opaque, 0 = invisible), multiplied by any
    /// base-color texture's own alpha. Read when [`blend`](Self::blend) is
    /// [`BlendMode::Blend`]; a solid surface is solid whatever it says.
    pub alpha: f32,
    /// How alpha is drawn: solid, solid with cut-out holes, or blended. Decides
    /// the pass the surface is drawn in.
    pub blend: BlendMode,
    /// The mode an opacity fade replaced ([`Material::fade_to`]), put back
    /// when the fade returns to full opacity. Runtime only; never saved.
    pub faded_from: Option<BlendMode>,
    /// Where a [`BlendMode::Cutout`] surface's texture alpha cuts it out:
    /// texels with less alpha than this are holes. `0.5` (the default) is what
    /// every surface has always done; a model's own MASK cutoff goes here as
    /// it was authored.
    pub alpha_cutoff: f32,
    /// Draw the back of each face as well as the front. `true` (the default) is
    /// what every surface has always done: nothing was culled. `false` hides a
    /// face seen from behind, as a model exported single-sided asks.
    pub double_sided: bool,
    /// Does this surface count as something the scene is seen through? A
    /// screen shader's `sceneSurfaceDepth` reads the nearest blended or
    /// refractive surface over each pixel: water, glass, ice. `true` (the
    /// default) is every material that is drawn see-through; a solid material
    /// is never one, whatever this says. `false` leaves the surface out, for
    /// what is drawn blended and is not a surface: a decal laid on the ground,
    /// a glow, a light shaft, a soft shadow card.
    pub surface_depth: bool,

    // --- The surface maps (v0.43). ------------------------------------------
    // Every one of these is `None`/neutral by default and its default binding is
    // the value that changes nothing: a flat normal, white roughness, white
    // metallic (× a 0 scalar), white occlusion. So a material that names no map
    // shades exactly as it did before, with no branch in the shader to get wrong.
    /// A tangent-space normal map (project-relative path). RGB = the perturbed
    /// normal, the usual `(0.5, 0.5, 1.0)` = flat. Works under both shading
    /// models; ignored when [`Retro::vertex_lit`] is on (no per-pixel normal).
    ///
    /// The tangent frame is derived per-pixel from screen-space derivatives, so
    /// this needs no tangent attribute on the mesh and works on geometry that
    /// could never carry one — SDF terrain, primitives, Model-tool meshes,
    /// tilemaps and skinned characters alike.
    pub normal_map: Option<String>,
    /// How far the normal map tilts the surface. `1` = as authored, `0` = flat,
    /// above 1 exaggerates. Negative flips the map's green channel, which is the
    /// one-click fix for a map authored in the other handedness (DirectX vs
    /// OpenGL) — the difference that makes lighting look inverted.
    pub normal_strength: f32,
    /// A roughness map — how blurred the reflection is, read from the **green**
    /// channel (so a glTF-style packed occlusion/roughness/metallic image drops
    /// straight in). Multiplied by [`roughness`](Self::roughness).
    /// [`Shading::Physical`] only.
    pub roughness_map: Option<String>,
    /// Microsurface roughness: `0` = mirror, `1` = fully diffuse.
    /// [`Shading::Physical`] only.
    pub roughness: f32,
    /// A metallic map, read from the **blue** channel (again matching glTF's
    /// packed layout). Multiplied by [`metallic`](Self::metallic).
    /// [`Shading::Physical`] only.
    pub metallic_map: Option<String>,
    /// `0` = dielectric (plastic, wood, stone: a white highlight over a coloured
    /// diffuse), `1` = metal (no diffuse at all; the highlight takes the base
    /// colour). Values between are for a transition, not a material.
    /// [`Shading::Physical`] only.
    pub metallic: f32,
    /// An ambient-occlusion map — baked contact shading, read from the **red**
    /// channel. Darkens ambient and indirect light only, never the key light,
    /// so it deepens crevices without turning a lit surface grey.
    pub ao_map: Option<String>,
    /// How much of the AO map to apply (`0` = ignore it, `1` = as authored).
    pub occlusion_strength: f32,
    /// An emissive map (project-relative path): where the surface glows, and in
    /// what colour. Multiplies [`emissive`](Self::emissive) ×
    /// [`emissive_strength`](Self::emissive_strength), so a lit console screen
    /// or a row of windows glows only where the picture says, on the same
    /// material as the hull around it. Unset binds white: the plain emissive
    /// colour everywhere, as before there was a map.
    pub emissive_map: Option<String>,
    /// How much of the environment this surface reflects — the sky, and
    /// whatever else the renderer captures into the environment map.
    ///
    /// `1.0` is the physically honest amount and the default: a mirror is
    /// `Shading::Physical` with `metallic = 1` and `roughness = 0`, and it
    /// reflects what is actually there. Turn it down to take the sheen off a
    /// surface that is reading too glassy; above 1 is a deliberate cheat that
    /// flatters a hero prop.
    ///
    /// Read only by [`Shading::Physical`]. The classic model has no Fresnel
    /// term to weight an environment by, so a project that never opted into
    /// physical shading is untouched by this.
    pub reflectivity: f32,
    /// **Glass**: how much light passes through this surface instead of
    /// stopping at it. `0` (the default) is a solid surface; `1` is clear glass.
    ///
    /// This is what a window, a bottle, a gem or a crystal ball is made of, and
    /// it is a different thing from [`alpha`](Self::alpha). Alpha fades a
    /// surface toward whatever is behind it — the surface gets weaker. This
    /// keeps the surface at full strength and lets the scene behind it come
    /// through *refracted*: bent by [`ior`](Self::ior), blurred by
    /// [`roughness`](Self::roughness), and coloured by the material's own
    /// `color`. A pane of glass still has its highlight, its reflection and its
    /// bright grazing edge; a pane at `alpha = 0.2` has almost none of them.
    ///
    /// The diffuse term fades out as this rises — light that passes through a
    /// surface is not also scattering off it.
    ///
    /// [`Shading::Physical`] only, and it needs the scene's **refraction** pass,
    /// which the renderer runs only when something in view actually asks for it.
    pub transmission: f32,
    /// Index of refraction: how sharply light bends on the way in. `1.0` does
    /// not bend at all (the scene behind shows through undistorted), `1.33` is
    /// water, `1.5` window glass, `1.8` a heavy crystal, `2.4` diamond.
    ///
    /// Above 1 this is the entire difference between a flat pane and a lens.
    pub ior: f32,
    /// How thick the glass is, in world units — how far the bent ray travels
    /// inside the material before it comes out the other side.
    ///
    /// It is what turns the index of refraction into an actual displacement:
    /// the same `ior` through a windowpane barely shifts what is behind it and
    /// through a solid ball throws it right across. Set it to roughly the size
    /// of the object.
    pub thickness: f32,
    /// How it bends the view through it: from the surface's own shape, as a
    /// sheet, or as a solid lens. By default whatever the project says; see
    /// [`Refraction`].
    pub refraction: Refraction,
    /// How far the game's wind bends this surface: the metres a point one
    /// metre above the node's origin moves in a 10 m/s wind, growing with the
    /// square of the height, so a stem stays rooted and its tip swings. `0`
    /// (the default) stands still. Grass, leaves, flags, a scatter field of
    /// plants: the wind is what `weather.addWind` declares, so the gust that
    /// carries the smoke is the gust that bends the grass.
    pub sway: f32,
    /// How much of the key light shining on the BACK of this surface comes
    /// through to the front, 0..1: a leaf, a petal, a paper lantern, a sail
    /// lit from behind. `0` (the default) is a surface light stops at.
    pub backlight: f32,
    /// Dissolve toward the camera: none of the surface is drawn nearer than
    /// `[0]` metres, all of it beyond `[1]`, and a share of its pixels that
    /// follows the distance between. A wall between the camera and what it
    /// looks at thins out of the way. It still casts its shadow. `[0, 0]`
    /// (the default) is off.
    pub near_fade: [f32; 2],
    /// Which lighting model this surface answers to.
    pub shading: Shading,
    /// Deliberate PS1/N64-era artefacts. All off by default.
    pub retro: Retro,

    /// A custom `.flsl` shader (project-relative path). `None` = the built-in
    /// look above. When set, the shader's
    /// exposed uniforms/texture slots (below) drive the surface; the fields
    /// above still feed it (`instanceColor`, `litSurface`'s specular/rim) and
    /// the base `texture` remains its `baseTexture()`.
    pub shader: Option<String>,
    /// Overrides for the shader's exposed uniforms (name → one vec4 slot,
    /// unused lanes zero). Absent names use the shader's declared defaults.
    pub shader_params: std::collections::BTreeMap<String, [f32; 4]>,
    /// The shader's uniform arrays (`uniform bodies: vec4[8]`), by name: the
    /// elements in order, a float or a short vector in the first lanes of
    /// each. Usually a script's to fill; an array with no entry is all zeros.
    pub shader_arrays: std::collections::BTreeMap<String, Vec<[f32; 4]>>,
    /// Texture bindings for the shader's declared slots (slot name → project-
    /// relative texture path). Absent slots bind a 1×1 white.
    pub shader_textures: std::collections::BTreeMap<String, String>,
    /// How the base `texture` tiles (`None` = plain mesh UVs, exactly as
    /// before). Applies to the built-in look and a shader's `baseTexture()`.
    pub tiling: Option<Tiling>,
    /// **Spritesheet**: the base `texture` is a `sheet_cols` × `sheet_rows` grid
    /// of frames and the surface draws exactly one of them — [`Material::cell`],
    /// row-major from the top-left. `0` in either dimension = not a sheet (the
    /// whole image, exactly as before), which is also how a texture's asset
    /// settings spell "no grid". Same field set and same cell order as a UI
    /// image, so one texture reads identically in a HUD and on a mesh.
    pub sheet_cols: u32,
    pub sheet_rows: u32,
    /// Which cell of the sheet this surface draws — the sprite-animation knob:
    /// step it per frame from a script (`setMaterial{ cell = n }` /
    /// `getcomponent("Material").cell`) or key it on a stepped property track.
    /// Clamped into the grid, so a walk-off shows the last frame, not garbage.
    pub cell: u32,
    /// A 9-slice border, in texture pixels: left, top, right, bottom. A Sprite
    /// wearing it stretches with its node's scale while its corners keep their
    /// size and its edges stretch one way only — a platform, a sign, a panel of
    /// any size from one small picture. All zero is off.
    pub slice: [f32; 4],
    /// Per-slot tiling for the shader's texture slots (absent = plain UVs) —
    /// honored by the stdlib `sample()` / `sampleTriplanar()` ops.
    pub shader_tiling: std::collections::BTreeMap<String, Tiling>,
    /// The project material this one follows (project-relative path, e.g.
    /// `materials/Brick.ron`), or `None` for a material of its own. Every
    /// other field is then a copy of that file, which the editor refreshes
    /// whenever the file changes — so one edit restyles everything using it.
    pub source: Option<String>,
}

impl Material {
    /// Set the opacity as a fade does. Fading a solid or cut-out surface below
    /// full opacity is asking to see through it, so it blends; brought back to
    /// full opacity, it draws as it did before the fade. A dithered surface
    /// fades by its dither and keeps its mode.
    pub fn fade_to(&mut self, alpha: f32) {
        self.alpha = alpha.clamp(0.0, 1.0);
        if self.alpha < 1.0 {
            if self.blend != BlendMode::Blend && !self.retro.dither_alpha {
                self.faded_from = Some(self.blend);
                self.blend = BlendMode::Blend;
            }
        } else if let Some(was) = self.faded_from.take()
            && self.blend == BlendMode::Blend
        {
            self.blend = was;
        }
    }
}

impl Default for Material {
    fn default() -> Self {
        Self {
            texture: None,
            color: [1.0, 1.0, 1.0],
            emissive: [0.0, 0.0, 0.0],
            emissive_strength: 0.0,
            specular: [1.0, 1.0, 1.0],
            shininess: 16.0,
            specular_strength: 0.0,
            rim: [0.0, 0.0, 0.0],
            rim_strength: 0.0,
            unlit: false,
            fog: true,
            ambient: 1.0,
            alpha: 1.0,
            blend: BlendMode::Cutout,
            faded_from: None,
            alpha_cutoff: 0.5,
            double_sided: true,
            surface_depth: true,
            normal_map: None,
            normal_strength: 1.0,
            roughness_map: None,
            roughness: 0.5,
            metallic_map: None,
            metallic: 0.0,
            ao_map: None,
            occlusion_strength: 1.0,
            emissive_map: None,
            reflectivity: 1.0,
            transmission: 0.0,
            ior: 1.5,
            thickness: 0.5,
            refraction: Refraction::Project,
            sway: 0.0,
            backlight: 0.0,
            near_fade: [0.0, 0.0],
            shading: Shading::Classic,
            retro: Retro::default(),
            shader: None,
            shader_params: std::collections::BTreeMap::new(),
            shader_arrays: std::collections::BTreeMap::new(),
            shader_textures: std::collections::BTreeMap::new(),
            tiling: None,
            shader_tiling: std::collections::BTreeMap::new(),
            sheet_cols: 0,
            sheet_rows: 0,
            cell: 0,
            slice: [0.0; 4],
            source: None,
        }
    }
}

impl Material {
    /// A plain matte material of the given base color.
    pub fn tinted(color: [f32; 3]) -> Self {
        Self { color, ..Self::default() }
    }

    /// The five surface maps in the order the renderer binds them:
    /// normal, roughness, metallic, occlusion, emissive. A `None` binds that
    /// slot's neutral default, so this is safe to call on any material.
    pub fn maps(&self) -> [Option<&String>; 5] {
        [
            self.normal_map.as_ref(),
            self.roughness_map.as_ref(),
            self.metallic_map.as_ref(),
            self.ao_map.as_ref(),
            self.emissive_map.as_ref(),
        ]
    }

    /// Does this material name any surface map? Used to decide whether a draw
    /// needs a combined texture set at all — a material with none keeps taking
    /// the plain single-texture path it always did.
    pub fn has_maps(&self) -> bool {
        self.maps().iter().any(Option::is_some)
    }

    /// The spritesheet grid, clamped to at least 1×1 — `(1, 1)` means "not a
    /// sheet" (the un-set spelling is a zero in either dimension).
    pub fn sheet(&self) -> (u32, u32) {
        (self.sheet_cols.max(1), self.sheet_rows.max(1))
    }

    /// Is the base texture sliced into more than one cell?
    pub fn is_sheet(&self) -> bool {
        let (c, r) = self.sheet();
        c * r > 1
    }

    /// The UV sub-rect `[min_u, min_v, max_u, max_v]` the current [`cell`](Self::cell)
    /// occupies — the whole texture `[0, 0, 1, 1]` when this isn't a sheet.
    /// Row-major from the top-left, matching `floptle_ui::ImageSpec::cell_uv`.
    pub fn cell_uv(&self) -> [f32; 4] {
        let (cols, rows) = self.sheet();
        let n = cols * rows;
        if n <= 1 {
            return [0.0, 0.0, 1.0, 1.0];
        }
        let cell = self.cell.min(n - 1);
        let (cx, cy) = (cell % cols, cell / cols);
        let (du, dv) = (1.0 / cols as f32, 1.0 / rows as f32);
        [cx as f32 * du, cy as f32 * dv, (cx + 1) as f32 * du, (cy + 1) as f32 * dv]
    }

    /// [`cell_uv`](Self::cell_uv), pulled in by half a texel on every side.
    ///
    /// A cell's UV window shares an exact edge with its neighbour, and a linear
    /// sampler asked for a texel *on* that edge blends across it — so a sprite
    /// picks up a rim of the frame beside it, at some scales and camera
    /// positions and not others. Half a texel in is the standard fix: it is
    /// inside the cell's outermost texel, so nearest sampling is unchanged and
    /// linear sampling can no longer reach over the line.
    ///
    /// `texel` is `[1/width, 1/height]` of the whole sheet texture. All-zero
    /// (the caller doesn't know the size yet) means no inset rather than a
    /// guess — an inset invented from nothing would quietly crop the art.
    pub fn cell_uv_inset(&self, texel: [f32; 2]) -> [f32; 4] {
        let [u0, v0, u1, v1] = self.cell_uv();
        // A plain texture has no neighbouring cell to bleed from, and pulling
        // its window in would crop every textured surface in the engine by a
        // texel. The inset is a sheet's problem only.
        if !self.is_sheet() {
            return [u0, v0, u1, v1];
        }
        let (iu, iv) = (texel[0] * 0.5, texel[1] * 0.5);
        // Never let the inset cross itself on a sheet cell smaller than a texel.
        let (iu, iv) = (iu.min((u1 - u0) * 0.25), iv.min((v1 - v0) * 0.25));
        [u0 + iu, v0 + iv, u1 - iu, v1 - iv]
    }

    /// The tiling the renderer should pack for this material: a sheet becomes a
    /// UV window onto its own cell, so sprite indexing costs no new instance
    /// lanes, no shader variant, and reaches a custom `.flsl`'s `baseTexture()`
    /// for free.
    ///
    /// A sheet **wins over** an authored `tiling` block: repeating or rotating a
    /// single cell would drag in its neighbours, which is never what the artist
    /// meant (the same rule UI images follow in `ImageSpec::tiled_uv`).
    pub fn effective_tiling(&self) -> Option<Tiling> {
        self.effective_tiling_inset([0.0, 0.0])
    }

    /// [`effective_tiling`](Self::effective_tiling) with the half-texel inset
    /// applied, for callers that know the sheet texture's size.
    pub fn effective_tiling_inset(&self, texel: [f32; 2]) -> Option<Tiling> {
        if !self.is_sheet() {
            return self.tiling;
        }
        let [u0, v0, u1, v1] = self.cell_uv_inset(texel);
        // `base_texel` in raster.wgsl scales UVs about the 0.5 center before
        // adding the offset, so the window's offset is its own centre minus that
        // one — not its corner.
        Some(Tiling::Uv {
            count: [u1 - u0, v1 - v0],
            offset: [(u0 + u1) * 0.5 - 0.5, (v0 + v1) * 0.5 - 0.5],
            rotation: 0.0,
            // One cell of a sheet is a picture, not a texture to repeat:
            // hexagons would drag its neighbours in.
            antitile: 0.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **The identity has to mean every lane.**
    ///
    /// `is_identity` gates two different things — whether a Tint is written to
    /// a scene at all, and whether `apply_node_tint` bothers to walk this
    /// node's instances — so a lane it does not know about is a lane that is
    /// silently dropped on save and never reaches the GPU.
    #[test]
    fn identity_covers_the_additive_lanes() {
        assert!(Tint::default().is_identity());

        // Each lane alone is enough to make it not the identity. Values chosen
        // to differ from the default in the direction a caller would set them.
        let rim = Tint { rim: [0.2, 0.6, 1.0], rim_strength: 1.3, ..Tint::default() };
        assert!(!rim.is_identity(), "a rim is not nothing");

        let amb = Tint { ambient: 1.6, ..Tint::default() };
        assert!(!amb.is_identity(), "an ambient lift is not nothing");

        // …and a rim colour at zero strength still is: that is the state a node
        // is in when somebody dialled the strength back to 0, and it must not
        // keep a Tint alive that does nothing.
        let off = Tint { rim: [0.2, 0.6, 1.0], rim_strength: 0.0, ..Tint::default() };
        assert!(off.is_identity(), "a rim colour at strength 0 is no rim");
    }

    /// **A tint with no rim must not strip the surface's own.**
    ///
    /// "I did not ask for a rim" and "I asked for no rim" are different, and
    /// the first one is what every existing tinted node in every existing scene
    /// is saying.
    #[test]
    fn a_rimless_tint_leaves_the_surface_rim_alone() {
        let own = ([0.9, 0.8, 0.1], 0.7);

        let plain = Tint { color: [1.0, 0.2, 0.2], ..Tint::default() };
        assert_eq!(
            plain.rim_over(own.0, own.1),
            own,
            "a colour-only tint gives the surface's own rim back untouched"
        );

        // Above zero it wins outright — the lane is singular.
        let rimmed = Tint { rim: [0.1, 0.4, 1.0], rim_strength: 1.3, ..Tint::default() };
        assert_eq!(rimmed.rim_over(own.0, own.1), ([0.1, 0.4, 1.0], 1.3));
    }

    /// Ambient composes rather than replaces, so a node whose own material
    /// already lifts its ambient and a tint that also does end up brighter than
    /// either — not at whichever one happened to be applied last.
    #[test]
    fn ambient_multiplies_over_the_surfaces_own() {
        assert_eq!(Tint::default().ambient_over(1.6), 1.6, "no tint changes nothing");
        assert_eq!(Tint { ambient: 2.0, ..Tint::default() }.ambient_over(1.6), 3.2);
    }

    fn sheet(cols: u32, rows: u32, cell: u32) -> Material {
        Material { sheet_cols: cols, sheet_rows: rows, cell, ..Material::default() }
    }

    /// Cells walk left-to-right then down, exactly like a UI image's grid.
    #[test]
    fn cell_uv_walks_the_grid_row_major() {
        assert_eq!(sheet(4, 2, 0).cell_uv(), [0.0, 0.0, 0.25, 0.5]);
        assert_eq!(sheet(4, 2, 5).cell_uv(), [0.25, 0.5, 0.5, 1.0]);
        assert_eq!(sheet(4, 2, 7).cell_uv(), [0.75, 0.5, 1.0, 1.0]);
        // Past the end shows the last frame; a 1×1 "sheet" is the whole image.
        assert_eq!(sheet(4, 2, 99).cell_uv(), [0.75, 0.5, 1.0, 1.0]);
        assert_eq!(sheet(1, 1, 3).cell_uv(), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(Material::default().cell_uv(), [0.0, 0.0, 1.0, 1.0]);
    }

    /// The packed tiling must reproduce the cell rect through the renderer's
    /// centre-scaled transform: `uv' = (uv - 0.5) * count + 0.5 + offset` has to
    /// carry the quad's corners onto the cell's corners.
    /// The inset must stay inside the cell and must not survive on a
    /// single-cell texture, where there is no neighbour to bleed from.
    #[test]
    fn a_cell_pulls_in_by_half_a_texel_but_a_whole_texture_does_not() {
        // A 4x2 sheet on a 64x32 texture: one texel is 1/64 by 1/32.
        let texel = [1.0 / 64.0, 1.0 / 32.0];
        let [u0, v0, u1, v1] = sheet(4, 2, 0).cell_uv_inset(texel);
        assert!(u0 > 0.0 && v0 > 0.0, "the window must start inside the cell");
        assert!(u1 < 0.25 && v1 < 0.5, "and end inside it");
        assert!((u0 - 0.5 / 64.0).abs() < 1e-6, "half a texel, not a whole one");
        assert!((u1 - (0.25 - 0.5 / 64.0)).abs() < 1e-6);

        // Not a sheet: the whole texture, untouched. Insetting here would crop
        // every plain textured surface in the engine.
        assert_eq!(Material::default().cell_uv_inset(texel), [0.0, 0.0, 1.0, 1.0]);

        // An unknown texture size insets by nothing rather than guessing.
        assert_eq!(sheet(4, 2, 0).cell_uv_inset([0.0, 0.0]), sheet(4, 2, 0).cell_uv());
    }

    #[test]
    fn effective_tiling_maps_the_quad_onto_its_cell() {
        for (cols, rows, cell) in [(4, 4, 0), (4, 4, 6), (21, 1, 20), (3, 5, 14), (2, 2, 3)] {
            let m = sheet(cols, rows, cell);
            let Some(Tiling::Uv { count, offset, rotation, antitile }) = m.effective_tiling() else {
                panic!("a sheet must pack as a Uv window");
            };
            assert_eq!(rotation, 0.0, "a cell window is never rotated");
            assert_eq!(antitile, 0.0, "a cell window is never hex-tiled");
            let at = |uv: f32, i: usize| (uv - 0.5) * count[i] + 0.5 + offset[i];
            let [u0, v0, u1, v1] = m.cell_uv();
            for (got, want) in
                [(at(0.0, 0), u0), (at(1.0, 0), u1), (at(0.0, 1), v0), (at(1.0, 1), v1)]
            {
                assert!((got - want).abs() < 1e-6, "{got} != {want} for {cols}x{rows} #{cell}");
            }
        }
    }

    /// No sheet ⇒ the artist's own tiling block, untouched. A sheet ⇒ the cell
    /// window wins (tiling a cell would sample its neighbours).
    #[test]
    fn a_sheet_overrides_an_authored_tiling_block() {
        let tri = Tiling::triplanar();
        let mut m = Material { tiling: Some(tri), ..Material::default() };
        assert_eq!(m.effective_tiling(), Some(tri));
        m.sheet_cols = 4;
        m.sheet_rows = 4;
        assert!(matches!(m.effective_tiling(), Some(Tiling::Uv { .. })));
        // A 1×1 grid is not a sheet, so it must not steal the tiling block.
        let one = Material { tiling: Some(tri), sheet_cols: 1, sheet_rows: 1, ..Material::default() };
        assert_eq!(one.effective_tiling(), Some(tri));
    }

    /// A project that asks for nothing must leave every material exactly as it
    /// was authored. This is the whole compatibility claim for the project-wide
    /// artefacts: they are opt-in, and until somebody opts in the fold is the
    /// identity.
    #[test]
    fn a_project_that_asks_for_nothing_changes_nothing() {
        for m in [
            Retro::default(),
            Retro { jitter: 160.0, ..Retro::default() },
            Retro { vertex_lit: true, dither_alpha: true, ..Retro::default() },
        ] {
            assert_eq!(m.under(Retro::default()), m);
        }
    }

    /// The project sets the look and a material that never mentioned it follows
    /// — which is the entire point of the setting. A material that was dialled
    /// in keeps its own number, because somebody chose it against that surface.
    #[test]
    fn the_project_supplies_what_a_material_left_alone() {
        let project = Retro { jitter: 160.0, vertex_lit: true, ..Retro::default() };
        let plain = Retro::default().under(project);
        assert_eq!(plain.jitter, 160.0, "an untouched material must follow the project");
        assert!(plain.vertex_lit);

        let dialled = Retro { jitter: 320.0, ..Retro::default() }.under(project);
        assert_eq!(dialled.jitter, 320.0, "a hand-dialled jitter must survive the project's");
        assert!(dialled.vertex_lit, "…while the switches still come down from the project");
    }

    /// A material switch works inside a project that left that switch off — the
    /// switches are ORs, not an override, so the two levels compose instead of
    /// one silently cancelling the other.
    #[test]
    fn a_material_switch_still_works_under_a_quiet_project() {
        let project = Retro { jitter: 80.0, ..Retro::default() };
        let m = Retro { affine_uv: true, ..Retro::default() }.under(project);
        assert!(m.affine_uv, "the material's own switch was thrown away");
        assert_eq!(m.jitter, 80.0);
    }

    /// The escape hatch takes nothing from the project — not the jitter, not
    /// the switches. A first-person weapon in a wobbling world is the case, and
    /// "mostly exempt" would be no use at all.
    #[test]
    fn an_exempt_material_takes_none_of_it() {
        let project =
            Retro { jitter: 160.0, affine_uv: true, vertex_lit: true, dither_alpha: true, exempt: false };
        let m = Retro { exempt: true, ..Retro::default() };
        assert_eq!(m.under(project), m, "an exempt material picked something up");
        // …and it still shows its own artefacts, so exempt means "alone", not "off".
        let own = Retro { jitter: 40.0, exempt: true, ..Retro::default() };
        assert_eq!(own.under(project).jitter, 40.0);
    }
}

/// Per-sub-object material overrides on a Mesh node (a component): object name
/// (or, for a flattened single-object model, material name) ⏵ the Material that
/// part draws with — so one object inside a multi-part model can be re-skinned
/// without touching its siblings. A node-level [`Material`] still overrides the
/// whole model; entries here win for their object.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ObjectMaterials(pub std::collections::BTreeMap<String, Material>);
