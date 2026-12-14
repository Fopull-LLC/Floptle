//! Shapes a script draws with a project material: `draw.quad(..., { material
//! = "Lava" })` and `draw.tri(..., { material = "Lava", uv = {...} })`.
//!
//! A shape worked out every frame (a puddle whose outline comes from
//! raycasts, a scorch strip, a beam) is still a surface in the world, and it
//! should look like one: lit, shadowed, fogged, and shaded by the material's
//! own textures and `.flsl` surface shader, not by the flat layer the plain
//! `draw.quad` uses. So the shapes drawn with one material are packed each
//! frame into one mesh, written into a dynamic slot that material keeps (no
//! new buffers while the count stays inside it), and drawn through the
//! ordinary mesh path as one instance wearing the material. Depth testing,
//! blending and lighting are the material's, exactly as on a node.
//!
//! The deep option is the same path by hand: `mesh.build{ dynamic = true }`
//! on a node with the material, rewritten with `mesh.update`.

use std::collections::{BTreeMap, HashSet};

use floptle_core::math::{DVec3, Mat4, Vec3};
use floptle_core::Material;
use floptle_render::{MeshData, MeshId, TexId, Vertex};

/// One material's shapes this frame, on the GPU.
pub(crate) struct MatBatch {
    mesh: MeshId,
    /// Where the mesh's vertices are measured from, in the world: its first
    /// corner, so a batch far from the origin keeps its precision.
    origin: DVec3,
    material: Material,
    /// Drawn this frame. A material a script stops drawing keeps its slot
    /// for the next frame that draws it, and draws nothing meanwhile.
    live: bool,
}

/// Every material scripts draw shapes with, by the name the script wrote.
#[derive(Default)]
pub(crate) struct ScriptMatDraws {
    batches: BTreeMap<String, MatBatch>,
    /// Names already said in the Console not to be a project material.
    warned: HashSet<String>,
}

/// The project material a script's name for it means: `"Lava"`,
/// `"materials/Lava.ron"` and `"Lava.ron"` all name `materials/Lava.ron`, as
/// `node.material` reads them.
fn material_name(key: &str) -> &str {
    let file = key.rsplit('/').next().unwrap_or(key);
    file.strip_suffix(".ron").unwrap_or(file)
}

