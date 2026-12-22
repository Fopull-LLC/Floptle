//! Offscreen views: the Inspector's asset/material preview, the camera
//! preview, the split Game viewport, and camera-node authority helpers.

use floptle_core::Entity;
use floptle_core::Matter;
use floptle_core::Name;
use floptle_core::math::Mat3;
use floptle_core::math::Mat4;
use floptle_core::math::Quat;
use floptle_core::math::Vec3;
use floptle_core::transform::Transform;
use floptle_render::Globals;
use floptle_render::Gpu;
use floptle_render::InstanceRaw;
use floptle_render::MaterialParams;
use floptle_render::MeshId;
use floptle_render::Projection;
use floptle_render::RenderCamera;
use floptle_render::TexId;
use floptle_render::instance_of;
use floptle_render::instance_of_mat;
use std::path::Path;
use crate::assets::{is_material, is_model, is_texture};
use crate::dock::EditorTab;
#[cfg(feature = "editor-ui")]
use crate::dock::{game_tab_active, scene_and_game_split};
use crate::shading::{material_params, post_process_uniforms};
use crate::Editor;
#[cfg(feature = "editor-ui")]
use crate::{Egui, PreviewTarget, PreviewView, scene_hit};

/// The colour and depth textures an offscreen scene render needs.
///
/// Shared, because there are two callers and the depth usage flags are
/// load-bearing in a way that is invisible from the call site: without
/// `COPY_DST` the opaque depth prepass cannot prime the buffer, and every
/// effect that reads it (contact shadows, shoreline foam, reflections, lamp
/// shadows) silently takes its "nothing to report" branch. A second copy of
/// this that drifted by one flag would render a different world and look
/// almost right.
///
/// `extra_color` is what the caller adds on top: egui's targets are sampled
/// (`TEXTURE_BINDING`, added here), and `floptle shot`'s is read back
/// (`COPY_SRC`).
pub(crate) fn offscreen_textures(
    gpu: &Gpu,
    w: u32,
    h: u32,
    label: &str,
    extra_color: wgpu::TextureUsages,
) -> (wgpu::Texture, wgpu::Texture) {
    let srgb = gpu.surface_format();
    let linear = srgb.remove_srgb_suffix();
    let view_formats: &[wgpu::TextureFormat] = if linear != srgb { &[linear] } else { &[] };
    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: srgb,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | extra_color,
        view_formats,
    });
    let depth = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: Gpu::DEPTH_FORMAT,
        // TEXTURE_BINDING so a viewport's SSAO pass can sample this depth (harmless for
        // the previews that never do). COPY_DST so the opaque depth prepass can
        // prime it — that is what lets a docked Game panel have the contact
        // shadows, shoreline foam, reflections and lamp shadows the window has.
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    (color, depth)
}

/// Create a `w×h` offscreen colour+depth target the scene renders into, and
/// register its colour with egui so a tab or inspector can draw it as an
/// `Image`.
///
/// The colour texture is the sRGB surface format, so the raster, raymarch and
/// post pipelines (all built against `surface_format()`) render into it
/// unchanged and the render-target view stays sRGB. egui is handed a non-sRGB
/// view of the same texture: egui-wgpu treats a sampled native texture as
/// already gamma-encoded and decodes it once in its shader, so sampling
/// through an sRGB-format view would decode a second time and display the
/// offscreen view ~40% too dark. A linear view makes egui sample the stored
/// bytes verbatim, so the docked Game view, camera POV and asset preview match
/// the surface. On a non-sRGB surface `remove_srgb_suffix()` is a no-op.
#[cfg(feature = "editor-ui")]
fn make_offscreen_target(
    gpu: &Gpu,
    egui: &mut Egui,
    w: u32,
    h: u32,
    label: &str,
    filter: wgpu::FilterMode,
    // Does the scene draw into this target? Then it needs its own terminal pass
    // to get from the floating-point scene format down to the sRGB texture egui
    // shows. A target that only receives an already-finished picture (the docked
    // Game view, the UI designer) does not.
    scene: bool,
) -> PreviewTarget {
    let (w, h) = (w.max(1), h.max(1));
    let linear = gpu.surface_format().remove_srgb_suffix();
    let (color, depth) =
        offscreen_textures(gpu, w, h, label, wgpu::TextureUsages::TEXTURE_BINDING);
    // sRGB view = render target (pipeline unchanged); linear view = what egui samples.
    let color_view = color.create_view(&wgpu::TextureViewDescriptor::default());
    let egui_view = color.create_view(&wgpu::TextureViewDescriptor {
        format: Some(linear),
        ..Default::default()
    });
    let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
    let tex_id = egui.renderer.register_native_texture(&gpu.device, &egui_view, filter);
    let post = scene.then(|| floptle_render::PostStack::new(gpu, w, h));
    PreviewTarget { color_view, depth_view, depth_tex: depth, tex_id, post }
}

