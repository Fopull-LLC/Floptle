//! The scene and project model on disk: RON documents over the ECS.
//!
//! A scene is a list of nodes (each a `Transform`, a name and some `Matter`)
//! plus a render config, written as RON a person can edit. `glam` and
//! `Transform` carry no `serde` and mix `f64` with `f32`, so the documents here
//! use plain arrays and convert at the `World` boundary. `spawn_into` loads a
//! document into a `World`; `to_doc` snapshots a `World` back out. The editor's
//! Save and Open are that round trip.

use std::path::Path;

use floptle_core::math::{DVec3, Quat, Vec3};
use floptle_core::transform::Transform;
use floptle_core::{
    AoMode, BodyKind, GravityMode, Light, Material, Matter, Name, RigidBody, ScreenShader,
    ScriptInst, Scripts,
    Shape, World,
};
use serde::{Deserialize, Serialize};

pub mod anim;
pub mod portable;
pub mod strict;
pub use anim::{
    key_mode_at, load_anim_clip, load_anim_controller, move_key_mode, same_key_time, save_anim_clip,
    save_anim_controller, set_key_mode, AnimChannelDoc, AnimInterpDoc, AnimKeyModeDoc,
    AnimClipDoc, AnimControllerDoc, AnimCullingDoc, AnimEventDoc, AnimLayerDoc, AnimPropTrackDoc, AnimPropValueDoc,
    load_sprite_anim, save_sprite_anim, AnimStateDoc, AnimTrackDoc3, AnimTrackDoc4,
    AnimTransitionDoc, SpriteAnimDoc, SpriteAnimFrameDoc, SpriteFrameDoc, ANIM_CLIP_EXT,
    ANIM_CTL_EXT, SPRITE_ANIM_EXT, SPRITE_COMPONENT, SPRITE_FIELD,
};
pub mod vfx;
pub use vfx::{
    load_vfx_effect, migrate_vfx_effect_file, save_vfx_effect, VfxBlendDoc, VfxBurstDoc, VfxClipDoc, VfxCurveDoc,
    VfxEffectDoc, VfxEmitDoc, VfxEndDoc, VfxExtrapolateDoc, VfxFlipModeDoc, VfxFlipbookDoc,
    VfxCollideDoc, VfxForceDoc, VfxGravityDoc, VfxInterpDoc, VfxKeyDoc, VfxLaneDoc, VfxLaneTargetDoc,
    VfxLifetimeScaleDoc, VfxOrientDoc, VfxPlaybackDoc, VfxPropDoc, VfxRenderDoc, VfxShapeDoc,
    VfxSpaceDoc, VfxTrackDoc, VfxTrailDoc, VfxValueDoc,
    VFX_EXT,
};

/// A prefab asset (`*.prefab.ron`): a reusable node subtree in the same flat
/// `Vec<NodeDoc>` format the editor's node clipboard uses — `parent` is an
/// index into the list (`None` = a root), children carry local transforms.
pub const PREFAB_EXT: &str = ".prefab.ron";

/// A whole scene: a name, its lighting (the mandatory Lighting node), and the
/// nodes in it. Project-wide render settings live separately in [`ProjectConfigDoc`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SceneDoc {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub lighting: LightDoc,
    #[serde(default)]
    pub nodes: Vec<NodeDoc>,
}

/// A bone/sub-object attachment of a node to its parent Mesh (see
/// [`floptle_core::BoneAttach`]). The target is the node's serialized `parent`; only
/// the bone name + bone-local offset are stored here.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AttachmentDoc {
    #[serde(default)]
    pub bone: String,
    #[serde(default)]
    pub offset: TransformDoc,
}

/// A sprite's mask ([`NodeDoc::mask`]): the node it is clipped by, by id.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaskDoc {
    pub by: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
}

/// One node = one entity's authored data.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeDoc {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub transform: TransformDoc,
    #[serde(default)]
    pub matter: MatterDoc,
    #[serde(default)]
    pub scripts: Vec<ScriptDoc>,
    /// The node's material (surface look). `None` = the engine's default look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material: Option<MaterialDoc>,
    /// Per-sub-object material overrides on a Mesh node: object name (or, for a
    /// flattened model, material name) ⏵ that part's material. See
    /// [`floptle_core::ObjectMaterials`]. Empty = none (old scenes untouched).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub object_materials: std::collections::BTreeMap<String, MaterialDoc>,
    /// A colour multiplied over everything this node draws — see
    /// [`floptle_core::Tint`]. `None` = no tint, so a scene that never set
    /// one keeps its bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint: Option<[f32; 4]>,
    /// The same Tint's additive fresnel edge: `(r, g, b, strength)`.
    ///
    /// Its own field rather than four more numbers on `tint`, because `tint` is
    /// a fixed-width 4-tuple that hundreds of scenes already spell exactly that
    /// way — widening it would rewrite every one of them, and a scene that only
    /// tints a colour still writes the byte-identical line it always did. Both
    /// fields land on the one [`floptle_core::Tint`] component.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint_rim: Option<[f32; 4]>,
    /// The same Tint's ambient multiplier — see [`floptle_core::Tint::ambient`].
    /// `None` = 1.0, the room's own ambient.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint_ambient: Option<f32>,
    /// A physics rigidbody on this node (`None` = not a physics body).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rigidbody: Option<RigidBodyDoc>,
    /// Puts the node on Kepler rails + makes it an inverse-square gravity
    /// source (solar demo S2). See [`floptle_core::CelestialBody`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub celestial: Option<CelestialBodyDoc>,
    /// Marks a Mesh node as a static walkable collider (its triangles collide at Play).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mesh_collider: bool,
    /// Switched off: no draw, no collision, no scripts — for this node and everything
    /// under it. Stored inverted (`disabled`, skipped when false), so the common
    /// case adds nothing to a scene file and a scene that says nothing means "on".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// Stable key for this node's vertex paint, if it has any. The colors themselves
    /// live in `<project>/paint/<scene>.vpaint` — per-vertex arrays don't belong in a
    /// scene `.ron`, the same call terrain fields make.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paint: Option<u32>,
    /// Texture-paint id (the node carries a hand-painted texture) — its images live in the
    /// editor's store keyed by this stable id, exactly like `paint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tex_paint: Option<u32>,
    /// On-demand terrain genspec (RON `PlanetFill`) — this Terrain node's field
    /// generates from it when first approached instead of loading a `.cfield`.
    /// See [`floptle_core::TerrainGen`] (G2 galaxy streaming).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terrain_gen: Option<String>,
    /// Paint finer than the voxels: 2 or 4 cells a voxel side, on a Terrain
    /// node. See [`floptle_core::TerrainFinePaint`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terrain_fine_paint: Option<u8>,
    /// The "collidable" switch: a static collider auto-shaped from this node's geometry
    /// (no dynamic rigidbody needed). See [`floptle_core::Collidable`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collidable: bool,
    /// Makes the collidable a trigger: bodies pass through, overlap fires the
    /// `onTriggerEnter/Stay/Exit` hooks. See [`floptle_core::Trigger`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trigger: bool,
    /// Keeps this node out of every navmesh bake, whatever else it is. See
    /// [`floptle_core::NavMeshExclude`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nav_exclude: bool,
    /// Whether the node's geometry is drawn (default true). See [`floptle_core::Visible`].
    /// Only the rare hidden node serializes this.
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub visible: bool,
    /// Whether the node's collider casts sun shadows as a proxy occluder (default
    /// true). See [`floptle_core::CastShadow`]; only an opted-out node serializes this.
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub cast_shadow: bool,
    /// How slippery the node's surface is; see [`floptle_core::SurfaceFriction`].
    /// `None` (and so absent from the file) grips as every surface always did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface_friction: Option<f32>,
    /// Animation controller asset key on this node (`None` = no controller).
    /// See [`floptle_core::AnimController`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anim_controller: Option<String>,
    /// Particle effect on this node (`None` = no particle system).
    /// See [`floptle_core::ParticleSystem`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub particles: Option<ParticleSystemDoc>,
    /// Spring bones on this rigged mesh (`None` = none).
    /// See [`floptle_core::SpringBones`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spring_bones: Option<SpringBonesDoc>,
    /// A volumetric cloud layer on this node (`None` = none).
    /// See [`floptle_core::CloudLayer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_layer: Option<CloudLayerDoc>,
    /// A stable identity for this node **within this scene**, allocated on save
    /// and never reused. What [`NodeDoc::parent_id`] points at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    /// This node's parent, by [`NodeDoc::id`]: the authoritative link, used
    /// over [`NodeDoc::parent`] whenever present.
    ///
    /// A positional index names a position, not a node. Insert or remove any
    /// node ahead of it and it points at a different node, the file still
    /// loads, and nothing warns. An id survives every reorder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<u32>,
    /// Index (into this scene's `nodes`) of this node's parent — its transform is
    /// local to it. `None` = a root node. The transform is local either way.
    ///
    /// **Legacy.** Still written so older engines can read new scenes, and still
    /// honoured when `parent_id` is absent, but [`NodeDoc::parent_id`] wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<usize>,
    /// Bone/sub-object of the parent Mesh this node rides (`None` = a plain child).
    /// The node's `transform` is serialized stable (identity) when attached, since
    /// its live transform is a derived pose value re-computed on load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentDoc>,
    /// The "Networked" component: how this node replicates in a multiplayer
    /// session (`None` = local-only). See [`floptle_core::Replicated`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<ReplicatedDoc>,
    /// A game-UI layer root on this node (docs/ui-make.md §3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_layer: Option<floptle_ui::UiLayer>,
    /// A game-UI element on this node (place/size/shape/text/image/stack).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<floptle_ui::ElementSpec>,
    /// A sound emitter on this node (`None` = silent). The component type is
    /// its own serialized form — see [`floptle_audio::AudioSource`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<floptle_audio::AudioSource>,
    /// The node's collision/query layer, by name (`None` = "Default"). Stored
    /// by name so reordering the project's layer list never re-layers a scene;
    /// unknown names fall back to Default at Play (the editor warns).
    /// See [`floptle_core::Layer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// Free-form string tags on this node (`node:hasTag` / `findTagged`).
    /// See [`floptle_core::Tags`]; only tagged nodes serialize this.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// What draws in front of what: the sorting layer's name and the order
    /// within it. `None` = the Default layer at order 0, which is every node
    /// that has not opted in — so this writes nothing to a scene that does not
    /// use it. See [`floptle_core::Sorting`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sorting: Option<(String, i32)>,
    /// How the node's place within its sorting layer is decided: `"y"` for
    /// Y-sorting, absent for the ordinary `order`. See [`floptle_core::SortMode`].
    ///
    /// Its own field rather than a third element of `sorting`: a longer tuple
    /// would not load older scenes, and a mode is meaningful on a node that says
    /// nothing else about sorting (Y-sorting on the Default layer is the
    /// ordinary top-down case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_mode: Option<String>,
    /// Per-axis parallax scroll factor. `None` = `(1, 1)`, which is no parallax
    /// and is every node that has not opted in — so this writes nothing to a
    /// scene that does not use it. See [`floptle_core::Parallax`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallax: Option<(f32, f32)>,
    /// How this (orthographic) Camera follows. `None` = it does not, which is
    /// every camera that has not opted in. See [`floptle_core::camera2d::Camera2D`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_2d: Option<Camera2DDoc>,
    /// A room for 2D cameras on this node (`None` = not a room, unless a
    /// camera's room tag makes it one). See [`floptle_core::camera_rooms::CameraRoom`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_room: Option<CameraRoomDoc>,
    /// A region whose contents the engine streams: its box, in the node's own
    /// frame (`None` = not a region). See [`floptle_core::StreamRegion`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_region: Option<StreamRegionDoc>,
    /// A joint holding this node's body to another node or to the world. See
    /// [`floptle_core::joint::Joint`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joint: Option<JointDoc>,
    /// Whether this node is on the 2D lighting path: `"auto"`, `"2d"` or
    /// `"3d"`. `None` = `auto`, which is every node that has not opted in, so
    /// this writes nothing to a scene that does not use 2D lighting.
    /// See [`floptle_core::Lit2D`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lit_2d: Option<String>,
    /// **Lights only.** The sorting layers this light reaches, by name. Empty —
    /// the default — means every layer. See [`floptle_core::Lighting2D`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub light_layers: Vec<String>,
    /// Whether this node blocks 2D light: `"auto"`, `"on"` or `"off"`.
    /// `None` = `auto`. See [`floptle_core::Cast2D`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_2d: Option<String>,
    /// **Sprites only.** Clip this sprite by another node's picture: the
    /// node whose [`NodeDoc::id`] is `by`, kept where that picture is opaque
    /// or, with `cut`, where it is clear. See [`floptle_core::SpriteMask`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask: Option<MaskDoc>,
    /// **Lights only.** Full brightness out to this radius before the ramp
    /// starts. `None` = 0, which is every light written before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_inner: Option<f32>,
    /// **Lights only.** The exponent of that ramp. `None` = 2, the curve every
    /// light has always had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_falloff: Option<f32>,
    /// **Lights only.** Whether casters stop this light. `None` = yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_shadows: Option<bool>,
    /// **Lights only.** A 2D sun, lighting from one direction. `None` = no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_sun: Option<bool>,
    /// **Lights only.** How dark its 2D shadows are, 0 to 1. `None` = 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_shadow_strength: Option<f32>,
    /// **Lights only.** Its height above the plane for normal maps. `None` =
    /// a third of its range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_height: Option<f32>,
    /// **Lights only.** Sky light through a window: colour and direction
    /// from the scene's 2D sun. `None` = no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_follow_sun: Option<bool>,
}

/// Serializable replication settings, mirroring [`floptle_core::Replicated`].
/// The runtime `owner`/`NetId` are session state, not authored — they are
/// not serialized.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct ReplicatedDoc {
    /// true = the owner-client predicts this node (its own avatar);
    /// false = plain server-authoritative replication (the default).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub predicted: bool,
    /// true = every peer simulates this node every tick from the session input
    /// set, rolling back on a mispredict (`ReplicationMode::Rollback`).
    ///
    /// A separate flag rather than turning `predicted` into an enum, so every
    /// scene written before rollback existed still loads unchanged. Rollback
    /// wins if both are somehow set — it is the stronger claim, and silently
    /// picking the weaker one would be a desync nobody could see in the file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rollback: bool,
    /// Sync position/rotation (default true).
    #[serde(default = "true_bool")]
    pub transform: bool,
    /// Sync velocity too (default false).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub physics: bool,
    /// Sync the Animation Controller's playback (default true; off =
    /// client-sided animator).
    #[serde(default = "true_bool")]
    pub animator: bool,
    /// Smooth remote entities between snapshots (default true).
    #[serde(default = "true_bool")]
    pub interp: bool,
    /// Remote-render delay in gameplay ticks (default 6 ≈ 100 ms @ 60 Hz).
    #[serde(default = "default_interp_delay", skip_serializing_if = "is_default_interp_delay")]
    pub interp_delay: u8,
    /// Never interest-culled — replicated to every client wherever they are
    /// (default false).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub always_relevant: bool,
}

fn default_interp_delay() -> u8 {
    floptle_core::Replicated::DEFAULT_INTERP_DELAY
}
fn is_default_interp_delay(d: &u8) -> bool {
    *d == floptle_core::Replicated::DEFAULT_INTERP_DELAY
}

impl ReplicatedDoc {
    pub fn to_component(&self) -> floptle_core::Replicated {
        floptle_core::Replicated {
            mode: if self.rollback {
                floptle_core::ReplicationMode::Rollback
            } else if self.predicted {
                floptle_core::ReplicationMode::Predicted
            } else {
                floptle_core::ReplicationMode::Authority
            },
            owner: None, // session state, assigned at runtime
            transform: self.transform,
            physics: self.physics,
            animator: self.animator,
            interp: self.interp,
            interp_delay: self.interp_delay,
            always_relevant: self.always_relevant,
        }
    }

    pub fn from_component(r: &floptle_core::Replicated) -> Self {
        Self {
            predicted: r.mode == floptle_core::ReplicationMode::Predicted,
            rollback: r.mode == floptle_core::ReplicationMode::Rollback,
            transform: r.transform,
            physics: r.physics,
            animator: r.animator,
            interp: r.interp,
            interp_delay: r.interp_delay,
            always_relevant: r.always_relevant,
        }
    }
}

/// What a [`CloudLayerDoc`] fills; see [`floptle_core::CloudGeometry`].
/// New variants go at the END (postcard numbers them by position).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CloudGeometryDoc {
    Sphere,
    #[default]
    Plane,
}

/// What a [`CloudLayerDoc`]'s altitudes are in; see [`floptle_core::CloudUnits`].
/// New variants go at the END.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CloudUnitsDoc {
    #[default]
    Metres,
    Atmosphere,
}

/// Serializable volumetric cloud layer, mirroring [`floptle_core::CloudLayer`].
/// Every field left out takes the component's default, so a hand-written
/// layer can name only what it changes; `version` is 1.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct CloudLayerDoc {
    pub version: u32,
    pub geometry: CloudGeometryDoc,
    pub body: String,
    pub radius: f64,
    pub bottom: f64,
    pub top: f64,
    pub units: CloudUnitsDoc,
    pub size: [f64; 2],
    pub edge_fade: f64,
    pub map: String,
    pub map_origin: [f64; 2],
    pub map_size: [f64; 2],
    pub map_tile: bool,
    pub coverage_channel: u8,
    pub coverage_remap: [f32; 2],
    pub type_remap: [f32; 2],
    pub density_remap: [f32; 2],
    pub coverage: f32,
    pub type_bias: f32,
    pub weather_scale: f32,
    pub wind: [f32; 3],
    pub evolution: f32,
    pub offset: [f64; 3],
    pub phase: f64,
    pub auto_advance: bool,
    pub shape_scale: f32,
    pub shape_octaves: u8,
    pub detail_scale: f32,
    pub detail_strength: f32,
    pub curl: f32,
    pub density: f32,
    pub edge_sharpness: f32,
    pub bottom_flatness: f32,
    pub forward_g: f32,
    pub back_g: f32,
    pub lobe_mix: f32,
    pub silver_lining: f32,
    pub silver_spread: f32,
    pub absorption: f32,
    pub scattering: f32,
    pub powder: f32,
    pub multi_scatter: f32,
    pub ambient_top: [f32; 3],
    pub ambient_bottom: [f32; 3],
    pub tint: [f32; 3],
    pub darkness: f32,
    pub light_steps: u8,
    pub light_distance: f32,
    pub max_distance: f32,
}

impl Default for CloudLayerDoc {
    fn default() -> Self {
        Self::from_component(&floptle_core::CloudLayer::default())
    }
}

impl CloudLayerDoc {
    pub fn to_component(&self) -> floptle_core::CloudLayer {
        let mut c = floptle_core::CloudLayer {
            geometry: match self.geometry {
                CloudGeometryDoc::Sphere => floptle_core::CloudGeometry::Sphere,
                CloudGeometryDoc::Plane => floptle_core::CloudGeometry::Plane,
            },
            body: self.body.clone(),
            radius: self.radius,
            bottom: self.bottom,
            top: self.top,
            units: match self.units {
                CloudUnitsDoc::Metres => floptle_core::CloudUnits::Metres,
                CloudUnitsDoc::Atmosphere => floptle_core::CloudUnits::Atmosphere,
            },
            size: self.size,
            edge_fade: self.edge_fade,
            map: self.map.clone(),
            map_origin: self.map_origin,
            map_size: self.map_size,
            map_tile: self.map_tile,
            coverage_channel: self.coverage_channel,
            coverage_remap: self.coverage_remap,
            type_remap: self.type_remap,
            density_remap: self.density_remap,
            coverage: self.coverage,
            type_bias: self.type_bias,
            weather_scale: self.weather_scale,
            wind: self.wind,
            evolution: self.evolution,
            offset: self.offset,
            phase: self.phase,
            auto_advance: self.auto_advance,
            shape_scale: self.shape_scale,
            shape_octaves: self.shape_octaves,
            detail_scale: self.detail_scale,
            detail_strength: self.detail_strength,
            curl: self.curl,
            density: self.density,
            edge_sharpness: self.edge_sharpness,
            bottom_flatness: self.bottom_flatness,
            forward_g: self.forward_g,
            back_g: self.back_g,
            lobe_mix: self.lobe_mix,
            silver_lining: self.silver_lining,
            silver_spread: self.silver_spread,
            absorption: self.absorption,
            scattering: self.scattering,
            powder: self.powder,
            multi_scatter: self.multi_scatter,
            ambient_top: self.ambient_top,
            ambient_bottom: self.ambient_bottom,
            tint: self.tint,
            darkness: self.darkness,
            light_steps: self.light_steps,
            light_distance: self.light_distance,
            max_distance: self.max_distance,
        };
        c.clamp();
        c
    }

    pub fn from_component(c: &floptle_core::CloudLayer) -> Self {
        Self {
            version: 1,
            geometry: match c.geometry {
                floptle_core::CloudGeometry::Sphere => CloudGeometryDoc::Sphere,
                floptle_core::CloudGeometry::Plane => CloudGeometryDoc::Plane,
            },
            body: c.body.clone(),
            radius: c.radius,
            bottom: c.bottom,
            top: c.top,
            units: match c.units {
                floptle_core::CloudUnits::Metres => CloudUnitsDoc::Metres,
                floptle_core::CloudUnits::Atmosphere => CloudUnitsDoc::Atmosphere,
            },
            size: c.size,
            edge_fade: c.edge_fade,
            map: c.map.clone(),
            map_origin: c.map_origin,
            map_size: c.map_size,
            map_tile: c.map_tile,
            coverage_channel: c.coverage_channel,
            coverage_remap: c.coverage_remap,
            type_remap: c.type_remap,
            density_remap: c.density_remap,
            coverage: c.coverage,
            type_bias: c.type_bias,
            weather_scale: c.weather_scale,
            wind: c.wind,
            evolution: c.evolution,
            offset: c.offset,
            phase: c.phase,
            auto_advance: c.auto_advance,
            shape_scale: c.shape_scale,
            shape_octaves: c.shape_octaves,
            detail_scale: c.detail_scale,
            detail_strength: c.detail_strength,
            curl: c.curl,
            density: c.density,
            edge_sharpness: c.edge_sharpness,
            bottom_flatness: c.bottom_flatness,
            forward_g: c.forward_g,
            back_g: c.back_g,
            lobe_mix: c.lobe_mix,
            silver_lining: c.silver_lining,
            silver_spread: c.silver_spread,
            absorption: c.absorption,
            scattering: c.scattering,
            powder: c.powder,
            multi_scatter: c.multi_scatter,
            ambient_top: c.ambient_top,
            ambient_bottom: c.ambient_bottom,
            tint: c.tint,
            darkness: c.darkness,
            light_steps: c.light_steps,
            light_distance: c.light_distance,
            max_distance: c.max_distance,
        }
    }
}

/// Serializable spring bones, mirroring [`floptle_core::SpringBones`].
///
/// `version` is 1. It is written so a later change to what a field means
/// can be told apart on load, as every format here should be able to.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpringBonesDoc {
    #[serde(default = "spring_doc_version")]
    pub version: u32,
    #[serde(default)]
    pub chains: Vec<SpringChainDoc>,
    #[serde(default)]
    pub colliders: Vec<SpringColliderDoc>,
    #[serde(default = "spring_default_gravity")]
    pub gravity: [f32; 3],
}

fn spring_doc_version() -> u32 {
    1
}

fn spring_default_gravity() -> [f32; 3] {
    [0.0, -9.81, 0.0]
}

/// One chain of [`SpringBonesDoc`]; see [`floptle_core::SpringChainSpec`].
/// A field left out takes the component's default.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct SpringChainDoc {
    pub name: String,
    pub root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    pub length: u8,
    pub stiffness: f32,
    pub gravity: f32,
    pub drag: f32,
    pub max_angle: f32,
    pub hit_radius: f32,
    pub root_stiffness: f32,
    pub enabled: bool,
}

impl Default for SpringChainDoc {
    fn default() -> Self {
        Self::from_spec(&floptle_core::SpringChainSpec::default())
    }
}

impl SpringChainDoc {
    fn from_spec(c: &floptle_core::SpringChainSpec) -> Self {
        Self {
            name: c.name.clone(),
            root: c.root.clone(),
            end: c.end.clone(),
            length: c.length,
            stiffness: c.stiffness,
            gravity: c.gravity,
            drag: c.drag,
            max_angle: c.max_angle,
            hit_radius: c.hit_radius,
            root_stiffness: c.root_stiffness,
            enabled: c.enabled,
        }
    }
}

/// One collider of [`SpringBonesDoc`]; see [`floptle_core::SpringColliderSpec`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpringColliderDoc {
    pub bone: String,
    #[serde(default)]
    pub offset: [f32; 3],
    pub radius: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<[f32; 3]>,
}

impl SpringBonesDoc {
    pub fn to_component(&self) -> floptle_core::SpringBones {
        floptle_core::SpringBones {
            chains: self
                .chains
                .iter()
                .map(|c| floptle_core::SpringChainSpec {
                    name: c.name.clone(),
                    root: c.root.clone(),
                    end: c.end.clone(),
                    length: c.length,
                    stiffness: c.stiffness,
                    gravity: c.gravity,
                    drag: c.drag,
                    max_angle: c.max_angle,
                    hit_radius: c.hit_radius,
                    root_stiffness: c.root_stiffness,
                    enabled: c.enabled,
                })
                .collect(),
            colliders: self
                .colliders
                .iter()
                .map(|c| floptle_core::SpringColliderSpec { bone: c.bone.clone(), offset: c.offset, radius: c.radius, end: c.end })
                .collect(),
            gravity: self.gravity,
        }
    }

    pub fn from_component(s: &floptle_core::SpringBones) -> Self {
        Self {
            version: spring_doc_version(),
            chains: s.chains.iter().map(SpringChainDoc::from_spec).collect(),
            colliders: s
                .colliders
                .iter()
                .map(|c| SpringColliderDoc { bone: c.bone.clone(), offset: c.offset, radius: c.radius, end: c.end })
                .collect(),
            gravity: s.gravity,
        }
    }
}

/// Serializable particle-system component, mirroring [`floptle_core::ParticleSystem`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ParticleSystemDoc {
    /// Effect asset key: project-relative path without extension (`vfx/360Slash`).
    #[serde(default)]
    pub asset: String,
    #[serde(default = "true_bool")]
    pub play_on_start: bool,
}

impl ParticleSystemDoc {
    pub fn to_component(&self) -> floptle_core::ParticleSystem {
        floptle_core::ParticleSystem {
            asset: self.asset.clone(),
            play_on_start: self.play_on_start,
        }
    }

    pub fn from_component(p: &floptle_core::ParticleSystem) -> Self {
        Self { asset: p.asset.clone(), play_on_start: p.play_on_start }
    }
}

/// Serializable physics rigidbody, mirroring [`floptle_core::RigidBody`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RigidBodyDoc {
    /// true = capsule (legacy field; ignored when `boxed` is set).
    #[serde(default)]
    pub capsule: bool,
    /// true = box (sized by `half_extents`). Takes priority over `capsule`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub boxed: bool,
    /// How the body simulates: `Dynamic` (default, omitted), `Kinematic`
    /// (transform-driven, pushes dynamic bodies), or `Static` (a baked
    /// immovable collider — no body at all). See [`floptle_core::BodyMode`].
    #[serde(default, skip_serializing_if = "is_dynamic")]
    pub mode: BodyModeDoc,
    #[serde(default = "half_f32")]
    pub radius: f32,
    #[serde(default = "two_f32")]
    pub height: f32,
    #[serde(default = "half3_f32")]
    pub half_extents: [f32; 3],
    /// true = a 2D polygon body, its corners in `outline`. Takes priority
    /// over `boxed` and `capsule`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub polygon: bool,
    /// A polygon body's corners, local to the node. Saved even while the
    /// body is another kind, so switching back finds the outline again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<[f32; 2]>,
    /// The solver turns the body. Off when absent, so a scene written before
    /// bodies could turn keeps every body upright.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rotates: bool,
    #[serde(default)]
    pub restitution: f32,
    #[serde(default = "frict_f32")]
    pub friction: f32,
    /// Steepest standable surface, degrees. Omitted at its 60° default, so
    /// every scene written before it existed loads meaning exactly what it did.
    #[serde(default = "slope_limit_f32", skip_serializing_if = "is_default_slope")]
    pub slope_limit: f32,
    /// The feet pull the capsule down onto the ground it walks over
    /// (`RigidBody::ground_snap`). Omitted while on, its default, so every
    /// scene written before it existed loads with the snap it always had.
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub ground_snap: bool,
    #[serde(default = "true_bool")]
    pub gravity: bool,
    #[serde(default)]
    pub lock_pos: [bool; 3],
    /// 2D: keep the body in the XY plane (`RigidBody::two_d`).
    #[serde(default)]
    pub two_d: bool,
    #[serde(default)]
    pub lock_rot: [bool; 3],
    /// Tilt the node so local +Y tracks −gravity (radial-planet characters).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub align_up: bool,
    /// Mass (a shape's share inside an assembly compound).
    #[serde(default = "one_f32", skip_serializing_if = "is_one")]
    pub mass: f32,
    /// Root of a compound assembly built from descendant RigidBody shapes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub assembly: bool,
    /// Pushbox-only: the solver never resolves this body's contacts — it
    /// integrates its velocity and nothing else. The rollback profile
    /// (`docs/multiplayer.md` §3). Omitted when off, so every scene
    /// that predates it loads unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pushbox_only: bool,
    /// true = the body is shaped by the node's own mesh (`BodyKind::Mesh`).
    /// Takes priority over every other shape flag. Omitted when off, so a
    /// scene written before it loads unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mesh: bool,
}

fn is_one(v: &f32) -> bool {
    *v == 1.0
}

fn true_bool() -> bool {
    true
}
/// `skip_serializing_if` predicate: omit a bool that's at its `true` default.
fn is_true(b: &bool) -> bool {
    *b
}

/// Serializable [`floptle_core::BodyMode`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BodyModeDoc {
    #[default]
    Dynamic,
    Kinematic,
    Static,
}

fn is_dynamic(m: &BodyModeDoc) -> bool {
    *m == BodyModeDoc::Dynamic
}

impl BodyModeDoc {
    fn to_mode(self) -> floptle_core::BodyMode {
        match self {
            BodyModeDoc::Dynamic => floptle_core::BodyMode::Dynamic,
            BodyModeDoc::Kinematic => floptle_core::BodyMode::Kinematic,
            BodyModeDoc::Static => floptle_core::BodyMode::Static,
        }
    }
    fn from_mode(m: floptle_core::BodyMode) -> Self {
        match m {
            floptle_core::BodyMode::Dynamic => BodyModeDoc::Dynamic,
            floptle_core::BodyMode::Kinematic => BodyModeDoc::Kinematic,
            floptle_core::BodyMode::Static => BodyModeDoc::Static,
        }
    }
}
fn half_f32() -> f32 {
    0.5
}
fn two_f32() -> f32 {
    2.0
}
fn half3_f32() -> [f32; 3] {
    [0.5, 0.5, 0.5]
}
fn frict_f32() -> f32 {
    0.3
}
fn slope_limit_f32() -> f32 {
    60.0
}
fn is_default_slope(v: &f32) -> bool {
    *v == 60.0
}

impl RigidBodyDoc {
    pub fn to_rigidbody(&self) -> RigidBody {
        RigidBody {
            kind: if self.mesh {
                BodyKind::Mesh
            } else if self.polygon {
                BodyKind::Polygon
            } else if self.boxed {
                BodyKind::Box
            } else if self.capsule {
                BodyKind::Capsule
            } else {
                BodyKind::Sphere
            },
            mode: self.mode.to_mode(),
            radius: self.radius,
            height: self.height,
            half_extents: self.half_extents,
            outline: floptle_core::outline::Outline::convex(&self.outline),
            rotates: self.rotates,
            restitution: self.restitution,
            friction: self.friction,
            slope_limit: self.slope_limit.clamp(0.0, 90.0),
            ground_snap: self.ground_snap,
            gravity: self.gravity,
            lock_pos: self.lock_pos,
            lock_rot: self.lock_rot,
            two_d: self.two_d,
            align_up: self.align_up,
            mass: self.mass,
            assembly: self.assembly,
            pushbox_only: self.pushbox_only,
        }
    }
    pub fn from_rigidbody(rb: &RigidBody) -> Self {
        Self {
            capsule: rb.kind == BodyKind::Capsule,
            boxed: rb.kind == BodyKind::Box,
            mode: BodyModeDoc::from_mode(rb.mode),
            radius: rb.radius,
            height: rb.height,
            half_extents: rb.half_extents,
            polygon: rb.kind == BodyKind::Polygon,
            outline: rb.outline.points().to_vec(),
            rotates: rb.rotates,
            restitution: rb.restitution,
            friction: rb.friction,
            slope_limit: rb.slope_limit,
            ground_snap: rb.ground_snap,
            gravity: rb.gravity,
            lock_pos: rb.lock_pos,
            lock_rot: rb.lock_rot,
            two_d: rb.two_d,
            align_up: rb.align_up,
            mass: rb.mass,
            assembly: rb.assembly,
            pushbox_only: rb.pushbox_only,
            mesh: rb.kind == BodyKind::Mesh,
        }
    }
}

/// Serializable [`floptle_core::joint::Joint`]: what a scene saves of a joint.
/// Each setting is written only when it differs from a new joint's, so a
/// scene says what was chosen and nothing else. Whether it has broken, and
/// a script's target, are play state and not saved.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct JointDoc {
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub other: String,
    #[serde(skip_serializing_if = "is_zero3")]
    pub anchor: [f32; 3],
    #[serde(skip_serializing_if = "is_zero3")]
    pub other_anchor: [f32; 3],
    pub axis: [f32; 3],
    pub length: f32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub limit: bool,
    pub min: f32,
    pub max: f32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub motor: bool,
    pub motor_speed: f32,
    pub max_force: f32,
    pub stiffness: f32,
    pub damping: f32,
    /// A wheel's suspension in real units (`Joint::spring_rate`); 0, and
    /// not written, unless set.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub spring_rate: f32,
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub damper_bump: f32,
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub damper_rebound: f32,
    pub break_force: f32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub collide_connected: bool,
}

impl Default for JointDoc {
    fn default() -> Self {
        Self::from(&floptle_core::joint::Joint::default())
    }
}

impl From<&floptle_core::joint::Joint> for JointDoc {
    fn from(j: &floptle_core::joint::Joint) -> Self {
        Self {
            kind: j.kind.name().to_string(),
            other: j.other.clone(),
            anchor: j.anchor,
            other_anchor: j.other_anchor,
            axis: j.axis,
            length: j.length,
            limit: j.limit,
            min: j.min,
            max: j.max,
            motor: j.motor,
            motor_speed: j.motor_speed,
            max_force: j.max_force,
            stiffness: j.stiffness,
            damping: j.damping,
            spring_rate: j.spring_rate,
            damper_bump: j.damper_bump,
            damper_rebound: j.damper_rebound,
            break_force: j.break_force,
            collide_connected: j.collide_connected,
        }
    }
}

impl From<&JointDoc> for floptle_core::joint::Joint {
    fn from(d: &JointDoc) -> Self {
        Self {
            kind: floptle_core::joint::JointKind::parse(&d.kind).unwrap_or_default(),
            other: d.other.clone(),
            anchor: d.anchor,
            other_anchor: d.other_anchor,
            axis: d.axis,
            length: d.length,
            limit: d.limit,
            min: d.min,
            max: d.max,
            motor: d.motor,
            motor_speed: d.motor_speed,
            max_force: d.max_force,
            stiffness: d.stiffness,
            damping: d.damping,
            spring_rate: d.spring_rate.max(0.0),
            damper_bump: d.damper_bump.max(0.0),
            damper_rebound: d.damper_rebound.max(0.0),
            break_force: d.break_force,
            collide_connected: d.collide_connected,
            ..Default::default()
        }
    }
}

/// Serializable 2D camera behaviour, mirroring
/// [`floptle_core::camera2d::Camera2D`] — the saved half of it.
///
/// The live half (where the follow has got to, and any shake in progress) is
/// absent: a scene records the *rule*, and a camera that reloaded
/// mid-shake would be recording a moment.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Camera2DDoc {
    /// Name of the node to follow. Empty = none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub follow: String,
    /// Seconds to close the gap; `0` snaps.
    #[serde(default = "default_smoothing")]
    pub smoothing: f32,
    /// Half-size of the box the target moves in before the camera does.
    #[serde(default, skip_serializing_if = "is_zero2")]
    pub dead_zone: (f32, f32),
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub limits_on: bool,
    #[serde(default, skip_serializing_if = "is_zero2")]
    pub limit_min: (f32, f32),
    #[serde(default, skip_serializing_if = "is_zero2")]
    pub limit_max: (f32, f32),
    /// Land the drawn camera on a whole pixel of this many per world unit;
    /// `0` = off. See `Camera2D::pixel_snap`.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub pixel_snap: f32,
    /// How far to lead the target per axis; `(0, 0)` = off.
    #[serde(default, skip_serializing_if = "is_zero2")]
    pub look_ahead: (f32, f32),
    /// Nodes with this tag are rooms the camera keeps to. Empty = off.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub room_tag: String,
    /// Pixel-perfect zoom: the art's pixels per unit. `0` = off.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub art_pixels: f32,
    /// Zoom in when the view is too big for the part of a section the target
    /// is in. See `Camera2D::auto_zoom`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_zoom: bool,
    /// How the camera crosses between sections: `glide`, `cut`, `cover`,
    /// `move` or `reveal`. Empty = `glide`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transition: String,
    /// Seconds a transition takes; absent = the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_seconds: Option<f32>,
    /// The colour a cover or reveal fills the screen with; absent = black.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_color: Option<[f32; 4]>,
    /// The transition for particular pairs of sections.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transition_rules: Vec<TransitionRuleDoc>,
}

/// One pair of sections and the transition between them. See
/// [`floptle_core::camera_rooms::TransitionRule`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct TransitionRuleDoc {
    /// A section's name, or `*` for any.
    #[serde(default)]
    pub a: String,
    #[serde(default)]
    pub b: String,
    /// `glide`, `cut`, `cover`, `move` or `reveal`.
    #[serde(default)]
    pub style: String,
    /// Seconds; `0` = the camera's own.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub seconds: f32,
}

/// A room for a 2D camera on this node. See
/// [`floptle_core::camera_rooms::CameraRoom`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct CameraRoomDoc {
    /// Width and height in the node's units; `(0, 0)` = the node's tile layers.
    #[serde(default, skip_serializing_if = "is_zero2")]
    pub size: (f32, f32),
    /// The section it belongs to; empty = a room on its own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub section: String,
}

/// `project.ron`'s `stream_regions`: how stream regions stream. Every field
/// may be left out (the engine's default).
///
/// ```ron
/// stream_regions: Some((near: (36, 26, 50), far: (48, 36, 60), linger: 3.0)),
/// ```
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StreamRegionsDoc {
    /// A region's contents come on once the gap between its box and a focus
    /// node is within this on every axis (units). Default 24 on each.
    #[serde(default = "StreamRegionsDoc::default_near")]
    pub near: [f32; 3],
    /// …and go off once that gap is beyond this for every focus, for
    /// `linger` seconds. Default 32 on each; never less than `near`.
    #[serde(default = "StreamRegionsDoc::default_far")]
    pub far: [f32; 3],
    /// Default 3 s.
    #[serde(default = "StreamRegionsDoc::default_linger")]
    pub linger: f32,
    /// Seconds of a focus's velocity looked ahead (default 0.5).
    #[serde(default = "StreamRegionsDoc::default_look_ahead")]
    pub look_ahead: f32,
    /// Regions the look that is not urgent switches a frame at most (default 4).
    #[serde(default = "StreamRegionsDoc::default_per_frame")]
    pub per_frame: u32,
    /// The tag of the focus nodes (default `"player"`).
    #[serde(default = "StreamRegionsDoc::default_focus_tag")]
    pub focus_tag: String,
    /// Seconds between the looks that are not urgent (default 0.1).
    #[serde(default = "StreamRegionsDoc::default_every")]
    pub every: f32,
    /// Stream at all (default true). Off: every region's contents stay on.
    #[serde(default = "StreamRegionsDoc::default_enabled")]
    pub enabled: bool,
}

impl StreamRegionsDoc {
    fn default_near() -> [f32; 3] {
        [24.0; 3]
    }
    fn default_far() -> [f32; 3] {
        [32.0; 3]
    }
    fn default_linger() -> f32 {
        3.0
    }
    fn default_look_ahead() -> f32 {
        0.5
    }
    fn default_per_frame() -> u32 {
        4
    }
    fn default_focus_tag() -> String {
        "player".into()
    }
    fn default_every() -> f32 {
        0.1
    }
    fn default_enabled() -> bool {
        true
    }
}

impl Default for StreamRegionsDoc {
    fn default() -> Self {
        Self {
            near: Self::default_near(),
            far: Self::default_far(),
            linger: Self::default_linger(),
            look_ahead: Self::default_look_ahead(),
            per_frame: Self::default_per_frame(),
            focus_tag: Self::default_focus_tag(),
            every: Self::default_every(),
            enabled: Self::default_enabled(),
        }
    }
}

/// A stream region's box, in the node's own frame: `stream_region: Some((min:
/// (-8, -6, -1), max: (8, 6, 1)))`. See [`floptle_core::StreamRegion`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct StreamRegionDoc {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl From<&floptle_core::camera_rooms::CameraRoom> for CameraRoomDoc {
    fn from(c: &floptle_core::camera_rooms::CameraRoom) -> Self {
        Self { size: (c.size[0], c.size[1]), section: c.section.clone() }
    }
}

impl From<&CameraRoomDoc> for floptle_core::camera_rooms::CameraRoom {
    fn from(d: &CameraRoomDoc) -> Self {
        Self { size: [d.size.0.max(0.0), d.size.1.max(0.0)], section: d.section.clone() }
    }
}

fn default_smoothing() -> f32 {
    0.15
}

fn is_zero4(v: &[f32; 4]) -> bool {
    v.iter().all(|x| *x == 0.0)
}

fn is_zero2(v: &(f32, f32)) -> bool {
    v.0 == 0.0 && v.1 == 0.0
}

impl Default for Camera2DDoc {
    fn default() -> Self {
        Self {
            follow: String::new(),
            smoothing: default_smoothing(),
            dead_zone: (0.0, 0.0),
            limits_on: false,
            limit_min: (0.0, 0.0),
            limit_max: (0.0, 0.0),
            pixel_snap: 0.0,
            look_ahead: (0.0, 0.0),
            room_tag: String::new(),
            art_pixels: 0.0,
            auto_zoom: false,
            transition: String::new(),
            transition_seconds: None,
            transition_color: None,
            transition_rules: Vec::new(),
        }
    }
}

impl From<&floptle_core::camera2d::Camera2D> for Camera2DDoc {
    fn from(c: &floptle_core::camera2d::Camera2D) -> Self {
        Self {
            follow: c.follow.clone(),
            smoothing: c.smoothing,
            dead_zone: (c.dead_zone[0], c.dead_zone[1]),
            limits_on: c.limits_on,
            limit_min: (c.limit_min[0], c.limit_min[1]),
            limit_max: (c.limit_max[0], c.limit_max[1]),
            pixel_snap: c.pixel_snap,
            look_ahead: (c.look_ahead[0], c.look_ahead[1]),
            room_tag: c.room_tag.clone(),
            art_pixels: c.art_pixels,
            auto_zoom: c.auto_zoom,
            transition: match c.transition {
                floptle_core::camera_rooms::TransitionStyle::Glide => String::new(),
                t => t.name().to_string(),
            },
            transition_seconds: (c.transition_seconds != floptle_core::camera2d::DEFAULT_TRANSITION_SECONDS)
                .then_some(c.transition_seconds),
            transition_color: (c.transition_color != [0.0, 0.0, 0.0, 1.0]).then_some(c.transition_color),
            transition_rules: c
                .transition_rules
                .iter()
                .map(|r| TransitionRuleDoc { a: r.a.clone(), b: r.b.clone(), style: r.style.name().to_string(), seconds: r.seconds })
                .collect(),
        }
    }
}

impl From<&Camera2DDoc> for floptle_core::camera2d::Camera2D {
    fn from(d: &Camera2DDoc) -> Self {
        floptle_core::camera2d::Camera2D {
            follow: d.follow.clone(),
            smoothing: d.smoothing,
            dead_zone: [d.dead_zone.0, d.dead_zone.1],
            limits_on: d.limits_on,
            limit_min: [d.limit_min.0, d.limit_min.1],
            limit_max: [d.limit_max.0, d.limit_max.1],
            pixel_snap: d.pixel_snap,
            look_ahead: [d.look_ahead.0, d.look_ahead.1],
            room_tag: d.room_tag.clone(),
            art_pixels: d.art_pixels,
            auto_zoom: d.auto_zoom,
            // A style this build does not know (written by a newer one) is a
            // glide: the camera still gets where it is going.
            transition: floptle_core::camera_rooms::TransitionStyle::parse(&d.transition).unwrap_or_default(),
            transition_seconds: d
                .transition_seconds
                .filter(|s| s.is_finite())
                .map_or(floptle_core::camera2d::DEFAULT_TRANSITION_SECONDS, |s| s.clamp(0.0, 30.0)),
            transition_color: d.transition_color.unwrap_or([0.0, 0.0, 0.0, 1.0]),
            transition_rules: d
                .transition_rules
                .iter()
                .map(|r| floptle_core::camera_rooms::TransitionRule {
                    a: r.a.clone(),
                    b: r.b.clone(),
                    style: floptle_core::camera_rooms::TransitionStyle::parse(&r.style).unwrap_or_default(),
                    seconds: if r.seconds.is_finite() { r.seconds.clamp(0.0, 30.0) } else { 0.0 },
                })
                .collect(),
            ..Default::default()
        }
    }
}

/// Serializable on-rails celestial body, mirroring [`floptle_core::CelestialBody`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CelestialBodyDoc {
    #[serde(default = "mu_default")]
    pub mu: f64,
    #[serde(default = "body_radius_default")]
    pub body_radius: f64,
    #[serde(default)]
    pub soi: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent: String,
    #[serde(default)]
    pub a: f64,
    #[serde(default)]
    pub e: f64,
    #[serde(default)]
    pub i: f64,
    #[serde(default)]
    pub lan: f64,
    #[serde(default)]
    pub arg_pe: f64,
    #[serde(default)]
    pub m0: f64,
    /// S8 atmosphere (black + height 0 = airless).
    #[serde(default, skip_serializing_if = "is_zero3")]
    pub atmo_color: [f32; 3],
    #[serde(default)]
    pub atmo_height: f64,
    #[serde(default = "one_f32")]
    pub atmo_density: f32,
    #[serde(default)]
    pub clouds: f32,
    /// The cloud deck's look: daylight colour, darkness (0..1), height as a
    /// share of the atmosphere. Each skips at the deck it has always been.
    #[serde(default = "white3", skip_serializing_if = "is_white3")]
    pub cloud_color: [f32; 3],
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cloud_darkness: f32,
    #[serde(default = "default_cloud_height", skip_serializing_if = "is_default_cloud_height")]
    pub cloud_height: f32,
    /// The star's aureole in this sky: spread and strength, multiples of natural.
    #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
    pub aureole_size: f32,
    #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
    pub aureole: f32,
    /// Star: irradiance at distance d = luminosity × 1e6 / d². 0 = not a star.
    #[serde(default)]
    pub luminosity: f32,
    #[serde(default = "default_star_color")]
    pub star_color: [f32; 3],
    /// Occlusion culling: solid-core radius geometry never pierces (0 = off).
    #[serde(default)]
    pub occluder_radius: f64,
    /// The least an automatic SOI reaches, in body radii.
    #[serde(default = "default_reach", skip_serializing_if = "is_default_reach")]
    pub reach: f64,
}

fn default_reach() -> f64 {
    floptle_core::frames::SMALL_BODY_REACH
}

fn is_default_reach(v: &f64) -> bool {
    *v == floptle_core::frames::SMALL_BODY_REACH
}

fn default_cloud_height() -> f32 {
    0.35
}

fn is_default_cloud_height(v: &f32) -> bool {
    *v == 0.35
}

fn default_star_color() -> [f32; 3] {
    [1.0, 0.97, 0.9]
}

fn is_zero3(v: &[f32; 3]) -> bool {
    *v == [0.0, 0.0, 0.0]
}

fn mu_default() -> f64 {
    1.0e6
}
fn body_radius_default() -> f64 {
    30.0
}

impl CelestialBodyDoc {
    pub fn to_body(&self) -> floptle_core::CelestialBody {
        floptle_core::CelestialBody {
            mu: self.mu,
            body_radius: self.body_radius,
            soi: self.soi,
            parent: self.parent.clone(),
            a: self.a,
            e: self.e,
            i: self.i,
            lan: self.lan,
            arg_pe: self.arg_pe,
            m0: self.m0,
            atmo_color: self.atmo_color,
            atmo_height: self.atmo_height,
            atmo_density: self.atmo_density,
            clouds: self.clouds,
            cloud_color: self.cloud_color,
            cloud_darkness: self.cloud_darkness.clamp(0.0, 1.0),
            cloud_height: self.cloud_height.clamp(0.0, 1.0),
            aureole_size: self.aureole_size.max(0.0),
            aureole: self.aureole.max(0.0),
            luminosity: self.luminosity,
            star_color: self.star_color,
            occluder_radius: self.occluder_radius,
            reach: self.reach.max(0.0),
        }
    }
    pub fn from_body(b: &floptle_core::CelestialBody) -> Self {
        Self {
            mu: b.mu,
            body_radius: b.body_radius,
            soi: b.soi,
            parent: b.parent.clone(),
            a: b.a,
            e: b.e,
            i: b.i,
            lan: b.lan,
            arg_pe: b.arg_pe,
            m0: b.m0,
            atmo_color: b.atmo_color,
            atmo_height: b.atmo_height,
            atmo_density: b.atmo_density,
            clouds: b.clouds,
            cloud_color: b.cloud_color,
            cloud_darkness: b.cloud_darkness,
            cloud_height: b.cloud_height,
            aureole_size: b.aureole_size,
            aureole: b.aureole,
            luminosity: b.luminosity,
            star_color: b.star_color,
            occluder_radius: b.occluder_radius,
            reach: b.reach,
        }
    }
}

/// A serializable attached script, mirroring [`floptle_core::ScriptInst`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ScriptDoc {
    #[serde(default)]
    pub kind: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// f64, so a seed keeps every digit (see `ScriptInst::params`). A value
    /// may be written as a number or as a string of one (`("seed",
    /// "1815586866")`), so a tool that writes big integers as text is read
    /// exactly; it is saved back as a number.
    #[serde(default, deserialize_with = "num_params")]
    pub params: Vec<(String, f64)>,
    /// Node-reference params: param name → target node name (Inspector-wired).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<(String, String)>,
    /// String params: per-instance text tunables (`name = "value"` defaults).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strs: Vec<(String, String)>,
    /// Which `params` were pinned as on/off switches. See
    /// [`floptle_core::ScriptInst::pinned_bools`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_bools: Option<Vec<String>>,
}

/// `params` as written: each value a float, an integer, or a string holding
/// a number.
fn num_params<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<(String, f64)>, D::Error> {
    struct Num(f64);
    impl<'de> Deserialize<'de> for Num {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl serde::de::Visitor<'_> for V {
                type Value = Num;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a number, or a string holding one")
                }
                fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Num, E> {
                    Ok(Num(v))
                }
                fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Num, E> {
                    Ok(Num(v as f64))
                }
                fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Num, E> {
                    Ok(Num(v as f64))
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Num, E> {
                    v.trim().parse::<f64>().map(Num).map_err(|_| {
                        E::custom(format!(
                            "script param \"{v}\" is not a number (a text param goes in `strs`)"
                        ))
                    })
                }
            }
            d.deserialize_any(V)
        }
    }
    let raw: Vec<(String, Num)> = Vec::deserialize(d)?;
    Ok(raw.into_iter().map(|(k, Num(v))| (k, v)).collect())
}

fn yes() -> bool {
    true
}

impl ScriptDoc {
    fn to_inst(&self) -> ScriptInst {
        ScriptInst {
            kind: self.kind.clone(),
            enabled: self.enabled,
            params: self.params.clone(),
            refs: self.refs.clone(),
            strs: self.strs.clone(),
            pinned_bools: self.pinned_bools.clone(),
        }
    }
    fn from_inst(s: &ScriptInst) -> Self {
        Self {
            kind: s.kind.clone(),
            enabled: s.enabled,
            params: s.params.clone(),
            refs: s.refs.clone(),
            strs: s.strs.clone(),
            pinned_bools: s.pinned_bools.clone(),
        }
    }
}

/// Serializable transform (translation `f64`, rotation `xyzw`, scale `f32`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct TransformDoc {
    #[serde(default)]
    pub translation: [f64; 3],
    #[serde(default = "identity_quat")]
    pub rotation: [f32; 4],
    #[serde(default = "one3")]
    pub scale: [f32; 3],
}

impl Default for TransformDoc {
    fn default() -> Self {
        Self { translation: [0.0; 3], rotation: [0.0, 0.0, 0.0, 1.0], scale: [1.0; 3] }
    }
}

impl From<&Transform> for TransformDoc {
    fn from(t: &Transform) -> Self {
        Self {
            translation: t.translation.to_array(),
            rotation: t.rotation.to_array(),
            scale: t.scale.to_array(),
        }
    }
}

impl TransformDoc {
    pub fn to_transform(self) -> Transform {
        Transform {
            translation: DVec3::from_array(self.translation),
            rotation: Quat::from_array(self.rotation),
            scale: Vec3::from_array(self.scale),
        }
    }
}

/// Serializable matter kind, mirroring [`floptle_core::Matter`].
///
/// `Empty` is the `Default` so a `NodeDoc` missing its `matter:` line still
/// loads — a node with nothing in it, which is a thing you can see and fix,
/// rather than a whole scene that refuses to open.
/// [`floptle_core::TerrainCollision`] on the wire.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerrainCollisionDoc {
    #[default]
    Drawn,
    Field,
}

impl TerrainCollisionDoc {
    fn is_default(v: &Self) -> bool {
        *v == Self::Drawn
    }
    pub fn to_core(self) -> floptle_core::TerrainCollision {
        match self {
            Self::Drawn => floptle_core::TerrainCollision::Drawn,
            Self::Field => floptle_core::TerrainCollision::Field,
        }
    }
    pub fn from_core(c: floptle_core::TerrainCollision) -> Self {
        match c {
            floptle_core::TerrainCollision::Drawn => Self::Drawn,
            floptle_core::TerrainCollision::Field => Self::Field,
        }
    }
}

/// One wave of a Water Volume's swell (`floptle_core::water::Wave`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct WaveDoc {
    /// Metres from the still surface to the crest.
    pub amplitude: f32,
    /// Metres from crest to crest.
    pub wavelength: f32,
    /// The way it travels along the water's x and z.
    pub direction: (f32, f32),
    /// 0 a rolling sine, 1 a true deep-water wave.
    #[serde(default = "one_f32", skip_serializing_if = "is_one")]
    pub steepness: f32,
    /// m/s; absent travels as deep water carries a wave of its length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f32>,
    /// Where in its cycle it starts, radians.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub phase: f32,
}

impl From<&floptle_core::water::Wave> for WaveDoc {
    fn from(w: &floptle_core::water::Wave) -> Self {
        Self {
            amplitude: w.amplitude,
            wavelength: w.wavelength,
            direction: (w.direction[0], w.direction[1]),
            steepness: w.steepness,
            speed: w.speed,
            phase: w.phase,
        }
    }
}

impl From<&WaveDoc> for floptle_core::water::Wave {
    fn from(w: &WaveDoc) -> Self {
        Self {
            amplitude: w.amplitude,
            wavelength: w.wavelength,
            direction: [w.direction.0, w.direction.1],
            steepness: w.steepness,
            speed: w.speed,
            phase: w.phase,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub enum MatterDoc {
    Primitive { shape: ShapeDoc, color: [f32; 3] },
    Blob { scale: f32 },
    Mesh { asset_path: String },
    #[default]
    Empty,
    Terrain {
        /// Stable per-terrain id (legacy single-terrain scenes default to 0).
        #[serde(default)]
        id: u32,
        /// Which surface physics collides with. Omitted at its default — the
        /// drawn triangles — so a scene written before the choice existed
        /// loads meaning what it means now.
        #[serde(default, skip_serializing_if = "TerrainCollisionDoc::is_default")]
        collision: TerrainCollisionDoc,
    },
    /// An editable map-building polygon mesh. The geometry lives in the
    /// per-scene `maps/<scene>.map.ron` sidecar under this stable id, as terrain
    /// does; big data never rides the scene document.
    ///
    /// `geo` carries the geometry in documents that leave the scene. A prefab
    /// or a clipboard payload has no sidecar, so those writers stamp the
    /// geometry in and the spawner mints a fresh id from it. Scene saves and the
    /// per-frame undo baseline leave it `None` (`to_doc` never fills it), which
    /// keeps the hot path small.
    MapMesh {
        id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        geo: Option<floptle_map::MapMesh>,
    },
    /// A camera viewpoint. `fov_y` is the vertical field of view (radians); `active`
    /// marks the camera that holds play-mode authority on load. A non-empty
    /// `target` renders the camera into the live `rt:<target>` texture; the
    /// layer `cull_mask` defaults to everything.
    Camera {
        #[serde(default = "default_fov")]
        fov_y: f32,
        #[serde(default)]
        active: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        target: String,
        #[serde(default = "all_layers", skip_serializing_if = "is_all_layers")]
        cull_mask: u32,
        /// Render-target size in pixels and refresh rate in Hz (0 = every
        /// frame). A scene that names neither gets the defaults.
        #[serde(default = "default_target_w", skip_serializing_if = "is_default_target_w")]
        target_w: u32,
        #[serde(default = "default_target_h", skip_serializing_if = "is_default_target_h")]
        target_h: u32,
        #[serde(default, skip_serializing_if = "is_zero_f32")]
        target_hz: f32,
        /// Orthographic rather than perspective — the 2D / strategy projection.
        #[serde(default, skip_serializing_if = "is_false")]
        ortho: bool,
        /// World-space height the orthographic view covers. Only meaningful with
        /// `ortho`, and skipped at its default so a perspective camera's `.ron`
        /// does not carry a number that does nothing.
        #[serde(default = "default_ortho_height", skip_serializing_if = "is_default_ortho_height")]
        ortho_height: f32,
        /// Overlay cameras drawn on top of this one, by node name, bottom first.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stack: Vec<String>,
        /// Stacked on another camera, laid over after its depth of field and
        /// motion blur rather than before.
        #[serde(default, skip_serializing_if = "is_false")]
        post_after: bool,
        /// What it draws besides its nodes; all on when absent.
        #[serde(default, skip_serializing_if = "CameraDrawsDoc::is_all")]
        draws: CameraDrawsDoc,
        /// A render target's background instead of the sky: RGBA, with the
        /// alpha kept in the texture. `Some((0.0, 0.0, 0.0, 0.0))` is
        /// transparent. Absent, and not written, it is the sky as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clear: Option<[f32; 4]>,
        /// A perspective camera's near and far planes, metres; 0.05 and
        /// 300 km, and not written, when absent.
        #[serde(default = "default_camera_near", skip_serializing_if = "is_default_camera_near")]
        near: f32,
        #[serde(default = "default_camera_far", skip_serializing_if = "is_default_camera_far")]
        far: f32,
    },
    /// A placeable point/omni/area light (position = node transform).
    PointLight {
        #[serde(default = "white3")]
        color: [f32; 3],
        #[serde(default = "one_f32")]
        intensity: f32,
        #[serde(default = "default_range")]
        range: f32,
        /// The surface it emits from. Skipped at `Point`, so every light written
        /// before area lights existed round-trips byte-identically.
        #[serde(default, skip_serializing_if = "is_point_shape")]
        shape: LightShapeDoc,
        /// Local shadows, off by default and skipped when off — so a lamp that
        /// never set them round-trips byte-identically and costs nothing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        shadows: bool,
        /// Aimed down the node's local −Z, or `None` for an ordinary
        /// omnidirectional lamp.
        ///
        /// One optional field rather than two defaulted numbers:
        /// `skip_serializing_if` cannot see a sibling, so two fields could not
        /// be omitted together for an omni lamp, and a spot with a hard edge
        /// (`softness: 0.0`) would have its zero skipped as the default and
        /// come back soft. Absent means omni; present means both numbers were
        /// meant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spot: Option<SpotDoc>,
        /// How much the lamp lights volumetric fog (`Matter::PointLight::fog`).
        /// Skipped at 1, so a lamp written before it existed round-trips
        /// byte-identically.
        #[serde(default = "one_f32", skip_serializing_if = "is_one")]
        fog: f32,
    },
    /// A physics gravity source (Down = level gravity, Radial = planet).
    GravityVolume {
        #[serde(default)]
        radial: bool,
        #[serde(default = "default_gravity_strength")]
        strength: f32,
        #[serde(default = "default_range")]
        radius: f32,
    },
    /// A body of water — a planet's sea (`pool: false`) or a lake/tank.
    /// Every knob defaults, so a hand-written `WaterVolume()` is a plain sea.
    WaterVolume {
        #[serde(default)]
        pool: bool,
        #[serde(default = "default_range")]
        radius: f32,
        #[serde(default = "default_pool_half")]
        half_extents: [f32; 3],
        #[serde(default = "default_water_density")]
        density: f32,
        #[serde(default = "one_f32")]
        drag: f32,
        #[serde(default = "one_f32")]
        angular_drag: f32,
        #[serde(default)]
        frozen: bool,
        #[serde(default = "default_water_tint")]
        tint: [f32; 3],
        #[serde(default = "default_water_visibility")]
        visibility: f32,
        /// The engine's own underwater look. On when the field is absent:
        /// every scene saved before there was a choice had it.
        #[serde(default = "on", skip_serializing_if = "is_on")]
        underwater: bool,
        /// The swell on it: Gerstner waves the solver floats things on and
        /// a shader reads back (`waterSwell`). Absent is a still surface,
        /// as every scene saved before there were waves has.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        waves: Vec<WaveDoc>,
    },
    /// An authored SDF shape — its Material's sdf-stage `.flsl` is the geometry.
    FieldShape {
        #[serde(default = "one_f32")]
        radius: f32,
    },
    /// A grid of spritesheet cells drawn as one mesh. The sheet
    /// is the node's Material; this is only the grid.
    Tilemap {
        #[serde(default)]
        cols: u32,
        #[serde(default)]
        rows: u32,
        #[serde(default = "one_f32")]
        tile: f32,
        /// Row-major packed squares (cell index + orientation) from the top-left,
        /// `cols * rows` long. A grid written before orientations existed is a
        /// list of bare indices and loads unchanged.
        #[serde(default)]
        data: Vec<u32>,
        /// Project-relative `.tileset.ron` giving each cell its collision, tags,
        /// autotile group and animation. Skipped when empty, so an art-only
        /// tilemap's `.ron` does not carry the field at all.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tileset: String,
    },
    /// N sprites from one node, each with its own transform, cell and tint. The
    /// sprites themselves are runtime-only and not saved.
    SpriteBatch {
        #[serde(default = "one_f32")]
        size: f32,
    },
    /// One sprite — see [`floptle_core::Matter::Sprite`]. Every field defaults,
    /// so a hand-written `Sprite()` is a one-unit centred quad on cell 0.
    Sprite {
        /// Pixels per world unit; `0` = use `size`.
        #[serde(default)]
        ppu: f32,
        #[serde(default = "one_f32")]
        size: f32,
        #[serde(default)]
        cell: u32,
        #[serde(default, skip_serializing_if = "is_false")]
        flip_x: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        flip_y: bool,
        /// Origin within the sprite, `0..1` from the bottom-left. Skipped at the
        /// centre so a sprite that never moved its pivot writes nothing.
        #[serde(default = "centre_pivot", skip_serializing_if = "is_centre_pivot")]
        pivot: [f32; 2],
    },
    /// The scene's environment background (solid color or equirect texture + tint).
    Skybox {
        #[serde(default = "sky_grey")]
        color: [f32; 3],
        #[serde(default = "default_sky_size")]
        size: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        texture: Option<String>,
        #[serde(default = "white3")]
        tint: [f32; 3],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shader: Option<String>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        shader_params: std::collections::BTreeMap<String, [f32; 4]>,
    },
    /// The scene's post-processing chain (a mandatory node — self-healed on load).
    PostProcess {
        #[serde(default = "on")]
        enabled: bool,
        #[serde(default)]
        bloom: bool,
        #[serde(default = "default_bloom_threshold")]
        bloom_threshold: f32,
        #[serde(default = "default_bloom_intensity")]
        bloom_intensity: f32,
        #[serde(default)]
        vignette: bool,
        #[serde(default = "default_vignette_strength")]
        vignette_strength: f32,
        #[serde(default = "default_vignette_radius")]
        vignette_radius: f32,
        #[serde(default)]
        ao: AoModeDoc,
        #[serde(default = "default_ao_strength")]
        ao_strength: f32,
        #[serde(default = "default_ao_radius")]
        ao_radius: f32,
        #[serde(default)]
        posterize_bands: u32,
        #[serde(default)]
        posterize_dither: bool,
        #[serde(default)]
        posterize_chroma: bool,
        /// 0 clip (default) / 1 Reinhard / 2 ACES / 3 AgX. Skips at 0, so a
        /// scene that never chose one writes the RON it always did.
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        tonemap: u32,
        // ---- the look chain -------------------------------------------------
        // Every one has a default and a `skip_serializing_if` at that default,
        // so a scene that touches none of it writes not one extra line — and an
        // older scene, which has none of them, loads unchanged.
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        exposure: f32,
        #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
        contrast: f32,
        #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
        saturation: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        temperature: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        tint: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        lift: f32,
        #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
        grade_gamma: f32,
        #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
        gain: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        aberration: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        distortion: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        sharpen: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        denoise: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        grain: f32,
        #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
        grain_size: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        dof_focus: f32,
        #[serde(default = "default_dof_range", skip_serializing_if = "is_default_dof_range")]
        dof_range: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        dof_max_blur: f32,
        /// 0 = half of `dof_range` (what the effect did before there were two).
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        dof_near_range: f32,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        dof_blades: u32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        dof_blade_rotation: f32,
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        dof_highlight: f32,
        /// 0 = the default 16 taps.
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        dof_quality: u32,
        /// Motion-blur shutter (0 = off), and taps along the streak (0 = 12).
        /// Both omitted at their defaults, so no existing scene grows a line.
        #[serde(default = "zero_f32", skip_serializing_if = "is_zero_f32")]
        motion_blur: f32,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        motion_samples: u32,
        /// A tuning view, so it is not saved when off — and it is
        /// saved when on, because leaving it on and closing the project is a
        /// thing that happens and finding it still on is better than a frame
        /// that mysteriously fixed itself.
        #[serde(default, skip_serializing_if = "is_false")]
        dof_show_focus: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        dof_focus_node: String,
        /// Authored `stage post` passes, in order. Empty on every scene that
        /// has never used one, and skipped when empty, so nothing is written.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        screen_shaders: Vec<ScreenShaderDoc>,
    },
    /// The baked-GI volume ([`Matter::LightProbes`]). Every knob defaults, so a
    /// hand-written `LightProbes()` is a room-sized box at one probe per two
    /// metres — which is a sensible thing to type and then bake.
    ///
    /// The bake itself is not here: it lives in a `.fgi` beside the scene. A
    /// scene file is a thing people read and merge, and a few hundred kilobytes
    /// of spherical harmonics is neither.
    LightProbes {
        #[serde(default = "default_probe_half")]
        half_extents: [f32; 3],
        #[serde(default = "default_probe_spacing")]
        spacing: f32,
        #[serde(default = "on")]
        enabled: bool,
        #[serde(default = "one_f32")]
        intensity: f32,
        #[serde(default = "one_u32")]
        bounces: u32,
        #[serde(default = "default_probe_quality")]
        quality: u32,
        #[serde(default = "one_f32")]
        leak: f32,
        #[serde(default = "default_probe_normal_bias")]
        normal_bias: f32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exclude_layers: Vec<String>,
    },
    /// A navmesh ([`Matter::NavMesh`]). Every knob defaults, so a hand-written
    /// `NavMesh()` bakes every layer, works its own bounds out, and describes a
    /// human-sized character — which is a sensible thing to type and then bake.
    ///
    /// The bake itself is not here: it lives in a `.fnav` beside the scene, for
    /// the same reason the light bake is a `.fgi`.
    NavMesh {
        #[serde(default)]
        id: u32,
        #[serde(default = "default_nav_half")]
        half_extents: [f32; 3],
        #[serde(default = "on")]
        auto_bounds: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        layers: Vec<String>,
        #[serde(default = "default_agent_radius")]
        agent_radius: f32,
        #[serde(default = "default_agent_height")]
        agent_height: f32,
        #[serde(default = "default_max_slope")]
        max_slope: f32,
        #[serde(default = "default_step_height")]
        step_height: f32,
        #[serde(default = "default_nav_cell")]
        cell_size: f32,
        #[serde(default = "on")]
        enabled: bool,
        #[serde(default)]
        auto_rebake: bool,
        #[serde(default = "default_max_drop")]
        max_drop: f32,
        #[serde(default = "default_max_jump")]
        max_jump: f32,
        #[serde(default = "default_min_region_area")]
        min_region_area: f32,
    },
    /// A nav link ([`Matter::NavLink`]) — a ladder, a jump, a door. A
    /// hand-written `NavLink()` is a one-way step two metres forward.
    NavLink {
        #[serde(default)]
        id: u32,
        #[serde(default = "default_link_to")]
        to: [f32; 3],
        #[serde(default)]
        bidirectional: bool,
        #[serde(default = "default_link_cost")]
        cost: f32,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        area: String,
        #[serde(default)]
        duration: f32,
        #[serde(default = "on")]
        enabled: bool,
    },
    /// A nav area ([`Matter::NavArea`]) — ground that costs more, or ground that
    /// is not ground.
    NavArea {
        #[serde(default = "default_nav_area_half")]
        half_extents: [f32; 3],
        #[serde(default = "default_nav_area_name")]
        area: String,
        #[serde(default = "default_nav_area_cost")]
        cost: f32,
        #[serde(default)]
        blocks: bool,
        #[serde(default = "on")]
        enabled: bool,
    },
    /// A reflection probe ([`Matter::ReflectionProbe`]). Every knob defaults, so
    /// a hand-written `ReflectionProbe()` is a room-sized box that captures on
    /// load — which is a sensible thing to type and then stop thinking about.
    ///
    /// The capture is not here and is not anywhere: it is taken at runtime, so
    /// there is no artefact to go stale and nothing added to a file people read.
    ReflectionProbe {
        #[serde(default = "default_probe_half")]
        half_extents: [f32; 3],
        #[serde(default = "on")]
        enabled: bool,
        #[serde(default = "one_f32")]
        intensity: f32,
        #[serde(default = "default_probe_fade")]
        fade: f32,
    },
}

/// How every model's embedded textures are filtered, project-wide, unless a
/// model's own Inspector choice says otherwise.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ModelTextureFilterDoc {
    /// Each texture the way its file's sampler says, crisp where it says
    /// nothing. New projects start here.
    #[default]
    AsFile,
    /// Every texture crisp, nearest-neighbour: how every model drew before
    /// 0.117, which is what a project from then keeps.
    Crisp,
    /// Every texture smooth, with mipmaps.
    Smooth,
}

/// What a click into the Game view does to the mouse cursor while playing in
/// the editor. A build never takes the cursor on a click: there the game
/// alone decides, through `input.setMouseLocked`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PlayCursorDoc {
    /// Hidden and held, so the mouse can't wander onto the editor's panels
    /// while you play. Escape gives it back. Right for mouse-look games, and
    /// how every project played before the setting.
    #[default]
    Trap,
    /// Visible and kept inside the Game view, still read by `input.mouse()`.
    /// For a game aimed or driven by the cursor: twin-stick aim, spell
    /// targeting, point-and-click, strategy.
    Confine,
    /// Never taken: the cursor moves freely over the Game view and the editor.
    Free,
}

/// How an imported model's own materials are drawn.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ImportedMaterialsDoc {
    /// As each file describes them: metallic and roughness with or without a
    /// map, alpha mode and cutoff, sidedness, the texture transform. New
    /// projects start here.
    #[default]
    AsFile,
    /// The rules of 0.116, kept for a project made then so its models look
    /// as they did: physical shading only for a part with a
    /// metallic-roughness map, every picture cut out at half alpha, every
    /// face drawn from both sides, and no texture transform.
    Classic,
}

/// How a wheel joint's wheel takes its friction from the ground.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WheelFrictionDoc {
    /// Its contact with the ground and its tyre grip each spent its
    /// friction, so it gripped about twice as hard as its friction says: how
    /// every wheel drove before the setting, which a project from then keeps.
    Classic,
    /// Its tyre grip alone, sized from how hard the ground presses on it: a
    /// wheel of friction 0.6 drives a craft at up to 0.6 g. New projects
    /// start here.
    #[default]
    Single,
}

/// How bright the sun and lamps light a Physical surface's diffuse colour,
/// against a Classic one's.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PhysicalLightDoc {
    /// The same as Classic: a light's colour is the light falling on the
    /// surface, so a white Physical surface facing the sun lights to the
    /// sun's colour, as a Classic one does. Switching a surface to Physical
    /// keeps its brightness and adds the highlight. New projects start here.
    #[default]
    Matched,
    /// π dimmer than Classic, the albedo/π of a strict Lambert term: how
    /// every Physical surface was lit before the setting, which a project
    /// from then keeps.
    PiDimmer,
}

/// How a terrain palette slot meets its neighbours when it comes into use
/// with no border settings of its own.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TerrainBorderDoc {
    /// The one-triangle fade, nothing else: how every slot started before
    /// the setting, which a project from then keeps.
    Soft,
    /// A 1 m blend that the slots' heights decide: sand in the cracks,
    /// grass between the stones. New projects start here.
    #[default]
    Natural,
}

/// How a script's screen draws (`draw.rect`, `draw.circle`, `draw.text`)
/// stack within a frame.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ScreenDrawOrderDoc {
    /// In the order the script made them: a rect drawn after a text covers
    /// it. New projects start here.
    #[default]
    CallOrder,
    /// Every text over every shape, whatever the order. How screen draws
    /// stacked before the setting, which a project from then keeps.
    TextOnTop,
}

/// How a render scale below the screen's is brought up to it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum UpscaleDoc {
    /// Bilinear, lightly sharpened by contrast: how every project brought a
    /// render scale up before the setting, which a project from then keeps.
    Bilinear,
    /// AMD's FSR 1: edge-adaptive, so an edge stays an edge rather than
    /// smearing across the texels it falls between, then sharpened by
    /// contrast. A frame drawn at two thirds of the screen and brought up
    /// this way reads close to native. New projects start here.
    #[default]
    Fsr1,
}

/// How the volumetric fog is built.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FogMethodDoc {
    /// Marched along every pixel's ray at half resolution, every step lit:
    /// how every project's fog was drawn before the setting, which a project
    /// from then keeps. Its cost follows the pixels and the steps.
    March,
    /// Built in a grid of cells over the view, each cell lit once, and read
    /// by every pixel: a fraction of the march's cost, which no longer
    /// follows the pixels or the steps. Wisps finer than a cell soften. New
    /// projects start here.
    #[default]
    Grid,
}

/// How the terrain's dug, raised and sculpted ground is drawn.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TerrainShapeDoc {
    /// One vertex a voxel: a dig is a polygon of straight segments a voxel
    /// long, the crisp, low-poly look. How every terrain drew before the
    /// setting, which a project from then keeps.
    Faceted,
    /// Curved ground drawn with as many vertices as its curve needs, each on
    /// the field's own surface: a dig is round. Flat ground costs nothing
    /// more. New projects start here.
    #[default]
    Natural,
}

impl TerrainShapeDoc {
    /// How many times curved ground is subdivided
    /// (`floptle_field::ChunkField::set_mesh_refine`).
    pub fn refine_levels(self) -> u8 {
        match self {
            TerrainShapeDoc::Faceted => 0,
            TerrainShapeDoc::Natural => 4,
        }
    }
}

/// How the 3D scene smooths the stair-steps along its edges.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AntialiasDoc {
    /// Edges drawn as they fall on the pixels: how every project drew before
    /// the setting, which is what a project from then keeps.
    Off,
    /// FXAA: one pass over the finished picture that blends the steps of each
    /// edge, the leaves of a cutout tree included. Costs a fraction of a
    /// millisecond, runs everywhere, and softens fine texture a little. New
    /// projects start here.
    #[default]
    Fxaa,
}

/// What a camera draws besides its nodes — mirrors [`floptle_core::CameraDraws`].
/// Each switch is written only when off.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraDrawsDoc {
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub shadows: bool,
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub sky: bool,
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub terrain: bool,
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub fog: bool,
}

impl Default for CameraDrawsDoc {
    fn default() -> Self {
        floptle_core::CameraDraws::default().into()
    }
}

impl CameraDrawsDoc {
    fn is_all(&self) -> bool {
        floptle_core::CameraDraws::from(*self).all()
    }
}

impl From<floptle_core::CameraDraws> for CameraDrawsDoc {
    fn from(d: floptle_core::CameraDraws) -> Self {
        Self { shadows: d.shadows, sky: d.sky, terrain: d.terrain, fog: d.fog }
    }
}

impl From<CameraDrawsDoc> for floptle_core::CameraDraws {
    fn from(d: CameraDrawsDoc) -> Self {
        Self { shadows: d.shadows, sky: d.sky, terrain: d.terrain, fog: d.fog, clear: None }
    }
}

/// Serializable reflection-probe detail — mirrors `floptle_render::ProbeDetail`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ProbeDetailDoc {
    Low,
    Medium,
    #[default]
    High,
    Ultra,
}

fn default_render_scale() -> f32 {
    1.0
}

fn is_default_render_scale(s: &f32) -> bool {
    *s >= 0.999
}

/// The range `render_scale` is held to.
pub const RENDER_SCALE_MIN: f32 = 0.25;

/// The most pixels a browser build renders its scene at unless the project
/// says otherwise ([`ProjectConfigDoc::max_scene_pixels`]): 2560 × 1080. A
/// mid-range phone held sideways (2400 × 1080 at a `devicePixelRatio` of
/// 2.625, say) renders every one of its pixels; a 1440p phone or a 4K
/// monitor renders its scene at the share of its screen that holds this many.
pub const DEFAULT_WEB_MAX_SCENE_PIXELS: u32 = 2560 * 1080;

/// The share of a `w × h` target, on each side, that holds at most
/// `max_pixels` pixels: 1 when it fits already, or there is no limit.
pub fn pixel_cap_scale(w: u32, h: u32, max_pixels: Option<u32>) -> f32 {
    let px = w as f64 * h as f64;
    match max_pixels {
        Some(max) if max > 0 && px > max as f64 => (max as f64 / px).sqrt() as f32,
        _ => 1.0,
    }
}

fn default_shadow_volumes() -> u32 {
    32
}

fn is_default_shadow_volumes(n: &u32) -> bool {
    *n == default_shadow_volumes()
}

fn default_terrain_layer_size() -> u32 {
    256
}

fn is_default_terrain_layer_size(n: &u32) -> bool {
    *n == default_terrain_layer_size()
}

/// Serializable [`floptle_core::OverloadPolicy`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TickOverloadDoc {
    /// One tick per frame while the tick can't keep up: slow motion.
    #[default]
    SlowMotion,
    /// Every banked tick, however long the frame gets.
    CatchUp,
}

/// Which clock scripts read as `time` and `dt` ([`ProjectConfigDoc::script_clock`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ScriptClockDoc {
    /// `time` keeps the frame: it counts the ticks the catch-up budget and
    /// slow motion dropped, so it stays with real time while the physics falls
    /// behind. Every project before this setting.
    #[default]
    Frame,
    /// `time` and `dt` follow the simulation (`simTime`, `simDt`): a timer
    /// written in `time` stays true to the physics when ticks are dropped,
    /// and runs slow against the wall clock instead.
    Simulation,
}

impl ScriptClockDoc {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl TickOverloadDoc {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn policy(self) -> floptle_core::OverloadPolicy {
        match self {
            Self::SlowMotion => floptle_core::OverloadPolicy::SlowMotion,
            Self::CatchUp => floptle_core::OverloadPolicy::CatchUp,
        }
    }
}

/// Serializable frame pacing — mirrors `floptle_render::Vsync`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VsyncDoc {
    /// Every frame shown, in order, at the display's cadence.
    #[default]
    On,
    /// Render freely; the display takes the newest frame each refresh.
    Adaptive,
    /// Present the instant a frame is ready, tearing and all.
    Off,
}

/// Serializable [`ScreenShader`] — one authored full-screen pass.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ScreenShaderDoc {
    pub shader: String,
    /// Defaults to on: a pass that arrives without the field was written before
    /// there was one, and it was running.
    #[serde(default = "on")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub params: std::collections::BTreeMap<String, [f32; 4]>,
    /// Uniform arrays by name. Usually a script's to fill, and saved only
    /// when the scene holds some.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub arrays: std::collections::BTreeMap<String, Vec<[f32; 4]>>,
    /// Texture slot images by slot name, where the pass overrides the
    /// shader's own.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub textures: std::collections::BTreeMap<String, String>,
}

impl From<&ScreenShader> for ScreenShaderDoc {
    fn from(s: &ScreenShader) -> Self {
        Self {
            shader: s.shader.clone(),
            enabled: s.enabled,
            params: s.params.clone(),
            arrays: s.arrays.clone(),
            textures: s.textures.clone(),
        }
    }
}

impl ScreenShaderDoc {
    pub fn to_screen_shader(&self) -> ScreenShader {
        ScreenShader {
            shader: self.shader.clone(),
            enabled: self.enabled,
            params: self.params.clone(),
            arrays: self.arrays.clone(),
            textures: self.textures.clone(),
        }
    }
}

/// Serializable [`AoMode`] (how the PostProcess node computes ambient occlusion).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AoModeDoc {
    Off,
    #[default]
    ScreenSpace,
    Sdf,
}

impl AoModeDoc {
    pub fn to_mode(self) -> AoMode {
        match self {
            AoModeDoc::Off => AoMode::Off,
            AoModeDoc::ScreenSpace => AoMode::ScreenSpace,
            AoModeDoc::Sdf => AoMode::Sdf,
        }
    }
}

impl From<AoMode> for AoModeDoc {
    fn from(m: AoMode) -> Self {
        match m {
            AoMode::Off => AoModeDoc::Off,
            AoMode::ScreenSpace => AoModeDoc::ScreenSpace,
            AoMode::Sdf => AoModeDoc::Sdf,
        }
    }
}

fn on() -> bool {
    true
}
fn is_on(v: &bool) -> bool {
    *v
}
fn default_ao_strength() -> f32 {
    0.7
}
fn default_ao_radius() -> f32 {
    0.5
}

fn sky_grey() -> [f32; 3] {
    [0.5, 0.5, 0.52]
}
fn default_sky_size() -> f32 {
    500.0
}

fn default_gravity_strength() -> f32 {
    9.81
}

fn all_layers() -> u32 {
    u32::MAX
}
fn is_all_layers(m: &u32) -> bool {
    *m == u32::MAX
}
fn default_fov() -> f32 {
    60f32.to_radians()
}
fn default_target_w() -> u32 {
    Matter::TARGET_W
}
fn default_target_h() -> u32 {
    Matter::TARGET_H
}
fn is_default_target_w(v: &u32) -> bool {
    *v == Matter::TARGET_W
}
fn is_default_target_h(v: &u32) -> bool {
    *v == Matter::TARGET_H
}
fn is_no_fade(f: &(f32, f32)) -> bool {
    f.0 == 0.0 && f.1 == 0.0
}

fn is_zero_f32(v: &f32) -> bool {
    *v == 0.0
}
fn is_false(v: &bool) -> bool {
    !*v
}
fn default_ortho_height() -> f32 {
    Matter::ORTHO_HEIGHT
}
fn is_default_ortho_height(v: &f32) -> bool {
    *v == Matter::ORTHO_HEIGHT
}

/// A light's emitting shape, as it appears in a scene file.
///
/// Sizes are clamped on the way in rather than trusted: a hand-typed
/// `Rect(width: 0, height: 0)` is a degenerate emitter whose polygon integral is
/// a divide by zero, and "the scene file said so" is not a reason to hand that
/// to the shader.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
pub enum LightShapeDoc {
    #[default]
    Point,
    Sphere {
        radius: f32,
    },
    Rect {
        width: f32,
        height: f32,
        #[serde(default)]
        two_sided: bool,
    },
    Disk {
        radius: f32,
        #[serde(default)]
        two_sided: bool,
    },
    Tube {
        length: f32,
        radius: f32,
    },
}

/// The floor every authored emitter dimension is held to (1 mm). Small enough to
/// be indistinguishable from a point, large enough that nothing downstream
/// divides by it.
const MIN_EMITTER: f32 = 0.001;

fn is_point_shape(s: &LightShapeDoc) -> bool {
    matches!(s, LightShapeDoc::Point)
}

/// A lamp's cone, when it has one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpotDoc {
    /// The full cone angle in degrees, down the node's local −Z.
    pub angle: f32,
    /// How much of the cone's edge is falloff, 0–1. Defaulted so a hand-written
    /// scene may say only the angle, which is the number somebody actually has
    /// in mind.
    #[serde(default = "default_spot_softness")]
    pub softness: f32,
}

fn default_spot_softness() -> f32 {
    0.25
}

impl LightShapeDoc {
    pub fn to_shape(self) -> floptle_core::LightShape {
        use floptle_core::LightShape as S;
        match self {
            LightShapeDoc::Point => S::Point,
            LightShapeDoc::Sphere { radius } => S::Sphere { radius: radius.max(MIN_EMITTER) },
            LightShapeDoc::Rect { width, height, two_sided } => S::Rect {
                width: width.max(MIN_EMITTER),
                height: height.max(MIN_EMITTER),
                two_sided,
            },
            LightShapeDoc::Disk { radius, two_sided } => {
                S::Disk { radius: radius.max(MIN_EMITTER), two_sided }
            }
            LightShapeDoc::Tube { length, radius } => S::Tube {
                length: length.max(MIN_EMITTER),
                radius: radius.max(MIN_EMITTER),
            },
        }
    }
}

impl From<floptle_core::LightShape> for LightShapeDoc {
    fn from(s: floptle_core::LightShape) -> Self {
        use floptle_core::LightShape as S;
        match s {
            S::Point => LightShapeDoc::Point,
            S::Sphere { radius } => LightShapeDoc::Sphere { radius },
            S::Rect { width, height, two_sided } => {
                LightShapeDoc::Rect { width, height, two_sided }
            }
            S::Disk { radius, two_sided } => LightShapeDoc::Disk { radius, two_sided },
            S::Tube { length, radius } => LightShapeDoc::Tube { length, radius },
        }
    }
}

fn default_range() -> f32 {
    10.0
}

/// A room, not a level: 16 × 8 × 16 metres. Small enough that the first bake
/// finishes while you are still looking at it.
fn default_probe_half() -> [f32; 3] {
    [8.0, 4.0, 8.0]
}
fn default_probe_spacing() -> f32 {
    2.0
}
fn default_probe_quality() -> u32 {
    16
}
/// Twice a light probe volume's box — a navmesh covers a level rather than a
/// room, and this is only what it starts at before `auto_bounds` measures the
/// real thing.
fn default_nav_half() -> [f32; 3] {
    [16.0, 8.0, 16.0]
}
/// Unity's default character, in Unity's four numbers. A level baked there and
/// baked here should come out the same shape, and a designer arriving from
/// there should not have to learn a new vocabulary to get it.
fn default_agent_radius() -> f32 {
    0.5
}
fn default_agent_height() -> f32 {
    2.0
}
fn default_max_slope() -> f32 {
    45.0
}
fn default_step_height() -> f32 {
    0.75
}
/// A third of the radius, which is Unity's rule and comfortably inside what the
/// baker asks for — erosion works in whole cells, so a cell that is coarse next
/// to the radius closes narrow gaps without saying so.
fn default_nav_cell() -> f32 {
    0.15
}
/// A drop a person takes without thinking about it, and a gap they step across.
/// Both default on: a scene that writes `NavMesh()` and bakes gets a level whose
/// ledges are joined up, which is what somebody typing that means.
fn default_max_drop() -> f32 {
    1.5
}
fn default_max_jump() -> f32 {
    2.0
}
/// A square metre — smaller than anywhere anybody puts a character, bigger than
/// every speck a bake finds on the furniture.
fn default_min_region_area() -> f32 {
    1.0
}
/// Two metres forward: far enough that a link written by hand is visible where
/// it was put rather than a dot at the origin.
fn default_link_to() -> [f32; 3] {
    [0.0, 0.0, 2.0]
}
fn default_link_cost() -> f32 {
    2.0
}
fn default_nav_area_half() -> [f32; 3] {
    [4.0, 2.0, 4.0]
}
fn default_nav_area_name() -> String {
    "rough".into()
}
fn default_nav_area_cost() -> f32 {
    4.0
}
/// Two metres of crossover at a doorway: enough that walking out of a room does
/// not switch environments in a single step, small enough that a probe does not
/// quietly speak for the corridor outside it.
fn default_probe_fade() -> f32 {
    2.0
}
fn default_probe_normal_bias() -> f32 {
    0.5
}
fn one_u32() -> u32 {
    1
}

/// A tank you could stand in — 10 m across, 4 m deep.
fn default_pool_half() -> [f32; 3] {
    [5.0, 2.0, 5.0]
}

/// Fresh water, kg/m³. The one number that decides whether a given hull floats,
/// so the default is the one everybody's intuition is calibrated to.
fn default_water_density() -> f32 {
    1000.0
}

/// A green-blue you can see through — not "ocean blue", which
/// reads as a filter rather than as water.
fn default_water_tint() -> [f32; 3] {
    [0.10, 0.32, 0.38]
}

/// Metres of underwater visibility. Short enough to feel like water, long
/// enough to swim in.
fn default_water_visibility() -> f32 {
    28.0
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum ShapeDoc {
    Cube,
    Sphere,
    Capsule,
    Plane,
}

impl From<&Matter> for MatterDoc {
    fn from(m: &Matter) -> Self {
        match m {
            Matter::Primitive { shape, color } => {
                MatterDoc::Primitive { shape: (*shape).into(), color: *color }
            }
            Matter::Blob { scale } => MatterDoc::Blob { scale: *scale },
            Matter::Mesh { asset_path } => MatterDoc::Mesh { asset_path: asset_path.clone() },
            Matter::Empty => MatterDoc::Empty,
            Matter::Terrain { id, collision } => MatterDoc::Terrain { id: *id, collision: TerrainCollisionDoc::from_core(*collision) },
            Matter::MapMesh { id } => MatterDoc::MapMesh { id: *id, geo: None },
            Matter::Camera {
                fov_y,
                active,
                target,
                cull_mask,
                target_w,
                target_h,
                target_hz,
                ortho,
                ortho_height,
                stack,
                post_after,
                draws,
                near,
                far,
            } => MatterDoc::Camera {
                clear: draws.clear,
                fov_y: *fov_y,
                active: *active,
                target: target.clone(),
                cull_mask: *cull_mask,
                target_w: *target_w,
                target_h: *target_h,
                target_hz: *target_hz,
                ortho: *ortho,
                ortho_height: *ortho_height,
                stack: stack.clone(),
                post_after: *post_after,
                draws: (*draws).into(),
                near: *near,
                far: *far,
            },
            Matter::PointLight { color, intensity, range, shape, shadows, spot_angle, spot_softness, fog } => {
                MatterDoc::PointLight {
                    fog: fog.max(0.0),
                    color: *color,
                    intensity: *intensity,
                    range: *range,
                    shape: LightShapeDoc::from(*shape),
                    shadows: *shadows,
                    // Written only when the lamp is actually aimed, which is
                    // what keeps every scene authored before spots existed
                    // byte-identical through a load and a save.
                    spot: floptle_core::is_spot(*spot_angle)
                        .then_some(SpotDoc { angle: *spot_angle, softness: *spot_softness }),
                }
            }
            Matter::GravityVolume { mode, strength, radius } => MatterDoc::GravityVolume {
                radial: *mode == GravityMode::Radial,
                strength: *strength,
                radius: *radius,
            },
            Matter::WaterVolume {
                kind,
                radius,
                half_extents,
                density,
                drag,
                angular_drag,
                frozen,
                tint,
                visibility,
                underwater,
                waves,
            } => MatterDoc::WaterVolume {
                pool: *kind == floptle_core::WaterKind::Pool,
                radius: *radius,
                half_extents: *half_extents,
                density: *density,
                drag: *drag,
                angular_drag: *angular_drag,
                frozen: *frozen,
                tint: *tint,
                visibility: *visibility,
                underwater: *underwater,
                waves: waves.iter().map(WaveDoc::from).collect(),
            },
            Matter::LightProbes {
                half_extents,
                spacing,
                enabled,
                intensity,
                bounces,
                quality,
                leak,
                normal_bias,
                exclude_layers,
            } => MatterDoc::LightProbes {
                half_extents: *half_extents,
                spacing: *spacing,
                enabled: *enabled,
                intensity: *intensity,
                bounces: *bounces,
                quality: *quality,
                leak: *leak,
                normal_bias: *normal_bias,
                exclude_layers: exclude_layers.clone(),
            },
            Matter::NavMesh {
                id,
                half_extents,
                auto_bounds,
                layers,
                agent_radius,
                agent_height,
                max_slope,
                step_height,
                cell_size,
                enabled,
                auto_rebake,
                max_drop,
                max_jump,
                min_region_area,
            } => MatterDoc::NavMesh {
                id: *id,
                half_extents: *half_extents,
                auto_bounds: *auto_bounds,
                layers: layers.clone(),
                agent_radius: *agent_radius,
                agent_height: *agent_height,
                max_slope: *max_slope,
                step_height: *step_height,
                cell_size: *cell_size,
                enabled: *enabled,
                auto_rebake: *auto_rebake,
                max_drop: *max_drop,
                max_jump: *max_jump,
                min_region_area: *min_region_area,
            },
            Matter::NavLink { id, to, bidirectional, cost, area, duration, enabled } => {
                MatterDoc::NavLink {
                    id: *id,
                    to: *to,
                    bidirectional: *bidirectional,
                    cost: *cost,
                    area: area.clone(),
                    duration: *duration,
                    enabled: *enabled,
                }
            }
            Matter::NavArea { half_extents, area, cost, blocks, enabled } => MatterDoc::NavArea {
                half_extents: *half_extents,
                area: area.clone(),
                cost: *cost,
                blocks: *blocks,
                enabled: *enabled,
            },
            Matter::ReflectionProbe { half_extents, enabled, intensity, fade } => {
                MatterDoc::ReflectionProbe {
                    half_extents: *half_extents,
                    enabled: *enabled,
                    intensity: *intensity,
                    fade: *fade,
                }
            }
            Matter::FieldShape { radius } => MatterDoc::FieldShape { radius: *radius },
            Matter::Tilemap { cols, rows, tile, data, tileset } => MatterDoc::Tilemap {
                cols: *cols,
                rows: *rows,
                tile: *tile,
                data: data.clone(),
                tileset: tileset.clone(),
            },
            Matter::SpriteBatch { size } => MatterDoc::SpriteBatch { size: *size },
            Matter::Sprite { ppu, size, cell, flip_x, flip_y, pivot } => MatterDoc::Sprite {
                ppu: *ppu,
                size: *size,
                cell: *cell,
                flip_x: *flip_x,
                flip_y: *flip_y,
                pivot: *pivot,
            },
            Matter::Skybox { color, size, texture, tint, shader, shader_params } => {
                MatterDoc::Skybox {
                    color: *color,
                    size: *size,
                    texture: texture.clone(),
                    tint: *tint,
                    shader: shader.clone(),
                    shader_params: shader_params.clone(),
                }
            }
            Matter::PostProcess {
                enabled,
                bloom,
                bloom_threshold,
                bloom_intensity,
                vignette,
                vignette_strength,
                vignette_radius,
                ao,
                ao_strength,
                ao_radius,
                posterize_bands,
                posterize_dither,
                posterize_chroma,
                tonemap,
                exposure,
                contrast,
                saturation,
                temperature,
                tint,
                lift,
                grade_gamma,
                gain,
                aberration,
                distortion,
                sharpen,
                denoise,
                grain,
                grain_size,
                dof_focus,
                dof_range,
                dof_near_range,
                dof_max_blur,
                dof_blades,
                dof_blade_rotation,
                dof_highlight,
                dof_quality,
                motion_blur,
                motion_samples,
                dof_show_focus,
                dof_focus_node,
                screen_shaders,
            } => MatterDoc::PostProcess {
                enabled: *enabled,
                bloom: *bloom,
                bloom_threshold: *bloom_threshold,
                bloom_intensity: *bloom_intensity,
                vignette: *vignette,
                vignette_strength: *vignette_strength,
                vignette_radius: *vignette_radius,
                ao: (*ao).into(),
                ao_strength: *ao_strength,
                ao_radius: *ao_radius,
                posterize_bands: *posterize_bands,
                posterize_dither: *posterize_dither,
                posterize_chroma: *posterize_chroma,
                tonemap: *tonemap,
                exposure: *exposure,
                contrast: *contrast,
                saturation: *saturation,
                temperature: *temperature,
                tint: *tint,
                lift: *lift,
                grade_gamma: *grade_gamma,
                gain: *gain,
                aberration: *aberration,
                distortion: *distortion,
                sharpen: *sharpen,
                denoise: *denoise,
                grain: *grain,
                grain_size: *grain_size,
                dof_focus: *dof_focus,
                dof_range: *dof_range,
                dof_max_blur: *dof_max_blur,
                dof_near_range: *dof_near_range,
                dof_blades: *dof_blades,
                dof_blade_rotation: *dof_blade_rotation,
                dof_highlight: *dof_highlight,
                dof_quality: *dof_quality,
                motion_blur: *motion_blur,
                motion_samples: *motion_samples,
                dof_show_focus: *dof_show_focus,
                dof_focus_node: dof_focus_node.clone(),
                screen_shaders: screen_shaders.iter().map(ScreenShaderDoc::from).collect(),
            },
        }
    }
}

impl MatterDoc {
    pub fn to_matter(&self) -> Matter {
        match self {
            MatterDoc::Primitive { shape, color } => {
                Matter::Primitive { shape: (*shape).into(), color: *color }
            }
            MatterDoc::Blob { scale } => Matter::Blob { scale: *scale },
            MatterDoc::Mesh { asset_path } => Matter::Mesh { asset_path: asset_path.clone() },
            MatterDoc::Empty => Matter::Empty,
            MatterDoc::Terrain { id, collision } => Matter::Terrain { id: *id, collision: collision.to_core() },
            MatterDoc::MapMesh { id, .. } => Matter::MapMesh { id: *id },
            MatterDoc::Camera {
                fov_y,
                active,
                target,
                cull_mask,
                target_w,
                target_h,
                target_hz,
                ortho,
                ortho_height,
                stack,
                post_after,
                draws,
                clear,
                near,
                far,
            } => {
                let (w, h) = Matter::clamp_target_size(*target_w, *target_h);
                let (near, far) = Matter::clamp_camera_planes(*near, *far);
                Matter::Camera {
                    fov_y: *fov_y,
                    active: *active,
                    target: target.clone(),
                    cull_mask: *cull_mask,
                    target_w: w,
                    target_h: h,
                    target_hz: target_hz.max(0.0),
                    ortho: *ortho,
                    // Clamped on the way in, so a hand-edited `.ron` with a zero
                    // height cannot hand a singular projection matrix to the
                    // renderer — every ray through its inverse would be NaN.
                    ortho_height: Matter::clamp_ortho_height(*ortho_height),
                    stack: stack.clone(),
                    post_after: *post_after,
                    draws: floptle_core::CameraDraws { clear: *clear, ..(*draws).into() },
                    near,
                    far,
                }
            }
            MatterDoc::PointLight { color, intensity, range, shape, shadows, spot, fog } => Matter::PointLight {
                fog: fog.max(0.0),
                spot_angle: spot.map(|s| s.angle).unwrap_or(floptle_core::OMNI_ANGLE),
                spot_softness: spot.map(|s| s.softness).unwrap_or_else(default_spot_softness),
                color: *color,
                intensity: *intensity,
                range: *range,
                shape: shape.to_shape(),
                shadows: *shadows,
            },
            MatterDoc::GravityVolume { radial, strength, radius } => Matter::GravityVolume {
                mode: if *radial { GravityMode::Radial } else { GravityMode::Down },
                strength: *strength,
                radius: *radius,
            },
            MatterDoc::WaterVolume {
                pool,
                radius,
                half_extents,
                density,
                drag,
                angular_drag,
                frozen,
                tint,
                visibility,
                underwater,
                waves,
            } => Matter::WaterVolume {
                kind: if *pool {
                    floptle_core::WaterKind::Pool
                } else {
                    floptle_core::WaterKind::Sea
                },
                radius: *radius,
                half_extents: *half_extents,
                density: *density,
                drag: *drag,
                angular_drag: *angular_drag,
                frozen: *frozen,
                tint: *tint,
                visibility: *visibility,
                underwater: *underwater,
                waves: waves.iter().map(floptle_core::water::Wave::from).collect(),
            },
            MatterDoc::LightProbes {
                half_extents,
                spacing,
                enabled,
                intensity,
                bounces,
                quality,
                leak,
                normal_bias,
                exclude_layers,
            } => Matter::LightProbes {
                half_extents: *half_extents,
                spacing: *spacing,
                enabled: *enabled,
                intensity: *intensity,
                bounces: *bounces,
                quality: *quality,
                leak: *leak,
                normal_bias: *normal_bias,
                exclude_layers: exclude_layers.clone(),
            },
            MatterDoc::NavMesh {
                id,
                half_extents,
                auto_bounds,
                layers,
                agent_radius,
                agent_height,
                max_slope,
                step_height,
                cell_size,
                enabled,
                auto_rebake,
                max_drop,
                max_jump,
                min_region_area,
            } => Matter::NavMesh {
                id: *id,
                half_extents: *half_extents,
                auto_bounds: *auto_bounds,
                layers: layers.clone(),
                // Clamped here rather than trusted, because these are hand-editable
                // and every one of them has a value that makes the bake do nothing
                // quietly. A zero cell size is an infinite grid; a zero height means
                // no surface ever has headroom; a negative radius erodes inward.
                agent_radius: agent_radius.max(0.0),
                agent_height: agent_height.max(0.01),
                max_slope: max_slope.clamp(0.0, 89.9),
                step_height: step_height.max(0.0),
                cell_size: cell_size.max(0.01),
                enabled: *enabled,
                auto_rebake: *auto_rebake,
                // Negative is the one value with no meaning at all here; zero
                // has one and it is "off", so it is left alone.
                max_drop: max_drop.max(0.0),
                max_jump: max_jump.max(0.0),
                min_region_area: min_region_area.max(0.0),
            },
            MatterDoc::NavLink { id, to, bidirectional, cost, area, duration, enabled } => {
                Matter::NavLink {
                    id: *id,
                    to: *to,
                    bidirectional: *bidirectional,
                    // A negative cost would make the router prefer going round in
                    // circles, which is a level that hangs rather than one that
                    // looks wrong.
                    cost: cost.max(0.0),
                    area: area.clone(),
                    duration: duration.max(0.0),
                    enabled: *enabled,
                }
            }
            MatterDoc::NavArea { half_extents, area, cost, blocks, enabled } => Matter::NavArea {
                half_extents: *half_extents,
                area: area.clone(),
                cost: cost.max(0.0),
                blocks: *blocks,
                enabled: *enabled,
            },
            MatterDoc::ReflectionProbe { half_extents, enabled, intensity, fade } => {
                Matter::ReflectionProbe {
                    half_extents: *half_extents,
                    enabled: *enabled,
                    intensity: *intensity,
                    // A zero box would cover nothing and read as a probe that
                    // does not work; a negative one would invert the slab test.
                    fade: fade.clamp(0.0, 1e4),
                }
            }
            MatterDoc::FieldShape { radius } => Matter::FieldShape { radius: *radius },
            MatterDoc::Tilemap { cols, rows, tile, data, tileset } => Matter::Tilemap {
                cols: *cols,
                rows: *rows,
                tile: *tile,
                data: data.clone(),
                tileset: tileset.clone(),
            },
            MatterDoc::SpriteBatch { size } => Matter::SpriteBatch { size: *size },
            MatterDoc::Sprite { ppu, size, cell, flip_x, flip_y, pivot } => Matter::Sprite {
                ppu: *ppu,
                size: *size,
                cell: *cell,
                flip_x: *flip_x,
                flip_y: *flip_y,
                pivot: *pivot,
            },
            MatterDoc::Skybox { color, size, texture, tint, shader, shader_params } => {
                Matter::Skybox {
                    color: *color,
                    size: *size,
                    texture: texture.clone(),
                    tint: *tint,
                    shader: shader.clone(),
                    shader_params: shader_params.clone(),
                }
            }
            MatterDoc::PostProcess {
                enabled,
                bloom,
                bloom_threshold,
                bloom_intensity,
                vignette,
                vignette_strength,
                vignette_radius,
                ao,
                ao_strength,
                ao_radius,
                posterize_bands,
                posterize_dither,
                posterize_chroma,
                tonemap,
                exposure,
                contrast,
                saturation,
                temperature,
                tint,
                lift,
                grade_gamma,
                gain,
                aberration,
                distortion,
                sharpen,
                denoise,
                grain,
                grain_size,
                dof_focus,
                dof_range,
                dof_near_range,
                dof_max_blur,
                dof_blades,
                dof_blade_rotation,
                dof_highlight,
                dof_quality,
                motion_blur,
                motion_samples,
                dof_show_focus,
                dof_focus_node,
                screen_shaders,
            } => Matter::PostProcess {
                enabled: *enabled,
                bloom: *bloom,
                bloom_threshold: *bloom_threshold,
                bloom_intensity: *bloom_intensity,
                vignette: *vignette,
                vignette_strength: *vignette_strength,
                vignette_radius: *vignette_radius,
                ao: ao.to_mode(),
                ao_strength: *ao_strength,
                ao_radius: *ao_radius,
                posterize_bands: *posterize_bands,
                posterize_dither: *posterize_dither,
                posterize_chroma: *posterize_chroma,
                tonemap: *tonemap,
                exposure: *exposure,
                contrast: *contrast,
                saturation: *saturation,
                temperature: *temperature,
                tint: *tint,
                lift: *lift,
                grade_gamma: *grade_gamma,
                gain: *gain,
                aberration: *aberration,
                distortion: *distortion,
                sharpen: *sharpen,
                denoise: *denoise,
                grain: *grain,
                grain_size: *grain_size,
                dof_focus: *dof_focus,
                dof_range: *dof_range,
                dof_max_blur: *dof_max_blur,
                dof_near_range: *dof_near_range,
                dof_blades: *dof_blades,
                dof_blade_rotation: *dof_blade_rotation,
                dof_highlight: *dof_highlight,
                dof_quality: *dof_quality,
                motion_blur: *motion_blur,
                motion_samples: *motion_samples,
                dof_show_focus: *dof_show_focus,
                dof_focus_node: dof_focus_node.clone(),
                screen_shaders: screen_shaders
                    .iter()
                    .map(ScreenShaderDoc::to_screen_shader)
                    .collect(),
            },
        }
    }
}

impl From<Shape> for ShapeDoc {
    fn from(s: Shape) -> Self {
        match s {
            Shape::Cube => ShapeDoc::Cube,
            Shape::Sphere => ShapeDoc::Sphere,
            Shape::Capsule => ShapeDoc::Capsule,
            Shape::Plane => ShapeDoc::Plane,
        }
    }
}
impl From<ShapeDoc> for Shape {
    fn from(s: ShapeDoc) -> Self {
        match s {
            ShapeDoc::Cube => Shape::Cube,
            ShapeDoc::Sphere => Shape::Sphere,
            ShapeDoc::Capsule => Shape::Capsule,
            ShapeDoc::Plane => Shape::Plane,
        }
    }
}

/// Serializable lighting for the scene's mandatory Lighting node, mirroring
/// [`floptle_core::Light`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct LightDoc {
    #[serde(default = "default_light_direction")]
    pub direction: [f32; 3],
    /// Stars mode: the directional light turns off and celestial bodies with
    /// `luminosity > 0` become the key lights (radial terminators + shadows,
    /// genuinely dark far sides, multiple stars). Pre-star scenes → off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stars: bool,
    /// Stars mode: the brightest star lights from `direction` (see
    /// `floptle_core::Light::key_override`). Older scenes → off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub key_override: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub key_override_color: bool,
    #[serde(default = "white3")]
    pub color: [f32; 3],
    #[serde(default = "default_light_ambient")]
    pub ambient: [f32; 3],
    /// The base light every 2D surface gets. White by default, so a scene that
    /// never turns it down looks as if 2D lighting were off.
    #[serde(default = "white3", skip_serializing_if = "is_white3")]
    pub ambient_2d: [f32; 3],
    /// Every 2D light's shadows, on or off. Written only when off.
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub shadows_2d: bool,
    /// Pixels between 2D shadow samples. Written only when not 1.
    #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
    pub shadow_step_2d: f32,
    #[serde(default = "one_f32")]
    pub intensity: f32,
    // Sun shadows (SDF field march). Pre-shadow scenes deserialize to the defaults.
    #[serde(default = "true_bool")]
    pub shadows: bool,
    #[serde(default = "default_shadow_softness")]
    pub shadow_softness: f32,
    #[serde(default = "one_f32")]
    pub shadow_strength: f32,
    #[serde(default)]
    pub shadow_tint: [f32; 3],
    #[serde(default)]
    pub shadow_quantize: u32,
    #[serde(default)]
    pub shadow_dither: bool,
    #[serde(default = "default_shadow_distance")]
    pub shadow_distance: f32,
    #[serde(default = "default_shadow_steps", skip_serializing_if = "is_default_shadow_steps")]
    pub shadow_steps: u32,
    /// Sun shadows from a shadow map (see `Light::shadow_map`). Off, and not
    /// written, by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shadow_map: bool,
    /// The shadow map's edge in texels (see `Light::shadow_map_size`); 2048,
    /// and not written, by default.
    #[serde(default = "default_shadow_map_size", skip_serializing_if = "is_default_shadow_map_size")]
    pub shadow_map_size: u32,
    /// The shadow map's near cascade (see `Light::shadow_near_distance`);
    /// `Light::SHADOW_NEAR_DISTANCE`, and not written, by default. It draws
    /// only past a 160 m reach, so a scene from before whose map was
    /// fine renders as it did.
    #[serde(default = "default_shadow_near_distance", skip_serializing_if = "is_default_shadow_near_distance")]
    pub shadow_near_distance: f32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shadow_near_always: bool,
    /// The shadow map's normal offset and depth bias, in its texels (see
    /// `Light::shadow_normal_offset`); 1.5 and 2, and not written, by default.
    #[serde(default = "default_shadow_normal_offset", skip_serializing_if = "is_default_shadow_normal_offset")]
    pub shadow_normal_offset: f32,
    #[serde(default = "default_shadow_depth_bias", skip_serializing_if = "is_default_shadow_depth_bias")]
    pub shadow_depth_bias: f32,
    /// How far the sun turns before the shadow map follows it, in degrees (see
    /// `Light::shadow_sun_step`); `Light::SHADOW_SUN_STEP`, and not written,
    /// by default.
    #[serde(default = "default_shadow_sun_step", skip_serializing_if = "is_default_shadow_sun_step")]
    pub shadow_sun_step: f32,
    /// Contact shadows default off: they cost a screen-space trace per lit
    /// fragment, and a scene that never asked for them should not start paying.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub contact_shadows: bool,
    #[serde(default = "default_contact_length")]
    pub contact_length: f32,
    #[serde(default = "default_contact_steps")]
    pub contact_steps: u32,
    #[serde(default = "default_contact_strength")]
    pub contact_strength: f32,
    /// Screen-space reflections default off, on the same principle contact
    /// shadows do: they cost a march per reflective pixel and a copy of the
    /// frame, so an existing scene must load doing exactly what it did.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reflections: bool,
    #[serde(default = "default_reflection_distance")]
    pub reflection_distance: f32,
    #[serde(default = "default_reflection_steps")]
    pub reflection_steps: u32,
    #[serde(default = "default_reflection_thickness")]
    pub reflection_thickness: f32,
    #[serde(default = "default_reflection_clamp")]
    pub reflection_clamp: f32,
    #[serde(default = "default_refraction_layers")]
    pub refraction_layers: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fog: bool,
    #[serde(default = "default_fog_color")]
    pub fog_color: [f32; 3],
    #[serde(default = "default_fog_start")]
    pub fog_start: f32,
    #[serde(default = "default_fog_end")]
    pub fog_end: f32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fog_dither: bool,
    #[serde(default = "default_fog_dither_strength")]
    pub fog_dither_strength: f32,
    /// Volumetric mode: a height-bounded, noise-broken fog layer marched per
    /// pixel instead of the flat distance ramp. Pre-volumetric scenes → off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fog_volumetric: bool,
    #[serde(default = "default_fog_density")]
    pub fog_density: f32,
    #[serde(default = "default_fog_height")]
    pub fog_height: f32,
    #[serde(default = "default_fog_falloff")]
    pub fog_falloff: f32,
    #[serde(default = "default_fog_noise")]
    pub fog_noise: f32,
    #[serde(default = "default_fog_noise_scale")]
    pub fog_noise_scale: f32,
    /// Volumetric light injection. These default to lit rather than to a flat
    /// look: a fog layer that ignores the sun standing behind it is what makes
    /// volumetric mode read as a grey wash, and a scene saved without the field
    /// wants the light, not a preserved wash. Set `fog_light: 0` for the flat
    /// look exactly.
    #[serde(default = "default_fog_light")]
    pub fog_light: f32,
    #[serde(default = "default_fog_anisotropy")]
    pub fog_anisotropy: f32,
    /// How strongly each kind of light scatters in volumetric fog, and a
    /// ceiling on the result (see `Light::fog_sun` and its siblings). Not
    /// written at their defaults, so an old scene reads and saves as before.
    #[serde(default = "one_f32", skip_serializing_if = "is_one")]
    pub fog_sun: f32,
    #[serde(default = "one_f32", skip_serializing_if = "is_one")]
    pub fog_lamps: f32,
    #[serde(default = "one_f32", skip_serializing_if = "is_one")]
    pub fog_ambient: f32,
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub fog_clamp: f32,
    /// `Light::fog_normalize`: the fog colour is the look, not the albedo.
    /// Off, and not written, by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fog_normalize: bool,
    #[serde(default = "default_fog_steps")]
    pub fog_steps: u32,
    #[serde(default = "true_bool")]
    pub fog_shafts: bool,
    /// Shafts from the sun shadow map (see `Light::fog_shafts_map`). Off, and
    /// not written, by default: an old scene's shafts march as they did.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fog_shafts_map: bool,
    /// How much of the flat depth ramp the sky takes at the horizon (0..1).
    ///
    /// Fog that tints surfaces and stops there only reads as fog while its
    /// colour is near the sky's; a darker fog turns distant geometry into a
    /// silhouette against a background that has not moved. At 1 the sky takes
    /// the ramp too; at 0 it stays untouched, which a stylised scene may want.
    ///
    /// Weighted toward the horizon, never flat: straight up the sky keeps what
    /// is painted there, so a skybox survives. Volumetric fog is a real medium
    /// and reaches the sky on its own, so it ignores this.
    #[serde(default = "default_fog_sky")]
    pub fog_sky: f32,
    /// Fog measured from the nearest celestial body rather than world `y`: see
    /// `Light::fog_follows_body`. Off for every scene saved before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fog_follows_body: bool,
    /// `Light::sky_cache_reach`: the reach `skyOcclusion` is cached at. 0 (off)
    /// for every scene saved before it existed, and not written while off.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub sky_cache_reach: f32,
}

fn default_shadow_softness() -> f32 {
    0.35
}
fn default_shadow_distance() -> f32 {
    150.0
}
fn default_shadow_steps() -> u32 {
    64
}
fn is_default_shadow_steps(n: &u32) -> bool {
    *n == 64
}
fn default_camera_near() -> f32 {
    Matter::CAMERA_NEAR
}
fn is_default_camera_near(v: &f32) -> bool {
    *v == Matter::CAMERA_NEAR
}
fn default_camera_far() -> f32 {
    Matter::CAMERA_FAR
}
fn is_default_camera_far(v: &f32) -> bool {
    *v == Matter::CAMERA_FAR
}
fn default_shadow_map_size() -> u32 {
    2048
}
fn is_default_shadow_map_size(n: &u32) -> bool {
    *n == 2048
}
fn default_shadow_near_distance() -> f32 {
    Light::SHADOW_NEAR_DISTANCE
}
fn is_default_shadow_near_distance(v: &f32) -> bool {
    *v == Light::SHADOW_NEAR_DISTANCE
}
fn default_shadow_normal_offset() -> f32 {
    1.5
}
fn is_default_shadow_normal_offset(v: &f32) -> bool {
    *v == 1.5
}
fn default_shadow_depth_bias() -> f32 {
    2.0
}
fn is_default_shadow_depth_bias(v: &f32) -> bool {
    *v == 2.0
}
fn default_shadow_sun_step() -> f32 {
    floptle_core::Light::SHADOW_SUN_STEP
}
fn is_default_shadow_sun_step(v: &f32) -> bool {
    *v == floptle_core::Light::SHADOW_SUN_STEP
}
fn default_fog_sky() -> f32 {
    1.0
}
fn default_fog_color() -> [f32; 3] {
    [0.6, 0.65, 0.72]
}
fn default_fog_start() -> f32 {
    40.0
}
fn default_fog_end() -> f32 {
    200.0
}
fn default_fog_dither_strength() -> f32 {
    0.5
}
fn default_fog_density() -> f32 {
    0.02
}
fn default_fog_height() -> f32 {
    6.0
}
fn default_fog_falloff() -> f32 {
    8.0
}
fn default_fog_noise() -> f32 {
    0.5
}
fn default_fog_noise_scale() -> f32 {
    24.0
}
fn default_contact_length() -> f32 {
    0.35
}
fn default_contact_steps() -> u32 {
    12
}
fn default_contact_strength() -> f32 {
    0.9
}
fn default_reflection_distance() -> f32 {
    30.0
}
fn default_reflection_steps() -> u32 {
    32
}
fn default_reflection_thickness() -> f32 {
    0.5
}
fn default_reflection_clamp() -> f32 {
    8.0
}
fn default_refraction_layers() -> u32 {
    2
}
fn default_fog_light() -> f32 {
    1.0
}
fn default_fog_anisotropy() -> f32 {
    0.6
}
fn default_fog_steps() -> u32 {
    16
}

impl Default for LightDoc {
    fn default() -> Self {
        Self::from(&Light::default())
    }
}

impl From<&Light> for LightDoc {
    fn from(l: &Light) -> Self {
        Self {
            direction: l.direction,
            stars: l.stars,
            key_override: l.key_override,
            key_override_color: l.key_override_color,
            color: l.color,
            ambient: l.ambient,
            ambient_2d: l.ambient_2d,
            shadows_2d: l.shadows_2d,
            shadow_step_2d: l.shadow_step_2d,
            intensity: l.intensity,
            shadows: l.shadows,
            shadow_softness: l.shadow_softness,
            shadow_strength: l.shadow_strength,
            shadow_tint: l.shadow_tint,
            shadow_quantize: l.shadow_quantize,
            shadow_dither: l.shadow_dither,
            shadow_distance: l.shadow_distance,
            shadow_steps: l.shadow_steps,
            shadow_map: l.shadow_map,
            shadow_map_size: l.shadow_map_size,
            shadow_near_distance: l.shadow_near_distance,
            shadow_near_always: l.shadow_near_always,
            shadow_normal_offset: l.shadow_normal_offset,
            shadow_depth_bias: l.shadow_depth_bias,
            shadow_sun_step: l.shadow_sun_step,
            contact_shadows: l.contact_shadows,
            contact_length: l.contact_length,
            contact_steps: l.contact_steps,
            contact_strength: l.contact_strength,
            reflections: l.reflections,
            reflection_distance: l.reflection_distance,
            reflection_steps: l.reflection_steps,
            reflection_thickness: l.reflection_thickness,
            reflection_clamp: l.reflection_clamp,
            refraction_layers: l.refraction_layers,
            fog: l.fog,
            fog_color: l.fog_color,
            fog_start: l.fog_start,
            fog_end: l.fog_end,
            fog_dither: l.fog_dither,
            fog_dither_strength: l.fog_dither_strength,
            fog_volumetric: l.fog_volumetric,
            fog_density: l.fog_density,
            fog_height: l.fog_height,
            fog_falloff: l.fog_falloff,
            fog_noise: l.fog_noise,
            fog_noise_scale: l.fog_noise_scale,
            fog_light: l.fog_light,
            fog_anisotropy: l.fog_anisotropy,
            fog_sun: l.fog_sun,
            fog_lamps: l.fog_lamps,
            fog_ambient: l.fog_ambient,
            fog_clamp: l.fog_clamp,
            fog_normalize: l.fog_normalize,
            fog_steps: l.fog_steps,
            fog_shafts: l.fog_shafts,
            fog_shafts_map: l.fog_shafts_map,
            fog_sky: l.fog_sky,
            fog_follows_body: l.fog_follows_body,
            sky_cache_reach: l.sky_cache_reach,
        }
    }
}

impl LightDoc {
    pub fn to_light(self) -> Light {
        Light {
            direction: self.direction,
            stars: self.stars,
            key_override: self.key_override,
            key_override_color: self.key_override_color,
            color: self.color,
            ambient: self.ambient,
            ambient_2d: self.ambient_2d,
            shadows_2d: self.shadows_2d,
            shadow_step_2d: self.shadow_step_2d.clamp(1.0, 8.0),
            intensity: self.intensity,
            shadows: self.shadows,
            shadow_softness: self.shadow_softness,
            shadow_strength: self.shadow_strength,
            shadow_tint: self.shadow_tint,
            shadow_quantize: self.shadow_quantize,
            shadow_dither: self.shadow_dither,
            shadow_distance: self.shadow_distance,
            shadow_steps: self.shadow_steps.clamp(8, 64),
            shadow_map: self.shadow_map,
            shadow_map_size: self.shadow_map_size.clamp(512, 4096).next_power_of_two(),
            shadow_near_distance: self.shadow_near_distance.clamp(0.0, 400.0),
            shadow_near_always: self.shadow_near_always,
            shadow_normal_offset: self.shadow_normal_offset.clamp(0.0, 16.0),
            shadow_depth_bias: self.shadow_depth_bias.clamp(0.0, 16.0),
            // NaN (a hand-edited file) is the default rather than off.
            shadow_sun_step: if self.shadow_sun_step.is_nan() { floptle_core::Light::SHADOW_SUN_STEP } else { self.shadow_sun_step.clamp(0.0, 5.0) },
            contact_shadows: self.contact_shadows,
            contact_length: self.contact_length.clamp(0.01, 20.0),
            contact_steps: self.contact_steps.clamp(2, 32),
            contact_strength: self.contact_strength.clamp(0.0, 1.0),
            reflections: self.reflections,
            // Fenced for the same reason the contact trace is: these come off
            // disk, and a hand-edited or hand-migrated scene must not be able to
            // ask for a zero-step march or a reach that walks the whole level.
            reflection_distance: self.reflection_distance.clamp(0.1, 500.0),
            reflection_steps: self.reflection_steps.clamp(8, 64),
            reflection_thickness: self.reflection_thickness.clamp(0.01, 20.0),
            // 0 is meaningful — it means no ceiling — so the floor is 0 and not
            // some small positive number that would quietly darken every mirror.
            reflection_clamp: self.reflection_clamp.clamp(0.0, 10_000.0),
            refraction_layers: self
                .refraction_layers
                .clamp(1, floptle_core::Light::MAX_REFRACTION_LAYERS),
            fog: self.fog,
            fog_color: self.fog_color,
            fog_start: self.fog_start,
            fog_end: self.fog_end,
            fog_dither: self.fog_dither,
            fog_dither_strength: self.fog_dither_strength,
            fog_volumetric: self.fog_volumetric,
            fog_density: self.fog_density,
            fog_height: self.fog_height,
            fog_falloff: self.fog_falloff,
            fog_noise: self.fog_noise,
            fog_noise_scale: self.fog_noise_scale,
            fog_light: self.fog_light,
            fog_anisotropy: self.fog_anisotropy,
            fog_sun: self.fog_sun.max(0.0),
            fog_lamps: self.fog_lamps.max(0.0),
            fog_ambient: self.fog_ambient.max(0.0),
            fog_clamp: self.fog_clamp.max(0.0),
            fog_normalize: self.fog_normalize,
            fog_steps: self.fog_steps.clamp(2, 64),
            fog_shafts: self.fog_shafts,
            fog_shafts_map: self.fog_shafts_map,
            fog_sky: self.fog_sky.clamp(0.0, 1.0),
            fog_follows_body: self.fog_follows_body,
            // Off for anything not above 0 (a NaN included), and fenced.
            sky_cache_reach: Light { sky_cache_reach: self.sky_cache_reach, ..Light::default() }.sky_cache().unwrap_or(0.0),
        }
    }
}

/// Floptle Cloud, as a project knows it: which registered game this is, and
/// the key that proves it.
///
/// The key is not a secret. It ships inside every build, which is what lets an
/// exported game host on a managed relay, and it buys accounting rather than
/// authentication: it says which developer's plan a session meters against.
/// Rotation, revocation and the usage graph live in the portal.
///
/// Absent means the project is not connected to Cloud, which is the default.
/// Hosting directly and hosting on a self-hosted relay both work without it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct CloudProjectSettings {
    /// The game's slug in the registry — `forgery`, say. What the portal calls
    /// it and what `/games/{slug}` addresses.
    #[serde(default)]
    pub game: String,
    /// The game key, `fk_live_…`.
    #[serde(default)]
    pub key: String,
}

impl CloudProjectSettings {
    /// Is there actually a key here? A `cloud:` block with an empty key is a
    /// project somebody started connecting and did not finish, and it must not
    /// be presented to a relay as though it were real — an empty string is
    /// refused as an unknown key, which reads as "your key is wrong" rather
    /// than "you have not finished connecting".
    pub fn is_connected(&self) -> bool {
        !self.key.trim().is_empty()
    }
}

/// Whether `id` can name a player's data folder on every platform: 1–64
/// letters, digits, `.`, `-` or `_`, not starting with a `.`, and not a name
/// Windows reserves.
pub fn valid_data_id(id: &str) -> bool {
    const RESERVED: &[&str] = &["con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "lpt1", "lpt2", "lpt3"];
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
        && !id.ends_with('.')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && !RESERVED.contains(&id.split('.').next().unwrap_or("").to_ascii_lowercase().as_str())
}

/// A data folder name made from a game's title: lower case, runs of anything
/// else turned into one `-`. `"Free Flier!"` → `"free-flier"`.
pub fn data_id_from_title(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let mut id: String = out.trim_end_matches('-').chars().take(64).collect();
    while id.ends_with(['-', '.']) {
        id.pop();
    }
    if valid_data_id(&id) { id } else { format!("game-{id}").chars().take(64).collect::<String>().trim_end_matches('-').to_string() }
}

/// Project-wide Steam integration settings. `None` = not a Steam build —
/// Steam lifecycle never activates and every `steam.*` Lua call answers
/// through `NullPlatform`. See the Steam integration plan.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SteamProjectSettings {
    /// This project's Steamworks App ID. `floptle run` with a `steam` block
    /// present but `app_id` left at `0` falls back to Spacewar (480) so
    /// dev-time testing never needs a partner account.
    #[serde(default)]
    pub app_id: u32,
}

/// Which `vec3` a project's scripts get.
///
/// World coordinates are f64 ([`TransformDoc::translation`] is `[f64; 3]`),
/// and a solar-system-scale game needs every bit of that. Luau's native
/// vectors are f32x3, immutable, and cost no allocation and no collector time.
/// Neither suits every project, so each project chooses.
///
/// The choice is written into `project.ron` rather than inferred. A project
/// that predates the setting is pinned to [`Exact`](Self::Exact) the first
/// time it loads and the value is saved back, so a later release cannot change
/// it under a shipped game. Only a new project starts at
/// [`Fast`](Self::Fast).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ScriptVec3Doc {
    /// Today's vector: 64-bit components in a userdata, and mutable.
    ///
    /// The default for every project that existed before the setting did.
    #[default]
    Exact,
    /// Luau's native vector: 32-bit components, immutable, no allocation.
    ///
    /// f32 holds about 7 significant digits, so a coordinate past ~131 km from
    /// the origin (2^17 at metre units) can no longer resolve a centimetre.
    /// A game that lives inside that radius pays nothing for the speed; one
    /// that does not wants [`Exact`](Self::Exact).
    Fast,
}

/// The anisotropy a project takes when it sets none: sharp ground and water
/// into the distance for a small cost on the texture units.
pub const DEFAULT_ANISOTROPY: u32 = 8;

/// Project-wide render settings — the PS1/PS2-style knobs that apply to every
/// scene. Saved to `project.ron`, edited in the editor's Project Settings.
///
/// Post-processing moved to the per-scene `PostProcess` node ([`MatterDoc::PostProcess`]);
/// the `bloom`/`vignette` fields below are **legacy** — still read so an old
/// `project.ron`'s look can be migrated onto a scene's node, but never written back.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProjectConfigDoc {
    #[serde(default = "true_bool")]
    pub retro: bool,
    #[serde(default = "default_retro_height")]
    pub retro_height: u32,
    /// Fixed internal width for the retro target, in pixels. `0` derives it
    /// from the window's aspect.
    ///
    /// A derived width means the amount of world on screen changes with the
    /// window: a 2.0-aspect panel shows 12% more than 16:9, a difficulty
    /// setting nobody chose. Pinned, the framing is the same everywhere and the
    /// leftover becomes bars rather than extra world.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub retro_width: u32,
    /// Upscale the retro composite by a whole number and centre it, letterboxing
    /// the remainder, instead of stretching it to fill.
    ///
    /// A fractional upscale puts some source rows on two screen pixels and some
    /// on three; on pixel art with a small font that is the difference between
    /// crisp and mush, and it changes with every window size. Off by default —
    /// stretching is what every existing project is drawn against.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retro_integer_scale: bool,

    // --- The era's artefacts, project-wide. ----------------------------------
    // The four per-material retro knobs, said once for the whole project so a
    // game does not set them on every material it owns or imports. All default
    // to off, and each folds into a material through
    // `floptle_core::Retro::under`, which holds the precedence rule.
    //
    // They reach raster meshes: primitives, models, tilemaps, map geometry,
    // skinned characters. SDF matter and terrain are raymarched and have no
    // vertices to snap.
    /// Snap every surface's vertices to a screen grid of this many steps across
    /// the viewport — the PS1's integer vertex coordinates. `0` = off. A
    /// material with its own jitter keeps it; one marked exempt takes none.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retro_jitter: f32,
    /// Interpolate every surface's UVs without the perspective divide.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retro_affine_uv: bool,
    /// Light every surface per vertex instead of per pixel (Gouraud).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retro_vertex_lit: bool,
    /// Draw every partial opacity as screen-door dither instead of blending.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retro_dither_alpha: bool,

    /// How finished frames reach the display.
    ///
    /// `On` is classic vsync and the default. It is a setting because on some
    /// compositors vsync presents at a fraction of the refresh rate — a window
    /// doing nothing but clearing itself can sit at a flat 20 fps on a 60 Hz
    /// display — and with the mode hardcoded a project had no way to tell that
    /// apart from the engine being slow, let alone escape it.
    #[serde(default)]
    pub vsync: VsyncDoc,

    /// What the game does when its fixed tick costs more than the time it
    /// simulates. `SlowMotion` (the default) runs one tick per frame, so the
    /// game plays slower but stays responsive; `CatchUp` drains every banked
    /// tick, which on an overloaded machine drops the frame rate to a crawl.
    /// A networked session always catches up, whatever this says.
    #[serde(default, skip_serializing_if = "TickOverloadDoc::is_default")]
    pub tick_overload: TickOverloadDoc,

    /// The most wall time, in milliseconds, one frame spends running fixed
    /// ticks. Past it the time still banked is dropped rather than carried,
    /// so a tick that is expensive but still under its slice cannot compound
    /// into frames of several ticks each. What a game gives up: while the
    /// ticks are expensive it runs slower than real time. A new project
    /// starts at [`NEW_PROJECT_TICK_BUDGET_MS`]; `None` (every project made
    /// before that, and anyone who set it to 0) runs every banked tick. A
    /// networked session always catches up, whatever this says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_budget_ms: Option<f32>,

    /// Which clock scripts read as `time` and `dt`. `Frame` (the default, and
    /// every project made before it) keeps real time; `Simulation` keeps the
    /// physics, so script timers stay true when the catch-up budget or slow
    /// motion drops ticks. `simTime` and `simDt` are the simulation's clock
    /// either way.
    #[serde(default, skip_serializing_if = "ScriptClockDoc::is_default")]
    pub script_clock: ScriptClockDoc,

    /// How far, in metres, the camera may get from the physics' floating
    /// origin before the origin moves to it. Physics positions are kept to
    /// a fixed number of digits around the origin, so a body this far away
    /// moves in steps of about one part in sixteen million of it: 0.25 mm at
    /// 4 km. Nearer keeps everything near the camera finer; the origin then
    /// moves more often, shifting every body by an exact whole number of
    /// metres, so nothing jumps. `None` (the default, and every project
    /// made before it existed) is 4,096 m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_rebase_m: Option<f64>,

    /// How many baked volumes (terrains, then collidable meshes nearest the
    /// camera) the distance-field sun shadows and AO fold in at once, up to 32.
    /// Each one adds a little to every shadow ray that passes near it, so a
    /// game short on GPU can lower it; the meshes beyond it still draw and
    /// collide, they just cast no distance-field shadow while they're far.
    #[serde(default = "default_shadow_volumes", skip_serializing_if = "is_default_shadow_volumes")]
    pub shadow_volumes: u32,

    /// The size each terrain palette layer is stored at, in texels a side:
    /// 256, 512 or 1024 (another number rounds down to one of them). A
    /// bigger layer keeps a photographed ground sharp at the player's feet;
    /// each step quadruples the memory, about 10.7, 42.7 and 170.7 MiB for
    /// the 32 layers with their mips.
    #[serde(default = "default_terrain_layer_size", skip_serializing_if = "is_default_terrain_layer_size")]
    pub terrain_layer_size: u32,

    /// The fraction of the window the 3D scene renders at, 0.25 to 1, upscaled
    /// smoothly to fill it; the game UI stays at full resolution. The setting
    /// that rescues a weak GPU: pixel count is most of what a frame costs.
    /// Retro mode, when on, decides the resolution instead.
    #[serde(default = "default_render_scale", skip_serializing_if = "is_default_render_scale")]
    pub render_scale: f32,

    /// The most pixels the 3D scene renders at, before `render_scale`: past
    /// it the scene renders at the fraction of the window that holds this
    /// many, upscaled smoothly, while the game UI stays at the window's full
    /// resolution. A phone's screen is two to three times the pixels of the
    /// page it shows on each side, and pixel count is most of what a frame
    /// costs. `None` is the engine's default: in a browser
    /// [`DEFAULT_WEB_MAX_SCENE_PIXELS`] (a mid-range phone's whole screen,
    /// 2560 × 1080), elsewhere no limit. `0` is no limit anywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_scene_pixels: Option<u32>,

    /// How long one pass of the scripts may run, in milliseconds of the
    /// script thread's own CPU time, before the script is stopped as a runaway
    /// loop. `None` is the engine's default (2 s). For a game whose scripts
    /// legitimately do long work in one pass, such as generating a world.
    /// `floptle run`/`play --script-budget-ms` overrides it for that run; a
    /// dedicated server keeps its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_budget_ms: Option<u64>,

    /// How many seconds a vector picture (`.svg`) may go undrawn before the
    /// pixels it was drawn at for the screen are let go and it drops back to
    /// its authored size. It is drawn sharp again, off the frame, the moment
    /// it is back in view. `None` is the engine's default (5 s); `0` never
    /// lets go, as before this setting existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub svg_idle_seconds: Option<f32>,

    /// The most memory, in MiB, the pixels drawn from vector pictures may
    /// hold before pictures nothing is drawing are cut down further, below
    /// their authored size, longest unused first. Pictures on screen are
    /// never cut. `None` is the engine's default (512 MiB); `0` is no budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub svg_budget_mb: Option<u32>,

    /// How sharp vector pictures are drawn for the screen, as a share of the
    /// pixels they cover there: 1 draws them at the size they are shown, 0.5
    /// at half that on each side (a quarter of the memory, sampled smoothly
    /// up), down to 0.25. A weak GPU's setting. `None` is 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub svg_detail: Option<f32>,

    /// **Texture streaming.** On: the pictures the scene's nodes wear are
    /// loaded off the frame, on workers, and only for nodes that are switched
    /// on (and, with [`Self::texture_stream_radius`], near the camera); a node
    /// draws nothing until its picture has arrived, and a picture no
    /// switched-on node wears any more is let go of after
    /// [`Self::texture_unload_seconds`]. A world that switches off the rooms
    /// far from its players then holds only the pictures of the rooms near
    /// them, and loading it never stops a frame to read every picture in it.
    /// `None` is off: every picture any node wears is loaded on the frame
    /// that first draws the scene, as before this setting existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_streaming: Option<bool>,

    /// With texture streaming on: only nodes within this many units of the
    /// active camera have their pictures loaded. `None` (or 0) is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_stream_radius: Option<f32>,

    /// **Region streaming.** How the contents of the scene's stream regions
    /// (nodes with a `stream_region`) are switched on near the focus nodes and
    /// off far from them. `None` is the engine's defaults; a scene with no
    /// regions is untouched either way. See [`StreamRegionsDoc`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_regions: Option<StreamRegionsDoc>,

    /// With texture streaming on: seconds a streamed picture no switched-on
    /// node near the camera wears is kept before it is let go of. `None` is
    /// the engine's default (8 s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_unload_seconds: Option<f32>,

    /// The 2D lighting quality: 0 High, 1 Medium, 2 Low (see the renderer's
    /// `Raster::set_light2d_quality`). `None` is High.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_2d_quality: Option<u8>,

    /// Whether the renderer may draw through its lean shader builds: the
    /// sprite shader for buckets of unlit sprites, and `.flsl` materials with
    /// the fog compiled out, in frames without fog or air. `None` is on.
    /// `Some(false)` draws everything through the full shaders, for comparing
    /// the two or ruling the lean ones out while debugging; the picture is
    /// the same either way. A script overrides it with `app.setLeanShaders`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lean_shaders: Option<bool>,

    /// How much detail a reflection probe's capture keeps.
    ///
    /// A probe's picture spans a full turn across its width, so its width is the
    /// finest thing a mirror in that room can show. Too little and no roughness
    /// setting recovers it — the surface reads as frosted however it is
    /// authored. The cost is paid at capture, not per frame.
    #[serde(default)]
    pub probe_detail: ProbeDetailDoc,

    #[serde(default = "true_bool")]
    pub matter: bool,
    /// The game's title: names exported builds (their binary + window title).
    /// `None` = untitled (exports fall back to the project folder's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The scene a build boots into, as a project-root-relative path
    /// (e.g. `scenes/first.ron`). The editor opens it on project load too, so
    /// what you see is what ships. `None` = the `scenes/first.ron` convention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_scene: Option<String>,
    /// The engine version this project targets — written by the Hub / `--new`, read by
    /// the Hub to launch the matching install. Advisory (the editor doesn't enforce it);
    /// `None` on projects created before the Hub existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    /// The name of the folder an exported game keeps a player's data in:
    /// saves, `replays/`, and everything a script writes under `user://`.
    /// Stable across versions and titles on purpose — a new build finds the
    /// last one's data by it, so changing it leaves every player's progress
    /// behind. Letters, digits, `.`, `-`, `_`. `None` until the first export,
    /// which derives one from the title and writes it here. See
    /// [`valid_data_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_id: Option<String>,
    /// An optional publisher folder the data folder sits inside on Windows
    /// (`%APPDATA%\<studio>\<data_id>`). Same characters as `data_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub studio: Option<String>,
    /// Steam integration settings. `None` = not a Steam build. Copied forward
    /// into the exported `GameManifest` at export time, since `project.ron`
    /// itself isn't part of the shipped bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam: Option<SteamProjectSettings>,
    /// Floptle Cloud, if this project is connected to a game there. `None` =
    /// it is not, which is the default and stays the default: everything about
    /// multiplayer works without it, on a self-hosted relay or a direct
    /// connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudProjectSettings>,
    /// The project's collision/query **layers**, by name (up to 32; "Default"
    /// is implicit and always index 0 — it need not be listed). Nodes reference
    /// these by name ([`NodeDoc::layer`]); Project Settings edits them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<String>,
    /// Collision-matrix exceptions: pairs of layer names that do not collide
    /// (everything collides by default, so this stays tiny and readable).
    /// Pairs naming a since-removed layer are ignored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_collide: Vec<(String, String)>,
    /// The project's sorting layers, back to front, by name. "Default" is
    /// implicit and always first; it need not be listed.
    ///
    /// Separate from `layers`: collision layers answer "does this hit that" and
    /// sorting layers answer "which draws in front". A Background that collides
    /// with nothing and a Player that does still sort independently of either
    /// fact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sorting_layers: Vec<String>,
    /// The project's UI font: a project-relative `.ttf`/`.otf` path used
    /// wherever no font is named — `draw.text`, a `ui.make` label, an element
    /// whose style sets none. Empty (the default) means the embedded Roboto.
    ///
    /// Project fonts append to the renderer's font stack, so without this every
    /// string that does not spell out a path comes out in Roboto. For a game
    /// whose UI is a pixel font that is all of them, and a layout built on a
    /// monospace grid drawn with a proportional font reads as badly spaced
    /// text. Named once here, it reaches the code nobody is going to edit.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ui_font: String,
    /// The planet generator version this project's worlds are made by when a
    /// spec names none (`floptle_core::TERRAIN_GENERATOR` is the current one).
    /// A file without it is from before versions and reads as the oldest,
    /// so ground saved as edits comes back over the ground it was dug into;
    /// the upgrade pass writes the version its last engine made. Read it
    /// through [`ProjectConfigDoc::terrain_generator_resolved`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terrain_generator: Option<u32>,
    /// Which `vec3` this project's scripts get; see [`ScriptVec3Doc`].
    ///
    /// `None` means the file predates the setting, a third state rather than
    /// the default: [`ProjectConfigDoc::pin_script_vec3`] resolves it to
    /// [`Exact`](ScriptVec3Doc::Exact) and writes it back the first time the
    /// project is saved. Read it through
    /// [`ProjectConfigDoc::script_vec3_resolved`], never as a bare
    /// `unwrap_or_default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_vec3: Option<ScriptVec3Doc>,
    /// How models' embedded textures are filtered; see
    /// [`ModelTextureFilterDoc`]. `None` means the file predates the setting:
    /// such a project drew every model crisp, and
    /// [`ProjectConfigDoc::model_texture_filter_resolved`] keeps it so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_texture_filter: Option<ModelTextureFilterDoc>,
    /// Whether a 2D caster stops light by its alpha: a 30%-opaque curtain
    /// lets 70% through, and art under 5% never casts. `None` means the file
    /// predates the setting: its casters stopped light fully wherever their
    /// art was drawn at all, and
    /// [`ProjectConfigDoc::translucent_shadows_2d_resolved`] keeps it so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translucent_shadows_2d: Option<bool>,
    /// Whether a 2D light shines from its shape: a rect, disk, sphere or tube
    /// lights from its whole area rather than from its centre. `None` means
    /// the file predates the setting: every 2D light shone from a point, and
    /// [`ProjectConfigDoc::area_lights_2d_resolved`] keeps it so. A light set
    /// to follow the sun always uses its shape, since it is newer than either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area_lights_2d: Option<bool>,
    /// What a click into the Game view does to the cursor while playing in
    /// the editor; see [`PlayCursorDoc`]. Absent means [`PlayCursorDoc::Trap`],
    /// how every project played before the setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_cursor: Option<PlayCursorDoc>,
    /// How glass bends the view through it, for every material that leaves it
    /// to the project; see [`floptle_core::Refraction`]. `None` means the file
    /// predates the setting: its glass bent the view once, as a solid, and
    /// [`ProjectConfigDoc::glass_refraction_resolved`] keeps it so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glass_refraction: Option<RefractionDoc>,
    /// How imported models' materials are drawn; see [`ImportedMaterialsDoc`].
    /// `None` means the file predates the setting and resolves to
    /// [`Classic`](ImportedMaterialsDoc::Classic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_materials: Option<ImportedMaterialsDoc>,
    /// How edges are smoothed; see [`AntialiasDoc`]. `None` means the file
    /// predates the setting and resolves to [`Off`](AntialiasDoc::Off). Retro
    /// mode leaves its pixels as they are whatever this says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antialias: Option<AntialiasDoc>,
    /// How the terrain's curved ground is drawn; see [`TerrainShapeDoc`].
    /// `None` means the file predates the setting and resolves to
    /// [`Faceted`](TerrainShapeDoc::Faceted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terrain_shape: Option<TerrainShapeDoc>,
    /// How the volumetric fog is built; see [`FogMethodDoc`]. `None` means
    /// the file predates the setting and resolves to
    /// [`March`](FogMethodDoc::March).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fog_method: Option<FogMethodDoc>,
    /// How many samples a mipmapped texture takes along a surface seen at a
    /// grazing angle: 1, 2, 4, 8 or 16. `None` (every file from before the
    /// setting, and a new project until it is changed) is
    /// [`DEFAULT_ANISOTROPY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anisotropy: Option<u8>,
    /// How a render scale is brought up to the screen; see [`UpscaleDoc`].
    /// `None` means the file predates the setting and resolves to
    /// [`Bilinear`](UpscaleDoc::Bilinear).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upscale: Option<UpscaleDoc>,
    /// How screen draws stack; see [`ScreenDrawOrderDoc`]. `None` means the
    /// file predates the setting and resolves to
    /// [`TextOnTop`](ScreenDrawOrderDoc::TextOnTop).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_draw_order: Option<ScreenDrawOrderDoc>,
    /// The border a palette slot takes when it comes into use; see
    /// [`TerrainBorderDoc`]. `None` means the file predates the setting and
    /// resolves to [`Soft`](TerrainBorderDoc::Soft).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terrain_border: Option<TerrainBorderDoc>,
    /// How wheels take their friction; see [`WheelFrictionDoc`]. `None` means
    /// the file predates the setting and resolves to
    /// [`Classic`](WheelFrictionDoc::Classic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wheel_friction: Option<WheelFrictionDoc>,
    /// How Physical surfaces' diffuse is lit; see [`PhysicalLightDoc`].
    /// `None` means the file predates the setting and resolves to
    /// [`PiDimmer`](PhysicalLightDoc::PiDimmer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_light: Option<PhysicalLightDoc>,
    /// Whether opening the project seeds the engine's example scripts into
    /// `scripts/`. Off leaves only the scripts a new scene needs to run (the
    /// starter camera's `freelook.lua`), and a deleted example stays deleted.
    /// Chosen when the project is created; an older engine ignores the field.
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub example_scripts: bool,
    /// The project-wide audio mixer graph (tracks, effects, routing). Edited
    /// in the Mixer tab; every scene plays through it.
    #[serde(default)]
    pub mixer: floptle_audio::MixerDesc,
    // Legacy post-processing (pre-PostProcess-node projects) — deserialize only.
    #[serde(default, skip_serializing)]
    pub bloom: bool,
    #[serde(default = "default_bloom_threshold", skip_serializing)]
    pub bloom_threshold: f32,
    #[serde(default = "default_bloom_intensity", skip_serializing)]
    pub bloom_intensity: f32,
    #[serde(default, skip_serializing)]
    pub vignette: bool,
    #[serde(default = "default_vignette_strength", skip_serializing)]
    pub vignette_strength: f32,
    #[serde(default = "default_vignette_radius", skip_serializing)]
    pub vignette_radius: f32,
}

fn default_bloom_threshold() -> f32 {
    1.0
}
fn default_bloom_intensity() -> f32 {
    0.7
}
fn default_vignette_strength() -> f32 {
    0.5
}
fn default_vignette_radius() -> f32 {
    0.7
}

impl Default for ProjectConfigDoc {
    fn default() -> Self {
        Self::ps1()
    }
}

/// The catch-up budget a new project starts with, in milliseconds of fixed
/// ticks a frame (see [`ProjectConfigDoc::tick_budget_ms`]).
pub const NEW_PROJECT_TICK_BUDGET_MS: f32 = 12.0;

impl ProjectConfigDoc {
    /// The default PS1 look: 240p retro upscale, matter on. Post effects start off.
    pub fn ps1() -> Self {
        Self {
            retro: true,
            retro_height: 240,
            retro_width: 0,
            retro_integer_scale: false,
            retro_jitter: 0.0,
            retro_affine_uv: false,
            retro_vertex_lit: false,
            retro_dither_alpha: false,
            vsync: VsyncDoc::default(),
            tick_overload: TickOverloadDoc::default(),
            tick_budget_ms: None,
            script_clock: ScriptClockDoc::default(),
            origin_rebase_m: None,
            shadow_volumes: default_shadow_volumes(),
            terrain_layer_size: default_terrain_layer_size(),
            render_scale: default_render_scale(),
            max_scene_pixels: None,
            script_budget_ms: None,
            svg_idle_seconds: None,
            svg_budget_mb: None,
            svg_detail: None,
            texture_streaming: None,
            texture_stream_radius: None,
            stream_regions: None,
            texture_unload_seconds: None,
            light_2d_quality: None,
            lean_shaders: None,
            probe_detail: ProbeDetailDoc::default(),
            matter: true,
            title: None,
            entry_scene: None,
            engine_version: None,
            data_id: None,
            studio: None,
            steam: None,
            cloud: None,
            layers: Vec::new(),
            no_collide: Vec::new(),
            sorting_layers: Vec::new(),
            ui_font: String::new(),
            // A new project's worlds take the generator as it is now.
            terrain_generator: Some(floptle_core::TERRAIN_GENERATOR),
            script_vec3: None,
            // A config made in code is a new project's; a file without these
            // fields is an old one's, and reads `None` (field-level defaults).
            model_texture_filter: Some(ModelTextureFilterDoc::AsFile),
            translucent_shadows_2d: Some(true),
            area_lights_2d: Some(true),
            play_cursor: None,
            // A new project's glass reads its own shape: panes clear, balls lenses.
            glass_refraction: Some(RefractionDoc::Auto),
            imported_materials: Some(ImportedMaterialsDoc::AsFile),
            antialias: Some(AntialiasDoc::Fxaa),
            wheel_friction: Some(WheelFrictionDoc::Single),
            physical_light: Some(PhysicalLightDoc::Matched),
            terrain_shape: Some(TerrainShapeDoc::Natural),
            fog_method: Some(FogMethodDoc::Grid),
            anisotropy: None,
            upscale: Some(UpscaleDoc::Fsr1),
            screen_draw_order: Some(ScreenDrawOrderDoc::CallOrder),
            terrain_border: Some(TerrainBorderDoc::Natural),
            example_scripts: true,
            mixer: floptle_audio::MixerDesc::default(),
            bloom: false,
            bloom_threshold: default_bloom_threshold(),
            bloom_intensity: default_bloom_intensity(),
            vignette: false,
            vignette_strength: default_vignette_strength(),
            vignette_radius: default_vignette_radius(),
        }
    }

    /// A higher-resolution PS2-ish look.
    pub fn ps2() -> Self {
        Self { retro_height: 480, ..Self::ps1() }
    }

    /// The config a new project starts from: [`ps1`](Self::ps1) with the
    /// `vec3` choice already made as `Fast`, the one that costs nothing to
    /// allocate and nothing to collect. That default is safe only for a project
    /// with no scripts yet; an existing one is pinned to `Exact`
    /// ([`pin_script_vec3`](Self::pin_script_vec3)) and moves over on purpose
    /// after `floptle lint --vec3` has said what it would cost.
    ///
    /// A new project also starts with a catch-up budget of
    /// [`NEW_PROJECT_TICK_BUDGET_MS`]: generous enough that an ordinary hitch
    /// still catches up in one frame, and it stops expensive ticks from
    /// compounding into frames of several each. A project made before it
    /// keeps running every banked tick.
    ///
    /// Its scripts read the simulation's clock as `time`, too: with a budget
    /// dropping ticks, a timer kept in the frame's clock runs fast against
    /// the physics it is timing.
    ///
    /// The editor and the headless `floptle new` the Hub drives both start
    /// here, so they cannot drift apart.
    pub fn for_new_project() -> Self {
        Self {
            script_vec3: Some(ScriptVec3Doc::Fast),
            tick_budget_ms: Some(NEW_PROJECT_TICK_BUDGET_MS),
            script_clock: ScriptClockDoc::Simulation,
            ..Self::ps1()
        }
    }

    /// How this project's glass bends the view, for materials that leave it to
    /// the project. A project file from before the setting bent it once, as a
    /// solid, and still does; one that says `Project` (meaningless here) reads
    /// as `Auto`.
    pub fn glass_refraction_resolved(&self) -> floptle_core::Refraction {
        match self.glass_refraction {
            None => floptle_core::Refraction::Solid,
            Some(r) => floptle_core::Refraction::Project.under(r.to_refraction()),
        }
    }

    /// How this project filters models' textures. A project file from before
    /// the setting drew every model crisp, and still does.
    pub fn model_texture_filter_resolved(&self) -> ModelTextureFilterDoc {
        self.model_texture_filter.unwrap_or(ModelTextureFilterDoc::Crisp)
    }

    /// Whether this project's 2D casters stop light by their alpha. A project
    /// file from before the setting had every caster stop light fully, and
    /// still does.
    pub fn translucent_shadows_2d_resolved(&self) -> bool {
        self.translucent_shadows_2d.unwrap_or(false)
    }

    /// Whether this project's 2D lights shine from their shape. A project
    /// file from before the setting lit every 2D light from a point, and
    /// still does.
    pub fn area_lights_2d_resolved(&self) -> bool {
        self.area_lights_2d.unwrap_or(false)
    }

    /// What a click into the Game view does to the cursor while playing in the
    /// editor, [`PlayCursorDoc::Trap`] when the project doesn't say.
    pub fn play_cursor_resolved(&self) -> PlayCursorDoc {
        self.play_cursor.unwrap_or_default()
    }

    /// How this project's wheels take their friction. A project file from
    /// before the setting gripped twice over, and still does.
    pub fn wheel_friction_resolved(&self) -> WheelFrictionDoc {
        self.wheel_friction.unwrap_or(WheelFrictionDoc::Classic)
    }

    /// How this project lights Physical surfaces. A project file from before
    /// the setting lit them π dimmer than Classic ones, and still does.
    pub fn physical_light_resolved(&self) -> PhysicalLightDoc {
        self.physical_light.unwrap_or(PhysicalLightDoc::PiDimmer)
    }

    /// How this project brings a render scale up to the screen. A project
    /// file from before the setting did it bilinearly, and still does.
    pub fn upscale_resolved(&self) -> UpscaleDoc {
        self.upscale.unwrap_or(UpscaleDoc::Bilinear)
    }

    /// How many samples a mipmapped texture takes at a grazing angle: the
    /// project's setting, [`DEFAULT_ANISOTROPY`] when it has none. Older
    /// projects take the default too: it changes how sharp distant ground
    /// is, and nothing else.
    pub fn anisotropy_resolved(&self) -> u32 {
        self.anisotropy.map_or(DEFAULT_ANISOTROPY, u32::from)
    }

    /// How this project builds its volumetric fog. A project file from
    /// before the setting marched it, and still does.
    pub fn fog_method_resolved(&self) -> FogMethodDoc {
        self.fog_method.unwrap_or(FogMethodDoc::March)
    }

    /// How this project draws its terrain's curved ground. A project file
    /// from before the setting drew it faceted, and still does.
    pub fn terrain_shape_resolved(&self) -> TerrainShapeDoc {
        self.terrain_shape.unwrap_or(TerrainShapeDoc::Faceted)
    }

    /// How this project stacks its screen draws. A project file from before
    /// the setting drew every text over every shape, and still does.
    pub fn screen_draw_order_resolved(&self) -> ScreenDrawOrderDoc {
        self.screen_draw_order.unwrap_or(ScreenDrawOrderDoc::TextOnTop)
    }

    /// The border this project's palette slots take when they come into
    /// use. A project file from before the setting gave them the plain
    /// fade, and still does.
    pub fn terrain_border_resolved(&self) -> TerrainBorderDoc {
        self.terrain_border.unwrap_or(TerrainBorderDoc::Soft)
    }

    /// How this project smooths its edges. A project file from before the
    /// setting drew them unsmoothed, and still does.
    pub fn antialias_resolved(&self) -> AntialiasDoc {
        self.antialias.unwrap_or(AntialiasDoc::Off)
    }

    /// How this project draws imported materials. A project file from before
    /// the setting drew them by the 0.116 rules, and still does.
    pub fn imported_materials_resolved(&self) -> ImportedMaterialsDoc {
        self.imported_materials.unwrap_or(ImportedMaterialsDoc::Classic)
    }

    /// The planet generator version this project's unversioned specs are
    /// made by: the oldest for a file from before the setting.
    pub fn terrain_generator_resolved(&self) -> u32 {
        self.terrain_generator.unwrap_or(0)
    }

    /// Which `vec3` this project's scripts actually get.
    ///
    /// The one place a missing [`script_vec3`](Self::script_vec3) is turned
    /// into an answer, so every reader gets the same one.
    pub fn script_vec3_resolved(&self) -> ScriptVec3Doc {
        self.script_vec3.unwrap_or(ScriptVec3Doc::Exact)
    }

    /// Pin an existing project's `vec3` choice so it stops being implicit.
    ///
    /// Called on a config read from a `project.ron` that exists: a missing
    /// field there means the project predates the setting and keeps `Exact`,
    /// written down so no later release can change it under a shipped game.
    /// Not called when the file is missing; a new project starts at
    /// [`ScriptVec3Doc::Fast`].
    ///
    /// Returns whether it changed anything, so a caller can persist the pin at
    /// once.
    pub fn pin_script_vec3(&mut self) -> bool {
        if self.script_vec3.is_none() {
            self.script_vec3 = Some(ScriptVec3Doc::Exact);
            return true;
        }
        false
    }

    /// The jitter grid that lands one cell on one pixel row of this project's
    /// retro target: the hardware's own behaviour, and the subtlest setting
    /// that is still visible.
    ///
    /// Derived from the target because the right value depends on how many
    /// pixels the project renders: a 240-row game and a 480-row game want
    /// different numbers for the same look. Halved because the shader counts
    /// its steps across normalised device coordinates, which span 2, so
    /// `height / 2` steps is `height` cells.
    ///
    /// Keyed on the height, not the width: the width often follows the window
    /// ([`retro_width`](Self::retro_width) = 0), and the look must not change
    /// on a resize. The cells are square in NDC, so at a wide aspect they are a
    /// little wider than one pixel.
    pub fn retro_jitter_pixels(&self) -> f32 {
        (self.retro_height.max(80) as f32 * 0.5).round()
    }

    /// The named strengths offered in Project Settings, coarsest cell last.
    /// Each is a whole multiple of the pixel grid, so they stay in step with
    /// each other and with the project's resolution.
    ///
    /// Nothing finer than pixel-exact is on offer: a grid finer than the pixels
    /// it is drawn on snaps vertices to positions the frame cannot tell apart.
    pub fn retro_jitter_presets(&self) -> [(&'static str, f32, &'static str); 4] {
        let px = self.retro_jitter_pixels();
        [
            ("off", 0.0, "no snapping at all"),
            ("pixels", px, "one cell per pixel row — what the hardware actually did, and the \
                            subtlest setting that still shows"),
            ("chunky", (px * 0.5).round(), "cells twice the size of a pixel — the look, turned up"),
            ("heavy", (px * 0.25).round(), "four pixels to a cell. Geometry visibly swims; a \
                                            whole game at this is a lot"),
        ]
    }

    /// The project-wide artefacts as a [`Retro`](floptle_core::Retro), ready to
    /// fold into a material with [`Retro::under`](floptle_core::Retro::under).
    ///
    /// `exempt` is meaningless at this level — the project has nothing to be
    /// exempt from — so it is always `false` here.
    pub fn retro_artefacts(&self) -> floptle_core::Retro {
        floptle_core::Retro {
            jitter: self.retro_jitter.max(0.0),
            affine_uv: self.retro_affine_uv,
            vertex_lit: self.retro_vertex_lit,
            dither_alpha: self.retro_dither_alpha,
            exempt: false,
        }
    }

    /// The retro target's internal size for a view of `aspect` (width / height).
    ///
    /// One answer for every place that sizes one — the window, a docked Game
    /// tab, an exported build — so a project cannot look one way in the editor
    /// and another in a build. With `retro_width` set the size is fixed and the
    /// aspect is ignored: that is the whole point of setting it.
    /// The size the 3D scene composites at for a `w × h` target, when that is
    /// not the target itself: the retro resolution in retro mode, else the
    /// render scale's fraction of the target. `None` renders straight into
    /// the target.
    pub fn composite_size(&self, w: u32, h: u32) -> Option<(u32, u32)> {
        if self.retro {
            return Some(self.retro_size(w as f32 / h.max(1) as f32));
        }
        let cap = pixel_cap_scale(w, h, self.scene_pixel_cap());
        let s = self.render_scale.clamp(RENDER_SCALE_MIN, 1.0) * cap;
        if s >= 0.999 {
            return None;
        }
        Some((((w as f32 * s).round() as u32).max(1), ((h as f32 * s).round() as u32).max(1)))
    }

    /// The scene pixel limit in force on this platform:
    /// [`max_scene_pixels`](Self::max_scene_pixels), or the engine's default
    /// for it when that is `None`. `None` here is no limit.
    pub fn scene_pixel_cap(&self) -> Option<u32> {
        match self.max_scene_pixels {
            Some(0) => None,
            Some(n) => Some(n),
            None if cfg!(target_arch = "wasm32") => Some(DEFAULT_WEB_MAX_SCENE_PIXELS),
            None => None,
        }
    }

    pub fn retro_size(&self, aspect: f32) -> (u32, u32) {
        let h = self.retro_height.max(80);
        let w = match self.retro_width {
            0 => ((h as f32 * aspect.max(0.05)).round() as u32).max(1),
            fixed => fixed,
        };
        (w, h)
    }

    /// The aspect the camera projects at, given the aspect of the panel or
    /// window the frame ends up on.
    ///
    /// The projection follows the target the scene composites into, not the
    /// surface it is shown on. With a pinned `retro_width` the scene renders
    /// into a fixed `retro_width × retro_height` target and is then blitted,
    /// letterboxed, into the panel; projecting at the panel's aspect would
    /// squash the picture horizontally and tie the framing back to the window.
    ///
    /// Unpinned, this is the panel aspect itself, not a re-derivation through
    /// the rounded pixel width, which would move the projection by a fraction
    /// of a percent.
    pub fn render_aspect(&self, panel_aspect: f32) -> f32 {
        if self.retro && self.retro_width > 0 {
            let (w, h) = self.retro_size(panel_aspect);
            w.max(1) as f32 / h.max(1) as f32
        } else {
            panel_aspect
        }
    }

    /// Resolve this project's named layers + no-collide exceptions into the
    /// runtime table physics and scripts filter with (Default pinned at bit 0).
    pub fn build_layers(&self) -> floptle_core::Layers {
        floptle_core::Layers::resolve(self.layers.clone(), &self.no_collide)
    }

    /// The sorting layers back to front, with "Default" pinned first and blanks
    /// and duplicates dropped — the same normalisation collision layers get, for
    /// the same reason: the list is user-edited text.
    pub fn sorting_order(&self) -> Vec<String> {
        let mut names = self.sorting_layers.clone();
        names.retain(|n| !n.trim().is_empty() && n != floptle_core::DEFAULT_SORTING_LAYER);
        names.insert(0, floptle_core::DEFAULT_SORTING_LAYER.to_string());
        let mut seen = std::collections::HashSet::new();
        names.retain(|n| seen.insert(n.clone()));
        names
    }

    /// Where a sorting layer name sits, back to front.
    ///
    /// An unknown name ranks last rather than at 0. A layer deleted from the
    /// project while scenes still name it should leave those nodes drawing in
    /// front, where they are visible and obviously wrong, rather than silently
    /// sinking them behind the background where the bug is a mystery.
    pub fn sorting_rank(&self, layer: &str) -> u32 {
        let order = self.sorting_order();
        let name = if layer.trim().is_empty() { floptle_core::DEFAULT_SORTING_LAYER } else { layer };
        order.iter().position(|n| n == name).unwrap_or(order.len()) as u32
    }
}

/// What can go wrong loading/saving a scene.
#[derive(Debug)]
pub enum SceneError {
    Io(std::io::Error),
    Ron(ron::error::SpannedError),
    Serialize(ron::Error),
}

impl std::fmt::Display for SceneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SceneError::Io(e) => write!(f, "scene io error: {e}"),
            SceneError::Ron(e) => write!(f, "scene parse error: {e}"),
            SceneError::Serialize(e) => write!(f, "scene write error: {e}"),
        }
    }
}
impl std::error::Error for SceneError {}

/// Parse a scene from a RON file.
pub fn load(path: &Path) -> Result<SceneDoc, SceneError> {
    let text = crate::portable::read(path).map_err(SceneError::Io)?;
    from_ron(&text)
}

/// Parse a scene from RON text.
pub fn from_ron(text: &str) -> Result<SceneDoc, SceneError> {
    ron::from_str(&migrate_ron(text)).map_err(SceneError::Ron)
}

/// Rewrite legacy serialized forms so old scenes still load. Currently: the
/// `Terrain` matter became a struct variant `Terrain(id: u32)`, so the old unit
/// form (`matter: Terrain`, any whitespace) needs an explicit id. A bare `matter:
/// Terrain` not already followed by `(` is rewritten to `Terrain(id: 0)`.
fn migrate_ron(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(i) = rest.find("matter:") {
        out.push_str(&rest[..i + "matter:".len()]);
        rest = &rest[i + "matter:".len()..];
        let ws_end = rest.find(|c: char| !c.is_whitespace()).unwrap_or(rest.len());
        out.push_str(&rest[..ws_end]); // preserve the whitespace as-is
        rest = &rest[ws_end..];
        if let Some(after) = rest.strip_prefix("Terrain")
            && !after.starts_with('(') {
                out.push_str("Terrain(id: 0)");
                rest = after;
            }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod migrate_tests {
    use super::*;
    /// Rollback is a third replication mode with its own flag, so every scene
    /// written before it still loads with the mode it had. A file with neither
    /// flag is Authority; one with only `predicted` is unchanged.
    #[test]
    fn replication_modes_round_trip_and_old_scenes_are_unaffected() {
        use floptle_core::ReplicationMode;
        for mode in [ReplicationMode::Authority, ReplicationMode::Predicted, ReplicationMode::Rollback] {
            let c = floptle_core::Replicated { mode, ..floptle_core::Replicated::default() };
            let doc = ReplicatedDoc::from_component(&c);
            let text = ron::to_string(&doc).unwrap();
            let back: ReplicatedDoc = ron::from_str(&text).unwrap();
            assert_eq!(back.to_component().mode, mode, "{mode:?} did not survive {text}");
        }
        // A doc written before `rollback` existed: no such field at all.
        let legacy: ReplicatedDoc = ron::from_str("(predicted:true,transform:true)").unwrap();
        assert_eq!(legacy.to_component().mode, ReplicationMode::Predicted);
        let plain: ReplicatedDoc = ron::from_str("(transform:true)").unwrap();
        assert_eq!(plain.to_component().mode, ReplicationMode::Authority);
        // Neither flag is written when it doesn't apply, so files stay clean.
        let auth = ReplicatedDoc::from_component(&floptle_core::Replicated::default());
        let text = ron::to_string(&auth).unwrap();
        assert!(!text.contains("rollback"), "{text}");
        assert!(!text.contains("predicted"), "{text}");
    }

    #[test]
    fn legacy_terrain_forms_migrate() {
        for legacy in [
            r#"(name:"s",nodes:[(name:"T",transform:(translation:(0.0,0.0,0.0),rotation:(0.0,0.0,0.0,1.0),scale:(1.0,1.0,1.0)),matter:Terrain)])"#,
            "(name:\"s\",nodes:[(name:\"T\",transform:(translation:(0.0,0.0,0.0),rotation:(0.0,0.0,0.0,1.0),scale:(1.0,1.0,1.0)),matter: Terrain,)])",
        ] {
            let doc = from_ron(legacy).expect("legacy scene parses");
            assert!(matches!(doc.nodes[0].matter, MatterDoc::Terrain { id: 0, .. }));
        }
        // a new-form scene with an id is untouched.
        let newform = r#"(name:"s",nodes:[(name:"T",transform:(translation:(0.0,0.0,0.0),rotation:(0.0,0.0,0.0,1.0),scale:(1.0,1.0,1.0)),matter:Terrain(id:5))])"#;
        let doc = from_ron(newform).expect("new scene parses");
        assert!(matches!(doc.nodes[0].matter, MatterDoc::Terrain { id: 5, .. }));
    }

    /// The collision choice rides the terrain matter: absent means the drawn
    /// surface (every older scene), `Field` round-trips, and the default is
    /// not written.
    #[test]
    fn a_terrains_collision_choice_round_trips_and_defaults_to_drawn() {
        let old = r#"(name:"s",nodes:[(name:"T",transform:(translation:(0.0,0.0,0.0),rotation:(0.0,0.0,0.0,1.0),scale:(1.0,1.0,1.0)),matter:Terrain(id: 2))])"#;
        let doc: SceneDoc = ron::from_str(old).expect("older scene loads");
        assert!(matches!(
            doc.nodes[0].matter,
            MatterDoc::Terrain { id: 2, collision: TerrainCollisionDoc::Drawn }
        ));
        let core = doc.nodes[0].matter.to_matter();
        assert!(matches!(
            core,
            Matter::Terrain { id: 2, collision: floptle_core::TerrainCollision::Drawn }
        ));
        let written = ron::to_string(&doc.nodes[0].matter).unwrap();
        assert!(!written.contains("collision"), "the default is not written: {written}");

        let field = MatterDoc::from(&Matter::Terrain {
            id: 2,
            collision: floptle_core::TerrainCollision::Field,
        });
        let written = ron::to_string(&field).unwrap();
        assert!(written.contains("collision:Field"), "{written}");
        let back: MatterDoc = ron::from_str(&written).unwrap();
        assert!(matches!(
            back.to_matter(),
            Matter::Terrain { id: 2, collision: floptle_core::TerrainCollision::Field }
        ));
    }
}

/// Serialize a scene to a pretty RON file.
pub fn save(doc: &SceneDoc, path: &Path) -> Result<(), SceneError> {
    let text = to_ron(doc)?;
    crate::portable::write(path, &text).map_err(SceneError::Io)
}

/// Serialize a scene to pretty RON text.
pub fn to_ron(doc: &SceneDoc) -> Result<String, SceneError> {
    ron::ser::to_string_pretty(doc, ron::ser::PrettyConfig::default()).map_err(SceneError::Serialize)
}

/// A material — the artist-facing surface look, mirroring [`floptle_core::Material`]
/// (color, emissive, specular, rim, unlit, ambient). Used both as a named preset
/// (one-per-file under `assets/materials/`) and as a node's own material. Every
/// field past `color` has a serde default, so old color-only files still load.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MaterialDoc {
    #[serde(default = "white3")]
    pub color: [f32; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture: Option<String>,
    #[serde(default)]
    pub emissive: [f32; 3],
    #[serde(default)]
    pub emissive_strength: f32,
    #[serde(default = "white3")]
    pub specular: [f32; 3],
    #[serde(default = "default_shininess")]
    pub shininess: f32,
    #[serde(default)]
    pub specular_strength: f32,
    #[serde(default)]
    pub rim: [f32; 3],
    #[serde(default)]
    pub rim_strength: f32,
    #[serde(default)]
    pub unlit: bool,
    /// Does the scene's fog reach this surface? Skips at `true`, so a material
    /// that never turned it off writes byte-identical RON to a pre-v0.51 one.
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub fog: bool,
    #[serde(default = "one_f32")]
    pub ambient: f32,
    #[serde(default = "one_f32")]
    pub alpha: f32,
    /// Custom `.flsl` shader path + its uniform overrides and
    /// texture-slot bindings. All default-empty so pre-shader files still load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shader: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub shader_params: std::collections::BTreeMap<String, [f32; 4]>,
    /// Uniform arrays by name. Usually a script's to fill, and saved only
    /// when the material holds some, so a material without any writes the
    /// same file it always did.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub shader_arrays: std::collections::BTreeMap<String, Vec<[f32; 4]>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub shader_textures: std::collections::BTreeMap<String, String>,
    /// The base texture's tiling block + per-shader-slot tiling (proposal §8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiling: Option<TilingDoc>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub shader_tiling: std::collections::BTreeMap<String, TilingDoc>,
    /// Spritesheet: the base texture is a `sheet_cols`×`sheet_rows` grid and
    /// `cell` (row-major) is what draws. All three skip-serialize at 0, so a
    /// non-sheet material's RON is byte-identical to a pre-sheet one.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub sheet_cols: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub sheet_rows: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub cell: u32,
    /// A 9-slice border in texture pixels (left, top, right, bottom); all zero
    /// is off and is not written.
    #[serde(default, skip_serializing_if = "is_zero4")]
    pub slice: [f32; 4],

    // --- The surface maps (v0.43). ------------------------------------------
    // Each skips at its neutral value, so a material that uses none of them
    // writes byte-identical RON to a pre-v0.43 one. That is not tidiness: it is
    // what lets an artist diff a scene file and see only what they changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_map: Option<String>,
    #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
    pub normal_strength: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roughness_map: Option<String>,
    #[serde(default = "default_roughness", skip_serializing_if = "is_default_roughness")]
    pub roughness: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metallic_map: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub metallic: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ao_map: Option<String>,
    #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
    pub occlusion_strength: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emissive_map: Option<String>,
    /// How much of the environment (the sky) this surface reflects. `1` is the
    /// physically honest amount and the default, so a file written before
    /// reflections existed loads as a surface that reflects its sky properly.
    #[serde(default = "one_f32", skip_serializing_if = "is_one_f32")]
    pub reflectivity: f32,
    /// Glass: how much light passes through. `0` is a solid surface, and a file
    /// written before glass existed says nothing and loads as one.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub transmission: f32,
    /// Index of refraction. Only meaningful with `transmission`, so it is
    /// skipped at its default rather than written beside every material.
    #[serde(default = "default_ior", skip_serializing_if = "is_default_ior")]
    pub ior: f32,
    #[serde(default = "default_thickness", skip_serializing_if = "is_default_thickness")]
    pub thickness: f32,
    /// How the glass bends the view (see [`floptle_core::Refraction`]).
    /// Absent is the project's setting.
    #[serde(default, skip_serializing_if = "RefractionDoc::is_project")]
    pub refraction: RefractionDoc,
    /// `thin: true`, as dev builds 0.117.1-dev.1428 wrote it before
    /// `refraction` existed: read as `refraction: Thin`, never written.
    #[serde(default, skip_serializing)]
    pub thin: bool,
    /// How far the game's wind bends the surface (see
    /// [`floptle_core::Material::sway`]). Absent is still.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub sway: f32,
    /// Key light through the back of the surface (see
    /// [`floptle_core::Material::backlight`]). Absent is none.
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub backlight: f32,
    /// Dissolve toward the camera between two distances (see
    /// [`floptle_core::Material::near_fade`]). Absent is off.
    #[serde(default, skip_serializing_if = "is_no_fade")]
    pub near_fade: (f32, f32),
    #[serde(default, skip_serializing_if = "ShadingDoc::is_classic")]
    pub shading: ShadingDoc,
    #[serde(default, skip_serializing_if = "RetroDoc::is_off")]
    pub retro: RetroDoc,
    /// The project material this one follows — see
    /// [`floptle_core::Material::source`]. Absent for a material of its own,
    /// so a scene that links nothing keeps its bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Where texture alpha cuts the surface out (see
    /// [`floptle_core::Material::alpha_cutoff`]). Absent is the half it
    /// always was.
    #[serde(default = "default_alpha_cutoff", skip_serializing_if = "is_default_alpha_cutoff")]
    pub alpha_cutoff: f32,
    /// Drawn from behind as well (see [`floptle_core::Material::double_sided`]).
    /// Absent is both sides, as always.
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub double_sided: bool,
    /// Counts as a surface the scene is seen through (see
    /// [`floptle_core::Material::surface_depth`]). Absent is yes, so a scene
    /// that never set it keeps its bytes.
    #[serde(default = "true_bool", skip_serializing_if = "is_true")]
    pub surface_depth: bool,
    /// Opaque, cutout or blended (see [`floptle_core::BlendMode`]). Always
    /// written. Absent in a scene from before the setting, where it reads as
    /// what the material meant then: blended below full opacity, otherwise
    /// cutout, or opaque with a cutoff of 0.
    #[serde(default)]
    pub blend: Option<BlendDoc>,
}

/// RON mirror of [`floptle_core::BlendMode`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendDoc {
    Opaque,
    Cutout,
    Blend,
}

impl BlendDoc {
    pub fn to_mode(self) -> floptle_core::BlendMode {
        match self {
            BlendDoc::Opaque => floptle_core::BlendMode::Opaque,
            BlendDoc::Cutout => floptle_core::BlendMode::Cutout,
            BlendDoc::Blend => floptle_core::BlendMode::Blend,
        }
    }
    pub fn from_mode(m: floptle_core::BlendMode) -> Self {
        match m {
            floptle_core::BlendMode::Opaque => BlendDoc::Opaque,
            floptle_core::BlendMode::Cutout => BlendDoc::Cutout,
            floptle_core::BlendMode::Blend => BlendDoc::Blend,
        }
    }
}

fn default_alpha_cutoff() -> f32 {
    Material::default().alpha_cutoff
}
fn is_default_alpha_cutoff(v: &f32) -> bool {
    *v == Material::default().alpha_cutoff
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}
fn is_zero(v: &f32) -> bool {
    *v == 0.0
}
fn default_roughness() -> f32 {
    Material::default().roughness
}
fn is_default_roughness(v: &f32) -> bool {
    *v == Material::default().roughness
}

/// RON mirror of [`floptle_core::Shading`]. Its own type rather than a bare
/// string so a typo in a hand-edited scene is a parse error naming the field,
/// not a silent fall back to the wrong lighting model.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShadingDoc {
    #[default]
    Classic,
    Physical,
}

impl ShadingDoc {
    fn is_classic(&self) -> bool {
        matches!(self, ShadingDoc::Classic)
    }
    pub fn to_shading(self) -> floptle_core::Shading {
        match self {
            ShadingDoc::Classic => floptle_core::Shading::Classic,
            ShadingDoc::Physical => floptle_core::Shading::Physical,
        }
    }
    pub fn from_shading(s: floptle_core::Shading) -> Self {
        match s {
            floptle_core::Shading::Classic => ShadingDoc::Classic,
            floptle_core::Shading::Physical => ShadingDoc::Physical,
        }
    }
}

/// RON mirror of [`floptle_core::Refraction`], for a material and for the
/// project's Glass setting.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefractionDoc {
    #[default]
    Project,
    Auto,
    Solid,
    Thin,
}

impl RefractionDoc {
    fn is_project(&self) -> bool {
        matches!(self, RefractionDoc::Project)
    }
    pub fn to_refraction(self) -> floptle_core::Refraction {
        match self {
            RefractionDoc::Project => floptle_core::Refraction::Project,
            RefractionDoc::Auto => floptle_core::Refraction::Auto,
            RefractionDoc::Solid => floptle_core::Refraction::Solid,
            RefractionDoc::Thin => floptle_core::Refraction::Thin,
        }
    }
    pub fn from_refraction(r: floptle_core::Refraction) -> Self {
        match r {
            floptle_core::Refraction::Project => RefractionDoc::Project,
            floptle_core::Refraction::Auto => RefractionDoc::Auto,
            floptle_core::Refraction::Solid => RefractionDoc::Solid,
            floptle_core::Refraction::Thin => RefractionDoc::Thin,
        }
    }
}

/// RON mirror of [`floptle_core::Retro`] — the deliberate PS1/N64 artefacts.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct RetroDoc {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub jitter: f32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub affine_uv: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vertex_lit: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dither_alpha: bool,
    /// Take none of the project-wide artefacts (`ProjectConfigDoc::retro_*`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exempt: bool,
}

impl RetroDoc {
    fn is_off(&self) -> bool {
        *self == RetroDoc::default()
    }
    pub fn to_retro(self) -> floptle_core::Retro {
        floptle_core::Retro {
            jitter: self.jitter,
            affine_uv: self.affine_uv,
            vertex_lit: self.vertex_lit,
            dither_alpha: self.dither_alpha,
            exempt: self.exempt,
        }
    }
    pub fn from_retro(r: floptle_core::Retro) -> Self {
        Self {
            jitter: r.jitter,
            affine_uv: r.affine_uv,
            vertex_lit: r.vertex_lit,
            dither_alpha: r.dither_alpha,
            exempt: r.exempt,
        }
    }
}

/// RON mirror of [`floptle_core::Tiling`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
///
/// `antitile` is left out of the file at 0, so a scene that does not use it
/// saves exactly as it did before the setting existed, and an older scene
/// (which never wrote it) loads as 0: the plain tile.
pub enum TilingDoc {
    Uv {
        count: [f32; 2],
        offset: [f32; 2],
        rotation: f32,
        #[serde(default, skip_serializing_if = "is_zero")]
        antitile: f32,
    },
    Triplanar {
        scale: f32,
        blend: f32,
        #[serde(default, skip_serializing_if = "is_zero")]
        antitile: f32,
    },
}

impl TilingDoc {
    pub fn to_tiling(self) -> floptle_core::Tiling {
        match self {
            TilingDoc::Uv { count, offset, rotation, antitile } => {
                floptle_core::Tiling::Uv { count, offset, rotation, antitile }
            }
            TilingDoc::Triplanar { scale, blend, antitile } => {
                floptle_core::Tiling::Triplanar { scale, blend, antitile }
            }
        }
    }
    pub fn from_tiling(t: floptle_core::Tiling) -> Self {
        match t {
            floptle_core::Tiling::Uv { count, offset, rotation, antitile } => {
                TilingDoc::Uv { count, offset, rotation, antitile }
            }
            floptle_core::Tiling::Triplanar { scale, blend, antitile } => {
                TilingDoc::Triplanar { scale, blend, antitile }
            }
        }
    }
}

/// Also the default 2D base light: adding a light to a 2D scene must only ever
/// make it brighter, never black it out.
fn white3() -> [f32; 3] {
    [1.0, 1.0, 1.0]
}

/// Zero, one, and "is this still the default" — the pair a `skip_serializing_if`
/// needs so a scene only writes the knobs it actually turned.
fn zero_f32() -> f32 {
    0.0
}
fn is_one_f32(v: &f32) -> bool {
    *v == 1.0
}
fn default_dof_range() -> f32 {
    5.0
}
fn is_default_dof_range(v: &f32) -> bool {
    *v == 5.0
}

fn is_white3(c: &[f32; 3]) -> bool {
    *c == [1.0, 1.0, 1.0]
}

// ---- per-field defaults -----------------------------------------------------
//
// A scene file is authored data that outlives the code reading it: hand-edited,
// generated by a script, written by an older engine, merged by git. Each of
// those produces a file with a field missing, and a missing field must cost
// that line and nothing else, never the whole scene. These are the values
// `Default` already gives, named per field so serde can fill them.
fn identity_quat() -> [f32; 4] {
    [0.0, 0.0, 0.0, 1.0]
}

fn one3() -> [f32; 3] {
    [1.0, 1.0, 1.0]
}

fn default_light_direction() -> [f32; 3] {
    Light::default().direction
}

fn default_light_ambient() -> [f32; 3] {
    Light::default().ambient
}

fn default_retro_height() -> u32 {
    240
}

fn default_ior() -> f32 {
    1.5
}
fn is_default_ior(v: &f32) -> bool {
    (*v - 1.5).abs() < f32::EPSILON
}
fn default_thickness() -> f32 {
    0.5
}
fn is_default_thickness(v: &f32) -> bool {
    (*v - 0.5).abs() < f32::EPSILON
}
/// A sprite's default pivot: its centre.
fn centre_pivot() -> [f32; 2] {
    [0.5, 0.5]
}
fn is_centre_pivot(p: &[f32; 2]) -> bool {
    *p == centre_pivot()
}

fn one_f32() -> f32 {
    1.0
}
fn default_shininess() -> f32 {
    16.0
}

impl Default for MaterialDoc {
    fn default() -> Self {
        Self::from_material(&Material::default())
    }
}

impl MaterialDoc {
    /// The blend mode, written or implied: see [`MaterialDoc::blend`].
    pub fn blend_resolved(&self) -> floptle_core::BlendMode {
        match self.blend {
            Some(b) => b.to_mode(),
            None => floptle_core::BlendMode::implied_by(self.alpha, self.alpha_cutoff),
        }
    }

    pub fn to_material(&self) -> Material {
        Material {
            texture: self.texture.clone(),
            color: self.color,
            emissive: self.emissive,
            emissive_strength: self.emissive_strength,
            specular: self.specular,
            shininess: self.shininess,
            specular_strength: self.specular_strength,
            rim: self.rim,
            rim_strength: self.rim_strength,
            unlit: self.unlit,
            fog: self.fog,
            ambient: self.ambient,
            alpha: self.alpha,
            shader: self.shader.clone(),
            shader_params: self.shader_params.clone(),
            shader_arrays: self.shader_arrays.clone(),
            shader_textures: self.shader_textures.clone(),
            tiling: self.tiling.map(TilingDoc::to_tiling),
            shader_tiling: self
                .shader_tiling
                .iter()
                .map(|(k, v)| (k.clone(), v.to_tiling()))
                .collect(),
            sheet_cols: self.sheet_cols,
            sheet_rows: self.sheet_rows,
            cell: self.cell,
            slice: self.slice,
            normal_map: self.normal_map.clone(),
            normal_strength: self.normal_strength,
            roughness_map: self.roughness_map.clone(),
            roughness: self.roughness,
            metallic_map: self.metallic_map.clone(),
            metallic: self.metallic,
            ao_map: self.ao_map.clone(),
            occlusion_strength: self.occlusion_strength,
            emissive_map: self.emissive_map.clone(),
            reflectivity: self.reflectivity,
            transmission: self.transmission.clamp(0.0, 1.0),
            // Fenced: an ior below 1 inverts the bend into something no material
            // does, and the maths behind it (`1/ior`) divides.
            ior: self.ior.clamp(1.0, 3.0),
            thickness: self.thickness.clamp(0.0, 100.0),
            refraction: match self.refraction {
                RefractionDoc::Project if self.thin => floptle_core::Refraction::Thin,
                r => r.to_refraction(),
            },
            sway: self.sway.clamp(0.0, 100.0),
            backlight: self.backlight.clamp(0.0, 1.0),
            near_fade: [self.near_fade.0.max(0.0), self.near_fade.1.max(0.0)],
            shading: self.shading.to_shading(),
            retro: self.retro.to_retro(),
            source: self.source.clone(),
            alpha_cutoff: self.alpha_cutoff.clamp(0.0, 1.0),
            double_sided: self.double_sided,
            surface_depth: self.surface_depth,
            blend: self.blend_resolved(),
            faded_from: None,
        }
    }
    pub fn from_material(m: &Material) -> Self {
        Self {
            texture: m.texture.clone(),
            color: m.color,
            emissive: m.emissive,
            emissive_strength: m.emissive_strength,
            specular: m.specular,
            shininess: m.shininess,
            specular_strength: m.specular_strength,
            rim: m.rim,
            rim_strength: m.rim_strength,
            unlit: m.unlit,
            fog: m.fog,
            ambient: m.ambient,
            alpha: m.alpha,
            shader: m.shader.clone(),
            shader_params: m.shader_params.clone(),
            shader_arrays: m.shader_arrays.clone(),
            shader_textures: m.shader_textures.clone(),
            tiling: m.tiling.map(TilingDoc::from_tiling),
            shader_tiling: m
                .shader_tiling
                .iter()
                .map(|(k, v)| (k.clone(), TilingDoc::from_tiling(*v)))
                .collect(),
            sheet_cols: m.sheet_cols,
            sheet_rows: m.sheet_rows,
            cell: m.cell,
            slice: m.slice,
            normal_map: m.normal_map.clone(),
            normal_strength: m.normal_strength,
            roughness_map: m.roughness_map.clone(),
            roughness: m.roughness,
            metallic_map: m.metallic_map.clone(),
            metallic: m.metallic,
            ao_map: m.ao_map.clone(),
            occlusion_strength: m.occlusion_strength,
            emissive_map: m.emissive_map.clone(),
            reflectivity: m.reflectivity,
            transmission: m.transmission,
            ior: m.ior,
            thickness: m.thickness,
            refraction: RefractionDoc::from_refraction(m.refraction),
            thin: false,
            sway: m.sway,
            backlight: m.backlight,
            near_fade: (m.near_fade[0], m.near_fade[1]),
            shading: ShadingDoc::from_shading(m.shading),
            retro: RetroDoc::from_retro(m.retro),
            source: m.source.clone(),
            alpha_cutoff: m.alpha_cutoff,
            double_sided: m.double_sided,
            surface_depth: m.surface_depth,
            blend: Some(BlendDoc::from_mode(m.blend)),
        }
    }
}

/// Scan `dir` for `*.ron` materials, returning (name, material) sorted by name.
pub fn load_materials(dir: &Path) -> Vec<(String, MaterialDoc)> {
    let mut out = Vec::new();
    let Ok(rd) = floptle_vfs::read_dir(dir) else { return out };
    for entry in rd {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("ron") {
            continue;
        }
        let Some(name) = p.file_stem().map(|s| s.to_string_lossy().to_string()) else { continue };
        if let Ok(mat) = crate::portable::read(&p).ok().map(|t| ron::from_str(&t)).transpose()
            && let Some(mat) = mat {
                out.push((name, mat));
            }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Write a material to `dir/<name>.ron`.
pub fn save_material(name: &str, mat: &MaterialDoc, dir: &Path) -> Result<(), SceneError> {
    let _ = floptle_vfs::create_dir_all(dir);
    let text = ron::ser::to_string_pretty(mat, ron::ser::PrettyConfig::default())
        .map_err(SceneError::Serialize)?;
    crate::portable::write(&dir.join(format!("{name}.ron")), &text).map_err(SceneError::Io)
}

/// Load the project-wide render config, or the default if the file is missing.
///
/// A config that came from a file that exists gets its `vec3` choice pinned
/// ([`ProjectConfigDoc::pin_script_vec3`]): no field there means the file
/// predates the setting, and such a project keeps `Exact`. A
/// missing or unparseable file yields the plain default instead, because
/// neither is a project whose scripts anybody has written yet.
pub fn load_project(path: &Path) -> ProjectConfigDoc {
    match try_load_project(path) {
        Ok(Some(mut cfg)) => {
            cfg.pin_script_vec3();
            cfg
        }
        Ok(None) | Err(_) => ProjectConfigDoc::default(),
    }
}

/// Load the project config distinguishing the three cases: `Ok(None)` = the file is
/// absent, `Ok(Some(cfg))` = present + parsed, `Err` = present but won't parse. Lets a
/// migrate/upgrade step avoid clobbering a broken config or fabricating a missing one.
pub fn try_load_project(path: &Path) -> Result<Option<ProjectConfigDoc>, SceneError> {
    match crate::portable::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(SceneError::Io(e)),
        Ok(text) => ron::from_str(&text).map(Some).map_err(SceneError::Ron),
    }
}

/// Save the project-wide render config to a pretty RON file.
pub fn save_project(cfg: &ProjectConfigDoc, path: &Path) -> Result<(), SceneError> {
    let text = ron::ser::to_string_pretty(cfg, ron::ser::PrettyConfig::default())
        .map_err(SceneError::Serialize)?;
    crate::portable::write(path, &text).map_err(SceneError::Io)
}

/// Spawn every node into `world` as an entity with `Transform` + `Name` + `Matter`,
/// then spawn the one mandatory Lighting node (`Name` + [`Light`]).
/// `NodeDoc::id` → position in `nodes`, for resolving stable parent links.
pub fn node_id_positions(nodes: &[NodeDoc]) -> std::collections::HashMap<u32, usize> {
    nodes.iter().enumerate().filter_map(|(i, n)| n.id.map(|id| (id, i))).collect()
}

/// This node's parent as a position in `nodes`.
///
/// `parent_id` wins whenever it is present: it names a node. The positional
/// `parent` names a *position*, which any insertion or removal ahead of it
/// silently re-points at something else — see [`NodeDoc::parent_id`]. A
/// `parent_id` that resolves to nothing falls through to the index rather than
/// orphaning the node, so a hand-edited file degrades instead of breaking.
pub fn resolve_parent(
    node: &NodeDoc,
    by_id: &std::collections::HashMap<u32, usize>,
) -> Option<usize> {
    node.parent_id.and_then(|id| by_id.get(&id).copied()).or(node.parent)
}

/// One node and everything under it, lifted out of a document as a standalone
/// subtree: root first, parent links renumbered against the returned vector,
/// and the root detached from whatever it hung off.
///
/// A replicated spawn sends this same vector to the server's world and down
/// the wire, so both ends spawn the identical hierarchy in the identical order.
///
/// Both parent spellings are rewritten. `parent_id` still names a node the
/// subtree carries with it; a positional `parent` left alone would point at
/// whatever sits at that index in the shorter vector, a valid link to the
/// wrong node.
pub fn subtree_from(nodes: &[NodeDoc], root: usize) -> Vec<NodeDoc> {
    if root >= nodes.len() {
        return Vec::new();
    }
    let by_id = node_id_positions(nodes);
    let parents: Vec<Option<usize>> =
        nodes.iter().map(|n| resolve_parent(n, &by_id)).collect();
    // Breadth-first so a parent is always written before its children, which is
    // what lets the renumbered indices only ever point backwards.
    let mut order = vec![root];
    let mut i = 0;
    while i < order.len() {
        let at = order[i];
        for (k, p) in parents.iter().enumerate() {
            // `p == Some(k)` is a node parented to itself: skip it rather than
            // loop forever on a hand-edited file.
            if *p == Some(at) && k != at && !order.contains(&k) {
                order.push(k);
            }
        }
        i += 1;
    }
    let new_index: std::collections::HashMap<usize, usize> =
        order.iter().enumerate().map(|(new, &old)| (old, new)).collect();
    order
        .iter()
        .map(|&old| {
            let mut doc = nodes[old].clone();
            match parents[old].and_then(|p| new_index.get(&p).copied()) {
                Some(p) if old != root => doc.parent = Some(p),
                _ => {
                    doc.parent = None;
                    doc.parent_id = None;
                    doc.attachment = None;
                }
            }
            doc
        })
        .collect()
}

/// Everything wrong with a scene's parent wiring that can be seen from the file
/// alone, each as a line naming the node.
///
/// A stale positional link is always valid — node 156 exists, it is simply not
/// the node the author meant — so this reports the cases that are decidable,
/// and the stable ids ([`NodeDoc::parent_id`]) prevent the one that is not.
pub fn validate_parents(nodes: &[NodeDoc]) -> Vec<String> {
    let mut out = Vec::new();
    let by_id = node_id_positions(nodes);
    // Two nodes claiming one id makes every link to it ambiguous — the shape a
    // generator script hits when it copies a block without renumbering.
    let mut seen: std::collections::HashMap<u32, &str> = std::collections::HashMap::new();
    for n in nodes {
        if let Some(id) = n.id
            && let Some(first) = seen.insert(id, n.name.as_str())
        {
            out.push(format!(
                "\"{}\" and \"{first}\" both claim node id {id} — links to it are ambiguous",
                n.name
            ));
        }
    }
    let name = |i: usize| -> String {
        nodes.get(i).map(|n| n.name.clone()).unwrap_or_else(|| format!("#{i}"))
    };
    for (i, n) in nodes.iter().enumerate() {
        if let Some(id) = n.parent_id
            && !by_id.contains_key(&id)
        {
            out.push(format!(
                "\"{}\" names parent id {id}, which no node in this scene carries{}",
                n.name,
                match n.parent {
                    Some(p) => format!(" — falling back to the positional link ({p})"),
                    None => " — it will load as a root".into(),
                }
            ));
        }
        if let Some(p) = n.parent
            && n.parent_id.is_none()
            && p >= nodes.len()
        {
            out.push(format!(
                "\"{}\" has parent index {p}, but this scene has {} node(s) — it will load \
                 as a root",
                n.name,
                nodes.len()
            ));
        }
        if resolve_parent(n, &by_id) == Some(i) {
            out.push(format!("\"{}\" is its own parent — the link is ignored", n.name));
        }
    }
    // Cycles: walk each node's chain with a step budget rather than tracking a
    // visited set per node, which is the same answer for far less work.
    for (i, _) in nodes.iter().enumerate() {
        let mut at = i;
        for step in 0..=nodes.len() {
            let Some(p) = nodes.get(at).and_then(|n| resolve_parent(n, &by_id)) else { break };
            if p == i && step > 0 {
                out.push(format!("\"{}\" is in a parent CYCLE — the scene cannot lay out", name(i)));
                break;
            }
            at = p;
        }
    }
    out
}

/// UI elements whose parent chain can never be visible, one line per hidden
/// parent.
///
/// An invisible parent hides its whole subtree, so this is the difference
/// between "obviously broken" and "you cannot see any of this and nothing will
/// tell you why" — which is how a match HUD went missing for two play sessions
/// and was reported as three separate bugs.
///
/// A panel a game shows from a script is authored hidden on purpose: a pause
/// menu, an inventory, a dialog. `shown_by_script` answers whether a node name
/// is one a script can reach, and a hidden parent that is, or that sits under
/// one that is, or that carries a script of its own, is left alone. Only the
/// nearest hidden parent is judged: it is the one that has to be shown.
pub fn validate_ui_visibility(nodes: &[NodeDoc], shown_by_script: impl Fn(&str) -> bool) -> Vec<String> {
    let by_id = node_id_positions(nodes);
    let reachable = |p: usize| {
        if !nodes[p].scripts.is_empty() {
            return true;
        }
        let mut at = Some(p);
        for _ in 0..=nodes.len() {
            let Some(i) = at else { break };
            if shown_by_script(&nodes[i].name) {
                return true;
            }
            at = resolve_parent(&nodes[i], &by_id);
        }
        false
    };
    // Hidden parent → the elements under it, in scene order, so the report is
    // one line per thing to fix rather than one per child.
    let mut hidden: Vec<(usize, Vec<usize>)> = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        if n.ui.is_none() {
            continue;
        }
        let mut at = i;
        for _ in 0..=nodes.len() {
            let Some(p) = nodes.get(at).and_then(|x| resolve_parent(x, &by_id)) else { break };
            let Some(parent) = nodes.get(p) else { break };
            let hidden_spec = parent.ui.as_ref().is_some_and(|u| !u.visible);
            if !parent.visible || hidden_spec {
                match hidden.iter_mut().find(|(h, _)| *h == p) {
                    Some((_, kids)) => kids.push(i),
                    None => hidden.push((p, vec![i])),
                }
                break;
            }
            at = p;
        }
    }
    hidden
        .into_iter()
        .filter(|(p, _)| !reachable(*p))
        .map(|(p, kids)| {
            let parent = &nodes[p].name;
            match kids.as_slice() {
                [one] => format!(
                    "UI element \"{}\" sits under \"{parent}\", which is not visible and is not \
                     named in any script — nothing in this subtree will ever be drawn",
                    nodes[*one].name
                ),
                _ => format!(
                    "{} UI elements (\"{}\", …) sit under \"{parent}\", which is not visible and is \
                     not named in any script — nothing in this subtree will ever be drawn",
                    kids.len(),
                    nodes[kids[0]].name
                ),
            }
        })
        .collect()
}

/// Spawn one node's components into the world (no parent/attachment linking —
/// those need the whole doc's index space; the caller links if it wants to).
/// Used by the editor's node clipboard/spawners and by `floptle-net` to
/// materialize a replicated runtime spawn.
pub fn spawn_node(node: &NodeDoc, world: &mut World) -> floptle_core::Entity {
    let e = world.spawn();
    world.insert(e, node.transform.to_transform());
    world.insert(e, Name(node.name.clone()));
    world.insert(e, node.matter.to_matter());
    if !node.scripts.is_empty() {
        world.insert(e, Scripts(node.scripts.iter().map(ScriptDoc::to_inst).collect()));
    }
    if let Some(m) = &node.material {
        world.insert(e, m.to_material());
    }
    if !node.object_materials.is_empty() {
        world.insert(
            e,
            floptle_core::ObjectMaterials(
                node.object_materials
                    .iter()
                    .map(|(k, m)| (k.clone(), m.to_material()))
                    .collect(),
            ),
        );
    }
    // The three fields are three lines in the file and one component in the
    // world, so a node carrying only a rim (or only an ambient lift, which is
    // what a character wants) still gets a Tint.
    if node.tint.is_some() || node.tint_rim.is_some() || node.tint_ambient.is_some() {
        let t = node.tint.unwrap_or([1.0, 1.0, 1.0, 1.0]);
        let r = node.tint_rim.unwrap_or([0.0, 0.0, 0.0, 0.0]);
        world.insert(
            e,
            floptle_core::Tint {
                color: [t[0], t[1], t[2]],
                alpha: t[3],
                rim: [r[0], r[1], r[2]],
                rim_strength: r[3],
                ambient: node.tint_ambient.unwrap_or(1.0),
                // A tint's glow is set by scripts at run time and is not a
                // field of the scene file.
                ..Default::default()
            },
        );
    }
    if let Some(rb) = &node.rigidbody {
        world.insert(e, rb.to_rigidbody());
    }
    if let Some(cb) = &node.celestial {
        world.insert(e, cb.to_body());
    }
    if node.mesh_collider {
        world.insert(e, floptle_core::MeshCollider);
    }
    if node.disabled {
        world.insert(e, floptle_core::Disabled);
    }
    if node.collidable {
        world.insert(e, floptle_core::Collidable);
    }
    if node.nav_exclude {
        world.insert(e, floptle_core::NavMeshExclude);
    }
    if let Some(id) = node.paint {
        world.insert(e, floptle_core::VertexPaint { id });
    }
    if let Some(id) = node.tex_paint {
        world.insert(e, floptle_core::TexturePaint { id });
    }
    if let Some(spec) = &node.terrain_gen {
        world.insert(e, floptle_core::TerrainGen(spec.clone()));
    }
    if let Some(f) = node.terrain_fine_paint.filter(|f| *f != 0) {
        world.insert(e, floptle_core::TerrainFinePaint(f));
    }
    if node.trigger {
        world.insert(e, floptle_core::Trigger);
    }
    if !node.visible {
        world.insert(e, floptle_core::Visible(false));
    }
    if !node.cast_shadow {
        world.insert(e, floptle_core::CastShadow(false));
    }
    if let Some(f) = node.surface_friction {
        world.insert(e, floptle_core::SurfaceFriction(f.max(0.0)));
    }
    if let Some(ctl) = &node.anim_controller {
        world.insert(e, floptle_core::AnimController { asset: ctl.clone() });
    }
    if let Some(p) = &node.particles {
        world.insert(e, p.to_component());
    }
    if let Some(s) = &node.spring_bones {
        world.insert(e, s.to_component());
    }
    if let Some(c) = &node.cloud_layer {
        world.insert(e, c.to_component());
    }
    if let Some(n) = &node.net {
        world.insert(e, n.to_component());
    }
    if let Some(l) = &node.ui_layer {
        world.insert(e, *l);
    }
    if let Some(u) = &node.ui {
        world.insert(e, u.clone());
    }
    if let Some(a) = &node.audio {
        world.insert(e, a.clone());
    }
    if let Some(l) = &node.layer {
        world.insert(e, floptle_core::Layer(l.clone()));
    }
    if !node.tags.is_empty() {
        world.insert(e, floptle_core::Tags(node.tags.clone()));
    }
    // An unknown spelling falls back to `Auto` rather than refusing the node:
    // a scene from a newer engine should still open, with the light behaving as
    // an unconfigured one rather than the whole file failing to load.
    if node.lit_2d.is_some()
        || !node.light_layers.is_empty()
        || node.light_inner.is_some()
        || node.light_falloff.is_some()
        || node.light_shadows.is_some()
        || node.light_sun.is_some()
        || node.light_shadow_strength.is_some()
        || node.light_height.is_some()
        || node.light_follow_sun.is_some()
    {
        let d = floptle_core::Lighting2D::default();
        world.insert(
            e,
            floptle_core::Lighting2D {
                mode: node
                    .lit_2d
                    .as_deref()
                    .and_then(floptle_core::Lit2D::parse)
                    .unwrap_or_default(),
                layers: node.light_layers.clone(),
                inner: node.light_inner.unwrap_or(d.inner),
                falloff: node.light_falloff.unwrap_or(d.falloff),
                shadows: node.light_shadows.unwrap_or(d.shadows),
                sun: node.light_sun.unwrap_or(d.sun),
                shadow_strength: node.light_shadow_strength.unwrap_or(d.shadow_strength),
                height: node.light_height.unwrap_or(d.height),
                follow_sun: node.light_follow_sun.unwrap_or(d.follow_sun),
            },
        );
    }
    if let Some(c) = node.shadow_2d.as_deref().and_then(floptle_core::Cast2D::parse) {
        world.insert(e, floptle_core::Shadow2D(c));
    }
    // The mode stands alone: a node can Y-sort on the Default layer at order 0,
    // which writes no `sorting` tuple at all.
    if let Some((x, y)) = node.parallax {
        let p = floptle_core::Parallax { factor: [x, y] };
        if !p.is_identity() {
            world.insert(e, p);
        }
    }
    if let Some(c) = node.camera_2d.as_ref() {
        world.insert(e, floptle_core::camera2d::Camera2D::from(c));
    }
    if let Some(r) = node.camera_room.as_ref() {
        world.insert(e, floptle_core::camera_rooms::CameraRoom::from(r));
    }
    if let Some(r) = node.stream_region.as_ref() {
        world.insert(e, floptle_core::StreamRegion { min: r.min, max: r.max });
    }
    if let Some(j) = node.joint.as_ref() {
        world.insert(e, floptle_core::joint::Joint::from(j));
    }
    let sort_mode = node.sort_mode.as_deref().map(floptle_core::SortMode::parse).unwrap_or_default();
    if node.sorting.is_some() || sort_mode != floptle_core::SortMode::default() {
        let (layer, order) = node.sorting.clone().unwrap_or_default();
        world.insert(e, floptle_core::Sorting { layer, order, mode: sort_mode });
    }
    e
}

/// Spawn a doc's nodes and wire their hierarchy — the part that is the same
/// whether a scene is being opened or layered on top of another one. Returns
/// the entities in `doc.nodes` order.
///
/// Deliberately does not create the per-scene singletons (lighting, skybox,
/// post-processing): those belong to whichever scene is the base.
pub fn spawn_nodes(nodes: &[NodeDoc], world: &mut World) -> Vec<floptle_core::Entity> {
    // First pass: spawn each node (keeping the index→entity map for parent links).
    let mut ents = Vec::with_capacity(nodes.len());
    for node in nodes {
        ents.push(spawn_node(node, world));
    }
    // Second pass: link parents (skip out-of-range / self references).
    let by_id = node_id_positions(nodes);
    for (i, node) in nodes.iter().enumerate() {
        if let Some(p) = resolve_parent(node, &by_id)
            && p < ents.len() && p != i {
                world.insert(ents[i], floptle_core::Parent(ents[p]));
            }
    }
    // Masks name another node by id, as a parent does.
    for (i, node) in nodes.iter().enumerate() {
        if let Some(m) = node.mask
            && let Some(&j) = by_id.get(&m.by)
            && j < ents.len()
            && j != i
        {
            world.insert(ents[i], floptle_core::SpriteMask { by: ents[j], cut: m.cut });
        }
    }
    // Third pass: bone attachments (target = the parent linked above; resolved by the
    // editor's resolve_attachments each frame, which fixes the identity transform).
    for (i, node) in nodes.iter().enumerate() {
        if let (Some(att), Some(p)) = (&node.attachment, resolve_parent(node, &by_id))
            && p < ents.len()
            && p != i
        {
            world.insert(
                ents[i],
                floptle_core::BoneAttach {
                    target: ents[p],
                    bone: att.bone.clone(),
                    offset: att.offset.to_transform(),
                },
            );
        }
    }
    ents
}

/// Layer a scene's nodes on top of a world that is already running: the
/// `scene.load(name, { additive = true })` path.
///
/// Two differences from [`spawn_into`]:
///
/// * No singletons. A world has one environment, so an additive scene brings
///   no second sun, skybox or post-processing chain.
/// * Everything is tagged with `tag`, so [`despawn_tagged`] takes exactly these
///   nodes away again and nothing else.
pub fn spawn_additive(
    doc: &SceneDoc,
    world: &mut World,
    tag: &str,
) -> Vec<floptle_core::Entity> {
    let ents = spawn_nodes(&doc.nodes, world);
    for &e in &ents {
        world.insert(e, floptle_core::SceneTag(tag.to_string()));
    }
    ents
}

/// Remove every node an additive load tagged with `tag`. Returns how many went.
///
/// Children first is not required — the ECS has no ordering constraint — but a
/// node whose parent is being removed goes too even if it was spawned later by
/// something else (a projectile parented to an additive room leaves with the
/// room, rather than becoming a child of nothing).
pub fn despawn_tagged(world: &mut World, tag: &str) -> usize {
    let direct: Vec<floptle_core::Entity> = world
        .query::<floptle_core::SceneTag>()
        .filter(|(_, t)| t.0 == tag)
        .map(|(e, _)| e)
        .collect();
    if direct.is_empty() {
        return 0;
    }
    let doomed: std::collections::HashSet<floptle_core::Entity> = direct.iter().copied().collect();
    // Anything parented (at any depth) under a doomed node goes with it.
    let mut all = doomed.clone();
    for (e, _) in world.query::<floptle_core::Matter>() {
        let mut cur = e;
        for _ in 0..64 {
            let Some(floptle_core::Parent(p)) = world.get::<floptle_core::Parent>(cur).copied()
            else {
                break;
            };
            if doomed.contains(&p) {
                all.insert(e);
                break;
            }
            cur = p;
        }
    }
    let n = all.len();
    for e in all {
        world.despawn(e);
    }
    n
}

pub fn spawn_into(doc: &SceneDoc, world: &mut World) {
    spawn_nodes(&doc.nodes, world);
    let light = world.spawn();
    world.insert(light, Name("Lighting".into()));
    world.insert(light, Transform::IDENTITY);
    world.insert(light, doc.lighting.to_light());

    // Every scene carries a Skybox node (the environment background). If the doc didn't
    // include one (e.g. an older scene), spawn a default grey skybox so a scene always
    // has an editable environment.
    if !doc.nodes.iter().any(|n| matches!(n.matter, MatterDoc::Skybox { .. })) {
        let sky = world.spawn();
        world.insert(sky, Name("Skybox".into()));
        world.insert(sky, Transform::IDENTITY);
        world.insert(sky, Matter::default_skybox());
    }

    // Gravity volumes are optional and deleting one sticks: load never adds a
    // uniform −Y pull to a scene without one, since that pumps orbit energy and
    // flings things off planets. A new scene gets its starter Gravity node from
    // the editor's new-scene template; a space scene simply has none.

    // Every scene carries a PostProcess node — post-processing is tuned per scene,
    // not per project. If the doc predates the node, spawn the default chain (AO on,
    // bloom/vignette off); the editor migrates legacy project-wide bloom/vignette
    // settings onto it right after load.
    if !doc.nodes.iter().any(|n| matches!(n.matter, MatterDoc::PostProcess { .. })) {
        let post = world.spawn();
        world.insert(post, Name("Post Processing".into()));
        world.insert(post, Transform::IDENTITY);
        world.insert(post, Matter::default_post_process());
    }
}

/// Snapshot every `Matter` entity (and the `Light` node) in `world` into a `SceneDoc`.
pub fn to_doc(name: impl Into<String>, world: &World) -> SceneDoc {
    let entities: Vec<_> = world.query::<Matter>().map(|(e, _)| e).collect();
    // Entity → node index, so parent links serialize as indices into `nodes`.
    let index: std::collections::HashMap<_, usize> =
        entities.iter().enumerate().map(|(i, e)| (*e, i)).collect();
    let mut nodes = Vec::with_capacity(entities.len());
    for &e in &entities {
        let Some(matter) = world.get::<Matter>(e) else { continue };
        let attachment = world.get::<floptle_core::BoneAttach>(e).map(|a| AttachmentDoc {
            bone: a.bone.clone(),
            offset: TransformDoc::from(&a.offset),
        });
        // An attached node's live Transform is a derived (pose-baked) value — serialize
        // a stable identity instead; `resolve_attachments` re-derives it on load.
        let transform = if attachment.is_some() {
            TransformDoc::from(&Transform::IDENTITY)
        } else {
            world.get::<Transform>(e).map(TransformDoc::from).unwrap_or_default()
        };
        let name = world.get::<Name>(e).map(|n| n.0.clone()).unwrap_or_default();
        let scripts = world
            .get::<Scripts>(e)
            .map(|s| s.0.iter().map(ScriptDoc::from_inst).collect())
            .unwrap_or_default();
        let material = world.get::<Material>(e).map(MaterialDoc::from_material);
        let object_materials = world
            .get::<floptle_core::ObjectMaterials>(e)
            .map(|om| {
                om.0.iter().map(|(k, m)| (k.clone(), MaterialDoc::from_material(m))).collect()
            })
            .unwrap_or_default();
        // Written only when it does something: the identity is "no tint", the
        // same value as its absence, and storing it would put a line into every
        // scene that never used one. Each of the three lanes is skipped on the
        // same rule independently, so a node that only lifts its ambient does
        // not gain a `tint: Some((1, 1, 1, 1))` line that says nothing.
        let t = world.get::<floptle_core::Tint>(e).filter(|t| !t.is_identity());
        let tint = t
            .filter(|t| t.color != [1.0, 1.0, 1.0] || t.alpha < 1.0)
            .map(|t| [t.color[0], t.color[1], t.color[2], t.alpha]);
        let tint_rim = t
            .filter(|t| t.rim_strength != 0.0)
            .map(|t| [t.rim[0], t.rim[1], t.rim[2], t.rim_strength]);
        let tint_ambient = t.filter(|t| t.ambient != 1.0).map(|t| t.ambient);
        let rigidbody = world.get::<RigidBody>(e).map(RigidBodyDoc::from_rigidbody);
        let celestial =
            world.get::<floptle_core::CelestialBody>(e).map(CelestialBodyDoc::from_body);
        let mesh_collider = world.get::<floptle_core::MeshCollider>(e).is_some();
        let disabled = world.get::<floptle_core::Disabled>(e).is_some();
        let collidable = world.get::<floptle_core::Collidable>(e).is_some();
        let paint = world.get::<floptle_core::VertexPaint>(e).map(|p| p.id);
        let tex_paint = world.get::<floptle_core::TexturePaint>(e).map(|p| p.id);
        let terrain_gen = world.get::<floptle_core::TerrainGen>(e).map(|g| g.0.clone());
        let terrain_fine_paint = world.get::<floptle_core::TerrainFinePaint>(e).map(|f| f.0).filter(|f| *f != 0);
        let trigger = world.get::<floptle_core::Trigger>(e).is_some();
        let nav_exclude = world.get::<floptle_core::NavMeshExclude>(e).is_some();
        let visible = world.get::<floptle_core::Visible>(e).map(|v| v.0).unwrap_or(true);
        let cast_shadow = world.get::<floptle_core::CastShadow>(e).map(|c| c.0).unwrap_or(true);
        let surface_friction = world.get::<floptle_core::SurfaceFriction>(e).map(|f| f.0);
        let anim_controller =
            world.get::<floptle_core::AnimController>(e).map(|c| c.asset.clone());
        let particles = world
            .get::<floptle_core::ParticleSystem>(e)
            .map(ParticleSystemDoc::from_component);
        let spring_bones = world.get::<floptle_core::SpringBones>(e).map(SpringBonesDoc::from_component);
        let cloud_layer = world.get::<floptle_core::CloudLayer>(e).map(CloudLayerDoc::from_component);
        let net = world.get::<floptle_core::Replicated>(e).map(ReplicatedDoc::from_component);
        let ui_layer = world.get::<floptle_ui::UiLayer>(e).copied();
        let ui = world.get::<floptle_ui::ElementSpec>(e).cloned();
        let audio = world.get::<floptle_audio::AudioSource>(e).cloned();
        let parent = world.get::<floptle_core::Parent>(e).and_then(|p| index.get(&p.0).copied());
        // Both links are written: `parent_id` is what any current engine reads,
        // and the positional `parent` keeps an older one able to open the file.
        // Ids are the node's position at save time + 1 — unique within the
        // scene, which is all the reference needs to be, and stable across the
        // reorder or insertion that would move an index.
        let id = index.get(&e).map(|i| *i as u32 + 1);
        let parent_id = parent.map(|p| p as u32 + 1);
        // "Default" never serializes — a node's absence of a layer is Default.
        let layer = world
            .get::<floptle_core::Layer>(e)
            .map(|l| l.0.clone())
            .filter(|l| l != floptle_core::layers::DEFAULT_LAYER);
        let tags = world.get::<floptle_core::Tags>(e).map(|t| t.0.clone()).unwrap_or_default();
        // Default-at-0 never serializes: a node's absence of sorting is the
        // default, exactly as with `layer` above, so a scene that does not use
        // sorting layers is written byte for byte as it always was.
        let sorting = world.get::<floptle_core::Sorting>(e).and_then(|s| {
            let name = if s.layer.trim().is_empty() {
                floptle_core::DEFAULT_SORTING_LAYER
            } else {
                s.layer.as_str()
            };
            (name != floptle_core::DEFAULT_SORTING_LAYER || s.order != 0)
                .then(|| (name.to_string(), s.order))
        });
        // Same rule again: identity is the default, so it writes nothing.
        let parallax = world
            .get::<floptle_core::Parallax>(e)
            .filter(|p| !p.is_identity())
            .map(|p| (p.factor[0], p.factor[1]));
        // Same rule again: `Order` is the default, so it writes nothing.
        let sort_mode = world
            .get::<floptle_core::Sorting>(e)
            .and_then(|s| s.mode.as_str())
            .map(str::to_string);
        // Same rule as `sorting` above: `Auto` with no layer list is the
        // default, so a scene that has never touched 2D lighting is written
        // byte for byte as it always was.
        let lit = world.get::<floptle_core::Lighting2D>(e);
        let lit_2d = lit
            .map(|l| l.mode)
            .filter(|m| *m != floptle_core::Lit2D::Auto)
            .map(|m| m.name().to_string());
        let light_layers = lit.map(|l| l.layers.clone()).unwrap_or_default();
        // …and the same rule again for the shaping knobs: only a value that
        // differs from what every light has always done is written.
        let d2 = floptle_core::Lighting2D::default();
        let light_inner = lit.map(|l| l.inner).filter(|v| *v != d2.inner);
        let light_falloff = lit.map(|l| l.falloff).filter(|v| *v != d2.falloff);
        let light_shadows = lit.map(|l| l.shadows).filter(|v| *v != d2.shadows);
        let light_sun = lit.map(|l| l.sun).filter(|v| *v != d2.sun);
        let light_shadow_strength = lit.map(|l| l.shadow_strength).filter(|v| *v != d2.shadow_strength);
        let light_height = lit.map(|l| l.height).filter(|v| *v != d2.height);
        let light_follow_sun = lit.map(|l| l.follow_sun).filter(|v| *v != d2.follow_sun);
        let mask = world
            .get::<floptle_core::SpriteMask>(e)
            .and_then(|m| index.get(&m.by).map(|i| MaskDoc { by: *i as u32 + 1, cut: m.cut }));
        let shadow_2d = world
            .get::<floptle_core::Shadow2D>(e)
            .map(|s| s.0)
            .filter(|c| *c != floptle_core::Cast2D::Auto)
            .map(|c| c.name().to_string());
        nodes.push(NodeDoc {
            id,
            parent_id,
            name,
            transform,
            sort_mode,
            parallax,
            camera_2d: world.get::<floptle_core::camera2d::Camera2D>(e).map(Camera2DDoc::from),
            camera_room: world.get::<floptle_core::camera_rooms::CameraRoom>(e).map(CameraRoomDoc::from),
            stream_region: world.get::<floptle_core::StreamRegion>(e).map(|r| StreamRegionDoc { min: r.min, max: r.max }),
            joint: world.get::<floptle_core::joint::Joint>(e).map(JointDoc::from),
            matter: MatterDoc::from(matter),
            scripts,
            material,
            object_materials,
            tint,
            tint_rim,
            tint_ambient,
            rigidbody,
            celestial,
            mesh_collider,
            disabled,
            paint,
            tex_paint,
            terrain_gen,
            terrain_fine_paint,
            collidable,
            trigger,
            nav_exclude,
            visible,
            cast_shadow,
            surface_friction,
            anim_controller,
            particles,
            spring_bones,
            cloud_layer,
            parent,
            attachment,
            net,
            ui_layer,
            ui,
            audio,
            layer,
            tags,
            sorting,
            lit_2d,
            light_layers,
            shadow_2d,
            mask,
            light_inner,
            light_falloff,
            light_shadows,
            light_sun,
            light_shadow_strength,
            light_height,
            light_follow_sun,
        });
    }
    let lighting =
        world.query::<Light>().next().map(|(_, l)| LightDoc::from(l)).unwrap_or_default();
    SceneDoc { name: name.into(), lighting, nodes }
}

#[cfg(test)]
mod tests {

    /// **Anti-tiling costs an old scene nothing (0626).** A tiling block saved
    /// before `antitile` existed loads as 0, the plain tile; 0 writes nothing,
    /// so a scene that does not use it keeps its bytes; and a set amount
    /// survives the trip, in both modes.
    #[test]
    fn antitile_loads_old_scenes_as_off_and_round_trips() {
        let old: TilingDoc = ron::from_str("Uv(count:(4.0,4.0),offset:(0.0,0.0),rotation:15.0)").unwrap();
        assert_eq!(old.to_tiling().antitile(), 0.0);
        let old: TilingDoc = ron::from_str("Triplanar(scale:2.0,blend:4.0)").unwrap();
        assert_eq!(old.to_tiling().antitile(), 0.0);
        for t in [floptle_core::Tiling::uv(), floptle_core::Tiling::triplanar()] {
            let text = ron::to_string(&TilingDoc::from_tiling(t)).unwrap();
            assert!(!text.contains("antitile"), "an unused antitile was written: {text}");
        }
        for t in [
            floptle_core::Tiling::Uv { count: [40.0, 40.0], offset: [0.1, 0.0], rotation: 0.0, antitile: 0.8 },
            floptle_core::Tiling::Triplanar { scale: 2.0, blend: 4.0, antitile: 0.35 },
        ] {
            let text = ron::to_string(&TilingDoc::from_tiling(t)).unwrap();
            let back: TilingDoc = ron::from_str(&text).unwrap();
            assert_eq!(back.to_tiling(), t, "{text}");
        }
    }

    /// A material's link to a project material survives a save — through the
    /// runtime component and back — and a material of its own writes nothing
    /// new, so scenes that link nothing keep their bytes.
    #[test]
    fn a_material_link_round_trips_and_costs_nothing_unused() {
        let linked = MaterialDoc { source: Some("materials/Brick.ron".into()), ..Default::default() };
        let text = ron::to_string(&linked).unwrap();
        let back: MaterialDoc = ron::from_str(&text).unwrap();
        assert_eq!(back.source.as_deref(), Some("materials/Brick.ron"));
        assert_eq!(MaterialDoc::from_material(&back.to_material()), back);
        let own = ron::to_string(&MaterialDoc::default()).unwrap();
        assert!(!own.contains("source"), "{own}");
    }
    /// A subtree lifted out of a document carries its own wiring, not the
    /// document's.
    ///
    /// The positional `parent` names an index: a child of node 4 that becomes
    /// node 1 of a three-node rig would still point at 4, out of range or a
    /// different node entirely, and the rig would assemble wrong on every
    /// client.
    #[test]
    fn lifting_a_subtree_renumbers_its_positional_parents() {
        let node = |name: &str, parent: Option<usize>| {
            let mut d: super::NodeDoc = ron::from_str("()").unwrap();
            d.name = name.into();
            d.parent = parent;
            d
        };
        // Two rigs in one file, the wanted one second — so every index shifts.
        let doc = vec![
            node("Decoy", None),
            node("DecoyChild", Some(0)),
            node("Player", None),
            node("Camera", Some(2)),
            node("Arms", Some(3)),
        ];
        let sub = super::subtree_from(&doc, 2);
        let names: Vec<&str> = sub.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["Player", "Camera", "Arms"], "the root comes first, then its own");
        assert_eq!(sub[0].parent, None, "the root is detached from what it hung off");
        assert_eq!(sub[1].parent, Some(0), "Camera parents to Player at its NEW index");
        assert_eq!(sub[2].parent, Some(1), "…and Arms to Camera, three deep");
    }

    /// A node parented to itself is a hand-edited file, not a reason to hang.
    #[test]
    fn a_self_parented_node_does_not_loop_forever() {
        let mut d: super::NodeDoc = ron::from_str("()").unwrap();
        d.name = "Loop".into();
        d.parent = Some(0);
        let sub = super::subtree_from(&[d], 0);
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].parent, None);
    }

    /// A project that predates the setting keeps `Exact`, and the answer gets
    /// written down: an absent value is a default a later release could
    /// change, and a pinned one is a fact in the file.
    #[test]
    fn an_existing_project_without_the_field_is_pinned_to_exact() {
        let dir = std::env::temp_dir().join(format!("floptle_vec3_pin_{}", std::process::id()));
        let _ = floptle_vfs::create_dir_all(&dir);
        let path = dir.join("project.ron");
        // A project.ron with no `script_vec3` — i.e. every project shipped so far.
        floptle_vfs::write(&path, "(retro: true, retro_height: 240)").unwrap();

        let cfg = super::load_project(&path);
        assert_eq!(cfg.script_vec3_resolved(), super::ScriptVec3Doc::Exact);
        assert_eq!(
            cfg.script_vec3,
            Some(super::ScriptVec3Doc::Exact),
            "loading pins the choice, so the next save records it"
        );

        // And it survives the round trip it was pinned for.
        super::save_project(&cfg, &path).unwrap();
        let text = floptle_vfs::read_to_string(&path).unwrap();
        assert!(text.contains("script_vec3"), "the pin never reached the file: {text}");
        assert_eq!(super::load_project(&path).script_vec3, Some(super::ScriptVec3Doc::Exact));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing project.ron is not an existing project, so it is not pinned;
    /// that is the seam a new project needs to start at `Fast`.
    #[test]
    fn a_missing_project_file_is_left_unpinned() {
        let path = std::env::temp_dir().join(format!("floptle_vec3_absent_{}", std::process::id()));
        let _ = floptle_vfs::remove_file(&path);
        let cfg = super::load_project(&path);
        assert_eq!(cfg.script_vec3, None, "nothing to be compatible with yet");
        // It still reads as exact, so no caller has to handle the absence.
        assert_eq!(cfg.script_vec3_resolved(), super::ScriptVec3Doc::Exact);
    }

    /// An explicit choice is carried through the file unchanged — in
    /// particular `Fast` is never "helpfully" pinned back to `Exact`.
    #[test]
    fn the_composite_size_follows_retro_then_render_scale() {
        let mut cfg = ProjectConfigDoc { retro: false, ..Default::default() };
        assert_eq!(cfg.render_scale, 1.0);
        assert_eq!(cfg.composite_size(1920, 1080), None, "native renders straight into the window");
        cfg.render_scale = 0.67;
        assert_eq!(cfg.composite_size(1920, 1080), Some((1286, 724)));
        cfg.render_scale = 0.01;
        assert_eq!(cfg.composite_size(1920, 1080), Some((480, 270)), "held to the minimum");
        // Retro decides the resolution when it is on, scale or not.
        cfg.retro = true;
        cfg.retro_height = 240;
        assert_eq!(cfg.composite_size(1920, 1080), Some(cfg.retro_size(1920.0 / 1080.0)));
        // A default scale is not written into project.ron.
        cfg.retro = false;
        cfg.render_scale = 1.0;
        let text = ron::ser::to_string(&cfg).unwrap();
        assert!(!text.contains("render_scale"), "{text}");
    }

    #[test]
    fn a_scene_pixel_cap_scales_the_composite_and_leaves_a_screen_under_it() {
        let mut cfg = ProjectConfigDoc { retro: false, ..Default::default() };
        // A mid-range phone sideways (915 × 412 CSS px at 2.625) fits the
        // browser default whole: it renders straight into the window.
        cfg.max_scene_pixels = Some(DEFAULT_WEB_MAX_SCENE_PIXELS);
        assert_eq!(cfg.composite_size(2402, 1082), None);
        // A 1440p phone (3200 × 1440) renders its scene at the share that
        // holds the cap, and no more pixels than it.
        let (w, h) = cfg.composite_size(3200, 1440).expect("over the cap");
        assert!(w * h <= DEFAULT_WEB_MAX_SCENE_PIXELS + w + h, "{w}x{h}");
        assert!(w * h > DEFAULT_WEB_MAX_SCENE_PIXELS * 98 / 100, "{w}x{h}");
        assert!((w as f32 / h as f32 - 3200.0 / 1440.0).abs() < 0.01, "the aspect is kept: {w}x{h}");
        // The render scale applies on top of the cap.
        cfg.render_scale = 0.5;
        let (w2, h2) = cfg.composite_size(3200, 1440).unwrap();
        assert!((w2 as i32 - (w / 2) as i32).abs() <= 1 && (h2 as i32 - (h / 2) as i32).abs() <= 1, "{w2}x{h2}");
        // 0 is no limit, and a cap is not written unless set.
        cfg.render_scale = 1.0;
        cfg.max_scene_pixels = Some(0);
        assert_eq!(cfg.scene_pixel_cap(), None);
        assert_eq!(cfg.composite_size(7680, 4320), None);
        cfg.max_scene_pixels = None;
        assert!(!ron::ser::to_string(&cfg).unwrap().contains("max_scene_pixels"));
        // Natively the default is no limit; a browser's is the web default.
        let want = if cfg!(target_arch = "wasm32") { Some(DEFAULT_WEB_MAX_SCENE_PIXELS) } else { None };
        assert_eq!(cfg.scene_pixel_cap(), want);
        let read: ProjectConfigDoc = ron::from_str("(max_scene_pixels: Some(2000000))").unwrap();
        assert_eq!(read.scene_pixel_cap(), Some(2_000_000));
    }

    #[test]
    fn pixel_cap_scale_holds_the_pixel_count() {
        assert_eq!(pixel_cap_scale(1920, 1080, None), 1.0);
        assert_eq!(pixel_cap_scale(1920, 1080, Some(0)), 1.0);
        assert_eq!(pixel_cap_scale(1920, 1080, Some(1920 * 1080)), 1.0);
        let s = pixel_cap_scale(3840, 2160, Some(1920 * 1080));
        assert!((s - 0.5).abs() < 1e-6, "{s}");
    }

    #[test]
    fn an_explicit_fast_survives_a_round_trip() {
        let dir = std::env::temp_dir().join(format!("floptle_vec3_fast_{}", std::process::id()));
        let _ = floptle_vfs::create_dir_all(&dir);
        let path = dir.join("project.ron");
        let cfg = ProjectConfigDoc {
            script_vec3: Some(super::ScriptVec3Doc::Fast),
            ..Default::default()
        };
        super::save_project(&cfg, &path).unwrap();
        let back = super::load_project(&path);
        assert_eq!(back.script_vec3, Some(super::ScriptVec3Doc::Fast));
        assert_eq!(back.script_vec3_resolved(), super::ScriptVec3Doc::Fast);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A new project lights Physical surfaces as brightly as Classic ones;
    /// one from before the setting keeps its look.**
    #[test]
    fn a_new_project_lights_physical_like_classic_and_an_existing_one_keeps_its_look() {
        let old: ProjectConfigDoc = ron::from_str("(retro: false)").unwrap();
        assert_eq!(old.physical_light_resolved(), super::PhysicalLightDoc::PiDimmer);
        let new = ProjectConfigDoc::for_new_project();
        assert_eq!(new.physical_light_resolved(), super::PhysicalLightDoc::Matched);
        let back: ProjectConfigDoc = ron::from_str(&ron::ser::to_string(&new).unwrap()).unwrap();
        assert_eq!(back.physical_light, Some(super::PhysicalLightDoc::Matched), "the choice is written down");
    }

    /// **A new project's wheels grip once; one from before the setting keeps
    /// its vehicles' grip.**
    #[test]
    fn a_new_project_s_wheels_grip_once_and_an_existing_one_keeps_its_grip() {
        let old: ProjectConfigDoc = ron::from_str("(retro: false)").unwrap();
        assert_eq!(old.wheel_friction_resolved(), super::WheelFrictionDoc::Classic);
        let new = ProjectConfigDoc::for_new_project();
        assert_eq!(new.wheel_friction_resolved(), super::WheelFrictionDoc::Single);
        let back: ProjectConfigDoc = ron::from_str(&ron::ser::to_string(&new).unwrap()).unwrap();
        assert_eq!(back.wheel_friction, Some(super::WheelFrictionDoc::Single), "the choice is written down");
    }

    /// **A new project smooths its edges; one from before the setting keeps
    /// its look.** Both asserted, because the contrast is the point.
    #[test]
    fn a_new_project_smooths_edges_and_an_existing_one_keeps_its_look() {
        let old: ProjectConfigDoc = ron::from_str("(retro: false)").unwrap();
        assert_eq!(old.antialias, None);
        assert_eq!(old.antialias_resolved(), super::AntialiasDoc::Off);
        let new = ProjectConfigDoc::for_new_project();
        assert_eq!(new.antialias_resolved(), super::AntialiasDoc::Fxaa);
        let text = ron::ser::to_string(&new).unwrap();
        let back: ProjectConfigDoc = ron::from_str(&text).unwrap();
        assert_eq!(back.antialias, Some(super::AntialiasDoc::Fxaa), "the choice is written down: {text}");
    }

    /// **Texture filtering is 8x unless a project chose otherwise.** A file
    /// from before the setting and a new project both take the default and
    /// write nothing for it; a choice is written down and read back.
    #[test]
    fn texture_filtering_defaults_to_8x_and_a_choice_is_written_down() {
        let old: ProjectConfigDoc = ron::from_str("(retro: false)").unwrap();
        assert_eq!((old.anisotropy, old.anisotropy_resolved()), (None, super::DEFAULT_ANISOTROPY));
        assert_eq!(super::DEFAULT_ANISOTROPY, 8);
        let new = ProjectConfigDoc::for_new_project();
        assert_eq!(new.anisotropy_resolved(), 8);
        let text = ron::ser::to_string(&new).unwrap();
        assert!(!text.contains("anisotropy"), "a project that never chose wrote the setting: {text}");
        let chosen = ProjectConfigDoc { anisotropy: Some(2), ..Default::default() };
        let back: ProjectConfigDoc = ron::from_str(&ron::ser::to_string(&chosen).unwrap()).unwrap();
        assert_eq!(back.anisotropy_resolved(), 2, "the choice is written down");
    }

    /// A new project starts at `fast`; an existing one never does. Asserted
    /// together because the contrast is what matters; either one alone reads
    /// as fine.
    #[test]
    fn a_new_project_starts_fast_and_an_existing_one_does_not() {
        assert_eq!(
            ProjectConfigDoc::for_new_project().script_vec3,
            Some(super::ScriptVec3Doc::Fast),
            "a project with no scripts yet has nothing to be compatible with"
        );
        let mut existing = ProjectConfigDoc { script_vec3: None, ..Default::default() };
        existing.pin_script_vec3();
        assert_eq!(
            existing.script_vec3,
            Some(super::ScriptVec3Doc::Exact),
            "a project that predates the setting keeps today's vector"
        );
    }

    /// `pin_script_vec3` reports whether it changed anything, and is
    /// idempotent — a caller that persists on `true` must not rewrite the file
    /// on every open.
    #[test]
    fn pinning_is_idempotent_and_reports_honestly() {
        let mut cfg = ProjectConfigDoc { script_vec3: None, ..Default::default() };
        assert!(cfg.pin_script_vec3(), "the first pin changes it");
        assert!(!cfg.pin_script_vec3(), "the second must not");
        let mut chosen =
            ProjectConfigDoc { script_vec3: Some(super::ScriptVec3Doc::Fast), ..Default::default() };
        assert!(!chosen.pin_script_vec3(), "an explicit choice is never overwritten");
        assert_eq!(chosen.script_vec3, Some(super::ScriptVec3Doc::Fast));
    }

    /// Pinning a retro width changes the framing, not just the target: the
    /// scene composites into a fixed `retro_width × retro_height` target and is
    /// blitted, letterboxed, into the panel, so projecting at the panel's
    /// aspect would squash the picture horizontally.
    #[test]
    fn a_pinned_retro_width_decides_the_projection_not_the_window() {
        let pinned = ProjectConfigDoc {
            retro: true,
            retro_width: 320,
            retro_height: 180,
            ..Default::default()
        };
        // Whatever shape the window is, the camera frames the target.
        for panel in [4.0 / 3.0, 16.0 / 9.0, 21.0 / 9.0, 1.0] {
            let a = pinned.render_aspect(panel);
            assert!(
                (a - 320.0 / 180.0).abs() < 1e-6,
                "at a {panel} panel the camera projected at {a}, not the target's aspect"
            );
        }
        // Unpinned, the target is derived from the panel, so the panel's own
        // number is the answer — not a re-derivation of it through a rounded
        // pixel width.
        let derived = ProjectConfigDoc { retro: true, retro_height: 180, ..Default::default() };
        assert_eq!(derived.render_aspect(4.0 / 3.0), 4.0 / 3.0);
        // And with retro off it is the panel, pinned width or not — nothing is
        // being composited into a target of another shape.
        let off = ProjectConfigDoc {
            retro: false,
            retro_width: 320,
            retro_height: 180,
            ..Default::default()
        };
        assert_eq!(off.render_aspect(4.0 / 3.0), 4.0 / 3.0);
    }

    /// `steam: None` must not write a `steam` line at all — an existing
    /// `project.ron` from before this field existed has to round-trip
    /// byte-for-byte through load→save, and `Some` round-trips its `app_id`.
    #[test]
    fn steam_settings_round_trip_and_stay_absent_when_unset() {
        let none = ProjectConfigDoc::default();
        let text = ron::ser::to_string_pretty(&none, ron::ser::PrettyConfig::default()).unwrap();
        assert!(!text.contains("steam"), "an unset steam block must not appear in project.ron: {text}");

        let with_steam =
            ProjectConfigDoc { steam: Some(SteamProjectSettings { app_id: 480 }), ..Default::default() };
        let text = ron::ser::to_string_pretty(&with_steam, ron::ser::PrettyConfig::default()).unwrap();
        let back: ProjectConfigDoc = ron::from_str(&text).unwrap();
        assert_eq!(back.steam, Some(SteamProjectSettings { app_id: 480 }));
    }
    use super::*;

    /// A bare node with a name, for wiring tests — cloned off the demo scene so
    /// it stays valid as `NodeDoc` grows.
    fn plain(name: &str, id: u32, parent_id: Option<u32>) -> NodeDoc {
        let mut n = demo().nodes[0].clone();
        n.id = Some(id);
        n.parent_id = parent_id;
        n.parent = None;
        n.name = name.into();
        n.scripts.clear();
        n.ui = None;
        n.visible = true;
        n
    }

    /// A 2D camera survives a save/load, and a camera without one writes nothing
    /// — so adding this cannot churn every scene file in a project's diff.
    ///
    /// The live half is asserted absent on purpose: a scene records the *rule*,
    /// and a camera that came back mid-shake, or already halfway to a target it
    /// has not been given yet, would be recording a moment.
    #[test]
    fn a_2d_camera_round_trips_and_stays_out_of_scenes_without_one() {
        use floptle_core::camera2d::Camera2D;
        let mut world = floptle_core::World::new();

        let plain = world.spawn();
        world.insert(plain, floptle_core::Transform::default());
        world.insert(plain, floptle_core::Name("Plain".into()));
        world.insert(
            plain,
            floptle_core::Matter::Camera {
                fov_y: 1.0,
                active: true,
                target: String::new(),
                cull_mask: !0,
                target_w: 0,
                target_h: 0,
                target_hz: 0.0,
                ortho: true,
                ortho_height: 10.0,
                stack: Vec::new(),
                post_after: false,
                draws: Default::default(),
                near: 0.05,
                far: 300_000.0,
            },
        );

        let follower = world.spawn();
        world.insert(follower, floptle_core::Transform::default());
        world.insert(follower, floptle_core::Name("Follower".into()));
        world.insert(
            follower,
            floptle_core::Matter::Camera {
                fov_y: 1.0,
                active: false,
                target: String::new(),
                cull_mask: !0,
                target_w: 0,
                target_h: 0,
                target_hz: 0.0,
                ortho: true,
                ortho_height: 10.0,
                stack: Vec::new(),
                post_after: false,
                draws: Default::default(),
                near: 0.05,
                far: 300_000.0,
            },
        );
        let mut c = Camera2D {
            follow: "Player".into(),
            smoothing: 0.2,
            dead_zone: [1.5, 0.75],
            limits_on: true,
            limit_min: [0.0, -5.0],
            limit_max: [200.0, 40.0],
            // A saved setting like any other, and one it would be easy to add
            // to the component and forget to add to the doc.
            pixel_snap: 32.0,
            ..Default::default()
        };
        // Live state that must not be written.
        c.pos = floptle_core::math::DVec2::new(123.0, 456.0);
        c.started = true;
        c.shake(9.0, 9.0);
        world.insert(follower, c);

        let doc = to_doc("test", &world);
        let text = ron::ser::to_string_pretty(&doc, Default::default()).unwrap();
        assert_eq!(
            text.matches("camera_2d").count(),
            1,
            "only the camera that has one should write one:\n{text}"
        );
        assert!(!text.contains("123"), "the live follow position was saved:\n{text}");
        assert!(!text.contains("shake"), "a shake in progress was saved:\n{text}");

        let back: SceneDoc = ron::from_str(&text).unwrap();
        let mut world2 = floptle_core::World::new();
        spawn_into(&back, &mut world2);
        let got: Vec<Camera2D> =
            world2.query::<Camera2D>().map(|(_, c)| c.clone()).collect();
        assert_eq!(got.len(), 1);
        let g = &got[0];
        assert_eq!(g.follow, "Player");
        assert_eq!(g.smoothing, 0.2);
        assert_eq!(g.dead_zone, [1.5, 0.75]);
        assert!(g.limits_on);
        assert_eq!(g.limit_min, [0.0, -5.0]);
        assert_eq!(g.limit_max, [200.0, 40.0]);
        assert_eq!(g.pixel_snap, 32.0, "the pixel snap did not survive the file");
        assert!(!g.started, "a loaded camera has not started following yet");
        assert!(!g.shaking(), "a loaded camera is not mid-shake");
    }

    /// Sections, transitions and rect rooms survive the file; a camera that
    /// uses none of them writes none of their keys, so an old scene saved again
    /// does not change.
    #[test]
    fn sections_transitions_and_rect_rooms_round_trip() {
        use floptle_core::camera_rooms::{CameraRoom, TransitionRule, TransitionStyle};
        use floptle_core::camera2d::Camera2D;
        let plain = ron::ser::to_string(&Camera2DDoc::from(&Camera2D::default())).unwrap();
        for key in ["auto_zoom", "transition", "camera_room"] {
            assert!(!plain.contains(key), "a camera without sections wrote `{key}`: {plain}");
        }
        let c = Camera2D {
            auto_zoom: true,
            transition: TransitionStyle::Move,
            transition_seconds: 0.8,
            transition_color: [1.0, 1.0, 1.0, 1.0],
            transition_rules: vec![TransitionRule { a: "*".into(), b: "boss".into(), style: TransitionStyle::Cover, seconds: 1.5 }],
            ..Default::default()
        };
        let text = ron::ser::to_string(&Camera2DDoc::from(&c)).unwrap();
        let back = Camera2D::from(&ron::from_str::<Camera2DDoc>(&text).unwrap());
        assert!(back.auto_zoom);
        assert_eq!(back.transition, TransitionStyle::Move);
        assert_eq!(back.transition_seconds, 0.8);
        assert_eq!(back.transition_color, [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(back.transition_rules, c.transition_rules);
        // A style a newer build wrote is a glide here, not a failed load.
        let back = Camera2D::from(&ron::from_str::<Camera2DDoc>("(transition: \"spiral\")").unwrap());
        assert_eq!(back.transition, TransitionStyle::Glide);

        let mut world = floptle_core::World::new();
        let room = world.spawn();
        world.insert(room, floptle_core::Transform::default());
        world.insert(room, floptle_core::Name("Room".into()));
        world.insert(room, floptle_core::Matter::Empty);
        world.insert(room, CameraRoom { size: [20.0, 11.0], section: "caves".into() });
        let other = world.spawn();
        world.insert(other, floptle_core::Transform::default());
        world.insert(other, floptle_core::Name("Other".into()));
        world.insert(other, floptle_core::Matter::Empty);
        let text = ron::ser::to_string_pretty(&to_doc("test", &world), Default::default()).unwrap();
        assert_eq!(text.matches("camera_room").count(), 1, "only the room writes one:\n{text}");
        let back: SceneDoc = ron::from_str(&text).unwrap();
        let mut world2 = floptle_core::World::new();
        spawn_into(&back, &mut world2);
        let got: Vec<CameraRoom> = world2.query::<CameraRoom>().map(|(_, r)| r.clone()).collect();
        assert_eq!(got, vec![CameraRoom { size: [20.0, 11.0], section: "caves".into() }]);
    }

    /// A material's spritesheet survives a save/load, and a material that isn't a
    /// sheet writes no sheet keys at all — so adding this feature can't churn
    /// every existing material file in a project's diff.
    #[test]
    fn a_materials_spritesheet_round_trips_and_stays_out_of_plain_files() {
        let m = Material { sheet_cols: 4, sheet_rows: 2, cell: 5, ..Material::default() };
        let ron = ron::ser::to_string(&MaterialDoc::from_material(&m)).expect("serialize");
        assert!(ron.contains("sheet_cols:4") || ron.contains("sheet_cols: 4"), "{ron}");
        let back: MaterialDoc = ron::from_str(&ron).expect("deserialize");
        let back = back.to_material();
        assert_eq!((back.sheet_cols, back.sheet_rows, back.cell), (4, 2, 5));

        let plain = ron::ser::to_string(&MaterialDoc::from_material(&Material::default()))
            .expect("serialize");
        assert!(!plain.contains("sheet"), "a non-sheet material must not write sheet keys: {plain}");
        assert!(!plain.contains("cell"), "a non-sheet material must not write a cell: {plain}");
    }

    /// A pre-spritesheet material file still loads — the fields default to "not a
    /// sheet", which is the whole-texture behaviour those files were authored with.
    #[test]
    fn a_material_file_from_before_spritesheets_still_loads() {
        let doc: MaterialDoc =
            ron::from_str("(color:(1,1,1),texture:Some(\"t.png\"),unlit:true)").expect("load");
        let m = doc.to_material();
        assert_eq!((m.sheet_cols, m.sheet_rows, m.cell), (0, 0, 0));
        assert!(!m.is_sheet());
        assert_eq!(m.cell_uv(), [0.0, 0.0, 1.0, 1.0]);
    }

    /// The fog opt-out survives a save/load, and a material that never touched
    /// it writes nothing — so adding the flag cannot churn every existing
    /// material file in a project's diff.
    #[test]
    fn a_fog_opt_out_round_trips_and_stays_out_of_every_other_file() {
        let m = Material { fog: false, ..Material::default() };
        let ron = ron::ser::to_string(&MaterialDoc::from_material(&m)).expect("serialize");
        let back: MaterialDoc = ron::from_str(&ron).expect("deserialize");
        assert!(!back.to_material().fog, "the opt-out did not survive the round trip: {ron}");

        let plain =
            ron::ser::to_string(&MaterialDoc::from_material(&Material::default())).expect("ser");
        assert!(!plain.contains("fog"), "a fogged material must write no fog key: {plain}");
    }

    /// A material file written before the flag existed loads as fogged, which
    /// is what those files were authored against. Defaulting a bool the other
    /// way would silently lift the fog off every surface in every old project.
    #[test]
    fn a_material_file_from_before_the_fog_flag_still_fogs() {
        let doc: MaterialDoc = ron::from_str("(color:(1,1,1),unlit:true)").expect("load");
        assert!(doc.to_material().fog);
    }

    /// The project's era artefacts survive a save/load, default to off, and
    /// write nothing while they are off — an existing `project.ron` must load
    /// to exactly the look it already has.
    #[test]
    fn the_projects_era_artefacts_default_to_off_and_write_nothing() {
        let off = ProjectConfigDoc::ps1();
        assert_eq!(off.retro_artefacts(), floptle_core::Retro::default());
        let ron = ron::ser::to_string(&off).expect("serialize");
        assert!(!ron.contains("retro_jitter"), "an untouched project wrote a jitter: {ron}");
        assert!(!ron.contains("retro_vertex_lit"), "…or a lighting switch: {ron}");

        let on = ProjectConfigDoc { retro_jitter: 160.0, retro_vertex_lit: true, ..off };
        let back: ProjectConfigDoc =
            ron::from_str(&ron::ser::to_string(&on).expect("ser")).expect("load");
        let r = back.retro_artefacts();
        assert_eq!(r.jitter, 160.0);
        assert!(r.vertex_lit && !r.affine_uv);
        assert!(!r.exempt, "the project itself has nothing to be exempt from");
    }

    /// The named jitter strengths are measured against the project's own pixel
    /// resolution, so the same preset means the same look at any resolution —
    /// which is the whole reason they are derived rather than fixed numbers.
    /// They must also be ordered coarsest-last, because that is the order they
    /// are offered in.
    #[test]
    fn the_jitter_presets_follow_the_projects_own_resolution() {
        let p240 = ProjectConfigDoc { retro_height: 240, ..ProjectConfigDoc::ps1() };
        let p480 = ProjectConfigDoc { retro_height: 480, ..ProjectConfigDoc::ps1() };
        assert_eq!(p240.retro_jitter_pixels(), 120.0, "240 rows is 120 steps across NDC's span of 2");
        assert_eq!(p480.retro_jitter_pixels(), 240.0, "a taller target needs a finer grid");

        let steps: Vec<f32> = p240.retro_jitter_presets().iter().map(|(_, s, _)| *s).collect();
        assert_eq!(steps, vec![0.0, 120.0, 60.0, 30.0]);
        assert!(
            steps[1..].windows(2).all(|w| w[0] > w[1]),
            "presets must run finest to coarsest — fewer steps is a BIGGER cell, and a list \
             that climbed would read as getting subtler while getting harsher"
        );
        // Nothing finer than pixel-exact is offered: a grid finer than the
        // pixels it is drawn on snaps vertices to positions no frame can show.
        assert_eq!(steps[1], p240.retro_jitter_pixels());
    }

    /// the whole point of a stable link. Inserting a node ahead of
    /// a subtree must not re-point it — which is exactly what positional
    /// indices did, silently, moving a match HUD onto a line of help text in
    /// another panel and hiding it for two play sessions.
    #[test]
    fn inserting_a_node_cannot_re_parent_an_existing_subtree() {
        // "Match" (id 1) with a child "Timer" (id 2) that names it by ID.
        let mut nodes = vec![plain("Match", 1, None), plain("Timer", 2, Some(1))];
        // The legacy positional link agrees, for now.
        nodes[1].parent = Some(0);

        let by_id = node_id_positions(&nodes);
        assert_eq!(resolve_parent(&nodes[1], &by_id), Some(0), "Timer starts under Match");

        // Someone inserts two nodes ahead of the block — a script generating a
        // UI layer, a hand edit, anything. Every positional index now names a
        // different node; the stale ones are left exactly as they were.
        nodes.insert(0, plain("Legend", 90, None));
        nodes.insert(0, plain("Legend2", 91, None));
        let by_id = node_id_positions(&nodes);

        let timer = nodes.iter().find(|n| n.name == "Timer").unwrap();
        let resolved = resolve_parent(timer, &by_id).map(|i| nodes[i].name.clone());
        assert_eq!(resolved.as_deref(), Some("Match"), "the ID link survived the insertion");
        // And the stale positional link is what would have been followed before:
        // it now names something else entirely.
        assert_eq!(timer.parent, Some(0));
        assert_eq!(nodes[0].name, "Legend2", "index 0 is a DIFFERENT node now — the bug");
    }

    #[test]
    fn a_scene_round_trips_its_parent_ids() {
        let mut doc = demo();
        doc.nodes = vec![plain("Root", 1, None), plain("Child", 2, Some(1))];
        let text = to_ron(&doc).expect("serializes");
        assert!(text.contains("parent_id"), "the stable link is written:\n{text}");
        let back: SceneDoc = ron::from_str(&text).expect("re-parses");
        let by_id = node_id_positions(&back.nodes);
        assert_eq!(resolve_parent(&back.nodes[1], &by_id), Some(0));
    }

    /// A sprite's mask names the other node by id, survives save and load,
    /// and comes back pointing at the same node.
    #[test]
    fn a_sprite_mask_round_trips_through_the_scene_file() {
        let mut world = World::default();
        let mut doc = demo();
        let mut hero = plain("Hero", 1, None);
        hero.mask = Some(MaskDoc { by: 2, cut: true });
        doc.nodes = vec![hero, plain("Hole", 2, None)];
        let ents = spawn_nodes(&doc.nodes, &mut world);
        assert_eq!(
            world.get::<floptle_core::SpriteMask>(ents[0]).copied(),
            Some(floptle_core::SpriteMask { by: ents[1], cut: true })
        );
        let saved = to_doc("s", &world);
        let text = to_ron(&saved).expect("serializes");
        assert!(text.contains("mask"), "the mask is written:\n{text}");
        let back: SceneDoc = ron::from_str(&text).expect("re-parses");
        let mut w2 = World::default();
        let ents2 = spawn_nodes(&back.nodes, &mut w2);
        let hero2 = ents2.iter().copied().find(|e| w2.get::<Name>(*e).is_some_and(|n| n.0 == "Hero")).unwrap();
        let m = w2.get::<floptle_core::SpriteMask>(hero2).copied().expect("the mask came back");
        assert_eq!(w2.get::<Name>(m.by).map(|n| n.0.as_str()), Some("Hole"));
        assert!(m.cut);
    }

    /// A file with no ids at all — every scene written before this existed —
    /// must load exactly as it always did.
    #[test]
    fn a_legacy_scene_still_links_by_index() {
        let mut nodes = vec![plain("Root", 1, None), plain("Child", 2, None)];
        for n in &mut nodes {
            n.id = None;
        }
        nodes[1].parent = Some(0);
        let by_id = node_id_positions(&nodes);
        assert!(by_id.is_empty());
        assert_eq!(resolve_parent(&nodes[1], &by_id), Some(0), "the index still governs");
    }

    #[test]
    fn broken_wiring_is_reported_by_name() {
        // A parent_id nothing carries.
        let mut nodes = vec![plain("Root", 1, None), plain("Orphan", 2, Some(404))];
        let out = validate_parents(&nodes);
        assert!(out.iter().any(|l| l.contains("Orphan") && l.contains("404")), "{out:?}");

        // An out-of-range positional index, on a legacy node.
        nodes[1].parent_id = None;
        nodes[1].parent = Some(99);
        let out = validate_parents(&nodes);
        assert!(out.iter().any(|l| l.contains("Orphan") && l.contains("99")), "{out:?}");

        // A cycle.
        let cyc = vec![plain("A", 1, Some(2)), plain("B", 2, Some(1))];
        let out = validate_parents(&cyc);
        assert!(out.iter().any(|l| l.contains("CYCLE")), "{out:?}");

        // Two nodes claiming one id.
        let dup = vec![plain("A", 7, None), plain("B", 7, None)];
        let out = validate_parents(&dup);
        assert!(out.iter().any(|l| l.contains("both claim node id 7")), "{out:?}");

        // A healthy scene says nothing.
        assert!(validate_parents(&[plain("Root", 1, None), plain("Kid", 2, Some(1))]).is_empty());
    }

    /// The lint for the shape that made this invisible rather than obviously
    /// wrong: a UI element under a permanently invisible ancestor is never
    /// drawn, in any mode, and nothing anywhere says why.
    #[test]
    fn a_ui_element_under_an_invisible_parent_is_reported() {
        let mut panel = plain("Hidden Panel", 1, None);
        panel.visible = false;
        panel.ui = Some(floptle_ui::ElementSpec::default());
        let mut label = plain("Score", 2, Some(1));
        label.ui = Some(floptle_ui::ElementSpec::default());
        let nodes = vec![panel, label];
        let out = validate_ui_visibility(&nodes, |_| false);
        assert!(
            out.iter().any(|l| l.contains("Score") && l.contains("Hidden Panel")),
            "names both the element and what is hiding it: {out:?}"
        );

        // Visible parent: silent.
        let mut ok_parent = plain("Panel", 1, None);
        ok_parent.ui = Some(floptle_ui::ElementSpec::default());
        let mut kid = plain("Score", 2, Some(1));
        kid.ui = Some(floptle_ui::ElementSpec::default());
        assert!(validate_ui_visibility(&[ok_parent, kid], |_| false).is_empty());
    }

    /// A panel a script shows is hidden on purpose. A pause menu with a dozen
    /// children used to print a dozen warnings on every open, and a real one
    /// was lost among them. Named in a script (or under something that is, or
    /// carrying a script itself): silent. Named nowhere: one line for the
    /// panel, however many children it hides.
    #[test]
    fn a_hidden_panel_a_script_shows_is_not_reported_and_one_nobody_names_is_reported_once() {
        let scene = || {
            let mut root = plain("Menus", 1, None);
            root.ui = Some(floptle_ui::ElementSpec::default());
            let mut pause = plain("Pause Panel", 2, Some(1));
            pause.visible = false;
            pause.ui = Some(floptle_ui::ElementSpec::default());
            let mut nodes = vec![root, pause];
            for (i, name) in ["Resume", "Options", "Quit"].iter().enumerate() {
                let mut b = plain(name, 10 + i as u32, Some(2));
                b.ui = Some(floptle_ui::ElementSpec::default());
                nodes.push(b);
            }
            nodes
        };
        let nodes = scene();
        let out = validate_ui_visibility(&nodes, |_| false);
        assert_eq!(out.len(), 1, "one line per hidden parent: {out:?}");
        assert!(out[0].contains("3 UI elements") && out[0].contains("Pause Panel"), "{out:?}");

        assert!(validate_ui_visibility(&nodes, |n| n == "Pause Panel").is_empty(), "a script finds it");
        assert!(validate_ui_visibility(&nodes, |n| n == "Menus").is_empty(), "a script finds its ancestor");
        assert_eq!(validate_ui_visibility(&nodes, |n| n == "Resume").len(), 1, "a child's name does not show the panel");

        let mut scripted = scene();
        scripted[1].scripts.push(ron::from_str::<ScriptDoc>("(kind: \"pause\")").unwrap());
        assert!(validate_ui_visibility(&scripted, |_| false).is_empty(), "a script on the panel itself");
    }

    fn demo() -> SceneDoc {
        SceneDoc {
            name: "demo".into(),
            lighting: LightDoc {
                intensity: 2.5,
                // exercise the shadow-knob round-trips
                shadow_softness: 0.8,
                shadow_tint: [0.3, 0.1, 0.4],
                shadow_quantize: 3,
                shadow_dither: true,
                ..LightDoc::default()
            },
            nodes: vec![
                NodeDoc {
                    spring_bones: None,
                    cloud_layer: None,
                    camera_2d: None,
                    camera_room: None,
                    stream_region: None,
                    joint: None,
                    sort_mode: None,
                    parallax: None,
                    id: None,
                    parent_id: None,
                    name: "cube".into(),
                    transform: TransformDoc { translation: [1.0, 2.0, 3.0], ..Default::default() },
                    matter: MatterDoc::Primitive { shape: ShapeDoc::Cube, color: [0.9, 0.4, 0.3] },
                    object_materials: Default::default(),
                    tint: None,
                    tint_rim: None,
                    tint_ambient: None,
                    scripts: vec![ScriptDoc {
                        kind: "pulsate".into(),
                        enabled: true,
                        params: vec![("speed".into(), 2.0)],
                        refs: vec![("target".into(), "blob".into())], // exercise the round-trip
                        strs: vec![("scene".into(), "arena".into())], // exercise the round-trip
                        pinned_bools: Some(vec!["armed".into()]), // …and which pins are switches
                    }],
                    material: Some(MaterialDoc {
                        color: [0.8, 0.3, 0.2],
                        emissive: [0.4, 0.0, 0.6],
                        emissive_strength: 1.2,
                        unlit: false,
                        ..Default::default()
                    }),
                    rigidbody: Some(RigidBodyDoc {
                        capsule: true,
                        boxed: false,
                        // A capsule that was a polygon once keeps its outline.
                        polygon: false,
                        outline: vec![[-0.5, -0.5], [0.5, -0.5], [0.0, 0.5]],
                        rotates: true,
                        mode: BodyModeDoc::Kinematic, // exercise the mode round-trip
                        radius: 0.6,
                        height: 2.4,
                        half_extents: [0.5, 0.5, 0.5],
                        restitution: 0.2,
                        friction: 0.5,
                        slope_limit: 42.0, // exercise the slope-limit round-trip
                        ground_snap: false, // exercise the ground-snap round-trip
                        gravity: false,    // exercise the gravity-flag round-trip
                        lock_pos: [false, false, true],
                        lock_rot: [true, false, true],
                        two_d: true,
                        align_up: true, // exercise the align-to-gravity round-trip
                        mass: 3.5,      // exercise the assembly-field round-trips
                        assembly: true,
                        pushbox_only: true, // exercise the rollback-profile round-trip
                        mesh: false,
                    }),
                    celestial: Some(CelestialBodyDoc {
                        mu: 25000.0,
                        body_radius: 60.0,
                        soi: 0.0,
                        parent: "Sun".into(),
                        a: 220.0,
                        e: 0.1,
                        i: 0.15,
                        lan: 0.3,
                        arg_pe: 1.2,
                        m0: 0.8,
                        atmo_color: [0.4, 0.55, 0.8], // exercise the atmosphere round-trip
                        atmo_height: 42.0,
                        atmo_density: 0.7,
                        clouds: 0.35,
                        cloud_color: [0.5, 0.5, 0.55], // …and the cloud look's
                        cloud_darkness: 0.6,
                        cloud_height: 0.5,
                        aureole_size: 1.5,
                        aureole: 0.5,
                        luminosity: 12.0, // exercise the star round-trip
                        star_color: [1.0, 0.9, 0.8],
                        occluder_radius: 48.0, // exercise the occluder round-trip
                        reach: 6.5,            // …and a small body's reach
                    }),
                    mesh_collider: true, // exercise the mesh-collider round-trip
                    disabled: true,      // …and the disabled one
                    paint: None,
                    tex_paint: None,
                    // exercise the genspec round-trip (G2 on-demand terrain)
                    terrain_gen: Some("(seed:99,radius:42.0)".into()),
                    terrain_fine_paint: Some(4), // and how finely it paints
                    collidable: true,    // exercise the collidable round-trip
                    nav_exclude: false,
                    trigger: true,       // exercise the trigger round-trip
                    visible: false,      // exercise the visible round-trip
                    cast_shadow: false,  // exercise the cast-shadow opt-out round-trip
                    surface_friction: Some(0.1), // and an icy surface
                    anim_controller: Some("animation_controllers/Test".into()),
                    particles: Some(ParticleSystemDoc {
                        asset: "vfx/Test".into(),
                        play_on_start: false, // exercise the non-default round-trip
                    }),
                    parent: None,
                    attachment: None,
                    net: Some(ReplicatedDoc {
                        predicted: true, // exercise the non-default round-trip
                        rollback: false,
                        transform: true,
                        physics: true,
                        animator: false, // exercise the non-default round-trip
                        interp: false,
                        interp_delay: 12, // exercise the non-default round-trip
                        always_relevant: true, // exercise the non-default round-trip
                    }),
                    ui_layer: Some(floptle_ui::UiLayer { design_height: 1080.0, z: 2, enabled: true, space: floptle_ui::UiSpace::World, canvas_scale: 0.02, ..Default::default() }),
                    ui: Some(floptle_ui::ElementSpec {
                        place: floptle_ui::Place::Pin {
                            anchor: floptle_ui::Anchor::BottomRight,
                            offset: [-12.0, -12.0],
                        },
                        size: [floptle_ui::Size::Fixed(220.0), floptle_ui::Size::Fixed(40.0)],
                        shape: Some(floptle_ui::ShapeSpec {
                            fill: [0.1, 0.1, 0.1, 0.7],
                            radius: 8.0.into(),
                            ..Default::default()
                        }),
                        text: Some(floptle_ui::TextSpec {
                            text: "HP".into(),
                            valign: floptle_ui::Align::End, // exercise the round-trip
                            fit: true,
                            ..Default::default()
                        }),
                        // Exercise the slider/part/mask round-trips.
                        slider: Some(floptle_ui::SliderSpec {
                            min: 0.0,
                            max: 200.0,
                            value: 150.0,
                            dir: floptle_ui::Dir::Row,
                            flip: true,
                            interact: true,
                        }),
                        part: Some(floptle_ui::SliderPart::Fill),
                        mask: Some(floptle_ui::MaskSpec { targets: vec!["Minimap".into()] }),
                        ..Default::default()
                    }),
                    audio: Some(floptle_audio::AudioSource {
                        clip: "audio/hum.ogg".into(),
                        params: floptle_audio::PlayParams {
                            volume: 0.7,
                            max_distance: 35.0, // exercise the non-default round-trip
                            falloff: floptle_audio::Falloff::Linear,
                            track: "SFX".into(),
                            end: floptle_audio::EndBehavior::Loop,
                            ..Default::default()
                        },
                        play_on_start: false, // exercise the non-default round-trip
                    }),
                    layer: Some("Enemies".into()), // exercise the layer round-trip
                    tags: vec!["enemy".into(), "boss".into()],
                    sorting: None, // exercise the tags round-trip
                    lit_2d: Some("2d".into()), // exercise the 2D-lighting round-trips
                    light_layers: vec!["Terrain".into(), "Characters".into()],
                    shadow_2d: Some("on".into()),
                    mask: None,
                    light_inner: None,
                    light_falloff: None,
                    light_shadows: None,
                    light_sun: None,
                    light_shadow_strength: None,
                    light_height: None,
                    light_follow_sun: None,
                },
                NodeDoc {
                    spring_bones: None,
                    cloud_layer: None,
                    camera_2d: None,
                    camera_room: None,
                    stream_region: None,
                    joint: None,
                    sort_mode: None,
                    parallax: None,
                    id: None,
                    parent_id: None,
                    terrain_gen: None,
                    terrain_fine_paint: None,
                    name: "blob".into(),
                    transform: TransformDoc::default(),
                    matter: MatterDoc::Blob { scale: 1.3 },
                    object_materials: Default::default(),
                    tint: None,
                    tint_rim: None,
                    tint_ambient: None,
                    scripts: Vec::new(),
                    material: None,
                    rigidbody: None,
                    celestial: None,
                    mesh_collider: false,
                    disabled: false,
                    paint: None,
                    tex_paint: None,
                    collidable: false,
                    nav_exclude: false,
                    trigger: false,
                    visible: true,
                    cast_shadow: true,
                    surface_friction: None,
                    anim_controller: None,
                    particles: None,
                    parent: Some(0), // child of the cube — exercises parent round-trip
                    attachment: Some(AttachmentDoc {
                        bone: "Root".into(),
                        offset: TransformDoc::default(),
                    }), // exercise the bone-attachment round-trip
                    net: None,
                    ui_layer: None,
                    ui: None,
                    audio: None,
                    layer: None,
                    tags: Vec::new(),
                    sorting: None,
                    lit_2d: None,
                    light_layers: Vec::new(),
                    shadow_2d: None,
                    mask: None,
                    light_inner: None,
                    light_falloff: None,
                    light_shadows: None,
                    light_sun: None,
                    light_shadow_strength: None,
                    light_height: None,
                    light_follow_sun: None,
                },
                NodeDoc {
                    spring_bones: None,
                    cloud_layer: None,
                    camera_2d: None,
                    camera_room: None,
                    stream_region: None,
                    joint: None,
                    sort_mode: None,
                    parallax: None,
                    id: None,
                    parent_id: None,
                    terrain_gen: None,
                    terrain_fine_paint: None,
                    name: "lamp".into(),
                    transform: TransformDoc::default(),
                    matter: MatterDoc::PointLight { color: [0.1, 0.2, 0.9], intensity: 3.5, range: 7.5, shape: Default::default(), shadows: false, spot: None, fog: 1.0 },
                    object_materials: Default::default(),
                    tint: None,
                    tint_rim: None,
                    tint_ambient: None,
                    scripts: Vec::new(),
                    material: None,
                    rigidbody: None,
                    celestial: None,
                    mesh_collider: false,
                    disabled: false,
                    paint: None,
                    tex_paint: None,
                    collidable: false,
                    nav_exclude: false,
                    trigger: false,
                    visible: true,
                    cast_shadow: true,
                    surface_friction: None,
                    anim_controller: None,
                    particles: None,
                    parent: None,
                    attachment: None,
                    net: None,
                    ui_layer: None,
                    ui: None,
                    audio: None,
                    layer: None,
                    tags: Vec::new(),
                    sorting: None,
                    lit_2d: None,
                    light_layers: Vec::new(),
                    shadow_2d: None,
                    mask: None,
                    light_inner: None,
                    light_falloff: None,
                    light_shadows: None,
                    light_sun: None,
                    light_shadow_strength: None,
                    light_height: None,
                    light_follow_sun: None,
                },
                NodeDoc {
                    spring_bones: None,
                    cloud_layer: None,
                    camera_2d: None,
                    camera_room: None,
                    stream_region: None,
                    joint: None,
                    sort_mode: None,
                    parallax: None,
                    id: None,
                    parent_id: None,
                    terrain_gen: None,
                    terrain_fine_paint: None,
                    name: "eye".into(),
                    transform: TransformDoc::default(),
                    matter: MatterDoc::Camera { fov_y: 1.0, active: true, target: String::new(), cull_mask: u32::MAX, target_w: Matter::TARGET_W, target_h: Matter::TARGET_H, target_hz: 0.0, ortho: false, ortho_height: Matter::ORTHO_HEIGHT, stack: Vec::new(), post_after: false, draws: Default::default(), clear: None, near: 0.05, far: 300_000.0 },
                    object_materials: Default::default(),
                    tint: None,
                    tint_rim: None,
                    tint_ambient: None,
                    scripts: Vec::new(),
                    material: None,
                    rigidbody: None,
                    celestial: None,
                    mesh_collider: false,
                    disabled: false,
                    paint: None,
                    tex_paint: None,
                    collidable: false,
                    nav_exclude: false,
                    trigger: false,
                    visible: true,
                    cast_shadow: true,
                    surface_friction: None,
                    anim_controller: None,
                    particles: None,
                    parent: None,
                    attachment: None,
                    net: None,
                    ui_layer: None,
                    ui: None,
                    audio: None,
                    layer: None,
                    tags: Vec::new(),
                    sorting: None,
                    lit_2d: None,
                    light_layers: Vec::new(),
                    shadow_2d: None,
                    mask: None,
                    light_inner: None,
                    light_falloff: None,
                    light_shadows: None,
                    light_sun: None,
                    light_shadow_strength: None,
                    light_height: None,
                    light_follow_sun: None,
                },
            ],
        }
    }

    #[test]
    fn ron_round_trips() {
        let doc = demo();
        let text = to_ron(&doc).unwrap();
        let back = from_ron(&text).unwrap();
        assert_eq!(doc, back);
    }

    /// A light's shaping survives a save and a load, and — the half that is
    /// easier to get wrong — a light that has *not* been shaped writes nothing.
    /// A default that serializes is a diff in every 2D scene anybody opens.
    #[test]
    fn a_shaped_light_round_trips_and_an_unshaped_one_writes_nothing() {
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform::IDENTITY);
        world.insert(e, Matter::PointLight { color: [1.0, 0.86, 0.62], intensity: 3.0, range: 8.0, shape: Default::default(), shadows: false, spot_angle: floptle_core::OMNI_ANGLE, spot_softness: 0.25, fog: 1.0 });
        world.insert(
            e,
            floptle_core::Lighting2D {
                mode: floptle_core::Lit2D::Yes,
                inner: 6.4,
                falloff: 3.5,
                shadows: false,
                shadow_strength: 0.4,
                height: 2.5,
                follow_sun: true,
                ..Default::default()
            },
        );
        let text = to_ron(&to_doc("lit", &world)).unwrap();
        assert!(text.contains("light_inner"), "the inner radius did not reach the file: {text}");
        let back = from_ron(&text).unwrap();
        let mut w2 = World::new();
        spawn_into(&back, &mut w2);
        let got = w2
            .query::<floptle_core::Lighting2D>()
            .map(|(_, l)| l.clone())
            .find(|l| l.mode == floptle_core::Lit2D::Yes)
            .expect("the light's 2D component");
        assert_eq!((got.inner, got.falloff, got.shadows), (6.4, 3.5, false));
        assert_eq!((got.shadow_strength, got.height), (0.4, 2.5));
        assert!(got.follow_sun, "following the sun did not survive the file");

        // …and the light nobody shaped.
        let mut plain = World::new();
        let p = plain.spawn();
        plain.insert(p, floptle_core::transform::Transform::IDENTITY);
        plain.insert(p, Matter::PointLight { color: [1.0; 3], intensity: 1.0, range: 10.0, shape: Default::default(), shadows: false, spot_angle: floptle_core::OMNI_ANGLE, spot_softness: 0.25, fog: 1.0 });
        plain.insert(p, floptle_core::Lighting2D { mode: floptle_core::Lit2D::Yes, ..Default::default() });
        let text = to_ron(&to_doc("plain", &plain)).unwrap();
        for key in ["light_inner", "light_falloff", "light_shadows", "light_shadow_strength", "light_height", "light_follow_sun"] {
            assert!(!text.contains(key), "an unshaped light wrote `{key}`: {text}");
        }
    }

    /// **A cloud layer survives a save and costs other scenes nothing (0589).**
    /// Every field rides the trip through the file and back onto a node; a
    /// block that names only what it changes fills the rest from the
    /// defaults; and a node without a layer writes no `cloud_layer` key.
    #[test]
    fn a_cloud_layer_round_trips_and_a_partial_block_takes_defaults() {
        let mut c = floptle_core::CloudLayer::sphere();
        c.body = "Earth".into();
        c.coverage = 0.7;
        c.wind = [3.0, 0.0, -2.0];
        c.offset = [1.0e9, 2.5, -7.0];
        c.coverage_channel = 2;
        c.coverage_remap = [0.2, 0.9];
        c.auto_advance = false;
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform::IDENTITY);
        world.insert(e, Matter::Empty);
        world.insert(e, c.clone());
        let text = to_ron(&to_doc("clouds", &world)).unwrap();
        let mut w2 = World::new();
        spawn_into(&from_ron(&text).unwrap(), &mut w2);
        let got: Vec<_> = w2.query::<floptle_core::CloudLayer>().map(|(_, l)| l.clone()).collect();
        assert_eq!(got, vec![c], "{text}");

        let partial: CloudLayerDoc = ron::from_str("(coverage: 0.25)").unwrap();
        let want = floptle_core::CloudLayer { coverage: 0.25, ..Default::default() };
        assert_eq!(partial.to_component(), want);

        let mut plain = World::new();
        let p = plain.spawn();
        plain.insert(p, floptle_core::transform::Transform::IDENTITY);
        plain.insert(p, Matter::Empty);
        let text = to_ron(&to_doc("plain", &plain)).unwrap();
        assert!(text.contains("Empty"), "{text}");
        assert!(!text.contains("cloud_layer"), "{text}");
    }

    #[test]
    fn world_round_trips() {
        let doc = demo();
        let mut world = World::new();
        spawn_into(&doc, &mut world);
        // 4 matter nodes (cube, blob, lamp, eye) + an auto-spawned Skybox + an
        // auto-spawned PostProcess node + the mandatory Lighting node. no
        // auto gravity: gravity volumes are optional (deleting one sticks).
        assert_eq!(world.len(), 7);
        let snap = to_doc("demo", &world);
        // The 4 authored matter nodes plus the auto-added Skybox + PostProcess.
        assert_eq!(snap.nodes.len(), 6);
        assert!(
            snap.nodes.iter().any(|n| matches!(n.matter, MatterDoc::Skybox { .. })),
            "a default Skybox node should be present"
        );
        assert!(
            !snap.nodes.iter().any(|n| matches!(n.matter, MatterDoc::GravityVolume { .. })),
            "gravity must NOT be auto-injected (optional; deletion sticks)"
        );
        assert!(
            snap.nodes.iter().any(|n| matches!(n.matter, MatterDoc::PostProcess { .. })),
            "a default PostProcess node should be present"
        );
        // non-default directional intensity + shadow knobs survive
        assert_eq!(snap.lighting.intensity, 2.5);
        assert_eq!(snap.lighting.shadow_softness, 0.8);
        assert_eq!(snap.lighting.shadow_tint, [0.3, 0.1, 0.4]);
        assert_eq!(snap.lighting.shadow_quantize, 3);
        assert!(snap.lighting.shadow_dither);
        // the cube's authored translation survives the World round-trip
        let cube = snap.nodes.iter().find(|n| n.name == "cube").unwrap();
        assert_eq!(cube.transform.translation, [1.0, 2.0, 3.0]);
        assert!(matches!(cube.matter, MatterDoc::Primitive { shape: ShapeDoc::Cube, .. }));
        // the cube's rigidbody (shape + constraints) round-trips through the World
        let rb = cube.rigidbody.as_ref().expect("cube rigidbody lost");
        assert!(rb.capsule && rb.radius == 0.6 && rb.height == 2.4);
        assert!(!rb.polygon);
        assert_eq!(rb.outline, vec![[-0.5, -0.5], [0.5, -0.5], [0.0, 0.5]]);
        assert!(rb.rotates);
        assert_eq!(rb.lock_pos, [false, false, true]);
        assert_eq!(rb.lock_rot, [true, false, true]);
        assert!(rb.two_d, "the 2D switch has to survive a save and a load like every other field");
        assert!(rb.align_up, "align-to-gravity flag lost in the round-trip");
        let cb = cube.celestial.as_ref().expect("celestial body lost in round-trip");
        assert_eq!(cb.parent, "Sun");
        assert!(
            cb.mu == 25000.0 && cb.a == 220.0 && cb.e == 0.1 && cb.m0 == 0.8,
            "celestial elements lost in round-trip: {cb:?}"
        );
        assert!(cube.mesh_collider, "mesh_collider flag lost in round-trip");
        // A switched-off node has to come back switched off, or opening a scene turns
        // everything the author disabled back on — silently, and all at once.
        assert!(cube.disabled, "disabled flag lost in round-trip");
        assert!(cube.collidable, "collidable flag lost in round-trip");
        assert_eq!(cube.terrain_fine_paint, Some(4), "the fine-paint switch lost in round-trip");
        assert!(!cube.visible, "visible flag lost in round-trip");
        assert!(!cube.cast_shadow, "cast_shadow opt-out lost in round-trip");
        assert_eq!(cube.surface_friction, Some(0.1), "surface friction lost in round-trip");
        assert!(!rb.gravity, "rigidbody gravity flag lost in round-trip");
        // the point light's color/intensity/range round-trip
        let lamp = snap.nodes.iter().find(|n| n.name == "lamp").unwrap();
        assert_eq!(
            lamp.matter,
            MatterDoc::PointLight { color: [0.1, 0.2, 0.9], intensity: 3.5, range: 7.5, shape: Default::default(), shadows: false, spot: None, fog: 1.0 }
        );
        // the camera's fov/active round-trip
        let eye = snap.nodes.iter().find(|n| n.name == "eye").unwrap();
        assert_eq!(
            eye.matter,
            MatterDoc::Camera { fov_y: 1.0, active: true, target: String::new(), cull_mask: u32::MAX, target_w: Matter::TARGET_W, target_h: Matter::TARGET_H, target_hz: 0.0, ortho: false, ortho_height: Matter::ORTHO_HEIGHT, stack: Vec::new(), post_after: false, draws: Default::default(), clear: None, near: 0.05, far: 300_000.0 }
        );
    }

    /// A hand-written screen shader list loads, including the fields a person
    /// leaves out.
    ///
    /// The round trip below proves the code reads what it wrote; this proves it
    /// reads what somebody typed. Every field has a serde default, so a name
    /// that does not line up would not fail the load; it would yield an empty
    /// list and a scene that renders as before, with no message anywhere.
    #[test]
    fn a_hand_written_screen_shader_list_loads() {
        const SRC: &str = r#"(
    name: "post",
    nodes: [
        (
            name: "Post Processing",
            transform: (translation: (0, 0, 0), rotation: (0, 0, 0, 1), scale: (1, 1, 1)),
            matter: PostProcess(
                screen_shaders: [
                    (
                        shader: "shaders/examples/inkOutline.flsl",
                        params: {"thickness": (2, 0, 0, 0)},
                    ),
                    (
                        shader: "shaders/examples/crtScanlines.flsl",
                        enabled: false,
                    ),
                ],
            ),
        ),
    ],
)"#;
        let doc = from_ron(SRC).expect("a hand-written scene loads");
        let MatterDoc::PostProcess { screen_shaders, .. } = &doc.nodes[0].matter else {
            panic!("the node is a PostProcess");
        };
        assert_eq!(screen_shaders.len(), 2, "both passes survive: {screen_shaders:?}");
        // Omitted `enabled` means on — a pass written before the field existed
        // was running, and so is one somebody typed without it.
        assert!(screen_shaders[0].enabled, "an omitted `enabled` is on");
        assert_eq!(screen_shaders[0].params["thickness"], [2.0, 0.0, 0.0, 0.0]);
        assert!(!screen_shaders[1].enabled);
        assert!(screen_shaders[1].params.is_empty());
        // …and the order is the list's meaning, so it must not be a set.
        assert!(screen_shaders[0].shader.ends_with("inkOutline.flsl"));
    }

    /// **A Tint's additive lanes survive a save and a load**, and an old scene
    /// that only ever wrote a colour still means exactly what it meant.
    ///
    /// The compat half is the point: `tint` is a fixed-width 4-tuple that
    /// hundreds of authored scenes already spell, so the rim and the ambient
    /// arrived as their own fields. If they had widened `tint` instead, every
    /// one of those scenes would fail to parse — and this test is what says so.
    #[test]
    fn a_tints_additive_lanes_round_trip_and_old_scenes_still_load() {
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, Name("Fighter".into()));
        world.insert(e, Transform::IDENTITY);
        world.insert(e, Matter::Empty);
        // Every lane set to something that differs from both the default and
        // the other lanes, so a mix-up cannot pass.
        let authored = floptle_core::Tint {
            color: [0.92, 0.13, 0.15],
            alpha: 0.75,
            rim: [0.11, 0.42, 0.98],
            rim_strength: 1.3,
            ambient: 1.6,
            ..Default::default()
        };
        world.insert(e, authored);

        let ron = to_ron(&to_doc("fight", &world)).expect("serializes");
        assert!(ron.contains("tint_rim"), "the rim is written:\n{ron}");
        assert!(ron.contains("tint_ambient"), "the ambient is written:\n{ron}");

        let mut round = World::new();
        spawn_into(&from_ron(&ron).expect("parses"), &mut round);
        let got = round
            .query::<floptle_core::Tint>()
            .map(|(_, t)| *t)
            .next()
            .expect("the tint survives");
        assert_eq!(got, authored, "every lane round trips");

        // **The old spelling.** A scene written before any of this existed —
        // one `tint` 4-tuple and nothing else — still loads, and lands on the
        // lanes that leave the surface otherwise untouched.
        let old = ron
            .lines()
            .filter(|l| !l.contains("tint_rim") && !l.contains("tint_ambient"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut back = World::new();
        spawn_into(&from_ron(&old).expect("an old scene still parses"), &mut back);
        let got = back.query::<floptle_core::Tint>().map(|(_, t)| *t).next().expect("a tint");
        assert_eq!(got.color, [0.92, 0.13, 0.15], "its colour is what it always was");
        assert_eq!(got.alpha, 0.75);
        assert_eq!(got.rim_strength, 0.0, "and it asks for no rim");
        assert_eq!(got.ambient, 1.0, "and the room's own ambient");
    }

    /// A node that lifts only its ambient — the character case — still gets a
    /// Tint, and does not gain a `tint: Some((1, 1, 1, 1))` line saying nothing.
    #[test]
    fn an_ambient_only_tint_needs_no_colour_line() {
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, Name("Sae".into()));
        world.insert(e, Transform::IDENTITY);
        world.insert(e, Matter::Empty);
        world.insert(e, floptle_core::Tint { ambient: 1.6, ..Default::default() });

        let ron = to_ron(&to_doc("fight", &world)).expect("serializes");
        assert!(ron.contains("tint_ambient"), "the lift is written:\n{ron}");
        assert!(!ron.contains("tint: Some"), "and nothing else is:\n{ron}");

        let mut round = World::new();
        spawn_into(&from_ron(&ron).expect("parses"), &mut round);
        let got = round
            .query::<floptle_core::Tint>()
            .map(|(_, t)| *t)
            .next()
            .expect("an ambient-only Tint is still a Tint");
        assert_eq!(got.ambient, 1.6);
        assert_eq!(got.color, [1.0, 1.0, 1.0], "its colour lane is the identity");
    }

    /// A light probe volume survives World → RON → World, and a hand-written one
    /// with nothing but a size loads as a usable volume rather than as a black
    /// box of zeroes. The second half is the one that matters: a `spacing` of 0
    /// or a `quality` of 0 is not a smaller bake, it is a divide by zero.
    #[test]
    fn light_probe_volumes_round_trip_and_default_sanely() {
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, Name("GI".into()));
        world.insert(e, Transform::IDENTITY);
        let authored = Matter::LightProbes {
            half_extents: [20.0, 6.0, 12.0],
            spacing: 1.5,
            enabled: false,
            intensity: 1.4,
            bounces: 3,
            quality: 32,
            leak: 0.5,
            normal_bias: 0.25,
            exclude_layers: vec!["Characters".into(), "FX".into()],
        };
        world.insert(e, authored.clone());
        let ron = to_ron(&to_doc("gi", &world)).expect("serializes");
        let mut round = World::new();
        spawn_into(&from_ron(&ron).expect("parses"), &mut round);
        let got = round
            .query::<Matter>()
            .find(|(_, m)| matches!(m, Matter::LightProbes { .. }))
            .map(|(_, m)| m.clone())
            .expect("the volume survives");
        assert_eq!(got, authored, "every knob round trips");

        // The bake is a build artefact, not scene text: nothing that looks like
        // probe data may appear in the `.ron`.
        assert!(!ron.contains("probes:"), "the bake stays out of the scene file");

        const BARE: &str = r#"(
    name: "gi",
    nodes: [
        (
            name: "GI",
            transform: (translation: (0, 2, 0), rotation: (0, 0, 0, 1), scale: (1, 1, 1)),
            matter: LightProbes(half_extents: (30, 5, 30)),
        ),
    ],
)"#;
        let doc = from_ron(BARE).expect("a hand-written volume loads");
        let MatterDoc::LightProbes { spacing, quality, bounces, enabled, intensity, .. } =
            &doc.nodes[0].matter
        else {
            panic!("the node is a LightProbes");
        };
        assert!(*spacing > 0.0 && *quality >= 4 && *bounces >= 1, "usable, not zeroed");
        assert!(*enabled, "a volume you typed out is on");
        assert_eq!(*intensity, 1.0);
    }

    #[test]
    fn a_light_emitter_round_trips_and_an_old_light_stays_a_point() {
        use floptle_core::LightShape as LS;
        let mut world = World::new();
        for (name, shape) in [
            ("Window", LS::Rect { width: 2.5, height: 4.0, two_sided: false }),
            ("Panel", LS::Rect { width: 1.0, height: 1.0, two_sided: true }),
            ("Bulb", LS::Sphere { radius: 0.35 }),
            ("Downlight", LS::Disk { radius: 0.6, two_sided: false }),
            ("Strip", LS::Tube { length: 3.0, radius: 0.04 }),
            ("Bare", LS::Point),
        ] {
            let e = world.spawn();
            world.insert(e, Name(name.into()));
            world.insert(e, Transform::IDENTITY);
            world.insert(
                e,
                Matter::PointLight { color: [1.0; 3], intensity: 1.0, range: 10.0, shape, shadows: false, spot_angle: floptle_core::OMNI_ANGLE, spot_softness: 0.25, fog: 1.0 },
            );
        }
        let ron = to_ron(&to_doc("lights", &world)).expect("serializes");
        let mut round = World::new();
        spawn_into(&from_ron(&ron).expect("parses"), &mut round);
        let mut seen = 0;
        for (e, m) in round.query::<Matter>() {
            let Matter::PointLight { shape, .. } = m else { continue };
            let name = round.get::<Name>(e).map(|n| n.0.clone()).unwrap_or_default();
            seen += 1;
            match (name.as_str(), shape) {
                ("Window", LS::Rect { width, height, two_sided }) => {
                    assert_eq!((*width, *height, *two_sided), (2.5, 4.0, false));
                }
                ("Panel", LS::Rect { two_sided, .. }) => assert!(*two_sided),
                ("Bulb", LS::Sphere { radius }) => assert_eq!(*radius, 0.35),
                ("Downlight", LS::Disk { radius, .. }) => assert_eq!(*radius, 0.6),
                ("Strip", LS::Tube { length, radius }) => assert_eq!((*length, *radius), (3.0, 0.04)),
                ("Bare", LS::Point) => {}
                other => panic!("{other:?} came back as a different emitter"),
            }
        }
        assert_eq!(seen, 6, "every light survived");

        // A bare point writes nothing extra. Every light in every scene that
        // exists is one, and a release that rewrites all of them on first save
        // is a release that shows up as a diff nobody asked for.
        let just_a_point = to_ron(&{
            let mut w = World::new();
            let e = w.spawn();
            w.insert(e, Name("Bare".into()));
            w.insert(e, Transform::IDENTITY);
            w.insert(e, Matter::PointLight {
                color: [1.0; 3],
                intensity: 1.0,
                range: 10.0,
                shape: LS::Point,
                shadows: false, spot_angle: floptle_core::OMNI_ANGLE, spot_softness: 0.25,
                fog: 1.0,
            });
            to_doc("one", &w)
        })
        .expect("serializes");
        assert!(!just_a_point.contains("shape"), "a point light writes no emitter: {just_a_point}");
        // …and no shadow flag either, so a lamp placed before local shadows
        // existed round-trips byte-identically. Matched against `shadows: false`
        // rather than `shadows`, because the Lighting node in every scene writes
        // a `shadows: true` of its own and a bare substring test passes on that
        // whatever the lamp does.
        assert!(
            !just_a_point.contains("shadows: false"),
            "a lamp that casts nothing must write nothing: {just_a_point}"
        );

        // A hand-typed emitter with a zero dimension is a degenerate polygon
        // whose integral divides by zero. The scene file does not get to hand
        // that to the shader.
        const FLAT: &str = r#"(
    name: "lights",
    nodes: [
        (
            name: "Window",
            transform: (translation: (0, 2, 0), rotation: (0, 0, 0, 1), scale: (1, 1, 1)),
            matter: PointLight(shape: Rect(width: 0, height: 0)),
        ),
    ],
)"#;
        let doc = from_ron(FLAT).expect("a hand-written emitter loads");
        let MatterDoc::PointLight { shape, .. } = &doc.nodes[0].matter else {
            panic!("the node is a light");
        };
        let LS::Rect { width, height, .. } = shape.to_shape() else { panic!("still a rect") };
        assert!(width > 0.0 && height > 0.0, "a zero-size emitter is clamped, not passed on");
    }

    #[test]
    fn contact_shadow_settings_round_trip_and_default_off() {
        let authored = Light {
            contact_shadows: true,
            contact_length: 0.8,
            contact_steps: 24,
            contact_strength: 0.55,
            ..Light::default()
        };
        let doc = LightDoc::from(&authored);
        let ron = ron::ser::to_string(&doc).expect("serializes");
        let back: LightDoc = ron::from_str(&ron).expect("parses");
        assert_eq!(back.to_light(), authored, "every contact knob round trips");

        // A scene written before this existed must arrive with contact shadows
        // off. They cost a trace per lit fragment, and a release that silently
        // switches on a per-fragment cost in every existing project is a release
        // that reads as "the update made my game slower".
        let old: LightDoc = ron::from_str(
            "(direction: (0.4, 0.9, 0.45), color: (1, 1, 1), ambient: (0.1, 0.1, 0.1), intensity: 1)",
        )
        .expect("a pre-contact Lighting block still loads");
        assert!(!old.to_light().contact_shadows, "an old scene does not start paying");

        // …and the loader clamps, because a hand-typed 0-step trace divides by
        // its own step count.
        let wild: LightDoc = ron::from_str(
            "(direction: (0, 1, 0), color: (1, 1, 1), ambient: (0, 0, 0), intensity: 1, \
             contact_shadows: true, contact_steps: 0, contact_length: 900)",
        )
        .expect("parses");
        let l = wild.to_light();
        assert_eq!(l.contact_steps, 2, "a zero step count is clamped, not honoured");
        assert_eq!(l.contact_length, 20.0, "and a wild reach is fenced");
    }

    /// **The shadow step budget.** Round-trips when set, is left out of
    /// the file at its default (so every existing scene reads unchanged), and
    /// is fenced to 8..64 when typed by hand.
    /// The shadow-map switch round-trips, and is not written while off, so a
    /// scene saved before it existed and one that never turned it on read the
    /// same.
    /// Shafts from the shadow map round-trip, are not written while off (so
    /// a scene from before them, and one that never turned them on, read the
    /// same and keep marching), and a new scene's template turns them on.
    #[test]
    fn the_fog_shafts_map_switch_round_trips_and_is_omitted_when_off() {
        let on = LightDoc::from(&Light { fog_shafts_map: true, ..Light::default() });
        let ron = ron::to_string(&on).unwrap();
        assert!(ron.contains("fog_shafts_map:true"), "{ron}");
        let back: LightDoc = ron::from_str(&ron).unwrap();
        assert!(back.to_light().fog_shafts_map);
        let plain = ron::to_string(&LightDoc::from(&Light::default())).unwrap();
        assert!(!plain.contains("fog_shafts_map"), "the default is not written: {plain}");
        let old: LightDoc = ron::from_str("(direction: (0.0, 1.0, 0.0))").unwrap();
        assert!(!old.to_light().fog_shafts_map, "an old scene's shafts march as they did");
    }

    #[test]
    fn the_shadow_map_switch_round_trips_and_is_omitted_when_off() {
        let on = LightDoc::from(&Light { shadow_map: true, ..Light::default() });
        let ron = ron::to_string(&on).unwrap();
        assert!(ron.contains("shadow_map:true"), "{ron}");
        let back: LightDoc = ron::from_str(&ron).unwrap();
        assert!(back.to_light().shadow_map);
        let plain = ron::to_string(&LightDoc::from(&Light::default())).unwrap();
        assert!(!plain.contains("shadow_map"), "the default is not written: {plain}");
        let old: LightDoc = ron::from_str("(direction: (0, 1, 0), color: (1, 1, 1), ambient: (0, 0, 0), intensity: 1)").unwrap();
        assert!(!old.to_light().shadow_map, "an old scene marches as it always did");
    }

    /// A camera's clip planes are kept when set, not written at their
    /// defaults, read as the defaults in a scene from before them, and a
    /// pair that cannot make a projection (a far plane behind the near one)
    /// loads as one that can.
    #[test]
    fn a_camera_s_clip_planes_round_trip() {
        let doc = |near: f32, far: f32| -> String {
            let m = MatterDoc::from(&floptle_core::Matter::Camera {
                fov_y: 1.0, active: true, target: String::new(), cull_mask: !0, target_w: Matter::TARGET_W, target_h: Matter::TARGET_H,
                target_hz: 0.0, ortho: false, ortho_height: Matter::ORTHO_HEIGHT, stack: Vec::new(), post_after: false,
                draws: Default::default(), near, far,
            });
            ron::to_string(&m).unwrap()
        };
        let planes = |ron: &str| match ron::from_str::<MatterDoc>(ron).unwrap().to_matter() {
            floptle_core::Matter::Camera { near, far, .. } => (near, far),
            other => panic!("{other:?}"),
        };
        let set = doc(0.2, 1500.0);
        assert!(set.contains("near:0.2") && set.contains("far:1500.0"), "{set}");
        assert_eq!(planes(&set), (0.2, 1500.0));
        let plain = doc(Matter::CAMERA_NEAR, Matter::CAMERA_FAR);
        assert!(!plain.contains("near") && !plain.contains("far"), "the defaults are not written: {plain}");
        assert_eq!(planes("Camera(fov_y: 1.0)"), (Matter::CAMERA_NEAR, Matter::CAMERA_FAR), "a scene from before draws as it did");
        assert_eq!(planes("Camera(fov_y: 1.0, near: 10.0, far: 2.0)"), (10.0, 11.0), "a far plane behind the near one");
    }

    /// The shadow map's size is kept when it is not the default, not written
    /// when it is, reads as 2048 in a scene from before it, and a size that
    /// is no power of two from 512 to 4096 loads as the nearest one up.
    #[test]
    fn the_shadow_map_size_round_trips_and_snaps_to_a_power_of_two() {
        let big = LightDoc::from(&Light { shadow_map_size: 4096, ..Light::default() });
        let ron = ron::to_string(&big).unwrap();
        assert!(ron.contains("shadow_map_size:4096"), "{ron}");
        assert_eq!(ron::from_str::<LightDoc>(&ron).unwrap().to_light().shadow_map_size, 4096);
        let plain = ron::to_string(&LightDoc::from(&Light::default())).unwrap();
        assert!(!plain.contains("shadow_map_size"), "the default is not written: {plain}");
        let old: LightDoc = ron::from_str("(direction: (0, 1, 0))").unwrap();
        assert_eq!(old.to_light().shadow_map_size, 2048, "a scene from before keeps the map it had");
        for (asked, got) in [(100, 512), (1000, 1024), (3000, 4096), (90000, 4096)] {
            let doc: LightDoc = ron::from_str(&format!("(direction: (0, 1, 0), shadow_map_size: {asked})")).unwrap();
            assert_eq!(doc.to_light().shadow_map_size, got, "asked {asked}");
        }
    }

    /// The near cascade and the map's two bias knobs: kept when set, not
    /// written at their defaults (so a scene nobody touched writes no new
    /// keys), read as those defaults from a scene saved before them, and
    /// fenced to what the renderer can use.
    #[test]
    fn the_shadow_near_cascade_and_bias_knobs_round_trip() {
        let set = Light {
            shadow_near_distance: 24.0,
            shadow_near_always: true,
            shadow_normal_offset: 0.75,
            shadow_depth_bias: 3.5,
            ..Light::default()
        };
        let ron = ron::to_string(&LightDoc::from(&set)).unwrap();
        for key in ["shadow_near_distance:24.0", "shadow_near_always:true", "shadow_normal_offset:0.75", "shadow_depth_bias:3.5"] {
            assert!(ron.contains(key), "{key} missing from {ron}");
        }
        let back = ron::from_str::<LightDoc>(&ron).unwrap().to_light();
        assert_eq!(
            (back.shadow_near_distance, back.shadow_near_always, back.shadow_normal_offset, back.shadow_depth_bias),
            (24.0, true, 0.75, 3.5)
        );
        let plain = ron::to_string(&LightDoc::from(&Light::default())).unwrap();
        for key in ["shadow_near", "shadow_normal_offset", "shadow_depth_bias"] {
            assert!(!plain.contains(key), "the default {key} is written: {plain}");
        }
        let old = ron::from_str::<LightDoc>("(direction: (0, 1, 0), shadow_map: true, shadow_distance: 364)").unwrap().to_light();
        let d = Light::default();
        assert_eq!(
            (old.shadow_near_distance, old.shadow_near_always, old.shadow_normal_offset, old.shadow_depth_bias),
            (d.shadow_near_distance, false, 1.5, 2.0),
            "a scene from before reads the defaults"
        );
        let wild = ron::from_str::<LightDoc>("(direction: (0, 1, 0), shadow_near_distance: -5, shadow_normal_offset: 99, shadow_depth_bias: -1)")
            .unwrap()
            .to_light();
        assert_eq!((wild.shadow_near_distance, wild.shadow_normal_offset, wild.shadow_depth_bias), (0.0, 16.0, 0.0));
    }

    /// The sun step: kept when set, not written at its default (0, which
    /// follows the sun every frame), read as the default from a scene
    /// saved before it, and fenced to 0..5 degrees.
    #[test]
    fn the_shadow_sun_step_round_trips_and_is_fenced() {
        let set = ron::to_string(&LightDoc::from(&Light { shadow_sun_step: 0.25, ..Light::default() })).unwrap();
        assert!(set.contains("shadow_sun_step:0.25"), "{set}");
        assert_eq!(ron::from_str::<LightDoc>(&set).unwrap().to_light().shadow_sun_step, 0.25);
        let plain = ron::to_string(&LightDoc::from(&Light::default())).unwrap();
        assert!(!plain.contains("shadow_sun_step"), "the default is written: {plain}");
        let old = ron::from_str::<LightDoc>("(direction: (0, 1, 0))").unwrap().to_light();
        assert_eq!(old.shadow_sun_step, Light::SHADOW_SUN_STEP);
        for (asked, got) in [("-1", 0.0), ("40", 5.0), ("1.5", 1.5)] {
            let l = ron::from_str::<LightDoc>(&format!("(direction: (0, 1, 0), shadow_sun_step: {asked})")).unwrap().to_light();
            assert_eq!(l.shadow_sun_step, got, "asked {asked}");
        }
    }

    #[test]
    fn the_shadow_step_budget_round_trips_is_omitted_at_default_and_is_fenced() {
        let authored = Light { shadow_steps: 20, ..Light::default() };
        let ron = ron::ser::to_string(&LightDoc::from(&authored)).expect("serializes");
        assert!(ron.contains("shadow_steps:20"), "{ron}");
        let back: LightDoc = ron::from_str(&ron).expect("parses");
        assert_eq!(back.to_light().shadow_steps, 20);
        let plain = ron::ser::to_string(&LightDoc::from(&Light::default())).expect("serializes");
        assert!(!plain.contains("shadow_steps"), "the default is not written: {plain}");
        let old: LightDoc = ron::from_str("(direction: (0, 1, 0), color: (1, 1, 1), ambient: (0, 0, 0), intensity: 1)").expect("parses");
        assert_eq!(old.to_light().shadow_steps, 64, "an old scene marches as it always did");
        for (typed, want) in [(0, 8), (500, 64)] {
            let wild: LightDoc = ron::from_str(&format!(
                "(direction: (0, 1, 0), color: (1, 1, 1), ambient: (0, 0, 0), intensity: 1, shadow_steps: {typed})"
            ))
            .expect("parses");
            assert_eq!(wild.to_light().shadow_steps, want);
        }
    }

    /// A body's ground snap round-trips, and a scene that names none keeps it
    /// on: every capsule written before the switch was snapped, and an old
    /// project must walk down its stairs exactly as it did.
    #[test]
    fn ground_snap_round_trips_and_an_old_body_keeps_its_snap() {
        let off = floptle_core::RigidBody { ground_snap: false, ..Default::default() };
        let ron = ron::ser::to_string(&RigidBodyDoc::from_rigidbody(&off)).expect("serializes");
        let back: RigidBodyDoc = ron::from_str(&ron).expect("parses");
        assert!(!back.to_rigidbody().ground_snap, "switched off stays off: {ron}");

        let old: RigidBodyDoc =
            ron::from_str("(capsule: true, radius: 0.4, height: 1.8)").expect("an old body loads");
        assert!(old.to_rigidbody().ground_snap, "an old body keeps the snap it always had");
        let plain = RigidBodyDoc::from_rigidbody(&floptle_core::RigidBody::default());
        assert!(
            !ron::ser::to_string(&plain).expect("serializes").contains("ground_snap"),
            "the default is omitted"
        );
    }

    /// A body's slope limit round-trips, and a scene that names none gets 60°:
    /// the limit decides what counts as ground, so a different default would
    /// change where every existing character can stand.
    #[test]
    fn a_slope_limit_round_trips_and_an_old_body_keeps_the_old_angle() {
        let authored = floptle_core::RigidBody { slope_limit: 38.5, ..Default::default() };
        let doc = RigidBodyDoc::from_rigidbody(&authored);
        let ron = ron::ser::to_string(&doc).expect("serializes");
        let back: RigidBodyDoc = ron::from_str(&ron).expect("parses");
        assert_eq!(back.to_rigidbody().slope_limit, 38.5);

        let old: RigidBodyDoc =
            ron::from_str("(capsule: true, radius: 0.4, height: 1.8)").expect("an old body loads");
        assert_eq!(old.to_rigidbody().slope_limit, 60.0, "the angle it always had");

        // A default body does not write the field at all, so scenes do not all
        // grow a line the day this shipped.
        let plain = RigidBodyDoc::from_rigidbody(&floptle_core::RigidBody::default());
        assert!(
            !ron::ser::to_string(&plain).expect("serializes").contains("slope_limit"),
            "the default is omitted"
        );

        // Hand-typed nonsense is fenced: a limit past vertical has no cosine
        // that means anything.
        let wild: RigidBodyDoc = ron::from_str("(slope_limit: 400)").expect("parses");
        assert_eq!(wild.to_rigidbody().slope_limit, 90.0);
    }

    #[test]
    fn fog_strengths_round_trip_and_an_old_scene_keeps_its_look() {
        let authored = Light {
            fog: true,
            fog_volumetric: true,
            fog_sun: 0.35,
            fog_lamps: 2.0,
            fog_ambient: 0.0,
            fog_clamp: 1.5,
            fog_normalize: true,
            ..Light::default()
        };
        let ron = ron::ser::to_string(&LightDoc::from(&authored)).expect("serializes");
        let back: LightDoc = ron::from_str(&ron).expect("parses");
        assert_eq!(back.to_light(), authored, "every strength and the ceiling round trip");

        // A Lighting block written before the strengths existed keeps the look
        // it had: every strength 1 and no ceiling.
        let old: LightDoc = ron::from_str(
            "(direction: (0.4, 0.9, 0.45), color: (1, 1, 1), ambient: (0.1, 0.1, 0.1), \
             intensity: 1, fog: true, fog_volumetric: true)",
        )
        .expect("an old Lighting block still loads");
        let l = old.to_light();
        assert_eq!((l.fog_sun, l.fog_lamps, l.fog_ambient, l.fog_clamp), (1.0, 1.0, 1.0, 0.0));
        assert!(!l.fog_normalize, "an old scene keeps the colour as albedo");
        // …and at its defaults writes none of them, so scenes do not all grow
        // four lines the day this shipped.
        let plain = ron::ser::to_string(&LightDoc::from(&Light::default())).expect("serializes");
        for f in ["fog_sun", "fog_lamps", "fog_ambient", "fog_clamp", "fog_normalize"] {
            assert!(!plain.contains(f), "{f} is written at its default: {plain}");
        }
    }

    #[test]
    fn sky_cache_reach_round_trips_and_an_old_scene_leaves_it_off() {
        let authored = Light { sky_cache_reach: 24.0, ..Light::default() };
        let ron = ron::ser::to_string(&LightDoc::from(&authored)).expect("serializes");
        let back: LightDoc = ron::from_str(&ron).expect("parses");
        assert_eq!(back.to_light(), authored, "the reach round trips");

        // A Lighting block written before the cache was a setting leaves it off.
        let old: LightDoc = ron::from_str(
            "(direction: (0.4, 0.9, 0.45), color: (1, 1, 1), ambient: (0.1, 0.1, 0.1), intensity: 1)",
        )
        .expect("an old Lighting block still loads");
        assert_eq!(old.to_light().sky_cache_reach, 0.0);
        assert_eq!(old.to_light().sky_cache(), None);
        // …and off, it is not written, so scenes do not all grow a line.
        let plain = ron::ser::to_string(&LightDoc::from(&Light::default())).expect("serializes");
        assert!(!plain.contains("sky_cache_reach"), "written while off: {plain}");

        // Hand-typed nonsense is fenced: below 0 is off, past the ceiling is held there.
        let reach = |r: f32| {
            let doc = LightDoc { sky_cache_reach: r, ..LightDoc::from(&Light::default()) };
            doc.to_light().sky_cache_reach
        };
        assert_eq!(reach(-3.0), 0.0);
        assert_eq!(reach(f32::NAN), 0.0);
        assert_eq!(reach(1.0e6), Light::MAX_SKY_CACHE_REACH);
    }

    #[test]
    fn a_lamp_s_fog_share_round_trips_and_an_old_lamp_lights_the_air() {
        let lamp = |fog| Matter::PointLight {
            color: [1.0, 0.8, 0.6],
            intensity: 2.0,
            range: 9.0,
            shape: Default::default(),
            shadows: false,
            spot_angle: floptle_core::OMNI_ANGLE,
            spot_softness: 0.25,
            fog,
        };
        let doc = MatterDoc::from(&lamp(0.0));
        let ron = ron::ser::to_string(&doc).expect("serializes");
        assert_eq!(ron::from_str::<MatterDoc>(&ron).expect("parses").to_matter(), lamp(0.0), "a dark-air lamp stays one");
        let plain = ron::ser::to_string(&MatterDoc::from(&lamp(1.0))).expect("serializes");
        assert!(!plain.contains("fog"), "the default share is not written: {plain}");
        let old: MatterDoc = ron::from_str("PointLight(color: (1, 0.8, 0.6), intensity: 2, range: 9)").expect("an old lamp loads");
        assert_eq!(old.to_matter(), lamp(1.0), "a lamp from before the share lights the air as it did");
    }

    #[test]
    fn lit_fog_round_trips_and_an_old_scene_arrives_lit() {
        let authored = Light {
            fog: true,
            fog_volumetric: true,
            fog_light: 2.25,
            fog_anisotropy: -0.4,
            fog_steps: 40,
            fog_shafts: false,
            ..Light::default()
        };
        let doc = LightDoc::from(&authored);
        let ron = ron::ser::to_string(&doc).expect("serializes");
        let back: LightDoc = ron::from_str(&ron).expect("parses");
        assert_eq!(back.to_light(), authored, "every injection knob round trips");

        // A `Lighting` block written before light injection existed. The defaults
        // land it on LIT rather than on the flat colour: fog that
        // ignores the sun standing behind it is what made volumetric mode read as
        // a grey wash, and a scene saved before the fix wants the fix.
        let old: LightDoc = ron::from_str(
            "(direction: (0.4, 0.9, 0.45), color: (1, 1, 1), ambient: (0.1, 0.1, 0.1), \
             intensity: 1, fog: true, fog_volumetric: true, fog_density: 0.03)",
        )
        .expect("a pre-injection Lighting block still loads");
        let l = old.to_light();
        assert!(l.fog_light > 0.0, "an old volumetric scene arrives lit, not flat");
        assert!(l.fog_shafts, "and with its beams on");
        assert!(l.fog_anisotropy > 0.0, "scattering forward, which is what makes them read");
        assert_eq!(l.fog_density, 0.03, "without disturbing what the scene did say");

        // The march is bounded on both ends: 0 steps is a divide, and an
        // unbounded one is a hang no scene should be able to author.
        let wild: LightDoc =
            ron::from_str("(direction: (0, 1, 0), color: (1, 1, 1), ambient: (0, 0, 0), \
                           intensity: 1, fog_steps: 100000)")
                .expect("parses");
        assert_eq!(wild.to_light().fog_steps, 64, "a wild step count is clamped, not honoured");
    }

    #[test]
    fn post_process_settings_round_trip() {
        // An authored PostProcess node survives World → RON → World unchanged,
        // and the self-heal does not add a second one.
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, Name("Post Processing".into()));
        world.insert(e, Transform::IDENTITY);
        let authored = Matter::PostProcess {
            enabled: false,
            bloom: true,
            bloom_threshold: 0.15,
            bloom_intensity: 1.1,
            vignette: true,
            vignette_strength: 0.56,
            vignette_radius: 0.45,
            ao: AoMode::Sdf,
            ao_strength: 0.9,
            ao_radius: 1.25,
            posterize_bands: 6,
            posterize_dither: true,
            posterize_chroma: true,
            tonemap: 2,
            // The look chain, all non-default, so the round trip is proving the
            // new knobs survive it and not just that the old ones still do.
            exposure: -0.75,
            contrast: 1.4,
            saturation: 0.6,
            temperature: 0.3,
            tint: -0.2,
            lift: 0.05,
            grade_gamma: 0.85,
            gain: 1.2,
            aberration: 0.4,
            distortion: -0.15,
            sharpen: 0.7,
            denoise: 0.35,
            grain: 0.25,
            grain_size: 3.0,
            dof_focus: 12.5,
            dof_range: 2.5,
            dof_near_range: 0.8,
            dof_max_blur: 6.0,
            dof_blades: 6,
            dof_blade_rotation: 0.4,
            dof_highlight: 2.0,
            dof_quality: 32,
            motion_blur: 0.5,
            motion_samples: 20,
            dof_show_focus: true,
            dof_focus_node: "Hero".into(),
            // Two passes, one of them switched off and one with a knob override:
            // the order, the switch and the params all have to survive, and a
            // Vec of structs is exactly where a round trip quietly loses one.
            screen_shaders: vec![
                floptle_core::ScreenShader {
                    shader: "shaders/examples/inkOutline.flsl".into(),
                    enabled: true,
                    params: [("thickness".to_string(), [2.0, 0.0, 0.0, 0.0])]
                        .into_iter()
                        .collect(),
                    // A list a scene saved and a slot it re-pointed.
                    arrays: [("bodies".to_string(), vec![[1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0]])]
                        .into_iter()
                        .collect(),
                    textures: [("pattern".to_string(), "textures/caustic.png".to_string())]
                        .into_iter()
                        .collect(),
                },
                floptle_core::ScreenShader {
                    shader: "shaders/examples/crtScanlines.flsl".into(),
                    enabled: false,
                    params: Default::default(),
                    arrays: Default::default(),
                    textures: Default::default(),
                },
            ],
        };
        world.insert(e, authored.clone());

        let text = to_ron(&to_doc("post", &world)).unwrap();
        let mut world2 = World::new();
        spawn_into(&from_ron(&text).unwrap(), &mut world2);

        let posts: Vec<_> =
            world2.query::<Matter>().filter(|(_, m)| matches!(m, Matter::PostProcess { .. })).collect();
        assert_eq!(posts.len(), 1, "self-heal must not duplicate an authored PostProcess node");
        assert_eq!(*posts[0].1, authored);
    }

    /// **A Water Volume saved before it had an `underwater` switch keeps its
    /// look.** The field is absent from every older scene, so absent reads as
    /// on; a volume left on writes nothing, so an older engine still opens
    /// the file; and off comes back off.
    #[test]
    fn a_water_volume_keeps_its_underwater_look_unless_told_otherwise() {
        const OLD: &str = r#"(
    name: "sea",
    nodes: [
        (
            name: "Sea",
            transform: (translation: (0, 0, 0), rotation: (0, 0, 0, 1), scale: (1, 1, 1)),
            matter: WaterVolume(radius: 40, tint: (0.1, 0.2, 0.3), visibility: 12),
        ),
    ],
)"#;
        let look = |world: &World| {
            world
                .query::<Matter>()
                .find_map(|(_, m)| match m {
                    Matter::WaterVolume { underwater, .. } => Some(*underwater),
                    _ => None,
                })
                .expect("the sea")
        };
        let mut world = World::new();
        spawn_into(&from_ron(OLD).expect("an older scene loads"), &mut world);
        assert!(look(&world), "an older scene's water lost its underwater look");
        let text = to_ron(&to_doc("sea", &world)).unwrap();
        assert!(!text.contains("underwater"), "a default water volume wrote the new field:\n{text}");

        let sea = world.query::<Matter>().find(|(_, m)| matches!(m, Matter::WaterVolume { .. })).map(|(e, _)| e).unwrap();
        if let Some(Matter::WaterVolume { underwater, .. }) = world.get_mut::<Matter>(sea) {
            *underwater = false;
        }
        let text = to_ron(&to_doc("sea", &world)).unwrap();
        assert!(text.contains("underwater: false"), "{text}");
        let mut again = World::new();
        spawn_into(&from_ron(&text).unwrap(), &mut again);
        assert!(!look(&again), "a look switched off came back on");
    }

    /// **A scene saved before water had waves has a still sea, and stays the
    /// file it was.** No waves writes no key, so an older engine still opens
    /// it; waves a game adds come back as they were given, a wave's own
    /// defaults unwritten.
    #[test]
    fn a_water_volume_has_no_swell_until_given_one() {
        const OLD: &str = r#"(
    name: "sea",
    nodes: [
        (
            name: "Sea",
            transform: (translation: (0, 0, 0), rotation: (0, 0, 0, 1), scale: (1, 1, 1)),
            matter: WaterVolume(radius: 40),
        ),
    ],
)"#;
        let waves_of = |world: &World| {
            world
                .query::<Matter>()
                .find_map(|(_, m)| match m {
                    Matter::WaterVolume { waves, .. } => Some(waves.clone()),
                    _ => None,
                })
                .expect("the sea")
        };
        let mut world = World::new();
        spawn_into(&from_ron(OLD).expect("an older scene loads"), &mut world);
        assert!(waves_of(&world).is_empty(), "an older scene's sea grew waves");
        let text = to_ron(&to_doc("sea", &world)).unwrap();
        assert!(!text.contains("waves"), "a still sea wrote the new field:\n{text}");

        let given = vec![
            floptle_core::water::Wave { amplitude: 1.2, wavelength: 40.0, direction: [0.6, 0.8], steepness: 1.0, speed: None, phase: 0.0 },
            floptle_core::water::Wave { amplitude: 0.3, wavelength: 9.0, direction: [-1.0, 0.0], steepness: 0.5, speed: Some(3.5), phase: 1.25 },
        ];
        let sea = world.query::<Matter>().find(|(_, m)| matches!(m, Matter::WaterVolume { .. })).map(|(e, _)| e).unwrap();
        if let Some(Matter::WaterVolume { waves, .. }) = world.get_mut::<Matter>(sea) {
            waves.clone_from(&given);
        }
        let text = to_ron(&to_doc("sea", &world)).unwrap();
        assert!(text.contains("waves: ["), "{text}");
        assert_eq!(text.matches("steepness").count(), 1, "a wave's default steepness was written:\n{text}");
        assert_eq!(text.matches("phase").count(), 1, "{text}");
        let mut again = World::new();
        spawn_into(&from_ron(&text).unwrap(), &mut again);
        assert_eq!(waves_of(&again), given, "the waves did not come back as given");
    }

    #[test]
    fn skybox_shader_params_round_trip() {
        // A sky shader plus its Inspector knob overrides survive World → RON → World.
        // These `shader_params` are what make the built-in skies customizable templates.
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, Name("Skybox".into()));
        world.insert(e, Transform::IDENTITY);
        let mut params = std::collections::BTreeMap::new();
        params.insert("cover".into(), [0.85, 0.0, 0.0, 0.0]);
        params.insert("zenith".into(), [0.1, 0.2, 0.6, 1.0]);
        let authored = Matter::Skybox {
            color: [0.5, 0.5, 0.52],
            size: 500.0,
            texture: None,
            tint: [1.0, 1.0, 1.0],
            shader: Some("assets/shaders/examples/dayBreeze.flsl".into()),
            shader_params: params,
        };
        world.insert(e, authored.clone());

        let text = to_ron(&to_doc("sky", &world)).unwrap();
        let mut world2 = World::new();
        spawn_into(&from_ron(&text).unwrap(), &mut world2);

        let skies: Vec<_> =
            world2.query::<Matter>().filter(|(_, m)| matches!(m, Matter::Skybox { .. })).collect();
        assert_eq!(skies.len(), 1, "self-heal must not duplicate an authored Skybox");
        assert_eq!(*skies[0].1, authored, "sky shader + knob overrides lost in round-trip");
    }

    /// A scene doc for additive tests: two roots, one with a child.
    fn layer_doc(name: &str) -> SceneDoc {
        let mut d = demo();
        d.name = name.into();
        d.nodes = vec![plain("root", 1, None), plain("child", 2, Some(1)), plain("other", 3, None)];
        d
    }

    /// An additive load brings nodes and nothing else. A second sun, a second
    /// skybox or a second post-processing chain would leave the world's
    /// environment decided by query order — the failure reads as "the additive
    /// scene broke my lighting", which is nobody's first guess.
    #[test]
    fn an_additive_load_brings_no_second_environment() {
        let mut world = World::new();
        spawn_into(&layer_doc("base"), &mut world);
        let lights_before = world.query::<floptle_core::Light>().count();
        let skies_before =
            world.query::<Matter>().filter(|(_, m)| matches!(m, Matter::Skybox { .. })).count();
        let posts_before = world
            .query::<Matter>()
            .filter(|(_, m)| matches!(m, Matter::PostProcess { .. }))
            .count();
        assert_eq!((lights_before, skies_before, posts_before), (1, 1, 1), "base scene singletons");

        spawn_additive(&layer_doc("props"), &mut world, "props");

        assert_eq!(world.query::<floptle_core::Light>().count(), 1, "a second Lighting node");
        assert_eq!(
            world.query::<Matter>().filter(|(_, m)| matches!(m, Matter::Skybox { .. })).count(),
            1,
            "a second Skybox"
        );
        assert_eq!(
            world.query::<Matter>().filter(|(_, m)| matches!(m, Matter::PostProcess { .. })).count(),
            1,
            "a second PostProcess"
        );
    }

    /// `unload` takes back exactly what the matching `load` brought, and the
    /// base scene is never a candidate — you cannot unload the world you opened
    /// out from under yourself.
    #[test]
    fn unload_removes_its_own_layer_and_only_that() {
        let mut world = World::new();
        spawn_into(&layer_doc("base"), &mut world);
        let base = world.len();

        spawn_additive(&layer_doc("props"), &mut world, "props");
        spawn_additive(&layer_doc("enemies"), &mut world, "enemies");
        assert_eq!(world.len(), base + 6, "two three-node layers");

        assert_eq!(despawn_tagged(&mut world, "props"), 3);
        assert_eq!(world.len(), base + 3, "only the props layer went");

        // An unknown tag is a no-op, not a world-clearing wildcard.
        assert_eq!(despawn_tagged(&mut world, "nothing-by-that-name"), 0);
        assert_eq!(world.len(), base + 3);

        assert_eq!(despawn_tagged(&mut world, "enemies"), 3);
        assert_eq!(world.len(), base, "back to the base scene exactly");
    }

    /// A node parented under an additive layer leaves with the layer, even
    /// though nothing tagged it — otherwise unloading a room leaves the
    /// projectile fired inside it orphaned, drawing at a pose derived from a
    /// parent that no longer exists.
    #[test]
    fn unload_takes_children_spawned_into_the_layer() {
        let mut world = World::new();
        spawn_into(&layer_doc("base"), &mut world);
        let base = world.len();
        let ents = spawn_additive(&layer_doc("room"), &mut world, "room");

        // Something the game spawned later, parented into the room.
        let bullet = world.spawn();
        world.insert(bullet, Transform::IDENTITY);
        world.insert(bullet, Matter::Empty);
        world.insert(bullet, floptle_core::Name("bullet".into()));
        world.insert(bullet, floptle_core::Parent(ents[0]));
        assert!(world.get::<floptle_core::SceneTag>(bullet).is_none(), "untagged on purpose");

        assert_eq!(despawn_tagged(&mut world, "room"), 4, "3 tagged + the child");
        assert_eq!(world.len(), base);
        assert!(!world.is_alive(bullet), "an orphan is worse than a removal");
    }

    /// Persistence is a subtree rule: marking a folder carries everything under
    /// it. A child left behind when its parent survived would be the same trap
    /// as a visible child under a disabled parent.
    #[test]
    fn persistence_is_inherited_down_the_subtree() {
        let mut world = World::new();
        let ents = spawn_nodes(&layer_doc("base").nodes, &mut world);
        let (root, child, other) = (ents[0], ents[1], ents[2]);
        assert!(!floptle_core::is_persistent(&world, root));

        world.insert(root, floptle_core::Persistent);
        assert!(floptle_core::is_persistent(&world, root));
        assert!(floptle_core::is_persistent(&world, child), "a child of a keeper is a keeper");
        assert!(!floptle_core::is_persistent(&world, other), "and a sibling is not");
    }

    /// Spot lights: the cone round-trips, a lamp nobody aimed writes nothing at
    /// all, and a spot with a hard edge keeps its zero.
    ///
    /// The last one is why the two numbers share one optional field: as two
    /// defaulted fields, `softness: 0.0` would be skipped as the default and
    /// come back soft on reload, in a scene file that looks correct.
    #[test]
    fn a_spot_round_trips_its_cone_and_an_unaimed_lamp_writes_nothing() {
        let mut world = World::new();
        let e = world.spawn();
        world.insert(e, floptle_core::transform::Transform::IDENTITY);
        world.insert(e, floptle_core::Name("Spot".into()));
        world.insert(
            e,
            Matter::PointLight {
                color: [1.0, 0.95, 0.85],
                intensity: 4.0,
                range: 14.0,
                shape: Default::default(),
                shadows: true,
                spot_angle: 37.5,
                // Hard edge, on purpose.
                spot_softness: 0.0,
                fog: 1.0,
            },
        );
        let text = to_ron(&to_doc("spot", &world)).unwrap();
        assert!(text.contains("spot"), "the cone did not reach the file: {text}");

        let back = from_ron(&text).unwrap();
        let mut w2 = World::new();
        spawn_into(&back, &mut w2);
        let (angle, softness) = w2
            .query::<Matter>()
            .find_map(|(_, m)| match m {
                Matter::PointLight { spot_angle, spot_softness, .. } => {
                    Some((*spot_angle, *spot_softness))
                }
                _ => None,
            })
            .expect("the spot came back");
        assert_eq!(angle, 37.5);
        assert_eq!(softness, 0.0, "a hard edge must survive a save and a load");

        // …and a lamp nobody aimed writes no cone at all, so every scene
        // authored before spots existed is byte-identical through a round trip.
        let mut plain = World::new();
        let p = plain.spawn();
        plain.insert(p, floptle_core::transform::Transform::IDENTITY);
        plain.insert(p, floptle_core::Name("Lamp".into()));
        plain.insert(
            p,
            Matter::PointLight {
                color: [1.0; 3],
                intensity: 1.0,
                range: 10.0,
                shape: Default::default(),
                shadows: false,
                spot_angle: floptle_core::OMNI_ANGLE,
                spot_softness: 0.25,
                fog: 1.0,
            },
        );
        let text = to_ron(&to_doc("plain", &plain)).unwrap();
        assert!(!text.contains("spot"), "an unaimed lamp wrote a cone: {text}");

        // A scene file from before this existed loads as the omnidirectional
        // light it was — not as a spot with a zero-width beam, which would read
        // as every lamp in an old project having gone out.
        let old = from_ron(&text).unwrap();
        let mut w3 = World::new();
        spawn_into(&old, &mut w3);
        let a = w3
            .query::<Matter>()
            .find_map(|(_, m)| match m {
                Matter::PointLight { spot_angle, .. } => Some(*spot_angle),
                _ => None,
            })
            .unwrap();
        assert!(!floptle_core::is_spot(a), "an old lamp came back aimed: {a}");
    }
}

#[cfg(test)]
mod script_param_tests {
    use super::*;

    /// **A seed can be written as text, or as a whole number.** A string
    /// param was a parse error that failed the whole scene ("Expected
    /// float"), so a tool could not hand a big seed over losslessly. Floats
    /// load as before; a string that is not a number names itself.
    #[test]
    fn a_script_param_may_be_a_float_an_integer_or_a_numeric_string() {
        let doc: ScriptDoc = ron::from_str(
            r#"(kind: "gen", params: [("speed", 2.5), ("seed", "1815586866"), ("count", 1911564384)])"#,
        )
        .expect("parses");
        assert_eq!(
            doc.params,
            vec![("speed".into(), 2.5), ("seed".into(), 1815586866.0), ("count".into(), 1911564384.0)]
        );
        // Saved back, it is numbers, and loads again the same.
        let text = ron::to_string(&doc).unwrap();
        assert_eq!(ron::from_str::<ScriptDoc>(&text).unwrap().params, doc.params);
        let err = ron::from_str::<ScriptDoc>(r#"(kind: "gen", params: [("seed", "abc")])"#).unwrap_err();
        assert!(err.to_string().contains("\"abc\" is not a number"), "{err}");
    }
}

#[cfg(test)]
mod celestial_reach_tests {
    use super::*;

    /// A celestial's reach goes into a scene and comes back out of it, and a
    /// scene written before there was one loads with the default.
    #[test]
    fn a_celestials_reach_round_trips_and_defaults() {
        let mut w = World::default();
        let e = w.spawn();
        w.insert(e, floptle_core::Transform::IDENTITY);
        w.insert(e, floptle_core::Name("Rock".into()));
        w.insert(e, floptle_core::Matter::Empty);
        w.insert(e, floptle_core::CelestialBody { reach: 6.5, ..Default::default() });
        let text = to_ron(&to_doc("t", &w)).unwrap();
        let mut back = World::default();
        spawn_nodes(&from_ron(&text).unwrap().nodes, &mut back);
        let reach = back.query::<floptle_core::CelestialBody>().next().map(|(_, c)| c.reach);
        assert_eq!(reach, Some(6.5), "the reach did not survive the scene: {text}");
        // Written without one, as every scene before it was.
        let old = text.replace("reach: 6.5,", "");
        assert!(!old.contains("reach"), "{old}");
        let mut back = World::default();
        spawn_nodes(&from_ron(&old).unwrap().nodes, &mut back);
        let reach = back.query::<floptle_core::CelestialBody>().next().map(|(_, c)| c.reach);
        assert_eq!(reach, Some(floptle_core::frames::SMALL_BODY_REACH));
    }
}

#[cfg(test)]
mod camera_stack_doc_tests {
    use super::*;

    /// **A stacked camera's place in post survives the file.** Saved and loaded
    /// back, `post_after` is what it was; left at its default it is not
    /// written at all, so a scene from before the setting reads the same.
    #[test]
    fn a_stacked_camera_s_post_choice_survives_a_round_trip() {
        let cam = |post_after| floptle_core::Matter::Camera {
            fov_y: 1.0,
            active: false,
            target: String::new(),
            cull_mask: !0,
            target_w: Matter::TARGET_W,
            target_h: Matter::TARGET_H,
            target_hz: 0.0,
            ortho: false,
            ortho_height: Matter::ORTHO_HEIGHT,
            stack: vec!["Seat".into()],
            post_after,
            draws: Default::default(),
            near: 0.05,
            far: 300_000.0,
        };
        // The switches too: only the ones off are written.
        let mut dim = cam(false);
        if let floptle_core::Matter::Camera { draws, .. } = &mut dim {
            draws.sky = false;
            draws.terrain = false;
        }
        let text = ron::ser::to_string(&MatterDoc::from(&dim)).unwrap();
        assert!(text.contains("sky:false") && !text.contains("shadows"), "{text}");
        let back: MatterDoc = ron::from_str(&text).unwrap();
        assert_eq!(back.to_matter(), dim, "the camera's switches did not survive: {text}");
        assert!(!ron::ser::to_string(&MatterDoc::from(&cam(false))).unwrap().contains("draws"), "all on is written");
        for want in [false, true] {
            let text = ron::ser::to_string(&MatterDoc::from(&cam(want))).unwrap();
            assert_eq!(text.contains("post_after"), want, "{text}");
            let back: MatterDoc = ron::from_str(&text).unwrap();
            assert!(
                matches!(back.to_matter(), floptle_core::Matter::Camera { post_after, .. } if post_after == want),
                "post_after {want} did not survive: {text}"
            );
        }
    }
}

#[cfg(test)]
mod spring_bones_doc_tests {
    use super::*;

    /// **A node's spring bones survive a save and a load**, and a chain
    /// written with only its name and root takes every other value from the
    /// component's defaults: what a hand-written scene or a package gives.
    #[test]
    fn spring_bones_round_trip_and_fill_in_defaults() {
        let text = r#"(name: "s", nodes: [(name: "Crew", matter: Mesh(asset_path: "crew.glb"), spring_bones: Some((chains: [(name: "Ponytail", root: "Hair_root")], colliders: [(bone: "Head", radius: 0.11), (bone: "Neck", offset: (0.0, 0.02, 0.0), radius: 0.05, end: Some((0.0, 0.12, 0.0)))])))])"#;
        let doc = from_ron(text).expect("the scene parses");
        let s = doc.nodes[0].spring_bones.clone().expect("the spring bones loaded");
        assert_eq!(s.version, 1);
        assert_eq!(s.gravity, [0.0, -9.81, 0.0]);
        let c = s.to_component();
        let want = floptle_core::SpringChainSpec { name: "Ponytail".into(), root: "Hair_root".into(), ..Default::default() };
        assert_eq!(c.chains, vec![want]);
        assert_eq!(c.colliders[1].end, Some([0.0, 0.12, 0.0]));
        let mut world = floptle_core::World::default();
        let e = world.spawn();
        world.insert(e, c.clone());
        let back = SpringBonesDoc::from_component(world.get::<floptle_core::SpringBones>(e).unwrap());
        let again = ron::from_str::<SpringBonesDoc>(&ron::to_string(&back).unwrap()).unwrap();
        assert_eq!(again.to_component(), c, "the spring bones changed through a save and a load");
    }
}

#[cfg(test)]
mod audio_source_format_tests {
    /// **An Audio Source saved before the mixer's newer options loads as it
    /// was, and a default one writes none of them.** Voice groups, the
    /// distance low-pass and listener space are opt-in: a scene file that never named them
    /// must play exactly as it did, and saving it again must not grow keys.
    #[test]
    fn an_old_audio_source_keeps_its_sound_and_its_file() {
        let old = r#"(clip: "audio/hum.ogg", params: (volume: 0.7, max_distance: 35.0, track: "SFX", end: Loop), play_on_start: false)"#;
        let src: floptle_audio::AudioSource = ron::from_str(old).expect("an old file parses");
        let p = &src.params;
        assert_eq!((p.volume, p.max_distance, p.track.as_str()), (0.7, 35.0, "SFX"));
        assert_eq!((p.group.as_str(), p.priority), ("", 0), "an old sound joined a voice group");
        assert_eq!((p.air_absorption, p.lowpass_falloff), (0.0, None), "an old sound gained a distance low-pass");
        let written = ron::to_string(&floptle_audio::AudioSource::default()).unwrap();
        assert!(!p.listener_space, "an old sound moved into the listener's space");
        for key in ["group", "priority", "air_absorption", "lowpass_falloff", "listener_space"] {
            assert!(!written.contains(key), "a default Audio Source writes `{key}`: {written}");
        }

        let mut set = src.clone();
        set.params.group = "water".into();
        set.params.priority = 2;
        set.params.air_absorption = 0.05;
        set.params.lowpass_falloff = Some(floptle_audio::LowpassFalloff { near: 8000.0, far: 400.0 });
        set.params.listener_space = true;
        let back: floptle_audio::AudioSource = ron::from_str(&ron::to_string(&set).unwrap()).unwrap();
        assert_eq!(back, set, "the options do not survive a save");
    }
}

#[cfg(test)]
mod surface_depth_doc_tests {
    use super::MaterialDoc;

    /// **A material saved before `surface_depth` loads as it drew, and one
    /// that never set it writes nothing new.** Every blended surface counted
    /// as something the scene is seen through; the setting only takes one
    /// out, so an old file reads as on and saving it again grows no key. A
    /// material that turns it off keeps that through a save and a load.
    #[test]
    fn an_old_material_counts_as_a_surface_and_keeps_its_file() {
        let old: MaterialDoc = ron::from_str("(color: (0.1, 0.3, 0.9), alpha: 0.5)").expect("an old material parses");
        assert!(old.surface_depth, "an old file's material lost its place among the see-through surfaces");
        assert!(old.to_material().surface_depth);
        let text = ron::to_string(&MaterialDoc::from_material(&old.to_material())).unwrap();
        assert!(!text.contains("surface_depth"), "a material that never set it grew a key: {text}");

        let off = floptle_core::Material { surface_depth: false, ..old.to_material() };
        let text = ron::to_string(&MaterialDoc::from_material(&off)).unwrap();
        assert!(text.contains("surface_depth:false"), "the setting was not written: {text}");
        let back: MaterialDoc = ron::from_str(&text).unwrap();
        assert!(!back.to_material().surface_depth, "the setting did not survive a save and a load");
    }
}

#[cfg(test)]
mod lighting_2d_shadow_tests {
    use super::LightDoc;

    /// **A scene's Lighting node keeps its 2D shadows unless they were
    /// changed.** A scene written before the switch reads as shadows on at
    /// one pixel a sample and is written back without either field; a scene
    /// that turned them off, or coarsened them, keeps that through a save.
    #[test]
    fn the_2d_shadow_settings_default_on_and_survive_a_save() {
        let old: LightDoc = ron::from_str("()").expect("an empty Lighting node reads");
        let l = old.to_light();
        assert!(l.shadows_2d, "an old scene's 2D lights keep their shadows");
        assert_eq!(l.shadow_step_2d, 1.0, "at every pixel");
        let text = ron::to_string(&old).unwrap();
        assert!(!text.contains("shadows_2d") && !text.contains("shadow_step_2d"), "nothing new is written: {text}");

        let chosen = floptle_core::Light { shadows_2d: false, shadow_step_2d: 4.0, ..Default::default() };
        let text = ron::to_string(&LightDoc::from(&chosen)).unwrap();
        let back = ron::from_str::<LightDoc>(&text).unwrap().to_light();
        assert!(!back.shadows_2d, "off survives a save: {text}");
        assert_eq!(back.shadow_step_2d, 4.0, "and so does the step: {text}");
    }
}

#[cfg(test)]
mod play_cursor_tests {
    use super::*;

    /// A project from before the setting plays as it did, with a click
    /// trapping the cursor; a new project says nothing and gets the same;
    /// a chosen mode survives a save and a load.
    #[test]
    fn play_cursor_defaults_to_trap_and_round_trips() {
        let old: ProjectConfigDoc = ron::from_str("(retro: true, retro_height: 240)").unwrap();
        assert_eq!(old.play_cursor_resolved(), PlayCursorDoc::Trap);
        assert_eq!(ProjectConfigDoc::for_new_project().play_cursor_resolved(), PlayCursorDoc::Trap);
        let text = ron::to_string(&ProjectConfigDoc::for_new_project()).unwrap();
        assert!(!text.contains("play_cursor"), "an unset play_cursor was written: {text}");
        let chosen = ProjectConfigDoc { play_cursor: Some(PlayCursorDoc::Confine), ..Default::default() };
        let back: ProjectConfigDoc = ron::from_str(&ron::to_string(&chosen).unwrap()).unwrap();
        assert_eq!(back.play_cursor_resolved(), PlayCursorDoc::Confine);
    }
}

#[cfg(test)]
mod translucent_shadows_2d_tests {
    use super::ProjectConfigDoc;

    /// **A project made before translucent 2D casters keeps its solid ones.**
    /// A project.ron without the field reads as off and is written back without
    /// it; a new project starts with it on.
    #[test]
    fn an_old_project_keeps_solid_casters_and_a_new_one_starts_translucent() {
        let old: ProjectConfigDoc = ron::from_str("(retro: true, retro_height: 240)").expect("an old project.ron parses");
        assert_eq!(old.translucent_shadows_2d, None);
        assert!(!old.translucent_shadows_2d_resolved(), "an old project's casters stay solid");
        let text = ron::to_string(&old).unwrap();
        assert!(!text.contains("translucent_shadows_2d"), "and nothing is written into its file: {text}");
        assert!(ProjectConfigDoc::for_new_project().translucent_shadows_2d_resolved(), "a new project starts translucent");
        // The same promise for 2D light shapes: an old project's rect lights
        // keep shining from a point.
        assert_eq!(old.area_lights_2d, None);
        assert!(!old.area_lights_2d_resolved(), "an old project's 2D lights stay points");
        assert!(!text.contains("area_lights_2d"), "and nothing is written into its file: {text}");
        assert!(ProjectConfigDoc::for_new_project().area_lights_2d_resolved(), "a new project's lights use their shape");
        let chosen = ProjectConfigDoc { translucent_shadows_2d: Some(true), ..old };
        let back: ProjectConfigDoc = ron::from_str(&ron::to_string(&chosen).unwrap()).unwrap();
        assert!(back.translucent_shadows_2d_resolved(), "a choice survives a save");
    }
}
