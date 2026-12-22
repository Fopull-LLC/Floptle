//! Project glue for the 🖼 Image tab: open, save, export — and the piece that
//! makes the whole feature worth building, **texture invalidation**.
//!
//! ## Why invalidation needed writing at all
//!
//! `ensure_texture` caches an upload by path + sampling setting and never looks
//! at the file again (`project.rs`). Rewriting a PNG on disk therefore changed
//! nothing on screen until the project was reloaded — so "draw on the left,
//! watch the mesh change on the right" was not a matter of wiring up an existing
//! mechanism, it needed one. There are two halves, and both are here:
//!
//! - **Push** — [`Editor::invalidate_texture`], called the instant the editor
//!   writes a PNG. Exact, free, no polling.
//! - **Poll** — [`Editor::poll_texture_hot_reload`], an mtime check over the
//!   textures that are actually resident. This is the house mtime pattern
//!   (`shaders.rs`, `prefab.rs`, `input_actions.rs`) and it means **Aseprite and
//!   Krita hot-reload too** — a real win for artists who won't switch tools.

use std::path::{Path, PathBuf};
use std::time::Duration;

use floptle_core::time::Instant;

use floptle_image::doc::{Image, Mode};
use floptle_image::{io as fio, Palette};

use crate::assets::FilterMode;
use crate::image_edit::{ImageEditState, NewForm};
use crate::image_ui::ImageExport;
use crate::Editor;

/// How often the mtime poll actually stats files.
const POLL_EVERY: Duration = Duration::from_millis(500);

/// How often a build run from the editor (`floptle play`) looks at the files
/// it hot-reloads: textures, and Aseprite sources. Still live, for whoever
/// edits art while their game runs, at a pace a game that is only being
/// played does not feel; the editor's own panels keep their quicker one.
pub(crate) const PLAY_POLL_EVERY: Duration = Duration::from_secs(2);
/// The quiet gap after an edit before a `Live` document re-exports its PNG.
const LIVE_DEBOUNCE: Duration = Duration::from_millis(250);

/// True for a path the Image tab can open (an image, or a document).
pub(crate) fn is_image_doc(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(&format!(".{}", fio::DOC_EXT))
}

/// Read `.floptle/palettes/*.gpl|*.hex` on top of the built-ins.
pub(crate) fn load_palettes(project_root: &Path) -> Vec<Palette> {
    let mut out = floptle_image::palette::builtin();
    let dir = project_root.join(".floptle").join("palettes");
    let Ok(rd) = std::fs::read_dir(&dir) else { return out };
    let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    files.sort();
    for f in files {
        // Guessed by content, like every other loader in the engine.
        if let Ok(text) = std::fs::read_to_string(&f)
            && let Some(mut p) = Palette::parse(&text)
        {
            if p.name.is_empty() || p.name == "palette" {
                p.name = f.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or(p.name);
            }
            out.retain(|q| q.name != p.name);
            out.push(p);
        }
    }
    out
}

impl Editor {
    /// The folder new images land in.
    pub(crate) fn image_dir(&self) -> PathBuf {
        self.project_root.join("textures")
    }

    /// Drop every registry entry that resolves to `file`, so the next
    /// `ensure_texture` re-uploads from disk. The registry is keyed by the ref as
    /// written (project-relative, usually), so matching has to go through
    /// `resolve_asset_path` rather than comparing strings.
    pub(crate) fn invalidate_texture(&mut self, file: &Path) {
        let target = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
        let keys: Vec<String> = self
            .texture_registry
            .keys()
            .filter(|k| !crate::runtime_textures::names_no_file(k))
            .filter(|k| {
                let p = crate::project::resolve_asset_path(&self.project_root, k);
                p.canonicalize().unwrap_or(p) == target
            })
            .cloned()
            .collect();
        for k in keys {
            self.texture_registry.remove(&k);
            self.texture_registry_setting.remove(&k);
            self.texture_mtime.remove(&k);
        }
    }

    /// How long the asset polls wait between looks: `editor`, theirs in the
    /// editor, or [`PLAY_POLL_EVERY`] in a build, whichever is longer.
    pub(crate) fn asset_poll_every(&self, editor: Duration) -> Duration {
        if self.player_mode { editor.max(PLAY_POLL_EVERY) } else { editor }
    }

    /// mtime poll over resident textures — an external save (Aseprite, Krita, a
    /// build script) reloads without anyone pressing anything.
    pub(crate) fn poll_texture_hot_reload(&mut self) {
        let now = Instant::now();
        if self.texture_poll_at.is_some_and(|t| now.duration_since(t) < self.asset_poll_every(POLL_EVERY)) {
            return;
        }
        self.texture_poll_at = Some(now);
        let keys: Vec<String> =
            self.texture_registry.keys().filter(|k| !crate::runtime_textures::names_no_file(k)).cloned().collect();
        let mut stale = Vec::new();
        for k in keys {
            let file = crate::project::resolve_asset_path(&self.project_root, &k);
            let Ok(m) = std::fs::metadata(&file).and_then(|m| m.modified()) else { continue };
            match self.texture_mtime.get(&k) {
                Some(prev) if *prev != m => stale.push((k, m)),
                Some(_) => {}
                None => {
                    self.texture_mtime.insert(k, m);
                }
            }
        }
        for (k, m) in stale {
            self.texture_registry.remove(&k);
            self.texture_registry_setting.remove(&k);
            self.texture_load_warned.remove(&k);
            self.texture_mtime.insert(k.clone(), m);
            log::info!("texture {k} changed on disk — reloading");
        }
    }

    // --- open / new ---------------------------------------------------------

