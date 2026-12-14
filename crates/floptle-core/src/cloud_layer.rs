//! Volumetric cloud layers: a shell of cloud around a body, or a slab of it
//! over a flat world, raymarched by the renderer.
//!
//! A scene can hold several layers (a low cumulus deck, a high cirrus veil,
//! a toon puff layer), each a [`CloudLayer`] on its own node. With nothing
//! but the component a layer makes its own weather from `coverage` and
//! `type_bias`; with a `map` (any texture, a PNG or a `gpu:N` a compute
//! shader writes) the game says where the clouds are and what kind they are.
//!
//! ## The map
//!
//! rgba8, read as stored (not as sRGB colour):
//! - R coverage, G type (0 stratus, 0.5 cumulus, 1 cumulonimbus), B density
//!   (a wetter, darker cloud), A free: a second layer's coverage
//!   ([`CloudLayer::coverage_channel`]) or a game's own use.
//! - A **plane** layer reads a plain image over world XZ, `map_size` metres
//!   across from `map_origin`, tiled or not.
//! - A **sphere** layer reads a body-fixed **cube atlas**, `cube3x2`: six
//!   faces in two rows, `+X −X +Y` over `−Y +Z −Z`, each face `F` texels
//!   square with a one-texel gutter round it, so the atlas is `3(F+2)` by
//!   `2(F+2)`. A face's texel at `(a, b)` (each −1..1 across the face, `b`
//!   down the rows) looks along the body-frame direction [`cube_face_dir`];
//!   a gutter texel holds the direction just past its face's edge, so
//!   filtering across a seam reads the neighbouring face's weather.

use glam::Vec3;

/// The shape a layer fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CloudGeometry {
    /// A shell between two altitudes around a body.
    Sphere,
    /// A horizontal slab between two heights.
    #[default]
    Plane,
}

/// What a sphere layer's `bottom` and `top` are measured in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CloudUnits {
    /// Metres above the body's surface (or the slab's anchor).
    #[default]
    Metres,
    /// Shares of the body's atmosphere height (0.3 = 30% of the way up the air).
    Atmosphere,
}

