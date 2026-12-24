//! Render-agnostic "what an entity is made of" components — the data a scene file
//! places and the editor edits. The render loop interprets these (plus the
//! entity's [`Transform`](crate::transform::Transform)) into draw commands; the
//! components themselves hold no GPU handles, so they serialize cleanly and the
//! same world can be authored, saved, and replayed.

/// A human-facing name for an entity (shown in the editor hierarchy).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name(pub String);

/// The named collision/query **layer** a node is on. Layers are project-defined
/// (Project Settings, up to 32) and referenced by name everywhere — scene files,
/// scripts (`node.layer`), the Inspector — so reordering the project's layer
/// list never silently re-layers a scene. A node with no `Layer` component is
/// on `"Default"`. Resolved to a bit index once per Play by
/// [`crate::layers::Layers`]; physics filters contacts through the project's
/// collision matrix and raycasts filter with the same bits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer(pub String);

/// What draws in front of what, for a flat scene.
///
/// A 2D game in Floptle is a 3D scene that refuses the third axis, so ordering
/// is depth — and hand-nudging Z is how it had to be done: the floor at
/// `z = 0.001`, the player at `0.002`, and a hundred numbers nobody can read as
/// an intention. Reorder two things and you edit both. Add a layer between them
/// and you edit everything above.
///
/// So: **a named sorting layer, plus an order within it.** Named for the same
/// reason [`Layer`] is (see [`crate::layers`]) — reordering the project's list
/// can never silently re-sort a scene, which an index can. `order` breaks ties
/// inside one layer: higher draws in front, and negatives are fine.
///
/// A node with no `Sorting` is on `"Default"` at order 0, so nothing about an
/// existing scene changes until something opts in. This is resolved to a small
/// Z offset **on the draw matrix only** — the node's transform, its physics and
/// what a script reads are all untouched, because "what draws on top" is not
/// supposed to move anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sorting {
    /// The project sorting layer's name. Empty = the default layer.
    pub layer: String,
    /// Position within the layer. Higher is nearer the camera. Consulted under
    /// **both** modes — [`SortMode::Y`] breaks ties *inside* an order rather
    /// than replacing it.
    pub order: i32,
    /// How the position *within* the layer is decided.
    pub mode: SortMode,
}

/// How a node's place inside its sorting layer is decided.
///
/// Note what this does **not** change: the layer. A Y-sorted node still cannot
/// climb out of its own layer, exactly as a big `order` cannot, so a background
/// stays behind whatever the characters in front of it are doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortMode {
    /// `order` says it, and nothing else. The default — a scene written before
    /// this existed sorts exactly as it did, byte for byte.
    #[default]
    Order,
    /// **Lower on the screen draws in front — after `order` has had its say.**
    ///
    /// The depth of a top-down game: a character standing below a table is in
    /// front of it, and one standing above it is behind, with nobody authoring a
    /// number for either.
    ///
    /// It is a **tiebreak, not a replacement**. The full sort is
    /// *sorting layer → order → Y*, so `order` still means exactly what it
    /// always did and Y only decides between nodes that would otherwise be
    /// level. That ordering is what lets a character Y-sort against the props
    /// around it while a shadow blob underneath them stays pinned below the lot
    /// on `order = -1`.
    Y,
}

impl SortMode {
    pub const ALL: [SortMode; 2] = [SortMode::Order, SortMode::Y];

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Order => "order",
            SortMode::Y => "by Y",
        }
    }

    /// The serialized form. `None` for [`SortMode::Order`], because the default
    /// must not write a field into a scene that never asked for one.
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            SortMode::Order => None,
            SortMode::Y => Some("y"),
        }
    }

    /// Parse a serialized form. Anything unrecognised reads as the default,
    /// which is the same rule `Lit2D` and `Cast2D` follow: a scene hand-edited
    /// to nonsense should load as the thing that changes nothing.
    pub fn parse(s: &str) -> SortMode {
        match s.trim().to_ascii_lowercase().as_str() {
            "y" => SortMode::Y,
            _ => SortMode::Order,
        }
    }
}

/// The default sorting layer, which always exists and cannot be removed.
pub const DEFAULT_SORTING_LAYER: &str = "Default";

/// Z given to one step of sorting layer, and to one step of `order`.
///
/// Both are exact powers of two, so a rank-and-order pair converts to a float
/// with no rounding at all and two different pairs can never collapse onto the
/// same Z through accumulated error — which would put the tie back exactly where
/// this exists to remove it. The layer step is 64 orders wide, and `order` is
/// clamped into that so a big order can never climb into the next layer up: a
/// sorting layer that leaks is worse than no sorting layer, because it is only
/// visible in the one scene that happens to trip it.
pub const SORT_LAYER_STEP: f32 = 1.0 / 64.0;
pub const SORT_ORDER_STEP: f32 = 1.0 / 4096.0;

/// The Z offset for a resolved `(layer rank, order)`.
///
/// Rank 0 order 0 is exactly 0.0, so a scene where nothing opts in is drawn at
/// precisely the Z it always was.
pub fn sorting_offset(rank: u32, order: i32) -> f32 {
    let span = (SORT_LAYER_STEP / SORT_ORDER_STEP) as i32; // orders per layer
    let order = order.clamp(-span / 2, span / 2 - 1);
    rank as f32 * SORT_LAYER_STEP + order as f32 * SORT_ORDER_STEP
}

/// How many distinct depths a sorting layer can hold — the number of nodes one
/// layer can Y-sort before neighbours start to tie.
///
/// A budget for the whole layer, spent on the nodes actually in it rather than
/// divided between the orders in advance, so the ordinary case — one or two
/// orders and a crowd of characters — gets nearly all of it.
///
/// Measured, not derived: `sort_precision_probe` sweeps overlapping opaque
/// quads under the engine's orthographic camera (depth `±ORTHO_DEPTH`,
/// `Depth32Float`) and finds the smallest Z difference that sorts correctly
/// drawn both ways round. One `SORT_ORDER_STEP` separates; half a step does
/// not. A layer is 64 order steps wide and [`rank_offset`] spreads `n` nodes
/// across 63 of them, so the gap reaches the floor at `n = 64`.
/// quarter of that. Believe the measurement.
pub const SORT_Y_BANDS: usize = 64;

/// Where the `i`th of `n` ranked nodes sits inside its layer, back to front.
///
/// The nodes are **ranked**, not mapped through their coordinates: the sort has
/// already put them in order and this only spaces them out. That is the whole
/// reason there is no "Y sort range" setting to get wrong — a level built around
/// the origin and one built at `y = 4000` sort identically, moving the camera
/// changes nothing, and a layer's whole depth budget is spent on the nodes that
/// are actually in it rather than on a coordinate range that might be empty.
///
/// Beyond [`SORT_Y_BANDS`] nodes in one layer the spacing drops under what the
/// depth buffer resolves and *adjacent* nodes may tie. Adjacent in the sort is
/// the least-bad place for a tie: the two that tie are the two it matters least
/// between.
pub fn rank_offset(i: usize, n: usize) -> f32 {
    if n <= 1 {
        return 0.0;
    }
    // Centred on the layer, so a ranked node and a plain `order 0` node on
    // another layer keep the relationship their layers give them.
    let t = i as f32 / (n - 1) as f32 - 0.5;
    // A hair inside the slot: a node at the very edge must not round into the
    // next layer, which is the one failure a sorting layer must never have.
    t * (SORT_LAYER_STEP - SORT_ORDER_STEP)
}

/// How much of the camera's movement this node is exempt from.
///
/// A parallax layer moves less than the world does and reads as further away.
/// `1` moves with the world (the default), `0` is pinned to the camera as if
/// infinitely distant, `0.3` is a distant range of hills. Per axis, because a
/// side-scroller usually wants horizontal parallax and no vertical drift.
///
/// A scroll factor rather than a distance, so it works under an orthographic
/// camera — where distance does nothing — as well as a perspective one.
///
/// Like a sorting layer, it applies to the drawn transform only: the node
/// stays where it was authored, a collider on it does not drift, and a script
/// reads back the position it set. The anchor is the world origin: a node sits
/// exactly where it was authored when the camera is at `0`.
/// is the one every other part of a flat scene is already built around.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Parallax {
    /// Per-axis scroll factor, `[x, y]`. See the type docs.
    pub factor: [f32; 2],
}

impl Default for Parallax {
    fn default() -> Self {
        // 1 is "no parallax". A component that defaulted to 0 would pin a layer
        // to the camera the instant it was added, which reads as the node having
        // been detached from the scene rather than as a setting to turn down.
        Self { factor: [1.0, 1.0] }
    }
}

impl Parallax {
    /// Whether this changes anything. A layer at `1, 1` is the absence of the
    /// component, so it neither serializes nor costs a lookup.
    pub fn is_identity(&self) -> bool {
        self.factor[0] == 1.0 && self.factor[1] == 1.0
    }

    /// Where this node draws, given the camera, as an offset from where it was
    /// authored.
    ///
    /// The whole of the feature: a node keeps `1 - factor` of the camera's
    /// movement, so at `factor = 1` it keeps none and moves with the world.
    pub fn offset(&self, cam_x: f64, cam_y: f64) -> [f64; 2] {
        [cam_x * (1.0 - self.factor[0] as f64), cam_y * (1.0 - self.factor[1] as f64)]
    }
}

/// Three-valued opt-in for the 2D lighting path: nobody has said, yes, or no.
///
/// **Three values and not a bool**, because a bool cannot tell "nobody has said"
/// from "somebody said false". An inference that wrote into a bool would
/// overwrite a deliberate `false` the moment the scene changed shape — a light
/// you had explicitly made 3D quietly becoming 2D again because somebody added
/// an orthographic camera. `Auto` is a distinct state that the engine answers
/// and never writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lit2D {
    /// Let the engine decide. See [`infers_2d`].
    #[default]
    Auto,
    /// This is 2D, whatever the scene looks like.
    Yes,
    /// This is 3D, whatever the scene looks like.
    No,
}

impl Lit2D {
    pub const ALL: [Lit2D; 3] = [Lit2D::Auto, Lit2D::Yes, Lit2D::No];

    pub fn name(self) -> &'static str {
        match self {
            Lit2D::Auto => "auto",
            Lit2D::Yes => "2d",
            Lit2D::No => "3d",
        }
    }

    /// Every spelling accepted from Lua / a `.ron`, and the list an error
    /// message prints. One list, one parser.
    pub const ACCEPTS: &'static [&'static str] = &["auto", "2d", "3d"];

    pub fn parse(s: &str) -> Option<Lit2D> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Lit2D::Auto),
            "2d" | "yes" | "flat" => Some(Lit2D::Yes),
            "3d" | "no" => Some(Lit2D::No),
            _ => None,
        }
    }
}

/// What the 2D lighting inference is allowed to look at.
///
/// A struct rather than loose arguments so the answer is a pure function of a
/// stated set of facts, and so a test can pose a scene without building one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lit2DFacts {
    /// This node emits light (a `PointLight`, or the scene's key light).
    pub emits: bool,
    /// This node's `Matter` is one of the flat kinds — a tilemap or a sprite
    /// batch.
    pub flat_matter: bool,
    /// The scene's active camera is orthographic.
    pub flat_camera: bool,
}

/// Whether `Auto` means 2D for a node, and the one-line reason.
///
/// The reason is returned with the verdict because the Inspector prints it
/// beside `Auto`; an inference you cannot see is one you cannot trust.
///
/// * A light is 2D when the active camera is orthographic. A 3D scene has no
///   orthographic active camera, so its lights cannot flip by accident; an
///   orthographic shot that wants 3D lighting says so once.
/// * A receiver is 2D when it is a tilemap or a sprite batch. A mesh in a 2D
///   scene stays 3D-lit unless told otherwise, so mixing the two is deliberate.
///
/// Distance to the camera plane and the presence of sorting layers are
/// not part of it: both are true of scenes that want nothing to
/// do with 2D lighting.
/// right is worse than none — it fails in the scenes least able to explain it.
pub fn infers_2d(facts: Lit2DFacts) -> (bool, &'static str) {
    if facts.emits {
        return if facts.flat_camera {
            (true, "the active camera is orthographic")
        } else {
            (false, "the active camera is perspective")
        };
    }
    if facts.flat_matter {
        (true, "a sprite, a sprite batch and a tilemap are flat")
    } else {
        (false, "only sprites, sprite batches and tilemaps are lit flat by default")
    }
}

/// Whether a node takes part in 2D lighting, and why.
///
/// `Yes`/`No` answer for themselves and the inference is not consulted at all,
/// so a scene reshaping around a node cannot change what an author stated.
pub fn resolve_2d(mode: Lit2D, facts: Lit2DFacts) -> (bool, &'static str) {
    match mode {
        Lit2D::Yes => (true, "set to 2D"),
        Lit2D::No => (false, "set to 3D"),
        Lit2D::Auto => infers_2d(facts),
    }
}

/// A node's place in the 2D lighting system: whether it is on that path, and —
/// for a light — which sorting layers it reaches.
///
/// Absent means [`Lit2D::Auto`] with no layer restriction, so a scene that has
/// never heard of this component behaves exactly as it did.
#[derive(Clone, Debug, PartialEq)]
pub struct Lighting2D {
    pub mode: Lit2D,
    /// **Lights only.** The sorting layers this light reaches, by name. Empty —
    /// the default — means every layer.
    ///
    /// This is how a 2D artist thinks about a light: *this torch lights Terrain
    /// and Characters, not Background*, and the background staying flat while a
    /// torch passes over it is the single most common thing a 2D lighting system
    /// is asked for. It reuses the sorting layers a 2D scene already names, so
    /// there is no second list to keep in step.
    ///
    /// It is **not** the collision layer mask. A background that collides with
    /// nothing and a player that does sort — and light — independently of that.
    pub layers: Vec<String>,
    /// **Lights only.** Full brightness out to this radius in world units, and
    /// only then falling away to nothing at `range`. `0` — the default — starts
    /// the ramp at the light itself, which is what every light did before.
    ///
    /// This is the knob a **posterized** game needs, and it is not a nicety.
    /// Quantising a smooth radial ramp to N levels draws N concentric rings; the
    /// way out is to shape the ramp so that the whole of it falls inside one
    /// band, and you cannot do that when the ramp always spans the full radius.
    /// An inner radius of `0.8 × range` puts the entire falloff in the outer
    /// fifth.
    pub inner: f32,
    /// **Lights only.** The exponent of that ramp. `2` — the default — is the
    /// curve every light has always had; below 1 holds the brightness out and
    /// drops it late, above 2 dives away from the core.
    pub falloff: f32,
    /// **Lights only.** Whether casters stop this light. On by default, because
    /// a light that passes through walls reads as a decal rather than as light
    /// — and because the per-node `blocks light` control, which
    /// is what actually decides *what* casts, has always said it would.
    pub shadows: bool,
    /// **Lights only.** A sun: the light reaches every surface it is allowed
    /// to, at full strength, from one direction — the way the node's local
    /// down (−Y) points — rather than spreading from a point. Casters throw
    /// shadows away from it, out to the edge of the screen. Its range and
    /// inner radius are not used.
    pub sun: bool,
    /// **Lights only.** How dark this light's shadows are: 1 — the default —
    /// stops it entirely, 0.5 lets half through. A shadow that keeps some of
    /// the light reads as a translucent thing in the way, or as light bouncing
    /// round a room.
    pub shadow_strength: f32,
    /// **Lights only.** How far above the plane the lamp hangs, in world units,
    /// for normal-mapped surfaces: low skims a bump and throws long relief, high
    /// lights it from above. `0` — the default — is a third of the range.
    pub height: f32,
    /// **Lights only.** Sky light through a window: the light takes its
    /// colour and strength from the scene's 2D sun (times its own), so it
    /// dims as the sun sets and goes dark when the sun is off. With an area
    /// shape (a rect, disk, sphere or tube) it shines as a shaft through that
    /// shape along the sun's direction, and its range is how far the shaft
    /// reaches past it. A point or spot lamp takes the sun's colour only.
    /// With no 2D sun in the scene it shines with its own colour, down its
    /// own −Y arrow.
    pub follow_sun: bool,
}

impl Default for Lighting2D {
    fn default() -> Self {
        // Every one of these is what a light does without this component.
        // A scene that has never heard of it must be unchanged.
        Self {
            mode: Lit2D::default(),
            layers: Vec::new(),
            inner: 0.0,
            falloff: 2.0,
            shadows: true,
            sun: false,
            shadow_strength: 1.0,
            height: 0.0,
            follow_sun: false,
        }
    }
}

impl Lighting2D {
    /// Whether a light with this component reaches a receiver in `layer`.
    ///
    /// An empty list reaches everything, which is what a light dropped into a
    /// scene should do — a new light that lit nothing until you filled in a list
    /// would read as a broken light.
    pub fn reaches(&self, layer: &str) -> bool {
        if self.layers.is_empty() {
            return true;
        }
        let layer = if layer.trim().is_empty() { DEFAULT_SORTING_LAYER } else { layer };
        self.layers.iter().any(|l| {
            let l = if l.trim().is_empty() { DEFAULT_SORTING_LAYER } else { l.as_str() };
            l == layer
        })
    }

    /// This light's shaping, in the lane the 2D accumulation reads:
    /// `[inner radius, exponent, shadow strength (0 = casters do not stop it),
    /// height above the plane]`.
    ///
    /// Clamped here rather than in the shader so that one place decides what a
    /// nonsense value means. An inner radius at or past the range would divide
    /// by zero and light the whole disc flat; an exponent of zero would do the
    /// same. Both are things a slider can reach and a script can type.
    pub fn falloff_lane(&self, range: f32) -> [f32; 4] {
        let r = range.max(1e-4);
        [
            self.inner.clamp(0.0, r * 0.999),
            self.falloff.max(0.01),
            if self.shadows { self.shadow_strength.clamp(0.0, 1.0) } else { 0.0 },
            // How far above the plane the lamp hangs, for normal-mapped
            // relief: as set, or a third of its reach, so a bump nearby shades
            // steeply and one at the edge of the light shades shallowly.
            if self.height > 0.0 { self.height } else { r * 0.3 },
        ]
    }
}

/// Whether a 2D node blocks light, three-valued for the same reason as
/// [`Lit2D`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cast2D {
    /// Let the engine decide: a tilemap casts from the colliders its tileset
    /// already declares, and nothing else casts.
    #[default]
    Auto,
    Yes,
    No,
    /// Casts onto everything on other sorting layers, and never onto its own
    /// layer. For a big painted surface — a room's ground art — whose every
    /// pixel is its lit face: what is behind it goes dark, and it does not
    /// shade itself in streaks under a low sun.
    Others,
}

impl Cast2D {
    pub const ALL: [Cast2D; 4] = [Cast2D::Auto, Cast2D::Yes, Cast2D::No, Cast2D::Others];

