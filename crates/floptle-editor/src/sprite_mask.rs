//! **Sprite masks**: a sprite drawn only where another node's picture is
//! opaque (a clip), or only where it is clear (a cut-out).
//!
//! A masked sprite ([`floptle_core::SpriteMask`]) draws through one engine
//! shader, [`MASK_SHADER`], compiled like any `.flsl` file. Its parameters are
//! the map from the masked quad's own plane to the mask's texture, worked out
//! here each frame from both nodes' transforms, sprite settings and cells, so
//! either can move, turn, scale, flip or animate. The map is between the two
//! quads, not through the camera, so one binding is right in every view the
//! frame draws (the Scene view, a Game view, a render target, a shot).
//!
//! What it does not do: a sprite wearing a shader of its own keeps it, and the
//! mask is not applied (one shader per draw); a 9-sliced sprite cannot be
//! masked (its nine pieces have nine planes); a 9-sliced mask is read as one
//! quad over its whole picture.

use std::collections::HashSet;

use floptle_core::math::{DVec3, Mat4};
use floptle_core::{Entity, Material, Matter};
use floptle_render::TexId;

use crate::Editor;

/// The cache key the engine's mask shader compiles under. Not a file: see
/// [`builtin_shader`].
pub(crate) const MASK_SHADER: &str = "engine:sprite-mask.flsl";

/// The mask shader. `maskU`/`maskV` take a point of the masked quad's plane
/// (`objectPos`) to the mask texture's uv, `maskWin` is the mask's cell in
/// that texture (nothing outside it covers), and `maskMode` is (cut, unlit).
const MASK_SRC: &str = r#"shader sprite_mask {
  stage fragment
  blend alpha
  uniform maskU: vec4
  uniform maskV: vec4
  uniform maskWin: vec4
  uniform maskMode: vec4
  texture mask

  let p = vec3(objectPos.x, objectPos.y, 1)
  let muv = vec2(dot(maskU.xyz, p), dot(maskV.xyz, p))
  let inside = step(maskWin.x, muv.x) * step(muv.x, maskWin.z) * step(maskWin.y, muv.y) * step(muv.y, maskWin.w)
  let cover = sample(mask, muv).a * inside
  let keep = mix(cover, 1 - cover, maskMode.x)
  let albedo = baseTexture() * instanceColor
  let shade = mix(litSurface(albedo.rgb), albedo.rgb, maskMode.y)
  output color = vec4(shade, baseTexture().a * keep)
}
"#;

/// The source of an engine shader named by a key that is not a file.
pub(crate) fn builtin_shader(key: &str) -> Option<&'static str> {
    (key == MASK_SHADER).then_some(MASK_SRC)
}

/// One sprite's single quad, in the world (not camera-relative): the instance
/// the gather would draw for it, and the texture it draws from.
fn sprite_quad(ed: &Editor, e: Entity) -> Option<(floptle_render::InstanceRaw, Option<TexId>)> {
    let Some(Matter::Sprite { ppu, size, cell, flip_x, flip_y, pivot }) = ed.world.get::<Matter>(e).cloned() else {
        return None;
    };
    let raster = ed.raster.as_ref()?;
    let mat = ed.world.get::<Material>(e);
    let tex = mat.and_then(|m| m.texture.as_ref()).and_then(|p| ed.texture_registry.get(p.as_str()).copied());
    let px = tex.and_then(|id| raster.texture_size(id));
    let texel = tex
        .and_then(|id| raster.texture_pixels(id))
        .map(|[w, h]| [1.0 / w.max(1.0), 1.0 / h.max(1.0)])
        .unwrap_or([0.0, 0.0]);
    let model = floptle_core::world_transform(&ed.world, e).render_matrix(DVec3::ZERO);
    let raw = crate::sprite2d::sprite_one_draw(ppu, size, cell, flip_x, flip_y, pivot, model, mat, px, texel);
    Some((raw, tex))
}