impl Editor {
    // ---- asset preview (Inspector) ------------------------------------------
    /// Lazily create the 320² offscreen target the asset preview renders into, and
    /// register its color view with egui so the Inspector can draw it as an image.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn ensure_preview_target(&mut self) {
        if self.preview.is_some() {
            return;
        }
        let (Some(gpu), Some(egui)) = (self.gpu.as_ref(), self.egui.as_mut()) else { return };
        // Linear: this small turntable preview is a downscale of a larger render.
        self.preview =
            Some(make_offscreen_target(gpu, egui, 320, 320, "preview", wgpu::FilterMode::Linear, true));
    }

    /// (Re)load a selected texture asset into an egui texture handle for preview.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn ensure_preview_image(&mut self, path: &str) {
        if self.preview_image.as_ref().is_some_and(|(p, _, _)| p == path) {
            return;
        }
        let Some(egui) = self.egui.as_ref() else { return };
        if let Some(img) = floptle_assets::load_texture(Path::new(path)) {
            // true dimensions — shown as the "N×N px" label and used for aspect.
            let dims = [img.width as usize, img.height as usize];
            // A texture larger than the GPU's max 2D dimension (e.g. an 8400px-wide
            // sprite sheet) would panic egui's wgpu upload the instant it's selected.
            // A preview only ever displays at a few hundred px, so upload a
            // downscaled copy while keeping the true dims for the label.
            const PREVIEW_MAX: u32 = 2048;
            let upload = if img.width > PREVIEW_MAX || img.height > PREVIEW_MAX {
                let s = PREVIEW_MAX as f32 / img.width.max(img.height) as f32;
                let w = ((img.width as f32 * s).floor() as u32).max(1);
                let h = ((img.height as f32 * s).floor() as u32).max(1);
                floptle_assets::load_texture_sized(Path::new(path), w, h).unwrap_or(img)
            } else {
                img
            };
            let color = egui::ColorImage::from_rgba_unmultiplied(
                [upload.width as usize, upload.height as usize],
                &upload.pixels,
            );
            let handle = egui.ctx.load_texture(
                format!("preview:{path}"),
                color,
                egui::TextureOptions::LINEAR,
            );
            self.preview_image = Some((path.to_string(), handle, dims));
        }
    }

    /// Each frame: build the Inspector preview for the selected asset. Models and
    /// material presets render as a turntable-spinning subject into the offscreen
    /// target; textures load as an egui image.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn update_asset_preview(&mut self, dt: f32) {
        let Some(path) = self.selected_asset.clone() else {
            self.preview_material = None;
            return;
        };
        if is_texture(&path) {
            self.ensure_preview_image(&path);
            return;
        }
        if !is_model(&path) && !is_material(&path) {
            return;
        }
        if self.preview_spinning {
            self.preview_spin += dt * 0.8;
        }

        // Resolve the subject into drawable parts + a bounding radius. Rigged
        // models supply a per-part rest matrix (their parts are node-local).
        let mut parts: Vec<(MeshId, Option<TexId>)> = Vec::new();
        let mut part_mats: Option<Vec<Mat4>> = None;
        let mut radius = 1.0f32;
        let mut mat = MaterialParams::flat([0.8, 0.8, 0.82]);
        let is_mat = is_material(&path);
        if is_model(&path) {
            if !self.import_model(&path) {
                return;
            }
            if let Some(a) = self.mesh_registry.get(&path) {
                radius = (a.size * 0.5).max(0.2);
                parts = a.parts.iter().map(|m| (*m, None)).collect();
                if let Some(rig) = a.rig.as_ref() {
                    part_mats = Some(
                        rig.part_nodes
                            .iter()
                            .map(|&n| rig.rest_world.get(n).copied().unwrap_or(Mat4::IDENTITY))
                            .collect(),
                    );
                }
            }
        } else {
            // Material preset: (re)load it from the loaded presets by file stem.
            if self.preview_material.as_ref().is_none_or(|(p, _)| p != &path) {
                let stem = Path::new(&path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                if let Some((_, doc)) = self.materials.iter().find(|(n, _)| *n == stem) {
                    self.preview_material = Some((path.clone(), doc.to_material()));
                }
            }
            if let Some((_, material)) = self.preview_material.clone() {
                let tex = material.texture.as_ref().and_then(|t| self.ensure_texture(t));
                mat = material_params(&material);
                radius = 0.85;
                if let Some(s) = self.mesh_ids.get(1).copied() {
                    parts.push((s, tex));
                }
            }
        }
        if parts.is_empty() {
            return;
        }

        // Turntable camera: orbit the subject, looking at the origin (the subject is
        // drawn camera-relative since the view matrix carries no translation).
        let dist = (radius * 3.0 * self.preview_zoom).max(0.4);
        let a = self.preview_spin;
        let eye = Vec3::new(a.cos() * dist, radius * 0.55, a.sin() * dist);
        let fwd = (Vec3::ZERO - eye).normalize();
        let right = fwd.cross(Vec3::Y).normalize();
        let up = right.cross(fwd);
        let rot = Quat::from_mat3(&Mat3::from_cols(right, up, -fwd));
        let cam = RenderCamera::new(
            eye.as_dvec3(),
            rot,
            Projection::Perspective { fov_y: 0.7, near: 0.02, far: 1000.0 },
        );
        let vp = cam.view_proj(1.0);
        let model = Mat4::from_translation(-eye); // obj at origin, camera-relative
        let instances: Vec<(MeshId, Option<TexId>, InstanceRaw)> = parts
            .iter()
            .enumerate()
            .map(|(i, (m, t))| {
                let local = part_mats
                    .as_ref()
                    .and_then(|v| v.get(i))
                    .copied()
                    .unwrap_or(Mat4::IDENTITY);
                let raw = if is_mat {
                    instance_of_mat(model * local, &mat)
                } else {
                    instance_of(model * local, [1.0, 1.0, 1.0])
                };
                (*m, *t, raw)
            })
            .collect();
        let l = Vec3::new(0.5, 0.8, 0.6).normalize();
        let globals = Globals {
            view_proj: vp.to_cols_array_2d(),
            light_dir: [l.x, l.y, l.z, 0.0],
            light_color: [1.0, 0.98, 0.93, 0.0],
            ambient: [0.30, 0.32, 0.38, 0.0],
            ..Default::default()
        };

        self.ensure_preview_target();
        // The scene's own tonemap, so a material reads here the way it will read
        // in the game. Nothing else from the scene's post chain: a turntable
        // should not inherit its vignette or its depth of field.
        let look = floptle_render::PostSettings {
            tonemap: crate::shading::post_process_uniforms(&self.world).0.tonemap,
            ..Default::default()
        };
        let glass = self.project.glass_refraction_resolved();
        if let (Some(gpu), Some(raster), Some(preview)) =
            (self.gpu.as_ref(), self.raster.as_mut(), self.preview.as_ref())
        {
            // …and none of the project's era artefacts, for the same reason the
            // vignette is left out: this is a picture of a material, not a
            // picture of the game. A screen-grid snap sized for the game view
            // would mangle a thumbnail this small, and the frame would then be
            // showing an artefact of the preview rather than the surface.
            //
            // Said explicitly rather than left to run order. The turntable is
            // drawn before the frame sets the project's defaults, so it would
            // happen to inherit last frame's — right today by accident, and
            // wrong the moment anything moves.
            raster.set_retro_defaults(floptle_core::Retro::default());
            // The project's Glass setting, though, IS the material: a pane
            // previewed as a lens would show a look the game never draws.
            raster.set_refraction_default(glass);
            raster.draw_scene(
                gpu,
                preview.scene_view(),
                &preview.depth_view,
                globals,
                &instances,
                Some([0.07, 0.08, 0.10, 1.0]),
                None, // no field: previews don't receive scene shadows/AO
            );
            preview.resolve(gpu, &look);
        }
    }

    /// Lazily create the 16:9 offscreen target the selected-camera POV preview renders
    /// into, registering its color view with egui as a texture id for the Inspector.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn ensure_cam_preview_target(&mut self) {
        if self.cam_preview.is_some() {
            return;
        }
        let (Some(gpu), Some(egui)) = (self.gpu.as_ref(), self.egui.as_mut()) else { return };
        self.cam_preview =
            Some(make_offscreen_target(gpu, egui, 320, 180, "cam-preview", wgpu::FilterMode::Linear, true));
    }

    /// The projection camera node `e` describes, its own planes included:
    /// the one place a Camera component becomes a [`Projection`] for the
    /// Game view, a render target, a stacked camera and a shot.
    pub(crate) fn camera_projection(world: &floptle_core::World, e: floptle_core::Entity) -> Option<Projection> {
        match world.get::<Matter>(e) {
            Some(Matter::Camera { fov_y, ortho, ortho_height, near, far, .. }) => {
                Some(Projection::of_camera(*fov_y, *ortho, *ortho_height, *near, *far))
            }
            _ => None,
        }
    }

    /// Each frame: if a single Camera node is selected, render the scene from its POV
    /// into the 16:9 offscreen target so the Inspector can show what it sees. Mirrors
    /// the main render path (raster meshes + raymarch blobs/terrain), camera-relative
    /// to the selected camera.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn update_camera_preview(&mut self, elapsed: f32) {
        let Some(e) = self.selection.last().copied() else { return };
        let mask = match self.world.get::<Matter>(e) {
            Some(Matter::Camera { cull_mask, .. }) => *cull_mask,
            _ => return,
        };
        let Some(proj) = Self::camera_projection(&self.world, e) else { return };
        let wt = floptle_core::world_transform(&self.world, e);
        let cam = RenderCamera::new(wt.translation, wt.rotation, proj);
        self.ensure_cam_preview_target();
        let Some((cv, dv)) =
            self.cam_preview.as_ref().map(|p| (p.scene_view().clone(), p.depth_view.clone()))
        else {
            return;
        };
        // A thumbnail of a camera's view: no prepass and no reflection history.
        // It is a 320×180 orientation aid, not a view of the game.
        self.render_world_into(
            &cv, &dv, &cam, 16.0 / 9.0, elapsed, mask, None, (320, 180), Default::default(),
        );
        let look = floptle_render::PostSettings {
            tonemap: crate::shading::post_process_uniforms(&self.world).0.tonemap,
            ..Default::default()
        };
        if let (Some(gpu), Some(p)) = (self.gpu.as_ref(), self.cam_preview.as_ref()) {
            p.resolve(gpu, &look);
        }
    }

    /// A1 render targets: every camera with a non-empty `target` name renders
    /// the world into its live `rt:<name>` texture — before any pass that
    /// might sample it (the main surface, the game viewport, previews).
    /// Runs in edit mode too, so a cockpit screen shows its feed while you
    /// place it.
    ///
    /// Each target carries its own size and refresh rate, and
    /// the two things this cannot serve — more targets than
    /// [`Matter::TARGET_LIMIT`], and two cameras claiming one name — are
    /// reported once each rather than dropped quietly. See
    /// [`crate::render_targets`] for the decision itself.
    pub(crate) fn update_render_targets(&mut self, elapsed: f32) {
        let reqs = crate::render_targets::target_requests(&self.world);
        if reqs.is_empty() {
            return;
        }
        let plan = crate::render_targets::plan_render_targets(
            reqs,
            elapsed,
            &self.render_target_last,
        );
        for name in plan.dropped.iter().chain(plan.duplicates.iter()) {
            // Warned once per name: a per-frame log line would bury everything
            // else in the Console, and this is a scene-authoring mistake that
            // does not change until the scene does.
            if self.render_target_warned.insert(name.clone()) {
                if plan.dropped.contains(name) {
                    log::warn!(
                        "render target \"{name}\" is not being drawn: a scene may hold {} live \
                         targets and this one is past the limit. Lower a camera's refresh rate \
                         and share one target, or clear the `target` on a camera that no longer \
                         needs one.",
                        Matter::TARGET_LIMIT
                    );
                } else {
                    log::warn!(
                        "render target \"{name}\" is claimed by more than one camera — only the \
                         first draws. Two cameras writing one texture would flicker between two \
                         viewpoints; give each its own target name."
                    );
                }
            }
        }
        for r in plan.draw {
            // Allocate on first use, and RE-allocate when the camera asks for a
            // different size — otherwise a script that resizes its minimap gets
            // the old texture and nothing says why.
            let stale = self
                .render_targets
                .get(&r.name)
                .is_none_or(|t| (t.w, t.h) != (r.w, r.h));
            if stale {
                let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) else {
                    return;
                };
                let (tex, color, depth) = raster.register_render_target(gpu, r.w, r.h);
                // The registry key materials/UI use. Stale entries from renamed
                // targets keep their last frame — harmless, and re-rendered the
                // moment a camera claims the name again.
                self.texture_registry.insert(format!("rt:{}", r.name), tex);
                self.render_targets.insert(
                    r.name.clone(),
                    crate::render_targets::RenderTarget { tex, color, depth, w: r.w, h: r.h },
                );
            }
            let (tex, cv, dv) = {
                let s = &self.render_targets[&r.name];
                (s.tex, s.color.clone(), s.depth.clone())
            };
            let wt = floptle_core::world_transform(&self.world, r.e);
            let cam = RenderCamera::new(
                wt.translation,
                wt.rotation,
                Self::camera_projection(&self.world, r.e)
                    .unwrap_or_else(|| Projection::of_camera(r.fov_y, r.ortho, r.ortho_height, Matter::CAMERA_NEAR, Matter::CAMERA_FAR)),
            );
            // skip_tex = its own target: a camera can film another camera's
            // screen, never its own mid-pass (wgpu forbids it).
            self.render_world_into(
                &cv,
                &dv,
                &cam,
                r.w as f32 / r.h as f32,
                elapsed,
                r.mask,
                Some(tex),
                (r.w, r.h),
                crate::offscreen::OffscreenOpts { draws: r.draws, ..Default::default() },
            );
            // No post runs on a render target: nothing reads its depth after,
            // and the layers laid over after depth of field go straight on.
            let (size, n) = self.draw_camera_stack_over(r.e, &cv, (r.w, r.h), r.w as f32 / r.h as f32, elapsed, None);
            if let Some(gpu) = self.gpu.as_ref() {
                self.camera_stacks.composite_after(gpu, size, n, &cv);
            }
            // A clear leaves the target holding premultiplied colour (see
            // `CameraDraws::clear`); the UI draws it back as straight.
            if let Some(uir) = self.ui_render.as_mut() {
                uir.set_premultiplied(tex, r.draws.clear.is_some());
            }
            self.render_target_last.insert(r.name, elapsed);
        }
    }

    /// Lazily (re)create the Game viewport's offscreen target at `w`×`h` pixels, freeing
    /// the previous egui texture registration on resize.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn ensure_game_vp(&mut self, w: u32, h: u32) {
        let (w, h) = (w.max(16), h.max(16));
        if self.game_vp.is_some() && self.game_vp_dims == (w, h) {
            return;
        }
        let (Some(gpu), Some(egui)) = (self.gpu.as_ref(), self.egui.as_mut()) else { return };
        if let Some(old) = self.game_vp.take() {
            egui.renderer.free_texture(&old.tex_id);
        }
        // Nearest: the game view is rendered at ~1:1 with its on-screen rect, so a
        // Nearest blit stays pixel-crisp (a Linear blit softens hard-edged low-res /
        // pixel-art textures by a sub-pixel — the "blurry despite nearest filtering"
        // report). The main Scene viewport renders direct-to-surface and was already crisp.
        self.game_vp =
            Some(make_offscreen_target(gpu, egui, w, h, "game-vp", wgpu::FilterMode::Nearest, false));
        self.game_vp_dims = (w, h);
        // Create the viewport's own post chain lazily; its actual size + retro mode are
        // set by `configure` every frame in update_game_viewport (retro composites at the
        // internal res, not the panel res), so we don't resize it here — that would
        // reallocate all its targets twice on a resize frame.
        if self.game_post.is_none() {
            self.game_post = Some(floptle_render::PostStack::new(gpu, w, h));
        }
    }

    /// The camera the game is seen through, and its cull mask: the active
    /// camera node, or the editor's own camera when there is none.
    pub(crate) fn game_camera(&self) -> (RenderCamera, u32) {
        match floptle_core::active_camera(&self.world) {
            Some(e) => {
                let cull_mask = match self.world.get::<Matter>(e) {
                    Some(Matter::Camera { cull_mask, .. }) => *cull_mask,
                    _ => u32::MAX,
                };
                let proj = Self::camera_projection(&self.world, e).unwrap_or_else(|| {
                    Projection::of_camera(60f32.to_radians(), false, Matter::ORTHO_HEIGHT, Matter::CAMERA_NEAR, Matter::CAMERA_FAR)
                });
                let wt = floptle_core::world_transform(&self.world, e);
                (RenderCamera::new(wt.translation, wt.rotation, proj), cull_mask)
            }
            None => (self.camera.render_camera(), u32::MAX),
        }
    }

    /// Render the active-camera "game" view into its own offscreen target sized to the
    /// Game tab's rect, whenever a docked (non-fullscreen) Game tab is front — single-view
    /// or split. The tab then blits this at its exact rect+aspect, so the game view is
    /// always framed to its panel and never spills the full-window render behind other
    /// tabs. (A fullscreen Game tab renders straight to the surface — it fills the window.)
    #[cfg(feature = "editor-ui")]
    pub(crate) fn update_game_viewport(&mut self, elapsed: f32) {
        if !self.game_offscreen() {
            return;
        }
        let (tab_org, tab_px) =
            self.game_tab_px().unwrap_or(([0.0, 0.0], [640.0, 360.0]));
        let (w, h) = (tab_px[0] as u32, tab_px[1] as u32);
        self.ensure_game_vp(w, h);
        let Some((cv, dv, dtex)) = self
            .game_vp
            .as_ref()
            .map(|p| (p.color_view.clone(), p.depth_view.clone(), p.depth_tex.clone()))
        else {
            return;
        };
        // Only once the tab has actually reported a rect. Publishing the
        // placeholder size would have `camera.exists()` answer yes with numbers
        // off by the whole layout.
        let publish_view = self.game_rect.is_some();
        // An offscreen viewport target the editor made — always samplable.
        self.render_game_into(cv, dv, Some(dtex), tab_org, tab_px, elapsed, publish_view, true);
    }

    /// **Draw the game exactly as a build shows it, into `cv`.**
    ///
    /// The one path that both hosts of a running game take: the editor's docked
    /// Game tab (into a panel-sized offscreen texture) and the standalone
    /// player (straight into the swapchain). Scene, world canvases, the post
    /// chain, the retro upscale and the screen-space game UI, in that order.
    ///
    /// It is one function because the docked tab's whole promise is that it
    /// shows what a build shows — and a second copy of this sequence is exactly
    /// how the two would come to disagree, in a way only a player would ever
    /// see. Everything host-specific is a parameter:
    ///
    /// * `cv` / `dv` / `dtex` — the final colour target, its depth view, and
    ///   the depth texture behind that view. The texture is what lets the
    ///   opaque prepass run, and therefore what makes contact shadows,
    ///   reflections and lamp shadows appear at all; a view cannot be asked for
    ///   it. Ignored in retro mode, which has its own depth.
    /// * `org` / `px` — where the target sits in window pixels and how big it
    ///   is, which is the space `input.mouse()` reports in. The player fills
    ///   the window, so it passes the origin and the window size.
    /// * `publish_view` — whether to hand the camera's projection to scripts
    ///   (`camera.worldToScreen`). False while the host does not yet know its
    ///   own rect.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_game_into(
        &mut self,
        cv: wgpu::TextureView,
        dv: wgpu::TextureView,
        dtex: Option<wgpu::Texture>,
        tab_org: [f32; 2],
        tab_px: [f32; 2],
        elapsed: f32,
        publish_view: bool,
        target_samplable: bool,
    ) {
        let (w, h) = (tab_px[0].max(1.0) as u32, tab_px[1].max(1.0) as u32);
        // The player has no `ensure_game_vp` to have made this for it, and the
        // chain is the only route from the scene's floating-point target to a
        // displayable one — so it is created on demand rather than assumed.
        if self.game_post.is_none()
            && let Some(gpu) = self.gpu.as_ref()
        {
            self.game_post = Some(floptle_render::PostStack::new(gpu, w, h));
        }
        // The active gameplay camera, or the editor camera if the scene has none.
        let active = floptle_core::active_camera(&self.world);
        let (cam, cull_mask) = self.game_camera();
        let panel_aspect = w.max(1) as f32 / h.max(1) as f32;
        // The camera projects at the aspect of the target the scene composites
        // into — which is the panel's, unless a retro width is pinned. See
        // `ProjectConfigDoc::render_aspect`.
        let aspect = self.project.render_aspect(panel_aspect);
        // Feed the map's world→screen picker: this target's rect in full-window
        // physical pixels, matching the cursor space `input.mouse()` reports.
        if publish_view {
            // Screen-space `draw.rect` arrives in this same cursor space.
            self.game_view_origin = [tab_org[0], tab_org[1]];
            let vp = cam.view_proj(aspect);
            self.script_host.set_view(floptle_script::ViewInfo {
                view_proj: vp.to_cols_array(),
                cam_world: [cam.world_position.x, cam.world_position.y, cam.world_position.z],
                vp_x: tab_org[0],
                vp_y: tab_org[1],
                vp_w: tab_px[0],
                vp_h: tab_px[1],
                fov_y: cam.projection.fov_y(),
                ortho_height: cam.projection.ortho_height().unwrap_or(0.0),
                valid: true,
                camera: active.map(|e| e.index()),
                proj: cam.proj_matrix(aspect).to_cols_array(),
            });
        }
        // Script `gizmo.*` shapes for the docked game tab, projected through the
        // gameplay camera into that tab's own rect (the Scene view's set is projected
        // for a different camera entirely and would land nowhere near).
        self.game_gizmo_lines.clear();
        if self.game_gizmos && self.gizmo_filter.script && !self.script_gizmos.is_empty() {
            crate::viz::project_script_gizmos(
                &self.script_gizmos,
                cam.world_position,
                cam.view_proj(aspect),
                floptle_core::math::Vec2::new(tab_org[0], tab_org[1]),
                floptle_core::math::Vec2::new(tab_px[0], tab_px[1]),
                &mut self.game_gizmo_lines,
            );
        }
        let (mut post_settings, _) = post_process_uniforms(&self.world);
        // The Game panel gets the player's colour-vision filter too — the whole
        // point of it being a player setting is that it applies wherever the game
        // is shown.
        post_settings.color_filter = self.access.color_filter.lane();
        post_settings.color_filter_strength = self.access.color_filter_strength;
        post_settings.simulate_deficiency = self.access.simulate_deficiency;
        // Film grain needs a clock or it is a dirty lens, not film. Reduced
        // motion is not applied here: grain is texture, not
        // movement, and freezing it makes it more of a fixed pattern to look at.
        post_settings.time = self.fog_time;
        post_settings.fxaa = crate::shading::fxaa_on(&self.project);
        let retro_on = self.project.retro;
        // Composited somewhere smaller and upscaled: retro mode, or a render
        // scale below 1. Either way the scene and post run on the small
        // target and one blit brings the picture up to the panel.
        let lowres = self.project.composite_size(w, h);
        let scaled_on = lowres.is_some();
        let defer_lines = self.script_host.native_lines();

        // Composited resolution: the retro internal res in retro mode (so post/AO/dither
        // land on the same chunky pixel grid as the fullscreen view, then upscale), the
        // render scale's fraction of the panel, else the panel res. This mirrors the
        // surface path so a docked/split Game tab looks identical to fullscreen
        // instead of rendering crisp + unprocessed.
        let (cw, ch) = lowres.unwrap_or((w, h));
        if let Some(gpu) = self.gpu.as_ref() {
            // The game's own retro pass, sized to the panel aspect (the shared `retro` is
            // window-sized, and same-frame reuse would fight the surface render).
            if scaled_on {
                match self.game_retro.as_mut() {
                    Some(r) if r.resolution() == (cw, ch) => {}
                    Some(r) => r.resize_to(gpu, cw, ch),
                    None => {
                        let mut r = floptle_render::Retro::new(gpu, ch);
                        r.resize_to(gpu, cw, ch);
                        self.game_retro = Some(r);
                    }
                }
                if let Some(r) = self.game_retro.as_mut() {
                    r.set_smooth(gpu, !retro_on);
                    r.set_sharpness(gpu, self.render_sharpness.unwrap_or(floptle_render::retro::DEFAULT_SHARPNESS));
                    r.set_fsr(gpu, self.project.upscale_resolved() == floptle_scene::UpscaleDoc::Fsr1);
                }
            }
            // Always configured, not only when an effect is on: the chain is
            // the only route from the scene's floating-point target to the sRGB
            // texture egui shows.
            if let Some(post) = self.game_post.as_mut() {
                post.configure(gpu, cw, ch, retro_on);
            }
        }

        // In retro mode the scene composites at retro res into the retro target (its own
        // color/depth); post — if any — runs there, then a nearest-neighbor blit upscales
        // into the egui-registered game_vp color. Non-retro composites straight at panel res.
        let retro_views =
            self.game_retro.as_ref().map(|r| (r.color_view().clone(), r.depth_view().clone()));
        let depth = if scaled_on {
            retro_views.as_ref().map(|(_, d)| d.clone()).unwrap_or_else(|| dv.clone())
        } else {
            dv.clone()
        };
        // Always the post input — see the same change in the surface path: the
        // scene renders in the floating-point scene format and only the chain's
        // terminal pass knows how to land that on a display.
        let scene_target = self.game_post.as_ref().map(|p| p.input_view().clone());
        let Some(scene_target) = scene_target else { return };
        // The depth texture behind `depth` — the retro target's in retro mode,
        // the panel's own otherwise. This is what lets the prepass run here, and
        // therefore what makes a docked Game panel show the same picture as the
        // same game fullscreen: contact shadows, shoreline foam, screen-space
        // reflections and lamp shadows all read it.
        let depth_tex = if scaled_on {
            self.game_retro.as_ref().map(|r| r.depth_texture().clone())
        } else {
            dtex
        };
        self.lines_deferred = defer_lines;
        // The stack renders first, into layers of its own, so the frame's
        // counts and reflections are the base camera's; it is laid over below.
        let stacked = match active {
            Some(base) => self.render_camera_stack(base, (cw, ch), aspect, elapsed),
            None => 0,
        };
        self.render_world_into(
            &scene_target,
            &depth,
            &cam,
            aspect,
            elapsed,
            cull_mask,
            None,
            (cw, ch),
            crate::offscreen::OffscreenOpts {
                depth_tex: depth_tex.as_ref(),
                history: crate::offscreen::HistorySlot::GamePanel,
                overlay: false,
                draws: Default::default(),
                scatter_main: true,
            },
        );
        self.lines_deferred = false;
        // World canvases: real geometry, so they draw into the scene target with
        // its depth, before post. `include_screen: false` — this tab shows a
        // build, so screen-space layers belong in the flat overlay below, not
        // hanging in the world as authoring holograms. Without this the docked
        // tab drew no diegetic UI at all while still happily hit-testing it.
        self.draw_world_canvases(&scene_target, &depth, &cam, aspect);
        if stacked > 0
            && let Some(gpu) = self.gpu.as_ref()
        {
            self.camera_stacks.composite(gpu, (cw.max(1), ch.max(1)), stacked, &scene_target, Some((&depth, &cam, aspect)));
        }
        if self.gpu_timing_headless
            && let (Some(t), Some(g)) = (self.gpu_timer.as_mut(), self.gpu.as_ref())
        {
            t.mark(g, "post");
        }
        // Post composites into the retro color (retro) or the game_vp color (non-retro).
        if let (Some(gpu), Some(post)) = (self.gpu.as_ref(), self.game_post.as_ref()) {
            let post_shaders = self.post_shaders.as_ref();
            let proj = cam.proj_matrix(aspect);
            let (fog, water_depth) = crate::shading::ao_fog_and_water_depth(
                    &self.world,
                    &self.script_host.declared_water(),
                    &crate::shading::roofed_by(self.sim.as_ref()),
                    cam.world_position,
                );
            let ssao_frame = floptle_render::SsaoFrame {
                depth: &depth,
                proj: proj.to_cols_array_2d(),
                inv_proj: proj.inverse().to_cols_array_2d(),
                fog,
                inv_view: cam.view_matrix().inverse().to_cols_array_2d(),
                eye: cam.world_position.as_vec3().to_array(),
                water_depth,
                sky: self.raymarch.as_ref().map(|r| r.env_view()),
                // Drawn by `render_world_into` above, when a pass reads it.
                surface_depth: self
                    .raster
                    .as_ref()
                    .filter(|_| depth_tex.is_some() && post_shaders.is_some_and(|p| p.reads_surface_depth()))
                    .and_then(|r| r.surface_depth_view()),
            };
            let out = if scaled_on {
                retro_views.as_ref().map(|(c, _)| c.clone()).unwrap_or_else(|| cv.clone())
            } else {
                cv.clone()
            };
            let mut ps = post_settings;
            if let Some(d) = crate::shading::dof_focus_distance(&self.world, cam.world_position) {
                ps.dof_focus = d;
            }
            // This is the game view, so it gets the shutter.
            self.motion_prev = Some(crate::shading::motion_frame(
                &mut ps,
                self.motion_prev,
                cam.view_proj(aspect),
                cam.world_position,
                crate::shading::camera_frame(&self.world, cam.world_position),
                self.game_retro
                    .as_ref()
                    .filter(|_| scaled_on)
                    .map(|r| r.resolution().1)
                    .unwrap_or(h),
            ));
            let after = |v: &wgpu::TextureView| self.camera_stacks.composite_after(gpu, (cw.max(1), ch.max(1)), stacked, v);
            let after = self.camera_stacks.any_after((cw.max(1), ch.max(1)), stacked).then_some(&after as &dyn Fn(&wgpu::TextureView));
            let timer = if self.gpu_timing_headless { self.gpu_timer.as_mut() } else { None };
            post.run_timed(gpu, &ps, Some(&ssao_frame), &out, post_shaders, after, timer);
        }
        // Upscale into game_vp: chunky nearest-neighbour for retro, smooth for
        // a render scale.
        if scaled_on && let (Some(gpu), Some(retro)) = (self.gpu.as_ref(), self.game_retro.as_ref()) {
            let dest = [w.max(1) as f32, h.max(1) as f32];
            if retro_on && self.project.retro_integer_scale {
                retro.blit_integer(gpu, &cv, dest);
            } else {
                retro.blit_to(gpu, &cv, [w.max(1), h.max(1)]);
            }
        }
        if defer_lines {
            self.draw_lines_over(&cv, [w.max(1), h.max(1)], cam.view_proj(aspect), cam.world_position, &depth);
        }
        // ---- game UI: the docked Game view shows exactly what a build shows ----
        // Its draw lists built, packed and drawn: `uiDraw`, inside `untimed`.
        self.timed_wait("uiDraw", |ed| ed.draw_game_ui_overlay(&cv, w.max(1), h.max(1), target_samplable));
    }

    /// What the Inspector should draw for the current selection's preview.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn preview_view(&self) -> Option<PreviewView> {
        let path = self.selected_asset.as_ref()?;
        if is_texture(path) {
            let (_, handle, dims) = self.preview_image.as_ref()?;
            Some(PreviewView::Image(handle.clone(), *dims))
        } else if is_model(path) || is_material(path) {
            Some(PreviewView::Rendered(self.preview.as_ref()?.tex_id))
        } else {
            None
        }
    }

    /// True when the game is drawn into the docked Game tab's own rect (via an
    /// offscreen target) rather than over the whole window.
    ///
    /// This is "where are the pixels", which is a different question from
    /// [`Self::game_view`]'s "who owns the keyboard" — and the one every
    /// pointer→viewport conversion wants. Confuse the two and a click in a
    /// docked Game tab hit-tests against whole-window coordinates: the tab is
    /// focused, so `game_view()` says true, so the pointer is never moved into
    /// the tab's rect. Single source of truth for the render path and the
    /// input path alike; if they disagree, clicks land somewhere else.
    pub(crate) fn game_offscreen(&self) -> bool {
        #[cfg(feature = "editor-ui")]
        {
            !self.player_mode
                && self.fullscreen_tab.is_none()
                && self.dock_state.as_ref().is_some_and(game_tab_active)
        }
        // A build has no dock, so the game is never rendered into a tab.
        #[cfg(not(feature = "editor-ui"))]
        false
    }

    /// True when the game owns the whole window: the fullscreen Game tab, or
    /// the player. The complement of [`Self::game_offscreen`] for the two cases
    /// where the game is on screen at all.
    pub(crate) fn game_fullscreen(&self) -> bool {
        self.player_mode || self.fullscreen_tab == Some(EditorTab::Game)
    }

    /// True when the Scene (authoring) view is on the window surface this
    /// frame. The surface's own 3D render is only worth decorating — world
    /// canvases, element outlines — when someone can see it.
    pub(crate) fn scene_visible(&self) -> bool {
        // A build has no Scene view at all.
        #[cfg(not(feature = "editor-ui"))]
        return false;
        #[cfg(feature = "editor-ui")]
        match self.fullscreen_tab {
            Some(t) => t == EditorTab::Scene,
            None => self
                .dock_state
                .as_ref()
                .is_some_and(|d| crate::dock::tab_is_front(d, EditorTab::Scene)),
        }
    }

    /// Where the game's screen-space UI is drawn this frame, in physical
    /// pixels: (top-left in window space, size). `None` when the game is not on
    /// screen at all — a docked layout with some other tab in front.
    ///
    /// Every pointer conversion goes through this, so "is the cursor over the
    /// game" and "where is the game" are one answer instead of two.
    pub(crate) fn game_surface_px(&self) -> Option<([f32; 2], [f32; 2])> {
        if self.game_fullscreen() {
            let gpu = self.gpu.as_ref()?;
            return Some((
                [0.0, 0.0],
                [gpu.config.width as f32, gpu.config.height.max(1) as f32],
            ));
        }
        #[cfg(feature = "editor-ui")]
        return self.game_offscreen().then(|| self.game_tab_px()).flatten();
        #[cfg(not(feature = "editor-ui"))]
        None
    }

    /// The docked Game tab's drawing surface in physical pixels: its top-left
    /// in window space, and its size.
    ///
    /// One `pixels_per_point`, one rounding, one place. The render target, the
    /// script view info, the gizmo projection and the UI hit test all size and
    /// offset from this — if any of them did its own `rect * ppp` they could
    /// disagree, and a disagreement here is a cursor that points at the wrong
    /// thing.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn game_tab_px(&self) -> Option<([f32; 2], [f32; 2])> {
        let r = self.game_rect?;
        let ppp = self.egui.as_ref().map(|e| e.ctx.pixels_per_point()).unwrap_or(1.0);
        Some((
            [r.min.x * ppp, r.min.y * ppp],
            [(r.width() * ppp).round().max(1.0), (r.height() * ppp).round().max(1.0)],
        ))
    }

    /// True when the Game viewport is the focused viewport — it renders the active-camera
    /// "as a build" view, so editor interactions (pick/select, sculpt, gizmos, editor
    /// keybinds + free-fly camera) are suppressed there; only the game's own inputs run.
    /// When the Scene and Game tabs are split (both visible), focus follows the pointer:
    /// the game is focused only while the mouse is over its viewport, so you can still
    /// edit in the Scene view and the game only gets input when you're in it.
    pub(crate) fn game_view(&self) -> bool {
        // In a build there is no other viewport for input to belong to.
        #[cfg(not(feature = "editor-ui"))]
        return true;
        #[cfg(feature = "editor-ui")]
        {
            match self.fullscreen_tab {
                Some(EditorTab::Game) => return true,
                Some(_) => return false,
                None => {}
            }
            let Some(dock) = self.dock_state.as_ref() else { return false };
            if scene_and_game_split(dock) {
                return self
                    .egui
                    .as_ref()
                    .is_some_and(|e| scene_hit(&e.ctx, self.cursor, self.game_rect));
            }
            game_tab_active(dock)
        }
    }

    // ---- cameras -----------------------------------------------------------
    /// The camera node that currently holds play-mode authority (active = true).
    pub(crate) fn active_camera(&self) -> Option<Entity> {
        floptle_core::active_camera(&self.world)
    }

    /// Spawn a camera node at the current editor viewpoint (so "what you see is the
    /// shot"). The first camera in a scene becomes the active one.
    pub(crate) fn add_camera_node(&mut self, parent: Option<Entity>) {
        self.record();
        let cam = self.camera.render_camera();
        let active = self.active_camera().is_none();
        let e = self.world.spawn();
        self.world.insert(
            e,
            Transform {
                translation: cam.world_position,
                rotation: cam.rotation,
                scale: Vec3::ONE,
            },
        );
        let n = self.world.query::<Matter>().filter(|(_, m)| matches!(m, Matter::Camera { .. })).count() + 1;
        self.world.insert(e, Name(format!("Camera {n}")));
        self.world.insert(
            e,
            Matter::Camera {
                fov_y: 60f32.to_radians(),
                active,
                target: String::new(),
                cull_mask: u32::MAX,
                target_w: Matter::TARGET_W,
                target_h: Matter::TARGET_H,
                target_hz: 0.0,
                ortho: false,
                ortho_height: Matter::ORTHO_HEIGHT,
                stack: Vec::new(),
                draws: floptle_core::CameraDraws::default(),
                post_after: false,
                near: 0.05,
                far: 300_000.0,
            },
        );
        if let Some(p) = parent {
            self.world.insert(e, floptle_core::Parent(p));
        }
        self.select_single(e);
    }

    /// Give `e` play-mode authority, clearing it from every other camera.
    pub(crate) fn set_active_camera(&mut self, e: Entity) {
        self.record(); // undoable, like every other scene mutation
        let cams: Vec<Entity> = self
            .world
            .query::<Matter>()
            .filter_map(|(c, m)| matches!(m, Matter::Camera { .. }).then_some(c))
            .collect();
        for c in cams {
            if let Some(Matter::Camera { active, .. }) = self.world.get_mut::<Matter>(c) {
                *active = c == e;
            }
        }
        if !self.playing {
            self.scene_dirty = true;
        }
    }

    /// Move a camera node to the current editor viewpoint.
    pub(crate) fn camera_to_view(&mut self, e: Entity) {
        self.record();
        let cam = self.camera.render_camera();
        if let Some(t) = self.world.get_mut::<Transform>(e) {
            t.translation = cam.world_position;
            t.rotation = cam.rotation;
        }
    }
}

