//! Animation editor UI: the model-asset animations panel (Inspector), the
//! AnimationController component section, the **Animation Controller graph
//! window** (states as draggable nodes, transitions as arrows with editable
//! fades), and the **Animating tab** (dopesheet timeline: scrub, preview,
//! record, keys, events).
//!
//! All persistent UI state lives in [`AnimUiState`] (one field on `Editor`,
//! borrowed into `EditorTabViewer`); asset mutations edit a working copy and
//! save on pointer-release (drags coalesce into one disk write).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2 as EVec2};
use floptle_anim::TransformTRS;
use floptle_core::{AnimController, Entity, Matter, Name};
use floptle_scene::{
    key_mode_at, move_key_mode, same_key_time, set_key_mode, AnimClipDoc, AnimControllerDoc,
    AnimEventDoc, AnimInterpDoc, AnimKeyModeDoc, AnimPropTrackDoc, AnimPropValueDoc, AnimStateDoc,
    AnimTrackDoc3, AnimTrackDoc4, AnimTransitionDoc,
};

use crate::anim;
use crate::{AssetPayload, EditorCmd, EditorTabViewer};

/// Persistent animation-UI state (a field on `Editor`).
pub struct AnimUiState {
    // ---- Inspector: model asset panel ----
    /// Cached animation names per model path (cheap glTF header probe).
    pub probes: HashMap<String, Vec<String>>,

    // ---- Controller graph tab ----
    /// Controller asset key being edited.
    pub graph_key: Option<String>,
    /// Working copy (edits land here; saved on release).
    pub graph_doc: Option<AnimControllerDoc>,
    pub graph_dirty: bool,
    pub graph_layer: usize,
    pub sel_state: Option<String>,
    pub sel_trans: Option<(String, String)>,
    /// In-progress transition drag (from state name).
    pub drag_from: Option<String>,
    pub graph_pan: EVec2,
    /// New-controller name prompt buffer (`Some` = prompt open).
    pub new_ctl_buf: Option<String>,
    /// Attach the newly created controller to this node (Add Component flow).
    pub new_ctl_attach: Option<Entity>,
    /// Folder (project-relative) the new controller is created in.
    pub new_ctl_dir: Option<String>,
    /// Focus the open name prompt once (not every frame — that eats Escape).
    pub focus_prompt: bool,
    /// Layer index awaiting delete confirmation in the graph window.
    pub confirm_delete_layer: Option<usize>,
    /// A state waiting on "Delete it?" — asked first, like a layer, because
    /// it takes every transition to and from it and the asset has no undo.
    pub confirm_delete_state: Option<String>,

    // ---- Animating tab ----
    /// The bound node (must carry a controller or a rigged mesh).
    pub target: Option<Entity>,
    /// Selected state name in the target's controller.
    pub sel_anim: Option<String>,
    /// Working copy of the selected state's clip doc (key, doc).
    pub clip_doc: Option<(String, AnimClipDoc)>,
    pub clip_dirty: bool,
    pub playhead: f32,
    pub preview_playing: bool,
    pub record: bool,
    /// Timeline zoom (pixels per second).
    pub zoom: f32,
    /// Vertical (row-height) zoom multiplier — Alt+scroll over the dopesheet.
    pub row_scale: f32,
    /// Only rows whose node name contains this are shown. Empty = every row.
    /// A sixty-bone rig is animated a limb at a time.
    pub row_filter: String,
    /// Width of the row-name column, in points; dragged at its edge.
    pub label_w: f32,
    /// The curve view: values over time instead of the dopesheet.
    pub curves: crate::anim_curves::CurveView,
    /// Last frame's ScrollArea offset (the anchor for cursor-centred zoom).
    pub scroll_off: egui::Vec2,
    /// A scroll offset to force next frame (cursor-anchored zoom / Fit).
    pub scroll_target: Option<egui::Vec2>,
    /// A pending Fit (the F key / Fit button) — zoom the whole clip into view.
    pub fit_pending: bool,
    /// Key-snap grid (frames/sec); 0 = off.
    pub snap_fps: f32,
    pub sel_event: Option<usize>,
    /// The Animating tab drew last frame (gates the render-loop preview).
    pub tab_visible: bool,
    /// In-flight key drag: (channel, original time, previewed time). The doc
    /// is only retimed on release, so egui ids stay stable through the drag.
    pub key_drag: Option<(usize, f32, f32)>,
    /// Node rows opened into their position / rotation / scale lanes, by node name.
    pub expanded_nodes: HashSet<String>,
    /// In-flight drag of a key on one transform lane: (channel, lane, original
    /// time, previewed time).
    pub lane_key_drag: Option<(usize, Lane, f32, f32)>,
    /// Selected property key `(channel, track, key index)` — its value is edited
    /// inline above the dopesheet (a texture picker for image lanes, else a number).
    pub sel_prop: Option<(usize, usize, usize)>,
    /// In-flight property-key drag: (channel, track, original time, previewed time).
    pub prop_key_drag: Option<(usize, usize, f32, f32)>,
    /// Pre-record transforms of the target subtree — restored when ● Record
    /// turns off, so recording authors the clip, never the scene.
    pub record_restore: Vec<(Entity, floptle_core::Transform)>,
    /// Last-seen local TRS of the target's descendants (record-mode diffing).
    pub last_scene_local: HashMap<Entity, TransformTRS>,
    /// Last-seen numeric component fields of the subtree (record-mode property
    /// diffing) — entity → component → field → value. A change since last frame
    /// auto-keys the field (e.g. a spritesheet `cell`).
    pub last_scene_props: HashMap<Entity, HashMap<String, HashMap<String, f64>>>,
    /// The same baseline for path-and-name fields (a material's texture, a UI
    /// element's image). Separate because a mirror of numbers cannot hold one,
    /// which is precisely why a texture swap was invisible to record.
    pub last_scene_prop_strs: HashMap<Entity, HashMap<String, HashMap<String, String>>>,
    /// …and for whole sprite frames, which are four values at once.
    pub last_scene_frames: HashMap<Entity, floptle_scene::SpriteFrameDoc>,
    /// Pre-record numeric property values, re-applied when ● Record turns off so
    /// recording authors the clip not the scene: (entity, component, field, value).
    pub record_restore_props: Vec<(Entity, String, String, f64)>,
    /// The same, for the path-and-name fields — so ● Record off puts a swapped
    /// texture back rather than leaving the scene edited.
    pub record_restore_prop_strs: Vec<(Entity, String, String, String)>,
    /// …and for a sprite frame, whose cell lives on `Matter::Sprite` rather than
    /// on any component the two lists above can reach. Without it, scrubbing a
    /// sprite lane with record on left the node wearing whichever frame you
    /// stopped on, and that is what got saved.
    pub record_restore_frames: Vec<(Entity, floptle_scene::SpriteFrameDoc)>,
    /// New-animation name prompt buffer (`Some` = prompt open).
    pub new_anim_buf: Option<String>,

    // ---- Animating tab: undo, multi-select, clipboard ----
    /// Clip-edit undo/redo stacks (whole-doc snapshots). One snapshot per edit
    /// Gesture — [`snapshot_clip`] pushes only on the clean→dirty transition, so a
    /// held gizmo/DragValue drag is a single undo step. Separate from scene undo
    /// (bones aren't ECS entities); Ctrl+Z/Y in the dopesheet drive these.
    pub clip_undo: Vec<AnimClipDoc>,
    pub clip_redo: Vec<AnimClipDoc>,
    /// Multi-selected transform keys: (channel index, time). Marquee-drag or a
    /// click populates it; copy/cut/paste/Delete act on the whole set.
    pub sel_keys: Vec<(usize, f32)>,
    /// Copied keys, pasted at the playhead. See [`CopiedKey`].
    pub key_clipboard: Vec<CopiedKey>,
    /// The pointer is over the dopesheet body (set every frame it draws). Half
    /// of the "who owns Ctrl+C/X/V" decision — see where it is assigned.
    pub sheet_hovered: bool,
    /// A short note beside the transport ("copied 3 keys"), and the seconds it
    /// has left on screen.
    ///
    /// The clipboard's real failure mode was never that it did the wrong thing
    /// — it was that a copy with nothing selected, and a paste with nothing
    /// copied, both did *nothing at all and said nothing about it*, which is
    /// indistinguishable from a broken shortcut. Every clipboard verb answers
    /// now, including when the answer is "there was nothing to do".
    pub status_note: Option<(String, f32)>,
    /// In-progress marquee box over the dopesheet (screen start, current).
    pub marquee: Option<(Pos2, Pos2)>,
    /// In-progress stretch of the selection: the previewed new time of the right
    /// edge (keys scale around the selection's left edge). `Some` while dragging
    /// the stretch grip that appears when ≥2 keys spanning a range are selected.
    pub stretch_drag: Option<f32>,
}

/// One key on the clipboard: the node it came from, the time it sat at, and
/// **only the lanes that actually held a key there**.
///
/// The optionality is the whole point. A dopesheet key is the union of the
/// translation, rotation and scale lanes, and most keys are not all three — a
/// spinning prop is keyed on rotation alone. Reading the missing lanes back as
/// their defaults and pasting all three writes position (0,0,0) and scale
/// (1,1,1) onto a node that never asked for either, which lands it at the world
/// origin. So a rotation-only key copies as rotation-only and pastes back the
/// same way.
///
/// `props` carries the property-lane keys (opacity, light intensity, a UI image
/// swap…) selected in the same gesture, so the clipboard keeps them with the
/// pose keys.
#[derive(Clone, Debug, PartialEq)]
pub struct CopiedKey {
    pub node: String,
    pub time: f32,
    pub translation: Option<[f32; 3]>,
    pub rotation: Option<[f32; 4]>,
    pub scale: Option<[f32; 3]>,
    /// `(component, field, step, value)` for each property lane keyed here.
    pub props: Vec<(String, String, bool, AnimPropValueDoc)>,
}

impl CopiedKey {
    /// Nothing was actually keyed at this time — a selection entry that a retime
    /// or an undo left pointing at empty space.
    fn is_empty(&self) -> bool {
        self.translation.is_none()
            && self.rotation.is_none()
            && self.scale.is_none()
            && self.props.is_empty()
    }
}

impl Default for AnimUiState {
    fn default() -> Self {
        Self {
            probes: HashMap::new(),
            graph_key: None,
            graph_doc: None,
            graph_dirty: false,
            graph_layer: 0,
            sel_state: None,
            sel_trans: None,
            drag_from: None,
            graph_pan: EVec2::ZERO,
            new_ctl_buf: None,
            new_ctl_attach: None,
            new_ctl_dir: None,
            focus_prompt: false,
            confirm_delete_layer: None,
            confirm_delete_state: None,
            target: None,
            sel_anim: None,
            clip_doc: None,
            clip_dirty: false,
            playhead: 0.0,
            preview_playing: false,
            record: false,
            zoom: 120.0,
            row_scale: 1.0,
            row_filter: String::new(),
            label_w: ANIM_LABEL_W,
            curves: crate::anim_curves::CurveView::new(),
            scroll_off: egui::Vec2::ZERO,
            scroll_target: None,
            fit_pending: false,
            snap_fps: 0.0,
            sel_event: None,
            tab_visible: false,
            key_drag: None,
            expanded_nodes: HashSet::new(),
            lane_key_drag: None,
            sel_prop: None,
            prop_key_drag: None,
            record_restore: Vec::new(),
            last_scene_local: HashMap::new(),
            last_scene_props: HashMap::new(),
            last_scene_prop_strs: HashMap::new(),
            last_scene_frames: HashMap::new(),
            record_restore_props: Vec::new(),
            record_restore_prop_strs: Vec::new(),
            record_restore_frames: Vec::new(),
            new_anim_buf: None,
            clip_undo: Vec::new(),
            clip_redo: Vec::new(),
            sel_keys: Vec::new(),
            key_clipboard: Vec::new(),
            sheet_hovered: false,
            status_note: None,
            marquee: None,
            stretch_drag: None,
        }
    }
}

/// Push the current clip onto the undo stack — but only on the clean→dirty edge, so
/// one continuous edit gesture (a gizmo/DragValue drag, which holds `clip_dirty`
/// true until the pointer-up save) becomes a single undo step. Call this at the top
/// of any clip-mutating path, before it sets `clip_dirty = true`. Also clears redo.
pub(crate) fn snapshot_clip(st: &mut AnimUiState) {
    if !st.clip_dirty
        && let Some((_, d)) = &st.clip_doc
    {
        st.clip_undo.push(d.clone());
        if st.clip_undo.len() > 64 {
            st.clip_undo.remove(0);
        }
        st.clip_redo.clear();
    }
}

/// What clicking a dopesheet track selects back in the scene — a rigged mesh's
/// armature bone (by skeleton index) or a plain scene node.
pub(crate) enum TrackSelect {
    Bone(usize),
    Node(Entity),
}

/// Apply an undo (`redo=false`) or redo (`redo=true`) to the open clip: swap the
/// current doc with the top of the chosen stack, pushing the current onto the other.
/// Returns true if anything happened (so the caller marks the clip dirty to re-save).
pub(crate) fn clip_undo_redo(st: &mut AnimUiState, redo: bool) -> bool {
    let Some((key, cur)) = st.clip_doc.clone() else { return false };
    let taken = if redo { st.clip_redo.pop() } else { st.clip_undo.pop() };
    let Some(doc) = taken else { return false };
    if redo {
        st.clip_undo.push(cur);
    } else {
        st.clip_redo.push(cur);
    }
    st.clip_doc = Some((key, doc));
    st.sel_prop = None;
    st.sel_keys.clear();
    true
}

// The three "is this an animation asset" predicates moved to `anim` — they are
// file-extension tests, not UI, and the asset browser's classifier needs them
// in a build where this module is not compiled. Re-exported so every existing
// `anim_ui::is_*` call site still reads the same.
pub(crate) use crate::anim::{is_anim_clip, is_anim_ctl, is_sprite_anim};

use crate::timeline::{draw_ruler, ACCENT, EVENT_COLOR, KEY_COLOR, PLAYHEAD};

impl EditorTabViewer<'_> {
    // =========================================================================
    // Inspector: selected model asset — list packaged animations + extract.
    // =========================================================================
    pub fn model_asset_anim_ui(&mut self, ui: &mut egui::Ui, path: &str) {
        let names = self
            .anim_ui
            .probes
            .entry(path.to_string())
            .or_insert_with(|| floptle_assets::probe_animations(Path::new(path)))
            .clone();
        if names.is_empty() {
            ui.small("no animations in this model");
            return;
        }
        ui.separator();
        ui.strong(format!("▶ Animations ({})", names.len()));
        for n in &names {
            ui.label(format!("   ▶ {n}"));
        }
        // Which clips are already extracted?
        let stem = Path::new(path)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let extracted = names
            .iter()
            .filter(|n| {
                let safe: String = n
                    .chars()
                    .map(|c| if c == '/' || c == '\\' || c == ':' { '_' } else { c })
                    .collect();
                self.anim.clip(&format!("animations/{stem}/{safe}")).is_some()
            })
            .count();
        if extracted == names.len() {
            ui.small(format!("all extracted → animations/{stem}/"));
        }
        if ui
            .button("⬇ Extract animations")
            .on_hover_text(format!(
                "bake each clip to its own .anim.ron under animations/{stem}/ — standalone \
                 files you can organize freely, add to controllers, and put events on"
            ))
            .clicked()
        {
            self.cmd.extract_anims = Some(path.to_string());
        }
    }

    // =========================================================================
    // Inspector: selected clip asset — summary + events hint.
    // =========================================================================
    pub fn clip_asset_ui(&mut self, ui: &mut egui::Ui, path: &str) {
        let key = anim::clip_asset_key(Path::new(path), self.project_root);
        let sprite = is_sprite_anim(path);
        ui.label(if sprite { "sprite animation" } else { "animation clip" });
        if let Some(doc) = self.anim.clip(&key) {
            ui.small(format!(
                "{} · {:.2}s · {} channel(s) · {} event(s)",
                doc.name,
                doc.duration,
                doc.channels.len(),
                doc.events.len()
            ));
            if !doc.source_model.is_empty() {
                ui.small(format!("from {}", doc.source_model));
            }
            if sprite {
                // Editing it in the timeline would mean saving an .anim.ron over
                // a .spriteanim.ron — the same clip in the other shape, and the
                // frame list, the fps and the holds gone. Better to say so than
                // to open a doc whose save destroys the file it came from.
                ui.small(
                    "a list of frames — edit the .spriteanim.ron file itself, or drag it into a \
                     controller and it plays like any other clip",
                );
            } else {
                ui.small("add it to a controller (drag into the graph window), then edit keys/events in the Animating tab");
            }
        } else if sprite {
            ui.small("(unreadable sprite animation — check fps, loop and frames)");
        } else {
            ui.small("(unreadable clip file)");
        }
    }

    // =========================================================================
    // Inspector: selected controller asset.
    // =========================================================================
    pub fn ctl_asset_ui(&mut self, ui: &mut egui::Ui, path: &str) {
        let key = anim::asset_key(Path::new(path), self.project_root, floptle_scene::ANIM_CTL_EXT);
        ui.label("animation controller");
        if let Some(doc) = self.anim.controller(&key) {
            let states: usize = doc.layers.iter().map(|l| l.states.len()).sum();
            ui.small(format!("{} layer(s) · {states} state(s)", doc.layers.len()));
        }
        if ui.button("◎ Open in graph editor").clicked() {
            self.cmd.open_anim_graph = Some(key);
        }
    }

}

// =============================================================================
// Inspector: the Animation Controller component section on a node. A free
// function (not a viewer method) so the Inspector can call it while its own
// `world`/`cmd` reborrows are live.
// =============================================================================
pub fn anim_component_ui(
    ui: &mut egui::Ui,
    e: Entity,
    world: &floptle_core::World,
    anim: &anim::AnimSystem,
    anim_ui: &mut AnimUiState,
    cmd: &mut EditorCmd,
) {
    let Some(key) = world.get::<AnimController>(e).map(|c| c.asset.clone()) else {
        return;
    };
    let remove = crate::inspector::component_header_no_copy(ui, "▶ Animation Controller", true);
    if remove {
        cmd.set_anim_controller = Some((e, None));
        return;
    }
    ui.indent("anim_ctl_props", |ui| {
        let missing = anim.controller(&key).is_none();
        ui.horizontal_wrapped(|ui| {
            ui.label("controller");
            let label = if missing { format!("⚠ {key}") } else { key.clone() };
            // A ComboBox's `.width()` is a minimum and its default wrap mode is
            // Extend, so an asset key like `anim/characters/player_locomotion`
            // sized the button to the whole path — off the edge of a panel that
            // has no horizontal scrollbar, leaving the caption and nothing else.
            egui::ComboBox::from_id_salt("anim-ctl-pick")
                .width(crate::responsive::fit_here(ui, 220.0))
                .wrap_mode(egui::TextWrapMode::Truncate)
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for (k, _) in anim.controllers.iter() {
                        if ui.selectable_label(*k == key, k).clicked() && *k != key {
                            cmd.set_anim_controller = Some((e, Some(k.clone())));
                        }
                    }
                });
        });
        if missing {
            ui.colored_label(
                Color32::from_rgb(230, 160, 80),
                "controller asset not found — pick another or create one",
            );
        }
        ui.horizontal(|ui| {
            if ui.button("◎ Edit graph").clicked() {
                cmd.open_anim_graph = Some(key.clone());
            }
            if ui
                .button("✏ Animate")
                .on_hover_text("open the Animating timeline bound to this node")
                .clicked()
            {
                anim_ui.target = Some(e);
                cmd.focus_animating = true;
            }
        });
        if let Some(doc) = anim.controller(&key) {
            let states: usize = doc.layers.iter().map(|l| l.states.len()).sum();
            ui.small(format!(
                "{} layer(s) · {states} state(s) · default fade {:.2}s{}",
                doc.layers.len(),
                doc.default_fade,
                doc.sample_fps.map(|f| format!(" · stepped {f:.0} fps")).unwrap_or_default()
            ));
        }
    });
    ui.add_space(4.0);
}

/// The bound node's animation controller and what it plays: the controller
/// key, its states as `(name, clip)` pairs, and how many states play each
/// clip file.
struct AnimStates {
    ctl_key: Option<String>,
    states: Vec<(String, String)>,
    clip_users: HashMap<String, usize>,
}