    /// The picture node `e` draws: its Material's texture (a sprite, a part
    /// of a rigged character, a sheet whose cell it shows, a mesh), as the
    /// reference is written.
    pub(crate) fn picture_of(&self, e: floptle_core::Entity) -> Option<String> {
        self.world
            .get::<floptle_core::Material>(e)
            .and_then(|m| m.texture.clone())
            .filter(|t| !t.trim().is_empty() && !crate::runtime_textures::names_no_file(t))
    }

    /// Alt-click in the Scene view, in Play too: select the node under
    /// `cursor` and open the picture it draws in the Image tab. A vector
    /// picture opens as its shapes; saved, it reloads in the scene and the
    /// running game. `false` when nothing with a picture is under the
    /// cursor, so the click does what a click does.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn open_picture_under(&mut self, cursor: floptle_core::math::Vec2) -> bool {
        let Some(e) = self.pick(cursor) else { return false };
        self.open_picture_of(e)
    }

    /// Alt-click in the Game view (docked or fullscreen, in Play too): the
    /// same as [`Self::open_picture_under`], picked through the game's own
    /// camera. `false` when nothing with a picture is under the cursor.
    pub(crate) fn open_picture_in_game(&mut self, cursor: floptle_core::math::Vec2) -> bool {
        let Some(e) = self.pick_in_game(cursor) else { return false };
        self.open_picture_of(e)
    }

    /// Select `e` and open the picture it draws in the Image tab; `false`,
    /// changing nothing, when it draws none.
    pub(crate) fn open_picture_of(&mut self, e: floptle_core::Entity) -> bool {
        let Some(picture) = self.picture_of(e) else { return false };
        self.select_single(e);
        let path = self.resolve_asset_path(&picture).to_string_lossy().to_string();
        self.open_image_doc(&path);
        true
    }

    /// Open any image (or `.flimg`) in the 🖼 Image tab. A bare PNG is wrapped in
    /// a one-layer document; a PNG with a sibling `.flimg` opens the document.
    pub(crate) fn open_image_doc(&mut self, path: &str) {
        let file = self.resolve_asset_path(path);
        // Already open? Switch to it rather than reloading — reloading would
        // throw away that document's undo stack and any unsaved work in it,
        // which is the exact opposite of what double-clicking a thumbnail means.
        let doc_path_for_file = fio::doc_path_for(&file);
        if self.image.path.as_deref() == Some(doc_path_for_file.as_path()) {
            self.focus_image_tab();
            return;
        }
        if let Some(i) =
            self.image_stash.iter().position(|s| s.path.as_deref() == Some(doc_path_for_file.as_path()))
        {
            self.activate_image_doc(i);
            self.focus_image_tab();
            return;
        }
        // A live document is parked, not discarded. Refusing the open ("save
        // it, or repeat that to discard") would make a document you cannot save
        // yet — because it has no name — a document you cannot leave.
        self.park_image_doc();
        // A bare SVG opens as shapes; say what it could not bring along. So
        // does one changed since its document was saved (in another editor,
        // say): the document beside it is the older picture.
        let newer = |a: &Path, b: &Path| -> bool {
            let m = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            matches!((m(a), m(b)), (Some(x), Some(y)) if x > y)
        };
        let doc_file = fio::doc_path_for(&file);
        let svg = fio::is_svg(&file) && (!doc_file.is_file() || newer(&file, &doc_file));
        let opened = if svg {
            match fio::import_svg_file(&file) {
                Ok(i) => {
                    if i.kept > 0 {
                        self.console.push(
                            floptle_script::LogLevel::Debug,
                            format!(
                                "🖼 {}: {} part(s) the shape tools cannot edit (masks, filters, patterns, dashes, text, pictures) \
                                 are kept as written, each on a locked layer, and saved back unchanged",
                                file.display(),
                                i.kept
                            ),
                            None,
                        );
                    }
                    if !i.simplified.is_empty() {
                        self.console.push(
                            floptle_script::LogLevel::Warn,
                            format!(
                                "🖼 {} opened without its {} — saving rewrites the SVG without them",
                                file.display(),
                                i.simplified.join(", ")
                            ),
                            None,
                        );
                    }
                    Some(i.image)
                }
                Err(e) => {
                    self.console.push(floptle_script::LogLevel::Error, format!("🖼 could not read {}: {e}", file.display()), None);
                    None
                }
            }
        } else {
            fio::open_any(&file, Mode::Painterly)
        };
        let Some(doc) = opened else {
            let why = if is_image_doc(&file.to_string_lossy()) {
                "the .flimg is from a different format version (refused rather than misread)"
            } else {
                "not an image this engine can decode"
            };
            self.console.push(
                floptle_script::LogLevel::Error,
                format!("🖼 could not open {} — {why}", file.display()),
                None,
            );
            self.image.toast("could not open that image — see the Console");
            return;
        };
        // The document path is always the `.flimg`, even when a PNG was opened —
        // saving then creates the document beside the image it came from.
        let doc_path = fio::doc_path_for(&file);
        let mtime = std::fs::metadata(&doc_path).and_then(|m| m.modified()).ok();
        let existed = doc_path.is_file();
        self.image.adopt(doc, Some(doc_path.clone()), mtime);
        // Seed the tab's mode from the texture's import setting, so a texture
        // marked Pixelated opens as pixel art without anyone choosing.
        let rel = crate::assets::asset_rel_path(&file.to_string_lossy(), &self.project_root);
        if !existed
            && !svg
            && crate::assets::tex_setting(&self.texture_settings, &self.project_root, &rel).filter
                != FilterMode::Pixelated
            && let Some(d) = self.image.doc.as_mut()
        {
            d.mode = Mode::Painterly;
            self.image.brush = crate::image_edit::default_brush_for(Mode::Painterly);
        }
        self.image.toast(if existed && svg {
            "opened from the .svg, newer than its document"
        } else if existed {
            "document opened"
        } else if svg {
            "opened as shapes — saving writes the .svg and a .flimg beside it"
        } else {
            "opened as a one-layer document"
        });
        self.focus_image_tab();
    }

    /// Create a fresh document from the New dialog (unsaved until you save it).
    pub(crate) fn new_image_doc(&mut self, form: &NewForm) {
        self.park_image_doc();
        let mut doc = Image::new(form.w, form.h, form.mode);
        if form.mode == Mode::Vector {
            // A vector drawing starts as shapes, with no pixel layer at all:
            // what it saves is an SVG, sharp at every size.
            let mut l = floptle_image::doc::Layer::vector("Shapes");
            if form.background {
                let mut bg = floptle_image::vector::VPath::rect(0.0, 0.0, form.w as f32, form.h as f32);
                bg.fill = Some(floptle_image::vector::Paint::Solid([255, 255, 255, 255]));
                l.kind = floptle_image::doc::LayerKind::Vector { paths: vec![bg] };
            }
            doc.layers = vec![l];
        } else if form.background
            && let Some(g) = doc.layers[0].grid_mut(0)
        {
            g.fill([255, 255, 255, 255]);
            doc.layers[0].name = "Background".into();
        }
        let vector = doc.mode == Mode::Vector;
        self.image.adopt(doc, None, None);
        self.image.toast(if vector {
            "new vector drawing — Save writes the .flimg and the .svg"
        } else {
            "new image — Save writes the .flimg and the .png"
        });
        self.focus_image_tab();
    }

    // --- the OS clipboard's image side --------------------------------------

    /// Pull an image off the OS clipboard into the 🖼 tab's own clipboard, so
    /// the next paste places it.
    ///
    /// The 🖼 tab already had a clipboard; it was fed only by its own
    /// copy/cut. That makes the obvious workflow — find a reference in a
    /// browser, copy it, paste it into the thing you are drawing — impossible,
    /// and the workaround (save to disk, import, delete the file) is enough
    /// friction that people stop trying.
    ///
    /// `arboard` is opened per call rather than held: an X11/Wayland clipboard
    /// connection that lives for the session is a connection that goes stale
    /// when the compositor restarts, and this runs on a keypress.
    ///
    /// Returns whether anything was found.
    pub(crate) fn clipboard_image_into_tab(&mut self) -> bool {
        let img = match arboard::Clipboard::new().and_then(|mut c| c.get_image()) {
            Ok(i) => i,
            Err(_) => return false,
        };
        let (w, h) = (img.width as u32, img.height as u32);
        if w == 0 || h == 0 {
            return false;
        }
        // arboard hands back straight RGBA8, which is what the tab's clipboard
        // is — but a clipboard image can be enormous (a 4K screenshot), and a
        // paste is a transform gesture over a document that may be 32×32. It is
        // pasted whole and the gesture scales it; refusing at a size would be
        // worse, because the reference you wanted is the one that is too big.
        let px: Vec<u8> = img.bytes.into_owned();
        if px.len() as u32 != w * h * 4 {
            return false;
        }
        self.image.clip = Some((px, w, h));
        true
    }

    /// Paste whatever is on the OS clipboard, falling back to the tab's own
    /// clipboard when the OS has no image on it.
    ///
    /// OS first, because that is what "paste" means everywhere else: the most
    /// recent copy wins, and a copy made in another application is still a copy.
    pub(crate) fn image_paste(&mut self) {
        let from_os = self.clipboard_image_into_tab();
        if !self.image.paste() && from_os {
            // `paste` said no for its own reasons (no unlocked pixel layer) and
            // has already said which.
        }
    }

    /// Put the 🖼 tab's clipboard on the OS clipboard as an image, so a copy
    /// here can be pasted into another application.
    pub(crate) fn image_clip_to_os(&mut self) {
        let Some((px, w, h)) = self.image.clip.clone() else { return };
        let img = arboard::ImageData {
            width: w as usize,
            height: h as usize,
            bytes: std::borrow::Cow::Owned(px),
        };
        if let Ok(mut c) = arboard::Clipboard::new() {
            let _ = c.set_image(img);
        }
    }

    /// Make a new document out of whatever image is on the OS clipboard.
    ///
    /// The other half of "paste an image in": sometimes the clipboard is the
    /// thing you want to work on, and pasting it into a document you had to
    /// invent the size of first is the long way round.
    pub(crate) fn new_image_from_clipboard(&mut self) {
        if !self.clipboard_image_into_tab() {
            self.image.toast("no image on the clipboard");
            return;
        }
        let Some((px, w, h)) = self.image.clip.clone() else { return };
        self.park_image_doc();
        let mut doc = Image::new(w, h, Mode::Painterly);
        if let Some(g) = doc.layers[0].grid_mut(0) {
            for y in 0..h {
                for x in 0..w {
                    let i = ((y * w + x) * 4) as usize;
                    if let Some(c) = px.get(i..i + 4) {
                        g.set(x as i64, y as i64, [c[0], c[1], c[2], c[3]]);
                    }
                }
            }
        }
        doc.layers[0].name = "Pasted".into();
        self.image.adopt(doc, None, None);
        self.image.toast(format!("pasted {w}×{h} from the clipboard — Save gives it a name"));
        self.focus_image_tab();
    }

    // --- several documents at once ------------------------------------------
    //
    // The 🖼 tab holds one live `ImageEditState` and a stash of parked ones.
    // Switching documents swaps a stash entry with the live state, carrying the
    // tab-level things (palettes, clipboard, tool, brush) across.
    //
    // Why a stash rather than splitting `ImageEditState` into per-document and
    // shared halves: the split already exists and is already tested — it is what
    // `close()` preserves — and a state that is a document, whole, cannot get a
    // document's undo stack attached to another document's pixels. Every gesture,
    // filter, selection and undo entry in the tab reads `self.image` and needs no
    // idea that any of this is happening.

    /// Move the live document into the stash, leaving the tab empty.
    ///
    /// A no-op when nothing is open. **Never discards** — that is the point.
    pub(crate) fn park_image_doc(&mut self) {
        if self.image.doc.is_none() {
            return;
        }
        let mut parked = ImageEditState::default();
        std::mem::swap(&mut parked, &mut self.image);
        self.image.take_tab_state(&mut parked);
        self.image_stash.push(parked);
    }

    /// Make stash entry `i` the live document, parking whatever was live.
    pub(crate) fn activate_image_doc(&mut self, i: usize) {
        if i >= self.image_stash.len() {
            return;
        }
        let mut next = self.image_stash.remove(i);
        // Park the current one first, so the tab strip keeps a stable order and
        // an accidental double-activate cannot drop a document on the floor.
        if self.image.doc.is_some() {
            let mut parked = ImageEditState::default();
            std::mem::swap(&mut parked, &mut self.image);
            next.take_tab_state(&mut parked);
            self.image_stash.insert(i.min(self.image_stash.len()), parked);
        } else {
            let mut empty = std::mem::take(&mut self.image);
            next.take_tab_state(&mut empty);
        }
        self.image = next;
    }

    /// Close a document by stash index (or `None` for the live one).
    ///
    /// Dirty documents route through the confirm; clean ones just go.
    pub(crate) fn close_image_doc(&mut self, which: Option<usize>) {
        let dirty = match which {
            None => self.image.dirty && self.image.doc.is_some(),
            Some(i) => self.image_stash.get(i).is_some_and(|s| s.dirty),
        };
        if dirty {
            self.image_close_confirm = Some(which);
            return;
        }
        self.discard_image_doc(which);
    }

    /// Drop a document without asking — the "Discard" arm of the confirm, and
    /// the path a clean close takes.
    pub(crate) fn discard_image_doc(&mut self, which: Option<usize>) {
        match which {
            Some(i) if i < self.image_stash.len() => {
                self.image_stash.remove(i);
            }
            Some(_) => {}
            None => {
                self.image.close();
                // Closing the live document promotes the most recent parked one,
                // so a tab strip with three files in it does not go blank
                // because you shut one of them.
                if !self.image_stash.is_empty() {
                    let last = self.image_stash.len() - 1;
                    self.activate_image_doc(last);
                }
            }
        }
    }

    pub(crate) fn focus_image_tab(&mut self) {
        if let Some(dock) = self.dock_state.as_mut() {
            crate::dock::focus_image_tab(dock);
        }
    }

    // --- save / export -------------------------------------------------------

    /// Save the open document: the `.flimg` **and** the flattened `.png` beside
    /// it, then invalidate so every material using that PNG re-uploads.
    pub(crate) fn save_image_doc(&mut self) {
        let Some(doc) = self.image.doc.clone() else { return };
        let Some(path) = self.image.path.clone() else {
            // No path yet — ask for a name instead of inventing one.
            self.image.save_name = Some("untitled".into());
            return;
        };
        let fresh = !path.is_file() || !fio::artifact_path_for(&path, &doc).is_file();
        // Nothing changed since it was opened: the document is written, so it
        // has a home, but the picture is left as it is. Saving a file you only
        // looked at must not rewrite it.
        let artifact = fio::artifact_path_for(&path, &doc);
        if !self.image.dirty && artifact.is_file() {
            match fio::save_document_only(&path, &doc) {
                Ok(()) => {
                    self.image.mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                    self.image.toast(format!("{} is unchanged", short_name(&artifact)));
                }
                Err(e) => self.console.push(floptle_script::LogLevel::Error, format!("🖼 save failed: {e}"), None),
            }
            return;
        }
        match fio::save_document(&path, &doc) {
            Ok(png) => {
                self.image.dirty = false;
                self.image.png_dirty = false;
                self.image.mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                self.after_png_written(&png, &doc);
                self.image.toast(format!("saved {}", short_name(&png)));
                // Only a new file changes the tree; a rescan per save would walk
                // the whole project every time you pressed Ctrl+S.
                if fresh {
                    self.asset_tree = crate::assets::build_assets(&self.project_root);
                }
            }
            Err(e) => {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("🖼 save failed: {e}"),
                    None,
                );
                self.image.toast("save failed — see the Console");
            }
        }
    }

    /// Save under a new name inside `textures/`.
    pub(crate) fn save_image_doc_as(&mut self, name: &str) {
        let dir = self.image_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.{}", fio::DOC_EXT));
        self.image.path = Some(path);
        self.save_image_doc();
    }

    /// The shared tail of every PNG write: register the import settings the
    /// document implies, invalidate the GPU copy, and remember the new mtime so
    /// the poll doesn't immediately "detect" our own write.
    fn after_png_written(&mut self, png: &Path, doc: &Image) {
        let rel = crate::assets::asset_rel_path(&png.to_string_lossy(), &self.project_root);
        // A new pixel document exports Pixelated, so a 32² sprite is crisp on the
        // mesh without anyone knowing there was a setting to find.
        let want_filter = match doc.mode {
            Mode::Pixel => FilterMode::Pixelated,
            _ => FilterMode::SmoothMipmaps,
        };
        if !self.texture_settings.contains_key(&rel) {
            let entry = self.texture_settings.entry(rel.clone()).or_default();
            entry.filter = want_filter;
            self.save_texture_settings();
        }
        self.invalidate_texture(png);
        if let Ok(m) = std::fs::metadata(png).and_then(|m| m.modified()) {
            self.texture_mtime.insert(rel, m);
        }
    }

    /// The Live loop: re-export the PNG in the quiet moments so the Scene view
    /// tracks the brush. Never mid-stroke, never more than every 250 ms.
    pub(crate) fn step_image_live(&mut self) {
        if !self.image.live || !self.image.png_dirty || self.image.busy() {
            return;
        }
        let (Some(path), Some(doc)) = (self.image.path.clone(), self.image.doc.clone()) else {
            return;
        };
        let now = Instant::now();
        if self.image.last_live.is_some_and(|t| now.duration_since(t) < LIVE_DEBOUNCE) {
            return;
        }
        self.image.last_live = Some(now);
        // only the PNG: re-encoding every layer into the .flimg four times a
        // second would be felt in the brush. Ctrl+S still writes the document.
        let png = floptle_image::io::artifact_path_for(&path, &doc);
        let fresh = !png.is_file();
        let written = if doc.mode == Mode::Vector {
            floptle_vfs::write(&png, floptle_image::svg::export(&doc, self.image.frame).into_bytes())
        } else {
            let flat = floptle_image::composite::flatten(&doc, self.image.frame);
            floptle_image::io::save_png(&png, &flat, doc.w, doc.h)
        };
        if written.is_ok() {
            self.image.png_dirty = false;
            self.after_png_written(&png, &doc);
            if fresh {
                self.asset_tree = crate::assets::build_assets(&self.project_root);
            }
        }
    }

    /// Anything the File ▸ Export menu can write.
    pub(crate) fn export_image(&mut self, what: ImageExport) {
        let Some(doc) = self.image.doc.clone() else { return };
        let frame = self.image.frame;
        let stem = self
            .image
            .path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "untitled".into());
        let dir = self
            .image
            .path
            .as_ref()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| self.image_dir());
        let _ = std::fs::create_dir_all(&dir);

        let written = match what {
            ImageExport::Png => {
                let px = floptle_image::composite::flatten(&doc, frame);
                let out = dir.join(format!("{stem}.png"));
                fio::save_png(&out, &px, doc.w, doc.h).ok().map(|_| out)
            }
            ImageExport::Layer => {
                let px = floptle_image::composite::layer_only(&doc, doc.active, frame);
                let name = doc
                    .layers
                    .get(doc.active)
                    .map(|l| sanitize(&l.name))
                    .unwrap_or_else(|| "layer".into());
                let out = dir.join(format!("{stem}_{name}.png"));
                fio::save_png(&out, &px, doc.w, doc.h).ok().map(|_| out)
            }
            ImageExport::Selection => {
                let Some(sel) = doc.selection.as_ref() else { return };
                let b = sel.selected_bounds();
                if b.is_empty() {
                    return;
                }
                let flat = floptle_image::composite::flatten(&doc, frame);
                let mut px = vec![0u8; b.w as usize * b.h as usize * 4];
                for y in 0..b.h as i32 {
                    for x in 0..b.w as i32 {
                        let (sx, sy) = (b.x + x, b.y + y);
                        let so = (sy as usize * doc.w as usize + sx as usize) * 4;
                        let o = (y as usize * b.w as usize + x as usize) * 4;
                        let k = sel.at(sx, sy);
                        px[o] = flat[so];
                        px[o + 1] = flat[so + 1];
                        px[o + 2] = flat[so + 2];
                        px[o + 3] = floptle_image::u8c(flat[so + 3] as f32 * k);
                    }
                }
                let out = dir.join(format!("{stem}_crop.png"));
                fio::save_png(&out, &px, b.w, b.h).ok().map(|_| out)
            }
            ImageExport::Sheet => {
                let frames: Vec<Vec<u8>> =
                    (0..doc.frames).map(|f| floptle_image::composite::flatten(&doc, f)).collect();
                let cols = (self.image.sheet_cols > 0).then_some(self.image.sheet_cols);
                let sheet = floptle_image::sheet::pack(&frames, doc.w, doc.h, cols);
                let out = dir.join(format!("{stem}_sheet.png"));
                let ok = fio::save_png(&out, &sheet.pixels, sheet.w, sheet.h).is_ok();
                if ok {
                    // §5.2: the packer's grid must be the grid the engine reads,
                    // so write cols/rows into the texture's import settings.
                    let rel =
                        crate::assets::asset_rel_path(&out.to_string_lossy(), &self.project_root);
                    let e = self.texture_settings.entry(rel).or_default();
                    e.sheet_cols = sheet.cols;
                    e.sheet_rows = sheet.rows;
                    // Smooth, never SmoothMipmaps: a mipmapped sheet bleeds
                    // neighbouring cells into each other at distance.
                    e.filter = match doc.mode {
                        Mode::Pixel => FilterMode::Pixelated,
                        _ => FilterMode::Smooth,
                    };
                    self.save_texture_settings();
                    let clips = self.write_sheet_clips(&doc, &dir, &stem, &out, sheet.cols, sheet.rows);
                    self.image.toast(format!(
                        "sheet {}×{} cells and {} — grid written to .floptle/textures.ron",
                        sheet.cols,
                        sheet.rows,
                        match clips.len() {
                            0 => "no clips".to_string(),
                            1 => format!("the clip {}", clips[0]),
                            n => format!("{n} clips"),
                        }
                    ));
                }
                ok.then_some(out)
            }
            ImageExport::Gif => {
                let frames: Vec<Vec<u8>> =
                    (0..doc.frames).map(|f| floptle_image::composite::flatten(&doc, f)).collect();
                let out = dir.join(format!("{stem}.gif"));
                floptle_image::sheet::encode_gif(&frames, doc.w, doc.h, doc.fps)
                    .and_then(|b| std::fs::write(&out, b).ok())
                    .map(|_| out)
            }
        };
        match written {
            Some(p) => {
                self.after_png_written(&p, &doc);
                if !matches!(what, ImageExport::Sheet) {
                    self.image.toast(format!("exported {}", short_name(&p)));
                }
                self.asset_tree = crate::assets::build_assets(&self.project_root);
            }
            None => {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    "🖼 export failed".into(),
                    None,
                );
                self.image.toast("export failed — see the Console");
            }
        }
    }

    /// Write the sprite animations a sheet export carries: one per tag, named
    /// `<stem>_<tag>`, or one for every frame named `<stem>` when there are no
    /// tags. Each frame keeps its hold, and a tag plays the way it says.
    /// Rewritten on every export, like the sheet beside them.
    pub(crate) fn write_sheet_clips(
        &mut self,
        doc: &floptle_image::Image,
        dir: &Path,
        stem: &str,
        sheet: &Path,
        cols: u32,
        rows: u32,
    ) -> Vec<String> {
        let tex = crate::assets::asset_rel_path(&sheet.to_string_lossy(), &self.project_root);
        let spans: Vec<(String, usize, usize, u8)> = if doc.tags.is_empty() {
            if doc.frames < 2 {
                return Vec::new();
            }
            vec![(stem.to_string(), 0, doc.frames - 1, 0)]
        } else {
            doc.tags
                .iter()
                .map(|t| (format!("{stem}_{}", sanitize(&t.name)), t.from, t.to.min(doc.frames - 1), t.direction))
                .collect()
        };
        let mut written = Vec::new();
        for (name, from, to, dir_code) in spans {
            let direction = match dir_code {
                1 => crate::ase_file::Direction::Reverse,
                2 => crate::ase_file::Direction::PingPong,
                3 => crate::ase_file::Direction::PingPongReverse,
                _ => crate::ase_file::Direction::Forward,
            };
            let order = crate::ase_file::tag_frames(from, to, direction);
            let clip = floptle_scene::SpriteAnimDoc {
                fps: doc.fps,
                looping: true,
                cols,
                rows,
                texture: tex.clone(),
                frames: order
                    .iter()
                    .map(|&f| floptle_scene::SpriteAnimFrameDoc { cell: f as u32, hold: doc.hold(f), ..Default::default() })
                    .collect(),
            };
            let out = dir.join(format!("{name}{}", floptle_scene::SPRITE_ANIM_EXT));
            match floptle_scene::save_sprite_anim(&clip, &out) {
                Ok(()) => written.push(name),
                Err(e) => self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("🖼 could not write {}: {e}", out.display()),
                    None,
                ),
            }
        }
        self.anim.rescan(&self.project_root);
        written
    }

    /// Write the document's palette into `.floptle/palettes/<name>.gpl` so other
    /// documents (and the quantize adjustment) can pick it up.
    pub(crate) fn save_image_palette(&mut self) {
        let Some(p) = self.image.doc.as_ref().and_then(|d| d.palette.clone()) else { return };
        let dir = self.project_root.join(".floptle").join("palettes");
        let _ = std::fs::create_dir_all(&dir);
        let name = sanitize(if p.name.is_empty() { "palette" } else { &p.name });
        let path = dir.join(format!("{name}.gpl"));
        match std::fs::write(&path, p.to_gpl()) {
            Ok(_) => {
                self.image.palettes_loaded = false;
                self.image.toast(format!("palette saved to .floptle/palettes/{name}.gpl"));
            }
            Err(e) => self.console.push(
                floptle_script::LogLevel::Error,
                format!("🖼 palette save failed: {e}"),
                None,
            ),
        }
    }

    /// Reload the open document if something else rewrote it on disk (an
    /// external tool, a git checkout). An unsaved document is left alone —
    /// clobbering unsaved work would be the worst possible reading of "sync".
    pub(crate) fn poll_image_doc_reload(&mut self) {
        if self.image.dirty || self.image.doc.is_none() {
            return;
        }
        let Some(path) = self.image.path.clone() else { return };
        let Ok(m) = std::fs::metadata(&path).and_then(|m| m.modified()) else { return };
        if self.image.mtime == Some(m) {
            return;
        }
        // First sighting of a file that didn't exist when we opened it.
        if self.image.mtime.is_none() {
            self.image.mtime = Some(m);
            return;
        }
        if let Some(doc) = fio::load_document(&path) {
            self.image.adopt(doc, Some(path), Some(m));
            self.image.toast("reloaded — the document changed on disk");
        }
    }
}