    pub fn name(self) -> &'static str {
        match self {
            Cast2D::Auto => "auto",
            Cast2D::Yes => "on",
            Cast2D::No => "off",
            Cast2D::Others => "others",
        }
    }

    pub const ACCEPTS: &'static [&'static str] = &["auto", "on", "off", "others"];

    pub fn parse(s: &str) -> Option<Cast2D> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Cast2D::Auto),
            "on" | "yes" | "true" => Some(Cast2D::Yes),
            "off" | "no" | "false" => Some(Cast2D::No),
            "others" => Some(Cast2D::Others),
            _ => None,
        }
    }
}

/// **A sprite clipped by another node's picture.** The sprite draws only
/// where `by`'s picture is opaque (`cut: false`, a clip), or only where it is
/// clear (`cut: true`, a cut-out: a face hole in a helmet). The mask is read
/// through `by`'s own quad as it lies over this sprite this frame, so either
/// node can move, turn, scale, flip or change cell. Absent: no mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpriteMask {
    pub by: crate::ecs::Entity,
    pub cut: bool,
}

/// Whether a node blocks 2D light. Absent = [`Cast2D::Auto`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shadow2D(pub Cast2D);

/// Whether a node casts a 2D shadow, and why.
///
/// Under `Auto` a **tilemap casts exactly where it is solid** — the colliders
/// its tileset already declares. A wall marked solid occludes light with no
/// second authoring step, and a level's collision *is* its light occlusion, so
/// the two can never drift apart. That is the same argument that made per-tile
/// collision a property of the tileset rather than of the map.
///
/// `collidable` is whether the node's collision is actually switched on, so a
/// tilemap with its Collidable switch off does not cast from colliders the sim
/// is not using either.
pub fn resolve_shadow_2d(cast: Cast2D, flat_matter: bool, collidable: bool) -> (bool, &'static str) {
    match cast {
        Cast2D::Yes => (true, "set to cast"),
        Cast2D::Others => (true, "casts onto other sorting layers, never its own"),
        Cast2D::No => (false, "set not to cast"),
        Cast2D::Auto if flat_matter && collidable => (true, "casts where it is solid"),
        Cast2D::Auto if flat_matter => (false, "not collidable, so nothing to cast from"),
        Cast2D::Auto => (false, "only tilemaps cast by default"),
    }
}

/// Free-form string **tags** on a node — mark it `"enemy"`, `"checkpoint"`,
/// `"breakable"` and find/compare cheaply from scripts (`node:hasTag`,
/// `findTagged`). A node holds any number of tags (no single-tag straitjacket);
/// order is authoring order, duplicates are rejected on add.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tags(pub Vec<String>);

impl Tags {
    /// Whether the exact tag is present (case-sensitive).
    pub fn has(&self, tag: &str) -> bool {
        self.0.iter().any(|t| t == tag)
    }
}

/// The cell value that leaves a tilemap square empty.
///
/// Not `0`: zero is a perfectly good first cell of a sheet, and a grid that
/// cannot express "nothing here" without giving up its first tile is a grid
/// that makes every artist renumber their sheet.
pub const EMPTY_TILE: u32 = u32::MAX;

/// One sprite in a [`Matter::SpriteBatch`].
///
/// Positions are local to the batch node, so the node's transform still places
/// and orients the whole thing — a batch is a node like any other, it just draws
/// more than one quad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sprite {
    /// Local position.
    pub pos: [f32; 3],
    /// Roll about the view axis, radians. Sprites face +Z like the quad does.
    pub rot: f32,
    /// Multiplies the batch's `size`, per axis.
    ///
    /// Two numbers rather than one because squash-and-stretch is how a 2D game
    /// telegraphs an attack, and a single factor made that the one effect a
    /// batch could not do — so games kept their enemies on scene nodes and
    /// maintained two rendering paths. `b:draw` still takes one number when one
    /// is all you want.
    pub scale: [f32; 2],
    /// Cell of the Material's sheet.
    pub cell: u32,
    /// Multiplied into the texture, RGBA. This is the thing a shared Material
    /// could never give one sprite on its own.
    pub tint: [f32; 4],
}

impl Default for Sprite {
    fn default() -> Self {
        Self { pos: [0.0; 3], rot: 0.0, scale: [1.0; 2], cell: 0, tint: [1.0; 4] }
    }
}

/// This frame's sprites for a [`Matter::SpriteBatch`] node.
///
/// Runtime-only and never serialised, for the same reason as [`Made`]: these are
/// rebuilt every frame from whatever the game is doing, and a saved scene
/// containing them would describe last session's bullets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sprites(pub Vec<Sprite>);

/// Which row of a UI **repeater** this node is: 0-based, in flow order.
///
/// Runtime-only and never serialised — a repeater's rows are spawned by the
/// engine while the game runs, so an index in a saved scene would describe a
/// node that no longer exists. A row's script reads it as `node.index` and
/// fills itself in; that read is the entire interface between "there are seven
/// of these" and "this one is the third".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepeatIndex(pub u32);

/// A node built by `ui.make`, and the identity the next call matches it by.
///
/// Runtime-only and never serialised, for the same reason as [`RepeatIndex`]:
/// these nodes are conjured from data while the game runs, and a saved scene
/// that contained them would describe last session's roster.
///
/// The marker is also what keeps a made subtree from touching its neighbours.
/// Reconciliation only ever considers a container's children that carry this,
/// so an element you placed by hand under the same parent is never matched,
/// never patched, and never destroyed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Made {
    /// The description's `key`, or empty when it was matched by position.
    pub key: String,
    /// Position among its made siblings as of the last reconcile — the stable
    /// order the next diff reads them in.
    pub slot: u32,
    /// The described kind that built it (`"row"`, `"text"`, …).
    ///
    /// Recorded rather than inferred from the element itself: a `text` with a
    /// background fill and a `box` with a label are the same ElementSpec, so a
    /// diff that guessed would see the kind change every call and rebuild the
    /// screen from scratch each time.
    pub kind: String,
}

/// A scene-graph parent link: this entity's [`Transform`](crate::transform::Transform)
/// is **local** (relative to the parent), and its world transform is the parent's
/// world transform composed with it. Moving/rotating/scaling a parent therefore
/// carries all of its descendants. A node without a `Parent` is a root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parent(pub crate::ecs::Entity);

/// Rides a **bone / sub-object** of a rigged (node-preserving) `Matter::Mesh`, so a
/// weapon, emitter, or pickup follows a character's hand/arm — including under
/// animation. Lives alongside [`Parent`]`(target)` (which keeps the node in the
/// hierarchy and serializable): `Parent` says *under which mesh*, `BoneAttach` says
/// *which bone under it*. Each frame `resolve_attachments` sets this node's local
/// transform to `bone_local · offset` (both in the mesh's model space), and the
/// ordinary [`world_transform`] parent-walk re-applies the mesh's f64 world — so the
/// attachment stays jitter-free far from the origin and every consumer (render,
/// physics, gizmo, particles) follows the bone through the one choke point.
#[derive(Clone, Debug, PartialEq)]
pub struct BoneAttach {
    /// The rigged Mesh entity this rides (kept equal to `Parent(target)`).
    pub target: crate::ecs::Entity,
    /// The skeleton node name (portable across re-import; resolved to an index each
    /// frame via `Skeleton::index_of`, like animation clips).
    pub bone: String,
    /// The child's transform in the bone'S local space — seeded on attach so the node
    /// doesn't jump, then editable to position it on the bone.
    pub offset: crate::transform::Transform,
}

/// **Spring bones** on a rigged `Matter::Mesh`: chains of bones that follow
/// their animated pose loosely (hair, a ponytail, a cable, an antenna, a
/// strap), hanging under gravity, swinging as the body turns or speeds up,
/// and kept out of colliders riding other bones (the head, the neck). Run
/// each frame after the animation and IK, before the skin is drawn; nothing
/// is asked of scripts per frame. See `floptle_anim::spring`.
#[derive(Clone, Debug, PartialEq)]
pub struct SpringBones {
    pub chains: Vec<SpringChainSpec>,
    pub colliders: Vec<SpringColliderSpec>,
    /// The world's gravity as the chains feel it, m/s² (a moon's is weaker).
    pub gravity: [f32; 3],
}

impl Default for SpringBones {
    fn default() -> Self {
        Self { chains: Vec::new(), colliders: Vec::new(), gravity: [0.0, -9.81, 0.0] }
    }
}

/// One chain: from `root` down to `end`, or `length` bones down through
/// each bone's first child when `end` is `None` (0 is as far as it goes).
///
/// A `root` with `*` or `?` in it names every bone it matches, one chain
/// each, called by its root bone's name (`S*` for strands `S00` to `S23`).
/// A later chain whose root matches a chain already made sets that chain's
/// numbers instead of making another, so one spec gives a braid or a fringe
/// numbers of its own.
#[derive(Clone, Debug, PartialEq)]
pub struct SpringChainSpec {
    /// What scripts call it (`spring:setEnabled("Ponytail", false)`).
    pub name: String,
    pub root: String,
    pub end: Option<String>,
    pub length: u8,
    /// Pull back toward the animated pose, cycles a second: 0 hangs free.
    pub stiffness: f32,
    /// Share of the world's gravity it feels.
    pub gravity: f32,
    /// Share of its speed lost each sixtieth of a second, 0..1.
    pub drag: f32,
    /// Furthest a segment turns from its animated direction, degrees.
    pub max_angle: f32,
    /// The chain's thickness against colliders, metres.
    pub hit_radius: f32,
    /// Where its pull back to the pose is measured from, 0..1: 0 from each
    /// bone's swung parent (a long chain's bend adds up), 1 from the chain's
    /// root (it keeps its shape), or a blend.
    pub root_stiffness: f32,
    pub enabled: bool,
}

impl Default for SpringChainSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            root: String::new(),
            end: None,
            length: 0,
            stiffness: 1.5,
            gravity: 1.0,
            drag: 0.2,
            max_angle: 60.0,
            hit_radius: 0.02,
            root_stiffness: 0.0,
            enabled: true,
        }
    }
}

/// A sphere riding `bone` at `offset` (its space), or a capsule from
/// `offset` to `end`, that every chain stays out of.
#[derive(Clone, Debug, PartialEq)]
pub struct SpringColliderSpec {
    pub bone: String,
    pub offset: [f32; 3],
    pub radius: f32,
    pub end: Option<[f32; 3]>,
}

/// A procedural primitive shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Cube,
    Sphere,
    Capsule,
    // Keep new shapes last: the renderer indexes meshes by `shape as usize`,
    // so appending preserves the existing 0/1/2 discriminants.
    Plane,
}

impl Shape {
    /// Every spelling [`Shape::parse`] accepts, for an error
    /// message that names what it takes.
    pub const ACCEPTS: &'static [&'static str] = &["Cube", "Sphere", "Capsule", "Plane"];

    /// Parse a shape name, case-insensitively. `None` for anything else, so
    /// `node:setPrimitive("Sphre")` raises rather than making a cube, a whole
    /// different object silently standing where you put it.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "cube" | "box" => Some(Self::Cube),
            "sphere" | "ball" => Some(Self::Sphere),
            "capsule" => Some(Self::Capsule),
            "plane" | "quad" => Some(Self::Plane),
            _ => None,
        }
    }
}

/// How fast an entity spins about Y (radians/sec) — a tiny demo behavior.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spin {
    pub speed: f32,
}

/// The collision shape of a [`RigidBody`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyKind {
    Sphere,
    Capsule,
    /// A box, sized by [`RigidBody::half_extents`].
    Box,
    /// A convex outline in the XY plane, [`RigidBody::outline`], for 2D: a
    /// sprite's own silhouette, a slope-sided crate, a round boulder. Its
    /// depth is `half_extents[2]`.
    Polygon,
    /// The node's own geometry: the convex hull of the mesh it draws for a
    /// Dynamic or Kinematic body, which tumbles and rests on its faces, and
    /// the exact triangles for a Static one. Scales and turns with the node.
    /// `half_extents` holds the mesh's half-size, used if the geometry
    /// cannot be read.
    Mesh,
}

/// How a [`RigidBody`] participates in the simulation — the one dropdown that
/// replaces hand-freezing axes and disabling gravity:
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BodyMode {
    /// Fully simulated: gravity, velocity, collisions push it around.
    #[default]
    Dynamic,
    /// Transform-driven: never falls or gets pushed — scripts/animation move
    /// the node and the body follows. Dynamic bodies collide with it (moving
    /// platforms, elevators, doors that shove the player), raycasts hit it,
    /// and touch events fire. Costs almost nothing per tick (no integration).
    Kinematic,
    /// Baked static geometry: no body at all — just an immovable collider in
    /// the shape below (walls, floors, props). Zero per-tick cost; the
    /// cheapest way to make something solid. (Same as Collidable, but sized
    /// by the body shape instead of the node's visual geometry.)
    Static,
}

/// Puts a node on rails as a celestial body (solar demo S2, `frames` module):
/// during Play the engine assembles all `CelestialBody` nodes into a
/// [`crate::frames::System`], advances space time each tick, and writes this
/// node's translation from its Kepler elements — exact analytic orbits, stable
/// at any time-warp. The node also becomes an inverse-square gravity source
/// (µ/r²) with patched-conic SOI dominance.
///
/// `parent` names another CelestialBody node; empty = the system root (which
/// stays where the scene put it). Angles are radians; `soi = 0` auto-derives
/// the Laplace radius from the parent's µ.
#[derive(Clone, Debug, PartialEq)]
pub struct CelestialBody {
    /// Gravitational parameter µ = GM (units³/s²). 0 = massless marker.
    pub mu: f64,
    /// Physical (surface) radius, for altitude readouts + impostor scale.
    pub body_radius: f64,
    /// Sphere-of-influence radius; 0 = auto (Laplace) from the parent.
    pub soi: f64,
    /// Name of the parent body's node (empty = system root).
    pub parent: String,
    /// Kepler elements around the parent: semi-major axis (negative =
    /// hyperbolic), eccentricity, inclination, longitude of ascending node,
    /// argument of periapsis, mean anomaly at t = 0. Radians.
    pub a: f64,
    pub e: f64,
    pub i: f64,
    pub lan: f64,
    pub arg_pe: f64,
    pub m0: f64,
    /// S8 atmosphere: the sky color seen from inside it. Black + height 0 = none.
    pub atmo_color: [f32; 3],
    /// Atmosphere shell height above the surface (world units); 0 = airless.
    pub atmo_height: f64,
    /// How opaque the sky gets at full depth, 0..1.
    pub atmo_density: f32,
    /// Cloud coverage inside the atmosphere, 0..1 (0 = clear skies).
    pub clouds: f32,
    /// The cloud deck's colour in full daylight. White is the deck as it has
    /// always been drawn — mostly the day's light, a little of the air's.
    pub cloud_color: [f32; 3],
    /// How dark the deck is, 0..1: 0 is a fair-weather deck, 1 a storm with
    /// almost no light coming through it.
    pub cloud_darkness: f32,
    /// How high the deck sits, as a share of the atmosphere's height (0.35 =
    /// a third of the way up, the deck's height before this was a setting).
    pub cloud_height: f32,
    /// How far the star's aureole — the bright glow around it in the sky —
    /// spreads, as a multiple of its natural size. 1 = as before.
    pub aureole_size: f32,
    /// How bright the aureole is, as a multiple of its natural strength.
    pub aureole: f32,
    /// Star: this body emits light (Lighting `stars` mode). Irradiance at
    /// distance d = `luminosity × 1e6 / d²` — ~36 lights a body 6000 units
    /// out at full strength. 0 = not a star.
    pub luminosity: f32,
    /// The star's light color (only meaningful with `luminosity > 0`).
    pub star_color: [f32; 3],
    /// Occlusion culling: radius of a solid sphere at this body's center that
    /// geometry is guaranteed never to pierce (a planet's core below its
    /// deepest cave). When > 0, the renderer skips terrain chunks fully hidden
    /// behind it — the far side of a planet stops costing draw calls. 0 = off.
    /// Conservative by contract: set it below anything diggable/carvable.
    pub occluder_radius: f64,
    /// The least its sphere of influence reaches when `soi` is left at 0, in
    /// its own radii (see [`crate::frames::System::auto_soi`]). What stands
    /// within it rides it as it orbits: a small rock's Laplace sphere lies
    /// inside its own ground, so this is what lets anything land on one.
    pub reach: f64,
}

impl Default for CelestialBody {
    fn default() -> Self {
        Self {
            mu: 1.0e6,
            body_radius: 30.0,
            soi: 0.0,
            parent: String::new(),
            a: 0.0,
            e: 0.0,
            i: 0.0,
            lan: 0.0,
            arg_pe: 0.0,
            m0: 0.0,
            atmo_color: [0.0, 0.0, 0.0],
            atmo_height: 0.0,
            atmo_density: 1.0,
            clouds: 0.0,
            cloud_color: [1.0, 1.0, 1.0],
            cloud_darkness: 0.0,
            cloud_height: 0.35,
            aureole_size: 1.0,
            aureole: 1.0,
            luminosity: 0.0,
            star_color: [1.0, 0.97, 0.9],
            occluder_radius: 0.0,
            reach: crate::frames::SMALL_BODY_REACH,
        }
    }
}