/// One volumetric cloud layer. Every distance is in world units (metres);
/// a scale left at 0 is worked out from the layer's thickness, so the same
/// defaults read as clouds on a 900 m planetoid and over a 20 km plain.
#[derive(Clone, Debug, PartialEq)]
pub struct CloudLayer {
    pub geometry: CloudGeometry,
    /// Sphere: the CelestialBody node the shell wraps, by name. Empty = the
    /// node this layer is on when it is a CelestialBody, else a shell of
    /// `radius` around this node.
    pub body: String,
    /// Sphere with no body: the shell's ground radius.
    pub radius: f64,
    /// The layer's base and top: altitudes over the body's surface (sphere,
    /// in `units`), or heights over this node (plane).
    pub bottom: f64,
    pub top: f64,
    pub units: CloudUnits,
    /// Plane: the slab's extent around this node, x and z; 0 = endless.
    pub size: [f64; 2],
    /// Plane: how far in from a bounded slab's edge the clouds fade in.
    pub edge_fade: f64,
    /// The weather map (a texture path or `gpu:N`); empty = procedural.
    pub map: String,
    /// Plane: where the map's corner lies in world XZ, and how many metres
    /// it spans; whether it repeats past its edges.
    pub map_origin: [f64; 2],
    pub map_size: [f64; 2],
    pub map_tile: bool,
    /// Which map channel is this layer's coverage: 0 R (the default), 3 A
    /// (a second layer's), 1 G, 2 B.
    pub coverage_channel: u8,
    /// Remaps of the map's channels: a channel value at `lo` reads 0 and at
    /// `hi` reads 1, so one map drives several layers differently.
    pub coverage_remap: [f32; 2],
    pub type_remap: [f32; 2],
    pub density_remap: [f32; 2],
    /// Procedural weather (no map): how much of the sky is cloud, 0..1, and
    /// what kind (0 stratus, 0.5 cumulus, 1 cumulonimbus).
    pub coverage: f32,
    pub type_bias: f32,
    /// The size of a procedural weather system, metres; 0 = auto.
    pub weather_scale: f32,
    /// Wind in the layer's frame (the body's, for a sphere), m/s, and how
    /// fast the shapes boil.
    pub wind: [f32; 3],
    pub evolution: f32,
    /// How far the wind has carried the shapes (metres, the layer's frame),
    /// and the boil clock. Advanced by the engine each frame while
    /// `auto_advance` is on; a game that drives them itself (save/load, time
    /// warp, lockstep) turns it off. The same values draw the same clouds.
    pub offset: [f64; 3],
    pub phase: f64,
    pub auto_advance: bool,
    /// The base shape noise: feature size in metres (0 = auto) and how many
    /// of its octaves are used (1..4).
    pub shape_scale: f32,
    pub shape_octaves: u8,
    /// The detail noise that erodes the edges: feature size (0 = auto) and
    /// how much it eats in.
    pub detail_scale: f32,
    pub detail_strength: f32,
    /// A swirl over the detail noise, 0..1.
    pub curl: f32,
    /// How thick the cloud is: extinction per metre, scaled to the layer.
    pub density: f32,
    /// 0 soft and wispy, 1 hard, toon edges.
    pub edge_sharpness: f32,
    /// 0 a rounded base, 1 a flat one.
    pub bottom_flatness: f32,
    /// Phase function: the forward and back lobes of a dual Henyey-Greenstein
    /// and the share of the back one, plus a tight silver lining's strength
    /// and how wide it spreads.
    pub forward_g: f32,
    pub back_g: f32,
    pub lobe_mix: f32,
    pub silver_lining: f32,
    pub silver_spread: f32,
    /// How much light the cloud swallows and how much it scatters.
    pub absorption: f32,
    pub scattering: f32,
    /// The dark-edge Beer-Powder term, 0..1.
    pub powder: f32,
    /// Multiple scattering: how much light bounces deep into thick cloud.
    pub multi_scatter: f32,
    /// Multipliers on the ambient light from the sky above (top) and the
    /// ground below (bottom). White = the atmosphere's own.
    pub ambient_top: [f32; 3],
    pub ambient_bottom: [f32; 3],
    /// The cloud's colour in full light, and how dark it is overall.
    pub tint: [f32; 3],
    pub darkness: f32,
    /// The march toward the sun for self-shadowing: steps, and how far it
    /// looks (0 = auto, about half the layer's thickness).
    pub light_steps: u8,
    pub light_distance: f32,
    /// How far the volume is marched before it fades, metres; 0 = auto (the
    /// horizon for a sphere, forty slab-tops for a plane).
    pub max_distance: f32,
}

impl Default for CloudLayer {
    fn default() -> Self {
        Self {
            geometry: CloudGeometry::Plane,
            body: String::new(),
            radius: 1000.0,
            bottom: 1500.0,
            top: 3500.0,
            units: CloudUnits::Metres,
            size: [0.0, 0.0],
            edge_fade: 500.0,
            map: String::new(),
            map_origin: [0.0, 0.0],
            map_size: [20000.0, 20000.0],
            map_tile: true,
            coverage_channel: 0,
            coverage_remap: [0.0, 1.0],
            type_remap: [0.0, 1.0],
            density_remap: [0.0, 1.0],
            coverage: 0.5,
            type_bias: 0.5,
            weather_scale: 0.0,
            wind: [10.0, 0.0, 3.0],
            evolution: 0.3,
            offset: [0.0; 3],
            phase: 0.0,
            auto_advance: true,
            shape_scale: 0.0,
            shape_octaves: 3,
            detail_scale: 0.0,
            detail_strength: 0.35,
            curl: 0.2,
            density: 1.0,
            edge_sharpness: 0.0,
            bottom_flatness: 0.5,
            forward_g: 0.8,
            back_g: 0.3,
            lobe_mix: 0.25,
            silver_lining: 0.6,
            silver_spread: 0.3,
            absorption: 0.05,
            scattering: 1.0,
            powder: 0.6,
            multi_scatter: 0.5,
            ambient_top: [1.0, 1.0, 1.0],
            ambient_bottom: [1.0, 1.0, 1.0],
            tint: [1.0, 1.0, 1.0],
            darkness: 0.0,
            light_steps: 5,
            light_distance: 0.0,
            max_distance: 0.0,
        }
    }
}

impl CloudLayer {
    /// The defaults for a shell around a body: altitudes as shares of its
    /// air, so the layer sits in the atmosphere whatever its size.
    pub fn sphere() -> Self {
        Self {
            geometry: CloudGeometry::Sphere,
            units: CloudUnits::Atmosphere,
            bottom: 0.2,
            top: 0.45,
            ..Self::default()
        }
    }

