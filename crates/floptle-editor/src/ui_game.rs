//! Game-UI editor integration (docs/ui-make.md, phase 1).
//!
//! - `gather_game_ui`: walk the scene for `UiLayer` nodes, build each layer's
//!   element tree, solve layout (CPU — cheap, readable), emit draw lists, and
//!   pre-register any image textures. Runs before the GPU borrows.
//! - `ui_inspector`: the Inspector section for UI layers/elements — plain
//!   properties, no imposed look (shape/image/text toggles map to the spec's
//!   Options).
//! - `add_ui_node`: the Add ⏵ UI menu's spawn (Empty node + UI components —
//!   the modular-components model, no new Matter variants).

use std::collections::HashMap;

use floptle_core::math::{Vec3, Vec4};
use floptle_core::{Entity, Matter, Parent, Transform};
use floptle_render::{Projection, RenderCamera};
use floptle_scene::MatterDoc;
use floptle_ui::{
    Align, Anchor, Dir, ElementSpec, ImageSpec, Justify, MaskSpec, Place, ShapeSpec, Size,
    SliderPart, SliderSpec, StackCfg, TextSpec, UiLayer,
};

use crate::Editor;

/// Is this element something a pointer drives — a button, an interactive
/// slider, a text field, a draggable?
///
/// Asked of the elements layout actually placed, which is the whole point: an
/// `ElementSpec` query over the world counts a button inside a hidden panel,
/// because `visible` doesn't cascade through the ECS the way it cascades
/// through the solver. A tooltip is not on this list — hovering is
/// an interaction, but a HUD readout with a tooltip is not a menu, and it must
/// not take back a cursor the game is aiming with.
/// Does this element cover what is behind it, for `ui.wantsPointer()`? Anything
/// the pointer can use, and anything that draws a surface: a fill or gradient,
/// a border, a frame, a surface material, a picture, a scroll view. Text and
/// empty layout boxes do not: a label over the world is not a panel.
pub(crate) fn spec_blocks_pointer(spec: &ElementSpec) -> bool {
    let shape = spec.shape.as_ref().is_some_and(|s| {
        s.fill[3] > 0.0
            || s.gradient.is_some()
            || (s.border.0.iter().any(|&b| b > 0.0) && s.border_color[3] > 0.0)
            || s.frame.is_some()
            || s.surface.is_some()
    });
    spec.opacity > 0.0
        && (spec_wants_pointer(spec) || shape || spec.image.is_some() || spec.scroll.is_some() || !spec.tooltip.is_empty())
}

pub(crate) fn spec_wants_pointer(spec: &ElementSpec) -> bool {
    !spec.disabled
        && (spec.button
            || spec.slider.is_some_and(|s| s.interact)
            || spec.field.is_some()
            || spec.draggable)
}

/// One world canvas as [`Editor::gather_ui_world`] returns it: its draw list,
/// its solved rects, and the plane it lives on (origin + the two axes).
pub(crate) type WorldCanvas = (
    floptle_ui::DrawList,
    Vec<floptle_ui::Placed>,
    [f64; 3],
    [f32; 3],
    [f32; 3],
    [f32; 2],
);

/// Draw world-space UI canvases into `color`/`depth` through `view_proj`.
///
/// A free function taking its pieces, not a method, because the two callers
/// hold the GPU stack differently — and it has to be one function: while the
/// main surface pass was the only place that drew these, a diegetic panel was
/// invisible in the docked Game tab and still perfectly clickable there.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_ui_world(
    gpu: &floptle_render::Gpu,
    raster: &floptle_render::Raster,
    uir: &mut floptle_render::Ui,
    textures: &HashMap<String, floptle_render::TexId>,
    flsl: (&crate::shaders::UiFlslCache, &crate::shaders::UiFlslBinds),
    color: &wgpu::TextureView,
    depth: &wgpu::TextureView,
    cam_world: floptle_core::math::DVec3,
    view_proj: floptle_core::math::Mat4,
    canvases: &[WorldCanvas],
) {
    let (uic, uib) = flsl;
    for (dl, _, origin, right, down, _) in canvases {
        // Adr-0015: the world is drawn relative to the camera.
        let rel = Vec3::new(
            (origin[0] - cam_world.x) as f32,
            (origin[1] - cam_world.y) as f32,
            (origin[2] - cam_world.z) as f32,
        );
        let (mut instances, mut batches) = (Vec::new(), Vec::new());
        uir.pack(
            gpu,
            dl,
            [0.0, 0.0],
            1.0,
            &mut |p| textures.get(p).copied(),
            &|id| raster.texture_size(id),
            &mut |p, owner| {
                let shader = uic.get(p).and_then(|e| e.compiled.as_ref()).map(|(_, id)| *id)?;
                Some((shader, uib.get(&owner)?.binding))
            },
            &mut instances,
            &mut batches,
        );
        // World panels don't use the screen backdrop; ensure no stale capture
        // leaks in.
        uir.clear_backdrop();
        uir.draw_world(
            gpu,
            color,
            depth,
            view_proj.to_cols_array_2d(),
            floptle_render::UiPlane {
                origin: [rel.x, rel.y, rel.z],
                right: *right,
                down: *down,
            },
            &instances,
            &batches,
            raster,
        );
    }
}

/// The camera the game is being viewed through while playing: the scene's
/// active `Camera` node, or the editor fly-cam if none is marked active. Used
/// to cast the pointer ray for world-space UI interaction.
fn play_camera(world: &floptle_core::World, fallback: RenderCamera) -> RenderCamera {
    let active = world
        .query::<Matter>()
        .find_map(|(e, m)| matches!(m, Matter::Camera { active: true, .. }).then_some(e));
    match active {
        Some(e) => {
            let fov_y = match world.get::<Matter>(e) {
                Some(Matter::Camera { fov_y, .. }) => *fov_y,
                _ => 60f32.to_radians(),
            };
            let wt = floptle_core::world_transform(world, e);
            RenderCamera::new(
                wt.translation,
                wt.rotation,
                Projection::Perspective { fov_y, near: 0.05, far: 4000.0 },
            )
        }
        None => fallback,
    }
}



/// What Add ⏵ UI creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddUi {
    Layer,
    Panel,
    Text,
    Image,
    Slider,
    Button,
    Scroll,
    Field,
    Tooltip,
}

/// Resolve each scrollbar's `target` name to the scroll view it drives, within
/// this layer. Same name-scoping rule as masks: first match in scene order.
fn layer_scrollbars(
    world: &floptle_core::World,
    ents: &HashMap<u32, Entity>,
    roots: &[floptle_ui::Node],
) -> Vec<(u32, u32)> {
    fn walk(n: &floptle_ui::Node, out: &mut Vec<u32>) {
        out.push(n.id);
        for c in &n.children {
            walk(c, out);
        }
    }
    let mut ids = Vec::new();
    for r in roots {
        walk(r, &mut ids);
    }
    let mut by_name: HashMap<&str, u32> = HashMap::new();
    for id in &ids {
        if let Some(e) = ents.get(id)
            && let Some(n) = world.get::<floptle_core::Name>(*e)
        {
            by_name.entry(n.0.as_str()).or_insert(*id);
        }
    }
    let mut out = Vec::new();
    for id in &ids {
        let Some(e) = ents.get(id) else { continue };
        let Some(spec) = world.get::<ElementSpec>(*e) else { continue };
        if let Some(sb) = &spec.scrollbar
            && let Some(&target) = by_name.get(sb.target.as_str())
        {
            out.push((*id, target));
        }
    }
    out
}

/// Slide an element by `d` design units, whatever its placement mode.
///
/// One function so every mover agrees: the Scene overlay drag, the ◫ UI tab's
/// canvas drag and nudge keys, and align/distribute. `Free` moves its position,
/// `Pin` its offset, `Stretch` its leading margins — in every case the element
/// ends up exactly `d` further along, and the placement mode the designer chose
/// survives the gesture.
pub(crate) fn nudge_place(place: &mut floptle_ui::Place, d: [f32; 2]) {
    match place {
        floptle_ui::Place::Free { pos } => {
            pos[0] += d[0];
            pos[1] += d[1];
        }
        floptle_ui::Place::Pin { offset, .. } => {
            offset[0] += d[0];
            offset[1] += d[1];
        }
        // Slide the whole anchored box by nudging the leading margins.
        floptle_ui::Place::Stretch { margin, .. } => {
            margin[0] += d[0];
            margin[1] += d[1];
        }
    }
}

/// Put an element at a position in design units, whatever its placement mode.
///
/// The absolute twin of [`nudge_place`], for the one caller that knows where a
/// thing should be rather than how far to move it: the tooltip follower.
pub(crate) fn set_place(place: &mut floptle_ui::Place, at: [f32; 2]) {
    match place {
        floptle_ui::Place::Free { pos } => *pos = at,
        floptle_ui::Place::Pin { offset, .. } => *offset = at,
        floptle_ui::Place::Stretch { margin, .. } => {
            margin[0] = at[0];
            margin[1] = at[1];
        }
    }
}

/// A radius/border row: one drag value while all four entries agree, four when
/// they don't (or when you click ⋯ to split them).
///
/// The point is that the common case stays a single number — per-corner radii
/// exist for headers and tabs, not to make every panel a four-field chore. The
/// row auto-collapses again as soon as the four values match, so nothing is
/// left in a fiddly state by accident.
#[cfg(feature = "editor-ui")]
fn quad_row(
    ui: &mut egui::Ui,
    label: &str,
    v: &mut [f32; 4],
    parts: [&str; 4],
    max: f32,
    salt: &str,
) -> bool {
    let uniform = v[1] == v[0] && v[2] == v[0] && v[3] == v[0];
    let id = egui::Id::new((salt, label));
    // Sticky only while it is needed: a split row that becomes uniform again
    // stays split until you leave it, so typing four equal numbers doesn't
    // yank the fields out from under the cursor mid-edit.
    let mut split = ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false)) || !uniform;
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(label);
        if split {
            for (i, part) in parts.iter().enumerate() {
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut v[i])
                            .speed(0.5)
                            .range(0.0..=max)
                            .prefix(format!("{part} ")),
                    )
                    .changed();
            }
            if ui.small_button("=").on_hover_text("link all four again").clicked() {
                *v = [v[0]; 4];
                split = false;
                changed = true;
            }
        } else {
            let mut all = v[0];
            if ui
                .add(egui::DragValue::new(&mut all).speed(0.5).range(0.0..=max))
                .changed()
            {
                *v = [all; 4];
                changed = true;
            }
            if ui
                .small_button("⋯")
                .on_hover_text(format!("set {} separately", parts.join("/")))
                .clicked()
            {
                split = true;
            }
        }
    });
    ui.data_mut(|d| d.insert_temp(id, split));
    changed
}

/// Resolve a layer's mask pairs `(mask id, target id)` in scene order: every
/// element with a MaskSpec claims its targets by name within this layer (first
/// name match in scene order). Order in = order out, so "earliest mask wins"
/// in [`floptle_ui::draw_list`] means earliest in the scene.
fn layer_masks(
    world: &floptle_core::World,
    ents: &HashMap<u32, Entity>,
    roots: &[floptle_ui::Node],
) -> Vec<(u32, u32)> {
    fn walk(n: &floptle_ui::Node, out: &mut Vec<u32>) {
        out.push(n.id);
        for c in &n.children {
            walk(c, out);
        }
    }
    let mut ids = Vec::new();
    for r in roots {
        walk(r, &mut ids);
    }
    let mut by_name: HashMap<&str, u32> = HashMap::new();
    for id in &ids {
        if let Some(e) = ents.get(id)
            && let Some(n) = world.get::<floptle_core::Name>(*e)
        {
            by_name.entry(n.0.as_str()).or_insert(*id);
        }
    }
    let mut out = Vec::new();
    for id in &ids {
        let Some(e) = ents.get(id) else { continue };
        let Some(spec) = world.get::<ElementSpec>(*e) else { continue };
        if let Some(mask) = &spec.mask {
            for t in &mask.targets {
                if let Some(&tid) = by_name.get(t.as_str()) {
                    out.push((*id, tid));
                }
            }
        }
    }
    out
}


/// A BMFont `.fnt` and the sheet images it names, read from beside it.
fn load_bitmap_font(file: &std::path::Path) -> Option<floptle_render::bitmap_font::BitmapFont> {
    let text = floptle_vfs::read_to_string(file).ok()?;
    let desc = floptle_render::bitmap_font::parse_bmfont(&text).ok()?;
    let dir = file.parent().unwrap_or(std::path::Path::new("."));
    let sheets = desc
        .pages
        .iter()
        .map(|p| floptle_assets::load_texture(&dir.join(p)).map(|t| (t.pixels, t.width, t.height)))
        .collect();
    Some(floptle_render::bitmap_font::BitmapFont::new(desc, sheets))
}

/// How far a press inside a scroll view travels, in the view's design units,
/// before it is a pan rather than a press. About a fingertip's wobble.
const SCROLL_SLOP: f32 = 12.0;

/// A press on an element inside a pannable scroll view, waiting to find out
/// whether it is a press or the start of a pan.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScrollArm {
    view: u32,
    /// The pointer when the press began, in the view's design units.
    start: [f32; 2],
    /// How far the view can scroll on each axis.
    max: [f32; 2],
}
/// Every font the style sheet and the tokens name, as asset paths, with what
/// named it (`style "title"`, `token "ui"`), each once.
pub(crate) fn style_fonts(sheet: &floptle_ui::StyleSheet, tokens: &floptle_ui::Tokens) -> Vec<(String, String)> {
    use floptle_ui::style::UiState;
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |font: String, who: String| {
        if !font.is_empty() && !out.iter().any(|(f, _)| *f == font) {
            out.push((font, who));
        }
    };
    for (name, style) in &sheet.styles {
        for state in [UiState::Base, UiState::Hover, UiState::Pressed, UiState::Disabled, UiState::Focus, UiState::Selected] {
            if let Some(f) = style.block(state).and_then(|b| b.font.as_deref()) {
                add(tokens.font(f), format!("style \"{name}\""));
            }
        }
    }
    for (name, path) in &tokens.fonts {
        add(path.clone(), format!("token \"{name}\""));
    }
    out
}

