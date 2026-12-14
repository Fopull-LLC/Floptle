//! Per-model authoring overrides stored in a `<model>.rig.ron` sidecar beside the
//! `.glb` — currently object **re-parenting** (make a forearm follow a shoulder
//! without editing the source model). The sidecar is loaded at import and applied
//! to the rig's skeleton (see [`crate::anim::rig_from_model`]); it's written by the
//! Inspector's Objects & Rig "under ▸" dropdown. Non-destructive: deleting the
//! sidecar restores the model's authored hierarchy, and the Mirror-apply bake folds
//! the overrides into the exported `.glb` so the result is a plain, normal model.
//!
//! It is also where a model's import settings live: how its embedded textures
//! are filtered, and where its origin sits (`origin`, read by the importer).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The `.rig.ron` payload. Extend with future per-model authoring aids (pivot
/// nudges, renames, …); everything is `#[serde(default)]` so old sidecars load.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct RigOverrides {
    /// child object/bone name → new parent name (`""` or absent parent = model root).
    #[serde(default)]
    pub reparent: BTreeMap<String, String>,
    /// object/bone name → its rotation pivot (the "joint"), in the node's local space.
    /// Absent = the object's geometry centroid (the auto default). This is what lets a
    /// baked object whose origin is at the model root rotate about its real joint.
    #[serde(default)]
    pub pivot: BTreeMap<String, [f32; 3]>,
    /// Filtering for the model's embedded textures, as chosen in the Inspector
    /// (all of them — per-model, not per-image). Absent = each texture as the
    /// model file says, and crisp where it says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_filter: Option<crate::assets::FilterMode>,
    /// Where the model's origin sits once imported, as chosen in the
    /// Inspector. Absent = centred on its bounds, as every model imported
    /// before the choice existed. The importer reads this field itself
    /// (`floptle_assets::gltf_import::origin_setting`), so the drawn model,
    /// its collider and its navmesh agree on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<floptle_assets::ModelOrigin>,
}

impl RigOverrides {
    /// The sidecar path for a model file (`…/Sae.glb` → `…/Sae.rig.ron`).
    pub fn sidecar_path(model_abs: &Path) -> PathBuf {
        floptle_assets::gltf_import::sidecar_path(model_abs)
    }

