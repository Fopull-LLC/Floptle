//! Generic procedural planet fill — the native backend of the Lua
//! `terrain.generatePlanet(id, opts)` API.
//!
//! Deliberately game-agnostic: what to build (solar systems, archetypes,
//! orbits, names) is game-side scripting; this module is only the heavy
//! per-voxel primitive a script can't afford to run itself — a layered,
//! cavernous, cratered sphere written into a sparse [`ChunkField`], with
//! every knob exposed on [`PlanetFill`].
//!
//! The recipe (proven on the solar demo's planetoid): sphere ± fbm-of-direction
//! relief; caves where two noise fields are both near zero (galleries that
//! widen with depth + a larger-scale chamber system), guarded by a crust
//! band, a depth cap and a solid core; impact craters subtracted in the fill
//! (carving after hits the band clamp and terraces); materials by depth layer
//! (surface biome patches → subsoil → strata → deep cave rock) with optional
//! glowing pockets, thin glowing seams and polar ice.

use floptle_core::math::Vec3;
use floptle_core::noise::{FbmCache, Noise, Rng};

use crate::ChunkField;

/// One material layer: a terrain palette slot (1-based) + an RGB tint
/// (`albedo = texture × tint`).
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct LayerPaint {
    pub slot: u8,
    pub color: [f32; 3],
}

/// Sparse glowing pockets (crystal/ore): painted where a dedicated fbm field
/// exceeds `threshold`, below `min_depth`. Use a palette glow slot to make
/// them self-lit; higher thresholds = rarer.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct GlowPockets {
    pub paint: LayerPaint,
    pub threshold: f32,
    pub min_depth: f32,
}

/// Thin vein seams (magma/ore filaments): painted where a seam noise field
/// sits within `width` of `center` — a band, so seams read as veins running
/// through the rock instead of flooding whole walls.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct SeamSpec {
    pub paint: LayerPaint,
    pub min_depth: f32,
    pub center: f32,
    pub width: f32,
}

/// Everything `generate_planet` needs — every field has a workable default,
/// so callers (the Lua table) override only what they care about.
/// Serializable: the RON form is the on-node "genspec" that lets a body
/// generate on-demand when first approached (G2 galaxy streaming) — new
/// fields must keep serde defaults so old genspec strings stay loadable.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PlanetFill {
    pub seed: u32,
    pub radius: f32,
    /// Voxel size (world units) — smaller = finer + heavier.
    pub voxel: f32,
    /// Peak surface displacement.
    pub relief: f32,
    /// Relief noise frequency (dunes ripple high, ice rolls low).
    pub bump_freq: f32,
    /// Cave zone thickness below the surface (0 = solid body).
    pub cave_depth: f32,
    /// Solid core ball radius the caves never touch (0 = none).
    pub core_r: f32,
    /// Molten zone paint around the core (slot 0 = none).
    pub core_paint: LayerPaint,
    /// Impact crater count (0 = none) + dent radii as fractions of `radius`.
    pub craters: u32,
    pub crater_min: f32,
    pub crater_max: f32,
    pub crater_dust: LayerPaint,
    /// Surface biomes: `patch + alt·patch_bias > patch_thr` → `surface_a`.
    pub surface_a: LayerPaint,
    pub surface_b: LayerPaint,
    pub patch_bias: f32,
    pub patch_thr: f32,
    /// Depth layers (dig walls read as geology).
    pub subsoil: LayerPaint,
    pub subsoil_depth: f32,
    pub strata: LayerPaint,
    pub strata_depth: f32,
    /// Deep cave-zone wall rock (below half the cave depth).
    pub deep: LayerPaint,
    pub pockets: Option<GlowPockets>,
    pub seam: Option<SeamSpec>,
    /// Polar caps + frost patches: `|dir.y| > lat` (or patch noise < -0.42).
    pub ice_caps: Option<(f32, LayerPaint)>,
    /// Mountain ranges: ridged peaks where a slow mask is high.
    pub mountains: Option<Mountains>,
    /// Bends the relief before it is read, into folded and wind-carved forms.
    pub warp: Option<Warp>,
    /// Flattens every peak above a height into a table top.
    pub plateau: Option<Plateau>,
    /// Steps the ground into terraces and mesas.
    pub terrace: Option<Terrace>,
    /// Real overhangs, arches and undercut cliffs: 3D noise in a shell round
    /// the surface.
    pub overhangs: Option<Overhangs>,
    /// Steep-walled ravines and canyons, cut along meandering lines.
    pub ravines: Option<Ravines>,
    /// Rivers from the highlands down to the sea, each in a valley it carves.
    pub rivers: Option<Rivers>,
    /// Shelves over the low ground: see [`Shelf`]. Absent from the text when
    /// there are none, so a genspec without them reads back as the same string.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shelf: Vec<Shelf>,
    /// Surface materials by latitude, altitude, slope, moisture and nearness
    /// to a river: the first rule that matches paints the ground.
    pub biomes: Vec<Biome>,
    /// The size of the moisture pattern biomes read (higher is finer).
    pub moisture_scale: f32,
    /// Leave the buried cave zone ungenerated until something comes near it.
    /// From outside a planet is its surface, and its caves are most of its
    /// chunks: a deferred planet fills its surface shell and keeps the rest as
    /// stand-in rock, made when a dig, a body or the camera reaches it.
    pub defer_caves: bool,
    /// Which version of the generator's rules this spec is made by; see
    /// [`GENERATOR_VERSION`]. A spec made in code is stamped with the current
    /// one. A spec read without it is from before versions, and is made by the
    /// oldest rules, so ground saved under it comes back where it was;
    /// [`PlanetFill::generator`] is the one place that is decided. Absent from
    /// the text when unset, so an unversioned genspec reads back as the same
    /// string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator: Option<u32>,
    /// An irregular small body (an asteroid, a comet's nucleus) instead of a
    /// ball: see [`SmallBody`]. `radius` is its size; it has no cave zone and
    /// no craters, and `relief` roughens its surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_body: Option<SmallBody>,
}

/// The shapes a small body comes in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SmallBodyShape {
    /// One lumpy, stretched lump.
    #[default]
    Potato,
    /// Two lobes joined at a neck, end to end along X.
    ContactBinary,
    /// A loose cluster of lumps, pressed together.
    Rubble,
}

/// An irregular small body's shape, from the spec's seed and these.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SmallBody {
    pub shape: SmallBodyShape,
    /// How much longer than wide, along X (1 is round, 2 twice as long).
    pub elongation: f32,
    /// How lumpy the surface is, 0 (smooth) to 1.
    pub lumpiness: f32,
    /// A contact binary's neck, 0 (pinched) to 1 (filled in).
    pub neck: f32,
    /// How many lumps a rubble pile is made of.
    pub lumps: u32,
}

impl Default for SmallBody {
    fn default() -> Self {
        SmallBody { shape: SmallBodyShape::Potato, elongation: 1.5, lumpiness: 0.35, neck: 0.35, lumps: 8 }
    }
}

/// A small body's shape before the surface detail: ellipsoid lobes, blended.
#[derive(Clone, Debug)]
pub(crate) struct SmallShape {
    /// Each lobe's centre and half-axes.
    lobes: Vec<(Vec3, Vec3)>,
    /// How far lobes blend into each other where they meet.
    blend: f32,
    /// The lumpiness noise's reach in metres, and its scale.
    lump: f32,
    lump_scale: f32,
    /// Nothing of it is farther from its centre than this.
    pub(crate) outer: f32,
}

impl SmallShape {
    pub(crate) fn new(b: &SmallBody, radius: f32, seed: u32) -> Self {
        let mut rng = Rng::new(seed.wrapping_add(4271));
        let mut f = |lo: f64, hi: f64| rng.range(lo, hi) as f32;
        let r = radius.max(0.5);
        let e = b.elongation.clamp(1.0, 4.0);
        let ellipsoid = |size: f32, stretch: f32| {
            let long = stretch.powf(2.0 / 3.0);
            let short = stretch.powf(-1.0 / 3.0);
            Vec3::new(size * long, size * short, size * short * 0.85)
        };
        let (lobes, blend) = match b.shape {
            SmallBodyShape::Potato => (vec![(Vec3::ZERO, ellipsoid(r, e))], 0.0),
            SmallBodyShape::ContactBinary => {
                let (r1, r2) = (r * 0.62, r * 0.62 * f(0.7, 0.95));
                let (a1, a2) = (ellipsoid(r1, e.sqrt()), ellipsoid(r2, e.sqrt()));
                // End to end, overlapping by a little: the neck is where they meet.
                let gap = (a1.x + a2.x) * 0.95;
                let c1 = Vec3::new(-gap * a2.x / (a1.x + a2.x), 0.0, 0.0);
                (vec![(c1, a1), (c1 + Vec3::new(gap, 0.0, 0.0), a2)], b.neck.clamp(0.0, 1.0) * r2 * 0.5)
            }
            SmallBodyShape::Rubble => {
                let n = b.lumps.clamp(2, 32);
                let stretch = Vec3::new(e.powf(2.0 / 3.0), e.powf(-1.0 / 3.0), e.powf(-1.0 / 3.0));
                let lobes = (0..n)
                    .map(|k| {
                        let d = loop {
                            let v = Vec3::new(f(-1.0, 1.0), f(-1.0, 1.0), f(-1.0, 1.0));
                            if v.length_squared() <= 1.0 {
                                break v;
                            }
                        };
                        // The first lump sits at the middle, so the pile has one.
                        let at = if k == 0 { Vec3::ZERO } else { d * r * 0.55 * stretch };
                        let size = r * f(0.28, 0.48);
                        (at, Vec3::new(size, size * f(0.75, 1.0), size * f(0.7, 1.0)))
                    })
                    .collect();
                (lobes, r * 0.12)
            }
        };
        let lump = b.lumpiness.clamp(0.0, 1.0) * r * 0.18;
        let outer = lobes.iter().map(|(c, a): &(Vec3, Vec3)| c.length() + a.max_element()).fold(0.0f32, f32::max) + blend + lump;
        SmallShape { lobes, blend, lump, lump_scale: 1.3 / r, outer }
    }

    /// The signed distance at `p`, near enough: the lobes, blended, with the
    /// lumps on them.
    pub(crate) fn d(&self, p: Vec3, noise: &Noise) -> f32 {
        let mut d = f32::MAX;
        for (c, a) in &self.lobes {
            let q = p - *c;
            let k0 = (q / *a).length();
            let k1 = (q / (*a * *a)).length();
            let e = if k1 > 1e-6 { k0 * (k0 - 1.0) / k1 } else { -a.min_element() };
            d = if d == f32::MAX { e } else if self.blend > 0.0 { smin(d, e, self.blend) } else { d.min(e) };
        }
        if self.lump > 0.0 {
            d += self.lump * noise.fbm(p * self.lump_scale + Vec3::splat(61.0), 3);
        }
        d
    }
}

/// The generator's current version (see [`floptle_core::TERRAIN_GENERATOR`]).
pub const GENERATOR_VERSION: u32 = floptle_core::TERRAIN_GENERATOR;

/// The version rivers began following the drainage of the ground to the sea.
/// Before it they marched downhill a step at a time.
pub const RIVERS_FOLLOW_DRAINAGE: u32 = 1;
/// The version a voxel's paint depth began counting from the ground the
/// overhangs leave, not from the ground's height in its direction.
pub const DEPTH_UNDER_OVERHANGS: u32 = 1;
/// The version deep cave rock began needing a cave zone. Before it a world
/// with `cave_depth = 0` was deep rock a hair under its ground.
pub const DEEP_ROCK_NEEDS_CAVES: u32 = 2;
/// The version relief layers began taking a latitude band.
pub const LATITUDE_BANDS: u32 = 3;
/// The version a planet with relief layers began storing a distance to its
/// ground bounded by the ground's slope and the heights round it, not the
/// height above it. Beside a ravine's wall the height above the floor is
/// metres while the wall is a hand away: the field read the air there as far
/// from any ground and left it unpainted, so the wall drew in patches of no
/// texture at all; its block shortcuts and its raycasts trusted that
/// distance too, and left voxels on the wrong side of the ground along the
/// rims, and rays that passed through them. The ground is now the relief's,
/// voxel for voxel.
pub const DISTANCE_BOUNDED_BY_SLOPE: u32 = 4;
/// The version the shelf layer ([`Shelf`]) arrived. A world without one is
/// the world it was, voxel for voxel: the version marks what a spec naming a
/// shelf needs, and changes nothing else.
pub const SHELF_LAYER: u32 = 5;

impl PlanetFill {
    /// The version this spec is made by: its own, or the oldest when it has
    /// none.
    pub fn generator(&self) -> u32 {
        self.generator.unwrap_or(0)
    }

    /// Does this spec get the rules of version `v`?
    pub fn has(&self, v: u32) -> bool {
        self.generator() >= v
    }
}

/// Mountain ranges: `height` at the crests, ranges `coverage` (0..1) of the
/// world, ridges `scale` across the sphere, crests sharper as `sharpness` rises.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Mountains {
    pub height: f32,
    pub scale: f32,
    pub sharpness: f32,
    pub coverage: f32,
    pub octaves: u32,
    /// Only between these latitudes, degrees from the equator: north or
    /// south when both are 0 or more, north positive when either is
    /// negative. `None` is everywhere.
    pub latitude: Option<[f32; 2]>,
    /// Degrees over which the layer fades out past `latitude`.
    pub latitude_edge: f32,
}

impl Default for Mountains {
    fn default() -> Self {
        Mountains { height: 40.0, scale: 3.0, sharpness: 2.0, coverage: 0.4, octaves: 5, latitude: None, latitude_edge: 5.0 }
    }
}

/// Domain warp: the relief is read at a point pushed up to `strength` (a
/// fraction of the radius) by noise `scale` across the sphere.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Warp {
    pub strength: f32,
    pub scale: f32,
    /// Only between these latitudes, degrees from the equator: north or
    /// south when both are 0 or more, north positive when either is
    /// negative. `None` is everywhere.
    pub latitude: Option<[f32; 2]>,
    /// Degrees over which the layer fades out past `latitude`.
    pub latitude_edge: f32,
}

impl Default for Warp {
    fn default() -> Self {
        Warp { strength: 0.0, scale: 0.0, latitude: None, latitude_edge: 5.0 }
    }
}

/// Peaks above `height` are rounded off into flat tops over `smooth` metres.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Plateau {
    pub height: f32,
    pub smooth: f32,
    /// Only between these latitudes, degrees from the equator: north or
    /// south when both are 0 or more, north positive when either is
    /// negative. `None` is everywhere.
    pub latitude: Option<[f32; 2]>,
    /// Degrees over which the layer fades out past `latitude`.
    pub latitude_edge: f32,
}

impl Default for Plateau {
    fn default() -> Self {
        Plateau { height: 20.0, smooth: 3.0, latitude: None, latitude_edge: 5.0 }
    }
}

/// Terraces `step` metres tall; `sharpness` 0 is a gentle slope between them,
/// 1 a sheer rise.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Terrace {
    pub step: f32,
    pub sharpness: f32,
    /// Only between these latitudes, degrees from the equator: north or
    /// south when both are 0 or more, north positive when either is
    /// negative. `None` is everywhere.
    pub latitude: Option<[f32; 2]>,
    /// Degrees over which the layer fades out past `latitude`.
    pub latitude_edge: f32,
}

impl Default for Terrace {
    fn default() -> Self {
        Terrace { step: 6.0, sharpness: 0.6, latitude: None, latitude_edge: 5.0 }
    }
}

/// Overhangs: the ground within `depth` metres of the surface is pushed in and
/// out by up to `strength` metres of 3D noise `scale` per metre, so a cliff can
/// lean out over its own foot.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Overhangs {
    pub depth: f32,
    pub scale: f32,
    pub strength: f32,
}

impl Default for Overhangs {
    fn default() -> Self {
        Overhangs { depth: 12.0, scale: 0.05, strength: 4.0 }
    }
}

/// `count` ravines `length` metres long, `width` across, `depth` deep, wandering
/// by `meander`.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Ravines {
    pub count: u32,
    pub depth: f32,
    pub width: f32,
    pub length: f32,
    pub meander: f32,
}

impl Default for Ravines {
    fn default() -> Self {
        Ravines { count: 4, depth: 20.0, width: 14.0, length: 400.0, meander: 1.0 }
    }
}

/// `count` rivers from the highest ground down to `sea_level` (metres above
/// the radius), carving a bed `width` across and `depth` deep in a valley four
/// times as wide.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Rivers {
    pub count: u32,
    pub depth: f32,
    pub width: f32,
    pub sea_level: f32,
    pub meander: f32,
}

impl Default for Rivers {
    fn default() -> Self {
        Rivers { count: 6, depth: 4.0, width: 8.0, sea_level: 0.0, meander: 0.6 }
    }
}

/// A shelf over low ground: ice over a frozen sea, a salt crust over a dry
/// basin, a lava crust over a molten lake. Where the finished ground (every
/// relief layer, river, ravine and crater) is below `level`, the voxels from
/// `level − thickness` up to `level` are solid, of `paint`. Where the ground
/// is nearer `level` than that, the shelf rests on it; where it is deeper,
/// the space under the shelf is open, for a water volume to fill.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Shelf {
    /// Its top, metres above the radius.
    pub level: f32,
    /// How thick it is, metres; `None` is solid down to the ground. Never
    /// under [`SHELF_MIN_VOXELS`] voxels, so it meshes and collides.
    pub thickness: Option<f32>,
    pub paint: LayerPaint,
    /// Only between these latitudes, degrees from the equator, read as the
    /// relief layers read theirs. `None` is everywhere.
    pub latitude: Option<[f32; 2]>,
    /// Degrees over which the thickness tapers to nothing past `latitude`.
    pub latitude_edge: f32,
    /// Relief on the top and the underside, as a share of the thickness (of
    /// four voxels for a solid shelf).
    pub roughness: f32,
    /// The size of that relief: its noise `scale` across the sphere.
    pub scale: f32,
}

impl Default for Shelf {
    fn default() -> Self {
        Shelf {
            level: 0.0,
            thickness: None,
            paint: LayerPaint { slot: 12, color: [0.85, 0.92, 0.98] },
            latitude: None,
            latitude_edge: 5.0,
            roughness: 0.0,
            scale: 30.0,
        }
    }
}

/// The thinnest a shelf is, in voxels: thinner and it would neither mesh nor
/// hold a body up.
pub const SHELF_MIN_VOXELS: f32 = 3.0;