impl Editor {
    /// Register a project font with the UI renderer (reads the file once; the
    /// renderer remembers parse failures and falls back to the embedded font).
    pub(crate) fn ensure_ui_font(&mut self, path: &str) {
        if path.is_empty() {
            return;
        }
        let file = self.resolve_asset_path(path);
        let Some(uir) = self.ui_render.as_mut() else { return };
        if uir.has_font(path) {
            return;
        }
        if path.to_ascii_lowercase().ends_with(".fnt") {
            let font = load_bitmap_font(&file);
            if font.is_none() {
                self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!("font {path} could not be read as a BMFont — text using it falls back to the built-in font"),
                    None,
                );
            }
            if let Some(uir) = self.ui_render.as_mut() {
                uir.ensure_bitmap_font(path, font);
            }
            return;
        }
        let bytes = floptle_vfs::read(&file).unwrap_or_default();
        // A WOFF2 that will not unpack says why rather than falling back to
        // the built-in font in silence: the one kind it cannot be is a font
        // collection.
        if floptle_render::woff2::is_woff2(&bytes) && floptle_render::woff2::unwrap_woff2(&bytes).is_none() {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "font {path} is a WOFF2 that could not be read: it is damaged, or a font \
                     collection (convert one face to .ttf or .woff2). Text using it falls back \
                     to the built-in font"
                ),
                None,
            );
        }
        let Some(uir) = self.ui_render.as_mut() else { return };
        uir.ensure_font(path, &bytes);
    }

    /// Pre-register every font any UI text references (before the immutable
    /// renderer borrow the measure callback needs).
    pub(crate) fn ensure_ui_fonts(&mut self) {
        // What the renderer noticed while drawing last frame, a character a
        // font has no glyph for, goes to the Console, where a box on screen
        // would otherwise be the only sign of it.
        let notes = self.ui_render.as_mut().map(|u| u.take_notes()).unwrap_or_default();
        for n in notes {
            self.console.push(floptle_script::LogLevel::Warn, n, None);
        }
        // The project's own font first — it is what an empty
        // font name resolves to, so it has to be registered before anything
        // measures with one, which is most things.
        let project_font = self.project.ui_font.clone();
        self.ensure_ui_font(&project_font);
        if let Some(uir) = self.ui_render.as_mut() {
            uir.set_default_font(&project_font);
        }
        let fonts: Vec<String> = self
            .world
            .query::<ElementSpec>()
            .filter_map(|(_, s)| s.text.as_ref())
            .map(|t| t.font.clone())
            .filter(|f| !f.is_empty())
            .chain(self.script_texts.iter().map(|t| t.font.clone()).filter(|f| !f.is_empty()))
            .collect();
        for f in fonts {
            self.ensure_ui_font(&f);
        }
        // …and every font a style or a token names. Styles are applied to
        // copies of the elements while the layer draws, after this, so a font
        // named only in a style was never registered and its text drew in the
        // project font.
        for (font, who) in style_fonts(&self.ui_styles, &self.ui_tokens) {
            if !floptle_vfs::exists(self.resolve_asset_path(&font)) {
                if self.ui_font_missing.insert(font.clone()) {
                    self.console.push(
                        floptle_script::LogLevel::Warn,
                        format!("font {font}, named by {who}, is not in the project — its text draws in the project font"),
                        None,
                    );
                }
                continue;
            }
            self.ensure_ui_font(&font);
        }
    }

    /// Re-read the project's UI tokens and style sheets.
    ///
    /// Every `*.tokens.ron` and `*.uistyle.ron` anywhere under the project
    /// merges into one sheet — the same "many files, one namespace" rule
    /// materials and prefabs already follow. Load order is sorted by path so
    /// the winner of a name clash is stable between runs; clashes are recorded
    /// rather than silently resolved.
    ///
    /// A project with no style files gets empty ones and nothing changes. The
    /// engine ships neither.
    pub(crate) fn reload_ui_styles(&mut self) {
        let files = Self::scan_ui_style_files(&self.project_root);
        self.load_ui_styles(files);
    }

    /// [`Self::reload_ui_styles`] from a scan already made.
    fn load_ui_styles(&mut self, files: Vec<(std::path::PathBuf, Option<floptle_core::time::SystemTime>)>) {
        let mut tokens = floptle_ui::Tokens::default();
        let mut sheet = floptle_ui::StyleSheet::default();
        let mut clashes = Vec::new();
        let (mut tokens_failed, mut styles_failed) = (false, false);
        for (path, _) in &files {
            let Ok(text) = floptle_vfs::read_to_string(path) else { continue };
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if name.ends_with(".tokens.ron") {
                match floptle_ui::Tokens::parse(&text) {
                    Ok(t) => tokens.merge(t),
                    Err(e) => {
                        tokens_failed = true;
                        self.console.push(
                            floptle_script::LogLevel::Error,
                            format!("ui tokens {name}: {e}"),
                            None,
                        );
                    }
                }
            } else {
                match floptle_ui::StyleSheet::parse(&text) {
                    Ok(s) => clashes.extend(sheet.merge(s)),
                    Err(e) => {
                        styles_failed = true;
                        self.console.push(
                            floptle_script::LogLevel::Error,
                            format!("ui styles {name}: {e}"),
                            None,
                        );
                    }
                }
            }
        }
        for name in &clashes {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!("ui style \"{name}\" is defined in more than one sheet — the last one wins"),
                None,
            );
        }
        // A one-key typo must not cost the whole look: one file failing to
        // parse dropping every style in the project — thirty styles inert
        // because of one line — reads as "the restyle did nothing" rather than
        // as a parse error. Keep the last sheet that did load, and say so, the
        // way the input map does.
        if styles_failed && !self.ui_styles.styles.is_empty() {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "keeping the last style sheet that loaded ({} styles) — the game is NOT \
                     wearing the file above",
                    self.ui_styles.styles.len()
                ),
                None,
            );
            sheet = std::mem::take(&mut self.ui_styles);
        }
        if tokens_failed && !self.ui_tokens.colors.is_empty() {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "keeping the last tokens that loaded ({} colours) — the game is NOT wearing \
                     the file above",
                    self.ui_tokens.colors.len()
                ),
                None,
            );
            tokens = std::mem::take(&mut self.ui_tokens);
        }
        self.ui_tokens = tokens;
        self.ui_styles = sheet;
        self.ui_style_clashes = clashes;
        self.ui_style_files = files;
        // Transitions are keyed to the old resolved values; a token edit that
        // changes what "accent" means must not leave elements easing from a
        // colour that no longer exists.
        self.ui_style_rt.clear();
    }

    /// Every `*.tokens.ron` / `*.uistyle.ron` under the project, sorted, with
    /// its mtime — the load list and the hot-reload signature.
    pub(crate) fn scan_ui_style_files(
        root: &std::path::Path,
    ) -> Vec<(std::path::PathBuf, Option<floptle_core::time::SystemTime>)> {
        fn walk(
            dir: &std::path::Path,
            out: &mut Vec<(std::path::PathBuf, Option<floptle_core::time::SystemTime>)>,
            depth: u32,
        ) {
            if depth > 8 {
                return;
            }
            let Ok(rd) = floptle_vfs::read_dir(dir) else { return };
            for entry in rd {
                let p = entry.path();
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                if entry.is_dir() {
                    // Skip the engine's own runtime dirs and anything hidden —
                    // `target/` alone would make this walk cost real time.
                    if name.starts_with('.') || name == "target" || name == "builds" {
                        continue;
                    }
                    walk(&p, out, depth + 1);
                } else if name.ends_with(".tokens.ron") || name.ends_with(".uistyle.ron") {
                    let m = floptle_vfs::modified(&p);
                    out.push((p, m));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, &mut out, 0);
        // Sorted so a name clash always resolves the same way between runs.
        out.sort();
        out
    }

    /// Hot reload: re-scan on a timer and reload when anything changed.
    ///
    /// The house mtime pattern (textures, prefabs, `.flsl`). Rate-limited
    /// because this walks directories rather than watching them — and the
    /// payoff is the loop the whole style system exists for: edit a token,
    /// watch every screen in the project repaint.
    ///
    /// **The walk is off the frame** once the first scan is done. It visits
    /// every folder of the project, and a game's project is a thousand of
    /// them: about 8 ms on Linux with the folders cached, several times that
    /// on Windows, where a build ships the project folder as it is. On the
    /// frame, every half second, that was a missed refresh twice a second for
    /// the whole session (a build's "smooth, then a stutter, over and over").
    /// The first scan stays on the frame, so the first frame is styled; after
    /// it a [`StyleWatch`] walks on a thread of its own and the frame only
    /// compares what it found. A browser walks its bundle, which is memory,
    /// on the frame as before.
    pub(crate) fn poll_ui_styles(&mut self, now: f32) {
        // `Editor` derives Default, so both of these start at 0.0 — the first
        // frame must therefore be treated as "never scanned" rather than
        // "scanned just now", or the project's styles wouldn't load until half
        // a second in and the first frame would flash unstyled.
        if self.ui_style_poll > 0.0 && now - self.ui_style_poll < 0.5 {
            return;
        }
        self.ui_style_poll = now.max(f32::EPSILON);
        let watching = self.ui_style_watch.as_ref().is_some_and(|w| w.root == self.project_root);
        let found = if watching {
            match self.ui_style_watch.as_ref().and_then(StyleWatch::take) {
                Some(found) => found,
                None => return,
            }
        } else {
            let found = Self::scan_ui_style_files(&self.project_root);
            let every = if self.player_mode { StyleWatch::EVERY_IN_A_BUILD } else { StyleWatch::EVERY };
            self.ui_style_watch = StyleWatch::start(&self.project_root, every);
            found
        };
        // Signature covers adds, deletes, renames and edits in one comparison.
        if found != self.ui_style_files {
            self.load_ui_styles(found);
        }
    }

    /// Resolve styles + advance transitions over a freshly-built layer tree.
    ///
    /// Runs on the Node copies, never the ECS — which is precisely why a
    /// play-time hover can't end up in a saved scene, and why this needs no
    /// cooperation from the play-snapshot machinery.
    ///
    /// every pass that builds a tree must call this before laying it out. A
    /// style can set `pad`, `gap` and `text_size`, so an unstyled solve puts
    /// the rects somewhere other than where they are drawn — which as a hit
    /// test reads exactly like the mouse being offset from the cursor. The
    /// frame's `dt` is safe to hand to all of them (see `Editor::ui_style_dt`).
    /// Advance UI style transitions by one fixed step, for a host with no
    /// window clock (`floptle run`, `shot --after`). Left at zero, every
    /// transition would hold its first value for the whole run.
    pub(crate) fn tick_headless_ui_clock(&mut self, dt: f32) {
        self.ui_style_dt = dt.min(0.25);
        self.ui_style_rt.begin_frame();
    }

    fn style_layer(&mut self, roots: &mut [floptle_ui::Node]) {
        // The player's text scale, applied before the solver measures anything —
        // which is what makes it reflow instead of clip. It runs
        // whether or not the project has styles, because a game with no style
        // sheet still has text somebody may need bigger.
        floptle_ui::scale_text(roots, self.access.text_scale);
        if self.ui_styles.styles.is_empty() {
            return;
        }
        let input = floptle_ui::StateInput {
            hovered: self.ui_hover,
            pressed: self.ui_active,
            focused: self.ui_focus,
        };
        let (sheet, tokens) = (&self.ui_styles, &self.ui_tokens);
        let dt = self.ui_style_dt;
        // Reduced motion snaps every transition to its target —
        // a hover still changes, it just does not slide, because a 40 ms slide is
        // still a slide.
        self.ui_style_rt.reduced_motion = self.access.reduced_motion;
        let world = &self.world;
        let owner = |id: u32| world.entity_at(id).map(|e| (u64::from(e.generation()) << 32) | u64::from(e.index()));
        self.ui_style_rt.sync_owners(&owner);
        floptle_ui::apply_styles(roots, sheet, tokens, &input, &mut self.ui_style_rt, dt);
        self.ui_style_rt.sync_owners(&owner);
        // An element naming a style no sheet defines draws unstyled and used to
        // say nothing — the commonest thing to break in a rename, and invisible
        // (the element looks authored, just wrong). Drained, so each name is
        // reported once rather than every frame it is on screen.
        for name in self.ui_style_rt.take_missing_styles() {
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "ui style \"{name}\" is not in any .uistyle.ron — the elements asking for it \
                     draw unstyled"
                ),
                None,
            );
        }
    }

    /// Every enabled UI layer `want` accepts, as a styled node tree, z-sorted
    /// (stable, so scene order breaks ties). Also returns the index→entity map
    /// the scrollbar and mask lookups need.
    ///
    /// The single place a layer tree gets built. It exists because there are
    /// three consumers — the hit test, the screen overlay and the world
    /// canvases — and while each rolled its own, one of them forgot to style:
    /// `pad`, `gap` and `text_size` all move rects, so the hit test was reading
    /// geometry that had never been on screen, which feels exactly like the
    /// cursor being offset from the mouse.
    #[allow(clippy::type_complexity)]
    fn ui_layer_trees(
        &mut self,
        want: impl Fn(&UiLayer) -> bool,
    ) -> (Vec<(Entity, UiLayer, Vec<floptle_ui::Node>)>, HashMap<u32, Entity>) {
        self.ensure_ui_fonts();
        // Scene order + children map (node order = deterministic draw order).
        let order: Vec<Entity> = self.world.query::<Transform>().map(|(e, _)| e).collect();
        let ents: HashMap<u32, Entity> = order.iter().map(|e| (e.index(), *e)).collect();
        let mut kids: HashMap<u32, Vec<Entity>> = HashMap::new();
        for e in &order {
            if let Some(p) = self.world.get::<Parent>(*e) {
                kids.entry(p.0.index()).or_default().push(*e);
            }
        }
        fn build(
            world: &floptle_core::World,
            kids: &HashMap<u32, Vec<Entity>>,
            e: Entity,
        ) -> Option<floptle_ui::Node> {
            let spec = world.get::<ElementSpec>(e)?.clone();
            let children = kids
                .get(&e.index())
                .map(|cs| cs.iter().filter_map(|c| build(world, kids, *c)).collect())
                .unwrap_or_default();
            Some(floptle_ui::Node::with_children(e.index(), spec, children))
        }
        let mut out: Vec<(Entity, UiLayer, Vec<floptle_ui::Node>)> = Vec::new();
        for e in &order {
            let Some(layer) = self.world.get::<UiLayer>(*e).copied() else { continue };
            if !layer.enabled || !want(&layer) {
                continue;
            }
            let mut roots: Vec<_> = kids
                .get(&e.index())
                .map(|cs| cs.iter().filter_map(|c| build(&self.world, &kids, *c)).collect())
                .unwrap_or_default();
            floptle_ui::sort_roots(&mut roots);
            if roots.is_empty() {
                continue;
            }
            // before layout, always: a style can set padding, gap and text
            // size, all of which change what the solver measures.
            self.style_layer(&mut roots);
            out.push((*e, layer, roots));
        }
        out.sort_by_key(|(_, l, _)| l.z);
        (out, ents)
    }

    /// Solve every UI layer for this frame: (draw list, px-per-design-unit),
    /// z-sorted. Pre-resolves image textures into the registry (needs
    /// `&mut self`, so this runs before the draw core's field borrows).
    pub(crate) fn gather_game_ui(&mut self, viewport: [f32; 2]) -> Vec<(floptle_ui::DrawList, f32)> {
        if viewport[0] <= 1.0 || viewport[1] <= 1.0 {
            return Vec::new();
        }
        // World-space layers render in the scene, not as an overlay.
        let (layers, ents) = self.ui_layer_trees(|l| !l.is_world());
        let fade = self.scene_fade_cover();
        let cover = if self.playing { self.camera_cover() } else { None };
        if layers.is_empty()
            && self.script_rects.is_empty()
            && self.script_texts.is_empty()
            && fade.is_none()
            && cover.is_none()
        {
            return Vec::new();
        }
        let Some(uir) = self.ui_render.as_ref() else { return Vec::new() };
        let mut out = Vec::new();
        // A camera transition's cover goes over the world and under the HUD:
        // it hides the jump between two views, and a health bar that blinks
        // out on every door is not part of that.
        if let Some(c) = cover {
            let mut dl = floptle_ui::DrawList::default();
            dl.quads.push(floptle_ui::Quad { rect: [0.0, 0.0, viewport[0], viewport[1]], color: c, ..Default::default() });
            out.push((dl, 1.0));
        }
        let mut textures: Vec<String> = Vec::new();
        for (_, layer, roots) in &layers {
            let scale = layer.scale_for_global(viewport, self.script_host.ui_scale());
            let design_vp = [viewport[0] / scale, viewport[1] / scale];
            let measure = |t: &TextSpec, w: Option<f32>| uir.measure_spec(t, w);
            let mut placed = floptle_ui::solve(roots, design_vp, &measure);
            floptle_ui::place_scrollbars(roots, &mut placed, &layer_scrollbars(&self.world, &ents, roots));
            let masks = layer_masks(&self.world, &ents, roots);
            let dl = floptle_ui::draw_list_with(roots, &placed, &masks, self.ui_edit).for_layer(layer);
            for q in &dl.quads {
                if !q.texture.is_empty() {
                    textures.push(q.texture.clone());
                }
            }
            out.push((dl, scale));
        }
        // `draw.text` — measured here with the real font, so the script only ever
        // says where the anchor is and which edge it is. A run laid out in a rect
        // exactly its own size can't wrap or clip, whatever the string turns out
        // to be. Measured while the font stack is still borrowed, drawn below.
        // `draw.*` positions are the game view's pixels. A picture of another
        // size (`camera.capture{ w, h, ui = true }`) scales them into its own,
        // so text centred in the window is centred in a half-size capture
        // rather than drawn at window size off its corner.
        let o = self.game_view_origin;
        // The game view's own target is the view rounded to whole pixels, and
        // is drawn unscaled.
        let ratio = |target: f32, view: f32| if (target - view).abs() <= 1.0 { 1.0 } else { target / view };
        let [sx, sy] = match self.script_host.view_size() {
            Some([vw, vh]) => [ratio(viewport[0], vw), ratio(viewport[1], vh)],
            None => [1.0, 1.0],
        };
        let script_text_runs: Vec<floptle_ui::TextRun> = self
            .script_texts
            .iter()
            .map(|t| {
                let size = t.size * sy;
                let pos = [(t.pos[0] - o[0]) * sx, (t.pos[1] - o[1]) * sy];
                // The font the script named, or the project's
                // — measured with the very same one it is drawn in, or a
                // centred run would be centred against Roboto's widths and land
                // somewhere else entirely.
                let spec = floptle_ui::TextSpec {
                    text: t.text.clone(),
                    size,
                    font: t.font.clone(),
                    ..Default::default()
                };
                let [w, h] = uir.measure_spec(&spec, None);
                let x = match t.align {
                    1 => pos[0] - w * 0.5,
                    2 => pos[0] - w,
                    _ => pos[0],
                };
                floptle_ui::TextRun {
                    rect: [x, pos[1], w, h],
                    text: t.text.clone(),
                    size,
                    color: t.color,
                    font: t.font.clone(),
                    ..Default::default()
                }
            })
            .collect();
        for t in textures {
            let _ = self.ensure_texture(&t);
        }
        // How big each vector image is on screen, so it is drawn sharp at
        // that size (and let go of once nothing shows it).
        self.note_svg_ui(out.iter().map(|(dl, scale)| (dl, *scale)));
        // Immediate-mode screen rects (`draw.rect` / `draw.rectOutline`), last so
        // they sit over the HUD — a selection marquee is drawn on top of
        // everything, by definition. Their pixels are `input.mouse()`'s (window
        // space); the UI pass works in the viewport's own, hence the offset.
        // They composite in the order the script made them: a list draws
        // its shapes, then its text, so a shape that comes after text starts
        // the next list. A frame that never puts a shape over text is one
        // list, as it always was.
        // A project from before the setting keeps every text over every
        // shape (`ScreenDrawOrderDoc::TextOnTop`).
        let call_order = self.project.screen_draw_order_resolved() == floptle_scene::ScreenDrawOrderDoc::CallOrder;
        if !self.script_rects.is_empty() || !self.script_texts.is_empty() {
            let mut lists = vec![floptle_ui::DrawList::default()];
            let mut texts = self.script_texts.iter().map(|t| t.seq).zip(script_text_runs).peekable();
            let mut rects = self.script_rects.iter().peekable();
            loop {
                let rect_next = match (rects.peek(), texts.peek()) {
                    (Some(r), Some((t, _))) => !call_order || r.seq < *t,
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (None, None) => break,
                };
                if rect_next {
                    let r = rects.next().expect("peeked");
                    if !lists.last().expect("one list").texts.is_empty() {
                        lists.push(floptle_ui::DrawList::default());
                    }
                    let outline = r.outline;
                    lists.last_mut().expect("one list").quads.push(floptle_ui::Quad {
                        rect: [(r.rect[0] - o[0]) * sx, (r.rect[1] - o[1]) * sy, r.rect[2] * sx, r.rect[3] * sy],
                        color: if outline > 0.0 { [0.0; 4] } else { r.color },
                        border: [outline; 4],
                        border_color: r.color,
                        radius: [r.radius; 4],
                        ..Default::default()
                    });
                } else {
                    let (_, run) = texts.next().expect("peeked");
                    lists.last_mut().expect("one list").texts.push(run);
                }
            }
            out.extend(lists.into_iter().map(|dl| (dl, 1.0)));
        }
        // A scene fade covers everything the game draws, HUD included.
        if let Some(c) = fade {
            let mut dl = floptle_ui::DrawList::default();
            dl.quads.push(floptle_ui::Quad { rect: [0.0, 0.0, viewport[0], viewport[1]], color: c, ..Default::default() });
            out.push((dl, 1.0));
        }
        // Captions, drawn by the engine so every game gets the
        // same readable placement: bottom-centre, on a dark plate, oldest first,
        // and scaled by the same text scale as the rest of the UI. A game that
        // hand-rolls this gets it subtly wrong — too high, too small, or behind
        // the HUD — and a player who needs captions is the last to be asked.
        if !self.captions.is_empty()
            && let Some(uir) = self.ui_render.as_ref()
        {
            let scale = self.access.text_scale;
            let size = 22.0 * scale;
            let pad = 8.0 * scale;
            let line_gap = 6.0 * scale;
            let mut dl = floptle_ui::DrawList::default();
            // Bottom up, so the newest line sits closest to the bottom edge and
            // the older ones rise — the order captions are read in.
            let mut y = viewport[1] - 40.0 * scale;
            for (text, _) in self.captions.iter().rev() {
                let spec = floptle_ui::TextSpec {
                    text: text.clone(),
                    size,
                    ..Default::default()
                };
                let [w, h] = uir.measure_spec(&spec, None);
                y -= h + pad * 2.0 + line_gap;
                let x = (viewport[0] - w) * 0.5;
                dl.quads.push(floptle_ui::Quad {
                    rect: [x - pad, y - pad, w + pad * 2.0, h + pad * 2.0],
                    color: [0.0, 0.0, 0.0, 0.72],
                    radius: [4.0 * scale; 4],
                    ..Default::default()
                });
                dl.texts.push(floptle_ui::TextRun {
                    rect: [x, y, w, h],
                    text: text.clone(),
                    size,
                    color: [1.0, 1.0, 1.0, 1.0],
                    ..Default::default()
                });
            }
            out.push((dl, 1.0));
        }
        out
    }

    /// **Draw the game's screen-space UI over a finished frame** — every
    /// enabled screen-space layer in `z` order at the scale its `scale_mode`
    /// gives this viewport, then the script's `draw.*` rects and text, then
    /// captions. `target` is the composited picture, `w`×`h` its size in
    /// physical pixels; `target_samplable` says whether it can be bound as a
    /// texture, which is what `backdrop()` UI shaders read (a swapchain that
    /// was not offered the flag — a browser canvas — cannot, and gets black).
    ///
    /// One function, three callers: the docked Game view, and `floptle shot`.
    /// Before it was shared, `shot` ran the world passes,
    /// post and the retro upscale and stopped — so a project whose scenes are
    /// screens (a main menu, a character creator, a dialogue box) had no
    /// headless way to be looked at, and `run` reported "nothing raised" for
    /// a `ui.make` tree that had put four buttons in one corner. The value of
    /// a picture is being believed; a picture missing the layer the scene is
    /// about is worse than none.
    pub(crate) fn draw_game_ui_overlay(
        &mut self,
        target: &wgpu::TextureView,
        w: u32,
        h: u32,
        target_samplable: bool,
    ) {
        let vp = [w.max(1) as f32, h.max(1) as f32];
        let ui_layers = self.gather_game_ui(vp);
        if ui_layers.is_empty() {
            return;
        }
        let (Some(gpu), Some(raster), Some(uir)) =
            (self.gpu.as_ref(), self.raster.as_ref(), self.ui_render.as_mut())
        else {
            return;
        };
        let mut ui_instances = Vec::new();
        let mut ui_batches = Vec::new();
        for (dl, scale) in &ui_layers {
            let reg = &self.texture_registry;
            let uic = &self.ui_flsl_cache;
            let uib = &self.ui_flsl_binds;
            uir.pack(
                gpu,
                dl,
                [0.0, 0.0],
                *scale,
                &mut |p| reg.get(p).copied(),
                &|id| raster.texture_size(id),
                &mut |p, owner| {
                    let shader = uic.get(p).and_then(|e| e.compiled.as_ref()).map(|(_, id)| *id)?;
                    Some((shader, uib.get(&owner)?.binding))
                },
                &mut ui_instances,
                &mut ui_batches,
            );
        }
        // Capture the composited scene (now in `target`, before the UI draws
        // on top) into the backdrop, so `backdrop()` UI shaders can frost it.
        //
        // Only where the target can be sampled. A build draws the game
        // straight into the swapchain, and a swapchain is samplable only if
        // the surface offered the flag — which a browser's canvas does not.
        // Binding it anyway is a validation error per frame and the whole
        // backdrop pass is dropped, so ask first and fall back to the black
        // backdrop the UI already has for this case.
        if target_samplable {
            let mut enc = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("ui-backdrop") });
            uir.capture_backdrop(gpu, &mut enc, target, w.max(1), h.max(1));
            gpu.queue.submit(Some(enc.finish()));
        } else {
            uir.clear_backdrop();
        }
        uir.draw(gpu, target, vp, &ui_instances, &ui_batches, raster);
    }

    /// **Draw the world-space UI canvases into the scene** — real geometry,
    /// so they go into the scene target with its depth, before post. Only
    /// [`UiSpace::World`] layers: this is a build's view, and screen-space
    /// layers belong in the flat overlay ([`Self::draw_game_ui_overlay`]),
    /// not hanging in the world as authoring holograms. Shared by the docked
    /// Game view and `floptle shot` for the reason the overlay is.
    pub(crate) fn draw_world_canvases(
        &mut self,
        scene_target: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        cam: &floptle_render::RenderCamera,
        aspect: f32,
    ) {
        let canvases = self.gather_ui_world(aspect, false);
        if canvases.is_empty() {
            return;
        }
        let (Some(gpu), Some(raster), Some(uir)) =
            (self.gpu.as_ref(), self.raster.as_ref(), self.ui_render.as_mut())
        else {
            return;
        };
        draw_ui_world(
            gpu,
            raster,
            uir,
            &self.texture_registry,
            (&self.ui_flsl_cache, &self.ui_flsl_binds),
            scene_target,
            depth,
            cam.world_position,
            cam.view_proj(aspect),
            &canvases,
        );
    }

    /// UI layers rendered as world canvases — a flat quad at each layer node's
    /// transform: origin = translation (canvas top-left), plane axes from its
    /// rotation, `canvas_scale` world units per design unit. Returns per layer:
    /// (draw list, solved rects in design units, origin, right, down, design_vp).
    ///
    /// `include_screen` picks which layers qualify:
    /// - `true` (Scene authoring view): every enabled layer, so a screen-space
    ///   layer still shows as a movable hologram you can arrange.
    /// - `false` (in-game): only [`UiSpace::World`] layers — screen-space ones
    ///   are drawn as the flat overlay instead.
    pub(crate) fn gather_ui_world(
        &mut self,
        window_aspect: f32,
        include_screen: bool,
    ) -> Vec<WorldCanvas> {
        let (built, ents) = self.ui_layer_trees(|l| include_screen || l.is_world());
        let Some(uir) = self.ui_render.as_ref() else { return Vec::new() };
        let mut out = Vec::new();
        let mut textures: Vec<String> = Vec::new();
        for (e, layer, roots) in &built {
            let design_vp =
                [layer.design_height * window_aspect.max(0.1), layer.design_height];
            let measure = |t: &TextSpec, w: Option<f32>| uir.measure_spec(t, w);
            let mut placed = floptle_ui::solve(roots, design_vp, &measure);
            floptle_ui::place_scrollbars(roots, &mut placed, &layer_scrollbars(&self.world, &ents, roots));
            let masks = layer_masks(&self.world, &ents, roots);
            let dl = floptle_ui::draw_list_with(roots, &placed, &masks, self.ui_edit).for_layer(layer);
            for q in &dl.quads {
                if !q.texture.is_empty() {
                    textures.push(q.texture.clone());
                }
            }
            let wt = floptle_core::world_transform(&self.world, *e);
            let ws = layer.canvas_scale.max(0.0001);
            let right = wt.rotation * floptle_core::math::Vec3::X * ws;
            let down = wt.rotation * (-floptle_core::math::Vec3::Y) * ws;
            out.push((
                dl,
                placed,
                [wt.translation.x, wt.translation.y, wt.translation.z],
                [right.x, right.y, right.z],
                [down.x, down.y, down.z],
                design_vp,
            ));
        }
        for t in textures {
            let _ = self.ensure_texture(&t);
        }
        out
    }

    /// Build one layer's element tree, in draw order.
    ///
    /// The ◫ UI tab needs a single layer rather than the whole frame's worth,
    /// and needs it without the gather pass's z-sorting and texture
    /// registration — so this is the shared piece, not a fork of the pass.
    pub(crate) fn ui_layer_tree(&self, layer: Entity) -> Vec<floptle_ui::Node> {
        let order: Vec<Entity> = self.world.query::<Transform>().map(|(e, _)| e).collect();
        let mut kids: HashMap<u32, Vec<Entity>> = HashMap::new();
        for e in &order {
            if let Some(p) = self.world.get::<Parent>(*e) {
                kids.entry(p.0.index()).or_default().push(*e);
            }
        }
        fn build(
            world: &floptle_core::World,
            kids: &HashMap<u32, Vec<Entity>>,
            e: Entity,
        ) -> Option<floptle_ui::Node> {
            let spec = world.get::<ElementSpec>(e)?.clone();
            let children = kids
                .get(&e.index())
                .map(|cs| cs.iter().filter_map(|c| build(world, kids, *c)).collect())
                .unwrap_or_default();
            Some(floptle_ui::Node::with_children(e.index(), spec, children))
        }
        let mut roots: Vec<_> = kids
            .get(&layer.index())
            .map(|cs| cs.iter().filter_map(|c| build(&self.world, &kids, *c)).collect())
            .unwrap_or_default();
        floptle_ui::sort_roots(&mut roots);
        roots
    }

    /// Mask pairs for a tree the caller already built (see [`layer_masks`]).
    pub(crate) fn ui_layer_masks(&self, roots: &[floptle_ui::Node]) -> Vec<(u32, u32)> {
        let ents: HashMap<u32, Entity> =
            self.world.query::<Transform>().map(|(e, _)| (e.index(), e)).collect();
        layer_masks(&self.world, &ents, roots)
    }

    /// Scrollbar → scroll-view pairs for a tree the caller already built.
    pub(crate) fn ui_layer_scrollbars(&self, roots: &[floptle_ui::Node]) -> Vec<(u32, u32)> {
        let ents: HashMap<u32, Entity> =
            self.world.query::<Transform>().map(|(e, _)| (e.index(), e)).collect();
        layer_scrollbars(&self.world, &ents, roots)
    }

    /// The game view's size in physical pixels — the whole window when the game
    /// is what's on screen, else the docked Game tab's rect.
    ///
    /// Split out from [`Self::ui_pointer`] because the interact pass has to run
    /// with no pointer at all: a gamepad-only session (or an FPS camera with
    /// the cursor locked away) still needs its menu solved so navigation has
    /// rects to move between.
    fn ui_viewport(&self) -> Option<[f32; 2]> {
        // Keyed on where the game is drawn, never on which tab has focus. A
        // docked Game tab is focused *and* drawn into its own rect, so asking
        // `game_view()` here sized the UI to the whole window while the player
        // was looking at a panel a third of that — every click out by the
        // difference, and worse the further from the top-left.
        if let Some((_, size)) = self.game_surface_px() {
            return Some(size);
        }
        // The game is not on screen (another tab is in front). Menus still get
        // solved — gamepad navigation and `node:uiRect()` don't stop existing
        // because you switched tabs — against the size the tab last had.
        #[cfg(feature = "editor-ui")]
        if let Some((_, size)) = self.game_tab_px() {
            return Some(size);
        }
        let gpu = self.gpu.as_ref()?;
        Some([gpu.config.width as f32, gpu.config.height.max(1) as f32])
    }

    /// Pointer position + viewport (physical px, game-view space) for game-UI
    /// interaction. `None` when the cursor is hidden/locked (FPS look, game
    /// trap) or outside the game viewport.
    ///
    /// The game's wish is the test, not the live grab: while the editor is
    /// holding the pointer (`cursor_freed`) a game that still wants it locked
    /// gets no pointer either, so the click that hands the cursor back doesn't
    /// also press whatever it happened to land on.
    fn ui_pointer(&self) -> Option<([f32; 2], [f32; 2])> {
        if self.script_mouse_lock || self.game_trap {
            return None;
        }
        let cursor = self.cursor?;
        // No surface = the game isn't on screen, so the cursor isn't over it
        // whatever it's doing. Otherwise: surface-local coordinates, bounds
        // checked — a click on the Inspector must not also press a button that
        // happens to sit under it in window space.
        let (origin, size) = self.game_surface_px()?;
        let p = [cursor.x - origin[0], cursor.y - origin[1]];
        if p[0] < 0.0 || p[1] < 0.0 || p[0] > size[0] || p[1] > size[1] {
            return None;
        }
        // …and whatever egui put on top of the tab owns the pointer. A context
        // menu or a floating window over the Game view is a thing you clicked,
        // not a hole you clicked through. (Keyboard focus is a separate
        // question — `game_view()` — so a menu doesn't stop the game reading
        // keys, only the mouse.)
        #[cfg(feature = "editor-ui")]
        if self.game_offscreen()
            && let Some(eg) = self.egui.as_ref()
            && !crate::scene_hit(&eg.ctx, self.cursor, self.game_rect)
        {
            return None;
        }
        Some((p, size))
    }

    /// Whether the game actually holds the OS cursor right now — its standing
    /// `setMouseLocked` wish, minus any editor override.
    ///
    /// `script_mouse_lock` on its own answers "what does the game want", which
    /// is a different question and the wrong one for anything that touches the
    /// pointer. Every such site goes through here so the two can't disagree.
    pub(crate) fn game_holds_cursor(&self) -> bool {
        self.script_mouse_lock && !self.cursor_freed
    }

    /// Should a left click over the Game view hand the pointer back to the
    /// game? `ui_interactive` is whether the game has something clickable of
    /// its own under (or wanting) the pointer.
    ///
    /// A game that is asking for the lock gets it back whatever it has on
    /// screen. Gating that on its UI the way the click-to-play trap is gated
    /// would strand the cursor outright: while a game holds the lock its own
    /// elements don't take the pointer either (see `ui_pointer`), so a HUD with
    /// a button on it would be neither clickable nor a way back in.
    pub(crate) fn click_hands_pointer_back(&self, ui_interactive: bool) -> bool {
        self.playing && self.cursor_freed && (self.script_mouse_lock || !ui_interactive)
    }

    /// Take the pointer back from a running game (Escape), or hand it over
    /// (a click into the Game view). Returns whether anything changed.
    ///
    /// The game's `setMouseLocked` wish is *remembered* across this, never
    /// cleared: a game that locks once in `start` would otherwise lose its
    /// free-look for the rest of the session the first time you tweaked a
    /// value, and a game that locks every frame would take the cursor straight
    /// back — which is the bug this exists to fix.
    pub(crate) fn set_cursor_freed(&mut self, freed: bool) -> bool {
        if self.cursor_freed == freed {
            return false;
        }
        self.cursor_freed = freed;
        if freed {
            // The click-to-play trap is the editor's own lock owner; taking the
            // pointer back has to let go of that one too, or nothing moves.
            self.game_trap = false;
        }
        let want = self.game_holds_cursor() || self.game_trap;
        if let Some(window) = self.window.as_ref() {
            self.cursor_lock_soft = crate::grab_cursor(window, want);
        }
        if want {
            self.cursor = None;
        }
        true
    }

    /// Hand a trapped Game cursor back when the game puts something clickable
    /// on screen. Returns whether the trap was released.
    ///
    /// The trap is *taken* at a click, and for a long time that was the only
    /// time the question was asked — so a game with no buttons up while you
    /// play (a twin-stick shooter, anything cursor-free) trapped on the first
    /// click and could never un-trap, leaving its own shop screen unclickable
    /// with nothing on screen to say that Escape was the way out.
    pub(crate) fn release_trap_for_ui(&mut self) -> bool {
        if !(self.game_trap && self.playing && self.ui_pointer_wanted) {
            return false;
        }
        self.game_trap = false;
        // …but not the OS grab if a script is holding the mouse itself:
        // `game_trap` and `setMouseLocked` are separate owners, and free-look
        // must survive a HUD button appearing.
        if !self.game_holds_cursor()
            && let Some(window) = self.window.as_ref()
        {
            self.cursor_lock_soft = crate::grab_cursor(window, false);
        }
        true
    }

    /// Whether a scroll view pans when the mouse drags its content
    /// (`scroll.drag`). A finger pans any scroll view.
    fn ui_scroll_drags(&self, view: u32) -> bool {
        self.world
            .entity_with::<Transform>(view)
            .and_then(|e| self.world.get::<ElementSpec>(e))
            .and_then(|s| s.scroll)
            .is_some_and(|sc| sc.drag)
    }

    /// Move an interactive slider to `value`, and say so.
    ///
    /// `changed` once per frame the value moved, not every held frame: a
    /// slider held still is not being changed. The press frame runs through
    /// here too, so a click on the track that jumps the handle fires it too.
    fn ui_slider_to(&mut self, id: u32, value: f32) {
        if let Some(e) = self.world.entity_with::<Transform>(id)
            && let Some(spec) = self.world.get_mut::<ElementSpec>(e)
            && let Some(sl) = &mut spec.slider
            && sl.value != value
        {
            sl.value = value;
            self.ui_events.push((id, "changed"));
        }
    }

    /// The game-UI interaction pass (buttons + draggable sliders), run each
    /// frame while playing, before the scripts (so a slider's new value is
    /// visible to this frame's `update`). Detected hook events land in
    /// `self.ui_events`, dispatched to Lua after the script run.
    pub(crate) fn ui_interact(&mut self) {
        self.ui_events.clear();
        let mut down = self.input_buttons[0];
        // Edges come from banked events (never missed, even when a whole click
        // fits inside one slow frame) or the sampled state transition.
        let mut pressed_edge = std::mem::take(&mut self.ui_lmb_pressed_evt) || (down && !self.ui_lmb_was);
        let released_edge =
            std::mem::take(&mut self.ui_lmb_released_evt) || (!down && self.ui_lmb_was);
        self.ui_lmb_was = down;
        if !self.playing {
            self.ui_hover = None;
            self.ui_active = None;
            self.ui_pointer_wanted = false;
            self.ui_pointer_over = false;
            // Focus belongs to a running game. Clearing it on Stop means Play
            // never starts with a ring left over from the last session, and
            // means the editor's own arrow keys are never fighting a menu.
            self.ui_focus = None;
            self.ui_nav_repeat.clear();
            self.ui_submit_was = false;
            self.ui_cancel_was = false;
            self.ui_edit = None;
            self.ui_drag = None;
            self.ui_drag_report = None;
            self.ui_tip_hover = None;
            self.ui_text_ops.clear();
            self.input_typed.clear();
            // Don't let edit-mode clicks bank up and fire as phantom presses
            // on the first playing frame.
            self.ui_lmb_pressed_evt = false;
            self.ui_lmb_released_evt = false;
            // Nothing is hovered, held or firing while stopped — and a script
            // pass can still run, so say so rather than leaving the last
            // playing frame's answers standing.
            self.script_host.set_ui_frame_state(&[], None, None);
            self.script_host.set_ui_pointer_over(false);
            return;
        }
        let pointer = self.ui_pointer();
        // Collect every interactive element in draw order (later = on top). Each
        // item carries the pointer's position in that layer'S design units, so
        // screen-space (pointer px / scale) and world-space (camera ray → panel
        // plane) hit-test through one uniform `contains`: (id, rect, pointer
        // design-units or None if off-panel, slider spec).
        // (id, rect design-units, pointer in design-units or None if off-panel,
        //  slider, scroll-clip rect if inside a scroll view).
        type InteractItem =
            (u32, [f32; 4], Option<[f32; 2]>, Option<SliderSpec>, Option<[f32; 4]>);
        let mut items: Vec<InteractItem> = Vec::new();
        // Does anything the pointer clicks exist on screen this frame? Answered
        // from the placed elements below, and published to `ui_pointer_wanted`.
        let mut pointer_wanted = false;
        // Is the pointer over UI that covers the world (`ui.wantsPointer()`)?
        let mut pointer_over = false;
        // The topmost scroll view under the pointer this frame → (entity id,
        // clamped new offset). Applied after the borrows drop; consumes the
        // wheel so gameplay zoom never fights a menu scroll.
        let wheel = self.input_scroll;
        // (element, [new offset_x, new offset]).
        let mut wheel_target: Option<(u32, [f32; 2])> = None;
        // Scroll views the pointer is inside, innermost last, with their travel
        // — what drag-to-scroll and scrollbar drags need.
        let mut scroll_hits: Vec<(u32, [f32; 2])> = Vec::new();
        // The pointer in the innermost hit scroll view's design units.
        let mut scroll_ptr: Option<[f32; 2]> = None;
        // (bar, target view, axis, track rect, pointer in design units).
        type BarHit = (u32, u32, usize, [f32; 4], [f32; 2]);
        let mut bar_hits: Vec<BarHit> = Vec::new();
        // Every `drop_target` the pointer is inside, in draw order. Kept apart
        // from `hover` because a drop target is usually the slot behind the
        // item you are carrying it onto — taking only the topmost hit would
        // mean an inventory that never accepts anything.
        let mut drop_hits: Vec<u32> = Vec::new();
        // Per layer: (layer entity, design viewport, solved rects, tooltip
        // delay, pointer in design units) — what the tooltip pass needs.
        type TipLayer = (Entity, [f32; 2], Vec<floptle_ui::Placed>, f32, Option<[f32; 2]>);
        let mut tip_layers: Vec<TipLayer> = Vec::new();
        // The pointer in the last-solved layer's design units — the fallback
        // for gestures that wander off every element mid-drag.
        let mut last_ptr_design: Option<[f32; 2]> = None;
        // Solved screen-space rects in physical px, published to scripts after
        // this pass (`node:uiRect()`): a script can hit-test the mouse against
        // a panel's real position instead of guessing.
        let mut solved_rects: HashMap<u32, [f32; 4]> = HashMap::new();
        // Each scroll view's travel, for `scrollMaxX` / `scrollMaxY`.
        let mut scroll_travel: Vec<(u32, [f32; 2])> = Vec::new();
        // `el:scrollTo` asks waiting on their view, and the offsets each
        // answered with this frame (once its view and row are laid out).
        let scroll_asks: Vec<(u32, floptle_ui::ScrollToRequest)> =
            self.world.query::<floptle_ui::ScrollToRequest>().map(|(e, r)| (e.index(), *r)).collect();
        let mut scroll_answers: Vec<(u32, [f32; 2])> = Vec::new();
        // Every layer's solved rects this frame, for the navigation pass.
        let mut nav_layers: Vec<(UiLayer, Vec<floptle_ui::Node>, Vec<floptle_ui::Placed>)> =
            Vec::new();
        let ptr_px = pointer.map(|(p, _)| p);
        // Where the surface sits in the window, for the rects handed to scripts.
        // Zero when the game isn't on screen — the rects are stale then anyway.
        let surface_org = self.game_surface_px().map(|(o, _)| o).unwrap_or([0.0, 0.0]);
        if let Some(viewport) = self.ui_viewport()
            && viewport[0] > 1.0
            && viewport[1] > 1.0
        {
            // Every enabled layer, screen-space and world alike — the same
            // Styled trees the draw passes lay out, which is the only reason a
            // click lands where the element looks like it is.
            let (layers, ents) = self.ui_layer_trees(|_| true);
            // Camera-relative pointer ray (for world-space panels):
            // the world is offset to the camera, so the ray origin is ~0.
            let cam = play_camera(&self.world, self.camera.render_camera());
            let aspect = viewport[0] / viewport[1];
            let ray = ptr_px.map(|ptr| {
                let inv = cam.view_proj(aspect).inverse();
                let ndc = [ptr[0] / viewport[0] * 2.0 - 1.0, 1.0 - ptr[1] / viewport[1] * 2.0];
                let near = inv * Vec4::new(ndc[0], ndc[1], 0.0, 1.0);
                let far = inv * Vec4::new(ndc[0], ndc[1], 1.0, 1.0);
                let ro = near.truncate() / near.w;
                ((far.truncate() / far.w - ro).normalize(), ro)
            });

            if let Some(uir) = self.ui_render.as_ref() {
                for (e, layer, roots) in &layers {
                    // Design viewport + the pointer's position within it +, for
                    // screen-space layers, the design→physical-pixel scale so
                    // solved rects can be published to scripts (`node:uiRect()`).
                    let (design_vp, ptr_design, screen_scale) = if layer.is_world() {
                        // Ray → panel plane; design coords along right/down axes.
                        let dh = layer.design_height;
                        let dvp = [dh * aspect.max(0.1), dh];
                        let wt = floptle_core::world_transform(&self.world, *e);
                        let ws = layer.canvas_scale.max(0.0001);
                        let right = wt.rotation * Vec3::X * ws;
                        let down = wt.rotation * (-Vec3::Y) * ws;
                        let origin = Vec3::new(
                            (wt.translation.x - cam.world_position.x) as f32,
                            (wt.translation.y - cam.world_position.y) as f32,
                            (wt.translation.z - cam.world_position.z) as f32,
                        );
                        let n = right.cross(down);
                        let pd = ray.and_then(|(rd, ro)| {
                            let denom = rd.dot(n);
                            if denom.abs() <= 1e-6 {
                                return None; // ray parallel to the panel
                            }
                            let t = (origin - ro).dot(n) / denom;
                            if t <= 0.0 {
                                return None; // panel is behind the camera
                            }
                            let hit = ro + rd * t;
                            let rel = hit - origin;
                            Some([
                                rel.dot(right) / right.length_squared(),
                                rel.dot(down) / down.length_squared(),
                            ])
                        });
                        (dvp, pd, None)
                    } else {
                        let scale = layer.scale_for_global(viewport, self.script_host.ui_scale());
                        (
                            [viewport[0] / scale, viewport[1] / scale],
                            ptr_px.map(|p| [p[0] / scale, p[1] / scale]),
                            Some(scale),
                        )
                    };
                    let measure = |t: &TextSpec, w: Option<f32>| uir.measure_spec(t, w);
                    let mut placed = floptle_ui::solve(roots, design_vp, &measure);
                    let bars = layer_scrollbars(&self.world, &ents, roots);
                    floptle_ui::place_scrollbars(roots, &mut placed, &bars);
                    let bar_targets: HashMap<u32, u32> = bars.into_iter().collect();
                    fn scroll_ids(n: &floptle_ui::Node, out: &mut Vec<u32>) {
                        if n.spec.scroll.is_some() {
                            out.push(n.id);
                        }
                        for c in &n.children {
                            scroll_ids(c, out);
                        }
                    }
                    let mut views = Vec::new();
                    for r in roots {
                        scroll_ids(r, &mut views);
                    }
                    for id in views {
                        scroll_travel.push((id, floptle_ui::scroll_max(roots, &placed, id)));
                        if let Some((_, ask)) = scroll_asks.iter().find(|(v, _)| *v == id)
                            && let Some(off) = floptle_ui::scroll_to(roots, &placed, id, ask.row, ask.align)
                        {
                            scroll_answers.push((id, off));
                        }
                    }
                    nav_layers.push((*layer, roots.clone(), placed.clone()));
                    // Publish each screen-space element's solved rect in
                    // physical pixels — `node:uiRect()` reads it. In window
                    // space (design rect × scale, plus the surface's origin),
                    // because that is the space `input.mouse()` reports in and
                    // `camera.worldToScreen` returns; hit-testing the mouse
                    // against a panel is the whole point of the call, and in a
                    // docked Game tab a surface-local rect is off by wherever
                    // the tab happens to sit.
                    if let Some(scale) = screen_scale {
                        for pl in &placed {
                            solved_rects.insert(
                                pl.id,
                                [
                                    surface_org[0] + pl.rect[0] * scale,
                                    surface_org[1] + pl.rect[1] * scale,
                                    pl.rect[2] * scale,
                                    pl.rect[3] * scale,
                                ],
                            );
                        }
                    }
                    fn specs<'a>(n: &'a floptle_ui::Node, m: &mut HashMap<u32, &'a ElementSpec>) {
                        m.insert(n.id, &n.spec);
                        for c in &n.children {
                            specs(c, m);
                        }
                    }
                    let mut spec_of = HashMap::new();
                    for r in roots {
                        specs(r, &mut spec_of);
                    }
                    let in_rect = |r: &[f32; 4], p: &[f32; 2]| {
                        p[0] >= r[0] && p[1] >= r[1] && p[0] <= r[0] + r[2] && p[1] <= r[1] + r[3]
                    };
                    // Elements inside a scroll view hit-test through its clip:
                    // a row scrolled out of the view must not hover or click.
                    let clips = floptle_ui::scroll_clips(roots, &placed);
                    for pl in &placed {
                        let Some(spec) = spec_of.get(&pl.id) else { continue };
                        let clip = clips.get(&pl.id).map(|c| c.rect);
                        let slider = spec.slider.filter(|s| s.interact);
                        // Everything the pointer can do something with. A
                        // tooltip counts: hovering is the interaction.
                        pointer_wanted |= spec_wants_pointer(spec);
                        pointer_over |= spec_blocks_pointer(spec)
                            && ptr_design.is_some_and(|p| in_rect(&pl.rect, &p) && clip.is_none_or(|c| in_rect(&c, &p)));
                        if spec.button
                            || slider.is_some()
                            || spec.field.is_some()
                            || spec.draggable
                            || !spec.tooltip.is_empty()
                        {
                            items.push((pl.id, pl.rect, ptr_design, slider, clip));
                        }
                        if spec.drop_target
                            && ptr_design.is_some_and(|p| {
                                in_rect(&pl.rect, &p) && clip.is_none_or(|c| in_rect(&c, &p))
                            })
                        {
                            drop_hits.push(pl.id);
                        }
                        // Wheel over a scroll view (respecting its own clip if
                        // nested): later layers/elements are on top, so the
                        // last match wins.
                        if wheel != 0.0
                            && let Some(sc) = spec.scroll
                            && ptr_design.is_some_and(|p| {
                                in_rect(&pl.rect, &p)
                                    && clip.is_none_or(|c| in_rect(&c, &p))
                            })
                        {
                            let max = floptle_ui::scroll_max(roots, &placed, pl.id);
                            // The wheel drives Y when there's Y to drive, else
                            // X — so a horizontal strip of cards scrolls with
                            // an ordinary wheel and nobody has to know why.
                            // Shift forces X, the universal convention.
                            let shift = self.shift;
                            let sideways = shift || (max[1] <= 0.0 && max[0] > 0.0);
                            let d = wheel * sc.speed;
                            let next = if sideways {
                                [(sc.offset_x - d).clamp(0.0, max[0]), sc.offset]
                            } else {
                                [sc.offset_x, (sc.offset - d).clamp(0.0, max[1])]
                            };
                            wheel_target = Some((pl.id, next));
                        }
                        // Drag-to-scroll + scrollbar hit records, both of which
                        // need the travel and the pointer in this layer's units.
                        if spec.scroll.is_some()
                            && ptr_design.is_some_and(|p| {
                                in_rect(&pl.rect, &p) && clip.is_none_or(|c| in_rect(&c, &p))
                            })
                        {
                            scroll_hits
                                .push((pl.id, floptle_ui::scroll_max(roots, &placed, pl.id)));
                            scroll_ptr = ptr_design;
                        }
                        if let Some(sb) = spec.scrollbar.as_ref()
                            && let Some(p) = ptr_design
                            && in_rect(&pl.rect, &p)
                            && let Some(&target) = bar_targets.get(&pl.id)
                        {
                            let axis = match sb.axis {
                                Dir::Row => 0,
                                Dir::Column => 1,
                            };
                            bar_hits.push((pl.id, target, axis, pl.rect, p));
                        }
                    }
                    last_ptr_design = ptr_design.or(last_ptr_design);
                    tip_layers.push((*e, design_vp, placed, layer.tooltip_delay, ptr_design));
                }
            }
        }
        // Published every frame, trapped or not — a shop that opens mid-fight
        // has to be able to take the cursor back, and the trap can only give it
        // back if somebody keeps asking.
        self.ui_pointer_wanted = pointer_wanted;
        self.ui_pointer_over = pointer_over;
        if let Some((id, next)) = wheel_target {
            let ent = self.world.entity_with::<Transform>(id);
            if let Some(e) = ent
                && let Some(spec) = self.world.get_mut::<ElementSpec>(e)
                && let Some(sc) = &mut spec.scroll
            {
                sc.offset_x = next[0];
                sc.offset = next[1];
            }
            self.input_scroll = 0.0;
            self.tick_scroll = 0.0;
        }
        // Keyboard / gamepad navigation, before the pointer pass so a pad press
        // and a mouse click land in the same queue in the same order.
        self.ui_navigate(&nav_layers, self.ui_frame_dt);
        let contains = |r: &[f32; 4], p: &[f32; 2]| {
            p[0] >= r[0] && p[1] >= r[1] && p[0] <= r[0] + r[2] && p[1] <= r[1] + r[3]
        };
        // Topmost interactive element under the pointer (per-item design
        // pointer), honoring scroll clips.
        let hit = items.iter().rev().find(|(_, rect, pd, _, clip)| {
            pd.is_some_and(|p| contains(rect, &p) && clip.is_none_or(|c| contains(&c, &p)))
        });
        let hover = hit.map(|(id, ..)| *id);
        // The pointer in the hovered element's own design units — what a drag
        // measures its travel in. Falls back to the last layer solved this
        // frame so a drag that wanders off every element still tracks.
        let hover_pd = hit.and_then(|(_, _, pd, ..)| *pd).or(last_ptr_design);
        if hover != self.ui_hover {
            if let Some(old) = self.ui_hover {
                self.ui_events.push((old, "hoverEnd"));
            }
            if let Some(new) = hover {
                self.ui_events.push((new, "hoverStart"));
            }
            self.ui_hover = hover;
        }
        // A finger that just landed is the UI's if it landed on something
        // interactive (it presses it, here, this frame), and the game's
        // otherwise — see `touch`.
        // A finger on anything inside a scroll view is the UI's too, interactive
        // or not: it may be the start of a pan, and a phone has no wheel.
        let landed = self.touches.pending.take();
        if landed.is_some() && hover.is_none() && scroll_hits.is_empty() && self.ui_edit.is_some() {
            // A finger on the game, not the UI, ends typing in a field: a
            // phone's keyboard goes away. (A click there keeps the focus, as
            // it always has.)
            self.ui_focus_set(None);
        }
        if let Some(id) = landed
            && (hover.is_some() || !scroll_hits.is_empty())
        {
            self.touches.set_ui(id);
            self.track_mouse_button(0, true);
            self.ui_lmb_pressed_evt = false;
            self.ui_lmb_was = true;
            down = true;
            pressed_edge = true;
            // A tap that lifted inside the frame lets go on the next one,
            // still over what it pressed, so it clicks.
            if self.touches.lifted(id) {
                self.track_mouse_button(0, false);
            }
        }
        if pressed_edge {
            self.ui_press_slider = hover.and_then(|h| {
                let e = self.world.entity_with::<Transform>(h)?;
                Some((h, self.world.get::<ElementSpec>(e)?.slider.as_ref()?.value))
            });
        }
        if pressed_edge && let Some(h) = hover {
            self.ui_active = Some(h);
            // Clicking a focusable element focuses it, so a player who reaches
            // for the mouse mid-menu and then goes back to the pad carries on
            // from where they clicked rather than from where the ring was left.
            let focusable = nav_layers.iter().any(|(_, roots, _)| {
                fn has(ns: &[floptle_ui::Node], id: u32) -> bool {
                    ns.iter().any(|n| {
                        (n.id == id && (n.spec.focusable || n.spec.field.is_some()))
                            || has(&n.children, id)
                    })
                }
                has(roots, h)
            });
            if focusable {
                self.ui_focus_set(Some(h));
            } else if landed.is_some() && self.ui_edit.is_some_and(|e| e.id != h) {
                // A finger on something else takes the focus off a text field,
                // as it does on a phone's page: the typing stops, and the
                // on-screen keyboard goes away instead of covering what was
                // tapped. A click keeps the focus, as it always has: a
                // project's own on-screen keyboard, buttons that type into
                // the field, is pressed with the field focused.
                self.ui_focus_set(None);
            }
            self.ui_events.push((h, "pressed"));
            // Clicking inside a field puts the caret where you clicked, not at
            // the end. Anything else and correcting a typo means retyping the
            // rest of the word.
            if self.ui_field_of(h).is_some()
                && let Some((_, rect, Some(pd), ..)) =
                    items.iter().find(|(id, ..)| *id == h).copied()
            {
                self.ui_sync_edit();
                self.ui_caret_at(h, rect, pd[0], self.shift);
            }
        }
        // Dragging inside a field extends the selection, the same gesture that
        // selects text everywhere else.
        if down
            && !pressed_edge
            && let Some(a) = self.ui_active
            && self.ui_field_of(a).is_some()
            && let Some((_, rect, Some(pd), ..)) = items.iter().find(|(id, ..)| *id == a).copied()
        {
            self.ui_caret_at(a, rect, pd[0], true);
        }
        // A grabbed interactive slider follows the pointer while held —
        // even when it wanders off the track (normal drag feel). The pointer is
        // already in the panel's design units (screen or world) from gathering.
        if down
            && self.ui_active.is_some()
            && let Some((id, rect, Some(pd), Some(s), _)) = items
                .iter()
                .find(|(id, ..)| Some(*id) == self.ui_active)
                .copied()
        {
            let axis = match s.dir {
                Dir::Row => 0,
                Dir::Column => 1,
            };
            let mut t = ((pd[axis] - rect[axis]) / rect[axis + 2].max(1e-3)).clamp(0.0, 1.0);
            if s.flip {
                t = 1.0 - t;
            }
            self.ui_slider_to(id, s.min + t * (s.max - s.min));
        }
        // ---- a press that turns into a pan ------------------------------------
        // Inside a pannable scroll view a press on a button or a slider might be
        // the start of a scroll, as on every phone. Once it has travelled past
        // the slop, mostly along an axis the view scrolls, it is one: the
        // element is let go without a click (a slider goes back to where it
        // was) and the content follows the pointer. Mostly across the axis, the
        // element keeps the gesture, so a slider in a list still slides.
        let finger = self.touches.ui_finger.is_some();
        if pressed_edge
            && self.ui_active.is_some()
            && let Some(&(view, max)) = scroll_hits.last()
            && (finger || self.ui_scroll_drags(view))
            && let Some(p) = scroll_ptr
        {
            self.ui_scroll_arm = Some(ScrollArm { view, start: p, max });
        }
        if !down {
            self.ui_scroll_arm = None;
        } else if let Some(arm) = self.ui_scroll_arm
            && let Some(p) = scroll_ptr
        {
            let d = [p[0] - arm.start[0], p[1] - arm.start[1]];
            if d[0].hypot(d[1]) > SCROLL_SLOP {
                self.ui_scroll_arm = None;
                let pans = (arm.max[1] > 0.0 && d[1].abs() >= d[0].abs())
                    || (arm.max[0] > 0.0 && d[0].abs() >= d[1].abs());
                if pans {
                    if let Some(a) = self.ui_active.take() {
                        self.ui_events.push((a, "released"));
                        if let Some((id, was)) = self.ui_press_slider
                            && id == a
                        {
                            self.ui_slider_to(a, was);
                        }
                    }
                    // From where the press began, so the content catches up
                    // with the slop on this same frame.
                    self.ui_scroll_drag = Some((arm.view, arm.start));
                }
            }
        }
        if released_edge && let Some(a) = self.ui_active.take() {
            self.ui_events.push((a, "released"));
            if hover == Some(a) {
                self.ui_events.push((a, "clicked"));
                self.ui_toggle(a);
            }
        }
        // ---- scrollbar drags -------------------------------------------------
        // Grabbing anywhere on the track jumps to that position and keeps
        // tracking, which is what every scrollbar does and what makes a long
        // list usable at all.
        if pressed_edge && let Some(&(bar, ..)) = bar_hits.last() {
            self.ui_scroll_grab = Some(bar);
        }
        if !down {
            self.ui_scroll_grab = None;
            self.ui_scroll_drag = None;
        }
        if let Some(bar) = self.ui_scroll_grab
            && let Some(&(_, view, axis, track, p)) =
                bar_hits.iter().find(|(id, ..)| *id == bar)
        {
            let travel = scroll_hits
                .iter()
                .find(|(id, _)| *id == view)
                .map(|(_, m)| m[axis])
                .unwrap_or(0.0);
            if travel > 0.0 && track[axis + 2] > 0.0 {
                let t = ((p[axis] - track[axis]) / track[axis + 2]).clamp(0.0, 1.0);
                self.ui_set_scroll(view, axis, t * travel);
            }
        }
        // ---- drag the content itself ----------------------------------------
        if pressed_edge
            && self.ui_active.is_none()
            && let Some(&(view, _)) = scroll_hits.last()
            && (finger || self.ui_scroll_drags(view))
            && let Some(p) = scroll_ptr
        {
            self.ui_scroll_drag = Some((view, p));
        }
        if down
            && let Some((view, last)) = self.ui_scroll_drag
            && let Some(p) = scroll_ptr
        {
            let travel = scroll_hits.iter().find(|(id, _)| *id == view).map(|(_, m)| *m);
            if let Some(max) = travel {
                let cur = self
                    .world
                    .entity_with::<Transform>(view)
                    .and_then(|e| self.world.get::<ElementSpec>(e))
                    .and_then(|s| s.scroll)
                    .map(|sc| [sc.offset_x, sc.offset])
                    .unwrap_or([0.0, 0.0]);
                for a in 0..2 {
                    if max[a] > 0.0 {
                        // Content follows the finger: dragging down reveals
                        // what's above, so the offset moves the other way.
                        self.ui_set_scroll(view, a, (cur[a] - (p[a] - last[a])).clamp(0.0, max[a]));
                    }
                }
            }
            self.ui_scroll_drag = Some((view, p));
        }
        if pointer.is_none() && !down {
            self.ui_active = None;
        }
        // ---- drag and drop ---------------------------------------------------
        // The drop target is the last `drop_target` under the pointer rather
        // than the topmost hit: the slot you are aiming at is usually behind
        // the item sitting in it.
        self.ui_drag_report = None;
        let drop_over = drop_hits.last().copied();
        self.ui_drag_step(drop_over, hover, hover_pd, pressed_edge, down);
        // ---- text fields -----------------------------------------------------
        self.ui_edit_text(self.ui_frame_dt);
        // ---- tooltips --------------------------------------------------------
        for (layer, design_vp, placed, delay, ptr) in tip_layers {
            self.ui_tooltips(layer, hover, ptr, design_vp, &placed, delay);
        }
        self.ui_tick_tooltip_timer(hover, self.ui_frame_dt);
        // Publish this frame's solved screen rects for `node:uiRect()` — fed
        // here (right before scripts run) so a script's mouse hit-test uses
        // the panel's actual rendered position.
        self.script_host.set_ui_rects(solved_rects);
        // Each answered ask lands in its view's offsets and goes; one still
        // waiting on its row tries again next frame, for about half a second.
        for (id, ask) in scroll_asks {
            let Some(e) = self.world.entity_with::<Transform>(id) else { continue };
            match scroll_answers.iter().find(|(v, _)| *v == id) {
                Some(&(_, off)) => {
                    if let Some(sc) = self.world.get_mut::<ElementSpec>(e).and_then(|s| s.scroll.as_mut()) {
                        sc.offset_x = off[0];
                        sc.offset = off[1];
                    }
                    self.world.remove::<floptle_ui::ScrollToRequest>(e);
                }
                None if ask.frames >= 30 => {
                    self.world.remove::<floptle_ui::ScrollToRequest>(e);
                }
                None => {
                    if let Some(r) = self.world.get_mut::<floptle_ui::ScrollToRequest>(e) {
                        r.frames += 1;
                    }
                }
            }
        }
        for (id, max) in scroll_travel {
            if let Some(e) = self.world.entity_with::<Transform>(id)
                && self.world.get::<ElementSpec>(e).and_then(|s| s.scroll).is_some_and(|sc| sc.max != max)
                && let Some(sc) = self.world.get_mut::<ElementSpec>(e).and_then(|s| s.scroll.as_mut())
            {
                sc.max = max;
            }
        }
        // …and the focus, so `node.focused` / `ui.focused()` read this frame's
        // truth rather than last frame's.
        self.script_host.set_ui_focus(self.ui_focus);
        self.script_host.set_ui_drag(self.ui_drag_report);
        // …and this frame's interaction events, so `ui.clicked(el)` in an
        // `update` answers about this frame — the same list that dispatches as
        // hooks after the run. Hover and the held element ride along: they are
        // states rather than events, and every screen that asks about one asks
        // about the others.
        self.script_host.set_ui_frame_state(&self.ui_events, self.ui_hover, self.ui_active);
        self.script_host.set_ui_pointer_over(self.ui_pointer_over);
    }

    /// Write one axis of a scroll view's offset.
    fn ui_set_scroll(&mut self, view: u32, axis: usize, value: f32) {
        let ent = self.world.entity_with::<Transform>(view);
        if let Some(e) = ent
            && let Some(spec) = self.world.get_mut::<ElementSpec>(e)
            && let Some(sc) = &mut spec.scroll
        {
            if axis == 0 {
                sc.offset_x = value;
            } else {
                sc.offset = value;
            }
        }
        self.input_scroll = 0.0;
    }

    /// Apply toggle / radio-group behaviour to a clicked element.
    ///
    /// `selected` is already a first-class style state, so this needs no new
    /// look and no new hook — the element simply becomes selected, and the
    /// project's `selected` block says what that means. A group clears its
    /// mates within the same layer, so two screens can reuse a group name.
    fn ui_toggle(&mut self, clicked: u32) {
        let Some(ent) =
            self.world.entity_with::<Transform>(clicked)
        else {
            return;
        };
        let Some(spec) = self.world.get::<ElementSpec>(ent) else { return };
        let group = spec.group.clone();
        let toggle = spec.toggle;
        if group.is_empty() {
            if toggle {
                let now = !spec.selected;
                if let Some(s) = self.world.get_mut::<ElementSpec>(ent) {
                    s.selected = now;
                }
            }
            return;
        }
        // Group-mates: same layer root, same group name.
        let layer = self.ui_layer_of(ent);
        let mates: Vec<Entity> = self
            .world
            .query::<ElementSpec>()
            .filter(|(e, s)| s.group == group && self.ui_layer_of(*e) == layer)
            .map(|(e, _)| e)
            .collect();
        for m in mates {
            if let Some(s) = self.world.get_mut::<ElementSpec>(m) {
                s.selected = m == ent;
            }
        }
    }

    /// The UiLayer entity an element belongs to (walking up `Parent`), so group
    /// names and element-name lookups are scoped to one screen.
    fn ui_layer_of(&self, mut e: Entity) -> Option<Entity> {
        for _ in 0..64 {
            if self.world.get::<UiLayer>(e).is_some() {
                return Some(e);
            }
            e = self.world.get::<Parent>(e)?.0;
        }
        None
    }

    /// Add ⏵ UI: an Empty node carrying the UI components. Elements land
    /// under the selected node (so building a screen is: add a Layer, keep
    /// adding elements inside it).
    pub(crate) fn add_ui_node(&mut self, what: AddUi) {
        let (name, layer, spec): (&str, Option<UiLayer>, Option<ElementSpec>) = match what {
            AddUi::Layer => ("UI Layer", Some(UiLayer::default()), None),
            AddUi::Panel => (
                "Panel",
                None,
                Some(ElementSpec {
                    place: Place::Free { pos: [40.0, 40.0] },
                    size: [Size::Fixed(240.0), Size::Fixed(140.0)],
                    shape: Some(ShapeSpec { fill: [0.12, 0.12, 0.14, 0.85], ..Default::default() }),
                    ..Default::default()
                }),
            ),
            AddUi::Text => (
                "Text",
                None,
                Some(ElementSpec {
                    place: Place::Free { pos: [40.0, 40.0] },
                    text: Some(TextSpec { text: "Text".into(), ..Default::default() }),
                    ..Default::default()
                }),
            ),
            AddUi::Image => (
                "Image",
                None,
                Some(ElementSpec {
                    place: Place::Free { pos: [40.0, 40.0] },
                    size: [Size::Fixed(128.0), Size::Fixed(128.0)],
                    image: Some(ImageSpec::default()),
                    ..Default::default()
                }),
            ),
            AddUi::Button => (
                "Button",
                None,
                Some(ElementSpec {
                    place: Place::Free { pos: [40.0, 40.0] },
                    size: [Size::Fixed(200.0), Size::Fixed(56.0)],
                    shape: Some(ShapeSpec {
                        fill: [0.16, 0.16, 0.19, 0.95],
                        radius: 10.0.into(),
                        ..Default::default()
                    }),
                    text: Some(TextSpec { text: "Button".into(), align: Align::Center, ..Default::default() }),
                    button: true,
                    ..Default::default()
                }),
            ),
            // The track. Its Fill/Handle children are spawned below — they are
            // ordinary elements the designer retextures/moves/resizes freely.
            AddUi::Slider => (
                "Slider",
                None,
                Some(ElementSpec {
                    place: Place::Free { pos: [40.0, 40.0] },
                    size: [Size::Fixed(320.0), Size::Fixed(28.0)],
                    shape: Some(ShapeSpec {
                        fill: [0.13, 0.13, 0.15, 0.9],
                        radius: 8.0.into(),
                        ..Default::default()
                    }),
                    slider: Some(SliderSpec::default()),
                    ..Default::default()
                }),
            ),
            AddUi::Scroll => (
                "Scroll View",
                None,
                Some(ElementSpec {
                    place: Place::Free { pos: [40.0, 40.0] },
                    size: [Size::Fixed(280.0), Size::Fixed(200.0)],
                    shape: Some(ShapeSpec {
                        fill: [0.1, 0.1, 0.12, 0.85],
                        radius: 8.0.into(),
                        ..Default::default()
                    }),
                    scroll: Some(floptle_ui::ScrollSpec::default()),
                    ..Default::default()
                }),
            ),
            AddUi::Field => (
                "Text Field",
                None,
                Some(ElementSpec {
                    place: Place::Free { pos: [40.0, 40.0] },
                    size: [Size::Fixed(280.0), Size::Fixed(48.0)],
                    shape: Some(ShapeSpec {
                        fill: [0.09, 0.09, 0.11, 0.9],
                        radius: 6.0.into(),
                        ..Default::default()
                    }),
                    // Left-aligned with a little breathing room, because that
                    // is what a field is; everything else about the look is a
                    // style away.
                    text: Some(TextSpec { align: Align::Start, ..Default::default() }),
                    field: Some(floptle_ui::FieldSpec {
                        placeholder: "Type here".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            ),
            AddUi::Tooltip => (
                "Tooltip",
                None,
                Some(ElementSpec {
                    place: Place::Free { pos: [0.0, 0.0] },
                    size: [Size::Fit, Size::Fit],
                    stack: Some(floptle_ui::StackCfg { pad: 8.0, ..Default::default() }),
                    shape: Some(ShapeSpec {
                        fill: [0.06, 0.06, 0.08, 0.94],
                        radius: 4.0.into(),
                        ..Default::default()
                    }),
                    text: Some(TextSpec { size: 18.0, ..Default::default() }),
                    tooltip_box: true,
                    // Starts hidden; the engine shows it when something with a
                    // tooltip has been hovered long enough.
                    visible: false,
                    // On top of the screen it annotates, which is the one
                    // thing about a tooltip that is not a matter of taste.
                    order: 1000,
                    ..Default::default()
                }),
            ),
        };
        self.add_node(name, MatterDoc::Empty);
        // add_node selects what it created — attach the components there.
        let Some(&e) = self.selection.first() else { return };
        if let Some(l) = layer {
            self.world.insert(e, l);
        }
        if let Some(s) = spec {
            self.world.insert(e, s);
        }
        if what == AddUi::Slider {
            // Plain-shape parts, no imposed look — swap in your own textures.
            let parts: [(&str, ElementSpec); 2] = [
                (
                    "Fill",
                    ElementSpec {
                        part: Some(SliderPart::Fill),
                        place: Place::Free { pos: [0.0, 0.0] },
                        size: [Size::Pct(1.0), Size::Pct(1.0)],
                        shape: Some(ShapeSpec {
                            fill: [0.85, 0.87, 0.9, 1.0],
                            radius: 8.0.into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ),
                (
                    "Handle",
                    ElementSpec {
                        part: Some(SliderPart::Handle),
                        place: Place::Pin { anchor: Anchor::Left, offset: [0.0, 0.0] },
                        size: [Size::Fixed(16.0), Size::Fixed(36.0)],
                        shape: Some(ShapeSpec {
                            fill: [1.0, 1.0, 1.0, 1.0],
                            radius: 6.0.into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ),
            ];
            for (pname, pspec) in parts {
                let c = self.world.spawn();
                self.world.insert(c, floptle_core::Transform::IDENTITY);
                self.world.insert(c, floptle_core::Name(pname.into()));
                self.world.insert(c, MatterDoc::Empty.to_matter());
                self.world.insert(c, Parent(e));
                self.world.insert(c, pspec);
            }
        }
    }

    /// The Inspector's UI section: shown for nodes carrying UiLayer and/or
    /// ElementSpec. Returns true when something changed (undo coalescing).
    #[allow(clippy::too_many_arguments)] // an Inspector section needs the project's context
    #[cfg(feature = "editor-ui")]
    pub(crate) fn ui_inspector(
        world: &mut floptle_core::World,
        e: Entity,
        ui: &mut egui::Ui,
        asset_tree: &[crate::assets::AssetEntry],
        project_root: &std::path::Path,
        texture_settings: &std::collections::HashMap<String, crate::assets::TexSetting>,
        ui_flsl_cache: &crate::shaders::UiFlslCache,
        styles: &floptle_ui::StyleSheet,
    ) -> bool {
        let changed = ui_layer_inspector(world, e, ui);
        let Some(mut spec) = world.get::<ElementSpec>(e).cloned() else {
            return changed;
        };
        let mut c = false;
        ui.separator();
        ui.label("▭ UI Element");
        c |= spec_layout_ui(ui, e, &mut spec);
        c |= spec_interaction_ui(ui, &mut spec);
        c |= spec_look_ui(ui, e, &mut spec, styles);
        c |= spec_shape_ui(ui, &mut spec);
        c |= spec_text_ui(ui, e, &mut spec, asset_tree, project_root);
        c |= spec_image_ui(ui, e, &mut spec, asset_tree, project_root, texture_settings);
        c |= spec_slider_ui(ui, e, &mut spec, world);
        c |= spec_effect_ui(ui, e, &mut spec, asset_tree, project_root, ui_flsl_cache);
        c |= spec_clip_ui(ui, e, &mut spec, world);
        if c {
            world.insert(e, spec);
        }
        changed || c
    }
}

/// The 🖼 UI Layer section: space, scale mode, canvas size, and the layer
/// switches. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn ui_layer_inspector(world: &mut floptle_core::World, e: Entity, ui: &mut egui::Ui) -> bool {
    let mut changed = false;
        if let Some(mut layer) = world.get::<UiLayer>(e).copied() {
            use floptle_ui::{UiScaleMode, UiSpace};
            ui.separator();
            ui.label("🖼 UI Layer");
            // ---- screen vs world space ----------------------------------
            ui.horizontal(|ui| {
                ui.label("space");
                egui::ComboBox::from_id_salt(("ui_space", e))
                    .selected_text(match layer.space {
                        UiSpace::Screen => "Screen",
                        UiSpace::World => "World",
                    })
                    .show_ui(ui, |ui| {
                        changed |= ui
                            .selectable_value(&mut layer.space, UiSpace::Screen, "Screen")
                            .on_hover_text("a flat overlay that fills the window (HUD, menus)")
                            .changed();
                        changed |= ui
                            .selectable_value(&mut layer.space, UiSpace::World, "World")
                            .on_hover_text(
                                "a flat panel inside the 3D world at this node's transform \
                                 (diegetic screens, in-world signage) — move/rotate the node \
                                 to place it, scale it with 'canvas size' below",
                            )
                            .changed();
                    });
            });
            ui.small(match layer.space {
                UiSpace::Screen => "screen-space overlay — in game it fills the window",
                UiSpace::World => "world-space panel — lives in the scene at this node",
            });
            ui.horizontal(|ui| {
                changed |= ui
                    .checkbox(&mut layer.enabled, "enabled")
                    .on_hover_text("master switch: an off layer draws nothing")
                    .changed();
                ui.label("z");
                changed |= ui
                    .add(egui::DragValue::new(&mut layer.z))
                    .on_hover_text("layers draw lowest z first")
                    .changed();
            });
            // ---- canvas scaler: how design units map to the window ----------
            ui.horizontal(|ui| {
                ui.label("scale mode");
                let (label, tip) = match layer.scale_mode {
                    UiScaleMode::MatchHeight => ("match height", "reference height spans the window height; width follows the aspect (the classic default)"),
                    UiScaleMode::MatchWidth => ("match width", "reference width spans the window width; height follows the aspect"),
                    UiScaleMode::Blend => ("blend W/H", "blend match-width and match-height by the slider below — the responsive middle ground"),
                    UiScaleMode::Expand => ("expand (fit)", "fit the whole reference INSIDE the window — never crops, may leave margins"),
                    UiScaleMode::Shrink => ("shrink (fill)", "fill the window with the reference — no margins, may crop the edges"),
                    UiScaleMode::ConstantPixels => ("constant px", "1 design unit = 1 pixel; the UI never rescales with the window"),
                };
                egui::ComboBox::from_id_salt(("ui_scale_mode", e))
                    .selected_text(label)
                    .show_ui(ui, |ui| {
                        for (v, l, t) in [
                            (UiScaleMode::MatchHeight, "match height", "reference height spans the window height; width follows the aspect (the classic default)"),
                            (UiScaleMode::MatchWidth, "match width", "reference width spans the window width; height follows the aspect"),
                            (UiScaleMode::Blend, "blend W/H", "blend match-width and match-height by the slider below"),
                            (UiScaleMode::Expand, "expand (fit)", "fit the whole reference INSIDE the window — never crops, may leave margins"),
                            (UiScaleMode::Shrink, "shrink (fill)", "fill the window with the reference — no margins, may crop"),
                            (UiScaleMode::ConstantPixels, "constant px", "1 design unit = 1 pixel; never rescales"),
                        ] {
                            changed |= ui.selectable_value(&mut layer.scale_mode, v, l).on_hover_text(t).changed();
                        }
                    })
                    .response
                    .on_hover_text(tip);
            });
            ui.horizontal(|ui| {
                ui.label("reference");
                changed |= ui
                    .add(egui::DragValue::new(&mut layer.reference_width).range(100.0..=8192.0).prefix("W "))
                    .on_hover_text("reference WIDTH in design units — the width you author against (used by every mode except match-height)")
                    .changed();
                changed |= ui
                    .add(egui::DragValue::new(&mut layer.design_height).range(100.0..=4320.0).prefix("H "))
                    .on_hover_text("reference HEIGHT in design units — the height you author against. Element positions/sizes are in these units.")
                    .changed();
            });
            ui.horizontal(|ui| {
                ui.label("pixel scale");
                changed |= ui
                    .checkbox(&mut layer.pixel_scale, "whole pixels")
                    .on_hover_text(
                        "snap the canvas scale to a WHOLE number of pixels per design unit. \
                         For pixel art: a fractional scale resamples the font off its own \
                         grid, so the same HUD reads crisp at one window size and mushy at \
                         another. The leftover becomes margin, so nothing moves off its edge.",
                    )
                    .changed();
            });
            ui.horizontal(|ui| {
                ui.label("text snap");
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut layer.text_snap)
                            .range(0.0..=64.0)
                            .speed(1.0)
                            .custom_formatter(|v, _| {
                                if v < 1.0 { "off".into() } else { format!("{v:.0} px") }
                            }),
                    )
                    .on_hover_text(
                        "round every rasterized text size to a whole multiple of this many \
                         SCREEN PIXELS. For a pixel font whose art is a grid: a cell only \
                         looks like a pixel when it lands on a whole one, and `text size × \
                         layer scale` almost never does — 24 design units at a 1.7389 scale \
                         is 41.7 px, so a ten-cell em is 4.17 pixels per cell and every stem \
                         is softened by a different fraction. Set it to the cells in an em \
                         (10 for a tenth-of-an-em grid). Nothing is mispositioned when this \
                         is off; the distortion is inside each glyph, which is why it reads \
                         as bad spacing.",
                    )
                    .changed();
            });
            if layer.scale_mode == UiScaleMode::Blend {
                ui.horizontal(|ui| {
                    ui.label("match");
                    changed |= ui
                        .add(egui::Slider::new(&mut layer.match_wh, 0.0..=1.0).text("W↔H"))
                        .on_hover_text("0 = match width, 1 = match height, 0.5 = balance both")
                        .changed();
                });
            }
            ui.horizontal(|ui| {
                ui.label("canvas size");
                changed |= ui
                    .add(
                        egui::Slider::new(&mut layer.canvas_scale, 0.001..=0.1)
                            .logarithmic(true),
                    )
                    .on_hover_text(if layer.is_world() {
                        "how big this world panel stands in the scene (world units per \
                         design unit). Move/rotate the node to place it."
                    } else {
                        "size of the Scene-view authoring hologram (world units per design \
                         unit). Screen-space gameplay is unaffected; switch 'space' to World \
                         to make this the real in-game size."
                    })
                    .changed();
            });
            // Navigation feel + tooltip dwell, per layer — a fast action menu
            // and a long settings list genuinely want different numbers, and
            // guessing one for both is how a menu ends up feeling wrong
            // without anyone being able to say why.
            ui.horizontal(|ui| {
                ui.label("nav hold").on_hover_text(
                    "seconds a direction is held before it starts repeating, then seconds \
                     between repeats",
                );
                changed |= ui
                    .add(egui::DragValue::new(&mut layer.nav_delay).speed(0.01).range(0.0..=2.0).prefix("wait "))
                    .changed();
                changed |= ui
                    .add(egui::DragValue::new(&mut layer.nav_repeat).speed(0.01).range(0.01..=1.0).prefix("every "))
                    .changed();
                changed |= ui
                    .checkbox(&mut layer.nav_wrap, "wrap")
                    .on_hover_text(
                        "running off the end comes back on the other side. Right for a short \
                         menu, wrong for a long inventory — which is why it asks.",
                    )
                    .changed();
            });
            ui.horizontal(|ui| {
                ui.label("tooltip delay").on_hover_text(
                    "seconds of hovering before this layer's tooltip element appears",
                );
                changed |= ui
                    .add(egui::DragValue::new(&mut layer.tooltip_delay).speed(0.02).range(0.0..=5.0).suffix(" s"))
                    .changed();
            });
            if changed {
                world.insert(e, layer);
            }
        }
    changed
}

/// Placement, size, and the min/max clamps. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_layout_ui(ui: &mut egui::Ui, e: Entity, spec: &mut ElementSpec) -> bool {
    let mut c = false;
    // --- placement (Free / Pin / Stretch) ---
    ui.horizontal(|ui| {
        ui.label("placement");
        let cur = match spec.place {
            Place::Free { .. } => "free",
            Place::Pin { .. } => "pin",
            Place::Stretch { .. } => "stretch",
        };
        egui::ComboBox::from_id_salt(("ui_place_mode", e.index()))
            .selected_text(cur)
            .show_ui(ui, |ui| {
                if ui.selectable_label(cur == "free", "free").on_hover_text("a fixed position from the parent's top-left").clicked()
                    && !matches!(spec.place, Place::Free { .. }) {
                    spec.place = Place::Free { pos: [40.0, 40.0] };
                    c = true;
                }
                if ui.selectable_label(cur == "pin", "pin").on_hover_text("stick to one of 9 parent points + an offset (HUD corners)").clicked()
                    && !matches!(spec.place, Place::Pin { .. }) {
                    spec.place = Place::Pin { anchor: Anchor::TopLeft, offset: [0.0, 0.0] };
                    c = true;
                }
                if ui.selectable_label(cur == "stretch", "stretch").on_hover_text("anchor to a box between two parent fractions and STRETCH with it — the responsive mode").clicked()
                    && !matches!(spec.place, Place::Stretch { .. }) {
                    spec.place = Place::fill(16.0);
                    c = true;
                }
            });
    });
    // Stretch quick-presets: the shapes designers actually reach for.
    if matches!(spec.place, Place::Stretch { .. }) {
        ui.horizontal(|ui| {
            ui.small("fill:");
            let presets: [(&str, [f32; 2], [f32; 2]); 5] = [
                ("all", [0.0, 0.0], [1.0, 1.0]),
                ("top", [0.0, 0.0], [1.0, 0.0]),
                ("bottom", [0.0, 1.0], [1.0, 1.0]),
                ("left", [0.0, 0.0], [0.0, 1.0]),
                ("right", [1.0, 0.0], [1.0, 1.0]),
            ];
            for (lbl, mn, mx) in presets {
                if ui.small_button(lbl).clicked()
                    && let Place::Stretch { min, max, .. } = &mut spec.place {
                    *min = mn;
                    *max = mx;
                    c = true;
                }
            }
        });
    }
    match &mut spec.place {
        Place::Free { pos } => {
            ui.horizontal(|ui| {
                ui.label("pos");
                c |= ui.add(egui::DragValue::new(&mut pos[0]).speed(1.0)).changed();
                c |= ui.add(egui::DragValue::new(&mut pos[1]).speed(1.0)).changed();
            });
        }
        Place::Stretch { min, max, margin } => {
            ui.horizontal(|ui| {
                ui.label("anchor min");
                c |= ui.add(egui::DragValue::new(&mut min[0]).speed(0.01).range(0.0..=1.0).prefix("x ")).changed();
                c |= ui.add(egui::DragValue::new(&mut min[1]).speed(0.01).range(0.0..=1.0).prefix("y ")).changed();
            });
            ui.horizontal(|ui| {
                ui.label("anchor max");
                c |= ui.add(egui::DragValue::new(&mut max[0]).speed(0.01).range(0.0..=1.0).prefix("x ")).changed();
                c |= ui.add(egui::DragValue::new(&mut max[1]).speed(0.01).range(0.0..=1.0).prefix("y ")).changed();
            });
            ui.horizontal(|ui| {
                ui.label("margin");
                c |= ui.add(egui::DragValue::new(&mut margin[0]).speed(1.0).prefix("L ")).changed();
                c |= ui.add(egui::DragValue::new(&mut margin[1]).speed(1.0).prefix("T ")).changed();
                c |= ui.add(egui::DragValue::new(&mut margin[2]).speed(1.0).prefix("R ")).changed();
                c |= ui.add(egui::DragValue::new(&mut margin[3]).speed(1.0).prefix("B ")).changed();
            });
            ui.small("axes where max>min stretch (size ignored there); equal = a point anchor keeping its size");
        }
        Place::Pin { anchor, offset } => {
            ui.horizontal(|ui| {
                ui.label("anchor");
                egui::ComboBox::from_id_salt(("ui_anchor", e.index()))
                    .selected_text(format!("{anchor:?}"))
                    .show_ui(ui, |ui| {
                        for a in [
                            Anchor::TopLeft, Anchor::Top, Anchor::TopRight,
                            Anchor::Left, Anchor::Center, Anchor::Right,
                            Anchor::BottomLeft, Anchor::Bottom, Anchor::BottomRight,
                        ] {
                            c |= ui.selectable_value(anchor, a, format!("{a:?}")).changed();
                        }
                    });
            });
            ui.horizontal(|ui| {
                ui.label("offset");
                c |= ui.add(egui::DragValue::new(&mut offset[0]).speed(1.0)).changed();
                c |= ui.add(egui::DragValue::new(&mut offset[1]).speed(1.0)).changed();
            });
        }
    }
    // --- size (Fixed/Pct simplified to a number + % toggle; Fit/Grow via menu) ---
    for (axis, label) in [(0usize, "width"), (1usize, "height")] {
        ui.horizontal(|ui| {
            ui.label(label);
            let current = spec.size[axis];
            let kind = match current {
                Size::Fixed(_) => "px",
                Size::Pct(_) => "%",
                Size::Fit => "fit",
                Size::Grow(_) => "grow",
            };
            egui::ComboBox::from_id_salt(("ui_size", e.index(), axis))
                .selected_text(kind)
                .width(56.0)
                .show_ui(ui, |ui| {
                    for (k, v) in [
                        ("px", Size::Fixed(100.0)),
                        ("%", Size::Pct(0.5)),
                        ("fit", Size::Fit),
                        ("grow", Size::Grow(1.0)),
                    ] {
                        if ui.selectable_label(kind == k, k).clicked()
                            && std::mem::discriminant(&spec.size[axis])
                                != std::mem::discriminant(&v)
                        {
                            spec.size[axis] = v;
                            c = true;
                        }
                    }
                });
            match &mut spec.size[axis] {
                Size::Fixed(v) => c |= ui.add(egui::DragValue::new(v).speed(1.0)).changed(),
                Size::Pct(v) => {
                    c |= ui.add(egui::DragValue::new(v).speed(0.01).range(0.0..=1.0)).changed()
                }
                Size::Grow(v) => c |= ui.add(egui::DragValue::new(v).speed(0.1)).changed(),
                Size::Fit => {}
            }
        });
    }
    // --- min/max size clamps (0 = unbounded) ---
    ui.horizontal(|ui| {
        ui.label("min size").on_hover_text("floor on the resolved size (design units, 0 = none) — keeps %/fit/stretch from collapsing");
        c |= ui.add(egui::DragValue::new(&mut spec.min_size[0]).speed(1.0).range(0.0..=8192.0).prefix("W ")).changed();
        c |= ui.add(egui::DragValue::new(&mut spec.min_size[1]).speed(1.0).range(0.0..=8192.0).prefix("H ")).changed();
    });
    ui.horizontal(|ui| {
        ui.label("max size").on_hover_text("cap on the resolved size (design units, 0 = none) — keeps it from ballooning on huge/ultrawide screens");
        c |= ui.add(egui::DragValue::new(&mut spec.max_size[0]).speed(1.0).range(0.0..=8192.0).prefix("W ")).changed();
        c |= ui.add(egui::DragValue::new(&mut spec.max_size[1]).speed(1.0).range(0.0..=8192.0).prefix("H ")).changed();
    });
    ui.horizontal(|ui| {
        c |= ui
            .checkbox(&mut spec.toggle, "toggle")
            .on_hover_text(
                "clicking flips `selected` — a checkbox, a mute button, a filter chip. \
                 What ON looks like is your style's `selected` block.",
            )
            .changed();
        ui.label("group").on_hover_text(
            "radio behaviour: clicking selects this and deselects everything else with \
             the same group name in this layer. Tabs, difficulty pickers, weapon slots. \
             Empty = not a group.",
        );
        c |= ui.text_edit_singleline(&mut spec.group).changed();
    });
    ui.horizontal(|ui| {
        c |= ui
            .checkbox(&mut spec.focusable, "focusable")
            .on_hover_text(
                "reachable by keyboard and gamepad: a direction press can move the focus \
                 here, and a submit press fires this element's `clicked` hook. What focus \
                 LOOKS like is your style's `focus` block — the engine draws no ring.",
            )
            .changed();
        if spec.focusable {
            let has_nav = spec.nav.is_some();
            if ui
                .selectable_label(has_nav, "nav ⏵")
                .on_hover_text(
                    "name the element each direction goes to, when the geometry gets it \
                     wrong (a grid that wraps, a Back button reachable from anywhere). \
                     Blank = work it out from the solved rects.",
                )
                .clicked()
            {
                spec.nav = if has_nav { None } else { Some(Default::default()) };
                c = true;
            }
        }
    });
    if spec.focusable && let Some(nav) = spec.nav.as_mut() {
        ui.indent("ui_nav", |ui| {
            for (label, field) in [
                ("up", &mut nav.up),
                ("down", &mut nav.down),
                ("left", &mut nav.left),
                ("right", &mut nav.right),
            ] {
                ui.horizontal(|ui| {
                    ui.label(label);
                    c |= ui.text_edit_singleline(field).changed();
                });
            }
        });
    }
    c
}

/// Drag and drop, the repeater, and the tooltip. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_interaction_ui(ui: &mut egui::Ui, spec: &mut ElementSpec) -> bool {
    let mut c = false;
    // --- drag & drop -----------------------------------------------------
    ui.horizontal(|ui| {
        c |= ui
            .checkbox(&mut spec.draggable, "draggable")
            .on_hover_text(
                "can be picked up: fires `dragStart` / `dragMove` / `dropped` (or \
                 `dragCancel`). The engine does NOT move it and draws no ghost — what a \
                 drag looks like is your script's, because a card that tilts and an item \
                 that snaps to a grid are both drags.",
            )
            .changed();
        c |= ui
            .checkbox(&mut spec.drop_target, "drop target")
            .on_hover_text(
                "can receive one: `dragEnter` / `dragOver` / `dragLeave` / `dropped`. \
                 Read `ui.dragging()` in the hook to see what arrived.",
            )
            .changed();
    });
    // --- repeater --------------------------------------------------------
    let mut has_rep = spec.repeater.is_some();
    if ui
        .checkbox(&mut has_rep, "repeat a row")
        .on_hover_text(
            "keep this element's children matching `count`, one copy of a prefab each. \
             The engine spawns and destroys only the difference, so a list that gains \
             a row keeps the others' state. Rows read `node.index`. Runs during Play.",
        )
        .changed()
    {
        spec.repeater = has_rep.then(floptle_ui::RepeatSpec::default);
        c = true;
    }
    if let Some(r) = &mut spec.repeater {
        ui.indent("ui_repeat", |ui| {
            ui.horizontal(|ui| {
                ui.label("row prefab").on_hover_text("the same name `spawn()` takes");
                c |= ui.text_edit_singleline(&mut r.template).changed();
            });
            ui.horizontal(|ui| {
                ui.label("count").on_hover_text(
                    "usually driven from Lua — `ui.bind(list, \"count\", function() \
                     return #items end)`",
                );
                c |= ui.add(egui::DragValue::new(&mut r.count).speed(0.2).range(0..=4096)).changed();
            });
        });
    }
    // --- tooltip ---------------------------------------------------------
    ui.horizontal(|ui| {
        ui.label("tooltip").on_hover_text(
            "shown after a moment's hover, in this layer's tooltip element. Empty = none.",
        );
        c |= ui.text_edit_singleline(&mut spec.tooltip).changed();
    });
    c |= ui
        .checkbox(&mut spec.tooltip_box, "is this layer's tooltip")
        .on_hover_text(
            "this element IS the tooltip: the engine hides it when nothing is hovered, \
             writes the hovered element's text into its first label, and moves it to \
             follow the pointer. What it looks like is entirely yours.",
        )
        .changed();
    ui.horizontal(|ui| {
        ui.label("depth").on_hover_text(
            "sort key among siblings — lower draws first (further back), and inside a stack \
             lower comes first in the flow. Ties keep scene order. The ◫ UI tab's outline \
             drag writes this.",
        );
        c |= ui.add(egui::DragValue::new(&mut spec.order).speed(0.2)).changed();
    });
    ui.horizontal(|ui| {
        c |= ui.checkbox(&mut spec.visible, "visible").changed();
        ui.label("opacity");
        c |= ui
            .add(egui::Slider::new(&mut spec.opacity, 0.0..=1.0))
            .on_hover_text("multiplies this element AND its children — fade a whole menu with one number")
            .changed();
    });
    ui.horizontal(|ui| {
        ui.label("group tint")
            .on_hover_text("multiplies every colour in this subtree — damage flashes, disabled washes");
        c |= crate::eyedropper::rgba_unmultiplied(ui, &mut spec.tint).changed();
        if spec.tint != [1.0; 4] && ui.small_button("reset").clicked() {
            spec.tint = [1.0; 4];
            c = true;
        }
    });
    c
}

/// The visual transform, the style sheet entry, and the stack flow. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_look_ui(ui: &mut egui::Ui, e: Entity, spec: &mut ElementSpec, styles: &floptle_ui::StyleSheet) -> bool {
    let mut c = false;
    // --- transform (visual only — layout never sees it) ---
    ui.horizontal(|ui| {
        ui.label("rotate");
        c |= ui
            .add(egui::DragValue::new(&mut spec.rotation).speed(0.5).suffix("°"))
            .changed();
        ui.label("scale");
        c |= ui
            .add(egui::DragValue::new(&mut spec.scale[0]).speed(0.01).range(0.01..=8.0).prefix("x "))
            .changed();
        c |= ui
            .add(egui::DragValue::new(&mut spec.scale[1]).speed(0.01).range(0.01..=8.0).prefix("y "))
            .changed();
    })
    .response
    .on_hover_text(
        "visual only — the element keeps its layout rect, so a hover pop or a press dip \
         can never shove its siblings around",
    );
    if spec.rotation != 0.0 || spec.scale != [1.0, 1.0] {
        ui.horizontal(|ui| {
            ui.label("  pivot");
            c |= ui
                .add(egui::DragValue::new(&mut spec.pivot[0]).speed(0.01).range(-2.0..=3.0).prefix("x "))
                .changed();
            c |= ui
                .add(egui::DragValue::new(&mut spec.pivot[1]).speed(0.01).range(-2.0..=3.0).prefix("y "))
                .changed();
            if ui.small_button("reset").clicked() {
                spec.rotation = 0.0;
                spec.scale = [1.0, 1.0];
                spec.pivot = [0.5, 0.5];
                c = true;
            }
        })
        .response
        .on_hover_text("fraction of the element's own rect — 0.5, 0.5 is its centre");
    }
    c |= ui
        .checkbox(&mut spec.button, "button (clickable)")
        .on_hover_text(
            "the pointer can hover/press/click this element — its scripts get hoverStart / hoverEnd / pressed / released / clicked hooks.",
        )
        .changed();
    ui.horizontal(|ui| {
        c |= ui
            .checkbox(&mut spec.disabled, "disabled")
            .on_hover_text("stops responding and picks the style's `disabled` block")
            .changed();
        c |= ui
            .checkbox(&mut spec.selected, "selected")
            .on_hover_text("\"this is the current one\" — a menu cursor, a chosen tab")
            .changed();
    });
    // --- style (at most one; the element's own properties still win) ---
    ui.horizontal(|ui| {
        ui.label("style");
        let current = if spec.style.is_empty() { "(none)" } else { spec.style.as_str() };
        egui::ComboBox::from_id_salt(("ui_style_pick", e.index()))
            .selected_text(current)
            .width(180.0)
            .show_ui(ui, |ui| {
                let mut none = String::new();
                if ui.selectable_value(&mut none, String::new(), "(none)").clicked() {
                    spec.style.clear();
                    c = true;
                }
                for name in styles.styles.keys() {
                    if ui.selectable_label(&spec.style == name, name).clicked() {
                        spec.style = name.clone();
                        c = true;
                    }
                }
            });
        if !spec.style.is_empty() && styles.get(&spec.style).is_none() {
            ui.colored_label(egui::Color32::from_rgb(255, 140, 90), "⚠ missing")
                .on_hover_text(
                    "no style by that name in any .uistyle.ron — the element keeps \
                     its authored look",
                );
        }
    })
    .response
    .on_hover_text(
        "one named style from the project's .uistyle.ron files. Whatever the style \
         doesn't set stays exactly as authored here — no cascade, no specificity.",
    );
    if styles.styles.is_empty() {
        ui.small("no .uistyle.ron in this project yet — styles are how hover/pressed stop being per-button Lua");
    }
    // --- stack (opt-in flow) ---
    let mut has_stack = spec.stack.is_some();
    if ui
        .checkbox(&mut has_stack, "stack children")
        .on_hover_text("opt-in auto-layout: children flow in a row/column with gap + padding")
        .changed()
    {
        spec.stack = has_stack.then(StackCfg::default);
        c = true;
    }
    if let Some(s) = &mut spec.stack {
        ui.horizontal(|ui| {
            c |= ui.selectable_value(&mut s.dir, Dir::Row, "row").changed();
            c |= ui.selectable_value(&mut s.dir, Dir::Column, "column").changed();
            ui.label("gap");
            c |= ui.add(egui::DragValue::new(&mut s.gap).speed(0.5)).changed();
            ui.label("pad");
            c |= ui.add(egui::DragValue::new(&mut s.pad).speed(0.5)).changed();
        });
        ui.horizontal(|ui| {
            ui.label("align");
            for (v, l) in [(Align::Start, "start"), (Align::Center, "center"), (Align::End, "end"), (Align::Stretch, "stretch")] {
                c |= ui.selectable_value(&mut s.align, v, l).changed();
            }
        });
        ui.horizontal(|ui| {
            ui.label("justify");
            for (v, l) in [(Justify::Start, "start"), (Justify::Center, "center"), (Justify::End, "end"), (Justify::SpaceBetween, "between")] {
                c |= ui.selectable_value(&mut s.justify, v, l).changed();
            }
        });
        c |= crate::responsive::check(ui, &mut s.wrap, "wrap onto new lines")
            .on_hover_text(
                "children that do not fit start a new line, gap apart — a row of tiles \
                 becomes a grid whose column count follows this element's width",
            )
            .changed();
    }
    c
}

/// The shape: fill, border, corner radius, and shadow. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_shape_ui(ui: &mut egui::Ui, spec: &mut ElementSpec) -> bool {
    let mut c = false;
    // --- shape ---
    let mut has = spec.shape.is_some();
    if ui.checkbox(&mut has, "shape").changed() {
        spec.shape = has.then(ShapeSpec::default);
        c = true;
    }
    if let Some(s) = &mut spec.shape {
        ui.horizontal(|ui| {
            ui.label("fill");
            c |= crate::eyedropper::rgba_unmultiplied(ui, &mut s.fill).changed();
            // A gradient is one checkbox away from any flat fill, because
            // "this panel reads as a slab" should be a ten-second fix and
            // not a reason to go write a `stage ui` shader.
            let mut on = s.gradient.is_some();
            if ui
                .checkbox(&mut on, "gradient")
                .on_hover_text("fade this fill into a second colour")
                .changed()
            {
                s.gradient = on.then(|| floptle_ui::Gradient {
                    // Start from the fill, darkened: the element keeps the
                    // look it already had at one end, so ticking the box
                    // never throws away what you had.
                    to: [s.fill[0] * 0.55, s.fill[1] * 0.55, s.fill[2] * 0.55, s.fill[3]],
                    ..Default::default()
                });
                c = true;
            }
        });
        if let Some(g) = &mut s.gradient {
            ui.horizontal(|ui| {
                ui.label("  to");
                c |= crate::eyedropper::rgba_unmultiplied(ui, &mut g.to).changed();
                egui::ComboBox::from_id_salt("ui_grad_kind")
                    .selected_text(match g.kind {
                        floptle_ui::GradientKind::Linear => "linear",
                        floptle_ui::GradientKind::Radial => "radial",
                        floptle_ui::GradientKind::Angular => "angular",
                    })
                    .show_ui(ui, |ui| {
                        for (k, label) in [
                            (floptle_ui::GradientKind::Linear, "linear"),
                            (floptle_ui::GradientKind::Radial, "radial"),
                            (floptle_ui::GradientKind::Angular, "angular"),
                        ] {
                            c |= ui.selectable_value(&mut g.kind, k, label).changed();
                        }
                    });
            });
            ui.horizontal(|ui| {
                ui.label("  angle");
                c |= ui
                    .add(egui::DragValue::new(&mut g.angle).speed(1.0).suffix("°"))
                    .changed();
                ui.label("mid");
                c |= ui
                    .add(egui::DragValue::new(&mut g.mid).speed(0.01).range(0.0..=1.0))
                    .on_hover_text("where the two colours meet")
                    .changed();
                if g.kind == floptle_ui::GradientKind::Radial {
                    ui.label("extent");
                    c |= ui
                        .add(egui::DragValue::new(&mut g.radius).speed(0.02).range(0.01..=4.0))
                        .changed();
                }
            });
        }
        c |= quad_row(ui, "radius", &mut s.radius.0, ["TL", "TR", "BR", "BL"], 512.0, "ui_r");
        ui.horizontal(|ui| {
            ui.label("border colour");
            c |= crate::eyedropper::rgba_unmultiplied(ui, &mut s.border_color).changed();
        });
        c |= quad_row(ui, "border", &mut s.border.0, ["L", "T", "R", "B"], 64.0, "ui_b");
        // Soft shadow — behind the rect, or inside it.
        let mut has_shadow = s.shadow.is_some();
        if ui
            .checkbox(&mut has_shadow, "shadow")
            .on_hover_text("a soft shadow behind the panel (or inside it, for a recess)")
            .changed()
        {
            s.shadow = has_shadow.then(floptle_ui::ShadowSpec::default);
            c = true;
        }
        if let Some(sh) = &mut s.shadow {
            ui.horizontal(|ui| {
                ui.label("  color");
                c |= crate::eyedropper::rgba_unmultiplied(ui, &mut sh.color).changed();
                ui.label("blur");
                c |= ui.add(egui::DragValue::new(&mut sh.blur).speed(0.5).range(0.0..=128.0)).changed();
                c |= ui
                    .checkbox(&mut sh.inset, "inset")
                    .on_hover_text("draw it inside the shape — a recessed well")
                    .changed();
            });
            ui.horizontal(|ui| {
                ui.label("  offset");
                c |= ui.add(egui::DragValue::new(&mut sh.offset[0]).speed(0.5).prefix("x ")).changed();
                c |= ui.add(egui::DragValue::new(&mut sh.offset[1]).speed(0.5).prefix("y ")).changed();
                ui.label("spread");
                c |= ui.add(egui::DragValue::new(&mut sh.spread).speed(0.5).range(0.0..=128.0)).changed();
            });
        }
        // Glow — light spilling out from under the element.
        let mut has_glow = s.glow.is_some();
        if ui
            .checkbox(&mut has_glow, "glow")
            .on_hover_text("an additive bloom around the element")
            .changed()
        {
            s.glow = has_glow.then(floptle_ui::GlowSpec::default);
            c = true;
        }
        if let Some(g) = &mut s.glow {
            ui.horizontal(|ui| {
                ui.label("  color");
                c |= crate::eyedropper::rgba_unmultiplied(ui, &mut g.color).changed();
                ui.label("radius");
                c |= ui.add(egui::DragValue::new(&mut g.radius).speed(0.5).range(0.0..=128.0)).changed();
                ui.label("spread");
                c |= ui.add(egui::DragValue::new(&mut g.spread).speed(0.5).range(0.0..=128.0)).changed();
            });
        }
        // Grain — the cheapest thing on this panel, and often the one that
        // stops a screen looking machine-made.
        let mut has_grain = s.grain.is_some();
        if ui
            .checkbox(&mut has_grain, "grain")
            .on_hover_text("a little noise over the fill — kills the plastic look")
            .changed()
        {
            s.grain = has_grain.then(floptle_ui::GrainSpec::default);
            c = true;
        }
        if let Some(g) = &mut s.grain {
            ui.horizontal(|ui| {
                ui.label("  amount");
                c |= ui
                    .add(egui::DragValue::new(&mut g.amount).speed(0.005).range(0.0..=1.0))
                    .changed();
                ui.label("cell");
                c |= ui
                    .add(egui::DragValue::new(&mut g.scale).speed(0.1).range(1.0..=32.0))
                    .on_hover_text("noise cell size in px — higher is chunkier")
                    .changed();
            });
        }
        ui.horizontal(|ui| {
            ui.label("blend");
            egui::ComboBox::from_id_salt("ui_blend")
                .selected_text(s.blend.label())
                .show_ui(ui, |ui| {
                    for b in floptle_ui::Blend::ALL {
                        c |= ui.selectable_value(&mut s.blend, b, b.label()).changed();
                    }
                });
        });
    }
    c
}

/// The text and, under it, the text field. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_text_ui(ui: &mut egui::Ui, e: Entity, spec: &mut ElementSpec, asset_tree: &[crate::assets::AssetEntry], project_root: &std::path::Path) -> bool {
    let mut c = false;
    // --- text ---
    let mut has = spec.text.is_some();
    if ui.checkbox(&mut has, "text").changed() {
        spec.text = has.then(TextSpec::default);
        c = true;
    }
    if let Some(t) = &mut spec.text {
        c |= ui.text_edit_singleline(&mut t.text).changed();
        ui.horizontal(|ui| {
            ui.label("size");
            ui.add_enabled_ui(!t.fit, |ui| {
                c |= ui
                    .add(egui::DragValue::new(&mut t.size).speed(0.5).range(4.0..=256.0))
                    .changed();
            });
            c |= ui
                .checkbox(&mut t.fit, "fit")
                .on_hover_text(
                    "dynamic sizing: the text scales to fill the element's rect (largest size that fits) — size is ignored",
                )
                .changed();
            c |= crate::eyedropper::rgba_unmultiplied(ui, &mut t.color).changed();
        });
        ui.horizontal(|ui| {
            for (v, l) in [(Align::Start, "left"), (Align::Center, "center"), (Align::End, "right")] {
                c |= ui.selectable_value(&mut t.align, v, l).changed();
            }
            ui.separator();
            for (v, l) in [(Align::Start, "top"), (Align::Center, "middle"), (Align::End, "bottom")] {
                c |= ui.selectable_value(&mut t.valign, v, l).changed();
            }
        });
        ui.horizontal(|ui| {
            ui.label("font");
            let current = if t.font.is_empty() {
                "(default)".to_string()
            } else {
                t.font.rsplit('/').next().unwrap_or(&t.font).to_string()
            };
            if let Some(pick) = crate::ui_widgets::asset_ref_picker(
                ui,
                egui::Id::new(("ui_font_pick", e.index())),
                project_root,
                Some(t.font.as_str()),
                &current,
                Some("(default)"),
                asset_tree,
                crate::assets::is_font,
                170.0,
            ) {
                t.font = pick.unwrap_or_default();
                c = true;
            }
        })
        .response
        .on_hover_text("any .ttf/.otf/.ttc, or a BMFont .fnt beside its sheet images, in your assets — drop font files into the project and they appear here");
        ui.horizontal(|ui| {
            ui.label("tracking");
            c |= ui
                .add(egui::DragValue::new(&mut t.tracking).speed(0.05).range(-8.0..=32.0))
                .on_hover_text("letter spacing — wide tracking is what makes a title look set")
                .changed();
            ui.label("line");
            c |= ui
                .add(egui::DragValue::new(&mut t.line_height).speed(0.02).range(0.0..=4.0))
                .on_hover_text("line height multiplier (0 = the font's own metrics)")
                .changed();
            egui::ComboBox::from_id_salt("ui_case")
                .selected_text(match t.case {
                    floptle_ui::Case::AsIs => "as-is",
                    floptle_ui::Case::Upper => "UPPER",
                    floptle_ui::Case::Lower => "lower",
                    floptle_ui::Case::Title => "Title",
                })
                .show_ui(ui, |ui| {
                    for (v, l) in [
                        (floptle_ui::Case::AsIs, "as-is"),
                        (floptle_ui::Case::Upper, "UPPER"),
                        (floptle_ui::Case::Lower, "lower"),
                        (floptle_ui::Case::Title, "Title"),
                    ] {
                        c |= ui.selectable_value(&mut t.case, v, l).changed();
                    }
                });
        });
        ui.horizontal(|ui| {
            c |= ui
                .checkbox(&mut t.wrap, "wrap")
                .on_hover_text("break lines at the element's width")
                .changed();
            ui.label("max lines");
            c |= ui
                .add(egui::DragValue::new(&mut t.max_lines).speed(0.2).range(0..=64))
                .on_hover_text("0 = unlimited")
                .changed();
            egui::ComboBox::from_id_salt("ui_overflow")
                .selected_text(match t.overflow {
                    floptle_ui::Overflow::Show => "show",
                    floptle_ui::Overflow::Clip => "clip",
                    floptle_ui::Overflow::Ellipsis => "ellipsis",
                })
                .show_ui(ui, |ui| {
                    for (v, l) in [
                        (floptle_ui::Overflow::Show, "show"),
                        (floptle_ui::Overflow::Clip, "clip"),
                        (floptle_ui::Overflow::Ellipsis, "ellipsis"),
                    ] {
                        c |= ui.selectable_value(&mut t.overflow, v, l).changed();
                    }
                });
        });
        // Outline and shadow: what lets a label survive an arbitrary
        // background without a panel behind it.
        let mut has_stroke = t.stroke.is_some();
        if ui
            .checkbox(&mut has_stroke, "outline")
            .on_hover_text("an outline around the glyphs — legibility over anything")
            .changed()
        {
            t.stroke = has_stroke.then(floptle_ui::TextStroke::default);
            c = true;
        }
        if let Some(st) = &mut t.stroke {
            ui.horizontal(|ui| {
                ui.label("  color");
                c |= crate::eyedropper::rgba_unmultiplied(ui, &mut st.color).changed();
                ui.label("width");
                c |= ui
                    .add(egui::DragValue::new(&mut st.width).speed(0.1).range(0.0..=8.0))
                    .changed();
            });
        }
        let mut has_tsh = t.shadow.is_some();
        if ui.checkbox(&mut has_tsh, "text shadow").changed() {
            t.shadow = has_tsh.then(floptle_ui::TextShadow::default);
            c = true;
        }
        if let Some(sh) = &mut t.shadow {
            ui.horizontal(|ui| {
                ui.label("  color");
                c |= crate::eyedropper::rgba_unmultiplied(ui, &mut sh.color).changed();
                c |= ui.add(egui::DragValue::new(&mut sh.offset[0]).speed(0.2).prefix("x ")).changed();
                c |= ui.add(egui::DragValue::new(&mut sh.offset[1]).speed(0.2).prefix("y ")).changed();
            });
        }
    }
    // --- text field ---
    // Lives under `text` because a field's value is its text: everything
    // above (font, alignment, tracking, stroke, the style's `text_color`)
    // applies unchanged, and a script reads it the way it reads any label.
    let mut has_field = spec.field.is_some();
    if ui
        .checkbox(&mut has_field, "editable (text field)")
        .on_hover_text(
            "the player can type into this element; the value IS its text above. \
             Implicitly focusable. Fires `changed` and `submitted`.",
        )
        .changed()
    {
        spec.field = has_field.then(floptle_ui::FieldSpec::default);
        // A field with no text has nothing to edit and nothing to draw.
        if spec.field.is_some() {
            spec.text.get_or_insert_with(TextSpec::default);
        }
        c = true;
    }
    if let Some(f) = &mut spec.field {
        ui.indent("ui_field", |ui| {
            ui.horizontal(|ui| {
                ui.label("placeholder")
                    .on_hover_text("shown while empty — never submits, never reads back as a value");
                c |= ui.text_edit_singleline(&mut f.placeholder).changed();
            });
            ui.horizontal(|ui| {
                ui.label("max").on_hover_text("cap in CHARACTERS (0 = none)");
                c |= ui
                    .add(egui::DragValue::new(&mut f.max_len).speed(0.2).range(0..=1024))
                    .changed();
                c |= ui
                    .checkbox(&mut f.numeric, "numeric")
                    .on_hover_text("digits, one leading -, one .")
                    .changed();
                c |= ui
                    .checkbox(&mut f.upper, "UPPER")
                    .on_hover_text("shout as you type — lobby codes, initials, licence keys")
                    .changed();
            });
            ui.horizontal(|ui| {
                c |= ui
                    .checkbox(&mut f.mask, "mask")
                    .on_hover_text(
                        "draw every character as a dot. Copy and cut are refused while \
                         this is on — a password field that fills the clipboard is a bug.",
                    )
                    .changed();
                if f.mask {
                    let mut s = f.mask_char.to_string();
                    if ui
                        .add(egui::TextEdit::singleline(&mut s).desired_width(24.0))
                        .changed()
                        && let Some(ch) = s.chars().next()
                    {
                        f.mask_char = ch;
                        c = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("caret");
                c |= ui.add(egui::DragValue::new(&mut f.caret_width).speed(0.1).range(0.5..=16.0)).changed();
                c |= crate::eyedropper::rgba_unmultiplied(ui, &mut f.caret_color).changed();
                ui.label("sel");
                c |= crate::eyedropper::rgba_unmultiplied(ui, &mut f.selection_color).changed();
                ui.label("hint");
                c |= crate::eyedropper::rgba_unmultiplied(ui, &mut f.placeholder_color).changed();
            })
            .response
            .on_hover_text(
                "leave a colour fully transparent and it follows the text colour \
                 (caret: as-is, selection: 30%, placeholder: 45%). Derived from the design \
                 you already made, rather than picked by the engine.",
            );
        });
    }
    c
}

/// The image: which texture, its grid cell, tint and fit. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_image_ui(ui: &mut egui::Ui, e: Entity, spec: &mut ElementSpec, asset_tree: &[crate::assets::AssetEntry], project_root: &std::path::Path, texture_settings: &std::collections::HashMap<String, crate::assets::TexSetting>) -> bool {
    let mut c = false;
    // --- image ---
    let mut has = spec.image.is_some();
    if ui.checkbox(&mut has, "image").on_hover_text("any texture from your assets — the engine ships no UI art").changed() {
        spec.image = has.then(ImageSpec::default);
        c = true;
    }
    if let Some(img) = &mut spec.image {
        ui.horizontal(|ui| {
            ui.label("texture");
            let current = if img.texture.is_empty() {
                "(none)".to_string()
            } else {
                img.texture.rsplit('/').next().unwrap_or(&img.texture).to_string()
            };
            if let Some(pick) = crate::ui_widgets::asset_ref_picker(
                ui,
                egui::Id::new(("ui_tex_pick", e.index())),
                project_root,
                Some(img.texture.as_str()),
                &current,
                Some("(none)"),
                asset_tree,
                crate::assets::is_texture,
                170.0,
            ) {
                let new = pick.unwrap_or_default();
                // Inherit the texture's spritesheet grid (set in its asset
                // settings) so a picked sheet slices without extra steps.
                let (sc, sr) =
                    crate::assets::tex_setting(texture_settings, project_root, &new).sheet();
                img.cols = sc;
                img.rows = sr;
                img.cell = 0;
                img.texture = new;
                c = true;
            }
        });
        // --- spritesheet cell picker (when the texture is a sheet) ---
        let (sc, sr) =
            crate::assets::tex_setting(texture_settings, project_root, &img.texture).sheet();
        // Keep the image's grid in sync if the asset's split changed.
        if (img.cols, img.rows) != (sc, sr) {
            img.cols = sc;
            img.rows = sr;
            img.cell = img.cell.min((sc * sr).saturating_sub(1));
            c = true;
        }
        c |= crate::ui_widgets::sheet_cell_picker(
            ui,
            egui::Id::new(("cells", e.index())),
            &img.texture,
            sc,
            sr,
            &mut img.cell,
        );
        ui.horizontal(|ui| {
            ui.label("tint");
            c |= crate::eyedropper::rgba_unmultiplied(ui, &mut img.tint).changed();
            ui.label("fit");
            egui::ComboBox::from_id_salt("ui_img_fit")
                .selected_text(match img.fit {
                    floptle_ui::ImageFit::Stretch => "stretch",
                    floptle_ui::ImageFit::Contain => "contain",
                    floptle_ui::ImageFit::Cover => "cover",
                })
                .show_ui(ui, |ui| {
                    for (v, l, tip) in [
                        (floptle_ui::ImageFit::Stretch, "stretch", "fill the rect, ignore aspect"),
                        (floptle_ui::ImageFit::Contain, "contain", "fit inside, letterboxed"),
                        (floptle_ui::ImageFit::Cover, "cover", "fill the rect, crop the overflow"),
                    ] {
                        c |= ui.selectable_value(&mut img.fit, v, l).on_hover_text(tip).changed();
                    }
                });
        });
        // 9-slice: the thing that makes your panel art usable at any size.
        let mut sliced = img.slice.iter().any(|v| *v > 0.0);
        if ui
            .checkbox(&mut sliced, "9-slice")
            .on_hover_text(
                "keep the corners unstretched and stretch only the edges and middle — \
                 how one small frame texture dresses a panel at any size",
            )
            .changed()
        {
            // A sensible starting frame beats four zeroes: ticking the box
            // should show you the effect, not nothing.
            img.slice = if sliced { [0.25; 4] } else { [0.0; 4] };
            c = true;
        }
        if sliced {
            c |= quad_row(
                ui,
                "  insets",
                &mut img.slice,
                ["L", "T", "R", "B"],
                0.49,
                "ui_slice",
            );
            ui.small("fractions of the image — 0.25 means the outer quarter is the frame");
        }
        ui.horizontal(|ui| {
            ui.label("tiling");
            c |= ui
                .add(egui::DragValue::new(&mut img.tiling[0]).speed(0.05).range(0.01..=64.0).prefix("x "))
                .changed();
            c |= ui
                .add(egui::DragValue::new(&mut img.tiling[1]).speed(0.05).range(0.01..=64.0).prefix("y "))
                .changed();
            ui.label("offset");
            c |= ui.add(egui::DragValue::new(&mut img.offset[0]).speed(0.01).prefix("u ")).changed();
            c |= ui.add(egui::DragValue::new(&mut img.offset[1]).speed(0.01).prefix("v ")).changed();
        })
        .response
        .on_hover_text("repeat the image across the rect; animate the offset to scroll it");
    }
    c
}

/// The slider track, and the part role when the parent is a slider. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_slider_ui(ui: &mut egui::Ui, e: Entity, spec: &mut ElementSpec, world: &floptle_core::World) -> bool {
    let mut c = false;
    // --- slider (value-driven bar: this element is the track) ---
    let mut has = spec.slider.is_some();
    if ui
        .checkbox(&mut has, "slider")
        .on_hover_text(
            "value-driven bar (health, progress…): child elements marked as Fill scale with the value, Handle children ride its position — the parts stay ordinary elements you retexture and arrange freely",
        )
        .changed()
    {
        spec.slider = has.then(SliderSpec::default);
        c = true;
    }
    if let Some(s) = &mut spec.slider {
        ui.horizontal(|ui| {
            ui.label("value");
            let lo = s.min.min(s.max);
            let hi = s.max.max(s.min);
            c |= ui.add(egui::Slider::new(&mut s.value, lo..=hi)).changed();
        });
        ui.horizontal(|ui| {
            ui.label("min");
            c |= ui.add(egui::DragValue::new(&mut s.min).speed(1.0)).changed();
            ui.label("max");
            c |= ui.add(egui::DragValue::new(&mut s.max).speed(1.0)).changed();
            c |= ui.selectable_value(&mut s.dir, Dir::Row, "↔").on_hover_text("horizontal").changed();
            c |= ui.selectable_value(&mut s.dir, Dir::Column, "↕").on_hover_text("vertical").changed();
            c |= ui
                .checkbox(&mut s.flip, "flip")
                .on_hover_text("the handle rides from the far end back toward the start")
                .changed();
            c |= ui
                .checkbox(&mut s.interact, "draggable")
                .on_hover_text(
                    "the player can click/drag the track to set the value (settings sliders); off = display-only (health bars)",
                )
                .changed();
        });
    }
    // --- slider part (role under a slider parent) ---
    if world
        .get::<Parent>(e)
        .and_then(|p| world.get::<ElementSpec>(p.0))
        .is_some_and(|ps| ps.slider.is_some())
    {
        ui.horizontal(|ui| {
            ui.label("slider part");
            let cur = match spec.part {
                None => "none",
                Some(SliderPart::Fill) => "fill",
                Some(SliderPart::Handle) => "handle",
            };
            egui::ComboBox::from_id_salt(("ui_part", e.index()))
                .selected_text(cur)
                .width(90.0)
                .show_ui(ui, |ui| {
                    for (label, v) in [
                        ("none", None),
                        ("fill", Some(SliderPart::Fill)),
                        ("handle", Some(SliderPart::Handle)),
                    ] {
                        if ui.selectable_label(cur == label, label).clicked() && spec.part != v
                        {
                            spec.part = v;
                            c = true;
                        }
                    }
                })
                .response
                .on_hover_text(
                    "fill scales with the parent slider's value; handle rides its position — its authored size is the full-value size",
                );
        });
    }
    c
}

/// The ✨ effect: a `stage ui` .flsl face and its live params. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_effect_ui(ui: &mut egui::Ui, e: Entity, spec: &mut ElementSpec, asset_tree: &[crate::assets::AssetEntry], project_root: &std::path::Path, ui_flsl_cache: &crate::shaders::UiFlslCache) -> bool {
    let mut c = false;
    // --- ✨ effect (a `stage ui` .flsl face drawn over the shape) ---
    ui.separator();
    ui.horizontal(|ui| {
        ui.label("✨ effect");
        // One-click built-in effects: pick one and it assigns the shader +
        // resets params to that effect's defaults. "Custom…" keeps whatever is
        // set (use the picker below); "None" removes the shader.
        let cur_name = crate::ui_shader_lib::effect_label(&spec.shader);
        egui::ComboBox::from_id_salt(("ui_effect", e.index()))
            .selected_text(cur_name)
            .width(150.0)
            .show_ui(ui, |ui| {
                if ui.selectable_label(spec.shader.is_empty(), "None").clicked()
                    && !spec.shader.is_empty()
                {
                    spec.shader.clear();
                    spec.shader_params.clear();
                    c = true;
                }
                for (label, stem, _) in crate::ui_shader_lib::UI_EFFECTS {
                    let path = crate::ui_shader_lib::effect_path(stem);
                    if ui.selectable_label(spec.shader == path, *label).clicked()
                        && spec.shader != path
                    {
                        spec.shader = path;
                        spec.shader_params.clear(); // fall back to the effect's defaults
                        c = true;
                    }
                }
            })
            .response
            .on_hover_text(
                "built-in procedural effects (outline, gloss, glow, wobble, …). \
                 They draw over the element's shape and follow its rounded corners. \
                 Pick 'Custom' below to point at your own .flsl.",
            );
    });
    // Custom .flsl picker (any stage-ui shader in your assets).
    ui.horizontal(|ui| {
        ui.label("  shader");
        let current = if spec.shader.is_empty() {
            "(none)".to_string()
        } else {
            spec.shader.rsplit('/').next().unwrap_or(&spec.shader).to_string()
        };
        if let Some(pick) = crate::ui_widgets::asset_ref_picker(
            ui,
            egui::Id::new(("ui_shader_pick", e.index())),
            project_root,
            Some(spec.shader.as_str()),
            &current,
            Some("(none)"),
            asset_tree,
            crate::assets::is_shader,
            150.0,
        ) {
            spec.shader = pick.unwrap_or_default();
            spec.shader_params.clear();
            c = true;
        }
    });
    // Live params for the assigned shader (compile error surfaced in red).
    if !spec.shader.is_empty() {
        if let Some(entry) = ui_flsl_cache.get(&spec.shader) {
            if let Some(err) = &entry.error {
                ui.colored_label(egui::Color32::from_rgb(230, 120, 110), format!("⚠ {err}"));
            }
            if let Some((compiled, _)) = &entry.compiled {
                if compiled.uniforms.is_empty() {
                    ui.small("this shader exposes no parameters");
                } else {
                    egui::Grid::new(("ui_shader_params", e.index()))
                        .num_columns(2)
                        .spacing([8.0, 4.0])
                        .show(ui, |ui| {
                            c |= crate::inspector::shader_uniform_rows(
                                ui,
                                &compiled.uniforms,
                                &mut spec.shader_params,
                            );
                        });
                }
            }
        } else {
            ui.small("compiling…");
        }
    }
    c
}

