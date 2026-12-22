//! Shared editor widgets.

use std::path::Path;

use crate::assets::{asset_kind_icon, is_texture, truncate_label, AssetEntry};

/// A rich asset picker: a searchable, foldered view of the project's asset tree
/// showing only files that pass `accept` (empty folders are pruned). Folders
/// collapse/expand (so a noisy sub-folder — e.g. VFX textures — can be folded
/// away), and the popup toggles between a condensed **list** and an **icon
/// grid** with live texture thumbnails. Search flattens the whole tree.
///
/// Persists its search text, layout choice, and (via egui) folder-collapse
/// state per `id`. Returns `Some(pick)` when something is chosen this frame —
/// `Some(None)` is the `none_label` entry, `Some(Some(path))` a file.
///
/// The returned path is **project-root-relative** (`textures/foo.png`), never the
/// asset tree's on-disk spelling — tree paths embed how the editor was launched
/// (absolute under the Hub, `assets/…` under a repo-root `cargo run`), and refs
/// stored that way break the moment the project is opened any other way or moved
/// to another machine. Loaders take the relative form through
/// [`crate::project::resolve_asset_path`].
///
/// This form is for a picker that is an action ("+ Add screen shader"). A
/// field that holds a reference uses [`asset_ref_picker`], which adds Show in
/// Assets and open buttons and opens the list at the current file.
#[allow(clippy::too_many_arguments)] // one widget, one call shape — a param struct would just rename the args
pub(crate) fn asset_picker(
    ui: &mut egui::Ui,
    id: egui::Id,
    project_root: &Path,
    selected_text: &str,
    none_label: Option<&str>,
    tree: &[AssetEntry],
    accept: fn(&str) -> bool,
    width: f32,
) -> Option<Option<String>> {
    picker_impl(ui, id, project_root, selected_text, none_label, tree, accept, width, None)
}

/// [`asset_picker`] for a field that holds an asset reference: the same
/// dropdown, plus a Show in Assets button and, where the file has an editor in
/// the editor, an open button beside it.
///
/// `current` is the reference as stored (`textures/props/Level.png`, a
/// `pkg://` path), or `None`/empty when the field uses no file, such as a
/// built-in shader. It is what the buttons act on, what the dropdown scrolls to
/// and highlights when it opens, and what the field shows on hover, so a name
/// can be told apart from another file of the same name in another folder.
///
/// UI only: nothing here changes what the field stores.
#[allow(clippy::too_many_arguments)] // one widget, one call shape — a param struct would just rename the args
pub(crate) fn asset_ref_picker(
    ui: &mut egui::Ui,
    id: egui::Id,
    project_root: &Path,
    current: Option<&str>,
    selected_text: &str,
    none_label: Option<&str>,
    tree: &[AssetEntry],
    accept: fn(&str) -> bool,
    width: f32,
) -> Option<Option<String>> {
    let current = current.filter(|c| !c.is_empty());
    let open = kind_has_editor(accept);
    // The buttons are part of the field: room is kept for them out of the
    // width the field was given, so a narrow Inspector shrinks the dropdown
    // rather than pushing the buttons off the panel.
    let reserve = ref_buttons_width(ui, open);
    let w = (crate::responsive::fit_here_wrapping(ui, width + reserve) - reserve).max(40.0);
    ui.horizontal(|ui| {
        let picked = picker_impl(ui, id, project_root, selected_text, none_label, tree, accept, w, current);
        asset_ref_buttons(ui, id, current, open);
        picked
    })
    .inner
}

/// What an asset field's buttons asked for this frame.
///
/// The fields are drawn by free functions with no way to reach the editor, so
/// the request waits in egui's memory and the frame's command pass takes it
/// ([`take_asset_ref_request`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AssetRefRequest {
    /// Select this reference's file in the Assets tab.
    Locate(String),
    /// Open it in the editor that edits it ([`crate::assets::AssetEditor`]).
    Open(String),
    /// Open a picture in the user's external picture editor (Preferences).
    OpenExternal(String),
}

fn asset_ref_request_id() -> egui::Id {
    egui::Id::new("asset-ref-request")
}

/// The request an asset field's button left this frame, if any.
pub(crate) fn take_asset_ref_request(ctx: &egui::Context) -> Option<AssetRefRequest> {
    ctx.data_mut(|d| {
        let req = d.get_temp::<AssetRefRequest>(asset_ref_request_id());
        d.remove::<AssetRefRequest>(asset_ref_request_id());
        req
    })
}

/// The width of one of the buttons beside an asset field.
const REF_BUTTON_W: f32 = 24.0;

fn ref_buttons_width(ui: &egui::Ui, open: bool) -> f32 {
    let n = if open { 2.0 } else { 1.0 };
    n * (REF_BUTTON_W + ui.spacing().item_spacing.x)
}