    /// Advance the wind and boil clock by `dt` seconds, when the engine
    /// drives them.
    pub fn advance(&mut self, dt: f64) {
        if !self.auto_advance || !dt.is_finite() || dt <= 0.0 {
            return;
        }
        for (o, w) in self.offset.iter_mut().zip(self.wind) {
            *o += f64::from(w) * dt;
        }
        self.phase += f64::from(self.evolution) * dt;
    }

    /// Keep every number in the range the renderer reads it in. Called on
    /// every write from a script or the Inspector.
    pub fn clamp(&mut self) {
        self.radius = self.radius.max(0.0);
        if self.top < self.bottom {
            std::mem::swap(&mut self.top, &mut self.bottom);
        }
        self.size = [self.size[0].max(0.0), self.size[1].max(0.0)];
        self.edge_fade = self.edge_fade.max(0.0);
        self.map_size = [self.map_size[0].max(1e-3), self.map_size[1].max(1e-3)];
        self.coverage_channel = self.coverage_channel.min(3);
        self.coverage = self.coverage.clamp(0.0, 1.0);
        self.type_bias = self.type_bias.clamp(0.0, 1.0);
        self.weather_scale = self.weather_scale.max(0.0);
        self.evolution = self.evolution.max(0.0);
        self.shape_scale = self.shape_scale.max(0.0);
        self.shape_octaves = self.shape_octaves.clamp(1, 4);
        self.detail_scale = self.detail_scale.max(0.0);
        self.detail_strength = self.detail_strength.clamp(0.0, 1.0);
        self.curl = self.curl.clamp(0.0, 1.0);
        self.density = self.density.max(0.0);
        self.edge_sharpness = self.edge_sharpness.clamp(0.0, 1.0);
        self.bottom_flatness = self.bottom_flatness.clamp(0.0, 1.0);
        self.forward_g = self.forward_g.clamp(0.0, 0.99);
        self.back_g = self.back_g.clamp(0.0, 0.99);
        self.lobe_mix = self.lobe_mix.clamp(0.0, 1.0);
        self.silver_lining = self.silver_lining.max(0.0);
        self.silver_spread = self.silver_spread.clamp(0.01, 1.0);
        self.absorption = self.absorption.max(0.0);
        self.scattering = self.scattering.max(0.0);
        self.powder = self.powder.clamp(0.0, 1.0);
        self.multi_scatter = self.multi_scatter.clamp(0.0, 1.0);
        for c in [&mut self.ambient_top, &mut self.ambient_bottom, &mut self.tint] {
            for v in c.iter_mut() {
                *v = v.max(0.0);
            }
        }
        self.darkness = self.darkness.clamp(0.0, 1.0);
        self.light_steps = self.light_steps.clamp(1, 16);
        self.light_distance = self.light_distance.max(0.0);
        self.max_distance = self.max_distance.max(0.0);
    }

    /// The Lua and Inspector name of `coverage_channel`.
    pub fn channel_name(c: u8) -> &'static str {
        ["r", "g", "b", "a"][usize::from(c.min(3))]
    }

    /// A channel by its name (`"r"`, `"g"`, `"b"`, `"a"`), any case.
    pub fn channel_from_name(s: &str) -> Option<u8> {
        match s.to_ascii_lowercase().as_str() {
            "r" => Some(0),
            "g" => Some(1),
            "b" => Some(2),
            "a" => Some(3),
            _ => None,
        }
    }
}

/// Every text field a script reads back on a layer by name (the other half of
/// the `node:getcomponent("CloudLayer")` mirror), in the spellings
/// `node:setCloudLayer` takes. `coverageChannel` is a number there (0–3).
pub const CLOUD_TEXT_KEYS: &[&str] = &["geometry", "body", "units", "map"];

impl CloudLayer {
    /// A text field by its script name — see [`CLOUD_TEXT_KEYS`].
    pub fn text(&self, key: &str) -> Option<String> {
        Some(match key {
            "geometry" => self.geometry.name().to_string(),
            "body" => self.body.clone(),
            "units" => self.units.name().to_string(),
            "map" => self.map.clone(),
            _ => return None,
        })
    }
}