/// Marks an entity as a physics body, centered on the entity's world
/// translation. Read by `floptle-physics` to build the sim each Play.
/// [`BodyMode`] picks how it simulates (dynamic / kinematic / static).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigidBody {
    pub kind: BodyKind,
    /// Dynamic (simulated) / Kinematic (transform-driven) / Static (baked).
    pub mode: BodyMode,
    /// Sphere / capsule radius, in the node's space: the body is this times
    /// the node's scale (see [`Self::world_radius`]).
    pub radius: f32,
    /// Total capsule height (ignored for a sphere), in the node's space along
    /// its Y (see [`Self::world_height`]).
    pub height: f32,
    /// Half-extents for a `Box` body (ignored for sphere/capsule).
    pub half_extents: [f32; 3],
    /// The corners of a `Polygon` body, local to the node and before its
    /// scale. Kept when the kind changes, so switching back finds it again.
    pub outline: crate::outline::Outline,
    /// The solver turns this body: a crate tips off a ledge, a ball rolls, a
    /// plank see-saws, and the node's rotation follows. Off, the body keeps
    /// its orientation however it is hit, which is what a character wants.
    /// The rotation locks (and 2D) still hold the axes they name.
    pub rotates: bool,
    /// Bounciness 0..1 (0 = no bounce).
    pub restitution: f32,
    /// Surface friction, as a **Coulomb coefficient**: a ramp holds while
    /// `tan(angle) ≤ friction`, so 0 is ice, 1 holds exactly 45°, and a grippier
    /// surface than that goes above 1 (rubber on rubber is about 1.5).
    pub friction: f32,
    /// The steepest surface, in **degrees** from "up", this body can stand on.
    ///
    /// Past it the body is not `grounded`, the surface reads as
    /// `node.wallNormal` rather than `node.groundNormal`, and — the part that
    /// makes it a design knob rather than a label — the surface stops holding
    /// the body up, so it slides off however high the friction is. 60° is the
    /// default, and is what this was fixed at before it was a field.
    pub slope_limit: f32,
    /// A capsule's feet pull it down onto the ground it is walking over:
    /// held to a crest it walks across, and down a stair a riser at a time.
    /// On by default, which is how every capsule behaved before this was a
    /// field. Off, the feet still lift the body out of walkable ground but
    /// never pull it down, so it leaves a step or a crest and falls on its
    /// own: for a controller that eases its own descent, or a body that
    /// should drop off ledges. Read and write it as `rb.groundSnap`; skip it
    /// for one tick with `node.skipGroundSnap`.
    pub ground_snap: bool,
    /// Whether the scene's gravity field pulls on this body (false = floats; it still
    /// collides and can be driven by a script).
    pub gravity: bool,
    /// Freeze world-axis translation (x, y, z) — e.g. lock Z for a 2.5D game.
    pub lock_pos: [bool; 3],
    /// Freeze the entity's rotation about each axis (keeps a body upright during play).
    pub lock_rot: [bool; 3],
    /// 2D: keep this body in the XY plane. One switch instead of four.
    ///
    /// Freezes Z translation and rotation about X and Y — the body keeps its
    /// authored depth, cannot drift out of the layer, and can still spin the one
    /// way a 2D object spins. Gravity, collision and every query are unchanged,
    /// so a tilemap's colliders work for it without a second physics engine.
    ///
    /// Composes with [`Self::lock_pos`] / [`Self::lock_rot`] rather than
    /// replacing them (see [`Self::locks_pos`]): ticking it only adds freezes,
    /// and unticking it cannot release an axis the author locked by hand. Not a
    /// `BodyMode`, because a 2D body is fully simulated and can be kinematic or
    /// static like any other.
    pub two_d: bool,
    /// Rotate the node so its local +Y tracks the body's up (−gravity) — characters
    /// walking a radial-gravity planet stand on it visually, and their children
    /// (cameras, held items) inherit the tilt. Smoothed; visual-only (the physics
    /// capsule already follows −gravity regardless). Overrides `lock_rot` when set.
    pub align_up: bool,
    /// Mass in kilogram-ish sim units. Plain bodies ignore it today (the
    /// translational solver is mass-free); it is the mass share of a shape
    /// inside an [`Self::assembly`] compound, where composed mass/CoM/inertia
    /// are what make off-center thrust and contacts behave.
    pub mass: f32,
    /// This node is the root of a compound assembly: one 6-DOF rigid body
    /// built from every descendant node that carries a `RigidBody` (each
    /// becomes an oriented shape at its offset, weighted by its `mass` —
    /// the root's own shape fields are ignored). Multi-part vehicles,
    /// decoupling rockets, breakable structures. Requires `Dynamic` mode.
    pub assembly: bool,
    /// **pushbox only** — the solver never resolves this body's contacts. It
    /// integrates its velocity and nothing else: no gravity, no depenetration
    /// against colliders or terrain, no ground detection, no position locks.
    /// It still exists for raycasts, hulls and overlap queries, which is the
    /// point — it is a box you can hit, not a box the physics engine moves.
    ///
    /// This is the supported profile for rollback
    /// (`docs/multiplayer.md` §3, §8). Determinism across builds
    /// and platforms is only *expected*, not proven, and the iterative
    /// depenetration relaxation — order-dependent, sampling SDF terrain — is
    /// the part most likely to disagree in the last bit and turn a match into
    /// two different matches. A fighting game does not want it anyway: the
    /// floor, gravity, walls and pushout are integer frame data owned by the
    /// controller script, which is both exact and the genre's actual design.
    ///
    /// The script therefore owns separation. Pair it with
    /// `node.tickX/tickY/tickZ/tickPos` — a position channel that is not the
    /// interpolated render transform.
    pub pushbox_only: bool,
}

impl Default for RigidBody {
    fn default() -> Self {
        Self {
            kind: BodyKind::Sphere,
            mode: BodyMode::Dynamic,
            radius: 0.5,
            height: 2.0,
            half_extents: [0.5, 0.5, 0.5],
            outline: crate::outline::Outline::default(),
            rotates: false,
            restitution: 0.0,
            friction: 0.3,
            slope_limit: 60.0,
            ground_snap: true,
            gravity: true,
            lock_pos: [false; 3],
            lock_rot: [false; 3],
            two_d: false,
            align_up: false,
            mass: 1.0,
            assembly: false,
            pushbox_only: false,
        }
    }
}

impl RigidBody {
    /// The sphere's or capsule's radius the sim collides with, for a node of
    /// world scale `scale`: `radius` is in the node's space, like a box's
    /// half-extents, so scaling the node scales the body.
    ///
    /// A round shape under an uneven scale is an ellipsoid, which no sphere
    /// matches, so it takes the largest axis that bears on it: all three for
    /// a sphere, the two across a capsule (X and Z) for a capsule, whose
    /// length takes Y. Covering the drawn shape rather than cutting into it.
    pub fn world_radius(&self, scale: crate::math::Vec3) -> f32 {
        let s = scale.abs();
        let k = match self.kind {
            BodyKind::Capsule => s.x.max(s.z),
            _ => s.max_element(),
        };
        (self.radius * k).max(0.01)
    }

    /// The capsule's total height the sim collides with, for a node of world
    /// scale `scale`: `height` along the node's Y, never less than the
    /// capsule's own width (see [`Self::world_radius`]).
    pub fn world_height(&self, scale: crate::math::Vec3) -> f32 {
        (self.height * scale.y.abs()).max(2.0 * self.world_radius(scale))
    }

    /// The translation freezes the solver actually runs with.
    ///
    /// A derived answer rather than a field the editor writes, because the two
    /// inputs — the hand-set axes and the 2D switch — are both authored state
    /// and either one can change without the other. Baking their union into
    /// `lock_pos` on the way in would mean unticking 2D released a Z lock the
    /// author had set themselves, and the author would have no way to tell which
    /// of the two put it there.
    pub fn locks_pos(&self) -> [bool; 3] {
        let z = self.lock_pos[2] || self.two_d;
        [self.lock_pos[0], self.lock_pos[1], z]
    }

    /// …and the rotation freezes. 2D adds X and Y, leaving the one spin a flat
    /// object has.
    pub fn locks_rot(&self) -> [bool; 3] {
        [
            self.lock_rot[0] || self.two_d,
            self.lock_rot[1] || self.two_d,
            self.lock_rot[2],
        ]
    }
}

/// Marks a node (and everything under it) as switched off: it doesn't draw, doesn't
/// collide, and its scripts don't run.
///
/// A marker rather than an `enabled: bool` field, so the common case — every node in
/// every scene ever written — costs nothing and serializes to nothing. Presence = off.
///
/// **The whole subtree goes with it.** Disabling a folder is the useful operation
/// (turn off a room, a variant, a debug rig), and a child that kept drawing under a
/// disabled parent would be the same trap as a hidden parent with visible children.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Disabled;

/// Marks a node whose **children** are switched off, while the node itself
/// stays on: everything under it is off exactly as if each child carried
/// [`Disabled`], and the node keeps drawing, colliding and running its own
/// scripts.
///
/// What the engine's region streaming writes on a stream region it has put
/// away (see [`StreamRegion`]), and what `node.childrenEnabled = false` writes
/// from a script. One component on one node switches a whole room, and it
/// never touches a child's own `Disabled`: a script that switched one of the
/// children off keeps its setting through any number of streaming switches.
///
/// A runtime flag, like [`Persistent`]: never authored in a scene file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChildrenOff;

/// A node whose contents the engine streams: while no focus node (by default
/// every node tagged `player`) is near its box, its children are switched off
/// ([`ChildrenOff`]) and cost nothing; the node itself stays on.
///
/// The box is in the node's own frame (`min`..`max`, before its rotation and
/// scale are applied, which streaming ignores: it measures the box at the
/// node's position). Authored in the scene (`stream_region`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamRegion {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl Default for StreamRegion {
    fn default() -> Self {
        Self { min: [-8.0, -6.0, -1.0], max: [8.0, 6.0, 1.0] }
    }
}

/// Marks a node (and everything under it) as surviving a scene swap — the
/// DontDestroyOnLoad equivalent. A persistent node keeps its entity, its
/// components, its physics body and its running scripts: `start` does not
/// re-fire, because the node never stopped existing.
///
/// A marker for the same reason [`Disabled`] is one: presence = persistent, and
/// the ordinary node (which is every node in every scene written so far) costs
/// nothing and serializes to nothing.
///
/// **The whole subtree goes with it.** Carrying a music player across a scene
/// change and leaving its audio source behind would be a trap, and the useful
/// unit — a HUD, a party, a save-game manager — is a folder, not a leaf.
///
/// This is a runtime flag: it is set from a script (`node.persistent = true`),
/// not authored in a scene file. A node is only ever persistent relative to a
/// swap that happens while the game runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Persistent;

/// The scene an additively-loaded node came from — what `scene.unload(name)`
/// removes. Absence means "belongs to the base scene", so the nodes the editor
/// opened are never candidates for unloading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SceneTag(pub String);

/// Marks a `Matter::Mesh` node as a static collider you can walk on — the editor bakes
/// its triangles (in world space) into the physics sim at Play. The model isn't a
/// dynamic body; it's environment geometry (a level/map). Presence = collidable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeshCollider;

/// Marks any node as a static collider auto-shaped from its geometry — the "collidable"
/// switch. At Play the editor builds the matching static collision shape sized to the
/// node's `Matter` + world transform (Cube → box, Sphere → sphere, Capsule → capsule,
/// Mesh → triangle mesh), so a primitive is collidable without a dynamic rigidbody (just
/// like a mesh collider). Resize/reshape it by scaling/rotating the node — the collider
/// tracks the geometry. Presence = collidable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Collidable;

/// Keeps this node out of every navmesh bake, whatever else it is.
///
/// A navmesh bakes what a character would collide with, which is the answer
/// that stays right as a level changes — but it is not always the answer you
/// want. A glass floor, a piece of set dressing a character should walk around
/// rather than over, a ceiling that happens to be flat enough to stand on: all
/// of them collide, and none of them is ground.
///
/// Presence = excluded. It overrides everything else, including a layer filter
/// that would otherwise include the node, because "not this one" is the thing
/// you reach for when the general rule is right and one object is not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NavMeshExclude;

/// On-demand terrain generation spec (G2 galaxy streaming): the RON-serialized
/// `PlanetFill` recipe for this Terrain node's field. A body carrying this needs
/// no `.cfield` on disk at all — when something first approaches, the engine
/// generates the field from this spec on a background thread (deterministic per
/// seed), and player edits saved to a save-slot dir take priority over
/// regeneration. Written by the Lua construction API (`node:setTerrainGen{...}`);
/// the payload stays an opaque string here (core doesn't know `PlanetFill`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerrainGen(pub String);

/// Paint finer than the voxels on this Terrain node: each voxel painted
/// with a texture slot holds 2 or 4 smaller cells a side, so a stroke
/// narrower than a voxel keeps its own shape. 0 (or no component) paints
/// whole voxels, as every terrain did before. Only blocks someone paints
/// fine cost memory. Written by the Terrain tab and
/// `node:setTerrainFinePaint`; read by `floptle_field::ChunkField::set_fine_paint`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerrainFinePaint(pub u8);

impl TerrainFinePaint {
    /// The factors a terrain can paint at: off, 2 or 4 cells a voxel side.
    pub const FACTORS: [u8; 3] = [0, 2, 4];
}

/// The planet generator's current version: what a spec made today is stamped
/// with, so ground generated from it stays as it is when a later engine
/// changes how a planet is made. Each change to the generator's output takes
/// the next number and is keyed on it (`floptle_field::procgen`), and an older
/// spec keeps the rules it was made under. It lives here, not with the
/// generator, because a project's own setting names it too.
pub const TERRAIN_GENERATOR: u32 = 5;

/// Makes a [`Collidable`] node's static collider a **trigger**: bodies pass
/// straight through it (no blocking, no push-out), but overlap still fires the
/// `onTriggerEnter` / `onTriggerStay` / `onTriggerExit` script hooks — the
/// portal / pickup-zone / checkpoint primitive. Lives alongside `Collidable`
/// (the Inspector's "trigger" switch on the Collider component); on its own it
/// does nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trigger;

/// Marks a node as carrying **vertex paint** — per-vertex color the brush authored,
/// stored outside the scene (`<project>/paint/<scene>.vpaint`) because per-vertex
/// arrays have no business in a `.ron`.
///
/// `id` is a stable per-node key, not an `Entity`: undo respawns the whole `World`, so
/// entity handles don't survive it — the same reason `Matter::Terrain { id }` exists.
/// The paint file keys off this id, and the renderer resolves it to a base offset in
/// the `vpaint` store.
///
/// This is an additive component rather than a `Matter` field on purpose. Paint is
/// orthogonal to what a node *is* (a Mesh and a Primitive are both paintable), and
/// every primitive of a shape shares one `MeshId` — so paint cannot live on the
/// geometry. See `docs/subsystems/materials-and-textures.md` §3.1/§9.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexPaint {
    pub id: u32,
}

/// texture painting: this node carries a hand-painted texture (per-part paint images on a
/// unique per-triangle atlas — see the editor's `paint_tex`). A stable id (not `Entity`,
/// which `restore()` invalidates) keys the editor's image store, exactly like
/// [`VertexPaint`] — so undo survives a World rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexturePaint {
    pub id: u32,
}

/// Attaches a layered animation controller asset (`*.actl.ron`) to a node. The
/// runtime it drives lives editor/runtime-side; this is just the reference —
/// the same discipline as `Matter::Mesh { asset_path }`. On a rigged Mesh node
/// it poses the model's parts; on any other node it animates the node itself +
/// its descendants (matched by scene `Name`) — cutscenes, doors, platforms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnimController {
    /// Controller asset key: project-relative path without extension
    /// (`animation_controllers/Player`).
    pub asset: String,
}

/// Attaches a particle effect asset (`*.vfx.ron`) to a node — the node becomes
/// the effect's emitter transform. Same reference discipline as [`AnimController`]:
/// the timeline/sim runtime lives editor/runtime-side (`floptle-vfx`); this is
/// just the asset key plus how playback starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParticleSystem {
    /// Effect asset key: project-relative path without extension (`vfx/360Slash`).
    pub asset: String,
    /// Start playing the moment Play begins (`false` = a script triggers it).
    pub play_on_start: bool,
}

/// Whether a node's geometry is drawn. A node with **no** `Visible` component renders
/// normally (visible is the default); attaching `Visible(false)` hides its mesh/shape
/// and everything under it (see [`is_hidden`]) — it keeps its transform and physics.
/// Scripts toggle it with `node.visible = true/false` to show/hide visuals on the fly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visible(pub bool);

impl Default for Visible {
    fn default() -> Self {
        Visible(true)
    }
}