/// Does the kind of file `accept` takes open in an editor? Asked of a sample
/// file of each kind that has one, so an empty field already keeps the open
/// button's place and filling it in does not move anything.
fn kind_has_editor(accept: fn(&str) -> bool) -> bool {
    const SAMPLES: &[&str] = &[
        "a.png", "a.svg", "a.flimg", "a.lua", "a.flsl", "a.md", "scenes/a.ron", "a.prefab.ron", "materials/a.ron",
        "a.actl.ron", "a.vfx.ron",
    ];
    SAMPLES.iter().any(|s| accept(s) && crate::assets::AssetEditor::of(s).is_some())
}

/// The Show in Assets button and, with `open`, the open button, for the
/// reference `current`. Both are drawn whether or not there is a file, greyed
/// out when there is none, so a field does not change shape as it is filled.
///
/// Separate from [`asset_ref_picker`] for references that are not chosen
/// from a dropdown, such as a project material a node follows.
pub(crate) fn asset_ref_buttons(ui: &mut egui::Ui, id: egui::Id, current: Option<&str>, open: bool) {
    let current = current.filter(|c| !c.is_empty());
    let name = current.map(|c| c.rsplit('/').next().unwrap_or(c));
    let label = name.map_or_else(|| "Show in Assets".to_string(), |n| format!("Show {n} in Assets"));
    let resp = ref_button(ui, id.with("locate"), "🗀", current.is_some(), &label);
    if resp.clicked()
        && let Some(r) = current
    {
        ui.data_mut(|d| d.insert_temp(asset_ref_request_id(), AssetRefRequest::Locate(r.to_string())));
    }
    resp.on_hover_text(if current.is_some() { "Show in Assets" } else { "Show in Assets — this uses no file" });
    if !open {
        return;
    }
    let editor = current.and_then(crate::assets::AssetEditor::of);
    let label = name.map_or_else(|| "Open".to_string(), |n| format!("Open {n}"));
    let resp = ref_button(ui, id.with("open"), "🖊", editor.is_some(), &label);
    if resp.clicked()
        && let Some(r) = current
    {
        ui.data_mut(|d| d.insert_temp(asset_ref_request_id(), AssetRefRequest::Open(r.to_string())));
    }
    // A picture also opens outside the engine, from the button's menu: saved
    // there, it reloads here and in the running game by itself.
    let picture = editor == Some(crate::assets::AssetEditor::Image);
    let resp = resp.on_hover_text(editor.map_or("nothing to open", |ed| ed.hover()));
    if picture && let Some(r) = current {
        resp.context_menu(|ui| {
            if ui.button("Open in the Image tab").clicked() {
                ui.data_mut(|d| d.insert_temp(asset_ref_request_id(), AssetRefRequest::Open(r.to_string())));
                ui.close();
            }
            if ui.button("Open in external editor").clicked() {
                ui.data_mut(|d| d.insert_temp(asset_ref_request_id(), AssetRefRequest::OpenExternal(r.to_string())));
                ui.close();
            }
        });
    }
}

/// A small icon button framed like the dropdown it sits beside. Its id is
/// fixed and its screen-reader label names what it does, which is also how
/// tests find and press it.
fn ref_button(ui: &mut egui::Ui, id: egui::Id, icon: &str, enabled: bool, label: &str) -> egui::Response {
    let h = ui.spacing().interact_size.y.max(20.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(REF_BUTTON_W, h), egui::Sense::hover());
    let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
    let resp = ui.interact(rect, id, sense);
    let label = label.to_string();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label.clone()));
    if ui.is_rect_visible(rect) {
        let v = if enabled { *ui.style().interact(&resp) } else { ui.visuals().widgets.noninteractive };
        ui.painter().rect(rect, v.corner_radius, v.weak_bg_fill, v.bg_stroke, egui::StrokeKind::Inside);
        let color = if enabled { v.fg_stroke.color } else { ui.visuals().weak_text_color() };
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, icon, egui::FontId::proportional(13.0), color);
    }
    resp
}