/// Every number a script reads and writes on a layer by name (the
/// `node:getcomponent("CloudLayer")` mirror): camelCase, a vector as its
/// lanes (`windX`), a remap as its ends (`coverageLo`), a switch as 0 or 1.
pub const CLOUD_NUMBER_KEYS: &[&str] = &[
    "radius", "bottom", "top", "sizeX", "sizeZ", "edgeFade", "mapOriginX", "mapOriginZ", "mapSizeX", "mapSizeZ",
    "mapTile", "coverageChannel", "coverageLo", "coverageHi", "typeLo", "typeHi", "densityLo", "densityHi",
    "coverage", "typeBias", "weatherScale", "windX", "windY", "windZ", "evolution", "offsetX", "offsetY", "offsetZ",
    "phase", "autoAdvance", "shapeScale", "shapeOctaves", "detailScale", "detailStrength", "curl", "density",
    "edgeSharpness", "bottomFlatness", "forwardG", "backG", "lobeMix", "silverLining", "silverSpread", "absorption",
    "scattering", "powder", "multiScatter", "ambientTopR", "ambientTopG", "ambientTopB", "ambientBottomR",
    "ambientBottomG", "ambientBottomB", "tintR", "tintG", "tintB", "darkness", "lightSteps", "lightDistance",
    "maxDistance",
];

impl CloudLayer {
    /// The number a script reads under `key` (one of [`CLOUD_NUMBER_KEYS`]).
    pub fn number(&self, key: &str) -> Option<f64> {
        let b = |v: bool| if v { 1.0 } else { 0.0 };
        let f = |v: f32| f64::from(v);
        Some(match key {
            "radius" => self.radius,
            "bottom" => self.bottom,
            "top" => self.top,
            "sizeX" => self.size[0],
            "sizeZ" => self.size[1],
            "edgeFade" => self.edge_fade,
            "mapOriginX" => self.map_origin[0],
            "mapOriginZ" => self.map_origin[1],
            "mapSizeX" => self.map_size[0],
            "mapSizeZ" => self.map_size[1],
            "mapTile" => b(self.map_tile),
            "coverageChannel" => f64::from(self.coverage_channel),
            "coverageLo" => f(self.coverage_remap[0]),
            "coverageHi" => f(self.coverage_remap[1]),
            "typeLo" => f(self.type_remap[0]),
            "typeHi" => f(self.type_remap[1]),
            "densityLo" => f(self.density_remap[0]),
            "densityHi" => f(self.density_remap[1]),
            "coverage" => f(self.coverage),
            "typeBias" => f(self.type_bias),
            "weatherScale" => f(self.weather_scale),
            "windX" => f(self.wind[0]),
            "windY" => f(self.wind[1]),
            "windZ" => f(self.wind[2]),
            "evolution" => f(self.evolution),
            "offsetX" => self.offset[0],
            "offsetY" => self.offset[1],
            "offsetZ" => self.offset[2],
            "phase" => self.phase,
            "autoAdvance" => b(self.auto_advance),
            "shapeScale" => f(self.shape_scale),
            "shapeOctaves" => f64::from(self.shape_octaves),
            "detailScale" => f(self.detail_scale),
            "detailStrength" => f(self.detail_strength),
            "curl" => f(self.curl),
            "density" => f(self.density),
            "edgeSharpness" => f(self.edge_sharpness),
            "bottomFlatness" => f(self.bottom_flatness),
            "forwardG" => f(self.forward_g),
            "backG" => f(self.back_g),
            "lobeMix" => f(self.lobe_mix),
            "silverLining" => f(self.silver_lining),
            "silverSpread" => f(self.silver_spread),
            "absorption" => f(self.absorption),
            "scattering" => f(self.scattering),
            "powder" => f(self.powder),
            "multiScatter" => f(self.multi_scatter),
            "ambientTopR" => f(self.ambient_top[0]),
            "ambientTopG" => f(self.ambient_top[1]),
            "ambientTopB" => f(self.ambient_top[2]),
            "ambientBottomR" => f(self.ambient_bottom[0]),
            "ambientBottomG" => f(self.ambient_bottom[1]),
            "ambientBottomB" => f(self.ambient_bottom[2]),
            "tintR" => f(self.tint[0]),
            "tintG" => f(self.tint[1]),
            "tintB" => f(self.tint[2]),
            "darkness" => f(self.darkness),
            "lightSteps" => f64::from(self.light_steps),
            "lightDistance" => f(self.light_distance),
            "maxDistance" => f(self.max_distance),
            _ => return None,
        })
    }