/// A scene's lighting, held on a single mandatory "Lighting" node every scene
/// carries: a directional key light plus flat ambient. These are plain fields a
/// script can read and write to drive game-time light changes; the renderer turns
/// them into the frame's light. `direction` need not be unit — the renderer
/// normalizes it.
///
/// `stars` switches the key light to stars mode: the directional light turns
/// off and every [`CelestialBody`] with `luminosity > 0` becomes a real point
/// light source — light radiates from each star's world position with
/// inverse-square falloff, so terminators wrap planets, shadow directions
/// line up radially, far sides go genuinely dark, and a binary system just
/// works (up to 4 stars reach the shaders, brightest-at-camera first).
/// `direction`/`color` are ignored while it's on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Light {
    pub direction: [f32; 3],
    /// Stars mode: luminous celestial bodies are the key lights.
    pub stars: bool,
    /// Stars mode: the brightest star lights the scene from `direction`
    /// instead of from where it is, until this is turned off. A held sunrise,
    /// a scripted night, a dusk that lasts a level. The star's distance,
    /// colour and strength stay its own, and the other stars are untouched.
    pub key_override: bool,
    /// With `key_override`: the star's light is `color × intensity` too.
    pub key_override_color: bool,
    pub color: [f32; 3],
    pub ambient: [f32; 3],
    /// **The base light every 2D surface gets**, before any 2D light is added.
    ///
    /// Separate from `ambient` above, which is the 3D one, because the two want
    /// opposite defaults. 3D ambient is a dim fill under a key light. This is
    /// the whole light a flat scene has until you place one — so it defaults to
    /// White, and adding a light to a 2D scene can only ever make it brighter.
    ///
    /// Turning it down is how you get a dark room for a torch to carve a circle
    /// out of. That has to be the deliberate act: a first light that blacked out
    /// the level would read as the feature being broken, which is exactly how it
    /// was reported.
    pub ambient_2d: [f32; 3],
    /// Whether 2D lights cast shadows at all. Off, no 2D light marches a
    /// shadow whatever its own `shadows` says; on, each light decides. The
    /// one switch for a game's "2D shadows" setting.
    pub shadows_2d: bool,
    /// Screen pixels between the samples a 2D shadow is traced with: 1 is
    /// every pixel, the most exact; 2 and 4 cost about a half and a quarter,
    /// and a caster thinner than the step can let light through.
    pub shadow_step_2d: f32,
    /// Brightness multiplier on the key (directional) light color.
    pub intensity: f32,
    /// Sun shadows: the field is marched from each shaded point toward the light
    /// (SDF soft shadows), so terrain/blobs cast on everything and meshes cast via
    /// their collider proxy shapes. All the knobs below only apply when `true`.
    pub shadows: bool,
    /// 0 = razor-hard edge (PS1) … 1 = dreamy-soft penumbra. Maps to the penumbra
    /// sharpness `k` in the shadow march (analytic softness — no blur kernels).
    pub shadow_softness: f32,
    /// How dark full shadow gets, 0..1 (1 = the directional light fully blocked;
    /// ambient still fills, so the scene never goes pitch black).
    pub shadow_strength: f32,
    /// Shadows darken *toward this color* instead of plain black — purple dusk,
    /// sepia, horror green. Black = neutral darkening.
    pub shadow_tint: [f32; 3],
    /// 0 = smooth penumbra; 2..=8 = posterize it into that many bands (toon/retro).
    pub shadow_quantize: u32,
    /// Bayer-dither the penumbra (pairs with `shadow_quantize` + retro mode for the
    /// classic PS1 dithered shadow edge).
    pub shadow_dither: bool,
    /// Max distance (world units) a shadow ray marches before giving up — a perf
    /// fence; far geometry simply stops casting past it.
    pub shadow_distance: f32,
    /// Most steps a sun-shadow ray takes (8..=64). The march is most of what
    /// shadows cost, so this is the knob a low quality setting turns: fewer
    /// steps end a ray sooner, at the price of shadows that thin out behind
    /// long or intricate casters.
    pub shadow_steps: u32,
    /// Sun shadows from a shadow map rather than the field march: every
    /// drawn mesh (map geometry, models, characters, terrain chunks) is
    /// rendered once from the sun, and each pixel does a few filtered
    /// lookups. The cost stays flat however many casters a level has, and
    /// map-tool geometry casts, which the march never saw. Distance-field
    /// matter that is not drawn as a mesh (blobs) casts only in the march.
    pub shadow_map: bool,
    /// The shadow map's edge in texels, a power of two from 512 to 4096. It
    /// covers the same ground at any size, so a bigger map is crisper and a
    /// smaller one is cheaper: a settings screen's "shadow quality".
    pub shadow_map_size: u32,
    /// The shadow map's near cascade, in world units: a second map of the
    /// same size drawn over this much ground around the camera, so a
    /// character near it keeps the detail a short shadow reach would give
    /// while the main map still reaches `shadow_distance`. One map's texel
    /// is `shadow_distance` × 1.7 / `shadow_map_size`; at a few hundred
    /// metres that is wider than a hand, and a person-sized caster gets two
    /// or three texels and a blotchy self-shadow. 0 = one map, as before.
    ///
    /// Drawn only past a long reach (see
    /// [`SHADOW_NEAR_FROM_DISTANCE`](Self::SHADOW_NEAR_FROM_DISTANCE)), so a
    /// scene whose single map was already fine looks and costs what it did,
    /// unless [`shadow_near_always`](Self::shadow_near_always) says
    /// otherwise. It costs one more depth pass, over the casters inside its
    /// box.
    pub shadow_near_distance: f32,
    /// Draw the near cascade whenever `shadow_near_distance` is set and
    /// shorter than half the shadow reach, not only past
    /// [`SHADOW_NEAR_FROM_DISTANCE`](Self::SHADOW_NEAR_FROM_DISTANCE).
    pub shadow_near_always: bool,
    /// How far a lit point is pushed along its normal before it looks the
    /// shadow map up, in the map's texels (default 1.5). More stops a surface
    /// shadowing itself in stripes (acne); too much lifts a shadow off the
    /// foot that casts it (peter-panning). Each cascade scales it by its own
    /// texel.
    pub shadow_normal_offset: f32,
    /// How much nearer the sun a point's depth is taken before it is compared
    /// with the map, in the map's texels (default 2). The same trade as
    /// `shadow_normal_offset`, along the sun rather than the normal.
    pub shadow_depth_bias: f32,
    /// How far the sun turns, in degrees, before the shadow map follows it
    /// (default [`SHADOW_SUN_STEP`](Self::SHADOW_SUN_STEP), 0, which follows
    /// every frame). The map is drawn toward the sun direction rounded to a fixed
    /// grid of directions, so it holds still while the sun crosses one cell
    /// and moves once when it crosses into the next. The lighting itself still
    /// follows the sun every frame.
    ///
    /// A sun that turns a little every frame (a day cycle, a planet's spin)
    /// otherwise turns the map's texel grid every frame, and every shadow
    /// edge steps between texels. Worse on a big world: the map's world-fixed
    /// snap is measured from the origin, and far from it the smallest turn
    /// moves that grid by many texels, so the edges jitter randomly from one
    /// frame to the next. A still sun looks exactly as it did.
    pub shadow_sun_step: f32,
    /// Contact shadows: a short screen-space trace that catches what the marched
    /// field cannot. A dynamic mesh casts through a collider proxy — a box or a
    /// capsule — so a character's shadow is a capsule's, and the place that reads
    /// worst is the contact between a foot and the floor. This shadows from the
    /// real silhouette of whatever is on screen instead.
    pub contact_shadows: bool,
    /// How far the contact trace reaches, in world units. Short is the point:
    /// this is the shadow under a foot, in a seam, behind a bolt.
    pub contact_length: f32,
    /// Samples along that trace.
    pub contact_steps: u32,
    /// How dark a contact shadow gets (0..1), before the shared shadow tint and
    /// strength are applied on top.
    pub contact_strength: f32,

    /// Screen-space reflections: reflective surfaces show the scene itself, and
    /// not only the captured sky.
    ///
    /// Every physical material with some reflectivity picks this up at once —
    /// there is no per-material switch, because "does a mirror show the room"
    /// is a fact about the renderer rather than about one surface. What each
    /// material still decides is how much it reflects
    /// ([`Material::reflectivity`](crate::Material::reflectivity)) and how
    /// sharply ([`Material::roughness`](crate::Material::roughness)).
    ///
    /// Off by default, and: it costs a march per reflective pixel
    /// and a copy of the frame, and a scene that never wanted mirrors should not
    /// pay for them. What it cannot do is show anything the camera cannot —
    /// whatever is off-screen, behind the viewer or hidden behind something
    /// nearer falls back to the sky, which is why this is a complement to the
    /// environment map and not a replacement for it.
    pub reflections: bool,
    /// How far a reflected ray travels, in world units, before giving up. This
    /// is the reflection's reach: a puddle showing a building across the street
    /// needs more of it than a polished floor showing the table on it. Costs
    /// nothing extra to raise — the step count is fixed — but a long reach
    /// spreads the same samples thinner, so raise the steps with it.
    pub reflection_distance: f32,
    /// Samples along that ray (quality against cost).
    pub reflection_steps: u32,
    /// How thick the surfaces in the depth buffer are assumed to be, in world
    /// units. The depth buffer records where each surface is and says nothing
    /// about how solid it is, so this is the window in which a ray that has gone
    /// behind a surface counts as having HIT it rather than having passed by
    /// somewhere behind it. Too small and reflections come out speckled with
    /// holes; too large and thin objects — railings, leaves, grates — smear
    /// their colour over whatever is truly behind them.
    pub reflection_thickness: f32,
    /// The most a single reflected bounce may carry, in the same light units
    /// everything else is measured in. **0 turns the cap off.**
    ///
    /// A screen-space reflection reads the picture the frame before it finished,
    /// and that picture already contains its own reflections. Two mirrors facing
    /// each other therefore re-reflect each other every frame, and a polished
    /// metal loses almost nothing per pass — so anything both of them can see
    /// does not settle at some bright value, it climbs, one bounce per frame,
    /// until the pair is a white blob. It looks like the renderer failing rather
    /// than like a hall of mirrors.
    ///
    /// This is the ceiling that makes it settle instead. Ordinary highlights sit
    /// well underneath and pass through untouched; raise it if a scene's lights
    /// are genuinely brighter than this and their reflections are coming out
    /// dimmed, lower it if facing mirrors still bloom more than you want.
    pub reflection_clamp: f32,

    /// How many depth layers of **glass** a frame draws, 1..=4.
    ///
    /// A see-through surface refracts by sampling the picture of everything
    /// behind it, and that picture has to be taken before the surface is drawn.
    /// One picture therefore gives one correct layer — the nearest — and the
    /// pane behind it shows nothing of what is behind *it*. Raising this takes
    /// the picture again between groups of glass, working from the back
    /// forwards, so a fish tank can be six panes and a window can have a bottle
    /// standing behind it.
    ///
    /// Each extra layer costs one more capture of the scene and one more pass,
    /// and only while something see-through is actually in view. 1 is the
    /// cheapest.
    pub refraction_layers: u32,

    /// Depth fog: blend everything toward `fog_color` between `fog_start` and
    /// `fog_end` world units from the camera. Dirt-cheap (one mix per fragment) and
    /// off by default. The skybox stays crisp, so match `fog_color` to the horizon
    /// (or the background color) to avoid a seam.
    pub fog: bool,
    pub fog_color: [f32; 3],
    /// World distance where fog begins (fully clear nearer than this).
    pub fog_start: f32,
    /// World distance where fog is full (fully `fog_color` past this).
    pub fog_end: f32,
    /// Dither the fog gradient to hide 8-bit banding on long, slow ramps.
    pub fog_dither: bool,
    /// Dither amplitude (0..1); scaled to a sub-percent nudge of the fog factor.
    pub fog_dither_strength: f32,
    /// Volumetric mode: instead of a flat distance ramp, march real fog media —
    /// a height-bounded layer with drifting noise, so hills poke out of ground
    /// mist and beams of distance thicken naturally. Uses `fog_color` and the
    /// dither settings; `fog_start`/`fog_end` don't apply.
    pub fog_volumetric: bool,
    /// Media density per world unit (how quickly things disappear into it).
    pub fog_density: f32,
    /// World height (y) of the fog layer's top — media fills below this.
    pub fog_height: f32,
    /// Softness of the layer's top edge in world units (bigger = mistier boundary).
    pub fog_falloff: f32,
    /// How much drifting noise breaks up the media (0 = uniform, 1 = patchy).
    pub fog_noise: f32,
    /// Noise feature size, world units per pattern repeat (bigger = broader wisps).
    pub fog_noise_scale: f32,
    /// Volumetric only — how much of the scene's own light scatters in the media.
    /// 0 is the flat fog colour (the pre-injection look, reached exactly); 1 lights
    /// the fog by the sun, the point lights and the baked bounce; past 1
    /// exaggerates rather than blending further.
    pub fog_light: f32,
    /// Scattering anisotropy (-0.9..0.9). Positive scatters forward, so the media
    /// blooms toward the light and shafts read; 0 is an even glow. A mote of fog
    /// has no normal — this is the knob that does the job `N·L` does elsewhere.
    pub fog_anisotropy: f32,
    /// Volumetric only — how strongly the sun (or the stars) scatter in the
    /// media, on top of `fog_light`. 1 is as before.
    pub fog_sun: f32,
    /// Volumetric only — how strongly the placeable lamps scatter in the media,
    /// on top of `fog_light` and each lamp's own `fog`. 1 is as before.
    pub fog_lamps: f32,
    /// Volumetric only — how much of the ambient and baked bounce lights the
    /// media, on top of `fog_light`. 1 is as before.
    pub fog_ambient: f32,
    /// Volumetric only — a ceiling on the light the media scatters, on its
    /// brightest channel, in multiples of the fog colour. The hue is kept.
    /// Looking into a bright sun through forward-scattering fog can reach many
    /// times the fog colour; this is what keeps it from washing out to white.
    /// 0 is no ceiling (as before).
    pub fog_clamp: f32,
    /// Volumetric only — read `fog_color` as the fog's LOOK rather than its
    /// albedo. Lit fog multiplies its colour by the light reaching it, so a
    /// colour picked by eye to match a daytime horizon comes out several
    /// times brighter under an HDR sun. With this on, the scattered light is
    /// divided by how strong the sun (or stars) and ambient light are (never
    /// by less than 1): in daylight the fog averages the colour you chose and
    /// still brightens toward the sun and darkens in shadow, and at dusk or
    /// night, where that light is under 1, it darkens as before. Off is as
    /// before.
    pub fog_normalize: bool,
    /// Steps the per-pixel fog march takes (quality against cost).
    pub fog_steps: u32,
    /// March the sun shadow at every fog step. This is what turns lit fog into
    /// actual beams, and it is essentially the entire cost of lit fog.
    pub fog_shafts: bool,
    /// The shafts read the sun shadow map instead of marching the field at
    /// every fog step: a few lookups a step, many times cheaper, where the
    /// scene has a shadow map (`shadow_map`). The shafts come out a little
    /// softer and lighter. Off in a scene made before it existed; a new
    /// scene starts with it on.
    pub fog_shafts_map: bool,
    /// flat ramp only — how much of the fog the **sky** takes at the horizon
    /// (0..1), weighted so the zenith keeps whatever is painted there.
    ///
    /// Fog that tints surfaces and stops reads as fog only while its colour is
    /// near the sky's; every colour darker than the background reads as no
    /// fog at all, hills gone to silhouette against air that never moved. 0
    /// keeps that surfaces-only look for a
    /// scene that wants it. Volumetric fog ignores this — it is a real medium
    /// and reaches the sky by marching it.
    pub fog_sky: f32,
    /// Fog on a round world. Off, fog heights are world `y` and the horizon is
    /// the world's horizontal — right for a flat level. On, they are measured
    /// from the nearest celestial body: `fog_height` is an altitude over its
    /// surface, the volumetric layer is a shell around it, and the sky blend
    /// leans on that body's horizon wherever you stand on it.
    pub fog_follows_body: bool,
    /// Keep the answer to `skyOcclusion` in a grid round the camera, for calls
    /// at this reach (world units), instead of marching four rays from every
    /// pixel. Worth it where a scene is crowded with collider proxies (a beach
    /// full of crew, crates, a dock and boats), where the march is dearest.
    /// It answers one reach; a call at any other reach marches as before.
    /// One view keeps it and any other camera (a render target, a reflection
    /// probe) marches; a scene with Field Shapes is not cached. Cover comes
    /// out a little softer than the march. 0 is off, the default, and every
    /// call marches as before.
    pub sky_cache_reach: f32,
}

impl Light {
    /// The ceiling on [`sky_cache_reach`](Self::sky_cache_reach): half the
    /// cache's outermost cube, which is 384 units across. A fence against a
    /// mistyped number rather than a tuned limit.
    pub const MAX_SKY_CACHE_REACH: f32 = 192.0;

    /// The reach the sky cache answers, `None` while it is off: the authored
    /// [`sky_cache_reach`](Self::sky_cache_reach), with anything not above 0
    /// (or not a number) off and anything past the ceiling held at it.
    pub fn sky_cache(&self) -> Option<f32> {
        (self.sky_cache_reach > 0.0).then(|| self.sky_cache_reach.min(Self::MAX_SKY_CACHE_REACH))
    }

    /// The ceiling on [`refraction_layers`](Self::refraction_layers).
    ///
    /// Lives here rather than in the renderer because the scene format clamps
    /// against it while loading, and a second copy of the number over there is
    /// how a `.ron` written by one version stops meaning the same thing in the
    /// next. Past four, a scene wants a renderer that sorts glass per fragment,
    /// which is a different technique rather than a bigger number.
    pub const MAX_REFRACTION_LAYERS: u32 = 4;

    /// The near cascade's reach a scene gets unless it says otherwise
    /// ([`shadow_near_distance`](Self::shadow_near_distance)).
    pub const SHADOW_NEAR_DISTANCE: f32 = 40.0;

    /// The shadow reach past which the near cascade is drawn. The default
    /// 150 m stays one map, as it always was, at any map size; a game that
    /// stretches its reach past this gets the near detail. By reach rather
    /// than by texel: a small map is a choice of soft, cheap shadows (a
    /// settings screen's "low"), and drawing a second map for it would make
    /// "low" both sharper and dearer.
    pub const SHADOW_NEAR_FROM_DISTANCE: f32 = 160.0;

    /// How far the sun turns, in degrees, before the shadow map follows it,
    /// unless a scene says otherwise
    /// ([`shadow_sun_step`](Self::shadow_sun_step)): 0, every frame, as it
    /// always was. Opt-in, because a fast day cycle crosses a small step
    /// several times a second and each crossing moves every edge at once,
    /// which measured worse than following (Solar, 11-25); a slow sun over a
    /// big world is where a step pays.
    pub const SHADOW_SUN_STEP: f32 = 0.0;
}

impl Default for Light {
    fn default() -> Self {
        Self {
            direction: [0.4, 0.9, 0.45],
            stars: false,
            key_override: false,
            key_override_color: false,
            color: [1.0, 0.98, 0.92],
            ambient: [0.12, 0.12, 0.16],
            ambient_2d: [1.0, 1.0, 1.0],
            shadows_2d: true,
            shadow_step_2d: 1.0,
            intensity: 1.0,
            shadows: true,
            shadow_softness: 0.35,
            shadow_strength: 1.0,
            shadow_tint: [0.0, 0.0, 0.0],
            shadow_quantize: 0,
            shadow_dither: false,
            shadow_distance: 150.0,
            shadow_steps: 64,
            shadow_map: false,
            shadow_map_size: 2048,
            shadow_near_distance: Self::SHADOW_NEAR_DISTANCE,
            shadow_near_always: false,
            shadow_normal_offset: 1.5,
            shadow_depth_bias: 2.0,
            shadow_sun_step: Self::SHADOW_SUN_STEP,
            contact_shadows: false,
            contact_length: 0.35,
            contact_steps: 12,
            contact_strength: 0.9,
            reflections: false,
            reflection_distance: 30.0,
            reflection_steps: 32,
            reflection_thickness: 0.5,
            reflection_clamp: 8.0,
            // Two, not one: a fish tank, a window with something behind it and a
            // pair of doors are the ordinary cases, and all three are wrong at
            // one. The second layer costs nothing in a scene with no glass in it
            // and one extra capture in a scene that has some.
            refraction_layers: 2,
            fog: false,
            fog_color: [0.6, 0.65, 0.72],
            fog_start: 40.0,
            fog_end: 200.0,
            fog_dither: false,
            fog_dither_strength: 0.5,
            fog_volumetric: false,
            fog_density: 0.02,
            fog_height: 6.0,
            fog_falloff: 8.0,
            fog_noise: 0.5,
            fog_noise_scale: 24.0,
            fog_light: 1.0,
            fog_anisotropy: 0.6,
            fog_sun: 1.0,
            fog_lamps: 1.0,
            fog_ambient: 1.0,
            fog_clamp: 0.0,
            fog_normalize: false,
            fog_steps: 16,
            fog_shafts: true,
            fog_shafts_map: false,
            fog_sky: 1.0,
            fog_follows_body: false,
            sky_cache_reach: 0.0,
        }
    }
}

/// Whether a node's collider shape casts sun shadows (as a proxy occluder in the
/// shadow march). A node with **no** `CastShadow` component casts by default —
/// attach `CastShadow(false)` to opt a collider out of shadowing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CastShadow(pub bool);

impl Default for CastShadow {
    fn default() -> Self {
        CastShadow(true)
    }
}

/// How slippery this node's surface is: what touches it grips by its own
/// friction times this. A node without one grips as it always has (1). Ice is
/// about 0.1, wet rock 0.5; above 1 is grippier than the body's own friction
/// says. On any collider: a static body, a collidable mesh, a whole terrain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceFriction(pub f32);

/// The **shape a light emits from**, which is the difference between a highlight
/// that is a pinprick and one that is a window.
///
/// `Point` is the zero-size case and the default, so a light that never touches
/// this shades exactly as it always did. Everything else is oriented by the
/// node's own rotation: a `Rect` and a `Disk` face the node's **forward** (its
/// local -Z, the same direction a camera looks), and a `Tube` lies along the
/// node's local X.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum LightShape {
    /// A dimensionless point — the light every engine starts with.
    #[default]
    Point,
    /// A glowing sphere: a bulb with actual size. The cheapest step away from a
    /// point, and the one that softens a highlight into a disc and a shadow
    /// terminator into a gradient.
    Sphere { radius: f32 },
    /// A rectangle in the node's local XY plane — a window, a softbox, a screen.
    /// Emits out of its front face unless `two_sided`.
    Rect { width: f32, height: f32, two_sided: bool },
    /// A disc in the node's local XY plane — a downlight, a porthole.
    Disk { radius: f32, two_sided: bool },
    /// A capsule along the node's local X: a strip light, a neon bar, a sabre.
    /// Emits in every direction, and streaks its highlight along its length.
    Tube { length: f32, radius: f32 },
}

/// The cone angle at and above which a lamp is not a spot at all.
///
/// 180° rather than 360°, because the angle is the full cone: a 180° cone is
/// already a whole hemisphere, and past that the "cone" contains every direction
/// a surface in front of the lamp could be. Anything at or over this is packed
/// as an ordinary omnidirectional light and costs the shader nothing.
pub const OMNI_ANGLE: f32 = 180.0;

/// Narrowest a spot may be, in degrees. A cone with no width lights nothing, and
/// a zero here would read in the viewport as the lamp having stopped working.
pub const MIN_SPOT_ANGLE: f32 = 1.0;