/// The dropdown behind [`asset_picker`] and [`asset_ref_picker`]; `current` is
/// the reference the field holds, when it holds one.
#[allow(clippy::too_many_arguments)]
fn picker_impl(
    ui: &mut egui::Ui,
    id: egui::Id,
    project_root: &Path,
    selected_text: &str,
    none_label: Option<&str>,
    tree: &[AssetEntry],
    accept: fn(&str) -> bool,
    width: f32,
    current: Option<&str>,
) -> Option<Option<String>> {
    let mut picked: Option<Option<String>> = None;
    // Whatever width the call site asked for, capped at what is still on screen.
    // Every picker in the editor comes through here, so this is the one place
    // that has to know: an inspector field is authored at 160 px and a docked
    // Inspector is regularly narrower than that. The popup is not
    // capped — it is an overlay, it is allowed to be wider than its panel, and
    // shrinking it would make browsing worse for no gain.
    let width = crate::responsive::fit_here_wrapping(ui, width);
    // The button stays as narrow as its inspector field, but the popup wants
    // real room to browse — enough for ~4 grid tiles across. A ComboBox can't do
    // this: its popup width is hard-wired to the button width, and forcing it
    // wider with `set_min_width` is exactly what made it resize a frame late. So
    // we drive our own button + `Popup` with an explicit, frame-stable width.
    let pw = width.max(360.0);
    let popup_id = id.with("pop");
    let open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    let btn = combo_button(ui, width, selected_text, open);
    // Set on the frame the list opens, and cleared once it has scrolled to the
    // current file: one scroll per opening, so the list is then yours to move.
    let pending_id = id.with("scroll-pending");
    egui::Popup::menu(&btn)
        .id(popup_id)
        .width(pw)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            if !open {
                ui.data_mut(|d| d.insert_temp(pending_id, true));
            }
            // A layout-only pass draws nothing, and a scroll asked for in one
            // is lost — wait for the real one.
            let scroll = ui.data(|d| d.get_temp(pending_id).unwrap_or(false)) && !ui.is_sizing_pass();
            let sel = Sel {
                text: selected_text,
                path: current.and_then(|c| crate::assets::find_ref_in_tree(tree, project_root, c)),
                scroll,
                scrolled: std::cell::Cell::new(false),
            };
            // A constant popup size: content dictating the height makes the
            // popup grow and shrink between opens (and go uselessly tiny on
            // short lists). Fixed frame, scroll inside.
            ui.set_min_width(pw);
            ui.set_min_height(430.0);
            let qid = id.with("q");
            let gid = id.with("grid");
            let mut q: String = ui.data(|d| d.get_temp(qid).unwrap_or_default());
            let mut grid: bool = ui.data(|d| d.get_temp(gid).unwrap_or(false));
            // Header: search box + list/grid layout toggle.
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut q)
                        .hint_text("🔍 search…")
                        .desired_width(pw - 64.0),
                );
                if ui.memory(|m| m.focused().is_none()) {
                    resp.request_focus();
                }
                if ui.selectable_label(!grid, "☰").on_hover_text("list").clicked() {
                    grid = false;
                }
                if ui.selectable_label(grid, "⊞").on_hover_text("grid").clicked() {
                    grid = true;
                }
            });
            ui.data_mut(|d| {
                d.insert_temp(qid, q.clone());
                d.insert_temp(gid, grid);
            });
            if none_label.is_some() || !q.is_empty() {
                ui.separator();
            }
            if let Some(nl) = none_label
                && ui.selectable_label(selected_text == nl, nl).clicked()
            {
                picked = Some(None);
                ui.data_mut(|d| d.insert_temp(qid, String::new()));
                ui.close();
            }
            let ql = q.to_lowercase();
            let _scroll_out = egui::ScrollArea::vertical().max_height(380.0).min_scrolled_height(380.0).show(ui, |ui| {
                if ql.is_empty() {
                    picker_tree(ui, tree, accept, &sel, grid, qid, &mut picked);
                } else {
                    // Flat, whole-tree search — folders don't matter here.
                    let mut hits: Vec<(String, String)> = Vec::new();
                    collect_matches(tree, accept, &ql, &mut hits);
                    hits.sort();
                    if hits.is_empty() {
                        ui.weak("no matches");
                    } else if grid {
                        ui.horizontal_wrapped(|ui| {
                            for (path, name) in &hits {
                                picker_tile(ui, path, name, &sel, qid, &mut picked);
                            }
                        });
                    } else {
                        for (path, name) in &hits {
                            picker_row(ui, path, name, &sel, qid, &mut picked);
                        }
                    }
                }
            });
            if sel.scrolled.get() {
                ui.data_mut(|d| d.remove_temp::<bool>(pending_id));
            }
            #[cfg(test)]
            ui.data_mut(|d| d.insert_temp(id.with("scroll-y"), _scroll_out.state.offset.y));
        });
    // The closed button is also a drop target: drag a matching asset from the
    // Assets tab straight onto it to fill the value (no need to open + search).
    let dropping = btn
        .dnd_hover_payload::<crate::assets::AssetPayload>()
        .is_some_and(|p| accept(&p.path));
    if dropping {
        ui.painter().rect_stroke(
            btn.rect,
            3.0,
            egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
            egui::StrokeKind::Outside,
        );
    }
    if let Some(payload) = btn.dnd_release_payload::<crate::assets::AssetPayload>()
        && accept(&payload.path)
    {
        picked = Some(Some(payload.path.clone()));
    }
    // The field shows a file's name; its folder is on hover.
    if let Some(c) = current {
        btn.on_hover_text(c);
    }
    picked.map(|opt| opt.map(|p| crate::assets::asset_rel_path(&p, project_root)))
}

/// Which row is the field's current file, and whether this frame scrolls to it.
struct Sel<'a> {
    /// What the field shows, matched by name when there is no reference to
    /// resolve (a picker that is not a field, or a file that is missing).
    text: &'a str,
    /// The current reference's file, spelled as the tree spells it.
    path: Option<String>,
    scroll: bool,
    /// Set once the current row has been scrolled to.
    scrolled: std::cell::Cell<bool>,
}

impl Sel<'_> {
    fn is(&self, path: &str, name: &str) -> bool {
        match &self.path {
            Some(p) => p == path,
            None => self.text == name || self.text == path,
        }
    }

    /// Bring the current row into view on the frame the list opens.
    fn follow(&self, resp: &egui::Response) {
        if self.scroll {
            resp.scroll_to_me(Some(egui::Align::Center));
            self.scrolled.set(true);
        }
    }

    /// Does the folder `kids` hold the current file? It is opened if so,
    /// whatever was folded last time.
    fn inside(&self, kids: &[AssetEntry]) -> bool {
        self.scroll && self.path.as_deref().is_some_and(|p| dir_holds(kids, p))
    }
}