impl EditorTabViewer<'_> {

    // =========================================================================
    // The Animation Controller graph tab (dockable — resize/move it freely).
    // =========================================================================
    pub fn anim_graph_tab_ui(&mut self, ui: &mut egui::Ui) {
        // Sync the working copy with the selected key.
        if self.anim_ui.graph_doc.is_none()
            && let Some(key) = self.anim_ui.graph_key.clone() {
                self.anim_ui.graph_doc = self.anim.controller(&key).cloned();
            }
        self.anim_graph_ui(ui);
    }

    fn flush_graph(&mut self, force: bool) {
        if self.anim_ui.graph_dirty
            && (force || !self.pointer_down)
        {
            if let (Some(key), Some(doc)) = (&self.anim_ui.graph_key, &self.anim_ui.graph_doc) {
                self.anim.save_controller(self.project_root, key, doc);
            }
            self.anim_ui.graph_dirty = false;
        }
    }

    /// Break clip sharing in controller `k`: every state that plays a clip an
    /// earlier state already plays gets its own copy of that clip file, named
    /// after the state. With `only = Some(state)`, just that one state is split
    /// (the rest keep sharing). Returns how many copies were made.
    ///
    /// Sharing is a legitimate authoring choice, so this is never automatic —
    /// but it is one click, because the alternative (hand-editing the `.actl.ron`
    /// and copying files) is how an afternoon of animation gets lost.
    fn unshare_clips(&mut self, k: &str, only: Option<&str>) -> usize {
        // The graph window may hold unsaved edits to this same controller.
        if self.anim_ui.graph_key.as_deref() == Some(k) {
            self.flush_graph(true);
        }
        let Some(mut cdoc) = self.anim.controller(k).cloned() else { return 0 };
        let mut claimed: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut split = 0usize;
        for layer in cdoc.layers.iter_mut() {
            for st in layer.states.iter_mut() {
                if st.clip.is_empty() {
                    continue;
                }
                let res = self.anim.resolve_clip_key(&st.clip).unwrap_or_else(|| st.clip.clone());
                let take_copy = match only {
                    Some(o) => st.name == o,
                    None => !claimed.insert(res.clone()),
                };
                if !take_copy {
                    continue;
                }
                // **A sprite animation cannot be copied this way.** Its file is a
                // frame list with a frame rate and per-frame holds; the copy
                // would be written as a baked `.anim.ron` with none of those,
                // and the state would silently move to a different, lesser
                // clip. Sharing a sprite clip between states is fine — it is
                // one animation, which is what sharing means — so this is left
                // shared and said out loud.
                if self.anim.is_sprite_clip(&res) {
                    self.anim_ui.status_note = Some((
                        format!("{res} is a sprite animation — copy the .spriteanim.ron file itself"),
                        6.0,
                    ));
                    continue;
                }
                let Some(mut doc) = self.anim.clip(&res).cloned() else { continue };
                doc.name = st.name.clone();
                let key = crate::anim::new_clip_key(self.project_root, &st.name);
                self.anim.save_clip(self.project_root, &key, &doc);
                st.clip = key;
                split += 1;
            }
        }
        if split > 0 {
            self.anim.save_controller(self.project_root, k, &cdoc);
            if self.anim_ui.graph_key.as_deref() == Some(k) {
                self.anim_ui.graph_doc = None; // reload with the new clip refs
                self.anim_ui.graph_dirty = false;
            }
            self.anim_ui.clip_doc = None; // re-resolve against the new key
        }
        split
    }

    fn anim_graph_ui(&mut self, ui: &mut egui::Ui) {
        let st = &mut *self.anim_ui;
        // ---- header: controller pick / create + controller-wide knobs ----
        ui.horizontal(|ui| {
            ui.label("controller");
            let cur = st.graph_key.clone().unwrap_or_else(|| "(pick)".into());
            egui::ComboBox::from_id_salt("graph-ctl")
                .selected_text(cur.clone())
                .show_ui(ui, |ui| {
                    let keys: Vec<String> =
                        self.anim.controllers.iter().map(|(k, _)| k.clone()).collect();
                    for k in keys {
                        if ui.selectable_label(Some(&k) == st.graph_key.as_ref(), &k).clicked() {
                            st.graph_key = Some(k.clone());
                            st.graph_doc = self.anim.controller(&k).cloned();
                            st.graph_dirty = false;
                            st.graph_layer = 0;
                            st.sel_state = None;
                            st.sel_trans = None;
                        }
                    }
                });
            if ui.button("✚ New…").clicked() {
                st.new_ctl_buf = Some(String::new());
                st.focus_prompt = true;
            }
            if let Some(doc) = st.graph_doc.as_mut() {
                ui.separator();
                ui.label("default fade");
                if ui
                    .add(egui::DragValue::new(&mut doc.default_fade).speed(0.01).range(0.0..=5.0).suffix("s"))
                    .changed()
                {
                    st.graph_dirty = true;
                }
                let mut stepped = doc.sample_fps.is_some();
                if ui
                    .checkbox(&mut stepped, "stepped")
                    .on_hover_text("retro choppy playback: sample every animation on a fixed frame grid (states can override with their own fps)")
                    .changed()
                {
                    doc.sample_fps = if stepped { Some(12.0) } else { None };
                    st.graph_dirty = true;
                }
                if let Some(fps) = doc.sample_fps.as_mut()
                    && ui.add(egui::DragValue::new(fps).speed(0.2).range(1.0..=60.0).suffix(" fps")).changed() {
                        st.graph_dirty = true;
                    }
                use floptle_scene::AnimCullingDoc as C;
                let label = |c: C| match c {
                    C::Always => "animate always",
                    C::WhenVisible => "only when visible",
                    C::Reduced => "reduced when far",
                };
                egui::ComboBox::from_id_salt("anim-ctl-culling")
                    .selected_text(label(doc.culling))
                    .show_ui(ui, |ui| {
                        for c in [C::Always, C::WhenVisible, C::Reduced] {
                            if ui.selectable_value(&mut doc.culling, c, label(c)).changed() {
                                st.graph_dirty = true;
                            }
                        }
                    })
                    .response
                    .on_hover_text(
                        "When an animator using this controller does its work. \"Only when visible\" \
                         skips a hidden or off-screen model and catches it up when it comes back. \
                         \"Reduced when far\" also poses every third frame past 30 m. Keep \"always\" \
                         when something must follow a bone while nobody is looking at it.",
                    );
            }
        });
        // New-controller prompt.
        if let Some(buf) = st.new_ctl_buf.as_mut() {
            let mut done = false;
            let mut cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
            ui.horizontal(|ui| {
                ui.label("name");
                let resp = ui.text_edit_singleline(buf);
                if st.focus_prompt {
                    resp.request_focus();
                    st.focus_prompt = false;
                }
                if (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                    || ui.button("Create").clicked()
                {
                    done = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
                if let Some(e) = st.new_ctl_attach {
                    let n = self
                        .entity_names
                        .iter()
                        .find(|(x, _)| *x == e)
                        .map(|(_, n)| n.clone())
                        .unwrap_or_else(|| "the selected node".into());
                    ui.small(format!("→ will attach to \"{n}\""));
                }
                if let Some(d) = &st.new_ctl_dir {
                    ui.small(format!("in {d}/"));
                }
            });
            if done && !buf.trim().is_empty() {
                let name = buf.trim().to_string();
                let key =
                    anim::new_controller_key(self.project_root, st.new_ctl_dir.as_deref(), &name);
                let doc = AnimControllerDoc::default();
                self.anim.save_controller(self.project_root, &key, &doc);
                // Add-Component flow: attach the fresh controller to the node.
                if let Some(e) = st.new_ctl_attach.take() {
                    self.cmd.set_anim_controller = Some((e, Some(key.clone())));
                }
                self.cmd.refresh_assets = true; // show the new file in the browser
                st.graph_key = Some(key);
                st.graph_doc = Some(doc);
                st.graph_dirty = false;
                st.graph_layer = 0;
                st.new_ctl_buf = None;
            } else if cancel || done {
                st.new_ctl_buf = None;
                st.new_ctl_attach = None;
                st.new_ctl_dir = None;
            }
        }
        let Some(doc) = st.graph_doc.as_mut() else {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.weak("Pick a controller above, or create one — then drag clips from the Assets browser into the graph.");
            });
            return;
        };
        ui.separator();

        // ---- layers strip ----
        ui.horizontal(|ui| {
            ui.label("layers");
            ui.small("(left = base, right = higher priority)").on_hover_text(
                "a playing state on a higher layer overrides the nodes it animates; \
                 everything else shows the layers below",
            );
            let mut remove: Option<usize> = None;
            for i in 0..doc.layers.len() {
                let sel = st.graph_layer == i;
                let resp = ui.selectable_label(sel, &doc.layers[i].name);
                if resp.clicked() {
                    st.graph_layer = i;
                    st.sel_state = None;
                    st.sel_trans = None;
                }
                resp.context_menu(|ui| {
                    if doc.layers.len() > 1 && ui.button("🗑 Delete layer…").clicked() {
                        remove = Some(i); // asks for confirmation below
                        ui.close();
                    }
                    if i > 0 && ui.button("⬅ Move down (lower priority)").clicked() {
                        doc.layers.swap(i, i - 1);
                        // keep the selection on the layer the user had selected
                        if st.graph_layer == i {
                            st.graph_layer = i - 1;
                        } else if st.graph_layer == i - 1 {
                            st.graph_layer = i;
                        }
                        st.graph_dirty = true;
                        ui.close();
                    }
                    if i + 1 < doc.layers.len() && ui.button("➡ Move up (higher priority)").clicked() {
                        doc.layers.swap(i, i + 1);
                        if st.graph_layer == i {
                            st.graph_layer = i + 1;
                        } else if st.graph_layer == i + 1 {
                            st.graph_layer = i;
                        }
                        st.graph_dirty = true;
                        ui.close();
                    }
                });
            }
            if let Some(i) = remove {
                st.confirm_delete_layer = Some(i);
            }
            if ui.button("✚").on_hover_text("add a layer (e.g. an Attack layer above Movement)").clicked() {
                let n = doc.layers.len();
                doc.layers.push(floptle_scene::AnimLayerDoc {
                    name: format!("Layer{n}"),
                    weight: 1.0,
                    states: Vec::new(),
                    default_state: None,
                    transitions: Vec::new(),
                    additive: false, mask: Vec::new(),
                });
                st.graph_layer = doc.layers.len() - 1;
                st.graph_dirty = true;
            }
        });
        // Deleting a layer erases all its states + transitions from the asset —
        // confirm first (asset edits are outside scene undo).
        if let Some(i) = st.confirm_delete_layer {
            if i >= doc.layers.len() {
                st.confirm_delete_layer = None;
            } else {
                let name = doc.layers[i].name.clone();
                ui.horizontal(|ui| {
                    ui.colored_label(
                        Color32::from_rgb(230, 160, 80),
                        format!("Delete layer \"{name}\" and everything in it? This edits the asset file and can't be undone."),
                    );
                    if ui.button("🗑 Delete").clicked() {
                        doc.layers.remove(i);
                        if st.graph_layer >= i && st.graph_layer > 0 {
                            st.graph_layer -= 1;
                        }
                        st.sel_state = None;
                        st.sel_trans = None;
                        st.graph_dirty = true;
                        st.confirm_delete_layer = None;
                    }
                    if ui.button("Cancel").clicked() {
                        st.confirm_delete_layer = None;
                    }
                });
            }
        }
        st.graph_layer = st.graph_layer.min(doc.layers.len().saturating_sub(1));
        let li = st.graph_layer;
        ui.horizontal(|ui| {
            let layer = &mut doc.layers[li];
            ui.label("name");
            if ui.add(egui::TextEdit::singleline(&mut layer.name).desired_width(110.0)).changed() {
                st.graph_dirty = true;
            }
            ui.label("weight");
            if ui.add(egui::Slider::new(&mut layer.weight, 0.0..=1.0)).changed() {
                st.graph_dirty = true;
            }
            if let Some(d) = &layer.default_state {
                ui.small(format!("default: {d}"));
            } else {
                ui.small("no default state (right-click a node)");
            }
        });
        if let Some(nm) = st.confirm_delete_state.clone() {
            let layer = &mut doc.layers[li];
            if !layer.states.iter().any(|s| s.name == nm) {
                st.confirm_delete_state = None;
            } else {
                let links = layer.transitions.iter().filter(|t| t.from == nm || t.to == nm).count();
                ui.horizontal(|ui| {
                    ui.colored_label(
                        Color32::from_rgb(230, 160, 80),
                        format!(
                            "Delete state \"{nm}\" and its {links} transition(s)? This edits the asset file and can't be undone."
                        ),
                    );
                    if ui.button("🗑 Delete").clicked() {
                        layer.states.retain(|s| s.name != nm);
                        layer.transitions.retain(|t| t.from != nm && t.to != nm);
                        if layer.default_state.as_ref() == Some(&nm) {
                            layer.default_state = None;
                        }
                        st.sel_state = None;
                        st.graph_dirty = true;
                        st.confirm_delete_state = None;
                    }
                    if ui.button("Cancel").clicked() {
                        st.confirm_delete_state = None;
                    }
                });
            }
        }

        // ---- canvas (left) + selection panel (right) ----
        let panel_w = 210.0;
        ui.horizontal_top(|ui| {
            let canvas_w = (ui.available_width() - panel_w - 8.0).max(200.0);
            let canvas_h = ui.available_height().max(200.0);
            let (canvas_rect, canvas_resp) =
                ui.allocate_exact_size(egui::vec2(canvas_w, canvas_h), Sense::click_and_drag());
            self.graph_canvas(ui, canvas_rect, canvas_resp);
            ui.separator();
            ui.vertical(|ui| {
                ui.set_width(panel_w - 12.0);
                self.graph_side_panel(ui);
            });
        });

        self.flush_graph(false);
    }

    /// The node-graph canvas for the selected layer.
    fn graph_canvas(&mut self, ui: &mut egui::Ui, rect: Rect, bg_resp: egui::Response) {
        let cmd = &mut *self.cmd;
        let anim: &anim::AnimSystem = &*self.anim;
        let world: &floptle_core::World = &*self.world;
        let project_root = self.project_root;
        let st = &mut *self.anim_ui;
        let Some(doc) = st.graph_doc.as_mut() else { return };
        let default_fade = doc.default_fade;
        let li = st.graph_layer.min(doc.layers.len().saturating_sub(1));
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);

        // Pan with a background drag (nodes consume their own drags first).
        if bg_resp.dragged() && st.drag_from.is_none() {
            st.graph_pan += bg_resp.drag_delta();
        }
        if bg_resp.clicked() {
            st.sel_state = None;
            st.sel_trans = None;
        }

        let node_size = egui::vec2(150.0, 52.0);
        let origin = rect.min + st.graph_pan + egui::vec2(16.0, 16.0);
        let node_rect = |pos: [f32; 2]| Rect::from_min_size(origin + EVec2::from(pos), node_size);

        let layer = &mut doc.layers[li];
        // ---- transitions (under nodes) ----
        for tr in layer.transitions.iter() {
            let (Some(a), Some(b)) = (
                layer.states.iter().find(|s| s.name == tr.from),
                layer.states.iter().find(|s| s.name == tr.to),
            ) else {
                continue;
            };
            let (ra, rb) = (node_rect(a.pos), node_rect(b.pos));
            let (mut pa, mut pb) = (ra.center(), rb.center());
            // Offset paired A↔B arrows so both stay visible.
            let dir = (pb - pa).normalized();
            let perp = egui::vec2(-dir.y, dir.x) * 7.0;
            if layer.transitions.iter().any(|o| o.from == tr.to && o.to == tr.from) {
                pa += perp;
                pb += perp;
            }
            let selected = st.sel_trans.as_ref() == Some(&(tr.from.clone(), tr.to.clone()));
            let fade_in =
                layer.states.iter().find(|s| s.name == tr.to).and_then(|s| s.fade_in);
            let eff_fade = fade_in.unwrap_or(tr.fade);
            let col = if selected {
                ACCENT
            } else if eff_fade <= 0.0 || fade_in.is_some() {
                Color32::from_rgb(235, 170, 90)
            } else {
                ui.visuals().weak_text_color()
            };
            painter.line_segment([pa, pb], Stroke::new(if selected { 2.5 } else { 1.5 }, col));
            // Arrowhead at 62% along (so double arrows read directionally).
            let tip = pa + (pb - pa) * 0.62;
            let d = dir * 9.0;
            let p = egui::vec2(-dir.y, dir.x) * 5.0;
            painter.line_segment([tip, tip - d + p], Stroke::new(2.0, col));
            painter.line_segment([tip, tip - d - p], Stroke::new(2.0, col));
            let label = match fade_in {
                Some(f) if f <= 0.0 => "⚡ instant".to_string(),
                Some(f) => format!("⇥ {f:.2}s"), // state override wins
                None => format!("{:.2}s", tr.fade),
            };
            painter.text(
                pa + (pb - pa) * 0.5 + egui::vec2(0.0, -10.0),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(10.5),
                col,
            );
            // Click-select an arrow (distance to segment).
            if bg_resp.clicked()
                && let Some(cur) = ui.ctx().pointer_interact_pos()
                    && seg_dist2(cur, pa, pb) < 7.0 {
                        st.sel_trans = Some((tr.from.clone(), tr.to.clone()));
                        st.sel_state = None;
                    }
            // (Deletion goes through the side panel's 🗑 button — a raw Delete
            // keypress here would collide with the scene's delete shortcut.)
        }

        // ---- nodes ----
        let mut hovered_node: Option<String> = None;
        for si in 0..layer.states.len() {
            let (name, clip, fade_in, fps, looped) = {
                let s = &layer.states[si];
                (s.name.clone(), s.clip.clone(), s.fade_in, s.fps, s.looped)
            };
            let r = node_rect(layer.states[si].pos);
            if !rect.intersects(r) {
                // keep interactions sane; still draw (egui clips to painter rect)
            }
            let id = ui.id().with(("anim-state", li, si));
            let resp = ui.interact(r, id, Sense::click_and_drag());
            if resp.hovered() {
                hovered_node = Some(name.clone());
            }
            if resp.dragged() && st.drag_from.is_none() {
                layer.states[si].pos[0] += resp.drag_delta().x;
                layer.states[si].pos[1] += resp.drag_delta().y;
                st.graph_dirty = true;
            }
            if resp.clicked() {
                st.sel_state = Some(name.clone());
                st.sel_trans = None;
            }
            let is_default = layer.default_state.as_ref() == Some(&name);
            let selected = st.sel_state.as_ref() == Some(&name);
            let missing = anim.clip(&clip).is_none();
            let fill = if selected {
                ui.visuals().selection.bg_fill.gamma_multiply(0.6)
            } else {
                ui.visuals().widgets.inactive.bg_fill
            };
            painter.rect_filled(r, 6.0, fill);
            let stroke_col = if selected {
                ACCENT
            } else if is_default {
                Color32::from_rgb(120, 200, 140)
            } else {
                ui.visuals().widgets.inactive.fg_stroke.color
            };
            painter.rect_stroke(r, 6.0, Stroke::new(if selected { 2.0 } else { 1.2 }, stroke_col), StrokeKind::Inside);
            let title = if is_default { format!("▶ {name}") } else { name.clone() };
            painter.text(
                r.min + egui::vec2(8.0, 10.0),
                Align2::LEFT_CENTER,
                title,
                FontId::proportional(13.0),
                ui.visuals().strong_text_color(),
            );
            let mut sub = clip.rsplit('/').next().unwrap_or(&clip).to_string();
            if missing {
                sub = format!("⚠ {sub}");
            }
            let mut badges = String::new();
            match fade_in {
                Some(f) if f <= 0.0 => badges.push('⚡'),
                Some(f) => badges.push_str(&format!("⇥{f:.2}s")),
                None => {}
            }
            if let Some(f) = fps {
                badges.push_str(&format!(" {f:.0}fps"));
            }
            if !looped {
                badges.push_str(" ⏹once");
            }
            painter.text(
                r.min + egui::vec2(8.0, 28.0),
                Align2::LEFT_CENTER,
                sub,
                FontId::proportional(10.5),
                if missing { Color32::from_rgb(230, 150, 90) } else { ui.visuals().weak_text_color() },
            );
            if !badges.is_empty() {
                painter.text(
                    r.min + egui::vec2(8.0, 42.0),
                    Align2::LEFT_CENTER,
                    badges,
                    FontId::proportional(10.0),
                    Color32::from_rgb(235, 170, 90),
                );
            }
            // Transition port: a circle on the right edge; drag it to another
            // node to create a transition.
            let port = Pos2::new(r.right() - 8.0, r.center().y);
            let port_r = Rect::from_center_size(port, egui::vec2(16.0, 16.0));
            let port_resp = ui.interact(port_r, id.with("port"), Sense::click_and_drag());
            painter.circle_filled(port, 5.0, if port_resp.hovered() { ACCENT } else { stroke_col });
            if port_resp.drag_started() {
                st.drag_from = Some(name.clone());
            }
            resp.context_menu(|ui| {
                if ui.button("▶ Set as default state").clicked() {
                    layer.default_state = Some(name.clone());
                    st.graph_dirty = true;
                    ui.close();
                }
                if ui.button("✏ Edit keys/events (Animating)").clicked() {
                    // Bind the Animating tab to a scene node actually using this
                    // controller, so the jump lands on the right timeline.
                    if let Some(key) = &st.graph_key {
                        let stem = key.rsplit('/').next().unwrap_or(key);
                        let target = world.query::<AnimController>().find_map(|(e, c)| {
                            (c.asset == *key
                                || c.asset.rsplit('/').next() == Some(stem))
                            .then_some(e)
                        });
                        if let Some(t) = target {
                            st.target = Some(t);
                        }
                    }
                    st.sel_anim = Some(name.clone());
                    st.clip_doc = None;
                    cmd.focus_animating = true;
                    ui.close();
                }
                if ui.button("🗑 Delete state").clicked() {
                    st.confirm_delete_state = Some(name.clone());
                    ui.close();
                }
            });
        }

        // ---- live transition drag ----
        if let Some(from) = st.drag_from.clone() {
            if let Some(cur) = ui.ctx().pointer_hover_pos()
                && let Some(s) = layer.states.iter().find(|s| s.name == from) {
                    let r = node_rect(s.pos);
                    painter.line_segment(
                        [Pos2::new(r.right() - 8.0, r.center().y), cur],
                        Stroke::new(2.0, ACCENT),
                    );
                }
            if ui.input(|i| i.pointer.any_released()) {
                if let Some(to) = hovered_node.filter(|n| *n != from)
                    && !layer.transitions.iter().any(|t| t.from == from && t.to == to) {
                        layer.transitions.push(AnimTransitionDoc {
                            from: from.clone(),
                            to: to.clone(),
                            fade: default_fade,
                        });
                        st.sel_trans = Some((from, to));
                        st.sel_state = None;
                        st.graph_dirty = true;
                    }
                st.drag_from = None;
            }
        }

        // ---- drop a clip asset onto the canvas → a new state ----
        let payload = egui::DragAndDrop::payload::<AssetPayload>(ui.ctx());
        if let Some(p) = payload
            && is_anim_clip(&p.path)
                && let Some(cur) = ui.ctx().pointer_hover_pos()
                    && rect.contains(cur) {
                        painter.rect_stroke(rect.shrink(2.0), 4.0, Stroke::new(2.0, ACCENT), StrokeKind::Inside);
                        painter.text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "drop to add state",
                            FontId::proportional(14.0),
                            ACCENT,
                        );
                        if ui.input(|i| i.pointer.any_released()) {
                            let key = anim::clip_asset_key(Path::new(&p.path), project_root);
                            let base = key.rsplit('/').next().unwrap_or("Anim").to_string();
                            let mut name = base.clone();
                            let mut n = 2;
                            while layer.states.iter().any(|s| s.name == name) {
                                name = format!("{base}{n}");
                                n += 1;
                            }
                            let drop_pos = cur - origin - node_size * 0.5;
                            layer.states.push(AnimStateDoc {
                                name: name.clone(),
                                clip: key,
                                speed: 1.0,
                                looped: true,
                                fade_in: None,
                                fps: None,
                                pos: [drop_pos.x, drop_pos.y],
                                blend: None, mirror: false,
                            });
                            if layer.default_state.is_none() {
                                layer.default_state = Some(name.clone());
                            }
                            st.sel_state = Some(name);
                            st.graph_dirty = true;
                            egui::DragAndDrop::clear_payload(ui.ctx());
                        }
                    }

        if layer.states.is_empty() {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "drag animation clips (▶ .anim.ron / .spriteanim.ron) from Assets here",
                FontId::proportional(13.0),
                ui.visuals().weak_text_color(),
            );
        }
    }

    /// Right-hand properties panel of the graph window (selected state /
    /// transition).
    fn graph_side_panel(&mut self, ui: &mut egui::Ui) {
        let st = &mut *self.anim_ui;
        let Some(doc) = st.graph_doc.as_mut() else { return };
        let li = st.graph_layer.min(doc.layers.len().saturating_sub(1));
        let layer = &mut doc.layers[li];
        if let Some(sel) = st.sel_state.clone() {
            let Some(si) = layer.states.iter().position(|s| s.name == sel) else {
                st.sel_state = None;
                return;
            };
            ui.strong("State");
            let mut rename: Option<(String, String)> = None;
            {
                let s = &mut layer.states[si];
                ui.horizontal(|ui| {
                    ui.label("name");
                    let mut name = s.name.clone();
                    let resp = ui.add(egui::TextEdit::singleline(&mut name).desired_width(120.0));
                    if resp.changed() && !name.trim().is_empty() {
                        rename = Some((s.name.clone(), name.trim().to_string()));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("clip");
                    let cur = s.clip.rsplit('/').next().unwrap_or(&s.clip).to_string();
                    egui::ComboBox::from_id_salt("state-clip")
                        .selected_text(cur)
                        .width(130.0)
                        .show_ui(ui, |ui| {
                            let keys: Vec<String> =
                                self.anim.clips.iter().map(|(k, _)| k.clone()).collect();
                            for k in keys {
                                if ui.selectable_label(s.clip == k, &k).clicked() {
                                    s.clip = k.clone();
                                    st.graph_dirty = true;
                                }
                            }
                        });
                });
                if ui
                    .add(egui::DragValue::new(&mut s.speed).speed(0.02).range(0.05..=8.0).prefix("speed "))
                    .changed()
                {
                    st.graph_dirty = true;
                }
                if ui.checkbox(&mut s.looped, "looped").changed() {
                    st.graph_dirty = true;
                }
                let mut override_in = s.fade_in.is_some();
                if ui
                    .checkbox(&mut override_in, "⇥ override incoming fades")
                    .on_hover_text("EVERY transition into this state uses this fade time instead of the arrows/default. Set it to 0 for a guaranteed instant snap — even with stepped playback it lands exactly on frame 0.")
                    .changed()
                {
                    s.fade_in = if override_in { Some(0.0) } else { None };
                    st.graph_dirty = true;
                }
                if let Some(f) = s.fade_in.as_mut() {
                    if ui
                        .add(egui::DragValue::new(f).speed(0.01).range(0.0..=5.0).prefix("fade in ").suffix("s"))
                        .changed()
                    {
                        st.graph_dirty = true;
                    }
                    if *f <= 0.0 {
                        ui.small("⚡ 0 = always instant");
                    }
                }
                let mut own_fps = s.fps.is_some();
                if ui
                    .checkbox(&mut own_fps, "own stepped fps")
                    .on_hover_text("override the controller-wide stepped playback for just this state")
                    .changed()
                {
                    s.fps = if own_fps { Some(8.0) } else { None };
                    st.graph_dirty = true;
                }
                if let Some(f) = s.fps.as_mut()
                    && ui.add(egui::DragValue::new(f).speed(0.2).range(1.0..=60.0).suffix(" fps")).changed() {
                        st.graph_dirty = true;
                    }
            }
            if let Some((old, new)) = rename
                && !layer.states.iter().any(|s| s.name == new) {
                    if let Some(s) = layer.states.iter_mut().find(|s| s.name == old) {
                        s.name = new.clone();
                    }
                    for t in layer.transitions.iter_mut() {
                        if t.from == old {
                            t.from = new.clone();
                        }
                        if t.to == old {
                            t.to = new.clone();
                        }
                    }
                    if layer.default_state.as_ref() == Some(&old) {
                        layer.default_state = Some(new.clone());
                    }
                    st.sel_state = Some(new);
                    st.graph_dirty = true;
                }
            ui.separator();
            if ui.button("▶ Set as default").clicked() {
                layer.default_state = Some(sel.clone());
                st.graph_dirty = true;
            }
            ui.small("drag the ○ port onto another state to add a transition");
        } else if let Some((from, to)) = st.sel_trans.clone() {
            ui.strong("Transition");
            ui.label(format!("{from} → {to}"));
            let target_fade_in =
                layer.states.iter().find(|s| s.name == to).and_then(|s| s.fade_in);
            if let Some(f) = target_fade_in {
                ui.colored_label(
                    Color32::from_rgb(235, 170, 90),
                    if f <= 0.0 {
                        "⚡ the target overrides ALL incoming fades to 0 (instant) — this arrow's fade is ignored".to_string()
                    } else {
                        format!("⇥ the target overrides ALL incoming fades to {f:.2}s — this arrow's fade is ignored")
                    },
                );
            }
            if let Some(tr) = layer.transitions.iter_mut().find(|t| t.from == from && t.to == to) {
                if ui
                    .add(egui::DragValue::new(&mut tr.fade).speed(0.01).range(0.0..=5.0).prefix("fade ").suffix("s"))
                    .changed()
                {
                    st.graph_dirty = true;
                }
                ui.small("0 = snap. States without an explicit transition use the controller's default fade.");
            }
            if ui.button("🗑 Delete transition").clicked() {
                layer.transitions.retain(|t| !(t.from == from && t.to == to));
                st.sel_trans = None;
                st.graph_dirty = true;
            }
        } else {
            ui.weak("Click a state or a transition arrow to edit it.");
            ui.add_space(6.0);
            ui.small("• drag a ▶ clip from Assets onto the canvas to add a state");
            ui.small("• drag the ○ port between states to add a transition");
            ui.small("• right-click a state for default / delete");
            ui.small("• fades: default on the controller, per-arrow overrides, ⇥ per-state override (0 = ⚡ instant)");
        }
    }

    // =========================================================================
    // The Animating tab (dopesheet timeline).
    // =========================================================================
    pub fn animating_ui(&mut self, ui: &mut egui::Ui) {
        self.anim_ui.tab_visible = true;
        let candidates = self.anim_candidates();
        let Some(target) = self.anim_ui.target else {
            self.anim_no_target_ui(ui, &candidates);
            return;
        };
        let st = self.anim_states(target);
        self.anim_top_bar(ui, target, &candidates, &st);
        self.anim_new_prompt(ui, target, &st);

        let Some(sel_anim) = self.anim_ui.sel_anim.clone() else {
            ui.add_space(10.0);
            ui.weak("No animations yet — click ✚ New… above to author one, or ⬇ Extract a model's embedded clips.");
            return;
        };
        let resolved = self.anim_clip_key(&sel_anim, &st.states);
        // A sprite clip is a frame list, not lanes of keys, and the timeline can
        // only write the second shape — onto a different filename, leaving two
        // files claiming one key. So it plays here and is edited as its file.
        if let Some(res) = resolved.as_ref().filter(|k| self.anim.is_sprite_clip(k)) {
            self.anim_sprite_clip_ui(ui, res);
            return;
        }
        self.anim_load_clip_doc(&resolved);
        self.anim_shared_clip_guard(ui, &sel_anim, &resolved, &st);

        ui.separator();
        if self.anim_ui.clip_doc.is_some() {
            self.timeline_ui(ui, target);
            self.property_tracks_ui(ui, target);
        } else {
            ui.weak(
                "This animation is embedded in the model. ⬇ Extract animations (select the model \
                 asset in the browser) to edit keys and events.",
            );
            // Still allow preview scrubbing of embedded clips via a bare ruler.
            self.bare_ruler_ui(ui, target, &sel_anim);
        }

        // (Record diffing runs in the render loop before the preview re-applies
        // the clip — see anim_ui::record_scan.)

        // Save coalescing for clip edits.
        if self.anim_ui.clip_dirty && !self.pointer_down {
            if let Some((k, d)) = self.anim_ui.clip_doc.clone() {
                self.anim.save_clip(self.project_root, &k, &d);
            }
            self.anim_ui.clip_dirty = false;
        }
    }


    /// The nodes the Animating tab can bind to, after re-checking the bound one
    /// and defaulting to the selection.
    fn anim_candidates(&mut self) -> Vec<(Entity, String)> {
        // ---- resolve the bound node ----
        let valid = |e: Entity, viewer: &Self| {
            viewer.world.get::<AnimController>(e).is_some()
                || matches!(viewer.world.get::<Matter>(e), Some(Matter::Mesh { asset_path })
                    if viewer.mesh_registry.get(asset_path).is_some_and(|m| m.rig.is_some()))
        };
        if let Some(t) = self.anim_ui.target
            && !valid(t, self) {
                self.anim_ui.target = None;
            }
        if self.anim_ui.target.is_none()
            && let Some(&sel) = self.selection.last()
                && valid(sel, self) {
                    self.anim_ui.target = Some(sel);
                }
        let candidates: Vec<(Entity, String)> = self
            .entity_names
            .iter()
            .filter(|(e, _)| valid(*e, self))
            .map(|(e, n)| (*e, n.clone()))
            .collect();
        candidates
    }

    /// What the tab shows with nothing bound: the hint, and the candidates as buttons.
    fn anim_no_target_ui(&mut self, ui: &mut egui::Ui, candidates: &[(Entity, String)]) {
        ui.add_space(12.0);
        ui.vertical_centered(|ui| {
            ui.weak("Select a node with an Animation Controller (or a rigged model) to animate.");
            if candidates.is_empty() {
                ui.small("add one via Inspector ➕ Add Component ⏵ Animation Controller");
            } else {
                ui.horizontal(|ui| {
                    ui.label("or pick:");
                    for (e, n) in candidates {
                        if ui.button(n).clicked() {
                            self.anim_ui.target = Some(*e);
                        }
                    }
                });
            }
        });
    }

    /// The bound node's controller key and its states, with a count of how many
    /// states play each clip file; keeps the selected state valid.
    fn anim_states(&mut self, target: Entity) -> AnimStates {
        // The controller doc + available states.
        let ctl_key = self.world.get::<AnimController>(target).map(|c| c.asset.clone());
        let states: Vec<(String, String)> = match &ctl_key {
            Some(k) => self
                .anim
                .controller(k)
                .map(|d| {
                    d.layers
                        .iter()
                        .flat_map(|l| l.states.iter().map(|s| (s.name.clone(), s.clip.clone())))
                        .collect()
                })
                .unwrap_or_default(),
            // Rig without a controller: embedded clip names (the name as key lets the
            // registry's stem-fallback find an extracted `.anim.ron` of the same name
            // → full editable timeline), plus any standalone clip authored FOR this
            // model (its `source_model` = this mesh's path) — that's how a "✚ New…"
            // clip on a controller-less rigged model shows up, persists, and edits.
            None => match self.world.get::<Matter>(target) {
                Some(Matter::Mesh { asset_path }) => {
                    let mut out: Vec<(String, String)> = self
                        .mesh_registry
                        .get(asset_path)
                        .and_then(|m| m.rig.as_ref())
                        .map(|r| r.clips.iter().map(|c| (c.name.clone(), c.name.clone())).collect())
                        .unwrap_or_default();
                    // Both sides as refs: a node or clip still carrying an
                    // absolute spelling is the same model, and its clips list.
                    let model = crate::assets::asset_rel_path(asset_path, self.project_root);
                    for (key, doc) in &self.anim.clips {
                        if !doc.source_model.is_empty()
                            && crate::assets::asset_rel_path(&doc.source_model, self.project_root) == model
                            && !out.iter().any(|(_, k)| k == key)
                        {
                            out.push((doc.name.clone(), key.clone()));
                        }
                    }
                    out
                }
                _ => Vec::new(),
            },
        };
        // How many states play each clip file. Two states on one file are not two
        // animations — they are one animation with two names, and editing either
        // edits both. The list says so.
        let mut clip_users: HashMap<String, usize> = HashMap::new();
        for (_, c) in &states {
            if let Some(k) = self.anim.resolve_clip_key(c) {
                *clip_users.entry(k).or_default() += 1;
            }
        }
        if self.anim_ui.sel_anim.as_ref().is_none_or(|s| !states.iter().any(|(n, _)| n == s)) {
            self.anim_ui.sel_anim = states.first().map(|(n, _)| n.clone());
            self.anim_ui.clip_doc = None;
            self.anim_ui.playhead = 0.0;
        }
        AnimStates { ctl_key, states, clip_users }
    }

    /// The bar above the timeline: node and animation pickers, transport, view
    /// settings, shortcuts.
    fn anim_top_bar(&mut self, ui: &mut egui::Ui, target: Entity, candidates: &[(Entity, String)], st: &AnimStates) {
        // ---- top bar ----
        let tname = self
            .entity_names
            .iter()
            .find(|(e, _)| *e == target)
            .map(|(_, n)| n.clone())
            .unwrap_or_default();
        ui.horizontal(|ui| {
            self.anim_bar_pickers(ui, target, tname, candidates, st);
            self.anim_bar_transport(ui, target);
            self.anim_bar_view(ui);
            self.anim_bar_shortcuts(ui);
        });
    }

    fn anim_bar_pickers(&mut self, ui: &mut egui::Ui, target: Entity, tname: String, candidates: &[(Entity, String)], st: &AnimStates) {
        let AnimStates { ctl_key, states, clip_users } = st;
        ui.label("node");
        egui::ComboBox::from_id_salt("animating-target")
            .selected_text(tname)
            .show_ui(ui, |ui| {
                for (e, n) in candidates {
                    if ui.selectable_label(*e == target, n).clicked() && *e != target {
                        // A live recording is bound to the old target's subtree —
                        // stop it (restoring the pre-record scene) before switching.
                        if self.anim_ui.record {
                            stop_record_ui(self.world, self.anim_ui);
                            self.anim.forget_preview();
                        }
                        self.anim.restore_preview(self.world);
                        self.anim_ui.target = Some(*e);
                        self.anim_ui.sel_anim = None;
                        self.anim_ui.clip_doc = None;
                        self.anim_ui.sel_prop = None;
                        self.anim_ui.last_scene_local.clear();
                    }
                }
            });
        ui.label("animation");
        let cur = self.anim_ui.sel_anim.clone().unwrap_or_else(|| "—".into());
        egui::ComboBox::from_id_salt("animating-state")
            .selected_text(cur.clone())
            .show_ui(ui, |ui| {
                for (n, c) in states {
                    // ⚠ = this state plays a clip another state also plays:
                    // one file, so editing here edits there too.
                    let shared = self
                        .anim
                        .resolve_clip_key(c)
                        .and_then(|k| clip_users.get(&k).copied())
                        .unwrap_or(1)
                        > 1;
                    let lbl = if shared { format!("{n}  ⚠ shared") } else { n.clone() };
                    if ui
                        .selectable_label(Some(n) == self.anim_ui.sel_anim.as_ref(), lbl)
                        .clicked()
                    {
                        // Recording writes into the current clip — stop it before
                        // switching so keys can't land in the wrong animation.
                        if self.anim_ui.record {
                            stop_record_ui(self.world, self.anim_ui);
                            self.anim.forget_preview();
                        }
                        self.anim_ui.sel_anim = Some(n.clone());
                        self.anim_ui.clip_doc = None;
                        self.anim_ui.playhead = 0.0;
                        self.anim_ui.sel_event = None;
                        self.anim_ui.sel_prop = None;
                    }
                }
            });
        // New clip: on a controller it adds a state; on a controller-less rigged
        // Mesh it authors a standalone clip bound to the model (source_model).
        let is_mesh = matches!(self.world.get::<Matter>(target), Some(Matter::Mesh { .. }));
        let new_hover = if ctl_key.is_some() {
            "create a new empty animation clip and add it to this controller"
        } else {
            "create a new empty animation clip for this model — key its objects/bones below"
        };
        if (ctl_key.is_some() || is_mesh)
            && ui.button("✚ New…").on_hover_text(new_hover).clicked()
        {
            self.anim_ui.new_anim_buf = Some(String::new());
            self.anim_ui.focus_prompt = true;
        }
    }

    fn anim_bar_transport(&mut self, ui: &mut egui::Ui, target: Entity) {
        ui.separator();
        if self.playing {
            ui.colored_label(
                Color32::from_rgb(230, 180, 90),
                "⏵ Play mode — preview & record paused",
            );
        }
        ui.add_enabled_ui(!self.playing, |ui| {
            // Transport.
            if ui.button("⏮").on_hover_text("to start").clicked() {
                self.anim_ui.playhead = 0.0;
            }
            let play_lbl = if self.anim_ui.preview_playing { "⏸" } else { "⏵" };
            if ui.button(play_lbl).on_hover_text("preview play/pause (Space)").clicked() {
                self.anim_ui.preview_playing = !self.anim_ui.preview_playing;
                if self.anim_ui.preview_playing && self.anim_ui.record {
                    stop_record_ui(self.world, self.anim_ui);
                    self.anim.forget_preview();
                }
            }
            if ui.button("⏹").on_hover_text("stop preview (restore the scene pose)").clicked() {
                self.anim_ui.preview_playing = false;
                self.anim_ui.playhead = 0.0;
                if self.anim_ui.record {
                    stop_record_ui(self.world, self.anim_ui);
                    self.anim.forget_preview();
                }
                self.anim.restore_preview(self.world);
                self.anim.poses.remove(&target);
            }
            // ● Record: red while armed — the standard "you are recording" cue.
            let rec_text = if self.anim_ui.record {
                egui::RichText::new("● REC").color(RECORD_RED).strong()
            } else {
                egui::RichText::new("● Record")
            };
            let rec = ui
                .selectable_label(self.anim_ui.record, rec_text)
                .on_hover_text(
                    "key on change: while recording, the scene shows the clip at the playhead — \
                     move a node or edit a property (a spritesheet cell, opacity…) and it's keyed \
                     there. Turning record off restores the scene (recording edits the CLIP, \
                     never the scene).",
                );
            if rec.clicked() {
                if self.anim_ui.record {
                    stop_record_ui(self.world, self.anim_ui);
                    self.anim.forget_preview();
                } else {
                    self.anim_ui.record = true;
                    self.anim_ui.preview_playing = false;
                    // Snapshot the subtree so turning record off restores it.
                    self.anim_ui.record_restore = scene_channel_names(self.world, target)
                        .iter()
                        .filter_map(|(e, _)| {
                            self.world
                                .get::<floptle_core::Transform>(*e)
                                .map(|t| (*e, *t))
                        })
                        .collect();
                    // Snapshot pre-record property values too (for restore
                    // on stop) — numbers and paths. Without the second half,
                    // recording a texture swap leaves the swap in the scene.
                    self.anim_ui.record_restore_props = scene_channel_names(self.world, target)
                        .into_iter()
                        .flat_map(|(e, _)| {
                            numeric_props_of(self.world, e)
                                .into_iter()
                                .map(move |(c, f, v)| (e, c.to_string(), f.to_string(), v))
                        })
                        .collect();
                    self.anim_ui.record_restore_frames = scene_channel_names(self.world, target)
                        .into_iter()
                        .filter_map(|(e, _)| {
                            let (texture, cols, rows, cell) =
                                floptle_script::read_sprite_frame(self.world, e)?;
                            Some((e, floptle_scene::SpriteFrameDoc { texture, cols, rows, cell }))
                        })
                        .collect();
                    self.anim_ui.record_restore_prop_strs =
                        scene_channel_names(self.world, target)
                            .into_iter()
                            .flat_map(|(e, _)| {
                                string_props_of(self.world, e)
                                    .into_iter()
                                    .map(move |(c, f, v)| {
                                        (e, c.to_string(), f.to_string(), v)
                                    })
                            })
                            .collect();
                    refresh_record_baseline(self.world, self.anim_ui, target);
                }
            }
        });
    }

    fn anim_bar_view(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        // Time readout — with the frame number when snapping (24fps: "0.50s · f12").
        if self.anim_ui.snap_fps > 0.0 {
            ui.label(format!(
                "{:.2}s · f{}",
                self.anim_ui.playhead,
                (self.anim_ui.playhead * self.anim_ui.snap_fps).round() as i64
            ));
        } else {
            ui.label(format!("{:.2}s", self.anim_ui.playhead));
        }
        ui.label("snap");
        egui::ComboBox::from_id_salt("anim-snap")
            .selected_text(if self.anim_ui.snap_fps <= 0.0 {
                "off".to_string()
            } else {
                format!("{:.0} fps", self.anim_ui.snap_fps)
            })
            .width(70.0)
            .show_ui(ui, |ui| {
                for f in [0.0, 8.0, 12.0, 24.0, 30.0, 60.0] {
                    let lbl = if f <= 0.0 { "off".to_string() } else { format!("{f:.0} fps") };
                    if ui.selectable_label(self.anim_ui.snap_fps == f, lbl).clicked() {
                        self.anim_ui.snap_fps = f;
                    }
                }
            });
        // (Zoom lives on the wheel — the old slider duplicated it and ate bar space.)
        if ui
            .button("Fit")
            .on_hover_text("zoom to fit the whole clip (F)")
            .clicked()
        {
            self.anim_ui.fit_pending = true;
        }
        // Dopesheet or curves.
        ui.separator();
        if ui
            .selectable_label(!self.anim_ui.curves.on, "▤ Sheet")
            .on_hover_text("keys on rows: when things happen")
            .clicked()
        {
            self.anim_ui.curves.on = false;
        }
        if ui
            .selectable_label(self.anim_ui.curves.on, "📈 Curves")
            .on_hover_text("values over time: how much, and how fast (Tab)")
            .clicked()
        {
            self.anim_ui.curves.on = true;
        }
        ui.separator();
        // Row height, in points: the wheel's Alt+scroll as a number, so a big
        // rig can be packed to exactly the height that fits the panel.
        let mut row_px = ANIM_ROW_BASE * self.anim_ui.row_scale;
        if ui
            .add(
                egui::DragValue::new(&mut row_px)
                    .speed(0.25)
                    .range((ANIM_ROW_BASE * ANIM_ROW_MIN)..=(ANIM_ROW_BASE * ANIM_ROW_MAX))
                    .suffix(" px")
                    .max_decimals(0),
            )
            .on_hover_text("row height (Alt+wheel over the sheet does the same)")
            .changed()
        {
            self.anim_ui.row_scale = (row_px / ANIM_ROW_BASE).clamp(ANIM_ROW_MIN, ANIM_ROW_MAX);
        }
        ui.add(
            egui::TextEdit::singleline(&mut self.anim_ui.row_filter)
                .hint_text("🔍 rows")
                .desired_width(90.0),
        )
        .on_hover_text("show only the rows whose name contains this");
        // Live selection count (multi-select feedback).
        if !self.anim_ui.sel_keys.is_empty() {
            ui.separator();
            ui.colored_label(
                ACCENT,
                format!("{} key(s) selected", self.anim_ui.sel_keys.len()),
            );
        }
    }

    fn anim_bar_shortcuts(&mut self, ui: &mut egui::Ui) {
        // A discoverable cheat-sheet of every dopesheet gesture/shortcut.
        ui.menu_button("⌨ Shortcuts", |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            for line in [
                "— Selection —",
                "click key = select · Shift+click = add/remove",
                "drag empty sheet = marquee box-select",
                "Ctrl+A = select all keys · Esc / click empty = deselect",
                "click a track label = select that bone/node",
                "— Editing —",
                "drag a key = move it (moves the whole selection)",
                "stretch grip (amber, on ≥2 selected) = scale timing",
                "Ctrl+C / X / V = copy / cut / paste at playhead",
                "Ctrl+D = duplicate selection at playhead",
                "Del / Backspace = delete selection",
                "Ctrl+Z / Ctrl+Y = undo / redo",
                "double-click a lane = key pose there",
                "right-click a lane = insert key here",
                "right-click a key = its interpolation (smooth, ease, hold)",
                "⏵ on a node row = its position / rotation / scale lanes",
                "Tab = curves ⇄ sheet · in curves: drag a key in time and value,",
                "Shift+drag = value only · Alt+wheel = zoom values · right-click = key here",
                "⏺ Key all bones · ◎ Key all tracks (toolbar)",
                "— Navigation —",
                "Space = play/pause · Home/End = clip ends",
                "←/→ = step · , / . (or [ / ]) = prev/next key",
                "F = fit · wheel = zoom · Alt+wheel = row height (or type it)",
                "🔍 rows = show only the rows whose name matches",
                "Shift+wheel = pan",
            ] {
                if line.starts_with('—') {
                    ui.add_space(3.0);
                    ui.strong(line);
                } else {
                    ui.label(line);
                }
            }
        });
    }

    /// The ✚ New… prompt, while it is open.
    fn anim_new_prompt(&mut self, ui: &mut egui::Ui, target: Entity, st: &AnimStates) {
        let AnimStates { ctl_key, .. } = st;
        // New-animation prompt.
        if let Some(buf) = self.anim_ui.new_anim_buf.as_mut() {
            let mut done = false;
            let mut cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
            ui.horizontal(|ui| {
                ui.label("new animation name");
                let resp = ui.text_edit_singleline(buf);
                if self.anim_ui.focus_prompt {
                    resp.request_focus();
                    self.anim_ui.focus_prompt = false;
                }
                if (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                    || ui.button("Create").clicked()
                {
                    done = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
            if done && !buf.trim().is_empty() {
                let name = buf.trim().to_string();
                let clip_key = anim::new_clip_key(self.project_root, &name);
                // Tie the clip to the target model so a controller-less rigged mesh can
                // list + edit it (the no-controller states pick up source_model matches).
                // Project-relative whatever spelling the node holds: the clip
                // is a file that has to load on the next machine too.
                let source_model = match self.world.get::<Matter>(target) {
                    Some(Matter::Mesh { asset_path }) => crate::assets::asset_rel_path(asset_path, self.project_root),
                    _ => String::new(),
                };
                let doc = AnimClipDoc {
                    name: name.clone(),
                    duration: 2.0,
                    source_model,
                    channels: Vec::new(),
                    events: Vec::new(),
                };
                self.anim.save_clip(self.project_root, &clip_key, &doc);
                if let Some(k) = &ctl_key {
                    // The graph window may hold a working copy of this same
                    // controller — flush its edits first, then force it to
                    // reload after we add the state (no silent lost updates).
                    if self.anim_ui.graph_key.as_ref() == Some(k) {
                        self.flush_graph(true);
                    }
                    if let Some(mut cdoc) = self.anim.controller(k).cloned()
                        && let Some(layer) = cdoc.layers.first_mut() {
                            let mut sname = name.clone();
                            let mut n = 2;
                            while layer.states.iter().any(|s| s.name == sname) {
                                sname = format!("{name}{n}");
                                n += 1;
                            }
                            layer.states.push(AnimStateDoc {
                                name: sname.clone(),
                                clip: clip_key.clone(),
                                speed: 1.0,
                                looped: true,
                                fade_in: None,
                                fps: None,
                                pos: [40.0 + 30.0 * layer.states.len() as f32, 40.0],
                                blend: None, mirror: false,
                            });
                            if layer.default_state.is_none() {
                                layer.default_state = Some(sname.clone());
                            }
                            self.anim.save_controller(self.project_root, k, &cdoc);
                            if self.anim_ui.graph_key.as_ref() == Some(k) {
                                self.anim_ui.graph_doc = None; // reload w/ new state
                                self.anim_ui.graph_dirty = false;
                            }
                            self.anim_ui.sel_anim = Some(sname);
                            self.anim_ui.clip_doc = None;
                        }
                } else {
                    // Controller-less rigged model: the clip is bound via source_model
                    // (picked up by the no-controller states next frame) — select it.
                    self.anim_ui.sel_anim = Some(name.clone());
                    self.anim_ui.clip_doc = None;
                    self.anim_ui.playhead = 0.0;
                    self.anim_ui.sel_event = None;
                    self.anim_ui.sel_prop = None;
                }
                self.anim_ui.new_anim_buf = None;
            } else if cancel || done {
                self.anim_ui.new_anim_buf = None;
            }
        }
    }

    /// The registry key of the clip the selected state plays, if it has one.
    fn anim_clip_key(&self, sel_anim: &str, states: &[(String, String)]) -> Option<String> {
        // Resolve the editable clip doc for the selected state.
        let clip_key: Option<String> = states
            .iter()
            .find(|(n, _)| *n == sel_anim)
            .map(|(_, c)| c.clone())
            .filter(|c| !c.is_empty());
        // Resolve to the registry key (handles stem-fallback for moved files) so
        // edits save onto the right file, and reload the working copy on change.
        clip_key.as_ref().and_then(|k| self.anim.resolve_clip_key(k))
    }

    /// A sprite clip plays here and is edited as its file; this says so.
    fn anim_sprite_clip_ui(&mut self, ui: &mut egui::Ui, res: &str) {
        let frames = self.anim.clip(res).map_or(0, |c| {
            c.channels.first().and_then(|ch| ch.properties.first()).map_or(0, |p| p.times.len())
        });
        self.anim_ui.clip_doc = None;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    ACCENT,
                    format!("▦ {res} — a sprite animation, {frames} frame(s)"),
                );
            });
            crate::responsive::para(
                ui,
                "It plays here like any other clip, and blends and crossfades like one. Its \
                 frames, its frame rate and its holds live in the .spriteanim.ron file — the \
                 timeline below writes keyed lanes, which is a different shape and a \
                 different file, so it does not edit this one.",
            );
            if ui
                .button("🗀 Show the file")
                .on_hover_text("open the folder it is in")
                .clicked()
            {
                let p = self
                    .project_root
                    .join(format!("{res}{}", floptle_scene::SPRITE_ANIM_EXT));
                crate::assets::reveal_in_explorer(&p);
            }
        });
    }

    /// Reloads the working copy of the clip when the bound clip changes.
    fn anim_load_clip_doc(&mut self, resolved: &Option<String>) {
        if self.anim_ui.clip_doc.as_ref().map(|(k, _)| k.as_str()) != resolved.as_deref() {
            self.anim_ui.clip_doc = resolved
                .as_ref()
                .and_then(|k| Some((k.clone(), self.anim.clip(k)?.clone())));
            self.anim_ui.sel_event = None;
            self.anim_ui.sel_prop = None;
        }
    }

    fn anim_shared_clip_guard(&mut self, ui: &mut egui::Ui, sel_anim: &str, resolved: &Option<String>, st: &AnimStates) {
        let AnimStates { ctl_key, states, clip_users } = st;
        // ---- shared-clip guard --------------------------------------------
        // Several states pointing at one clip file is legal (a "hit" reused by
        // three attacks) but it is a single animation: keying it changes every
        // state that plays it. Left unsaid, that reads as the editor randomly
        // replacing your work — so say it, and offer the one-click fix.
        if let (Some(res), Some(k)) = (resolved.clone(), ctl_key.clone()) {
            let sharers: Vec<String> = states
                .iter()
                .filter(|(_, c)| self.anim.resolve_clip_key(c).as_deref() == Some(res.as_str()))
                .map(|(n, _)| n.clone())
                .collect();
            if sharers.len() > 1 {
                let all_shared =
                    clip_users.values().filter(|&&n| n > 1).map(|n| n - 1).sum::<usize>();
                egui::Frame::group(ui.style())
                    .fill(Color32::from_rgb(60, 46, 20))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(
                                Color32::from_rgb(240, 190, 100),
                                format!(
                                    "⚠ this clip ({res}) is played by {} states — {}. Editing it \
                                     here changes all of them.",
                                    sharers.len(),
                                    sharers.join(", ")
                                ),
                            );
                        });
                        ui.horizontal(|ui| {
                            if ui
                                .button("Give this state its own copy")
                                .on_hover_text(
                                    "copy the clip to a new file named after this state and point \
                                     only this state at it — the others keep sharing",
                                )
                                .clicked()
                            {
                                self.unshare_clips(&k, Some(sel_anim));
                            }
                            if ui
                                .button(format!("Split every shared state ({all_shared})"))
                                .on_hover_text(
                                    "every state that shares a clip with an earlier one gets its \
                                     own copy — the whole controller becomes editable one \
                                     animation at a time",
                                )
                                .clicked()
                            {
                                self.unshare_clips(&k, None);
                            }
                        });
                    });
            }
        }
    }
    /// Scrub-only ruler for embedded (un-extracted) clips.
    fn bare_ruler_ui(&mut self, ui: &mut egui::Ui, _target: Entity, sel: &str) {
        let dur = match self.world.get::<Matter>(_target) {
            Some(Matter::Mesh { asset_path }) => self
                .mesh_registry
                .get(asset_path)
                .and_then(|m| m.rig.as_ref())
                .and_then(|r| r.clips.iter().find(|c| c.name == sel))
                .map(|c| c.duration)
                .unwrap_or(1.0),
            _ => 1.0,
        };
        let h = 26.0;
        let w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
        draw_ruler(&painter, rect, dur, self.anim_ui.playhead, rect.width() / dur.max(0.01), self.anim_ui.snap_fps);
        if (resp.dragged() || resp.clicked())
            && let Some(p) = resp.interact_pointer_pos() {
                let t = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0) * dur;
                self.anim_ui.playhead = self.snap_time(t);
                self.anim_ui.preview_playing = false;
            }
        if self.anim_ui.preview_playing && self.anim_ui.playhead > dur {
            self.anim_ui.playhead %= dur.max(1e-3);
        }
    }

    fn snap_time(&self, t: f32) -> f32 {
        crate::timeline::snap_time(t, self.anim_ui.snap_fps)
    }

}

