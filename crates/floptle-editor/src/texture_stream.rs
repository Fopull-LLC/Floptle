//! Texture streaming: the pictures a scene's nodes wear, loaded off the
//! frame and only for the nodes that are switched on and near the camera.
//!
//! Without it, the first frame that draws a scene reads every picture any of
//! its nodes names, on the frame, one after another: a world made of a few
//! hundred rooms of vector art stopped for many seconds on that frame (the
//! window "not responding"), and then held every room's pictures on the GPU
//! for as long as it ran, a gigabyte of them in one game.
//!
//! With the project's `texture_streaming` (or `app.setTextureStreaming`) on,
//! while the game plays:
//!
//! - **What is wanted.** Every quarter of a second, and at once when a node is
//!   switched on or off or given another material, the materials of the
//!   switched-on nodes are read (a node under a switched-off parent is off),
//!   and, with `texture_stream_radius`, only those within that many units of
//!   the active camera. Their pictures are wanted.
//! - **Loading.** A wanted picture that is not on the GPU is asked of
//!   [`crate::warm`]: read and decoded on its workers, put on the GPU a few
//!   milliseconds a frame. Until it lands, a node wearing it draws nothing
//!   (never a white square, and never a frame stopped to wait for it).
//! - **Letting go.** A streamed picture nothing wants for
//!   `texture_unload_seconds` is let go of: its GPU texture is freed and its
//!   path forgotten, so it is read again if something wants it later. Its
//!   texture slot is kept, empty, and the picture goes back into it.
//!
//! Materials with a shader of their own, tilemaps' sheets, UI images,
//! particles and decals load as they always have: on the frame that first
//! needs them, and kept.
//!
//! `floptle shot` and anything else that photographs a single frame finish
//! the streaming first ([`crate::Editor::finish_texture_stream`]), so a
//! picture never shows a node still waiting for its texture.

use std::collections::{HashMap, HashSet};

use floptle_core::math::DVec3;
use floptle_core::time::Instant;
use floptle_core::Material;
use floptle_render::TexId;

use crate::Editor;

/// Seconds a streamed picture nothing wants is kept, unless the project says
/// otherwise (`texture_unload_seconds`).
pub(crate) const DEFAULT_UNLOAD_SECONDS: f32 = 8.0;
/// How often what is wanted is read again when nothing changed.
const WALK_EVERY_SECS: f32 = 0.25;

/// What the streaming holds, and has done.
#[derive(Default)]
pub(crate) struct TextureStream {
    /// Every picture this has asked for: what it loads, and what a node
    /// waits for rather than drawing without.
    managed: HashSet<String>,
    /// What the switched-on nodes near the camera wear, as of the last read.
    wanted: HashSet<String>,
    /// Since when each streamed picture on the GPU has not been wanted.
    unwanted_since: HashMap<String, Instant>,
    /// The texture slot of a picture let go of, emptied, with the import
    /// settings it had: the picture goes back into it when it comes back.
    slots: HashMap<String, (TexId, crate::assets::TexSetting)>,
    /// Pictures the workers could not read: loaded the ordinary way once (a
    /// missing file draws nothing, a broken one the missing-texture squares)
    /// and not asked for again.
    failed: HashSet<String>,
    /// When what is wanted was last read, and the world's change cursor then.
    last_walk: Option<Instant>,
    cursor: Option<floptle_core::ChangeCursor>,
    /// Where the camera was at the last read: a camera that jumped (a
    /// teleport, a door) reads again at once.
    eye: Option<DVec3>,
    /// Whether it was on last frame: turning it on reads at once.
    was_on: bool,
    /// Pictures streamed in and let go of, since start.
    loads: u64,
    unloads: u64,
}

impl TextureStream {
    /// Whether a node wearing `path` waits for it: a streamed picture not on
    /// the GPU (yet, or any more).
    pub(crate) fn waits_for(&self, path: &str, registered: bool) -> bool {
        !registered && self.managed.contains(path) && !self.failed.contains(path)
    }

    /// A picture this streams has just been put on the GPU.
    pub(crate) fn landed(&mut self, path: &str) {
        if self.managed.contains(path) {
            self.loads += 1;
        }
    }

    /// The emptied slot a picture let go of left behind, if its settings are
    /// the same: put the picture back there.
    pub(crate) fn take_slot(&mut self, path: &str, want: crate::assets::TexSetting) -> Option<TexId> {
        match self.slots.get(path) {
            Some((id, setting)) if *setting == want => {
                let id = *id;
                self.slots.remove(path);
                Some(id)
            }
            _ => None,
        }
    }