/// The mask uniforms for a masked quad `a` read through mask quad `b`:
/// `(maskU, maskV, maskWin)`. `None` when `b` is degenerate (zero scale).
pub(crate) fn mask_map(a: &floptle_render::InstanceRaw, b: &floptle_render::InstanceRaw) -> Option<[[f32; 4]; 3]> {
    let ma = Mat4::from_cols_array_2d(&a.model);
    let mb = Mat4::from_cols_array_2d(&b.model);
    if mb.determinant().abs() < 1e-20 {
        return None;
    }
    // Masked plane → mask plane, both in the plane mesh's own units.
    let c = mb.inverse() * ma;
    let half = crate::matter_catalog::PRIMITIVE_HALF;
    let k = 0.5 / half;
    // The plane's uv: u = x/2h + 1/2, v = 1/2 − y/2h.
    let mut u = [c.x_axis.x * k, c.y_axis.x * k, c.w_axis.x * k + 0.5];
    let mut v = [-c.x_axis.y * k, -c.y_axis.y * k, 0.5 - c.w_axis.y * k];
    let mut win = [0.0, 0.0, 1.0, 1.0];
    // A sheet cell (uv tiling, unrotated): the cell's window of the texture.
    let flags = b.rim[3].round().max(0.0) as u32;
    let (mode, tenths) = (flags & 3, (flags >> 2) & 4095);
    if mode == 1 && tenths == 0 {
        let [tx, ty, ox, oy] = b.tile;
        for (row, t, o) in [(&mut u, tx, ox), (&mut v, ty, oy)] {
            // (w − 1/2)·t + 1/2 + o
            row[0] *= t;
            row[1] *= t;
            row[2] = (row[2] - 0.5) * t + 0.5 + o;
        }
        let (hx, hy) = (tx.abs() * 0.5, ty.abs() * 0.5);
        win = [0.5 + ox - hx, 0.5 + oy - hy, 0.5 + ox + hx, 0.5 + oy + hy];
    }
    Some([[u[0], u[1], u[2], 0.0], [v[0], v[1], v[2], 0.0], win])
}