/// Dopesheet zoom bounds (pixels/sec) + row-height multiplier bounds — same feel as
/// the particle timeline.
const ANIM_ZOOM_MIN: f32 = 6.0;
const ANIM_ZOOM_MAX: f32 = 3000.0;
/// Row height at `row_scale = 1`, in points.
const ANIM_ROW_BASE: f32 = 20.0;
/// Row-height range: a large rig packs to a few points a row so the whole
/// skeleton fits on one screen; a row can also be four times the base.
const ANIM_ROW_MIN: f32 = 0.2;
const ANIM_ROW_MAX: f32 = 4.0;

/// The label font for a row of this height — shrinks with the row, and is
/// `None` once the row is too short to carry text at all.
fn row_font(lane_h: f32) -> Option<FontId> {
    (lane_h >= 8.0).then(|| FontId::proportional((lane_h * 0.55).clamp(7.0, 11.0)))
}

/// A key glyph's half-size for a row of this height.
pub(crate) fn key_size(lane_h: f32) -> f32 {
    (lane_h * 0.24).clamp(2.0, 4.5)
}

/// The hit target of a key: never smaller than a fingertip can find, whatever
/// the row height.
pub(crate) fn key_hit(lane_h: f32) -> egui::Vec2 {
    egui::vec2(12.0, lane_h.clamp(8.0, 12.0))
}
/// The row-name column's starting width and its range.
const ANIM_LABEL_W: f32 = 130.0;
const ANIM_LABEL_MIN: f32 = 40.0;
const ANIM_LABEL_MAX: f32 = 480.0;
/// Property-lane key + label colours — a teal, distinct from the amber transform
/// keys, so a node's property lanes read apart from its transform lane.
const PROP_KEY_COLOR: Color32 = Color32::from_rgb(120, 210, 175);
const PROP_LABEL_COLOR: Color32 = Color32::from_rgb(150, 200, 185);
/// The ● REC armed colour + the dopesheet's recording border tint.
const RECORD_RED: Color32 = Color32::from_rgb(235, 80, 80);
/// The selection stretch-span bar + grip (an amber, distinct from the accent).
const STRETCH_COL: Color32 = Color32::from_rgb(235, 170, 90);

/// One ✚ Property menu entry: (channel name, display name, [(component, field)]).
/// One node's entry in the ✚ Property cascade: `(channel, display name,
/// [(component, field, submenu group)])`.
type NodeFieldMenu = (String, String, Vec<(String, String, &'static str)>);

/// Draw a dopesheet key diamond centred at `c`.
/// A key, shaped by how it reaches the next one: a diamond for a linear move
/// (or a key that follows its lane), a circle for a smooth one, a square for a
/// hold, and a diamond with a dot for an ease — so a dopesheet shows its
/// timing without opening a menu.
pub(crate) fn key_diamond(painter: &egui::Painter, c: Pos2, col: Color32, mode: Option<AnimInterpDoc>, s: f32) {
    let outline = Stroke::new(1.0, Color32::from_black_alpha(120));
    match mode {
        Some(AnimInterpDoc::Hold) => {
            painter.rect(
                Rect::from_center_size(c, egui::vec2(2.0 * s - 1.0, 2.0 * s - 1.0)),
                1.0,
                col,
                outline,
                egui::StrokeKind::Inside,
            );
        }
        Some(AnimInterpDoc::Smooth) => {
            painter.circle(c, s, col, outline);
        }
        _ => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x, c.y - s),
                    Pos2::new(c.x + s, c.y),
                    Pos2::new(c.x, c.y + s),
                    Pos2::new(c.x - s, c.y),
                ],
                col,
                outline,
            ));
            if s >= 3.0
                && matches!(mode, Some(AnimInterpDoc::EaseIn | AnimInterpDoc::EaseOut | AnimInterpDoc::EaseInOut))
            {
                painter.circle_filled(c, s / 3.0, Color32::from_black_alpha(160));
            }
        }
    }
}

/// Scroll-wheel navigation for the dopesheet, mirroring the particle timeline: plain
/// wheel zooms X about the cursor (keeping the time under the pointer fixed), Alt+wheel
/// zooms Y (row height), Shift+wheel falls through to the ScrollArea to pan, and a
/// pending Fit sizes the whole clip to the view. Runs before the `clip_doc` borrow
/// (it mutates disjoint `st` fields), so `dur` is passed in.
fn handle_anim_wheel(ui: &egui::Ui, st: &mut AnimUiState, dur: f32) {
    let region = ui.available_rect_before_wrap();
    let body_w = (region.width() - st.label_w - 16.0).max(50.0);
    if st.fit_pending {
        st.zoom = (body_w / dur).clamp(ANIM_ZOOM_MIN, ANIM_ZOOM_MAX);
        st.scroll_target = Some(egui::Vec2::ZERO);
        st.fit_pending = false;
    }
    let Some(p) = ui.ctx().pointer_hover_pos() else { return };
    if !region.contains(p) {
        return;
    }
    let (scroll, mods) = ui.input(|i| (i.smooth_scroll_delta, i.modifiers));
    let wheel = if scroll.y.abs() >= scroll.x.abs() { scroll.y } else { scroll.x };
    if wheel.abs() < 0.5 || mods.shift {
        return; // Shift+wheel: let the ScrollArea pan (don't consume).
    }
    let z = (wheel * 0.0015).exp();
    if mods.alt {
        st.row_scale = (st.row_scale * z).clamp(ANIM_ROW_MIN, ANIM_ROW_MAX);
    } else {
        let px = st.zoom;
        let off = st.scroll_off;
        let vrel = p.x - region.left();
        let time = ((vrel + off.x - st.label_w) / px).max(0.0);
        let new_px = (px * z).clamp(ANIM_ZOOM_MIN, ANIM_ZOOM_MAX);
        let new_off_x = (st.label_w + time * new_px - vrel).max(0.0);
        st.zoom = new_px;
        st.scroll_target = Some(egui::vec2(new_off_x, off.y));
    }
    ui.input_mut(|i| i.smooth_scroll_delta = egui::Vec2::ZERO);
}

/// The value editor a property field needs.
#[derive(Clone, Copy, PartialEq)]
enum PropKind {
    Float,
    /// A path/text field — image swap (the headline case), material texture, text.
    Text,
    /// A whole sprite frame: image, sheet grid and cell, keyed as one value.
    /// Always stepped — see `floptle_anim::SpriteFrame`.
    Frame,
}

/// The component fields the Animating tab can key with a property track, grouped
/// by component. Mirrors the ECS setters in `floptle_script::apply_component_field`
/// (+ `_str`); a field here must have a matching arm there or the key is inert.
/// One animatable field: its name, what kind of value it holds, and which
/// submenu of ✚ Property it lives in (`""` = the component's top level).
///
/// The group exists because the list got long. A component with twenty-five
/// fields as one flat menu is a wall somebody scrolls past — and the fields
/// people actually reach for (a texture, an opacity) are the ones that get
/// lost in it. Top level is the short list; everything else is one step in.
type PropField = (&'static str, PropKind, &'static str);

/// The component fields the Animating tab can key with a property track, grouped
/// by component. Mirrors the ECS setters in `floptle_script::apply_component_field`
/// (+ `_str`); a field here must have a matching arm there or the key is inert.
///
/// It must also be **readable** — `floptle_script::mirror_components` for a
/// number, `mirror_component_strings` for a path — or record will never notice
/// it change. That was the gap that made recording a sprite animation write
/// nothing: `texture` was in this list and in the string setter, and there was
/// no string mirror at all, so the one gesture the feature is for was invisible.
const ANIMATABLE_PROPS: &[(&str, &[PropField])] = &[
    (
        "UiElement",
        &[
            // The four somebody actually reaches for, at the top.
            ("image", PropKind::Text, ""), // sprite-swap: the texture path, frame by frame
            ("opacity", PropKind::Float, ""),
            ("visible", PropKind::Float, ""),
            ("text", PropKind::Text, ""),
            ("posX", PropKind::Float, "Layout"),
            ("posY", PropKind::Float, "Layout"),
            ("width", PropKind::Float, "Layout"),
            ("height", PropKind::Float, "Layout"),
            ("radius", PropKind::Float, "Layout"),
            ("border", PropKind::Float, "Layout"),
            ("fillR", PropKind::Float, "Colour"),
            ("fillG", PropKind::Float, "Colour"),
            ("fillB", PropKind::Float, "Colour"),
            ("fillA", PropKind::Float, "Colour"),
            ("textR", PropKind::Float, "Colour"),
            ("textG", PropKind::Float, "Colour"),
            ("textB", PropKind::Float, "Colour"),
            ("textA", PropKind::Float, "Colour"),
            ("tintR", PropKind::Float, "Colour"),
            ("tintG", PropKind::Float, "Colour"),
            ("tintB", PropKind::Float, "Colour"),
            ("tintA", PropKind::Float, "Colour"),
            ("textSize", PropKind::Float, "Text"),
            ("style", PropKind::Text, "Text"),
            ("cell", PropKind::Float, "Sheet"), // spritesheet frame index — stepped
        ],
    ),
    (
        "UiSlider",
        &[
            ("value", PropKind::Float, ""),
            ("min", PropKind::Float, ""),
            ("max", PropKind::Float, ""),
        ],
    ),
    (
        "PointLight",
        &[
            ("intensity", PropKind::Float, ""),
            ("range", PropKind::Float, ""),
            ("r", PropKind::Float, "Colour"),
            ("g", PropKind::Float, "Colour"),
            ("b", PropKind::Float, "Colour"),
        ],
    ),
    (
        "Material",
        &[
            ("texture", PropKind::Text, ""),
            // A material fades from a clip the way it fades from a script.
            ("opacity", PropKind::Float, ""),
            ("ambient", PropKind::Float, ""),
            ("r", PropKind::Float, "Colour"),
            ("g", PropKind::Float, "Colour"),
            ("b", PropKind::Float, "Colour"),
            ("emissiveR", PropKind::Float, "Colour"),
            ("emissiveG", PropKind::Float, "Colour"),
            ("emissiveB", PropKind::Float, "Colour"),
            ("emissiveStrength", PropKind::Float, "Colour"),
            ("specularR", PropKind::Float, "Colour"),
            ("specularG", PropKind::Float, "Colour"),
            ("specularB", PropKind::Float, "Colour"),
            ("specularStrength", PropKind::Float, "Colour"),
            ("shininess", PropKind::Float, "Colour"),
            ("rimR", PropKind::Float, "Colour"),
            ("rimG", PropKind::Float, "Colour"),
            ("rimB", PropKind::Float, "Colour"),
            ("rimStrength", PropKind::Float, "Colour"),
            ("cell", PropKind::Float, "Sheet"), // spritesheet frame index — stepped
            ("sheetCols", PropKind::Float, "Sheet"),
            ("sheetRows", PropKind::Float, "Sheet"),
            ("normalMap", PropKind::Text, "Surface"),
            ("normalStrength", PropKind::Float, "Surface"),
            ("roughnessMap", PropKind::Text, "Surface"),
            ("roughness", PropKind::Float, "Surface"),
            ("metallicMap", PropKind::Text, "Surface"),
            ("metallic", PropKind::Float, "Surface"),
            ("occlusionMap", PropKind::Text, "Surface"),
            ("occlusionStrength", PropKind::Float, "Surface"),
            ("emissiveMap", PropKind::Text, "Surface"),
            ("reflectivity", PropKind::Float, "Surface"),
            ("transmission", PropKind::Float, "Surface"),
            ("ior", PropKind::Float, "Surface"),
            ("thickness", PropKind::Float, "Surface"),
            ("refraction", PropKind::Text, "Surface"),
            ("unlit", PropKind::Float, "Flags"),
            ("fog", PropKind::Float, "Flags"),
            ("shading", PropKind::Text, "Flags"),
            ("jitter", PropKind::Float, "Flags"),
        ],
    ),
    // `orthoHeight` is a 2D camera's zoom; `fovY` is the perspective one. Both
    // are offered because a Camera node can be either, and the Inspector says
    // which one it is.
    ("Camera", &[("fovY", PropKind::Float, ""), ("orthoHeight", PropKind::Float, "")]),
    // Two halves of one heading. `frame` is not a real component field: one key
    // writes the material's texture, its sheet grid AND the cell, which is what
    // lets a clip walk between sheets — and what stops the texture and the grid
    // landing on different frames, which draws a slice of the wrong picture and
    // says nothing.
    //
    // The rest are the ▫ Sprite node's own numbers, under "Node" so the two are
    // not mistaken for each other. They are what the node does with the picture
    // rather than which picture it is, and they only do anything on a Sprite
    // node — where `frame` works on anything wearing a Material.
    (
        floptle_scene::SPRITE_COMPONENT,
        &[
            (floptle_scene::SPRITE_FIELD, PropKind::Frame, ""),
            ("ppu", PropKind::Float, "Node"),
            ("size", PropKind::Float, "Node"),
            ("pivotX", PropKind::Float, "Node"),
            ("pivotY", PropKind::Float, "Node"),
            ("flipX", PropKind::Float, "Node"),
            ("flipY", PropKind::Float, "Node"),
        ],
    ),
];