fn short_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string())
}

/// A filename-safe version of a layer/palette name.
fn sanitize(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let out = out.trim_matches('_').to_string();
    if out.is_empty() { "untitled".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_makes_filenames_safe() {
        assert_eq!(sanitize("Sweetie 16"), "Sweetie_16");
        assert_eq!(sanitize("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize(""), "untitled");
        assert_eq!(sanitize("!!!"), "untitled");
    }

    #[test]
    fn documents_are_recognised_by_extension() {
        assert!(is_image_doc("art/thing.flimg"));
        assert!(is_image_doc("ART/THING.FLIMG"));
        assert!(!is_image_doc("art/thing.png"));
    }

    /// The registry is keyed by the ref as written — usually project-relative,
    /// sometimes absolute — while the editor knows only the file it just wrote.
    /// Matching has to go through `resolve_asset_path`, or a save would appear
    /// to do nothing on the mesh (which is the entire feature).
    #[test]
    fn invalidation_matches_a_texture_by_whatever_spelling_the_registry_used() {
        let dir = std::env::temp_dir().join(format!("flimg-inval-{}", std::process::id()));
        let tex_dir = dir.join("textures");
        std::fs::create_dir_all(&tex_dir).unwrap();
        let file = tex_dir.join("wall.png");
        floptle_image::io::save_png(&file, &[1, 2, 3, 255], 1, 1).unwrap();
        let other = tex_dir.join("floor.png");
        floptle_image::io::save_png(&other, &[1, 2, 3, 255], 1, 1).unwrap();

        let mut ed = Editor { project_root: dir.clone(), ..Default::default() };
        // Three spellings of the same texture, plus an unrelated one and a live
        // render target (which must never be touched — it has no file at all).
        for k in [
            "textures/wall.png".to_string(),
            file.to_string_lossy().to_string(),
            "assets/../textures/wall.png".to_string(),
            "textures/floor.png".to_string(),
            "rt:minimap".to_string(),
        ] {
            ed.texture_registry.insert(k.clone(), floptle_render::TexId(7));
            ed.texture_registry_setting.insert(k, Default::default());
        }
        ed.invalidate_texture(&file);
        assert!(!ed.texture_registry.contains_key("textures/wall.png"));
        assert!(!ed.texture_registry.contains_key(&file.to_string_lossy().to_string()));
        assert!(ed.texture_registry.contains_key("textures/floor.png"), "an unrelated texture survives");
        assert!(ed.texture_registry.contains_key("rt:minimap"), "render targets are never invalidated");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The poll half: someone else (Aseprite, a build script) rewrites the file.
    #[test]
    fn the_mtime_poll_drops_a_texture_that_changed_on_disk() {
        let dir = std::env::temp_dir().join(format!("flimg-poll-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("textures")).unwrap();
        let file = dir.join("textures/wall.png");
        floptle_image::io::save_png(&file, &[1, 2, 3, 255], 1, 1).unwrap();

        let mut ed = Editor { project_root: dir.clone(), ..Default::default() };
        ed.texture_registry.insert("textures/wall.png".into(), floptle_render::TexId(1));
        // First poll only records the mtime — nothing is stale yet.
        ed.poll_texture_hot_reload();
        assert!(ed.texture_registry.contains_key("textures/wall.png"));
        assert!(ed.texture_mtime.contains_key("textures/wall.png"));

        // Rewrite with a distinctly newer mtime, and let the poll's rate limit lapse.
        std::thread::sleep(std::time::Duration::from_millis(20));
        floptle_image::io::save_png(&file, &[9, 9, 9, 255], 1, 1).unwrap();
        let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        filetime_touch(&file, newer);
        ed.texture_poll_at = None;
        ed.poll_texture_hot_reload();
        assert!(
            !ed.texture_registry.contains_key("textures/wall.png"),
            "an external save must drop the cached upload"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bump a file's mtime without pulling in a dependency: rewriting it is
    /// enough on every filesystem we support, but be explicit about intent.
    fn filetime_touch(p: &Path, _when: std::time::SystemTime) {
        use std::io::Write;
        let bytes = std::fs::read(p).unwrap();
        let mut f = std::fs::File::create(p).unwrap();
        f.write_all(&bytes).unwrap();
        f.sync_all().unwrap();
    }

    /// A project folder holding `art/hero.svg`.
    fn svg_project(tag: &str, svg: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("flimg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("art")).unwrap();
        let file = dir.join("art/hero.svg");
        std::fs::write(&file, svg).unwrap();
        (dir, file)
    }

    const HERO: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20">
  <!-- drawn in Inkscape: this comment, the spacing and the order are its own -->
  <rect x="2" y="2" width="10" height="10" fill="#ff0000"/>
  <circle cx="30" cy="10" r="6" fill="#0000ff" stroke-dasharray="2 1" stroke="#000"/>
</svg>
"##;

    /// **Saving a picture you only looked at does not rewrite it.** An `.svg`
    /// opened and saved with no edit keeps every byte (its comment, its
    /// spacing, its dashed circle); the `.flimg` is written beside it. Once
    /// something is changed, saving writes the picture again.
    #[test]
    fn saving_an_unchanged_svg_writes_only_its_document() {
        let (dir, file) = svg_project("unchanged", HERO);
        let mut ed = Editor { project_root: dir.clone(), ..Default::default() };
        ed.open_image_doc(&file.to_string_lossy());
        assert!(ed.image.doc.is_some(), "opened");
        ed.save_image_doc();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), HERO, "the .svg was rewritten");
        assert!(dir.join("art/hero.flimg").is_file(), "the document is written");
        // An edit: now the picture is written.
        ed.image.dirty = true;
        ed.save_image_doc();
        let after = std::fs::read_to_string(&file).unwrap();
        assert_ne!(after, HERO, "an edited picture must be saved");
        assert!(after.contains("stroke-dasharray=\"2 1\""), "the dashed circle is kept as written: {after}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **An `.svg` saved from another editor since its `.flimg` opens from
    /// the `.svg`**: the document beside it is the older picture.
    #[test]
    fn an_svg_newer_than_its_document_opens_from_the_svg() {
        let (dir, file) = svg_project("newer", HERO);
        let mut ed = Editor { project_root: dir.clone(), ..Default::default() };
        ed.open_image_doc(&file.to_string_lossy());
        ed.save_image_doc();
        let doc = dir.join("art/hero.flimg");
        assert!(doc.is_file());
        // Inkscape saves it 80 wide, a minute later.
        let wider = HERO.replace("width=\"40\"", "width=\"80\"");
        std::fs::write(&file, &wider).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(later).unwrap();
        let mut fresh = Editor { project_root: dir.clone(), ..Default::default() };
        fresh.open_image_doc(&file.to_string_lossy());
        assert_eq!(fresh.image.doc.as_ref().map(|d| d.w), Some(80), "opened the older .flimg");
        // And the other way round: a document newer than its .svg opens as
        // the document.
        fresh.save_image_doc();
        std::fs::File::options().write(true).open(&doc).unwrap().set_modified(later + std::time::Duration::from_secs(60)).unwrap();
        let mut again = Editor { project_root: dir.clone(), ..Default::default() };
        again.open_image_doc(&file.to_string_lossy());
        assert_eq!(again.image.doc.as_ref().map(|d| d.w), Some(80));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **Alt-click opens the picture a node draws**: the node is selected and
    /// its Material's texture opens in the Image tab. A node with no picture
    /// changes nothing, so the click does what a click does.
    #[test]
    fn alt_click_opens_the_picture_a_node_draws() {
        let (dir, file) = svg_project("altclick", HERO);
        let mut ed = Editor { project_root: dir.clone(), ..Default::default() };
        let bare = ed.world.spawn();
        assert!(!ed.open_picture_of(bare), "a node with no picture");
        assert!(ed.image.doc.is_none());
        let e = ed.world.spawn();
        ed.world.insert(e, floptle_core::Material { texture: Some("art/hero.svg".into()), ..Default::default() });
        assert!(ed.open_picture_of(e));
        assert_eq!(ed.selection, vec![e], "the node is selected");
        assert_eq!(ed.image.path.as_deref(), Some(dir.join("art/hero.flimg").as_path()));
        assert_eq!(ed.image.doc.as_ref().map(|d| d.w), Some(40));
        assert!(file.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **Alt-click in the running game's own view opens what is drawn
    /// there.** A sprite ten units to the right, the game's camera over it and
    /// the editor's camera at the origin: the middle of the fullscreen Game
    /// view picks the sprite through the game's camera, not the editor's.
    #[test]
    fn alt_click_in_the_game_view_opens_the_picture_drawn_there() {
        use floptle_core::math::{DVec3, Vec2};
        use floptle_core::{Matter, transform::Transform};
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let (dir, _file) = svg_project("gamepick", HERO);
        ed.project_root = dir.clone();
        ed.fullscreen_tab = Some(crate::dock::EditorTab::Game);
        let at = |x: f64| {
            let mut t = Transform::IDENTITY;
            t.translation = DVec3::new(x, 0.0, 10.0);
            t
        };
        let cam = ed.world.spawn();
        ed.world.insert(cam, at(10.0));
        ed.world.insert(cam, Matter::Camera {
            fov_y: 1.0, active: true, target: String::new(), cull_mask: u32::MAX,
            target_w: Matter::TARGET_W, target_h: Matter::TARGET_H, target_hz: 0.0,
            ortho: true, ortho_height: 4.0, stack: Vec::new(),
            draws: floptle_core::CameraDraws::default(), post_after: false, near: 0.05, far: 1000.0,
        });
        let e = ed.world.spawn();
        let mut t = at(10.0);
        t.translation.z = 0.0;
        ed.world.insert(e, t);
        ed.world.insert(e, Matter::Sprite { ppu: 20.0, size: 1.0, cell: 0, flip_x: false, flip_y: false, pivot: [0.5, 0.5] });
        ed.world.insert(e, floptle_core::Material { texture: Some("art/hero.svg".into()), unlit: true, ..Default::default() });
        let _ = ed.ensure_texture("art/hero.svg");
        let (_, size) = ed.game_surface_px().expect("the fullscreen game is a surface");
        let middle = Vec2::new(size[0] / 2.0, size[1] / 2.0);
        assert_eq!(ed.pick_in_game(middle), Some(e), "the game's camera sees the sprite in the middle");
        assert_ne!(ed.pick(middle), Some(e), "the editor's camera does not");
        assert_eq!(ed.pick_in_game(Vec2::new(1.0, 1.0)), None, "the corner is empty");
        assert!(ed.open_picture_in_game(middle));
        assert_eq!(ed.selection, vec![e]);
        assert_eq!(ed.image.path.as_deref(), Some(dir.join("art/hero.flimg").as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn palettes_load_from_the_project_over_the_builtins() {
        let dir = std::env::temp_dir().join(format!("flimg-pal-{}", std::process::id()));
        let pal_dir = dir.join(".floptle").join("palettes");
        std::fs::create_dir_all(&pal_dir).unwrap();
        std::fs::write(pal_dir.join("mine.hex"), "ff0000\n00ff00\n").unwrap();
        let ps = load_palettes(&dir);
        assert!(ps.iter().any(|p| p.name == "mine" && p.colors.len() == 2));
        assert!(ps.iter().any(|p| p.name == "PICO-8"), "built-ins survive");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod sheet_clip_tests {
    /// A sheet export writes a clip per tag, each frame keeping its hold and
    /// a ping-pong tag playing there and back.
    #[test]
    fn a_sheet_export_writes_a_clip_per_tag_with_its_holds() {
        let dir = std::env::temp_dir().join(format!("floptle_sheet_clips_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("art")).unwrap();
        let mut doc = floptle_image::Image::new(4, 4, floptle_image::Mode::Pixel);
        doc.set_frames(4);
        doc.set_hold(1, 3.0);
        doc.tags.push(floptle_image::AnimTag { name: "walk".into(), from: 0, to: 2, direction: 2 });
        doc.tags.push(floptle_image::AnimTag { name: "hurt".into(), from: 3, to: 3, direction: 0 });
        let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
        let sheet = dir.join("art/hero_sheet.png");
        let names = ed.write_sheet_clips(&doc, &dir.join("art"), "hero", &sheet, 4, 1);
        assert_eq!(names, ["hero_walk", "hero_hurt"]);
        let walk = floptle_scene::load_sprite_anim(&dir.join("art/hero_walk.spriteanim.ron")).unwrap();
        assert_eq!(walk.frames.iter().map(|f| f.cell).collect::<Vec<_>>(), [0, 1, 2, 1]);
        assert_eq!(walk.frames[1].hold, 3.0, "frame 1 keeps its hold");
        assert_eq!(walk.texture, "art/hero_sheet.png");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