fn dir_holds(entries: &[AssetEntry], path: &str) -> bool {
    entries.iter().any(|e| match e {
        AssetEntry::Dir(_, kids) => dir_holds(kids, path),
        AssetEntry::File { path: p, .. } => p == path,
    })
}

/// A ComboBox-styled button (framed box, left-aligned selected text clipped so it
/// can't run under a right-aligned ▼). We roll our own so the dropdown [`Popup`]
/// can be much wider than this button — see [`asset_picker`].
fn combo_button(ui: &mut egui::Ui, width: f32, text: &str, open: bool) -> egui::Response {
    let h = ui.spacing().interact_size.y.max(20.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, h), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, true, text));
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let visuals = if open {
        ui.visuals().widgets.open
    } else {
        *ui.style().interact(&resp)
    };
    ui.painter().rect(
        rect,
        visuals.corner_radius,
        visuals.weak_bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        egui::pos2(rect.right() - 12.0, rect.center().y),
        egui::Align2::CENTER_CENTER,
        "⏷",
        egui::FontId::proportional(12.0),
        visuals.fg_stroke.color,
    );
    // Clip the label to its own sub-rect so a long name is cut off cleanly rather
    // than overlapping the arrow.
    let text_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 8.0, rect.top()),
        egui::pos2(rect.right() - 22.0, rect.bottom()),
    );
    ui.painter_at(text_rect).text(
        egui::pos2(text_rect.left(), text_rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(13.0),
        visuals.fg_stroke.color,
    );
    resp
}

/// True if `entries` (recursively) hold at least one file passing `accept` — so
/// empty branches are pruned from the picker.
fn dir_has_match(entries: &[AssetEntry], accept: fn(&str) -> bool) -> bool {
    entries.iter().any(|e| match e {
        AssetEntry::Dir(_, kids) => dir_has_match(kids, accept),
        AssetEntry::File { path, .. } => accept(path),
    })
}

/// Gather every accepted file whose path matches the (lowercased) query.
fn collect_matches(
    entries: &[AssetEntry],
    accept: fn(&str) -> bool,
    ql: &str,
    out: &mut Vec<(String, String)>,
) {
    for e in entries {
        match e {
            AssetEntry::Dir(_, kids) => collect_matches(kids, accept, ql, out),
            AssetEntry::File { name, path } if accept(path) && path.to_lowercase().contains(ql) => {
                out.push((path.clone(), name.clone()));
            }
            AssetEntry::File { .. } => {}
        }
    }
}

/// Render the foldered tree: collapsible dirs (pruned to those with matches),
/// files as list rows or grid tiles.
fn picker_tree(
    ui: &mut egui::Ui,
    entries: &[AssetEntry],
    accept: fn(&str) -> bool,
    cur: &Sel,
    grid: bool,
    qid: egui::Id,
    picked: &mut Option<Option<String>>,
) {
    // Files of this level first (grid: wrapped tiles; list: rows), then folders.
    let files: Vec<(&str, &str)> = entries
        .iter()
        .filter_map(|e| match e {
            AssetEntry::File { name, path } if accept(path) => Some((path.as_str(), name.as_str())),
            _ => None,
        })
        .collect();
    if grid {
        ui.horizontal_wrapped(|ui| {
            for (path, name) in &files {
                picker_tile(ui, path, name, cur, qid, picked);
            }
        });
    } else {
        for (path, name) in &files {
            picker_row(ui, path, name, cur, qid, picked);
        }
    }
    for e in entries {
        if let AssetEntry::Dir(name, kids) = e
            && dir_has_match(kids, accept)
        {
            let mut header = egui::CollapsingHeader::new(format!("🗀 {name}"))
                .id_salt(("pick-dir", name.as_str()))
                .default_open(true);
            if cur.inside(kids) {
                header = header.open(Some(true));
            }
            header.show(ui, |ui| {
                picker_tree(ui, kids, accept, cur, grid, qid, picked);
            });
        }
    }
}

/// One condensed list row: icon + name, hover shows the full path.
fn picker_row(
    ui: &mut egui::Ui,
    path: &str,
    name: &str,
    cur: &Sel,
    qid: egui::Id,
    picked: &mut Option<Option<String>>,
) {
    let (icon, color) = asset_kind_icon(path);
    let sel = cur.is(path, name);
    let text = egui::RichText::new(format!("{icon} {name}")).color(if sel {
        ui.visuals().selection.stroke.color
    } else {
        color.gamma_multiply(1.0)
    });
    let resp = ui.selectable_label(sel, text);
    if sel {
        cur.follow(&resp);
    }
    if resp.on_hover_text(path).clicked() {
        *picked = Some(Some(path.to_string()));
        ui.data_mut(|d| d.insert_temp(qid, String::new()));
        ui.close();
    }
}