    /// Load the sidecar beside `model_abs` (absolute path). Missing / unparseable
    /// → empty (the model imports with its authored hierarchy).
    pub fn load(model_abs: &Path) -> Self {
        let p = Self::sidecar_path(model_abs);
        floptle_vfs::read_to_string(&p)
            .ok()
            .and_then(|s| ron::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Persist beside `model_abs`. An empty override removes a stale sidecar so a
    /// fully-cleared reparent doesn't linger on disk.
    pub fn save(&self, model_abs: &Path) -> std::io::Result<()> {
        let p = Self::sidecar_path(model_abs);
        if self.reparent.is_empty() && self.pivot.is_empty() && self.texture_filter.is_none() && self.origin.is_none() {
            let _ = floptle_vfs::remove_file(&p);
            return Ok(());
        }
        let s = ron::ser::to_string_pretty(self, ron::ser::PrettyConfig::default())
            .map_err(std::io::Error::other)?;
        floptle_scene::portable::write(&p, &s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floptle_assets::ModelOrigin;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("floptle-rigov-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A quad 4 m across at x 10..14 — authored well off the file's origin.
    fn write_model(path: &Path) {
        let mesh = floptle_assets::WriteMesh {
            positions: vec![[10.0, 0.0, 0.0], [14.0, 0.0, 0.0], [14.0, 0.0, 4.0], [10.0, 0.0, 4.0]],
            normals: vec![[0.0, 1.0, 0.0]; 4],
            indices: vec![0, 2, 1, 0, 3, 2],
            base_color: [1.0; 4],
            ..Default::default()
        };
        let bytes = floptle_assets::write_glb(&[floptle_assets::WriteNode::mesh_node("floor", mesh)], &[], &[], &[]);
        std::fs::write(path, bytes).unwrap();
    }

    /// **What the Inspector writes is what the importer reads.** The editor
    /// writes the sidecar through this struct and the importer parses its own
    /// narrow view of it; a format drift between the two would make the
    /// choice silently do nothing.
    #[test]
    fn the_importer_reads_the_origin_the_editor_saves() {
        let d = temp("roundtrip");
        let model = d.join("room.glb");
        let mut ov = RigOverrides { texture_filter: Some(crate::assets::FilterMode::Smooth), ..Default::default() };
        ov.reparent.insert("a".into(), "b".into());
        ov.origin = Some(ModelOrigin::Authored);
        ov.save(&model).unwrap();
        let read = floptle_assets::gltf_import::origin_setting(&model);
        let back = RigOverrides::load(&model);
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(read, Some(ModelOrigin::Authored));
        assert_eq!(back.origin, Some(ModelOrigin::Authored));
        assert_eq!(back.reparent.get("a").map(String::as_str), Some("b"), "the other settings were lost");
    }

    /// A sidecar that holds nothing but the origin is still a setting: the
    /// "remove an empty sidecar" rule must not delete it.
    #[test]
    fn an_origin_alone_keeps_its_sidecar() {
        let d = temp("alone");
        let model = d.join("room.glb");
        RigOverrides { origin: Some(ModelOrigin::Centered), ..Default::default() }.save(&model).unwrap();
        let kept = RigOverrides::sidecar_path(&model).exists();
        let read = floptle_assets::gltf_import::origin_setting(&model);
        let _ = std::fs::remove_dir_all(&d);
        assert!(kept, "the sidecar holding only an origin was deleted");
        assert_eq!(read, Some(ModelOrigin::Centered));
    }

    /// Choosing an origin writes it beside the model and lets go of every
    /// copy of the old shape the editor kept: the registration, the collider
    /// wireframe and the shadow-occluder bake.
    #[test]
    fn choosing_an_origin_drops_the_old_shape() {
        let d = temp("choose");
        std::fs::create_dir_all(d.join("models")).unwrap();
        write_model(&d.join("models/room.glb"));
        let mut ed = crate::Editor { project_root: d.clone(), ..Default::default() };
        let path = "models/room.glb";
        ed.mesh_wire_cache.insert(path.into(), vec![(floptle_core::math::Vec3::ZERO, floptle_core::math::Vec3::X)]);
        ed.mesh_wire_cache.insert("models/other.glb".into(), Vec::new());
        let occ = (path.to_string(), [0, 0, 0, 1000], [1000, 1000, 1000]);
        ed.occluder_cache.insert(occ, std::sync::Arc::new(floptle_field::BakedSdf { dims: [1; 3], center: [0.0; 3], half_extent: [1.0; 3], distance: vec![0.0], color: vec![[0; 4]] }));
        ed.set_model_origin(path, Some(ModelOrigin::Authored));
        let read = floptle_assets::gltf_import::origin_setting(&d.join(path));
        let geo = floptle_assets::gltf_import::geometry(&d.join(path)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(read, Some(ModelOrigin::Authored), "the choice was not saved beside the model");
        assert!(!ed.mesh_wire_cache.contains_key(path), "the collider wireframe kept the old shape");
        assert!(ed.mesh_wire_cache.contains_key("models/other.glb"), "another model's wireframe was dropped");
        assert!(ed.occluder_cache.is_empty(), "the shadow bake kept the old shape");
        assert_eq!(geo.min, [10.0, 0.0, 0.0], "the shared geometry is not in its file's coordinates");
    }

    /// The Inspector warns about a mesh collider import recentred — and only
    /// when nobody chose that: an explicit choice either way silences it, and
    /// a model already centred in its file has nothing to warn about.
    #[cfg(feature = "editor-ui")]
    #[test]
    fn a_recentred_collider_is_warned_until_someone_chooses() {
        let d = temp("warn");
        let model = d.join("room.glb");
        write_model(&model);
        let due = |d: &Path| {
            let m = floptle_assets::gltf_import::import_geometry(d).unwrap();
            crate::inspector::recentred_warning_due(&m)
        };
        let unset = due(&model);
        RigOverrides { origin: Some(ModelOrigin::Centered), ..Default::default() }.save(&model).unwrap();
        let chose_centred = due(&model);
        RigOverrides { origin: Some(ModelOrigin::Authored), ..Default::default() }.save(&model).unwrap();
        let chose_authored = due(&model);
        let _ = std::fs::remove_file(RigOverrides::sidecar_path(&model));
        let mesh = floptle_assets::WriteMesh {
            positions: vec![[-1.0, 0.0, -1.0], [1.0, 0.0, -1.0], [1.0, 0.0, 1.0], [-1.0, 0.0, 1.0]],
            normals: vec![[0.0, 1.0, 0.0]; 4],
            indices: vec![0, 2, 1, 0, 3, 2],
            base_color: [1.0; 4],
            ..Default::default()
        };
        let centred_file = d.join("prop.glb");
        std::fs::write(&centred_file, floptle_assets::write_glb(&[floptle_assets::WriteNode::mesh_node("p", mesh)], &[], &[], &[])).unwrap();
        let already_centred = due(&centred_file);
        let _ = std::fs::remove_dir_all(&d);
        assert!(unset, "a collider moved 12 m by a default nobody chose was not warned about");
        assert!(!chose_centred && !chose_authored, "an explicit choice still warns");
        assert!(!already_centred, "a model centred in its own file warns about nothing");
    }
}