/// Is this field one a `Sprite ▸ frame` lane already writes?
///
/// A sprite frame is the texture, the sheet grid and the cell together. Where a
/// sprite lane exists it owns those four, and the individual Material lanes for
/// them must be neither offered nor recorded — two lanes writing the same values
/// is not a duplicate but a conflict, settled by whichever happens to be applied
/// second.
fn owned_by_sprite(component: &str, field: &str) -> bool {
    component == "Material"
        && matches!(field, "texture" | "cell" | "sheetCols" | "sheetRows")
}

fn prop_kind(component: &str, field: &str) -> PropKind {
    ANIMATABLE_PROPS
        .iter()
        .find(|(c, _)| *c == component)
        .and_then(|(_, fs)| fs.iter().find(|(f, _, _)| *f == field))
        .map(|(_, k, _)| *k)
        .unwrap_or(PropKind::Float)
}

impl EditorTabViewer<'_> {
    /// The selected property key's inline editor, shown under the dopesheet.
    /// Everything else about property tracks lives ON the timeline: lanes under
    /// their node, ✚ Property in the header, and the lane-label context menus —
    /// this strip is only "here's the key you clicked, set its value".
    fn property_tracks_ui(&mut self, ui: &mut egui::Ui, _target: Entity) {
        // Immutable data first, before borrowing the clip doc mutably.
        let tree = self.asset_tree;

        let st = &mut *self.anim_ui;
        let Some((_, doc)) = st.clip_doc.as_mut() else { return };
        let dur = doc.duration.max(0.01);

        // ---- selected key: edit its value + time inline (image picker / number) ----
        let mut del_selected: Option<(usize, usize, usize)> = None;
        // A sprite frame is edited below the header row, not inside it — see the
        // Frame arm.
        let mut frame_key: Option<(usize, usize, usize)> = None;
        if let Some((ci, ti, ki)) = st.sel_prop {
            let valid = doc
                .channels
                .get(ci)
                .and_then(|c| c.properties.get(ti))
                .is_some_and(|pt| ki < pt.times.len());
            if !valid {
                st.sel_prop = None; // the track/key it pointed at is gone
            } else {
                let node_label = {
                    let n = &doc.channels[ci].node;
                    if n.is_empty() { "(this node)".to_string() } else { n.clone() }
                };
                let (comp, field) = {
                    let pt = &doc.channels[ci].properties[ti];
                    (pt.component.clone(), pt.field.clone())
                };
                let kind = prop_kind(&comp, &field);
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(PROP_KEY_COLOR, format!("◆ {node_label} · {comp}.{field}"));
                        ui.separator();
                        ui.label("time");
                        let mut t = doc.channels[ci].properties[ti].times[ki];
                        if ui
                            .add(egui::DragValue::new(&mut t).speed(0.01).range(0.0..=dur).suffix("s"))
                            .changed()
                        {
                            // Through the retime path, which removes and
                            // re-inserts. Writing the slot in place left the
                            // times unsorted, and the lane is binary-searched:
                            // an unsorted lane plays the wrong frames, and saves
                            // that way.
                            let old = doc.channels[ci].properties[ti].times[ki];
                            retime_property_key(&mut doc.channels[ci].properties[ti], old, t);
                            st.sel_prop = doc.channels[ci].properties[ti]
                                .times
                                .iter()
                                .position(|&x| (x - t).abs() < 1e-4)
                                .map(|k| (ci, ti, k));
                            st.clip_dirty = true;
                        }
                        ui.label("value");
                        match &mut doc.channels[ci].properties[ti].values[ki] {
                            AnimPropValueDoc::Float(x) => {
                                // Whole-frame steps feel right for a spritesheet cell.
                                let speed = if comp == "UiElement" && field == "cell" { 0.25 } else { 0.01 };
                                if ui.add(egui::DragValue::new(x).speed(speed)).changed() {
                                    st.clip_dirty = true;
                                }
                            }
                            AnimPropValueDoc::Text(s) => {
                                if kind == PropKind::Text && field != "text" {
                                    let label =
                                        if s.is_empty() { "(pick image)".to_string() } else { s.clone() };
                                    if let Some(pick) = crate::ui_widgets::asset_ref_picker(
                                        ui,
                                        egui::Id::new(("prop-sel-tex", ci, ti)),
                                        self.project_root,
                                        Some(s.as_str()),
                                        &label,
                                        Some("(clear)"),
                                        tree,
                                        crate::assets::is_texture,
                                        190.0,
                                    ) {
                                        *s = pick.unwrap_or_default();
                                        st.clip_dirty = true;
                                    }
                                } else if ui
                                    .add(egui::TextEdit::singleline(s).desired_width(160.0))
                                    .changed()
                                {
                                    st.clip_dirty = true;
                                }
                            }
                            // One key, four values — the image, how it is cut and
                            // which piece. They are edited together because they
                            // are drawn together: a texture and a grid that
                            // disagree do not fail, they draw a slice of the
                            // wrong picture.
                            // **Its own rows, not a column nested in this one.**
                            // `ui.vertical` reserves nothing up front and measures
                            // from the cursor, so nested inside the header's
                            // wrapped row the whole sub-editor was squeezed into
                            // whatever was left of that line — 60–80 px in a
                            // narrow panel, with the rest of the panel blank
                            // beside it. Ending the row first gives it the region.
                            AnimPropValueDoc::Frame(_) => frame_key = Some((ci, ti, ki)),
                        }
                        if ui.button("🗑 key").on_hover_text("delete this key (or press Del)").clicked() {
                            del_selected = Some((ci, ti, ki));
                        }
                    });
                    // The sprite frame's own rows, with the whole group's width
                    // to lay out in rather than the tail of the row above.
                    if let Some((ci, ti, ki)) = frame_key
                        && let AnimPropValueDoc::Frame(f) =
                            &mut doc.channels[ci].properties[ti].values[ki]
                    {
                        ui.horizontal_wrapped(|ui| {
                            let label = if f.texture.is_empty() {
                                "(pick image)".to_string()
                            } else {
                                f.texture.clone()
                            };
                            if let Some(pick) = crate::ui_widgets::asset_ref_picker(
                                ui,
                                egui::Id::new(("prop-frame-tex", ci, ti)),
                                self.project_root,
                                Some(f.texture.as_str()),
                                &label,
                                Some("(clear)"),
                                tree,
                                crate::assets::is_texture,
                                190.0,
                            ) {
                                f.texture = pick.unwrap_or_default();
                                st.clip_dirty = true;
                            }
                            for (name, v, hover) in [
                                ("cols", &mut f.cols, "how many columns this image is cut into — 1 is the whole image"),
                                ("rows", &mut f.rows, "how many rows this image is cut into — 1 is the whole image"),
                            ] {
                                ui.label(name);
                                if ui
                                    .add(
                                        egui::DragValue::new(v)
                                            .speed(0.2)
                                            .range(1..=256),
                                    )
                                    .on_hover_text(hover)
                                    .changed()
                                {
                                    st.clip_dirty = true;
                                }
                            }
                            let last = f.cols.saturating_mul(f.rows).saturating_sub(1);
                            ui.label("cell");
                            if ui
                                .add(egui::DragValue::new(&mut f.cell).speed(0.25).range(0..=last))
                                .changed()
                            {
                                st.clip_dirty = true;
                            }
                        });
                        if crate::ui_widgets::sheet_cell_picker(
                            ui,
                            egui::Id::new(("prop-frame-cell", ci, ti)),
                            &f.texture,
                            f.cols,
                            f.rows,
                            &mut f.cell,
                        ) {
                            st.clip_dirty = true;
                        }
                    }
                });
            }
        }
        if let Some((ci, ti, ki)) = del_selected {
            let t = doc.channels[ci].properties[ti].times[ki];
            delete_property_key(doc, ci, ti, t);
            st.sel_prop = None;
            st.clip_dirty = true;
        }
    }

    /// The full dopesheet for an editable clip doc.
    fn timeline_ui(&mut self, ui: &mut egui::Ui, target: Entity) {
        let playing = self.playing;
        // Does the Animating tab own the keyboard right now? Read before the
        // long borrow below; see the transport gate for why it matters.
        let tab_focused = matches!(self.focused_tab, Some(crate::EditorTab::Animation));
        let live = self.timeline_live(target);
        let st = &mut *self.anim_ui;
        // Read `dur` and run the wheel handler before borrowing `clip_doc` mutably (the
        // handler needs &mut st, which would alias the `doc` borrow).
        let dur = match st.clip_doc.as_ref() {
            Some((_, d)) => d.duration.max(0.01),
            None => return,
        };
        handle_anim_wheel(ui, st, dur);
        // Undo capture: snapshot the clip before this frame's edits and commit it at
        // the END only if the frame dirtied a previously-clean clip — one undo step
        // per gesture (a held drag stays dirty, so it snapshots once). Undo/redo are
        // deferred (they swap clip_doc, which `doc` borrows) and applied after draw.
        let undo_snap = st.clip_doc.clone();
        let dirty_before = st.clip_dirty;
        let mut flags = SheetFlags::default();
        // A scene node/bone to select from a track click (applied after the borrow).
        let mut pending_select: Option<TrackSelect> = None;
        let px = st.zoom;
        let label_w = st.label_w;
        let lane_h = ANIM_ROW_BASE * st.row_scale;
        let ruler_h = 22.0;
        let event_h = 20.0;
        // Where a "key at playhead" lands, on the snap grid like record.
        let ph = crate::timeline::snap_time(st.playhead.min(dur), st.snap_fps);

        // Age out the clipboard note. Decayed at the TOP of the frame so a note
        // set by this frame's copy/paste gets its full time on screen.
        if let Some((_, left)) = st.status_note.as_mut() {
            *left -= ui.input(|i| i.stable_dt).min(0.1);
            if *left <= 0.0 {
                st.status_note = None;
            } else {
                ui.ctx().request_repaint();
            }
        }

        let g = SheetGeom { px, label_w, lane_h, ruler_h, event_h, ph, dur, playing, tab_focused };
        timeline_header(ui, st, &live, g, &mut flags);
        if timeline_curves(ui, st, g) {
            anim_sheet_after(st, undo_snap, dirty_before);
            return;
        }
        let Some(out) = timeline_sheet(ui, st, &live, g, &mut flags, &mut pending_select) else { return };
        // Remember the offset so next frame's cursor-anchored zoom has an anchor.
        st.scroll_off = out.state.offset;
        // Is the pointer over the sheet? This is the other half of "who owns
        // Ctrl+C" (see the keyboard block below). Dock focus alone is not enough:
        // egui_dock only focuses a tab from a body click when no other egui layer
        // is over that point, so a click that lands under a tooltip, a popup or a
        // context menu leaves the sheet unfocused while the artist is plainly
        // working in it — and the chord silently goes to the Hierarchy instead.
        // Hovering is what "which panel am I working in" means to everyone who
        // has used Blender.
        st.sheet_hovered = ui.rect_contains_pointer(out.inner_rect);

        // ---- clip undo/redo + clipboard (deferred: they swap/read clip_doc, which
        // `doc` borrowed for the whole draw above) ----
        if flags.do_undo {
            if clip_undo_redo(st, false) {
                st.clip_dirty = true;
            }
        } else if flags.do_redo {
            if clip_undo_redo(st, true) {
                st.clip_dirty = true;
            }
        } else {
            // Copy the selection → clipboard. Transform keys and the selected
            // property key: a property lane is a keyframe row like any other.
            //
            // Cut reads this selection-local value, not `key_clipboard`: an empty
            // Cut is a no-op and never deletes whatever happened to be copied
            // previously.
            let mut copied_now: Vec<CopiedKey> = Vec::new();
            if flags.copy_keys {
                let sel = st.sel_keys.clone();
                let sel_prop = st.sel_prop;
                if let Some((_, d)) = st.clip_doc.as_ref() {
                    copied_now = copy_transform_keys(d, &sel);
                    if let Some(p) = sel_prop.and_then(|p| copy_property_key(d, p)) {
                        copied_now.push(p);
                    }
                    if !copied_now.is_empty() {
                        st.key_clipboard = copied_now.clone();
                        st.status_note = Some((
                            format!("copied {}", plural_keys(copied_now.len())),
                            2.0,
                        ));
                    } else {
                        st.status_note =
                            Some(("nothing selected to copy — click a keyframe first".into(), 3.0));
                    }
                }
            }
            // Cut = delete only the keys copied from this selection (by node+time,
            // robust to reindexing).  A stale clipboard is irrelevant.
            if flags.cut_keys
                && !copied_now.is_empty()
                && let Some((_, d)) = st.clip_doc.as_mut()
            {
                for k in &copied_now {
                    if let Some(ci) = d.channels.iter().position(|c| c.node == k.node) {
                        cut_copied_key(&mut d.channels[ci], k);
                        drop_empty_channel(d, ci);
                    }
                }
                st.sel_keys.clear();
                st.sel_prop = None;
                st.clip_dirty = true;
            }
            // Paste at the playhead: the earliest copied key lands on the playhead,
            // the rest keep their relative offsets. Reselect the pasted keys.
            if flags.paste_keys {
                if st.key_clipboard.is_empty() {
                    st.status_note =
                        Some(("nothing on the clipboard — copy some keys first".into(), 3.0));
                } else {
                    let cb = st.key_clipboard.clone();
                    let base = crate::timeline::snap_time(st.playhead.min(dur), st.snap_fps);
                    let ns = paste_keys_at(st.clip_doc.as_mut().map(|(_, d)| d), &cb, base);
                    st.sel_keys = ns;
                    st.clip_dirty = true;
                    st.status_note =
                        Some((format!("pasted {}", plural_keys(cb.len())), 2.0));
                }
            }
            // Duplicate (Ctrl+D): copy the live selection to the playhead in one step.
            if flags.dup_keys && !st.sel_keys.is_empty() {
                let sel = st.sel_keys.clone();
                let sel_prop = st.sel_prop;
                let mut items: Vec<CopiedKey> = Vec::new();
                if let Some((_, d)) = st.clip_doc.as_ref() {
                    items = copy_transform_keys(d, &sel);
                    if let Some(p) = sel_prop.and_then(|p| copy_property_key(d, p)) {
                        items.push(p);
                    }
                }
                if !items.is_empty() {
                    let base = crate::timeline::snap_time(st.playhead.min(dur), st.snap_fps);
                    let ns = paste_keys_at(st.clip_doc.as_mut().map(|(_, d)| d), &items, base);
                    st.sel_keys = ns;
                    st.clip_dirty = true;
                }
            }
            // Commit the pre-edit snapshot as ONE undo step if this frame's edits
            // dirtied a previously-clean clip (a held drag stays dirty → snapshots once).
            if !dirty_before
                && st.clip_dirty
                && let Some((_, d)) = undo_snap
            {
                st.clip_undo.push(d);
                if st.clip_undo.len() > 64 {
                    st.clip_undo.remove(0);
                }
                st.clip_redo.clear();
            }
        }

        // ---- track-click selection: select the bone/node the clicked lane drives ----
        match pending_select {
            Some(TrackSelect::Bone(idx)) => {
                *self.bone_selection = Some((target, idx));
                self.selection.clear();
            }
            Some(TrackSelect::Node(e)) => {
                *self.selection = vec![e];
                *self.bone_selection = None;
            }
            None => {}
        }

        // Loop the preview playhead.
        if st.preview_playing && st.playhead > dur {
            st.playhead %= dur;
        }
    }

    /// Live per-node data the timeline reads while it draws, gathered before
    /// the clip borrow.
    fn timeline_live(&self, target: Entity) -> TimelineLive {
        // Live per-node data for timeline interactions, gathered before the clip-doc
        // borrow: current local TRS (double-click / "key pose here"), current numeric
        // field values (keying a property writes what's on the node right now, like
        // record does), and which animatable fields each node actually has (the
        // ✚ Property menus list only real components, Unity-style).
        let mut live_trs: HashMap<String, TransformTRS> = HashMap::new();
        let mut live_vals: HashMap<(String, String, String), f64> = HashMap::new();
        // A sprite frame is four values, so it cannot ride `live_vals`. One per
        // channel — a node has one sprite.
        let mut live_frames: HashMap<String, floptle_scene::SpriteFrameDoc> = HashMap::new();
        // …and a texture path is not a number either. Same key shape as
        // `live_vals` so the two read alike at the call sites.
        let mut live_strs: HashMap<(String, String, String), String> = HashMap::new();
        let mut node_fields: Vec<NodeFieldMenu> = Vec::new();
        // channel name → the scene entity it drives (for click-track-to-select).
        let mut chan_entity: HashMap<String, Entity> = HashMap::new();
        for (e, chan) in scene_channel_names(self.world, target) {
        if e != target && chan.is_empty() {
            continue; // unnamed children can't be addressed by a channel
        }
        chan_entity.insert(chan.clone(), e);
        if let Some(tr) = self.world.get::<floptle_core::Transform>(e) {
            live_trs.insert(
                chan.clone(),
                TransformTRS { t: tr.translation.as_vec3(), r: tr.rotation, s: tr.scale },
            );
        }
        let mir = floptle_script::mirror_components(self.world, e);
        let strs = floptle_script::mirror_component_strings(self.world, e);
        let mut fields: Vec<(String, String, &'static str)> = Vec::new();
        // (kept out of `live_vals`, which is f64 — a frame is four values)
        for (comp, fs) in ANIMATABLE_PROPS {
            for (f, kind, group) in fs.iter() {
                let present = match kind {
                    // The mirror is already presence-filtered (cell/tints only
                    // when the element has an image, textSize with text…).
                    PropKind::Float => {
                        if let Some(&v) = mir.get(*comp).and_then(|m| m.get(*f)) {
                            live_vals.insert(
                                (chan.clone(), comp.to_string(), f.to_string()),
                                v,
                            );
                            true
                        } else {
                            false
                        }
                    }
                    // The string mirror answers presence the same way the
                    // number mirror does — is the field there — so any text
                    // field can become a lane, and it records the live value
                    // for keying while it is at it.
                    PropKind::Text => {
                        if let Some(v) = strs.get(*comp).and_then(|m| m.get(*f)) {
                            live_strs.insert(
                                (chan.clone(), comp.to_string(), f.to_string()),
                                v.clone(),
                            );
                            true
                        } else {
                            false
                        }
                    }
                    // Anything wearing a Material can wear a sprite frame —
                    // a Sprite node, and the Plane-plus-Material every 2D
                    // project built before there was one.
                    PropKind::Frame => {
                        match floptle_script::read_sprite_frame(self.world, e) {
                            Some((texture, cols, rows, cell)) => {
                                live_frames.insert(
                                    chan.clone(),
                                    floptle_scene::SpriteFrameDoc { texture, cols, rows, cell },
                                );
                                true
                            }
                            None => false,
                        }
                    }
                };
                if present {
                    fields.push((comp.to_string(), f.to_string(), group));
                }
            }
        }
        if !fields.is_empty() {
            let disp =
                if chan.is_empty() { "(this node)".to_string() } else { chan.clone() };
            node_fields.push((chan.clone(), disp, fields));
        }
    }

    // Live local pose of every armature bone (from the bound controller), so
    // "Key all bones" can drop a key holding each bone's current pose, and
    // clicking a bone track can resolve its skeleton index. Bones aren't ECS
    // entities, so this is the only source of their current transform.
    let mut bone_trs: Vec<(String, TransformTRS)> = Vec::new();
    let mut bone_idx: HashMap<String, usize> = HashMap::new();
    if let Some(Matter::Mesh { asset_path }) = self.world.get::<Matter>(target)
        && let Some(rig) = self.mesh_registry.get(asset_path).and_then(|m| m.rig.as_ref())
    {
        let pose = self.anim.instances.get(&target).map(|inst| inst.ctl.pose());
        for (i, n) in rig.skeleton.nodes.iter().enumerate() {
            bone_idx.insert(n.name.clone(), i);
            let trs = pose
                .and_then(|p| p.get(i))
                .copied()
                .unwrap_or(n.rest);
            bone_trs.push((n.name.clone(), trs));
            // Bones live in `live_trs` too so every "key pose"/"key here"/double-
            // click path treats a bone channel like any node channel (bones have
            // no ECS Transform of their own, so this is their only pose source).
            live_trs.entry(n.name.clone()).or_insert(trs);
        }
    }
        TimelineLive { live_trs, live_vals, live_frames, live_strs, node_fields, chan_entity, bone_trs, bone_idx }
    }
}

/// The frame's close for the curve view: the undo step the sheet commits at
/// its own end, and the preview loop.
/// Live per-node data the timeline reads while it draws: each channel's
/// current local TRS (double-click / "key pose here"), current numeric and
/// string field values (keying a property writes what is on the node now,
/// like record does), sprite frames, which animatable fields each node has,
/// the entity behind each channel, and every armature bone's live pose.
struct TimelineLive {
    live_trs: HashMap<String, TransformTRS>,
    live_vals: HashMap<(String, String, String), f64>,
    live_frames: HashMap<String, floptle_scene::SpriteFrameDoc>,
    live_strs: HashMap<(String, String, String), String>,
    node_fields: Vec<NodeFieldMenu>,
    chan_entity: HashMap<String, Entity>,
    bone_trs: Vec<(String, TransformTRS)>,
    bone_idx: HashMap<String, usize>,
}

/// What the header buttons and the keyboard asked for. Answered after the
/// sheet's borrow of the clip ends: undo and the clipboard swap or read the
/// clip the sheet was drawing from.
#[derive(Default)]
struct SheetFlags {
    do_undo: bool,
    do_redo: bool,
    copy_keys: bool,
    cut_keys: bool,
    paste_keys: bool,
    dup_keys: bool,
    delete_sel: bool,
}

/// This frame's sheet geometry and mode.
#[derive(Clone, Copy)]
struct SheetGeom {
    /// Pixels per second.
    px: f32,
    /// The name column's width.
    label_w: f32,
    /// One row's height.
    lane_h: f32,
    ruler_h: f32,
    event_h: f32,
    /// Where a "key at playhead" lands, on the snap grid like record.
    ph: f32,
    /// The clip's duration.
    dur: f32,
    /// The scene is in Play: the transport keys stand down.
    playing: bool,
    /// The Animating tab owns the keyboard.
    tab_focused: bool,
}

/// The row above the sheet: undo, the clipboard, duration, key-all, the
/// ✚ Property menus, and the event editor.
fn timeline_header(ui: &mut egui::Ui, st: &mut AnimUiState, live: &TimelineLive, g: SheetGeom, flags: &mut SheetFlags) {
    let Some((_, doc)) = st.clip_doc.as_mut() else { return };
    let TimelineLive { live_trs, live_vals, live_frames, live_strs, node_fields, bone_trs, .. } = live;
    let SheetGeom { ph, .. } = g;
    // Header row: duration + event add + selected-event editor.
    let mut kill_event: Option<usize> = None;
    ui.horizontal(|ui| {
        // Undo / redo the clip edits (Ctrl+Z / Ctrl+Y also work over the sheet).
        if ui.add_enabled(!st.clip_undo.is_empty(), egui::Button::new("↶"))
            .on_hover_text("Undo clip edit (Ctrl+Z)").clicked() { flags.do_undo = true; }
        if ui.add_enabled(!st.clip_redo.is_empty(), egui::Button::new("↷"))
            .on_hover_text("Redo clip edit (Ctrl+Y)").clicked() { flags.do_redo = true; }
        ui.separator();
        // The clipboard, as buttons. The shortcuts work, but a shortcut that
        // silently does nothing is indistinguishable from a broken one, and
        // that is exactly how this read. A button that is greyed out tells
        // you *why* nothing is going to happen before you press it.
        let has_sel = !st.sel_keys.is_empty() || st.sel_prop.is_some();
        let n_sel = st.sel_keys.len() + usize::from(st.sel_prop.is_some());
        // The reason a button is greyed out goes on `on_disabled_hover_text`:
        // egui opens `on_hover_text` only for an enabled response, so a
        // "…select some keyframes first" hint on the enabled path can never
        // show.
        if ui.add_enabled(has_sel, egui::Button::new("⎘"))
            .on_hover_text(format!("Copy {} (Ctrl+C)", plural_keys(n_sel)))
            .on_disabled_hover_text("Copy keys (Ctrl+C) — select some keyframes first")
            .clicked() { flags.copy_keys = true; }
        if ui.add_enabled(has_sel, egui::Button::new("✂"))
            .on_hover_text(format!("Cut {} (Ctrl+X)", plural_keys(n_sel)))
            .on_disabled_hover_text("Cut keys (Ctrl+X) — select some keyframes first")
            .clicked() { flags.copy_keys = true; flags.cut_keys = true; }
        if ui.add_enabled(!st.key_clipboard.is_empty(), egui::Button::new("📋"))
            .on_hover_text(format!(
                "Paste {} at the playhead (Ctrl+V)",
                plural_keys(st.key_clipboard.len())
            ))
            .on_disabled_hover_text("Paste keys (Ctrl+V) — nothing copied yet")
            .clicked() { flags.paste_keys = true; }
        if let Some((msg, _)) = st.status_note.as_ref() {
            ui.label(egui::RichText::new(msg).weak());
        }
        ui.separator();
        ui.label("duration");
        let mut d = doc.duration;
        if ui.add(egui::DragValue::new(&mut d).speed(0.02).range(0.05..=600.0).suffix("s")).changed() {
            doc.duration = d;
            st.clip_dirty = true;
        }
        ui.separator();
        // Key-all commands (both — they serve different needs):
        // "all bones" drops a key on every armature bone at its current pose (a
        // full-body keyframe, even bones with no track yet); "all tracks" keys
        // every existing lane (transform + property) at its current value.
        if !bone_trs.is_empty()
            && ui.button("⏺ Key all bones")
                .on_hover_text("full-body key: every bone gets a key at its current pose, here at the playhead")
                .clicked()
        {
            for (name, trs) in bone_trs {
                write_key(doc, name, ph, trs);
            }
            st.clip_dirty = true;
        }
        if !doc.channels.is_empty()
            && ui.button("◎ Key all tracks")
                .on_hover_text("key every existing track (transform + property lanes) at its current value")
                .clicked()
        {
            for ci in 0..doc.channels.len() {
                let name = doc.channels[ci].node.clone();
                let trs = bone_trs
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, t)| *t)
                    .or_else(|| live_trs.get(&name).copied());
                if let Some(trs) = trs {
                    write_key(doc, &name, ph, &trs);
                }
                for ti in 0..doc.channels[ci].properties.len() {
                    let (comp, field) = {
                        let pt = &doc.channels[ci].properties[ti];
                        (pt.component.clone(), pt.field.clone())
                    };
                    let kind = prop_kind(&comp, &field);
                    let key = (name.clone(), comp, field);
                    let live = live_vals.get(&key).copied();
                    key_property_current(
                        &mut doc.channels[ci].properties[ti],
                        ph,
                        kind,
                        live,
                        live_strs.get(&key),
                        live_frames.get(&name),
                    );
                }
            }
            st.clip_dirty = true;
        }
        ui.separator();
        // ✚ Property: node ▸ component ▸ [group ▸] field, listing only the
        // components actually on each node (Unity's "Add Property"). Adds an
        // empty lane to key into.
        //
        // Grouped rather than one flat list per node, because a material has
        // three dozen animatable fields and a UI element two dozen. Flat,
        // the four anybody reaches for — a texture, an opacity — are lost in
        // a wall of surface maps, which is the same as not having them.
        ui.menu_button("✚ Property", |ui| {
            if node_fields.is_empty() {
                ui.weak("no animatable components in this subtree");
            }
            for (chan, disp, fields) in node_fields {
                ui.menu_button(disp, |ui| {
                    // Component order follows ANIMATABLE_PROPS, not the order
                    // fields happened to be collected in, so the menu is in
                    // the same place every time.
                    let mut comps: Vec<&str> = Vec::new();
                    for (c, _, _) in fields {
                        if !comps.contains(&c.as_str()) {
                            comps.push(c.as_str());
                        }
                    }
                    for comp in comps {
                        let mine: Vec<&(String, String, &'static str)> =
                            fields.iter().filter(|(c, _, _)| c == comp).collect();
                        // Does this channel already have a sprite lane? It
                        // writes the texture, the grid AND the cell, so
                        // offering those Material fields beside it would let
                        // two lanes write the same four values — and which
                        // one won would depend on the order they were added.
                        let sprite_lane = doc.channels.iter().any(|c| {
                            &c.node == chan
                                && c.properties.iter().any(|p| {
                                    p.component == floptle_scene::SPRITE_COMPONENT
                                        && p.field == floptle_scene::SPRITE_FIELD
                                })
                        });
                        let mut lane = |ui: &mut egui::Ui, field: &str| {
                            let owned = sprite_lane && owned_by_sprite(comp, field);
                            let exists = owned
                                || doc.channels.iter().any(|c| {
                                    &c.node == chan
                                        && c.properties
                                            .iter()
                                            .any(|p| p.component == comp && p.field == field)
                                });
                            if ui
                                .add_enabled(!exists, egui::Button::new(field))
                                .on_hover_text(
                                    "adds an empty lane — then key it, or ● Record and \
                                     change the value",
                                )
                                // A disabled widget never shows `on_hover_text`: egui
                                // opens that tooltip only for an enabled response. So
                                // the one explanation that matters — why it is greyed
                                // out — has to go on the other call.
                                .on_disabled_hover_text(if owned {
                                    "the Sprite ▸ frame lane on this node already writes it"
                                } else {
                                    "this node already has a lane for it"
                                })
                                .clicked()
                            {
                                add_property_track(doc, chan, comp, field);
                                st.clip_dirty = true;
                                ui.close();
                            }
                        };
                        ui.menu_button(comp, |ui| {
                            for (_, field, group) in mine.iter().filter(|(_, _, g)| g.is_empty())
                            {
                                lane(ui, field);
                                let _ = group;
                            }
                            let mut groups: Vec<&str> = Vec::new();
                            for (_, _, g) in &mine {
                                if !g.is_empty() && !groups.contains(g) {
                                    groups.push(g);
                                }
                            }
                            for g in groups {
                                ui.menu_button(g, |ui| {
                                    for (_, field, _) in
                                        mine.iter().filter(|(_, _, fg)| *fg == g)
                                    {
                                        lane(ui, field);
                                    }
                                });
                            }
                        });
                    }
                });
            }
        })
        .response
        .on_hover_text(
            "add a property lane (opacity, spritesheet cell, image…) under a node — \
             then key it, or just ● Record and change the value",
        );
        if ui.button("⚑ Add event at playhead").on_hover_text("events call a Lua function (by name) on this node's scripts when the playhead crosses them").clicked() {
            doc.events.push(AnimEventDoc { t: st.playhead.min(doc.duration), func: "onAnimEvent".into() });
            doc.events.sort_by(|a, b| a.t.total_cmp(&b.t));
            st.sel_event = doc
                .events
                .iter()
                .position(|e| (e.t - st.playhead.min(doc.duration)).abs() < 1e-5);
            st.clip_dirty = true;
        }
        if let Some(ei) = st.sel_event {
            if let Some(ev) = doc.events.get_mut(ei) {
                ui.separator();
                ui.label("event fn");
                if ui.add(egui::TextEdit::singleline(&mut ev.func).desired_width(130.0)).changed() {
                    st.clip_dirty = true;
                }
                let mut t = ev.t;
                if ui.add(egui::DragValue::new(&mut t).speed(0.01).range(0.0..=doc.duration).suffix("s")).changed() {
                    ev.t = t;
                    st.clip_dirty = true;
                }
                if ui.button("🗑").clicked() {
                    kill_event = Some(ei);
                }
            } else {
                st.sel_event = None;
            }
        }
    });
    if let Some(ei) = kill_event {
        doc.events.remove(ei);
        st.sel_event = None;
        st.clip_dirty = true;
    }
}