/// One grid tile: a live texture thumbnail (or the type icon) over the name.
fn picker_tile(
    ui: &mut egui::Ui,
    path: &str,
    name: &str,
    cur: &Sel,
    qid: egui::Id,
    picked: &mut Option<Option<String>>,
) {
    let sel = cur.is(path, name);
    let size = egui::vec2(72.0, 72.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if sel {
        cur.follow(&resp);
    }
    let p = ui.painter_at(rect);
    let bg = if sel {
        ui.visuals().selection.bg_fill.gamma_multiply(0.5)
    } else if resp.hovered() {
        ui.visuals().widgets.hovered.bg_fill
    } else {
        ui.visuals().faint_bg_color
    };
    p.rect_filled(rect.shrink(2.0), 4.0, bg);
    if sel {
        p.rect_stroke(
            rect.shrink(2.0),
            4.0,
            egui::Stroke::new(1.5, ui.visuals().selection.stroke.color),
            egui::StrokeKind::Inside,
        );
    }
    let img_rect = egui::Rect::from_min_size(rect.min + egui::vec2(14.0, 6.0), egui::vec2(44.0, 44.0));
    if is_texture(path) && let Some(tex) = tex_thumb(ui, path) {
        egui::Image::new(&tex).paint_at(ui, img_rect);
    } else {
        let (icon, color) = asset_kind_icon(path);
        p.text(img_rect.center(), egui::Align2::CENTER_CENTER, icon, egui::FontId::proportional(26.0), color);
    }
    p.text(
        egui::pos2(rect.center().x, rect.bottom() - 10.0),
        egui::Align2::CENTER_CENTER,
        truncate_label(name, 12),
        egui::FontId::proportional(10.0),
        ui.visuals().text_color(),
    );
    let resp = resp.on_hover_text(path);
    if resp.clicked() {
        *picked = Some(Some(path.to_string()));
        ui.data_mut(|d| d.insert_temp(qid, String::new()));
        ui.close();
    }
}

/// A cached, downscaled egui thumbnail (at most `max` px on the long side) for a
/// texture path — loaded from disk once, then kept in egui memory keyed by
/// (path, max) so callers don't re-read every frame. Used by the picker grid
/// (small) and the spritesheet cell picker (larger).
pub(crate) fn asset_thumb(ui: &egui::Ui, path: &str, max: usize) -> Option<egui::TextureHandle> {
    let tid = egui::Id::new(("asset-thumb", path, max));
    if let Some(h) = ui.data(|d| d.get_temp::<egui::TextureHandle>(tid)) {
        return Some(h);
    }
    // Budget a few disk loads per frame so opening a big folder doesn't hitch;
    // unloaded tiles fall back to the icon and fill in over the next frames.
    let budget_id = egui::Id::new("asset-thumb-budget");
    let spent: u32 = ui.data(|d| d.get_temp(budget_id).unwrap_or(0));
    if spent >= 8 {
        ui.ctx().request_repaint();
        return None;
    }
    let img = floptle_assets::load_texture(Path::new(path))?;
    let color = downscale_rgba(&img.pixels, img.width as usize, img.height as usize, max);
    let h = ui.ctx().load_texture(format!("thumb:{max}:{path}"), color, egui::TextureOptions::LINEAR);
    ui.data_mut(|d| {
        d.insert_temp(tid, h.clone());
        d.insert_temp(budget_id, spent + 1);
    });
    Some(h)
}

fn tex_thumb(ui: &egui::Ui, path: &str) -> Option<egui::TextureHandle> {
    asset_thumb(ui, path, 48)
}

/// An image's true size in pixels, decoded once and then cached in egui memory
/// for the session.
///
/// Separate from [`asset_thumb`] because a thumbnail is capped — asking a
/// 512-px thumbnail how big its sheet is answers 512, and a caller dividing that
/// into a tile grid gets a plausible wrong number instead of an error. That is
/// the whole reason this exists rather than `handle.size()`.
///
/// `None` on the first call for a path only if the file cannot be read; the
/// decode is done eagerly because the answer is four bytes and callers are
/// laying out a grid around it.
pub(crate) fn asset_size(ui: &egui::Ui, path: &str) -> Option<(u32, u32)> {
    let id = egui::Id::new(("asset-size", path));
    if let Some(v) = ui.data(|d| d.get_temp::<(u32, u32)>(id)) {
        return Some(v);
    }
    let img = floptle_assets::load_texture(Path::new(path))?;
    let v = (img.width, img.height);
    ui.data_mut(|d| d.insert_temp(id, v));
    Some(v)
}

/// The **spritesheet cell picker**: a clickable grid of the sheet's cells (the
/// current one ringed gold) plus a `cell` number field. Draws nothing and
/// returns `false` when the grid is 1×1 — a texture is a sheet only if its asset
/// settings say so.
///
/// One widget, used by both the UI element inspector and the Material editor, so
/// picking a frame reads identically wherever a sheet is used — same row-major
/// order, same ring, same hint. `id` salts the per-caller egui state (scroll
/// position), `cell` is edited in place.
pub(crate) fn sheet_cell_picker(
    ui: &mut egui::Ui,
    id: egui::Id,
    texture: &str,
    cols: u32,
    rows: u32,
    cell: &mut u32,
) -> bool {
    if cols.saturating_mul(rows) <= 1 {
        return false;
    }
    // **A grid nobody can use, and a frame nobody gets back.** This draws one
    // button per cell with no virtualisation, so a 256×256 sheet is 65,536
    // allocations, strokes and format! calls every frame — an effective freeze
    // reached by dragging a number. Past this the numbers still work; only the
    // picture is withheld, with a line saying so.
    const MAX_PICKER_CELLS: u32 = 64 * 64;
    if cols.saturating_mul(rows) > MAX_PICKER_CELLS {
        crate::responsive::para(
            ui,
            egui::RichText::new(format!(
                "{cols}×{rows} is too many cells to show — set the cell number by hand"
            ))
            .weak()
            .small(),
        );
        return false;
    }
    let mut changed = false;
    ui.label(format!("sprite cell ({cols}×{rows} sheet)"));
    if let Some(sheet) = asset_thumb(ui, texture, 256) {
        // The grid is a grid: row 3 of the sheet has to stay row 3, so it cannot
        // reflow the way a tool strip does. What it can do is shrink, and it has
        // to shrink all the way — a floor here would be a floor the panel is
        // allowed to go below, and then the right-hand columns are simply not on
        // screen. A 6 px cell in a sliver of a panel is honest and comes back the
        // moment the panel widens; a cropped sheet is not.
        // The gap between cells counts. Dividing the room by the column count
        // alone leaves `(cols - 1) × item_spacing` of overhang — 56 px for an
        // 8-wide sheet in a 160 px panel, which in the Inspector (no horizontal
        // scrollbar) is right-hand columns that simply are not on screen.
        let gap = ui.spacing().item_spacing.x;
        let room = crate::responsive::fit_here(ui, f32::INFINITY);
        let per = (room - gap * (cols.saturating_sub(1)) as f32) / cols as f32;
        let cell_px = per.clamp(2.0, 48.0);
        egui::ScrollArea::vertical().max_height(180.0).id_salt(id).show(ui, |ui| {
            for r in 0..rows {
                ui.horizontal(|ui| {
                    for c in 0..cols {
                        let idx = r * cols + c;
                        let (rect, resp) =
                            ui.allocate_exact_size(egui::vec2(cell_px, cell_px), egui::Sense::click());
                        let uv = egui::Rect::from_min_max(
                            egui::pos2(c as f32 / cols as f32, r as f32 / rows as f32),
                            egui::pos2((c + 1) as f32 / cols as f32, (r + 1) as f32 / rows as f32),
                        );
                        egui::Image::new(&sheet).uv(uv).paint_at(ui, rect);
                        let current = *cell == idx;
                        let ring = if current {
                            egui::Color32::from_rgb(255, 200, 60)
                        } else if resp.hovered() {
                            egui::Color32::from_gray(200)
                        } else {
                            egui::Color32::from_gray(90)
                        };
                        ui.painter().rect_stroke(
                            rect,
                            1.0,
                            egui::Stroke::new(if current { 2.0 } else { 1.0 }, ring),
                            egui::StrokeKind::Inside,
                        );
                        if resp.on_hover_text(format!("cell {idx}")).clicked() {
                            *cell = idx;
                            changed = true;
                        }
                    }
                });
            }
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("cell");
        let mut n = *cell;
        if ui.add(egui::DragValue::new(&mut n).range(0..=(cols * rows - 1))).changed() {
            *cell = n;
            changed = true;
        }
        crate::responsive::para(
            ui,
            egui::RichText::new("animate this (stepped property track) for sprite animation")
                .weak()
                .small(),
        );
    });
    changed
}

/// Box-downscale interleaved RGBA to at most `max` px on the long side — keeps
/// thumbnails tiny in GPU memory regardless of the source texture's size.
fn downscale_rgba(px: &[u8], w: usize, h: usize, max: usize) -> egui::ColorImage {
    if w == 0 || h == 0 {
        return egui::ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 0]);
    }
    let scale = (max as f32 / w.max(h) as f32).min(1.0);
    let (nw, nh) = ((w as f32 * scale).max(1.0) as usize, (h as f32 * scale).max(1.0) as usize);
    if nw == w && nh == h {
        return egui::ColorImage::from_rgba_unmultiplied([w, h], px);
    }
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        let sy = y * h / nh;
        for x in 0..nw {
            let sx = x * w / nw;
            let si = (sy * w + sx) * 4;
            let di = (y * nw + x) * 4;
            out[di..di + 4].copy_from_slice(&px[si..si + 4]);
        }
    }
    egui::ColorImage::from_rgba_unmultiplied([nw, nh], &out)
}