    /// Write the number a script set under `key`, then keep the layer in
    /// range. False for a key that is not one of [`CLOUD_NUMBER_KEYS`].
    pub fn set_number(&mut self, key: &str, v: f64) -> bool {
        if !v.is_finite() {
            return CLOUD_NUMBER_KEYS.contains(&key);
        }
        let x = v as f32;
        let u = |v: f64| v.round().clamp(0.0, 255.0) as u8;
        match key {
            "radius" => self.radius = v,
            "bottom" => self.bottom = v,
            "top" => self.top = v,
            "sizeX" => self.size[0] = v,
            "sizeZ" => self.size[1] = v,
            "edgeFade" => self.edge_fade = v,
            "mapOriginX" => self.map_origin[0] = v,
            "mapOriginZ" => self.map_origin[1] = v,
            "mapSizeX" => self.map_size[0] = v,
            "mapSizeZ" => self.map_size[1] = v,
            "mapTile" => self.map_tile = v != 0.0,
            "coverageChannel" => self.coverage_channel = u(v),
            "coverageLo" => self.coverage_remap[0] = x,
            "coverageHi" => self.coverage_remap[1] = x,
            "typeLo" => self.type_remap[0] = x,
            "typeHi" => self.type_remap[1] = x,
            "densityLo" => self.density_remap[0] = x,
            "densityHi" => self.density_remap[1] = x,
            "coverage" => self.coverage = x,
            "typeBias" => self.type_bias = x,
            "weatherScale" => self.weather_scale = x,
            "windX" => self.wind[0] = x,
            "windY" => self.wind[1] = x,
            "windZ" => self.wind[2] = x,
            "evolution" => self.evolution = x,
            "offsetX" => self.offset[0] = v,
            "offsetY" => self.offset[1] = v,
            "offsetZ" => self.offset[2] = v,
            "phase" => self.phase = v,
            "autoAdvance" => self.auto_advance = v != 0.0,
            "shapeScale" => self.shape_scale = x,
            "shapeOctaves" => self.shape_octaves = u(v),
            "detailScale" => self.detail_scale = x,
            "detailStrength" => self.detail_strength = x,
            "curl" => self.curl = x,
            "density" => self.density = x,
            "edgeSharpness" => self.edge_sharpness = x,
            "bottomFlatness" => self.bottom_flatness = x,
            "forwardG" => self.forward_g = x,
            "backG" => self.back_g = x,
            "lobeMix" => self.lobe_mix = x,
            "silverLining" => self.silver_lining = x,
            "silverSpread" => self.silver_spread = x,
            "absorption" => self.absorption = x,
            "scattering" => self.scattering = x,
            "powder" => self.powder = x,
            "multiScatter" => self.multi_scatter = x,
            "ambientTopR" => self.ambient_top[0] = x,
            "ambientTopG" => self.ambient_top[1] = x,
            "ambientTopB" => self.ambient_top[2] = x,
            "ambientBottomR" => self.ambient_bottom[0] = x,
            "ambientBottomG" => self.ambient_bottom[1] = x,
            "ambientBottomB" => self.ambient_bottom[2] = x,
            "tintR" => self.tint[0] = x,
            "tintG" => self.tint[1] = x,
            "tintB" => self.tint[2] = x,
            "darkness" => self.darkness = x,
            "lightSteps" => self.light_steps = u(v),
            "lightDistance" => self.light_distance = x,
            "maxDistance" => self.max_distance = x,
            _ => return false,
        }
        self.clamp();
        true
    }
}

impl CloudGeometry {
    pub fn name(self) -> &'static str {
        match self {
            CloudGeometry::Sphere => "sphere",
            CloudGeometry::Plane => "plane",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "sphere" => Some(CloudGeometry::Sphere),
            "plane" => Some(CloudGeometry::Plane),
            _ => None,
        }
    }
}

impl CloudUnits {
    pub fn name(self) -> &'static str {
        match self {
            CloudUnits::Metres => "metres",
            CloudUnits::Atmosphere => "atmosphere",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "metres" | "meters" | "m" => Some(CloudUnits::Metres),
            "atmosphere" | "atmo" => Some(CloudUnits::Atmosphere),
            _ => None,
        }
    }
}