/// The curve view, when it stands in for the sheet: the toolbar, keyboard
/// and undo around it are shared. Returns true when it drew.
fn timeline_curves(ui: &mut egui::Ui, st: &mut AnimUiState, g: SheetGeom) -> bool {
    let Some((_, doc)) = st.clip_doc.as_mut() else { return false };
    let SheetGeom { px, label_w, dur, playing, tab_focused, .. } = g;
    if !st.curves.on {
        return false;
    }
    let hovered_rect = ui.available_rect_before_wrap();
    let edits = crate::anim_curves::curves_ui(
        ui,
        &mut st.curves,
        doc,
        dur,
        px,
        st.snap_fps,
        label_w,
        &mut st.playhead,
        &st.sel_keys,
    );
    if let Some((ci, t)) = edits.select {
        st.sel_keys = vec![(ci, t)];
        st.sel_prop = None;
    }
    if crate::anim_curves::apply_curve_edits(doc, &edits) {
        st.clip_dirty = true;
    }
    st.sheet_hovered = ui.rect_contains_pointer(hovered_rect);
    // The transport and undo keys the sheet answers, answered here too.
    if !playing && (tab_focused || st.sheet_hovered) && !ui.ctx().text_edit_focused() {
        let (sp, home, end, left, right, fit, ctrl, shift, z, y, tab) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::Home),
                i.key_pressed(egui::Key::End),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::F),
                i.modifiers.command || i.modifiers.ctrl,
                i.modifiers.shift,
                i.key_pressed(egui::Key::Z),
                i.key_pressed(egui::Key::Y),
                i.key_pressed(egui::Key::Tab),
            )
        });
        let step = if st.snap_fps > 0.0 { 1.0 / st.snap_fps } else { 0.1 };
        if ctrl && z && !shift && clip_undo_redo(st, false) {
            st.clip_dirty = true;
        }
        if ctrl && (y || (z && shift)) && clip_undo_redo(st, true) {
            st.clip_dirty = true;
        }
        if sp {
            st.preview_playing = !st.preview_playing;
        }
        if home {
            st.playhead = 0.0;
            st.preview_playing = false;
        }
        if end {
            st.playhead = dur;
            st.preview_playing = false;
        }
        if left {
            st.playhead = (st.playhead - step).max(0.0);
            st.preview_playing = false;
        }
        if right {
            st.playhead = (st.playhead + step).min(dur);
            st.preview_playing = false;
        }
        if fit {
            st.fit_pending = true;
            st.curves.vrange = None;
        }
        if tab {
            st.curves.on = false;
        }
    }
    true
}

/// The sheet: ruler, event lane, one row per channel and property track,
/// the deferred edits those rows asked for, the keyboard, the stretch grip,
/// the marquee, and the playhead.
fn timeline_sheet(
    ui: &mut egui::Ui,
    st: &mut AnimUiState,
    live: &TimelineLive,
    g: SheetGeom,
    flags: &mut SheetFlags,
    pending_select: &mut Option<TrackSelect>,
) -> Option<egui::scroll_area::ScrollAreaOutput<()>> {
    // The clip leaves `st` for the draw, so the rows can take both: nothing
    // in the sheet reads `clip_doc` while it is out.
    let (clip_name, mut clip) = st.clip_doc.take()?;
    let doc = &mut clip;
    let SheetGeom { px, label_w, lane_h, ruler_h, event_h, dur, .. } = g;
    // One lane per channel (its transform union) plus one per property track,
    // counting only the rows the filter lets through.
    let row_filter = st.row_filter.trim().to_lowercase();
    let row_shown = |node: &str| {
        row_filter.is_empty()
            || node.to_lowercase().contains(&row_filter)
            || (node.is_empty() && "(this node)".contains(&row_filter))
    };
    let n_rows: usize = doc
        .channels
        .iter()
        .filter(|c| row_shown(&c.node))
        .map(|c| {
            let opened = if st.expanded_nodes.contains(&c.node) {
                Lane::ALL.iter().filter(|&&l| lane_of(c, l).is_some()).count()
            } else {
                0
            };
            1 + opened + c.properties.len()
        })
        .sum();
    let body_h = ruler_h + event_h + (n_rows.max(1) as f32) * lane_h + 8.0;
    let mut area = egui::ScrollArea::both().auto_shrink([false, true]).max_height(ui.available_height());
    if let Some(t) = st.scroll_target.take() {
        area = area.scroll_offset(t);
    }
    let out = area.show(ui, |ui| {
        let want_w = (label_w + dur * px + 140.0).max(ui.available_width());
        // The body is itself a click target, registered first so every lane/key
        // widget layered on top wins the pointer — a click that reaches it hit
        // empty space, which deselects (like clicking off in any editor).
        let (full, bg_resp) =
            ui.allocate_exact_size(egui::vec2(want_w, body_h), Sense::click_and_drag());
        if bg_resp.clicked() {
            st.sel_prop = None;
            st.sel_event = None;
            st.sel_keys.clear();
        }
        // Click-drag on empty sheet = marquee box select (keys layered on top win
        // the pointer, so a drag that reaches here started on empty space). While
        // dragging we rebuild sel_keys from the keys inside the box each frame.
        if bg_resp.drag_started()
            && let Some(p) = bg_resp.interact_pointer_pos()
        {
            st.marquee = Some((p, p));
            st.sel_keys.clear();
            st.sel_prop = None;
        }
        if bg_resp.dragged()
            && let Some(p) = bg_resp.interact_pointer_pos()
            && let Some(m) = st.marquee.as_mut()
        {
            m.1 = p;
            st.sel_keys.clear();
        }
        if bg_resp.drag_stopped() {
            st.marquee = None;
        }
        let marquee = st.marquee.map(|(a, b)| Rect::from_two_pos(a, b));
        let painter = ui.painter_at(full);
        let tl_left = full.left() + label_w;
        // The edge of the name column drags to resize it, so a rig with long
        // bone names gets the room it needs and a packed sheet gives it back.
        let handle = Rect::from_min_size(Pos2::new(tl_left - 3.0, full.top()), egui::vec2(6.0, full.height()));
        let hresp = ui.interact(handle, ui.id().with("anim-label-edge"), Sense::drag());
        if hresp.hovered() || hresp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }
        if hresp.dragged() {
            st.label_w = (st.label_w + hresp.drag_delta().x).clamp(ANIM_LABEL_MIN, ANIM_LABEL_MAX);
        }
        painter.line_segment(
            [Pos2::new(tl_left - 0.5, full.top()), Pos2::new(tl_left - 0.5, full.bottom())],
            Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
        );
        // Row names stay inside their column whatever their length.
        let label_painter = painter.with_clip_rect(Rect::from_min_max(
            full.left_top(),
            Pos2::new(tl_left - 2.0, full.bottom()),
        ));
        let view = crate::timeline::TimelineView { left: tl_left, px_per_s: px, duration: dur };
        let time_to_x = |t: f32| view.time_to_x(t);
        let x_to_time = |x: f32| view.x_to_time(x);

        // ---- ruler (scrub) ----
        let ruler = Rect::from_min_size(Pos2::new(tl_left, full.top()), egui::vec2(dur * px + 100.0, ruler_h));
        let rresp = ui.interact(ruler, ui.id().with("anim-ruler"), Sense::click_and_drag());
        if (rresp.dragged() || rresp.clicked())
            && let Some(p) = rresp.interact_pointer_pos() {
                st.playhead = crate::timeline::snap_time(x_to_time(p.x), st.snap_fps);
                st.preview_playing = false;
            }
        painter.rect_filled(ruler, 0.0, ui.visuals().extreme_bg_color);

        // ---- event lane ----
        let ev_rect = Rect::from_min_size(
            Pos2::new(full.left(), full.top() + ruler_h),
            egui::vec2(full.width(), event_h),
        );
        painter.rect_filled(
            Rect::from_min_size(Pos2::new(tl_left, ev_rect.top()), egui::vec2(dur * px, event_h)),
            0.0,
            ui.visuals().faint_bg_color,
        );
        painter.text(
            Pos2::new(full.left() + 4.0, ev_rect.center().y),
            Align2::LEFT_CENTER,
            "⚑ events",
            FontId::proportional(11.0),
            EVENT_COLOR,
        );
        let mut ev_drag: Option<(usize, f32)> = None;
        for (ei, ev) in doc.events.iter().enumerate() {
            let x = time_to_x(ev.t);
            let flag = Rect::from_center_size(Pos2::new(x, ev_rect.center().y), egui::vec2(12.0, event_h));
            let id = ui.id().with(("anim-event", ei));
            let resp = ui.interact(flag, id, Sense::click_and_drag());
            let col = if st.sel_event == Some(ei) { ACCENT } else { EVENT_COLOR };
            painter.line_segment(
                [Pos2::new(x, ev_rect.top() + 2.0), Pos2::new(x, ev_rect.bottom() - 2.0)],
                Stroke::new(2.0, col),
            );
            painter.text(
                Pos2::new(x + 3.0, ev_rect.top() + 4.0),
                Align2::LEFT_TOP,
                &ev.func,
                FontId::proportional(9.0),
                col.gamma_multiply(0.9),
            );
            if resp.clicked() {
                st.sel_event = Some(ei);
                st.sel_prop = None;
            }
            if resp.dragged()
                && let Some(p) = resp.interact_pointer_pos() {
                    ev_drag = Some((ei, x_to_time(p.x)));
                }
            resp.context_menu(|ui| {
                if ui.button("🗑 Delete event").clicked() {
                    ev_drag = Some((ei, f32::NAN)); // NaN = delete
                    ui.close();
                }
            });
        }
        if let Some((ei, t)) = ev_drag {
            if t.is_nan() {
                doc.events.remove(ei);
                st.sel_event = None;
            } else if let Some(ev) = doc.events.get_mut(ei) {
                ev.t = crate::timeline::snap_time(t, st.snap_fps);
                st.sel_event = Some(ei);
            }
            st.clip_dirty = true;
        }

        // ---- channel + property rows ----
        // Each channel draws a node lane (the union of its transform keys) then
        // one lane per property track indented beneath it — every lane shares the
        // same time axis and the same draggable diamonds, so a spritesheet `cell`
        // reads as a keyframe under its node, not a separate numeric panel.
        //
        // Lane interactions (registered under the keys, so keys win the pointer):
        //   · double-click a lane strip = key there (pose / current value)
        //   · right-click a label = the lane's menu (key, add property, step, delete)
        //   · single-click empty lane = deselect
        let rows_top = full.top() + ruler_h + event_h;
        // Is the in-flight key drag moving a whole multi-selection together? (The
        // dragged key must itself be part of a >1 selection.) If so its delta drags
        // every selected key; otherwise only the one key moves.
        let (drag_delta, group_move) = match st.key_drag {
            Some((aci, aot, apt)) => {
                let in_sel =
                    st.sel_keys.iter().any(|&(c, t)| c == aci && (t - aot).abs() < 1e-6);
                (apt - aot, in_sel && st.sel_keys.len() > 1)
            }
            None => (0.0, false),
        };
        // Live stretch factor while dragging the selection's right grip: selected
        // keys scale around the selection's left edge (`sel_min`).
        let (sel_min, sel_max) = {
            let mut lo = f32::INFINITY;
            let mut hi = f32::NEG_INFINITY;
            for &(_, t) in &st.sel_keys {
                lo = lo.min(t);
                hi = hi.max(t);
            }
            (lo, hi)
        };
        let stretch_factor = match st.stretch_drag {
            Some(newmax) if sel_max > sel_min + 1e-4 => {
                Some(((newmax - sel_min) / (sel_max - sel_min)).max(0.02))
            }
            _ => None,
        };
        let drag = SheetDrag { drag_delta, group_move, sel_min, stretch_factor };
        let c = SheetCanvas { full, tl_left, rows_top, painter: &painter, label_painter: &label_painter, marquee, view };
        let acts = sheet_rows(ui, st, doc, live, g, &c, drag, flags, pending_select, &row_shown);
        apply_row_actions(st, doc, live, flags, acts);
        sheet_keys(ui, st, doc, g, flags, &row_shown);

        // ---- stretch grip: scale the time-span of a multi-selection ----
        // With ≥2 keys spanning a range selected, a span bar sits just under the
        // event lane with an anchor tick at the left edge and a draggable grip at
        // the right; dragging the grip scales every selected key's offset from the
        // left edge (stretch/squash the timing). Applied once on release.
        if st.sel_keys.len() >= 2 && sel_max > sel_min + 1e-4 {
            let gy = full.top() + ruler_h + event_h - 3.0;
            let cur_max = st.stretch_drag.unwrap_or(sel_max);
            let lx = time_to_x(sel_min);
            let rx = time_to_x(cur_max);
            painter.line_segment(
                [Pos2::new(lx, gy), Pos2::new(rx, gy)],
                Stroke::new(2.0, STRETCH_COL.gamma_multiply(0.8)),
            );
            painter.line_segment(
                [Pos2::new(lx, gy - 4.0), Pos2::new(lx, gy + 4.0)],
                Stroke::new(2.0, STRETCH_COL),
            );
            let grip = Rect::from_center_size(Pos2::new(rx, gy), egui::vec2(9.0, 13.0));
            let gresp = ui.interact(grip, ui.id().with("anim-stretch-grip"), Sense::click_and_drag());
            painter.rect_filled(
                grip,
                2.0,
                if gresp.hovered() || st.stretch_drag.is_some() { ACCENT } else { STRETCH_COL },
            );
            if gresp.drag_started() {
                st.stretch_drag = Some(sel_max);
            }
            if gresp.dragged()
                && let Some(p) = gresp.interact_pointer_pos()
            {
                st.stretch_drag = Some(
                    crate::timeline::snap_time(x_to_time(p.x), st.snap_fps).max(sel_min + 0.02),
                );
            }
            if gresp.drag_stopped()
                && let Some(newmax) = st.stretch_drag.take()
            {
                let f = ((newmax - sel_min) / (sel_max - sel_min)).max(0.02);
                if (f - 1.0).abs() > 1e-4 {
                    let mut sel = st.sel_keys.clone();
                    sel.sort_by(|a, b| a.1.total_cmp(&b.1));
                    if f > 1.0 {
                        sel.reverse(); // expanding → move the rightmost first
                    }
                    let mut new_sel = Vec::new();
                    for (ci, t) in sel {
                        let nt = (sel_min + (t - sel_min) * f).max(0.0);
                        if let Some(ch) = doc.channels.get_mut(ci) {
                            retime_channel(ch, t, nt);
                        }
                        new_sel.push((ci, nt));
                    }
                    st.sel_keys = new_sel;
                    st.clip_dirty = true;
                }
            }
        }

        // ---- marquee selection box ----
        if let Some(mq) = marquee {
            painter.rect_filled(mq, 0.0, ACCENT.gamma_multiply(0.12));
            painter.rect_stroke(
                mq,
                0.0,
                Stroke::new(1.0, ACCENT.gamma_multiply(0.8)),
                egui::StrokeKind::Inside,
            );
        }

        // ---- playhead over everything ----
        let xp = time_to_x(st.playhead.min(dur));
        let ph_col = if st.record { RECORD_RED } else { PLAYHEAD };
        painter.line_segment(
            [Pos2::new(xp, full.top()), Pos2::new(xp, full.bottom())],
            Stroke::new(1.5, ph_col),
        );
        let xe = time_to_x(dur);
        painter.line_segment(
            [Pos2::new(xe, full.top()), Pos2::new(xe, full.bottom())],
            Stroke::new(1.0, Color32::from_rgb(150, 150, 170)),
        );
        // Recording: a red frame around the sheet — the second half of the
        // ● REC cue, so it's unmissable that edits are being keyed.
        if st.record {
            painter.rect_stroke(
                Rect::from_min_size(
                    Pos2::new(tl_left, full.top()),
                    egui::vec2(dur * px, full.height()),
                ),
                0.0,
                Stroke::new(1.5, RECORD_RED.gamma_multiply(0.6)),
                egui::StrokeKind::Inside,
            );
        }
        // ruler ticks over the top strip
        draw_ruler(&painter, Rect::from_min_size(Pos2::new(tl_left, full.top()), egui::vec2(dur * px, ruler_h)), dur, st.playhead.min(dur), px, st.snap_fps);
    });
    st.clip_doc = Some((clip_name, clip));
    Some(out)
}

/// What the rows asked for, applied once the painter's borrow ends: every
/// edit here is deferred because the menus run inside it.
#[derive(Default)]
struct RowActions {
    /// A transform lane retime: (channel, old t, new t).
    retime: Option<(usize, f32, f32)>,
    /// A retime on one transform lane of an opened node row.
    lane_retime: Option<(usize, Lane, f32, f32)>,
    /// A delete on one transform lane.
    lane_delete: Option<(usize, Lane, f32)>,
    /// An interpolation mode for one transform lane key.
    lane_mode: Option<(usize, Lane, f32, Option<AnimInterpDoc>)>,
    /// Open or close a node row.
    toggle_expand: Option<String>,
    /// Shift every selected key by this delta.
    group_retime: Option<f32>,
    /// Delete a transform key: (channel, t).
    delete_key: Option<(usize, f32)>,
    /// A property key retime: (ci, ti, old, new).
    prop_retime: Option<(usize, usize, f32, f32)>,
    /// A property key delete: (ci, ti, t).
    prop_delete: Option<(usize, usize, f32)>,
    /// A mode for a transform key: (channel, t, whole selection?, mode).
    key_mode: Option<(usize, f32, bool, Option<AnimInterpDoc>)>,
    /// A mode for a property key: (ci, ti, t, mode).
    prop_key_mode: Option<(usize, usize, f32, Option<AnimInterpDoc>)>,
    /// Select a property key: (ci, ti, ki).
    prop_select: Option<(usize, usize, usize)>,
    /// Key the live pose on channel ci at t.
    pose_key_at: Option<(usize, f32)>,
    /// Key the live or carried value: (ci, ti, t).
    prop_key_at: Option<(usize, usize, f32)>,
    /// Toggle a property track between step and smooth.
    prop_step_toggle: Option<(usize, usize)>,
    /// Remove a property track.
    prop_remove: Option<(usize, usize)>,
    /// Delete a whole channel.
    chan_delete: Option<usize>,
    /// Add a property track: (chan, comp, field).
    add_track_for: Option<(String, String, String)>,
}

/// The sheet's canvas for this frame: the full rect, where the time axis
/// starts, where the rows start, the painters, and the marquee in flight.
struct SheetCanvas<'a> {
    full: Rect,
    tl_left: f32,
    rows_top: f32,
    painter: &'a egui::Painter,
    label_painter: &'a egui::Painter,
    marquee: Option<Rect>,
    view: crate::timeline::TimelineView,
}

/// The in-flight drag facts every row reads: the key drag's delta and
/// whether it moves the whole selection, the selection's left edge, and the
/// live stretch factor.
#[derive(Clone, Copy)]
struct SheetDrag {
    drag_delta: f32,
    group_move: bool,
    sel_min: f32,
    stretch_factor: Option<f32>,
}