/// Is this lamp aimed?
///
/// One predicate rather than `< 180.0` written in eight places, because the
/// boundary is the thing that has to agree between the gather, the Inspector,
/// the gizmo, the scene writer and the script API — and eight copies of a
/// comparison is eight chances for one of them to be `<=`.
pub fn is_spot(spot_angle: f32) -> bool {
    spot_angle.is_finite() && spot_angle < OMNI_ANGLE
}

impl LightShape {
    /// The largest half-dimension of the emitter, in world units — how far the
    /// light's own surface reaches from the node. Zero for a point.
    ///
    /// This is what the renderer widens a specular lobe and softens a terminator
    /// by, so a shape with no size falls back to the point-light response
    /// numerically and not just conceptually.
    pub fn extent(&self) -> f32 {
        match self {
            LightShape::Point => 0.0,
            LightShape::Sphere { radius } | LightShape::Disk { radius, .. } => radius.max(0.0),
            LightShape::Rect { width, height, .. } => (width.max(*height) * 0.5).max(0.0),
            LightShape::Tube { length, radius } => (length * 0.5).max(*radius).max(0.0),
        }
    }

    /// A short name for menus and the Inspector.
    pub fn label(&self) -> &'static str {
        match self {
            LightShape::Point => "point",
            LightShape::Sphere { .. } => "sphere",
            LightShape::Rect { .. } => "rect",
            LightShape::Disk { .. } => "disk",
            LightShape::Tube { .. } => "tube",
        }
    }
}

/// Which surface a terrain's physics collides with.
///
/// The picture is the **drawn** surface: the triangles extracted from the
/// voxel field, which chord across every curve in it by up to a fraction of a
/// voxel — inside a bulge, outside a hollow — and on a large voxel that is a
/// visible distance. Colliding with the drawn surface is what makes "I can
/// see the ground under my feet" and "the ground is under my feet" the same
/// statement, so it is the default. The **field** is the pre-0.92 behaviour:
/// smoother than the picture, cheaper to query, and never meshes anything —
/// a headless server that draws nothing may prefer it, and a project that
/// tuned its physics against it can keep it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerrainCollision {
    /// The triangles you see (the default).
    #[default]
    Drawn,
    /// The voxel field itself.
    Field,
}

/// What an entity is made of, interpreted by the renderer. Placed via the
/// entity's `Transform`; free of GPU handles.
#[derive(Clone, Debug, PartialEq)]
pub enum Matter {
    /// A lit, textured polygon primitive.
    Primitive { shape: Shape, color: [f32; 3] },
    /// Raymarched analytic SDF "blob" (morphing smin-blended spheres).
    Blob { scale: f32 },
    /// An imported polygon mesh (glTF), referenced by its asset path. The renderer
    /// (editor) maps the path to its registered GPU mesh parts.
    Mesh { asset_path: String },
    /// A group / "empty" — renders nothing, but has a transform and can parent other
    /// nodes (a folder for organizing the scene, or a rig root like a player).
    Empty,
    /// An editable map-building polygon mesh (blockout shapes, per-face
    /// materials, vertex/edge/face modeling — docs/map-tools.md).
    /// Like `Terrain`, the geometry does not live on the component: `id` is a
    /// stable per-mesh key into the editor's map store, persisted to a
    /// per-scene sidecar (`maps/<scene>.map.ron`), because Entity indices die
    /// on undo/reload and big data can't ride the per-frame scene snapshot.
    MapMesh { id: u32 },
    /// Editable SDF terrain — like a blob, but a sculptable/paintable voxel field.
    /// The transform places its volume; the field data lives alongside the scene.
    /// `id` is a stable per-terrain key (Entity indices aren't stable across load),
    /// so each terrain's field file + combine slot can be matched back on reload.
    /// `collision` picks the surface bodies collide with — see
    /// [`TerrainCollision`].
    Terrain { id: u32, collision: TerrainCollision },
    /// A camera viewpoint — its transform is the camera pose; `fov_y` is the vertical
    /// field of view in radians. One camera holds play-mode authority at a time
    /// (`active`); the gameplay view renders from it, switchable for cutscenes.
    ///
    /// A non-empty `target` makes the camera a render target: every frame it
    /// renders the world into a live texture addressable as `rt:<target>` from
    /// any material or UI image — cockpit screens, security monitors, mirrors.
    /// `cull_mask` is a bitmask over the project's layers (bit i = layer i
    /// visible; `u32::MAX` = everything) applied wherever this camera renders.
    ///
    /// `target_w`/`target_h` are the target texture's size in pixels and
    /// `target_hz` how often it redraws (0 = every frame); [`Matter::TARGET_W`]
    /// and [`Matter::TARGET_H`] are the defaults.
    ///
    /// `ortho` switches to an orthographic projection `ortho_height` world units
    /// tall at every distance (`fov_y` is then unused) — what a 2D, strategy or
    /// isometric camera wants, since under perspective a layer further back is
    /// drawn smaller and two tilemaps at different Z cannot line up. The height
    /// is the full height, the same number
    /// [`floptle_render::Projection::Orthographic`] takes; width follows from
    /// the viewport's aspect.
    Camera {
        fov_y: f32,
        active: bool,
        target: String,
        cull_mask: u32,
        target_w: u32,
        target_h: u32,
        target_hz: f32,
        /// Orthographic rather than perspective. `fov_y` is unused when set.
        ortho: bool,
        /// The world-space height the view covers when `ortho`. Ignored otherwise.
        ortho_height: f32,
        /// Cameras drawn on top of this one's picture, by node name, bottom
        /// first. Each draws only its own layers over a cleared depth buffer,
        /// so what it shows is never hidden by the world behind it — the
        /// first-person arms that would otherwise push into a wall.
        stack: Vec<String>,
        /// When this camera is stacked on another: lay its picture over
        /// *after* the base camera's depth of field and motion blur, so they
        /// leave it sharp, rather than with the rest of the picture (the
        /// default), where it is blurred by its own distance like anything
        /// else. A viewmodel or a cockpit usually wants it.
        post_after: bool,
        /// What a render-target or stacked camera draws besides its nodes.
        /// All on by default; a small picture-in-picture camera turns off
        /// what it does not need, and pays only for the rest.
        draws: CameraDraws,
        /// The nearest and farthest a perspective camera draws, metres: 0.05
        /// and 300 km unless a game sets them. A nearer far plane is a view
        /// distance setting: what lies past it is not drawn. Unused when
        /// `ortho`, which draws its own depth.
        near: f32,
        far: f32,
    },
    /// A placeable point/omni light. Its world position is the node's transform
    /// translation; `range` is the radius at which its contribution falls to ~zero.
    /// (The scene's single directional/ambient key stays the special `Light` node.)
    PointLight {
        color: [f32; 3],
        intensity: f32,
        range: f32,
        shape: LightShape,
        /// Cast local shadows: this lamp stops at the walls between it and what
        /// it is lighting, instead of shining through them.
        ///
        /// Per-lamp and off by default, because it costs a march per lit pixel
        /// per casting light and most lamps in a level do not need it — a strip
        /// under a counter, a glow inside a sign, a fill light placed exactly so
        /// it has nothing to be blocked by. The ones that do are the ones a
        /// player can walk around: a torch on a wall, a lamp in a doorway.
        ///
        /// It shadows from what is on screen. An occluder the camera cannot see
        /// cannot cast, so a wall shadows correctly while it is in frame and
        /// stops when you look away from it. The scene-wide quality and darkness
        /// are on the Lighting node, not here.
        shadows: bool,
        /// **Aim it.** The full cone angle in degrees, down the node's local −Z —
        /// the same axis a camera looks down, so pointing a lamp and pointing a
        /// camera are the same gesture and the same gizmo.
        ///
        /// [`OMNI_ANGLE`] (180°) or more means **no cone at all**, which is the
        /// default and is exactly the omnidirectional light this has always
        /// been. A spot is not a second kind of node here: aiming is a property
        /// a lamp has or does not have, and every other property — the emitter
        /// shape, the range, the local shadows, the layer mask, the fog
        /// injection — is the same question either way.
        ///
        /// A **full** angle rather than a half angle because that is the number
        /// on a real fixture and the one every other engine's Inspector shows.
        /// The half-angle is what the shader wants and the conversion happens
        /// once, where the light is packed.
        spot_angle: f32,
        /// How much of the cone's edge is falloff rather than full brightness,
        /// 0–1. At 0 the edge is a hard circle; at 1 the light fades from the
        /// centre of the cone all the way out.
        ///
        /// A fraction of the cone rather than a second angle in degrees, so
        /// widening a spot keeps the softness it was given instead of turning a
        /// soft edge hard.
        spot_softness: f32,
        /// How much this lamp lights volumetric fog, as a multiple of what it
        /// would (1 = as before). 0 lights surfaces but leaves the air around
        /// it dark: a strip light under a counter does not need a glow, and
        /// a lamp ten metres from the camera in thick fog can be calmed
        /// without dimming the room. Scaled again by the Lighting node's
        /// `fog_lamps`.
        fog: f32,
    },
    /// A gravity source for the physics sim — `Down` for normal-style level gravity,
    /// `Radial` for a planet (Mario-Galaxy) gravity well centered on the node.
    GravityVolume { mode: GravityMode, strength: f32, radius: f32 },
    /// A body of water: a planet's sea (`Sea`, a sphere of
    /// `radius` about the node) or a lake / tank / flooded room (`Pool`, an
    /// oriented box of `half_extents` — the node's rotation orients it, so a
    /// tilted tank has a tilted surface).
    ///
    /// The node's transform places it. Everything else is what the water *is*:
    /// how dense (whether a given hull floats), how much it resists motion, how
    /// it looks from inside, and whether it is currently frozen — because a
    /// frozen sea should be a state of this node rather than a second kind of
    /// node the game has to keep in step with it.
    WaterVolume {
        kind: WaterKind,
        /// `Sea`: the sea's radius. Ignored by `Pool`.
        radius: f32,
        /// `Pool`: half-extents of the box. Ignored by `Sea`.
        half_extents: [f32; 3],
        /// Mass per m³, in the same units as body `mass`: with kilograms, fresh
        /// water ≈ 1000 and seawater ≈ 1025; with tonnes, 1.0 and 1.025. A
        /// denser sea floats heavier hulls.
        density: f32,
        /// Quadratic drag coefficient — how hard the water resists moving
        /// through it. Quadratic is what makes a gentle touchdown float and a
        /// 60 m/s belly-flop stop hard, without either being a special case.
        drag: f32,
        /// Angular drag — what stops a dropped craft spinning forever.
        angular_drag: f32,
        /// Frozen: no buoyancy, no drag, no underwater state. Pair with a
        /// collider for the surface and the sea becomes walkable ground.
        frozen: bool,
        /// The colour everything fades toward when the camera is under. This is
        /// where the wrongness of an alien ocean lives.
        tint: [f32; 3],
        /// How far you can see underwater, in metres. The scene's own fog is
        /// replaced by this while submerged, so meshes, terrain, SDF matter and
        /// particles all go murky together instead of one of them staying
        /// crisp.
        visibility: f32,
        /// Paint that tint and visibility while the camera is inside. Off
        /// keeps everything else the water does (buoyancy, drag, `water.at`,
        /// `sceneWaterDepth` in a screen shader) and leaves the view alone,
        /// for a game that draws its own underwater look.
        underwater: bool,
        /// The swell on it: Gerstner waves, laid along the node's own x and
        /// z (on a sea, the tangent plane at its +Y, and round the sphere
        /// from there). The solver floats things on the moving surface,
        /// `water.at` answers for it, and a shader on the surface reads the
        /// same waves (`waterSwell`). Empty is a still surface.
        waves: Vec<crate::water::Wave>,
    },
    /// An authored SDF shape: its Material's `.flsl`
    /// shader is the geometry, raymarched as part of the scene field (up to 4
    /// per scene). `radius` bounds the shape in local units — the march,
    /// shadows and spans all key off it, so keep it snug. Visual only for now
    /// (no collision until the CPU field evaluator lands — proposal §7.3).
    FieldShape { radius: f32 },
    /// A grid of spritesheet cells drawn as one mesh, one draw call.
    ///
    /// The sheet comes from the node's [`crate::Material`] — its `texture`,
    /// `sheet_cols`/`sheet_rows` and `filter` — so a tilemap is dressed like
    /// every other surface. (The Material's own `cell` is unused: each tile
    /// carries its own UVs.)
    ///
    /// One mesh, because a tilemap built from one quad per tile shows a hairline
    /// of background between tiles as the camera moves: each quad's edge goes
    /// through its own transform and lands either side of a pixel boundary
    /// independently. Here a shared edge is computed by the same expression on
    /// both sides, so it is bit-identical and there is no gap.
    ///
    /// `data` is row-major, `rows * cols` long, from the top-left; each square
    /// is a packed cell index + orientation (see [`crate::tile`]), and a grid
    /// written before orientations existed still means what it did.
    /// [`EMPTY_TILE`] leaves a hole rather than drawing cell 0.
    ///
    /// `tileset` names the project-relative `.tileset.ron` that says what each
    /// cell of the sheet means — collision, tags, autotile group, animation.
    /// Empty = none; the tilemap is then art only. A path rather than inline
    /// data because those answers belong to the sheet: tick "solid" on the
    /// brick once and every brick in every scene collides.
    Tilemap {
        cols: u32,
        rows: u32,
        /// World size of one tile's edge.
        tile: f32,
        /// Row-major packed squares (cell index + orientation).
        data: Vec<u32>,
        /// Project-relative path to this map's `.tileset.ron`, or empty.
        tileset: String,
    },
    /// N sprites drawn from one node, each with its own position, rotation,
    /// scale, sheet cell **and tint**.
    ///
    /// Like [`Tilemap`](Self::Tilemap) the sheet is the node's Material. The
    /// sprites themselves are a runtime-only [`Sprites`] component, written per
    /// frame from Lua — they are this frame's bullets, not scene content, and a
    /// saved scene full of them would describe a moment that has passed.
    ///
    /// The tint is the point. Colour otherwise lives on the Material, which a
    /// pool of quads shares, so a game cannot flash one enemy red — it blinks
    /// the sprite off instead, which is the wrong effect chosen because the
    /// right one was unreachable.
    SpriteBatch {
        /// World size of one sprite's edge, before its own scale.
        size: f32,
    },
    /// **One sprite.** A flat quad wearing a cell of its Material's sheet.
    ///
    /// A [`SpriteBatch`](Self::SpriteBatch) of one, with the two things a Plane
    /// primitive cannot express:
    ///
    /// * **A size in pixels.** `ppu` is pixels per world unit measured against
    ///   one cell of the sheet, so a 32×32 cell at `ppu = 32` is one unit across
    ///   however the sheet is sliced.
    /// * **A pivot.** The origin defaults to the sprite's centre; a Y-sorted
    ///   character wants it at the feet (`pivot: [0.5, 0.0]`), or it sorts by a
    ///   point at its waist and walks behind things it stands in front of.
    Sprite {
        /// Pixels per world unit. `0` means "use [`size`](Self::Sprite::size)"
        /// — which is the escape hatch for art that is not pixel art, and for a
        /// sprite whose size is a design number rather than a property of its
        /// image.
        ppu: f32,
        /// World edge length, used when `ppu` is `0`.
        size: f32,
        /// Which cell of the Material's sheet. Out of range clamps rather than
        /// drawing off the end of the image.
        cell: u32,
        /// Mirror horizontally / vertically. A flag rather than a negative node
        /// scale, because a negative scale also inverts the node's children and
        /// its normals, and "face the other way" should not do either.
        flip_x: bool,
        flip_y: bool,
        /// Where the node's origin sits in the sprite, `0..1` from the
        /// bottom-left. `[0.5, 0.5]` is the centre and the default; `[0.5, 0.0]`
        /// puts it at the feet.
        pivot: [f32; 2],
    },
    /// The scene's environment background — a face-inverted sphere of radius `size`
    /// drawn behind everything. `color` is the solid sky color (grey by default); when
    /// `texture` is set it's sampled equirectangularly (seamless loop) and multiplied by
    /// `tint`. The node's transform rotation orients the sky (a script can spin it).
    /// `shader` (a project-relative `.flsl` Sky-stage path) overrides the solid/texture
    /// look entirely: it computes the environment color per ray direction (a procedural
    /// sky). `shader_params` overrides that shader's exposed uniforms by name (the
    /// Inspector's sky knobs — absent names use the `.flsl` defaults), exactly like a
    /// Material's `shader_params`. Serialized via `MatterDoc::Skybox` (which
    /// `#[serde(default)]`s it so old scenes still load).
    Skybox {
        color: [f32; 3],
        size: f32,
        texture: Option<String>,
        tint: [f32; 3],
        shader: Option<String>,
        shader_params: std::collections::BTreeMap<String, [f32; 4]>,
    },
    /// The scene's post-processing chain — a mandatory scene node (self-healed on
    /// load, like the Skybox), so every scene tunes its own look. `enabled` gates
    /// the whole chain; each effect then has its own switch and knobs. `ao` picks
    /// how ambient occlusion is computed (screen-space by default; SDF samples the
    /// real distance field). The node's transform is unused.
    PostProcess {
        enabled: bool,
        bloom: bool,
        bloom_threshold: f32,
        bloom_intensity: f32,
        vignette: bool,
        vignette_strength: f32,
        vignette_radius: f32,
        ao: AoMode,
        /// How dark full occlusion gets (0 = off, 1 = black creases).
        ao_strength: f32,
        /// Occlusion reach in world units.
        ao_radius: f32,
        /// Posterize the final image to this many color levels per channel (a limited
        /// palette / banded retro look). 0 or 1 = off; 2.. = on. Runs last, at the
        /// composited (retro) resolution, so bands land on the same chunky pixels.
        posterize_bands: u32,
        /// Ordered-dither the posterize so smooth gradients don't hard-step.
        posterize_dither: bool,
        /// Quantize **brightness** and carry the colour along, instead of
        /// quantizing each channel on its own.
        ///
        /// Per channel is a real look and stays the default, but it is not what
        /// anybody expects from a *light*: a smooth radial ramp crosses each
        /// channel's band boundary at a different radius, so a warm white lamp
        /// draws concentric rings in colours nobody chose — olive where red and
        /// green have stepped and blue has not, maroon where only red has.
        /// Measured on a real game, a light at `{1.0, 0.86, 0.62}` produced
        /// **no** clean brightness step anywhere in its radius, only hue rings.
        ///
        /// Preserving chroma cannot do that, because chroma is never quantized.
        /// An exactly grey pixel takes the identical path it always did.
        posterize_chroma: bool,

        // ---- the look chain -------------------------------------------------
        //
        // Everything below is off at its default, and each is skipped by the
        // renderer when it is: a scene that touches none of it renders exactly
        // the frames it rendered before. See `floptle_render::PostSettings` for
        // the pass order and why it is that order.

        /// How the scene's linear light lands on a display that stops at white.
        ///
        /// `0` clip (the default, and what the engine did before there was a
        /// choice), `1` Reinhard, `2` aces, `3` AgX. A plain number rather than
        /// an enum here because `Matter` carries no renderer types; the renderer
        /// reads it through `floptle_render::Tonemap`.
        tonemap: u32,
        /// Colour grade — exposure in stops (0 = unchanged, +1 = twice the light).
        exposure: f32,
        /// Contrast about 18% grey. 1 = unchanged.
        contrast: f32,
        /// Saturation against Rec.709 luma. 1 = unchanged, 0 = greyscale.
        saturation: f32,
        /// White balance, blue ↔ amber. 0 = unchanged.
        temperature: f32,
        /// White balance, green ↔ magenta — the axis `temperature` cannot reach,
        /// and the one that fixes a scene that has gone subtly sickly.
        tint: f32,
        /// Lift the black floor. 0 = unchanged.
        lift: f32,
        /// Midtone gamma. 1 = unchanged.
        grade_gamma: f32,
        /// Scale the highlights. 1 = unchanged.
        gain: f32,

        /// Chromatic aberration: how far the red and blue channels drift apart
        /// toward the edges of the frame. 0 = off.
        aberration: f32,
        /// Lens distortion: positive barrels (fisheye), negative pincushions.
        /// 0 = off.
        distortion: f32,

        /// Unsharp mask amount. 0 = off.
        sharpen: f32,
        /// Bilateral denoise, 0..1 — averages within flat regions and refuses to
        /// average across an edge. 0 = off.
        denoise: f32,

        /// Film grain amount. 0 = off.
        grain: f32,
        /// Grain cell size in pixels. 1 is per-pixel; 2+ clumps it, which is
        /// what it needs to be visible at all under a retro upscale.
        grain_size: f32,

        /// Depth of field: the distance from the camera, in world units, that is
        /// in focus. 0 = off.
        dof_focus: f32,
        /// How far beyond `dof_focus` stays sharp, in world units.
        dof_range: f32,
        /// How far in front of `dof_focus` stays sharp. 0 = half of `dof_range`,
        /// which is what the effect always did and what a lens roughly does —
        /// the near side goes soft much sooner than the far side.
        ///
        /// Split from `dof_range` because they are the two halves people
        /// actually reach for: a portrait wants a near side that falls away
        /// immediately and a far side that keeps some shape, and one number
        /// cannot say that.
        dof_near_range: f32,
        /// The widest the out-of-focus blur gets, in pixels.
        dof_max_blur: f32,
        /// Aperture blades: 0 (or 1, 2) is a round iris, 3+ gives the polygonal
        /// bokeh of a real lens — six is the classic hexagon.
        dof_blades: u32,
        /// Turn the blade polygon, in degrees. Only means anything with blades.
        dof_blade_rotation: f32,
        /// How much brighter-than-white pixels dominate the blur, so a highlight
        /// spreads into a visible disc instead of averaging into grey mush. 0 =
        /// off. It reads the scene's real light, which is why it only became
        /// possible once the frame stopped being 8-bit.
        dof_highlight: f32,
        /// Taps in the blur kernel. 0 = the default 16. More is smoother bokeh
        /// and linearly more expensive; fewer is the chunky look on purpose.
        dof_quality: u32,
        /// Motion blur: the shutter, as a fraction of the step between frames.
        /// 0 = off. 0.5 is the 180° shutter a film camera has, and is the value
        /// that reads as footage rather than as a smear; 1 leaves the shutter
        /// open for the whole frame.
        ///
        /// Reconstructed from depth, so it blurs **camera** motion — a pan, a
        /// whip, a dolly, a roll. An object crossing a locked-off shot stays
        /// sharp; that half needs a velocity buffer written by every draw path
        /// in the engine, and is not what this is.
        motion_blur: f32,
        /// Taps along the streak. 0 = the default 12; clamped to 4..32.
        motion_samples: u32,
        /// Tint the frame by what is in focus — cool where the near side is
        /// blurring, warm where the far side is, plain where it is sharp. A
        /// tuning aid: the focus band is otherwise something you infer from a
        /// picture, and inferring it is how an hour goes.
        dof_show_focus: bool,
        /// Focus on a node by name instead of at a fixed distance: the focus
        /// distance becomes the camera's distance to it, every frame. Empty =
        /// use `dof_focus`.
        ///
        /// This is the setting a rack focus is made of, and doing it by hand
        /// means writing a script to measure a distance the engine already
        /// knows. A name that resolves to nothing falls back to `dof_focus`
        /// rather than to zero, so a renamed node softens nothing.
        dof_focus_node: String,

        /// The scene's **screen shaders**: authored `stage post` `.flsl` passes,
        /// run over the finished frame in this order.
        ///
        /// A list rather than a fixed menu of effects, because the point is that
        /// the look is the project's to write: an ink outline, a CRT, a heat
        /// haze and a colour ramp are four passes, not four engine features. See
        /// `floptle_shader::ir::Stage::Post`.
        ///
        /// Empty on every scene that has never used one, so it costs nothing and
        /// writes nothing to the `.ron`.
        screen_shaders: Vec<ScreenShader>,
    },
    /// A **light probe volume**: the box that baked global illumination is
    /// gathered over, and the box it lights inside.
    ///
    /// Direct light tells a surface about the sun; most of what a room looks
    /// like is light that already bounced. Baking renders the scene from a
    /// lattice of points inside the box and keeps the light arriving at each
    /// from every direction. Inside the box that replaces the flat ambient;
    /// outside, the flat ambient carries on, so a scene with no volume renders
    /// as it always did.
    ///
    /// The node's transform positions and scales the box: `half_extents` is its
    /// size at scale 1. The bake lives in a `.fgi` file beside the scene — it is
    /// a build artefact measured in hundreds of kilobytes.
    LightProbes {
        /// Half the box, in local units, before the node's scale.
        half_extents: [f32; 3],
        /// Requested distance between probes, in world units. The real spacing
        /// is whatever divides the box evenly; a spacing that would ask for more
        /// probes than the engine bakes is coarsened, not truncated.
        spacing: f32,
        /// Master switch. Off keeps the volume, its settings and its bake, and
        /// stops it lighting anything — the same shape as a screen shader's own
        /// switch, and the fastest way to see what the GI is actually doing.
        enabled: bool,
        /// How much of the baked light to apply. 1 = as measured. This is the
        /// artistic knob: physically-correct bounce is often a little too polite
        /// for a game, and dialling it past 1 is a legitimate look rather than a
        /// mistake.
        intensity: f32,
        /// How many times light is allowed to bounce. 1 is direct light coming
        /// off surfaces once — the difference between a black corner and a lit
        /// one. 2 and 3 fill in soft interiors and cost a full re-render of
        /// every probe each.
        bounces: u32,
        /// Cube face resolution for the bake, in pixels per side. Higher resolves
        /// smaller bright things (a lamp, a window) at a quadratic cost in bake
        /// time, and does **not** change overall brightness.
        quality: u32,
        /// How hard to reject probes that are buried inside geometry, in
        /// multiples of the probe spacing. 0 = off.
        ///
        /// This is the knob for the one artefact everybody recognises: light
        /// from the lit room next door glowing faintly through the wall. Turning
        /// it up costs contact bounce in tight spaces, which is why it is a knob
        /// and not a constant.
        leak: f32,
        /// How far along its own normal a surface steps before looking the light
        /// up, in multiples of the probe spacing. A shading point sits exactly
        /// on the geometry, which is the one place where "which side of this
        /// wall am I on" is genuinely ambiguous.
        normal_bias: f32,
        /// Layers excluded from the bake, by name. Anything that moves — a
        /// character, a door, a lift — should not be baked into the light it
        /// stands in, because it will still be lit by that light after it walks
        /// away.
        exclude_layers: Vec<String>,
    },
    /// A **navmesh**: where characters can walk, and how they get anywhere.
    ///
    /// Baking samples the level's collision geometry into walkable ground and
    /// cuts it into convex polygons, so "walk to that door" is a search over a
    /// few hundred shapes rather than a march through the world. What comes out
    /// is a `.fnav` file beside the scene, for the same reason a light bake is a
    /// `.fgi`: it is a build artefact measured in hundreds of kilobytes, and a
    /// `.ron` is a thing people read.
    ///
    /// **What gets baked is what a character would collide with.** That is the
    /// answer that stays right as a level changes — a wall built yesterday
    /// blocks a path today without anybody remembering to tag it. Narrow it with
    /// `layers`, or drop one node with [`NavMeshExclude`].
    ///
    /// The four numbers that describe the character are Unity's four, in the
    /// same words, because they are the four that actually describe walking.
    NavMesh {
        /// Stable key for this navmesh's baked file, so the bake can be matched
        /// back on reload — `Entity` indices die on undo and reload, exactly as
        /// for [`Matter::Terrain`] and [`Matter::MapMesh`].
        id: u32,
        /// Half the box to bake, in local units, before the node's scale.
        /// Ignored while `auto_bounds` is set.
        half_extents: [f32; 3],
        /// Work the box out from the geometry instead of being told it.
        ///
        /// On by default, because sizing a box by hand is a chore with a wrong
        /// answer: too small silently clips the level, and nothing about the
        /// result says which. With this set you name the layers that matter and
        /// the bake covers exactly what it found.
        auto_bounds: bool,
        /// Which layers count as level geometry. **Empty means every layer.**
        ///
        /// By name rather than by bit, so reordering the project's layer list
        /// cannot quietly re-point a filter at a different layer.
        layers: Vec<String>,
        /// How wide the character is. Ground closer than this to a wall or a
        /// drop is not walkable, so a path can be followed by something with a
        /// body rather than by a point.
        agent_radius: f32,
        /// How tall the character is. Ground with less clearance above it is
        /// not walkable — the character would not fit.
        agent_height: f32,
        /// The steepest floor it will walk up, in degrees from flat.
        max_slope: f32,
        /// The tallest lip it steps over rather than walks around.
        step_height: f32,
        /// How finely the level is sampled, in world units. **The one
        /// performance knob**: halving it quadruples the bake. It also has to
        /// stay small next to `agent_radius` — the bake says so when it does
        /// not, because a coarse cell silently closes narrow gaps.
        cell_size: f32,
        /// Master switch. Off keeps the volume, its settings and its bake, and
        /// stops anything pathing on it.
        enabled: bool,
        /// Bake again by itself when the level under it changes.
        ///
        /// **Off by default, and that is the common case**: a bake is a file
        /// saved beside the scene and loaded with it, so a level that is not
        /// being edited never needs baking twice. Turn this on while building —
        /// or in a game that puts buildings down while it runs — and the volume
        /// notices what it would bake changing, waits for it to settle, and
        /// bakes **on another thread** so the editor and the game keep their
        /// frame rate.
        auto_rebake: bool,
        /// The tallest ledge the character steps off.
        ///
        /// The other half of `step_height`. A lip under `step_height` is walked
        /// over; a drop between there and here gets a **one-way link** the bake
        /// makes for itself, so a route can take it. Beyond this the ledge is a
        /// wall and the route goes round. `0` switches drop links off.
        max_drop: f32,
        /// The widest gap the character jumps across, measured between the two
        /// edges of the walkable surface — the distance you can see in the
        /// overlay, which is wider than the hole in the floor by the agent's
        /// radius at each side. Gets a **two-way link**. `0` switches jump links
        /// off, and anything under `2 × agent_radius` never fires.
        max_jump: f32,
        /// The smallest patch of walkable ground worth keeping, in square
        /// metres. A real level bakes hundreds of specks — a window sill, the
        /// top of a crate — and every one of them is an island nothing can
        /// reach. The biggest patch is never dropped.
        min_region_area: f32,
    },
    /// A **nav link**: a way across that is not walking.
    ///
    /// A ladder, a jump down, a vault, a door, a teleport, a rope. The navmesh
    /// is a surface and can only ever say "walk along the floor to there"; this
    /// is how two pieces of floor with nothing between them get joined up.
    ///
    /// The node's own position is one end and `to` is the other, as an offset in
    /// the node's own space — so a link inside a prefab moves, turns and scales
    /// with the prefab rather than pointing at wherever it was authored.
    ///
    /// **It does not know what a ladder is.** What makes it one is the animation
    /// a script plays while an agent reports crossing it, which is the split
    /// that lets the same node be a jump in one game and a lift in the next.
    NavLink {
        /// Stable id, so a script can name this link and a rebake keeps meaning
        /// the same one.
        id: u32,
        /// The far end, in this node's own space.
        to: [f32; 3],
        /// Whether it can be crossed both ways. A ladder is; a jump down is not.
        bidirectional: bool,
        /// What crossing costs the router, in metres of ordinary walking. The
        /// number to raise when a route should only take this as a last resort.
        cost: f32,
        /// Which nav area it counts as, by name — so one exclusion can rule out
        /// every jump in the level rather than one per link. Empty is ordinary
        /// ground.
        area: String,
        /// How long a crossing takes, in seconds. 0 means "at walking speed",
        /// which is right for a vault and wrong for a lift.
        duration: f32,
        /// Off is a shut door: the route disappears and everything using it
        /// finds another way, with nothing rebaked.
        enabled: bool,
    },
    /// A **nav area**: a box that changes what the ground inside it means.
    ///
    /// Either it labels that ground — *water*, *mud*, *road*, *danger* — so
    /// routes can prefer or avoid it and different characters can disagree about
    /// it, or it carves the ground out of the bake entirely.
    ///
    /// Carving is the designer's answer to "nothing may walk here" that does not
    /// involve building an invisible wall and remembering why it is there. It
    /// cannot be argued with by a filter, because it is a fact about the level
    /// rather than one character's opinion.
    NavArea {
        /// Half the box, in local units, before the node's scale.
        half_extents: [f32; 3],
        /// What this ground is called. The name is the identity — a script says
        /// `"water"`, so inserting an area cannot re-point every script at a
        /// different one.
        area: String,
        /// What a metre of it costs to cross, as a multiple of ordinary ground.
        /// Above 1 is avoided when there is a way round; below 1 is sought out.
        cost: f32,
        /// Carve this ground out instead of labelling it.
        blocks: bool,
        enabled: bool,
    },
    /// A **reflection probe**: what the surfaces in one room reflect.
    ///
    /// A reflective surface that finds nothing on screen falls back to the sky,
    /// which is wrong indoors. A probe captures the view from its own position
    /// once, and every reflective surface inside its box reflects that instead.
    ///
    /// The box is the room: it says which surfaces the probe speaks for, and it
    /// is what makes a reflected wall land on the wall — an environment map on
    /// its own is a picture at infinity that slides with the camera.
    ///
    /// Nothing is written to disk; the capture is retaken on load and whenever
    /// the probe moves.
    ReflectionProbe {
        /// Half the box, in local units, before the node's scale.
        half_extents: [f32; 3],
        /// Master switch. Off keeps the node and its box and stops it reflecting
        /// anything, which is the fastest way to see what it is actually doing.
        enabled: bool,
        /// How much of the capture to apply. 1 is as measured; this is the
        /// artistic knob, for when a room reads too busy or too dim in the
        /// reflections and the answer is not to relight the room.
        intensity: f32,
        /// How far outside the box the probe fades out before the sky takes
        /// over, in world units. A doorway wants a metre or two of it so a
        /// surface walking out of the room crosses over smoothly instead of
        /// switching environments in one step.
        fade: f32,
    },
}