// ---------------------------------------------------------------------------
// The ◫ UI tab's canvas
// ---------------------------------------------------------------------------

impl Editor {
    /// Lazily (re)create the UI tab's offscreen canvas at `w`×`h` physical px.
    #[cfg(feature = "editor-ui")]
    fn ensure_ui_design_vp(&mut self, w: u32, h: u32) {
        let (w, h) = (w.clamp(16, 8192), h.clamp(16, 8192));
        if self.ui_design_vp.is_some() && self.ui_design_vp_dims == (w, h) {
            return;
        }
        let (Some(gpu), Some(egui)) = (self.gpu.as_ref(), self.egui.as_mut()) else { return };
        if let Some(old) = self.ui_design_vp.take() {
            egui.renderer.free_texture(&old.tex_id);
        }
        // Nearest: the canvas is rendered at its on-screen size (zoom multiplies
        // the render, it doesn't stretch a smaller image), so a linear blit
        // would only soften pixel-art UI for nothing.
        self.ui_design_vp =
            Some(make_offscreen_target(gpu, egui, w, h, "ui-design", wgpu::FilterMode::Nearest, false));
        self.ui_design_vp_dims = (w, h);
    }

    /// Which layer the UI tab is editing: the chosen one if it still exists,
    /// else the first in the scene.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn ui_design_layer(&self) -> Option<(Entity, floptle_ui::UiLayer)> {
        let layers: Vec<(Entity, floptle_ui::UiLayer)> =
            self.world.query::<floptle_ui::UiLayer>().map(|(e, l)| (e, *l)).collect();
        self.ui_design
            .layer
            .and_then(|idx| layers.iter().find(|(e, _)| e.index() == idx).copied())
            .or_else(|| layers.first().copied())
    }

    /// Load / save the UI tab's guides as the open scene changes.
    ///
    /// Guides follow the scene, and are keyed inside it by layer name — an
    /// entity index is a runtime accident, and a guide that silently reattached
    /// to a different layer after a reload would be worse than no guide.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn sync_ui_design_guides(&mut self) {
        let scene = self.scene_name.clone();
        if self.ui_design_guides_scene.as_deref() != Some(scene.as_str()) {
            if let Some(prev) = self.ui_design_guides_scene.clone() {
                crate::ui_design::save_guides(
                    &self.project_root,
                    &prev,
                    &self.world,
                    &self.ui_design.guides,
                );
            }
            self.ui_design.guides =
                crate::ui_design::load_guides(&self.project_root, &scene, &self.world);
            self.ui_design.guides_dirty = false;
            self.ui_design_guides_scene = Some(scene);
            return;
        }
        if std::mem::take(&mut self.ui_design.guides_dirty) {
            crate::ui_design::save_guides(
                &self.project_root,
                &scene,
                &self.world,
                &self.ui_design.guides,
            );
        }
    }

    /// Render the ◫ UI tab's canvas: the selected layer, solved at the preview
    /// resolution and drawn by the real UI pipeline into an offscreen target.
    ///
    /// Everything the tab draws on top (outlines, handles, guides) is chrome
    /// over this image — the image itself is the shipping renderer, so what the
    /// canvas shows is what the game shows. Also stashes the solved rects,
    /// which is what makes picking and snapping possible at all.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn update_ui_design_view(&mut self) {
        // Consumed here so a hidden tab stops costing a render.
        let visible = std::mem::take(&mut self.ui_design.tab_visible);
        if !visible {
            self.ui_design.rendered_layer = None;
            self.ui_design.placed.clear();
            return;
        }
        let Some((layer_ent, layer)) = self.ui_design_layer() else {
            self.ui_design.rendered_layer = None;
            self.ui_design.placed.clear();
            return;
        };
        self.ui_design.layer = Some(layer_ent.index());
        let preview_px = self.ui_design.preview_px(&layer);
        // The runtime's own scaler: switching the preview resolution shows what
        // the canvas scaler actually does, rather than a naive rescale.
        let layer_scale = layer.scale_for(preview_px);
        let design_vp = [preview_px[0] / layer_scale, preview_px[1] / layer_scale];
        let zoom = self.ui_design.zoom.clamp(0.05, 8.0);
        // Cap the target so a 4× zoom on an ultrawide can't ask for a texture
        // the device won't allocate; the canvas just stops getting crisper.
        let max_dim = 8192.0f32;
        let fit = (max_dim / (preview_px[0] * zoom)).min(max_dim / (preview_px[1] * zoom)).min(1.0);
        let render_scale = layer_scale * zoom * fit;
        let tw = (design_vp[0] * render_scale).round().max(16.0) as u32;
        let th = (design_vp[1] * render_scale).round().max(16.0) as u32;
        self.ensure_ui_design_vp(tw, th);

        self.ensure_ui_fonts();
        let mut roots = self.ui_layer_tree(layer_ent);
        // State preview: forced on the selection, on the tree copies. A state is
        // a property of one element under one pointer, so "show me hover" means
        // "show me hover on this button" — and doing it on the copies is why it
        // can never reach the saved scene.
        let sel: Vec<u32> = self.selection.iter().map(|e| e.index()).collect();
        let forced = self.ui_design.state;
        let mut input = floptle_ui::StateInput::default();
        if let (Some(state), Some(&id)) = (forced, sel.first()) {
            match state {
                floptle_ui::UiState::Hover => input.hovered = Some(id),
                floptle_ui::UiState::Pressed => input.pressed = Some(id),
                floptle_ui::UiState::Focus => input.focused = Some(id),
                floptle_ui::UiState::Disabled | floptle_ui::UiState::Selected => {
                    fn mark(ns: &mut [floptle_ui::Node], id: u32, disabled: bool) {
                        for n in ns.iter_mut() {
                            if n.id == id {
                                if disabled {
                                    n.spec.disabled = true;
                                } else {
                                    n.spec.selected = true;
                                }
                            }
                            mark(&mut n.children, id, disabled);
                        }
                    }
                    mark(&mut roots, id, state == floptle_ui::UiState::Disabled);
                }
                floptle_ui::UiState::Base => {}
            }
        }
        if !self.ui_styles.styles.is_empty() {
            let (sheet, tokens) = (&self.ui_styles, &self.ui_tokens);
            let dt = self.ui_design_dt;
            floptle_ui::apply_styles(
                &mut roots,
                sheet,
                tokens,
                &input,
                &mut self.ui_design_rt,
                dt,
            );
        }
        let (placed, dl) = {
            let Some(uir) = self.ui_render.as_ref() else { return };
            let measure = |t: &floptle_ui::TextSpec, w: Option<f32>| uir.measure_spec(t, w);
            let mut placed = floptle_ui::solve(&roots, design_vp, &measure);
            floptle_ui::place_scrollbars(&roots, &mut placed, &self.ui_layer_scrollbars(&roots));
            let masks = self.ui_layer_masks(&roots);
            let dl = floptle_ui::draw_list(&roots, &placed, &masks).for_layer(&layer);
            (placed, dl)
        };
        for q in &dl.quads {
            if !q.texture.is_empty() {
                let _ = self.ensure_texture(&q.texture);
            }
        }

        let Some(target) = self.ui_design_vp.as_ref() else { return };
        let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_ref()) else { return };
        // Clear to the chosen backdrop. wgpu clear colours are linear and the
        // target is sRGB, so the picked colour is encoded on the way in —
        // without this the canvas background reads several stops too light.
        let lin = |c: f32| {
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        let bg = self.ui_design.backdrop;
        {
            let mut enc = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("ui-design-clear") });
            enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ui-design-clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.color_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: lin(bg[0]) as f64,
                            g: lin(bg[1]) as f64,
                            b: lin(bg[2]) as f64,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            gpu.queue.submit(Some(enc.finish()));
        }
        let vp = [self.ui_design_vp_dims.0 as f32, self.ui_design_vp_dims.1 as f32];
        let mut instances = Vec::new();
        let mut batches = Vec::new();
        {
            let reg = &self.texture_registry;
            let uic = &self.ui_flsl_cache;
            let uib = &self.ui_flsl_binds;
            let Some(uir) = self.ui_render.as_mut() else { return };
            uir.pack(
                gpu,
                &dl,
                [0.0, 0.0],
                render_scale,
                &mut |p| reg.get(p).copied(),
                &|id| raster.texture_size(id),
                &mut |p, owner| {
                    let shader = uic.get(p).and_then(|e| e.compiled.as_ref()).map(|(_, id)| *id)?;
                    Some((shader, uib.get(&owner)?.binding))
                },
                &mut instances,
                &mut batches,
            );
            // A `backdrop()` UI shader has nothing behind it here — the canvas
            // shows the layer, not the 3D scene. Clear rather than leave the
            // last game frame stuck in the sampler.
            uir.clear_backdrop();
            uir.draw(gpu, &target.color_view, vp, &instances, &batches, raster);
        }
        self.ui_design.tex = Some(target.tex_id);
        self.ui_design.design_vp = design_vp;
        self.ui_design.render_scale = render_scale;
        self.ui_design.placed = placed;
        self.ui_design.rendered_layer = Some(layer_ent.index());
    }
}