    /// Forget what it streamed (another project opened), keeping the counts.
    pub(crate) fn reset(&mut self) {
        *self = Self { loads: self.loads, unloads: self.unloads, ..Self::default() };
    }

    /// Not streaming this frame: whether it was last frame. Turning it on
    /// again reads at once.
    pub(crate) fn turned_off(&mut self) -> bool {
        std::mem::replace(&mut self.was_on, false)
    }
}

impl Editor {
    /// Whether the scene's pictures are streamed now: the project (or
    /// `app.setTextureStreaming`) says so, the game is playing, and there is a
    /// GPU to stream to.
    pub(crate) fn texture_streaming(&self) -> bool {
        self.project.texture_streaming == Some(true)
            && (self.playing || self.player_mode)
            && self.gpu.is_some()
            && self.raster.is_some()
    }

    /// Where the streaming measures its radius from: the active camera.
    fn stream_eye(&self) -> Option<DVec3> {
        let cam = floptle_core::active_camera(&self.world)?;
        Some(floptle_core::world_transform(&self.world, cam).translation)
    }

    /// Once a frame, before the gather, while streaming: read what is wanted
    /// (when due), ask for what is missing, and let go of what has not been
    /// wanted for long enough.
    pub(crate) fn stream_scene_textures(&mut self) {
        let now = Instant::now();
        let on_now = !std::mem::replace(&mut self.texture_stream.was_on, true);
        let changed = match self.texture_stream.cursor {
            None => true,
            Some(cursor) => self.world.changes_since(cursor).is_none_or(|changes| {
                use std::any::TypeId;
                let read = [
                    TypeId::of::<Material>(),
                    TypeId::of::<floptle_core::ObjectMaterials>(),
                    TypeId::of::<floptle_core::MaterialPatch>(),
                    TypeId::of::<floptle_core::Disabled>(),
                    TypeId::of::<floptle_core::ChildrenOff>(),
                    TypeId::of::<floptle_core::Parent>(),
                ];
                changes.iter().any(|c| matches!(c.kind, floptle_core::ChangeKind::Component(t) if read.contains(&t)))
            }),
        };
        let due = self.texture_stream.last_walk.is_none_or(|t| now.duration_since(t).as_secs_f32() >= WALK_EVERY_SECS);
        let radius = self.project.texture_stream_radius.filter(|r| r.is_finite() && *r > 0.0).map(f64::from);
        let eye = radius.and(self.stream_eye());
        let jumped = match (eye, self.texture_stream.eye, radius) {
            (Some(a), Some(b), Some(r)) => (a - b).length() > r * 0.25,
            (Some(_), None, _) => true,
            _ => false,
        };
        if !(on_now || changed || due || jumped) {
            return;
        }
        self.texture_stream.cursor = Some(self.world.change_cursor());
        self.texture_stream.last_walk = Some(now);
        self.texture_stream.eye = eye;
        let wanted = self.stream_wanted(radius, eye);
        // Ask for what is missing.
        for p in &wanted {
            if self.texture_registry.contains_key(p)
                || crate::runtime_textures::names_no_file(p)
                || self.texture_stream.failed.contains(p)
            {
                continue;
            }
            if self.warm_failed(p) {
                // The workers could not read it: the ordinary way, once, so a
                // broken file is named and drawn as one and a missing one
                // draws nothing, as without streaming.
                self.texture_stream.failed.insert(p.clone());
                self.ensure_texture(p);
                continue;
            }
            self.texture_stream.managed.insert(p.clone());
            self.request_warm(p, floptle_script::PreloadKind::Texture);
        }
        // Let go of what nothing wants.
        let unload = self.project.texture_unload_seconds.unwrap_or(DEFAULT_UNLOAD_SECONDS).max(0.0);
        let idle: Vec<String> = self
            .texture_stream
            .managed
            .iter()
            .filter(|p| !wanted.contains(*p) && self.texture_registry.contains_key(*p))
            .cloned()
            .collect();
        let mut gone = Vec::new();
        for p in idle {
            let since = *self.texture_stream.unwanted_since.entry(p.clone()).or_insert(now);
            // Drawn by something that is not a node (a UI image, a particle)
            // within the time: still in use.
            let drawn = self.svg_textures.seen_within(&p, now, unload);
            if !drawn && now.duration_since(since).as_secs_f32() >= unload {
                gone.push(p);
            }
        }
        for p in gone {
            self.unload_streamed_texture(&p);
        }
        self.texture_stream.unwanted_since.retain(|p, _| !wanted.contains(p));
        self.texture_stream.wanted = wanted;
    }

