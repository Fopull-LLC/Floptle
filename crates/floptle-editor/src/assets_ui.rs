//! The Assets dock tab: the folder grid browser (tiles, drag sources, create/
//! rename/delete menus), the tree fallback, the Inspector-side asset preview,
//! and the per-texture / material-preset asset editors.

use std::path::{Path, PathBuf};

use floptle_scene::MaterialDoc;

use crate::assets::{
    asset_kind_icon, asset_rel_path, is_markdown, is_prefab, is_scene, is_script,
    reveal_in_explorer, AssetEntry, AssetPayload, FilterMode, WrapMode,
};
use crate::hierarchy::NodePayload;
use crate::{anim, anim_ui, EditorTabViewer, PreviewView};

impl<'a> EditorTabViewer<'a> {
    pub(crate) fn assets_ui(&mut self, ui: &mut egui::Ui) {
        let root = self.project_root.to_path_buf();
        ui.horizontal(|ui| {
            ui.strong("Assets");
            if ui.small_button("⟳").on_hover_text("rescan").clicked() {
                self.cmd.refresh_assets = true;
            }
            ui.menu_button("✚ New", |ui| {
                self.new_asset_menu(ui, &root);
            });
            // Native file picker — the reliable cross-platform import (works on
            // Wayland, where dragging from the file manager isn't delivered). Targets
            // the folder you're viewing in grid mode, else the assets root.
            let import_dir =
                if *self.assets_grid { self.assets_grid_dir.clone() } else { root.clone() };
            if ui
                .button("⬇ Import…")
                .on_hover_text(
                    "pick files to copy into the project (models, textures, audio, …).\n\
                     You can also drag files in from your file manager on X11/Windows/macOS.",
                )
                .clicked()
            {
                self.cmd.pick_import_dir = Some(import_dir);
            }
            ui.separator();
            // Tree / Grid view toggle.
            if ui.selectable_label(!*self.assets_grid, "☰").on_hover_text("file tree").clicked() {
                *self.assets_grid = false;
            }
            if ui.selectable_label(*self.assets_grid, "⊞").on_hover_text("icon grid").clicked() {
                *self.assets_grid = true;
            }
            ui.separator();
            ui.small("Ctrl/Shift-click to multi-select · drag onto a folder to move, onto the scene to spawn, onto a picker to assign · drag a node HERE to make a prefab · right-click for New");
        });
        self.asset_search_bar(ui);
        ui.separator();
        if self.asset_browse.filtering() {
            self.asset_results_ui(ui, &root);
            return;
        }
        if *self.assets_grid {
            self.assets_grid_ui(ui, &root);
            return;
        }
        let tree = self.asset_tree; // Copy the slice ref so the recursion can &mut self.
        let resp = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.asset_node_ui(ui, tree, &root);
                // Catch right-clicks on the empty space below the list so New
                // Folder / New Script is reachable even when the tree is short.
                ui.allocate_response(ui.available_size(), egui::Sense::click())
            })
            .inner;
        // Drop a Hierarchy node on the empty space → save it as a prefab
        // (lands in the canonical prefabs/ folder; drop on a folder to aim).
        self.node_drop_makes_prefab(ui, &resp, &root.join("prefabs"));
        // OS files dropped anywhere in the panel that missed a folder → import at the
        // assets root (folder tiles claim first via the import_files guard).
        let panel = ui.max_rect();
        self.os_file_drop(ui, panel, &root, false);
        resp.context_menu(|ui| {
            self.new_asset_menu(ui, &root);
        });
    }

    /// The search box and type filter above the Assets tab.
    fn asset_search_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("🔍");
            let browse = &mut *self.asset_browse;
            ui.add(
                egui::TextEdit::singleline(&mut browse.search)
                    .desired_width(180.0)
                    .hint_text("search all assets"),
            )
            .on_hover_text("find files anywhere in the project by name or folder: `ui button`");
            if !browse.search.is_empty() && ui.small_button("✖").on_hover_text("clear search").clicked() {
                browse.search.clear();
            }
            let type_label = match browse.kinds.len() {
                0 => "Type: all".to_string(),
                1 => format!("Type: {}", browse.kinds[0]),
                n => format!("Type: {n} kinds"),
            };
            ui.menu_button(type_label, |ui| {
                if ui.button("All types").clicked() {
                    browse.kinds.clear();
                }
                ui.separator();
                for &label in crate::assets::ASSET_KIND_LABELS {
                    let mut on = browse.kinds.contains(&label);
                    if ui.checkbox(&mut on, label).changed() {
                        if on {
                            browse.kinds.push(label);
                        } else {
                            browse.kinds.retain(|k| *k != label);
                        }
                    }
                }
            });
        });
    }

    /// Search results: every matching file in the project, as tiles in the
    /// grid view or as rows (with their folder) in the tree view.
    fn asset_results_ui(&mut self, ui: &mut egui::Ui, root: &Path) {
        let found = crate::assets::find_assets(self.asset_tree, root, &self.asset_browse.search, &self.asset_browse.kinds);
        ui.weak(match found.len() {
            0 => "no assets match".to_string(),
            1 => "1 asset".to_string(),
            n => format!("{n} assets"),
        });
        let order: Vec<String> = found.iter().map(|(_, p)| p.clone()).collect();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if *self.assets_grid {
                ui.horizontal_wrapped(|ui| {
                    for (name, path) in &found {
                        self.asset_file_tile(ui, name, path, &order);
                    }
                });
            } else {
                for (name, path) in &found {
                    let dir = Path::new(path).parent().map(Path::to_path_buf);
                    let folder = dir
                        .as_deref()
                        .and_then(|d| d.strip_prefix(root).ok())
                        .map(|d| d.to_string_lossy().replace('\\', "/"))
                        .unwrap_or_default();
                    self.asset_file_row(ui, name, path, &order, dir.as_deref(), Some(&folder));
                }
            }
        });
    }

    /// Accept a dragged Hierarchy node on `resp`: highlight while hovered and
    /// save the node (whole subtree; the multi-selection if it's part of one)
    /// as a prefab file in `dir` on release.
    fn node_drop_makes_prefab(&mut self, ui: &egui::Ui, resp: &egui::Response, dir: &Path) {
        if resp.dnd_hover_payload::<NodePayload>().is_some() {
            ui.painter().rect_stroke(
                resp.rect.shrink(2.0),
                5.0,
                egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                egui::StrokeKind::Inside,
            );
            if let Some(pos) = ui.ctx().pointer_hover_pos() {
                egui::Area::new(egui::Id::new("prefab-drop-tip"))
                    .fixed_pos(pos + egui::vec2(14.0, 14.0))
                    .order(egui::Order::Tooltip)
                    .show(ui.ctx(), |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.small("◇ save as prefab");
                        });
                    });
            }
        }
        if let Some(p) = resp.dnd_release_payload::<NodePayload>() {
            let roots = if self.selection.contains(&p.0) && self.selection.len() > 1 {
                self.selection.clone()
            } else {
                vec![p.0]
            };
            self.cmd.save_prefab = Some((roots, dir.to_path_buf()));
        }
    }

    /// Handle a click on file `path` in the browser: plain = single-select,
    /// Ctrl/Cmd = toggle, Shift = range within `order` (the current view's flat
    /// file list). Keeps `selected_asset` as the primary (drives the preview).
    fn asset_click(&mut self, ui: &egui::Ui, path: &str, order: &[String]) {
        let m = ui.input(|i| i.modifiers);
        if m.command || m.ctrl {
            if let Some(i) = self.asset_selection.iter().position(|p| p == path) {
                self.asset_selection.remove(i);
            } else {
                self.asset_selection.push(path.to_string());
            }
        } else if m.shift
            && let Some(anchor) = self.selected_asset.clone()
            && let (Some(a), Some(b)) =
                (order.iter().position(|p| *p == anchor), order.iter().position(|p| p == path))
        {
            let (lo, hi) = (a.min(b), a.max(b));
            *self.asset_selection = order[lo..=hi].to_vec();
        } else {
            *self.asset_selection = vec![path.to_string()];
        }
        *self.selected_asset = Some(path.to_string());
    }

    /// Whether `path` is part of the current browser selection.
    fn asset_is_selected(&self, path: &str) -> bool {
        self.selected_asset.as_deref() == Some(path)
            || self.asset_selection.iter().any(|p| p == path)
    }

    /// The set of paths a drag starting on `dragged` should move: the whole
    /// multi-selection when the dragged item is part of it, else just itself.
    fn move_sources(&self, dragged: &str) -> Vec<String> {
        if self.asset_selection.iter().any(|p| p == dragged) && self.asset_selection.len() > 1 {
            self.asset_selection.clone()
        } else {
            vec![dragged.to_string()]
        }
    }

    /// Find the asset entries inside `dir` (absolute, under the project root) by
    /// walking the cached tree. The returned slice borrows the tree (lifetime `'a`),
    /// not `self`, so the caller can still `&mut self` while iterating it.
    pub(crate) fn grid_entries(&self, dir: &Path) -> Option<&'a [AssetEntry]> {
        let rel = dir.strip_prefix(self.project_root).ok()?;
        let mut cur: &'a [AssetEntry] = self.asset_tree;
        for comp in rel.components() {
            let name = comp.as_os_str().to_string_lossy();
            cur = cur.iter().find_map(|e| match e {
                AssetEntry::Dir(n, kids) if n.as_str() == name => Some(kids.as_slice()),
                _ => None,
            })?;
        }
        Some(cur)
    }

    /// The icon-grid asset browser: a wrapped flow of tiles for the current folder.
    /// Folders descend on double-click; files select / open / drag like the tree.
    pub(crate) fn assets_grid_ui(&mut self, ui: &mut egui::Ui, root: &Path) {
        // Keep the grid folder valid (e.g. after switching projects).
        if !self.assets_grid_dir.starts_with(root) {
            *self.assets_grid_dir = root.to_path_buf();
        }
        let dir = self.assets_grid_dir.clone();

        // Breadcrumb row: up button + relative path.
        ui.horizontal(|ui| {
            let at_root = dir == root;
            if ui.add_enabled(!at_root, egui::Button::new("⏶")).on_hover_text("up").clicked()
                && let Some(p) = dir.parent() {
                    *self.assets_grid_dir = p.to_path_buf();
                }
            let rel = dir.strip_prefix(root).ok().map(|p| p.to_string_lossy().to_string());
            let crumb = match rel.as_deref() {
                Some("") | None => "assets".to_string(),
                Some(r) => format!("assets/{r}"),
            };
            ui.weak(crumb);
        });
        ui.separator();

        // Whole-panel drop zone for OS file imports missing a folder tile (below).
        let panel = ui.max_rect();
        let Some(entries) = self.grid_entries(&dir) else {
            ui.weak("(empty)");
            // Even an empty folder should accept a drop into itself.
            self.os_file_drop(ui, panel, &dir, false);
            return;
        };
        // Ordered file list of this folder — the range for Shift-select.
        let order: Vec<String> = entries
            .iter()
            .filter_map(|e| match e {
                AssetEntry::File { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        let mut enter: Option<PathBuf> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for entry in entries {
                    match entry {
                        AssetEntry::Dir(name, _) => {
                            let folder = dir.join(name);
                            let resp = self.folder_tile(ui, name.as_str(), &folder);
                            if resp.double_clicked() {
                                enter = Some(folder);
                            }
                        }
                        AssetEntry::File { name, path } => {
                            if crate::model_convert::converted_model_of(path).is_some() {
                                continue;
                            }
                            self.asset_file_tile(ui, name.as_str(), path.as_str(), &order);
                        }
                    }
                }
            });
            // Right-click empty space ⏵ New menu; drop a Hierarchy node here
            // ⏵ save it as a prefab in the folder you're looking at.
            let bg = ui.allocate_response(ui.available_size(), egui::Sense::click());
            self.node_drop_makes_prefab(ui, &bg, &dir);
            bg.context_menu(|ui| self.new_asset_menu(ui, &dir));
        });
        // OS files dropped anywhere in the grid that missed a folder tile → import
        // into the folder you're viewing (folder tiles claim first).
        self.os_file_drop(ui, panel, &dir, false);
        if let Some(d) = enter {
            *self.assets_grid_dir = d;
        }
    }

    /// A folder tile: double-click to descend, and a drop target — release a
    /// dragged asset (or the whole selection) on it to move the files inside,
    /// or a Hierarchy node to save it as a prefab here.
    pub(crate) fn folder_tile(&mut self, ui: &mut egui::Ui, name: &str, dir: &Path) -> egui::Response {
        let folder = crate::assets::AssetKind {
            glyph: "🗀",
            color: egui::Color32::from_rgb(225, 200, 130),
            label: "",
        };
        let resp = self.tile_frame(ui, folder, TilePicture::Glyph, name, false);
        if resp.dnd_hover_payload::<AssetPayload>().is_some() {
            ui.painter().rect_stroke(
                resp.rect.shrink(2.0),
                5.0,
                egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                egui::StrokeKind::Inside,
            );
        }
        if let Some(p) = resp.dnd_release_payload::<AssetPayload>() {
            self.cmd.move_assets = Some((self.move_sources(&p.path), dir.to_path_buf()));
        }
        // Native OS file drop from the file explorer → import into this folder.
        self.os_file_drop(ui, resp.rect, dir, true);
        self.node_drop_makes_prefab(ui, &resp, dir);
        resp.context_menu(|ui| self.folder_menu(ui, dir));
        resp
    }

    /// Accept files dragged in from the OS file explorer, importing (copying) them
    /// into `dir`. egui-winit populates `raw.hovered_files`/`raw.dropped_files`, but
    /// winit carries no drop position and doesn't move the cursor during an OS drag
    /// (and on Wayland delivers no drops at all — use the ⬇ Import button there).
    ///
    /// `strong` = a folder target: precise, pointer-gated (bright outline + tip), so
    /// it only claims a drop the cursor is actually over. `!strong` = the panel-wide
    /// fallback: claims any unclaimed drop regardless of pointer (so a release always
    /// lands somewhere sensible even when the cursor position is stale), with a faint
    /// whole-panel cue while hovering.
    fn os_file_drop(&mut self, ui: &egui::Ui, rect: egui::Rect, dir: &Path, strong: bool) {
        let ptr = ui.ctx().input(|i| i.pointer.interact_pos());
        let over = ptr.is_some_and(|p| rect.contains(p));
        if strong && !over {
            return;
        }
        let (hovering, dropped) = ui.ctx().input(|i| {
            (
                !i.raw.hovered_files.is_empty(),
                i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>(),
            )
        });
        let green = egui::Color32::from_rgb(130, 210, 140);
        if hovering && strong {
            ui.painter().rect_stroke(
                rect.shrink(2.0),
                5.0,
                egui::Stroke::new(2.0, green),
                egui::StrokeKind::Inside,
            );
            if let Some(p) = ptr {
                egui::Area::new(egui::Id::new("os-import-tip"))
                    .fixed_pos(p + egui::vec2(14.0, 14.0))
                    .order(egui::Order::Tooltip)
                    .show(ui.ctx(), |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.small("✚ import here");
                        });
                    });
            }
        } else if hovering {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                3.0,
                egui::Stroke::new(1.0, green.gamma_multiply(0.5)),
                egui::StrokeKind::Inside,
            );
        }
        // Claim the drop. Strong targets already returned unless the cursor is over
        // them; the panel-wide fallback reaches here regardless of pointer, so a
        // release always lands somewhere sensible even with a stale cursor.
        if !dropped.is_empty() && self.cmd.import_files.is_none() {
            self.cmd.import_files = Some((dropped, dir.to_path_buf()));
        }
    }

    /// The shared folder context menu (tree header + grid tile): New…, then
    /// Rename / Reveal / Delete — the same verbs files get.
    fn folder_menu(&mut self, ui: &mut egui::Ui, dir: &Path) {
        self.new_asset_menu(ui, dir);
        if ui.button("⬇ Import here…").on_hover_text("copy files from your computer into this folder").clicked() {
            self.cmd.pick_import_dir = Some(dir.to_path_buf());
            ui.close();
        }
        ui.separator();
        if ui.button("🖊 Rename…").clicked() {
            self.cmd.rename_asset = Some(dir.to_string_lossy().to_string());
            ui.close();
        }
        if ui.button("🗀 Open in file explorer").clicked() {
            reveal_in_explorer(dir);
            ui.close();
        }
        if ui.button("🗑 Delete folder").clicked() {
            self.cmd.delete_asset = Some(vec![dir.to_string_lossy().to_string()]);
            ui.close();
        }
    }

    /// What a tile shows above its name: the texture itself, a material's
    /// swatch, or the kind's glyph.
    pub(crate) fn tile_picture(&mut self, ui: &egui::Ui, path: &str) -> TilePicture {
        if crate::assets::is_texture(path) {
            return match self.asset_thumbs.get(ui.ctx(), Path::new(path)) {
                Some(t) => TilePicture::Image(t),
                None => TilePicture::Glyph,
            };
        }
        if crate::assets::is_material(path) {
            let stem = Path::new(path).file_stem().map(|s| s.to_string_lossy().to_string());
            if let Some((_, doc)) = self.materials.iter().find(|(n, _)| Some(n) == stem.as_ref()) {
                let (color, tex) = (doc.color, doc.texture.clone());
                let tex = tex.and_then(|t| self.asset_thumbs.get(ui.ctx(), &self.project_root.join(t)));
                return TilePicture::Swatch { color, tex };
            }
        }
        TilePicture::Glyph
    }

    /// A file tile: select on click (Ctrl/Shift multi-select via `order`), open on
    /// double-click (scripts/markdown), drag a payload, and the shared context menu.
    pub(crate) fn asset_file_tile(&mut self, ui: &mut egui::Ui, name: &str, path: &str, order: &[String]) {
        let selected = self.asset_is_selected(path);
        let kind = crate::assets::asset_kind(path);
        let picture = self.tile_picture(ui, path);
        let mut resp = self.tile_frame(ui, kind, picture, name, selected);
        self.reveal_if_asked(&resp, path);
        if let Some(from) = converted_from_label(path) {
            resp = resp.on_hover_text(from);
        }
        // Every asset is a drag source — drop a model/script/prefab on the scene,
        // or any asset (texture, audio, clip…) onto a matching Inspector picker.
        resp.dnd_set_drag_payload(AssetPayload { path: path.to_string() });
        if resp.clicked() {
            self.asset_click(ui, path, order);
        }
        if resp.double_clicked() {
            self.asset_open(path);
        }
        let dir = Path::new(path).parent().map(|p| p.to_path_buf());
        resp.context_menu(|ui| self.asset_file_menu(ui, path, dir.as_deref()));
    }

    /// Double-click open dispatch for a file, shared by the tree row and grid
    /// tile: scenes open, editors (anim graph / particles) focus, audio
    /// previews, scripts/markdown open in the IDE. Other kinds just select.
    fn asset_open(&mut self, path: &str) {
        // Prefabs first: a prefab lives under `scenes/` in some projects, and
        // `is_scene` is "a .ron under scenes/" — so the more specific test has
        // to win or a prefab there would be handed to the scene loader.
        if is_prefab(path) {
            self.cmd.open_prefab = Some(path.to_string());
        // …and a `.spriteanim.ron` for the same reason: it can sit beside its art
        // anywhere, including under `scenes/`, and the scene loader would take
        // it for a level.
        } else if anim_ui::is_sprite_anim(path) {
            self.cmd.open_script = Some(path.to_string());
            self.cmd.focus_scripting = true;
        } else if is_scene(path) {
            self.cmd.open_scene = Some(path.to_string());
        } else if crate::assets::is_map_sidecar(path) {
            // A map sidecar's natural editing context is the scene that owns
            // it (the file stores geometry; the scene stores where it sits).
            if let Some(scene) = crate::map_edit::owning_scene_of_map(self.project_root, path) {
                self.cmd.open_scene = Some(scene.to_string_lossy().to_string());
            }
        } else if anim_ui::is_anim_ctl(path) {
            self.cmd.open_anim_graph = Some(anim::asset_key(
                Path::new(path),
                self.project_root,
                floptle_scene::ANIM_CTL_EXT,
            ));
        } else if crate::assets::is_vfx(path) {
            self.cmd.open_particle_editor = Some(anim::asset_key(
                Path::new(path),
                self.project_root,
                floptle_scene::VFX_EXT,
            ));
        } else if crate::assets::is_audio(path) {
            self.cmd.preview_audio = Some(path.to_string());
        } else if crate::assets::is_shader(path) {
            // Shaders open in the graph by default — the beginner front door;
            // the tab's `</>` button (and the context menu) reach the text.
            self.cmd.open_shader_graph = Some(path.to_string());
        } else if crate::assets::is_texture(path) || crate::image_io::is_image_doc(path) {
            // A PNG with a sibling .flimg opens its document; a bare one is
            // wrapped in a single-layer document (io::open_any).
            self.cmd.open_image = Some(path.to_string());
        } else if is_script(path) || is_markdown(path) {
            self.cmd.open_script_pref = Some(path.to_string());
        } else if crate::assets::is_convertible_model(path) {
            // **Double-clicking a model the engine cannot open converts it.**
            // Before this it did nothing at all, which is the worst answer
            // available: an .fbx looks like every other asset in the browser,
            // and a double-click that does nothing reads as "this engine cannot
            // use my asset pack" rather than "this needs one step first".
            // Nothing is overwritten, so the worst case is a file appearing
            // beside the one you clicked.
            self.cmd.convert_model = Some(path.to_string());
        }
    }

    /// The shared file context menu (tree row + grid tile).
    fn asset_file_menu(&mut self, ui: &mut egui::Ui, path: &str, dir: Option<&Path>) {
        if is_prefab(path) {
            if ui
                .button("◇ Edit on its own")
                .on_hover_text("open this prefab by itself — Save writes back to this file (or just double-click it)")
                .clicked()
            {
                self.cmd.open_prefab = Some(path.to_string());
                ui.close();
            }
            if ui
                .button("◇ Add to scene")
                .on_hover_text("place an instance in front of the camera — or just drag the prefab into the viewport")
                .clicked()
            {
                self.cmd.instantiate_prefab = Some((path.to_string(), None));
                ui.close();
            }
            ui.separator();
        }
        if crate::assets::is_map_sidecar(path) {
            if ui
                .button("▦ Add to scene")
                .on_hover_text("bring this file's shapes into the open scene as fresh map nodes — or just drag the file into the viewport")
                .clicked()
            {
                self.cmd.import_map = Some(path.to_string());
                ui.close();
            }
            if let Some(scene) = crate::map_edit::owning_scene_of_map(self.project_root, path)
                && ui
                    .button("⎙ Open its scene")
                    .on_hover_text("the scene this map geometry belongs to (or just double-click the file)")
                    .clicked()
            {
                self.cmd.open_scene = Some(scene.to_string_lossy().to_string());
                ui.close();
            }
            ui.separator();
        }
        if (crate::assets::is_texture(path) || crate::image_io::is_image_doc(path))
            && ui.button("🖼 Edit image").clicked()
        {
            self.cmd.open_image = Some(path.to_string());
            ui.close();
        }
        // **From a sliced sheet straight to a clip.** The alternative is writing
        // a frame list by hand for a grid the editor already knows the shape of,
        // which is the step where somebody decides sprite animation is not worth
        // it. Offered greyed-out on an unsliced texture rather than hidden: the
        // reason it is unavailable is a thing you can fix, and hiding it hides
        // that too.
        // **The sheet's JSON is where the work is.** Aseprite writes a .png and a
        // .json together; the PNG the engine could always read, and the JSON
        // holds the two things somebody actually did — how the sheet is cut, and
        // which frames are which animation. Re-entering both by eye against a
        // picture is where a pixel artist decides the engine is not worth it.
        if path.to_ascii_lowercase().ends_with(".json")
            && ui
                .button("▦ Import Aseprite sheet")
                .on_hover_text(
                    "read the tags as clips and the frames as cells: one .spriteanim.ron per \
                     tag beside this file, and the sheet's grid onto the .png's import \
                     settings so it slices the same way",
                )
                .clicked()
        {
            self.cmd.import_aseprite = Some(path.to_string());
            ui.close();
        }
        if crate::level_apply::is_level_file(path)
            && ui
                .button("▦ Import level")
                .on_hover_text(
                    "place this level in the scene: a tile layer per layer, an empty node per \
                     object, and a tileset whose collision comes from the art. Dragging the \
                     file into the Scene view does the same, at the cursor",
                )
                .clicked()
        {
            self.cmd.import_level = Some(path.to_string());
            ui.close();
        }
        if crate::assets::is_texture(path) {
            let (cols, rows) =
                crate::assets::tex_setting(self.texture_settings, self.project_root, path).sheet();
            let n = cols.saturating_mul(rows);
            let btn = egui::Button::new("▦ New sprite animation");
            let r = if n > 1 {
                ui.add(btn).on_hover_text(format!(
                    "write a .spriteanim.ron beside this file with one frame per cell — \
                     {n} frames at 12 fps, looping. Edit the list to reorder, drop frames, \
                     hold one longer, or pull a frame in from another sheet."
                ))
            } else {
                // `on_hover_text` does not fire on a disabled widget — egui only
                // opens that tooltip for an enabled response — so the one
                // explanation that matters here would never have been seen.
                ui.add_enabled(false, btn).on_disabled_hover_text(
                    "slice this texture into a grid first — the sheet cols/rows in its import \
                     settings, above. A clip needs to know where its frames are.",
                )
            };
            if r.clicked() {
                self.cmd.new_sprite_anim = Some((path.to_string(), cols, rows));
                ui.close();
            }
        }
        // **A model the engine cannot open, beside the action that fixes it.**
        // The alternative is a person double-clicking an .fbx, getting nothing,
        // and concluding the engine cannot read their asset pack — which is
        // true, and fixable in one click they had no way to find.
        // Models convert on their own when they arrive and when their source
        // changes; this is for doing it now, and for a model whose pictures
        // were missing and have since been put in place.
        if crate::assets::is_convertible_model(path)
            && ui
                .button("⇄ Convert to .glb now")
                .on_hover_text(
                    "write a .glb beside this file — one self-contained model the engine \
                     can open, with its textures inside it. It happens by itself in a moment; \
                     this does it first",
                )
                .clicked()
        {
            self.cmd.convert_model = Some(path.to_string());
            ui.close();
        }
        if let Some(src) = crate::model_convert::source_of_model(path) {
            let src_name = src.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if ui
                .button(format!("⇄ Re-convert from {src_name}"))
                .on_hover_text(
                    "convert the source again — after putting a missing texture in place, say. \
                     It also happens by itself whenever the source changes",
                )
                .clicked()
            {
                self.cmd.convert_model = Some(src.to_string_lossy().into_owned());
                ui.close();
            }
        }
        if crate::assets::is_shader(path) && ui.button("◈ Open in Shader Graph").clicked() {
            self.cmd.open_shader_graph = Some(path.to_string());
            ui.close();
        }
        // A `.spriteanim.ron` is edited as its file and by no other route — the
        // Animating tab plays it and will not write it — so the
        // editor telling you to hand-edit a file it refuses to open was a dead
        // end with no way out of it.
        let openable = is_script(path)
            || is_markdown(path)
            || crate::assets::is_shader(path)
            || anim_ui::is_sprite_anim(path);
        if openable && ui.button("🖊 Open in Scripting tab").clicked() {
            self.cmd.open_script = Some(path.to_string());
            self.cmd.focus_scripting = true;
            ui.close();
        }
        if ui.button("🗀 Open in file explorer").clicked() {
            reveal_in_explorer(Path::new(path));
            ui.close();
        }
        if ui.button("⎘ Copy asset path").on_hover_text("the path after Assets/ — paste into assets.getFile(\"…\")").clicked() {
            ui.ctx().copy_text(asset_rel_path(path, self.project_root));
            ui.close();
        }
        if ui.button("⎘ Copy full path").clicked() {
            ui.ctx().copy_text(path.to_string());
            ui.close();
        }
        if ui.button("🖊 Rename…").clicked() {
            self.cmd.rename_asset = Some(path.to_string());
            ui.close();
        }
        // Deleting a file that's part of the multi-selection deletes the whole
        // selection (after the confirm) — the menu says how many up front.
        let targets = self.move_sources(path);
        let del_label = if targets.len() > 1 {
            format!("🗑 Delete {} files", targets.len())
        } else {
            "🗑 Delete".to_string()
        };
        if ui.button(del_label).clicked() {
            self.cmd.delete_asset = Some(targets);
            ui.close();
        }
        if let Some(d) = dir {
            ui.separator();
            self.new_asset_menu(ui, d);
        }
    }

    /// Paint one tile; see [`asset_tile`].
    pub(crate) fn tile_frame(
        &self,
        ui: &mut egui::Ui,
        kind: crate::assets::AssetKind,
        picture: TilePicture,
        name: &str,
        selected: bool,
    ) -> egui::Response {
        asset_tile(ui, kind, picture, name, selected)
    }

    /// The shared "New Folder / New Script" submenu, targeting `dir`.
    pub(crate) fn new_asset_menu(&mut self, ui: &mut egui::Ui, dir: &Path) {
        if ui.button("🗀 New Folder").clicked() {
            self.cmd.new_folder_in = Some(dir.to_string_lossy().to_string());
            ui.close();
        }
        if ui.button("🖊 New Lua Script").clicked() {
            self.cmd.new_script_in = Some(dir.to_string_lossy().to_string());
            ui.close();
        }
        if ui.button("◈ New Shader").clicked() {
            self.cmd.new_shader_in = Some(dir.to_string_lossy().to_string());
            ui.close();
        }
        if ui.button("⎙ New Scene").clicked() {
            self.cmd.open_new_scene = true;
            ui.close();
        }
        if ui.button("◎ New Animation Controller").clicked() {
            self.cmd.new_anim_controller = Some(None);
            self.cmd.new_anim_controller_dir = Some(dir.to_string_lossy().to_string());
            ui.close();
        }
    }

    pub(crate) fn asset_node_ui(&mut self, ui: &mut egui::Ui, entries: &[AssetEntry], dir: &Path) {
        // This level's file order — the range for Shift-select.
        let order: Vec<String> = entries
            .iter()
            .filter_map(|e| match e {
                AssetEntry::File { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        for entry in entries {
            match entry {
                AssetEntry::Dir(name, children) => {
                    let child_dir = dir.join(name);
                    let mut header = egui::CollapsingHeader::new(format!("🗀 {name}")).id_salt(name);
                    if self.reveal_is_under(&child_dir) {
                        header = header.open(Some(true));
                    }
                    let header = header.show(ui, |ui| {
                            self.asset_node_ui(ui, children, &child_dir);
                        });
                    // Drop a dragged asset (or the selection) here to move it in,
                    // or a Hierarchy node to save it as a prefab in this folder.
                    let hr = header.header_response.clone();
                    if hr.dnd_hover_payload::<AssetPayload>().is_some() {
                        ui.painter().rect_stroke(
                            hr.rect,
                            2.0,
                            egui::Stroke::new(1.5, ui.visuals().selection.stroke.color),
                            egui::StrokeKind::Outside,
                        );
                    }
                    if let Some(p) = hr.dnd_release_payload::<AssetPayload>() {
                        self.cmd.move_assets =
                            Some((self.move_sources(&p.path), child_dir.clone()));
                    }
                    self.os_file_drop(ui, hr.rect, &child_dir, true);
                    self.node_drop_makes_prefab(ui, &hr, &child_dir);
                    hr.context_menu(|ui| self.folder_menu(ui, &child_dir));
                }
                AssetEntry::File { name, path } => {
                    // A source whose converted model is in place is shown as
                    // that model, below — the pair is one thing.
                    if crate::model_convert::converted_model_of(path).is_some() {
                        continue;
                    }
                    self.asset_file_row(ui, name, path, &order, Some(dir), None);
                }
            }
        }
    }

    /// One file row of the tree (and of tree-view search results, which add
    /// the file's `folder`): select, open, drag and the file menu.
    fn asset_file_row(&mut self, ui: &mut egui::Ui, name: &str, path: &str, order: &[String], dir: Option<&Path>, folder: Option<&str>) {
        // Every asset drags (scene spawn for models/scripts/prefabs;
        // picker-fill for textures/audio/clips/…).
        let selected = self.asset_is_selected(path);
        let (icon, color) = asset_kind_icon(path);
        let grip = "¦";
        // A single widget that senses both click and drag. (The old
        // dnd_drag_source layered a drag-sense interaction over the label,
        // and the drag sense swallowed double-clicks — so a script could
        // only be dragged, never opened.) One click_and_drag widget lets
        // egui tell a tap from a drag cleanly: tap ⏵ select / double-tap
        // ⏵ open; press-and-move ⏵ drag a payload onto the scene or a node.
        // The kind's glyph in the kind's colour, as on the grid's tiles.
        let font = egui::TextStyle::Body.resolve(ui.style());
        let name_color = if selected { ui.visuals().selection.stroke.color } else { ui.visuals().text_color() };
        let mut text = egui::text::LayoutJob::default();
        let fmt = |color| egui::TextFormat { font_id: font.clone(), color, ..Default::default() };
        text.append(&format!("{grip} "), 0.0, fmt(ui.visuals().weak_text_color()));
        text.append(&format!("{icon} "), 0.0, fmt(color));
        text.append(name, 0.0, fmt(name_color));
        if let Some(folder) = folder.filter(|f| !f.is_empty()) {
            text.append(&format!("  {folder}"), 0.0, fmt(ui.visuals().weak_text_color()));
        }
        if let Some(from) = converted_from_label(path) {
            text.append(&format!("  {from}"), 0.0, fmt(ui.visuals().weak_text_color()));
        }
        let resp = ui.add(egui::Label::new(text).selectable(false).sense(egui::Sense::click_and_drag()));
        self.reveal_if_asked(&resp, path);
        resp.dnd_set_drag_payload(AssetPayload { path: path.to_string() });
        if resp.clicked() {
            self.asset_click(ui, path, order);
        }
        if resp.double_clicked() {
            self.asset_open(path);
        }
        resp.context_menu(|ui| self.asset_file_menu(ui, path, dir));
    }

    /// Scroll to `path`'s row or tile when Show in Assets asked for it.
    pub(crate) fn reveal_if_asked(&mut self, resp: &egui::Response, path: &str) {
        if self.asset_browse.reveal.as_deref() == Some(path) {
            resp.scroll_to_me(Some(egui::Align::Center));
            self.asset_browse.reveal = None;
        }
    }

    /// Is a pending reveal inside `dir`? Its folders open so the row is drawn.
    fn reveal_is_under(&self, dir: &Path) -> bool {
        self.asset_browse.reveal.as_deref().is_some_and(|r| Path::new(r).starts_with(dir))
    }

    /// Draw the selected asset's preview: a spinning model/material render (drag to
    /// orbit, scroll to zoom, with spin + zoom controls) or a texture image.
    pub(crate) fn asset_preview_ui(&mut self, ui: &mut egui::Ui) {
        match self.preview.clone() {
            Some(PreviewView::Rendered(id)) => {
                let size = egui::vec2(240.0, 240.0);
                let resp = ui.add(
                    egui::Image::new((id, size))
                        .sense(egui::Sense::click_and_drag())
                        .corner_radius(4.0),
                );
                // Drag to orbit (pauses auto-spin); scroll over the image to zoom.
                if resp.dragged() {
                    *self.preview_spinning = false;
                    *self.preview_spin += resp.drag_delta().x * 0.01;
                }
                let scroll = ui.input(|i| i.smooth_scroll_delta.y);
                if resp.hovered() && scroll != 0.0 {
                    *self.preview_zoom = (*self.preview_zoom * (1.0 - scroll * 0.002)).clamp(0.4, 4.0);
                }
                ui.horizontal(|ui| {
                    ui.toggle_value(self.preview_spinning, "⟲ spin");
                    ui.add(egui::Slider::new(self.preview_zoom, 0.4..=4.0).text("zoom"));
                });
            }
            Some(PreviewView::Image(handle, dims)) => {
                let max = 256.0;
                let (w, h) = (dims[0].max(1) as f32, dims[1].max(1) as f32);
                let s = (max / w.max(h)).min(1.0);
                ui.add(
                    egui::Image::new(&handle)
                        .fit_to_exact_size(egui::vec2(w * s, h * s))
                        .corner_radius(4.0),
                );
                ui.small(format!("{}×{} px", dims[0], dims[1]));
            }
            None => {
                ui.weak("(building preview…)");
            }
        }
    }

    /// Inspector panel for a selected map sidecar (`maps/*.map.ron`): what it
    /// holds, which scene it belongs to, a top-down floor plan, and the one
    /// action that matters — Add to scene.
    pub(crate) fn map_asset_ui(&mut self, ui: &mut egui::Ui, path: &str) {
        // (Re)parse on first look or when the file changed on disk.
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let stale = self
            .map_asset_preview
            .as_ref()
            .is_none_or(|p| p.path != path || p.mtime != mtime);
        if stale {
            *self.map_asset_preview =
                Some(crate::map_edit::map_asset_preview(self.project_root, path));
        }
        let Some(p) = self.map_asset_preview.as_ref() else { return };
        if let Some(err) = &p.error {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("this file could not be read: {err}"),
            );
            return;
        }
        ui.label("map geometry — the blockout shapes a scene's Map tool built");
        // Nothing to place. Say that, rather than falling through to "no scene
        // was found" — which is true of an empty file and is not the reason.
        if p.shapes.is_empty() {
            ui.small(
                "there is nothing in this file — either it holds no shapes, or the ones it \
                 holds belong to nodes their scene has since deleted",
            );
            return;
        }
        match &p.scene {
            Some(s) => {
                ui.small(format!("belongs to {s} — double-click the file to open that scene"));
            }
            None => {
                ui.small("no scene with this name was found — shapes preview at their own origins");
            }
        }
        let (verts, faces) =
            p.shapes.iter().fold((0usize, 0usize), |a, (_, v, f)| (a.0 + v, a.1 + f));
        ui.small(format!(
            "{} shape{} · {verts} verts · {faces} faces",
            p.shapes.len(),
            if p.shapes.len() == 1 { "" } else { "s" },
        ));

        // ---- floor plan: the file's edges from above, in world XZ ----
        if !p.segs.is_empty() {
            let size = egui::vec2(240.0, 240.0);
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
            let (w, h) = (p.max[0] - p.min[0], p.max[1] - p.min[1]);
            let span = w.max(h).max(1e-3);
            let scale = (size.x - 16.0) / span;
            let (cx, cz) = ((p.min[0] + p.max[0]) * 0.5, (p.min[1] + p.max[1]) * 0.5);
            let center = rect.center();
            let to_px = |pt: [f32; 2]| {
                egui::pos2(center.x + (pt[0] - cx) * scale, center.y + (pt[1] - cz) * scale)
            };
            let stroke = egui::Stroke::new(1.0, ui.visuals().selection.stroke.color);
            for (a, b) in &p.segs {
                painter.line_segment([to_px(*a), to_px(*b)], stroke);
            }
            ui.small(format!("top-down · {w:.0}×{h:.0} units"));
        }

        if ui
            .button("▦ Add to scene")
            .on_hover_text(
                "bring these shapes into the open scene as fresh map nodes (grouped, \
                 selected, one undo step) — or just drag the file into the viewport",
            )
            .clicked()
        {
            self.cmd.import_map = Some(path.to_string());
        }
        if !p.shapes.is_empty() {
            ui.add_space(4.0);
            egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                for (name, v, f) in &p.shapes {
                    ui.small(format!("▦ {name} — {v} verts, {f} faces"));
                }
            });
        }
    }

    /// Editable properties for a selected material preset, with a Save back to its
    /// `.ron`. Edits mutate the live preview material, so the sphere updates as you go.
    /// Per-texture sampling controls (filter, wrap, cutout mips), shown when a texture asset is
    /// selected. Changes are recorded on `cmd` and applied (persist + re-register)
    /// after the frame.
    pub(crate) fn texture_settings_ui(&mut self, ui: &mut egui::Ui, path: &str) {
        ui.separator();
        ui.strong("Sampling");
        let mut s = crate::assets::tex_setting(self.texture_settings, self.project_root, path);
        let before = s;
        egui::Grid::new("tex-sampling").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
            ui.label("filter");
            egui::ComboBox::from_id_salt("tex-filter")
                .selected_text(match s.filter {
                    FilterMode::Pixelated => "Pixelated",
                    FilterMode::Smooth => "Smooth",
                    FilterMode::SmoothMipmaps => "Smooth + Mipmaps",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut s.filter, FilterMode::Pixelated, "Pixelated");
                    ui.selectable_value(&mut s.filter, FilterMode::Smooth, "Smooth");
                    ui.selectable_value(&mut s.filter, FilterMode::SmoothMipmaps, "Smooth + Mipmaps");
                });
            ui.end_row();
            ui.label("wrap");
            egui::ComboBox::from_id_salt("tex-wrap")
                .selected_text(match s.wrap {
                    WrapMode::Repeat => "Repeat",
                    WrapMode::Clamp => "Clamp",
                    WrapMode::Mirror => "Mirror",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut s.wrap, WrapMode::Repeat, "Repeat");
                    ui.selectable_value(&mut s.wrap, WrapMode::Clamp, "Clamp");
                    ui.selectable_value(&mut s.wrap, WrapMode::Mirror, "Mirror");
                });
            ui.end_row();
            // Only a mip chain has smaller levels to keep coverage in: shown
            // always, so the grid keeps its shape, and live with mipmaps.
            use crate::assets::CoverageMode;
            ui.label("cutout mips");
            ui.add_enabled_ui(s.filter == FilterMode::SmoothMipmaps, |ui| {
                ui.horizontal(|ui| {
                    let cutoff = match s.alpha_coverage {
                        CoverageMode::Cutoff(c) => c,
                        _ => 0.5,
                    };
                    egui::ComboBox::from_id_salt("tex-coverage")
                        .selected_text(match s.alpha_coverage {
                            CoverageMode::Auto => "Auto",
                            CoverageMode::Off => "Off",
                            CoverageMode::Cutoff(_) => "Cutoff",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut s.alpha_coverage, CoverageMode::Auto, "Auto")
                                .on_hover_text("keep the coverage of a picture whose alpha is only 0 or 255, at the cutoff 0.5");
                            ui.selectable_value(&mut s.alpha_coverage, CoverageMode::Off, "Off")
                                .on_hover_text("plain mips: alpha averages down as it always did");
                            ui.selectable_value(&mut s.alpha_coverage, CoverageMode::Cutoff(cutoff), "Cutoff")
                                .on_hover_text("keep any picture's coverage, soft alpha included, at the cutoff of the material that draws it");
                        });
                    if let CoverageMode::Cutoff(c) = &mut s.alpha_coverage {
                        ui.add(egui::DragValue::new(c).range(0.01..=1.0).speed(0.01).max_decimals(2))
                            .on_hover_text("the material's alpha cutoff: the far mips keep as many pixels above it as the full picture has");
                    }
                });
            });
            ui.end_row();
        });
        ui.small("Pixelated = crisp · Smooth = bilinear · +Mipmaps = no shimmer at distance.");
        ui.small("Cutout mips keep hair, leaves and fences from thinning out at a distance.");

        // ---- Spritesheet slicing -------------------------------------------
        ui.separator();
        ui.strong("Spritesheet");
        ui.small("Split this texture into a grid of cells. A UI image OR a mesh's \
                  Material can then show one cell — animate the cell index for sprite \
                  animation.");
        let (mut cols, mut rows) = (s.sheet_cols.max(1), s.sheet_rows.max(1));
        ui.horizontal(|ui| {
            ui.label("columns");
            ui.add(egui::DragValue::new(&mut cols).range(1..=64));
            ui.label("rows");
            ui.add(egui::DragValue::new(&mut rows).range(1..=64));
            if ui.button("reset").on_hover_text("back to a single image").clicked() {
                cols = 1;
                rows = 1;
            }
        });
        // Non-1 grids persist; 1×1 stores 0 (the "no sheet" sentinel).
        s.sheet_cols = if cols > 1 || rows > 1 { cols } else { 0 };
        s.sheet_rows = if cols > 1 || rows > 1 { rows } else { 0 };
        // Preview: the texture with cell grid lines, and the cell count.
        if cols * rows > 1
            && let Some(crate::PreviewView::Image(handle, dims)) = &self.preview
        {
            let max = 200.0;
            let (w, h) = (dims[0].max(1) as f32, dims[1].max(1) as f32);
            let sc = (max / w.max(h)).min(1.0);
            let size = egui::vec2(w * sc, h * sc);
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            egui::Image::new(handle).paint_at(ui, rect);
            let p = ui.painter_at(rect);
            let stroke = egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 220, 80, 180));
            for c in 1..cols {
                let x = rect.left() + rect.width() * c as f32 / cols as f32;
                p.line_segment([egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())], stroke);
            }
            for r in 1..rows {
                let y = rect.top() + rect.height() * r as f32 / rows as f32;
                p.line_segment([egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)], stroke);
            }
            ui.small(format!("{}×{} = {} cells (indexed row-major, 0..{})", cols, rows, cols * rows, cols * rows - 1));
        }
        if s != before {
            self.cmd.set_texture_setting = Some((path.to_string(), s));
        }
    }

    pub(crate) fn material_asset_ui(&mut self, ui: &mut egui::Ui, path: &str) {
        let Some((mpath, mat)) = self.preview_material.as_mut() else { return };
        if mpath != path {
            return;
        }
        let stem = Path::new(path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        // How many things follow it right now, so the reach of an edit is
        // known before it is made.
        let link = crate::material_bank::bank_link(&stem);
        let follows = |m: &floptle_core::Material| m.source.as_deref() == Some(link.as_str());
        let users = self.world.query::<floptle_core::Material>().filter(|(_, m)| follows(m)).count()
            + self
                .world
                .query::<floptle_core::ObjectMaterials>()
                .map(|(_, om)| om.0.values().filter(|m| follows(m)).count())
                .sum::<usize>();
        ui.separator();
        ui.colored_label(egui::Color32::from_rgb(245, 160, 80), format!("↔ Project material · {stem}"));
        ui.small(match users {
            0 => "Nothing in this scene uses it yet. Changes save to the file as you make them.".to_string(),
            1 => "Used once in this scene. Changes save to the file and apply as you make them.".to_string(),
            n => format!("Used {n} times in this scene. Changes save to the file and apply everywhere as you make them."),
        });
        ui.separator();
        let r = crate::inspector::material_core_ui(
            ui,
            mat,
            self.asset_tree,
            self.project_root,
            self.flsl_cache,
            self.sdf_cache,
            self.texture_settings,
        );
        self.cmd.open_shader_graph = r.open_shader.or(self.cmd.open_shader_graph.take());
        if r.changed && !stem.is_empty() {
            self.cmd.bank_store = Some((stem, MaterialDoc::from_material(mat)));
        }
    }
}