/// Scroll view, scrollbar, and mask. Returns true when something changed.
#[cfg(feature = "editor-ui")]
fn spec_clip_ui(ui: &mut egui::Ui, e: Entity, spec: &mut ElementSpec, world: &floptle_core::World) -> bool {
    let mut c = false;
    // --- scroll view (children shift by the wheel + clip to this rect) ---
    let mut has = spec.scroll.is_some();
    if ui
        .checkbox(&mut has, "scroll view")
        .on_hover_text(
            "children keep their authored layout but scroll vertically with the wheel (clipped to this element's rect) — put more content inside than fits and it just works; scripts read/write UiElement.scrollY",
        )
        .changed()
    {
        spec.scroll = has.then(floptle_ui::ScrollSpec::default);
        c = true;
    }
    if let Some(sc) = &mut spec.scroll {
        ui.horizontal(|ui| {
            ui.label("wheel speed");
            c |= ui
                .add(egui::DragValue::new(&mut sc.speed).range(4.0..=400.0))
                .on_hover_text("design units per wheel notch")
                .changed();
            c |= ui
                .checkbox(&mut sc.drag, "drag to scroll")
                .on_hover_text(
                    "dragging the background pans the content. Off by default: in a view \
                     full of buttons a drag that scrolled would fight every press",
                )
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label("offset").on_hover_text(
                "current scroll position in design units. Both axes scroll — the wheel \
                 drives whichever one has travel (shift forces sideways)",
            );
            c |= ui.add(egui::DragValue::new(&mut sc.offset_x).prefix("x ")).changed();
            c |= ui.add(egui::DragValue::new(&mut sc.offset).prefix("y ")).changed();
        });
    }
    // --- scrollbar (drives a named scroll view; your two elements) ---
    let mut has = spec.scrollbar.is_some();
    if ui
        .checkbox(&mut has, "scrollbar")
        .on_hover_text(
            "this element becomes a scrollbar TRACK for a named scroll view, and its \
             `part: Handle` child becomes the thumb — sized to how much of the content \
             is visible. The engine draws no scrollbar of its own; these are your two \
             elements, styled however you like",
        )
        .changed()
    {
        spec.scrollbar = has.then(floptle_ui::ScrollBar::default);
        c = true;
    }
    if let Some(sb) = &mut spec.scrollbar {
        ui.horizontal(|ui| {
            ui.label("drives");
            c |= ui
                .text_edit_singleline(&mut sb.target)
                .on_hover_text("the scroll view's node name, within this layer")
                .changed();
            let vertical = sb.axis == floptle_ui::Dir::Column;
            let mut v = vertical;
            if ui.selectable_label(v, "↕").on_hover_text("vertical").clicked() {
                v = true;
            }
            if ui.selectable_label(!v, "↔").on_hover_text("horizontal").clicked() {
                v = false;
            }
            if v != vertical {
                sb.axis =
                    if v { floptle_ui::Dir::Column } else { floptle_ui::Dir::Row };
                c = true;
            }
        });
    }
    // --- mask (clip other elements to this element's rounded rect) ---
    let mut has = spec.mask.is_some();
    if ui
        .checkbox(&mut has, "mask")
        .on_hover_text(
            "clip the chosen elements (and everything inside them) to this element's rounded rect — pick targets by node name below",
        )
        .changed()
    {
        spec.mask = has.then(MaskSpec::default);
        c = true;
    }
    if let Some(mask) = &mut spec.mask {
        // Candidates: every UI element node's name (this element excluded —
        // masking yourself is targeting your own name, allowed via Other).
        let mut names: Vec<String> = world
            .query::<ElementSpec>()
            .filter_map(|(oe, _)| world.get::<floptle_core::Name>(oe).map(|n| n.0.clone()))
            .collect();
        names.sort();
        names.dedup();
        let mut remove: Option<usize> = None;
        for (i, target) in mask.targets.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                if ui.button("✖").on_hover_text("remove this target").clicked() {
                    remove = Some(i);
                }
                if let Some(pick) = crate::ui_widgets::searchable_picker(
                    ui,
                    egui::Id::new(("ui_mask_target", e.index(), i)),
                    if target.is_empty() { "(pick element)" } else { target },
                    None,
                    &names,
                    170.0,
                ) {
                    *target = pick.unwrap_or_default();
                    c = true;
                }
                // Conflict: the first mask in scene order claiming a name
                // wins — warn when that isn't this one.
                if !target.is_empty() {
                    let winner = world
                        .query::<ElementSpec>()
                        .find(|(_, os)| {
                            os.mask.as_ref().is_some_and(|m| m.targets.contains(target))
                        })
                        .map(|(oe, _)| oe);
                    if let Some(w) = winner
                        && w != e
                    {
                        let wname = world
                            .get::<floptle_core::Name>(w)
                            .map(|n| n.0.clone())
                            .unwrap_or_default();
                        ui.colored_label(
                            egui::Color32::YELLOW,
                            "⚠",
                        )
                        .on_hover_text(format!(
                            "'{wname}' (earlier in the scene) also masks this element                                  — the earliest mask wins"
                        ));
                    }
                }
            });
        }
        if let Some(i) = remove {
            mask.targets.remove(i);
            c = true;
        }
        if ui.button("✚ add target").clicked() {
            mask.targets.push(String::new());
            c = true;
        }
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use floptle_ui::{Node, Size};

    fn measure(_: &TextSpec, _: Option<f32>) -> [f32; 2] {
        [0.0, 0.0]
    }

    fn sized(spec: ElementSpec) -> ElementSpec {
        ElementSpec { size: [Size::Fixed(100.0), Size::Fixed(40.0)], ..spec }
    }

    /// **A new element on a reused index is styled as itself.** The style
    /// runtime is keyed by index, and a rebuilt screen hands the index of an
    /// element it just destroyed to the next one it makes: that element drew
    /// the dead one's 40-point text until its own transition caught up, and
    /// for the whole run under a clock that was not moving.
    #[test]
    fn a_new_element_on_a_reused_index_starts_from_its_own_look() {
        let mut ed = crate::Editor {
            ui_styles: floptle_ui::StyleSheet::parse(
                r#"{ "chip": ( base: ( fill: (1.0, 1.0, 1.0, 1.0) ), transition: ( duration: 1.0, ease: Linear ) ) }"#,
            )
            .expect("the sheet parses"),
            ..Default::default()
        };
        let layer = ed.world.spawn();
        ed.world.insert(layer, Transform::IDENTITY);
        ed.world.insert(layer, UiLayer::default());
        let chip = |ed: &mut crate::Editor, size: f32| {
            let e = ed.world.spawn();
            ed.world.insert(e, Transform::IDENTITY);
            ed.world.insert(e, Parent(layer));
            ed.world.insert(
                e,
                ElementSpec {
                    style: "chip".into(),
                    text: Some(TextSpec { text: "PRO".into(), size, ..Default::default() }),
                    ..sized(ElementSpec::default())
                },
            );
            e
        };
        let text_size = |ed: &mut crate::Editor| {
            let (layers, _) = ed.ui_layer_trees(|_| true);
            layers[0].2[0].spec.text.as_ref().unwrap().size
        };

        let old = chip(&mut ed, 40.0);
        ed.tick_headless_ui_clock(1.0);
        assert_eq!(text_size(&mut ed), 40.0);
        ed.world.despawn(old);
        let new = chip(&mut ed, 10.0);
        assert_eq!(new.index(), old.index(), "the fixture needs the index reused");

        ed.ui_style_dt = 0.0;
        assert_eq!(text_size(&mut ed), 10.0, "the new element drew the destroyed one's text size");
    }

    /// **A finger works the game's UI the way a mouse does.** A phone sends
    /// nothing but touches: a tap on a button has to press and click it with
    /// no game code, and a finger that lands off the UI (a stick, a look drag)
    /// must be the game's alone and click nothing it passes over.
    #[test]
    fn a_tap_on_a_button_clicks_it_and_a_finger_elsewhere_is_the_games() {
        use crate::touch::Phase;
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.player_mode = true;
        ed.playing = true;
        let layer = ed.world.spawn();
        ed.world.insert(layer, Transform::IDENTITY);
        ed.world.insert(layer, UiLayer::default());
        let b = ed.world.spawn();
        ed.world.insert(b, Transform::IDENTITY);
        ed.world.insert(b, Parent(layer));
        // The left half of the screen.
        ed.world.insert(b, ElementSpec { button: true, size: [Size::Pct(0.5), Size::Pct(1.0)], ..Default::default() });
        let (w, h) = ed.game_surface_px().expect("a player has a surface").1.into();
        let frame = |ed: &mut crate::Editor| {
            ed.ui_interact();
            let ev = std::mem::take(&mut ed.ui_events);
            ed.touches.end_frame();
            ev
        };

        ed.note_touch(1, Phase::Began, w * 0.1, h * 0.5, None);
        let ev = frame(&mut ed);
        assert!(ev.contains(&(b.index(), "pressed")), "a finger on a button presses it: {ev:?}");
        ed.note_touch(1, Phase::Ended, w * 0.1, h * 0.5, None);
        let ev = frame(&mut ed);
        assert!(ev.contains(&(b.index(), "clicked")), "and lifting clicks it: {ev:?}");

        ed.note_touch(2, Phase::Began, w * 0.9, h * 0.5, None);
        let ev = frame(&mut ed);
        assert!(!ev.iter().any(|(_, e)| *e == "pressed"), "a finger off the UI pressed something: {ev:?}");
        assert!(!ed.input_buttons[0], "a game's finger holds the mouse button while it drags");
        assert_eq!(ed.touches.ui_finger, None, "a game's finger was handed to the UI");
        ed.note_touch(2, Phase::Moved, w * 0.1, h * 0.5, None);
        ed.note_touch(2, Phase::Ended, w * 0.1, h * 0.5, None);
        let ev = frame(&mut ed);
        assert!(!ev.iter().any(|(_, e)| *e == "clicked"), "a game's finger clicked the button it crossed: {ev:?}");
        assert!(!ed.input_buttons[0], "the game's finger held the mouse button");
    }

    /// **A simulated click clicks the game's UI, and simulated text types
    /// into it.** A probe drives a menu the way a player does: the pointer
    /// to a button's centre, the left button down and up, and the button's
    /// `clicked` fires; a click into a text field focuses it and `text` lands
    /// in it.
    #[test]
    fn a_simulated_click_and_text_work_the_games_ui() {
        use floptle_script::SimulatedInput as Sim;
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.player_mode = true;
        ed.playing = true;
        let layer = ed.world.spawn();
        ed.world.insert(layer, Transform::IDENTITY);
        ed.world.insert(layer, UiLayer::default());
        let b = ed.world.spawn();
        ed.world.insert(b, Transform::IDENTITY);
        ed.world.insert(b, Parent(layer));
        // The left half of the screen.
        ed.world.insert(b, ElementSpec { button: true, size: [Size::Pct(0.5), Size::Pct(1.0)], ..Default::default() });
        let (w, h) = ed.game_surface_px().expect("a player has a surface").1.into();
        let frame = |ed: &mut crate::Editor, evs: Vec<Sim>| {
            for ev in evs {
                ed.script_host.simulate_input(ev);
            }
            ed.apply_simulated_input();
            ed.ui_interact();
            ed.ui_edit_text(1.0 / 60.0);
            std::mem::take(&mut ed.ui_events)
        };
        let ev = frame(&mut ed, vec![Sim::Mouse(w * 0.25, h * 0.5), Sim::Button(0, true)]);
        assert!(ev.contains(&(b.index(), "pressed")), "the simulated press missed the button: {ev:?}");
        let ev = frame(&mut ed, vec![Sim::Button(0, false)]);
        assert!(ev.contains(&(b.index(), "clicked")), "the simulated release did not click it: {ev:?}");
        // Down and up inside one frame, as a probe that clicks in one call
        // does: still a click, as a quick real one is.
        let ev = frame(&mut ed, vec![Sim::Button(0, true), Sim::Button(0, false)]);
        let ev = [ev, frame(&mut ed, vec![])].concat();
        assert!(ev.contains(&(b.index(), "clicked")), "a press and release in one frame did not click: {ev:?}");

        // Then a text field in its place.
        ed.world.despawn(b);
        let f = ed.world.spawn();
        ed.world.insert(f, Transform::IDENTITY);
        ed.world.insert(f, Parent(layer));
        ed.world.insert(
            f,
            ElementSpec {
                field: Some(floptle_ui::FieldSpec::default()),
                text: Some(TextSpec::default()),
                size: [Size::Pct(0.5), Size::Pct(1.0)],
                ..Default::default()
            },
        );
        frame(&mut ed, vec![Sim::Mouse(w * 0.25, h * 0.5), Sim::Button(0, true)]);
        frame(&mut ed, vec![Sim::Button(0, false)]);
        frame(&mut ed, vec![Sim::Text("hello".into())]);
        let typed = ed.world.get::<ElementSpec>(f).and_then(|s| s.text.as_ref()).map(|t| t.text.clone());
        assert_eq!(typed.as_deref(), Some("hello"), "the simulated text did not reach the focused field");
    }

    /// **A simulated tap clicks the game's UI, as a real finger's does.**
    /// `input.simulate{ touch = 1, at = … }` takes the window's touch path, so
    /// a probe can tap a menu button on a phone layout without a mouse.
    #[test]
    fn a_simulated_tap_clicks_a_button() {
        use floptle_script::SimulatedInput as Sim;
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.player_mode = true;
        ed.playing = true;
        let layer = ed.world.spawn();
        ed.world.insert(layer, Transform::IDENTITY);
        ed.world.insert(layer, UiLayer::default());
        let b = ed.world.spawn();
        ed.world.insert(b, Transform::IDENTITY);
        ed.world.insert(b, Parent(layer));
        ed.world.insert(b, ElementSpec { button: true, size: [Size::Pct(0.5), Size::Pct(1.0)], ..Default::default() });
        let (w, h) = ed.game_surface_px().expect("a player has a surface").1.into();
        let frame = |ed: &mut crate::Editor, ev: Sim| {
            ed.script_host.simulate_input(ev);
            ed.apply_simulated_input();
            ed.ui_interact();
            let ev = std::mem::take(&mut ed.ui_events);
            ed.touches.end_frame();
            ev
        };
        let ev = frame(&mut ed, Sim::Touch(1, Some((w * 0.25, h * 0.5)), true));
        assert!(ev.contains(&(b.index(), "pressed")), "the simulated finger missed the button: {ev:?}");
        let ev = frame(&mut ed, Sim::Touch(1, None, false));
        assert!(ev.contains(&(b.index(), "clicked")), "lifting it did not click: {ev:?}");
        let ev = frame(&mut ed, Sim::Touch(2, Some((w * 0.75, h * 0.5)), true));
        assert!(!ev.iter().any(|(_, e)| *e == "pressed"), "a simulated finger off the UI pressed something: {ev:?}");
        assert_eq!(ed.touches.ui_finger, None, "a finger off the UI is the game's");
    }

    /// **A tapped text field wants the keyboard; a tap off it lets it go.**
    /// What a phone in a browser shows its on-screen keyboard for
    /// (`Editor::wants_text_input`, read by the browser player each frame).
    #[test]
    fn a_tapped_field_wants_text_and_a_tap_off_it_does_not() {
        use floptle_script::SimulatedInput as Sim;
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.player_mode = true;
        ed.playing = true;
        let layer = ed.world.spawn();
        ed.world.insert(layer, Transform::IDENTITY);
        ed.world.insert(layer, UiLayer::default());
        let f = ed.world.spawn();
        ed.world.insert(f, Transform::IDENTITY);
        ed.world.insert(f, Parent(layer));
        ed.world.insert(
            f,
            ElementSpec {
                field: Some(floptle_ui::FieldSpec::default()),
                text: Some(TextSpec::default()),
                size: [Size::Pct(0.5), Size::Pct(1.0)],
                ..Default::default()
            },
        );
        // A button beside it, to tap off the field onto.
        let b = ed.world.spawn();
        ed.world.insert(b, Transform::IDENTITY);
        ed.world.insert(b, Parent(layer));
        ed.world.insert(
            b,
            ElementSpec {
                button: true,
                place: floptle_ui::Place::Stretch { min: [0.5, 0.0], max: [1.0, 1.0], margin: [0.0; 4] },
                ..Default::default()
            },
        );
        let (w, h) = ed.game_surface_px().expect("a player has a surface").1.into();
        let frame = |ed: &mut crate::Editor, ev: Sim| {
            ed.script_host.simulate_input(ev);
            ed.apply_simulated_input();
            ed.ui_interact();
            ed.ui_edit_text(1.0 / 60.0);
            ed.ui_events.clear();
            ed.touches.end_frame();
        };
        assert!(!ed.wants_text_input(), "nothing focused: no keyboard");
        frame(&mut ed, Sim::Touch(1, Some((w * 0.25, h * 0.5)), true));
        frame(&mut ed, Sim::Touch(1, None, false));
        assert!(ed.wants_text_input(), "a tapped field must bring the keyboard up");
        frame(&mut ed, Sim::Text("Ty".into()));
        let typed = ed.world.get::<ElementSpec>(f).and_then(|s| s.text.as_ref()).map(|t| t.text.clone());
        assert_eq!(typed.as_deref(), Some("Ty"), "text from the keyboard reaches the field");
        frame(&mut ed, Sim::Touch(2, Some((w * 0.75, h * 0.5)), true));
        frame(&mut ed, Sim::Touch(2, None, false));
        assert!(!ed.wants_text_input(), "a tap off the field must let the keyboard go");
        // Back into the field, then a finger on the game itself (no element
        // there once the button is gone): that ends the typing too.
        frame(&mut ed, Sim::Touch(3, Some((w * 0.25, h * 0.5)), true));
        frame(&mut ed, Sim::Touch(3, None, false));
        assert!(ed.wants_text_input());
        ed.world.despawn(b);
        frame(&mut ed, Sim::Touch(4, Some((w * 0.75, h * 0.5)), true));
        frame(&mut ed, Sim::Touch(4, None, false));
        assert!(!ed.wants_text_input(), "a finger on the game must let the keyboard go");
    }

    /// **A finger scrolls a list full of buttons.** Put a finger on a row's
    /// button and drag up: the list follows, and the button is let go without
    /// a click. A tap still clicks, and a slider in the list still slides
    /// sideways. No `scroll.drag` on the view: a finger pans any scroll view.
    #[test]
    fn a_finger_dragging_over_a_button_scrolls_the_list_and_clicks_nothing() {
        use crate::touch::Phase;
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.player_mode = true;
        ed.playing = true;
        let layer = ed.world.spawn();
        ed.world.insert(layer, Transform::IDENTITY);
        ed.world.insert(layer, UiLayer::default());
        let view = ed.world.spawn();
        ed.world.insert(view, Transform::IDENTITY);
        ed.world.insert(view, Parent(layer));
        ed.world.insert(
            view,
            ElementSpec {
                size: [Size::Pct(1.0), Size::Pct(1.0)],
                scroll: Some(floptle_ui::ScrollSpec::default()),
                ..Default::default()
            },
        );
        let mut rows = Vec::new();
        for i in 0..30 {
            let r = ed.world.spawn();
            ed.world.insert(r, Transform::IDENTITY);
            ed.world.insert(r, Parent(view));
            let slider = (i == 0).then(|| SliderSpec { value: 0.5, interact: true, ..Default::default() });
            ed.world.insert(
                r,
                ElementSpec {
                    place: floptle_ui::Place::Free { pos: [0.0, i as f32 * 100.0] },
                    size: [Size::Pct(1.0), Size::Fixed(100.0)],
                    // Row 1 is a plain label: nothing to press.
                    button: i > 1,
                    slider,
                    ..Default::default()
                },
            );
            rows.push(r);
        }
        let (w, h) = ed.game_surface_px().expect("a player has a surface").1.into();
        let frame = |ed: &mut crate::Editor| {
            ed.ui_interact();
            let ev = std::mem::take(&mut ed.ui_events);
            ed.touches.end_frame();
            ev
        };
        let offset = |ed: &crate::Editor| ed.world.get::<ElementSpec>(view).unwrap().scroll.unwrap().offset;
        let slider_value = |ed: &crate::Editor| ed.world.get::<ElementSpec>(rows[0]).unwrap().slider.unwrap().value;

        // A tap on a row's button clicks it.
        let y = h * 0.6;
        ed.note_touch(1, Phase::Began, w * 0.5, y, None);
        frame(&mut ed);
        ed.note_touch(1, Phase::Ended, w * 0.5, y, None);
        let ev = frame(&mut ed);
        assert!(ev.iter().any(|(_, e)| *e == "clicked"), "a tap must still click: {ev:?}");
        frame(&mut ed);

        // A drag up from the same button scrolls and clicks nothing.
        ed.note_touch(2, Phase::Began, w * 0.5, y, None);
        let ev = frame(&mut ed);
        assert!(ev.iter().any(|(_, e)| *e == "pressed"), "the finger lands on a button: {ev:?}");
        let mut all = Vec::new();
        for k in 1..=10 {
            ed.note_touch(2, Phase::Moved, w * 0.5, y - k as f32 * h * 0.03, None);
            all.extend(frame(&mut ed));
        }
        ed.note_touch(2, Phase::Ended, w * 0.5, y - h * 0.3, None);
        all.extend(frame(&mut ed));
        frame(&mut ed);
        assert!(!all.iter().any(|(_, e)| *e == "clicked"), "a drag that scrolled clicked a button: {all:?}");
        assert!(all.iter().any(|(_, e)| *e == "released"), "the pressed button is let go: {all:?}");
        let scrolled = offset(&ed);
        assert!(scrolled > 50.0, "the list should have followed the finger, offset {scrolled}");

        // Back to the top. A finger on the plain label row scrolls too: it lands
        // on nothing interactive, and is still the list's.
        ed.world.get_mut::<ElementSpec>(view).unwrap().scroll.as_mut().unwrap().offset = 0.0;
        frame(&mut ed);
        let label = ed.script_host.ui_rect(rows[1].index()).expect("the label row was placed");
        let ly = label[1] + label[3] * 0.5;
        ed.note_touch(5, Phase::Began, w * 0.5, ly, None);
        frame(&mut ed);
        for k in 1..=10 {
            ed.note_touch(5, Phase::Moved, w * 0.5, ly - k as f32 * h * 0.03, None);
            frame(&mut ed);
        }
        ed.note_touch(5, Phase::Ended, w * 0.5, ly - h * 0.3, None);
        frame(&mut ed);
        frame(&mut ed);
        assert!(offset(&ed) > 50.0, "a finger on a label should scroll the list, offset {}", offset(&ed));
        ed.world.get_mut::<ElementSpec>(view).unwrap().scroll.as_mut().unwrap().offset = 0.0;
        frame(&mut ed);

        // The slider row: a sideways drag slides it.
        let sy = h * 0.02;
        ed.note_touch(3, Phase::Began, w * 0.5, sy, None);
        frame(&mut ed);
        ed.note_touch(3, Phase::Moved, w * 0.8, sy, None);
        frame(&mut ed);
        ed.note_touch(3, Phase::Ended, w * 0.8, sy, None);
        frame(&mut ed);
        frame(&mut ed);
        assert!(slider_value(&ed) > 0.7, "a sideways drag must slide the slider, value {}", slider_value(&ed));
        assert_eq!(offset(&ed), 0.0, "and not scroll the list");

        // A drag down the slider row is a scroll, and the slider goes back.
        let before = slider_value(&ed);
        ed.note_touch(4, Phase::Began, w * 0.3, sy, None);
        frame(&mut ed);
        for k in 1..=10 {
            ed.note_touch(4, Phase::Moved, w * 0.3, sy + k as f32 * h * 0.03, None);
            frame(&mut ed);
        }
        ed.note_touch(4, Phase::Ended, w * 0.3, sy + h * 0.3, None);
        frame(&mut ed);
        frame(&mut ed);
        assert_eq!(slider_value(&ed), before, "a press that became a pan must put the slider back");
    }

    /// A drag tells the game the value moved: once per frame it moved, never
    /// for a frame it was held still, and with the new value already written.
    #[test]
    fn dragging_a_slider_fires_changed_only_when_the_value_moves() {
        let mut ed = crate::Editor::default();
        let e = ed.world.spawn();
        ed.world.insert(e, Transform::IDENTITY);
        ed.world.insert(
            e,
            ElementSpec {
                slider: Some(SliderSpec { value: 0.5, interact: true, ..Default::default() }),
                ..Default::default()
            },
        );
        let id = e.index();
        ed.ui_slider_to(id, 0.75);
        assert_eq!(ed.ui_events, vec![(id, "changed")]);
        assert_eq!(ed.world.get::<ElementSpec>(e).unwrap().slider.unwrap().value, 0.75);
        ed.ui_events.clear();
        ed.ui_slider_to(id, 0.75);
        assert!(ed.ui_events.is_empty(), "held still is not a change");
    }

    /// **A script can tell the pointer is over UI.** `ui.hovered()` answers
    /// only for interactive elements, so a plain panel let clicks and the
    /// wheel through to the map behind it with nothing to say so. A panel
    /// with a fill, even a faint one, covers the world; a bare text label
    /// does not, and neither does the space beside the panel.
    #[test]
    fn the_pointer_over_a_panel_is_over_ui_and_over_a_label_is_not() {
        use crate::touch::Phase;
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.player_mode = true;
        ed.playing = true;
        let layer = ed.world.spawn();
        ed.world.insert(layer, Transform::IDENTITY);
        ed.world.insert(layer, UiLayer::default());
        let panel = ed.world.spawn();
        ed.world.insert(panel, Transform::IDENTITY);
        ed.world.insert(panel, Parent(layer));
        // The left half: a faint plate, nothing clickable on it.
        ed.world.insert(
            panel,
            ElementSpec {
                size: [Size::Pct(0.5), Size::Pct(1.0)],
                shape: Some(floptle_ui::ShapeSpec { fill: [0.0, 0.0, 0.0, 0.2], ..Default::default() }),
                ..Default::default()
            },
        );
        // The right quarter: a label, text and nothing behind it.
        let label = ed.world.spawn();
        ed.world.insert(label, Transform::IDENTITY);
        ed.world.insert(label, Parent(layer));
        ed.world.insert(
            label,
            ElementSpec {
                size: [Size::Pct(0.25), Size::Pct(1.0)],
                place: floptle_ui::Place::Pin { anchor: floptle_ui::Anchor::TopRight, offset: [0.0, 0.0] },
                text: Some(TextSpec { text: "ALT 1200".into(), ..Default::default() }),
                ..Default::default()
            },
        );
        let (w, h) = ed.game_surface_px().expect("a player has a surface").1.into();
        let mut over_at = |x: f32, id: u64| {
            ed.note_touch(id, Phase::Began, x, h * 0.5, None);
            ed.ui_interact();
            ed.ui_events.clear();
            let over = ed.ui_pointer_over;
            ed.note_touch(id, Phase::Ended, x, h * 0.5, None);
            ed.touches.end_frame();
            over
        };
        assert!(over_at(w * 0.1, 1), "the pointer over a faint plate is not over UI");
        assert!(!over_at(w * 0.6, 2), "the pointer beside the plate is over UI");
        assert!(!over_at(w * 0.9, 3), "a text label covers the world");
    }

    /// **A scroll view scrolls to a row.** A row picked from somewhere else
    /// (a craft chosen on the map) sat outside its list with no way to bring
    /// it up. Twenty 40-tall rows in a 200-tall view: asked for the fifteenth,
    /// the view scrolls just far enough to show it whole; asked for a row
    /// the list has not made yet, the ask waits for the row instead of being
    /// lost.
    #[test]
    fn a_scroll_view_scrolls_to_a_row_it_is_asked_for() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.player_mode = true;
        ed.playing = true;
        let layer = ed.world.spawn();
        ed.world.insert(layer, Transform::IDENTITY);
        ed.world.insert(layer, UiLayer::default());
        let view = ed.world.spawn();
        ed.world.insert(view, Transform::IDENTITY);
        ed.world.insert(view, Parent(layer));
        ed.world.insert(
            view,
            ElementSpec {
                size: [Size::Fixed(300.0), Size::Fixed(200.0)],
                scroll: Some(floptle_ui::ScrollSpec::default()),
                ..Default::default()
            },
        );
        let row_at = |ed: &mut crate::Editor, i: usize| {
            let r = ed.world.spawn();
            ed.world.insert(r, Transform::IDENTITY);
            ed.world.insert(r, Parent(view));
            ed.world.insert(
                r,
                ElementSpec {
                    place: floptle_ui::Place::Free { pos: [0.0, 40.0 * i as f32] },
                    size: [Size::Fixed(300.0), Size::Fixed(40.0)],
                    ..Default::default()
                },
            );
            r
        };
        let rows: Vec<_> = (0..20).map(|i| row_at(&mut ed, i)).collect();
        let offset = |ed: &crate::Editor| ed.world.get::<ElementSpec>(view).and_then(|s| s.scroll).map(|s| s.offset).unwrap();
        ed.ui_interact();
        assert_eq!(offset(&ed), 0.0, "the fixture: the list starts at its top");
        let ask = |row: Entity| floptle_ui::ScrollToRequest { row: row.index(), align: floptle_ui::ScrollAlign::Nearest, frames: 0 };
        ed.world.insert(view, ask(rows[14]));
        ed.ui_interact();
        // Row 14 spans 560..600: it ends at the bottom of a 200-tall view at 400.
        assert_eq!(offset(&ed), 400.0, "the list did not bring row 15 into view");
        assert!(ed.world.get::<floptle_ui::ScrollToRequest>(view).is_none(), "an answered ask stayed on the view");
        // A row asked for before it exists lands once it does.
        let late = ed.world.spawn();
        ed.world.insert(view, ask(late));
        ed.ui_interact();
        assert!(ed.world.get::<floptle_ui::ScrollToRequest>(view).is_some(), "the ask for a row not made yet was dropped");
        ed.world.despawn(late);
        let late = row_at(&mut ed, 2);
        ed.world.insert(view, ask(late));
        ed.ui_interact();
        assert_eq!(offset(&ed), 80.0, "the list did not come back up to row 3");
    }

    /// What the pointer can drive, and — just as important — what it can't.
    #[test]
    fn a_tooltip_is_not_a_menu_and_a_disabled_button_is_not_a_button() {
        assert!(spec_wants_pointer(&ElementSpec { button: true, ..Default::default() }));
        assert!(spec_wants_pointer(&ElementSpec { draggable: true, ..Default::default() }));
        assert!(
            !spec_wants_pointer(&ElementSpec {
                button: true,
                disabled: true,
                ..Default::default()
            }),
            "a greyed-out button can't be clicked, so it is not a reason to give the cursor back"
        );
        assert!(
            !spec_wants_pointer(&ElementSpec {
                tooltip: "ammo".into(),
                ..Default::default()
            }),
            "a HUD readout with a tooltip must not take the cursor off the crosshair"
        );
    }

    /// The reason the frame answer is computed from placed elements: a closed
    /// menu's buttons are still sitting in the world with `visible: true` on
    /// them, and only the solver knows their panel is hidden.
    #[test]
    fn a_closed_menus_buttons_are_not_on_screen() {
        let button = Node::with_children(
            2,
            sized(ElementSpec { button: true, ..Default::default() }),
            vec![],
        );
        let panel = Node::with_children(
            1,
            sized(ElementSpec { visible: false, ..Default::default() }),
            vec![button],
        );
        // The spec itself says "clickable" — a world query would stop here and
        // wrongly conclude the game wants the pointer.
        assert!(spec_wants_pointer(&panel.children[0].spec));
        let placed = floptle_ui::solve(&[panel], [1280.0, 720.0], &measure);
        assert!(placed.is_empty(), "a hidden panel places nothing, itself included");
    }

    /// The reported bug, as a state machine: trapped with no UI up, then
    /// the shop opens.
    #[test]
    fn a_menu_opening_mid_play_takes_the_cursor_back() {
        let mut ed = Editor { playing: true, game_trap: true, ..Default::default() };
        assert!(!ed.release_trap_for_ui(), "nothing clickable on screen: stay trapped");
        assert!(ed.game_trap);
        ed.ui_pointer_wanted = true; // the shop panel solved this frame
        assert!(ed.release_trap_for_ui(), "the shop is up: hand the pointer back");
        assert!(!ed.game_trap);
        assert!(!ed.release_trap_for_ui(), "and it only fires once");
    }

    /// Free-look is a separate lock owner. A HUD button appearing releases the
    /// trap, but must not drop a grab the game asked for itself.
    #[test]
    fn a_scripts_own_mouse_lock_survives_the_trap_being_released() {
        let mut ed = Editor {
            playing: true,
            game_trap: true,
            script_mouse_lock: true,
            cursor_lock_soft: true,
            ui_pointer_wanted: true,
            ..Default::default()
        };
        assert!(ed.release_trap_for_ui());
        assert!(ed.script_mouse_lock, "setMouseLocked(true) still holds");
        assert!(ed.cursor_lock_soft, "so the OS grab stays");
    }

    /// The reported bug, as a state machine. A first-person camera calls
    /// `setMouseLocked(true)` from `update` — every frame, forever — so the old
    /// answer of "Escape clears the flag" lasted exactly one frame.
    ///
    /// What has to be true instead: after Escape the game's wish is still on
    /// the books, and applying it is a no-op until the pointer is handed back.
    #[test]
    fn escape_outlasts_a_camera_that_re_locks_every_frame() {
        let mut ed = Editor {
            playing: true,
            script_mouse_lock: true,
            game_trap: true,
            ..Default::default()
        };
        assert!(ed.game_holds_cursor());

        assert!(ed.set_cursor_freed(true), "Escape takes the pointer");
        assert!(!ed.game_holds_cursor(), "…so the game does not have it");
        assert!(!ed.game_trap, "and the editor's own lock owner let go too");
        assert!(ed.script_mouse_lock, "but the game never stopped asking");

        // Ten more frames of `update` saying "lock it". Each one is the branch
        // in render_frame that only acts when the wish changes — which it
        // doesn't, so nothing takes the cursor back.
        for _ in 0..10 {
            let want = true;
            if want != ed.script_mouse_lock {
                ed.script_mouse_lock = want;
            }
            assert!(!ed.game_holds_cursor(), "the re-lock must not land while freed");
        }

        assert!(ed.set_cursor_freed(false), "clicking the game hands it over");
        assert!(ed.game_holds_cursor(), "…and the standing wish applies itself");
    }

    /// The one way back in must not be closable by the game. A locked game's
    /// own elements never take the pointer, so if a HUD button also blocked the
    /// click that hands the cursor over, the cursor would be stuck with the
    /// editor for the rest of the session — the original bug, wearing the
    /// opposite mask.
    #[test]
    fn a_huds_buttons_do_not_block_the_way_back_into_a_locked_game() {
        let ed =
            Editor { playing: true, script_mouse_lock: true, cursor_freed: true, ..Default::default() };
        assert!(ed.click_hands_pointer_back(false));
        assert!(ed.click_hands_pointer_back(true), "the game is asking: let it have the pointer");

        // With no lock asked for, a click on the game's own menu is a click on
        // the menu — the same rule the click-to-play trap has always used.
        let menu = Editor { playing: true, cursor_freed: true, ..Default::default() };
        assert!(menu.click_hands_pointer_back(false));
        assert!(!menu.click_hands_pointer_back(true));

        // And nothing to hand back when the editor isn't holding it.
        let normal = Editor { playing: true, script_mouse_lock: true, ..Default::default() };
        assert!(!normal.click_hands_pointer_back(false));
    }

    /// The game giving the pointer up of its own accord ends the override —
    /// otherwise a menu opened two minutes after an Escape would be dead.
    #[test]
    fn a_game_that_unlocks_ends_the_editors_override() {
        let mut ed =
            Editor { playing: true, script_mouse_lock: true, cursor_freed: true, ..Default::default() };
        // `setMouseLocked(false)` — the same shape as render_frame's apply.
        let want = false;
        if !want {
            ed.cursor_freed = false;
        }
        ed.script_mouse_lock = want;
        assert!(!ed.cursor_freed);
        assert!(!ed.game_holds_cursor());
    }

    /// Stopped means stopped: the trap is released elsewhere (and the pointer
    /// answer is cleared), so this path must not fire on an editor that isn't
    /// playing.
    #[test]
    fn a_stopped_editor_is_not_the_trap_releases_business() {
        let mut ed =
            Editor { playing: false, game_trap: true, ui_pointer_wanted: true, ..Default::default() };
        assert!(!ed.release_trap_for_ui());
    }
}