// These exercise the authoring half — the dock, the Inspector, the
// command line — so they compile only where that half does. Without the
// gate the player configuration cannot be linted or tested at all, which
// is how it went unlinted through a whole release.
#[cfg(feature = "editor-ui")]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::Editor;

    /// A dock with the Game tab pulled to the front of the central leaf.
    fn dock_showing_game() -> egui_dock::DockState<EditorTab> {
        let mut dock = crate::dock::default_dock();
        for node in dock.main_surface_mut().iter_mut() {
            if let Some(leaf) = node.get_leaf_mut()
                && let Some(at) = leaf.tabs.iter().position(|t| *t == EditorTab::Game)
            {
                leaf.active = egui_dock::TabIndex(at);
            }
        }
        dock
    }

    fn rect(x: f32, y: f32, w: f32, h: f32) -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h))
    }

    /// The bug: a docked Game tab is focused, so the old code asked
    /// `game_view()`, got true, and measured the pointer against the whole
    /// window. It has to measure against the tab — offset and all.
    #[test]
    fn a_docked_game_tab_is_measured_from_its_own_corner() {
        let ed = Editor {
            dock_state: Some(dock_showing_game()),
            game_rect: Some(rect(300.0, 120.0, 640.0, 360.0)),
            ..Default::default()
        };
        assert!(ed.game_offscreen(), "a docked, front Game tab draws into its own rect");
        assert!(!ed.game_fullscreen(), "…and does not own the window");
        let (origin, size) = ed.game_surface_px().expect("a visible tab is a surface");
        assert_eq!(origin, [300.0, 120.0]);
        assert_eq!(size, [640.0, 360.0]);
    }

    /// Scene tab in front: the game is nowhere on screen, so nothing is over
    /// it. Returning a surface here would arm clicks on invisible buttons.
    #[test]
    fn a_hidden_game_tab_is_not_a_surface() {
        let ed = Editor {
            dock_state: Some(crate::dock::default_dock()), // Scene is front
            game_rect: Some(rect(300.0, 120.0, 640.0, 360.0)),
            ..Default::default()
        };
        assert!(!ed.game_offscreen());
        assert!(ed.game_surface_px().is_none());
    }

    /// Fullscreening some other tab also takes the game off screen, even
    /// though the Game tab is still the front tab of its leaf.
    #[test]
    fn fullscreening_another_tab_takes_the_game_off_screen() {
        let ed = Editor {
            dock_state: Some(dock_showing_game()),
            fullscreen_tab: Some(EditorTab::Inspector),
            game_rect: Some(rect(300.0, 120.0, 640.0, 360.0)),
            ..Default::default()
        };
        assert!(!ed.game_offscreen());
        assert!(!ed.game_fullscreen());
        assert!(ed.game_surface_px().is_none());
    }

    /// The fullscreen Game tab and the player own the window. Without a GPU
    /// there is no window size to report, but the predicate must still say so
    /// — it is what routes the overlay draw and the pointer.
    #[test]
    fn the_fullscreen_game_tab_and_the_player_own_the_window() {
        let ed = Editor {
            dock_state: Some(dock_showing_game()),
            fullscreen_tab: Some(EditorTab::Game),
            ..Default::default()
        };
        assert!(ed.game_fullscreen());
        assert!(!ed.game_offscreen(), "fullscreen is not the docked offscreen path");

        let player = Editor {
            player_mode: true,
            dock_state: Some(dock_showing_game()),
            ..Default::default()
        };
        assert!(player.game_fullscreen());
        assert!(!player.game_offscreen(), "a built game has no dock to draw into");
    }

    /// `pixels_per_point` is applied once and the size is rounded to whole
    /// pixels, matching the offscreen target exactly — a half-pixel
    /// disagreement between the render size and the hit-test size is a
    /// half-pixel of drift at the far corner.
    #[test]
    fn the_tab_rect_is_scaled_and_rounded_like_the_render_target() {
        let ed = Editor {
            dock_state: Some(dock_showing_game()),
            game_rect: Some(rect(10.5, 20.25, 300.3, 170.7)),
            ..Default::default()
        };
        // No egui context in a test, so ppp falls back to 1.0 — the rounding
        // is what this pins.
        let (_, size) = ed.game_surface_px().unwrap();
        assert_eq!(size, [300.0, 171.0]);
    }
    /// The Scene view is what the window surface draws; the Game tab draws its
    /// own. Getting this backwards costs a wasted solve of every UI layer per
    /// frame, or a Scene view missing its world canvases.
    #[test]
    fn only_the_visible_view_decorates_the_surface() {
        let scene_front = Editor {
            dock_state: Some(crate::dock::default_dock()),
            ..Default::default()
        };
        assert!(scene_front.scene_visible());

        let game_front =
            Editor { dock_state: Some(dock_showing_game()), ..Default::default() };
        assert!(!game_front.scene_visible(), "the surface is hidden behind the dock");

        let elsewhere = Editor {
            dock_state: Some(crate::dock::default_dock()),
            fullscreen_tab: Some(EditorTab::Inspector),
            ..Default::default()
        };
        assert!(!elsewhere.scene_visible());
    }
}