/// One authored full-screen pass on a [`Matter::PostProcess`] node.
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenShader {
    /// Project-relative path to a `stage post` `.flsl`.
    pub shader: String,
    /// Switched off keeps the pass in the list, and its knobs, without running
    /// it — which is what you want while deciding whether an effect helps, and
    /// is not the same thing as deleting it.
    pub enabled: bool,
    /// Overrides for the shader's exposed uniforms, by name. A name the shader
    /// no longer declares is ignored, not an error: renaming a uniform must not
    /// fail to load a scene.
    pub params: std::collections::BTreeMap<String, [f32; 4]>,
    /// The shader's uniform arrays (`uniform bodies: vec4[8]`), by name: the
    /// elements in order, a float or a short vector in the first lanes of
    /// each. An array with no entry here is all zeros.
    pub arrays: std::collections::BTreeMap<String, Vec<[f32; 4]>>,
    /// Images for the shader's texture slots, by slot name: a
    /// project-relative path or an `rt:` render target. A slot with no entry
    /// shows the image the shader itself declares (`texture ramp = "…"`).
    pub textures: std::collections::BTreeMap<String, String>,
}

impl ScreenShader {
    /// A freshly added pass: on, and using the shader's own defaults.
    pub fn new(shader: impl Into<String>) -> Self {
        Self {
            shader: shader.into(),
            enabled: true,
            params: Default::default(),
            arrays: Default::default(),
            textures: Default::default(),
        }
    }
}

impl Matter {
    /// The height a fresh orthographic camera covers, in world units.
    ///
    /// Ten, because a tilemap's default tile is one unit: a new 2D camera frames
    /// ten tiles vertically, which is a room. A number derived from the tile size
    /// beats a round number that happens to look like a room on the machine it
    /// was chosen on.
    pub const ORTHO_HEIGHT: f32 = 10.0;
    /// The smallest orthographic height. Not zero: a zero-height projection
    /// matrix is singular, and every ray reconstructed through its inverse comes
    /// back NaN — which shows up as a black screen rather than as a small camera.
    pub const ORTHO_MIN: f32 = 1e-3;
    /// The largest. Past this the depth range a single-precision matrix can
    /// resolve is coarser than the things being drawn, so the picture z-fights
    /// instead of zooming out.
    pub const ORTHO_MAX: f32 = 1.0e6;