/// A ComboBox over a long asset list with a search box. The search field
/// Auto-focuses when the popup opens (type immediately, no click needed),
/// clicking inside the popup does not close it (CloseOnClickOutside), and
/// picking an entry closes explicitly. Returns `Some(pick)` when something was
/// chosen this frame — `Some(None)` is the `none_label` entry.
///
/// Every long-list dropdown (textures, models) goes through here so they all
/// behave identically.
pub(crate) fn searchable_picker(
    ui: &mut egui::Ui,
    id: egui::Id,
    selected_text: &str,
    none_label: Option<&str>,
    items: &[String],
    width: f32,
) -> Option<Option<String>> {
    let mut picked: Option<Option<String>> = None;
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected_text.to_string())
        .width(width)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            let sid = id.with("search");
            let mut q: String = ui.data_mut(|d| d.get_temp(sid).unwrap_or_default());
            let resp = ui.add(
                egui::TextEdit::singleline(&mut q).hint_text("🔍 search…").desired_width(f32::INFINITY),
            );
            // Grab the keyboard the moment the popup opens.
            if ui.memory(|m| m.focused().is_none()) {
                resp.request_focus();
            }
            ui.data_mut(|d| d.insert_temp(sid, q.clone()));
            let done = |ui: &mut egui::Ui| {
                ui.data_mut(|d| d.insert_temp(sid, String::new()));
                ui.close();
            };
            if let Some(nl) = none_label
                && ui.selectable_label(selected_text == nl, nl).clicked()
            {
                picked = Some(None);
                done(ui);
            }
            let ql = q.to_lowercase();
            egui::ScrollArea::vertical().max_height(300.0).min_scrolled_height(300.0).show(ui, |ui| {
                for p in items.iter().filter(|p| ql.is_empty() || p.to_lowercase().contains(&ql)) {
                    let name = p.rsplit('/').next().unwrap_or(p);
                    if ui
                        .selectable_label(selected_text == name, name)
                        .on_hover_text(p.as_str())
                        .clicked()
                    {
                        picked = Some(Some(p.clone()));
                        done(ui);
                    }
                }
            });
        });
    picked
}