/// One surface rule: ground matching every range given is painted `paint`.
/// Ranges are `[min, max]`; one left out does not constrain.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Biome {
    pub paint: LayerPaint,
    /// Degrees from the equator, north or south.
    pub latitude: Option<[f32; 2]>,
    /// Metres above the radius.
    pub altitude: Option<[f32; 2]>,
    /// Degrees from level.
    pub slope: Option<[f32; 2]>,
    /// The moisture pattern, -1 (dry) to 1 (wet).
    pub moisture: Option<[f32; 2]>,
    /// Within this many metres of a river.
    pub near_river: Option<f32>,
}

impl Default for PlanetFill {
    fn default() -> Self {
        PlanetFill {
            seed: 7,
            radius: 120.0,
            voxel: 1.5,
            relief: 8.0,
            bump_freq: 4.3,
            cave_depth: 40.0,
            core_r: 8.0,
            core_paint: LayerPaint { slot: 0, color: [0.98, 0.82, 0.6] },
            craters: 0,
            crater_min: 0.12,
            crater_max: 0.26,
            crater_dust: LayerPaint { slot: 11, color: [0.78, 0.74, 0.66] },
            surface_a: LayerPaint { slot: 1, color: [0.72, 0.62, 0.58] },
            surface_b: LayerPaint { slot: 2, color: [0.66, 0.6, 0.74] },
            patch_bias: 0.45,
            patch_thr: 0.08,
            subsoil: LayerPaint { slot: 3, color: [0.6, 0.58, 0.68] },
            subsoil_depth: 2.4,
            strata: LayerPaint { slot: 4, color: [0.85, 0.78, 0.66] },
            strata_depth: 9.0,
            deep: LayerPaint { slot: 5, color: [0.78, 0.68, 0.58] },
            pockets: None,
            seam: None,
            ice_caps: None,
            mountains: None,
            warp: None,
            plateau: None,
            terrace: None,
            overhangs: None,
            ravines: None,
            rivers: None,
            shelf: Vec::new(),
            biomes: Vec::new(),
            moisture_scale: 1.5,
            defer_caves: false,
            generator: Some(GENERATOR_VERSION),
            small_body: None,
        }
    }
}

fn tint(base: [f32; 3], vary: f32) -> [u8; 3] {
    let v = 0.85 + 0.25 * vary.clamp(-1.0, 1.0);
    // 12-step quantization: smooth per-voxel tints destroy the cfield's
    // color RLE (measured 28 → 84 MB); steps keep neighbours byte-equal.
    let f = |c: f32| (((c * v).clamp(0.0, 1.0) * 255.0 / 12.0).round() * 12.0) as u8;
    [f(base[0]), f(base[1]), f(base[2])]
}

fn rgba(rgb: [u8; 3], slot: u8) -> [u8; 4] {
    [rgb[0], rgb[1], rgb[2], slot]
}

/// Smooth minimum: `min(a, b)` with the corner rounded over about `k`. Never
/// above `min(a, b)`.
fn smin(a: f32, b: f32, k: f32) -> f32 {
    let h = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    b + (a - b) * h - k * h * (1.0 - h)
}

/// Smooth maximum: `max(a, b)` with the corner rounded over about `k`. Never
/// below `max(a, b)`.
fn smax(a: f32, b: f32, k: f32) -> f32 {
    -smin(-a, -b, k)
}

/// One [`FbmCache`] for each noise a planet's voxel reads: consecutive voxels
/// of a block mostly share lattice cells, so each call site keeps its own.
#[derive(Default)]
pub(crate) struct Caches {
    bump: FbmCache,
    a: FbmCache,
    b: FbmCache,
    c1: FbmCache,
    c2: FbmCache,
    detail: FbmCache,
    vary: FbmCache,
    patch: FbmCache,
    pocket: FbmCache,
    seam: FbmCache,
}

/// A planet's shape before it is voxelized: the ground, the craters and the
/// caves, as a signed distance (negative is rock).
pub(crate) struct PlanetShape {
    noise: Noise,
    radius: f32,
    relief: f32,
    cave_depth: f32,
    core_r: f32,
    bump_freq: f32,
    voxel: f32,
    craters: Vec<(Vec3, f32)>,
    /// The precomputed ground, for a world with relief layers.
    ground: Option<std::sync::Arc<crate::relief::Relief>>,
    /// Bound the distance to the relief ground by its slope
    /// ([`DISTANCE_BOUNDED_BY_SLOPE`]).
    slope_bounded: bool,
    overhangs: Option<Overhangs>,
    /// A small body's shape, in place of the ball.
    small: Option<SmallShape>,
}

impl PlanetShape {
    /// The ground alone: negative under it.
    #[cfg(test)]
    pub(crate) fn body(&self, p: Vec3) -> f32 {
        self.body_with(p, self.bump(p, &mut FbmCache::default()))
    }

    /// How far the ground is raised above `radius` in `p`'s direction.
    fn bump(&self, p: Vec3, cache: &mut FbmCache) -> f32 {
        let r = p.length();
        let dir = if r > 1e-3 { p / r } else { Vec3::X };
        match &self.ground {
            Some(relief) => relief.height(dir),
            None => self.noise.fbm_cached(dir * self.bump_freq, 5, cache) * self.relief,
        }
    }

    /// The distance to the relief ground from `p`, `raw` its height above
    /// (negative: under) it there. Two bounds, the larger kept: ground no
    /// steeper than the steepest `g` within a band and a voxel can come no
    /// nearer than `|raw| / sqrt(1 + g²)`; and none there is higher or lower
    /// than the highest or lowest there, so it is no nearer than the gap to
    /// that. Ground further off than the reach is further than the band. So
    /// the distance stored is never more than the true one, and beside a
    /// ravine's wall it is the wall's, not the floor's. `raw` itself without
    /// relief or before [`DISTANCE_BOUNDED_BY_SLOPE`].
    fn bounded(&self, p: Vec3, raw: f32) -> f32 {
        let Some(relief) = self.ground.as_ref().filter(|_| self.slope_bounded) else { return raw };
        let (g, lo, hi) = relief.near(&[p], (crate::BAND_VOXELS + 1.0) * self.voxel);
        let lean = self.overhang_reach();
        let r = p.length();
        let by_slope = raw.abs() / (1.0 + g * g).sqrt();
        let gap = if raw >= 0.0 { r - (self.radius + hi) - lean } else { (self.radius + lo) - r - lean };
        let d = by_slope.max(gap).min(raw.abs());
        if raw >= 0.0 { d } else { -d }
    }

    /// [`Self::body`] with the bump already known.
    fn body_with(&self, p: Vec3, bump: f32) -> f32 {
        let mut body = self.bounded(p, self.ground_with(p, bump));
        for (c, cr) in &self.craters {
            body = body.max(-((p - *c).length() - cr));
        }
        body
    }

    /// The ground with its overhangs, before the craters: negative under it.
    fn ground_with(&self, p: Vec3, bump: f32) -> f32 {
        let mut body = self.bare_ground(p, bump);
        if let Some(lean) = self.overhang(p, body) {
            body += lean;
        }
        body
    }

    /// The ground before its overhangs: negative under it.
    fn bare_ground(&self, p: Vec3, bump: f32) -> f32 {
        match &self.small {
            Some(s) => s.d(p, &self.noise) - bump,
            None => p.length() - (self.radius + bump),
        }
    }

    /// What the overhang layer adds to the ground's distance `body` at `p`,
    /// where it reaches.
    #[inline]
    fn overhang(&self, p: Vec3, body: f32) -> Option<f32> {
        let o = self.overhangs.as_ref().filter(|o| o.strength != 0.0)?;
        // Strongest at the surface, gone `depth` either side of it.
        let shell = 1.0 - (body.abs() / o.depth.max(0.1)).min(1.0);
        if shell > 0.0 {
            let s = shell * shell * (3.0 - 2.0 * shell);
            return Some(o.strength * s * self.noise.fbm(p * o.scale + Vec3::splat(431.0), 3));
        }
        None
    }

    /// The lowest and highest the ground stands above the radius anywhere.
    fn height_range(&self) -> (f32, f32) {
        match &self.ground {
            Some(r) => r.range(),
            None => (-self.relief.abs(), self.relief.abs()),
        }
    }

    /// How far the overhang layer can move the ground either way.
    fn overhang_reach(&self) -> f32 {
        self.overhangs.map_or(0.0, |o| o.strength.abs())
    }

    /// The whole shape, caves included.
    ///
    /// Caves are where two noise fields are both near zero. Their cross-section
    /// is round (the length of the pair, not the larger of the two, which made
    /// a rhombus of four flat walls and four creases), galleries widen with
    /// depth, a larger-scale chamber field opens rooms further down, and a
    /// solid core survives at the centre. Every join is smooth, so tunnels meet
    /// rooms and the ceiling in rounded junctions, and a metre of noise at wall
    /// scale keeps a wall from being a plane over tens of metres. The crust
    /// gate is a smooth maximum, never below the hard one: no cave comes within
    /// three voxels of the surface.
    #[cfg(test)]
    pub(crate) fn d(&self, p: Vec3) -> f32 {
        self.d_with(p, self.body(p), &mut Caches::default())
    }

    /// [`Self::d`] with the ground already known.
    fn d_with(&self, p: Vec3, body: f32, k: &mut Caches) -> f32 {
        // Within a voxel and a half of the surface, or above it, the crust gate
        // alone keeps every cave out (`gated ≥ 3·voxel + body ≥ −body`), so
        // the answer is the ground's and the cave noise need not be asked.
        if self.cave_depth <= 0.0 || body >= -1.5 * self.voxel + 0.01 {
            return body;
        }
        let noise = &self.noise;
        let r = p.length();
        let a = noise.fbm_cached(p * 0.018, 3, &mut k.a);
        let b = noise.fbm_cached(p * 0.018 + Vec3::splat(51.7), 3, &mut k.b);
        let w = 0.1 + (-body * 0.0006).clamp(0.0, 0.07);
        let tunnel = (a.hypot(b) - w) * 34.0;
        let c1 = noise.fbm_cached(p * 0.008 + Vec3::splat(113.0), 2, &mut k.c1);
        let c2 = noise.fbm_cached(p * 0.008 + Vec3::splat(7.9), 2, &mut k.c2);
        let chamber = (c1.hypot(c2) - 0.14) * 70.0;
        let ceiling = body + self.cave_depth * 0.42;
        let detail = noise.fbm_cached(p * 0.07 + Vec3::splat(3.3), 3, &mut k.detail) * 1.2;
        let cave = smin(tunnel, smax(chamber, ceiling, 6.0), 4.0) + detail;
        // The crust and floor joins narrow with a shallow cave zone. At their
        // full widths the two met in the middle of a moon's few metres of cave
        // and flattened every cave in it; a zone 20 m deep or more keeps them.
        let k = (self.cave_depth / 20.0).min(1.0);
        let gated = smax(smax(cave, self.voxel * 3.0 + body, 2.0 * k), -(body + self.cave_depth), 4.0 * k)
            .max((self.core_r + self.voxel * 6.0) - r);
        body.max(-gated)
    }
}

/// Fill one planet into a fresh sparse field. Deterministic in `spec`.
///
/// Only the shell the ground and the caves live in is evaluated voxel by
/// voxel, shared out across cores; see [`ChunkField::generate`] and
/// [`Planet::classify`]. The field is the one a voxel-by-voxel fill of the
/// whole cube writes, voxel for voxel.
pub fn generate_planet(spec: &PlanetFill) -> ChunkField {
    let planet = Planet::new(spec);
    let ext = planet.extent();
    // Kept as the field's source either way: it makes the deferred caves, and
    // any chunk put away to save memory, again.
    let defer = spec.defer_caves && spec.cave_depth > 0.0;
    ChunkField::generate_sourced(spec.voxel, Vec3::splat(-ext), Vec3::splat(ext), std::sync::Arc::new(planet), defer)
}

/// [`generate_planet`], making only the chunks within `reach` of `near`
/// (planet-local) and leaving coarse stand-ins for the rest of the surface,
/// made exactly as [`generate_planet`] makes them when something comes near
/// (see [`ChunkField::generate_near`]). For a resume, or any world the player
/// is not yet on: ready in a fraction of the time.
pub fn generate_planet_near(spec: &PlanetFill, near: Vec3, reach: f32) -> ChunkField {
    let planet = Planet::new(spec);
    let ext = planet.extent();
    let defer = spec.defer_caves && spec.cave_depth > 0.0;
    let size = crate::CHUNK as f32 * spec.voxel.clamp(0.25, 16.0);
    ChunkField::generate_near(spec.voxel, Vec3::splat(-ext), Vec3::splat(ext), std::sync::Arc::new(planet), defer, |c| {
        let lo = Vec3::new(c[0] as f32, c[1] as f32, c[2] as f32) * size;
        (near.clamp(lo, lo + Vec3::splat(size)) - near).length() <= reach
    })
}

/// One lake on a generated planet: a body of still water standing in a basin.
#[derive(Clone, Debug)]
pub struct Lake {
    /// Its surface, in metres above the planet's radius.
    pub level: f32,
    /// The direction from the planet's centre to its middle (area-weighted).
    pub centre: Vec3,
    /// The great-circle distance from the middle to its farthest shore, metres.
    pub reach: f32,
    /// Its surface area, square metres.
    pub area: f32,
    /// Its deepest point, metres below the surface.
    pub depth: f32,
}

/// The lakes a planet's basins hold, without generating it: every basin
/// filled to the height it spills at (see [`crate::water::lake_levels`]), on
/// a grid of cells about `cell` metres across, and each connected stretch of
/// water deeper than `min_depth` above `sea_level` reported as one lake.
/// Ground below `sea_level` is sea, and not a lake. Largest first.
pub fn lakes_of(spec: &PlanetFill, cell: f32, min_depth: f32, sea_level: f32) -> Vec<Lake> {
    let planet = Planet::new(spec);
    let radius = spec.radius;
    let n = ((std::f32::consts::FRAC_PI_2 * radius) / cell.max(0.5)).ceil().clamp(4.0, 2048.0) as usize;
    let grid = crate::water::WaterGrid::sphere(n, radius, |d| planet.ground_height(d));
    let level = crate::water::lake_levels(&grid, sea_level);
    let wet = |c: usize| level[c] - grid.ground[c] > min_depth && level[c] > sea_level;
    let dir_of = |c: usize| {
        let (f, r) = (c / (n * n), c % (n * n));
        let u = -1.0 + ((r % n) as f32 + 0.5) * 2.0 / n as f32;
        let v = -1.0 + ((r / n) as f32 + 0.5) * 2.0 / n as f32;
        crate::water::face_dir(f, u, v)
    };
    let mut seen = vec![false; grid.len()];
    let mut lakes = Vec::new();
    for start in 0..grid.len() {
        if seen[start] || !wet(start) {
            continue;
        }
        // One lake: the wet cells joined to this one at the same level.
        let mut stack = vec![start];
        seen[start] = true;
        let mut cells = Vec::new();
        while let Some(c) = stack.pop() {
            cells.push(c);
            for &o in &grid.nbr[c] {
                let o = o as usize;
                if o != crate::water::WALL as usize && !seen[o] && wet(o) && (level[o] - level[c]).abs() < 1e-3 {
                    seen[o] = true;
                    stack.push(o);
                }
            }
        }
        let area: f32 = cells.iter().map(|&c| grid.area[c]).sum();
        let centre = cells.iter().map(|&c| dir_of(c) * grid.area[c]).sum::<Vec3>().normalize_or_zero();
        let reach = cells.iter().map(|&c| dir_of(c).angle_between(centre)).fold(0.0f32, f32::max) * radius;
        let depth = cells.iter().map(|&c| level[c] - grid.ground[c]).fold(0.0f32, f32::max);
        lakes.push(Lake { level: level[start], centre, reach, area, depth });
    }
    lakes.sort_by(|a, b| b.area.total_cmp(&a.area));
    lakes
}

/// What makes a planet's pending chunks, for a field loaded from a file: it
/// knows which chunks are pending but not how to make them. The spec has to be
/// the one the planet was generated from.
pub fn pending_source_for(spec: &PlanetFill) -> Option<std::sync::Arc<dyn crate::PendingSource>> {
    let planet = Planet::new(spec);
    let ext = planet.extent();
    let defer = spec.defer_caves && spec.cave_depth > 0.0;
    Some(ChunkField::generate_source_for(spec.voxel, Vec3::splat(-ext), Vec3::splat(ext), std::sync::Arc::new(planet), defer))
}

/// A planet ready to voxelize: its shape and its paint.
pub(crate) struct Planet {
    shape: PlanetShape,
    spec: PlanetFill,
    /// The spec's shelves; none on a small body, which has no level to
    /// measure them from.
    shelves: Vec<Shelf>,
}

/// What the shelves make of a block: nothing in it, all of it, or some.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShelfClass {
    Clear,
    Solid,
    Maybe,
}

impl Planet {
    pub(crate) fn new(spec: &PlanetFill) -> Self {
        let mut rng = Rng::new(spec.seed.wrapping_add(31));
        let (radius, relief) = (spec.radius, spec.relief);
        // Impact craters: spherical dents subtracted in the fill SDF.
        // A small body has no cave zone and no craters: both are laid out
        // round a ball.
        let small = spec.small_body.as_ref().map(|b| SmallShape::new(b, radius, spec.seed));
        let craters: Vec<(Vec3, f32)> = (0..if small.is_some() { 0 } else { spec.craters })
            .map(|_| {
                let d = Vec3::new(
                    rng.range(-1.0, 1.0) as f32,
                    rng.range(-1.0, 1.0) as f32,
                    rng.range(-1.0, 1.0) as f32,
                )
                .normalize_or_zero();
                let d = if d == Vec3::ZERO { Vec3::X } else { d };
                let r = rng.range(spec.crater_min as f64, spec.crater_max as f64) as f32 * radius;
                (d * (radius + relief * 0.3), r)
            })
            .collect();
        let shape = PlanetShape {
            noise: Noise::new(spec.seed),
            radius,
            relief,
            cave_depth: if small.is_some() { 0.0 } else { spec.cave_depth },
            core_r: spec.core_r,
            bump_freq: spec.bump_freq,
            voxel: spec.voxel.clamp(0.25, 16.0),
            craters,
            ground: crate::relief::Relief::wanted(spec).then(|| std::sync::Arc::new(crate::relief::Relief::new(spec))),
            slope_bounded: small.is_none() && spec.has(DISTANCE_BOUNDED_BY_SLOPE),
            overhangs: spec.overhangs,
            small,
        };
        let shelves = if spec.small_body.is_some() { Vec::new() } else { spec.shelf.clone() };
        Planet { shape, spec: spec.clone(), shelves }
    }