    /// Every spelling `projection = ...` accepts, and the list an error prints.
    ///
    /// One list, read by both [`parse_projection`](Self::parse_projection) and
    /// the message: the two drifting is how a `pin = "topCenter"` comes to
    /// silently mean top-left.
    pub const PROJECTION_ACCEPTS: &'static [&'static str] =
        &["perspective", "persp", "3d", "orthographic", "ortho", "2d"];

    /// Whether a projection name means orthographic. `None` for a name that is
    /// neither, so the caller can refuse it by name rather than default it.
    pub fn parse_projection(s: &str) -> Option<bool> {
        match s.trim().to_ascii_lowercase().as_str() {
            "perspective" | "persp" | "3d" => Some(false),
            "orthographic" | "ortho" | "orthogonal" | "2d" => Some(true),
            _ => None,
        }
    }

    /// An orthographic height clamped into what the projection can express.
    ///
    /// NaN is handled explicitly rather than by `clamp` (which propagates it):
    /// an ortho height that arrived as NaN through some arithmetic would make the
    /// whole view matrix NaN, and a camera that renders nothing at all is much
    /// harder to trace back than one that snapped to its default.
    pub fn clamp_ortho_height(h: f32) -> f32 {
        if !h.is_finite() {
            return Self::ORTHO_HEIGHT;
        }
        h.clamp(Self::ORTHO_MIN, Self::ORTHO_MAX)
    }

    /// A perspective camera's near plane unless a game sets its own, metres.
    pub const CAMERA_NEAR: f32 = 0.05;
    /// …and its far plane: 300 km, past any horizon a walkable world has.
    pub const CAMERA_FAR: f32 = 300_000.0;

    /// A camera's near and far planes, made usable: the near plane from
    /// 1 mm to 1 km, the far one at least a metre past it and no farther
    /// than 10 000 km. A near plane of 0, or a far one behind it, is a
    /// projection matrix that draws nothing or divides by zero.
    pub fn clamp_camera_planes(near: f32, far: f32) -> (f32, f32) {
        let near = if near.is_finite() { near.clamp(0.001, 1000.0) } else { Self::CAMERA_NEAR };
        let far = if far.is_finite() { far.clamp(near + 1.0, 1.0e7) } else { Self::CAMERA_FAR.max(near + 1.0) };
        (near, far)
    }

    /// Default render-target width, in pixels (`Matter::Camera`).
    pub const TARGET_W: u32 = 480;
    /// Default render-target height, in pixels (`Matter::Camera`).
    pub const TARGET_H: u32 = 270;
    /// Smallest render-target edge. Below this a target is not a picture, and a
    /// zero would be an invalid texture.
    pub const TARGET_MIN: u32 = 8;
    /// Largest render-target edge the engine will allocate for a camera. 4096²
    /// in the surface format plus depth is ~100 MB; anything past that is a
    /// mistake rather than a choice, and refusing beats a device-lost.
    pub const TARGET_MAX: u32 = 4096;
    /// How many live render targets one scene may hold. Past this the extras
    /// are dropped — loudly, by name.
    pub const TARGET_LIMIT: usize = 8;

    /// A render target's size, clamped to what the engine will allocate.
    pub fn clamp_target_size(w: u32, h: u32) -> (u32, u32) {
        (w.clamp(Self::TARGET_MIN, Self::TARGET_MAX), h.clamp(Self::TARGET_MIN, Self::TARGET_MAX))
    }

    /// A fresh light probe volume: a room-sized box, one probe per metre, one
    /// bounce.
    ///
    /// One bounce and a 16-pixel face because the first thing anyone does with a
    /// new volume is bake it, and a bake that takes four minutes on the first
    /// try teaches the wrong lesson about the feature. Both knobs go up.
    pub fn default_light_probes() -> Self {
        Matter::LightProbes {
            half_extents: [8.0, 4.0, 8.0],
            spacing: 2.0,
            enabled: true,
            intensity: 1.0,
            bounces: 1,
            quality: 16,
            leak: 1.0,
            normal_bias: 0.5,
            exclude_layers: Vec::new(),
        }
    }

    /// A fresh navmesh: every layer, bounds worked out from what it finds, and a
    /// human-sized character.
    ///
    /// Auto bounds and no layer filter because the first thing anyone does with
    /// a new navmesh is bake it, and a bake that comes back empty because a box
    /// was in the wrong place teaches the wrong lesson about the feature. Both
    /// are there to narrow once there is something to narrow.
    ///
    /// The character is Unity's default character, and the cell is Unity's rule
    /// of a third of the radius — small enough that a doorway survives, large
    /// enough that a level bakes in a moment.
    pub fn default_nav_mesh(id: u32) -> Self {
        Matter::NavMesh {
            id,
            half_extents: [16.0, 8.0, 16.0],
            auto_bounds: true,
            layers: Vec::new(),
            agent_radius: 0.5,
            agent_height: 2.0,
            max_slope: 45.0,
            step_height: 0.75,
            cell_size: 0.15,
            enabled: true,
            // A static bake, because that is what most levels are. Somebody
            // building a level turns this on; nobody should have to turn it off
            // to stop their machine baking a finished level over and over.
            auto_rebake: false,
            // Unity ships the equivalents at zero and lets you find them. That
            // is the wrong default: a level with a ledge in it and no links
            // looks exactly like a level with a ledge in it, right up until a
            // character walks the long way round a knee-high step and nothing
            // says why.
            max_drop: 1.5,
            max_jump: 2.0,
            min_region_area: 1.0,
        }
    }

    /// A fresh nav link: two metres forward, one way, costing what it spans.
    ///
    /// One way rather than both, because the commonest link by a distance is a
    /// drop off a ledge — and a two-way drop is a character walking up a cliff.
    /// The far end is offset rather than at the origin so a new link is visible
    /// the moment it is placed.
    pub fn default_nav_link(id: u32) -> Self {
        Matter::NavLink {
            id,
            to: [0.0, 0.0, 2.0],
            bidirectional: false,
            cost: 2.0,
            area: String::new(),
            duration: 0.0,
            enabled: true,
        }
    }

    /// A fresh nav area: a room-sized box of ground that costs four times as
    /// much to cross.
    ///
    /// Four, because a volume that changed nothing until somebody found the cost
    /// field would look broken, and because "avoid this if there is any way
    /// round" is what a fresh one is nearly always for.
    pub fn default_nav_area() -> Self {
        Matter::NavArea {
            half_extents: [4.0, 2.0, 4.0],
            area: "rough".into(),
            cost: 4.0,
            blocks: false,
            enabled: true,
        }
    }

    /// A fresh reflection probe: a room-sized box, capturing at full strength.
    ///
    /// The same box a fresh light-probe volume gets, because they are sized for
    /// the same thing — the room you just placed one in.
    pub fn default_reflection_probe() -> Self {
        Matter::ReflectionProbe {
            half_extents: [8.0, 4.0, 8.0],
            enabled: true,
            intensity: 1.0,
            fade: 2.0,
        }
    }

    /// The default skybox: solid mid-grey, a large radius, no texture.
    pub fn default_skybox() -> Self {
        Matter::Skybox {
            color: [0.5, 0.5, 0.52],
            size: 500.0,
            texture: None,
            tint: [1.0, 1.0, 1.0],
            shader: None,
            shader_params: std::collections::BTreeMap::new(),
        }
    }

    /// A default body of water: a fresh-water pool you could swim in.
    ///
    /// `Pool` rather than `Sea` as the starting shape because a new water node
    /// is nearly always a test — dropping a sphere-sea into a level makes the
    /// whole scene wet, which is a confusing first thing to see.
    pub fn default_water() -> Self {
        Matter::WaterVolume {
            kind: WaterKind::Pool,
            radius: 10.0,
            half_extents: [5.0, 2.0, 5.0],
            density: 1000.0,
            drag: 1.0,
            angular_drag: 1.0,
            frozen: false,
            tint: [0.10, 0.32, 0.38],
            visibility: 28.0,
            underwater: true,
            waves: Vec::new(),
        }
    }

    /// The default post-processing node: chain on, screen-space ambient occlusion
    /// at a gentle strength, bloom and vignette off (matching the old project-wide
    /// defaults).
    pub fn default_post_process() -> Self {
        Matter::PostProcess {
            enabled: true,
            bloom: false,
            bloom_threshold: 1.0,
            bloom_intensity: 0.7,
            vignette: false,
            vignette_strength: 0.5,
            vignette_radius: 0.7,
            ao: AoMode::ScreenSpace,
            ao_strength: 0.7,
            ao_radius: 0.5,
            posterize_bands: 0,
            posterize_dither: false,
            // Today's look. Every project's posterize is built on per-channel
            // stepping, so this is opt-in or it is a silent change of art.
            posterize_chroma: false,
            tonemap: 0,
            // The look chain, at identity. Note which of these are 1.0: a
            // derived default would give a black, contrastless, greyscale
            // picture and read as the feature being broken.
            exposure: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            temperature: 0.0,
            tint: 0.0,
            lift: 0.0,
            grade_gamma: 1.0,
            gain: 1.0,
            aberration: 0.0,
            distortion: 0.0,
            sharpen: 0.0,
            denoise: 0.0,
            grain: 0.0,
            grain_size: 1.0,
            dof_focus: 0.0,
            dof_range: 5.0,
            dof_near_range: 0.0,
            dof_max_blur: 0.0,
            dof_blades: 0,
            dof_blade_rotation: 0.0,
            dof_highlight: 0.0,
            dof_quality: 0,
            motion_blur: 0.0,
            motion_samples: 0,
            dof_show_focus: false,
            dof_focus_node: String::new(),
            screen_shaders: Vec::new(),
        }
    }
}

/// What a camera draws besides the nodes on its layers (see
/// [`Matter::Camera`]). Each is a fixed cost whatever the camera's size, which
/// is most of what a small render-target camera pays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraDraws {
    /// The sun's shadow map: off, what it films is lit as in open sun.
    pub shadows: bool,
    /// The sky, and the reflections of it: off, the background is the
    /// skybox's solid colour.
    pub sky: bool,
    /// Terrain and planets.
    pub terrain: bool,
    /// Distance and volumetric fog.
    pub fog: bool,
    /// What a render-target camera's picture starts from instead of the
    /// sky: an RGBA colour, in the Skybox colour's terms, with alpha that
    /// survives into `rt:<name>`. `[0, 0, 0, 0]` is a transparent
    /// background, so a portrait laid over a UI panel shows the panel
    /// behind what it filmed.
    ///
    /// `None` (the default) is the sky, or the skybox's solid colour with
    /// the sky off, exactly as before there was a choice. A clear replaces
    /// the background whatever `sky` says: with `sky` on the sky still
    /// lights reflections, it is only not drawn behind. Only a render
    /// target reads it; the game's own view and a stacked camera do not.
    pub clear: Option<[f32; 4]>,
}

impl Default for CameraDraws {
    fn default() -> Self {
        Self { shadows: true, sky: true, terrain: true, fog: true, clear: None }
    }
}

impl CameraDraws {
    /// Everything on: what every camera drew before there was a choice.
    pub fn all(&self) -> bool {
        *self == Self::default()
    }

    /// The clear as a render target stores it: premultiplied by its alpha.
    /// A target's pixels are premultiplied colour — everything drawn over a
    /// clear blends onto it that way — so the background has to be too, or
    /// a half-transparent clear would glow by its own colour where it should
    /// let half of what is behind it through.
    pub fn clear_premultiplied(&self) -> Option<[f32; 4]> {
        self.clear.map(|[r, g, b, a]| {
            let a = a.clamp(0.0, 1.0);
            [r.max(0.0) * a, g.max(0.0) * a, b.max(0.0) * a, a]
        })
    }
}

/// How a [`Matter::PostProcess`] node computes ambient occlusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AoMode {
    /// No ambient occlusion.
    Off,
    /// Screen-space AO (SSAO): a post pass over the depth buffer. Cheap, and it
    /// darkens everything on screen — meshes and SDF matter alike. The default.
    ScreenSpace,
    /// Geometric AO sampled from the actual SDF field along the surface normal —
    /// "true" occlusion with no screen-space artifacts. Everything receives it -
    /// the raster pass marches the same field for its mesh fragments - but only
    /// SDF matter (terrain/blobs) *occludes*; meshes aren't in the field.
    Sdf,
}

/// The shape of a [`Matter::WaterVolume`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WaterKind {
    /// A planet's sea: a sphere about the node. "Up" is different at every
    /// point on it, which is why this is not a very large flat pool.
    #[default]
    Sea,
    /// A lake, a tank, a flooded room: an oriented box with a flat top. Its
    /// sides are walls — standing beside a pool at the same height as its water
    /// is not standing in it.
    Pool,
}

impl WaterKind {
    pub fn label(self) -> &'static str {
        match self {
            WaterKind::Sea => "Sea (sphere)",
            WaterKind::Pool => "Pool (box)",
        }
    }
    pub const ALL: [WaterKind; 2] = [WaterKind::Sea, WaterKind::Pool];
}

/// How a [`Matter::GravityVolume`] pulls bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GravityMode {
    /// Constant downward (−Y) gravity everywhere — a normal-style game's level gravity.
    Down,
    /// Radial pull toward the node — a planet. `radius` bounds the gravity well.
    Radial,
}

/// The absolute (world) transform of `e`: its local [`Transform`] composed under
/// every ancestor's, so a parent's placement carries its descendants. Roots return
/// their own transform. The walk is bounded to guard against accidental cycles.
/// Is this node switched off — either itself, or because something above it is?
///
/// [`Disabled`] is inherited, and it is inherited here rather than pushed down into
/// children on toggle: a node that stored its own resolved state would need every
/// re-parent, spawn and paste to remember to recompute it, and the one that forgot
/// would leave an invisible node nobody could turn back on. Walking up is cheap
/// (scene depth, bounded like `world_transform`) and cannot go stale.
/// Is this node actually drawn — visible, and not switched off with everything
/// under it?
///
/// Sorting asks because a node that draws nothing still spends the depth budget
/// of the layer it is on: a pool of two hundred hidden projectiles would push
/// every visible character in that layer into the tie floor.
pub fn is_drawn(world: &crate::ecs::World, e: crate::ecs::Entity) -> bool {
    !is_hidden(world, e) && !is_disabled(world, e)
}

/// Is this node hidden — its own `Visible(false)`, or an ancestor's?
///
/// Hiding a node hides everything under it, the way the Hierarchy reads: a
/// prefab whose model is a child is hidden by hiding its root. Each node's
/// own flag is still its own, so showing the root again shows what was shown
/// before.
pub fn is_hidden(world: &crate::ecs::World, e: crate::ecs::Entity) -> bool {
    let mut cur = e;
    for _ in 0..64 {
        if matches!(world.get::<crate::Visible>(cur), Some(crate::Visible(false))) {
            return true;
        }
        let Some(Parent(p)) = world.get::<Parent>(cur).copied() else { break };
        cur = p;
    }
    false
}

/// Is this node switched off — its own [`Disabled`], an ancestor's, or an
/// ancestor's [`ChildrenOff`]? (A node's own `ChildrenOff` leaves it on.)
pub fn is_disabled(world: &crate::ecs::World, e: crate::ecs::Entity) -> bool {
    if world.get::<Disabled>(e).is_some() {
        return true;
    }
    let mut cur = e;
    for _ in 0..64 {
        let Some(Parent(p)) = world.get::<Parent>(cur).copied() else { break };
        if world.get::<Disabled>(p).is_some() || world.get::<ChildrenOff>(p).is_some() {
            return true;
        }
        cur = p;
    }
    false
}

/// The camera that holds play authority: `Matter::Camera { active: true }`, and
/// **not switched off**.
///
/// One answer, because there were ten. "Find the active camera" was written out
/// by hand at every site that needed one — the Game viewport, the audio
/// listener, the floating-origin focus, the terrain LOD eye, the input snapshot's
/// aim, the 2D-vs-3D inference — and only two of them remembered [`is_disabled`].
/// So switching a camera off in the Hierarchy hid it, stopped its scripts, took
/// it out of physics… and left it rendering the game, which reads as the disable
/// not working rather than as a missing filter in one of ten copies of the same
/// query.
///
/// Scene order breaks ties, the same as every other "first one wins" index, so a
/// scene with two active cameras behaves the same way it did before.
pub fn active_camera(world: &crate::ecs::World) -> Option<crate::ecs::Entity> {
    world.query::<Matter>().find_map(|(e, m)| {
        (matches!(m, Matter::Camera { active: true, .. }) && !is_disabled(world, e)).then_some(e)
    })
}

/// True if `e` or any ancestor is marked [`Persistent`] — the subtree rule, the
/// same walk [`is_disabled`] does and for the same reason: the useful unit is a
/// folder, and a child left behind when its parent survived would be a trap.
pub fn is_persistent(world: &crate::ecs::World, e: crate::ecs::Entity) -> bool {
    let mut cur = e;
    for _ in 0..64 {
        if world.get::<Persistent>(cur).is_some() {
            return true;
        }
        let Some(Parent(p)) = world.get::<Parent>(cur).copied() else { break };
        cur = p;
    }
    false
}

pub fn world_transform(world: &crate::ecs::World, e: crate::ecs::Entity) -> crate::transform::Transform {
    use crate::transform::Transform;
    let mut t = world.get::<Transform>(e).copied().unwrap_or(Transform::IDENTITY);
    let mut cur = e;
    for _ in 0..64 {
        let Some(Parent(p)) = world.get::<Parent>(cur).copied() else { break };
        let plocal = world.get::<Transform>(p).copied().unwrap_or(Transform::IDENTITY);
        t = plocal.mul_transform(&t);
        cur = p;
    }
    t
}

/// What one node's place in the tree comes to: its world transform, and
/// whether it or an ancestor is hidden or switched off.
#[derive(Clone, Copy, Debug)]
pub struct Resolved {
    pub world: crate::transform::Transform,
    pub hidden: bool,
    pub disabled: bool,
}

/// [`world_transform`], [`is_hidden`] and [`is_disabled`] for a whole frame's
/// walk, with every ancestor worked out once.
///
/// Asking the free functions node by node climbs each node's whole chain three
/// times, so a part three levels down a building pays for its piece, its
/// structure and its body again for every part beside it: a walk over a built
/// base cost close to three times what the same number of loose nodes did.
/// Here a parent is resolved the first time a child asks and remembered for
/// the rest of the walk.
///
/// Build one per walk and drop it afterwards. It remembers what it saw, so a
/// transform written after it answered is not seen.
#[derive(Default)]
pub struct TreeCache {
    parents: rustc_hash::FxHashMap<crate::ecs::Entity, Chain>,
}

/// A parent, as the map it applies to a child's local transform. A child's
/// world is the right fold `p_n ∘ … ∘ p_1 ∘ local` that [`world_transform`]
/// computes; that fold is NOT the same as composing the parents' world
/// transforms first, because the composition is componentwise TRS and a
/// non-uniform scale does not commute with a rotation. So the chain is kept
/// as the affine map it really is: `t ↦ off + lin·t`, rotations and scales
/// multiplied on the left.
#[derive(Clone, Copy)]
struct Chain {
    /// `Some` when this parent is a root: its own transform, applied with
    /// [`crate::transform::Transform::mul_transform`] itself so the commonest
    /// case is exactly what [`world_transform`] gives.
    root: Option<crate::transform::Transform>,
    lin: glam::DMat3,
    off: crate::math::DVec3,
    rot: crate::math::Quat,
    scale: crate::math::Vec3,
    hidden: bool,
    disabled: bool,
}

impl Chain {
    fn apply(&self, local: &crate::transform::Transform) -> crate::transform::Transform {
        if let Some(r) = &self.root {
            return r.mul_transform(local);
        }
        crate::transform::Transform {
            translation: self.off + self.lin * local.translation,
            rotation: self.rot * local.rotation,
            scale: self.scale * local.scale,
        }
    }

    /// This chain with one more node `t` under it, as the chain a child of `t` sees.
    fn then(&self, t: &crate::transform::Transform, hidden: bool, disabled: bool) -> Chain {
        let (lin, off, rot, scale) = match &self.root {
            Some(r) => (local_lin(r), r.translation, r.rotation, r.scale),
            None => (self.lin, self.off, self.rot, self.scale),
        };
        Chain {
            root: None,
            lin: lin * local_lin(t),
            off: off + lin * t.translation,
            rot: rot * t.rotation,
            scale: scale * t.scale,
            hidden: self.hidden || hidden,
            disabled: self.disabled || disabled,
        }
    }
}