/// The body-frame direction of a `cube3x2` atlas texel: face `face` (0..5 =
/// +X −X +Y −Y +Z −Z) at `(a, b)`, each −1..1 across it, `b` running down the
/// atlas rows. The same layout the renderer reads a sphere layer's map in.
pub fn cube_face_dir(face: u8, a: f32, b: f32) -> Vec3 {
    let d = match face {
        0 => Vec3::new(1.0, -b, -a),
        1 => Vec3::new(-1.0, -b, a),
        2 => Vec3::new(a, 1.0, b),
        3 => Vec3::new(a, -1.0, -b),
        4 => Vec3::new(a, -b, 1.0),
        _ => Vec3::new(-a, -b, -1.0),
    };
    d.normalize()
}

/// The inverse of [`cube_face_dir`]: the face a body-frame direction falls
/// on and where across it, `(face, a, b)`.
pub fn cube_dir_face(d: Vec3) -> (u8, f32, f32) {
    let a = d.abs();
    if a.x >= a.y && a.x >= a.z {
        if d.x > 0.0 { (0, -d.z / a.x, -d.y / a.x) } else { (1, d.z / a.x, -d.y / a.x) }
    } else if a.y >= a.z {
        if d.y > 0.0 { (2, d.x / a.y, d.z / a.y) } else { (3, d.x / a.y, -d.z / a.y) }
    } else if d.z > 0.0 {
        (4, d.x / a.z, -d.y / a.z)
    } else {
        (5, -d.x / a.z, -d.y / a.z)
    }
}

/// Where a body-frame direction reads a `cube3x2` atlas of `face` texels a
/// face side: `(u, v)` in 0..1 over the whole atlas.
pub fn cube_atlas_uv(d: Vec3, face: u32) -> (f32, f32) {
    let (fi, a, b) = cube_dir_face(d);
    let f = face as f32;
    let s = f + 2.0;
    let col = f32::from(fi % 3);
    let row = f32::from(fi / 3);
    let x = col * s + 1.0 + (a * 0.5 + 0.5) * f;
    let y = row * s + 1.0 + (b * 0.5 + 0.5) * f;
    (x / (3.0 * s), y / (2.0 * s))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A direction goes to a face and back unchanged, on every face and
    /// across each one: the shader's lookup and a game's writer agree.
    #[test]
    fn a_cube_atlas_direction_round_trips_through_its_face() {
        for face in 0..6u8 {
            for (a, b) in [(0.0, 0.0), (0.7, -0.3), (-0.95, 0.9), (0.2, 0.99)] {
                let d = cube_face_dir(face, a, b);
                let (f, a2, b2) = cube_dir_face(d);
                assert_eq!(f, face, "face {face} at ({a}, {b}) read back on face {f}");
                assert!((a2 - a).abs() < 1e-5 && (b2 - b).abs() < 1e-5, "face {face}: ({a}, {b}) came back ({a2}, {b2})");
            }
        }
    }

    /// Every key a script can read can be written, and reads back what was
    /// written (inside the key's range).
    #[test]
    fn every_number_key_reads_back_what_was_written() {
        for key in CLOUD_NUMBER_KEYS {
            let mut c = CloudLayer::default();
            let want = match *key {
                "coverageChannel" => 3.0,
                "shapeOctaves" => 2.0,
                "lightSteps" => 7.0,
                "top" => 9000.0,
                "mapSizeX" | "mapSizeZ" => 250.0,
                // A switch reads back as 0 or 1; 0 is the other way from the default.
                "mapTile" | "autoAdvance" => 0.0,
                _ => 0.5,
            };
            assert!(c.set_number(key, want), "{key} could not be written");
            let got = c.number(key).unwrap_or_else(|| panic!("{key} could not be read"));
            let expect = want;
            assert!((got - expect).abs() < 1e-6, "{key}: wrote {want}, read {got}");
        }
        assert!(!CloudLayer::default().set_number("nonesuch", 1.0));
    }

    /// The engine advances a layer's wind and boil only when it drives them.
    #[test]
    fn a_layer_advances_only_while_the_engine_drives_it() {
        let mut c = CloudLayer { wind: [2.0, 0.0, -1.0], evolution: 0.5, ..Default::default() };
        c.advance(2.0);
        assert_eq!(c.offset, [4.0, 0.0, -2.0]);
        assert_eq!(c.phase, 1.0);
        c.auto_advance = false;
        c.advance(2.0);
        assert_eq!(c.offset, [4.0, 0.0, -2.0], "a layer the game drives was moved by the engine");
    }
}