/// One row per channel, with its property tracks beneath it: the lanes,
/// the keys, their drags and menus. Returns what they asked for.
#[allow(clippy::too_many_arguments)]
fn sheet_rows(
    ui: &mut egui::Ui,
    st: &mut AnimUiState,
    doc: &mut AnimClipDoc,
    live: &TimelineLive,
    g: SheetGeom,
    c: &SheetCanvas,
    drag: SheetDrag,
    flags: &mut SheetFlags,
    pending_select: &mut Option<TrackSelect>,
    row_shown: &dyn Fn(&str) -> bool,
) -> RowActions {
    let TimelineLive { live_trs, node_fields, chan_entity, bone_idx, .. } = live;
    let SheetGeom { px, label_w, lane_h, ph, dur, .. } = g;
    let SheetCanvas { full, tl_left, rows_top, painter, label_painter, marquee, view, .. } = *c;
    let time_to_x = |t: f32| view.time_to_x(t);
    let x_to_time = |x: f32| view.x_to_time(x);
    let SheetDrag { drag_delta, group_move, sel_min, stretch_factor, .. } = drag;
    let mut acts = RowActions::default();
    let mut row_i = 0usize;
    let stripe = |painter: &egui::Painter, row_i: usize, y: f32, ui: &egui::Ui| {
        if row_i.is_multiple_of(2) {
            painter.rect_filled(
                Rect::from_min_size(Pos2::new(tl_left, y), egui::vec2(dur * px, lane_h)),
                0.0,
                ui.visuals().faint_bg_color.gamma_multiply(0.6),
            );
        }
    };
    // By index: the lanes below edit `doc` (keys, menus, removals) while
    // this walks it, which an iterator over the channels would hold borrowed.
    #[allow(clippy::needless_range_loop)]
    for ci in 0..doc.channels.len() {
        if !row_shown(&doc.channels[ci].node) {
            continue;
        }
        // --- node lane: label + transform-union diamonds ---
        let y = rows_top + row_i as f32 * lane_h;
        stripe(painter, row_i, y, ui);
        row_i += 1;
        let cy = y + lane_h * 0.5;
        let chan_name = doc.channels[ci].node.clone();
        let label =
            if chan_name.is_empty() { "(this node)" } else { chan_name.as_str() };
        // ⏵/⏷ at the left of a node with transform lanes opens it into them.
        let has_lanes = Lane::ALL.iter().any(|&l| lane_of(&doc.channels[ci], l).is_some());
        let expanded = has_lanes && st.expanded_nodes.contains(&chan_name);
        let toggle_w = if has_lanes { 14.0 } else { 0.0 };
        if has_lanes {
            let trect = Rect::from_min_size(Pos2::new(full.left(), y), egui::vec2(toggle_w, lane_h));
            let tresp = ui.interact(trect, ui.id().with(("chan-expand", ci)), Sense::click());
            if tresp.clicked() {
                acts.toggle_expand = Some(chan_name.clone());
            }
            if let Some(font) = row_font(lane_h) {
                label_painter.text(
                    Pos2::new(full.left() + 2.0, cy),
                    Align2::LEFT_CENTER,
                    if expanded { "⏷" } else { "⏵" },
                    font,
                    if tresp.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() },
                );
            }
        }
        // Label: right-click menu for the node's lane.
        let label_rect =
            Rect::from_min_size(Pos2::new(full.left() + toggle_w, y), egui::vec2(label_w - toggle_w, lane_h));
        let lresp =
            ui.interact(label_rect, ui.id().with(("chan-label", ci)), Sense::click());
        {
            let existing: Vec<(String, String)> = doc.channels[ci]
                .properties
                .iter()
                .map(|p| (p.component.clone(), p.field.clone()))
                .collect();
            lresp.context_menu(|ui| {
                if live_trs.contains_key(&chan_name)
                    && ui.button("⏺ Key pose at playhead").clicked()
                {
                    acts.pose_key_at = Some((ci, ph));
                    ui.close();
                }
                if let Some((_, _, fields)) =
                    node_fields.iter().find(|(c, _, _)| *c == chan_name)
                {
                    // Same cascade as the header's ✚ Property, for the
                    // same reason: flat, a material's three dozen fields
                    // bury the four anybody wants.
                    ui.menu_button("✚ Add property", |ui| {
                        let mut comps: Vec<&str> = Vec::new();
                        for (c, _, _) in fields {
                            if !comps.contains(&c.as_str()) {
                                comps.push(c.as_str());
                            }
                        }
                        for comp in comps {
                            let mine: Vec<&(String, String, &'static str)> =
                                fields.iter().filter(|(c, _, _)| c == comp).collect();
                            let mut lane = |ui: &mut egui::Ui, field: &String| {
                                let has =
                                    existing.iter().any(|(c, f)| c == comp && f == field);
                                if ui
                                    .add_enabled(!has, egui::Button::new(field))
                                    .clicked()
                                {
                                    acts.add_track_for = Some((
                                        chan_name.clone(),
                                        comp.to_string(),
                                        field.clone(),
                                    ));
                                    ui.close();
                                }
                            };
                            ui.menu_button(comp, |ui| {
                                for (_, field, _) in
                                    mine.iter().filter(|(_, _, g)| g.is_empty())
                                {
                                    lane(ui, field);
                                }
                                let mut groups: Vec<&str> = Vec::new();
                                for (_, _, g) in &mine {
                                    if !g.is_empty() && !groups.contains(g) {
                                        groups.push(g);
                                    }
                                }
                                for g in groups {
                                    ui.menu_button(g, |ui| {
                                        for (_, field, _) in
                                            mine.iter().filter(|(_, _, fg)| *fg == g)
                                        {
                                            lane(ui, field);
                                        }
                                    });
                                }
                            });
                        }
                    });
                }
                if ui.button("🗑 Delete node track").clicked() {
                    acts.chan_delete = Some(ci);
                    ui.close();
                }
            });
        }
        // Clicking a track's label selects the bone/node it drives, back in
        // the scene (so you can grab its gizmo) — deferred past the borrow.
        if lresp.clicked() {
            if let Some(&bi) = bone_idx.get(&chan_name) {
                *pending_select = Some(TrackSelect::Bone(bi));
            } else if let Some(&e) = chan_entity.get(&chan_name) {
                *pending_select = Some(TrackSelect::Node(e));
            }
        }
        if let Some(font) = row_font(lane_h) {
            label_painter.text(
                Pos2::new(full.left() + 4.0 + toggle_w, cy),
                Align2::LEFT_CENTER,
                label,
                font,
                if lresp.hovered() {
                    ui.visuals().strong_text_color()
                } else {
                    ui.visuals().text_color()
                },
            );
        }
        // A row too short for its name still says it on hover.
        if row_font(lane_h).is_none() {
            lresp.clone().on_hover_text(label);
        }
        // Lane strip: double-click keys the node's current pose there;
        // right-click inserts a key at the click position; a plain click on
        // empty lane deselects.
        let lane_strip = Rect::from_min_size(
            Pos2::new(tl_left, y),
            egui::vec2(dur * px, lane_h),
        );
        let sresp =
            ui.interact(lane_strip, ui.id().with(("chan-lane", ci)), Sense::click());
        if sresp.clicked() {
            st.sel_prop = None;
            st.sel_event = None;
        }
        if sresp.double_clicked()
            && live_trs.contains_key(&chan_name)
            && let Some(p) = sresp.interact_pointer_pos()
        {
            acts.pose_key_at =
                Some((ci, crate::timeline::snap_time(x_to_time(p.x), st.snap_fps)));
        }
        if live_trs.contains_key(&chan_name) || bone_idx.contains_key(&chan_name) {
            sresp.context_menu(|ui| {
                if ui
                    .button("⏺ Insert key here")
                    .on_hover_text("key this node's current pose at the click position")
                    .clicked()
                {
                    // The menu opens at the cursor; its left edge ≈ the click x.
                    let mx = ui.min_rect().left();
                    acts.pose_key_at =
                        Some((ci, crate::timeline::snap_time(x_to_time(mx), st.snap_fps)));
                    ui.close();
                }
            });
        }
        let times = union_times(&doc.channels[ci]);
        for (ki, &t) in times.iter().enumerate() {
            let selected =
                st.sel_keys.iter().any(|&(sc, stt)| sc == ci && (stt - t).abs() < 1e-6);
            // A drag previews at the pointer but the doc is only retimed on
            // Release — live-resorting mid-drag would hand it to a neighbour.
            // A group move shifts every selected key by the anchor's delta; a
            // stretch scales selected keys around the selection's left edge.
            let dragging_this = st
                .key_drag
                .is_some_and(|(dci, ot, _)| dci == ci && (ot - t).abs() < 1e-6);
            let draw_t = if dragging_this {
                st.key_drag.unwrap().2
            } else if group_move && selected {
                (t + drag_delta).max(0.0)
            } else if let (Some(f), true) = (stretch_factor, selected) {
                sel_min + (t - sel_min) * f
            } else {
                t
            };
            let c = Pos2::new(time_to_x(draw_t), cy);
            // Marquee box select: a key whose diamond falls in the box joins
            // the selection (rebuilt each drag frame).
            if let Some(mq) = marquee
                && mq.contains(c)
                && !selected
            {
                st.sel_keys.push((ci, t));
            }
            let id = ui.id().with(("anim-key", ci, ki));
            let resp = ui
                .interact(Rect::from_center_size(c, key_hit(lane_h)), id, Sense::click_and_drag());
            let col = if resp.hovered() || dragging_this || selected {
                ACCENT
            } else {
                KEY_COLOR
            };
            key_diamond(painter, c, col, channel_key_mode(&doc.channels[ci], t), key_size(lane_h));
            if selected {
                // A ring around multi-selected keys, so a selection reads at a glance.
                painter.circle_stroke(c, key_size(lane_h) + 3.5, Stroke::new(1.0, ACCENT.gamma_multiply(0.8)));
            }
            if resp.clicked() {
                let shift = ui.input(|i| i.modifiers.shift);
                if shift {
                    if let Some(p) =
                        st.sel_keys.iter().position(|&(sc, stt)| sc == ci && (stt - t).abs() < 1e-6)
                    {
                        st.sel_keys.remove(p);
                    } else {
                        st.sel_keys.push((ci, t));
                    }
                } else {
                    st.sel_keys = vec![(ci, t)];
                }
                st.sel_prop = None;
                st.sel_event = None;
            }
            if resp.drag_started() {
                st.key_drag = Some((ci, t, t));
                // Dragging a key that isn't in the selection makes it the selection.
                if !selected {
                    st.sel_keys = vec![(ci, t)];
                }
            }
            if resp.dragged()
                && let Some(p) = resp.interact_pointer_pos()
            {
                let nt = crate::timeline::snap_time(x_to_time(p.x), st.snap_fps);
                if let Some(kd) = st.key_drag.as_mut()
                    && kd.0 == ci
                    && (kd.1 - t).abs() < 1e-6
                {
                    kd.2 = nt;
                }
            }
            if resp.drag_stopped()
                && let Some((dci, ot, nt)) = st.key_drag.take()
                && dci == ci
                && (ot - t).abs() < 1e-6
                && (nt - ot).abs() > 1e-6
            {
                // A multi-selection moves as one; a lone key retimes by itself.
                if group_move {
                    acts.group_retime = Some(nt - ot);
                } else {
                    acts.retime = Some((ci, ot, nt));
                }
            }
            resp.context_menu(|ui| {
                // Acting on a multi-selection? Offer the batch verbs.
                if selected && st.sel_keys.len() > 1 {
                    if ui.button(format!("🗑 Delete {} keys", st.sel_keys.len())).clicked() {
                        flags.delete_sel = true;
                        ui.close();
                    }
                    if ui.button("⎘ Copy keys").clicked() {
                        flags.copy_keys = true;
                        ui.close();
                    }
                } else if ui.button("🗑 Delete key").clicked() {
                    acts.delete_key = Some((ci, t));
                    ui.close();
                }
                // How this key reaches the next one — per key, because
                // a clip holds on its beats and eases through the rest.
                ui.separator();
                let current = channel_key_mode(&doc.channels[ci], t);
                let lane_default = doc.channels[ci]
                    .translation
                    .as_ref()
                    .map(|l| l.step)
                    .or(doc.channels[ci].rotation.as_ref().map(|l| l.step))
                    .unwrap_or(false);
                interp_menu(ui, current, lane_default, &mut |mode| {
                    acts.key_mode = Some((ci, t, selected && st.sel_keys.len() > 1, mode));
                });
            });
        }
        // --- an opened node: one row per transform lane, each key editable
        // on its own — retime, delete, interpolation — without touching the
        // other two lanes at that time.
        if expanded {
            for lane in Lane::ALL {
                let Some(l) = lane_of(&doc.channels[ci], lane) else { continue };
                let y = rows_top + row_i as f32 * lane_h;
                stripe(painter, row_i, y, ui);
                row_i += 1;
                let cy = y + lane_h * 0.5;
                if let Some(font) = row_font(lane_h) {
                    label_painter.text(
                        Pos2::new(full.left() + 18.0 + toggle_w, cy),
                        Align2::LEFT_CENTER,
                        lane.label(),
                        font,
                        lane.color().gamma_multiply(0.85),
                    );
                }
                let (times, modes, step): (Vec<f32>, Vec<AnimKeyModeDoc>, bool) =
                    (l.times().to_vec(), l.modes().to_vec(), l.step());
                for (ki, &t) in times.iter().enumerate() {
                    let dragging_this = st
                        .lane_key_drag
                        .is_some_and(|(dci, dl, ot, _)| dci == ci && dl == lane && same_key_time(ot, t));
                    let draw_t = if dragging_this { st.lane_key_drag.unwrap().3 } else { t };
                    let c = Pos2::new(time_to_x(draw_t), cy);
                    let id = ui.id().with(("anim-lane-key", ci, lane as u8, ki));
                    let resp = ui.interact(
                        Rect::from_center_size(c, key_hit(lane_h)),
                        id,
                        Sense::click_and_drag(),
                    );
                    let col = if resp.hovered() || dragging_this { ACCENT } else { lane.color() };
                    key_diamond(painter, c, col, key_mode_at(&modes, t), key_size(lane_h));
                    if resp.drag_started() {
                        st.lane_key_drag = Some((ci, lane, t, t));
                    }
                    if resp.dragged()
                        && let Some(p) = resp.interact_pointer_pos()
                        && let Some(kd) = st.lane_key_drag.as_mut()
                        && kd.0 == ci
                        && kd.1 == lane
                        && same_key_time(kd.2, t)
                    {
                        kd.3 = crate::timeline::snap_time(x_to_time(p.x), st.snap_fps);
                    }
                    if resp.drag_stopped()
                        && let Some((dci, dl, ot, nt)) = st.lane_key_drag.take()
                        && dci == ci
                        && dl == lane
                        && same_key_time(ot, t)
                        && !same_key_time(nt, ot)
                    {
                        acts.lane_retime = Some((ci, lane, ot, nt));
                    }
                    resp.context_menu(|ui| {
                        if ui.button("🗑 Delete key").clicked() {
                            acts.lane_delete = Some((ci, lane, t));
                            ui.close();
                        }
                        ui.separator();
                        interp_menu(ui, key_mode_at(&modes, t), step, &mut |mode| {
                            acts.lane_mode = Some((ci, lane, t, mode));
                        });
                    });
                }
            }
        }
        // --- property lanes, indented under the node ---
        // By index, for the same reason as the channel loop above.
        #[allow(clippy::needless_range_loop)]
        for ti in 0..doc.channels[ci].properties.len() {
            let y = rows_top + row_i as f32 * lane_h;
            stripe(painter, row_i, y, ui);
            row_i += 1;
            let cy = y + lane_h * 0.5;
            let (comp, field, step) = {
                let pt = &doc.channels[ci].properties[ti];
                (pt.component.clone(), pt.field.clone(), pt.step)
            };
            // Label: right-click menu for this property lane.
            let label_rect = Rect::from_min_size(
                Pos2::new(full.left(), y),
                egui::vec2(label_w, lane_h),
            );
            let plresp = ui.interact(
                label_rect,
                ui.id().with(("prop-label", ci, ti)),
                Sense::click(),
            );
            plresp.context_menu(|ui| {
                if ui
                    .button("✚ Key current value at playhead")
                    .on_hover_text("writes the value the node has right now")
                    .clicked()
                {
                    acts.prop_key_at = Some((ci, ti, ph));
                    ui.close();
                }
                // Text and frames cannot blend at all, so offering the
                // toggle there is a control that does nothing: the
                // conversion forces Step back on load, so all it did was
                // persist a lie into the file.
                if !matches!(prop_kind(&comp, &field), PropKind::Text | PropKind::Frame)
                    && ui
                        .selectable_label(step, "Step (hold each key)")
                        .on_hover_text(
                            "no blending between keys — right for spritesheet frames",
                        )
                        .clicked()
                {
                    acts.prop_step_toggle = Some((ci, ti));
                    ui.close();
                }
                if ui.button("🗑 Delete track").clicked() {
                    acts.prop_remove = Some((ci, ti));
                    ui.close();
                }
            });
            if let Some(font) = row_font(lane_h) {
                label_painter.text(
                    Pos2::new(full.left() + 10.0, cy),
                    Align2::LEFT_CENTER,
                    format!("   {comp}.{field}"),
                    font,
                    if plresp.hovered() {
                        PROP_LABEL_COLOR.gamma_multiply(1.4)
                    } else {
                        PROP_LABEL_COLOR
                    },
                );
            } else {
                plresp.clone().on_hover_text(format!("{comp}.{field}"));
            }
            // Lane strip: double-click = key the current value at that time.
            let lane_strip = Rect::from_min_size(
                Pos2::new(tl_left, y),
                egui::vec2(dur * px, lane_h),
            );
            let presp = ui.interact(
                lane_strip,
                ui.id().with(("prop-lane", ci, ti)),
                Sense::click(),
            );
            if presp.clicked() {
                st.sel_prop = None;
                st.sel_event = None;
            }
            if presp.double_clicked()
                && let Some(p) = presp.interact_pointer_pos()
            {
                acts.prop_key_at = Some((
                    ci,
                    ti,
                    crate::timeline::snap_time(x_to_time(p.x), st.snap_fps),
                ));
            }
            let n_keys = doc.channels[ci].properties[ti].times.len();
            for ki in 0..n_keys {
                let t = doc.channels[ci].properties[ti].times[ki];
                let dragging_this = st.prop_key_drag.is_some_and(|(dci, dti, ot, _)| {
                    dci == ci && dti == ti && (ot - t).abs() < 1e-6
                });
                let draw_t = if dragging_this { st.prop_key_drag.unwrap().3 } else { t };
                let c = Pos2::new(time_to_x(draw_t), cy);
                let id = ui.id().with(("anim-prop-key", ci, ti, ki));
                let resp = ui
                    .interact(Rect::from_center_size(c, key_hit(lane_h)), id, Sense::click_and_drag());
                let selected = st.sel_prop == Some((ci, ti, ki));
                let col = if resp.hovered() || dragging_this || selected {
                    ACCENT
                } else {
                    PROP_KEY_COLOR
                };
                key_diamond(
                    painter,
                    c,
                    col,
                    key_mode_at(&doc.channels[ci].properties[ti].modes, t),
                    key_size(lane_h),
                );
                if resp.clicked() {
                    acts.prop_select = Some((ci, ti, ki));
                }
                if resp.drag_started() {
                    st.prop_key_drag = Some((ci, ti, t, t));
                    acts.prop_select = Some((ci, ti, ki));
                }
                if resp.dragged()
                    && let Some(p) = resp.interact_pointer_pos()
                {
                    let nt = crate::timeline::snap_time(x_to_time(p.x), st.snap_fps);
                    if let Some(kd) = st.prop_key_drag.as_mut()
                        && kd.0 == ci
                        && kd.1 == ti
                        && (kd.2 - t).abs() < 1e-6
                    {
                        kd.3 = nt;
                    }
                }
                if resp.drag_stopped()
                    && let Some((dci, dti, ot, nt)) = st.prop_key_drag.take()
                    && dci == ci
                    && dti == ti
                    && (ot - t).abs() < 1e-6
                    && (nt - ot).abs() > 1e-6
                {
                    acts.prop_retime = Some((ci, ti, ot, nt));
                }
                resp.context_menu(|ui| {
                    if ui.button("🗑 Delete key").clicked() {
                        acts.prop_delete = Some((ci, ti, t));
                        ui.close();
                    }
                    // Not offered on a text or frame lane: those cannot
                    // blend at all, the conversion forces Step on load,
                    // and a control that only persists a lie into the
                    // file is worse than no control.
                    if !matches!(prop_kind(&comp, &field), PropKind::Text | PropKind::Frame)
                    {
                        ui.separator();
                        let pt = &doc.channels[ci].properties[ti];
                        let current = key_mode_at(&pt.modes, t);
                        interp_menu(ui, current, pt.step, &mut |mode| {
                            acts.prop_key_mode = Some((ci, ti, t, mode));
                        });
                    }
                });
            }
        }
    }
    if doc.channels.is_empty() {
        painter.text(
            Pos2::new(tl_left + 12.0, rows_top + lane_h * 0.7),
            Align2::LEFT_CENTER,
            "no keys yet — ● Record then pose nodes / change properties, or ✚ Property to add a lane",
            FontId::proportional(11.5),
            ui.visuals().weak_text_color(),
        );
    }
    acts
}

/// Apply what the rows asked for, once the painter's borrow has ended.
fn apply_row_actions(st: &mut AnimUiState, doc: &mut AnimClipDoc, live: &TimelineLive, flags: &SheetFlags, acts: RowActions) {
    let TimelineLive { live_trs, live_vals, live_frames, live_strs, .. } = live;
    if let Some((ci, old, new)) = acts.retime {
        retime_channel(&mut doc.channels[ci], old, new);
        st.clip_dirty = true;
    }
    if let Some((ci, lane, old, new)) = acts.lane_retime
        && let Some(l) = lane_of_mut(&mut doc.channels[ci], lane)
    {
        l.retime(old, new.max(0.0));
        st.clip_dirty = true;
    }
    if let Some((ci, lane, t)) = acts.lane_delete {
        delete_lane_key(&mut doc.channels[ci], lane, t);
        drop_empty_channel(doc, ci);
        st.clip_dirty = true;
    }
    if let Some((ci, lane, t, mode)) = acts.lane_mode
        && let Some(l) = lane_of_mut(&mut doc.channels[ci], lane)
    {
        set_key_mode(l.modes_mut(), t, mode);
        st.clip_dirty = true;
    }
    if let Some(name) = acts.toggle_expand
        && !st.expanded_nodes.remove(&name)
    {
        st.expanded_nodes.insert(name);
    }
    // Group move: shift every selected key by the same delta. Process in a
    // collision-safe order (rightmost first when moving right) so a key never
    // lands on — and merges into — a not-yet-moved neighbour.
    if let Some(delta) = acts.group_retime.filter(|d| d.abs() > 1e-6) {
        let mut sel = st.sel_keys.clone();
        sel.sort_by(|a, b| a.1.total_cmp(&b.1));
        if delta > 0.0 {
            sel.reverse();
        }
        let mut new_sel = Vec::new();
        for (ci, t) in sel {
            let nt = (t + delta).max(0.0);
            if let Some(ch) = doc.channels.get_mut(ci) {
                retime_channel(ch, t, nt);
            }
            new_sel.push((ci, nt));
        }
        st.sel_keys = new_sel;
        st.clip_dirty = true;
    }
    if let Some((ci, t)) = acts.delete_key {
        delete_channel_key(&mut doc.channels[ci], t);
        drop_empty_channel(doc, ci);
        st.clip_dirty = true;
    }
    if let Some((ci, t, whole_selection, mode)) = acts.key_mode {
        let targets: Vec<(usize, f32)> = if whole_selection {
            st.sel_keys.clone()
        } else {
            vec![(ci, t)]
        };
        for (ci, t) in targets {
            if let Some(ch) = doc.channels.get_mut(ci) {
                set_channel_key_mode(ch, t, mode);
            }
        }
        st.clip_dirty = true;
    }
    if let Some((ci, ti, t, mode)) = acts.prop_key_mode
        && let Some(pt) = doc.channels[ci].properties.get_mut(ti)
    {
        set_key_mode(&mut pt.modes, t, mode);
        st.clip_dirty = true;
    }
    // Context-menu "Delete N keys" (works regardless of keyboard focus).
    if flags.delete_sel && !st.sel_keys.is_empty() {
        let targets: Vec<(String, f32)> = st
            .sel_keys
            .iter()
            .filter_map(|&(ci, t)| doc.channels.get(ci).map(|c| (c.node.clone(), t)))
            .collect();
        for (node, t) in targets {
            if let Some(ci) = doc.channels.iter().position(|c| c.node == node) {
                delete_channel_key(&mut doc.channels[ci], t);
                drop_empty_channel(doc, ci);
            }
        }
        st.sel_keys.clear();
        st.clip_dirty = true;
    }
    if let Some(sel) = acts.prop_select {
        st.sel_prop = Some(sel);
        st.sel_event = None;
    }
    if let Some((ci, ti, old, new)) = acts.prop_retime {
        retime_property_key(&mut doc.channels[ci].properties[ti], old, new);
        st.sel_prop = None; // key indices shift after a acts.retime
        st.clip_dirty = true;
    }
    if let Some((ci, ti, t)) = acts.prop_delete {
        delete_property_key(doc, ci, ti, t);
        st.sel_prop = None;
        st.clip_dirty = true;
    }
    // Deferred lane actions (context menus / double-clicks).
    if let Some((ci, t)) = acts.pose_key_at {
        let name = doc.channels[ci].node.clone();
        if let Some(trs) = live_trs.get(&name) {
            write_key(doc, &name, t, trs);
            st.clip_dirty = true;
        }
    }
    if let Some((ci, ti, t)) = acts.prop_key_at {
        let (chan, comp, field) = {
            let pt = &doc.channels[ci].properties[ti];
            (doc.channels[ci].node.clone(), pt.component.clone(), pt.field.clone())
        };
        let kind = prop_kind(&comp, &field);
        let key = (chan.clone(), comp, field);
        let live = live_vals.get(&key).copied();
        let ki = key_property_current(
            &mut doc.channels[ci].properties[ti],
            t,
            kind,
            live,
            live_strs.get(&key),
            live_frames.get(&chan),
        );
        // Select the fresh key so its value is instantly editable below.
        st.sel_prop = Some((ci, ti, ki));
        st.sel_event = None;
        if t > doc.duration {
            doc.duration = t;
        }
        st.clip_dirty = true;
    }
    if let Some((chan, comp, field)) = acts.add_track_for {
        add_property_track(doc, &chan, &comp, &field);
        st.clip_dirty = true;
    }
    if let Some((ci, ti)) = acts.prop_step_toggle {
        let pt = &mut doc.channels[ci].properties[ti];
        pt.step = !pt.step;
        st.clip_dirty = true;
    }
    if let Some((ci, ti)) = acts.prop_remove {
        doc.channels[ci].properties.remove(ti);
        drop_empty_channel(doc, ci);
        st.sel_prop = None;
        st.clip_dirty = true;
    }
    if let Some(ci) = acts.chan_delete {
        doc.channels.remove(ci);
        st.sel_prop = None;
        st.clip_dirty = true;
    }
}

/// The keyboard over the sheet: transport, undo, the clipboard, selection
/// and deletion — only when the sheet owns the chord and no text field has
/// focus.
fn sheet_keys(ui: &mut egui::Ui, st: &mut AnimUiState, doc: &mut AnimClipDoc, g: SheetGeom, flags: &mut SheetFlags, row_shown: &dyn Fn(&str) -> bool) {
    let SheetGeom { dur, playing, tab_focused, .. } = g;
    // ---- keyboard transport (only when no text field is focused, not playing) ----
    //
    // What yields is a text field (a clip name, a numeric entry), which
    // `text_edit_focused` asks and the window-level `typing` gate uses.
    // `m.focused().is_none()` would be "nothing anywhere in the editor
    // has focus", and egui focuses every clickable widget you click, so
    // clicking a lane header, a state button, the ⏵ transport or any
    // slider in this panel would switch the whole transport off.
    //
    // The other half is ownership. The window handler routes Ctrl+C/V
    // to the scene whenever the timeline does not own the chord, so
    // without this a paste aimed at the Hierarchy would also drop
    // keyframes at the playhead. One chord, one owner: the focused tab
    // or the panel under the pointer, both halves read by `main.rs`
    // too, so the two sides cannot disagree about who is about to act.
    let owns_chord = tab_focused || st.sheet_hovered;
    if !playing && owns_chord && !ui.ctx().text_edit_focused() {
        // egui turns Ctrl+C/X/V into Copy/Cut/Paste events (the raw key is
        // consumed), so those must be read from `events`, not key_pressed —
        // that was why copy/paste "did nothing". Undo/redo have no such event.
        let (sp, home, end, left, right, del, fit, ctrl, shift, z, y, a, dup, prevk, nextk, copy_ev, cut_ev, paste_ev) =
            ui.input(|i| {
                let (mut co, mut cu, mut pa) = (false, false, false);
                for e in &i.events {
                    match e {
                        egui::Event::Copy => co = true,
                        egui::Event::Cut => cu = true,
                        egui::Event::Paste(_) => pa = true,
                        _ => {}
                    }
                }
                (
                    i.key_pressed(egui::Key::Space),
                    i.key_pressed(egui::Key::Home),
                    i.key_pressed(egui::Key::End),
                    i.key_pressed(egui::Key::ArrowLeft),
                    i.key_pressed(egui::Key::ArrowRight),
                    i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
                    i.key_pressed(egui::Key::F),
                    i.modifiers.command || i.modifiers.ctrl,
                    i.modifiers.shift,
                    i.key_pressed(egui::Key::Z),
                    i.key_pressed(egui::Key::Y),
                    i.key_pressed(egui::Key::A),
                    i.key_pressed(egui::Key::D),
                    i.key_pressed(egui::Key::Comma) || i.key_pressed(egui::Key::OpenBracket),
                    i.key_pressed(egui::Key::Period) || i.key_pressed(egui::Key::CloseBracket),
                    co,
                    cu,
                    pa,
                )
            });
        let step = if st.snap_fps > 0.0 { 1.0 / st.snap_fps } else { 0.1 };
        // Ctrl+Z / Ctrl+Y (or Ctrl+Shift+Z) undo/redo the clip edits.
        if ctrl && z && !shift {
            flags.do_undo = true;
        }
        if ctrl && (y || (z && shift)) {
            flags.do_redo = true;
        }
        // Copy / cut / paste selected transform keys (from egui clipboard events).
        if copy_ev || cut_ev {
            flags.copy_keys = true;
            if cut_ev {
                flags.cut_keys = true;
            }
        }
        if paste_ev {
            flags.paste_keys = true;
        }
        // Ctrl+A select every transform key; Ctrl+D duplicate the selection at
        // the playhead (same path as paste). , / . (or [ / ]) jump the playhead
        // to the previous / next keyframe across all lanes.
        if ctrl && a {
            // Every key on a shown row: a filtered sheet selects what it shows.
            st.sel_keys.clear();
            for (ci, ch) in doc.channels.iter().enumerate().filter(|(_, ch)| row_shown(&ch.node)) {
                for t in union_times(ch) {
                    st.sel_keys.push((ci, t));
                }
            }
            st.sel_prop = None;
        }
        if ctrl && dup {
            flags.dup_keys = true;
        }
        if prevk || nextk {
            let mut all: Vec<f32> = Vec::new();
            for ch in &doc.channels {
                all.extend(union_times(ch));
            }
            all.sort_by(|x, y| x.total_cmp(y));
            let cur = st.playhead;
            if nextk {
                if let Some(&t) = all.iter().find(|&&t| t > cur + 1e-4) {
                    st.playhead = t;
                }
            } else if let Some(&t) = all.iter().rev().find(|&&t| t < cur - 1e-4) {
                st.playhead = t;
            }
            st.preview_playing = false;
        }
        if sp {
            st.preview_playing = !st.preview_playing;
        }
        if home {
            st.playhead = 0.0;
            st.preview_playing = false;
        }
        if end {
            st.playhead = dur;
            st.preview_playing = false;
        }
        if left {
            st.playhead = (st.playhead - step).max(0.0);
            st.preview_playing = false;
        }
        if right {
            st.playhead = (st.playhead + step).min(dur);
            st.preview_playing = false;
        }
        if fit {
            st.fit_pending = true;
        }
        if ui.input(|i| i.key_pressed(egui::Key::Tab)) {
            st.curves.on = true;
        }
        // Delete removes the multi-selected transform keys first, then a
        // selected property key, then a selected event.
        if del && !st.sel_keys.is_empty() {
            // Resolve to (node name, time) so channel-index shifts from
            // emptied-channel cleanup can't mis-target a later deletion.
            let targets: Vec<(String, f32)> = st
                .sel_keys
                .iter()
                .filter_map(|&(ci, t)| doc.channels.get(ci).map(|c| (c.node.clone(), t)))
                .collect();
            for (node, t) in targets {
                if let Some(ci) = doc.channels.iter().position(|c| c.node == node) {
                    delete_channel_key(&mut doc.channels[ci], t);
                    drop_empty_channel(doc, ci);
                }
            }
            st.sel_keys.clear();
            st.clip_dirty = true;
        } else if del {
            if let Some((ci, ti, ki)) = st.sel_prop.take() {
                let removed = doc
                    .channels
                    .get_mut(ci)
                    .and_then(|c| c.properties.get_mut(ti))
                    .is_some_and(|pt| {
                        if ki < pt.times.len() {
                            pt.times.remove(ki);
                            pt.values.remove(ki);
                            if pt.times.is_empty() {
                                // fall through to track/channel cleanup below
                            }
                            true
                        } else {
                            false
                        }
                    });
                if removed {
                    if doc.channels[ci].properties[ti].times.is_empty() {
                        doc.channels[ci].properties.remove(ti);
                    }
                    drop_empty_channel(doc, ci);
                    st.clip_dirty = true;
                }
            } else if let Some(ei) = st.sel_event.take()
                && ei < doc.events.len()
            {
                doc.events.remove(ei);
                st.clip_dirty = true;
            }
        }
    }
}

fn anim_sheet_after(st: &mut AnimUiState, undo_snap: Option<(String, AnimClipDoc)>, dirty_before: bool) {
    if !dirty_before
        && st.clip_dirty
        && let Some((_, d)) = undo_snap
    {
        st.clip_undo.push(d);
        if st.clip_undo.len() > 64 {
            st.clip_undo.remove(0);
        }
        st.clip_redo.clear();
    }
    let dur = st.clip_doc.as_ref().map(|(_, d)| d.duration.max(0.01)).unwrap_or(1.0);
    if st.preview_playing && st.playhead > dur {
        st.playhead %= dur;
    }
}

/// Turn ● Record off and restore the pre-record subtree pose — recording
/// authors the clip, never the scene.
pub fn stop_record_ui(world: &mut floptle_core::World, st: &mut AnimUiState) {
    st.record = false;
    for (e, tr) in st.record_restore.drain(..) {
        if let Some(slot) = world.get_mut::<floptle_core::Transform>(e) {
            *slot = tr;
        }
    }
    // Re-apply the pre-record property values (cell, opacity, colors…) the same way
    // transforms are restored — recording authors the clip, never the scene.
    for (e, comp, field, val) in std::mem::take(&mut st.record_restore_props) {
        floptle_script::apply_component_field(world, e, &comp, &field, val);
    }
    for (e, comp, field, val) in std::mem::take(&mut st.record_restore_prop_strs) {
        floptle_script::apply_component_field_str(world, e, &comp, &field, &val);
    }
    // Last, because it writes the texture AND the grid AND the cell together and
    // must not be partly undone by the two loops above.
    for (e, f) in std::mem::take(&mut st.record_restore_frames) {
        floptle_script::apply_sprite_frame(world, e, &f.texture, f.cols, f.rows, f.cell);
    }
    st.last_scene_local.clear();
    st.last_scene_props.clear();
    st.last_scene_prop_strs.clear();
    st.last_scene_frames.clear();
}

/// Record mode (called from the render loop before the preview applies): any
/// bound descendant whose local transform changed since the last baseline is
/// keyed at the playhead. Returns true when keys were written.
pub fn record_scan(world: &floptle_core::World, st: &mut AnimUiState, target: Entity) -> bool {
    let named = scene_channel_names(world, target);
    let playhead = if st.snap_fps > 0.0 {
        (st.playhead * st.snap_fps).round() / st.snap_fps
    } else {
        st.playhead
    };
    let mut wrote = false;
    for (e, chan_name) in &named {
        // Unnamed children can't be addressed by a name-bound channel — skip
        // (a "" channel means the target node itself).
        if *e != target && chan_name.is_empty() {
            continue;
        }
        // --- transform diff → TRS keys (nodes that carry a Transform) ---
        if let Some(tr) = world.get::<floptle_core::Transform>(*e) {
            let cur = TransformTRS { t: tr.translation.as_vec3(), r: tr.rotation, s: tr.scale };
            if let Some(prev) = st.last_scene_local.get(e)
                && *prev != cur
                && let Some((_, doc)) = st.clip_doc.as_mut()
            {
                write_key(doc, chan_name, playhead, &cur);
                wrote = true;
            }
            st.last_scene_local.insert(*e, cur);
        }
        // --- property diff → auto-key any animatable field that changed since
        // the baseline, creating the lane on first touch. ---
        //
        // Numbers, text and whole sprite frames. Text counts: recording a
        // sprite animation the obvious way — press ● Record, change the
        // material's texture — writes a lane and a key.
        let mir = floptle_script::mirror_components(world, *e);
        let strs = floptle_script::mirror_component_strings(world, *e);

        // Does this channel already own a sprite lane? If so it is the single
        // owner of the texture, the grid and the cell, and the individual
        // Material fields must NOT also be keyed — two lanes writing the same
        // four values would fight, and which one won would depend on lane order.
        let sprite_lane = st.clip_doc.as_ref().is_some_and(|(_, d)| {
            d.channels.iter().any(|c| {
                c.node == *chan_name
                    && c.properties.iter().any(|p| {
                        p.component == floptle_scene::SPRITE_COMPONENT
                            && p.field == floptle_scene::SPRITE_FIELD
                    })
            })
        });


        for (comp, fields) in ANIMATABLE_PROPS.iter() {
            for (field, kind, _) in fields.iter() {
                if sprite_lane && owned_by_sprite(comp, field) {
                    continue;
                }
                match kind {
                    PropKind::Float => {
                        let Some(&v) = mir.get(*comp).and_then(|m| m.get(*field)) else {
                            continue;
                        };
                        let prev = st
                            .last_scene_props
                            .get(e)
                            .and_then(|m| m.get(*comp))
                            .and_then(|m| m.get(*field))
                            .copied();
                        if let Some(pv) = prev
                            && (pv - v).abs() > 1e-4
                            && let Some((_, doc)) = st.clip_doc.as_mut()
                        {
                            write_property_key(doc, chan_name, comp, field, playhead, v);
                            wrote = true;
                        }
                    }
                    PropKind::Text => {
                        let Some(v) = strs.get(*comp).and_then(|m| m.get(*field)) else {
                            continue;
                        };
                        let prev = st
                            .last_scene_prop_strs
                            .get(e)
                            .and_then(|m| m.get(*comp))
                            .and_then(|m| m.get(*field));
                        if let Some(pv) = prev
                            && pv != v
                            && let Some((_, doc)) = st.clip_doc.as_mut()
                        {
                            write_property_key_text(doc, chan_name, comp, field, playhead, v);
                            wrote = true;
                        }
                    }
                    // A sprite lane is only keyed when it exists. Unlike the
                    // others it is not auto-created, because it overlaps the
                    // Material fields above: creating one from a texture change
                    // would silently change what the other lanes mean. Adding it
                    // is a decision (✚ Property ▸ Sprite ▸ frame), and once made
                    // record honours it.
                    PropKind::Frame => {
                        if !sprite_lane {
                            continue;
                        }
                        let Some((texture, cols, rows, cell)) =
                            floptle_script::read_sprite_frame(world, *e)
                        else {
                            continue;
                        };
                        let cur =
                            floptle_scene::SpriteFrameDoc { texture, cols, rows, cell };
                        let changed =
                            st.last_scene_frames.get(e).is_some_and(|prev| *prev != cur);
                        if changed
                            && let Some((_, doc)) = st.clip_doc.as_mut()
                        {
                            write_property_key_frame(doc, chan_name, comp, field, playhead, &cur);
                            wrote = true;
                        }
                    }
                }
            }
        }
        st.last_scene_props.insert(*e, mir);
        st.last_scene_prop_strs.insert(*e, strs);
        if let Some((texture, cols, rows, cell)) = floptle_script::read_sprite_frame(world, *e) {
            st.last_scene_frames
                .insert(*e, floptle_scene::SpriteFrameDoc { texture, cols, rows, cell });
        }
    }
    if wrote {
        st.clip_dirty = true;
    }
    wrote
}