#[cfg(test)]
mod render_scale_tests {
    /// **A render scale switched mid-game allocates its targets once.** The
    /// scaled picture and the post chain it feeds are sized on the frame the
    /// scale changes and then reused; a target rebuilt every frame would turn
    /// a performance setting into a stall. Views compare by identity, so the
    /// same view on the next five frames is the same texture.
    #[test]
    fn a_render_scale_switch_allocates_its_targets_once() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.project_root = std::path::PathBuf::from("../../assets");
        // Retro mode wins over a render scale; this is the scale's own target.
        ed.project.retro = false;
        ed.project.render_scale = 1.0;
        ed.toggle_play();
        let (w, h) = (320u32, 180u32);
        let gpu = ed.gpu.as_ref().unwrap();
        let (color, depth) = crate::viewports::offscreen_textures(gpu, w, h, "scale", wgpu::TextureUsages::COPY_SRC);
        let (cv, dv) = (color.create_view(&Default::default()), depth.create_view(&Default::default()));
        let frame = |ed: &mut crate::Editor| {
            ed.play_step(1.0 / 60.0, true);
            ed.begin_draw_frame();
            ed.render_game_into(cv.clone(), dv.clone(), Some(depth.clone()), [0.0, 0.0], [w as f32, h as f32], 0.0, true, false);
        };
        let targets = |ed: &crate::Editor| {
            (
                ed.game_retro.as_ref().map(|r| r.color_view().clone()),
                ed.game_post.as_ref().map(|p| p.input_view().clone()),
            )
        };
        for _ in 0..3 {
            frame(&mut ed);
        }
        ed.project.render_scale = 0.5;
        frame(&mut ed);
        let first = targets(&ed);
        assert!(first.0.is_some(), "a scaled frame has a scaled target");
        assert_eq!(ed.game_retro.as_ref().unwrap().resolution(), (160, 90));
        for i in 0..5 {
            frame(&mut ed);
            assert!(targets(&ed) == first, "frame {i} after the switch rebuilt a render target");
        }
    }
}