#[cfg(test)]
mod bitmap_font_tests {
    /// A BMFont `.fnt` in the project is a font like a `.ttf`: registered by
    /// path, measured by its own advances, and not the built-in font.
    #[test]
    fn a_bmfont_in_the_project_is_a_font() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let dir = std::env::temp_dir().join(format!("floptle-bmfont-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("fonts")).unwrap();
        std::fs::write(
            dir.join("fonts/tiny.fnt"),
            "info face=\"Tiny\" size=8\ncommon lineHeight=10 base=8 scaleW=16 scaleH=8 pages=1\n\
             page id=0 file=\"tiny_0.png\"\nchars count=2\n\
             char id=65 x=0 y=0 width=4 height=6 xoffset=0 yoffset=2 xadvance=5 page=0 chnl=15\n\
             char id=66 x=4 y=0 width=4 height=6 xoffset=1 yoffset=2 xadvance=6 page=0 chnl=15\n",
        )
        .unwrap();
        let mut rgba = vec![0u8; 16 * 8 * 4];
        for px in rgba.chunks_mut(4).take(16 * 6) {
            px[3] = 255;
        }
        floptle_image::io::save_png(&dir.join("fonts/tiny_0.png"), &rgba, 16, 8).unwrap();
        ed.project_root = dir.clone();
        ed.ensure_ui_font("fonts/tiny.fnt");
        let uir = ed.ui_render.as_ref().expect("a UI renderer");
        assert_ne!(uir.font_id("fonts/tiny.fnt"), 0, "the .fnt must load as its own font");
        let spec = floptle_ui::TextSpec { text: "ABAB".into(), font: "fonts/tiny.fnt".into(), size: 16.0, ..Default::default() };
        let [w, h] = uir.measure_spec(&spec, None);
        assert_eq!(w, (5.0 + 6.0) * 2.0 * 2.0, "its own advances, at twice its drawn size");
        assert_eq!(h, 20.0, "line height 10 at twice its size");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod style_font_tests {
    /// **A font named only by a style is loaded.** Fonts were registered from
    /// the elements, and styles are applied later, to copies, while the layer
    /// draws, so a style's font was never loaded and its text drew in the
    /// project font. A font a style names that is not there says so, once,
    /// with the style's name.
    #[test]
    fn a_font_named_only_by_a_style_is_loaded() {
        let sheet = floptle_ui::StyleSheet::parse(
            r#"{ "title": (base: (font: "heading")), "note": (hover: (font: "fonts/missing.ttf")) }"#,
        )
        .unwrap();
        let tokens = floptle_ui::Tokens::parse(r#"(fonts: { "heading": "fonts/Roboto.ttf" })"#).unwrap();
        let named = super::style_fonts(&sheet, &tokens);
        assert!(named.contains(&("fonts/Roboto.ttf".into(), "style \"title\"".into())), "{named:?}");
        assert!(named.iter().any(|(f, who)| f == "fonts/missing.ttf" && who == "style \"note\""), "{named:?}");

        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        let dir = std::env::temp_dir().join(format!("floptle_style_font_{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("fonts"));
        std::fs::copy(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../floptle-render/fonts/Roboto-Regular.ttf"),
            dir.join("fonts/Roboto.ttf"),
        )
        .unwrap();
        ed.project_root = dir.clone();
        ed.ui_styles = sheet;
        ed.ui_tokens = tokens;
        ed.ensure_ui_fonts();
        ed.ensure_ui_fonts();
        assert!(ed.ui_render.as_ref().unwrap().has_font("fonts/Roboto.ttf"), "the style's font was not loaded");
        let warned: Vec<&String> =
            ed.console.entries.iter().map(|e| &e.msg).filter(|m| m.contains("fonts/missing.ttf")).collect();
        assert_eq!(warned.len(), 1, "the missing font is reported once: {warned:?}");
        assert!(warned[0].contains("style \"note\""), "{}", warned[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod script_draw_scale_tests {
    /// **`draw.text` in a smaller picture lands where it does in the window.**
    /// Its position is the game view's pixels; a `camera.capture{ w, h,
    /// ui = true }` of half the size drew it at window size from window
    /// coordinates, off-centre and too big. Text centred in an 800×600 view
    /// is centred in a 400×300 picture, at half the size, and a `draw.rect`
    /// covering the view covers the picture.
    #[test]
    fn script_draws_scale_into_a_picture_of_another_size() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.script_host.set_view(floptle_script::ViewInfo { vp_w: 800.0, vp_h: 600.0, valid: true, ..Default::default() });
        ed.game_view_origin = [0.0, 0.0];
        ed.script_texts.push(floptle_script::DrawText {
            pos: [400.0, 300.0],
            text: "Centred".into(),
            size: 32.0,
            color: [1.0; 4],
            align: 1,
            font: String::new(),
            seq: 1,
        });
        let layer = |ed: &mut crate::Editor, vp: [f32; 2]| {
            let layers = ed.gather_game_ui(vp);
            let (dl, _) = layers.into_iter().find(|(dl, _)| !dl.texts.is_empty()).expect("the draw.text layer");
            dl.texts[0].clone()
        };
        let full = layer(&mut ed, [800.0, 600.0]);
        let half = layer(&mut ed, [400.0, 300.0]);
        let centre = |r: &floptle_ui::TextRun| r.rect[0] + r.rect[2] * 0.5;
        assert!((centre(&full) - 400.0).abs() < 0.5, "the fixture is wrong: {:?}", full.rect);
        assert!((centre(&half) - 200.0).abs() < 0.5, "not centred in the half-size picture: {:?}", half.rect);
        assert!((half.rect[1] - 150.0).abs() < 0.5, "{:?}", half.rect);
        assert!((half.size - 16.0).abs() < 1e-3, "drawn at window size: {}", half.size);
    }

    /// The same, as pictures: `capture-text-full.png` and
    /// `capture-text-half.png` in the system temp folder. Needs a GPU:
    /// `cargo test -p floptle-editor --lib snapshot_script_text_in_a_small_capture -- --ignored`.
    #[test]
    #[ignore]
    fn snapshot_script_text_in_a_small_capture() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.script_host.set_view(floptle_script::ViewInfo { vp_w: 800.0, vp_h: 600.0, valid: true, ..Default::default() });
        ed.game_view_origin = [0.0, 0.0];
        ed.script_texts.push(floptle_script::DrawText {
            pos: [400.0, 280.0],
            text: "Centred".into(),
            size: 48.0,
            color: [1.0; 4],
            align: 1,
            font: String::new(),
            seq: 1,
        });
        ed.script_rects.push(floptle_script::DrawRect { rect: [380.0, 360.0, 40.0, 40.0], color: [1.0, 0.3, 0.2, 1.0], outline: 0.0, radius: 0.0, seq: 0 });
        let cam = floptle_render::RenderCamera::new(
            floptle_core::math::DVec3::ZERO,
            floptle_core::math::Quat::IDENTITY,
            floptle_render::Projection::Perspective { fov_y: 1.0, near: 0.05, far: 1000.0 },
        );
        for (name, w, h) in [("full", 800u32, 600u32), ("half", 400, 300)] {
            let tex = crate::capture::render_frame_texture(&mut ed, &cam, None, w, h, u32::MAX, true, false).expect("a frame");
            let px = crate::offscreen::read_back_frame(ed.gpu.as_ref().unwrap(), &tex).expect("the frame reads back");
            let out = std::env::temp_dir().join(format!("capture-text-{name}.png"));
            floptle_image::io::save_png(&out, &px, w, h).unwrap();
        }
    }

    /// **A picture taken with `ui = false` has no `draw.text` or `draw.rect`
    /// in it**, and one with `ui = true` has both: they are screen UI, and a
    /// photo or a thumbnail must not pick up the HUD's labels.
    #[test]
    fn a_capture_without_ui_leaves_out_draw_text_and_draw_rect() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.script_host.set_view(floptle_script::ViewInfo { vp_w: 200.0, vp_h: 100.0, valid: true, ..Default::default() });
        ed.game_view_origin = [0.0, 0.0];
        ed.script_rects.push(floptle_script::DrawRect { rect: [0.0, 0.0, 100.0, 100.0], color: [1.0, 0.0, 0.0, 1.0], outline: 0.0, radius: 0.0, seq: 0 });
        ed.script_texts.push(floptle_script::DrawText {
            pos: [150.0, 50.0],
            text: "HELLO".into(),
            size: 40.0,
            color: [0.0, 1.0, 0.0, 1.0],
            align: 1,
            font: String::new(),
            seq: 1,
        });
        let cam = floptle_render::RenderCamera::new(
            floptle_core::math::DVec3::ZERO,
            floptle_core::math::Quat::IDENTITY,
            floptle_render::Projection::Perspective { fov_y: 1.0, near: 0.05, far: 1000.0 },
        );
        // How many pixels are strongly red (the rect) and strongly green (the text).
        let mut shot = |ui: bool| {
            let tex = crate::capture::render_frame_texture(&mut ed, &cam, None, 200, 100, u32::MAX, ui, false).expect("a frame");
            let px = crate::offscreen::read_back_frame(ed.gpu.as_ref().unwrap(), &tex).expect("the frame reads back");
            let count = |f: fn(&[u8]) -> bool| px.chunks(4).filter(|p| f(p)).count();
            (count(|p| p[0] > 200 && p[1] < 60 && p[2] < 60), count(|p| p[1] > 200 && p[0] < 60 && p[2] < 60))
        };
        let (red, green) = shot(true);
        assert!(red > 5000 && green > 100, "the fixture: with ui = true the rect ({red} px) and the text ({green} px) should show");
        let (red, green) = shot(false);
        assert!(red == 0 && green == 0, "with ui = false the picture still has the rect ({red} px) or the text ({green} px)");
    }

    /// **Screen draws stack in the order a script makes them.** Every
    /// `draw.text` composited after every `draw.rect`, so a filled pop-out
    /// drawn over a map's labels showed the labels through it. Green text,
    /// then a red rect over it: no green may show. Blue text drawn after the
    /// rect sits on top of it.
    #[test]
    fn screen_draws_stack_in_the_order_they_are_made() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.script_host.set_view(floptle_script::ViewInfo { vp_w: 200.0, vp_h: 100.0, valid: true, ..Default::default() });
        ed.game_view_origin = [0.0, 0.0];
        let text = |y: f32, color: [f32; 4], seq: u64| floptle_script::DrawText {
            pos: [60.0, y],
            text: "HELLO".into(),
            size: 40.0,
            color,
            align: 1,
            font: String::new(),
            seq,
        };
        // Two lines, so neither text can hide the other.
        ed.script_texts.push(text(5.0, [0.0, 1.0, 0.0, 1.0], 0));
        ed.script_rects.push(floptle_script::DrawRect { rect: [0.0, 0.0, 120.0, 100.0], color: [1.0, 0.0, 0.0, 1.0], outline: 0.0, radius: 0.0, seq: 1 });
        ed.script_texts.push(text(52.0, [0.0, 0.0, 1.0, 1.0], 2));
        let cam = floptle_render::RenderCamera::new(
            floptle_core::math::DVec3::ZERO,
            floptle_core::math::Quat::IDENTITY,
            floptle_render::Projection::Perspective { fov_y: 1.0, near: 0.05, far: 1000.0 },
        );
        let shot = |ed: &mut crate::Editor| {
            let tex = crate::capture::render_frame_texture(ed, &cam, None, 200, 100, u32::MAX, true, false).expect("a frame");
            let px = crate::offscreen::read_back_frame(ed.gpu.as_ref().unwrap(), &tex).expect("the frame reads back");
            let count = |f: fn(&[u8]) -> bool| px.chunks(4).filter(|p| f(p)).count();
            (
                count(|p| p[0] > 200 && p[1] < 60 && p[2] < 60),
                count(|p| p[1] > 150 && p[0] < 100 && p[2] < 100),
                count(|p| p[2] > 150 && p[0] < 100 && p[1] < 100),
            )
        };
        assert_eq!(ed.project.screen_draw_order_resolved(), floptle_scene::ScreenDrawOrderDoc::CallOrder, "the fixture: a new project");
        let (red, green, blue) = shot(&mut ed);
        assert!(red > 5000, "the fixture: the rect should show ({red} px)");
        assert!(blue > 100, "the text drawn after the rect is hidden under it ({blue} px)");
        assert_eq!(green, 0, "the text drawn before the rect shows through it ({green} px)");
        // A project from before the setting keeps every text on top.
        ed.project.screen_draw_order = None;
        let (_, green, blue) = shot(&mut ed);
        assert!(green > 100 && blue > 100, "an old project's text went under its rect: green {green} px, blue {blue} px");
    }
}

/// One look at the project's style files: each path with its mtime.
type StyleFiles = Vec<(std::path::PathBuf, Option<floptle_core::time::SystemTime>)>;

/// Walks the project for style files on a thread of its own, every `every`,
/// for [`Editor::poll_ui_styles`] to compare. Dropping it stops the thread.
pub(crate) struct StyleWatch {
    root: std::path::PathBuf,
    latest: std::sync::Arc<std::sync::Mutex<Option<StyleFiles>>>,
    _stop: std::sync::mpsc::Sender<()>,
}

impl StyleWatch {
    /// How often the editor looks.
    pub(crate) const EVERY: std::time::Duration = std::time::Duration::from_millis(500);
    /// How often a build looks: still live for whoever edits a sheet while
    /// the game runs, at the pace the other hot reloads keep in a build.
    pub(crate) const EVERY_IN_A_BUILD: std::time::Duration = std::time::Duration::from_secs(2);

    /// `None` where there are no threads (a browser), or none could be
    /// started: the frame then walks the files itself.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn start(_root: &std::path::Path, _every: std::time::Duration) -> Option<Self> {
        None
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn start(root: &std::path::Path, every: std::time::Duration) -> Option<Self> {
        let latest = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let (dir, out) = (root.to_path_buf(), latest.clone());
        std::thread::Builder::new()
            .name("floptle-ui-styles".into())
            .spawn(move || {
                use std::sync::mpsc::RecvTimeoutError;
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                    let found = Editor::scan_ui_style_files(&dir);
                    if let Ok(mut l) = out.lock() {
                        *l = Some(found);
                    }
                }
            })
            .ok()?;
        Some(Self { root: root.to_path_buf(), latest, _stop: stop })
    }

    /// The newest walk since the last take, if there is one.
    fn take(&self) -> Option<StyleFiles> {
        self.latest.lock().ok()?.take()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod style_watch_tests {
    use crate::Editor;

    /// **The frame does not walk the project for style files, after the
    /// first time.** The first poll scans on the frame, so the first frame is
    /// styled, and starts the watcher; a sheet added afterwards is found by
    /// the watcher's walk and loaded by a later poll, with the frame never
    /// walking again.
    #[test]
    fn style_files_are_walked_off_the_frame_after_the_first_scan() {
        let dir = std::env::temp_dir().join(format!("floptle-style-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ui")).unwrap();
        std::fs::write(dir.join("ui/a.uistyle.ron"), "{}").unwrap();
        let mut ed = Editor { project_root: dir.clone(), ..Default::default() };
        ed.poll_ui_styles(0.0);
        assert_eq!(ed.ui_style_files.len(), 1, "the first poll did not scan on the frame");
        assert!(ed.ui_style_watch.is_some(), "no watcher started after the first scan");
        std::fs::write(dir.join("ui/b.uistyle.ron"), "{}").unwrap();
        // The watcher walks every half second (the editor's pace); the frame
        // polls every half second of its own clock.
        let mut t = 0.0;
        let start = std::time::Instant::now();
        while ed.ui_style_files.len() < 2 && start.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(100));
            t += 0.6;
            ed.poll_ui_styles(t);
        }
        assert_eq!(ed.ui_style_files.len(), 2, "a sheet added during play was never loaded");
        drop(ed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