    /// The shelf nearest `p`, the ground under it raised `bump`: its signed
    /// distance (negative inside it) and which shelf it is. Measured along
    /// `p`'s direction, as the ground is, from the finished ground there: the
    /// relief and a crater's floor.
    fn shelf_here(&self, p: Vec3, bump: f32) -> Option<(f32, usize)> {
        if self.shelves.is_empty() {
            return None;
        }
        let r = p.length();
        let d = if r > 1e-3 { p / r } else { Vec3::X };
        let radius = self.shape.radius;
        let g = self.cratered(d, radius + bump) - radius;
        let mut best: Option<(f32, usize)> = None;
        for i in 0..self.shelves.len() {
            let Some((top, bottom, lateral)) = self.shelf_span(i, d, g) else { continue };
            let sd = (r - (radius + top)).max((radius + bottom) - r).max(lateral * r);
            if best.is_none_or(|b| sd < b.0) {
                best = Some((sd, i));
            }
        }
        best
    }

    /// Shelf `i`'s top and bottom above the radius in direction `d` over
    /// ground `g` metres above it, and how far outside its latitude band `d`
    /// is (radians, negative inside). `None` where the ground stands at or
    /// above its top. The bottom never comes nearer the top than the
    /// thinnest a shelf is, and never under the ground: a shelf the ground
    /// comes up to rests on it.
    fn shelf_span(&self, i: usize, d: Vec3, g: f32) -> Option<(f32, f32, f32)> {
        let l = &self.shelves[i];
        let min_t = SHELF_MIN_VOXELS * self.shape.voxel;
        let w = latitude_weight(l.latitude, l.latitude_edge, d);
        let amp = self.shelf_amp(l) * w;
        let n = &self.shape.noise;
        let off = i as f32 * 17.0;
        let top = l.level + if amp > 0.0 { amp * n.fbm(d * l.scale + Vec3::splat(701.0 + off), 3) } else { 0.0 };
        if g >= top {
            return None;
        }
        let bottom = match l.thickness {
            None => g,
            Some(t) => {
                let under = if amp > 0.0 { amp * n.fbm(d * l.scale + Vec3::splat(-303.0 - off), 3) } else { 0.0 };
                (l.level - (t * w).max(min_t) - under).min(top - min_t).max(g)
            }
        };
        Some((top, bottom, shelf_lateral(l, d)))
    }

    /// The most a shelf's relief moves its top or its underside.
    fn shelf_amp(&self, l: &Shelf) -> f32 {
        l.roughness.max(0.0) * l.thickness.unwrap_or(4.0 * self.shape.voxel).max(0.0)
    }

    /// The highest any shelf's top stands above the radius.
    fn shelf_top(&self) -> f32 {
        self.shelves.iter().map(|l| l.level + self.shelf_amp(l)).fold(f32::NEG_INFINITY, f32::max)
    }

    /// The paint of the shelf a voxel at `p` is in, if it is nearer the
    /// shelf's surface than the ground's.
    fn shelf_paint(&self, l: &Shelf, p: Vec3, k: &mut Caches) -> [u8; 4] {
        let vary = self.shape.noise.fbm_cached(p * 0.05 + Vec3::splat(83.0), 2, &mut k.vary);
        rgba(tint(l.paint.color, vary), l.paint.slot)
    }

    /// What the shelves make of the box `lo`..`hi` for a field kept to
    /// `band` (with a voxel to spare, as the ground's classifier keeps):
    /// bounds on [`Self::shelf_here`] over it.
    fn shelf_class(&self, lo: Vec3, hi: Vec3, band: f32) -> ShelfClass {
        let s = &self.shape;
        let reach = band + s.voxel;
        let near = Vec3::ZERO.clamp(lo, hi);
        let far = lo.abs().max(hi.abs());
        let (r_min, r_max) = (near.length(), far.length());
        let min_t = SHELF_MIN_VOXELS * s.voxel;
        let lats = self.box_latitudes(lo, hi, r_min, r_max);
        let mut ground: Option<(f32, f32)> = None;
        let mut out = ShelfClass::Clear;
        for l in &self.shelves {
            let amp = self.shelf_amp(l);
            let (top_lo, top_hi) = (l.level - amp, l.level + amp);
            // Above its highest top, or under its lowest underside.
            if r_min - (s.radius + top_hi) >= reach {
                continue;
            }
            if let Some(t) = l.thickness
                && (s.radius + l.level - t.max(min_t) - amp) - r_max >= reach
            {
                continue;
            }
            // Wholly outside its band, or wholly inside where it is whole.
            let mut whole = true;
            if let Some([a, b]) = l.latitude {
                let (lo_b, hi_b) = (a.min(b), a.max(b));
                let e = l.latitude_edge.max(1e-3);
                let Some((la, lb)) = lats.map(|(sa, sb, aa, ab)| if lo_b < 0.0 { (sa, sb) } else { (aa, ab) }) else {
                    out = ShelfClass::Maybe;
                    continue;
                };
                let outside = ((lo_b - e) - lb).max(la - (hi_b + e)).to_radians();
                if outside * r_min >= reach {
                    continue;
                }
                let inside = (la - lo_b).min(hi_b - lb);
                whole = inside >= 0.0 && (inside + e).to_radians() * r_min >= reach;
            }
            // The ground under the box: no shelf where it is all above the
            // highest top.
            let (g_lo, g_hi) = *ground.get_or_insert_with(|| self.ground_bounds(lo, hi, r_min, r_max));
            if g_lo >= top_hi {
                continue;
            }
            // Wholly under the ground: a shelf stands on it.
            if (s.radius + g_lo) - r_max >= reach {
                continue;
            }
            let bottom_hi = match l.thickness {
                None => g_hi,
                Some(t) => g_hi.max(l.level - t.max(min_t) + amp),
            };
            if whole && (s.radius + top_lo) - r_max >= reach && r_min - (s.radius + bottom_hi) >= reach {
                return ShelfClass::Solid;
            }
            out = ShelfClass::Maybe;
        }
        out
    }

    /// The latitudes, degrees, the directions through a box span: signed
    /// (north positive) and unsigned. `None` for a box round the centre.
    fn box_latitudes(&self, lo: Vec3, hi: Vec3, r_min: f32, r_max: f32) -> Option<(f32, f32, f32, f32)> {
        if r_min <= 1e-3 {
            return None;
        }
        let y0 = if lo.y >= 0.0 { lo.y / r_max } else { lo.y / r_min };
        let y1 = if hi.y >= 0.0 { hi.y / r_min } else { hi.y / r_max };
        let (y0, y1) = (y0.clamp(-1.0, 1.0), y1.clamp(-1.0, 1.0));
        let (sa, sb) = (y0.asin().to_degrees(), y1.asin().to_degrees());
        let (aa, ab) = if sa <= 0.0 && sb >= 0.0 { (0.0, sa.abs().max(sb.abs())) } else { (sa.abs().min(sb.abs()), sa.abs().max(sb.abs())) };
        Some((sa, sb, aa, ab))
    }

    /// Bounds on the finished ground's height above the radius over every
    /// direction a box covers: the relief's, and a crater's floor where one
    /// can reach those directions.
    fn ground_bounds(&self, lo: Vec3, hi: Vec3, r_min: f32, r_max: f32) -> (f32, f32) {
        let s = &self.shape;
        let corners: [Vec3; 8] = std::array::from_fn(|k| {
            Vec3::new(
                if k & 1 == 0 { lo.x } else { hi.x },
                if k & 2 == 0 { lo.y } else { hi.y },
                if k & 4 == 0 { lo.z } else { hi.z },
            )
        });
        let (mut g_lo, g_hi) = match &s.ground {
            Some(relief) => relief.height_bounds(&corners),
            None => self.bump_bounds(lo, hi, r_min, r_max),
        };
        if !s.craters.is_empty() {
            let mid = (lo + hi) * 0.5;
            let (len, half) = (mid.length(), (hi - lo).length() * 0.5);
            let spread = if len > half { (half / len).asin() } else { std::f32::consts::PI };
            for (c, cr) in &s.craters {
                let cl = c.length().max(1e-3);
                let cone = (cr / cl).min(1.0).asin();
                if len <= 1e-3 || mid.angle_between(*c) <= spread + cone {
                    g_lo = g_lo.min((cl - cr).max(0.0) - s.radius);
                }
            }
        }
        (g_lo, g_hi)
    }

    /// The ground's height above the radius in direction `d` (a unit
    /// vector): the relief, and a crater's floor where one has been carved.
    /// Overhangs and caves are not part of it.
    pub(crate) fn ground_height(&self, d: Vec3) -> f32 {
        let s = &self.shape;
        self.cratered(d, s.radius + s.bump(d * s.radius, &mut FbmCache::default())) - s.radius
    }

    /// What each relief layer adds to the ground's height in `p`'s
    /// direction ([`crate::ChunkField::relief_layers`]).
    pub(crate) fn relief_layers(&self, p: Vec3) -> crate::relief::ReliefLayers {
        let s = &self.shape;
        let r = p.length();
        let d = if r > 1e-3 { p / r } else { Vec3::X };
        let bump = s.bump(d * s.radius, &mut FbmCache::default());
        let mut out = match &s.ground {
            Some(relief) => relief.layers(&self.spec, d),
            None => crate::relief::ReliefLayers { height: bump, base: bump, ..Default::default() },
        };
        let t = s.radius + bump;
        let floor = self.cratered(d, t);
        out.height = floor - s.radius;
        if floor != t {
            out.craters = out.height - bump;
        }
        // The overhangs' push where the ground stands, as a height: more
        // distance there is more air, so lower ground.
        let at = d * floor;
        out.overhangs = s.overhang(at, s.bare_ground(at, bump)).map_or(0.0, |lean| -lean);
        // The shelves over the ground there, as one: the highest top and the
        // lowest underside of those its direction is inside.
        for i in 0..self.shelves.len() {
            if let Some((top, bottom, lateral)) = self.shelf_span(i, d, out.height)
                && lateral <= 0.0
            {
                out.shelf = Some(match out.shelf {
                    Some([t, b]) => [t.max(top), b.min(bottom)],
                    None => [top, bottom],
                });
            }
        }
        out
    }

    /// The ground at `t` from the centre in direction `d`, a crater's floor
    /// where one has been carved.
    fn cratered(&self, d: Vec3, mut t: f32) -> f32 {
        let s = &self.shape;
        // A crater is a ball taken out of the ground: where the surface falls
        // inside one, the ground is the ball's floor along this direction.
        for (c, cr) in &s.craters {
            let b = d.dot(*c);
            let disc = b * b - c.length_squared() + cr * cr;
            if disc > 0.0 {
                let (near, far) = (b - disc.sqrt(), b + disc.sqrt());
                if t > near && t <= far {
                    t = near.max(0.0);
                }
            }
        }
        t
    }

    /// How far from the centre the ground can reach: the radius, the highest
    /// the relief layers raise it, and what overhangs can push out, with a
    /// little to spare. The cube a fill walks.
    pub(crate) fn extent(&self) -> f32 {
        let s = &self.shape;
        let body = s.small.as_ref().map_or(s.radius, |sm| sm.outer);
        body + s.height_range().1.max(s.relief.abs()).max(self.shelf_top()) + s.overhang_reach() + 2.0
    }

    /// The colour a voxel at `p` is painted, the ground there raised `bump`.
    ///
    /// Its depth is how far it is under the ground as the overhangs leave it,
    /// not under the ground's height in its direction: an overhang lifts the
    /// surface up to its strength off that height, and the subsoil and strata
    /// counted from the height came up through undug ground in blotches, with
    /// crystal pockets on the spires.
    fn paint(&self, p: Vec3, bump: f32, k: &mut Caches) -> [u8; 4] {
        let (spec, noise) = (&self.spec, &self.shape.noise);
        let (radius, relief, cave_depth, core_r) =
            (self.shape.radius, self.shape.relief, self.shape.cave_depth, self.shape.core_r);
        let r = p.length();
        let dir = if r > 1e-3 { p / r } else { Vec3::X };
        let alt = (r - radius) / relief.max(1.0);
        let depth = if spec.has(DEPTH_UNDER_OVERHANGS) || self.shape.small.is_some() {
            -self.shape.ground_with(p, bump)
        } else {
            (radius + bump) - r
        };
        let vary = noise.fbm_cached(p * 0.05 + Vec3::splat(83.0), 2, &mut k.vary);
        let patch = noise.fbm_cached(dir * 9.0 + Vec3::splat(37.0), 3, &mut k.patch);

        // Molten core zone (usually a glow slot): a deep dig reads hot
        // before the core itself appears.
        if spec.core_paint.slot != 0 && cave_depth > 0.0 && r < core_r + core_r.min(10.0) {
            return rgba(tint(spec.core_paint.color, vary), spec.core_paint.slot);
        }
        // Sparse glowing pockets — the reason to dig.
        if let Some(pk) = &spec.pockets {
            let pocket = noise.fbm_cached(p * 0.05 + Vec3::splat(17.3), 3, &mut k.pocket);
            if depth > pk.min_depth && pocket > pk.threshold {
                return rgba(tint(pk.paint.color, vary), pk.paint.slot);
            }
        }
        // Vein seams: a thin band of the seam field — filaments through
        // the rock, not glowing walls.
        if let Some(sm) = &spec.seam
            && depth > sm.min_depth
            && (noise.fbm_cached(p * 0.035 + Vec3::splat(5.9), 3, &mut k.seam) - sm.center).abs() < sm.width
        {
            return rgba(tint(sm.paint.color, vary), sm.paint.slot);
        }
        // Depth layers: deep cave walls → strata → subsoil. A world with no
        // cave zone has no deep cave rock: at a zone of zero, everything a
        // hair under the ground was deep rock, and no subsoil or strata showed.
        if (cave_depth > 0.0 || !spec.has(DEEP_ROCK_NEEDS_CAVES)) && depth > cave_depth * 0.5 {
            return rgba(tint(spec.deep.color, vary), spec.deep.slot);
        }
        if depth > spec.strata_depth {
            return rgba(tint(spec.strata.color, vary), spec.strata.slot);
        }
        if depth > spec.subsoil_depth {
            return rgba(tint(spec.subsoil.color, vary), spec.subsoil.slot);
        }
        // Biome rules, for the ground that is not a deeper layer.
        if !spec.biomes.is_empty()
            && let Some(relief) = &self.shape.ground
        {
            let lat = dir.y.abs().clamp(0.0, 1.0).asin().to_degrees();
            let within = |range: Option<[f32; 2]>, v: f32| range.is_none_or(|[lo, hi]| v >= lo && v <= hi);
            let mut slope = None;
            let mut moisture = None;
            for b in &spec.biomes {
                if !within(b.latitude, lat) || !within(b.altitude, bump) {
                    continue;
                }
                if b.slope.is_some() && !within(b.slope, *slope.get_or_insert_with(|| relief.slope_degrees(dir, radius))) {
                    continue;
                }
                if b.moisture.is_some()
                    && !within(
                        b.moisture,
                        *moisture.get_or_insert_with(|| noise.fbm(dir * spec.moisture_scale + Vec3::splat(913.0), 3)),
                    )
                {
                    continue;
                }
                if b.near_river.is_some_and(|m| relief.river_distance(dir) > m) {
                    continue;
                }
                return rgba(tint(b.paint.color, vary), b.paint.slot);
            }
        }
        // Crater floors wear dust.
        for (c, cr) in &self.shape.craters {
            if (p - *c).length() < cr + 1.6 {
                return rgba(tint(spec.crater_dust.color, vary), spec.crater_dust.slot);
            }
        }
        // Polar caps + frost patches.
        if let Some((lat, ice)) = &spec.ice_caps
            && (dir.y.abs() > *lat || patch < -0.42)
        {
            return rgba(tint(ice.color, vary), ice.slot);
        }
        // Surface biomes.
        if patch + alt * spec.patch_bias > spec.patch_thr {
            rgba(tint(spec.surface_a.color, vary), spec.surface_a.slot)
        } else {
            rgba(tint(spec.surface_b.color, vary), spec.surface_b.slot)
        }
    }

    /// Bounds on the ground's raise, [`PlanetShape::bump`], over a box.
    ///
    /// The directions a box covers lie in the box of each `p / |p|` component's
    /// extremes, which `fbm_bounds` can bound the relief noise over.
    fn bump_bounds(&self, lo: Vec3, hi: Vec3, r_min: f32, r_max: f32) -> (f32, f32) {
        let s = &self.shape;
        if r_min <= 1e-3 {
            return (-s.relief, s.relief);
        }
        let axis = |l: f32, h: f32| {
            let (a, b) = if l >= 0.0 {
                (l / r_max, h / r_min)
            } else if h <= 0.0 {
                (l / r_min, h / r_max)
            } else {
                (l / r_min, h / r_min)
            };
            (a.max(-1.0), b.min(1.0))
        };
        let (x, y, z) = (axis(lo.x, hi.x), axis(lo.y, hi.y), axis(lo.z, hi.z));
        let dl = Vec3::new(x.0, y.0, z.0) * s.bump_freq;
        let dh = Vec3::new(x.1, y.1, z.1) * s.bump_freq;
        let (bl, bh) = s.noise.fbm_bounds(dl.min(dh), dl.max(dh), 5);
        let (a, b) = (bl.max(-1.0) * s.relief, bh.min(1.0) * s.relief);
        (a.min(b), a.max(b))
    }

    /// A lower bound on the cave field, the `cave` term of [`PlanetShape::d`],
    /// over a box whose ground (`body`) is at least `body_lo` everywhere.
    fn cave_lower_bound(&self, lo: Vec3, hi: Vec3, body_lo: f32) -> f32 {
        let s = &self.shape;
        let n = &s.noise;
        let span = |f: f32, off: f32, oct: u32| {
            n.fbm_bounds(lo * f + Vec3::splat(off), hi * f + Vec3::splat(off), oct)
        };
        // The nearest an interval comes to zero.
        let near0 = |(l, h): (f32, f32)| if l > 0.0 { l } else if h < 0.0 { -h } else { 0.0 };
        let (a, b) = (span(0.018, 0.0, 3), span(0.018, 51.7, 3));
        // Galleries widen with depth, so the widest `w` in the box is at its
        // deepest, `body_lo`.
        let w = 0.1 + (-body_lo * 0.0006).clamp(0.0, 0.07);
        let tunnel = (near0(a).hypot(near0(b)) - w) * 34.0;
        let (c1, c2) = (span(0.008, 113.0, 2), span(0.008, 7.9, 2));
        let chamber = (near0(c1).hypot(near0(c2)) - 0.14) * 70.0;
        // The ceiling only raises the cave (smax ≥ max), smin(a, b, k) ≥
        // min(a, b) − k/4, and the wall detail is at least −1.2.
        tunnel.min(chamber) - 1.0 - 1.2
    }
}

