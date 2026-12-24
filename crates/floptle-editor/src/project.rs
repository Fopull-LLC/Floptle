//! Project + asset IO: open/new/close project, scene load/save (with legacy
//! migrations), asset file management, textures, and save-all.

use floptle_core::Matter;
use floptle_core::World;
use floptle_core::math::Mat3;
use floptle_core::math::Quat;
use floptle_core::math::Vec3;
use floptle_render::{MeshId, TexId};
use floptle_scene::MaterialDoc;
use floptle_scene::MatterDoc;
use floptle_scene::SceneDoc;
use std::path::Path;
use std::path::PathBuf;
use crate::assets::{build_assets, script_name_of, unique_path};
#[cfg(feature = "editor-ui")]
use crate::dock::{focus_scripting_tab};
#[cfg(feature = "editor-ui")]
use crate::ide::{IdeState, script_template};
use crate::lua_support::{seed_default_scripts, write_lua_support};
use crate::prefs::{open_external_editor};
use crate::{anim, Editor, History, MeshAsset};

/// How many bytes of model a browser frame puts on the GPU before it hands
/// the page back. The browser's memory for those writes grows to the
/// largest frame's worth; 32 MB a frame was measured to keep it there.
#[cfg(any(target_arch = "wasm32", test))]
const WEB_UPLOAD_BUDGET: u64 = 32 << 20;