fn rgba8(c: [f32; 4]) -> [u8; 4] {
    c.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Pack one material's shapes into one mesh measured from its first corner.
/// A quad's corners map to `(u0, v0)`, `(u1, v0)`, `(u1, v1)`, `(u0, v1)` and
/// it is the triangles 0-1-2 and 0-2-3, as the plain layer draws it; a
/// triangle without `uv` maps to (0,0), (1,0), (0,1). Normals face the side
/// the corners run counter-clockwise around.
pub(crate) fn pack_material_shapes(
    quads: &[&floptle_script::DrawQuad],
    tris: &[&floptle_script::DrawTri],
) -> Option<(DVec3, MeshData)> {
    let origin = quads.first().map(|q| DVec3::from(q.p[0])).or_else(|| tris.first().map(|t| DVec3::from(t.a)))?;
    let n = quads.len() * 4 + tris.len() * 3;
    let mut vertices: Vec<Vertex> = Vec::with_capacity(n);
    let mut colors: Vec<[u8; 4]> = Vec::with_capacity(n);
    let mut indices: Vec<u32> = Vec::with_capacity(quads.len() * 6 + tris.len() * 3);
    let local = |p: [f64; 3]| (DVec3::from(p) - origin).as_vec3();
    let face = |a: Vec3, b: Vec3, c: Vec3| (b - a).cross(c - a);
    for q in quads {
        let p = q.p.map(local);
        let normal = (face(p[0], p[1], p[2]) + face(p[0], p[2], p[3])).normalize_or(Vec3::Y);
        let [u0, v0, u1, v1] = q.uv;
        let base = vertices.len() as u32;
        for (i, uv) in [[u0, v0], [u1, v0], [u1, v1], [u0, v1]].into_iter().enumerate() {
            vertices.push(Vertex { pos: p[i].into(), normal: normal.into(), uv });
            colors.push(rgba8(q.color));
        }
        indices.extend([0, 1, 2, 0, 2, 3].map(|i| base + i));
    }
    for t in tris {
        let p = [t.a, t.b, t.c].map(local);
        let normal = face(p[0], p[1], p[2]).normalize_or(Vec3::Y);
        let uv = t.uv.unwrap_or([[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]);
        let base = vertices.len() as u32;
        for i in 0..3 {
            vertices.push(Vertex { pos: p[i].into(), normal: normal.into(), uv: uv[i] });
            colors.push(rgba8(t.color));
        }
        indices.extend([base, base + 1, base + 2]);
    }
    Some((origin, MeshData { vertices, indices, colors: Some(colors) }))
}

impl crate::Editor {
    /// Take this frame's material-drawn shapes: pack each material's into its
    /// slot, bind its shader, and mark it drawn. Runs after the scripts and
    /// before the frame is gathered, so a shape is in the frame it was drawn
    /// in. A name that is not a project material is said once in the Console
    /// and draws nothing.
    pub(crate) fn sync_script_material_draws(
        &mut self,
        quads: &[floptle_script::DrawQuad],
        tris: &[floptle_script::DrawTri],
    ) {
        for b in self.script_mat_draws.batches.values_mut() {
            b.live = false;
        }
        if quads.is_empty() && tris.is_empty() {
            return;
        }
        type Group<'a> = (Vec<&'a floptle_script::DrawQuad>, Vec<&'a floptle_script::DrawTri>);
        let mut groups: BTreeMap<&str, Group<'_>> = BTreeMap::new();
        for q in quads {
            if let Some(m) = q.material.as_deref() {
                groups.entry(m).or_default().0.push(q);
            }
        }
        for t in tris {
            if let Some(m) = t.material.as_deref() {
                groups.entry(m).or_default().1.push(t);
            }
        }
        for (key, (qs, ts)) in groups {
            let name = material_name(key);
            let Some(material) = self.bank_material(name) else {
                if self.script_mat_draws.warned.insert(key.to_string()) {
                    self.console.push(
                        floptle_script::LogLevel::Error,
                        format!(
                            "draw: there is no project material called \"{name}\" (materials/{name}.ron), so the shapes drawn with material = \"{key}\" are not drawn"
                        ),
                        None,
                    );
                }
                continue;
            };
            // Its pictures, so the gather finds them in the registry.
            let paths: Vec<String> =
                material.texture.iter().chain(material.maps().into_iter().flatten()).cloned().collect();
            for p in paths {
                self.ensure_texture(&p);
            }
            self.bind_script_material_shader(key, &material);
            let Some((origin, data)) = pack_material_shapes(&qs, &ts) else { continue };
            let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) else { continue };
            let batches = &mut self.script_mat_draws.batches;
            let mesh = match batches.get(key) {
                Some(b) if raster.replace_dynamic(gpu, b.mesh, &data) => b.mesh,
                _ => {
                    if let Some(old) = batches.remove(key) {
                        raster.free_dynamic(old.mesh);
                    }
                    let id = raster.register_dynamic(gpu, data.vertices.len() as u32, data.indices.len() as u32, true);
                    raster.replace_dynamic(gpu, id, &data);
                    id
                }
            };
            batches.insert(key.to_string(), MatBatch { mesh, origin, material, live: true });
        }
    }

    /// Stop: every material slot and shader binding goes with the session.
    pub(crate) fn release_script_material_draws(&mut self) {
        let batches = std::mem::take(&mut self.script_mat_draws.batches);
        if let Some(raster) = self.raster.as_mut() {
            for b in batches.into_values() {
                raster.free_dynamic(b.mesh);
            }
        }
        self.script_mat_draws.warned.clear();
        self.retire_script_material_binds();
    }
}

/// One instance per material drawn this frame, camera-relative, through the
/// shader's own pipeline when the material has one. A free function for the
/// render loop's borrow split, like `push_decal_instances`.
#[allow(clippy::too_many_arguments)] // the render loop's borrow split forces a free fn
pub(crate) fn push_script_material_draws(
    draws: &ScriptMatDraws,
    binds: &crate::shaders::ScriptMatFlslBinds,
    registry: &std::collections::HashMap<String, TexId>,
    raster: &mut floptle_render::Raster,
    gpu: &floptle_render::Gpu,
    cam_world: DVec3,
    instances: &mut Vec<(MeshId, Option<TexId>, floptle_render::InstanceRaw)>,
    flsl_draws: &mut Vec<floptle_render::FlslDraw>,
) {
    for (key, b) in draws.batches.iter().filter(|(_, b)| b.live) {
        let model = Mat4::from_translation((b.origin - cam_world).as_vec3());
        let (tex, mut mp) = crate::shading::material_draw(raster, gpu, &b.material, registry, None);
        mp.terrain_paint_base = raster.dyn_paint_base(b.mesh);
        let raw = floptle_render::instance_of_mat(model, &mp);
        match binds.get(key) {
            Some(bind) => flsl_draws.push((b.mesh, tex, bind.binding, raw)),
            None => instances.push((b.mesh, tex, raw)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad(material: &str) -> floptle_script::DrawQuad {
        floptle_script::DrawQuad {
            p: [[10.0, 0.0, 0.0], [11.0, 0.0, 0.0], [11.0, 0.0, -1.0], [10.0, 0.0, -1.0]],
            uv: [0.0, 0.0, 2.0, 1.0],
            color: [1.0, 0.5, 0.0, 1.0],
            texture: String::new(),
            add: false,
            wrap: false,
            material: Some(material.into()),
            frame: None,
        }
    }

    /// **A material's shapes are one mesh, measured from its first corner.**
    /// The quad keeps its corner-to-UV mapping and its winding, faces up when
    /// its corners run counter-clockwise seen from above, and carries its
    /// colour; a triangle takes its own UVs.
    #[test]
    fn a_materials_shapes_pack_into_one_mesh() {
        let q = quad("Lava");
        let t = floptle_script::DrawTri {
            a: [10.0, 1.0, 0.0],
            b: [11.0, 1.0, 0.0],
            c: [10.0, 2.0, 0.0],
            color: [0.0, 0.0, 1.0, 0.5],
            add: false,
            material: Some("Lava".into()),
            uv: Some([[0.0, 0.0], [3.0, 0.0], [0.0, 3.0]]),
            frame: None,
        };
        let (origin, data) = pack_material_shapes(&[&q], &[&t]).expect("packed");
        assert_eq!(origin, DVec3::new(10.0, 0.0, 0.0));
        assert_eq!(data.vertices.len(), 7);
        assert_eq!(data.indices, vec![0, 1, 2, 0, 2, 3, 4, 5, 6]);
        assert_eq!(data.vertices[0].pos, [0.0, 0.0, 0.0]);
        assert_eq!(data.vertices[2].pos, [1.0, 0.0, -1.0]);
        let uvs: Vec<[f32; 2]> = data.vertices[..4].iter().map(|v| v.uv).collect();
        assert_eq!(uvs, vec![[0.0, 0.0], [2.0, 0.0], [2.0, 1.0], [0.0, 1.0]]);
        assert!((Vec3::from(data.vertices[0].normal) - Vec3::Y).length() < 1e-5, "{:?}", data.vertices[0].normal);
        assert!((Vec3::from(data.vertices[4].normal) - Vec3::Z).length() < 1e-5, "{:?}", data.vertices[4].normal);
        assert_eq!(data.vertices[5].uv, [3.0, 0.0]);
        let colors = data.colors.expect("colours");
        assert_eq!(colors[0], [255, 128, 0, 255]);
        assert_eq!(colors[6], [0, 0, 255, 128]);
        assert!(pack_material_shapes(&[], &[]).is_none());
    }

    #[test]
    fn a_material_is_named_as_node_material_names_it() {
        for k in ["Lava", "Lava.ron", "materials/Lava.ron"] {
            assert_eq!(material_name(k), "Lava", "{k}");
        }
    }
}