impl crate::VoxelSource for Planet {
    /// Open air: the box is above the highest ground its directions can have
    /// (craters only lower ground). Deep solid: below the lowest ground less
    /// the cave zone, or inside the cave zone where neither the tunnels nor
    /// the chambers can reach. Anything else is evaluated.
    fn classify(&self, lo: Vec3, hi: Vec3, band: f32) -> crate::BlockClass {
        use crate::BlockClass;
        let ground = self.classify_ground(lo, hi, band);
        if self.shelves.is_empty() || ground == BlockClass::Solid {
            return ground;
        }
        // A shelf is ground joined to it: solid where either is, air only
        // where both are.
        match self.shelf_class(lo, hi, band) {
            ShelfClass::Clear => ground,
            ShelfClass::Solid => BlockClass::Solid,
            ShelfClass::Maybe => BlockClass::Mixed,
        }
    }

    type Scratch = Caches;

    fn sample(&self, p: Vec3, band: f32, k: &mut Caches) -> Option<(f32, [u8; 4])> {
        let bump = self.shape.bump(p, &mut k.bump);
        let body = self.shape.body_with(p, bump);
        let shelf = self.shelf_here(p, bump);
        // Nearer the shelf's surface than the ground's: the shelf's, and the
        // caves, which keep under the ground, cannot change it.
        if let Some((sd, i)) = shelf
            && sd < band
            && sd < body
        {
            return Some((sd, self.shelf_paint(&self.shelves[i], p, k)));
        }
        if body >= band {
            return None; // caves only ever open air: `d ≥ body`
        }
        let mut d = self.shape.d_with(p, body, k);
        if let Some((sd, _)) = shelf {
            d = d.min(sd);
        }
        (d < band).then(|| (d, self.paint(p, bump, k)))
    }

    fn solid_color(&self, p: Vec3, k: &mut Caches) -> [u8; 4] {
        let bump = self.shape.bump(p, &mut k.bump);
        if let Some((sd, i)) = self.shelf_here(p, bump)
            && sd < self.shape.body_with(p, bump)
        {
            return self.shelf_paint(&self.shelves[i], p, k);
        }
        self.paint(p, bump, k)
    }

    /// A chunk wholly below the crust gate holds no outer surface, so all
    /// that is in it is caves and the rock between them: nothing anyone sees
    /// from outside. Only those the classifier cannot already settle.
    fn relief_layers(&self, p: Vec3) -> Option<crate::relief::ReliefLayers> {
        Some(Planet::relief_layers(self, p))
    }

    fn defer(&self, lo: Vec3, hi: Vec3, band: f32) -> bool {
        self.defer_ground(lo, hi, band)
    }
}

impl Planet {
    /// [`crate::VoxelSource::classify`] for the ground alone, shelves aside.
    fn classify_ground(&self, lo: Vec3, hi: Vec3, band: f32) -> crate::BlockClass {
        use crate::BlockClass;
        let s = &self.shape;
        let margin = s.voxel;
        // A small body: from the distance at the box's middle, which moves
        // no faster than twice the distance moved (the lumps and the blends
        // bend it), and the surface detail either way.
        if let Some(sm) = &s.small {
            let mid = (lo + hi) * 0.5;
            let slack = (hi - lo).length() + s.height_range().1.max(s.relief.abs()) + s.overhang_reach();
            let d = sm.d(mid, &s.noise);
            return if d - slack >= band + margin {
                BlockClass::Air
            } else if d + slack <= -(band + margin) {
                BlockClass::Solid
            } else {
                BlockClass::Mixed
            };
        }
        let near = Vec3::ZERO.clamp(lo, hi);
        let far = lo.abs().max(hi.abs());
        let (r_min, r_max) = (near.length(), far.length());
        // Overhangs move the ground either way by up to their strength.
        let lean = s.overhang_reach();
        if r_min - (s.radius + s.height_range().1) - lean >= band + margin {
            return BlockClass::Air;
        }
        let corners: [Vec3; 8] = std::array::from_fn(|k| {
            Vec3::new(
                if k & 1 == 0 { lo.x } else { hi.x },
                if k & 2 == 0 { lo.y } else { hi.y },
                if k & 4 == 0 { lo.z } else { hi.z },
            )
        });
        // A distance bounded by slope ([`DISTANCE_BOUNDED_BY_SLOPE`]) is no
        // more than the gap to the highest or lowest ground within the band
        // of each point: bound the box by the ground that far round it.
        let (bump_lo, bump_hi) = match &s.ground {
            Some(relief) if s.slope_bounded => {
                let (_, lo, hi) = relief.near(&corners, band + margin + s.voxel);
                (lo, hi)
            }
            Some(relief) => relief.height_bounds(&corners),
            None => self.bump_bounds(lo, hi, r_min, r_max),
        };
        if r_min - (s.radius + bump_hi) - lean >= band + margin {
            return BlockClass::Air;
        }
        // The highest the ground can be in the box: the plain body, or a
        // crater's dent, which raises it (a crater is air).
        let mut body_hi = r_max - (s.radius + bump_lo) + lean;
        for (c, cr) in &s.craters {
            let q = c.clamp(lo, hi);
            body_hi = body_hi.max(cr - (*c - q).length());
        }
        if s.cave_depth <= 0.0 {
            return if body_hi <= -(band + margin) { BlockClass::Solid } else { BlockClass::Mixed };
        }
        // Below the cave zone: the depth gate alone keeps it solid.
        if body_hi <= -(s.cave_depth + band + margin) {
            return BlockClass::Solid;
        }
        // In the cave zone, under the crust: solid if no cave reaches the box.
        let body_lo = r_min - (s.radius + bump_hi) - lean;
        if body_hi <= -(band + margin) && self.cave_lower_bound(lo, hi, body_lo) >= band + margin {
            return BlockClass::Solid;
        }
        BlockClass::Mixed
    }

    /// [`crate::VoxelSource::defer`]: a block deep in the cave zone, which
    /// no shelf reaches (a shelf stands on the ground).
    fn defer_ground(&self, lo: Vec3, hi: Vec3, band: f32) -> bool {
        let s = &self.shape;
        if s.cave_depth <= 0.0 {
            return false;
        }
        let far = lo.abs().max(hi.abs());
        let corners: [Vec3; 8] = std::array::from_fn(|k| {
            Vec3::new(
                if k & 1 == 0 { lo.x } else { hi.x },
                if k & 2 == 0 { lo.y } else { hi.y },
                if k & 4 == 0 { lo.z } else { hi.z },
            )
        });
        let near = Vec3::ZERO.clamp(lo, hi);
        let bump_lo = match &s.ground {
            Some(relief) => relief.height_bounds(&corners).0,
            None => self.bump_bounds(lo, hi, near.length(), far.length()).0,
        };
        let mut body_hi = far.length() - (s.radius + bump_lo) + s.overhang_reach();
        for (c, cr) in &s.craters {
            body_hi = body_hi.max(cr - (*c - c.clamp(lo, hi)).length());
        }
        body_hi <= -(3.0 * s.voxel + band + s.voxel) && crate::VoxelSource::classify(self, lo, hi, band) == crate::BlockClass::Mixed
    }
}

/// How far outside a shelf's latitude band direction `d` is, in radians
/// along the ground: past the edge its thickness tapers over, so negative
/// wherever [`latitude_weight`] leaves any of it. Minus infinity for a shelf
/// with no band.
fn shelf_lateral(l: &Shelf, d: Vec3) -> f32 {
    let Some([a, b]) = l.latitude else { return f32::NEG_INFINITY };
    let (lo, hi) = (a.min(b), a.max(b));
    let y = d.y.clamp(-1.0, 1.0);
    let lat = if lo < 0.0 { y.asin() } else { y.abs().asin() }.to_degrees();
    let e = l.latitude_edge.max(1e-3);
    ((lo - e) - lat).max(lat - (hi + e)).to_radians()
}