/// Reset the record baseline to the current transforms (what the preview just
/// applied), so the next scan only sees fresh user edits.
pub fn refresh_record_baseline(
    world: &floptle_core::World,
    st: &mut AnimUiState,
    target: Entity,
) {
    for (e, _) in scene_channel_names(world, target) {
        if let Some(tr) = world.get::<floptle_core::Transform>(e) {
            st.last_scene_local.insert(
                e,
                TransformTRS { t: tr.translation.as_vec3(), r: tr.rotation, s: tr.scale },
            );
        }
        // Seed the property baselines too, so the first scan keys only real
        // edits. All three of them — a baseline that covers the numbers and not
        // the paths makes the first texture change after a scrub read as an edit
        // that never happened.
        st.last_scene_props.insert(e, floptle_script::mirror_components(world, e));
        st.last_scene_prop_strs.insert(e, floptle_script::mirror_component_strings(world, e));
        if let Some((texture, cols, rows, cell)) = floptle_script::read_sprite_frame(world, e) {
            st.last_scene_frames
                .insert(e, floptle_scene::SpriteFrameDoc { texture, cols, rows, cell });
        }
    }
}

/// Numeric animatable fields currently on `e` — the mirror intersected with the
/// `ANIMATABLE_PROPS` float fields. Used to snapshot pre-record values for restore.
fn numeric_props_of(world: &floptle_core::World, e: Entity) -> Vec<(&'static str, &'static str, f64)> {
    let mir = floptle_script::mirror_components(world, e);
    let mut out = Vec::new();
    for (comp, fields) in ANIMATABLE_PROPS.iter() {
        let Some(m) = mir.get(*comp) else { continue };
        for (field, kind, _) in fields.iter() {
            if *kind == PropKind::Float
                && let Some(&v) = m.get(*field)
            {
                out.push((*comp, *field, v));
            }
        }
    }
    out
}

/// The same, for path-and-name fields.
///
/// Its own function for one reason: **recording authors the clip, never the
/// scene.** Turning record off puts back every value it captured, and a capture
/// that covered the numbers and not the paths would leave a material wearing
/// whichever texture you happened to stop on — an edit nobody made, to the file
/// on disk, from a mode whose whole promise is that it does not do that.
fn string_props_of(
    world: &floptle_core::World,
    e: Entity,
) -> Vec<(&'static str, &'static str, String)> {
    let mir = floptle_script::mirror_component_strings(world, e);
    let mut out = Vec::new();
    for (comp, fields) in ANIMATABLE_PROPS.iter() {
        let Some(m) = mir.get(*comp) else { continue };
        for (field, kind, _) in fields.iter() {
            if *kind == PropKind::Text
                && let Some(v) = m.get(*field)
            {
                out.push((*comp, *field, v.clone()));
            }
        }
    }
    out
}

/// Squared-ish distance from `p` to segment `ab` (in points).
fn seg_dist2(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let len2 = ab.length_sq().max(1e-6);
    let t = ((p - a).dot(ab) / len2).clamp(0.0, 1.0);
    let proj = a + ab * t;
    (p - proj).length()
}

/// Union of key times across a channel's lanes (deduped, sorted).
fn union_times(ch: &floptle_scene::AnimChannelDoc) -> Vec<f32> {
    let mut v = Vec::new();
    let mut extend = |times: Option<&Vec<f32>>| {
        if let Some(ts) = times {
            for &t in ts {
                if !v.iter().any(|&x: &f32| (x - t).abs() < 1e-4) {
                    v.push(t);
                }
            }
        }
    };
    extend(ch.translation.as_ref().map(|l| &l.times));
    extend(ch.rotation.as_ref().map(|l| &l.times));
    extend(ch.scale.as_ref().map(|l| &l.times));
    v.sort_by(|a, b| a.total_cmp(b));
    v
}

/// Remove channel `ci` if it now has no transform lanes and no property tracks.
fn drop_empty_channel(doc: &mut AnimClipDoc, ci: usize) {
    if let Some(ch) = doc.channels.get(ci)
        && ch.translation.is_none()
        && ch.rotation.is_none()
        && ch.scale.is_none()
        && ch.properties.is_empty()
    {
        doc.channels.remove(ci);
    }
}

/// Move a single property-track key from `old` to `new` (re-sorting; a key already
/// at `new` is merged). The property counterpart to [`retime_channel`].
fn retime_property_key(pt: &mut AnimPropTrackDoc, old: f32, new: f32) {
    if let Some(i) = pt.times.iter().position(|&t| (t - old).abs() < 1e-4) {
        let v = pt.values.remove(i);
        pt.times.remove(i);
        if let Some(j) = pt.times.iter().position(|&t| (t - new).abs() < 1e-4) {
            pt.values[j] = v; // merge onto the existing key
            return;
        }
        let at = pt.times.partition_point(|&t| t < new);
        pt.times.insert(at, new);
        pt.values.insert(at, v);
    }
}

/// Delete the property-track key at `t`, dropping an emptied track and then an
/// emptied channel.
fn delete_property_key(doc: &mut AnimClipDoc, ci: usize, ti: usize, t: f32) {
    {
        let Some(ch) = doc.channels.get_mut(ci) else { return };
        let Some(pt) = ch.properties.get_mut(ti) else { return };
        if let Some(i) = pt.times.iter().position(|&x| (x - t).abs() < 1e-4) {
            pt.times.remove(i);
            pt.values.remove(i);
        }
        if pt.times.is_empty() {
            ch.properties.remove(ti);
        }
    }
    drop_empty_channel(doc, ci);
}

/// Move every lane key at `old` to `new` (keeping lanes sorted). A key already
/// sitting at `new` is replaced (merge), never doubled.
/// One of a node's three transform lanes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Lane {
    Translation,
    Rotation,
    Scale,
}

impl Lane {
    pub(crate) const ALL: [Lane; 3] = [Lane::Translation, Lane::Rotation, Lane::Scale];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Lane::Translation => "position",
            Lane::Rotation => "rotation",
            Lane::Scale => "scale",
        }
    }

    pub(crate) fn color(self) -> Color32 {
        match self {
            Lane::Translation => Color32::from_rgb(235, 130, 110),
            Lane::Rotation => Color32::from_rgb(130, 205, 130),
            Lane::Scale => Color32::from_rgb(120, 165, 240),
        }
    }
}

/// The edits every keyed lane supports, so a position lane and a rotation
/// lane are handled by one piece of code.
pub(crate) trait KeyedLane {
    fn times(&self) -> &[f32];
    fn modes(&self) -> &[AnimKeyModeDoc];
    fn modes_mut(&mut self) -> &mut Vec<AnimKeyModeDoc>;
    fn step(&self) -> bool;
    /// Move the key at `old` to `new`, merging onto a key already there.
    fn retime(&mut self, old: f32, new: f32);
    /// Delete the key at `t`; true when the lane is empty afterwards.
    fn delete(&mut self, t: f32) -> bool;
}

macro_rules! keyed_lane {
    ($ty:ty) => {
        impl KeyedLane for $ty {
            fn times(&self) -> &[f32] {
                &self.times
            }
            fn modes(&self) -> &[AnimKeyModeDoc] {
                &self.modes
            }
            fn modes_mut(&mut self) -> &mut Vec<AnimKeyModeDoc> {
                &mut self.modes
            }
            fn step(&self) -> bool {
                self.step
            }
            fn retime(&mut self, old: f32, new: f32) {
                if let Some(i) = self.times.iter().position(|&t| same_key_time(t, old)) {
                    let v = self.values.remove(i);
                    self.times.remove(i);
                    move_key_mode(&mut self.modes, old, new);
                    if let Some(j) = self.times.iter().position(|&t| same_key_time(t, new)) {
                        self.values[j] = v; // merge onto the existing key
                        return;
                    }
                    let at = self.times.partition_point(|&t| t < new);
                    self.times.insert(at, new);
                    self.values.insert(at, v);
                }
            }
            fn delete(&mut self, t: f32) -> bool {
                if let Some(i) = self.times.iter().position(|&x| same_key_time(x, t)) {
                    self.times.remove(i);
                    self.values.remove(i);
                    set_key_mode(&mut self.modes, t, None);
                }
                self.times.is_empty()
            }
        }
    };
}
keyed_lane!(AnimTrackDoc3);
keyed_lane!(AnimTrackDoc4);

/// A channel's lane, if it has one.
pub(crate) fn lane_of(ch: &floptle_scene::AnimChannelDoc, lane: Lane) -> Option<&dyn KeyedLane> {
    match lane {
        Lane::Translation => ch.translation.as_ref().map(|l| l as &dyn KeyedLane),
        Lane::Rotation => ch.rotation.as_ref().map(|l| l as &dyn KeyedLane),
        Lane::Scale => ch.scale.as_ref().map(|l| l as &dyn KeyedLane),
    }
}

pub(crate) fn lane_of_mut(ch: &mut floptle_scene::AnimChannelDoc, lane: Lane) -> Option<&mut dyn KeyedLane> {
    match lane {
        Lane::Translation => ch.translation.as_mut().map(|l| l as &mut dyn KeyedLane),
        Lane::Rotation => ch.rotation.as_mut().map(|l| l as &mut dyn KeyedLane),
        Lane::Scale => ch.scale.as_mut().map(|l| l as &mut dyn KeyedLane),
    }
}

/// Delete one lane's key at `t`, dropping the lane when it empties.
pub(crate) fn delete_lane_key(ch: &mut floptle_scene::AnimChannelDoc, lane: Lane, t: f32) {
    let empty = lane_of_mut(ch, lane).is_some_and(|l| l.delete(t));
    if empty {
        match lane {
            Lane::Translation => ch.translation = None,
            Lane::Rotation => ch.rotation = None,
            Lane::Scale => ch.scale = None,
        }
    }
}

fn retime_channel(ch: &mut floptle_scene::AnimChannelDoc, old: f32, new: f32) {
    for lane in Lane::ALL {
        if let Some(l) = lane_of_mut(ch, lane) {
            l.retime(old, new);
        }
    }
}

/// The interpolation choices for a key: one row per mode, the current one
/// ticked. "Lane default" clears the key's own mode; `lane_step` says what that
/// default is, so the row can name it.
pub(crate) fn interp_menu(
    ui: &mut egui::Ui,
    current: Option<AnimInterpDoc>,
    lane_step: bool,
    choose: &mut dyn FnMut(Option<AnimInterpDoc>),
) {
    ui.menu_button("↗ Interpolation", |ui| {
        for mode in AnimInterpDoc::ALL {
            let tip = match mode {
                AnimInterpDoc::Linear => "a straight move at one speed",
                AnimInterpDoc::Smooth => "a curve through the neighbouring keys, with no corner at this one",
                AnimInterpDoc::EaseIn => "leaves slowly, arrives at full speed",
                AnimInterpDoc::EaseOut => "leaves at full speed, settles slowly",
                AnimInterpDoc::EaseInOut => "leaves and settles slowly",
                AnimInterpDoc::Hold => "keeps this value, then snaps to the next key",
            };
            if ui.selectable_label(current == Some(mode), mode.label()).on_hover_text(tip).clicked() {
                choose(Some(mode));
                ui.close();
            }
        }
        ui.separator();
        let default_name = if lane_step { "hold" } else { "linear" };
        if ui
            .selectable_label(false, format!("Lane default ({default_name})"))
            .on_hover_text("forget this key's own choice and follow the lane")
            .clicked()
        {
            choose(None);
            ui.close();
        }
    });
}

/// The mode of the dope-sheet key at `t`, when every lane keyed there agrees.
///
/// A dope-sheet key is the union of the channel's three transform lanes at one
/// time, so the key "has" a mode only when every lane that has a key there has
/// that mode; `None` is a mixed key or an unset one, which the menu shows as
/// nothing ticked rather than lying about two of the lanes.
fn channel_key_mode(ch: &floptle_scene::AnimChannelDoc, t: f32) -> Option<AnimInterpDoc> {
    let mut found: Option<Option<AnimInterpDoc>> = None;
    let mut lane = |times: &[f32], modes: &[AnimKeyModeDoc]| {
        if times.iter().any(|&x| same_key_time(x, t)) {
            let m = key_mode_at(modes, t);
            found = match found {
                None => Some(m),
                Some(prev) if prev == m => Some(m),
                Some(_) => Some(None),
            };
        }
    };
    if let Some(l) = &ch.translation {
        lane(&l.times, &l.modes);
    }
    if let Some(l) = &ch.rotation {
        lane(&l.times, &l.modes);
    }
    if let Some(l) = &ch.scale {
        lane(&l.times, &l.modes);
    }
    found.flatten()
}

/// Set the mode of every transform lane keyed at `t` on this channel.
fn set_channel_key_mode(ch: &mut floptle_scene::AnimChannelDoc, t: f32, mode: Option<AnimInterpDoc>) {
    for (times, modes) in [
        ch.translation.as_mut().map(|l| (&l.times, &mut l.modes)),
        ch.rotation.as_mut().map(|l| (&l.times, &mut l.modes)),
        ch.scale.as_mut().map(|l| (&l.times, &mut l.modes)),
    ]
    .into_iter()
    .flatten()
    {
        if times.iter().any(|&x| same_key_time(x, t)) {
            set_key_mode(modes, t, mode);
        }
    }
}

/// Delete every lane key at `t`; drops emptied lanes.
fn delete_channel_key(ch: &mut floptle_scene::AnimChannelDoc, t: f32) {
    for lane in Lane::ALL {
        delete_lane_key(ch, lane, t);
    }
}

/// Materialize a key selection for copy/cut. Invalid channel indices are
/// ignored, which makes a selection safely stale after an undo, retime, or channel
/// cleanup rather than letting a later command target a different key.
///
/// Each entry records only the lanes that genuinely hold a key at that time —
/// see [`CopiedKey`] for why reading the rest as defaults is destructive. A
/// selection entry that turns out to key nothing is dropped rather than pasted
/// as an empty key.
fn copy_transform_keys(doc: &AnimClipDoc, selection: &[(usize, f32)]) -> Vec<CopiedKey> {
    selection
        .iter()
        .filter_map(|&(ci, t)| {
            let ch = doc.channels.get(ci)?;
            let find3 = |l: &Option<AnimTrackDoc3>| {
                l.as_ref().and_then(|l| {
                    l.times.iter().position(|&x| (x - t).abs() < 1e-4).map(|i| l.values[i])
                })
            };
            let find4 = |l: &Option<AnimTrackDoc4>| {
                l.as_ref().and_then(|l| {
                    l.times.iter().position(|&x| (x - t).abs() < 1e-4).map(|i| l.values[i])
                })
            };
            let key = CopiedKey {
                node: ch.node.clone(),
                time: t,
                translation: find3(&ch.translation),
                rotation: find4(&ch.rotation),
                scale: find3(&ch.scale),
                props: Vec::new(),
            };
            (!key.is_empty()).then_some(key)
        })
        .collect()
}

/// Materialize a property-lane key for copy/cut: `(channel, track, key index)`,
/// the shape `sel_prop` holds.
fn copy_property_key(doc: &AnimClipDoc, sel: (usize, usize, usize)) -> Option<CopiedKey> {
    let (ci, ti, ki) = sel;
    let ch = doc.channels.get(ci)?;
    let pt = ch.properties.get(ti)?;
    let t = *pt.times.get(ki)?;
    let v = pt.values.get(ki)?.clone();
    Some(CopiedKey {
        node: ch.node.clone(),
        time: t,
        translation: None,
        rotation: None,
        scale: None,
        props: vec![(pt.component.clone(), pt.field.clone(), pt.step, v)],
    })
}

fn plural_keys(n: usize) -> String {
    if n == 1 { "1 key".into() } else { format!("{n} keys") }
}

/// Drop a clipboard key back into the clip: the earliest one lands on `base`
/// and the rest keep their relative offsets, so a copied run of keys pastes as
/// a run rather than collapsing onto one frame. Returns the pasted transform
/// keys as a fresh `sel_keys`, so what you just pasted is what is selected.
fn paste_keys_at(
    doc: Option<&mut AnimClipDoc>,
    keys: &[CopiedKey],
    base: f32,
) -> Vec<(usize, f32)> {
    let Some(doc) = doc else { return Vec::new() };
    let min_t = keys.iter().map(|k| k.time).fold(f32::INFINITY, f32::min);
    if !min_t.is_finite() {
        return Vec::new();
    }
    for k in keys {
        write_copied_key(doc, k, base + (k.time - min_t));
    }
    keys.iter()
        .filter(|k| k.translation.is_some() || k.rotation.is_some() || k.scale.is_some())
        .filter_map(|k| {
            let nt = base + (k.time - min_t);
            doc.channels.iter().position(|c| c.node == k.node).map(|ci| (ci, nt))
        })
        .collect()
}

/// Remove exactly what a Cut copied — the same lanes, no more. Cutting a
/// rotation-only key must not also take the translation key that happens to
/// share its time.
fn cut_copied_key(ch: &mut floptle_scene::AnimChannelDoc, key: &CopiedKey) {
    let t = key.time;
    fn del_at(times: &mut Vec<f32>, t: f32) -> Option<usize> {
        let i = times.iter().position(|&x| (x - t).abs() < 1e-4)?;
        times.remove(i);
        Some(i)
    }
    if key.translation.is_some()
        && let Some(l) = ch.translation.as_mut()
        && let Some(i) = del_at(&mut l.times, t)
    {
        l.values.remove(i);
    }
    if key.rotation.is_some()
        && let Some(l) = ch.rotation.as_mut()
        && let Some(i) = del_at(&mut l.times, t)
    {
        l.values.remove(i);
    }
    if key.scale.is_some()
        && let Some(l) = ch.scale.as_mut()
        && let Some(i) = del_at(&mut l.times, t)
    {
        l.values.remove(i);
    }
    for (comp, field, _, _) in &key.props {
        if let Some(pt) =
            ch.properties.iter_mut().find(|p| &p.component == comp && &p.field == field)
            && let Some(i) = del_at(&mut pt.times, t)
        {
            pt.values.remove(i);
        }
    }
    if ch.translation.as_ref().is_some_and(|l| l.times.is_empty()) {
        ch.translation = None;
    }
    if ch.rotation.as_ref().is_some_and(|l| l.times.is_empty()) {
        ch.rotation = None;
    }
    if ch.scale.as_ref().is_some_and(|l| l.times.is_empty()) {
        ch.scale = None;
    }
    ch.properties.retain(|p| !p.times.is_empty());
}

/// Paste one clipboard key at `t`, touching only the lanes it actually carries.
/// The counterpart to [`write_key`], which is the recorder's path and quite
/// rightly writes a whole pose.
fn write_copied_key(doc: &mut AnimClipDoc, key: &CopiedKey, t: f32) {
    let ci = match doc.channels.iter().position(|c| c.node == key.node) {
        Some(i) => i,
        None => {
            doc.channels.push(floptle_scene::AnimChannelDoc {
                node: key.node.clone(),
                ..Default::default()
            });
            doc.channels.len() - 1
        }
    };
    let ch = &mut doc.channels[ci];
    if let Some(v) = key.translation {
        put_lane3(&mut ch.translation, t, v);
    }
    if let Some(v) = key.rotation {
        put_lane4(&mut ch.rotation, t, v);
    }
    if let Some(v) = key.scale {
        put_lane3(&mut ch.scale, t, v);
    }
    for (comp, field, step, value) in &key.props {
        let ti = match ch.properties.iter().position(|p| &p.component == comp && &p.field == field)
        {
            Some(i) => i,
            None => {
                ch.properties.push(AnimPropTrackDoc {
                    component: comp.clone(),
                    field: field.clone(),
                    times: Vec::new(),
                    values: Vec::new(),
                    step: *step,
                    modes: Vec::new(),
                    hold_times: Vec::new(),
                });
                ch.properties.len() - 1
            }
        };
        let pt = &mut ch.properties[ti];
        if let Some(i) = pt.times.iter().position(|&x| (x - t).abs() < 1e-4) {
            pt.values[i] = value.clone();
        } else {
            let at = pt.times.partition_point(|&x| x < t);
            pt.times.insert(at, t);
            pt.values.insert(at, value.clone());
        }
    }
    if t > doc.duration {
        doc.duration = t;
    }
}

fn put_lane3(l: &mut Option<AnimTrackDoc3>, t: f32, v: [f32; 3]) {
    let l = l.get_or_insert_with(Default::default);
    if let Some(i) = l.times.iter().position(|&x| (x - t).abs() < 1e-4) {
        l.values[i] = v;
    } else {
        let at = l.times.partition_point(|&x| x < t);
        l.times.insert(at, t);
        l.values.insert(at, v);
    }
}

fn put_lane4(l: &mut Option<AnimTrackDoc4>, t: f32, v: [f32; 4]) {
    let l = l.get_or_insert_with(Default::default);
    if let Some(i) = l.times.iter().position(|&x| (x - t).abs() < 1e-4) {
        l.values[i] = v;
    } else {
        let at = l.times.partition_point(|&x| x < t);
        l.times.insert(at, t);
        l.values.insert(at, v);
    }
}

/// Write (or overwrite) a full TRS key for `chan_name` at time `t`.
pub(crate) fn write_key(doc: &mut AnimClipDoc, chan_name: &str, t: f32, trs: &TransformTRS) {
    let ch = match doc.channels.iter_mut().find(|c| c.node == chan_name) {
        Some(c) => c,
        None => {
            doc.channels.push(floptle_scene::AnimChannelDoc {
                node: chan_name.to_string(),
                ..Default::default()
            });
            doc.channels.last_mut().unwrap()
        }
    };
    put_lane3(&mut ch.translation, t, trs.t.to_array());
    put_lane4(&mut ch.rotation, t, trs.r.to_array());
    put_lane3(&mut ch.scale, t, trs.s.to_array());
    if t > doc.duration {
        doc.duration = t;
    }
}

/// Write (or overwrite) a numeric property key on `(chan_name, comp, field)`,
/// creating the channel and its property track as needed. The recorder's
/// property counterpart to [`write_key`].
fn write_property_key(
    doc: &mut AnimClipDoc,
    chan_name: &str,
    comp: &str,
    field: &str,
    t: f32,
    value: f64,
) {
    write_property_value(doc, chan_name, comp, field, t, AnimPropValueDoc::Float(value as f32));
}

/// The text half — a texture path, a style name, a line of text.
fn write_property_key_text(
    doc: &mut AnimClipDoc,
    chan_name: &str,
    comp: &str,
    field: &str,
    t: f32,
    value: &str,
) {
    write_property_value(
        doc,
        chan_name,
        comp,
        field,
        t,
        AnimPropValueDoc::Text(value.to_string()),
    );
}

/// …and the whole-sprite-frame half.
fn write_property_key_frame(
    doc: &mut AnimClipDoc,
    chan_name: &str,
    comp: &str,
    field: &str,
    t: f32,
    value: &floptle_scene::SpriteFrameDoc,
) {
    write_property_value(
        doc,
        chan_name,
        comp,
        field,
        t,
        AnimPropValueDoc::Frame(value.clone()),
    );
}

/// Put `value` on `(node, component, field)` at `t`, creating the channel and
/// the lane if this is the first key on them.
fn write_property_value(
    doc: &mut AnimClipDoc,
    chan_name: &str,
    comp: &str,
    field: &str,
    t: f32,
    value: AnimPropValueDoc,
) {
    let ci = match doc.channels.iter().position(|c| c.node == chan_name) {
        Some(i) => i,
        None => {
            doc.channels
                .push(floptle_scene::AnimChannelDoc { node: chan_name.to_string(), ..Default::default() });
            doc.channels.len() - 1
        }
    };
    let props = &mut doc.channels[ci].properties;
    let ti = match props.iter().position(|p| p.component == comp && p.field == field) {
        Some(i) => i,
        None => {
            props.push(AnimPropTrackDoc {
                component: comp.to_string(),
                field: field.to_string(),
                times: Vec::new(),
                values: Vec::new(),
                step: steps_by_nature(comp, field),
                modes: Vec::new(),
                hold_times: Vec::new(),
            });
            props.len() - 1
        }
    };
    let pt = &mut props[ti];
    let v = value;
    if let Some(i) = pt.times.iter().position(|&x| (x - t).abs() < 1e-4) {
        pt.values[i] = v;
    } else {
        let at = pt.times.partition_point(|&x| x < t);
        pt.times.insert(at, t);
        pt.values.insert(at, v);
    }
    if t > doc.duration {
        doc.duration = t;
    }
}

/// Add a property track for `(node, component, field)` if one doesn't exist,
/// creating the node's channel as needed. Image/text fields are stepped.
fn add_property_track(doc: &mut AnimClipDoc, node: &str, component: &str, field: &str) {
    let ci = match doc.channels.iter().position(|c| c.node == node) {
        Some(i) => i,
        None => {
            doc.channels
                .push(floptle_scene::AnimChannelDoc { node: node.to_string(), ..Default::default() });
            doc.channels.len() - 1
        }
    };
    let props = &mut doc.channels[ci].properties;
    if props.iter().any(|p| p.component == component && p.field == field) {
        return; // already present — don't duplicate
    }
    props.push(AnimPropTrackDoc {
        component: component.to_string(),
        field: field.to_string(),
        times: Vec::new(),
        values: Vec::new(),
        step: steps_by_nature(component, field),
        modes: Vec::new(),
        hold_times: Vec::new(),
    });
}

/// Does this field hold each key rather than blend between them?
///
/// One function because there are three places that create a lane — ✚ Property,
/// a lane context menu, and record's first touch — and a lane created stepped by
/// one and smooth by another is a clip that plays differently depending on how
/// its first key got there.
///
/// Text and frames can only step. The rest is the fields whose numbers are
/// **indices and flags rather than quantities**: half a spritesheet cell is not
/// a cell, and a material half unlit is a material at 0.5 that reads as neither.
fn steps_by_nature(component: &str, field: &str) -> bool {
    if matches!(prop_kind(component, field), PropKind::Text | PropKind::Frame) {
        return true;
    }
    matches!(
        (component, field),
        ("UiElement", "cell")
            | ("UiElement", "visible")
            | ("Material", "cell")
            | ("Material", "sheetCols")
            | ("Material", "sheetRows")
            | ("Material", "unlit")
            | ("Material", "fog")
            // A mirror is on or off. Easing one would flip the sprite exactly
            // halfway through the ease, at a moment nobody keyed.
            | (floptle_scene::SPRITE_COMPONENT, "flipX")
            | (floptle_scene::SPRITE_COMPONENT, "flipY")
    )
}

/// Key a property at `t` with the node's live value when we have one (numeric
/// fields — what record would write), else fall back to carry-forward
/// ([`key_property_at`]). Returns the key's index so callers can select it.
fn key_property_current(
    pt: &mut AnimPropTrackDoc,
    t: f32,
    kind: PropKind,
    live: Option<f64>,
    live_str: Option<&String>,
    live_frame: Option<&floptle_scene::SpriteFrameDoc>,
) -> usize {
    key_property_at(pt, t, kind);
    let i = pt
        .times
        .iter()
        .position(|&x| (x - t).abs() < 1e-4)
        .unwrap_or(0);
    if let (Some(v), PropKind::Float) = (live, kind) {
        pt.values[i] = AnimPropValueDoc::Float(v as f32);
    }
    if let (Some(f), PropKind::Frame) = (live_frame, kind) {
        pt.values[i] = AnimPropValueDoc::Frame(f.clone());
    }
    // A texture lane keyed at the playhead takes the texture that is ON the node
    // right now, the same as every other lane takes its live value. Carrying the
    // previous key forward instead makes "key here" produce a duplicate of the
    // key before it, which reads as the button not working.
    if let (Some(v), PropKind::Text) = (live_str, kind) {
        pt.values[i] = AnimPropValueDoc::Text(v.clone());
    }
    i
}