impl Editor {
    /// Decode a model's embedded textures and write them to `<project>/textures/`
    /// as PNGs (so they can be reused as material textures — e.g. a grass material
    /// from the retro map). Refreshes the asset tree.
    pub(crate) fn extract_textures(&mut self, model_path: &str) {
        let Ok(model) = floptle_assets::import(Path::new(model_path)) else {
            floptle_say::say_err!("  extract: failed to read {model_path}");
            return;
        };
        if model.textures.is_empty() {
            floptle_say::say_err!("  extract: {model_path} has no embedded textures");
            return;
        }
        let stem = Path::new(model_path)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "model".into());
        let dir = self.project_root.join("textures");
        let mut wrote = 0;
        for (i, tex) in model.textures.iter().enumerate() {
            let path = dir.join(format!("{stem}_{i}.png"));
            if floptle_assets::save_texture_png(tex, &path).is_ok() {
                wrote += 1;
            }
        }
        floptle_say::say!("  extracted {wrote} texture(s) from {stem} to textures/");
        self.asset_tree = build_assets(&self.project_root);
    }

    /// Open a script in the user's preferred editor — the external one if
    /// they prefer it, otherwise the in-engine IDE (focusing the Scripting tab).
    #[cfg(feature = "editor-ui")]
    pub(crate) fn open_script_preferred(&mut self, path: &str) {
        if self.prefer_external_editor {
            open_external_editor(&self.external_editor, &self.project_root, path, 1);
        } else {
            self.ide.open_file(path);
            if let Some(dock) = self.dock_state.as_mut() {
                focus_scripting_tab(dock);
            }
        }
    }

    /// Select a node's script file in the Assets tab: the tab comes to the
    /// front, the grid opens its folder, the tree opens the folders above it,
    /// and either scrolls to it. A script that lives outside the project's
    /// assets (a linked package's) says where it is instead.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn show_script_in_assets(&mut self, kind: &str) {
        let path = self.script_host.script_path(&self.scripts_dir(), kind);
        let Some(found) = crate::assets::asset_in_tree(&self.asset_tree, &path) else {
            let msg = if floptle_vfs::exists(&path) {
                format!("{kind} is not in this project's assets: it runs from {}", path.display())
            } else {
                format!("no script file for {kind}: looked for {}", path.display())
            };
            self.console.push(floptle_script::LogLevel::Warn, msg, None);
            return;
        };
        self.select_in_assets(found, true);
    }

    /// Select the file an asset reference names in the Assets tab — the
    /// Inspector's Show in Assets button on every asset field. `r` is the
    /// reference as stored (project-relative, `pkg://`, absolute).
    ///
    /// A file in a linked package that lives outside the project folder is not
    /// in the Assets tab at all, so it is shown in the system file manager
    /// instead, with a Console line saying where it is.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn show_asset_in_assets(&mut self, r: &str, focus_assets: bool) {
        if let Some(found) = crate::assets::find_ref_in_tree(&self.asset_tree, &self.project_root, r) {
            self.select_in_assets(found, focus_assets);
            return;
        }
        let path = self.resolve_asset_path(r);
        if floptle_vfs::exists(&path) {
            self.console.push(
                floptle_script::LogLevel::Debug,
                format!("{r} is outside this project's folder (a linked package): showing {} in your file manager", path.display()),
                None,
            );
            crate::assets::reveal_in_explorer(&path);
        } else {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!("{r} is missing: looked for {}", path.display()),
                None,
            );
        }
    }

    /// Select `found` (the tree's own spelling of a file) in the Assets tab:
    /// the grid opens its folder, the tree opens the folders above it, and
    /// either scrolls to it. The search and type filter clear, since either
    /// could hide it. `focus_assets` brings the tab to the front.
    #[cfg(feature = "editor-ui")]
    fn select_in_assets(&mut self, found: String, focus_assets: bool) {
        if let Some(dir) = Path::new(&found).parent() {
            self.assets_grid_dir = dir.to_path_buf();
        }
        self.selected_asset = Some(found.clone());
        self.asset_selection = vec![found.clone()];
        self.asset_browse.search.clear();
        self.asset_browse.kinds.clear();
        self.asset_browse.reveal = Some(found);
        if focus_assets && let Some(dock) = self.dock_state.as_mut() {
            crate::dock::focus(dock, crate::dock::EditorTab::Assets);
        }
    }

    /// Act on what an asset field's Show in Assets or open button asked for.
    /// Opening goes through the same commands a double-click in the Assets
    /// tab raises, so a field opens a file exactly where the browser would.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn apply_asset_ref_request(&mut self, req: crate::ui_widgets::AssetRefRequest, cmd: &mut crate::EditorCmd) {
        use crate::assets::AssetEditor;
        use crate::ui_widgets::AssetRefRequest;
        let r = match req {
            AssetRefRequest::Locate(r) => return self.show_asset_in_assets(&r, true),
            AssetRefRequest::Open(r) => r,
            AssetRefRequest::OpenExternal(r) => {
                cmd.open_in_image_editor = Some(r);
                return;
            }
        };
        let path = self.resolve_asset_path(&r);
        let p = path.to_string_lossy().to_string();
        match AssetEditor::of(&p) {
            Some(AssetEditor::Image) => cmd.open_image = Some(p),
            Some(AssetEditor::Code) => cmd.open_script_pref = Some(p),
            Some(AssetEditor::Scene) => cmd.open_scene = Some(p),
            Some(AssetEditor::Prefab) => cmd.open_prefab = Some(p),
            Some(AssetEditor::Material) => self.show_asset_in_assets(&r, false),
            Some(AssetEditor::AnimGraph) => {
                cmd.open_anim_graph = Some(crate::anim::asset_key(&path, &self.project_root, floptle_scene::ANIM_CTL_EXT));
            }
            Some(AssetEditor::Particles) => {
                cmd.open_particle_editor = Some(crate::anim::asset_key(&path, &self.project_root, floptle_scene::VFX_EXT));
            }
            None => {}
        }
    }

    /// Open a script by its chunk `name` (as captured in a Console line) at `line`,
    /// in the preferred editor — the Console's double-click-to-source.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn open_source_at(&mut self, name: &str, line: u32) {
        let line = line.max(1) as usize;
        let path = if name.ends_with(".lua") {
            let p = self.project_root.join(name);
            if floptle_vfs::exists(&p) { p } else { self.scripts_dir().join(name) }
        } else {
            self.scripts_dir().join(format!("{name}.lua"))
        };
        let path_str = path.to_string_lossy().to_string();
        if self.prefer_external_editor {
            open_external_editor(&self.external_editor, &self.project_root, &path_str, line);
        } else {
            if self.ide.open_file(&path_str) {
                self.ide.goto = Some(line);
            }
            if let Some(dock) = self.dock_state.as_mut() {
                focus_scripting_tab(dock);
            }
        }
    }

    /// `ms` of first-use work on the asset at `path`, under the part `what`:
    /// what a hitch names when a frame waited on a file.
    pub(crate) fn note_asset(&self, path: &str, what: &'static str, ms: f32) {
        self.script_host.profile().borrow_mut().record_asset(path, what, ms);
    }

    /// Load + register a material texture (cached by path + its sampling settings),
    /// returning its handle. Re-registers if the texture's filter/wrap was changed.
    pub(crate) fn ensure_texture(&mut self, path: &str) -> Option<TexId> {
        // Live render targets ("rt:<name>") are registered by the camera
        // target pass (update_render_targets), and runtime pictures ("img:<n>")
        // by `pump_runtime_textures`. Neither is a file: the lookup misses
        // until the thing has been registered.
        if crate::runtime_textures::names_no_file(path) {
            return self.texture_registry.get(path).copied();
        }
        let want =
            crate::assets::tex_setting(&self.texture_settings, &self.project_root, path);
        if let (Some(id), Some(prev)) =
            (self.texture_registry.get(path), self.texture_registry_setting.get(path))
            && *prev == want {
                return Some(*id);
            }
        let max = self.gpu.as_ref()?.device.limits().max_texture_dimension_2d;
        // A warm already decoding it is waited on, never decoded again beside.
        if let Some(data) = self.adopt_warm_texture(path) {
            return match data {
                Some(data) => self.register_decoded_texture(path, &data, want),
                None => self.texture_will_not_load(path, want),
            };
        }
        // The registry stays keyed by the ref as written; only the fs read resolves.
        let file = self.resolve_asset_path(path);
        let decode = floptle_core::profile::Span::new();
        self.warm.decodes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(data) = decode_texture_file(&file, max, path) else {
            return self.texture_will_not_load(path, want);
        };
        self.note_asset(path, "assetDecode", decode.ms());
        self.register_decoded_texture(path, &data, want)
    }

    /// A picture at `path` that did not decode. A missing file draws nothing,
    /// as it always has (`floptle check` names it). A file that is there and
    /// will not decode, an SVG with a stray `--` in a comment, say, is said
    /// once in the Console with the parser's reason, and draws as the
    /// magenta-and-black missing-texture squares rather than a plain white
    /// sprite. It is registered under its path like any picture, so the
    /// hot-reload poll brings the real one in once the file is fixed.
    fn texture_will_not_load(&mut self, path: &str, want: crate::assets::TexSetting) -> Option<TexId> {
        let file = self.resolve_asset_path(path);
        if !floptle_vfs::is_file(&file) {
            return None;
        }
        if self.texture_load_warned.insert(path.to_string()) {
            let why = floptle_assets::texture_error(&file).unwrap_or_else(|| "it did not decode".into());
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!("texture \"{path}\" will not load: {why}"),
                None,
            );
        }
        let (gpu, raster) = (self.gpu.as_ref()?, self.raster.as_mut()?);
        let id = raster.register_texture(gpu, &floptle_assets::missing_texture(), want.to_sampling());
        self.texture_registry.insert(path.to_string(), id);
        self.texture_registry_setting.insert(path.to_string(), want);
        Some(id)
    }

    /// Put a decoded image on the GPU under `path`, with the import settings
    /// `want`, as [`ensure_texture`](Self::ensure_texture) does once it has
    /// read the file. `assets.warm` decodes on a worker and comes here.
    pub(crate) fn register_decoded_texture(
        &mut self,
        path: &str,
        data: &floptle_render::TextureData,
        want: crate::assets::TexSetting,
    ) -> Option<TexId> {
        let upload = floptle_core::profile::Span::new();
        // A streamed picture coming back goes into the slot it left.
        let slot = self.texture_stream.take_slot(path, want);
        let (gpu, raster) = (self.gpu.as_ref()?, self.raster.as_mut()?);
        let id = match slot {
            Some(id) => {
                raster.replace_texture(gpu, id, data);
                id
            }
            None => raster.register_texture(gpu, data, want.to_sampling()),
        };
        self.texture_stream.landed(path);
        self.note_asset(path, "assetUpload", upload.ms());
        self.texture_registry.insert(path.to_string(), id);
        self.texture_registry_setting.insert(path.to_string(), want);
        self.note_svg_texture(path, id, data);
        Some(id)
    }

    /// Bring the textures to texture quality `q` (`app.setTextureQuality`):
    /// the raster cuts mipmapped pictures from now on, and every mipmapped
    /// texture already loaded from a file is read again and put back under
    /// its own id, so what draws with it changes without anything being
    /// bound again. A model's own pictures take the quality when a model is
    /// next loaded.
    ///
    /// The loaded textures change over the frames that follow, a few a
    /// frame, each read and filtered on a worker
    /// ([`Self::begin_texture_requality`]): read again on the frame the
    /// setting changed, a game with a few hundred textures stopped for
    /// seconds whenever its settings screen, or its own automatic quality
    /// drop, moved this. [`Self::set_texture_quality_now`] is the same with
    /// nothing left for later.
    pub(crate) fn set_texture_quality(&mut self, q: u32) {
        let Some(raster) = self.raster.as_mut() else { return };
        if raster.texture_quality() == q.min(2) {
            return;
        }
        raster.set_texture_quality(q);
        self.begin_texture_requality();
    }

    /// [`Self::set_texture_quality`], finished before it returns: every
    /// loaded texture is at quality `q` afterwards.
    pub(crate) fn set_texture_quality_now(&mut self, q: u32) {
        self.set_texture_quality(q);
        self.finish_texture_requality();
    }

    /// Give each newly extracted texture the filter its model draws it with,
    /// so a material made from it looks like the part it came from. A file
    /// that already has settings keeps them: someone chose those.
    pub(crate) fn adopt_extracted_filters(&mut self, written: &[crate::model_textures::Extracted]) {
        for e in written {
            if self.texture_settings.contains_key(&e.path) {
                continue;
            }
            let setting = crate::assets::TexSetting { filter: e.filter, ..Default::default() };
            self.apply_texture_setting(&e.path, setting);
        }
    }

    /// Persist the per-texture sampling settings to `.floptle/textures.ron`.
    /// Store one texture's import settings and make everything holding the old
    /// ones let go.
    ///
    /// Its own function because there are two callers now — the Assets panel
    /// and the Aseprite import, which slices a sheet on the person's behalf —
    /// and the four things that have to happen after the write are exactly the
    /// four somebody would forget.
    pub(crate) fn apply_texture_setting(
        &mut self,
        path: &str,
        setting: crate::assets::TexSetting,
    ) {
        // Stored under the project-relative key, which is how scenes and
        // materials reference a texture; callers hand over absolute paths.
        let path = crate::assets::asset_rel_path(path, &self.project_root);
        self.texture_settings.insert(path.clone(), setting);
        // Drop the cached registration so the texture re-uploads with the new
        // sampler (and mips) on next use. The registry is keyed by the ref AS
        // written, so drop every spelling of this texture.
        let root = self.project_root.clone();
        let same = |k: &String| crate::assets::asset_rel_path(k, &root) == path;
        self.texture_registry.retain(|k, _| !same(k));
        self.texture_registry_setting.retain(|k, _| !same(k));
        // The terrain palette bakes its own 256² copy at load, so a filter
        // change has to re-resample it — a sampler swap alone cannot un-blur a
        // bilinear resize. Only re-upload if this texture is in the palette.
        if self.terrain_textures.contains(&path) {
            self.terrain_textures_dirty = true;
        }
        // **Re-slicing a texture re-slices every material using it.** That is
        // what the sheet grid living on the texture is for, and it was only true
        // of the one material whose Inspector happened to be open — see
        // `assets::reslice_materials`.
        crate::assets::reslice_materials(&mut self.world, &root, &path, setting);
        self.save_texture_settings();
    }

    pub(crate) fn save_texture_settings(&self) {
        let dir = self.project_root.join(".floptle");
        let _ = floptle_vfs::create_dir_all(&dir);
        if let Ok(s) = ron::ser::to_string_pretty(&self.texture_settings, Default::default()) {
            let _ = floptle_scene::portable::write(&dir.join("textures.ron"), &s);
        }
    }

    /// Load the per-texture sampling settings from `.floptle/textures.ron` (if present).
    ///
    /// Keys are normalised to the project-relative form scenes and materials reference
    /// textures by. Older files stored the Assets browser's absolute paths, which no
    /// renderer ever looked up — those migrate here, and are written back relative by
    /// the next save.
    pub(crate) fn load_texture_settings(&mut self) {
        let path = self.project_root.join(".floptle").join("textures.ron");
        let raw: std::collections::HashMap<String, crate::assets::TexSetting> =
            floptle_vfs::read_to_string(&path)
                .ok()
                .and_then(|s| ron::from_str(&s).ok())
                .unwrap_or_default();
        self.texture_settings = raw
            .into_iter()
            .map(|(k, v)| (crate::assets::asset_rel_path(&k, &self.project_root), v))
            .collect();
    }

    /// One-time migration: a scene from before the PostProcess node inherits the
    /// legacy project-wide bloom/vignette settings (old `project.ron` fields) onto
    /// its self-healed node, so an old project keeps the look it was tuned for.
    /// Scenes that already carry a PostProcess node are left alone, as are legacy
    /// projects that never enabled an effect (the healed default — AO on — stands).
    pub(crate) fn migrate_legacy_post(&mut self, doc: &SceneDoc) {
        if doc.nodes.iter().any(|n| matches!(n.matter, MatterDoc::PostProcess { .. })) {
            return;
        }
        let p = self.project.clone();
        if !(p.bloom || p.vignette) {
            return;
        }
        let node = self
            .world
            .query::<Matter>()
            .find_map(|(e, m)| matches!(m, Matter::PostProcess { .. }).then_some(e));
        if let Some(e) = node
            && let Some(Matter::PostProcess {
                bloom,
                bloom_threshold,
                bloom_intensity,
                vignette,
                vignette_strength,
                vignette_radius,
                ..
            }) = self.world.get_mut::<Matter>(e)
            {
                *bloom = p.bloom;
                *bloom_threshold = p.bloom_threshold;
                *bloom_intensity = p.bloom_intensity;
                *vignette = p.vignette;
                *vignette_strength = p.vignette_strength;
                *vignette_radius = p.vignette_radius;
            }
    }

    /// Import + register a glTF model (cached by path). Returns true on success.
    /// Every imported model's material slots, keyed by asset path — what the
    /// script host is lent so `node:materials()` can answer.
    ///
    /// Both names per slot, because a part answers to both and neither is
    /// enough on its own: the object name is precise but is rewritten by import
    /// when a model repeats a name (`Torso` → `Torso#2`), and the material name
    /// is the one on the model's own list and usually the group somebody means.
    pub(crate) fn model_slots(
        &self,
    ) -> std::collections::HashMap<String, Vec<floptle_script::ModelSlot>> {
        self.mesh_registry
            .iter()
            .map(|(path, asset)| {
                let slots = asset
                    .part_meta
                    .iter()
                    .enumerate()
                    .map(|(i, pm)| floptle_script::ModelSlot {
                        object: asset.override_key(i).unwrap_or(&pm.material).to_string(),
                        material: pm.material.clone(),
                        textured: pm.textured,
                    })
                    .collect();
                (path.clone(), slots)
            })
            .collect()
    }

    /// Import and register a model now, on this thread. Cached by path; true
    /// when it is registered. Opening a scene uses this: the scene is not up
    /// until its models are. Anything that happens mid-game goes through
    /// [`request_model`](Self::request_model) instead.
    pub(crate) fn import_model(&mut self, path: &str) -> bool {
        if self.mesh_registry.contains_key(path) {
            return true;
        }
        // A mesh a script built names no file: it is registered when the
        // driver uploads it, and is never looked for on disk.
        if floptle_script::mesh_api::is_built_mesh(path) {
            return false;
        }
        // The registry stays keyed by the ref as written; only the fs read resolves.
        let file = resolve_asset_path(&self.project_root, path);
        // A missing file (e.g. a model deleted while still referenced by a VFX effect or
        // a scene node) must not be re-attempted + error-logged every frame — bail on the
        // cheap existence check. It re-imports for free if the file comes back.
        if !floptle_vfs::exists(&file) {
            return false;
        }
        if self.gpu.is_none() || self.raster.is_none() {
            return self.import_rig_headless(path, &file);
        }
        if self.share_loaded_model(path, &file) {
            return true;
        }
        let t = floptle_core::profile::Span::new();
        let decoded = floptle_assets::import_model(&file).map_err(|e| e.to_string());
        let ok = self.install_model(path, &file, decoded);
        self.profile_record(floptle_core::profile::Bucket::Models, t.ms());
        ok
    }

    /// Start importing a model without waiting for it: the file is read and
    /// its images decoded on a worker thread, and
    /// [`pump_model_imports`](Self::pump_model_imports) puts it on the GPU
    /// when that is done. Until then a node wearing it draws nothing.
    ///
    /// What a game does mid-play (`node.model = …`, a prefab spawn,
    /// `assets.preload`) comes here. Importing on the frame stalled the frame
    /// for the whole decode: a model's embedded image is a few kilobytes of
    /// PNG and megabytes of pixels, and a ragdoll of twenty parts froze a
    /// fight for the time it took to decode twenty of them.
    pub(crate) fn request_model(&mut self, path: &str) {
        if self.mesh_registry.contains_key(path)
            || floptle_script::mesh_api::is_built_mesh(path)
            || self.model_jobs.contains_key(path)
            || self.model_failed.contains(path)
            || self.model_queued(path)
        {
            return;
        }
        // Nothing to draw it with: a dedicated server, or `floptle run`. The
        // rig alone is read now, without its pictures.
        if self.gpu.is_none() || self.raster.is_none() {
            self.import_model(path);
            return;
        }
        let file = resolve_asset_path(&self.project_root, path);
        if !floptle_vfs::exists(&file) {
            self.model_failed.insert(path.to_string());
            return;
        }
        if self.share_loaded_model(path, &file) {
            return;
        }
        // No threads in a browser, and nothing to hand the decode to: it
        // waits its turn, and the pump imports a few a frame.
        #[cfg(target_arch = "wasm32")]
        self.model_queue.push_back(path.to_string());
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let started = std::thread::Builder::new().name("floptle-model-import".into()).spawn(move || {
                let _ = tx.send(floptle_assets::import_model(&file).map_err(|e| e.to_string()));
            });
            match started {
                Ok(_) => {
                    self.model_jobs.insert(path.to_string(), rx);
                }
                Err(_) => {
                    if !self.import_model(path) {
                        self.model_failed.insert(path.to_string());
                    }
                }
            }
        }
    }

    /// Put every model a worker has finished decoding on the GPU. Once a frame,
    /// in every host that plays the game. The upload is the cheap half; it is
    /// timed into the `models` bucket with the synchronous imports.
    pub(crate) fn pump_model_imports(&mut self) {
        #[cfg(any(target_arch = "wasm32", test))]
        self.pump_model_queue();
        if self.model_jobs.is_empty() || self.gpu.is_none() || self.raster.is_none() {
            return;
        }
        let t = floptle_core::profile::Span::new();
        let done: Vec<(String, Result<floptle_assets::Model, String>)> = {
            let mut done = Vec::new();
            self.model_jobs.retain(|path, rx| match rx.try_recv() {
                Ok(r) => {
                    done.push((path.clone(), r));
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    done.push((path.clone(), Err("the import thread stopped".into())));
                    false
                }
            });
            done
        };
        for (path, decoded) in done {
            let file = resolve_asset_path(&self.project_root, &path);
            if !self.install_model(&path, &file, decoded) {
                self.model_failed.insert(path);
            }
        }
        self.profile_record(floptle_core::profile::Bucket::Models, t.ms());
    }

    /// Wait, up to `limit`, until every model a worker is decoding is on the
    /// GPU. False if some were still decoding when it ran out.
    ///
    /// For a verb that draws once with no frame loop after it (`shot`): a
    /// prefab spawned in the last frames of `--after` asked for its model on
    /// a worker, and the picture was taken before the worker finished, so
    /// whole prefabs were missing from it. The frame loop never waits; it
    /// draws them on whichever frame they land.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn settle_model_imports(&mut self, limit: std::time::Duration) -> bool {
        let deadline = floptle_core::time::Instant::now() + limit;
        loop {
            self.pump_model_imports();
            if self.model_jobs.is_empty() {
                return true;
            }
            if floptle_core::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// The browser's half of the pump: import queued models until this frame
    /// has written [`WEB_UPLOAD_BUDGET`] bytes to the GPU, and at least one.
    /// "This frame" runs from [`Editor::begin_draw_frame`], however many
    /// times the queue is pumped in between.
    ///
    /// A browser keeps the memory it moved a frame's GPU writes through, and
    /// sizes it to the largest frame it has seen. Every model a menu preloads,
    /// imported in one frame, made that 800 MB and more, held for the rest of
    /// the session in the page's own process: on an iPhone the page was
    /// closed for it before the world finished loading. A frame's worth at a
    /// time, the browser reuses the same few megabytes.
    #[cfg(any(target_arch = "wasm32", test))]
    fn pump_model_queue(&mut self) {
        if self.gpu.is_none() || self.raster.is_none() {
            return;
        }
        let t = floptle_core::profile::Span::new();
        // Counted across the frame, not this call: the queue is pumped more
        // than once a frame, and each pump spending a whole budget made the
        // budget a multiple of itself.
        let budget = self.model_queue_budget();
        let mut spent = 0u64;
        while self.model_queue_frame_spent < budget
            && let Some(path) = self.model_queue.pop_front()
        {
            if self.mesh_registry.contains_key(&path) || self.model_failed.contains(&path) {
                continue;
            }
            let file = resolve_asset_path(&self.project_root, &path);
            if self.share_loaded_model(&path, &file) {
                continue;
            }
            let decoded = floptle_assets::import_model(&file).map_err(|e| e.to_string());
            let bytes = decoded.as_ref().map_or(0, floptle_assets::Model::upload_bytes);
            spent += bytes;
            self.model_queue_frame_spent += bytes;
            if !self.install_model(&path, &file, decoded) {
                self.model_failed.insert(path);
            }
            self.model_queue_done.0 += 1;
        }
        self.model_queue_done.1 += spent;
        if spent > 0 && self.model_queue.is_empty() {
            let (n, bytes) = std::mem::take(&mut self.model_queue_done);
            let (pictures, picture_bytes) =
                self.raster.as_ref().map_or((0, 0), |r| (r.mesh_texture_count(), r.mesh_texture_bytes()));
            log::info!(
                "models: {n} loaded ({:.1} MB as imported); {pictures} distinct pictures, {:.1} MB on the GPU",
                bytes as f64 / 1048576.0,
                picture_bytes as f64 / 1048576.0
            );
        }
        self.profile_record(floptle_core::profile::Bucket::Models, t.ms());
    }

    /// The GPU bytes a frame may put in from the browser's model queue.
    #[cfg(any(target_arch = "wasm32", test))]
    fn model_queue_budget(&self) -> u64 {
        #[cfg(test)]
        if let Some(b) = self.model_queue_test_budget {
            return b;
        }
        WEB_UPLOAD_BUDGET
    }

    /// File `path` under the model already on the GPU from the same `file`
    /// by another name, sharing its parts, and answer whether there was one.
    /// Only a model without a rig: a rig is posed per model.
    fn share_loaded_model(&mut self, path: &str, file: &Path) -> bool {
        let Some(shared) = self
            .model_files
            .get(&floptle_vfs::normalize(file))
            .and_then(|first| self.mesh_registry.get(first))
            .filter(|a| a.rig.is_none())
            .map(|a| MeshAsset { merged: None,
                parts: a.parts.clone(),
                part_meta: a.part_meta.clone(),
                tex_filter: a.tex_filter,
                size: a.size,
                rig: None,
            })
        else {
            return false;
        };
        self.mesh_registry.insert(path.to_string(), shared);
        true
    }

    /// Whether `path` is waiting in the browser's model queue.
    fn model_queued(&self, path: &str) -> bool {
        #[cfg(any(target_arch = "wasm32", test))]
        return self.model_queue.iter().any(|p| p == path);
        #[cfg(not(any(target_arch = "wasm32", test)))]
        {
            let _ = path;
            false
        }
    }

    /// A model a scene being opened names. In a browser it joins the queue:
    /// a whole scene's models imported at once are one frame's GPU writes,
    /// and the browser keeps memory the size of that frame (see
    /// `pump_model_queue`). Everywhere else it is imported now.
    fn scene_model(&mut self, path: &str) {
        #[cfg(target_arch = "wasm32")]
        if self.gpu.is_some() && self.raster.is_some() {
            self.request_model(path);
            return;
        }
        self.import_model(path);
    }

    /// Whether a model is ready to draw (`Some(true)`), failed (`Some(false)`),
    /// or still on its way (`None`) — what `assets.preload` waits on.
    ///
    /// A host with nothing to draw with (`floptle run`, a dedicated server)
    /// answers loaded: there is nothing to wait for, and a game waiting on a
    /// preload must run there the same as anywhere.
    pub(crate) fn model_status(&self, path: &str) -> Option<bool> {
        if self.mesh_registry.contains_key(path) || self.gpu.is_none() || self.raster.is_none() {
            Some(true)
        } else if self.model_failed.contains(path) {
            Some(false)
        } else if self.model_jobs.contains_key(path) || self.model_queued(path) {
            None
        } else {
            // Never asked for: a path that has not been requested cannot be
            // waited on, and the caller requests before it asks.
            Some(false)
        }
    }

    /// A model on a host with nothing to draw with: its rig and nothing else,
    /// so a dedicated server and `floptle run` pose the skeleton and a script
    /// can ask where a bone is. A model with no rig is remembered as one and
    /// never read again. True when the rig is registered.
    fn import_rig_headless(&mut self, path: &str, file: &Path) -> bool {
        load_spring_default(&mut self.spring_defaults, &mut self.console, path, file);
        if self.model_failed.contains(path) {
            return false;
        }
        let t = floptle_core::profile::Span::new();
        let ok = match floptle_assets::import_rig_only(file) {
            Ok(Some(model)) => {
                let overrides = crate::rig_overrides::RigOverrides::load(file);
                let rig = anim::rig_from_model(&model, &overrides);
                self.mesh_registry.insert(
                    path.to_string(),
                    MeshAsset { merged: None,
                        parts: Vec::new(),
                        part_meta: Vec::new(),
                        tex_filter: overrides.texture_filter,
                        size: model.size,
                        rig: Some(rig),
                    },
                );
                true
            }
            Ok(None) => false,
            Err(e) => {
                floptle_say::say_err!("  rig import {path} failed ({e})");
                false
            }
        };
        if !ok {
            self.model_failed.insert(path.to_string());
        }
        self.profile_record(floptle_core::profile::Bucket::Models, t.ms());
        ok
    }

    /// Choose where a model's origin sits on import (`None` = no setting,
    /// which imports centred), persisted in its `.rig.ron` sidecar.
    ///
    /// The setting moves every vertex, so everything that kept a copy of the
    /// model's shape lets go of it: the GPU registration (every spelling of
    /// the path; the ensure sweep re-imports it next frame), the collider
    /// wireframe, and the shadow-occluder bake. Colliders and the navmesh read
    /// through `gltf_import::geometry`, whose cache is keyed on the sidecar.
    pub(crate) fn set_model_origin(&mut self, path: &str, origin: Option<floptle_assets::ModelOrigin>) {
        let abs = self.resolve_asset_path(path);
        let mut ov = crate::rig_overrides::RigOverrides::load(&abs);
        if ov.origin == origin {
            return;
        }
        ov.origin = origin;
        if let Err(e) = ov.save(&abs) {
            self.console.push(floptle_script::LogLevel::Error, format!("saving {}: {e}", abs.display()), None);
            return;
        }
        let root = self.project_root.clone();
        let rel = crate::assets::asset_rel_path(path, &root);
        let same = |k: &str| crate::assets::asset_rel_path(k, &root) == rel;
        self.mesh_registry.retain(|k, _| !same(k));
        self.model_files.retain(|_, first| !same(first));
        self.mesh_wire_cache.retain(|k, _| !same(k));
        self.occluder_cache.retain(|k, _| !same(&k.0));
        self.mesh_occluders.retain(|_, (k, _)| !same(&k.0));
        if let Some(wanted) = self.occluders_wanted.as_mut() {
            wanted.retain(|_, (k, _)| !same(&k.0));
        }
    }

    /// The GPU half of an import: upload a decoded model's parts and textures,
    /// build its rig, and register it under `path`.
    fn install_model(
        &mut self,
        path: &str,
        file: &Path,
        decoded: Result<floptle_assets::Model, String>,
    ) -> bool {
        // Imported on this thread while a worker was still decoding it (a
        // particle effect wanted it now): the first registration stands, and a
        // second would leave the first's GPU meshes orphaned.
        if self.mesh_registry.contains_key(path) {
            return true;
        }
        let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) else {
            return false;
        };
        let overrides = crate::rig_overrides::RigOverrides::load(file);
        // The embedded textures' filter, applied as the parts register: "smooth
        // + mipmaps" needs its mip chain built from the pixels at upload. The
        // model's own choice first, then the project's, then each file's.
        let chosen = model_filter_choice(overrides.texture_filter, &self.project);
        let rules = self.project.imported_materials_resolved();
        match decoded {
            // Rigged: any glTF with animations keeps its node tree + clips
            // (parts stay node-local and get posed each frame).
            Ok(floptle_assets::Model::Rigged(model)) => {
                load_spring_default(&mut self.spring_defaults, &mut self.console, path, std::path::Path::new(file));
                let parts: Vec<MeshId> = model
                    .parts
                    .iter()
                    .map(|p| {
                        let sampling = embedded_sampling(chosen, &model.texture_filters, p.texture);
                        raster.register_sampled(gpu, &p.mesh, p.texture.map(|i| &model.textures[i]), sampling)
                    })
                    .collect();
                let mut images = std::collections::HashMap::new();
                let part_meta = model
                    .parts
                    .iter()
                    .map(|p| crate::PartMeta {
                        material: p.material.clone(),
                        base_color: p.base_color,
                        textured: p.texture.is_some(),
                        imported: imported_look(
                            gpu,
                            raster,
                            (&model.textures, &model.texture_filters),
                            (p.texture, p.base_color, &p.maps),
                            chosen,
                            &mut images,
                            rules,
                        ),
                    })
                    .collect();
                let mut rig = anim::rig_from_model(&model, &overrides);
                // Bind pose + per-vertex weights to the GPU once, here: from now on
                // this model's characters are deformed in the vertex shader.
                anim::upload_skins(gpu, raster, &mut rig);
                let skinned = model.parts.iter().filter(|p| p.skin.is_some()).count();
                let verts: usize = model.parts.iter().map(|p| p.mesh.vertices.len()).sum();
                self.mesh_registry.insert(
                    path.to_string(),
                    MeshAsset { merged: None,
                        parts,
                        part_meta,
                        tex_filter: overrides.texture_filter,
                        size: model.size,
                        rig: Some(rig),
                    },
                );
                // Surface the import stats to the Console so an incomplete import (e.g. a
                // Blender Mirror modifier that wasn't applied at export, which drops half
                // the geometry) is visible — the missing half lives in the .glb, not here.
                self.console.push(
                    floptle_script::LogLevel::Debug,
                    format!(
                        "imported {path} — rigged: {} part(s) ({skinned} skinned), {verts} verts, {} clip(s)",
                        model.parts.len(),
                        model.clips.len()
                    ),
                    None,
                );
                floptle_say::say_err!("  imported {path} (rigged, {} clip(s))", model.clips.len());
            }
            Ok(floptle_assets::Model::Static(model)) => {
                let parts: Vec<MeshId> = model
                    .parts
                    .iter()
                    .map(|p| {
                        let sampling = embedded_sampling(chosen, &model.texture_filters, p.texture);
                        raster.register_sampled(gpu, &p.mesh, p.texture.map(|i| &model.textures[i]), sampling)
                    })
                    .collect();
                let mut images = std::collections::HashMap::new();
                let part_meta = model
                    .parts
                    .iter()
                    .map(|p| crate::PartMeta {
                        material: p.material.clone(),
                        base_color: p.base_color,
                        textured: p.texture.is_some(),
                        imported: imported_look(
                            gpu,
                            raster,
                            (&model.textures, &model.texture_filters),
                            (p.texture, p.base_color, &p.maps),
                            chosen,
                            &mut images,
                            rules,
                        ),
                    })
                    .collect();
                // Parts that share one texture and its maps and do not blend
                // can draw as one instance, a material per slot (card 0685):
                // their mesh laid end to end is registered beside them. Parts
                // whose pictures differ can too, when each kind of picture
                // (base, normal, metal-rough, occlusion, emissive) is one
                // sampling across the parts that have it, and one shape at
                // sizes a power of two apart: those pictures are written into
                // texture arrays here (cards 0690, 0692). Whether
                // a node's parts really do merge is decided each frame, against
                // what its overrides make of them; this only says they can.
                let merged = {
                    let first = &model.parts[0];
                    let refs: Vec<&floptle_render::MeshData> = model.parts.iter().map(|p| &p.mesh).collect();
                    let opaque = model.parts.iter().all(|p| !matches!(p.maps.alpha_mode, floptle_assets::glb_write::AlphaMode::Blend));
                    let kinds = |p: &floptle_assets::gltf_import::ImportedPart| [p.texture, p.maps.normal, p.maps.metallic_roughness, p.maps.occlusion, p.maps.emissive];
                    let same = model.parts.iter().all(|p| kinds(p) == kinds(first));
                    let sampling_of = |i: usize| embedded_sampling(chosen, &model.texture_filters, Some(i));
                    // Each kind: one sampling across the parts that have a
                    // picture of it, each size able to share the biggest's array.
                    let fits = (0..5).all(|k| {
                        let pics: Vec<usize> = model.parts.iter().filter_map(|p| kinds(p)[k]).collect();
                        let Some(sizes) = pics.iter().map(|&i| model.textures.get(i).map(|t| (t.width, t.height))).collect::<Option<Vec<_>>>() else {
                            return false;
                        };
                        let big = sizes.iter().copied().max_by_key(|s| s.0).unwrap_or_default();
                        pics.iter().all(|&i| sampling_of(i) == sampling_of(pics[0]))
                            && sizes.iter().all(|&s| floptle_render::raster::sizes_share_an_array(s, big))
                    });
                    let arrays = opaque && !same && fits && crate::mesh_instances::merge_arrays_on();
                    (opaque && (same || arrays))
                        .then(|| floptle_render::merge_parts(&refs))
                        .flatten()
                        .map(|(mesh, starts)| {
                            let id = if arrays {
                                raster.register(gpu, &mesh, None)
                            } else {
                                let sampling = embedded_sampling(chosen, &model.texture_filters, first.texture);
                                raster.register_sampled(gpu, &mesh, first.texture.map(|i| &model.textures[i]), sampling)
                            };
                            if arrays {
                                // Every picture the parts wear, as the shared ids
                                // their looks bind, written into the pools.
                                let mut pictures: Vec<usize> = model.parts.iter().flat_map(|p| kinds(p).into_iter().flatten()).collect();
                                pictures.sort_unstable();
                                pictures.dedup();
                                for i in pictures {
                                    let data = &model.textures[i];
                                    let sampling = sampling_of(i);
                                    let t = *images.entry(i).or_insert_with(|| raster.register_texture_shared(gpu, data, sampling));
                                    raster.pool_texture(gpu, t, data, sampling);
                                }
                            }
                            // Each part's own picture as the shared id its look
                            // would bind: what its slot wears in an array set,
                            // whether the arrays are filled here (pictures the
                            // file embeds) or at first use (pictures a material
                            // file or an override brings).
                            let own_tex = model
                                .parts
                                .iter()
                                .map(|p| {
                                    p.texture.and_then(|i| {
                                        let data = model.textures.get(i)?;
                                        Some(*images.entry(i).or_insert_with(|| raster.register_texture_shared(gpu, data, sampling_of(i))))
                                    })
                                })
                                .collect();
                            // It may draw through texture arrays (its own pictures,
                            // or ones overrides bring): have their pipelines built
                            // off the frame before it is first drawn.
                            raster.prewarm_arrays(gpu);
                            crate::MergedMesh { mesh: id, starts, arrays, own_tex }
                        })
                };
                self.mesh_registry.insert(
                    path.to_string(),
                    MeshAsset {
                        merged,
                        parts,
                        part_meta,
                        tex_filter: overrides.texture_filter,
                        size: model.size,
                        rig: None,
                    },
                );
                self.model_files.entry(floptle_vfs::normalize(file)).or_insert_with(|| path.to_string());
                floptle_say::say_err!("  imported {path}");
            }
            Err(e) => {
                floptle_say::say_err!("  import {path} failed: {e}");
                // The node stays in the scene and draws nothing, so without this
                // line the only sign is a hole where the model should stand.
                if self.model_import_reported.insert((path.to_string(), e.clone())) {
                    self.console.push(
                        floptle_script::LogLevel::Error,
                        format!("model {path} did not load: {e}"),
                        None,
                    );
                }
                return false;
            }
        }
        // A model imported after Play started — a script spawning a prefab, a
        // scatter prototype baking — has to reach `node:materials()` too, or a
        // runtime-spawned character has no parts a script can name.
        self.script_host.set_model_slots(self.model_slots());
        true
    }

    /// Create a new blank scene `<name>.ron`, save it, and switch the editor to it.
    pub(crate) fn new_scene(&mut self, name: &str) {
        self.reset_anim_bindings();
        self.editing_prefab = None; // a new scene is a scene
        let name = {
            let n = name.trim();
            if n.is_empty() { "untitled".to_string() } else { n.to_string() }
        };
        let _ = floptle_vfs::create_dir_all(self.project_root.join("scenes"));
        let path = self.project_root.join("scenes").join(format!("{name}.ron"));
        // A starter Down gravity node so bodies fall without setup — part of
        // the new-scene template only (never healed back in on load): gravity
        // volumes are optional, and deleting this one sticks. Space scenes
        // with celestial bodies simply don't want it. (Parsed from RON so
        // every serde field default — visible, cast_shadow… — applies.)
        let gravity: floptle_scene::NodeDoc = ron::from_str(
            r#"(
                name: "Gravity",
                transform: (
                    translation: (0.0, 0.0, 0.0),
                    rotation: (0.0, 0.0, 0.0, 1.0),
                    scale: (1.0, 1.0, 1.0),
                ),
                matter: GravityVolume(radial: false, strength: 10.0, radius: 20.0),
                scripts: [],
            )"#,
        )
        .expect("gravity node template");
        let doc = floptle_scene::SceneDoc {
            name: name.clone(),
            lighting: floptle_scene::LightDoc::default(),
            nodes: vec![default_camera_node(), gravity],
        };
        if let Err(e) = floptle_scene::save(&doc, &path) {
            floptle_say::say_err!("  new scene failed: {e}");
            return;
        }
        self.world = World::new();
        floptle_scene::spawn_into(&doc, &mut self.world);
        self.set_scene_file(&path);
        self.adopt_terrain();
        self.adopt_tilesets();
        // Maps first: a blockout node's paint is keyed to its triangulation,
        // and the triangulation comes out of the map store — loading paint
        // before the geometry it belongs to would find nothing to attach to
        // and quietly drop it.
        self.adopt_maps();
        self.adopt_paint();
        self.adopt_tex_paint();
        // A brand-new scene has no bake; clear whatever the last one had.
        self.adopt_scene_bakes();
        self.selection.clear();
        self.history = History::default();
        self.mesh_registry.clear();
        self.model_files.clear();
        self.paint_meshes.clear(); // stale CPU geometry would paint the wrong vertices
        self.mesh_wire_cache.clear(); // keep the collider-wire cache in lockstep
        self.scene_dirty = false;
        self.asset_tree = build_assets(&self.project_root);
        floptle_say::say_err!("  new scene: {}", path.display()); // progress, so: stderr
    }

    /// Open an existing scene `.ron` (double-clicked in Assets). Resets the world to
    /// it, loads its terrain + meshes. The caller handles unsaved-changes prompting.
    pub(crate) fn open_scene_file(&mut self, path: &str) {
        self.reset_anim_bindings();
        // Opening a scene is the way out of prefab editing, and the only one —
        // which is what keeps "am I editing a prefab" a question with one answer.
        self.editing_prefab = None;
        let p = Path::new(path);
        let doc = match floptle_scene::load(p) {
            Ok(d) => d,
            Err(e) => {
                // **Say so.** This was an `eprintln!`, which in a windowed build
                // goes to a terminal that is usually not there — so a scene the
                // loader refused looked exactly like a double-click that did not
                // register, and the reasonable conclusion was that opening scenes
                // is flaky. It is not: the file did not parse, and the parser
                // says where.
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("could not open {} — {e}", p.display()),
                    None,
                );
                self.toast = Some((format!("⚠  {} did not load — see the Console", p.display()), 6.0));
                floptle_say::say_err!("  open scene failed: {e}");
                return;
            }
        };
        self.playing = false;
        self.paused = false;
        self.play_snapshot = None;
        self.world = World::new();
        floptle_scene::spawn_into(&doc, &mut self.world);
        self.report_scene_wiring(&doc);
        self.sync_linked_materials();
        self.migrate_legacy_post(&doc);
        self.set_scene_file(p);
        self.adopt_terrain();
        self.adopt_tilesets();
        // Maps first: a blockout node's paint is keyed to its triangulation,
        // and the triangulation comes out of the map store — loading paint
        // before the geometry it belongs to would find nothing to attach to
        // and quietly drop it.
        self.adopt_maps();
        self.adopt_paint();
        self.adopt_tex_paint();
        // The scene's baked GI (its `.fgi`), if it has one. Absent = no bounce,
        // which is exactly how every scene rendered before v0.45.
        self.adopt_scene_bakes();
        self.register_scene_meshes();
        // A scene saved before its textures were sliced — or whose materials a
        // script built — carries a sheet grid that disagrees with the project's
        // import settings, and that disagreement draws as a sprite showing its
        // whole sheet stretched across itself.
        let corrected = crate::assets::sync_sheet_grids(
            &mut self.world,
            &self.texture_settings,
            &self.project_root.clone(),
        );
        self.selection.clear();
        self.selected_asset = None;
        self.history = History::default();
        self.scene_dirty = false;
        // …and if it did correct something, say so and leave the scene dirty. A
        // correction the person is not told about is one they cannot save, and
        // an exported build ships the scene file — so a grid fixed only in
        // memory is a grid the build does not get.
        if corrected {
            self.scene_dirty = true;
            self.console.push(
                floptle_script::LogLevel::Debug,
                "some materials disagreed with their texture's spritesheet grid and were put \
                 back in step — save the scene to keep it"
                    .to_string(),
                None,
            );
        }
        self.check_autosave(); // offer crash recovery if an autosave is newer
        self.square_view_to_a_2d_camera();
        floptle_say::say_err!("  opened scene: {}", p.display()); // progress, so: stderr
    }

    /// A 2D scene opens in a 2D Scene view: locked to the front, orthographic,
    /// centred where the game camera looks and a little wider than it.
    ///
    /// The lock used to be a menu item you had to find and set again in every
    /// session, so a 2D scene opened in a perspective free-fly view of a
    /// paper-thin level seen from an angle. Only for a game camera that is
    /// orthographic AND faces straight down −Z: a tilted orthographic camera
    /// is an isometric 3D game, which wants its free view left alone.
    pub(crate) fn square_view_to_a_2d_camera(&mut self) {
        use floptle_core::math::Vec3;
        let Some(cam) = floptle_core::active_camera(&self.world) else { return };
        let Some(Matter::Camera { ortho: true, ortho_height, .. }) = self.world.get::<Matter>(cam) else {
            return;
        };
        let height = *ortho_height;
        let wt = floptle_core::world_transform(&self.world, cam);
        if (wt.rotation * Vec3::NEG_Z).z > -0.9 {
            return;
        }
        self.camera.set_lock(floptle_render::ViewLock::Front);
        self.camera.set_ortho(Some(height * 1.25));
        self.camera.position = wt.translation;
    }

    /// Register the GPU meshes named by a set of paths, importing each once.
    ///
    /// Prefer this to [`Self::register_scene_meshes`] whenever the caller knows
    /// which models arrived. Registering "everything in the scene" to account for
    /// one new prop means spawning a desk into a room holding two thousand
    /// props clones two thousand asset paths and re-imports all of them, per
    /// desk.
    pub(crate) fn register_meshes<'a>(&mut self, paths: impl IntoIterator<Item = &'a str>) {
        let mut seen = std::collections::HashSet::new();
        let wanted: Vec<String> =
            paths.into_iter().filter(|p| seen.insert(*p)).map(str::to_string).collect();
        for p in wanted {
            // Mid-game in the background, like `node.model`; in the editor a
            // placed prefab's models are there when it lands.
            if self.playing {
                self.request_model(&p);
            } else {
                self.import_model(&p);
            }
        }
    }

    /// Register the GPU meshes for every imported model the current scene
    /// references. For opening a scene, where "everything" is the honest answer.
    pub(crate) fn register_scene_meshes(&mut self) {
        let mesh_paths: Vec<String> = self
            .world
            .query::<Matter>()
            .filter_map(|(_, m)| match m {
                Matter::Mesh { asset_path } => Some(asset_path.clone()),
                _ => None,
            })
            .collect();
        for p in mesh_paths {
            self.scene_model(&p);
        }
    }

    // ---- project paths (everything resolves against `project_root`) ----

    /// The file the open scene loads from and saves to.
    ///
    /// **This is `scene_rel`, not `scenes/{scene_name}.ron`**.
    /// `scene_name` is only the file stem — it is what the hierarchy header and
    /// the window title show, and what `scene.current()` hands a script. A save
    /// path built out of it throws the subfolder away:
    /// `scenes/cutscenes/Opening.ron` loads and `scenes/Opening.ron` is
    /// written — a different file, at the project root, reported as a success,
    /// so every edit looks reverted on reopen while a stray file accumulates
    /// the real work.
    ///
    /// `scene_rel` records the true relative path — multiplayer names scenes by
    /// it on the wire — so it is what the save uses.
    pub(crate) fn scene_path(&self) -> PathBuf {
        let rel = self.scene_rel_or_default();
        match rel.strip_prefix(floptle_script::paths::USER_PREFIX) {
            Some(rest) => self.user_dir().join(rest),
            None => self.project_root.join(rel),
        }
    }

    /// Load this scene's sidecar bakes — the baked GI (`.fgi`) and the navmesh
    /// (`.fnav`) — from beside the scene file.
    ///
    /// **Every path that opens a scene has to run this**, the same way each of
    /// them runs `adopt_terrain` / `adopt_maps` / `adopt_paint`: a bake is a
    /// file keyed to the scene, not a part of its `.ron`. Two of the five ways
    /// a scene gets opened skipped it — the boot path and a `scene.load` during
    /// Play — and the symptom was a level that came up with no navmesh overlay
    /// and no bounce light while both files sat right there on disk, with
    /// nothing said. `tick_nav_autobake` re-checks `bakes_loaded_scene` every
    /// frame so a path that forgets is corrected rather than believed.
    pub(crate) fn adopt_scene_bakes(&mut self) {
        self.bakes_loaded_scene = Some(self.scene_path());
        self.load_gi();
        self.load_nav();
    }

    /// Read `project.ron`, and **say so when it will not parse**.
    ///
    /// `floptle_scene::load_project` answers a default config for a file it
    /// could not read, which is right — a project with a broken settings file
    /// should still open — and silent, which is not. One misplaced bracket and
    /// the whole project comes up with no title, the wrong frame pacing, none of
    /// its layers and none of its mixer, looking exactly like a project that was
    /// never configured. Nothing anywhere says the file was even read.
    ///
    /// The distinction is already available (`try_load_project` separates
    /// absent from unparseable); this is the call site using it. Absent stays
    /// quiet — a project without a `project.ron` is a project with defaults, and
    /// that is a real state, not a fault.
    /// Point the script host at this project's `vec3` backing.
    ///
    /// Loud on refusal rather than silent: `fast` installs a wrapper that can
    /// fail to load. Such a project still opens and still runs — in `exact`,
    /// which is what its scripts were written against anyway — but the
    /// Console says so, because a project
    /// whose stated setting is being ignored should never have to be guessed at.
    pub(crate) fn apply_script_vec3_mode(&mut self) {
        // The planet generator a script's planets are made by rides the same
        // two moments: this project's, so its worlds stay the worlds they were.
        self.script_host.set_terrain_generator(self.project.terrain_generator_resolved());
        let mode = match self.project.script_vec3_resolved() {
            floptle_scene::ScriptVec3Doc::Exact => floptle_script::Vec3Mode::Exact,
            floptle_scene::ScriptVec3Doc::Fast => floptle_script::Vec3Mode::Fast,
        };
        // Called on open and on every Play start (a project setting changed in
        // the ⚙ tab lands on the next Play, as the row says), so the
        // orientation line below is for a change of mode, not every press.
        let was = self.script_host.vec3_mode();
        if let Err(e) = self.script_host.set_vec3_mode(mode) {
            self.console.push(floptle_script::LogLevel::Warn, e, None);
        } else if mode == floptle_script::Vec3Mode::Fast && was != mode {
            // The one line a developer needs to have read before the first
            // `v.x = n` raises at them: what they are on, and what to write
            // instead. Debug level — it is orientation, not a problem.
            self.console.push(
                floptle_script::LogLevel::Debug,
                "scripts run the `fast` vec3: 32-bit, immutable, no allocation. A vector cannot be \
                 assigned into — write `v = v:withX(n)` rather than `v.x = n` (it works on both \
                 vec3s), and `type(v)` answers \"vector\". Nodes (`node.x = n`) are unchanged. \
                 Project Settings → Scripting → Script vec3 picks `exact` for a world past ~131 km."
                    .into(),
                None,
            );
        }
    }

    pub(crate) fn read_project_config(&mut self) -> floptle_scene::ProjectConfigDoc {
        let path = self.project_cfg_path();
        match floptle_scene::try_load_project(&path) {
            Ok(Some(mut cfg)) => {
                // A project.ron that exists but predates `script_vec3` gets its
                // vec3 choice pinned, exactly as `load_project` does — this
                // call site reads the file itself (to tell "absent" from
                // "unparseable"), so it has to carry the same rule or opening
                // a project through the editor would leave the choice implicit
                // while opening it any other way wrote it down.
                if cfg.pin_script_vec3() {
                    // The pin is only a fact once it is in the file, and the
                    // editor is what owns project.ron — a headless verb reads a
                    // project and must not rewrite it. Said once, the first
                    // time: a change written into somebody's project file
                    // without a word is the kind of thing that gets noticed a
                    // week later in a diff.
                    if self.window.is_some() {
                        match floptle_scene::save_project(&cfg, &path) {
                            Ok(()) => self.console.push(
                                floptle_script::LogLevel::Debug,
                                "this project predates the vec3 setting, so it has been pinned to \
                                 `exact` in project.ron — the 64-bit, mutable vector it has always \
                                 had; nothing about its scripts changes. New projects start on \
                                 `fast` (32-bit, immutable, no allocation). Project Settings → \
                                 Script vec3 switches it, and `floptle lint --vec3` lists what \
                                 switching would take."
                                    .into(),
                                None,
                            ),
                            Err(e) => self.console.push(
                                floptle_script::LogLevel::Warn,
                                format!(
                                    "this project predates the vec3 setting and runs the `exact` \
                                     vec3, but that could not be recorded in project.ron: {e}"
                                ),
                                None,
                            ),
                        }
                    } else {
                        self.console.push(
                            floptle_script::LogLevel::Debug,
                            "this project predates the vec3 setting and runs the `exact` vec3 — \
                             the 64-bit, mutable vector it has always had. Opening it in the \
                             editor records that choice in project.ron."
                                .into(),
                            None,
                        );
                    }
                }
                cfg
            }
            Ok(None) => Default::default(),
            Err(e) => {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!(
                        "{} could not be read ({e}) — the project has opened with DEFAULT \
                         settings, so its title, frame pacing, layers and mixer are not the \
                         ones in that file. Fix the file and reopen; nothing has overwritten \
                         it.",
                        path.display()
                    ),
                    None,
                );
                self.toast = Some((
                    "⚠  project.ron did not parse — opened with default settings, see the \
                     Console"
                        .into(),
                    8.0,
                ));
                Default::default()
            }
        }
    }

    pub(crate) fn project_cfg_path(&self) -> PathBuf {
        self.project_root.join("project.ron")
    }

    pub(crate) fn materials_dir(&self) -> PathBuf {
        self.project_root.join("materials")
    }

    pub(crate) fn scripts_dir(&self) -> PathBuf {
        self.project_root.join("scripts")
    }

    /// Resolve an asset path the way the rest of the editor does (`ensure_texture`,
    /// the IDE): the asset tree stores paths as walked from `project_root` — which
    /// may itself be relative (the default is plain `assets`) — so a stored path is
    /// usually already resolvable as-is. Only a bare project-relative path (e.g. a
    /// hand-edited `shaders/foo.flsl` in a scene file) needs the root joined on.
    /// Joining unconditionally double-prefixes the root: `assets/assets/…` (enoent).
    pub(crate) fn resolve_asset_path(&self, path: &str) -> PathBuf {
        resolve_asset_path(&self.project_root, path)
    }

    // ---- asset file operations (the in-engine create / rename / delete) --------
    /// Create a new folder inside `dir` (auto-numbered if `new_folder` is taken),
    /// then rescan so it appears in the browser.
    pub(crate) fn new_folder(&mut self, dir: &str) {
        let target = unique_path(Path::new(dir), "new_folder", None);
        if let Err(e) = floptle_vfs::create_dir_all(&target) {
            floptle_say::say_err!("  new folder failed: {e}");
            return;
        }
        self.asset_tree = build_assets(&self.project_root);
        self.selected_asset = Some(target.to_string_lossy().to_string());
    }

    /// Create a new blank `.lua` script (seeded with a skeleton) and open it in the
    /// IDE. Scripts must live under a `scripts/` path to be recognised, so a `dir`
    /// that isn't already inside one falls back to the project `scripts/`.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn new_script(&mut self, dir: &str) {
        let dirp = PathBuf::from(dir);
        let target_dir = if dir.replace('\\', "/").contains("/scripts") {
            dirp
        } else {
            self.scripts_dir()
        };
        if let Err(e) = floptle_vfs::create_dir_all(&target_dir) {
            floptle_say::say_err!("  new script failed: {e}");
            return;
        }
        let path = unique_path(&target_dir, "script", Some("lua"));
        let name = script_name_of(&path.to_string_lossy());
        if let Err(e) = floptle_vfs::write(&path, script_template(&name)) {
            floptle_say::say_err!("  new script failed: {e}");
            return;
        }
        self.asset_tree = build_assets(&self.project_root);
        let p = path.to_string_lossy().to_string();
        self.ide.open_file(&p);
        if let Some(dock) = self.dock_state.as_mut() {
            focus_scripting_tab(dock);
        }
        self.selected_asset = Some(p.clone());
        // Immediately prompt for the name: open the naming modal with an empty field (the
        // ".lua" suffix is fixed), so you just type a name and press Enter. Cancel keeps the
        // default "script.lua".
        self.rename_target = Some((p, String::new()));
    }

    /// Create a new `.flsl` shader in `dir` (or the project's `shaders/` folder when the
    /// target isn't shader-ish), seeded from the worked-example template, opened in the
    /// IDE with the naming modal up — the same flow as a new Lua script.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn new_shader(&mut self, dir: &str) {
        let dirp = PathBuf::from(dir);
        let target_dir = if dir.replace('\\', "/").contains("/shaders") {
            dirp
        } else {
            self.project_root.join("shaders")
        };
        if let Err(e) = floptle_vfs::create_dir_all(&target_dir) {
            floptle_say::say_err!("  new shader failed: {e}");
            return;
        }
        let path = unique_path(&target_dir, "shader", Some("flsl"));
        if let Err(e) = floptle_vfs::write(&path, floptle_shader::NEW_SHADER_TEMPLATE) {
            floptle_say::say_err!("  new shader failed: {e}");
            return;
        }
        self.asset_tree = build_assets(&self.project_root);
        let p = path.to_string_lossy().to_string();
        self.ide.open_file(&p);
        if let Some(dock) = self.dock_state.as_mut() {
            focus_scripting_tab(dock);
        }
        self.selected_asset = Some(p.clone());
        self.rename_target = Some((p, String::new()));
    }

    /// Rename a file/folder to `new_name` within its current parent directory. If the
    /// typed name has no extension, the original file's extension is kept (so naming a new
    /// `.lua` script "player" yields "player.lua", and a rename can't drop the extension).
    /// The directories holding files keyed by a scene's stem rather than by its
    /// path — terrain fields, the blockout map, vertex paint, autosaves.
    const SCENE_SIDECAR_DIRS: [&'static str; 4] = ["terrain", "maps", "paint", ".floptle/autosave"];

    /// Every sidecar that belongs to `old_stem`, paired with where it has to go
    /// for `new_stem` to find it.
    ///
    /// Matched by the `<stem>.` prefix rather than by a list of extensions, so
    /// this keeps working when a new per-scene file is invented — the failure
    /// mode of an extension list is that the file nobody remembered is the one
    /// that goes missing, which is exactly the bug this exists to fix.
    /// `Terrain 1.ron` and `Terrain 10.ron` do not collide, because the dot is
    /// part of the prefix.
    pub(crate) fn scene_sidecar_moves(&self, old_stem: &str, new_stem: &str) -> Vec<(PathBuf, PathBuf)> {
        let mut out = Vec::new();
        if old_stem.is_empty() || new_stem.is_empty() || old_stem == new_stem {
            return out;
        }
        let prefix = format!("{old_stem}.");
        for dir in Self::SCENE_SIDECAR_DIRS {
            let d = self.project_root.join(dir);
            let Ok(entries) = floptle_vfs::read_dir(&d) else { continue };
            for entry in entries {
                if !entry.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(rest) = name.strip_prefix(&prefix) else { continue };
                out.push((d.join(&name), d.join(format!("{new_stem}.{rest}"))));
            }
        }
        out
    }

    #[cfg(feature = "editor-ui")]
    #[cfg(feature = "editor-ui")]
    pub(crate) fn rename_asset(&mut self, from: &str, new_name: &str) {
        let typed = new_name.trim();
        if typed.is_empty() {
            return;
        }
        let src = PathBuf::from(from);
        // The fixed suffix is everything after the first dot — so compound
        // extensions (.prefab.ron, .vfx.ron, .anim.ron) survive a rename that
        // types just the base name.
        let src_name = src.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let suffix = src_name.find('.').map(|i| &src_name[i..]).unwrap_or("");
        let final_name = if !floptle_vfs::is_dir(&src) && !typed.contains('.') && !suffix.is_empty() {
            format!("{typed}{suffix}")
        } else {
            typed.to_string()
        };
        let dst = src.parent().unwrap_or(Path::new(".")).join(&final_name);
        if dst == src {
            return;
        }
        if floptle_vfs::exists(&dst) {
            floptle_say::say_err!("  rename: {} already exists", dst.display());
            return;
        }
        // A scene carries files that are keyed by its stem — terrain fields, the
        // map, vertex paint, autosaves. Renaming the `.ron` alone orphans every
        // one of them, and the symptom is an empty terrain that looks exactly
        // like work that was never done.
        let is_scene = src.extension().is_some_and(|e| e == "ron")
            && src.starts_with(self.project_root.join("scenes"));
        let sidecars = if is_scene {
            let old_stem = Self::scene_name_of(&src);
            let new_stem = Self::scene_name_of(&dst);
            self.scene_sidecar_moves(&old_stem, &new_stem)
        } else {
            Vec::new()
        };
        // Decided while `src` still exists — after the rename there is nothing
        // left to compare against.
        let was_open = is_scene && {
            let open_abs = self.project_root.join(self.scene_rel_or_default());
            open_abs == src
                || open_abs.canonicalize().ok().zip(src.canonicalize().ok()).is_some_and(|(a, b)| a == b)
        };
        // Refuse the whole rename if any sidecar would land on a file that is
        // already there. Half a rename leaves a scene pointing at another
        // scene's terrain, which is worse than not renaming at all.
        if let Some((_, taken)) = sidecars.iter().find(|(_, to)| floptle_vfs::exists(to)) {
            let msg = format!(
                "rename refused: {} already exists — rename or move it first",
                taken.display()
            );
            floptle_say::say_err!("  {msg}");
            self.console.push(floptle_script::LogLevel::Error, msg.clone(), None);
            self.toast = Some((format!("⚠  {msg}"), 8.0));
            return;
        }
        let companion = crate::model_convert::companion_of(&src);
        if let Err(e) = std::fs::rename(&src, &dst) {
            floptle_say::say_err!("  rename failed: {e}");
            return;
        }
        self.rename_model_companion(companion, &dst);
        // The scene file has moved; bring its data with it. A sidecar that fails
        // to move is reported rather than swallowed — the user needs to know
        // which file to go and find.
        let mut moved = 0usize;
        for (from_p, to_p) in &sidecars {
            match std::fs::rename(from_p, to_p) {
                Ok(()) => moved += 1,
                Err(e) => {
                    let msg =
                        format!("scene renamed, but {} did not follow: {e}", from_p.display());
                    self.console.push(floptle_script::LogLevel::Error, msg, None);
                }
            }
        }
        if moved > 0 {
            self.console.push(
                floptle_script::LogLevel::Debug,
                format!("renamed {moved} file(s) that belong to this scene"),
                None,
            );
        }
        // If the open scene was the one renamed, follow it — otherwise the next
        // save writes its terrain back under the old name and orphans it again.
        if was_open {
            self.set_scene_file(&dst);
        }
        let dst_str = dst.to_string_lossy().to_string();
        // Follow the file in any open IDE tab, the graph tab and the selection.
        for f in &mut self.ide.open {
            if f.path == from {
                f.path = dst_str.clone();
                f.name = final_name.clone();
            }
        }
        if self.shader_graph.path.as_deref().is_some_and(|p| crate::assets::same_asset(p, from, &self.project_root)) {
            self.shader_graph.path = Some(crate::assets::asset_rel_path(&dst_str, &self.project_root));
        }
        if self.selected_asset.as_deref() == Some(from) {
            self.selected_asset = Some(dst_str.clone());
        }
        for s in self.asset_selection.iter_mut() {
            if s == from {
                *s = dst_str.clone();
            }
        }
        self.asset_tree = build_assets(&self.project_root);
    }

    /// Move asset files/folders into `dest_dir` (both absolute). Skips a source
    /// that is already there, that would overwrite an existing entry, or that is
    /// the destination itself / an ancestor of it. Rebuilds the tree once and
    /// follows the moved paths in the selection + open IDE tabs.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn move_assets(&mut self, sources: &[String], dest_dir: &Path) {
        if !floptle_vfs::is_dir(dest_dir) {
            return;
        }
        let sources = &crate::model_convert::with_companions(sources);
        let mut moved: Vec<(String, String)> = Vec::new();
        for src in sources {
            let sp = PathBuf::from(src);
            let Some(name) = sp.file_name() else { continue };
            let dst = dest_dir.join(name);
            // No-op if already in dest; refuse to move a folder into itself/descendant.
            if sp.parent() == Some(dest_dir) || dst == sp || dest_dir.starts_with(&sp) {
                continue;
            }
            if floptle_vfs::exists(&dst) {
                floptle_say::say_err!("  move: {} already exists", dst.display());
                continue;
            }
            if let Err(e) = std::fs::rename(&sp, &dst) {
                floptle_say::say_err!("  move failed: {e}");
                continue;
            }
            moved.push((src.clone(), dst.to_string_lossy().to_string()));
        }
        if moved.is_empty() {
            return;
        }
        // Follow moved paths in open IDE tabs, the graph tab + the selection.
        for (from, to) in &moved {
            for f in &mut self.ide.open {
                if &f.path == from {
                    f.path = to.clone();
                }
            }
            if self.shader_graph.path.as_deref().is_some_and(|p| crate::assets::same_asset(p, from, &self.project_root)) {
                self.shader_graph.path = Some(crate::assets::asset_rel_path(to, &self.project_root));
            }
            if self.selected_asset.as_deref() == Some(from.as_str()) {
                self.selected_asset = Some(to.clone());
            }
            for s in &mut self.asset_selection {
                if s == from {
                    *s = to.clone();
                }
            }
        }
        self.asset_tree = build_assets(&self.project_root);
    }

    /// Import OS files by copying them into a project folder — the native
    /// file-explorer drag-and-drop. Sources are absolute paths from the OS; each
    /// lands in `dest_dir` (auto-suffixed on name collision so nothing is
    /// clobbered). Directories are copied recursively. Dropped models are
    /// registered so they're usable immediately without a reload.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn import_files(&mut self, sources: &[PathBuf], dest_dir: &Path) {
        // Guard the destination: it must be a folder inside this project (a drop
        // that resolved to nothing falls back to the project root).
        let dest = if floptle_vfs::is_dir(dest_dir) && dest_dir.starts_with(&self.project_root) {
            dest_dir.to_path_buf()
        } else {
            self.project_root.clone()
        };
        let mut imported = 0usize;
        let mut model_refs: Vec<String> = Vec::new();
        for src in sources {
            if !floptle_vfs::exists(src) {
                continue;
            }
            // Refuse to copy a folder into itself/a descendant of it.
            if floptle_vfs::is_dir(src) && dest.starts_with(src) {
                continue;
            }
            let Some(stem) = src.file_stem().map(|s| s.to_string_lossy().to_string()) else {
                continue;
            };
            let ext = src.extension().map(|e| e.to_string_lossy().to_string());
            let dst = unique_path(&dest, &stem, ext.as_deref());
            let ok = if floptle_vfs::is_dir(src) {
                copy_dir_recursive(src, &dst).is_ok()
            } else {
                std::fs::copy(src, &dst).is_ok()
            };
            if !ok {
                self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!("import: failed to copy {}", src.display()),
                    None,
                );
                continue;
            }
            imported += 1;
            // A model dropped in is ready to use immediately: register it under its
            // project-relative ref (how scenes/pickers reference meshes).
            if floptle_vfs::is_file(src)
                && crate::assets::is_model(&dst.to_string_lossy())
                && let Ok(rel) = dst.strip_prefix(&self.project_root)
            {
                model_refs.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        if imported == 0 {
            return;
        }
        self.asset_tree = build_assets(&self.project_root);
        // A model the engine converts is converted now, not at the next scan.
        self.look_for_models_now();
        for r in &model_refs {
            self.import_model(r);
        }
        self.console.push(
            floptle_script::LogLevel::Debug,
            format!(
                "imported {imported} file(s) into {}",
                dest.strip_prefix(&self.project_root)
                    .map(|p| format!("assets/{}", p.display()))
                    .unwrap_or_else(|_| dest.display().to_string())
            ),
            None,
        );
    }

    /// Open the OS's native file picker (multi-select) and import the chosen
    /// files into `dir` when the user confirms. This is the reliable
    /// cross-platform import path: rfd's xdg-desktop-portal backend works on
    /// Wayland — where winit delivers no drag-and-drop — as well as on X11,
    /// Windows and macOS. The picker runs off the UI thread (see
    /// [`crate::native_dialog`], which is also where the reason it *must* is
    /// written down), so the editor never freezes while it's open; the result is
    /// drained each frame in `apply_frame_commands`.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn open_import_dialog(&mut self, dir: std::path::PathBuf) {
        if self.import_rx.is_some() {
            return; // one dialog at a time
        }
        self.import_rx =
            Some((crate::native_dialog::pick_files("Import assets into the project"), dir));
    }

    /// Delete files/folders (recursively) and drop any references to them —
    /// IDE tabs, the asset selection, the preview. One tree rebuild at the end.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn delete_assets(&mut self, paths: &[String]) {
        // A converted model and its source are one asset: deleting one alone
        // would leave the other to be converted straight back.
        let paths = &crate::model_convert::with_companions(paths);
        for path in paths {
            let p = Path::new(path);
            let res =
                if floptle_vfs::is_dir(p) { std::fs::remove_dir_all(p) } else { floptle_vfs::remove_file(p) };
            if let Err(e) = res {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("delete {path} failed: {e}"),
                    None,
                );
                continue;
            }
            self.ide.open.retain(|f| f.path != *path);
            self.ide.active = self.ide.active.filter(|&i| i < self.ide.open.len());
            if self.selected_asset.as_deref() == Some(path.as_str()) {
                self.selected_asset = None;
            }
            self.asset_selection.retain(|s| s != path);

            // Drop editor state that referenced the deleted file, so nothing re-imports
            // it, re-saves it (resurrecting the file on disk), or keeps animating against
            // a now-missing asset — the delete-while-animating hang/crash. Registry keys
            // and clip keys are project-relative, so relativize the (absolute) path.
            if let Ok(rel) = p.strip_prefix(&self.project_root)
                && let Some(rel) = rel.to_str()
            {
                self.mesh_registry.remove(rel); // model asset (a Matter::Mesh ref)
                // A `.anim.ron` clip — or a `.spriteanim.ron`, which lands in
                // the same registry and so has to leave it the same way.
                // Case-insensitively, matching the scan that put the key
                // there: stripping exactly would leave the extension on and
                // the deleted clip would stay in the registry forever.
                let clip_key = crate::anim::strip_ext(rel, floptle_scene::ANIM_CLIP_EXT)
                    .or_else(|| crate::anim::strip_ext(rel, floptle_scene::SPRITE_ANIM_EXT));
                if let Some(ck) = clip_key {
                    self.anim.clips.retain(|(k, _)| k != ck);
                    // …and it stops being a sprite key. Left behind, it refuses
                    // every future save to that key — forever, against a file
                    // that is no longer there.
                    self.anim.sprite_keys.remove(ck);
                    // Stop the Animating tab from re-saving (and resurrecting) this clip.
                    if self.anim_ui.clip_doc.as_ref().map(|(k, _)| k.as_str()) == Some(ck) {
                        self.anim_ui.clip_doc = None;
                        self.anim_ui.clip_dirty = false;
                        self.anim_ui.sel_anim = None;
                    }
                }
                // A deleted model: clear a bone/object selection or anim target riding it,
                // then rebind everything fresh (orphaned instances simply drop).
                let rides_deleted = |e| {
                    matches!(self.world.get::<Matter>(e), Some(Matter::Mesh { asset_path })
                        if crate::assets::asset_rel_path(asset_path, &self.project_root) == rel)
                };
                if self.bone_selection.map(|(m, _)| rides_deleted(m)).unwrap_or(false) {
                    self.bone_selection = None;
                    self.pivot_edit = false;
                }
                if self.anim_ui.target.map(rides_deleted).unwrap_or(false) {
                    self.anim_ui.target = None;
                    self.anim_ui.clip_doc = None;
                    self.anim_ui.clip_dirty = false;
                }
                self.anim.clear_instances();
            }
        }
        self.asset_tree = build_assets(&self.project_root);
    }

    /// Create the standard project subfolders + seed default materials (no-op if
    /// they already exist).
    pub(crate) fn seed_project_dirs(&self) {
        let examples = floptle_scene::load_project(&self.project_cfg_path()).example_scripts;
        self.seed_project_dirs_with(examples);
    }

    /// [`Self::seed_project_dirs`] with the example-scripts choice given rather
    /// than read from `project.ron` — for scaffolding, where it is not written yet.
    pub(crate) fn seed_project_dirs_with(&self, example_scripts: bool) {
        for d in ["scenes", "textures", "models", "materials", "audio", "scripts"] {
            let _ = floptle_vfs::create_dir_all(self.project_root.join(d));
        }
        let mat_dir = self.materials_dir();
        for (n, c) in [
            ("white", [1.0, 1.0, 1.0]),
            ("orange", [0.9, 0.45, 0.35]),
            ("blue", [0.4, 0.7, 0.95]),
            ("green", [0.5, 0.85, 0.45]),
            ("gray", [0.6, 0.6, 0.62]),
        ] {
            if !floptle_vfs::exists(mat_dir.join(format!("{n}.ron"))) {
                let _ =
                    floptle_scene::save_material(n, &MaterialDoc { color: c, ..Default::default() }, &mat_dir);
            }
        }
        seed_default_scripts(&self.scripts_dir(), example_scripts);
        // The action map those scripts are written against — every entry bound
        // on both keyboard and gamepad. Seeded here rather than in `new_project`
        // so the headless `--new` path (what the Hub uses) gets it too:
        // otherwise a Hub-created project ships the converted default scripts
        // with no map for them to resolve against.
        self.seed_input_map();
        seed_example_shaders(&self.project_root);
        seed_default_effects(&self.project_root);
        crate::ui_shader_lib::seed_ui_effects(&self.project_root);
        write_lua_support(&self.project_root);
    }

    /// Report anything wrong with a freshly-loaded scene's wiring.
    ///
    /// A stale positional parent link is always *valid* — the index exists, it
    /// is just not the node the author meant — so nothing could ever catch it
    /// from the file. What can be caught is reported here, loudly, because the
    /// symptom otherwise reaches you as a UI bug and sends you reading UI
    /// scripts that are correct.
    pub(crate) fn report_scene_wiring(&mut self, doc: &floptle_scene::SceneDoc) {
        for line in floptle_scene::validate_parents(&doc.nodes) {
            self.console.push(floptle_script::LogLevel::Error, format!("🔗 {line}"), None);
        }
        let named = crate::input_scan::string_literals(&self.scripts_dir());
        for line in floptle_scene::validate_ui_visibility(&doc.nodes, |n| named.contains(n)) {
            self.console.push(floptle_script::LogLevel::Warn, format!("👁 {line}"), None);
        }
    }

    /// Write `input.ron` if absent, and top up an existing one with any starter
    /// entry it has no name for. Never overwrites and never re-adds: a project
    /// that deleted or re-scoped a binding keeps that decision across every
    /// version bump, and anything that is added is printed.
    pub(crate) fn seed_input_map(&self) {
        let mut had_map = true;
        let mut map = match floptle_input::load_map(&self.project_root) {
            Ok(Some(m)) => m,
            Ok(None) => {
                had_map = false;
                floptle_input::InputMap::default()
            }
            // Don't touch a file we couldn't parse — the editor reports it and
            // keeps the previous map; clobbering it here would destroy work.
            Err(_) => return,
        };
        // A project with no map gets the whole starter set — that is the
        // feature. A project that has one has an opinion, and only gets entries
        // it has no name for at all. Action granularity, not binding: a
        // per-binding top-up cannot tell "never had this" from "deleted this on
        // purpose" or "kept it but scoped it to one player", and would re-add
        // unscoped bindings a two-player game removed — an unscoped binding
        // serves every local slot, so a re-seeded Space jumps both fighters.
        let added = if had_map {
            map.top_up_missing(&floptle_input::InputMap::starter())
        } else {
            map = floptle_input::InputMap::starter();
            vec!["the starter set".to_string()]
        };
        if added.is_empty() {
            return;
        }
        if let Err(e) = floptle_input::save_map(&map, &self.project_root) {
            floptle_say::say_err!("  could not seed input.ron: {e}");
            return;
        }
        // Never silent: this rewrites input.ron, comments and all.
        // stderr, with the other open-time notes: stdout is a `--json` verb's answer.
        floptle_say::say_err!("  input.ron: added {}", added.join(", "));
    }

    pub(crate) fn load_materials(&self) -> Vec<(String, floptle_scene::MaterialDoc)> {
        floptle_scene::load_materials(&self.materials_dir())
    }

    /// Load the project's active scene + the file it came from: the project's
    /// chosen entry scene (project.ron `entry_scene` — the same scene a build
    /// boots into, so what you open is what ships), else `scenes/first.ron`,
    /// else the first `.ron` in `scenes/`, else a tiny built-in default.
    /// The returned path's stem becomes `scene_name`, so edits save back to the same
    /// file even if the scene's internal name differs.
    pub(crate) fn load_active_scene(&self) -> (PathBuf, floptle_scene::SceneDoc) {
        let cfg = floptle_scene::load_project(&self.project_cfg_path());
        if let Some(entry) = cfg.entry_scene.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
            // Resolved the way `scene.load` resolves names, so a path and a bare
            // scene name both work: `scenes/menu.ron` and `menu` name the same
            // scene here and in a script, and the scene you playtest is the
            // one that ships.
            match crate::export::resolve_entry_scene(&self.project_root, entry) {
                Some(p) => match floptle_scene::load(&p) {
                    Ok(doc) => return (p, doc),
                    Err(e) => floptle_say::say_err!("  entry scene {entry} failed to load ({e}); falling back"),
                },
                None => floptle_say::say_err!("  entry scene {entry} doesn't exist; falling back"),
            }
        }
        let first = self.project_root.join("scenes/first.ron");
        if let Ok(doc) = floptle_scene::load(&first) {
            return (first, doc);
        }
        let scenes = self.project_root.join("scenes");
        let mut rons: Vec<PathBuf> = floptle_vfs::read_dir(&scenes)
            .into_iter()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "ron"))
            .collect();
        rons.sort();
        for p in &rons {
            if let Ok(doc) = floptle_scene::load(p) {
                return (p.clone(), doc);
            }
        }
        (first, default_scene())
    }

    /// Track the open scene file: its stem (the name edits save under) plus its
    /// project-root-relative path (what multiplayer sessions name scenes by on
    /// the wire — `scene_rel`).
    pub(crate) fn set_scene_file(&mut self, path: &Path) {
        self.scene_name = Self::scene_name_of(path);
        // A scene from the player's files is named `user://…`, first: in
        // development `user://` is inside the project (`save/user/`), and a
        // project-relative name would lose what makes it the player's.
        let user = self.user_dir();
        self.scene_rel = match path.strip_prefix(&user) {
            Ok(r) => format!("{}{}", floptle_script::paths::USER_PREFIX, r.to_string_lossy().replace('\\', "/")),
            Err(_) => path
                .strip_prefix(&self.project_root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| format!("scenes/{}.ron", self.scene_name)),
        };
        // A new scene's tree starts folded. Every path that replaces the world comes
        // through here, so this is the one place that has to say so — the alternative was
        // six call sites and a seventh added later that forgot.
        //
        // `collapsed` is opt-in, so an empty set means "everything open", and a scene of
        // any size opened as a fully-expanded wall of rows. Seeding happens in the
        // Hierarchy itself, where the parent⏵children map already exists.
        self.hier_fold_pending = true;
        self.collapsed.clear();
    }

    /// Say so when this project is already split by.
    ///
    /// The fix stops new saves going astray; it cannot know that the stray file
    /// is there, and the user has no reason to look. Left unsaid, they reopen
    /// the project, see the old values again, and conclude the fix did not work
    /// — while their real edits sit in a file nothing loads.
    ///
    /// Names files and stops. Merging is the user's call: two files, both
    /// plausibly wanted, and an editor quietly picking one is how this started.
    fn warn_about_shadowed_scenes(&mut self) {
        let split = scenes_shadowed_by_a_root_copy(&self.project_root);
        if split.is_empty() {
            return;
        }
        for rel in &split {
            let stem = rel.rsplit('/').next().unwrap_or(rel);
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "⚠ {rel} is shadowed by scenes/{stem} — a version of Floptle before v0.37.1 \
                     saved subfolder scenes to the project root, so scenes/{stem} probably holds \
                     edits you made and never saw. Compare the two; the root one is usually the \
                     newer. Nothing has been moved."
                ),
                None,
            );
        }
        self.toast = Some((
            format!("⚠  {} scene(s) have a stray copy at scenes/ — see the Console", split.len()),
            8.0,
        ));
    }

    /// `scene_rel`, or the `scenes/<name>.ron` convention if it was never set.
    pub(crate) fn scene_rel_or_default(&self) -> String {
        if self.scene_rel.is_empty() {
            format!("scenes/{}.ron", self.scene_name)
        } else {
            self.scene_rel.clone()
        }
    }

    /// The scene-file stem (the name edits save under).
    pub(crate) fn scene_name_of(path: &std::path::Path) -> String {
        path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "untitled".into())
    }

    /// This build's version, as packages declare compatibility against.
    ///
    /// Lives here rather than beside the extension host because a player build
    /// compiles that host out and still has to answer this: a package's
    /// `engine` range is checked in every build that loads packages at all.
    pub(crate) fn engine_version() -> floptle_package::Version {
        env!("CARGO_PKG_VERSION").parse().unwrap_or_default()
    }

    /// Point `pkg://` and script-name resolution at the packages that loaded.
    ///
    /// Two things outside the extension host depend on what a project's package
    /// list resolved to: where a `pkg://` reference points (linked packages are
    /// read where they are being written, not from `packages/<id>/`), and where
    /// a node's script name may resolve — a package ships `scripts/*.lua` and a
    /// node in the project refers to one by bare name.
    pub(crate) fn adopt_package_dirs(&mut self, loaded: &[floptle_package::Loaded]) {
        set_package_roots(loaded.iter().map(|l| (l.id().to_string(), l.root.clone())).collect());
        let script_dirs: Vec<PathBuf> = loaded
            .iter()
            .flat_map(|l| l.manifest.dirs_that_exist(&l.root, floptle_package::DirKind::Scripts))
            .collect();
        self.script_host.set_extra_script_dirs(script_dirs);
    }

    /// Load this project's packages.
    ///
    /// **A player build has to do this too, and for one release it did not.**
    /// The editor loads packages by running the extension host, which is
    /// `editor-ui` and compiled out of `floptle-player`; the call on project
    /// open was gated to match. But a package is not only editor Lua — it
    /// ships `scripts/` that nodes in the shipped scene are attached to, and
    /// those names resolve through `set_extra_script_dirs` or not at all. So
    /// every exported game that used a package came up with those nodes silent
    /// and nothing logged, because nothing had failed: the script was simply
    /// not found. (`pkg://` assets kept working the whole time, through the
    /// `packages/<id>/` fallback in `resolve_pkg_ref` — which is exactly why
    /// this reads as "scripts are broken" rather than "packages are missing".)
    ///
    /// A player build therefore resolves the same list the same way and adopts
    /// the same two things; it just has no Lua state to run the editor half in.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn load_packages(&mut self) {
        if self.game_packages_only {
            self.load_game_packages();
        } else {
            self.ext_reload();
        }
    }

    #[cfg(not(feature = "editor-ui"))]
    pub(crate) fn load_packages(&mut self) {
        self.load_game_packages();
    }

    /// The game's half of every package — the folders its scripts and assets
    /// resolve from — and none of the editor's.
    fn load_game_packages(&mut self) {
        if self.project_root.as_os_str().is_empty() {
            return;
        }
        let report = floptle_package::resolve(&self.project_root, &Self::engine_version());
        // Same words the editor's Console gets, for the same reason: a package
        // that was skipped is the explanation for whatever the player is about
        // to do without it.
        for p in &report.problems {
            let level = match p.severity {
                floptle_package::Severity::Error => floptle_script::LogLevel::Error,
                floptle_package::Severity::Warning => floptle_script::LogLevel::Warn,
            };
            self.console.push(level, format!("📦 {}", p.message), None);
        }
        self.adopt_package_dirs(&report.loaded);
    }

    /// Switch the editor to the project rooted at `root`, reloading everything,
    /// before returning. The steps are [`Editor::open_project_steps`]; the
    /// window's File ⏵ Open runs the same ones a frame at a time instead —
    /// see `opening`.
    pub(crate) fn open_project(&mut self, root: PathBuf) {
        self.begin_open_project(root);
        self.finish_opening();
    }

    /// Start opening the project at `root`. Each call to `step_opening` runs
    /// one more step; the window draws a progress window between them.
    pub(crate) fn begin_open_project(&mut self, root: PathBuf) {
        let steps = Self::open_project_steps(root.clone());
        self.opening = Some(crate::opening::Opening::new(&root, steps));
    }

    /// Opening another project, in order. One list for the staged open and
    /// the immediate one, so they cannot load different things.
    fn open_project_steps(root: PathBuf) -> Vec<crate::opening::Step> {
        use crate::opening::Step;
        vec![
            Step::new("Reading project settings", 1.0, move |ed, _| {
                ed.reset_anim_bindings();
                ed.project_root = root;
                reset_refused_refs();
                ed.seed_project_dirs();
                // The project's settings, and an older project brought up to this
                // engine, before anything in it is loaded: an upgrade rewrites scenes
                // and the project's own settings, and a scene already in memory would
                // save its old values back over the upgraded file.
                ed.project = ed.read_project_config();
                ed.upgrade_older_project();
            }),
            Step::new("Reading the scene", 2.0, |ed, op| {
                let (path, doc) = ed.load_active_scene();
                ed.set_scene_file(&path);
                ed.world = World::new();
                floptle_scene::spawn_into(&doc, &mut ed.world);
                ed.report_scene_wiring(&doc);
                op.doc = Some(doc);
            }),
            Step::new("Building terrain", 3.0, |ed, _| {
                ed.adopt_terrain();
                ed.adopt_tilesets();
            }),
            Step::new("Restoring paint and bakes", 2.0, |ed, _| {
                // Maps first: a blockout node's paint is keyed to its triangulation,
                // and the triangulation comes out of the map store — loading paint
                // before the geometry it belongs to would find nothing to attach to
                // and quietly drop it.
                ed.adopt_maps();
                ed.adopt_paint();
                ed.adopt_tex_paint();
                // **The bakes, exactly as opening a scene loads them.** Opening a
                // project restores its active scene, which makes this a scene load in
                // every way that matters — and it was the one scene load that skipped
                // these two. So the navmesh and the baked GI came back empty every time
                // the editor started or a project was switched to, and the only symptom
                // was a level with no bake in it: no navmesh overlay, no bounce light,
                // nothing said. Both files were sitting right there beside the scene.
                // The reasonable conclusion is that baking does not stick, and the
                // reasonable response is to bake again, every single session.
                ed.adopt_scene_bakes();
            }),
            Step::new("Reading project settings", 1.0, |ed, op| {
                ed.apply_script_vec3_mode();
                // The action map belongs to the project, so it reloads with it —
                // otherwise the new project's scripts would resolve against the old
                // project's actions.
                ed.load_input_map();
                // The UI style sheets and tokens, for the same reason. The windowed
                // frame polls for them, but `shot` and `run` never run that frame, so
                // a headless picture showed every menu unstyled and a broken sheet
                // said nothing. Cleared first: a sheet that fails to parse keeps the
                // last one that loaded, and that must not be the last project's.
                ed.ui_styles = Default::default();
                ed.ui_tokens = Default::default();
                ed.reload_ui_styles();
                if let Some(doc) = op.doc.as_ref() {
                    ed.migrate_legacy_post(doc);
                }
                ed.check_autosave(); // offer crash recovery if an autosave is newer
                ed.warn_about_shadowed_scenes();
            }),
            Step::new("Loading materials", 1.0, |ed, _| {
                ed.materials = ed.load_materials();
                // Materials that follow a project material wear its current look.
                ed.sync_linked_materials();
            }),
            Step::new("Loading packages", 2.0, |ed, _| {
                // Packages last: an extension's first line may read the project's
                // settings, its scenes or its assets, and all of those have to be
                // loaded before it does.
                ed.load_packages();
            }),
            Step::new("Scanning assets", 2.0, |ed, _| {
                // Re-scan the animation + particle registries against the new project
                // root. Without this they kept pointing at whatever was scanned at editor
                // startup (e.g. the workspace's `assets/`), so opening another project
                // found none of its controllers or effects: characters T-posed (the
                // controller key never resolved) and every spawnEffect / plume silently
                // no-op'd (the effect key never resolved). Project-scoped assets must
                // follow the project. (Meshes below + flsl materials each frame already
                // resolve against project_root; these two registries were the gap.)
                ed.anim.rescan(&ed.project_root);
                ed.vfx.rescan(&ed.project_root);
                ed.asset_tree = build_assets(&ed.project_root);
                ed.load_texture_settings();
                ed.texture_registry.clear();
                ed.texture_registry_setting.clear();
                ed.texture_stream.reset();
                // Shader pipelines/bindings live in the (kept) raster pass but their
                // TexIds and paths belong to the old project — recompile fresh.
                ed.clear_flsl_state();
                ed.selection.clear();
                ed.selected_asset = None;
                #[cfg(feature = "editor-ui")]
                {
                    ed.ide = IdeState::default();
                }
                ed.history = History::default();
                ed.playing = false;
                ed.paused = false;
                // A different project's models live behind the same path strings, so drop the
                // old GPU-mesh cache before re-importing (else import_model early-returns).
                ed.mesh_registry.clear();
                ed.model_files.clear();
                ed.paint_meshes.clear(); // stale CPU geometry would paint the wrong vertices
                ed.mesh_wire_cache.clear(); // keep the collider-wire cache in lockstep
            }),
            Step::new("Loading models", 6.0, |ed, op| {
                // Re-register any meshes the new scene references, one step each.
                let models = ed
                    .scene_mesh_paths()
                    .into_iter()
                    .map(|p| {
                        let name = model_display_name(&p);
                        (name, Step::new("Loading models", 0.0, move |ed: &mut Editor, _| ed.scene_model(&p)))
                    })
                    .collect();
                op.run_next_as(6.0, models);
            }),
            Step::new("Opening the scene", 0.25, |ed, op| {
                op.doc = None;
                // stderr, not stdout. This is progress chatter, and stdout belongs to
                // whatever the caller asked for — a command-line verb's `--json`
                // document is on it, and one stray line of prose makes that document
                // unparseable. Nothing reads this line; the Hub parses `--list-templates`
                // and nothing else.
                floptle_say::say_err!("  opened project {}", ed.project_root.display());
            }),
        ]
    }

    /// Every imported model the loaded scene draws, by asset path.
    pub(crate) fn scene_mesh_paths(&self) -> Vec<String> {
        self.world
            .query::<Matter>()
            .filter_map(|(_, m)| match m {
                Matter::Mesh { asset_path } => Some(asset_path.clone()),
                _ => None,
            })
            .collect()
    }

    /// Create a fresh project at `root` (folders + a starter scene + example
    /// scripts), then open it.
    pub(crate) fn new_project(&mut self, root: PathBuf) {
        let _ = floptle_vfs::create_dir_all(root.join("scenes"));
        let _ = floptle_vfs::create_dir_all(root.join("scripts"));
        // A starter scene if none exists yet.
        let first = root.join("scenes/first.ron");
        let fresh = !floptle_vfs::exists(&first);
        if fresh {
            let _ = floptle_scene::save(&default_scene(), &first);
        }
        // Ship the default Lua scripts so the IDE/docs have something to show.
        // (`input.ron`, the action map they're written against, is seeded by
        // `seed_project_dirs` — shared with the headless `--new` path.)
        seed_default_scripts(&root.join("scripts"), true);
        seed_example_shaders(&root);
        crate::ui_shader_lib::seed_ui_effects(&root);
        self.open_project(root);
        if fresh {
            // The polished blank slate: full-resolution rendering (retro is one
            // click away in the toolbar, but a new project shouldn't start
            // pixelated), and a sculpt-ready grassy ground slab under the
            // starter physics shapes. Terrain lives in sidecar field files, so
            // it can't ship inside the scene template — generate + save it here.
            self.project.retro = false;
            // A project being created now starts at the fast vec3 — see
            // `ProjectConfigDoc::for_new_project`, which the headless
            // `floptle new` path uses wholesale. Here the config has already
            // been loaded (as a default, there being no file), so this takes
            // the one field rather than replacing everything.
            let new = floptle_scene::ProjectConfigDoc::for_new_project();
            self.project.script_vec3 = new.script_vec3;
            self.project.tick_budget_ms = new.tick_budget_ms;
            self.project.script_clock = new.script_clock;
            self.apply_script_vec3_mode();
            // Stamped with the engine that made it, so the upgrade pass knows
            // it needs nothing yet, and its generated stubs stay out of git.
            self.project.engine_version = Some(crate::distribution_version());
            let _ = floptle_scene::save_project(&self.project, &self.project_cfg_path());
            let _ = crate::upgrade::ignore_generated_library(&self.project_root, None);
            #[cfg(feature = "editor-ui")]
            self.create_terrain(&crate::terrain_ui::NewTerrainCfg {
                size_xz: 48.0,
                thickness: 12.0,
                color: [0.35, 0.6, 0.28],
                texture: String::new(),
            });
            if let Some(e) = self.active_terrain
                && let Some(t) = self.world.get_mut::<floptle_core::Transform>(e)
            {
                t.translation = floptle_core::math::DVec3::ZERO;
            }
            self.selection.clear();
            self.history = History::default(); // a template isn't an undoable edit
            self.save_scene();
            self.scene_dirty = false;
        }
    }

    /// Close the current project: empty world, no selection, clean history.
    pub(crate) fn close_project(&mut self) {
        // Before anything else is torn down: an extension's `onUnload` may want
        // to save what it was holding, and its stores are written here.
        #[cfg(feature = "editor-ui")]
        {
            self.ext.save_prefs();
            self.ext.teardown();
            self.ext_painted.clear();
        }
        self.reset_anim_bindings();
        self.world = World::new();
        floptle_scene::spawn_into(&empty_scene(), &mut self.world);
        self.scene_name = "untitled".into();
        self.scene_rel = String::new();
        self.terrains.clear();
        self.active_terrain = None;
        self.terrain_slots.clear();
        self.occluder_overflow_said = false;
        self.atlas_oom_said = false;
        self.selection.clear();
        self.selected_asset = None;
        #[cfg(feature = "editor-ui")]
        {
            self.ide = IdeState::default();
        }
        self.history = History::default();
        self.playing = false;
        self.paused = false;
        self.mesh_registry.clear();
        self.model_files.clear();
        self.paint_meshes.clear(); // stale CPU geometry would paint the wrong vertices
        self.mesh_wire_cache.clear(); // keep the collider-wire cache in lockstep
    }

    /// Save the open scene (+ its terrain fields/palette). Success clears the
    /// dirty flag and the crash-recovery autosave; failure keeps both and lands
    /// in the Console loudly — a failed save must never look like a saved one
    /// (the old path printed to stderr and callers cleared `scene_dirty`
    /// unconditionally, which could silently lose work).
    /// Write a scene the way every editor save does: with any path to a file
    /// inside the project stored project-relative, whatever route put the full
    /// path there. Returns how many were. A full path loads on the machine that
    /// saved it and nowhere else, and nothing else says so until a build is
    /// missing its buildings.
    pub(crate) fn write_scene_doc(
        &self,
        doc: &floptle_scene::SceneDoc,
        path: &Path,
    ) -> Result<usize, floptle_scene::SceneError> {
        let text = floptle_scene::to_ron(doc)?;
        let (text, fixed) = crate::abs_paths::relativize(&text, &self.project_root);
        floptle_vfs::write(path, text).map_err(floptle_scene::SceneError::Io)?;
        Ok(fixed)
    }

    pub(crate) fn save_scene(&mut self) -> bool {
        // never save during Play: the world holds simulation state (moved
        // bodies, script spawns), and a mid-play `scene.load(...)` may have
        // swapped in another scene entirely — writing that over the edited
        // scene's file (and its terrain) is exactly how work gets lost.
        if self.playing {
            self.console.push(
                floptle_script::LogLevel::Warn,
                "💾 not saved — can't save the scene during Play (Stop first; Play changes aren't kept)".into(),
                None,
            );
            return false;
        }
        // Editing a prefab on its own: the world is the prefab,
        // so a save writes it back over that file and stops. None of what
        // follows applies — a prefab has no terrain fields, no map geometry and
        // no paint sidecars, and writing them out under its name is exactly the
        // mess this branch exists to avoid.
        if self.editing_prefab.is_some() {
            let ok = self.save_prefab_in_place();
            if ok {
                self.scene_dirty = false;
                self.save_flash = Editor::SAVE_FLASH_SECS; // the status chip confirms it
                let _ = floptle_vfs::remove_file(self.autosave_path()); // saved for real
            }
            return ok;
        }
        let path = self.scene_path();
        // The scene's own directory, not `scenes/` — a scene under
        // `scenes/cutscenes/` needs that folder to exist, and hardcoding the
        // parent was half of why a subfolder scene could never be written back.
        if let Some(dir) = path.parent() {
            let _ = floptle_vfs::create_dir_all(dir);
        }
        let doc = floptle_scene::to_doc(self.scene_name.clone(), &self.world);
        // Aggregated over everything this save writes — the scene doc, terrain
        // fields, paint, map geometry, the palette. The always-visible status
        // chip rests on this flag, so it must never read "saved" while a
        // sidecar full of sculpting is still only in memory.
        let mut ok = match self.write_scene_doc(&doc, &path) {
            Ok(fixed) => {
                self.console.push(
                    floptle_script::LogLevel::Debug,
                    format!("💾 saved {}", path.display()),
                    None,
                );
                if fixed > 0 {
                    self.console.push(
                        floptle_script::LogLevel::Warn,
                        format!(
                            "💾 {fixed} path(s) in this scene pointed at a file inside the project by \
                             its full path on this machine; they were saved project-relative, so \
                             the scene works on any machine and in an export"
                        ),
                        None,
                    );
                }
                true
            }
            Err(e) => {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("💾 SAVE FAILED — {} — {e} (your changes are still unsaved!)", path.display()),
                    None,
                );
                false
            }
        };
        // Terrain fields are large, so each lives beside the scene (one file per
        // terrain id), not inline in the scene doc.
        let dir = self.project_root.join("terrain");
        let _ = floptle_vfs::create_dir_all(&dir);
        let terrain_writes: Vec<(u32, Vec<u8>)> = self
            .terrains
            .iter()
            .filter_map(|(&e, t)| match self.world.get::<Matter>(e) {
                Some(Matter::Terrain { id, .. }) => Some((*id, t.field.to_bytes())),
                _ => None,
            })
            .collect();
        let mut saved_ids: Vec<u32> = Vec::new();
        for (id, bytes) in terrain_writes {
            if let Err(e) = floptle_vfs::write(self.terrain_field_path_id(id), bytes) {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("💾 save terrain {id} failed: {e}"),
                    None,
                );
                ok = false;
            } else {
                saved_ids.push(id);
            }
        }
        // G1 residency: a written field is no longer disk-dirty (an eviction can
        // drop it without re-saving). Flags for failed writes stay set — eviction
        // must never discard unsaved edits.
        let world = &self.world;
        self.terrain_disk_dirty.retain(|e| {
            !matches!(world.get::<Matter>(*e),
                Some(Matter::Terrain { id, .. }) if saved_ids.contains(id))
        });
        // Stamp each saved celestial field's residency sidecar: impostor color +
        // the genspec hash it was written under. The hash is what lets streaming
        // trust this exact file for this exact body — without it, a regenerated
        // system's stale same-id file would refuse to load (or worse, an unstamped
        // one would load the wrong planet).
        let stamps: Vec<(u32, [f32; 3], Option<u64>)> = self
            .terrains
            .iter()
            .filter_map(|(&e, t)| {
                let id = match self.world.get::<Matter>(e) {
                    Some(Matter::Terrain { id, .. }) if saved_ids.contains(id) => *id,
                    _ => return None,
                };
                let cb = self.world.get::<floptle_core::CelestialBody>(e)?;
                let color = self
                    .terrain_render
                    .get(&e)
                    .and_then(|r| r.impostor_color)
                    .unwrap_or_else(|| {
                        crate::terrain_edit::impostor_surface_color(
                            &t.field,
                            cb.body_radius as f32,
                            &self.terrain_slot_means,
                        )
                    });
                Some((id, color, self.terrain_spec_hash_of(e)))
            })
            .collect();
        for (id, color, hash) in stamps {
            self.write_terrain_meta(id, color, hash);
        }
        // Vertex paint: per-vertex arrays live beside the scene for the same reason
        // terrain fields do — they have no business in a .ron.
        ok &= self.save_paint();
        ok &= self.save_tex_paint();
        ok &= self.save_maps();
        // The texture palette (which image fills each painted slot) is editor state,
        // not in the field — persist it so painted textures survive a reload. Glowing
        // slots keep their `|glow` marker (see adopt_terrain's load). Cold terrains
        // count: their fields still splat this palette when they stream back in.
        if !self.terrains.is_empty() || !self.terrain_cold.is_empty() {
            let palette: Vec<String> = self
                .terrain_textures
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    // `path` then its `PaletteFlags`, only the non-default ones.
                    let mut line = if p.is_empty() {
                        String::new()
                    } else {
                        floptle_scene::portable::rel_path(p, &self.project_root)
                    };
                    let flags = crate::terrain_edit::PaletteFlags {
                        glow: self.terrain_glow_mask & (1 << i.min(31)) != 0,
                        scale: self.terrain_tex_scale.get(i).copied().unwrap_or(1.0),
                        blend: self.terrain_tex_blend.get(i).copied().unwrap_or(0.0),
                        rough: self.terrain_tex_rough.get(i).copied().unwrap_or(0.5),
                        tile: self.terrain_tex_tile.get(i).copied().unwrap_or([0.0; 3]),
                        border: self.terrain_tex_border.get(i).copied().unwrap_or_default(),
                    };
                    line.push_str(&flags.suffix());
                    if let Some(maps) = self.terrain_tex_maps.get(i) {
                        line.push_str(&maps.suffix());
                    }
                    line
                })
                .collect();
            if let Err(e) = floptle_vfs::write(self.terrain_palette_path(), palette.join("\n")) {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("💾 save terrain palette failed: {e}"),
                    None,
                );
                ok = false;
            }
            if let Err(e) =
                crate::terrain_edit::write_palette_doc(&self.terrain_palette_path(), &palette, &self.terrain_tex_materials)
            {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("💾 save terrain palette materials failed: {e}"),
                    None,
                );
                ok = false;
            }
        }
        if ok {
            self.scene_dirty = false;
            // Visible confirmation, not just Console: the menu-bar status chip
            // glows "✓ saved" for a moment, wherever you're docked.
            self.save_flash = Editor::SAVE_FLASH_SECS;
            let _ = floptle_vfs::remove_file(self.autosave_path()); // saved for real
        } else {
            // any failed write — the scene doc or a sidecar full of sculpting —
            // must be as visible as a success, and the chip stays "unsaved".
            self.toast = Some((
                "⚠  save FAILED — your changes are still unsaved, see the Console".into(),
                6.0,
            ));
        }
        ok
    }

    /// How long the save-status chip glows after a successful save.
    pub(crate) const SAVE_FLASH_SECS: f32 = 2.5;

    /// Where this scene's crash-recovery autosave lives (`.floptle` is the
    /// project's editor-cache dir, never exported).
    pub(crate) fn autosave_path(&self) -> PathBuf {
        let dir = self.project_root.join(".floptle/autosave");
        match &self.editing_prefab {
            // A prefab's autosave gets its own name. Sharing the
            // scene's would mean a project that later grows a scene of the same
            // name is offered a recovery holding a prefab's nodes — a trap worth
            // one suffix to close.
            Some(_) => dir.join(format!("{}.prefab-autosave.ron", self.scene_name)),
            None => dir.join(format!("{}.ron", self.scene_name)),
        }
    }

    /// The file the editor is currently editing — the open prefab, or the
    /// scene. What an autosave is judged newer or older *than*.
    pub(crate) fn edited_file_path(&self) -> PathBuf {
        self.editing_prefab.clone().unwrap_or_else(|| self.scene_path())
    }

    /// Periodic crash safety: while the scene is dirty in edit mode, snapshot
    /// it to the autosave file every [`Self::AUTOSAVE_SECS`]. Real saves delete
    /// it; a crash leaves it behind, and the next open offers to restore.
    pub(crate) fn autosave_tick(&mut self) {
        const AUTOSAVE_SECS: u64 = 45;
        #[cfg(feature = "editor-ui")]
        let recording = self.anim_ui.record;
        #[cfg(not(feature = "editor-ui"))]
        let recording = false;
        if !self.scene_dirty || self.playing || self.player_mode || recording {
            return;
        }
        let due = self
            .last_autosave
            .is_none_or(|t| t.elapsed().as_secs() >= AUTOSAVE_SECS);
        if !due {
            return;
        }
        self.last_autosave = Some(floptle_core::time::Instant::now());
        let path = self.autosave_path();
        let _ = floptle_vfs::create_dir_all(path.parent().unwrap_or(&self.project_root));
        let doc = floptle_scene::to_doc(self.scene_name.clone(), &self.world);
        if let Err(e) = self.write_scene_doc(&doc, &path) {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!("autosave failed: {e}"),
                None,
            );
        }
    }

    /// After a scene loads: if a newer autosave exists (a crash or lost session
    /// left unsaved work behind), arm the recovery prompt.
    pub(crate) fn check_autosave(&mut self) {
        self.autosave_prompt = None;
        let auto = self.autosave_path();
        let Some(auto_m) = floptle_vfs::modified(&auto) else { return };
        let scene_m = floptle_vfs::modified(self.edited_file_path());
        if scene_m.is_none_or(|s| auto_m > s) {
            self.autosave_prompt = Some(auto);
        }
    }

    /// Restore the armed autosave over the live world (the file stays until a
    /// real save — restoring must never destroy the only copy of the work).
    pub(crate) fn restore_autosave(&mut self) {
        let Some(path) = self.autosave_prompt.take() else { return };
        let doc = match floptle_scene::load(&path) {
            Ok(d) => d,
            Err(e) => {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("autosave restore failed: {e}"),
                    None,
                );
                return;
            }
        };
        self.reset_anim_bindings();
        self.world = World::new();
        floptle_scene::spawn_into(&doc, &mut self.world);
        self.adopt_terrain();
        self.adopt_tilesets();
        // Maps first: a blockout node's paint is keyed to its triangulation,
        // and the triangulation comes out of the map store — loading paint
        // before the geometry it belongs to would find nothing to attach to
        // and quietly drop it.
        self.adopt_maps();
        self.adopt_paint();
        self.adopt_tex_paint();
        self.register_scene_meshes();
        self.selection.clear();
        self.history = History::default();
        self.scene_dirty = true; // recovered work is UNSAVED until a real save
        self.console.push(
            floptle_script::LogLevel::Debug,
            "recovered the autosaved scene — Ctrl+S to keep it".into(),
            None,
        );
    }

    /// Where the scene's terrain texture palette (slot→image paths) is stored.
    pub(crate) fn terrain_palette_path(&self) -> PathBuf {
        self.sidecar_root().join("terrain").join(format!("{}.palette", self.scene_name))
    }

    /// Is there work that would be lost by closing right now?
    ///
    /// one definition, so the window's close button, Ctrl+Q and the confirm
    /// dialog cannot disagree about what counts. Tilesets are in here because
    /// they are edited from a dock tab like everything else and their file is
    /// not the scene's, so a level's collision shapes count as unsaved work
    /// too.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn unsaved_work(&self) -> bool {
        self.scene_dirty || self.image.dirty || !self.tiles.dirty.is_empty()
    }

    /// Ctrl+S: save everything — the project config, the open scene, and every
    /// dirty script open in the IDE (so "the script you're editing" is saved too).
    #[cfg(feature = "editor-ui")]
    pub(crate) fn save_all(&mut self) {
        // While recording, the world carries previewed clip values — saving would
        // bake them into the scene file. End the recording (restoring the real
        // scene) first; the clip itself saves through its own dirty flag.
        self.stop_recording();
        // Any pending graph-canvas edit lands on disk with everything else.
        self.shader_graph.flush(&self.project_root, &mut self.ide, true, false);
        // …and so does an edited image document (Ctrl+S over the 🖼 tab means
        // the same thing it means everywhere else). A document that was never
        // given a name asks for one instead of inventing a file.
        if self.image.dirty && self.image.doc.is_some() {
            self.save_image_doc();
        }
        self.save_scene(); // clears scene_dirty ONLY on success + logs either way
        // Tilesets. **Ctrl+S did not write these**, and that is the whole of the
        // "my tile collision shapes are gone every time I reopen the project"
        // report: a tileset's solid flags, its collision polygons, its autotile
        // groups and its tags all live in `tilesets/*.tileset.ron`, and the only
        // thing that ever wrote that file was a small `Save` button inside the
        // ◫ Tiles tab. Everything else about the level — the squares you painted,
        // the layer nodes — is scene state and saved fine, so the level came back
        // looking correct and collided with nothing.
        //
        // Save-everything has to mean everything. `save_tilesets` is already a
        // no-op when nothing is dirty and already refuses to write over a file it
        // could not parse, so this is safe to call unconditionally.
        self.save_tilesets();
        if let Err(e) = floptle_scene::save_project(&self.project, &self.project_cfg_path()) {
            self.console.push(
                floptle_script::LogLevel::Error,
                format!("💾 save project.ron failed: {e}"),
                None,
            );
        }
        let mut saved_scripts = 0;
        for f in &mut self.ide.open {
            if f.dirty && floptle_vfs::write(&f.path, &f.text).is_ok() {
                f.dirty = false;
                saved_scripts += 1;
            }
        }
        if saved_scripts > 0 {
            self.console.push(
                floptle_script::LogLevel::Debug,
                format!("💾 saved {saved_scripts} script(s)"),
                None,
            );
        }
    }
}