#[cfg(test)]
mod clip_plane_tests {
    use floptle_core::Matter;
    use floptle_render::Projection;

    /// **A camera draws to its own far plane.** Every view of a game camera
    /// (the Game view, a render target, a stacked camera, a shot) took its
    /// projection with the planes written in, 5 cm to 300 km, so a game had
    /// no view distance to set. They come from the camera now.
    #[test]
    fn a_camera_s_projection_takes_its_own_planes() {
        let mut world = floptle_core::World::default();
        let e = world.spawn();
        world.insert(e, Matter::Camera {
            fov_y: 1.0, active: true, target: String::new(), cull_mask: u32::MAX, target_w: Matter::TARGET_W, target_h: Matter::TARGET_H,
            target_hz: 0.0, ortho: false, ortho_height: Matter::ORTHO_HEIGHT, stack: Vec::new(), post_after: false,
            draws: floptle_core::CameraDraws::default(), near: 0.3, far: 500.0,
        });
        match crate::Editor::camera_projection(&world, e) {
            Some(Projection::Perspective { near, far, .. }) => assert_eq!((near, far), (0.3, 500.0)),
            other => panic!("not the camera's planes: {other:?}"),
        }
        let none = world.spawn();
        assert!(crate::Editor::camera_projection(&world, none).is_none(), "a node with no camera has no projection");
    }
}