/// The linear part of `t ↦ rotation·(scale ⊙ t)`, built by putting the three
/// axes through the very quaternion product
/// [`crate::transform::Transform::mul_transform`] uses. A stored rotation is
/// unit only to `f32` precision, and `DMat3::from_quat` assumes exactly unit,
/// so the two would be different maps by a few parts in ten million: 0.6 m on
/// a chain whose offsets add up to a few thousand kilometres.
fn local_lin(t: &crate::transform::Transform) -> glam::DMat3 {
    let q = t.rotation.as_dquat();
    let s = t.scale.as_dvec3();
    glam::DMat3::from_cols(
        q * crate::math::DVec3::new(s.x, 0.0, 0.0),
        q * crate::math::DVec3::new(0.0, s.y, 0.0),
        q * crate::math::DVec3::new(0.0, 0.0, s.z),
    )
}

impl TreeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// `e`'s world transform and whether it is hidden or switched off — the
    /// same answers [`world_transform`], [`is_hidden`] and [`is_disabled`] give.
    pub fn resolve(&mut self, world: &crate::ecs::World, e: crate::ecs::Entity) -> Resolved {
        use crate::transform::Transform;
        let local = world.get::<Transform>(e).copied().unwrap_or(Transform::IDENTITY);
        let hidden = matches!(world.get::<crate::Visible>(e), Some(crate::Visible(false)));
        let disabled = world.get::<Disabled>(e).is_some();
        let Some(Parent(p)) = world.get::<Parent>(e).copied() else {
            return Resolved { world: local, hidden, disabled };
        };
        let chain = self.chain(world, p);
        Resolved {
            world: chain.apply(&local),
            hidden: hidden || chain.hidden,
            disabled: disabled || chain.disabled,
        }
    }

    /// The chain a child of `p` sees, working out and remembering any ancestor
    /// not met yet. The climb stops at 64 levels, as the free functions do.
    fn chain(&mut self, world: &crate::ecs::World, p: crate::ecs::Entity) -> Chain {
        use crate::transform::Transform;
        if let Some(c) = self.parents.get(&p) {
            return *c;
        }
        // Climb to the first ancestor already known (or a root), then come back
        // down, remembering each level.
        let mut todo = vec![p];
        let mut known: Option<Chain> = None;
        let mut cur = p;
        for _ in 1..64 {
            let Some(Parent(up)) = world.get::<Parent>(cur).copied() else { break };
            if let Some(c) = self.parents.get(&up) {
                known = Some(*c);
                break;
            }
            todo.push(up);
            cur = up;
        }
        let mut chain = known;
        for &n in todo.iter().rev() {
            let t = world.get::<Transform>(n).copied().unwrap_or(Transform::IDENTITY);
            let hidden = matches!(world.get::<crate::Visible>(n), Some(crate::Visible(false)));
            // What a child of `n` sees: `n` switched off, or its children.
            let disabled = world.get::<Disabled>(n).is_some() || world.get::<ChildrenOff>(n).is_some();
            let c = match chain {
                Some(up) => up.then(&t, hidden, disabled),
                None => Chain {
                    root: Some(t),
                    lin: glam::DMat3::IDENTITY,
                    off: crate::math::DVec3::ZERO,
                    rot: crate::math::Quat::IDENTITY,
                    scale: crate::math::Vec3::ONE,
                    hidden,
                    disabled,
                },
            };
            self.parents.insert(n, c);
            chain = Some(c);
        }
        chain.expect("the climb starts at p, so there is at least one level")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ecs::World;
    use crate::math::DVec3;
    use crate::transform::Transform;

    /// The walk's cache must give what the free functions give, node for node,
    /// through rotated, non-uniformly scaled, mirrored, hidden and switched-off
    /// parents, in whatever order the walk happens to ask.
    #[test]
    fn the_tree_cache_answers_what_the_free_functions_do() {
        use crate::math::{Quat, Vec3};
        let mut w = World::default();
        let mut ents = Vec::new();
        let mut seed = 0x9e37_79b9u32;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed as f32) / (u32::MAX as f32)
        };
        for i in 0..400 {
            let e = w.spawn();
            let axis = Vec3::new(rnd() - 0.5, rnd() - 0.5, rnd() - 0.5).normalize_or(Vec3::Y);
            let sx = if i % 7 == 0 { -1.0 } else { 1.0 };
            w.insert(e, Transform {
                translation: DVec3::new(rnd() as f64 * 50.0, rnd() as f64 * 5.0, rnd() as f64 * 50.0 - 1.0e6),
                rotation: Quat::from_axis_angle(axis, rnd() * 6.0),
                scale: Vec3::new(sx * (0.5 + rnd()), 0.5 + rnd() * 2.0, 0.5 + rnd()),
            });
            // Parents come from earlier nodes, so chains run up to ~8 deep.
            if i > 0 && rnd() < 0.85 {
                let p = ents[((rnd() * i as f32) as usize).min(i - 1).max(i.saturating_sub(6))];
                w.insert(e, Parent(p));
            }
            if rnd() < 0.05 {
                w.insert(e, crate::Visible(false));
            }
            if rnd() < 0.05 {
                w.insert(e, Disabled);
            }
            ents.push(e);
        }
        // Children before parents, then parents before children: the cache
        // must not depend on which end of a chain the walk meets first.
        for order in [ents.iter().rev().copied().collect::<Vec<_>>(), ents.clone()] {
            let mut cache = TreeCache::new();
            let mut depth3 = 0;
            for e in order {
                let r = cache.resolve(&w, e);
                let t = world_transform(&w, e);
                let off = (r.world.translation - t.translation).length();
                assert!(off < 1e-6, "translation off by {off} m");
                assert!(r.world.rotation.abs_diff_eq(t.rotation, 1e-5), "{:?} vs {:?}", r.world.rotation, t.rotation);
                // f32 products taken in another order: a few ulps, relative.
                let ds = ((r.world.scale - t.scale) / t.scale).abs().max_element();
                assert!(ds < 1e-6, "{:?} vs {:?}", r.world.scale, t.scale);
                assert_eq!(r.hidden, is_hidden(&w, e));
                assert_eq!(r.disabled, is_disabled(&w, e));
                let mut d = 0;
                let mut cur = e;
                while let Some(Parent(p)) = w.get::<Parent>(cur).copied() {
                    d += 1;
                    cur = p;
                }
                depth3 += (d >= 3) as usize;
            }
            assert!(depth3 > 100, "the fixture must have deep chains, has {depth3}");
        }
    }

    #[test]
    fn parent_carries_child() {
        let mut w = World::default();
        let p = w.spawn();
        w.insert(p, Transform::from_translation(DVec3::new(2.0, 0.0, 0.0)));
        let c = w.spawn();
        w.insert(c, Transform::from_translation(DVec3::new(0.0, 1.0, 0.0)));
        w.insert(c, Parent(p));
        // child's local (0,1,0) under parent at (2,0,0) -> world (2,1,0)
        let wt = world_transform(&w, c);
        assert!((wt.translation - DVec3::new(2.0, 1.0, 0.0)).length() < 1e-9, "{:?}", wt.translation);
        // grandchild stacks too
        let g = w.spawn();
        w.insert(g, Transform::from_translation(DVec3::new(0.0, 0.0, 3.0)));
        w.insert(g, Parent(c));
        let gt = world_transform(&w, g);
        assert!((gt.translation - DVec3::new(2.0, 1.0, 3.0)).length() < 1e-9, "{:?}", gt.translation);
    }

    #[test]
    fn parent_rotation_carries_child() {
        use crate::math::{Quat, Vec3};
        let mut w = World::default();
        let p = w.spawn();
        w.insert(
            p,
            Transform {
                rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
                ..Transform::IDENTITY
            },
        );
        let c = w.spawn();
        w.insert(c, Transform::from_translation(DVec3::new(1.0, 0.0, 0.0)));
        w.insert(c, Parent(p));
        // +X spun 90° about Y → -Z, so the child orbits to ~(0,0,-1).
        let wt = world_transform(&w, c);
        assert!((wt.translation - DVec3::new(0.0, 0.0, -1.0)).length() < 1e-5, "{:?}", wt.translation);
        // and the child inherits the parent's orientation.
        assert!((wt.rotation * Vec3::Z - (Quat::from_rotation_y(std::f32::consts::FRAC_PI_2) * Vec3::Z)).length() < 1e-5);
    }
}

#[cfg(test)]
mod sorting_tests {
    use super::*;

    /// A scene that never opts in must draw at exactly the Z it always did —
    /// not nearly. A default that offsets by a hair would move every existing
    /// 2D scene by an amount too small to see and big enough to flip a tie.
    #[test]
    fn the_default_layer_at_order_zero_is_no_offset_at_all() {
        assert_eq!(sorting_offset(0, 0), 0.0);
        assert_eq!(Sorting::default().order, 0);
        assert!(Sorting::default().layer.is_empty());
    }

    /// Later layers draw in front, and order breaks ties inside a layer.
    #[test]
    fn a_later_layer_is_in_front_and_order_breaks_the_tie() {
        assert!(sorting_offset(1, 0) > sorting_offset(0, 0));
        assert!(sorting_offset(0, 1) > sorting_offset(0, 0));
        assert!(sorting_offset(0, 0) > sorting_offset(0, -1));
    }

    /// A big order must never climb into the next layer. A sorting layer that
    /// leaks is worse than none: it is correct until one scene trips it, and
    /// then it is a mystery.
    #[test]
    fn order_cannot_climb_out_of_its_layer() {
        for order in [i32::MAX, 100_000, 4096, 64, i32::MIN, -100_000] {
            let here = sorting_offset(3, order);
            assert!(
                here < sorting_offset(4, i32::MIN),
                "order {order} in layer 3 reached layer 4"
            );
            assert!(
                here > sorting_offset(2, i32::MAX),
                "order {order} in layer 3 fell into layer 2"
            );
        }
    }

    /// Two different (layer, order) pairs must never land on the same Z, or the
    /// tie is back exactly where this exists to remove it. Exact powers of two
    /// are what makes this hold rather than nearly hold.
    #[test]
    fn no_two_positions_collapse_onto_one_depth() {
        let mut seen = std::collections::HashSet::new();
        for rank in 0..8u32 {
            for order in -32..32i32 {
                assert!(
                    seen.insert(sorting_offset(rank, order).to_bits()),
                    "layer {rank} order {order} collides with something already placed"
                );
            }
        }
    }
}

#[cfg(test)]
mod lighting_2d_tests {
    use super::*;

    fn light(flat_camera: bool) -> Lit2DFacts {
        Lit2DFacts { emits: true, flat_matter: false, flat_camera }
    }
    fn tilemap(flat_camera: bool) -> Lit2DFacts {
        Lit2DFacts { emits: false, flat_matter: true, flat_camera }
    }
    fn mesh(flat_camera: bool) -> Lit2DFacts {
        Lit2DFacts { emits: false, flat_matter: false, flat_camera }
    }

    /// The requirement: *"if I'm developing a 3D scene I shouldn't be
    /// worried about accidentally setting something as 2D because of an
    /// incorrect engine inference."* Nothing in an ordinary 3D scene infers 2D.
    #[test]
    fn nothing_in_a_perspective_scene_is_inferred_2d() {
        for facts in [light(false), mesh(false)] {
            assert!(!infers_2d(facts).0, "{facts:?} was inferred 2D in a 3D scene");
        }
    }

    /// …and the same in reverse: a flat scene does not drag a mesh onto the 2D
    /// path. Mixing the two is deliberate, never discovered.
    #[test]
    fn a_mesh_stays_3d_even_in_a_flat_scene() {
        assert!(!infers_2d(mesh(true)).0);
        assert!(infers_2d(light(true)).0, "the light in that scene IS 2D");
        assert!(infers_2d(tilemap(true)).0);
        assert!(infers_2d(tilemap(false)).0, "a tilemap is flat whatever the camera is");
    }

    /// A stated flag is never re-decided. This is the whole reason the mode has
    /// three values instead of two: a scene that changes shape around a node
    /// must not change what the author said about it.
    #[test]
    fn saying_so_beats_every_inference_in_both_directions() {
        for facts in [light(true), light(false), tilemap(true), mesh(false)] {
            assert!(resolve_2d(Lit2D::Yes, facts).0, "{facts:?} refused an explicit 2D");
            assert!(!resolve_2d(Lit2D::No, facts).0, "{facts:?} refused an explicit 3D");
            assert_eq!(resolve_2d(Lit2D::Auto, facts).0, infers_2d(facts).0);
        }
    }

    /// Every answer carries a reason, because the Inspector prints it and the
    /// design rests on the inference being inspectable rather than merely
    /// correct.
    #[test]
    fn every_answer_says_why() {
        for mode in Lit2D::ALL {
            for facts in [light(true), light(false), tilemap(true), mesh(true)] {
                let (_, why) = resolve_2d(mode, facts);
                assert!(!why.is_empty(), "{mode:?} on {facts:?} decided silently");
            }
        }
    }

    /// A light with no layer list reaches everything — a new light that lit
    /// nothing until a list was filled in would read as a broken light.
    #[test]
    fn a_light_that_names_no_layers_reaches_all_of_them() {
        let all = Lighting2D::default();
        for layer in ["", DEFAULT_SORTING_LAYER, "Background", "Characters"] {
            assert!(all.reaches(layer), "{layer:?}");
        }
    }

    /// Naming layers restricts it to those, and the empty name is the default
    /// Shadow strength and height land in the lane the shader reads: a
    /// strength is how much a caster stops (and nothing when shadows are off),
    /// a height of 0 is the old third-of-the-range.
    #[test]
    fn shadow_strength_and_height_reach_the_lane() {
        let half = Lighting2D { shadow_strength: 0.5, height: 3.0, ..Default::default() };
        assert_eq!(half.falloff_lane(8.0)[2..], [0.5, 3.0]);
        let off = Lighting2D { shadow_strength: 0.5, shadows: false, ..Default::default() };
        assert_eq!(off.falloff_lane(8.0)[2], 0.0, "shadows off stops nothing, whatever the strength");
        let over = Lighting2D { shadow_strength: 4.0, ..Default::default() };
        assert_eq!(over.falloff_lane(8.0)[2], 1.0);
        assert_eq!(Lighting2D::default().falloff_lane(9.0)[3], 2.7, "0 is a third of the range");
    }

    /// The shaping lane, and the two values in it that a slider or a script can
    /// reach and that would break the shader if they arrived unclamped: an inner
    /// radius at or past the range divides by zero and lights the whole disc
    /// flat, and an exponent of zero does the same.
    #[test]
    fn a_lights_falloff_clamps_where_the_shader_would_divide_by_zero() {
        let d = Lighting2D::default();
        assert_eq!(d.falloff_lane(8.0), [0.0, 2.0, 1.0, 2.4], "the curve every light always had, hung a third of its range up");

        let past = Lighting2D { inner: 99.0, ..Default::default() };
        assert!(past.falloff_lane(8.0)[0] < 8.0, "an inner radius past the range flattens the light");

        let zero = Lighting2D { falloff: 0.0, ..Default::default() };
        assert!(zero.falloff_lane(8.0)[1] > 0.0);

        // Negative, from a script that subtracted too far.
        let neg = Lighting2D { inner: -4.0, falloff: -1.0, ..Default::default() };
        let lane = neg.falloff_lane(8.0);
        assert_eq!(lane[0], 0.0);
        assert!(lane[1] > 0.0);

        // …and the shadow flag is the third lane, not a fourth field somewhere.
        let off = Lighting2D { shadows: false, ..Default::default() };
        assert_eq!(off.falloff_lane(8.0)[2], 0.0);
    }

    /// layer — a node that never picked one and a node that picked "Default"
    /// are the same node, so a light must not tell them apart.
    #[test]
    fn naming_layers_restricts_a_light_to_them() {
        let torch = Lighting2D {
            layers: vec!["Terrain".into(), DEFAULT_SORTING_LAYER.into()],
            ..Default::default()
        };
        assert!(torch.reaches("Terrain"));
        assert!(torch.reaches(DEFAULT_SORTING_LAYER));
        assert!(torch.reaches(""), "the unset layer is the default layer");
        assert!(!torch.reaches("Background"), "the background must stay flat");
    }

    /// Under `Auto` a tilemap casts from the collision it already has, so a
    /// level's collision is its light occlusion and the two cannot drift.
    #[test]
    fn a_solid_tilemap_casts_without_a_second_authoring_step() {
        assert!(resolve_shadow_2d(Cast2D::Auto, true, true).0);
        assert!(!resolve_shadow_2d(Cast2D::Auto, true, false).0, "not collidable, nothing to cast");
        assert!(!resolve_shadow_2d(Cast2D::Auto, false, true).0, "a sprite does not cast by default");
        // …and anything can be made to cast, or stopped, in one tick.
        assert!(resolve_shadow_2d(Cast2D::Yes, false, false).0);
        assert!(!resolve_shadow_2d(Cast2D::No, true, true).0);
        for cast in Cast2D::ALL {
            assert!(!resolve_shadow_2d(cast, true, true).1.is_empty());
        }
    }

    /// An enum parser and the list of values it accepts have to be the same
    /// code, or the error message names spellings that do not work.
    #[test]
    fn every_accepted_spelling_parses_and_every_value_round_trips() {
        for s in Lit2D::ACCEPTS {
            assert!(Lit2D::parse(s).is_some(), "Lit2D rejects its own {s:?}");
        }
        for v in Lit2D::ALL {
            assert_eq!(Lit2D::parse(v.name()), Some(v));
        }
        assert_eq!(Lit2D::parse("nonsense"), None);
        for s in Cast2D::ACCEPTS {
            assert!(Cast2D::parse(s).is_some(), "Cast2D rejects its own {s:?}");
        }
        for v in Cast2D::ALL {
            assert_eq!(Cast2D::parse(v.name()), Some(v));
        }
        assert_eq!(Cast2D::parse("nonsense"), None);
    }

    /// The default of every piece is "nothing has changed": a scene that has
    /// never heard of 2D lighting behaves exactly as it did.
    #[test]
    fn the_default_of_everything_is_what_a_scene_already_had() {
        assert_eq!(Lighting2D::default().mode, Lit2D::Auto);
        assert!(Lighting2D::default().layers.is_empty());
        assert_eq!(Shadow2D::default().0, Cast2D::Auto);
    }
}

#[cfg(test)]
mod visibility_tests {
    use super::*;
    use crate::ecs::World;

    #[test]
    fn hiding_a_node_hides_everything_under_it_and_keeps_their_own_flags() {
        let mut w = World::default();
        let root = w.spawn();
        let arm = w.spawn();
        let hand = w.spawn();
        w.insert(arm, Parent(root));
        w.insert(hand, Parent(arm));
        assert!(!is_hidden(&w, hand));
        w.insert(root, crate::Visible(false));
        assert!(is_hidden(&w, arm) && is_hidden(&w, hand), "a hidden root hides its children");
        assert!(!is_drawn(&w, hand));
        assert_eq!(w.get::<crate::Visible>(hand), None, "the child's own flag is untouched");
        w.insert(root, crate::Visible(true));
        w.insert(hand, crate::Visible(false));
        assert!(!is_hidden(&w, arm), "hiding a child does not hide its parent");
        assert!(is_hidden(&w, hand));
    }
}