    /// The pictures the switched-on nodes near the camera wear.
    fn stream_wanted(&self, radius: Option<f64>, eye: Option<DVec3>) -> HashSet<String> {
        let mut tree = floptle_core::TreeCache::new();
        let mut wanted: HashSet<String> = HashSet::new();
        let near = |e: floptle_core::Entity, tree: &mut floptle_core::TreeCache| -> bool {
            let r = tree.resolve(&self.world, e);
            if r.disabled {
                return false;
            }
            match (radius, eye) {
                (Some(rad), Some(eye)) => (r.world.translation - eye).length() <= rad,
                _ => true,
            }
        };
        let take = |m: &Material, wanted: &mut HashSet<String>| {
            // A material with a shader of its own loads its pictures the
            // ordinary way (its binding is built from them).
            if m.shader.is_some() {
                return;
            }
            for p in std::iter::once(m.texture.as_ref()).chain(m.maps()).flatten() {
                if !p.trim().is_empty() && !wanted.contains(p) {
                    wanted.insert(p.clone());
                }
            }
        };
        // The switched-on nodes only: a streamed world's rooms far away are
        // not visited at all.
        let mut sw = self.switch_index.borrow_mut();
        sw.refresh(&self.world);
        for &e in sw.on() {
            let m = self.world.get::<Material>(e);
            let om = self.world.get::<floptle_core::ObjectMaterials>(e);
            let p = self.world.get::<floptle_core::MaterialPatch>(e);
            if (m.is_none() && om.is_none() && p.is_none()) || !near(e, &mut tree) {
                continue;
            }
            if let Some(m) = m {
                take(m, &mut wanted);
            }
            if let Some(om) = om {
                om.0.values().for_each(|m| take(m, &mut wanted));
            }
            if let Some(p) = p {
                take(&p.mat, &mut wanted);
            }
        }
        wanted
    }

    /// Free a streamed picture's GPU texture and forget its path, keeping
    /// the emptied slot for when it comes back.
    fn unload_streamed_texture(&mut self, path: &str) {
        let Some(id) = self.texture_registry.remove(path) else { return };
        let setting = self.texture_registry_setting.remove(path);
        if let (Some(gpu), Some(raster)) = (self.gpu.as_ref(), self.raster.as_mut()) {
            raster.release_texture(gpu, id);
        }
        self.svg_textures.forget(path);
        if let Some(s) = setting {
            self.texture_stream.slots.insert(path.to_string(), (id, s));
        }
        self.texture_stream.unwanted_since.remove(path);
        self.texture_stream.unloads += 1;
    }

    /// Everything wanted, on the GPU now: for a single picture (`floptle
    /// shot`), which has no later frame for a texture to arrive on.
    pub(crate) fn finish_texture_stream(&mut self) {
        if !self.texture_streaming() {
            return;
        }
        self.texture_stream.last_walk = None;
        self.stream_scene_textures();
        let wanted: Vec<String> = self.texture_stream.wanted.iter().cloned().collect();
        for p in wanted {
            if !self.texture_registry.contains_key(&p) && !crate::runtime_textures::names_no_file(&p) {
                self.ensure_texture(&p);
            }
        }
    }

    /// What `app.textureStreaming()` reads.
    pub(crate) fn texture_stream_info(&self) -> floptle_script::app_api::TextureStreamInfo {
        let s = &self.texture_stream;
        let on = self.project.texture_streaming == Some(true);
        let streaming = self.texture_streaming();
        let pending = if streaming {
            s.wanted.iter().filter(|p| s.waits_for(p, self.texture_registry.contains_key(*p))).count()
        } else {
            0
        };
        let resident: Vec<TexId> =
            s.managed.iter().filter_map(|p| self.texture_registry.get(p).copied()).collect();
        let resident_bytes = self.raster.as_ref().map_or(0, |r| resident.iter().map(|id| r.texture_bytes_of(*id)).sum());
        floptle_script::app_api::TextureStreamInfo {
            on,
            active: streaming,
            radius: self.project.texture_stream_radius.unwrap_or(0.0).max(0.0),
            unload_seconds: self.project.texture_unload_seconds.unwrap_or(DEFAULT_UNLOAD_SECONDS).max(0.0),
            wanted: if streaming { s.wanted.len() } else { 0 },
            pending,
            resident: resident.len(),
            resident_bytes,
            loads: s.loads,
            unloads: s.unloads,
        }
    }
}