impl Editor {
    /// Once a frame, before any gather: bind every masked sprite's mask
    /// shader with this frame's map, and let go of sprites no longer masked.
    pub(crate) fn refresh_sprite_masks(&mut self) {
        if self.gpu.is_none() || self.raster.is_none() {
            return;
        }
        let masked: Vec<(Entity, floptle_core::SpriteMask)> =
            self.world.query::<floptle_core::SpriteMask>().map(|(e, m)| (e, *m)).collect();
        if masked.is_empty() && self.mask_binds.is_empty() {
            return;
        }
        if !masked.is_empty() {
            self.ensure_flsl_shader(MASK_SHADER);
        }
        let Some((compiled, shader)) = self.flsl_cache.get(MASK_SHADER).and_then(|c| c.compiled.clone()) else {
            return;
        };
        let mut seen = HashSet::new();
        let mut plans = Vec::new();
        for (e, m) in masked {
            // A shader of its own wins; a sliced sprite has no one plane.
            if self.flsl_binds.contains_key(&e) {
                continue;
            }
            let mat = self.world.get::<Material>(e);
            if mat.is_some_and(|m| m.slice.iter().any(|v| *v > 0.0)) {
                continue;
            }
            let unlit = mat.is_some_and(|m| m.unlit)
                || crate::draw_2d::lit_2d_rank(&self.world, &self.project, e, true, u64::MAX).is_some();
            let (Some((a, _)), Some((b, mask_tex))) = (sprite_quad(self, e), sprite_quad(self, m.by)) else {
                continue;
            };
            let Some([mu, mv, win]) = mask_map(&a, &b) else { continue };
            let mode = [if m.cut { 1.0 } else { 0.0 }, if unlit { 1.0 } else { 0.0 }, 0.0, 0.0];
            let params = compiled.pack_params(
                &|name| match name {
                    "maskU" => Some(mu),
                    "maskV" => Some(mv),
                    "maskWin" => Some(win),
                    "maskMode" => Some(mode),
                    _ => None,
                },
                &|_| None,
            );
            seen.insert(e);
            plans.push((e, params, mask_tex));
        }
        let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) else { return };
        for (e, params, mask_tex) in plans {
            crate::shaders::apply_flsl_bind(
                &mut self.mask_binds,
                &mut self.flsl_pool,
                gpu,
                raster,
                (e, shader, params, vec![mask_tex], vec![false]),
            );
        }
        crate::shaders::retire_binds(&mut self.mask_binds, &mut self.flsl_pool, |e, _| seen.contains(e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mask_shader_compiles() {
        crate::shaders::compile_fragment_validated(MASK_SRC).expect("the engine's mask shader compiles");
    }

    fn quad(model: Mat4) -> floptle_render::InstanceRaw {
        let mut r = floptle_render::instance_of_mat(model, &floptle_render::MaterialParams::flat([1.0; 3]));
        r.rim[3] = 0.0;
        r.tile = [0.0; 4];
        r
    }

    fn at(m: [[f32; 4]; 3], x: f32, y: f32) -> (f32, f32) {
        (m[0][0] * x + m[0][1] * y + m[0][2], m[1][0] * x + m[1][1] * y + m[1][2])
    }

    /// The same quad maps onto itself: its corners to the texture's corners.
    #[test]
    fn a_quad_masked_by_itself_reads_its_own_uv() {
        use floptle_core::math::Vec3;
        let m = Mat4::from_translation(Vec3::new(3.0, -2.0, 0.0)) * Mat4::from_scale(Vec3::new(2.0, 5.0, 1.0));
        let map = mask_map(&quad(m), &quad(m)).unwrap();
        let h = crate::matter_catalog::PRIMITIVE_HALF;
        let (u, v) = at(map, -h, h);
        assert!(u.abs() < 1e-5 && v.abs() < 1e-5, "top-left is uv 0,0: {u},{v}");
        let (u, v) = at(map, h, -h);
        assert!((u - 1.0).abs() < 1e-5 && (v - 1.0).abs() < 1e-5, "bottom-right is uv 1,1: {u},{v}");
    }

    /// A mask twice the size, sharing a centre: the masked quad covers the
    /// middle half of the mask's picture.
    #[test]
    fn a_bigger_mask_is_read_over_its_middle() {
        use floptle_core::math::Vec3;
        let a = Mat4::from_scale(Vec3::new(1.0, 1.0, 1.0));
        let b = Mat4::from_scale(Vec3::new(2.0, 2.0, 1.0));
        let map = mask_map(&quad(a), &quad(b)).unwrap();
        let h = crate::matter_catalog::PRIMITIVE_HALF;
        let (u, v) = at(map, -h, h);
        assert!((u - 0.25).abs() < 1e-5 && (v - 0.25).abs() < 1e-5, "{u},{v}");
        let (u, v) = at(map, h, -h);
        assert!((u - 0.75).abs() < 1e-5 && (v - 0.75).abs() < 1e-5, "{u},{v}");
    }

    /// A mask showing one cell of a sheet reads that cell's window.
    #[test]
    fn a_sheet_mask_reads_its_cell() {
        let mut b = quad(Mat4::IDENTITY);
        // Cell 1 of a 2 × 1 sheet: half the width, shifted a quarter right.
        b.rim[3] = 1.0;
        b.tile = [0.5, 1.0, 0.25, 0.0];
        let map = mask_map(&quad(Mat4::IDENTITY), &b).unwrap();
        assert_eq!(map[2], [0.5, 0.0, 1.0, 1.0], "the window is the right half");
        let h = crate::matter_catalog::PRIMITIVE_HALF;
        let (u, _) = at(map, -h, 0.0);
        assert!((u - 0.5).abs() < 1e-5, "{u}");
    }
}

/// **A sprite clipped by another sprite's picture draws only inside it, and
/// cut by it only outside it.** A red square two units wide, masked by a
/// white disc sprite one unit across sitting to its right: clipped, the
/// square's middle is gone and the disc's middle is red; cut, the other way
/// round. The disc node is hidden, as a mask usually is, and is still read.
#[cfg(all(test, feature = "editor-ui"))]
#[test]
fn a_sprite_is_clipped_and_cut_by_another_sprites_picture() {
    use floptle_core::math::{DVec3, Quat};
    use floptle_core::transform::Transform;
    let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
    let dir = std::env::temp_dir().join(format!("floptle-mask-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();
    std::fs::write(
        dir.join("art/square.svg"),
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="#ff0000"/></svg>"##,
    )
    .unwrap();
    std::fs::write(
        dir.join("art/disc.svg"),
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><circle cx="16" cy="16" r="16" fill="#ffffff"/></svg>"##,
    )
    .unwrap();
    ed.project_root = dir.clone();
    let sprite = |ed: &mut Editor, tex: &str, ppu: f32, x: f64| {
        let e = ed.world.spawn();
        let mut t = Transform::IDENTITY;
        t.translation = DVec3::new(x, 0.0, 0.0);
        ed.world.insert(e, t);
        ed.world.insert(e, Matter::Sprite { ppu, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
        ed.world.insert(e, Material { texture: Some(tex.into()), unlit: true, ..Default::default() });
        let _ = ed.ensure_texture(tex);
        e
    };
    // 64 px at 32 ppu: two units. The disc: 32 px at 32 ppu, one unit, its
    // centre half a unit right of the square's.
    let square = sprite(&mut ed, "art/square.svg", 32.0, 0.0);
    let disc = sprite(&mut ed, "art/disc.svg", 32.0, 0.5);
    ed.world.insert(disc, floptle_core::Visible(false));
    let w = 256u32;
    let cam = floptle_render::RenderCamera::new(
        DVec3::new(0.0, 0.0, 10.0),
        Quat::IDENTITY,
        floptle_render::Projection::of_camera(1.0, true, 4.0, 0.05, 1000.0),
    );
    // Four units across 256 pixels: 64 pixels a unit, the origin at 128.
    let red_at = |px: &[u8], x: f32| -> bool {
        let col = (128.0 + x * 64.0) as u32;
        let i = (((w / 2) * w + col) * 4) as usize;
        px[i] > 128 && px[i + 1] < 64
    };
    let shoot = |ed: &mut Editor| crate::shot::render_frame_pixels(ed, &cam, None, w, w, u32::MAX, false).expect("device");
    let px = shoot(&mut ed);
    assert!(red_at(&px, -0.6) && red_at(&px, 0.5), "unmasked, the square is red throughout");
    ed.world.insert(square, floptle_core::SpriteMask { by: disc, cut: false });
    let px = shoot(&mut ed);
    if let Ok(out) = std::env::var("MASK_OUT") {
        floptle_image::io::save_png(std::path::Path::new(&format!("{out}/mask_clip.png")), &px, w, w).unwrap();
    }
    assert!(red_at(&px, 0.5), "clipped, the disc's middle is red");
    assert!(!red_at(&px, -0.6), "clipped, the square's left is gone");
    ed.world.insert(square, floptle_core::SpriteMask { by: disc, cut: true });
    let px = shoot(&mut ed);
    assert!(!red_at(&px, 0.5), "cut, the disc's middle is a hole");
    assert!(red_at(&px, -0.6), "cut, the square's left stays");
    // Move the mask: the hole follows it.
    let mut t = Transform::IDENTITY;
    t.translation = DVec3::new(-0.5, 0.0, 0.0);
    ed.world.insert(disc, t);
    let px = shoot(&mut ed);
    assert!(red_at(&px, 0.6) && !red_at(&px, -0.5), "the hole moved with the mask");
    ed.world.remove::<floptle_core::SpriteMask>(square);
    let px = shoot(&mut ed);
    assert!(red_at(&px, -0.5) && red_at(&px, 0.5), "with the mask gone the square is whole");
    assert!(ed.mask_binds.is_empty(), "and its binding is let go");
    let _ = std::fs::remove_dir_all(&dir);
}