#[cfg(test)]
mod asset_ref_tests {
    use super::*;
    use egui_kittest::kittest::{NodeT, Queryable};
    use std::path::Path;

    fn file(rel: &str) -> AssetEntry {
        let name = rel.rsplit('/').next().unwrap().to_string();
        AssetEntry::File { name, path: format!("/project/{rel}") }
    }

    /// A project with the texture two folders down, beside folders of others.
    fn tree() -> Vec<AssetEntry> {
        vec![
            AssetEntry::Dir(
                "textures".into(),
                vec![
                    file("textures/grass.png"),
                    AssetEntry::Dir("props".into(), vec![file("textures/props/Level.png")]),
                ],
            ),
            AssetEntry::Dir("shaders".into(), vec![file("shaders/water.flsl")]),
        ]
    }

    /// An editor on that project.
    fn editor() -> crate::Editor {
        crate::Editor { project_root: "/project".into(), asset_tree: tree(), ..Default::default() }
    }

    /// The Material section drawn headlessly, with a texture in a nested
    /// folder and the built-in shader.
    fn material_section<'a>() -> egui_kittest::Harness<'a> {
        let mut m = floptle_core::Material { texture: Some("textures/props/Level.png".into()), ..Default::default() };
        let tree = tree();
        let (flsl, sdf) = (crate::shaders::FlslCache::new(), crate::shaders::SdfCache::new());
        let settings = std::collections::HashMap::new();
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(420.0, 900.0)).build_ui(move |ui| {
            let _ = crate::inspector::material_core_ui(ui, &mut m, &tree, Path::new("/project"), &flsl, &sdf, &settings);
        });
        h.run();
        h
    }

    /// **Show in Assets on a texture field selects that file in the Assets
    /// tab**, in its own folder two levels down, with the folder open.
    #[test]
    fn show_in_assets_on_a_texture_field_selects_it_in_its_nested_folder() {
        let mut h = material_section();
        h.get_by_label("Show Level.png in Assets").click();
        h.run();
        let req = take_asset_ref_request(&h.ctx);
        assert_eq!(req, Some(AssetRefRequest::Locate("textures/props/Level.png".into())));

        let mut ed = editor();
        let mut cmd = crate::EditorCmd::default();
        ed.apply_asset_ref_request(req.unwrap(), &mut cmd);
        assert_eq!(ed.selected_asset.as_deref(), Some("/project/textures/props/Level.png"));
        assert_eq!(ed.asset_selection, vec!["/project/textures/props/Level.png".to_string()]);
        assert_eq!(ed.assets_grid_dir, Path::new("/project/textures/props"), "the grid opens the file's folder");
        assert_eq!(ed.asset_browse.reveal.as_deref(), Some("/project/textures/props/Level.png"), "the tab scrolls to it");
    }

    /// **The open button on an image opens it in the Image tab**, and a field
    /// with no file (the built-in shader) asks for nothing.
    #[test]
    fn the_open_button_on_an_image_opens_the_image_tab() {
        let mut h = material_section();
        h.get_by_label("Open Level.png").click();
        h.run();
        let req = take_asset_ref_request(&h.ctx);
        assert_eq!(req, Some(AssetRefRequest::Open("textures/props/Level.png".into())));
        let mut ed = editor();
        let mut cmd = crate::EditorCmd::default();
        ed.apply_asset_ref_request(req.unwrap(), &mut cmd);
        assert_eq!(cmd.open_image.as_deref(), Some("/project/textures/props/Level.png"));
        assert!(ed.selected_asset.is_none(), "opening is not selecting");

        // Every field with no file: greyed out, and pressing does nothing.
        let empty: Vec<_> = h.query_all_by_label("Show in Assets").collect();
        assert!(!empty.is_empty(), "the built-in shader field still has its button");
        for b in empty {
            b.click();
        }
        h.run();
        assert_eq!(take_asset_ref_request(&h.ctx), None);
    }

    /// **Right-clicking the open button on a picture offers "Open in external
    /// editor"**, which asks for the picture to go to the program named in
    /// Preferences rather than the Image tab.
    #[test]
    fn right_clicking_open_on_a_picture_opens_it_in_the_external_editor() {
        let mut h = material_section();
        h.get_by_label("Open Level.png").click_secondary();
        h.run();
        h.get_by_label("Open in external editor").click();
        h.run();
        let req = take_asset_ref_request(&h.ctx);
        assert_eq!(req, Some(AssetRefRequest::OpenExternal("textures/props/Level.png".into())));
        let mut ed = editor();
        let mut cmd = crate::EditorCmd::default();
        ed.apply_asset_ref_request(req.unwrap(), &mut cmd);
        assert_eq!(cmd.open_in_image_editor.as_deref(), Some("textures/props/Level.png"));
        assert!(cmd.open_image.is_none(), "not the Image tab as well");
    }

    /// The editor each kind of file opens in, and the kinds with none.
    #[test]
    fn each_kind_opens_in_its_own_editor() {
        use crate::assets::AssetEditor;
        for (path, want) in [
            ("textures/a.png", Some(AssetEditor::Image)),
            ("art/a.flimg", Some(AssetEditor::Image)),
            ("shaders/a.flsl", Some(AssetEditor::Code)),
            ("scripts/a.lua", Some(AssetEditor::Code)),
            ("scenes/level.ron", Some(AssetEditor::Scene)),
            ("scenes/crate.prefab.ron", Some(AssetEditor::Prefab)),
            ("materials/Brick.ron", Some(AssetEditor::Material)),
            ("anim/hero.actl.ron", Some(AssetEditor::AnimGraph)),
            ("vfx/spark.vfx.ron", Some(AssetEditor::Particles)),
            ("models/crate.glb", None),
            ("audio/step.ogg", None),
            ("fonts/Pixel.ttf", None),
        ] {
            assert_eq!(AssetEditor::of(path), want, "{path}");
        }
        assert!(kind_has_editor(crate::assets::is_texture));
        assert!(kind_has_editor(crate::assets::is_shader));
        assert!(!kind_has_editor(crate::assets::is_audio));
        assert!(!kind_has_editor(crate::assets::is_model));
    }

    /// **The dropdown opens at the current file**: scrolled down to it past a
    /// long list, its folders open, and that row — not another file of the
    /// same name in another folder — highlighted.
    #[test]
    fn the_dropdown_opens_scrolled_to_the_current_file() {
        let mut root: Vec<AssetEntry> = (0..60).map(|i| file(&format!("f{i:02}.png"))).collect();
        root.push(AssetEntry::Dir("other".into(), vec![file("other/Target.png")]));
        root.push(AssetEntry::Dir(
            "textures".into(),
            vec![AssetEntry::Dir("deep".into(), vec![file("textures/deep/Target.png")])],
        ));
        let id = egui::Id::new("probe-picker");
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 700.0)).build_ui(move |ui| {
            let _ = asset_ref_picker(
                ui,
                id,
                Path::new("/project"),
                Some("textures/deep/Target.png"),
                "Target.png",
                Some("none"),
                &root,
                crate::assets::is_texture,
                160.0,
            );
        });
        h.run();
        let scroll_y = |h: &egui_kittest::Harness| h.ctx.data(|d| d.get_temp::<f32>(id.with("scroll-y")));
        assert_eq!(scroll_y(&h), None, "the list is closed");
        h.get_by_role_and_label(egui::accesskit::Role::ComboBox, "Target.png").click();
        for _ in 0..4 {
            h.run();
        }
        let y = scroll_y(&h).expect("the list opened");
        assert!(y > 100.0, "the list did not scroll to the current file (offset {y})");
        // The list's rows read "<icon> Target.png"; the field and its buttons
        // carry the name too.
        let rows: Vec<_> = h
            .query_all_by_label_contains(" Target.png")
            .filter(|n| n.accesskit_node().label().is_some_and(|l| !l.starts_with("Open") && !l.starts_with("Show")))
            .collect();
        assert_eq!(rows.len(), 2, "both files of that name are listed");
        let selected: Vec<bool> = rows.iter().map(|n| n.accesskit_node().toggled() == Some(egui::accesskit::Toggled::True)).collect();
        assert_eq!(selected, [false, true], "only the current file's row is highlighted");
        // Once only: the list is then the user's to scroll.
        assert!(h.ctx.data(|d| d.get_temp::<bool>(id.with("scroll-pending"))).is_none());
    }
}