/// Open `path` in the OS file manager (xdg-open / open / explorer).
/// Every scene file in the project, as `scenes/...ron` project-root-relative
/// paths (recursive, sorted) — the entry-scene picker's option list. A free
/// function over the root so callers holding other `Editor` field borrows can
/// still use it.
pub(crate) fn scene_files_in(project_root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for e in floptle_vfs::read_dir(dir).into_iter().flatten() {
            let p = e.path();
            if e.is_dir() {
                walk(&p, root, out);
            } else if p.extension().is_some_and(|x| x == "ron")
                && !p.to_string_lossy().ends_with(floptle_scene::PREFAB_EXT)
                && let Ok(rel) = p.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(&project_root.join("scenes"), project_root, &mut out);
    out.sort();
    out
}

// A tab has no file manager to hand a path to, and no local path to hand it.
// The function stays, so callers do not need their own gate; it is the one place
// that knows there is nothing to open.
#[cfg(target_arch = "wasm32")]
pub(crate) fn open_in_file_manager(path: &Path) {
    log::warn!("no file manager in a browser build; asked to reveal {}", path.display());
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_in_file_manager(path: &Path) {
    #[cfg(target_os = "linux")]
    let cmd = "xdg-open";
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(target_os = "windows")]
    let cmd = "explorer";
    let _ = std::process::Command::new(cmd)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Seed the built-in example shaders into `<project>/shaders/examples/` —
/// teaching material for the ◈ Shaders graph (each is a worked example of one
/// corner of the system). A project without the folder gets the full set; an
/// existing folder only gains examples it doesn't have yet (so new built-ins
/// arrive with engine updates, edits to seeded files are never overwritten,
/// and deleting the whole folder is the opt-out that sticks).
/// Effects the shipped scripts fire by name. Written only if absent, so an
/// edited copy is never overwritten — and a script that names a missing effect
/// is a silent no-op, so this is the difference between the RTS starter kit
/// showing a puff where you clicked and showing nothing.
pub(crate) fn seed_default_effects(project_root: &Path) {
    const DEFAULT_EFFECTS: &[(&str, &str)] = &[(
        "MoveMarker.vfx.ron",
        include_str!("../builtin/vfx/MoveMarker.vfx.ron"),
    )];
    let dir = project_root.join("vfx");
    if floptle_vfs::create_dir_all(&dir).is_err() {
        return;
    }
    for (name, body) in DEFAULT_EFFECTS {
        let p = dir.join(name);
        if !floptle_vfs::exists(&p) {
            let _ = floptle_vfs::write(&p, body);
        }
    }
}

pub(crate) fn seed_example_shaders(project_root: &Path) {
    let dir = project_root.join("shaders").join("examples");
    // The stamp remembers that this project was seeded once — so a missing
    // folder afterwards means the user deleted it, and it stays deleted.
    let stamp = project_root.join(".floptle").join("examples_seeded");
    if !floptle_vfs::exists(&dir) {
        if floptle_vfs::exists(&stamp) {
            return; // deleted on purpose
        }
        if floptle_vfs::create_dir_all(&dir).is_err() {
            return;
        }
    }
    for (name, src) in floptle_shader::examples::EXAMPLES {
        let path = dir.join(name);
        if !floptle_vfs::exists(&path) {
            let _ = floptle_vfs::write(path, src);
        }
    }
    let _ = floptle_vfs::create_dir_all(project_root.join(".floptle"));
    let _ = floptle_vfs::write(&stamp, "");
}

/// See [`Editor::resolve_asset_path`]; free so it is unit-testable without an
/// Editor.
///
/// Resolution order: absolute as-is; joined onto the project root (the
/// canonical, portable form: `textures/…`); as-written relative to the CWD
/// (the repo-root workflow, where refs spell `assets/…`); then the legacy-prefix
/// rescue, where a ref whose first component is the project folder's name
/// (`assets/textures/x.png` inside a project rooted at `…/assets`) gets that
/// component stripped and re-joined. The rescue is what keeps such refs
/// working when the editor is launched from anywhere but the project's
/// parent directory, as the Hub launches it. Missing files fall back to the
/// canonical join.
///
/// An absolute ref that names nothing gets the stranded-root rescue: the path
/// is walked from its tail (`…/Forgery/models/door.glb` → `models/door.glb`)
/// and the longest tail that exists under the project root wins. That is a
/// ref written where the project used to live (another folder, another
/// machine, the disk a browser build was exported from) whose file came along
/// in the project; without it a moved project's doors and NPCs do not draw,
/// and nothing says why. Windows spellings (`C:\…`) walk the same way, since
/// on any other platform they are not even absolute. Only the miss path pays
/// for it.
///
/// Whatever the chain answers must land inside the project or a linked
/// package's folder. A reference that resolves anywhere else, an absolute
/// path or a `../..` that happens to exist, is missing: it resolves to a path
/// that is not there, and the Console says so once per distinct reference.
/// Scenes and scripts are data that may have been written by somebody else,
/// and "load this texture from `/etc`" is not a texture.
pub(crate) fn resolve_asset_path(project_root: &Path, path: &str) -> PathBuf {
    let resolved = resolve_asset_path_anywhere(project_root, path);
    if is_inside_project(project_root, &resolved) {
        return resolved;
    }
    REFUSED_REFS.with(|r| {
        if r.borrow_mut().insert(path.to_string()) {
            PENDING_REFUSALS.with(|p| {
                p.borrow_mut().push(format!(
                    "{path:?} resolves outside the project and was not loaded — an asset \
                     reference is relative to the project folder and stays inside it"
                ));
            });
        }
    });
    outside_sentinel(project_root, path)
}

/// Inside the project's own tree, or inside a linked package's.
///
/// Lexical first, then with links resolved on both sides: a project opened
/// through a symlink has a CWD that `getcwd` spells as the real folder, so
/// every CWD-relative ref comes back under a root the lexical test does not
/// recognise. Only the miss path pays for the second look.
fn is_inside_project(project_root: &Path, p: &Path) -> bool {
    let within = |root: &Path| {
        floptle_vfs::is_within(root, p)
            || matches!(
                (crate::assets::canonical(root), crate::assets::canonical(p)),
                (Some(r), Some(c)) if c.starts_with(&r)
            )
    };
    within(project_root) || PACKAGE_ROOTS.with(|m| m.borrow().values().any(|root| within(root)))
}

/// A path under the project that cannot exist, so every loader downstream
/// reports "missing" the way it does for a typo. Built without `join`ing the
/// refused text itself — `Path::join` discards its base for an absolute
/// argument, which is the very shape being refused.
fn outside_sentinel(project_root: &Path, path: &str) -> PathBuf {
    let flat: String = path.chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
    project_root.join("__outside_project__").join(flat)
}

/// The Console lines the containment rule produced since the last call —
/// drained by the editor once a frame, and by the headless drivers with the
/// rest of the Console.
pub(crate) fn take_refused_refs() -> Vec<String> {
    PENDING_REFUSALS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// Forget which references have been reported, so a re-opened project says
/// them again. Called from `open_project`.
pub(crate) fn reset_refused_refs() {
    REFUSED_REFS.with(|r| r.borrow_mut().clear());
    let _ = take_refused_refs();
}

/// The resolution chain itself, with no containment — see
/// [`resolve_asset_path`], which is the only caller.
fn resolve_asset_path_anywhere(project_root: &Path, path: &str) -> PathBuf {
    // `pkg://<id>/<rest>` — a package's own file, addressed by the package's
    // Identity rather than by where its folder happens to be. That is the whole
    // point of the scheme: the same reference works whether the package was
    // copied into the project, linked to a working copy on another disk, or
    // renamed on the way in.
    if let Some(p) = resolve_pkg_ref(project_root, path) {
        return p;
    }
    let p = PathBuf::from(path);
    if looks_absolute(path) {
        if floptle_vfs::exists(&p) {
            return p;
        }
        return rescue_stranded_root(project_root, path).unwrap_or(p);
    }
    // The project before the CWD. A process started in some other project
    // (the real game a scratch copy links its folders from, a sibling with
    // the same layout) holds the same relative path there too, and taking
    // that one loads another project's file, or refuses it as outside.
    let joined = project_root.join(&p);
    if floptle_vfs::exists(&joined) {
        return joined;
    }
    if floptle_vfs::exists(&p) {
        return p;
    }
    if let (Some(first), Some(root_name)) = (p.components().next(), project_root.file_name())
        && first.as_os_str() == root_name
    {
        let stripped: PathBuf = p.components().skip(1).collect();
        let rescued = project_root.join(stripped);
        if floptle_vfs::exists(&rescued) {
            return rescued;
        }
    }
    joined
}

/// An absolute path on some platform: a leading separator, or a drive letter.
/// `Path::is_absolute` answers for the platform running, and a project exported
/// on Windows carries `C:\…` refs into a Linux server and a browser alike.
pub(crate) fn looks_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    b.first().is_some_and(|c| matches!(c, b'/' | b'\\'))
        || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\'))
}

/// The longest tail of an absolute `path` that exists under `project_root`,
/// joined onto it — or `None` when no tail does. See [`resolve_asset_path`].
///
/// Longest first, so `…/old/Forgery/models/items/key.glb` prefers
/// `models/items/key.glb` over a stray `items/key.glb` or `key.glb` at the root.
/// Segments split on both separators so a Windows ref walks on Linux.
pub(crate) fn rescue_stranded_root(project_root: &Path, path: &str) -> Option<PathBuf> {
    let segs: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    // From 1: the whole path is what already missed.
    for start in 1..segs.len() {
        let mut candidate = project_root.to_path_buf();
        candidate.extend(&segs[start..]);
        if floptle_vfs::exists(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolve a `pkg://<id>/<rest>` reference, or `None` if it is not one.
///
/// Two answers, in order. A **linked** package is read where it is being
/// written, so the editor keeps a small id → folder table filled in when
/// packages load ([`set_package_roots`]). Everything else lives at the one
/// place installed packages live, `<project>/packages/<id>/` — which is also
/// where an exported build's copy lands, so a `pkg://` reference in a scene
/// resolves in the player with no table at all.
pub(crate) fn resolve_pkg_ref(project_root: &Path, path: &str) -> Option<PathBuf> {
    let rest = path.strip_prefix(floptle_package::PKG_SCHEME)?;
    let (id, rel) = rest.split_once('/')?;
    if rel.is_empty() || id.is_empty() {
        return None;
    }
    // A `..` here would let one package address another's files, or the
    // project's. The manifest validator refuses them in folder lists for the
    // same reason.
    if Path::new(rel).components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    let linked = PACKAGE_ROOTS.with(|m| m.borrow().get(id).cloned());
    Some(match linked {
        Some(root) => root.join(rel),
        None => project_root.join(floptle_package::PACKAGES_DIR).join(id).join(rel),
    })
}

thread_local! {
    /// Every reference the containment rule has refused this session, so the
    /// Console line is said once per distinct reference rather than once per
    /// frame per node that carries it.
    static REFUSED_REFS: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
    /// The lines not yet handed to the Console.
    static PENDING_REFUSALS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Where each loaded package's folder is, by id.
    ///
    /// Global rather than threaded through `resolve_asset_path` because that
    /// function is called from around fifty places that have a project root and
    /// nothing else, and this is written exactly once per package load and only
    /// ever read. It exists for linked packages; every other kind resolves from
    /// the project root alone.
    static PACKAGE_ROOTS: std::cell::RefCell<std::collections::HashMap<String, PathBuf>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Tell `pkg://` where the loaded packages are. Called when they load.
pub(crate) fn set_package_roots(roots: Vec<(String, PathBuf)>) {
    PACKAGE_ROOTS.with(|m| {
        let mut m = m.borrow_mut();
        m.clear();
        m.extend(roots);
    });
}

/// An empty scene (just lighting) — used when a project is closed.
/// A default camera node (active) looking at the origin from up + back, so every new
/// scene starts with a viewpoint that play mode can render from.
fn default_camera_node() -> floptle_scene::NodeDoc {
    let pos = Vec3::new(0.0, 3.0, 9.0);
    let fwd = (Vec3::ZERO - pos).normalize();
    let right = fwd.cross(Vec3::Y).normalize();
    let up = right.cross(fwd);
    let rot = Quat::from_mat3(&Mat3::from_cols(right, up, -fwd));
    floptle_scene::NodeDoc {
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
        name: "Camera".into(),
        transform: floptle_scene::TransformDoc {
            translation: [pos.x as f64, pos.y as f64, pos.z as f64],
            rotation: rot.to_array(),
            scale: [1.0, 1.0, 1.0],
        },
        matter: floptle_scene::MatterDoc::Camera {
            fov_y: 60f32.to_radians(),
            active: true,
            target: String::new(),
            cull_mask: u32::MAX,
            target_w: floptle_core::Matter::TARGET_W,
            target_h: floptle_core::Matter::TARGET_H,
            target_hz: 0.0,
            ortho: false,
            ortho_height: floptle_core::Matter::ORTHO_HEIGHT,
            stack: Vec::new(),
            draws: Default::default(),
            clear: None,
            post_after: false,
            near: floptle_core::Matter::CAMERA_NEAR,
            far: floptle_core::Matter::CAMERA_FAR,
        },
        // The default camera flies on play (hold right-mouse to look, wasd to move).
        scripts: vec![floptle_scene::ScriptDoc {
            kind: "freelook".into(),
            enabled: true,
            params: Vec::new(),
            refs: Vec::new(),
            strs: Vec::new(),
            pinned_bools: None,
        }],
        material: None,
        object_materials: Default::default(),
        tint: None,
        tint_rim: None,
        tint_ambient: None,
        rigidbody: None,
        celestial: None,
        mesh_collider: false,
        disabled: false,
        paint: None,
        tex_paint: None,
        collidable: false,
        trigger: false,
        nav_exclude: false,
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
    }
}

fn empty_scene() -> floptle_scene::SceneDoc {
    floptle_scene::SceneDoc {
        name: "untitled".into(),
        lighting: floptle_scene::LightDoc::default(),
        nodes: vec![default_camera_node()],
    }
}

/// A tiny built-in scene used if `assets/scenes/first.ron` is missing.
pub(crate) fn default_scene() -> floptle_scene::SceneDoc {
    // A polished blank slate (RON so serde defaults fill the long NodeDoc tail):
    // a warm sun with soft dithered distance fog, a Down gravity volume, and a
    // few physics shapes hovering over the ground — press Play and they tumble.
    // The camera flies (freelook). The ground terrain itself is generated by
    // `new_project` (terrain lives in sidecar field files, not scene RON).
    let mut doc: floptle_scene::SceneDoc = ron::from_str(
        r#"(
        name: "first",
        lighting: (
            direction: (0.35, 0.85, 0.4),
            color: (1.0, 0.97, 0.9),
            ambient: (0.16, 0.17, 0.21),
            intensity: 1.0,
            fog: true,
            fog_color: (0.63, 0.68, 0.78),
            fog_start: 45.0,
            fog_end: 220.0,
            fog_dither: true,
            fog_dither_strength: 0.4,
            fog_shafts_map: true,
        ),
        nodes: [
            (
                name: "Gravity",
                transform: (
                    translation: (0.0, 0.0, 0.0),
                    rotation: (0.0, 0.0, 0.0, 1.0),
                    scale: (1.0, 1.0, 1.0),
                ),
                matter: GravityVolume(radial: false, strength: 9.81, radius: 80.0),
                scripts: [],
            ),
            (
                name: "crate",
                transform: (
                    translation: (-1.6, 2.2, 0.3),
                    rotation: (0.0, 0.13, 0.0, 0.99),
                    scale: (1.0, 1.0, 1.0),
                ),
                matter: Primitive(shape: Cube, color: (0.85, 0.55, 0.35)),
                scripts: [],
                rigidbody: Some((boxed: true, half_extents: (0.7, 0.7, 0.7), rotates: true)),
            ),
            (
                name: "ball",
                transform: (
                    translation: (1.4, 3.2, -0.4),
                    rotation: (0.0, 0.0, 0.0, 1.0),
                    scale: (1.0, 1.0, 1.0),
                ),
                matter: Primitive(shape: Sphere, color: (0.4, 0.7, 0.95)),
                scripts: [],
                rigidbody: Some((radius: 0.85, restitution: 0.45, rotates: true)),
            ),
            (
                name: "capsule",
                transform: (
                    translation: (0.3, 4.4, -1.4),
                    rotation: (0.0, 0.0, 0.0, 1.0),
                    scale: (1.0, 1.0, 1.0),
                ),
                matter: Primitive(shape: Capsule, color: (0.65, 0.85, 0.5)),
                scripts: [],
                rigidbody: Some((capsule: true, radius: 0.5, height: 2.0)),
            ),
        ],
    )"#,
    )
    .expect("default scene template");
    doc.nodes.push(default_camera_node());
    doc
}

/// Recursively copy `src` (a directory) to `dst`, creating `dst` and every
/// subfolder. Used when a whole folder is dragged in from the OS file explorer.
#[cfg(feature = "editor-ui")]
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    floptle_vfs::create_dir_all(dst)?;
    for entry in floptle_vfs::read_dir(src)? {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}


/// Scenes in a subfolder that have a same-named file sitting at `scenes/` root.
///
/// That pair is the signature of an old save bug: editing
/// `scenes/<sub>/<name>.ron` wrote `scenes/<name>.ron` instead. A project
/// carrying both has edits in the root copy that the game has never loaded, and
/// the root one is almost certainly the newer, wanted work.
///
/// Returned as the subfolder paths, because that is the file the user thinks
/// they have been editing and the one they will want the other merged into.
/// This only reports; nothing is moved. Guessing which of two files a person
/// wants to keep is not a guess an editor gets to make silently — and the whole
/// bug was an editor being confident about a path.
pub(crate) fn scenes_shadowed_by_a_root_copy(root: &Path) -> Vec<String> {
    let scenes = root.join("scenes");
    let at_root: std::collections::HashSet<String> = floptle_vfs::read_dir(&scenes)
        .into_iter()
        .flatten()
        .filter(|e| e.is_file())
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.strip_suffix(".ron").map(str::to_owned)
        })
        .collect();
    if at_root.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack: Vec<std::path::PathBuf> = floptle_vfs::read_dir(&scenes)
        .into_iter()
        .flatten()
        .filter(|e| e.is_dir())
        .map(|e| e.path())
        .collect();
    while let Some(dir) = stack.pop() {
        for e in floptle_vfs::read_dir(&dir).into_iter().flatten() {
            let p = e.path();
            if e.is_dir() {
                stack.push(p);
                continue;
            }
            let Some(stem) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".ron"))
            else {
                continue;
            };
            if at_root.contains(stem)
                && let Ok(rel) = p.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

/// How one of a model's own textures is sampled: as chosen for the model in
/// the Inspector when someone chose, else as the model file says for that
/// texture, else crisp. A file made in a pixel-art tool says nearest and one
/// from Blender's default material says linear, so each keeps the look it
/// was made with.
/// The filter a model's textures take before their file has a say: the
/// model's own Inspector choice, then the project's setting. `None` leaves it
/// to each texture's file, and then crisp ([`embedded_sampling`]).
pub(crate) fn model_filter_choice(
    model: Option<crate::assets::FilterMode>,
    cfg: &floptle_scene::ProjectConfigDoc,
) -> Option<crate::assets::FilterMode> {
    model.or_else(|| project_texture_filter(cfg))
}

/// The filter the project setting puts on every model's textures, or `None`
/// for "as each file says".
pub(crate) fn project_texture_filter(cfg: &floptle_scene::ProjectConfigDoc) -> Option<crate::assets::FilterMode> {
    match cfg.model_texture_filter_resolved() {
        floptle_scene::ModelTextureFilterDoc::AsFile => None,
        floptle_scene::ModelTextureFilterDoc::Crisp => Some(crate::assets::FilterMode::Pixelated),
        floptle_scene::ModelTextureFilterDoc::Smooth => Some(crate::assets::FilterMode::SmoothMipmaps),
    }
}

pub(crate) fn embedded_sampling(
    chosen: Option<crate::assets::FilterMode>,
    file_filters: &[Option<floptle_render::TexFilter>],
    texture: Option<usize>,
) -> floptle_render::TexSampling {
    if let Some(filter) = chosen {
        return crate::assets::TexSetting { filter, ..Default::default() }.to_sampling();
    }
    let file = texture.and_then(|i| file_filters.get(i).copied().flatten());
    floptle_render::TexSampling { filter: file.unwrap_or(floptle_render::TexFilter::Pixelated), ..Default::default() }
}

#[cfg(test)]
mod embedded_sampling_tests {
    use super::embedded_sampling;
    use crate::assets::FilterMode;
    use floptle_render::TexFilter as F;

    /// **A model's texture draws the way its file says, unless someone chose.**
    /// Each texture has its own say; a choice made in the Inspector covers the
    /// whole model; a texture the file says nothing about stays crisp, as
    /// every model's did before.
    #[test]
    fn the_file_decides_unless_someone_chose() {
        let file = [Some(F::Pixelated), Some(F::SmoothMipmaps), None];
        let of = |chosen, i| embedded_sampling(chosen, &file, i).filter;
        assert_eq!(of(None, Some(0)), F::Pixelated);
        assert_eq!(of(None, Some(1)), F::SmoothMipmaps);
        assert_eq!(of(None, Some(2)), F::Pixelated, "a file that says nothing stays crisp");
        assert_eq!(of(None, None), F::Pixelated);
        assert_eq!(of(Some(FilterMode::Smooth), Some(0)), F::Smooth, "the Inspector's choice wins");
        assert_eq!(of(Some(FilterMode::Pixelated), Some(1)), F::Pixelated, "crisp is a choice too");
    }
}

/// A model part's surface from its file — `(base image, base colour, maps)` —
/// as a material and the images it binds, or `None` when the file names only
/// a base colour (the part then draws as it always has).
///
/// glTF materials are metal-rough, so a part with a metallic-roughness map
/// shades physically; one with only a normal, occlusion or emissive map keeps
/// the classic model, because glTF's default factors (metallic 1, roughness 1)
/// would turn every untextured export into black metal. Each image is uploaded
/// once however many parts, slots and models use it: `images` remembers it
/// within a model, and the renderer shares it across models by its pixels and
/// sampling, so a kit of models pointing at one texture library binds it once.
pub(crate) fn imported_look(
    gpu: &floptle_render::Gpu,
    raster: &mut floptle_render::Raster,
    (textures, file_filters): (&[floptle_render::TextureData], &[Option<floptle_render::TexFilter>]),
    part: (Option<usize>, [f32; 3], &floptle_assets::gltf_import::PartMaps),
    chosen: Option<crate::assets::FilterMode>,
    images: &mut std::collections::HashMap<usize, floptle_render::TexId>,
    rules: floptle_scene::ImportedMaterialsDoc,
) -> Option<crate::ImportedLook> {
    let (base_image, base_color, maps) = part;
    // A part with no material of its own keeps the plain look it always had;
    // one with a material draws what the material says, maps or not. Under
    // the 0.116 rules only a part with a map or a glow had a look of its own.
    let classic = rules == floptle_scene::ImportedMaterialsDoc::Classic;
    if (!maps.explicit || classic) && !maps.any() {
        return None;
    }
    let mut tex = |i: Option<usize>| -> Option<floptle_render::TexId> {
        let i = i?;
        let data = textures.get(i)?;
        let sampling = embedded_sampling(chosen, file_filters, Some(i));
        Some(*images.entry(i).or_insert_with(|| raster.register_texture_shared(gpu, data, sampling)))
    };
    let m = imported_material(base_color, maps, rules);
    let base = tex(base_image);
    let mr = tex(maps.metallic_roughness);
    let look = crate::ImportedLook {
        base,
        maps: [tex(maps.normal), mr, mr, tex(maps.occlusion), tex(maps.emissive)],
        material: m,
    };
    Some(look)
}

/// The engine material an imported part's own material describes, before its
/// pictures are bound.
pub(crate) fn imported_material(
    base_color: [f32; 3],
    maps: &floptle_assets::gltf_import::PartMaps,
    rules: floptle_scene::ImportedMaterialsDoc,
) -> floptle_core::Material {
    let classic = rules == floptle_scene::ImportedMaterialsDoc::Classic;
    let mut m = floptle_core::Material::tinted(base_color);
    // **A factor applies with or without a map**, as glTF has it: a metal
    // ball exported with metallic 1, roughness 0.2 and no pictures is a
    // polished metal ball. A part with no material at all has nothing to say
    // about either, and keeps the plain look. The 0.116 rules shaded a part
    // physically only when it had a metallic-roughness map.
    if (maps.explicit && !classic) || maps.metallic_roughness.is_some() {
        m.shading = floptle_core::Shading::Physical;
        m.metallic = maps.metallic;
        m.roughness = maps.roughness;
    }
    if !classic {
        apply_alpha_and_sides(&mut m, maps);
    }
    m.normal_strength = maps.normal_scale;
    m.occlusion_strength = maps.occlusion_strength;
    m.emissive = maps.emissive_factor;
    m.emissive_strength = if maps.emissive_factor.iter().any(|&c| c > 0.0) { 1.0 } else { 0.0 };
    m
}

/// How an imported material's alpha, sidedness and base-map transform reach
/// the engine's material: glTF's OPAQUE, MASK and BLEND are the engine's
/// opaque, cutout and blend, MASK at its own cutoff; a single-sided material
/// is not drawn from behind; and the base map's `KHR_texture_transform`
/// becomes the material's UV tiling, which the surface maps share.
pub(crate) fn apply_alpha_and_sides(m: &mut floptle_core::Material, maps: &floptle_assets::gltf_import::PartMaps) {
    use floptle_assets::glb_write::AlphaMode;
    use floptle_core::BlendMode;
    if !maps.explicit {
        return;
    }
    match maps.alpha_mode {
        AlphaMode::Opaque => m.blend = BlendMode::Opaque,
        AlphaMode::Mask(c) => {
            m.blend = BlendMode::Cutout;
            m.alpha_cutoff = c;
            // The base factor's alpha multiplies the picture's before the cut.
            m.alpha = maps.alpha;
        }
        AlphaMode::Blend => {
            m.blend = BlendMode::Blend;
            m.alpha = maps.alpha;
        }
    }
    m.double_sided = maps.double_sided;
    if let Some(t) = maps.uv_transform {
        m.tiling = Some(uv_tiling(t));
    }
}

/// glTF's `uv' = offset + R·(scale·uv)`, rotating about the origin, as the
/// engine's tiling, which rotates and scales about the UV centre:
/// `uv' = R·(count·(uv − ½)) + ½ + offset`. The two agree when the engine's
/// offset takes up the difference the centre makes.
pub(crate) fn uv_tiling(t: floptle_assets::gltf_import::UvTransform) -> floptle_core::Tiling {
    let (s, c) = t.rotation.sin_cos();
    let h = [0.5 * t.scale[0], 0.5 * t.scale[1]];
    let rh = [c * h[0] - s * h[1], s * h[0] + c * h[1]];
    floptle_core::Tiling::Uv {
        count: t.scale,
        offset: [t.offset[0] + rh[0] - 0.5, t.offset[1] + rh[1] - 0.5],
        rotation: t.rotation.to_degrees().rem_euclid(360.0),
        antitile: 0.0,
    }
}

// These exercise the authoring half — the dock, the Inspector, the
// command line — so they compile only where that half does. Without the
// gate the player configuration cannot be linted or tested at all, which
// is how it went unlinted through a whole release.
#[cfg(feature = "editor-ui")]
#[cfg(test)]
mod path_tests {
    use super::*;

    /// The starter-scene RON template must parse (it's an `expect` at project
    /// creation) and actually contain the polished-blank-slate pieces: gravity,
    /// physics shapes, fog on, and a camera.
    #[test]
    fn default_scene_template_parses_with_the_starter_pieces() {
        let d = default_scene();
        assert!(d.lighting.fog_shafts_map, "a new scene's shafts read the shadow map");
        assert!(d.lighting.fog);
        assert!(d
            .nodes
            .iter()
            .any(|n| matches!(n.matter, floptle_scene::MatterDoc::GravityVolume { .. })));
        assert!(d.nodes.iter().filter(|n| n.rigidbody.is_some()).count() >= 3);
        let cam = d
            .nodes
            .iter()
            .find(|n| matches!(n.matter, floptle_scene::MatterDoc::Camera { .. }))
            .expect("camera node");
        assert!(cam.scripts.iter().any(|s| s.kind == "freelook"));
        // …and the flycam script it references is actually seeded into projects.
        assert!(crate::lua_support::DEFAULT_SCRIPTS.iter().any(|(n, _)| *n == "freelook.lua"));
    }

    /// The bug this guards: the asset picker stores paths as walked from
    /// `project_root` (default: the relative `assets`), and joining that root on
    /// again gave `assets/assets/…` — "can't read shader (os error 2)".
    #[test]
    fn asset_paths_resolve_without_double_join() {
        let dir = std::env::temp_dir().join(format!("floptle-resolve-{}", std::process::id()));
        let root = dir.join("assets");
        floptle_vfs::create_dir_all(root.join("shaders")).unwrap();
        floptle_vfs::write(root.join("shaders/s.flsl"), "shader s { stage fragment }").unwrap();

        // Absolute (project opened by full path): used as-is.
        let abs = root.join("shaders/s.flsl");
        assert_eq!(resolve_asset_path(&root, abs.to_str().unwrap()), abs);
        // Tree path already carrying the (relative) root: used as-is, not re-joined.
        let cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        assert_eq!(
            resolve_asset_path(Path::new("assets"), "assets/shaders/s.flsl"),
            PathBuf::from("assets/shaders/s.flsl"),
        );
        // Bare project-relative (hand-edited scene file): root joined on.
        assert_eq!(
            resolve_asset_path(Path::new("assets"), "shaders/missing.flsl"),
            PathBuf::from("assets/shaders/missing.flsl"),
        );
        std::env::set_current_dir(cwd).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The "everything dereferenced" bug: legacy refs spell the project
    /// folder (`assets/textures/x.png`), which only ever resolved when the CWD was
    /// the project's parent. Launched any other way (the Hub passes an absolute
    /// root and sets CWD to the project dir), both the as-written and root-joined
    /// forms miss — the rescue strips the matching first component and re-joins.
    #[test]
    fn legacy_root_prefixed_refs_resolve_under_any_cwd() {
        let dir = std::env::temp_dir().join(format!("floptle-rescue-{}", std::process::id()));
        let root = dir.join("assets");
        floptle_vfs::create_dir_all(root.join("textures")).unwrap();
        floptle_vfs::write(root.join("textures/t.png"), b"png").unwrap();

        // Absolute root, CWD anywhere (never inside `dir`): the legacy ref rescues.
        assert_eq!(
            resolve_asset_path(&root, "assets/textures/t.png"),
            root.join("textures/t.png"),
        );
        // The canonical project-relative form works the same way.
        assert_eq!(resolve_asset_path(&root, "textures/t.png"), root.join("textures/t.png"));
        // A ref whose first component only happens to match the root name but has
        // no file behind it falls back to the canonical join (missing-file default).
        assert_eq!(
            resolve_asset_path(&root, "assets/textures/missing.png"),
            root.join("assets/textures/missing.png"),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A browser playtest: doors, NPCs and the player's arms were
    /// missing while medkits and pills drew. The difference was the spelling of
    /// the ref — `/home/…/Forgery/models/door.glb` against `models/items/pills.glb`
    /// — and an absolute path resolved as-is with no rescue, so in a bundle
    /// (or on any machine but the one that wrote it) it named nothing. The tail
    /// of such a path is the project-relative ref it should have been.
    #[test]
    fn an_absolute_ref_from_where_the_project_used_to_live_rescues_under_the_root() {
        let dir = std::env::temp_dir().join(format!("floptle-stranded-{}", std::process::id()));
        let root = dir.join("Forgery");
        floptle_vfs::create_dir_all(root.join("models/items")).unwrap();
        floptle_vfs::write(root.join("models/items/key.glb"), b"glb").unwrap();
        // A decoy at the root with the same file name: the longest tail wins.
        floptle_vfs::write(root.join("key.glb"), b"decoy").unwrap();

        let want = root.join("models/items/key.glb");
        // Where the project used to be, on this platform's spelling…
        assert_eq!(resolve_asset_path(&root, "/old/disk/Forgery/models/items/key.glb"), want);
        // …and on Windows', which is not even absolute here.
        assert_eq!(resolve_asset_path(&root, "C:\\Users\\ty\\Forgery\\models\\items\\key.glb"), want);
        // An absolute path that exists is still taken as written.
        assert_eq!(resolve_asset_path(&root, want.to_str().unwrap()), want);
        // No tail of it in the project: missing — under the root, so every
        // loader reports it the way it reports a typo, and never as-written.
        let miss = resolve_asset_path(&root, "/old/disk/Forgery/models/items/missing.glb");
        assert!(miss.starts_with(&root) && !floptle_vfs::exists(&miss), "{}", miss.display());
        assert!(looks_absolute("/x/y.glb") && looks_absolute("C:/x/y.glb") && looks_absolute("D:\\y.glb"));
        assert!(!looks_absolute("models/y.glb") && !looks_absolute("y.glb") && !looks_absolute(""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A project opened through a symlink still owns its own files.** The
    /// Hub may hold a project at `…/Engine/solar` → `../Solar`; the working
    /// directory is then the link, but `getcwd` answers the real folder, so a
    /// ref resolved against the CWD comes back spelled `…/Solar/models/x.glb`.
    /// A lexical prefix test against `…/Engine/solar` refused every model,
    /// texture and sound in the game. A link inside the project that points
    /// outside it is still outside.
    #[cfg(unix)]
    #[test]
    fn a_project_opened_through_a_symlink_owns_its_files() {
        let dir = std::env::temp_dir().join(format!("floptle-symroot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("Solar");
        floptle_vfs::create_dir_all(real.join("models")).unwrap();
        floptle_vfs::write(real.join("models/ok.glb"), b"glb").unwrap();
        floptle_vfs::write(dir.join("secret.glb"), b"glb").unwrap();
        let link = dir.join("engine-solar");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::os::unix::fs::symlink(dir.join("secret.glb"), real.join("models/escape.glb")).unwrap();

        // The same file under the link's name and under the real one.
        assert!(is_inside_project(&link, &link.join("models/ok.glb")));
        assert!(is_inside_project(&link, &real.join("models/ok.glb")), "the real spelling was refused");
        // A link that leaves the project is not let in by the new rule.
        assert!(!is_inside_project(&link, &dir.join("secret.glb")));
        assert!(!is_inside_project(&link, &real.join("models/escape.glb")), "an escaping link was let in");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A linked asset folder resolves in the project, whatever the CWD
    /// holds.** A scratch project links `audio/` to the real game's; run from
    /// inside the real game, the CWD has the same relative path, and taking
    /// it first resolved every sound outside the scratch project and refused
    /// it. The CWD here is this crate's folder, which has a `src/lib.rs` of
    /// its own: the fixture's linked `src/` is the same shape.
    #[cfg(unix)]
    #[test]
    fn a_linked_asset_folder_resolves_in_the_project_whatever_the_cwd_holds() {
        let dir = std::env::temp_dir().join(format!("floptle-linkdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let elsewhere = dir.join("real");
        floptle_vfs::create_dir_all(elsewhere.join("audio")).unwrap();
        floptle_vfs::write(elsewhere.join("audio/hit.ogg"), b"ogg").unwrap();
        floptle_vfs::write(elsewhere.join("audio/lib.rs"), b"ogg").unwrap();
        let root = dir.join("scratch");
        floptle_vfs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("audio"), root.join("audio")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("audio"), root.join("src")).unwrap();
        let linked_root = dir.join("linked-scratch");
        std::os::unix::fs::symlink(&root, &linked_root).unwrap();
        assert!(floptle_vfs::exists("src/lib.rs"), "the CWD is meant to hold its own src/lib.rs");
        reset_refused_refs();

        for r in [&root, &linked_root] {
            assert_eq!(resolve_asset_path(r, "audio/hit.ogg"), r.join("audio/hit.ogg"));
            #[cfg(feature = "devices")]
            assert_eq!(crate::audio_clips::resolve_clip_path(r, "audio/hit"), Some(r.join("audio/hit.ogg")));
            assert_eq!(resolve_asset_path(r, "src/lib.rs"), r.join("src/lib.rs"), "the CWD's copy won");
        }
        assert!(take_refused_refs().is_empty(), "a linked folder was refused");
        let _ = std::fs::remove_dir_all(&dir);
    }


    /// **A reference that resolves outside the project is missing, and the
    /// Console says so once.** `node.model = "/etc/hostname"` names a file
    /// that exists; it is not an asset. Same for a `../..` that climbs out. A
    /// linked package's folder is the one place outside the root a reference
    /// may land, because that is where a linked package is.
    #[test]
    fn a_reference_outside_the_project_is_missing_and_said_once() {
        let dir = std::env::temp_dir().join(format!("floptle-contain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("Game");
        floptle_vfs::create_dir_all(root.join("models")).unwrap();
        floptle_vfs::write(root.join("models/ok.glb"), b"glb").unwrap();
        floptle_vfs::write(dir.join("outside.glb"), b"glb").unwrap();
        let linked = dir.join("linked-pkg");
        floptle_vfs::create_dir_all(linked.join("art")).unwrap();
        floptle_vfs::write(linked.join("art/p.png"), b"png").unwrap();
        reset_refused_refs();
        set_package_roots(vec![("pkg".into(), linked.clone())]);

        // Inside: as before.
        assert_eq!(resolve_asset_path(&root, "models/ok.glb"), root.join("models/ok.glb"));
        assert_eq!(resolve_asset_path(&root, "pkg://pkg/art/p.png"), linked.join("art/p.png"));
        assert!(take_refused_refs().is_empty());

        // Outside, three spellings — every one lands under the root and is not there.
        let outside = dir.join("outside.glb").to_string_lossy().to_string();
        for r in ["/etc/hostname", outside.as_str(), "../outside.glb", "models/../../outside.glb"] {
            let p = resolve_asset_path(&root, r);
            assert!(p.starts_with(&root), "{r}: {}", p.display());
            assert!(!floptle_vfs::exists(&p), "{r}: resolved to something real: {}", p.display());
        }
        // Said once per distinct reference, naming the rule — not once per call.
        let _ = resolve_asset_path(&root, "/etc/hostname");
        let said = take_refused_refs();
        assert_eq!(said.len(), 4, "{said:?}");
        assert!(said[0].contains("/etc/hostname") && said[0].contains("stays inside it"), "{said:?}");
        assert!(take_refused_refs().is_empty(), "the second call was reported again");

        set_package_roots(Vec::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scene loaded from a subfolder must save back to that same file.
    ///
    /// It used to save to `scenes/<stem>.ron` — the subfolder thrown away — so
    /// the editor loaded one file and wrote another, reported success, cleared
    /// the dirty marker, and left every edit in a stray file at the project
    /// root. Reopening loaded the original, so the work looked reverted. The
    /// user lost hours to it before anyone found the second file.
    #[test]
    fn a_scene_in_a_subfolder_saves_to_the_file_it_came_from() {
        let root = std::env::temp_dir().join(format!("flop-scenepath-{}", std::process::id()));
        let _ = floptle_vfs::create_dir_all(root.join("scenes/cutscenes"));
        let file = root.join("scenes/cutscenes/Opening.ron");
        let _ = floptle_vfs::write(&file, "()");

        let mut ed = Editor { project_root: root.clone(), ..Default::default() };
        ed.set_scene_file(&file);

        assert_eq!(ed.scene_path(), file, "a save must land on the file that was opened");
        // The stem stays the stem: it is the hierarchy header, the window title
        // and what `scene.current()` hands a script, and a game keys off it.
        assert_eq!(ed.scene_name, "Opening");
        // …and the round trip holds at any depth.
        for rel in ["scenes/first.ron", "scenes/maps/arena.ron", "scenes/a/b/c/deep.ron"] {
            let p = root.join(rel);
            let _ = floptle_vfs::create_dir_all(p.parent().unwrap());
            ed.set_scene_file(&p);
            assert_eq!(ed.scene_path(), p, "{rel} did not round-trip");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A project already split by this bug is found and named, rather than left
    /// for the user to notice that half their edits are missing.
    #[test]
    fn a_project_already_split_by_the_old_bug_is_reported() {
        let root = std::env::temp_dir().join(format!("flop-scenesplit-{}", std::process::id()));
        let _ = floptle_vfs::create_dir_all(root.join("scenes/cutscenes"));
        let _ = floptle_vfs::write(root.join("scenes/cutscenes/Opening.ron"), "()");
        let _ = floptle_vfs::write(root.join("scenes/Opening.ron"), "()");
        let _ = floptle_vfs::write(root.join("scenes/first.ron"), "()");

        let split = super::scenes_shadowed_by_a_root_copy(&root);
        assert_eq!(split, vec!["scenes/cutscenes/Opening.ron".to_string()]);

        // A project with no collision reports nothing — this must not cry wolf
        // at every project that happens to use subfolders.
        let _ = floptle_vfs::remove_file(root.join("scenes/Opening.ron"));
        assert!(super::scenes_shadowed_by_a_root_copy(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Build a project whose scene owns one of every per-scene file.
    fn project_with_sidecars(tag: &str, stem: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("flop-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["scenes/cutscenes", "terrain", "maps", "paint", ".floptle/autosave"] {
            let _ = floptle_vfs::create_dir_all(root.join(d));
        }
        let scene = root.join(format!("scenes/cutscenes/{stem}.ron"));
        let _ = floptle_vfs::write(&scene, "()");
        let _ = floptle_vfs::write(root.join(format!("terrain/{stem}.1.cfield")), b"field-1");
        let _ = floptle_vfs::write(root.join(format!("terrain/{stem}.2.cfield")), b"field-2");
        let _ = floptle_vfs::write(root.join(format!("terrain/{stem}.1.meta")), b"meta");
        let _ = floptle_vfs::write(root.join(format!("terrain/{stem}.palette")), b"palette");
        let _ = floptle_vfs::write(root.join(format!("maps/{stem}.map.ron")), b"map");
        let _ = floptle_vfs::write(root.join(format!("paint/{stem}.vpaint")), b"paint");
        let _ = floptle_vfs::write(root.join(format!(".floptle/autosave/{stem}.ron")), b"auto");
        (root, scene)
    }

    /// The bug that presented as data loss: a scene rename moved the `.ron` and
    /// orphaned everything keyed by its stem, so the terrain opened empty and
    /// looked exactly like work that was never done.
    #[test]
    fn renaming_a_scene_takes_its_terrain_map_and_paint_with_it() {
        let (root, scene) = project_with_sidecars("rename-carries", "TheVision");
        let mut ed = Editor { project_root: root.clone(), ..Default::default() };
        ed.set_scene_file(&scene);

        ed.rename_asset(&scene.to_string_lossy(), "Part 1 Mission");

        for rel in [
            "terrain/Part 1 Mission.1.cfield",
            "terrain/Part 1 Mission.2.cfield",
            "terrain/Part 1 Mission.1.meta",
            "terrain/Part 1 Mission.palette",
            "maps/Part 1 Mission.map.ron",
            "paint/Part 1 Mission.vpaint",
            ".floptle/autosave/Part 1 Mission.ron",
            "scenes/cutscenes/Part 1 Mission.ron",
        ] {
            assert!(root.join(rel).exists(), "{rel} did not follow the rename");
        }
        // Multi-volume terrain keeps its per-id data distinct rather than
        // collapsing two fields onto one name.
        assert_eq!(
            floptle_vfs::read(root.join("terrain/Part 1 Mission.1.cfield")).unwrap(),
            b"field-1"
        );
        // Nothing is left behind under the old name to be found later and
        // mistaken for the live data.
        assert!(!root.join("terrain/TheVision.1.cfield").exists());
        // The open scene follows, or the next save writes its terrain back under
        // the old name and orphans it all over again.
        assert_eq!(ed.scene_name, "Part 1 Mission");
        assert_eq!(ed.scene_path(), root.join("scenes/cutscenes/Part 1 Mission.ron"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Half a rename would leave a scene pointing at another scene's terrain,
    /// which is worse than not renaming at all — so it is all or nothing.
    #[test]
    fn a_rename_that_would_clobber_a_sidecar_is_refused_whole() {
        let (root, scene) = project_with_sidecars("rename-clobber", "TheVision");
        // Something already owns the name being renamed to.
        let _ = floptle_vfs::write(root.join("terrain/Part 1 Mission.1.cfield"), b"someone-else");
        let mut ed = Editor { project_root: root.clone(), ..Default::default() };
        ed.set_scene_file(&scene);

        ed.rename_asset(&scene.to_string_lossy(), "Part 1 Mission");

        assert!(scene.exists(), "the scene must not move when its data cannot");
        assert!(root.join("terrain/TheVision.1.cfield").exists());
        assert_eq!(
            floptle_vfs::read(root.join("terrain/Part 1 Mission.1.cfield")).unwrap(),
            b"someone-else",
            "an existing file must never be overwritten by a rename"
        );
        assert_eq!(ed.scene_name, "TheVision");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A rename that already happened is diagnosable after the fact: the field
    /// under the old stem is what turns "my terrain is gone" into "your terrain
    /// is one rename away".
    #[test]
    fn a_field_left_under_the_old_scene_name_is_found_as_an_orphan() {
        let (root, _scene) = project_with_sidecars("rename-orphan", "TheVision");
        let mut ed = Editor { project_root: root.clone(), ..Default::default() };
        ed.set_scene_file(&root.join("scenes/cutscenes/Part 1 Mission.ron"));

        assert_eq!(ed.orphaned_field_stems(1), vec!["TheVision".to_string()]);
        // Once the data is where this scene expects it, nothing is reported —
        // this must not cry orphan at every project that has more than one scene.
        let _ = std::fs::rename(
            root.join("terrain/TheVision.1.cfield"),
            root.join("terrain/Part 1 Mission.1.cfield"),
        );
        assert!(ed.orphaned_field_stems(1).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Every `.rs` under `src/`, read at test time (see `icons.rs` for the same
    /// walk and the same reason: adding a module must not quietly fall outside
    /// a source-level guard).
    fn editor_sources() -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut stack = vec![PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))];
        while let Some(dir) = stack.pop() {
            for e in floptle_vfs::read_dir(&dir).into_iter().flatten() {
                let p = e.path();
                if e.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    out.push((name, floptle_vfs::read_to_string(&p).unwrap_or_default()));
                }
            }
        }
        assert!(out.len() > 40, "found only {} sources — the walk is wrong", out.len());
        out
    }

    /// **A model reference out of a scene or a script is never opened raw.**
    ///
    /// Those refs are project-relative by design (`models/items/medkit.glb`).
    /// The editor gets away with reading one as a plain path because its CWD
    /// *is* the project directory — so `Path::new(ref)` and the resolved path
    /// name the same file, and the difference between them is invisible for as
    /// long as you only ever run the editor.
    ///
    /// An exported build breaks that tie: the project ships as `assets/` beside
    /// the binary and the CWD is wherever the player launched from. Every raw
    /// read then misses, and misses *quietly* — `import` returns `Err`, the
    /// caller logs to a stderr no player has open, and the node renders as
    /// nothing. That shipped as: runtime `node.model` swaps invisible (medkit,
    /// syringe, key), mesh colliders absent, mesh shadow occluders absent —
    /// while anything a scene also referenced statically still appeared,
    /// because loading the scene had registered it by another path entirely.
    ///
    /// So the rule is structural rather than a matter of remembering:
    /// [`resolve_asset_path`] stands between every importer and the disk.
    #[test]
    fn model_imports_resolve_against_the_project_root() {
        // Reading a model file. Each is a call that ends at the filesystem.
        const IMPORTERS: &[&str] =
            &["gltf_import::import(", "gltf_import::geometry(", "import_rigged("];
        // `anim.rs` extracts clips for `floptle bake clips <PROJECT> <MODEL>`,
        // whose model is an argument the caller typed — already absolute or
        // already relative to their cwd, and not a project-relative ref at all.
        const RAW_BY_DESIGN: &[&str] = &["anim.rs"];
        let mut bad = Vec::new();
        for (name, src) in editor_sources() {
            if RAW_BY_DESIGN.contains(&name.as_str()) {
                continue;
            }
            // Tests build their own absolute temp paths; the guard is about the
            // shipping code above them.
            let code = src.split("#[cfg(test)]").next().unwrap_or(&src);
            for (i, line) in code.lines().enumerate() {
                let call = IMPORTERS.iter().find(|c| line.contains(**c));
                let Some(call) = call else { continue };
                // The argument may sit on this line or the next one.
                let arg = format!("{line}{}", code.lines().nth(i + 1).unwrap_or(""));
                let after = arg.split_once(call).map(|(_, a)| a).unwrap_or("");
                if after.trim_start().starts_with("Path::new(")
                    || after.trim_start().starts_with("std::path::Path::new(")
                {
                    bad.push(format!("{name}:{} — {}", i + 1, line.trim()));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "these open a model reference without resolving it against the project \
             root, so they work in the editor and fail silently in every exported \
             build:\n  {}\n\nRead it as \
             `resolve_asset_path(&self.project_root, path)` instead.",
            bad.join("\n  ")
        );
    }

    /// **Every RON file the editor writes into a project goes out portable.**
    ///
    /// An absolute path inside the project, written into a file a developer
    /// authored (a clip's source model, a tileset's sheet, a material's
    /// texture), loads on the machine that wrote it and nowhere else. Each
    /// writer used to have to remember to relativize, and the clip, material,
    /// effect, tileset and in-place prefab saves each forgot. Now the rule is
    /// structural: a write of serialized RON goes through
    /// `floptle_scene::portable::write`, which relativizes against the project
    /// the file is in.
    ///
    /// Flags a raw `fs::write` / `floptle_vfs::write` with a RON serializer
    /// in the fifteen lines above it, in the editor and scene crates' shipping
    /// code. A file that lives outside any project, or that is not authored,
    /// is listed here with the reason.
    #[test]
    fn authored_ron_is_written_through_portable() {
        const WRITES: &[&str] = &["fs::write(", "floptle_vfs::write("];
        const SERIALIZERS: &[&str] = &["to_string_pretty(", "ron::ser::", "to_ron(", "ron::to_string("];
        const NOT_AUTHORED: &[(&str, &str)] = &[
            ("prefs.rs", "editor preferences, in the user's config folder"),
            ("layout.rs", "the dock layout, in the user's config folder"),
            ("rollback_session.rs", "a rollback debug log"),
            ("export.rs", "a build's own manifest, written into the build"),
            ("ext/prefs.rs", "an extension's own settings"),
            ("portable.rs", "the portable writer itself"),
            ("template_gen.rs", "the engine's own starter template, built into the editor"),
            ("template_village.rs", "the engine's own village template, built into the editor"),
        ];
        let mut sources: Vec<(String, String)> = Vec::new();
        for dir in [concat!(env!("CARGO_MANIFEST_DIR"), "/src"), concat!(env!("CARGO_MANIFEST_DIR"), "/../floptle-scene/src")] {
            let mut stack = vec![PathBuf::from(dir)];
            while let Some(d) = stack.pop() {
                for e in floptle_vfs::read_dir(&d).into_iter().flatten() {
                    let p = e.path();
                    if e.is_dir() {
                        stack.push(p);
                    } else if p.extension().is_some_and(|x| x == "rs") {
                        let rel = p.strip_prefix(dir).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                        sources.push((rel, floptle_vfs::read_to_string(&p).unwrap_or_default()));
                    }
                }
            }
        }
        assert!(sources.iter().any(|(n, _)| n == "anim.rs"), "the scene crate's sources were not found");
        let mut bad = Vec::new();
        for (name, src) in &sources {
            if NOT_AUTHORED.iter().any(|(n, _)| name == n) {
                continue;
            }
            let code = src.split("#[cfg(test)]").next().unwrap_or(src);
            let lines: Vec<&str> = code.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if !WRITES.iter().any(|w| line.contains(w)) || line.contains("portable") {
                    continue;
                }
                let above = lines[i.saturating_sub(15)..=i].join("\n");
                if SERIALIZERS.iter().any(|s| above.contains(s)) && !above.contains("relativize(") {
                    bad.push(format!("{name}:{} — {}", i + 1, line.trim()));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "these write serialized RON straight to disk, so an absolute path in it reaches \
             the file:\n  {}\n\nWrite it with `floptle_scene::portable::write(path, &text)`, or, \
             if the file is not in a project, add it to NOT_AUTHORED with the reason.",
            bad.join("\n  ")
        );
    }

    /// **A clip made for a model dropped from the Assets panel is portable,
    /// and stays listed for that model.** The Assets panel hands over the
    /// file's absolute path; the node, the new clip's `source_model` and the
    /// file on disk all have to come out project-relative, and a clip an older
    /// editor saved absolute must still list for the model after a reload.
    #[test]
    fn a_clip_for_a_dropped_model_saves_relative_and_stays_listed() {
        let root = std::env::temp_dir().join(format!("floptle_clip_rel_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("models/Player")).unwrap();
        std::fs::create_dir_all(root.join("animations")).unwrap();
        std::fs::write(root.join("project.ron"), "()").unwrap();
        let abs_model = root.join("models/Player/rebel.glb").to_string_lossy().into_owned();
        std::fs::write(&abs_model, b"not really a glb").unwrap();

        // The path the editor's own registry and nodes use for it.
        assert_eq!(crate::assets::asset_rel_path(&abs_model, &root), "models/Player/rebel.glb");

        // Saving a clip that carries the absolute spelling writes it relative,
        // and the registry's copy matches the disk.
        let mut ed = crate::Editor { project_root: root.clone(), ..Default::default() };
        let doc = floptle_scene::AnimClipDoc {
            name: "pose".into(),
            duration: 1.0,
            source_model: abs_model.clone(),
            channels: Vec::new(),
            events: Vec::new(),
        };
        ed.anim.save_clip(&root, "animations/pose", &doc);
        let text = std::fs::read_to_string(root.join("animations/pose.anim.ron")).unwrap();
        assert!(text.contains(r#"source_model: "models/Player/rebel.glb""#), "{text}");
        assert!(!text.contains(&*root.to_string_lossy()), "the project's own path leaked: {text}");
        let kept = ed.anim.clips.iter().find(|(k, _)| k == "animations/pose").map(|(_, d)| d.source_model.clone());
        assert_eq!(kept.as_deref(), Some("models/Player/rebel.glb"), "memory disagrees with the disk");

        // A file an older editor wrote absolute comes back relative.
        std::fs::write(
            root.join("animations/old.anim.ron"),
            format!("(name: \"old\", duration: 1.0, source_model: \"{abs_model}\", channels: [], events: [])"),
        )
        .unwrap();
        let back = floptle_scene::load_anim_clip(&root.join("animations/old.anim.ron")).unwrap();
        assert_eq!(back.source_model, "models/Player/rebel.glb");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod script_vec3_pin_tests {
    use crate::Editor;

    /// **A headless open reads a project and does not rewrite it.** The pin
    /// (an existing project's `vec3` recorded as `exact`) is written by the
    /// windowed editor, which owns project.ron; `floptle inspect`, `check` and
    /// the rest declare `writes_project: false` and have to mean it. The
    /// choice still resolves to exact in memory either way.
    #[test]
    fn a_headless_open_resolves_the_pin_without_writing_the_file() {
        let dir = std::env::temp_dir().join(format!("floptle_pin_headless_{}", std::process::id()));
        let _ = floptle_vfs::create_dir_all(&dir);
        let path = dir.join("project.ron");
        let text = "(retro: true, retro_height: 240)";
        floptle_vfs::write(&path, text).unwrap();

        let mut ed = Editor { project_root: dir.clone(), ..Editor::default() };
        assert!(ed.window.is_none(), "this test is the headless case");
        let cfg = ed.read_project_config();
        assert_eq!(cfg.script_vec3, Some(floptle_scene::ScriptVec3Doc::Exact));
        assert_eq!(
            floptle_vfs::read_to_string(&path).unwrap(),
            text,
            "a headless open must leave project.ron exactly as it found it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// **Deliberately not `#[cfg(feature = "editor-ui")]`.** This is the one thing
/// here whose bug lived only in the build the workspace cannot see: an export
/// ships `floptle-player`, and a guard that compiles out of it guards nothing.
#[cfg(test)]
mod package_loading_tests {
    use crate::Editor;

    /// **Opening a project loads its packages' script folders, in every build.**
    ///
    /// The call was `#[cfg(feature = "editor-ui")]` because the thing it ran —
    /// the extension host — is. But a package is not only editor Lua: it ships
    /// `scripts/` that nodes in the shipped scene are attached to by bare name.
    /// So an exported game came up with every one of those nodes silent, and
    /// nothing logged, because nothing had failed — the name simply resolved
    /// nowhere. `pkg://` assets kept working through their own fallback, which
    /// is why it reads as "scripts are broken", not "packages are missing".
    #[test]
    fn a_projects_package_scripts_are_reachable_after_opening_it() {
        let dir = std::env::temp_dir().join(format!("floptle-pkg-scripts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pkg = dir.join("packages/com.example.tools");
        floptle_vfs::create_dir_all(pkg.join("scripts")).unwrap();
        floptle_vfs::create_dir_all(dir.join("scenes")).unwrap();
        floptle_vfs::write(dir.join("project.ron"), "()").unwrap();
        floptle_vfs::write(dir.join("scenes/first.ron"), "(nodes: [])").unwrap();
        floptle_vfs::write(
            pkg.join("package.ron"),
            r#"(id: "com.example.tools", name: "Tools", version: "1.0.0")"#,
        )
        .unwrap();
        floptle_vfs::write(pkg.join("scripts/pkgTool.lua"), "return {}\n").unwrap();
        floptle_vfs::write(
            dir.join("packages.ron"),
            r#"(packages: [(id: "com.example.tools", version: "1.0.0", source: Authored, enabled: true)])"#,
        )
        .unwrap();

        let mut ed = Editor::default();
        ed.open_project(dir.clone());

        let dirs = ed.script_host.extra_script_dirs();
        assert!(
            dirs.iter().any(|d| d.ends_with("packages/com.example.tools/scripts")),
            "the package's scripts folder never reached the script host: {dirs:?}"
        );
        // And `pkg://` knows where the package is, which is the other half of
        // what loading a package tells the rest of the engine.
        assert_eq!(
            crate::project::resolve_pkg_ref(&dir, "pkg://com.example.tools/thing.png"),
            Some(pkg.join("thing.png")),
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}


#[cfg(test)]
mod model_import_tests {
    /// **A model asked for mid-game does not stop the frame.** The request
    /// returns before the model is registered — the read and the decode are a
    /// worker's — and the pump that runs once a frame puts it on the GPU when
    /// the worker is done. Deterministic: nothing but the pump registers.
    #[test]
    fn a_requested_model_arrives_through_the_pump_not_the_request() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.project_root = std::path::PathBuf::from("../floptle-assets/tests/fixtures");
        let path = "SaesRapier.glb";
        ed.request_model(path);
        assert!(!ed.mesh_registry.contains_key(path), "the request imported on the calling thread");
        assert_eq!(ed.model_status(path), None, "a model on its way is neither loaded nor failed");
        for _ in 0..2000 {
            ed.pump_model_imports();
            if ed.mesh_registry.contains_key(path) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(ed.mesh_registry.contains_key(path), "the pump never installed the decoded model");
        assert_eq!(ed.model_status(path), Some(true));
        assert!(ed.model_jobs.is_empty());

        // A file that is not there is answered, so a preload waiting on it
        // is told rather than left waiting.
        ed.request_model("models/_test/NotThere.glb");
        assert_eq!(ed.model_status("models/_test/NotThere.glb"), Some(false));
    }

    /// **A picture waits for the models still importing.** `shot --after`
    /// draws once, with no frame after it, so a model requested in the last
    /// frames of play was missing from the picture when its worker had not
    /// finished. The settle installs every model in flight before it returns.
    #[test]
    #[cfg(feature = "editor-ui")]
    fn settling_model_imports_installs_every_model_in_flight() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.project_root = std::path::PathBuf::from("../floptle-assets/tests/fixtures");
        let paths = ["Sae.glb", "SaesRapier.glb", "Sae.mirrored.rigged.glb"];
        for path in paths {
            ed.request_model(path);
        }
        assert!(!ed.model_jobs.is_empty(), "the fixture is wrong: nothing went to a worker");
        assert!(ed.settle_model_imports(std::time::Duration::from_secs(60)), "the imports never finished");
        for path in paths {
            assert!(ed.mesh_registry.contains_key(path), "{path} was not on the GPU when the settle returned");
        }
        assert!(ed.model_jobs.is_empty());
    }

    /// **A browser frame puts one budget of models on the GPU, however often
    /// the queue is pumped.** A build's frame pumps it twice: after the
    /// scripts, inside the step, and again after the step. Counted per pump,
    /// the 32 MB a frame was 64 MB, and the browser holds memory the size of
    /// its largest frame of GPU writes for the rest of the session. That is
    /// the memory a phone closes a page for. The budget here is one byte, so
    /// every model is over it and a frame takes exactly one.
    #[test]
    fn the_browser_model_queue_spends_one_budget_a_frame() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.project_root = std::path::PathBuf::from("../floptle-assets/tests/fixtures");
        ed.model_queue_test_budget = Some(1);
        for path in ["Sae.glb", "SaesRapier.glb", "Sae.mirrored.rigged.glb"] {
            ed.model_queue.push_back(path.to_string());
        }
        // One frame of a build: the reset, then the pump the step runs and
        // the one the frame runs after it.
        ed.begin_draw_frame();
        ed.load_script_swapped_models();
        ed.load_script_swapped_models();
        assert_eq!(ed.model_queue.len(), 2, "one frame imported more than one over-budget model");
        assert!(ed.mesh_registry.contains_key("Sae.glb"), "the frame's one model is the oldest");
        // The next frame takes the next one.
        ed.begin_draw_frame();
        ed.load_script_swapped_models();
        ed.load_script_swapped_models();
        assert_eq!(ed.model_queue.len(), 1);
        assert!(ed.mesh_registry.contains_key("SaesRapier.glb"));
    }

    /// **One file is one model, however a game spells it.** freeflier named
    /// its buildings `models/…` in a preload list and set them with
    /// `assets.getFile`, which answers another spelling of the same file,
    /// and each spelling was imported and uploaded on its own: fourteen
    /// models on the GPU twice. The second spelling shares the first's parts.
    #[test]
    fn a_second_spelling_of_a_loaded_model_shares_its_parts() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.project_root = std::path::PathBuf::from("../floptle-assets/tests/fixtures");
        assert!(ed.import_model("SaesRapier.glb"));
        assert!(ed.import_model("./SaesRapier.glb"));
        let absolute = std::fs::canonicalize(&ed.project_root).unwrap().join("SaesRapier.glb");
        let absolute = absolute.to_string_lossy().to_string();
        ed.request_model(&absolute);
        let parts = |k: &str| ed.mesh_registry.get(k).map(|a| a.parts.iter().map(|m| m.0).collect::<Vec<_>>());
        let first = parts("SaesRapier.glb").expect("the first spelling is loaded");
        assert_eq!(parts("./SaesRapier.glb"), Some(first.clone()), "a second import of the same file");
        assert_eq!(parts(&absolute), Some(first), "a request is answered at once, with nothing to decode");
        assert!(ed.model_jobs.is_empty());
    }

    /// **A model that cannot be read says so on the Console, once.** It used to
    /// say so only on stderr, so in the editor a Draco-compressed prop was a
    /// hole in the scene with no reason anywhere a person was looking. Several
    /// callers retry a failed model every frame; the line is said once.
    #[test]
    fn a_model_that_fails_to_import_says_why_on_the_console_once() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let dir = std::env::temp_dir().join(format!("floptle-badmodel-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        let draco = "{\"asset\":{\"version\":\"2.0\"},\"extensionsUsed\":[\"KHR_draco_mesh_compression\"],\
             \"extensionsRequired\":[\"KHR_draco_mesh_compression\"]}";
        std::fs::write(dir.join("models/arm.gltf"), draco).unwrap();
        std::fs::write(dir.join("models/sat.gltf"), draco).unwrap();
        ed.project_root = dir.clone();
        // Two bad models, retried in turn the way a frame's callers do: the
        // Console merges only a line repeated back to back, so these would
        // interleave into one line per frame without the once-per-file rule.
        for _ in 0..3 {
            assert!(!ed.import_model("models/arm.gltf"));
            assert!(!ed.import_model("models/sat.gltf"));
        }
        let said: Vec<String> = ed
            .console
            .entries
            .iter()
            .filter(|l| l.msg.contains("models/arm.gltf"))
            .map(|l| l.msg.clone())
            .collect();
        assert_eq!(said.len(), 1, "{said:#?}");
        assert!(said[0].contains("KHR_draco_mesh_compression"), "{}", said[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Read and decode the image at `file`, scaled down to fit `max` on its
/// longer side if it is larger. A texture bigger than the GPU's max 2D
/// dimension would panic `create_texture` — common with spritesheets — so it is
/// downscaled and warned about rather than crashing (UVs are normalized, so it
/// still samples correctly). No GPU needed: a worker thread can run it.
pub(crate) fn decode_texture_file(file: &Path, max: u32, path: &str) -> Option<floptle_render::TextureData> {
    let mut data = floptle_assets::load_texture(file)?;
    if data.width > max || data.height > max {
        let s = max as f32 / data.width.max(data.height) as f32;
        let w = ((data.width as f32 * s).floor() as u32).max(1);
        let h = ((data.height as f32 * s).floor() as u32).max(1);
        log::warn!(
            "texture {path} is {}×{} — larger than the GPU limit {max}; downscaled to {w}×{h}",
            data.width, data.height
        );
        data = floptle_assets::load_texture_sized(file, w, h)?;
    }
    Some(data)
}

#[cfg(test)]
mod broken_texture_tests {
    /// **A picture that will not decode says why, once, and is seen.** An SVG
    /// with `--` inside a comment drew as a plain white square and nothing
    /// said so. It is one Console line naming the file and the parser's
    /// reason, it draws as the 16-pixel missing-texture squares, and once the
    /// file is fixed on disk the real picture takes its place.
    #[test]
    fn a_broken_svg_warns_once_draws_the_missing_pattern_and_reloads_when_fixed() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let dir = std::env::temp_dir().join(format!("floptle_badsvg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sprites")).unwrap();
        let good = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"8\" height=\"8\"><rect width=\"8\" height=\"8\"/></svg>";
        let file = dir.join("sprites/roll.svg");
        std::fs::write(&file, good.replace("<rect", "<!-- cell 0 -- roll --><rect")).unwrap();
        ed.project_root = dir.clone();
        let path = "sprites/roll.svg";

        let id = ed.ensure_texture(path).expect("a broken picture must still draw something");
        assert_eq!(ed.ensure_texture(path), Some(id), "the stand-in is kept, not rebuilt each frame");
        let size = ed.raster.as_ref().unwrap().texture_size(id);
        assert_eq!(size, Some([16.0, 16.0]), "not the missing-texture pattern");
        let rows: Vec<_> = ed.console.entries.iter().filter(|e| e.msg.contains(path)).collect();
        let pushed: u32 = rows.iter().map(|e| e.count).sum();
        assert_eq!((rows.len(), pushed), (1, 1), "said once: {:?}", rows.iter().map(|e| &e.msg).collect::<Vec<_>>());
        assert!(rows[0].msg.contains("not a valid SVG"), "no parser reason: {}", rows[0].msg);

        // Fixed on disk: the poll drops the stand-in and the real one loads.
        // The poll is the editor's; a player does not watch its files.
        #[cfg(feature = "editor-ui")]
        {
            ed.poll_texture_hot_reload();
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(&file, good).unwrap();
            ed.texture_mtime.insert(path.into(), std::time::SystemTime::UNIX_EPOCH);
            ed.texture_poll_at = None;
            ed.poll_texture_hot_reload();
            let fixed = ed.ensure_texture(path).expect("the fixed picture loads");
            assert_eq!(ed.raster.as_ref().unwrap().texture_size(fixed), Some([8.0, 8.0]), "the fix was not picked up");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod texture_quality_tests {
    /// **Texture quality cuts what the GPU holds, and a script sets it.**
    /// `app.setTextureQuality("Medium")` halves a smooth texture's sides, a
    /// quarter of its bytes, over the frames after it is asked for, under the
    /// same id; a pixel-art texture is left whole, and Stop brings everything
    /// back at once.
    #[test]
    fn a_script_sets_the_texture_quality_and_the_gpu_holds_less() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let dir = std::env::temp_dir().join(format!("floptle_texq_{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("scripts"));
        for name in ["big.png", "pix.png"] {
            image::RgbaImage::from_fn(1024, 1024, |x, y| image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])).save(dir.join(name)).unwrap();
        }
        ed.project_root = dir.clone();
        ed.texture_settings.insert(
            "big.png".into(),
            crate::assets::TexSetting { filter: crate::assets::FilterMode::SmoothMipmaps, ..Default::default() },
        );
        let big = ed.ensure_texture("big.png").expect("the smooth texture loads");
        ed.ensure_texture("pix.png").expect("the pixel texture loads");
        let bytes = |ed: &crate::Editor| ed.raster.as_ref().unwrap().texture_bytes();
        let whole = bytes(&ed);
        let mip_chain = |side: u64| -> u64 { (0..64).map(|l| (side >> l).max(1)).take_while(|_| true).take((side as f64).log2() as usize + 1).map(|s| s * s * 4).sum() };
        assert!(whole >= mip_chain(1024) + 1024 * 1024 * 4, "both pictures are not counted: {whole}");

        std::fs::write(dir.join("scripts/menu.lua"), "function start() app.setTextureQuality(\"Medium\") said = app.textureQuality() end\n").unwrap();
        let e = ed.world.spawn();
        ed.world.insert(e, floptle_core::Transform::IDENTITY);
        ed.world.insert(e, floptle_core::Scripts(vec![floptle_core::ScriptInst::new("menu")]));
        ed.script_host.run(&mut ed.world, &dir.join("scripts"), 1.0 / 60.0, 0.0);
        assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
        ed.apply_app_requests();
        let said: String = ed.script_host.instance_env(e.index(), "menu").unwrap().get("said").unwrap();
        assert_eq!(said, "Medium");
        // Read again on a worker and put back by the frames that follow.
        for _ in 0..2000 {
            if ed.warm.requality_pending() == 0 {
                break;
            }
            ed.pump_warm();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let medium = bytes(&ed);
        assert_eq!(whole - medium, mip_chain(1024) - mip_chain(512), "Medium did not cut the smooth texture to a quarter, alone: {whole} -> {medium}");
        assert_eq!(ed.ensure_texture("big.png"), Some(big), "the texture changed its id");

        ed.set_texture_quality_now(0);
        assert_eq!(bytes(&ed), whole, "High did not bring the texture back whole");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **Texture filtering follows the project, and a script can change it
    /// for the run.** The renderer takes the project's level with the rest
    /// of its look (8 for a project that never chose); `app.setAnisotropy(2)`
    /// moves it on the next frame, and Stop puts the project's back.
    #[test]
    fn texture_filtering_follows_the_project_and_a_script_sets_it_for_the_run() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let dir = std::env::temp_dir().join(format!("floptle_aniso_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/menu.lua"), "function start() app.setAnisotropy(2) said = app.anisotropy() end\n").unwrap();
        ed.project_root = dir.clone();
        ed.apply_project_look();
        assert_eq!(ed.raster.as_ref().unwrap().anisotropy(), 8, "a project that never chose filters at 8x");
        ed.project.anisotropy = Some(16);
        ed.apply_project_look();
        assert_eq!(ed.raster.as_ref().unwrap().anisotropy(), 16, "the project's setting did not reach the renderer");

        let e = ed.world.spawn();
        ed.world.insert(e, floptle_core::Transform::IDENTITY);
        ed.world.insert(e, floptle_core::Scripts(vec![floptle_core::ScriptInst::new("menu")]));
        ed.toggle_play();
        assert!(ed.playing, "did not enter play");
        ed.play_step(1.0 / 60.0, true);
        assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
        ed.apply_app_requests();
        ed.apply_project_look();
        let said: u32 = ed.script_host.instance_env(e.index(), "menu").unwrap().get("said").unwrap();
        assert_eq!((said, ed.raster.as_ref().unwrap().anisotropy()), (2, 2), "the script's level did not reach the renderer");

        ed.toggle_play();
        ed.apply_project_look();
        assert_eq!(ed.project.anisotropy, Some(16), "the run's level was left in the project");
        assert_eq!(ed.raster.as_ref().unwrap().anisotropy(), 16, "Stop did not put the project's level back");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Spring bones every node using model `path` swings by unless it has its
/// own: `<model>.springs.ron` beside its file, if there is one. Free of the
/// editor, so an import holding the renderer can call it.
fn load_spring_default(
    defaults: &mut std::collections::HashMap<String, floptle_core::SpringBones>,
    console: &mut crate::ConsoleState,
    path: &str,
    file: &Path,
) {
    let sidecar = file.with_extension("springs.ron");
    if !floptle_vfs::is_file(&sidecar) {
        defaults.remove(path);
        return;
    }
    match crate::anim::load_spring_doc(&sidecar) {
        Ok(spec) => {
            defaults.insert(path.to_string(), spec);
        }
        Err(why) => console.push(floptle_script::LogLevel::Warn, format!("{path}: {why}"), None),
    }
}

/// A model's file name, for the progress window.
pub(crate) fn model_display_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned())
}