/// How much of a layer limited to `band` (degrees, see [`Mountains::latitude`])
/// stands in direction `d`, fading over `edge` degrees past the band; the
/// latitude is measured from the equator round the spin axis, +Y, the axis the
/// biomes' latitude is measured on.
pub(crate) fn latitude_weight(band: Option<[f32; 2]>, edge: f32, d: Vec3) -> f32 {
    let Some([a, b]) = band else { return 1.0 };
    let (lo, hi) = (a.min(b), a.max(b));
    let y = d.y.clamp(-1.0, 1.0);
    let lat = if lo < 0.0 { y.asin() } else { y.abs().asin() }.to_degrees();
    let e = edge.max(1e-3);
    let ramp = |x: f32| {
        let t = x.clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    ramp((lat - (lo - e)) / e) * (1.0 - ramp((lat - hi) / e))
}

#[cfg(test)]
mod tests {
    /// **Overhangs do not bring the subsoil up through undug ground.** The
    /// paint's depth was counted from the ground's height in a voxel's
    /// direction, while overhangs move the surface up to their strength off
    /// that height: with subsoil two voxels down and overhangs of 6, 3% of this
    /// world's undug ground showed a deeper layer. Read half a voxel under the
    /// surface down 600 directions.
    #[test]
    fn overhangs_do_not_bring_the_subsoil_up_through_undug_ground() {
        let spec = PlanetFill {
            seed: 77,
            radius: 120.0,
            voxel: 1.5,
            relief: 8.0,
            cave_depth: 30.0,
            subsoil_depth: 3.0,
            subsoil: LayerPaint { slot: 9, color: [0.5, 0.5, 0.5] },
            overhangs: Some(Overhangs { depth: 10.0, scale: 0.08, strength: 6.0 }),
            ..PlanetFill::default()
        };
        let field = generate_planet(&spec);
        let golden = std::f32::consts::PI * (3.0 - 5f32.sqrt());
        let (mut seen, mut subsoil) = (0, 0);
        for i in 0..600 {
            let y = 1.0 - 2.0 * (i as f32 + 0.5) / 600.0;
            let r = (1.0 - y * y).sqrt();
            let d = Vec3::new(r * (golden * i as f32).cos(), y, r * (golden * i as f32).sin());
            let Some(hit) = field.raycast(d * 200.0, -d, 200.0) else { continue };
            let n = field.grad(hit).normalize_or_zero();
            seen += 1;
            // Anything but the two surface slots is a deeper layer showing.
            subsoil += usize::from(!matches!(field.slot_at(hit - n * 0.5 * spec.voxel), Some(1 | 2)));
        }
        assert!(seen > 500, "only {seen} rays found the ground");
        assert!(subsoil * 100 <= seen, "{subsoil} of {seen} points of undug ground show a deeper layer");
    }

    /// **A lake's ground is the ground the planet is generated with.** The
    /// height `lakes_of` reads in a direction is where a ray from outside the
    /// generated field meets its surface, craters included, to within a voxel.
    #[test]
    fn the_ground_a_lake_reads_is_the_generated_ground() {
        let spec = PlanetFill { seed: 3, radius: 120.0, voxel: 1.5, relief: 8.0, cave_depth: 0.0, craters: 6, crater_min: 0.35, crater_max: 0.45, ..PlanetFill::default() };
        let planet = Planet::new(&spec);
        let field = generate_planet(&spec);
        let mut rng = Rng::new(17);
        let mut in_crater = 0;
        for _ in 0..200 {
            let d = Vec3::new(rng.range(-1.0, 1.0) as f32, rng.range(-1.0, 1.0) as f32, rng.range(-1.0, 1.0) as f32).normalize_or_zero();
            if d == Vec3::ZERO {
                continue;
            }
            let Some(hit) = field.raycast(d * 200.0, -d, 200.0) else { continue };
            let h = planet.ground_height(d);
            let base = planet.shape.bump(d * spec.radius, &mut FbmCache::default());
            in_crater += usize::from(h < base - 1.0);
            assert!((hit.length() - (spec.radius + h)).abs() < 1.5, "{d}: ground at {} but the field's surface at {}", spec.radius + h, hit.length());
        }
        assert!(in_crater > 5, "no ray went into a crater: {in_crater}");
    }

    /// **A crater holds a lake.** Of two craters on a smooth planet with no
    /// sea, the deeper is where the planet drains to; the other comes back as
    /// a lake in it, standing between its floor and the ground round it.
    #[test]
    fn a_crater_comes_back_as_a_lake() {
        let spec = PlanetFill { seed: 8, radius: 150.0, voxel: 1.5, relief: 1.0, cave_depth: 0.0, craters: 2, crater_min: 0.15, crater_max: 0.3, ..PlanetFill::default() };
        let planet = Planet::new(&spec);
        let floor = |c: Vec3| planet.ground_height(c.normalize());
        let (a, b) = (planet.shape.craters[0].0, planet.shape.craters[1].0);
        let c = if floor(a) > floor(b) { a } else { b };
        let c = c.normalize();
        let lakes = lakes_of(&spec, 3.0, 0.5, -1000.0);
        let lake = lakes
            .iter()
            .min_by(|a, b| a.centre.angle_between(c).total_cmp(&b.centre.angle_between(c)))
            .expect("the planet holds no lake");
        assert!(lake.centre.angle_between(c.normalize()) < 0.1, "no lake is in the crater: {lakes:?}");
        let floor = floor(c);
        assert!(lake.level > floor + 1.0 && lake.level < 1.5, "level {} over a floor at {floor}", lake.level);
        assert!(lake.depth > 1.0 && lake.area > 100.0, "{lake:?}");
    }

    use super::*;

    /// The fill the generator replaced: every voxel of the cube, one thread.
    fn fill_every_voxel(spec: &PlanetFill) -> ChunkField {
        let planet = Planet::new(spec);
        let mut field = ChunkField::new(spec.voxel.clamp(0.25, 16.0));
        let ext = planet.extent();
        // The shelves joined to the ground by hand, as the classifier must
        // agree with: the nearer surface's paint.
        let bump = |p: Vec3| planet.shape.bump(p, &mut FbmCache::default());
        let shelf_in = |p: Vec3| planet.shelf_here(p, bump(p)).filter(|&(sd, _)| sd < planet.shape.body(p));
        field.fill_with_rgba(
            Vec3::splat(-ext),
            Vec3::splat(ext),
            |p| planet.shelf_here(p, bump(p)).map_or(planet.shape.d(p), |(sd, _)| planet.shape.d(p).min(sd)),
            |p| match shelf_in(p) {
                Some((_, i)) => planet.shelf_paint(&planet.shelves[i], p, &mut Caches::default()),
                None => planet.paint(p, bump(p), &mut Caches::default()),
            },
        );
        field
    }

    /// **A small moon keeps caves you can stand in.** The joins that round a
    /// cave into the crust gate above it and the depth gate below are a few
    /// metres wide; on a moon whose cave zone is under ten metres deep they met
    /// in the middle, and the roomiest point of any cave was 1.46 m from a wall.
    /// Sampled straight down 2,000 directions, some cave keeps 2 m of room.
    #[test]
    fn a_small_moon_keeps_caves_tall_enough_to_stand_in() {
        let radius = 38.7;
        let spec = PlanetFill {
            seed: 5150,
            radius,
            voxel: 1.5,
            relief: radius * 0.065,
            cave_depth: 9.7,
            core_r: 5.0,
            ..PlanetFill::default()
        };
        let planet = Planet::new(&spec);
        let mut room = 0.0f32;
        let mut r = Rng::new(3);
        for _ in 0..2000 {
            let d = Vec3::new(r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32)
                .normalize_or_zero();
            if d == Vec3::ZERO {
                continue;
            }
            let top = radius + spec.relief;
            let mut t = 0.0f32;
            while t < spec.relief * 2.0 + spec.cave_depth + 3.0 {
                let p = d * (top - t);
                // Below the ground only: a cave, not the sky.
                if planet.shape.body(p) < 0.0 {
                    room = room.max(planet.shape.d(p));
                }
                t += 0.05;
            }
        }
        assert!(room >= 2.0, "the roomiest cave on the moon is {room:.2} m from a wall");
    }

    /// [`Planet`], counting the voxels it is asked to evaluate.
    struct Counting(Planet, std::sync::atomic::AtomicUsize);

    impl crate::VoxelSource for Counting {
        type Scratch = Caches;
        fn classify(&self, lo: Vec3, hi: Vec3, band: f32) -> crate::BlockClass {
            self.0.classify(lo, hi, band)
        }
        fn sample(&self, p: Vec3, band: f32, k: &mut Caches) -> Option<(f32, [u8; 4])> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.sample(p, band, k)
        }
        fn solid_color(&self, p: Vec3, k: &mut Caches) -> [u8; 4] {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.solid_color(p, k)
        }
    }

    /// **A planet costs its surface, not its volume.** With the same ground
    /// and caves, doubling the radius quadruples the shell they live in and
    /// multiplies the cube around it by eight; the voxels evaluated have to
    /// follow the shell. And what is kept follows what the chunks say: a
    /// stored chunk costs well under the 256 KB a flat one did.
    #[test]
    fn a_planet_costs_its_shell_not_its_cube() {
        let run = |radius: f32| {
            let spec = PlanetFill { seed: 77, radius, voxel: 1.0, relief: 5.0, cave_depth: 12.0, core_r: 4.0, craters: 3, ..PlanetFill::default() };
            let src = Counting(Planet::new(&spec), Default::default());
            let ext = spec.radius + spec.relief + 2.0;
            let field = ChunkField::generate(spec.voxel, Vec3::splat(-ext), Vec3::splat(ext), &src);
            let cube = (2.0 * (ext + field.band() + 1.0)).powi(3) as usize;
            (src.1.into_inner(), cube, field)
        };
        let (small, small_cube, _) = run(60.0);
        let (big, big_cube, field) = run(120.0);
        let growth = big as f32 / small as f32;
        // A shell of fixed thickness grows a little faster than r² at these
        // sizes (its volume here grows ×4.3), and the cube grows ×8.
        assert!(growth < 5.5, "doubling the radius multiplied the evaluated voxels by {growth:.2}; the shell grows by ~4.3, the cube by 8");
        assert!(big * 2 < big_cube, "{big} of the cube's {big_cube} voxels evaluated");
        assert!(small < small_cube, "{small} of {small_cube}");
        let per_chunk = field.memory_bytes() / field.data_chunks().max(1);
        // About 62 KB here; unfolded solid blocks alone put it near 96 KB.
        assert!(per_chunk < 80 * 1024, "{per_chunk} bytes a stored chunk; a flat one was 262144");
    }

    /// **A planet whose caves wait is the same planet once they are made.**
    /// Deferring leaves the buried cave zone as stand-in rock: from outside the
    /// planet reads as it does when filled whole, and realizing every pending
    /// chunk gives the same caves, to within the evening-out at chunk faces.
    /// A dig into it makes what it reaches before reading it, and a save
    /// keeps the chunks that are still to make.
    /// **A dig that makes deferred caves re-meshes every chunk drawn
    /// against them.** A chunk beside one not generated yet closes its
    /// caves against stand-in rock with a flat wall at their shared face;
    /// when a dig makes the next chunk, that wall is gone from the ground,
    /// and the chunk drawing it must be meshed again. Only the chunks a dig
    /// wrote and made were, and the wall stayed drawn with nothing to
    /// collide with. After each dig here no chunk with ground reads voxels
    /// newer than its mesh without being meshed again.
    #[test]
    fn a_dig_into_deferred_caves_remeshes_every_chunk_that_reads_it() {
        let spec = PlanetFill { seed: 13, radius: 150.0, voxel: 1.0, relief: 5.0, cave_depth: 70.0, core_r: 8.0, defer_caves: true, ..PlanetFill::default() };
        let mut f = generate_planet(&spec);
        f.track_writes(true);
        let (mut digs, mut realizing, mut before, mut after, mut queued, mut worst) = (0, 0, 0, 0, 0, 0);
        let dirs = [Vec3::Y, Vec3::X, Vec3::Z, Vec3::NEG_X, Vec3::new(1.0, 1.0, 0.0).normalize(), Vec3::new(0.0, 1.0, 1.0).normalize()];
        for depth in [12.0f32, 18.0, 25.0, 33.0, 40.0, 47.0] {
            for dir in dirs {
                let p = dir * (spec.radius - depth);
                let reach = Vec3::splat(2.0 + f.band() + f.voxel() * 9.0);
                let unmade = f.pending_in_box(p - reach, p + reach);
                let meshed = crate::mesh_clock();
                let touched = f.sculpt(crate::Brush::Lower, p, 2.0, 1.0, crate::BrushProfile::default());
                let still = f.pending_in_box(p - reach, p + reach);
                let made: Vec<[i32; 3]> = unmade.into_iter().filter(|c| !still.contains(c)).collect();
                let writes = f.take_fresh_writes();
                let remeshed = f.chunks_reading_writes(&writes, |n| f.has_data(n).then_some(1));
                let stale: Vec<[i32; 3]> = f.chunk_coords().into_iter().filter(|&c| f.mesh_inputs_stamp(c, 1) > meshed).collect();
                digs += 1;
                realizing += usize::from(!made.is_empty());
                let missed = stale.iter().filter(|c| !touched.contains(c) && !made.contains(c)).count();
                before += missed;
                worst = worst.max(missed);
                let left: Vec<_> = stale.iter().filter(|c| !remeshed.contains(c)).collect();
                after += left.len();
                queued += remeshed.len();
                assert!(left.is_empty(), "a dig {depth} m down toward {dir:?} left {left:?} drawn older than the ground (it made {made:?})");
            }
        }
        assert!(realizing >= 4, "the fixture: only {realizing} of the digs made deferred caves");
        eprintln!("{digs} digs ({realizing} making caves): {before} chunks (at worst {worst} a dig) left stale by the written and made chunks alone, {after} now; {queued} meshed again in all");
    }

    /// **A shaft dug bite by bite leaves no chunk dated newer than its mesh.**
    /// Each bite re-meshes the chunks [`ChunkField::take_fresh_writes`] says
    /// read it; at the end every chunk's mesh is at least as new as the
    /// stamps of the voxels it reads. A chunk keeps a few dozen write boxes,
    /// and a bite's box holds its corners too: had either dated a neighbour
    /// past what the record asked for, that neighbour would read stale for
    /// good with its mesh exactly what the ground draws, which is what a
    /// long shaft into a cave showed.
    #[test]
    fn a_long_shaft_leaves_no_mesh_older_than_its_stamps() {
        for off in [0.0f32, 31.0] {
            let spec = PlanetFill { seed: 13, radius: 150.0, voxel: 1.0, relief: 5.0, cave_depth: 70.0, core_r: 8.0, defer_caves: true, ..PlanetFill::default() };
            let mut f = generate_planet(&spec);
            f.track_writes(true);
            let start = crate::mesh_clock();
            // When each chunk was last meshed, and the field as it was then.
            let mut made_at: std::collections::HashMap<[i32; 3], (u64, usize)> = std::collections::HashMap::new();
            let mut then = vec![f.clone()];
            let dir = Vec3::new(0.3, 1.0, 0.2).normalize();
            let mut queued = 0;
            for k in 0..86 {
                let p = dir * (spec.radius + 2.0 - k as f32) + Vec3::X * off;
                f.sculpt(crate::Brush::Lower, p, 1.8, 1.0, crate::BrushProfile::default());
                let writes = f.take_fresh_writes();
                let again = f.chunks_reading_writes(&writes, |_| Some(1));
                queued += again.len();
                let t = crate::mesh_clock();
                then.push(f.clone());
                for c in again {
                    made_at.insert(c, (t, then.len() - 1));
                }
            }
            let mut stale = Vec::new();
            for c in f.chunk_coords() {
                let (t, at) = made_at.get(&c).copied().unwrap_or((start, 0));
                if f.mesh_inputs_stamp(c, 1) > t {
                    let (a, b) = (crate::mesh_chunk(&then[at], c, 1, false), crate::mesh_chunk(&f, c, 1, false));
                    stale.push((c, a.positions != b.positions || a.indices != b.indices));
                }
            }
            assert!(stale.is_empty(), "{} m off the axis: {stale:?} (chunk, whether its mesh really changed) read older than the ground with no remesh asked for", off);
            assert!(queued < 86 * 8, "{off} m off the axis: {queued} chunks meshed again for 86 bites");
        }
    }

    #[test]
    fn a_deferred_planet_is_the_whole_planet_once_its_caves_are_made() {
        let spec = PlanetFill { seed: 13, radius: 150.0, voxel: 1.0, relief: 5.0, cave_depth: 70.0, core_r: 8.0, ..PlanetFill::default() };
        let whole = generate_planet(&spec);
        let mut deferred = generate_planet(&PlanetFill { defer_caves: true, ..spec.clone() });
        let pending = deferred.pending_count();
        assert!(pending > 20, "only {pending} chunks deferred");
        assert!(deferred.data_chunks() * 10 < whole.data_chunks() * 8, "{} data chunks deferred against {} whole", deferred.data_chunks(), whole.data_chunks());
        // From outside, the same ground.
        let mut r = Rng::new(6);
        for _ in 0..500 {
            let d = Vec3::new(r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32).normalize_or_zero();
            let (a, b) = (whole.raycast(d * 200.0, -d, 100.0), deferred.raycast(d * 200.0, -d, 100.0));
            assert_eq!(a.is_some(), b.is_some());
            if let (Some(a), Some(b)) = (a, b) {
                assert!((a - b).length() < 1e-3, "the surface moved: {a:?} against {b:?}");
            }
        }
        // A save keeps what is still to make, and the spec makes it.
        let mut back = ChunkField::from_bytes(&deferred.to_bytes()).expect("the save loads");
        assert_eq!(back.pending_count(), pending);
        back.set_pending_source(pending_source_for(&PlanetFill { defer_caves: true, ..spec.clone() }).unwrap());
        // A dig inside the cave zone makes the chunks it reaches first.
        let deep = Vec3::new(0.0, spec.radius - 18.0, 0.0);
        let c = deep.to_array().map(|v| (v / spec.voxel).floor() as i32).map(|i| i.div_euclid(crate::CHUNK));
        let before = back.pending_count();
        back.sculpt(crate::Brush::Lower, deep, 2.0, 1.0, crate::BrushProfile::default());
        assert!(back.pending_count() < before, "the dig left its chunk {c:?} ungenerated");
        // Every chunk made, in two orders and through a dig: the same caves,
        // to the bit, whatever was made first; and close to the planet filled
        // whole, which evened all its chunks out together.
        let all: Vec<[i32; 3]> = deferred.all_chunk_coords();
        let mut other = generate_planet(&PlanetFill { defer_caves: true, ..spec.clone() });
        for c in all.iter().rev() {
            other.realize(&[*c]);
        }
        deferred.realize(&all);
        assert_eq!(deferred.pending_count(), 0);
        let (mut differ, mut sign, mut band) = (0usize, 0usize, 0usize);
        let (mut dw, mut cw, mut dd, mut cd, mut d2, mut c2) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut coords = whole.all_chunk_coords();
        coords.extend(deferred.all_chunk_coords());
        coords.sort_unstable();
        coords.dedup();
        for ch in coords {
            let lo = [ch[0] * crate::CHUNK, ch[1] * crate::CHUNK, ch[2] * crate::CHUNK];
            whole.gather(lo, crate::CHUNK as usize, &mut dw, &mut cw);
            deferred.gather(lo, crate::CHUNK as usize, &mut dd, &mut cd);
            other.gather(lo, crate::CHUNK as usize, &mut d2, &mut c2);
            assert!(dd == d2 && cd == c2, "chunk {ch:?} came out differently made in another order");
            for i in 0..dw.len() {
                band += usize::from(dw[i].abs() < whole.band());
                differ += usize::from((dw[i] - dd[i]).abs() > 0.05 * spec.voxel);
                sign += usize::from((dw[i] < 0.0) != (dd[i] < 0.0));
            }
        }
        assert!(sign * 1000 < band, "{sign} of {band} band voxels changed side against the planet filled whole");
        assert!(differ * 50 < band, "{differ} of {band} band voxels differ by more than a twentieth of a voxel");
    }

    /// A dug planet for the save tests: ten bites of a mining laser down into
    /// the cave zone and a flattened pad, with the recipe written on it.
    fn dug_planet(spec: &PlanetFill) -> ChunkField {
        let mut f = generate_planet(spec);
        f.set_spec(ron_like(spec));
        let top = Vec3::new(0.0, spec.radius + spec.relief * 2.0 + 10.0, 0.0);
        let ground = f.raycast(top, Vec3::NEG_Y, top.y).expect("the planet is there");
        for i in 0..10 {
            f.sculpt(crate::Brush::Lower, ground - Vec3::new(0.0, i as f32 * 1.6, i as f32 * 0.4), 2.4, 0.85, crate::BrushProfile::default());
        }
        let pad = (Vec3::new(1.0, 1.0, 0.3).normalize() * (spec.radius + 2.0)).normalize();
        let at = f.raycast(pad * (spec.radius * 1.5), -pad, spec.radius).expect("the pad's ground");
        f.flatten_to_plane(at, pad, 6.0, 1.0, crate::BrushProfile::default());
        f
    }

    /// The spec as a string a save can carry: anything the test can turn back
    /// into the same planet.
    fn ron_like(spec: &PlanetFill) -> String {
        format!("{}", spec.seed)
    }

    /// Every chunk of `a` and `b` reads the same, to the precision a save keeps.
    fn same_as_saved(a: &ChunkField, b: &ChunkField) -> Result<(), String> {
        let band = a.band();
        let q = |v: f32| ((v / band) * 127.0).round() as i32;
        let mut coords = a.all_chunk_coords();
        coords.extend(b.all_chunk_coords());
        coords.sort_unstable();
        coords.dedup();
        let (mut da, mut ca, mut db, mut cb) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for c in coords {
            let lo = [c[0] * crate::CHUNK, c[1] * crate::CHUNK, c[2] * crate::CHUNK];
            a.gather(lo, crate::CHUNK as usize, &mut da, &mut ca);
            b.gather(lo, crate::CHUNK as usize, &mut db, &mut cb);
            for i in 0..da.len() {
                if q(da[i]) != q(db[i]) {
                    return Err(format!("chunk {c:?} voxel {i}: {} against {}", da[i], db[i]));
                }
                if da[i] < band - 1e-6 && ca[i] != cb[i] {
                    return Err(format!("chunk {c:?} voxel {i}: colour {:?} against {:?}", ca[i], cb[i]));
                }
            }
        }
        Ok(())
    }

    /// **A generated planet saves what was done to it, not the whole field.**
    /// Every save of a dug 800 m planet wrote its 400 MB field, though all but
    /// a few chunks of it were what the generator makes. Now a save holds the
    /// edited chunks and the recipe; loading lays them over a fresh generation
    /// and gets back the same planet, the edits as the save kept them.
    #[test]
    fn a_dug_planet_saves_its_edits_and_comes_back_the_same() {
        let spec = PlanetFill { seed: 41, radius: 140.0, voxel: 1.5, relief: 6.0, cave_depth: 80.0, core_r: 5.0, defer_caves: true, ..PlanetFill::default() };
        let dug = dug_planet(&spec);
        assert!(dug.edited_count() > 0 && dug.edited_count() < 40, "{} chunks edited", dug.edited_count());
        let edits = dug.to_bytes();
        let mut whole = dug.clone();
        whole.clear_spec();
        let whole = whole.to_bytes();
        assert!(edits.len() * 5 < whole.len(), "the save is {} bytes against {} for the whole field", edits.len(), whole.len());

        let back = ChunkField::from_bytes(&edits).expect("the save loads");
        assert!(back.is_delta() && back.spec() == Some(ron_like(&spec).as_str()));
        let mut back = back.lay_over(generate_planet(&spec));
        same_as_saved(&dug, &back).unwrap();
        // The pit is still dug where it was, and the next save is edits again.
        assert_eq!(back.edited_count(), dug.edited_count());
        assert_eq!(back.to_bytes(), edits, "saving the loaded planet wrote something else");
        // The caves still to make are made the same as they would have been.
        let mut fresh = dug.clone();
        let deep = fresh.pending_in_box(Vec3::splat(-spec.radius), Vec3::splat(spec.radius));
        assert!(!deep.is_empty(), "no caves left to make: {} pending", fresh.pending_count());
        fresh.realize(&deep);
        back.realize(&deep);
        same_as_saved(&fresh, &back).unwrap();
    }

    /// **A save from before edits were tracked still loads, and becomes
    /// small.** It holds the whole field and no record of what was edited;
    /// compared with a fresh generation, the chunks that differ are the edits,
    /// and the field saves only those from then on.
    #[test]
    fn a_whole_field_save_still_loads_and_finds_its_edits() {
        let spec = PlanetFill { seed: 42, radius: 90.0, voxel: 1.5, relief: 6.0, cave_depth: 25.0, core_r: 5.0, defer_caves: true, ..PlanetFill::default() };
        let mut dug = dug_planet(&spec);
        let edited = dug.edited_count();
        dug.clear_spec();
        let old = dug.to_bytes();
        let mut back = ChunkField::from_bytes(&old).expect("an old save loads");
        assert!(!back.is_delta());
        back.set_spec(ron_like(&spec));
        back.adopt_generation(&generate_planet(&spec));
        same_as_saved(&dug, &back).unwrap();
        assert!(back.edited_count() <= edited, "{} chunks taken for edits, {edited} were edited", back.edited_count());
        assert!(back.edited_count() > 0, "the dig was lost");
        assert!(back.to_bytes().len() * 5 < old.len(), "it still saves whole: {} of {} bytes, {} chunks edited of {edited}", back.to_bytes().len(), old.len(), back.edited_count());
    }

    /// Every voxel of `a` and `b`, distance to the bit and colour, the same.
    fn identical(a: &ChunkField, b: &ChunkField, coords: &[[i32; 3]]) -> Result<(), String> {
        let (mut da, mut ca, mut db, mut cb) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for &c in coords {
            let lo = [c[0] * crate::CHUNK, c[1] * crate::CHUNK, c[2] * crate::CHUNK];
            a.gather(lo, crate::CHUNK as usize, &mut da, &mut ca);
            b.gather(lo, crate::CHUNK as usize, &mut db, &mut cb);
            for i in 0..da.len() {
                if da[i].to_bits() != db[i].to_bits() || (da[i] < a.band() && ca[i] != cb[i]) {
                    return Err(format!("chunk {c:?} voxel {i}: {} {:?} against {} {:?}", da[i], ca[i], db[i], cb[i]));
                }
            }
        }
        Ok(())
    }

    /// **A chunk put away comes back exactly as the fill made it.** A planet
    /// kilometres across keeps a coarse stand-in for the ground nobody is
    /// near, and makes the chunk again on approach; the generator's own
    /// isolated remaking, which deferred caves use, differs at a chunk's
    /// borders from the fill, which evened the whole field out at once. Every
    /// chunk of two worlds, one with its caves deferred and relief layers,
    /// put away together and made again, to the bit.
    #[test]
    fn a_chunk_put_away_comes_back_exactly_as_the_fill_made_it() {
        let worlds = [
            PlanetFill { seed: 21, radius: 70.0, voxel: 1.0, relief: 6.0, cave_depth: 16.0, core_r: 5.0, craters: 2, ..PlanetFill::default() },
            PlanetFill {
                seed: 22,
                radius: 110.0,
                voxel: 1.5,
                relief: 8.0,
                cave_depth: 40.0,
                core_r: 6.0,
                defer_caves: true,
                mountains: Some(Mountains { height: 14.0, scale: 3.0, sharpness: 2.0, coverage: 0.5, octaves: 4, ..Default::default() }),
                overhangs: Some(Overhangs { depth: 6.0, scale: 0.1, strength: 2.0 }),
                ..PlanetFill::default()
            },
        ];
        for spec in worlds {
            let mut f = generate_planet(&spec);
            f.set_spec("test".into());
            let original = f.clone();
            let coords = f.chunk_coords();
            let evicted = f.evict(&coords);
            assert_eq!(evicted.len(), coords.len(), "every data chunk is evictable");
            assert_eq!(f.evicted_count(), coords.len());
            assert!(f.memory_bytes() * 10 < original.memory_bytes(), "{} bytes put away to {}", original.memory_bytes(), f.memory_bytes());
            f.realize(&coords);
            assert_eq!(f.evicted_count(), 0);
            identical(&original, &f, &coords).unwrap();
        }
    }

    /// **A world made only near the player is the whole world once it is
    /// all made.** Resuming a kilometre-wide planet made every chunk before
    /// the player could stand on it. Made near one point, the rest stands in
    /// coarse, and every chunk made later is the one the whole fill makes, to
    /// the bit; the stand-ins cost a small part of the whole.
    #[test]
    fn a_world_made_near_the_player_is_the_whole_world_once_made() {
        let spec = PlanetFill {
            seed: 25,
            radius: 110.0,
            voxel: 1.5,
            relief: 8.0,
            cave_depth: 40.0,
            core_r: 6.0,
            defer_caves: true,
            mountains: Some(Mountains { height: 14.0, scale: 3.0, sharpness: 2.0, coverage: 0.5, octaves: 4, ..Default::default() }),
            ..PlanetFill::default()
        };
        let whole = generate_planet(&spec);
        let near = Vec3::new(0.0, spec.radius, 0.0);
        let mut lazy = generate_planet_near(&spec, near, 40.0);
        let stood_in = lazy.evicted_count();
        assert!(stood_in > lazy.chunk_coords().len() / 2, "only {stood_in} chunks stand in");
        assert!(lazy.memory_bytes() * 3 < whole.memory_bytes(), "{} bytes against {} whole", lazy.memory_bytes(), whole.memory_bytes());
        // The ground near the player is there already.
        let made: Vec<[i32; 3]> = lazy.chunk_coords().into_iter().filter(|c| !lazy.is_evicted(*c)).collect();
        identical(&whole, &lazy, &made).unwrap();
        // And the rest is the whole fill's, once made.
        let rest: Vec<[i32; 3]> = lazy.chunk_coords().into_iter().filter(|c| lazy.is_evicted(*c)).collect();
        lazy.realize(&rest);
        let mut all = whole.chunk_coords();
        all.extend(lazy.chunk_coords());
        all.sort_unstable();
        all.dedup();
        identical(&whole, &lazy, &all).unwrap();
    }

    /// **An edited chunk is never put away**: it is the player's, and nothing
    /// could make it again. Nor is a field with no recipe for its saves.
    #[test]
    fn an_edited_chunk_is_never_put_away() {
        let spec = PlanetFill { seed: 23, radius: 70.0, voxel: 1.0, relief: 6.0, cave_depth: 0.0, ..PlanetFill::default() };
        let mut f = generate_planet(&spec);
        let coords = f.chunk_coords();
        assert!(f.evict(&coords).is_empty(), "a field with no recipe put chunks away");
        f.set_spec("test".into());
        let top = f.raycast(Vec3::new(0.0, 100.0, 0.0), Vec3::NEG_Y, 100.0).unwrap();
        let dug = f.sculpt(crate::Brush::Lower, top, 3.0, 1.0, crate::BrushProfile::default());
        assert!(!dug.is_empty());
        let evicted: Vec<[i32; 3]> = f.evict(&coords).iter().map(|e| e.coord()).collect();
        for c in &dug {
            assert!(!evicted.contains(c), "edited chunk {c:?} was put away");
            assert!(!f.is_evicted(*c));
        }
        assert!(evicted.len() + dug.len() >= coords.len() - 2);
    }

    /// **Ground put away still says where it is open air.** A craft falling
    /// over ground no one is near is cleared of it by asking whether the box
    /// it sweeps is open air, and a stand-in always said it could not tell:
    /// a stage dropped over a big world swept the terrain every tick. A
    /// stand-in whose points are all open air says so now, and every one that
    /// does is open air in the world it stands in for.
    #[test]
    fn ground_put_away_still_says_where_it_is_open_air() {
        let spec = PlanetFill { seed: 25, radius: 90.0, voxel: 1.5, relief: 8.0, cave_depth: 0.0, ..PlanetFill::default() };
        let mut f = generate_planet(&spec);
        f.set_spec("test".into());
        let whole = f.clone();
        let coords = f.chunk_coords();
        assert!(!f.evict(&coords).is_empty());
        let side = crate::CHUNK as f32 * spec.voxel;
        let band = f.band();
        let (mut open, mut put_away) = (0, 0);
        // Boxes of a quarter of a chunk across, all through every chunk put
        // away: those over the ground are open air, those at it are not.
        let q = side / 4.0;
        for c in coords.iter().filter(|c| f.is_evicted(**c)) {
            for k in 0..64 {
                put_away += 1;
                let corner = Vec3::new(c[0] as f32, c[1] as f32, c[2] as f32) * side
                    + Vec3::new((k % 4) as f32, ((k / 4) % 4) as f32, (k / 16) as f32) * q;
                let (lo, hi) = (corner + Vec3::splat(0.1), corner + Vec3::splat(q - 0.1));
                if !f.open_air_in_box(lo, hi) {
                    continue;
                }
                open += 1;
                for j in 0..27 {
                    let t = Vec3::new((j % 3) as f32, ((j / 3) % 3) as f32, (j / 9) as f32) / 2.0;
                    let p = lo + (hi - lo) * t;
                    assert!(f.d(p) >= band - 1e-4, "a box in {c:?} said open air, but its stand-in reads {} at {p:?}", f.d(p));
                    assert!(whole.d(p) >= band - 1.5 * spec.voxel, "a box in {c:?} said open air, but the world reads {} at {p:?}", whole.d(p));
                }
            }
        }
        assert!(open > put_away / 8, "only {open} of {put_away} boxes over ground put away said they were open air");
    }

    /// **From afar, a world put away is the world.** A ray from orbit meets the
    /// stand-ins near the ground (a lattice point every four voxels, of
    /// distances that stop four voxels from the surface: within a voxel at the
    /// 95th percentile, under three at worst), and a write into one makes the
    /// chunk first, so the dig lands in the real ground.
    #[test]
    fn a_world_put_away_reads_as_itself_from_afar() {
        let spec = PlanetFill { seed: 24, radius: 90.0, voxel: 1.5, relief: 8.0, cave_depth: 20.0, ..PlanetFill::default() };
        let mut f = generate_planet(&spec);
        f.set_spec("test".into());
        let whole = f.clone();
        f.evict(&f.chunk_coords());
        let mut r = Rng::new(3);
        let mut off = Vec::new();
        let under = [spec.subsoil.slot, spec.strata.slot, spec.deep.slot];
        let (mut deep, mut rays) = (0, 0);
        for _ in 0..300 {
            let d = Vec3::new(r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32).normalize_or_zero();
            if d == Vec3::ZERO {
                continue;
            }
            let (a, b) = (whole.raycast(d * 200.0, -d, 200.0), f.raycast(d * 200.0, -d, 200.0));
            let (Some(a), Some(b)) = (a, b) else { panic!("a ray at {d:?} missed: {a:?} {b:?}") };
            off.push((a - b).length());
            rays += 1;
            deep += usize::from(!under.contains(&whole.color(a)[3]) && under.contains(&f.color(b)[3]));
        }
        // Its ground is painted as the ground is, not as the rock a few metres
        // under it, which the nearest point of a stand-in often was: 15% of
        // these rays read subsoil or strata. 2% do now.
        let wrong = deep as f32 / rays as f32;
        assert!(wrong < 0.03, "{:.0}% of the stand-ins' ground reads as the rock under it", wrong * 100.0);
        off.sort_by(f32::total_cmp);
        let (p95, worst) = (off[off.len() * 95 / 100], off[off.len() - 1]);
        assert!(p95 < spec.voxel && worst < 3.0 * spec.voxel, "the stand-ins' ground is {p95:.2} m off the real at the 95th percentile, {worst:.2} m at worst");
        let p = whole.raycast(Vec3::Y * 200.0, Vec3::NEG_Y, 200.0).unwrap();
        let mut real = whole.clone();
        let dug = real.sculpt(crate::Brush::Lower, p, 2.0, 1.0, crate::BrushProfile::default());
        f.sculpt(crate::Brush::Lower, p, 2.0, 1.0, crate::BrushProfile::default());
        identical(&real, &f, &dug).map_err(|e| format!("the dig landed on the stand-in, not the ground: {e}")).unwrap();
    }

    /// **Mountains taller than the base relief are generated whole.** The fill
    /// walked a cube sized by the base relief alone, so a range taller than it
    /// came out sliced flat at the cube's face.
    #[test]
    fn mountains_taller_than_the_relief_are_not_cut_off() {
        let spec = PlanetFill {
            seed: 8,
            radius: 60.0,
            voxel: 1.0,
            relief: 3.0,
            cave_depth: 0.0,
            mountains: Some(Mountains { height: 20.0, scale: 2.0, sharpness: 1.5, coverage: 0.7, octaves: 3, ..Default::default() }),
            ..PlanetFill::default()
        };
        let f = generate_planet(&spec);
        let planet = Planet::new(&spec);
        let (_, top) = planet.shape.height_range();
        assert!(top > spec.relief + 8.0, "the fixture's mountains are not tall: {top}");
        let mut highest = 0.0f32;
        let mut r = Rng::new(2);
        for _ in 0..4000 {
            let d = Vec3::new(r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32).normalize_or_zero();
            if let Some(hit) = f.raycast(d * (spec.radius + 60.0), -d, 120.0) {
                highest = highest.max(hit.length() - spec.radius);
            }
        }
        assert!(highest > spec.relief + 4.0, "the ground tops out at {highest:.1} m: the peaks were cut off");
        assert!(highest <= top + 1.0, "ground at {highest:.1} m, above the grid's highest {top:.1}");
    }

    /// **Relief layers cost a planet little more to fill.** The ground with
    /// mountains, warp, terraces, overhangs, ravines and rivers is read from a
    /// precomputed grid whose bounds keep the classifier skipping what it
    /// skips, so the voxels evaluated grow with the extra surface the layers
    /// make and no more: at most 30% over the same world without them.
    #[test]
    fn relief_layers_add_at_most_a_third_to_the_voxels_evaluated() {
        let plain = PlanetFill { seed: 21, radius: 90.0, voxel: 1.0, relief: 6.0, cave_depth: 16.0, core_r: 5.0, ..PlanetFill::default() };
        let layered = PlanetFill {
            mountains: Some(Mountains { height: 8.0, scale: 3.0, sharpness: 2.0, coverage: 0.4, octaves: 4, ..Default::default() }),
            warp: Some(Warp { strength: 0.15, scale: 2.5, ..Default::default() }),
            terrace: Some(Terrace { step: 3.0, sharpness: 0.8, ..Default::default() }),
            overhangs: Some(Overhangs { depth: 6.0, scale: 0.1, strength: 2.0 }),
            ravines: Some(Ravines { count: 3, depth: 8.0, width: 6.0, length: 150.0, meander: 1.0 }),
            rivers: Some(Rivers { count: 4, depth: 2.0, width: 4.0, sea_level: -2.0, meander: 0.5 }),
            ..plain.clone()
        };
        let count = |spec: &PlanetFill| {
            let src = Counting(Planet::new(spec), Default::default());
            let ext = src.0.extent();
            ChunkField::generate(spec.voxel, Vec3::splat(-ext), Vec3::splat(ext), &src);
            src.1.into_inner()
        };
        let (a, b) = (count(&plain), count(&layered));
        assert!((b as f64) < 1.3 * a as f64, "the layers took the voxels evaluated from {a} to {b}");
    }

    /// **Skipping blocks changes no voxel.** The generator evaluates only the
    /// blocks it cannot prove are open air or deep solid, on many threads; the
    /// field it builds must be the one the whole-cube fill builds, distance and
    /// colour, chunk for chunk — a block wrongly called solid is a wall in a
    /// cave, and one wrongly called air is a hole in the ground.
    #[test]
    fn generating_matches_filling_every_voxel() {
        let worlds = [
            // Caves, craters, pockets, seams and ice.
            PlanetFill {
                seed: 4242,
                radius: 70.0,
                voxel: 1.0,
                relief: 6.0,
                cave_depth: 26.0,
                core_r: 6.0,
                craters: 5,
                pockets: Some(GlowPockets { paint: LayerPaint { slot: 7, color: [1.0, 0.4, 0.2] }, threshold: 0.3, min_depth: 4.0 }),
                seam: Some(SeamSpec { paint: LayerPaint { slot: 6, color: [0.9, 0.9, 0.3] }, min_depth: 8.0, center: 0.3, width: 0.05 }),
                ice_caps: Some((0.8, LayerPaint { slot: 9, color: [0.9, 0.95, 1.0] })),
                ..PlanetFill::default()
            },
            // A solid body with tall relief and no caves.
            PlanetFill { seed: 9, radius: 48.0, voxel: 1.5, relief: 9.0, cave_depth: 0.0, craters: 0, ..PlanetFill::default() },
            // Every relief layer at once: mountains on warped ground, plateaus,
            // terraces, overhangs, ravines, rivers, and biome rules.
            PlanetFill {
                seed: 77,
                radius: 64.0,
                voxel: 1.0,
                relief: 4.0,
                cave_depth: 14.0,
                core_r: 4.0,
                craters: 2,
                mountains: Some(Mountains { height: 14.0, scale: 2.5, sharpness: 2.0, coverage: 0.6, octaves: 4, ..Default::default() }),
                warp: Some(Warp { strength: 0.15, scale: 2.0, ..Default::default() }),
                plateau: Some(Plateau { height: 10.0, smooth: 2.0, ..Default::default() }),
                terrace: Some(Terrace { step: 3.0, sharpness: 0.7, ..Default::default() }),
                overhangs: Some(Overhangs { depth: 6.0, scale: 0.12, strength: 2.5 }),
                ravines: Some(Ravines { count: 2, depth: 8.0, width: 6.0, length: 120.0, meander: 1.0 }),
                rivers: Some(Rivers { count: 3, depth: 2.0, width: 4.0, sea_level: -1.0, meander: 0.5 }),
                biomes: vec![
                    Biome { paint: LayerPaint { slot: 12, color: [1.0, 1.0, 1.0] }, altitude: Some([12.0, 100.0]), ..Biome::default() },
                    Biome { paint: LayerPaint { slot: 13, color: [0.5, 0.5, 0.5] }, slope: Some([35.0, 90.0]), ..Biome::default() },
                    Biome { paint: LayerPaint { slot: 14, color: [0.3, 0.6, 0.3] }, near_river: Some(6.0), ..Biome::default() },
                ],
                ..PlanetFill::default()
            },
            // Shelves: a rough floating one kept to the north with a tapered
            // edge, and a solid one over everything lower, on cratered,
            // cave-riddled ground.
            PlanetFill {
                seed: 31,
                radius: 56.0,
                voxel: 1.0,
                relief: 6.0,
                cave_depth: 12.0,
                core_r: 4.0,
                craters: 3,
                shelf: vec![
                    Shelf { level: -1.0, thickness: Some(3.0), latitude: Some([20.0, 90.0]), latitude_edge: 10.0, roughness: 0.5, scale: 9.0, ..Shelf::default() },
                    Shelf { level: -3.5, paint: LayerPaint { slot: 20, color: [0.9, 0.4, 0.1] }, ..Shelf::default() },
                ],
                ..PlanetFill::default()
            },
            // Shelves far over the ground, where the ground's classifier calls
            // every block air and the shelves' alone decides, and thick
            // enough for whole blocks inside them: a floating one in a
            // tilted band and a solid one over the north.
            PlanetFill {
                seed: 5,
                radius: 40.0,
                voxel: 1.0,
                relief: 4.0,
                cave_depth: 8.0,
                core_r: 3.0,
                craters: 2,
                shelf: vec![
                    Shelf { level: 30.0, thickness: Some(24.0), latitude: Some([-30.0, 60.0]), latitude_edge: 15.0, roughness: 0.15, scale: 6.0, ..Shelf::default() },
                    Shelf { level: 26.0, latitude: Some([45.0, 90.0]), latitude_edge: 8.0, ..Shelf::default() },
                ],
                ..PlanetFill::default()
            },
        ];
        for spec in &worlds {
            let (want, got) = (fill_every_voxel(spec), generate_planet(spec));
            let mut cw = want.all_chunk_coords();
            let mut cg = got.all_chunk_coords();
            cw.sort_unstable();
            cg.sort_unstable();
            assert_eq!(cw, cg, "the same chunks are stored");
            assert_eq!(want.data_chunks(), got.data_chunks());
            let (mut dw, mut colw, mut dg, mut colg) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for c in cw {
                let lo = [c[0] * crate::CHUNK, c[1] * crate::CHUNK, c[2] * crate::CHUNK];
                want.gather(lo, crate::CHUNK as usize, &mut dw, &mut colw);
                got.gather(lo, crate::CHUNK as usize, &mut dg, &mut colg);
                for i in 0..dw.len() {
                    assert!(dw[i] == dg[i] && colw[i] == colg[i], "chunk {c:?} voxel {i}: {} {:?} vs {} {:?}", dw[i], colw[i], dg[i], colg[i]);
                }
            }
        }
    }

    /// **A shelf is ground over the low ground, floating or resting.** Down
    /// 400 directions of a rolling world with a shelf 6 m thick at 1 m:
    /// where the ground is deeper than the shelf, the shelf is solid and the
    /// space under it open; where the ground comes up within it, it rests
    /// there with no gap; where the ground is above it, there is none. With
    /// no thickness it is solid down to the ground. `layersAt` names it.
    #[test]
    fn a_shelf_fills_the_low_ground_floating_or_resting() {
        let world = |thickness| PlanetFill {
            seed: 12,
            radius: 90.0,
            voxel: 1.0,
            relief: 30.0,
            cave_depth: 0.0,
            craters: 0,
            shelf: vec![Shelf { level: 1.0, thickness, ..Shelf::default() }],
            ..PlanetFill::default()
        };
        let (level, t) = (1.0f32, 6.0f32);
        for thickness in [Some(t), None] {
            let spec = world(thickness);
            let field = generate_planet(&spec);
            let planet = Planet::new(&spec);
            let at = |d: Vec3, h: f32| field.d(d * (spec.radius + h));
            let (mut open, mut resting, mut dry) = (0, 0, 0);
            for k in 0..400 {
                let d = fib_dir(k, 400);
                let g = planet.ground_height(d);
                let layers = planet.relief_layers(d * spec.radius);
                if g > level + 1.5 {
                    dry += 1;
                    assert_eq!(layers.shelf, None, "{d:?}: no shelf over high ground");
                    continue;
                }
                if g > level - 1.5 {
                    continue; // the shore
                }
                assert_eq!(layers.shelf.map(|s| s[0]), Some(level), "{d:?}: layersAt's top");
                assert!(at(d, level + 1.5) > 0.0, "{thickness:?} {d:?}: air over the shelf");
                assert!(at(d, level - 1.5) < 0.0, "{thickness:?} {d:?}: the shelf is solid under its top");
                match thickness {
                    Some(t) if g < level - t - 3.0 => {
                        open += 1;
                        assert!(at(d, level - t - 1.5) > 0.0, "{d:?}: open under the shelf (ground {g:.1})");
                        assert_eq!(layers.shelf.map(|s| s[1]), Some(level - t), "{d:?}: layersAt's underside");
                    }
                    // A gap too thin to read at a voxel.
                    Some(t) if g < level - t + 1.5 => {}
                    _ => {
                        resting += 1;
                        let mut h = level - 1.5;
                        while h > g + 1.5 {
                            assert!(at(d, h) < 0.0, "{thickness:?} {d:?}: a gap at {h:.1} over ground {g:.1}");
                            h -= 0.5;
                        }
                    }
                }
            }
            assert!(dry > 40 && resting > 8, "the fixture: dry {dry}, resting {resting}, open {open}");
            if thickness.is_some() {
                assert!(open > 20, "the fixture: {open} directions open under the shelf");
            }
            // From orbit, over the deepest ground: the shelf's top, in its
            // colour, is the surface; floating, a dig through it opens onto
            // the space under it.
            let d = (0..400).map(|k| fib_dir(k, 400)).min_by(|a, b| planet.ground_height(*a).total_cmp(&planet.ground_height(*b))).unwrap();
            let from = d * (spec.radius + 40.0);
            let hit = field.raycast(from, -d, 80.0).expect("a ray from orbit finds the ground");
            assert!((hit.length() - (spec.radius + level)).abs() < 0.6, "{thickness:?}: from orbit the surface is the shelf's top, not {:.2}", hit.length() - spec.radius);
            assert_eq!(field.color(hit)[3], 12, "{thickness:?}: from orbit the surface is the shelf's colour");
            if thickness.is_some() {
                let mut dug = field.clone();
                dug.sculpt(crate::Brush::Lower, d * (spec.radius + level - t * 0.5), t, 1.0, crate::BrushProfile::default());
                let hit = dug.raycast(from, -d, 80.0).expect("a ray through the hole finds the ground under it");
                assert!(
                    hit.length() < spec.radius + level - t - 1.0,
                    "a dig through the shelf did not reach the space under it: the ray stopped at {:.2}",
                    hit.length() - spec.radius
                );
            }
        }
    }

    /// **A shelf kept to a band is only there, tapering at its edge.** With
    /// `latitude = {60, 90}` the deep ground at the poles is roofed and the
    /// deep ground at the equator open; between, the shelf thins to the
    /// thinnest it can be and stops.
    #[test]
    fn a_shelf_kept_to_the_poles_leaves_the_rest_open() {
        let spec = PlanetFill {
            seed: 12,
            radius: 90.0,
            voxel: 1.0,
            relief: 30.0,
            cave_depth: 0.0,
            craters: 0,
            shelf: vec![Shelf { level: 1.0, thickness: Some(8.0), latitude: Some([60.0, 90.0]), latitude_edge: 6.0, ..Shelf::default() }],
            ..PlanetFill::default()
        };
        let field = generate_planet(&spec);
        let planet = Planet::new(&spec);
        let (mut polar, mut equatorial, mut edge) = (0, 0, 0);
        for k in 0..2000 {
            let d = fib_dir(k, 2000);
            if planet.ground_height(d) > -12.0 {
                continue;
            }
            let lat = d.y.abs().asin().to_degrees();
            let roofed = field.d(d * (spec.radius + 0.0)) < 0.0;
            let span = planet.relief_layers(d * spec.radius).shelf;
            if lat > 60.0 {
                polar += 1;
                assert!(roofed && span == Some([1.0, -7.0]), "{lat:.1}°: the pole is roofed whole ({span:?})");
            } else if lat < 53.5 {
                equatorial += 1;
                assert!(!roofed && span.is_none(), "{lat:.1}°: no shelf this far from the band ({span:?})");
            } else if lat > 54.5 && lat < 59.5 && let Some([top, bottom]) = span {
                edge += 1;
                assert!(top - bottom < 8.0 && top - bottom >= 3.0 - 1e-4, "{lat:.1}°: the edge tapers ({top} to {bottom})");
            }
        }
        assert!(polar > 5 && equatorial > 50 && edge > 0, "the fixture: polar {polar}, equatorial {equatorial}, edge {edge}");
    }

    /// A unit direction, the `k`th of `n` spread evenly over the sphere.
    fn fib_dir(k: usize, n: usize) -> Vec3 {
        let y = 1.0 - 2.0 * (k as f32 + 0.5) / n as f32;
        let a = k as f32 * 2.399_963;
        let r = (1.0 - y * y).sqrt();
        Vec3::new(r * a.cos(), y, r * a.sin())
    }

    /// The card's Bryolru-like world: radius 200, relief 13, caves to 0.35 r.
    fn bryolru() -> PlanetShape {
        let radius = 200.19;
        PlanetShape {
            noise: Noise::new(800921623),
            radius,
            relief: 13.11,
            cave_depth: radius * 0.35,
            core_r: radius * 0.07,
            bump_freq: 4.5,
            voxel: 1.5,
            craters: Vec::new(),
            ground: None,
            slope_bounded: false,
            overhangs: None,
            small: None,
        }
    }

    /// Wall points of the shape, cave walls and the outer ground apart: for
    /// each, how far the wall runs before it curves by a radian (its radius of
    /// curvature), and the sharpest normal change to a wall point 1.5 m away.
    fn wall_samples(shape: &PlanetShape, n: usize) -> [Vec<(f32, f32)>; 2] {
        let f = |p: Vec3| shape.d(p);
        let grad = |p: Vec3| {
            let h = 0.25;
            Vec3::new(
                f(p + Vec3::X * h) - f(p - Vec3::X * h),
                f(p + Vec3::Y * h) - f(p - Vec3::Y * h),
                f(p + Vec3::Z * h) - f(p - Vec3::Z * h),
            )
            .normalize_or_zero()
        };
        let mut seed = 7u64;
        let mut rnd = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f32) / (1u64 << 31) as f32
        };
        let mut out: [Vec<(f32, f32)>; 2] = [Vec::new(), Vec::new()];
        let mut tries = 0;
        while out[0].len() + out[1].len() < n && tries < n * 200 {
            tries += 1;
            // A random open point in the cave zone or just above the ground,
            // then the nearest wall along a random ray.
            let d = Vec3::new(rnd() * 2.0 - 1.0, rnd() * 2.0 - 1.0, rnd() * 2.0 - 1.0).normalize_or_zero();
            let r0 = shape.radius - shape.cave_depth + rnd() * (shape.cave_depth + shape.relief + 5.0);
            let p0 = d * r0;
            if d == Vec3::ZERO || f(p0) <= 0.2 {
                continue;
            }
            let rd = Vec3::new(rnd() * 2.0 - 1.0, rnd() * 2.0 - 1.0, rnd() * 2.0 - 1.0).normalize_or_zero();
            let mut t = 0.0;
            let mut hit = None;
            while t < 30.0 {
                let v = f(p0 + rd * t);
                if v < 0.0 {
                    hit = Some(t);
                    break;
                }
                t += (v * 0.3).max(0.05);
            }
            let Some(t) = hit else { continue };
            let p = p0 + rd * t;
            // Cave wall or open ground: is the ground what makes the wall here?
            let outer = shape.body(p) >= f(p) - 1e-3;
            let nrm = grad(p);
            let t1 = nrm.cross(Vec3::new(0.3, 0.8, 0.5)).normalize_or_zero();
            let t2 = nrm.cross(t1);
            let k1 = (grad(p + t1 * 0.75) - grad(p - t1 * 0.75)).length() / 1.5;
            let k2 = (grad(p + t2 * 0.75) - grad(p - t2 * 0.75)).length() / 1.5;
            let mut crease = 0.0f32;
            for step in [t1, t2, -t1, -t2] {
                let mut q = p + step * 1.5;
                for _ in 0..8 {
                    q -= grad(q) * f(q);
                }
                crease = crease.max(nrm.dot(grad(q)).clamp(-1.0, 1.0).acos().to_degrees());
            }
            out[outer as usize].push((1.0 / k1.max(k2).max(1e-4), crease));
        }
        out
    }

    /// **Cave walls are rock, not panels.** On the Bryolru-like spec, no more of
    /// the cave walls is flat over 20 m than twice the outer ground's share (it
    /// was 27% against 6%), and under 2% of them sit within 1.5 m of a crease
    /// sharper than 60°.
    #[test]
    fn cave_walls_curve_like_the_ground_and_have_no_creases() {
        let [caves, ground] = wall_samples(&bryolru(), 2500);
        assert!(caves.len() > 300 && ground.len() > 300, "too few samples: {} caves, {} ground", caves.len(), ground.len());
        let flat = |s: &[(f32, f32)]| s.iter().filter(|x| x.0 > 20.0).count() as f32 / s.len() as f32;
        let sharp = |s: &[(f32, f32)], deg: f32| s.iter().filter(|x| x.1 > deg).count() as f32 / s.len() as f32;
        let (fc, fg) = (flat(&caves), flat(&ground));
        let creased = sharp(&caves, 60.0);
        eprintln!(
            "caves {}: {:.1}% flat over 20 m, {:.1}% by a crease > 30°, {:.1}% > 60°; ground {}: {:.1}% flat",
            caves.len(),
            fc * 100.0,
            sharp(&caves, 30.0) * 100.0,
            creased * 100.0,
            ground.len(),
            fg * 100.0
        );
        assert!(fc <= 2.0 * fg.max(0.01), "{:.1}% of cave walls are flat over 20 m against {:.1}% of the ground", fc * 100.0, fg * 100.0);
        assert!(creased < 0.02, "{:.1}% of cave walls sit by a crease sharper than 60°", creased * 100.0);
    }

    /// **The crust holds.** No cave opens within three voxels of the surface,
    /// however the joins are smoothed.
    #[test]
    fn no_cave_comes_within_three_voxels_of_the_surface() {
        let shape = bryolru();
        let mut seed = 3u64;
        let mut rnd = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f32) / (1u64 << 31) as f32
        };
        let mut checked = 0;
        for _ in 0..20000 {
            let d = Vec3::new(rnd() * 2.0 - 1.0, rnd() * 2.0 - 1.0, rnd() * 2.0 - 1.0).normalize_or_zero();
            if d == Vec3::ZERO {
                continue;
            }
            // Walk in from above the ground to three voxels under it.
            let mut r = shape.radius + shape.relief + 1.0;
            while shape.body(d * r) > 0.0 {
                r -= 0.25;
            }
            // Down through the crust, by the ground's own depth: from just
            // under the surface (which is zero) to three voxels below it.
            loop {
                let p = d * r;
                let depth = -shape.body(p);
                if depth >= shape.voxel * 3.0 {
                    break;
                }
                if depth > 0.01 {
                    assert!(shape.d(p) < 0.0, "open space {depth:.2} m under the surface at {p}");
                    checked += 1;
                }
                r -= 0.25;
            }
        }
        assert!(checked > 100_000);
    }

    /// Same spec → byte-identical field; a different seed diverges.    /// Same spec → byte-identical field; a different seed diverges.
    #[test]
    fn generate_planet_is_deterministic() {
        let spec = PlanetFill { radius: 24.0, voxel: 1.0, cave_depth: 10.0, ..Default::default() };
        let a = generate_planet(&spec).to_bytes();
        let b = generate_planet(&spec).to_bytes();
        assert_eq!(a, b);
        let c = generate_planet(&PlanetFill { seed: 8, ..spec }).to_bytes();
        assert_ne!(a, c);
    }

    /// The seam band paints veins, not walls: a banded seam must color far
    /// fewer voxels than a threshold at the same level would.
    #[test]
    fn seam_band_is_sparse() {
        let base = PlanetFill {
            radius: 22.0,
            voxel: 1.0,
            relief: 3.0,
            cave_depth: 12.0,
            core_r: 3.0,
            ..Default::default()
        };
        let spec = PlanetFill {
            seam: Some(SeamSpec {
                paint: LayerPaint { slot: 6, color: [1.0, 0.8, 0.6] },
                min_depth: 2.0,
                center: 0.3,
                width: 0.04,
            }),
            ..base.clone()
        };
        let field = generate_planet(&spec);
        let (mut seam_px, mut total) = (0u32, 0u32);
        let (Some((lo, hi)),) = (field.bounds(),) else { panic!("empty field") };
        let mut p = lo;
        while p.x < hi.x {
            p.y = lo.y;
            while p.y < hi.y {
                p.z = lo.z;
                while p.z < hi.z {
                    if field.d(p) < 0.0 {
                        total += 1;
                        if field.color(p)[3] == 6 {
                            seam_px += 1;
                        }
                    }
                    p.z += 2.0;
                }
                p.y += 2.0;
            }
            p.x += 2.0;
        }
        assert!(total > 500, "sample too small ({total})");
        let frac = seam_px as f32 / total as f32;
        assert!(frac < 0.15, "seams flood the rock: {frac:.2} of solid voxels glow");
    }

    /// A world's fingerprint: its river lines, and every voxel's distance and
    /// paint, each folded into a hash; with how many voxels are deep rock.
    fn fingerprint(spec: &PlanetFill) -> (usize, u64, usize, u64, u64, usize) {
        fn fnv(h: &mut u64, x: u32) {
            for b in x.to_le_bytes() {
                *h = (*h ^ u64::from(b)).wrapping_mul(0x100000001b3);
            }
        }
        let (mut points, mut rivers) = (0, 0xcbf29ce484222325u64);
        for c in crate::relief::channels_of(spec) {
            for p in &c.points {
                points += 1;
                for v in p.to_array() {
                    fnv(&mut rivers, v.to_bits());
                }
            }
        }
        let f = generate_planet(spec);
        let mut cs = f.chunk_coords();
        cs.sort();
        let (mut dist, mut paint, mut deep) = (0xcbf29ce484222325u64, 0xcbf29ce484222325u64, 0);
        let (mut d, mut col) = (Vec::new(), Vec::new());
        for c in &cs {
            f.gather([c[0] * 32, c[1] * 32, c[2] * 32], 32, &mut d, &mut col);
            for v in &d {
                fnv(&mut dist, v.to_bits());
            }
            for k in &col {
                fnv(&mut paint, u32::from_le_bytes(*k));
                deep += usize::from(k[3] == spec.deep.slot);
            }
        }
        (points, rivers, cs.len(), dist, paint, deep)
    }

    /// **A spec from an older generator makes the world it made then, voxel
    /// for voxel; a new one gets the new rules.** The numbers are the
    /// fingerprint the 0.117.0-rc2 generator gave this spec, built from that
    /// release's source: its rivers marching downhill, its paint depth taken
    /// from the ground's height, deep rock a hair under the ground of a world
    /// with no cave zone, and every relief layer whole. Ground saved as edits
    /// is laid over this, so a shift here moves the ground under them.
    #[test]
    fn an_old_spec_makes_the_world_it_made_then() {
        let spec = |generator| PlanetFill {
            seed: 31,
            radius: 60.0,
            voxel: 1.5,
            relief: 5.0,
            cave_depth: 0.0,
            core_r: 0.0,
            mountains: Some(Mountains::default()),
            warp: Some(Warp { strength: 0.2, scale: 2.0, ..Default::default() }),
            plateau: Some(Plateau::default()),
            terrace: Some(Terrace::default()),
            overhangs: Some(Overhangs::default()),
            rivers: Some(Rivers { count: 3, ..Default::default() }),
            generator,
            ..PlanetFill::default()
        };
        const RC2: (usize, u64, usize, u64, u64, usize) =
            (1630, 0x932b54a136b3b8d4, 46, 0xc74ccbb5cd31a222, 0xfd997b1d5fa633cb, 309795);
        let old = fingerprint(&spec(Some(0)));
        assert_eq!(old, RC2, "an unversioned world is no longer the world it was");
        assert_eq!(spec(None).generator(), 0, "a spec with no version is not the oldest");

        let new = fingerprint(&spec(Some(GENERATOR_VERSION)));
        assert_ne!(new.1, RC2.1, "a new spec's rivers still march");
        assert_eq!(new.5, 0, "a new world with no cave zone still has deep rock");
        assert!(RC2.5 > 0);
        assert_eq!(PlanetFill::default().generator(), GENERATOR_VERSION, "a spec made today is not stamped today");
    }

    /// **Reading a world's layers back does not move its ground.** The
    /// relief layers are summed through the same functions
    /// [`crate::relief::ReliefLayers`] reads each term from, so splitting the
    /// sum open must leave every voxel where it was: the numbers are what
    /// this world generated before the split, every layer on (craters,
    /// warp, mountains, plateau, terraces, overhangs, rivers, ravines and
    /// biomes), and a plain world beside it.
    #[test]
    fn reading_the_layers_back_leaves_the_world_as_it_was() {
        let layered = PlanetFill {
            seed: 23,
            radius: 70.0,
            voxel: 1.5,
            relief: 5.0,
            cave_depth: 0.0,
            core_r: 0.0,
            craters: 3,
            mountains: Some(Mountains { height: 14.0, ..Default::default() }),
            warp: Some(Warp { strength: 0.2, scale: 2.0, ..Default::default() }),
            plateau: Some(Plateau::default()),
            terrace: Some(Terrace::default()),
            overhangs: Some(Overhangs { depth: 6.0, scale: 0.1, strength: 2.0 }),
            rivers: Some(Rivers { count: 3, sea_level: -2.0, ..Default::default() }),
            ravines: Some(Ravines { count: 2, depth: 8.0, width: 8.0, length: 160.0, meander: 1.0 }),
            biomes: vec![Biome { paint: LayerPaint { slot: 9, color: [1.0; 3] }, slope: Some([30.0, 90.0]), near_river: Some(12.0), ..Default::default() }],
            ..PlanetFill::default()
        };
        let plain = PlanetFill { seed: 23, radius: 50.0, craters: 2, ..PlanetFill::default() };
        assert_eq!(fingerprint(&layered), LAYERED_STAMP, "the layered world moved");
        assert_eq!(fingerprint(&plain), PLAIN_STAMP, "the plain world moved");
    }
    const LAYERED_STAMP: (usize, u64, usize, u64, u64, usize) =
        (222, 7569182015188951651, 64, 5353354899777420613, 9276737300415191524, 0);
    const PLAIN_STAMP: (usize, u64, usize, u64, u64, usize) =
        (0, 14695981039346656037, 32, 9514036609283582394, 14843399028468003984, 34269);

    /// A world with every relief layer on, rivers, ravines and craters.
    fn layered_world() -> PlanetFill {
        PlanetFill {
            seed: 23,
            radius: 120.0,
            voxel: 1.5,
            relief: 5.0,
            cave_depth: 0.0,
            core_r: 0.0,
            craters: 4,
            mountains: Some(Mountains { height: 14.0, ..Default::default() }),
            warp: Some(Warp { strength: 0.2, scale: 2.0, ..Default::default() }),
            plateau: Some(Plateau { height: 8.0, ..Default::default() }),
            terrace: Some(Terrace { step: 3.0, ..Default::default() }),
            overhangs: Some(Overhangs { depth: 6.0, scale: 0.1, strength: 2.0 }),
            rivers: Some(Rivers { count: 3, sea_level: -2.0, ..Default::default() }),
            ravines: Some(Ravines { count: 3, depth: 9.0, width: 10.0, length: 300.0, meander: 1.0 }),
            ..PlanetFill::default()
        }
    }

    /// **The layers' shares add up to the ground.** `terrain.layersAt`
    /// tells a game which layer made a place; if the shares did not sum to
    /// the height the generator made, it would be telling a story about
    /// some other ground. Every layer has to show up somewhere on this
    /// world, or the sum proves nothing about it.
    #[test]
    fn the_layers_shares_add_up_to_the_ground() {
        for spec in [layered_world(), PlanetFill { seed: 5, radius: 60.0, craters: 3, ..PlanetFill::default() }] {
            let planet = Planet::new(&spec);
            let mut r = Rng::new(3);
            let mut seen = [false; 6];
            for _ in 0..3000 {
                let d = Vec3::new(r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32, r.range(-1.0, 1.0) as f32).normalize_or(Vec3::Y);
                let p = d * (spec.radius + 3.0);
                let l = planet.relief_layers(p);
                assert_eq!(l.height, planet.ground_height(p / p.length()), "layersAt's height is not the generator's at {d:?}");
                let sum = l.base + l.mountains + l.plateau + l.terraces + l.channels + l.craters;
                assert!((sum - l.height).abs() < 2e-3, "shares {sum} for ground {} at {d:?}: {l:?}", l.height);
                for (k, v) in [l.mountains, l.plateau, l.terraces, l.channels, l.craters, l.overhangs].into_iter().enumerate() {
                    seen[k] |= v.abs() > 0.1;
                }
            }
            if spec.mountains.is_some() {
                assert_eq!(seen, [true; 6], "a layer never showed (mountains, plateau, terraces, channels, craters, overhangs)");
            } else {
                assert_eq!(seen, [false, false, false, false, true, false], "a plain world grew layers");
            }
        }
    }

    /// **A channel reads right on its own line, and half its width off.** The
    /// figures a game sees for the nearest river or ravine (which one, what
    /// kind, how wide, how far, how much of its depth it cuts) are checked
    /// against the lines `channels_of` traces, read through the field the
    /// world generated into.
    #[test]
    fn a_channel_reads_right_on_its_line() {
        let spec = layered_world();
        let field = generate_planet(&spec);
        let channels = crate::relief::channels_of(&spec);
        let ravine = channels.iter().position(|c| !c.river).expect("no ravine");
        let river = channels.iter().position(|c| c.river).expect("no river");
        for k in [ravine, river] {
            let c = &channels[k];
            let si = c.points.len() / 2;
            let (a, b) = (c.points[si], c.points[si + 1]);
            let on = (a + b).normalize();
            let w = (c.widths[si] + c.widths[si + 1]) * 0.5;
            let l = field.relief_layers(on * spec.radius).expect("a generated field has no layers");
            let ch = l.channel.as_ref().expect("no channel");
            assert_eq!((ch.index, ch.river, ch.depth), (k, c.river, c.depth));
            assert!(ch.distance < 0.05, "{} m off its own line", ch.distance);
            assert!((ch.width - w).abs() < 1e-3, "width {} for {w}", ch.width);
            assert!((ch.profile - 1.0).abs() < 1e-3 && (ch.carve - c.depth).abs() < 1e-2, "{ch:?}");
            assert!(l.channels < -0.5 * c.depth, "the line carves only {} of {}", l.channels, c.depth);
            // Half a width to the side: a ravine's bank is half way down.
            let side = on.cross(b - a).normalize();
            let off = (on + side * (0.5 * w / spec.radius)).normalize();
            let ch = field.relief_layers(off * spec.radius).unwrap().channel.unwrap();
            assert_eq!(ch.index, k);
            assert!((ch.distance - 0.5 * w).abs() < 0.03 * w, "{} m off, wanted {}", ch.distance, 0.5 * w);
            if !c.river {
                assert!((ch.profile - 0.5).abs() < 0.08, "a ravine half a width off keeps {} of its depth", ch.profile);
            }
            assert!((ch.carve - ch.depth * ch.profile).abs() < 1e-4);
        }
    }

    /// A world with ravines cut through soil, subsoil and strata.
    fn ravine_world(generator: Option<u32>) -> PlanetFill {
        let paint = |slot: u8| LayerPaint { slot, color: [1.0; 3] };
        PlanetFill {
            seed: 21,
            radius: 260.0,
            voxel: 1.5,
            relief: 4.0,
            cave_depth: 0.0,
            craters: 0,
            surface_a: paint(1),
            surface_b: paint(1),
            subsoil: paint(2),
            subsoil_depth: 1.5,
            strata: paint(3),
            strata_depth: 5.0,
            ravines: Some(Ravines { count: 6, depth: 14.0, width: 10.0, length: 260.0, meander: 1.0 }),
            generator,
            ..PlanetFill::default()
        }
    }

    /// **A spec of version 3 makes the world it made then**, through the
    /// slope-bounded distances of version 4: every save made before them is
    /// laid over this. The numbers are what the generator before
    /// [`DISTANCE_BOUNDED_BY_SLOPE`] gave the ravine world.
    #[test]
    fn a_version_3_spec_makes_the_world_it_made_then() {
        assert_eq!(fingerprint(&ravine_world(Some(3))), V3_RAVINES, "a version-3 world is no longer the world it was");
    }
    const V3_RAVINES: (usize, u64, usize, u64, u64, usize) =
        (156, 15851184076990955128, 683, 16122201572913583792, 3300790019836618388, 0);

    /// Untextured vertices of `f`'s full-detail meshes, of how many: those
    /// whose colour comes from a voxel the generator never painted.
    fn unpainted_vertices(f: &crate::ChunkField) -> (usize, usize) {
        let (mut bare, mut all) = (0, 0);
        for c in f.chunk_coords() {
            let m = crate::mesh_chunk(f, c, 1, false);
            for (i, col) in m.colors.iter().enumerate() {
                // Junction triangles' words ride as colours of vertices no
                // triangle draws, after a split triangle's own vertices.
                if m.edges.get(i).is_some_and(|e| e[1] < -0.5) || !m.indices.contains(&(i as u32)) {
                    continue;
                }
                all += 1;
                bare += usize::from(col[3] == 255);
            }
        }
        (bare, all)
    }

    /// **A ravine's walls are painted.** The distance stored beside a wall
    /// was the height over the ravine's floor, metres where the wall was a
    /// hand away; the generator took that air for far from any ground and
    /// left it unpainted, and every vertex on the wall that took its colour
    /// from it drew no texture at all, in flat-sided patches. A version-3
    /// world still does, as it always did.
    #[test]
    fn a_ravines_walls_are_painted() {
        let (bare, all) = unpainted_vertices(&generate_planet(&ravine_world(Some(GENERATOR_VERSION))));
        assert!(all > 10_000, "the fixture: a meshed world ({all} vertices)");
        assert_eq!(bare, 0, "{bare} of {all} vertices on the ravines draw no texture");
        let (old, _) = unpainted_vertices(&generate_planet(&ravine_world(Some(3))));
        assert!(old > 100, "the fixture: a version-3 world's ravine walls were bare ({old} vertices)");
    }

    /// **No distance near a ravine says the ground is further than it is.**
    /// Sphere tracing, normals, AO, shadows and every "is this open air"
    /// shortcut lean on it (see `chunks.rs`). The true distance is taken as
    /// that to the nearest vertex of the full-detail mesh, which lies on the
    /// surface, a voxel apart: within half a voxel of the truth.
    #[test]
    fn no_distance_near_a_ravine_overstates_the_ground() {
        let worst = |f: &crate::ChunkField| {
            let v = f.voxel();
            let mut pts = Vec::new();
            for c in f.chunk_coords() {
                let m = crate::mesh_chunk(f, c, 1, false);
                pts.extend(m.positions.iter().map(|p| Vec3::from(*p) + Vec3::from(m.origin)));
            }
            // The steepest drop near the top: a ravine.
            let ground = |x: f32, z: f32| f.raycast(Vec3::new(x, 600.0, z), Vec3::NEG_Y, 600.0);
            let mut rim = (0.0f32, Vec3::ZERO);
            for gz in -40..=40 {
                for gx in -40..=40 {
                    let (x, z) = (gx as f32 * 2.0, gz as f32 * 2.0);
                    if let (Some(a), Some(b)) = (ground(x, z), ground(x, z + 2.0))
                        && a.y - b.y > rim.0
                    {
                        rim = (a.y - b.y, a);
                    }
                }
            }
            assert!(rim.0 > 4.0, "the fixture: a ravine near the top");
            let near: Vec<Vec3> = pts.into_iter().filter(|p| (*p - rim.1).length() < 30.0).collect();
            let c = (rim.1 / v).round();
            let mut over = 0.0f32;
            for dz in -12..=12 {
                for dy in -12..=12 {
                    for dx in -12..=12 {
                        let i = [c.x as i32 + dx, c.y as i32 + dy, c.z as i32 + dz];
                        let d = f.voxel_at(i);
                        if d.abs() >= f.band() - 1e-3 {
                            continue;
                        }
                        let p = Vec3::new(i[0] as f32, i[1] as f32, i[2] as f32) * v;
                        let truth = near.iter().map(|q| (*q - p).length()).fold(f32::MAX, f32::min);
                        over = over.max(d.abs() - truth);
                    }
                }
            }
            over / v
        };
        let new = worst(&generate_planet(&ravine_world(Some(GENERATOR_VERSION))));
        assert!(new <= 0.5, "a distance by a ravine says the ground is {new:.2} voxels further than it is");
        let old = worst(&generate_planet(&ravine_world(Some(3))));
        assert!(old > 1.0, "the fixture: version 3 overstated it ({old:.2} voxels)");
    }

    fn rock(shape: SmallBodyShape, seed: u32) -> PlanetFill {
        PlanetFill {
            seed,
            radius: 30.0,
            voxel: 1.0,
            relief: 0.8,
            small_body: Some(SmallBody { shape, elongation: 1.8, ..SmallBody::default() }),
            ..PlanetFill::default()
        }
    }

    /// Every chunk the classifier settles as open air or solid rock is what
    /// sampling every voxel of it makes.
    struct Unclassified<'a>(&'a Planet);
    impl crate::VoxelSource for Unclassified<'_> {
        type Scratch = Caches;
        fn classify(&self, _: Vec3, _: Vec3, _: f32) -> crate::BlockClass {
            crate::BlockClass::Mixed
        }
        fn sample(&self, p: Vec3, band: f32, k: &mut Caches) -> Option<(f32, [u8; 4])> {
            self.0.sample(p, band, k)
        }
        fn solid_color(&self, p: Vec3, k: &mut Caches) -> [u8; 4] {
            self.0.solid_color(p, k)
        }
    }

    /// **A small body is made from its seed, the same every time, and the
    /// shortcuts that make it cheap change none of it.** Each shape twice from
    /// one seed is the same world voxel for voxel, another seed is another
    /// rock, and the fill that settles open air and solid rock a block at a
    /// time makes what sampling every voxel makes.
    #[test]
    fn a_small_body_is_its_seed_exactly() {
        for shape in [SmallBodyShape::Potato, SmallBodyShape::ContactBinary, SmallBodyShape::Rubble] {
            let spec = rock(shape, 11);
            let a = fingerprint(&spec);
            assert_eq!(a, fingerprint(&spec), "{shape:?} came out two ways from one seed");
            assert_ne!(a.3, fingerprint(&rock(shape, 12)).3, "{shape:?}: another seed made the same rock");
            assert_eq!(a.5, 0, "{shape:?} has deep cave rock: a small body has no cave zone");

            let planet = Planet::new(&spec);
            let ext = planet.extent();
            let quick = generate_planet(&spec);
            let slow = ChunkField::generate(spec.voxel, Vec3::splat(-ext), Vec3::splat(ext), &Unclassified(&planet));
            let mut coords = quick.all_chunk_coords();
            coords.extend(slow.all_chunk_coords());
            coords.sort();
            coords.dedup();
            identical(&quick, &slow, &coords).map_err(|e| format!("{shape:?}: the classifier settled a block wrongly: {e}")).unwrap();
        }
    }

    /// **A rock far from anyone holds only stand-ins, and what it makes on
    /// approach is the rock.** Made for a player a long way off, none of it
    /// is made exactly and it keeps a small part of the memory; brought near,
    /// each chunk comes out as the whole fill makes it.
    #[test]
    fn a_far_rock_holds_only_stand_ins() {
        let spec = rock(SmallBodyShape::ContactBinary, 5);
        let whole = generate_planet(&spec);
        let mut far = generate_planet_near(&spec, Vec3::splat(1.0e5), 10.0);
        let coords = far.chunk_coords();
        assert!(!coords.is_empty());
        assert_eq!(far.evicted_count(), coords.len(), "a far rock made chunks exactly");
        assert!(far.memory_bytes() * 3 < whole.memory_bytes() * 2, "{} bytes of stand-ins against {} whole", far.memory_bytes(), whole.memory_bytes());
        far.realize(&coords);
        assert_eq!(far.evicted_count(), 0);
        identical(&whole, &far, &whole.chunk_coords()).map_err(|e| format!("a rock made on approach is not the rock: {e}")).unwrap();
    }

    /// The highest ground over each point of the X axis, from above.
    fn profile(f: &ChunkField, half: f32) -> Vec<f32> {
        (0..=60)
            .map(|k| {
                let x = -half + 2.0 * half * k as f32 / 60.0;
                f.raycast(Vec3::new(x, 200.0, 0.0), Vec3::NEG_Y, 400.0).map_or(f32::NEG_INFINITY, |h| h.y)
            })
            .collect()
    }

    /// **A small body is the shape its parameters say.** A contact binary has
    /// two lobes: seen from above along its axis the ground rises over each
    /// and dips at the neck between. A potato has one, and is as much longer
    /// than wide as its elongation asks. A rubble pile is lumpier than a
    /// potato of the same size.
    #[test]
    fn a_small_body_is_the_shape_its_parameters_say() {
        let make = |shape| generate_planet(&rock(shape, 3));
        let humps = |p: &[f32]| {
            let mut tops = Vec::new();
            for i in 1..p.len() - 1 {
                if p[i].is_finite() && p[i] > p[i - 1] && p[i] >= p[i + 1] {
                    tops.push((i, p[i]));
                }
            }
            tops
        };
        // The two highest humps, and the lowest ground between them.
        let lobes = |p: &[f32]| {
            let mut tops = humps(p);
            tops.sort_by(|a, b| b.1.total_cmp(&a.1));
            if tops.len() < 2 {
                return (tops[0].1, tops[0].1, 0);
            }
            let (a, b) = (tops[0].0.min(tops[1].0), tops[0].0.max(tops[1].0));
            let dip = p[a..=b].iter().copied().fold(f32::MAX, f32::min);
            (tops[0].1.min(tops[1].1), dip, b - a)
        };
        let binary = profile(&make(SmallBodyShape::ContactBinary), 60.0);
        let (low_top, neck, apart) = lobes(&binary);
        assert!(neck < low_top * 0.75 && apart > 15, "no neck between two lobes: tops {low_top:.1} m, neck {neck:.1} m, {apart} steps apart");

        let potato = make(SmallBodyShape::Potato);
        let reach = |d: Vec3| potato.raycast(d * 200.0, -d, 400.0).map_or(0.0, |h| h.length());
        let (long, wide) = (reach(Vec3::X).max(reach(Vec3::NEG_X)), reach(Vec3::Y).max(reach(Vec3::NEG_Y)));
        let stretch = long / wide;
        assert!((stretch - 1.8).abs() < 0.45, "a potato asked to be 1.8 times as long as wide is {stretch:.2}");
        let p = profile(&potato, 60.0);
        let (top, dip, _) = lobes(&p);
        assert!(dip > top * 0.8, "a potato has a neck: tops {top:.1}, dip {dip:.1}");

        // How much the ground's distance from the middle changes between
        // neighbouring directions, against that distance: crevices between
        // lumps.
        let rough = |f: &ChunkField| {
            let n = 1500;
            let dirs: Vec<Vec3> = (0..n)
                .map(|k| {
                    let y = 1.0 - 2.0 * (k as f32 + 0.5) / n as f32;
                    let a = k as f32 * 2.399_963;
                    let r = (1.0 - y * y).sqrt();
                    Vec3::new(r * a.cos(), y, r * a.sin())
                })
                .collect();
            let reach: Vec<f32> = dirs.iter().map(|d| f.raycast(*d * 200.0, -*d, 400.0).map_or(0.0, |h| h.length())).collect();
            let mean = reach.iter().sum::<f32>() / n as f32;
            let mut change = 0.0;
            for (k, d) in dirs.iter().enumerate() {
                let next = (0..n).filter(|&j| j != k).max_by(|&a, &b| d.dot(dirs[a]).total_cmp(&d.dot(dirs[b]))).unwrap();
                change += (reach[k] - reach[next]).abs();
            }
            change / n as f32 / mean
        };
        let rubble = make(SmallBodyShape::Rubble);
        assert!(rough(&rubble) > rough(&potato) * 1.25, "a rubble pile is no lumpier than a potato: {:.3} against {:.3}", rough(&rubble), rough(&potato));
    }
}