/// Insert (or overwrite) a key at time `t` on a property track, seeding a
/// sensible default value for its kind (edit it inline afterwards).
fn key_property_at(pt: &mut AnimPropTrackDoc, t: f32, kind: PropKind) {
    let value = match kind {
        PropKind::Float => {
            // Carry the previous key's value forward so a new key doesn't jump.
            let at = pt.times.partition_point(|&x| x < t);
            pt.values
                .get(at.saturating_sub(1))
                .cloned()
                .unwrap_or(AnimPropValueDoc::Float(0.0))
        }
        PropKind::Text => {
            let at = pt.times.partition_point(|&x| x < t);
            pt.values.get(at.saturating_sub(1)).cloned().unwrap_or(AnimPropValueDoc::Text(String::new()))
        }
        // Carry the previous frame forward, so a new key on a sprite lane shows
        // the picture that was already there rather than an empty texture —
        // which draws nothing and reads as the key having broken the node.
        PropKind::Frame => {
            let at = pt.times.partition_point(|&x| x < t);
            pt.values
                .get(at.saturating_sub(1))
                .cloned()
                .unwrap_or_else(|| AnimPropValueDoc::Frame(floptle_scene::SpriteFrameDoc::default()))
        }
    };
    if let Some(i) = pt.times.iter().position(|&x| (x - t).abs() < 1e-4) {
        pt.values[i] = value;
    } else {
        let at = pt.times.partition_point(|&x| x < t);
        pt.times.insert(at, t);
        pt.values.insert(at, value);
    }
}

/// (entity, channel name) for the target + every descendant — the same names
/// `anim::scene_skeleton` binds, `""` for the target itself.
fn scene_channel_names(world: &floptle_core::World, root: Entity) -> Vec<(Entity, String)> {
    let mut children: HashMap<Entity, Vec<Entity>> = HashMap::new();
    for (e, p) in world.query::<floptle_core::Parent>() {
        children.entry(p.0).or_default().push(e);
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // The root records as channel "" but still claims its real name, matching
    // anim::scene_skeleton's dedup exactly (a child sharing the root's name
    // must land on the same "#2" suffix in both walks).
    if let Some(n) = world.get::<Name>(root) {
        seen.insert(n.0.clone());
    }
    fn walk(
        world: &floptle_core::World,
        children: &HashMap<Entity, Vec<Entity>>,
        e: Entity,
        root: bool,
        out: &mut Vec<(Entity, String)>,
        seen: &mut std::collections::HashSet<String>,
    ) {
        let mut name = if root {
            String::new()
        } else {
            world.get::<Name>(e).map(|n| n.0.clone()).unwrap_or_default()
        };
        if !root && !seen.insert(name.clone()) {
            let mut i = 2;
            while !seen.insert(format!("{name}#{i}")) {
                i += 1;
            }
            name = format!("{name}#{i}");
        }
        out.push((e, name));
        if let Some(kids) = children.get(&e) {
            for &k in kids {
                walk(world, children, k, false, out, seen);
            }
        }
    }
    walk(world, &children, root, true, &mut out, &mut seen);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_clip() -> AnimClipDoc {
        AnimClipDoc {
            name: "t".into(),
            duration: 2.0,
            source_model: String::new(),
            channels: Vec::new(),
            events: Vec::new(),
        }
    }

    /// A node with a Material and a Sprite, and a record baseline seeded from
    /// it — the shape every record test below starts from.
    fn sprite_world() -> (floptle_core::World, Entity) {
        let mut w = floptle_core::World::new();
        let e = w.spawn();
        w.insert(e, floptle_core::Transform::default());
        w.insert(e, floptle_core::Name("Sprite".into()));
        w.insert(
            e,
            Matter::Sprite {
                ppu: 32.0,
                size: 1.0,
                cell: 0,
                flip_x: false,
                flip_y: false,
                pivot: [0.5, 0.5],
            },
        );
        w.insert(
            e,
            floptle_core::Material {
                texture: Some("art/a.png".into()),
                alpha: 1.0,
                ..Default::default()
            },
        );
        (w, e)
    }

    fn recording_state(w: &floptle_core::World, e: Entity) -> AnimUiState {
        let mut st =
            AnimUiState { clip_doc: Some(("clip".into(), empty_clip())), ..Default::default() };
        refresh_record_baseline(w, &mut st, e);
        st
    }

    fn lane<'a>(doc: &'a AnimClipDoc, comp: &str, field: &str) -> Option<&'a AnimPropTrackDoc> {
        doc.channels
            .iter()
            .flat_map(|c| c.properties.iter())
            .find(|p| p.component == comp && p.field == field)
    }

    /// **The reported bug.** ● Record, then change the material's texture, and
    /// the animator wrote nothing at all — no lane, no key, no message. The
    /// record pass diffed `mirror_components`, which is `f64` by construction,
    /// so a path could not be compared and text fields were skipped outright.
    ///
    /// This is the front door of sprite animation. Recording it the obvious way
    /// silently did nothing, which reads as the feature not existing.
    #[test]
    fn recording_a_texture_swap_writes_a_key() {
        let (mut w, e) = sprite_world();
        let mut st = recording_state(&w, e);

        // Nothing has changed yet: a scan must not invent a key.
        assert!(!record_scan(&w, &mut st, e), "a scan with no edit wrote something");

        floptle_script::apply_component_field_str(&mut w, e, "Material", "texture", "art/b.png");
        st.playhead = 0.5;
        assert!(record_scan(&w, &mut st, e), "changing the texture wrote nothing");

        let doc = &st.clip_doc.as_ref().unwrap().1;
        let l = lane(doc, "Material", "texture").expect("no Material.texture lane was created");
        assert_eq!(l.times, vec![0.5]);
        assert_eq!(l.values, vec![AnimPropValueDoc::Text("art/b.png".into())]);
        assert!(l.step, "a texture lane that could interpolate is not a texture lane");
    }

    /// The other half of what was asked for: tweening a material's transparency.
    ///
    /// `opacity` was reachable from `node:setMaterial` and from nowhere the
    /// animation system could see — the numeric mirror carried three
    /// spritesheet fields and nothing else — so fading a material out, which is
    /// the most ordinary thing anybody animates, had no route at all.
    #[test]
    fn recording_a_material_fade_writes_a_key_that_can_blend() {
        let (mut w, e) = sprite_world();
        let mut st = recording_state(&w, e);

        floptle_script::apply_component_field(&mut w, e, "Material", "opacity", 0.25);
        st.playhead = 1.0;
        assert!(record_scan(&w, &mut st, e), "changing the opacity wrote nothing");

        let doc = &st.clip_doc.as_ref().unwrap().1;
        let l = lane(doc, "Material", "opacity").expect("no Material.opacity lane");
        assert_eq!(l.values, vec![AnimPropValueDoc::Float(0.25)]);
        assert!(!l.step, "a fade has to interpolate — a stepped opacity is a blink");
    }

    /// **A sprite's own numbers are keyable too.** The `Sprite ▸ frame` lane
    /// says which picture; these say what the node does with it — squash and
    /// stretch, a flip on a turn, a pivot shifted for a crouch. Every one was
    /// reachable from a script and from no clip, which is the wrong way round in
    /// a 2D game where the clip is the character.
    ///
    /// The flip is asserted stepped on purpose: an eased mirror turns the sprite
    /// round exactly halfway between two keys, at a moment nobody authored.
    #[test]
    fn recording_a_sprite_nodes_own_numbers_writes_keys() {
        let (mut w, e) = sprite_world();
        let mut st = recording_state(&w, e);

        floptle_script::apply_component_field(&mut w, e, "Sprite", "pivotY", 0.0);
        floptle_script::apply_component_field(&mut w, e, "Sprite", "flipX", 1.0);
        st.playhead = 0.25;
        assert!(record_scan(&w, &mut st, e), "moving the pivot wrote nothing");

        let doc = &st.clip_doc.as_ref().unwrap().1;
        let pivot = lane(doc, "Sprite", "pivotY").expect("no Sprite.pivotY lane");
        assert_eq!(pivot.values, vec![AnimPropValueDoc::Float(0.0)]);
        assert!(!pivot.step, "a pivot has to interpolate — it is a position");
        let flip = lane(doc, "Sprite", "flipX").expect("no Sprite.flipX lane");
        assert_eq!(flip.values, vec![AnimPropValueDoc::Float(1.0)]);
        assert!(flip.step, "a mirror eased through its halfway point flips where nobody keyed it");

        // And the key plays back onto the node it came from.
        floptle_script::apply_component_field(&mut w, e, "Sprite", "pivotY", 0.75);
        floptle_script::apply_component_field(&mut w, e, "Sprite", "flipX", 0.0);
        assert!(matches!(
            w.get::<Matter>(e),
            Some(Matter::Sprite { pivot: [_, y], flip_x: false, .. }) if (*y - 0.75).abs() < 1e-6
        ));
    }

    /// **A keyed cell has to move the sprite on playback.**
    ///
    /// The one the ▫ Sprite Inspector's frame grid produces: picking a frame
    /// writes the node's own `cell` and the Material's copy of it, so record
    /// diffs the Material and writes a `Material ▸ cell` lane. Playing that lane
    /// back wrote the Material's cell and stopped — which a Sprite node's draw
    /// does not read, so every key was correct and nothing on screen ever
    /// changed. The whole feature looked broken from the only door people use.
    #[test]
    fn a_recorded_cell_change_plays_back_onto_the_sprite() {
        let (mut w, e) = sprite_world();
        let mut st = recording_state(&w, e);

        // Pick a frame the way the Inspector does: the node, and its Material's
        // copy kept in step.
        floptle_script::set_sprite_cell(&mut w, e, 5);
        st.playhead = 0.25;
        assert!(record_scan(&w, &mut st, e), "changing the cell wrote no key");
        let doc = &st.clip_doc.as_ref().unwrap().1;
        let lane = lane(doc, "Material", "cell").expect("no Material.cell lane");
        assert_eq!(lane.values, vec![AnimPropValueDoc::Float(5.0)]);

        // …and playing it back moves the cell the sprite draws, not just the
        // number the Inspector shows.
        floptle_script::set_sprite_cell(&mut w, e, 0);
        floptle_script::apply_component_field(&mut w, e, "Material", "cell", 5.0);
        assert!(
            matches!(w.get::<Matter>(e), Some(Matter::Sprite { cell: 5, .. })),
            "the keyed cell never reached the node that draws it: {:?}",
            w.get::<Matter>(e).map(|m| matches!(m, Matter::Sprite { .. }))
        );
        // The Material's own copy is left alone: it is unused on a Sprite, and
        // writing it every playback frame would mark the scene edited for
        // having pressed play. The Inspector re-seeds its grid from the node.
        assert_eq!(w.get::<floptle_core::Material>(e).map(|m| m.cell), Some(0));
    }

    /// A surface that is not a sprite still keeps its cell on the material —
    /// the rule is "wherever it is read", not "always the node".
    #[test]
    fn a_mesh_keeps_its_cell_on_the_material() {
        let (mut w, e) = sprite_world();
        w.insert(e, Matter::Empty);
        floptle_script::apply_component_field(&mut w, e, "Material", "cell", 4.0);
        assert_eq!(w.get::<floptle_core::Material>(e).map(|m| m.cell), Some(4));
    }

    /// Recording authors the clip, never the scene.
    ///
    /// The restore snapshot covered numbers only, so recording a texture swap
    /// left the swap in the scene after ● Record off — an edit nobody made, to
    /// the file on disk, from the one mode that promises it does not do that.
    #[test]
    fn turning_record_off_puts_a_swapped_texture_back() {
        let (mut w, e) = sprite_world();
        let mut st = recording_state(&w, e);
        st.record_restore_prop_strs = string_props_of(&w, e)
            .into_iter()
            .map(|(c, f, v)| (e, c.to_string(), f.to_string(), v))
            .collect();
        st.record_restore_props = numeric_props_of(&w, e)
            .into_iter()
            .map(|(c, f, v)| (e, c.to_string(), f.to_string(), v))
            .collect();

        floptle_script::apply_component_field_str(&mut w, e, "Material", "texture", "art/b.png");
        floptle_script::apply_component_field(&mut w, e, "Material", "opacity", 0.1);
        record_scan(&w, &mut st, e);
        stop_record_ui(&mut w, &mut st);

        let m = w.get::<floptle_core::Material>(e).unwrap();
        assert_eq!(m.texture.as_deref(), Some("art/a.png"), "the scene kept the recorded texture");
        assert_eq!(m.alpha, 1.0, "the scene kept the recorded opacity");
        // …and the clip still holds what was recorded.
        let doc = &st.clip_doc.as_ref().unwrap().1;
        assert!(lane(doc, "Material", "texture").is_some());
    }

    /// A Sprite node's `cell` lives on its **Matter**, not on any component the
    /// numeric or string restore lists can reach — so scrubbing a sprite lane
    /// with record on left the node wearing whichever frame you stopped on, and
    /// that is what got saved.
    #[test]
    fn turning_record_off_puts_a_scrubbed_sprite_frame_back() {
        let (mut w, e) = sprite_world();
        let mut st = recording_state(&w, e);
        st.record_restore_frames = floptle_script::read_sprite_frame(&w, e)
            .map(|(texture, cols, rows, cell)| {
                (e, floptle_scene::SpriteFrameDoc { texture, cols, rows, cell })
            })
            .into_iter()
            .collect();

        // What a scrub does: the preview writes the frame straight onto the node.
        floptle_script::apply_sprite_frame(&mut w, e, "art/b.png", 4, 2, 3);
        stop_record_ui(&mut w, &mut st);

        assert_eq!(
            floptle_script::read_sprite_frame(&w, e),
            Some(("art/a.png".to_string(), 1, 1, 0)),
            "the scene kept the frame the preview left on it"
        );
    }

    /// A sprite lane owns the four values it covers.
    ///
    /// Both a `Sprite.frame` lane and the individual `Material.texture` /
    /// `cell` lanes can write the same fields. Two lanes writing them is not a
    /// duplicate but a conflict, and which one wins depends on lane order —
    /// so where the sprite lane exists, record keys it and leaves the parts
    /// alone.
    #[test]
    fn a_sprite_lane_takes_over_the_material_fields_it_covers() {
        let (mut w, e) = sprite_world();
        let mut st = recording_state(&w, e);
        add_property_track(
            &mut st.clip_doc.as_mut().unwrap().1,
            "",
            floptle_scene::SPRITE_COMPONENT,
            floptle_scene::SPRITE_FIELD,
        );

        floptle_script::apply_sprite_frame(&mut w, e, "art/b.png", 4, 2, 3);
        st.playhead = 0.25;
        assert!(record_scan(&w, &mut st, e), "the sprite lane was not keyed");

        let doc = &st.clip_doc.as_ref().unwrap().1;
        let l = lane(doc, floptle_scene::SPRITE_COMPONENT, floptle_scene::SPRITE_FIELD).unwrap();
        assert_eq!(
            l.values,
            vec![AnimPropValueDoc::Frame(floptle_scene::SpriteFrameDoc {
                texture: "art/b.png".into(),
                cols: 4,
                rows: 2,
                cell: 3,
            })]
        );
        for f in ["texture", "cell", "sheetCols", "sheetRows"] {
            assert!(
                lane(doc, "Material", f).is_none(),
                "Material.{f} was keyed too — two lanes now write the same value"
            );
        }
    }

    /// **Every animatable field must be readable and writable.** The guard on
    /// the class of bug rather than on one instance of it.
    ///
    /// A field the timeline offers and the mirror cannot read is a lane record
    /// will never key. One the mirror reads and the setter cannot write is a key
    /// that plays back as nothing. Both fail in silence, which is why the
    /// texture case survived a release: `Material.texture` was in the menu, in
    /// the setter, and in no mirror at all.
    #[test]
    fn every_animatable_field_can_be_both_read_and_written() {
        let (mut w, e) = sprite_world();
        // Everything ANIMATABLE_PROPS names has to be present on some node for
        // this to test anything, so build one wearing the lot.
        w.insert(e, floptle_ui::ElementSpec {
            image: Some(floptle_ui::ImageSpec::default()),
            text: Some(floptle_ui::TextSpec::default()),
            shape: Some(Default::default()),
            ..Default::default()
        });
        // A Camera and a UiSlider too, so the guard's claim to cover the whole
        // list is true rather than a comment. The first version said these were
        // "covered by their own tests"; there were no such tests.
        let cam = w.spawn();
        w.insert(cam, floptle_core::Transform::default());
        w.insert(
            cam,
            Matter::Camera {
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
                draws: floptle_core::CameraDraws::default(),
                post_after: false,
                near: 0.05,
                far: 300_000.0,
            },
        );
        let slider = w.spawn();
        w.insert(slider, floptle_core::Transform::default());
        w.insert(
            slider,
            floptle_ui::ElementSpec {
                slider: Some(floptle_ui::SliderSpec::default()),
                ..Default::default()
            },
        );
        let light = w.spawn();
        w.insert(light, floptle_core::Transform::default());
        w.insert(
            light,
            Matter::PointLight {
                color: [1.0; 3],
                intensity: 1.0,
                range: 5.0,
                shape: floptle_core::LightShape::Point,
                shadows: false,
                spot_angle: 180.0,
                spot_softness: 0.0,
                fog: 1.0,
            },
        );

        let mut unreadable = Vec::new();
        let mut unwritable = Vec::new();
        for (comp, fields) in ANIMATABLE_PROPS.iter() {
            for (field, kind, _) in fields.iter() {
                // `Sprite ▸ frame` is a pseudo-field with its own applier, so it
                // is checked below rather than through the two mirrors. The rest
                // of the Sprite heading is the node's own numbers and goes
                // through them like everything else.
                if *comp == floptle_scene::SPRITE_COMPONENT
                    && *field == floptle_scene::SPRITE_FIELD
                {
                    continue;
                }
                for target in [e, light, cam, slider] {
                    let nums = floptle_script::mirror_components(&w, target);
                    let strs = floptle_script::mirror_component_strings(&w, target);
                    let present_num = nums.get(*comp).is_some_and(|m| m.contains_key(*field));
                    let present_str = strs.get(*comp).is_some_and(|m| m.contains_key(*field));
                    if !present_num && !present_str {
                        continue; // this component is not on this node
                    }
                    match kind {
                        PropKind::Float => {
                            if !present_num {
                                unreadable.push(format!("{comp}.{field}"));
                                continue;
                            }
                            let before = nums[*comp][*field];
                            let probe = if before == 0.0 { 1.0 } else { 0.0 };
                            floptle_script::apply_component_field(
                                &mut w, target, comp, field, probe,
                            );
                            let after = floptle_script::mirror_components(&w, target)[*comp]
                                [*field];
                            if (after - before).abs() < 1e-9 {
                                unwritable.push(format!("{comp}.{field}"));
                            }
                            floptle_script::apply_component_field(
                                &mut w, target, comp, field, before,
                            );
                        }
                        PropKind::Text => {
                            if !present_str {
                                unreadable.push(format!("{comp}.{field}"));
                                continue;
                            }
                            let before = strs[*comp][*field].clone();
                            // `shading` and `refraction` take names, not paths —
                            // probe each with one it accepts, or a refused value
                            // reads as an unwritable field.
                            let probe = if *field == "shading" {
                                if before == "pbr" { "classic" } else { "pbr" }
                            } else if *field == "refraction" {
                                if before == "thin" { "auto" } else { "thin" }
                            } else if before == "probe/x.png" {
                                "probe/y.png"
                            } else {
                                "probe/x.png"
                            };
                            floptle_script::apply_component_field_str(
                                &mut w, target, comp, field, probe,
                            );
                            let after = floptle_script::mirror_component_strings(&w, target)
                                [*comp][*field]
                                .clone();
                            if after == before {
                                unwritable.push(format!("{comp}.{field}"));
                            }
                            floptle_script::apply_component_field_str(
                                &mut w, target, comp, field, &before,
                            );
                        }
                        PropKind::Frame => {}
                    }
                }
            }
        }
        assert!(
            unreadable.is_empty(),
            "record can never notice these change — no mirror reads them: {}",
            unreadable.join(", ")
        );
        assert!(
            unwritable.is_empty(),
            "keys on these play back as nothing — no setter writes them: {}",
            unwritable.join(", ")
        );

        // …and the sprite lane, whose applier is its own and whose reader has to
        // give back exactly what it put in. Without this the one PropKind the
        // guard exists for was the one it skipped.
        floptle_script::apply_sprite_frame(&mut w, e, "probe/x.png", 4, 2, 5);
        assert_eq!(
            floptle_script::read_sprite_frame(&w, e),
            Some(("probe/x.png".to_string(), 4, 2, 5)),
            "a sprite frame does not read back as it was written"
        );
    }

    /// The ✚ Property menu stays readable however many fields a component gains.
    #[test]
    fn no_component_shows_more_than_a_glance_of_fields_at_once() {
        for (comp, fields) in ANIMATABLE_PROPS.iter() {
            let top = fields.iter().filter(|(_, _, g)| g.is_empty()).count();
            assert!(
                top <= 8,
                "{comp} puts {top} fields at its menu's top level — group the rest"
            );
            let mut groups: Vec<&str> = Vec::new();
            for (_, _, g) in fields.iter() {
                if !g.is_empty() && !groups.contains(g) {
                    groups.push(g);
                }
            }
            for g in groups {
                let n = fields.iter().filter(|(_, _, fg)| fg == &g).count();
                assert!(n <= 20, "{comp} ▸ {g} has {n} fields");
            }
        }
    }

    /// Copy fidelity: a written transform key copies back with every lane
    /// intact, and pasting elsewhere reproduces it — the backbone of
    /// copy/cut/paste + duplicate.
    #[test]
    fn transform_key_copy_paste_roundtrip() {
        use floptle_core::math::{Quat, Vec3};
        let mut doc = empty_clip();
        let trs = TransformTRS {
            t: Vec3::new(1.0, -2.0, 3.5),
            r: Quat::from_axis_angle(Vec3::Y, 0.7),
            s: Vec3::new(1.0, 1.0, 1.0),
        };
        write_key(&mut doc, "Hip", 0.5, &trs);
        let copied = copy_transform_keys(&doc, &[(0, 0.5)]);
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].translation, Some(trs.t.to_array()));
        paste_keys_at(Some(&mut doc), &copied, 1.25);
        let l = doc.channels[0].translation.as_ref().unwrap();
        let i = l.times.iter().position(|&x| (x - 1.25).abs() < 1e-4).expect("pasted key exists");
        assert_eq!(l.values[i], trs.t.to_array(), "pasted copy matches");
    }

    /// **The reported bug.** A rotation-only key — a spinning prop, which is
    /// most of what anyone keys — used to copy as a whole pose, reading the
    /// translation and scale lanes it does not have as identity. Pasting it
    /// then wrote all three, moving the object to the world origin at scale 1.
    #[test]
    fn copying_a_rotation_only_key_does_not_invent_a_position() {
        use floptle_core::math::Quat;
        let mut doc = empty_clip();
        let ch = floptle_scene::AnimChannelDoc {
            node: "Fan".into(),
            rotation: Some(floptle_scene::AnimTrackDoc4 {
                times: vec![0.0, 1.0],
                values: vec![
                    Quat::IDENTITY.to_array(),
                    Quat::from_axis_angle(floptle_core::math::Vec3::Y, 1.5).to_array(),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        doc.channels.push(ch);

        let copied = copy_transform_keys(&doc, &[(0, 1.0)]);
        assert_eq!(copied.len(), 1);
        assert!(copied[0].rotation.is_some(), "the lane that IS keyed comes along");
        assert_eq!(copied[0].translation, None, "a lane with no key here stays absent");
        assert_eq!(copied[0].scale, None);

        paste_keys_at(Some(&mut doc), &copied, 1.5);
        assert!(
            doc.channels[0].translation.is_none(),
            "pasting must not conjure a translation track — that is what dropped the object at the origin"
        );
        assert!(doc.channels[0].scale.is_none());
        assert_eq!(doc.channels[0].rotation.as_ref().unwrap().times, vec![0.0, 1.0, 1.5]);
    }

    /// A property-lane key (opacity, light intensity, a UI image swap) is a
    /// keyframe like any other. Ctrl+C over one used to do nothing at all.
    #[test]
    fn a_property_key_copies_and_pastes() {
        let mut doc = empty_clip();
        write_property_key(&mut doc, "Lamp", "PointLight", "intensity", 0.5, 4.0);
        let copied = copy_property_key(&doc, (0, 0, 0)).expect("a property key copies");
        assert_eq!(copied.props.len(), 1);
        paste_keys_at(Some(&mut doc), &[copied], 1.5);
        let pt = &doc.channels[0].properties[0];
        assert_eq!(pt.times, vec![0.5, 1.5]);
        assert_eq!(pt.values[1], AnimPropValueDoc::Float(4.0));
    }

    /// Cut takes exactly what it copied. A rotation-only key sharing its time
    /// with a translation key must not carry the translation key off with it.
    #[test]
    fn cutting_one_lane_leaves_the_others_alone() {
        use floptle_core::math::{Quat, Vec3};
        let mut doc = empty_clip();
        write_key(&mut doc, "Arm", 0.5, &TransformTRS { t: Vec3::X, r: Quat::IDENTITY, s: Vec3::ONE });
        // Copy only the rotation half of that key.
        let key = CopiedKey {
            node: "Arm".into(),
            time: 0.5,
            translation: None,
            rotation: Some(Quat::IDENTITY.to_array()),
            scale: None,
            props: Vec::new(),
        };
        cut_copied_key(&mut doc.channels[0], &key);
        assert!(doc.channels[0].rotation.is_none(), "the cut lane's only key is gone");
        assert_eq!(
            doc.channels[0].translation.as_ref().unwrap().times,
            vec![0.5],
            "the lane that was not cut is untouched"
        );
    }

    /// A run of keys pastes as a run: the earliest lands on the playhead and
    /// the rest keep their spacing, rather than collapsing onto one frame.
    #[test]
    fn a_run_of_keys_keeps_its_spacing() {
        use floptle_core::math::{Quat, Vec3};
        let mut doc = empty_clip();
        for t in [0.25f32, 0.5, 1.0] {
            write_key(&mut doc, "Hip", t, &TransformTRS { t: Vec3::X, r: Quat::IDENTITY, s: Vec3::ONE });
        }
        let copied = copy_transform_keys(&doc, &[(0, 0.25), (0, 0.5), (0, 1.0)]);
        paste_keys_at(Some(&mut doc), &copied, 2.0);
        let times = &doc.channels[0].translation.as_ref().unwrap().times;
        for want in [2.0f32, 2.25, 2.75] {
            assert!(times.iter().any(|&x| (x - want).abs() < 1e-4), "{want} pasted, got {times:?}");
        }
    }

    #[test]
    fn clipboard_selection_never_reuses_a_stale_key() {
        use floptle_core::math::{Quat, Vec3};
        let mut doc = empty_clip();
        write_key(
            &mut doc,
            "Hand",
            0.5,
            &TransformTRS { t: Vec3::X, r: Quat::IDENTITY, s: Vec3::ONE },
        );
        let copied = copy_transform_keys(&doc, &[(0, 0.5)]);
        assert_eq!(copied.len(), 1);
        // A Cut with no current selection has no targets. Its caller must therefore
        // leave the prior clipboard alone and, crucially, delete nothing from doc.
        assert!(copy_transform_keys(&doc, &[]).is_empty());
        assert_eq!(doc.channels[0].translation.as_ref().unwrap().times, vec![0.5]);
    }

    #[test]
    fn clip_undo_redo_swaps_only_the_open_clip() {
        let mut before = empty_clip();
        before.name = "before".into();
        let mut after = before.clone();
        after.name = "after".into();
        let mut st = AnimUiState {
            clip_doc: Some(("animations/test".into(), after)),
            clip_undo: vec![before],
            ..Default::default()
        };
        assert!(clip_undo_redo(&mut st, false));
        assert_eq!(st.clip_doc.as_ref().unwrap().1.name, "before");
        assert!(clip_undo_redo(&mut st, true));
        assert_eq!(st.clip_doc.as_ref().unwrap().1.name, "after");
    }

    /// The recorder's property key write, the timeline's drag-retime, and the
    /// delete path all round-trip on one lane — including dropping the emptied
    /// track and its now-empty channel.
    #[test]
    fn property_key_write_retime_delete_roundtrip() {
        let mut doc = empty_clip();
        // Two cell keys auto-create the channel + a stepped track (no blending frames).
        write_property_key(&mut doc, "Hand", "UiElement", "cell", 0.5, 3.0);
        write_property_key(&mut doc, "Hand", "UiElement", "cell", 1.0, 5.0);
        assert_eq!(doc.channels.len(), 1);
        assert_eq!(doc.channels[0].node, "Hand");
        assert_eq!(doc.channels[0].properties.len(), 1);
        assert!(doc.channels[0].properties[0].step, "a spritesheet cell lane must step");
        assert_eq!(doc.channels[0].properties[0].times, vec![0.5, 1.0]);

        // Re-keying an existing time overwrites in place, never doubles it.
        write_property_key(&mut doc, "Hand", "UiElement", "cell", 0.5, 9.0);
        assert_eq!(doc.channels[0].properties[0].times, vec![0.5, 1.0]);
        assert_eq!(doc.channels[0].properties[0].values[0], AnimPropValueDoc::Float(9.0));

        // Dragging the second key before the first re-sorts the lane.
        retime_property_key(&mut doc.channels[0].properties[0], 1.0, 0.25);
        assert_eq!(doc.channels[0].properties[0].times, vec![0.25, 0.5]);
        assert_eq!(doc.channels[0].properties[0].values[0], AnimPropValueDoc::Float(5.0));

        // Deleting both keys drops the emptied track and the now-empty channel.
        delete_property_key(&mut doc, 0, 0, 0.25);
        assert_eq!(doc.channels[0].properties[0].times, vec![0.5]);
        delete_property_key(&mut doc, 0, 0, 0.5);
        assert!(doc.channels.is_empty(), "an empty channel is removed");
    }

    /// A channel that still carries a transform lane is not dropped when its last
    /// property track goes away.
    #[test]
    fn drop_empty_channel_spares_transform_lanes() {
        let mut doc = empty_clip();
        write_property_key(&mut doc, "N", "PointLight", "intensity", 0.0, 1.0);
        doc.channels[0].translation = Some(floptle_scene::AnimTrackDoc3::default());
        doc.channels[0].properties.clear();
        drop_empty_channel(&mut doc, 0);
        assert_eq!(doc.channels.len(), 1, "a channel with a transform lane survives");
    }
}