/// What an asset tile shows above its name.
pub(crate) enum TilePicture {
    /// The kind's glyph.
    Glyph,
    /// The image itself (a texture's thumbnail).
    Image(egui::TextureHandle),
    /// A material: its colour, and its texture when it has one.
    Swatch { color: [f32; 3], tex: Option<egui::TextureHandle> },
}

/// A material swatch: a disc of the material's colour, or its texture tinted
/// by it, with a soft highlight so it reads as a surface rather than a dot.
pub(crate) fn paint_swatch(
    p: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    color: [f32; 3],
    tex: Option<&egui::TextureHandle>,
) {
    let tint = egui::Color32::from_rgb(
        (color[0].clamp(0.0, 1.0) * 255.0) as u8,
        (color[1].clamp(0.0, 1.0) * 255.0) as u8,
        (color[2].clamp(0.0, 1.0) * 255.0) as u8,
    );
    p.circle_filled(center, radius + 1.5, egui::Color32::from_black_alpha(120));
    match tex {
        Some(t) => {
            let rect = egui::Rect::from_center_size(center, egui::vec2(radius * 2.0, radius * 2.0));
            p.add(egui::Shape::Rect(
                egui::epaint::RectShape::filled(rect, radius, tint).with_texture(
                    t.id(),
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                ),
            ));
        }
        None => {
            p.circle_filled(center, radius, tint);
        }
    }
    p.circle_filled(center + egui::vec2(-radius * 0.35, -radius * 0.35), radius * 0.28, egui::Color32::from_white_alpha(55));
}

/// Paint one tile — a picture over the name, in its kind's colour — and
/// return its click_and_drag response. Highlights when `selected`.
///
/// The kind's colour is on the whole tile, faintly, and as a band across
/// its top, with the kind's name under the file's: a folder of mixed
/// assets sorts itself by eye.
pub(crate) fn asset_tile(
    ui: &mut egui::Ui,
    kind: crate::assets::AssetKind,
    picture: TilePicture,
    name: &str,
    selected: bool,
) -> egui::Response {
    let size = egui::vec2(92.0, 100.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    let p = ui.painter_at(rect);
    let card = rect.shrink(2.0);
    let base = if resp.hovered() { ui.visuals().widgets.hovered.bg_fill } else { ui.visuals().faint_bg_color };
    p.rect_filled(card, 6.0, base);
    p.rect_filled(card, 6.0, kind.color.gamma_multiply(if resp.hovered() { 0.16 } else { 0.09 }));
    let band = egui::Rect::from_min_size(card.min, egui::vec2(card.width(), 3.0));
    p.rect_filled(band, egui::CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 }, kind.color);
    if selected {
        p.rect_filled(card, 6.0, ui.visuals().selection.bg_fill.gamma_multiply(0.35));
        p.rect_stroke(card, 6.0, egui::Stroke::new(1.5, ui.visuals().selection.stroke.color), egui::StrokeKind::Inside);
    }

    // The picture, in the upper part.
    let art = egui::Rect::from_center_size(egui::pos2(rect.center().x, rect.top() + 33.0), egui::vec2(60.0, 50.0));
    match picture {
        TilePicture::Image(tex) => {
            let [w, h] = tex.size();
            let scale = (art.width() / w as f32).min(art.height() / h as f32);
            let fit = egui::Rect::from_center_size(art.center(), egui::vec2(w as f32, h as f32) * scale);
            p.rect_filled(fit.expand(1.0), 2.0, egui::Color32::from_black_alpha(90));
            p.image(tex.id(), fit, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
        }
        TilePicture::Swatch { color, tex } => paint_swatch(&p, art.center(), 22.0, color, tex.as_ref()),
        TilePicture::Glyph => {
            p.text(art.center(), egui::Align2::CENTER_CENTER, kind.glyph, egui::FontId::proportional(30.0), kind.color);
        }
    }

    // Name — one line, cut with an ellipsis at the tile's own width — then
    // the kind in its colour.
    let mut job = egui::text::LayoutJob::single_section(
        name.to_string(),
        egui::TextFormat { font_id: egui::FontId::proportional(11.0), color: ui.visuals().text_color(), ..Default::default() },
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(card.width() - 10.0);
    job.halign = egui::Align::Center;
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    p.galley(egui::pos2(rect.center().x, rect.bottom() - 34.0), galley, ui.visuals().text_color());
    if !kind.label.is_empty() {
        p.text(
            egui::pos2(rect.center().x, rect.bottom() - 12.0),
            egui::Align2::CENTER_CENTER,
            kind.label.to_uppercase(),
            egui::FontId::proportional(9.0),
            kind.color,
        );
    }
    resp.on_hover_text(name)
}

/// "⇄ from crate.fbx" for a model converted from a source beside it, which
/// the Assets panel shows in the source's place.
fn converted_from_label(path: &str) -> Option<String> {
    let src = crate::model_convert::source_of_model(path)?;
    Some(format!("⇄ from {}", src.file_name()?.to_string_lossy()))
}
