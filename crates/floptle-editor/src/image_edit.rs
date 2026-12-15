//! The 🖼 Image tab's canvas: view transform, tool state machine, input,
//! overlays and the tab-local undo stack.
//!
//! The kernel (`floptle-image`) owns every pixel operation; this file owns the
//! *interaction* — where the canvas is on screen, which gesture is in flight,
//! what the overlays draw, and what a stroke costs in undo.
//!
//! Two house rules shape the whole thing:
//!
//! - **Nothing moves on its own.** The view is never re-centred, re-fitted or
//!   re-zoomed except when you ask (`0` fits, `Ctrl+0` is 100 %). Opening a
//!   document is the one exception, and only because there is no previous view.
//! - **The pixel grid is sacred.** In Pixel mode the zoom snaps to integer
//!   factors and the pan snaps to whole texels, so one image pixel is always an
//!   integer number of screen pixels and the grid can't shimmer.
//!
//! Undo is **tab-local** and must never reach `Editor::push_history` — that
//! snapshots the whole scene, and a scene snapshot per brush stroke would be
//! absurd. It's cheap here because `TileGrid` is copy-on-write: an undo entry is
//! a document clone, which costs one `Arc` bump per resident tile.

use std::path::PathBuf;
use floptle_core::time::SystemTime;

use egui::{Color32, Pos2, Rect as ERect, Sense, Stroke as EStroke, Vec2};
use floptle_image::brush::{Brush, BrushMode, DabCtx, GradientKind, StrokeState};
use floptle_image::composite;
use floptle_image::doc::{Image, LayerKind, Mode, VectorCache, ViewRender};
use floptle_image::select::{Mask, SelectOp};
use floptle_image::shapes::{self, Arrange, FillStyle};
use floptle_image::vector::{NodeKind, Paint, Stroke as VStroke, VNode, VPath};
use floptle_image::{Palette, Rect};

/// How many document snapshots the tab-local undo keeps.
const UNDO_DEPTH: usize = 64;
/// Rate limit for rebuilding the layer thumbnails.
const THUMB_EVERY: std::time::Duration = std::time::Duration::from_millis(400);

/// Which canvas tool is armed. Tab-local and keyed by letters — the viewport's
/// `Tool` digits are full (`gizmo.rs`), and these only apply while this tab has
/// focus, exactly like the ◈ Shaders canvas.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum ImgTool {
    #[default]
    Pencil,
    Brush,
    Eraser,
    Bucket,
    Gradient,
    Line,
    Rectangle,
    Ellipse,
    SelectRect,
    SelectEllipse,
    Lasso,
    Wand,
    Move,
    Eyedropper,
    /// Vector: click a shape to pick it up, on any layer; drag it, scale it by
    /// a corner, turn it by the handle above. Scratch's arrow.
    Select,
    /// Vector: drag nodes, double-click to toggle corner↔curve, click an edge to
    /// insert. The Scratch model.
    Reshape,
    /// Vector: click to lay down nodes, Enter/close to finish.
    Pen,
    /// Free transform: lift the selection (or the layer) and move / scale /
    /// rotate it with handles until you commit.
    Transform,
    /// Type into the image. Rasterized through the editor's own font stack, so
    /// it looks exactly like the text everywhere else in the engine.
    Text,
}

impl ImgTool {
    pub(crate) const ALL: [ImgTool; 19] = [
        ImgTool::Pencil,
        ImgTool::Brush,
        ImgTool::Eraser,
        ImgTool::Bucket,
        ImgTool::Gradient,
        ImgTool::Line,
        ImgTool::Rectangle,
        ImgTool::Ellipse,
        ImgTool::SelectRect,
        ImgTool::SelectEllipse,
        ImgTool::Lasso,
        ImgTool::Wand,
        ImgTool::Move,
        ImgTool::Eyedropper,
        ImgTool::Select,
        ImgTool::Reshape,
        ImgTool::Pen,
        ImgTool::Transform,
        ImgTool::Text,
    ];

    /// Label + the single-key shortcut, for the tool strip's tooltip.
    pub(crate) fn label(self) -> (&'static str, &'static str) {
        match self {
            ImgTool::Pencil => ("Pencil (a shape, on a vector layer)", "B"),
            ImgTool::Brush => ("Brush (a shape, on a vector layer)", "B"),
            ImgTool::Eraser => ("Eraser", "E"),
            ImgTool::Bucket => ("Fill (pixels, or the shape clicked)", "G"),
            ImgTool::Gradient => ("Gradient", "Shift+G"),
            ImgTool::Line => ("Line", "L"),
            ImgTool::Rectangle => ("Rectangle", "U"),
            ImgTool::Ellipse => ("Ellipse", "Shift+U"),
            ImgTool::SelectRect => ("Select box", "M"),
            ImgTool::SelectEllipse => ("Select ellipse", "Shift+M"),
            ImgTool::Lasso => ("Lasso", "Q"),
            ImgTool::Wand => ("Magic wand", "W"),
            ImgTool::Move => ("Move layer", "Shift+V"),
            ImgTool::Eyedropper => ("Eyedropper", "I"),
            ImgTool::Select => ("Select shapes (vector)", "V"),
            ImgTool::Reshape => ("Reshape (vector)", "A"),
            ImgTool::Pen => ("Pen (vector)", "P"),
            ImgTool::Transform => ("Free transform", "Ctrl+T"),
            ImgTool::Text => ("Text", "T"),
        }
    }

    fn is_select(self) -> bool {
        matches!(
            self,
            ImgTool::SelectRect | ImgTool::SelectEllipse | ImgTool::Lasso | ImgTool::Wand
        )
    }

    fn is_paint(self) -> bool {
        matches!(self, ImgTool::Pencil | ImgTool::Brush | ImgTool::Eraser)
    }
}

/// A gesture in flight.
#[derive(Clone, Debug)]
pub(crate) enum Drag {
    /// Freehand painting.
    Stroke,
    /// A shape or marquee being dragged out: the anchor, in canvas pixels.
    Box { from: (f32, f32) },
    /// A gradient being dragged out.
    Gradient { from: (f32, f32) },
    /// Lasso point accumulation.
    Lasso,
    /// Moving the active layer: pointer anchor + the layer's offset at grab.
    MoveLayer { from: (f32, f32), offset: (i32, i32) },
    /// Dragging a vector node: path index, node index, and whether a handle.
    /// A node dragged while others are picked too moves them all: `from` is
    /// where the press was and `starts` where each picked node began.
    VectorNode { path: usize, node: usize, handle: Option<bool>, from: (f32, f32), starts: Vec<((usize, usize), [f32; 2])> },
    /// A box being dragged out to pick shapes (Select) or nodes (Reshape).
    Marquee { from: (f32, f32) },
    /// The picked shapes being moved, scaled or turned (through the
    /// transform session, which holds the grab).
    Shapes,
    /// A brush stroke on a vector layer, becoming a shape on release; the
    /// points gather in `lasso`.
    VectorBrush,
}

/// The destructive filters, offered with a live preview rather than a blind
/// "apply and see". Each one re-runs from a snapshot every time a slider moves,
/// which is affordable precisely because a document clone is `Arc` bumps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FilterKind {
    Blur,
    Sharpen,
    Noise,
    Pixelate,
    Offset,
    Seamless,
    NormalMap,
}

impl FilterKind {
    pub(crate) const ALL: [FilterKind; 7] = [
        FilterKind::Blur,
        FilterKind::Sharpen,
        FilterKind::Noise,
        FilterKind::Pixelate,
        FilterKind::Offset,
        FilterKind::Seamless,
        FilterKind::NormalMap,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            FilterKind::Blur => "Blur",
            FilterKind::Sharpen => "Sharpen",
            FilterKind::Noise => "Noise",
            FilterKind::Pixelate => "Pixelate",
            FilterKind::Offset => "Offset (wrap)",
            FilterKind::Seamless => "Make seamless",
            FilterKind::NormalMap => "Normal map from height",
        }
    }

    pub(crate) fn hint(self) -> &'static str {
        match self {
            FilterKind::Blur => "gaussian-ish, premultiplied so transparent edges don't darken",
            FilterKind::Sharpen => "unsharp mask",
            FilterKind::Noise => "grain",
            FilterKind::Pixelate => "average each block — how the texture reads at a lower resolution",
            FilterKind::Offset => "roll the image, wrapping — brings tiling seams into the middle",
            FilterKind::Seamless => "mirror-blend both edge bands so the image tiles without a seam",
            FilterKind::NormalMap => "read the luminance as height and write a tangent-space normal",
        }
    }

    /// `(label, which param, range)` — param 0 is `a`, param 1 is `b`.
    pub(crate) fn sliders(self) -> Vec<(&'static str, usize, std::ops::RangeInclusive<f32>)> {
        match self {
            FilterKind::Blur => vec![("radius", 0, 0.5..=32.0)],
            FilterKind::Sharpen => vec![("amount", 0, 0.0..=3.0), ("radius", 1, 0.5..=8.0)],
            FilterKind::Noise => vec![("amount", 0, 0.0..=1.0)],
            FilterKind::Pixelate => vec![("block", 0, 2.0..=64.0)],
            FilterKind::Offset => vec![("x", 0, -1.0..=1.0), ("y", 1, -1.0..=1.0)],
            FilterKind::Seamless => vec![("band", 0, 1.0..=256.0)],
            FilterKind::NormalMap => vec![("strength", 0, 0.1..=8.0)],
        }
    }

    fn defaults(self) -> (f32, f32) {
        match self {
            FilterKind::Blur => (2.0, 0.0),
            FilterKind::Sharpen => (0.6, 1.0),
            FilterKind::Noise => (0.15, 0.0),
            FilterKind::Pixelate => (4.0, 0.0),
            FilterKind::Offset => (0.5, 0.5),
            FilterKind::Seamless => (24.0, 0.0),
            FilterKind::NormalMap => (2.0, 0.0),
        }
    }
}

/// A filter mid-preview: its parameters and the document it started from.
#[derive(Clone)]
pub(crate) struct FilterState {
    pub(crate) kind: FilterKind,
    pub(crate) a: f32,
    pub(crate) b: f32,
    pub(crate) mono: bool,
    base: Image,
}

/// See [`ImageEditState::view_tex`].
pub(crate) struct ViewTex {
    tex: egui::TextureHandle,
    size: (u32, u32),
    /// The document pixels it shows.
    region: Rect,
    zoom: f32,
    ppp: f32,
    frame: usize,
}

/// A free transform in flight: the lifted pixels and where they're going.
///
/// Same shape as the filter preview — a snapshot of the document plus live
/// parameters, re-applied from the snapshot on every change — so the result
/// never compounds and Cancel is exact.
#[derive(Clone)]
pub(crate) struct XformSession {
    base: Image,
    /// The lifted pixels, `rect`-sized straight RGBA.
    src: Vec<u8>,
    /// Where they came from, in canvas space.
    rect: Rect,
    pub(crate) xf: floptle_image::transform::Xform,
    grab: Option<XformGrab>,
    /// Whether `rect` is cleared from the layer before the pixels are re-laid.
    /// True for a transform (the pixels are being *moved*), false for a paste
    /// (they came from the clipboard — clearing would eat what's underneath).
    lift: bool,
    /// A vector session: the shapes on the active layer that move (indices
    /// into its paths). They are transformed as shapes, so they stay sharp
    /// and stay editable; `src` is empty.
    vector: Option<Vec<usize>>,
    /// Those shapes as they were when the session opened, in the same order:
    /// each preview redraws them from here, so the transform never compounds
    /// and nothing else in the document is copied per frame.
    shapes: Vec<VPath>,
}

impl XformSession {
    /// The lifted region's width in canvas pixels — the "before" of a scale, so
    /// the numeric editor can offer an output size instead of only a factor.
    pub(crate) fn source_w(&self) -> u32 {
        self.rect.w
    }

    pub(crate) fn source_h(&self) -> u32 {
        self.rect.h
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum XformGrab {
    /// Dragging the body: the canvas point grabbed, and the translate at grab.
    Move { from: (f32, f32), translate: (f32, f32) },
    /// Dragging a corner (0 = top-left, clockwise): its local offset from the
    /// pivot at grab time, and the scale at grab time.
    Scale { local: (f32, f32), scale: (f32, f32) },
    /// Dragging the rotate handle: the angle grabbed at, and the rotation then.
    Rotate { from: f32, rotate: f32 },
}

/// Text being typed into the image, previewed live.
#[derive(Clone)]
pub(crate) struct TextSession {
    base: Image,
    /// Top-left of the text block, canvas space.
    pub(crate) at: (f32, f32),
    pub(crate) text: String,
    pub(crate) size: f32,
    /// The rasterized block (RGBA, its own size), rebuilt when anything changes.
    bitmap: Option<(Vec<u8>, u32, u32)>,
    /// The bitmap needs rebuilding from the font atlas (needs an egui Context).
    dirty: bool,
    /// The panel's field should claim the keyboard — once, on the frame the
    /// block is placed. Asking every frame is a focus trap: nothing else in the
    /// tab can be clicked and Escape can never be seen, because the field takes
    /// focus straight back.
    focus: bool,
}

/// The New / Resize / Scale form.
#[derive(Clone, Debug)]
pub(crate) struct NewForm {
    pub(crate) w: u32,
    pub(crate) h: u32,
    pub(crate) mode: Mode,
    pub(crate) background: bool,
    /// Resizing an open document rather than creating one.
    pub(crate) resize: bool,
    /// …and resampling rather than re-canvasing.
    pub(crate) scale: bool,
    pub(crate) nearest: bool,
    /// A resize keeps the existing image in the middle rather than top-left.
    pub(crate) centre: bool,
}

impl Default for NewForm {
    fn default() -> Self {
        NewForm {
            w: 64,
            h: 64,
            mode: Mode::Pixel,
            background: false,
            resize: false,
            scale: false,
            nearest: true,
            centre: true,
        }
    }
}

impl NewForm {
    /// Sizes worth one click. Pixel presets first — that is the mode this engine
    /// exists for.
    pub(crate) const PRESETS: &'static [(&'static str, u32, u32, Mode)] = &[
        ("16²", 16, 16, Mode::Pixel),
        ("32²", 32, 32, Mode::Pixel),
        ("64²", 64, 64, Mode::Pixel),
        ("128²", 128, 128, Mode::Pixel),
        ("512²", 512, 512, Mode::Painterly),
        ("1024²", 1024, 1024, Mode::Painterly),
        ("2048²", 2048, 2048, Mode::Painterly),
    ];
}

/// What the right panel is showing about the active layer's mask.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum PaintTargetSurface {
    #[default]
    Pixels,
    /// The brush edits the active layer's mask instead of its colour.
    Mask,
}

pub(crate) struct ImageEditState {
    /// The `.flimg` on disk (absolute). `None` for an unsaved scratch document.
    pub(crate) path: Option<PathBuf>,
    pub(crate) doc: Option<Image>,
    /// The document differs from the `.flimg` on disk.
    pub(crate) dirty: bool,
    /// The flattened PNG on disk is out of date. Split from `dirty` because the
    /// Live loop only owes the PNG — re-encoding every layer of a 2048² document
    /// four times a second would make the brush stutter.
    pub(crate) png_dirty: bool,
    /// mtime of `path` when we last read/wrote it — an external edit re-loads.
    pub(crate) mtime: Option<SystemTime>,

    // --- view ---
    pub(crate) zoom: f32,
    /// Ctrl+wheel travel not yet spent on a brush-size step: a trackpad sends
    /// many small moves where a mouse sends one notch.
    pub(crate) size_wheel: f32,
    /// Screen offset of the canvas origin within the view rect.
    pub(crate) pan: Vec2,
    /// Set once when a document opens; the view is never re-fitted after that.
    pub(crate) fit_pending: bool,
    pub(crate) tiled_view: bool,
    /// How the overlays draw — colours, opacities, and the zoom the pixel grid
    /// starts at. Per-user, loaded once and saved when the View menu changes it.
    pub(crate) look: crate::prefs::CanvasLook,
    pub(crate) onion: bool,
    /// How many frames before and after the current one the onion skin shows.
    pub(crate) onion_before: usize,
    pub(crate) onion_after: usize,
    pub(crate) frame: usize,
    pub(crate) playing: bool,
    play_clock: f32,

    // --- tools ---
    pub(crate) tool: ImgTool,
    pub(crate) brush: Brush,
    pub(crate) color: [u8; 4],
    pub(crate) color2: [u8; 4],
    pub(crate) tolerance: u8,
    pub(crate) contiguous: bool,
    pub(crate) sel_op: SelectOp,
    pub(crate) sel_feather: u32,
    pub(crate) shape_fill: bool,
    pub(crate) shape_stroke: bool,
    pub(crate) shape_vector: bool,
    pub(crate) stroke_width: f32,
    pub(crate) grad_kind: GradientKind,
    pub(crate) surface: PaintTargetSurface,
    pub(crate) clone_src: Option<(f32, f32)>,
    /// Symmetry: mirror every dab across the canvas centre.
    pub(crate) mirror_x: bool,
    pub(crate) mirror_y: bool,

    // --- interaction ---
    drag: Option<Drag>,
    stroke: StrokeState,
    lasso: Vec<(f32, f32)>,
    pen: Option<VPath>,
    /// The selected vector node (path, node), for the reshape tool's handles.
    pub(crate) sel_node: Option<(usize, usize)>,
    /// Every node picked with the reshape tool (Shift-click or a box), the
    /// one in `sel_node` among them. Moved and deleted together.
    pub(crate) sel_nodes: Vec<(usize, usize)>,
    /// The shapes picked with the select tool: indices into the paths of
    /// layer `sel_layer`. Meaningless once another layer is active.
    pub(crate) sel_shapes: Vec<usize>,
    pub(crate) sel_layer: usize,
    /// The picked shapes' box (canvas space), worked out once per edit
    /// rather than once per frame.
    sel_box: Option<(f32, f32, f32, f32)>,
    /// Copied shapes, for pasting as shapes. `clip_shapes` says the last
    /// copy was shapes rather than pixels, so Ctrl+V pastes the newer one.
    pub(crate) shape_clip: Option<Vec<VPath>>,
    pub(crate) clip_shapes: bool,
    /// How a vector shape is filled: one colour, or a ramp from `color` to `fill2`.
    pub(crate) fill_style: FillStyle,
    pub(crate) fill2: [u8; 4],
    /// Live cursor position in canvas pixels (brush outline + status bar).
    pub(crate) cursor: Option<(f32, f32)>,
    /// The canvas rect as of the last frame, so keyboard zoom has something to
    /// zoom *about* (the view centre) without waiting for a mouse move.
    pub(crate) last_view: Option<ERect>,
    /// Cut/copied pixels: straight RGBA and its size.
    ///
    /// Fed by this tab's own copy/cut and by the OS clipboard's image side
    /// (`Editor::clipboard_image_into_tab`) — copy a reference in a browser,
    /// paste it here. `pub(crate)` for that bridge; nothing else writes it.
    pub(crate) clip: Option<(Vec<u8>, u32, u32)>,
    /// What's being typed into the hex field, while it's being typed. `None`
    /// means "show the current colour" — without this, the field would fight
    /// you for the caret on every keystroke.
    pub(crate) hex_entry: Option<String>,

    // --- undo ---
    undo: Vec<Image>,
    redo: Vec<Image>,
    /// The pre-edit document backing the next undo push, while a continuous
    /// edit (a dragged slider) is in flight.
    pending_undo: Option<Image>,

    // --- presentation ---
    tex: Option<egui::TextureHandle>,
    tex_size: (u32, u32),
    tex_nearest: bool,
    /// A vector document's canvas, drawn at the screen's own resolution for
    /// the part in view (and a margin round it, so a pan does not redraw
    /// every frame). `None` for other documents, and at zoom 1 or below,
    /// where the document's own pixels are already as sharp as the screen.
    view_tex: Option<ViewTex>,
    /// The document changed since `view_tex` was drawn.
    view_stale: bool,
    /// What `view_tex` shows, kept shape by shape so an edit redraws only
    /// the shapes it touched.
    view_render: ViewRender,
    /// A vector layer's shapes changed since the canvas texture last caught up.
    vec_dirty: bool,
    /// The previous frame, composited once per frame change for the onion skin.
    onion_tex: Option<egui::TextureHandle>,
    /// Per-layer thumbnails for the layer list, rebuilt on a slow rate limit —
    /// a 2048² document costs a full composite per layer, so this must never
    /// ride the brush.
    thumbs: Vec<Option<egui::TextureHandle>>,
    thumbs_at: Option<floptle_core::time::Instant>,
    thumbs_dirty: bool,
    /// Canvas region needing a recomposite before the next paint.
    pending: Option<Rect>,
    vcache: VectorCache,
    /// The last full composite, kept for colour picking. Rebuilding it per
    /// pointer-move (the eyedropper drags) would recomposite the whole canvas
    /// dozens of times a second.
    flat_cache: Option<Vec<u8>>,
    /// Cached marching-ants segments (canvas space), rebuilt when the selection
    /// changes — scanning a 2048² mask every frame would not be free.
    ants: Vec<[(f32, f32); 2]>,
    ants_valid: bool,
    pub(crate) status: Option<(String, f32)>,
    /// Palettes offered in the panel: the built-ins plus `.floptle/palettes/`.
    pub(crate) palettes: Vec<Palette>,
    pub(crate) palettes_loaded: bool,
    /// The tab drew this frame — the hot-reload poll and playback only run then.
    pub(crate) tab_visible: bool,
    /// Sheet-export column count (0 = auto).
    pub(crate) sheet_cols: u32,

    // --- dialogs / modes ---
    /// The keyboard-shortcut sheet is open.
    pub(crate) show_keys: bool,
    pub(crate) new_form: Option<NewForm>,
    pub(crate) save_name: Option<String>,
    pub(crate) filter: Option<FilterState>,
    /// A free transform in flight.
    pub(crate) xform: Option<XformSession>,
    /// Text being typed into the image.
    pub(crate) text: Option<TextSession>,
    /// Re-export the PNG after every edit, so the mesh in the Scene view keeps
    /// up with the brush. This is the whole pitch of an in-engine editor, and
    /// it costs one PNG write per quiet moment (never mid-stroke).
    pub(crate) live: bool,
    pub(crate) last_live: Option<floptle_core::time::Instant>,
}

impl Default for ImageEditState {
    fn default() -> Self {
        ImageEditState {
            size_wheel: 0.0,
            path: None,
            doc: None,
            dirty: false,
            png_dirty: false,
            mtime: None,
            zoom: 8.0,
            pan: Vec2::ZERO,
            fit_pending: true,
            tiled_view: false,
            look: crate::prefs::load_canvas_look(),
            onion: false,
            onion_before: 1,
            onion_after: 0,
            frame: 0,
            playing: false,
            play_clock: 0.0,
            tool: ImgTool::Pencil,
            brush: Brush::default(),
            color: [30, 30, 40, 255],
            color2: [255, 255, 255, 255],
            tolerance: 16,
            contiguous: true,
            sel_op: SelectOp::Replace,
            sel_feather: 0,
            shape_fill: true,
            shape_stroke: false,
            shape_vector: false,
            stroke_width: 2.0,
            grad_kind: GradientKind::Linear,
            surface: PaintTargetSurface::Pixels,
            clone_src: None,
            mirror_x: false,
            mirror_y: false,
            drag: None,
            stroke: StrokeState::default(),
            lasso: Vec::new(),
            pen: None,
            sel_node: None,
            sel_nodes: Vec::new(),
            sel_shapes: Vec::new(),
            sel_layer: 0,
            sel_box: None,
            shape_clip: None,
            clip_shapes: false,
            fill_style: FillStyle::Solid,
            fill2: [255, 255, 255, 255],
            cursor: None,
            last_view: None,
            clip: None,
            hex_entry: None,
            undo: Vec::new(),
            redo: Vec::new(),
            pending_undo: None,
            tex: None,
            tex_size: (0, 0),
            tex_nearest: true,
            view_tex: None,
            view_stale: true,
            view_render: ViewRender::default(),
            vec_dirty: true,
            onion_tex: None,
            thumbs: Vec::new(),
            thumbs_at: None,
            thumbs_dirty: true,
            pending: None,
            flat_cache: None,
            vcache: VectorCache::incremental(),
            ants: Vec::new(),
            ants_valid: false,
            status: None,
            palettes: Vec::new(),
            palettes_loaded: false,
            tab_visible: false,
            sheet_cols: 0,
            show_keys: false,
            new_form: None,
            save_name: None,
            filter: None,
            xform: None,
            text: None,
            live: false,
            last_live: None,
        }
    }
}

impl ImageEditState {
    // --- document lifecycle ----------------------------------------------

    /// Adopt a freshly-loaded document. Resets the view exactly once (there is
    /// no previous view to preserve) and clears the undo history.
    pub(crate) fn adopt(&mut self, mut doc: Image, path: Option<PathBuf>, mtime: Option<SystemTime>) {
        // A document saved before vector layers kept their moves in their
        // shapes opens with its handles on the shapes they edit.
        doc.fold_vector_offsets();
        // In a vector document a shape is a shape, not pixels.
        self.shape_vector = doc.mode == Mode::Vector;
        self.frame = 0;
        self.tool = match doc.mode {
            Mode::Vector => ImgTool::Reshape,
            Mode::Painterly => ImgTool::Brush,
            Mode::Pixel => ImgTool::Pencil,
        };
        self.brush = default_brush_for(doc.mode);
        self.doc = Some(doc);
        self.path = path;
        self.mtime = mtime;
        self.dirty = false;
        self.png_dirty = false;
        self.undo.clear();
        self.redo.clear();
        self.pending_undo = None;
        self.drag = None;
        self.lasso.clear();
        self.pen = None;
        self.sel_node = None;
        self.sel_nodes.clear();
        self.sel_shapes.clear();
        self.fit_pending = true;
        self.invalidate_all();
    }

    pub(crate) fn close(&mut self) {
        *self = ImageEditState {
            palettes: std::mem::take(&mut self.palettes),
            palettes_loaded: self.palettes_loaded,
            // Copy in one document, close it, paste into the next — the
            // clipboard belongs to the tab, not to the file that filled it.
            clip: self.clip.take(),
            shape_clip: self.shape_clip.take(),
            clip_shapes: self.clip_shapes,
            ..Default::default()
        };
    }

    /// Move the things that belong to the TAB rather than to the document onto
    /// `self`, taking them from `from`.
    ///
    /// The split is the same one [`Self::close`] has always made — palettes and
    /// the clipboard survive a document — plus the tool and brush, because
    /// picking up the pencil is a statement about how you are working, not about
    /// which file is open, and having it reset every time you switch documents
    /// would make the tab strip annoying to use.
    pub(crate) fn take_tab_state(&mut self, from: &mut ImageEditState) {
        self.palettes = std::mem::take(&mut from.palettes);
        self.palettes_loaded = from.palettes_loaded;
        self.clip = from.clip.take();
        self.shape_clip = from.shape_clip.take();
        self.clip_shapes = from.clip_shapes;
        self.tool = from.tool;
        self.brush = from.brush.clone();
        // A fresh canvas has never been laid out at this panel's size.
        self.fit_pending = true;
        self.invalidate_all();
    }

    /// The document's name for a tab chip: the file stem, `untitled` before it
    /// has one, with a dot when it has unsaved changes.
    pub(crate) fn tab_label(&self) -> String {
        let name = self
            .path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "untitled".into());
        if self.dirty { format!("{name} •") } else { name }
    }

    pub(crate) fn title(&self) -> String {
        let name = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "untitled".into());
        if self.dirty { format!("{name} •") } else { name }
    }

    /// A gesture or a filter preview is in flight — the moment not to write a
    /// PNG to disk.
    pub(crate) fn busy(&self) -> bool {
        self.drag.is_some() || self.filter.is_some() || self.xform.is_some() || self.text.is_some()
    }

    pub(crate) fn toast(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), 3.0));
    }

    // --- undo -------------------------------------------------------------

    /// Begin a continuous edit (a dragged opacity slider, a retuned adjustment).
    ///
    /// The snapshot is taken once at the start of the drag and banked when the
    /// pointer comes up — the shader graph's `pending_undo` pattern — so a
    /// three-second slider drag is one undo step, not two hundred.
    pub(crate) fn begin_edit(&mut self) {
        if self.pending_undo.is_none() {
            self.pending_undo = self.doc.clone();
        }
        self.mark_dirty();
    }

    /// Bank a pending continuous edit. Called once the pointer is up.
    pub(crate) fn flush_edit(&mut self) {
        let Some(prev) = self.pending_undo.take() else { return };
        self.undo.push(prev);
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Bank the current document before a mutation. Cheap: tiles are `Arc`s, so
    /// this copies layer metadata and bumps refcounts, not pixels.
    pub(crate) fn push_undo(&mut self) {
        let Some(doc) = &self.doc else { return };
        self.undo.push(doc.clone());
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.mark_dirty();
    }

    /// The document changed: both the `.flimg` and the exported PNG are stale.
    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
        self.png_dirty = true;
    }

    pub(crate) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub(crate) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Commit whatever modal gesture is live (transform, text, filter).
    ///
    /// Those hold a snapshot of the document and re-apply themselves onto it, so
    /// anything that changes what they're applying to — switching layer, moving
    /// to another frame — has to settle them first, or the next preview writes
    /// into a layer the session never meant.
    pub(crate) fn commit_live(&mut self) {
        self.commit_transform();
        self.commit_text();
        self.commit_filter();
    }

    /// The same, but throwing the gesture away — what history does, because an
    /// undo that left a live preview attached to a document it no longer
    /// matches would re-apply it over the restored one.
    pub(crate) fn cancel_live(&mut self) {
        self.cancel_transform();
        self.cancel_text();
        self.cancel_filter();
    }

    pub(crate) fn undo(&mut self) {
        self.cancel_live();
        let (Some(prev), Some(cur)) = (self.undo.pop(), self.doc.clone()) else { return };
        self.redo.push(cur);
        self.doc = Some(prev);
        self.after_history();
    }

    pub(crate) fn redo(&mut self) {
        self.cancel_live();
        let (Some(next), Some(cur)) = (self.redo.pop(), self.doc.clone()) else { return };
        self.undo.push(cur);
        self.doc = Some(next);
        self.after_history();
    }

    fn after_history(&mut self) {
        self.pending_undo = None;
        self.mark_dirty();
        self.drag = None;
        self.lasso.clear();
        // Picks that point past the shapes the restored document has are
        // dropped; the rest stay picked, so undoing a move leaves the shape
        // in hand.
        let n = self.active_paths().map_or(0, |p| p.len());
        self.sel_shapes.retain(|&i| i < n);
        self.sel_nodes.clear();
        if self.sel_node.is_some_and(|(p, _)| p >= n) {
            self.sel_node = None;
        }
        self.sel_box = None;
        if let Some(d) = &self.doc {
            self.frame = self.frame.min(d.frames.saturating_sub(1));
        }
        self.invalidate_all();
    }

    // --- invalidation -----------------------------------------------------

    /// The whole canvas needs recompositing (a layer/mode/selection changed).
    pub(crate) fn invalidate_all(&mut self) {
        self.view_stale = true;
        self.pending = self.doc.as_ref().map(|d| d.bounds());
        self.ants_valid = false;
        self.flat_cache = None;
        self.onion_tex = None;
        self.thumbs_dirty = true;
        self.vec_dirty = true;
    }

    /// Only `r` changed (a brush dab).
    pub(crate) fn invalidate(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        self.view_stale = true;
        self.flat_cache = None;
        self.pending = Some(self.pending.map_or(r, |p| p.union(r)));
    }

    /// Call after any edit to a vector layer's paths. Only the shapes that
    /// changed are drawn again, and only where they were and are: the caches
    /// compare the shapes themselves, so nothing has to say which.
    pub(crate) fn invalidate_vectors(&mut self) {
        self.vec_dirty = true;
        self.view_stale = true;
        self.flat_cache = None;
        self.thumbs_dirty = true;
        self.sel_box = None;
    }

    // --- view maths -------------------------------------------------------

    /// Snap the zoom for Pixel mode: integer factors up, 1/n down. A pixel
    /// editor that shows a blurry approximation of your own art is worthless.
    fn snap_zoom(&self, z: f32) -> f32 {
        if !self.pixel_mode() {
            return z.clamp(0.02, 64.0);
        }
        let z = z.clamp(0.02, 64.0);
        if z >= 1.0 {
            z.round().max(1.0)
        } else {
            1.0 / (1.0 / z).round().max(1.0)
        }
    }

    pub(crate) fn pixel_mode(&self) -> bool {
        self.doc.as_ref().is_some_and(|d| d.mode == Mode::Pixel)
    }

    fn canvas_origin(&self, view: ERect) -> Pos2 {
        let mut p = view.min + self.pan;
        if self.pixel_mode() && self.zoom >= 1.0 {
            // Whole-texel pan, or the grid shimmers as you drag.
            p.x = p.x.round();
            p.y = p.y.round();
        }
        p
    }

    pub(crate) fn to_screen(&self, view: ERect, x: f32, y: f32) -> Pos2 {
        let o = self.canvas_origin(view);
        Pos2::new(o.x + x * self.zoom, o.y + y * self.zoom)
    }

    pub(crate) fn to_canvas(&self, view: ERect, p: Pos2) -> (f32, f32) {
        let o = self.canvas_origin(view);
        ((p.x - o.x) / self.zoom, (p.y - o.y) / self.zoom)
    }

    /// Fit the whole canvas in `view` with a little margin.
    pub(crate) fn fit(&mut self, view: ERect) {
        let Some(d) = &self.doc else { return };
        let sx = (view.width() - 32.0).max(16.0) / d.w as f32;
        let sy = (view.height() - 32.0).max(16.0) / d.h as f32;
        self.zoom = self.snap_zoom(sx.min(sy));
        self.center(view);
    }

    pub(crate) fn center(&mut self, view: ERect) {
        let Some(d) = &self.doc else { return };
        self.pan = Vec2::new(
            (view.width() - d.w as f32 * self.zoom) * 0.5,
            (view.height() - d.h as f32 * self.zoom) * 0.5,
        );
    }

    /// Zoom about a screen point, keeping the canvas pixel under it fixed.
    /// One brush-size step up or down: a pixel of diameter at a time while
    /// small, a quarter of the size once large. Says the new size, since the
    /// wheel and the bracket keys change it with nothing else on screen
    /// moving.
    pub(crate) fn step_brush_size(&mut self, up: bool) {
        let r = self.brush.radius;
        let step = (r * 0.25).max(0.5);
        self.brush.radius = if up { (r + step).min(512.0) } else { (r - step).max(0.5) };
        let px = (self.brush.radius * 2.0).round();
        self.toast(format!("brush {px} px"));
    }

    pub(crate) fn zoom_at(&mut self, view: ERect, at: Pos2, factor: f32) {
        let before = self.to_canvas(view, at);
        let z = self.snap_zoom(self.zoom * factor);
        if (z - self.zoom).abs() < 1e-6 {
            return;
        }
        self.zoom = z;
        let after = self.to_canvas(view, at);
        self.pan += Vec2::new((after.0 - before.0) * self.zoom, (after.1 - before.1) * self.zoom);
    }

    // --- selection helpers -------------------------------------------------

    fn selection(&self) -> Option<&Mask> {
        self.doc.as_ref().and_then(|d| d.selection.as_ref())
    }

    pub(crate) fn has_selection(&self) -> bool {
        self.selection().is_some()
    }

    /// Apply a freshly-built marquee under the current boolean op.
    fn apply_marquee(&mut self, mut m: Mask) {
        if self.sel_feather > 0 {
            m.feather(self.sel_feather);
        }
        let Some(doc) = &mut self.doc else { return };
        match (doc.selection.take(), self.sel_op) {
            (Some(mut cur), op) if op != SelectOp::Replace => {
                cur.combine(&m, op);
                doc.selection = Some(cur);
            }
            _ => doc.selection = Some(m),
        }
        // An empty result means "no selection", not "nothing is editable" — the
        // difference between a working canvas and a mysteriously dead one.
        if doc.selection.as_ref().is_some_and(|s| s.is_empty() || s.is_full()) {
            doc.selection = None;
        }
        self.ants_valid = false;
    }

    /// Clear the selection — which is the same thing as selecting everything,
    /// because every operation treats "no selection" as "the whole canvas".
    /// Bound to both Ctrl+A and Ctrl+D, since either is a reasonable reflex.
    pub(crate) fn deselect(&mut self) {
        if !self.has_selection() {
            return;
        }
        self.push_undo();
        if let Some(d) = &mut self.doc {
            d.selection = None;
        }
        self.ants_valid = false;
        self.toast("selection cleared (the whole canvas is editable)");
    }

    // --- clipboard -----------------------------------------------------------

    /// Copy the selection (or, with none, everything painted on this layer) out
    /// of the active layer. `cut` erases what it took.
    ///
    /// Tab-local rather than the OS clipboard: the engine's node clipboard rides
    /// the OS one as RON text, and a raster block is not text. Pasting between
    /// two documents works because the tab outlives the document.
    pub(crate) fn copy_selection(&mut self, cut: bool) -> bool {
        let frame = self.frame;
        let Some(doc) = self.doc.as_ref() else { return false };
        let Some(layer) = doc.layers.get(doc.active) else { return false };
        let off = layer.offset;
        let Some(grid) = layer.grid(frame) else {
            self.toast("copy needs a pixel layer");
            return false;
        };
        let rect = match doc.selection.as_ref() {
            Some(sel) => sel.selected_bounds(),
            None => {
                let b = grid.opaque_bounds();
                Rect::new(b.x + off.0, b.y + off.1, b.w, b.h)
            }
        }
        .intersect(doc.bounds());
        if rect.is_empty() {
            self.toast("nothing to copy");
            return false;
        }
        let mut px = grid.read_rect(Rect::new(rect.x - off.0, rect.y - off.1, rect.w, rect.h));
        if let Some(sel) = doc.selection.as_ref() {
            for y in 0..rect.h as i32 {
                for x in 0..rect.w as i32 {
                    let o = (y as usize * rect.w as usize + x as usize) * 4 + 3;
                    px[o] = floptle_image::u8c(px[o] as f32 * sel.at(rect.x + x, rect.y + y));
                }
            }
        }
        self.clip = Some((px, rect.w, rect.h));
        self.clip_shapes = false;
        if cut {
            self.delete_selection();
            self.toast(format!("cut {}×{}", rect.w, rect.h));
        } else {
            self.toast(format!("copied {}×{}", rect.w, rect.h));
        }
        true
    }

    /// Paste the clipboard as a floating transform: it lands under the cursor
    /// (or in the middle), and stays movable until Enter commits it. That way a
    /// paste is never a blind drop in the corner you then have to hunt for.
    pub(crate) fn paste(&mut self) -> bool {
        let Some((px, cw, ch)) = self.clip.clone() else {
            self.toast("nothing copied yet");
            return false;
        };
        let ok = self
            .doc
            .as_ref()
            .and_then(|d| d.layers.get(d.active))
            .is_some_and(|l| l.kind.is_raster() && !l.locked);
        if !ok {
            self.toast("paste needs an unlocked pixel layer");
            return false;
        }
        // Anything already in flight commits first — a paste is a new gesture.
        self.commit_live();
        let Some(doc) = self.doc.as_ref() else { return false };
        let (dw, dh) = (doc.w, doc.h);
        let at = self.cursor.unwrap_or((dw as f32 / 2.0, dh as f32 / 2.0));
        let rect = Rect::new(
            (at.0 - cw as f32 / 2.0).round() as i32,
            (at.1 - ch as f32 / 2.0).round() as i32,
            cw,
            ch,
        );
        let base = doc.clone();
        self.xform = Some(XformSession {
            base,
            src: px,
            rect,
            xf: floptle_image::transform::Xform {
                pivot: (rect.x as f32 + cw as f32 / 2.0, rect.y as f32 + ch as f32 / 2.0),
                ..Default::default()
            },
            grab: None,
            lift: false,
            vector: None,
            shapes: Vec::new(),
        });
        self.tool = ImgTool::Transform;
        self.apply_xform_preview();
        self.toast("pasted — drag to place, Enter to apply");
        true
    }

    pub(crate) fn has_clipboard(&self) -> bool {
        self.clip.is_some()
    }

    /// Arrow-key nudge: the floating transform if there is one, otherwise the
    /// active layer.
    pub(crate) fn nudge(&mut self, dx: i32, dy: i32) {
        if self.xform.is_some() {
            if let Some(s) = self.xform.as_mut() {
                s.xf.translate = (s.xf.translate.0 + dx as f32, s.xf.translate.1 + dy as f32);
            }
            self.apply_xform_preview();
            return;
        }
        let locked = self
            .doc
            .as_ref()
            .and_then(|d| d.layers.get(d.active))
            .is_some_and(|l| l.locked);
        if locked {
            return;
        }
        self.begin_edit();
        // On a vector layer the arrows move the picked shapes, or the
        // reshape tool's shape, or all of them; the move lives in the shapes,
        // where the handles look for them.
        let picked = self.selected_shapes();
        if !picked.is_empty() {
            if let Some(paths) = self.active_paths_mut() {
                for i in picked {
                    paths[i].translate(dx as f32, dy as f32);
                }
            }
            self.invalidate_vectors();
            return;
        }
        if let Some((pi, _)) = self.sel_node
            && let Some(p) = self.active_paths_mut().and_then(|ps| ps.get_mut(pi))
        {
            p.translate(dx as f32, dy as f32);
            self.invalidate_vectors();
            return;
        }
        if let Some(d) = &mut self.doc {
            let a = d.active;
            if let Some(l) = d.layers.get_mut(a) {
                l.offset = (l.offset.0 + dx, l.offset.1 + dy);
            }
            d.fold_vector_offsets();
        }
        self.invalidate_vectors();
    }

    /// Keyboard zoom, about the middle of the view (there may be no cursor).
    pub(crate) fn zoom_step(&mut self, factor: f32) {
        let Some(view) = self.last_view else {
            self.zoom = self.snap_zoom(self.zoom * factor);
            return;
        };
        self.zoom_at(view, view.center(), factor);
    }

    /// Erase what's selected on the active layer (Delete). With no selection
    /// this clears the layer — which is what Delete means in every editor, and
    /// is one Ctrl+Z away.
    pub(crate) fn delete_selection(&mut self) {
        self.push_undo();
        let frame = self.frame;
        let Some(doc) = &mut self.doc else { return };
        let (bounds, sel) = (doc.bounds(), doc.selection.clone());
        let active = doc.active;
        if let Some(l) = doc.layers.get_mut(active)
            && !l.locked
            && let Some(g) = l.grid_mut(frame)
        {
            floptle_image::brush::clear_region(g, bounds, sel.as_ref());
            g.prune();
        }
        self.invalidate_all();
    }

    pub(crate) fn invert_selection(&mut self) {
        self.push_undo();
        let Some(d) = &mut self.doc else { return };
        let mut m = d.selection.take().unwrap_or_else(|| Mask::new(d.w, d.h, 0));
        m.invert();
        d.selection = Some(m);
        self.ants_valid = false;
    }

    // --- the paint plumbing ------------------------------------------------

    /// The colour a stroke lays down, honouring palette lock.
    pub(crate) fn stroke_color(&self) -> [u8; 4] {
        self.locked_color(self.color)
    }

    /// The same for the secondary colour (gradient end, shape stroke) — a locked
    /// palette that only guarded the primary would leak off-palette colours
    /// through every gradient.
    pub(crate) fn stroke_color2(&self) -> [u8; 4] {
        self.locked_color(self.color2)
    }

    fn locked_color(&self, c: [u8; 4]) -> [u8; 4] {
        match self.doc.as_ref() {
            Some(d) if d.palette_lock => d.palette.as_ref().map_or(c, |p| p.snap(c)),
            _ => c,
        }
    }

    /// Paint one dab (or continue a stroke) at canvas (x, y).
    fn paint_at(&mut self, x: f32, y: f32, first: bool) {
        let color = self.stroke_color();
        let Some(doc) = &mut self.doc else { return };
        let (w, h) = (doc.w, doc.h);
        let mut brush = self.brush.clone();
        if self.tool == ImgTool::Eraser {
            brush.mode = BrushMode::Erase;
        }
        // Painting a mask is the same brush over an 8-bit surface: do it by
        // hand rather than pretending the mask is a layer.
        if self.surface == PaintTargetSurface::Mask {
            let dirty = paint_mask(doc, &brush, x, y, self.tool == ImgTool::Eraser);
            self.invalidate(dirty);
            return;
        }
        let clone = self
            .clone_src
            .map(|(sx, sy)| (x - sx, y - sy))
            .unwrap_or((0.0, 0.0));
        let sel_ptr = doc.selection.clone();
        let tiling = doc.tiling;
        let active = doc.active;
        let Some(layer) = doc.layers.get_mut(active) else { return };
        if layer.locked || !layer.visible {
            return;
        }
        let origin = layer.offset;
        let Some(grid) = layer.grid_mut(self.frame) else { return };
        let ctx = DabCtx {
            sel: sel_ptr.as_ref(),
            origin,
            canvas: (w, h),
            wrap: tiling,
            clone_offset: clone,
        };
        let mut dirty = Rect::EMPTY;
        // The mirrors run as independent dabs at the same stroke phase.
        let pts: Vec<(f32, f32)> = {
            let mut v = vec![(x, y)];
            if self.mirror_x {
                v.push((w as f32 - x, y));
            }
            if self.mirror_y {
                v.push((x, h as f32 - y));
            }
            if self.mirror_x && self.mirror_y {
                v.push((w as f32 - x, h as f32 - y));
            }
            v
        };
        for (i, (px, py)) in pts.iter().enumerate() {
            if i == 0 {
                if first {
                    self.stroke.begin(*px, *py, w, h);
                    dirty = dirty.union(floptle_image::brush::stamp(
                        grid, &brush, *px, *py, color, &ctx, &mut self.stroke,
                    ));
                } else {
                    dirty = dirty.union(floptle_image::brush::stroke_to(
                        grid, &brush, *px, *py, color, &ctx, &mut self.stroke,
                    ));
                }
            } else {
                // Mirrors get their own throwaway stroke state so their spacing
                // and pixel-perfect history don't fight the primary stroke's.
                let mut s = StrokeState::default();
                s.begin(*px, *py, w, h);
                dirty = dirty.union(floptle_image::brush::stamp(
                    grid, &brush, *px, *py, color, &ctx, &mut s,
                ));
            }
        }
        self.invalidate(dirty);
    }

    // --- gestures ----------------------------------------------------------

    /// Run the canvas: allocate the view, handle input, paint everything.
    /// Returns the view rect so the caller can show a status bar for it.
    pub(crate) fn canvas_ui(&mut self, ui: &mut egui::Ui) -> ERect {
        let view = ui.available_rect_before_wrap();
        let resp = ui.allocate_rect(view, Sense::click_and_drag());
        self.last_view = Some(view);
        if self.doc.is_none() {
            return view;
        }
        if self.fit_pending {
            self.fit(view);
            self.fit_pending = false;
        }
        self.handle_input(ui, &resp, view);
        self.sync_texture(ui.ctx());
        self.sync_view_texture(ui.ctx(), view);
        self.paint(ui, view);
        view
    }

    fn handle_input(&mut self, ui: &mut egui::Ui, resp: &egui::Response, view: ERect) {
        let ctx = ui.ctx().clone();
        let hovered = resp.hovered();
        let (scroll, modifiers, space, ptr) = ctx.input(|i| {
            (
                i.smooth_scroll_delta.y,
                i.modifiers,
                i.key_down(egui::Key::Space),
                i.pointer.latest_pos(),
            )
        });
        self.cursor = ptr.filter(|p| view.contains(*p)).map(|p| self.to_canvas(view, p));
        // A gesture keeps following the pointer off the canvas: a selection
        // dragged past the picture's edge reaches the edge, and a release out
        // there still ends it rather than being dropped.
        let gesture = ptr.filter(|_| self.drag.is_some() || resp.dragged() || resp.drag_stopped());
        // The pointer says which tool is armed without anyone reading the strip.
        if hovered {
            let over = self.cursor.map(|c| self.hover_cursor(c));
            ctx.set_cursor_icon(match self.tool {
                _ if space => egui::CursorIcon::Grab,
                ImgTool::Select | ImgTool::Reshape => over.flatten().unwrap_or(egui::CursorIcon::Default),
                ImgTool::Move => egui::CursorIcon::Move,
                ImgTool::Text => egui::CursorIcon::Text,
                ImgTool::Transform => egui::CursorIcon::Move,
                // not `CursorIcon::None` for the brushes: a 1 px nib telegraphs
                // as a 2 px ring, and "my cursor vanished" is a worse trade
                // than a crosshair sitting inside the outline.
                _ => egui::CursorIcon::Crosshair,
            });
        }

        // --- navigation ---
        if hovered {
            let (wheel, pinch) = ctx.input(|i| (wheel_of(&i.events), i.zoom_delta()));
            if wheel.size_steps != 0.0 {
                self.size_wheel += wheel.size_steps;
                // A whole step per mouse notch, or per 40 points of trackpad.
                while self.size_wheel.abs() >= 1.0 {
                    let up = self.size_wheel > 0.0;
                    self.size_wheel -= self.size_wheel.signum();
                    self.step_brush_size(up);
                }
            } else if let Some(p) = ptr {
                // A plain wheel zooms. Only while Ctrl is up, so the tail of
                // a smoothed scroll cannot become a resize when Ctrl goes
                // down for something else.
                if !modifiers.ctrl && scroll.abs() > 0.0 {
                    self.zoom_at(view, p, (scroll * 0.0035).exp());
                }
                // A trackpad pinch.
                if (pinch - 1.0).abs() > 1e-4 {
                    self.zoom_at(view, p, pinch);
                }
            }
        }
        if hovered {
            let (fit, hundred) = ctx.input(|i| {
                (
                    i.key_pressed(egui::Key::Num0) && !i.modifiers.ctrl,
                    i.key_pressed(egui::Key::Num0) && i.modifiers.ctrl,
                )
            });
            if hundred {
                self.zoom = 1.0;
                self.center(view);
            } else if fit {
                self.fit(view);
            }
        }
        // Middle-drag or Space+drag pans.
        let middle = ctx.input(|i| i.pointer.button_down(egui::PointerButton::Middle));
        if (middle || (space && resp.dragged())) && resp.dragged() {
            self.pan += resp.drag_delta();
            if middle {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            }
            return;
        }
        // The paint tools follow the pointer itself, ahead of the gesture
        // logic below, which waits for egui's drag threshold.
        let setting_clone_source = self.brush.mode == BrushMode::Clone && modifiers.alt;
        if !space && !setting_clone_source && self.paint_input(&ctx, resp, view, modifiers) {
            return;
        }
        // Right-drag = eyedropper preview, pick on release.
        if resp.dragged_by(egui::PointerButton::Secondary)
            || resp.clicked_by(egui::PointerButton::Secondary)
        {
            if let Some((x, y)) = self.cursor
                && let Some(c) = self.pick_color(x, y)
            {
                self.color = c;
                // A live text block follows the colour you just picked.
                self.mark_text_dirty();
            }
            return;
        }

        let Some((cx, cy)) = self.cursor.or_else(|| gesture.map(|p| self.to_canvas(view, p))) else { return };
        let shift = modifiers.shift;
        let alt = modifiers.alt;

        // Alt+click sets the clone-stamp source, the universal binding.
        if self.brush.mode == BrushMode::Clone && alt && resp.drag_started() {
            self.clone_src = Some((cx, cy));
            self.toast("clone source set");
            return;
        }

        if resp.drag_started() {
            // The shape tools pick what was under the press, not where the
            // pointer had got to by the time egui called it a drag.
            let (bx, by) = match ctx.input(|i| i.pointer.press_origin()) {
                Some(o) if matches!(self.tool, ImgTool::Select | ImgTool::Reshape) => self.to_canvas(view, o),
                _ => (cx, cy),
            };
            self.begin_drag(bx, by, shift, alt);
        } else if resp.dragged() {
            self.continue_drag(cx, cy, shift);
        } else if resp.drag_stopped() {
            self.end_drag(cx, cy, shift);
        } else if resp.clicked() {
            // A click with no drag: tools that act on a point.
            self.click(cx, cy, shift);
        }
        if resp.double_clicked() && self.tool == ImgTool::Reshape {
            self.toggle_node_kind(cx, cy);
        }
    }

    /// What the pointer would grab with the select or reshape tool: a
    /// resize arrow on a corner, a turn on the rotate handle, a move over a
    /// shape, a hand over a node. `None` over nothing.
    fn hover_cursor(&mut self, (x, y): (f32, f32)) -> Option<egui::CursorIcon> {
        use egui::CursorIcon as C;
        if self.drag.is_some() {
            return Some(if matches!(self.drag, Some(Drag::Marquee { .. })) { C::Crosshair } else { C::Grabbing });
        }
        if self.tool == ImgTool::Reshape {
            return self.hit_vector(x, y).map(|_| C::PointingHand).or_else(|| self.hit_segment(x, y).map(|_| C::Copy));
        }
        let tol = (9.0 / self.zoom.max(0.05)).max(1.5);
        if !self.selected_shapes().is_empty()
            && let Some(c) = self.select_corners()
        {
            let r = rotate_handle_of(&c, self.zoom);
            if (r.0 - x).hypot(r.1 - y) <= tol {
                return Some(C::Alias);
            }
            for (i, k) in c.iter().enumerate() {
                if (k.0 - x).hypot(k.1 - y) <= tol {
                    return Some(if i % 2 == 0 { C::ResizeNwSe } else { C::ResizeNeSw });
                }
            }
        }
        self.hit_any_shape(x, y).map(|_| C::Move)
    }

    /// A paint stroke, driven by the pointer's own events. True when it took
    /// the frame's input.
    ///
    /// egui reports a drag only once the pointer has travelled a few screen
    /// pixels from the press, and a press that never travels that far is a
    /// click. A stroke started on `drag_started` therefore began wherever the
    /// pointer had got to, never on the pixel you pressed; a click painted
    /// nothing; and the release point was never painted either. So the
    /// first and last pixel of a line were the ones that went missing, and
    /// short strokes had to be gone over again. This starts the stroke at the
    /// press origin, paints every pointer position the frame delivered (not
    /// only the latest, so a fast curve keeps its shape at a low frame rate),
    /// and finishes on the release point. Positions outside the canvas still
    /// count, so a line can run off the edge and still reach it.
    fn paint_input(
        &mut self,
        ctx: &egui::Context,
        resp: &egui::Response,
        view: ERect,
        modifiers: egui::Modifiers,
    ) -> bool {
        if !self.tool.is_paint() {
            return false;
        }
        let (pressed, origin, down, events) = ctx.input(|i| {
            (i.pointer.primary_pressed(), i.pointer.press_origin(), i.pointer.primary_down(), i.events.clone())
        });
        let mut started_now = false;
        if self.drag.is_none() {
            let Some(o) = origin.filter(|_| pressed && resp.hovered()) else { return false };
            let (x, y) = self.to_canvas(view, o);
            self.begin_drag(x, y, modifiers.shift, modifiers.alt);
            if !matches!(self.drag, Some(Drag::Stroke | Drag::VectorBrush)) {
                return true;
            }
            started_now = true;
        } else if !matches!(self.drag, Some(Drag::Stroke | Drag::VectorBrush)) {
            return false;
        }
        // On the press frame, a move that arrived BEFORE the press is the
        // approach, not part of the stroke.
        let mut live = !started_now;
        for ev in &events {
            match ev {
                egui::Event::PointerButton { button: egui::PointerButton::Primary, pressed: true, .. } => {
                    live = true;
                }
                egui::Event::PointerMoved(p) if live => {
                    let (x, y) = self.to_canvas(view, *p);
                    self.stroke_to(x, y);
                }
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, .. }
                    if live =>
                {
                    let (x, y) = self.to_canvas(view, *pos);
                    self.stroke_to(x, y);
                    self.finish_stroke();
                    return true;
                }
                _ => {}
            }
        }
        // A release the window never saw (the pointer left it, focus went
        // elsewhere) still ends the stroke rather than leaving it armed.
        if !down && !started_now {
            self.finish_stroke();
        }
        true
    }

    /// The stroke in flight reaches (x, y): pixels painted, or a point of
    /// the shape a vector brush stroke is becoming.
    fn stroke_to(&mut self, x: f32, y: f32) {
        if matches!(self.drag, Some(Drag::VectorBrush)) {
            self.lasso.push((x, y));
        } else {
            self.paint_at(x, y, false);
        }
    }

    fn finish_stroke(&mut self) {
        if matches!(self.drag, Some(Drag::Stroke | Drag::VectorBrush)) {
            self.end_drag(0.0, 0.0, false);
        }
    }

    fn begin_drag(&mut self, x: f32, y: f32, shift: bool, _alt: bool) {
        // The live preview states are modal over the document; starting a
        // gesture with a different tool means you're done with them.
        if self.filter.is_some() {
            self.commit_filter();
        }
        if self.xform.is_some() && self.tool != ImgTool::Transform {
            self.commit_transform();
        }
        if self.text.is_some() && self.tool != ImgTool::Text {
            self.commit_text();
        }
        match self.tool {
            // Point tools: `clicked()` never fires once a drag starts, so they
            // act here as well. The two are mutually exclusive in egui, so this
            // can't double-apply.
            ImgTool::Bucket | ImgTool::Wand | ImgTool::Eyedropper | ImgTool::Pen => {
                self.click(x, y, shift);
            }
            // …but not while a transform or text block is live: those own the
            // canvas until they're committed.
            // On a vector layer the brush draws a shape instead of pixels.
            t if t.is_paint() && self.brush_makes_shapes() => {
                self.lasso.clear();
                self.lasso.push((x, y));
                self.drag = Some(Drag::VectorBrush);
            }
            t if t.is_paint() => {
                self.push_undo();
                self.drag = Some(Drag::Stroke);
                self.paint_at(x, y, true);
            }
            ImgTool::Line | ImgTool::Rectangle | ImgTool::Ellipse => {
                self.drag = Some(Drag::Box { from: (x, y) });
            }
            ImgTool::Gradient => {
                self.drag = Some(Drag::Gradient { from: (x, y) });
            }
            ImgTool::SelectRect | ImgTool::SelectEllipse => {
                // Dragging inside a live selection moves it. Every editor does
                // this, it is obviously what you were about to do, and needing a
                // tool change first is most of why moving a bit of art felt like
                // more work than the edit.
                if self.press_moves_selection(x, y) {
                    return;
                }
                self.drag = Some(Drag::Box { from: (x, y) });
            }
            ImgTool::Lasso => {
                if self.press_moves_selection(x, y) {
                    return;
                }
                self.lasso.clear();
                self.lasso.push((x, y));
                self.drag = Some(Drag::Lasso);
            }
            ImgTool::Move => {
                let off = self
                    .doc
                    .as_ref()
                    .and_then(|d| d.layers.get(d.active))
                    .map(|l| l.offset)
                    .unwrap_or((0, 0));
                self.push_undo();
                self.drag = Some(Drag::MoveLayer { from: (x, y), offset: off });
            }
            ImgTool::Transform => {
                // First press lifts; later presses grab a handle. A press
                // outside the box means "done with this one".
                if self.xform.is_none() && !self.begin_transform() {
                    return;
                }
                if !self.grab_transform(x, y) {
                    self.commit_transform();
                }
            }
            ImgTool::Text => self.begin_text(x, y),
            ImgTool::Select => self.select_press(x, y, shift, true),
            ImgTool::Reshape => {
                if let Some((path, node, handle)) = self.hit_vector(x, y) {
                    let key = (path, node);
                    if handle.is_none() {
                        if shift && !self.sel_nodes.contains(&key) {
                            self.sel_nodes.push(key);
                        } else if !self.sel_nodes.contains(&key) {
                            self.sel_nodes = vec![key];
                        }
                    }
                    self.push_undo();
                    self.sel_node = Some(key);
                    // A node of several picked drags them all along.
                    let starts = match (handle, self.active_paths()) {
                        (None, Some(paths)) => self
                            .sel_nodes
                            .iter()
                            .filter_map(|&(pi, ni)| Some(((pi, ni), paths.get(pi)?.nodes.get(ni)?.p)))
                            .collect(),
                        _ => Vec::new(),
                    };
                    self.drag = Some(Drag::VectorNode { path, node, handle, from: (x, y), starts });
                } else {
                    if !shift {
                        self.sel_nodes.clear();
                    }
                    self.drag = Some(Drag::Marquee { from: (x, y) });
                }
            }
            _ => {}
        }
    }

    fn continue_drag(&mut self, x: f32, y: f32, shift: bool) {
        match self.drag.clone() {
            Some(Drag::Stroke) => self.paint_at(x, y, false),
            Some(Drag::Lasso) => {
                if self
                    .lasso
                    .last()
                    .is_none_or(|(lx, ly)| (lx - x).abs() + (ly - y).abs() > 1.0)
                {
                    self.lasso.push((x, y));
                }
            }
            Some(Drag::MoveLayer { from, offset }) => {
                let (dx, dy) = ((x - from.0).round() as i32, (y - from.1).round() as i32);
                if let Some(d) = &mut self.doc
                    && let Some(l) = d.layers.get_mut(d.active)
                {
                    l.offset = (offset.0 + dx, offset.1 + dy);
                }
                self.invalidate_all();
            }
            Some(Drag::VectorNode { path, node, handle, from, starts }) => {
                if handle.is_none() && starts.len() > 1 {
                    let (dx, dy) = (x - from.0, y - from.1);
                    if let Some(paths) = self.active_paths_mut() {
                        for ((pi, ni), p0) in starts {
                            if let Some(n) = paths.get_mut(pi).and_then(|p| p.nodes.get_mut(ni)) {
                                n.p = [p0[0] + dx, p0[1] + dy];
                            }
                        }
                    }
                    self.invalidate_vectors();
                } else {
                    self.drag_vector_node(path, node, handle, x, y, shift);
                }
            }
            Some(Drag::Shapes) => self.drag_transform(x, y, shift),
            Some(Drag::VectorBrush) => {
                if self.lasso.last().is_none_or(|(lx, ly)| (lx - x).abs() + (ly - y).abs() > 0.25) {
                    self.lasso.push((x, y));
                }
            }
            None if self.tool == ImgTool::Transform => self.drag_transform(x, y, shift),
            _ => {}
        }
    }

    fn end_drag(&mut self, x: f32, y: f32, shift: bool) {
        let drag = self.drag.take();
        match drag {
            Some(Drag::Stroke) => {
                self.stroke.end();
                self.prune_active();
            }
            Some(Drag::Box { from }) => {
                let (x1, y1) = constrain(from, (x, y), shift, self.tool == ImgTool::Line);
                match self.tool {
                    ImgTool::SelectRect => {
                        self.push_undo();
                        let (w, h) = self.canvas_size();
                        let r = rect_between(from, (x1, y1));
                        self.apply_marquee(floptle_image::select::rect_mask(w, h, r));
                    }
                    ImgTool::SelectEllipse => {
                        self.push_undo();
                        let (w, h) = self.canvas_size();
                        let r = rect_between(from, (x1, y1));
                        self.apply_marquee(floptle_image::select::ellipse_mask(w, h, r));
                    }
                    ImgTool::Line | ImgTool::Rectangle | ImgTool::Ellipse => {
                        self.commit_shape(from, (x1, y1));
                    }
                    _ => {}
                }
            }
            Some(Drag::Gradient { from }) => {
                let to = constrain(from, (x, y), shift, true);
                self.push_undo();
                let color = self.stroke_color();
                let c2 = self.stroke_color2();
                let kind = self.grad_kind;
                let sel = self.doc.as_ref().and_then(|d| d.selection.clone());
                let frame = self.frame;
                if let Some(doc) = &mut self.doc {
                    let bounds = doc.bounds();
                    let active = doc.active;
                    if let Some(l) = doc.layers.get_mut(active)
                        && !l.locked
                        && let Some(g) = l.grid_mut(frame)
                    {
                        floptle_image::brush::gradient_fill(
                            g,
                            bounds,
                            kind,
                            from,
                            to,
                            color,
                            c2,
                            sel.as_ref(),
                            floptle_image::Blend::Mix,
                            1.0,
                        );
                    }
                }
                self.invalidate_all();
            }
            Some(Drag::Lasso) => {
                self.push_undo();
                let (w, h) = self.canvas_size();
                let pts = std::mem::take(&mut self.lasso);
                if pts.len() >= 3 {
                    self.apply_marquee(floptle_image::select::polygon_mask(w, h, &pts));
                }
            }
            Some(Drag::MoveLayer { .. }) => {
                // A moved vector layer keeps the move in its shapes, so the
                // reshape handles stay on them.
                if let Some(d) = self.doc.as_mut() {
                    d.fold_vector_offsets();
                }
                self.invalidate_vectors();
            }
            None if self.tool == ImgTool::Transform => {
                if let Some(t) = self.xform.as_mut() {
                    t.grab = None;
                }
            }
            Some(Drag::VectorNode { .. }) => {
                self.invalidate_vectors();
            }
            Some(Drag::Marquee { from }) => {
                if self.tool == ImgTool::Reshape {
                    self.marquee_nodes(from, (x, y), shift);
                } else {
                    self.marquee_shapes(from, (x, y), shift);
                }
            }
            Some(Drag::Shapes) => {
                // Each drag is one undo step, and the shapes stay picked.
                if let Some(sess) = self.xform.take() {
                    self.undo.push(sess.base);
                    if self.undo.len() > UNDO_DEPTH {
                        self.undo.remove(0);
                    }
                    self.redo.clear();
                    self.mark_dirty();
                }
                self.sel_box = None;
            }
            Some(Drag::VectorBrush) => self.commit_vector_brush(),
            _ => {}
        }
    }

    /// Pick every node inside a box dragged with the reshape tool.
    fn marquee_nodes(&mut self, from: (f32, f32), to: (f32, f32), shift: bool) {
        let (x0, y0, x1, y1) = (from.0.min(to.0), from.1.min(to.1), from.0.max(to.0), from.1.max(to.1));
        let Some(paths) = self.active_paths() else { return };
        let mut picked: Vec<(usize, usize)> = paths
            .iter()
            .enumerate()
            .flat_map(|(pi, p)| p.nodes.iter().enumerate().map(move |(ni, n)| (pi, ni, n.p)))
            .filter(|(_, _, p)| p[0] >= x0 && p[0] <= x1 && p[1] >= y0 && p[1] <= y1)
            .map(|(pi, ni, _)| (pi, ni))
            .collect();
        if shift {
            picked.extend(self.sel_nodes.iter().copied());
            picked.sort_unstable();
            picked.dedup();
        }
        self.sel_node = picked.first().copied();
        self.sel_nodes = picked;
    }

    fn click(&mut self, x: f32, y: f32, shift: bool) {
        match self.tool {
            ImgTool::Select => self.select_press(x, y, shift, false),
            // A vector document, or a vector layer in hand: the bucket fills
            // the shape under the click, whichever layer it is on. A miss on
            // a pixel layer floods it as ever.
            ImgTool::Bucket => {
                let active_raster =
                    self.doc.as_ref().and_then(|d| d.layers.get(d.active)).is_some_and(|l| l.kind.is_raster());
                let vector = self.doc.as_ref().is_some_and(|d| d.mode == Mode::Vector) || !active_raster;
                let filled = vector && self.fill_shape_at(x, y);
                if !filled && active_raster {
                    self.flood_at(x, y);
                } else if !filled {
                    self.toast("click a shape to fill it");
                }
            }
            ImgTool::Wand => {
                self.push_undo();
                let (tol, contig) = (self.tolerance, self.contiguous);
                let frame = self.frame;
                let m = self.doc.as_ref().and_then(|d| {
                    let l = d.layers.get(d.active)?;
                    let g = l.grid(frame)?;
                    Some(floptle_image::select::wand_mask(
                        g,
                        x as i32 - l.offset.0,
                        y as i32 - l.offset.1,
                        tol,
                        contig,
                    ))
                });
                if let Some(m) = m {
                    self.apply_marquee(m);
                } else {
                    self.toast("the magic wand needs a pixel layer");
                }
            }
            ImgTool::Eyedropper => {
                if let Some(c) = self.pick_color(x, y) {
                    self.color = c;
                }
            }
            ImgTool::Pen => self.pen_click(x, y, shift),
            ImgTool::Text => self.begin_text(x, y),
            ImgTool::Transform => {
                if self.xform.is_none() {
                    self.begin_transform();
                } else if !self.grab_transform(x, y) {
                    self.commit_transform();
                }
            }
            ImgTool::Reshape => {
                // A click on a node picks it (Shift adds it to the others).
                if let Some((pi, ni, None)) = self.hit_vector(x, y) {
                    if shift {
                        match self.sel_nodes.iter().position(|k| *k == (pi, ni)) {
                            Some(at) => {
                                self.sel_nodes.remove(at);
                            }
                            None => self.sel_nodes.push((pi, ni)),
                        }
                    } else {
                        self.sel_nodes = vec![(pi, ni)];
                    }
                    self.sel_node = Some((pi, ni));
                    return;
                }
                // Clicking an edge inserts a node — the third of the three
                // Scratch gestures (drag a node, toggle it, add one).
                if self.hit_vector(x, y).is_none()
                    && let Some((path, seg, t)) = self.hit_segment(x, y)
                {
                    self.push_undo();
                    if let Some(p) = self.active_paths_mut().and_then(|ps| ps.get_mut(path)) {
                        let idx = p.insert_node(seg, t);
                        self.sel_node = Some((path, idx));
                        self.sel_nodes = vec![(path, idx)];
                    }
                    self.invalidate_vectors();
                } else if self.hit_vector(x, y).is_none() && !shift {
                    self.sel_nodes.clear();
                }
            }
            t if t.is_select() => {
                // A bare click with a marquee tool clears the selection.
                self.push_undo();
                if let Some(d) = &mut self.doc {
                    d.selection = None;
                }
                self.ants_valid = false;
            }
            _ => {}
        }
    }

    /// The pixel bucket: flood the active layer from (x, y).
    fn flood_at(&mut self, x: f32, y: f32) {
        self.push_undo();
        let color = self.stroke_color();
        let (tol, contig) = (self.tolerance, self.contiguous);
        let sel = self.doc.as_ref().and_then(|d| d.selection.clone());
        let frame = self.frame;
        if let Some(doc) = &mut self.doc {
            let active = doc.active;
            if let Some(l) = doc.layers.get_mut(active)
                && !l.locked
            {
                let off = l.offset;
                if let Some(g) = l.grid_mut(frame) {
                    floptle_image::brush::flood_fill(
                        g,
                        x as i32 - off.0,
                        y as i32 - off.1,
                        color,
                        tol,
                        contig,
                        sel.as_ref(),
                        floptle_image::Blend::Mix,
                        1.0,
                    );
                }
            }
        }
        self.invalidate_all();
    }

    fn canvas_size(&self) -> (u32, u32) {
        self.doc.as_ref().map_or((1, 1), |d| (d.w, d.h))
    }

    fn pick_color(&mut self, x: f32, y: f32) -> Option<[u8; 4]> {
        let (w, h) = self.canvas_size();
        let (xi, yi) = (x.floor() as i32, y.floor() as i32);
        if xi < 0 || yi < 0 || xi >= w as i32 || yi >= h as i32 {
            return None;
        }
        if self.flat_cache.is_none() {
            let doc = self.doc.as_ref()?;
            self.flat_cache = Some(composite::flatten(doc, self.frame));
        }
        let flat = self.flat_cache.as_ref()?;
        let o = (yi as usize * w as usize + xi as usize) * 4;
        Some([*flat.get(o)?, flat[o + 1], flat[o + 2], flat[o + 3]])
    }

    fn prune_active(&mut self) {
        let frame = self.frame;
        if let Some(doc) = &mut self.doc {
            let active = doc.active;
            if let Some(g) = doc.layers.get_mut(active).and_then(|l| l.grid_mut(frame)) {
                g.prune();
            }
        }
    }

    // --- shapes ------------------------------------------------------------

    fn shape_paths(&self, from: (f32, f32), to: (f32, f32)) -> Vec<VPath> {
        let stroke = VStroke {
            color: self.stroke_color2(),
            width: self.stroke_width,
            ..Default::default()
        };
        let mut p = match self.tool {
            ImgTool::Line => VPath::line(from.0, from.1, to.0, to.1, stroke.clone()),
            ImgTool::Rectangle => {
                let r = rect_between(from, to);
                VPath::rect(r.x as f32, r.y as f32, r.w as f32, r.h as f32)
            }
            ImgTool::Ellipse => {
                let r = rect_between(from, to);
                VPath::ellipse(
                    r.x as f32 + r.w as f32 * 0.5,
                    r.y as f32 + r.h as f32 * 0.5,
                    r.w as f32 * 0.5,
                    r.h as f32 * 0.5,
                )
            }
            _ => return Vec::new(),
        };
        if self.tool != ImgTool::Line {
            p.fill = self.shape_fill.then(|| Paint::Solid(self.stroke_color()));
            p.stroke = self.shape_stroke.then_some(stroke);
            if p.fill.is_none() && p.stroke.is_none() {
                p.fill = Some(Paint::Solid(self.stroke_color()));
            }
        }
        vec![p]
    }

    fn commit_shape(&mut self, from: (f32, f32), to: (f32, f32)) {
        let paths = self.shape_paths(from, to);
        if paths.is_empty() {
            return;
        }
        self.push_undo();
        let aa = !self.pixel_mode();
        // On a vector layer a shape joins the layer's shapes, as every vector
        // editor does; a layer per rectangle buried the drawing in layers.
        let onto_vector = self.doc.as_ref().and_then(|d| d.layers.get(d.active)).is_some_and(|l| l.kind.is_vector() && !l.locked);
        if onto_vector {
            if let Some(ps) = self.active_paths_mut() {
                ps.extend(paths);
                let last = ps.len() - 1;
                self.sel_node = Some((last, 0));
            }
            self.invalidate_vectors();
            return;
        }
        if self.shape_vector {
            // Same tool, one modifier: a new vector layer instead of pixels.
            let name = format!("{} shape", self.tool.label().0);
            if let Some(doc) = &mut self.doc {
                let mut l = floptle_image::doc::Layer::vector(name);
                l.kind = LayerKind::Vector { paths };
                doc.add_layer(l);
            }
            self.invalidate_vectors();
            return;
        }
        let sel = self.doc.as_ref().and_then(|d| d.selection.clone());
        let frame = self.frame;
        if let Some(doc) = &mut self.doc {
            let canvas = (doc.w, doc.h);
            let active = doc.active;
            if let Some(l) = doc.layers.get_mut(active)
                && !l.locked
            {
                let off = l.offset;
                if let Some(g) = l.grid_mut(frame) {
                    floptle_image::brush::stamp_paths(
                        g,
                        &paths,
                        aa,
                        off,
                        canvas,
                        sel.as_ref(),
                        floptle_image::Blend::Mix,
                        1.0,
                    );
                } else {
                    self.status = Some(("shapes need a pixel layer".into(), 3.0));
                }
            }
        }
        self.invalidate_all();
    }

    // --- vector editing ----------------------------------------------------

    pub(crate) fn active_paths(&self) -> Option<&Vec<VPath>> {
        match &self.doc.as_ref()?.layers.get(self.doc.as_ref()?.active)?.kind {
            LayerKind::Vector { paths } => Some(paths),
            _ => None,
        }
    }

    fn active_paths_mut(&mut self) -> Option<&mut Vec<VPath>> {
        let doc = self.doc.as_mut()?;
        let active = doc.active;
        match &mut doc.layers.get_mut(active)?.kind {
            LayerKind::Vector { paths } => Some(paths),
            _ => None,
        }
    }

    /// (path, node, handle) under the cursor — `handle` is `Some(true)` for the
    /// incoming handle, `Some(false)` for outgoing, `None` for the node itself.
    fn hit_vector(&self, x: f32, y: f32) -> Option<(usize, usize, Option<bool>)> {
        let tol = (7.0 / self.zoom).max(1.5);
        let paths = self.active_paths()?;
        // The handles on the picked shapes win, so a handle lying on top of a
        // node can still be grabbed.
        for pi in self.reshape_paths() {
            let Some(p) = paths.get(pi) else { continue };
            for (ni, n) in p.nodes.iter().enumerate() {
                if n.kind != NodeKind::Curve {
                    continue;
                }
                for (is_in, h) in [(true, n.h_in), (false, n.h_out)] {
                    let (hx, hy) = (n.p[0] + h[0], n.p[1] + h[1]);
                    if h != [0.0, 0.0] && (hx - x).powi(2) + (hy - y).powi(2) <= tol * tol {
                        return Some((pi, ni, Some(is_in)));
                    }
                }
            }
        }
        for (pi, p) in paths.iter().enumerate() {
            if let Some(ni) = p.hit_node(x, y, tol) {
                return Some((pi, ni, None));
            }
        }
        None
    }

    /// The shapes whose curve handles the reshape tool shows: every shape
    /// with a picked node.
    fn reshape_paths(&self) -> Vec<usize> {
        let mut out: Vec<usize> = self.sel_nodes.iter().map(|k| k.0).chain(self.sel_node.map(|k| k.0)).collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    fn hit_segment(&self, x: f32, y: f32) -> Option<(usize, usize, f32)> {
        let tol = (6.0 / self.zoom).max(1.5);
        let paths = self.active_paths()?;
        for (pi, p) in paths.iter().enumerate() {
            if let Some((seg, t)) = p.hit_segment(x, y, tol) {
                return Some((pi, seg, t));
            }
        }
        None
    }

    fn drag_vector_node(
        &mut self,
        path: usize,
        node: usize,
        handle: Option<bool>,
        x: f32,
        y: f32,
        shift: bool,
    ) {
        if let Some(p) = self.active_paths_mut().and_then(|ps| ps.get_mut(path))
            && let Some(n) = p.nodes.get_mut(node)
        {
            match handle {
                None => n.p = [x, y],
                Some(is_in) => {
                    let h = [x - n.p[0], y - n.p[1]];
                    if is_in {
                        n.h_in = h;
                        if !shift {
                            n.h_out = [-h[0], -h[1]]; // symmetric unless Shift breaks it
                        }
                    } else {
                        n.h_out = h;
                        if !shift {
                            n.h_in = [-h[0], -h[1]];
                        }
                    }
                    n.kind = NodeKind::Curve;
                }
            }
        }
        self.invalidate_vectors();
    }

    fn toggle_node_kind(&mut self, x: f32, y: f32) {
        let Some((pi, ni, _)) = self.hit_vector(x, y) else { return };
        self.push_undo();
        if let Some(p) = self.active_paths_mut().and_then(|ps| ps.get_mut(pi))
            && let Some(n) = p.nodes.get_mut(ni)
        {
            n.kind = if n.kind == NodeKind::Corner { NodeKind::Curve } else { NodeKind::Corner };
            // Dropping to a corner drops the handles too, or they'd come back.
            if n.kind == NodeKind::Corner {
                n.h_in = [0.0, 0.0];
                n.h_out = [0.0, 0.0];
            }
        }
        self.invalidate_vectors();
    }

    fn pen_click(&mut self, x: f32, y: f32, close: bool) {
        let mut p = self.pen.take().unwrap_or(VPath {
            nodes: Vec::new(),
            closed: false,
            fill: Some(Paint::Solid(self.color)),
            stroke: None,
            even_odd: false,
            more: Vec::new(), clips: Vec::new(), group: 0,
        });
        // Clicking the first node again (or Shift-clicking) closes the path.
        let near_start = p
            .nodes
            .first()
            .is_some_and(|n| (n.p[0] - x).abs() + (n.p[1] - y).abs() < (8.0 / self.zoom).max(2.0));
        if (close || near_start) && p.nodes.len() >= 3 {
            p.closed = true;
            self.commit_pen(p);
            return;
        }
        p.nodes.push(VNode::corner(x, y));
        self.pen = Some(p);
    }

    /// Finish the pen path onto a vector layer (creating one if needed).
    pub(crate) fn commit_pen(&mut self, p: VPath) {
        if p.nodes.len() < 2 {
            self.pen = None;
            return;
        }
        self.push_undo();
        if self.active_paths().is_some() {
            if let Some(ps) = self.active_paths_mut() {
                ps.push(p);
            }
        } else if let Some(doc) = &mut self.doc {
            let mut l = floptle_image::doc::Layer::vector("Vector");
            l.kind = LayerKind::Vector { paths: vec![p] };
            doc.add_layer(l);
        }
        self.pen = None;
        self.invalidate_vectors();
    }

    /// Escape: back out of whatever is in flight, newest first. Returns true
    /// when something was cancelled (so the editor's Escape chain stops here).
    pub(crate) fn cancel_pen(&mut self) -> bool {
        if self.pen.take().is_some() {
            return true;
        }
        if self.cancel_text() || self.cancel_transform() {
            return true;
        }
        if self.filter.is_some() {
            self.cancel_filter();
            return true;
        }
        if !self.sel_shapes.is_empty() || !self.sel_nodes.is_empty() {
            self.clear_shape_selection();
            self.sel_nodes.clear();
            return true;
        }
        false
    }

    /// The path at `i` on the active vector layer.
    pub(crate) fn vector_path_mut(&mut self, i: usize) -> Option<&mut VPath> {
        self.active_paths_mut()?.get_mut(i)
    }

    // --- shapes: the select tool -------------------------------------------

    /// The shapes picked with the select tool, if they are on the active layer
    /// and still exist.
    pub(crate) fn selected_shapes(&self) -> Vec<usize> {
        let Some(doc) = self.doc.as_ref() else { return Vec::new() };
        if doc.active != self.sel_layer {
            return Vec::new();
        }
        let n = self.active_paths().map_or(0, |p| p.len());
        self.sel_shapes.iter().copied().filter(|&i| i < n).collect()
    }

    /// Pick `sel` on layer `layer` (whole groups), and show the first one's
    /// fill and outline in the toolbar, as Scratch does: what you change
    /// next starts from what the shape already is.
    pub(crate) fn set_shape_selection(&mut self, layer: usize, sel: Vec<usize>) {
        let sel = match self.doc.as_ref().and_then(|d| d.layers.get(layer)).map(|l| &l.kind) {
            Some(LayerKind::Vector { paths }) => shapes::expand_groups(paths, &sel),
            _ => Vec::new(),
        };
        // The picks are on the active layer: picking makes their layer it.
        if !sel.is_empty()
            && let Some(d) = self.doc.as_mut()
        {
            d.active = layer;
        }
        self.sel_layer = layer;
        self.sel_shapes = sel;
        self.sel_box = None;
        let first = self.selected_shapes().first().and_then(|&i| self.active_paths()?.get(i).cloned());
        if let Some(p) = first {
            if let Some(f) = &p.fill {
                let (style, a, b) = shapes::style_of(f);
                self.fill_style = style;
                self.color = a;
                self.fill2 = b;
            }
            if let Some(s) = &p.stroke {
                self.color2 = s.color;
                self.stroke_width = s.width;
            }
        }
    }

    pub(crate) fn clear_shape_selection(&mut self) {
        self.sel_shapes.clear();
        self.sel_box = None;
    }

    /// The picked shapes' box, canvas space. Kept until the shapes change.
    fn selection_box(&mut self) -> Option<(f32, f32, f32, f32)> {
        if self.sel_box.is_none() {
            let sel = self.selected_shapes();
            self.sel_box = self.active_paths().and_then(|p| shapes::bounds(p, &sel));
        }
        self.sel_box
    }

    /// The corners of the select tool's box: the live transform's while one
    /// is under way, else the picked shapes' box.
    pub(crate) fn select_corners(&mut self) -> Option<[(f32, f32); 4]> {
        if self.xform.is_some() {
            return self.xform_corners();
        }
        let r = box_rect(self.selection_box())?;
        let (x0, y0, x1, y1) = (r.x as f32, r.y as f32, r.right() as f32, r.bottom() as f32);
        Some([(x0, y0), (x1, y0), (x1, y1), (x0, y1)])
    }

    /// The topmost shape under (x, y) on any visible, unlocked vector layer,
    /// as (layer, shape). The active layer is not asked first: a click picks
    /// what you see on top, wherever it lives.
    pub(crate) fn hit_any_shape(&self, x: f32, y: f32) -> Option<(usize, usize)> {
        let doc = self.doc.as_ref()?;
        let tol = (4.0 / self.zoom).max(0.5);
        doc.layers.iter().enumerate().rev().find_map(|(li, l)| match &l.kind {
            LayerKind::Vector { paths } if l.visible && !l.locked => {
                floptle_image::vector::hit_shape(paths, x - l.offset.0 as f32, y - l.offset.1 as f32, tol)
                    .map(|i| (li, i))
            }
            _ => None,
        })
    }

    /// A press (or a click, `drag` false) with the select tool.
    ///
    /// A handle of the picked shapes' box grabs it; a shape picks it (and its
    /// group) and, dragged, moves everything picked; Shift adds or takes
    /// away; inside the box moves what is picked; anywhere else starts a box
    /// to pick with, or with a bare click drops the pick.
    fn select_press(&mut self, x: f32, y: f32, shift: bool, drag: bool) {
        if drag && !self.selected_shapes().is_empty() && self.xform.is_none() && self.begin_vector_transform() {
            if self.grab_transform_part(x, y, false) {
                self.drag = Some(Drag::Shapes);
                return;
            }
            // Nothing grabbed: nothing moved either, so the session just goes.
            self.xform = None;
        }
        match self.hit_any_shape(x, y) {
            Some((layer, i)) => {
                if self.doc.as_ref().is_some_and(|d| d.active != layer) {
                    self.commit_live();
                    if let Some(d) = self.doc.as_mut() {
                        d.active = layer;
                    }
                    self.sel_node = None;
                    self.sel_nodes.clear();
                    self.clear_shape_selection();
                    self.invalidate_all();
                }
                let picked = self.selected_shapes();
                let group = self.active_paths().map_or(vec![i], |p| shapes::expand_groups(p, &[i]));
                let sel = if shift {
                    if group.iter().all(|g| picked.contains(g)) {
                        picked.into_iter().filter(|g| !group.contains(g)).collect()
                    } else {
                        [picked, group].concat()
                    }
                } else if picked.contains(&i) {
                    picked
                } else {
                    group
                };
                let mut sel = sel;
                sel.sort_unstable();
                sel.dedup();
                self.set_shape_selection(layer, sel);
                if drag && !self.selected_shapes().is_empty() && self.begin_vector_transform() {
                    self.grab_transform_part(x, y, true);
                    self.drag = Some(Drag::Shapes);
                }
            }
            None => {
                let inside = self.select_corners().is_some_and(|c| point_in_quad((x, y), &c));
                if drag && inside && !shift && self.begin_vector_transform() {
                    self.grab_transform_part(x, y, true);
                    self.drag = Some(Drag::Shapes);
                    return;
                }
                if !shift {
                    self.clear_shape_selection();
                }
                if drag {
                    self.drag = Some(Drag::Marquee { from: (x, y) });
                }
            }
        }
    }

    /// The box a marquee was dragged out to: pick every shape it touches on
    /// the active layer (Shift adds to what was picked).
    fn marquee_shapes(&mut self, from: (f32, f32), to: (f32, f32), shift: bool) {
        let (x0, y0, x1, y1) = (from.0.min(to.0), from.1.min(to.1), from.0.max(to.0), from.1.max(to.1));
        let Some(doc) = self.doc.as_ref() else { return };
        // The active layer when it holds shapes, else the topmost that does.
        let layer = if doc.layers.get(doc.active).is_some_and(|l| l.kind.is_vector()) {
            doc.active
        } else {
            match doc.layers.iter().rposition(|l| l.kind.is_vector() && l.visible) {
                Some(i) => i,
                None => return,
            }
        };
        let LayerKind::Vector { paths } = &doc.layers[layer].kind else { return };
        let off = doc.layers[layer].offset;
        let mut sel: Vec<usize> = paths
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.extent().is_some_and(|e| {
                    e.0 + off.0 as f32 <= x1 && e.2 + off.0 as f32 >= x0 && e.1 + off.1 as f32 <= y1 && e.3 + off.1 as f32 >= y0
                })
            })
            .map(|(i, _)| i)
            .collect();
        if shift && layer == self.sel_layer {
            sel.extend(self.selected_shapes());
        }
        sel.sort_unstable();
        sel.dedup();
        if let Some(d) = self.doc.as_mut() {
            d.active = layer;
        }
        self.set_shape_selection(layer, sel);
    }

    /// Remove the picked shapes. False when nothing was picked.
    pub(crate) fn delete_shapes(&mut self) -> bool {
        let mut sel = self.selected_shapes();
        if sel.is_empty() {
            return false;
        }
        self.commit_live();
        self.push_undo();
        sel.sort_unstable();
        if let Some(paths) = self.active_paths_mut() {
            for &i in sel.iter().rev() {
                paths.remove(i);
            }
        }
        self.clear_shape_selection();
        self.sel_node = None;
        self.sel_nodes.clear();
        self.invalidate_vectors();
        true
    }

    /// Copy (or cut) the picked shapes. False when nothing was picked.
    pub(crate) fn copy_shapes(&mut self, cut: bool) -> bool {
        let sel = self.selected_shapes();
        let Some(paths) = self.active_paths() else { return false };
        if sel.is_empty() {
            return false;
        }
        let n = sel.len();
        self.shape_clip = Some(sel.iter().map(|&i| paths[i].clone()).collect());
        self.clip_shapes = true;
        if cut {
            self.delete_shapes();
        }
        self.toast(format!("{} {n} shape{}", if cut { "cut" } else { "copied" }, if n == 1 { "" } else { "s" }));
        true
    }

    /// Add `new` shapes on top of the active vector layer (or a new one) and
    /// pick them.
    fn add_shapes(&mut self, new: Vec<VPath>) {
        self.commit_live();
        self.push_undo();
        if self.active_paths().is_none()
            && let Some(doc) = self.doc.as_mut()
        {
            doc.add_layer(floptle_image::doc::Layer::vector("Shapes"));
        }
        let Some(paths) = self.active_paths_mut() else { return };
        // A pasted group stays a group, but a group of its own: the copy is
        // not part of the original.
        let mut renumber: Vec<(u32, u32)> = Vec::new();
        let mut next = paths.iter().map(|p| p.group).max().unwrap_or(0);
        let start = paths.len();
        for mut p in new {
            if p.group != 0 {
                p.group = match renumber.iter().find(|(old, _)| *old == p.group) {
                    Some((_, n)) => *n,
                    None => {
                        next += 1;
                        renumber.push((p.group, next));
                        next
                    }
                };
            }
            paths.push(p);
        }
        let end = paths.len();
        let layer = self.doc.as_ref().map_or(0, |d| d.active);
        self.set_shape_selection(layer, (start..end).collect());
        self.invalidate_vectors();
    }

    /// Paste copied shapes, a little down and right of where they were, so
    /// the copy is visibly a copy. Pasting again steps again.
    pub(crate) fn paste_shapes(&mut self) -> bool {
        let Some(mut clip) = self.shape_clip.clone() else { return false };
        for p in clip.iter_mut() {
            p.translate(10.0, 10.0);
        }
        self.shape_clip = Some(clip.clone());
        self.add_shapes(clip);
        self.tool = ImgTool::Select;
        true
    }

    /// Duplicate the picked shapes, offset like a paste, without touching
    /// the clipboard. False when nothing was picked.
    pub(crate) fn duplicate_shapes(&mut self) -> bool {
        let sel = self.selected_shapes();
        let Some(paths) = self.active_paths() else { return false };
        if sel.is_empty() {
            return false;
        }
        let copies: Vec<VPath> = sel
            .iter()
            .map(|&i| {
                let mut p = paths[i].clone();
                p.translate(10.0, 10.0);
                p
            })
            .collect();
        self.add_shapes(copies);
        true
    }

    /// Group the picked shapes (or, `ungroup`, take them out of their groups).
    pub(crate) fn group_shapes(&mut self, ungroup: bool) -> bool {
        let sel = self.selected_shapes();
        if sel.is_empty() || (!ungroup && sel.len() < 2) {
            return false;
        }
        self.commit_live();
        self.push_undo();
        if let Some(paths) = self.active_paths_mut() {
            if ungroup {
                shapes::ungroup(paths, &sel);
            } else {
                shapes::group(paths, &sel);
            }
        }
        self.toast(if ungroup { "ungrouped" } else { "grouped" });
        self.invalidate_vectors();
        true
    }

    /// Restack the picked shapes.
    pub(crate) fn arrange_shapes(&mut self, how: Arrange) -> bool {
        let sel = self.selected_shapes();
        if sel.is_empty() {
            return false;
        }
        self.commit_live();
        self.push_undo();
        let moved = self.active_paths_mut().map(|paths| shapes::arrange(paths, &sel, how));
        if let Some(moved) = moved {
            self.sel_shapes = moved;
        }
        self.invalidate_vectors();
        true
    }

    /// Mirror the picked shapes in place.
    pub(crate) fn flip_shapes(&mut self, horizontal: bool) -> bool {
        let sel = self.selected_shapes();
        if sel.is_empty() {
            return false;
        }
        self.commit_live();
        self.push_undo();
        if let Some(paths) = self.active_paths_mut() {
            shapes::flip(paths, &sel, horizontal);
        }
        self.invalidate_vectors();
        true
    }

    /// Give the picked shapes the toolbar's fill. Call `begin_edit` first (a
    /// dragged slider is one undo step).
    pub(crate) fn fill_selection(&mut self) {
        let sel = self.selected_shapes();
        let (style, a, b) = (self.fill_style, self.stroke_color(), self.locked_color(self.fill2));
        if let Some(paths) = self.active_paths_mut() {
            for i in sel {
                let p = &mut paths[i];
                // A line has nothing to fill.
                if p.fill.is_some() || p.closed {
                    p.fill = Some(shapes::paint_for(p, style, a, b));
                }
            }
        }
        self.invalidate_vectors();
    }

    /// Give the picked shapes the toolbar's outline; width 0 takes it off.
    pub(crate) fn outline_selection(&mut self) {
        let sel = self.selected_shapes();
        let (color, width) = (self.stroke_color2(), self.stroke_width);
        if let Some(paths) = self.active_paths_mut() {
            for i in sel {
                let p = &mut paths[i];
                if width <= 0.0 {
                    p.stroke = None;
                } else {
                    let s = p.stroke.get_or_insert_with(VStroke::default);
                    s.color = color;
                    s.width = width;
                }
            }
        }
        self.invalidate_vectors();
    }

    /// The fill bucket on a shape: the shape under the click, on any layer,
    /// takes the fill colour (or gradient). False when no shape was there.
    fn fill_shape_at(&mut self, x: f32, y: f32) -> bool {
        let Some((layer, i)) = self.hit_any_shape(x, y) else { return false };
        self.push_undo();
        let (style, a, b) = (self.fill_style, self.stroke_color(), self.locked_color(self.fill2));
        if let Some(LayerKind::Vector { paths }) = self.doc.as_mut().and_then(|d| d.layers.get_mut(layer)).map(|l| &mut l.kind)
            && let Some(p) = paths.get_mut(i)
        {
            shapes::fill_shape(p, style, a, b);
        }
        self.invalidate_vectors();
        true
    }

    /// Delete the nodes picked with the reshape tool. A shape left with too
    /// few to be a shape goes. False when no node was picked.
    pub(crate) fn delete_nodes(&mut self) -> bool {
        let mut picked = self.sel_nodes.clone();
        if let Some(n) = self.sel_node
            && !picked.contains(&n)
        {
            picked.push(n);
        }
        if picked.is_empty() || self.active_paths().is_none() {
            return false;
        }
        self.push_undo();
        picked.sort_unstable();
        let mut gone: Vec<usize> = Vec::new();
        if let Some(paths) = self.active_paths_mut() {
            let mut i = 0;
            while i < picked.len() {
                let pi = picked[i].0;
                let nodes: Vec<usize> = picked.iter().filter(|(p, _)| *p == pi).map(|(_, n)| *n).collect();
                i += nodes.len();
                if let Some(p) = paths.get_mut(pi)
                    && !shapes::delete_nodes(p, &nodes)
                {
                    gone.push(pi);
                }
            }
            for &pi in gone.iter().rev() {
                paths.remove(pi);
            }
        }
        self.sel_node = None;
        self.sel_nodes.clear();
        self.clear_shape_selection();
        self.invalidate_vectors();
        true
    }

    /// Finish a brush stroke on a vector layer as a shape.
    fn commit_vector_brush(&mut self) {
        let pts = std::mem::take(&mut self.lasso);
        let width = (self.brush.radius * 2.0).max(1.0);
        let Some(mut p) = shapes::brush_path(&pts, width, self.stroke_color()) else { return };
        if self.fill_style != FillStyle::Solid {
            p.fill = Some(shapes::paint_for(&p, self.fill_style, self.stroke_color(), self.locked_color(self.fill2)));
        }
        self.push_undo();
        if let Some(paths) = self.active_paths_mut() {
            paths.push(p);
        }
        self.invalidate_vectors();
    }

    /// Whether brush strokes become shapes: the active layer holds shapes.
    fn brush_makes_shapes(&self) -> bool {
        self.tool != ImgTool::Eraser
            && self.doc.as_ref().and_then(|d| d.layers.get(d.active)).is_some_and(|l| l.kind.is_vector() && !l.locked && l.visible)
    }

    // --- destructive filters, with a live preview ---------------------------

    /// Start a filter preview on the active layer.
    pub(crate) fn begin_filter(&mut self, kind: FilterKind) {
        let ok = self
            .doc
            .as_ref()
            .and_then(|d| d.layers.get(d.active))
            .is_some_and(|l| l.kind.is_raster() && !l.locked);
        if !ok {
            self.toast("filters need an unlocked pixel layer");
            return;
        }
        let Some(base) = self.doc.clone() else { return };
        let (a, b) = kind.defaults();
        self.filter = Some(FilterState { kind, a, b, mono: false, base });
        self.apply_filter_preview();
    }

    pub(crate) fn set_filter_params(&mut self, a: f32, b: f32, mono: bool) {
        if let Some(f) = self.filter.as_mut() {
            f.a = a;
            f.b = b;
            f.mono = mono;
        }
        self.apply_filter_preview();
    }

    /// Re-run the filter from its snapshot. Every parameter change lands here,
    /// which is why the result never compounds.
    fn apply_filter_preview(&mut self) {
        let Some(f) = self.filter.clone() else { return };
        self.doc = Some(f.base.clone());
        let frame = self.frame;
        let Some(doc) = self.doc.as_mut() else { return };
        let sel = doc.selection.clone();
        // A tiling document blurs across the seam; a clamped blur would build a
        // bright rim exactly where the texture repeats.
        let tiling = doc.tiling;
        let active = doc.active;
        let Some(layer) = doc.layers.get_mut(active) else { return };
        let off = layer.offset;
        let Some(g) = layer.grid_mut(frame) else { return };
        let (gw, gh) = (g.width(), g.height());
        let before = g.to_rgba();
        let mut buf = before.clone();
        match f.kind {
            FilterKind::Blur => floptle_image::filter::blur(&mut buf, gw, gh, f.a, tiling),
            FilterKind::Sharpen => floptle_image::filter::sharpen(&mut buf, gw, gh, f.a, f.b),
            FilterKind::Noise => floptle_image::filter::noise(&mut buf, gw, gh, f.a, f.mono, 1),
            FilterKind::Pixelate => floptle_image::filter::pixelate(&mut buf, gw, gh, f.a as u32),
            FilterKind::Offset => floptle_image::filter::offset_wrap(
                &mut buf,
                gw,
                gh,
                (f.a * gw as f32) as i32,
                (f.b * gh as f32) as i32,
            ),
            FilterKind::Seamless => floptle_image::filter::seamless(&mut buf, gw, gh, f.a as u32),
            FilterKind::NormalMap => {
                floptle_image::filter::normal_from_height(&mut buf, gw, gh, f.a, true)
            }
        }
        // Write back, weighted by the selection (canvas space → layer space).
        g.edit_rect(Rect::size(gw, gh), |x, y, px| {
            let k = sel.as_ref().map_or(1.0, |s| s.at(x + off.0, y + off.1));
            if k <= 0.0 {
                return;
            }
            let o = (y as usize * gw as usize + x as usize) * 4;
            if o + 4 > buf.len() {
                return;
            }
            for i in 0..4 {
                px[i] = floptle_image::u8c(
                    before[o + i] as f32 + (buf[o + i] as f32 - before[o + i] as f32) * k,
                );
            }
        });
        self.invalidate_all();
    }

    pub(crate) fn commit_filter(&mut self) {
        let Some(f) = self.filter.take() else { return };
        // The undo step is the document as it was before the preview started.
        self.undo.push(f.base);
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.mark_dirty();
        self.toast(format!("{} applied", f.kind.label()));
    }

    pub(crate) fn cancel_filter(&mut self) {
        let Some(f) = self.filter.take() else { return };
        self.doc = Some(f.base);
        self.invalidate_all();
    }

    // --- free transform -----------------------------------------------------

    /// Lift the selection (or, with none, the active layer's painted content)
    /// A press at `(x, y)` that lands inside the live selection: arm the
    /// transform on it and grab it, so the drag that follows moves it.
    ///
    /// Returns whether the press was claimed. `false` means "there was nothing
    /// under you" and the caller goes on to start a new marquee.
    fn press_moves_selection(&mut self, x: f32, y: f32) -> bool {
        let inside = self
            .doc
            .as_ref()
            .and_then(|d| d.selection.as_ref())
            .is_some_and(|m| m.at(x.floor() as i32, y.floor() as i32) > 0.0);
        if !inside || !self.begin_transform() {
            return false;
        }
        // The transform is modal until committed, and the tool follows it —
        // the same thing a paste already does, so the two arrive in the same
        // state rather than two states that look alike.
        self.tool = ImgTool::Transform;
        self.grab_transform(x, y);
        true
    }

    /// Duplicate the selection in place and float the copy, ready to be dragged.
    ///
    /// Not a copy-then-paste: that costs two actions and destroys whatever was
    /// on the clipboard, so stamping the same bit of art repeatedly meant
    /// re-copying it every time. `lift: false` is the whole
    /// difference from a move — the original stays where it is.
    pub(crate) fn duplicate_selection(&mut self) -> bool {
        if self.xform.is_some() {
            self.commit_transform();
        }
        if !self.begin_transform() {
            return false;
        }
        if let Some(sess) = self.xform.as_mut() {
            sess.lift = false;
            // Re-lay it from the untouched base, or the original stays lifted
            // from the preview that ran when the session opened.
            sess.base = self.doc.clone().unwrap_or_else(|| sess.base.clone());
        }
        self.tool = ImgTool::Transform;
        self.apply_xform_preview();
        self.toast("duplicated — drag to place, Enter to apply");
        true
    }

    /// into a transform session. Returns false when there's nothing to lift.
    pub(crate) fn begin_transform(&mut self) -> bool {
        if self.xform.is_some() {
            return true;
        }
        let frame = self.frame;
        let Some(doc) = self.doc.as_ref() else { return false };
        let layer = doc.layers.get(doc.active);
        let Some(layer) = layer else { return false };
        if layer.locked {
            self.toast("this layer is locked");
            return false;
        }
        if layer.kind.is_vector() {
            return self.begin_vector_transform();
        }
        if !layer.kind.is_raster() {
            self.toast("free transform needs a pixel or vector layer");
            return false;
        }
        let off = layer.offset;
        let Some(grid) = layer.grid(frame) else { return false };
        // The selection decides what moves; with none, everything painted does.
        let rect = match doc.selection.as_ref() {
            Some(sel) => sel.selected_bounds(),
            None => {
                let b = grid.opaque_bounds();
                Rect::new(b.x + off.0, b.y + off.1, b.w, b.h)
            }
        }
        .intersect(doc.bounds());
        if rect.is_empty() {
            self.toast("nothing to transform on this layer");
            return false;
        }
        // Read the pixels in canvas space, masked by the selection.
        let mut src = grid.read_rect(Rect::new(rect.x - off.0, rect.y - off.1, rect.w, rect.h));
        if let Some(sel) = doc.selection.as_ref() {
            for y in 0..rect.h as i32 {
                for x in 0..rect.w as i32 {
                    let o = (y as usize * rect.w as usize + x as usize) * 4;
                    let k = sel.at(rect.x + x, rect.y + y);
                    src[o + 3] = floptle_image::u8c(src[o + 3] as f32 * k);
                }
            }
        }
        let base = doc.clone();
        self.xform = Some(XformSession {
            base,
            src,
            rect,
            xf: floptle_image::transform::Xform {
                pivot: (rect.x as f32 + rect.w as f32 / 2.0, rect.y as f32 + rect.h as f32 / 2.0),
                ..Default::default()
            },
            grab: None,
            lift: true,
            vector: None,
            shapes: Vec::new(),
        });
        self.apply_xform_preview();
        true
    }

    /// A transform session over vector shapes: the shapes picked with the
    /// select tool, else the reshape tool's shape, else every shape on the layer.
    fn begin_vector_transform(&mut self) -> bool {
        let picked = self.selected_shapes();
        let picked = if !picked.is_empty() {
            picked
        } else {
            let n = self.active_paths().map_or(0, |p| p.len());
            match self.sel_node {
                Some((pi, _)) if pi < n => vec![pi],
                _ => (0..n).collect(),
            }
        };
        self.begin_vector_transform_of(picked)
    }

    /// A transform session over the shapes at `picked` on the active layer.
    fn begin_vector_transform_of(&mut self, picked: Vec<usize>) -> bool {
        let Some(doc) = self.doc.as_ref() else { return false };
        let Some(LayerKind::Vector { paths }) = doc.layers.get(doc.active).map(|l| &l.kind) else { return false };
        let picked: Vec<usize> = picked.into_iter().filter(|&i| i < paths.len()).collect();
        let Some(rect) = box_rect(shapes::bounds(paths, &picked)) else {
            self.toast("nothing to transform on this layer");
            return false;
        };
        let originals = picked.iter().map(|&i| paths[i].clone()).collect();
        self.xform = Some(XformSession {
            base: doc.clone(),
            src: Vec::new(),
            rect,
            xf: floptle_image::transform::Xform {
                pivot: (rect.x as f32 + rect.w as f32 / 2.0, rect.y as f32 + rect.h as f32 / 2.0),
                ..Default::default()
            },
            grab: None,
            lift: true,
            vector: Some(picked),
            shapes: originals,
        });
        true
    }

    /// The four transformed corners, canvas space, clockwise from top-left.
    pub(crate) fn xform_corners(&self) -> Option<[(f32, f32); 4]> {
        let s = self.xform.as_ref()?;
        let r = s.rect;
        let (x0, y0) = (r.x as f32, r.y as f32);
        let (x1, y1) = (r.right() as f32, r.bottom() as f32);
        Some([
            s.xf.apply(x0, y0),
            s.xf.apply(x1, y0),
            s.xf.apply(x1, y1),
            s.xf.apply(x0, y1),
        ])
    }

    /// Where the rotate handle sits (above the top edge).
    pub(crate) fn xform_rotate_handle(&self) -> Option<(f32, f32)> {
        Some(rotate_handle_of(&self.xform_corners()?, self.zoom))
    }

    /// Decide what a press at (x, y) grabs. Returns false if it fell outside,
    /// which the caller treats as "commit and move on".
    fn grab_transform(&mut self, x: f32, y: f32) -> bool {
        self.grab_transform_part(x, y, true)
    }

    /// [`Self::grab_transform`], with `body` false grabbing only the handles
    /// (the corners and the rotate knob), not the inside of the box.
    fn grab_transform_part(&mut self, x: f32, y: f32, body: bool) -> bool {
        let tol = (9.0 / self.zoom.max(0.05)).max(1.5);
        let corners = match self.xform_corners() {
            Some(c) => c,
            None => return false,
        };
        let rot = self.xform_rotate_handle();
        let Some(s) = self.xform.as_mut() else { return false };
        let pivot = (s.xf.pivot.0 + s.xf.translate.0, s.xf.pivot.1 + s.xf.translate.1);
        if let Some(r) = rot
            && (r.0 - x).hypot(r.1 - y) <= tol
        {
            s.grab = Some(XformGrab::Rotate {
                from: (y - pivot.1).atan2(x - pivot.0),
                rotate: s.xf.rotate,
            });
            return true;
        }
        let half = (s.rect.w as f32 / 2.0, s.rect.h as f32 / 2.0);
        for (i, c) in corners.iter().enumerate() {
            if (c.0 - x).hypot(c.1 - y) <= tol {
                let local = match i {
                    0 => (-half.0, -half.1),
                    1 => (half.0, -half.1),
                    2 => (half.0, half.1),
                    _ => (-half.0, half.1),
                };
                s.grab = Some(XformGrab::Scale { local, scale: s.xf.scale });
                return true;
            }
        }
        if body && point_in_quad((x, y), &corners) {
            s.grab = Some(XformGrab::Move { from: (x, y), translate: s.xf.translate });
            return true;
        }
        false
    }

    /// Continue the grabbed handle. `shift` constrains (uniform scale, 15° rotation).
    fn drag_transform(&mut self, x: f32, y: f32, shift: bool) {
        let Some(s) = self.xform.as_mut() else { return };
        let Some(grab) = s.grab else { return };
        match grab {
            XformGrab::Move { from, translate } => {
                s.xf.translate = (translate.0 + x - from.0, translate.1 + y - from.1);
            }
            XformGrab::Scale { local, scale } => {
                // Work in the pre-rotation frame, so scaling a rotated box still
                // follows the corner you're holding.
                let pivot = (s.xf.pivot.0 + s.xf.translate.0, s.xf.pivot.1 + s.xf.translate.1);
                let (dx, dy) = (x - pivot.0, y - pivot.1);
                let (c, sn) = ((-s.xf.rotate).cos(), (-s.xf.rotate).sin());
                let (lx, ly) = (dx * c - dy * sn, dx * sn + dy * c);
                let mut sx = if local.0.abs() > 0.5 { lx / local.0 } else { scale.0 };
                let mut sy = if local.1.abs() > 0.5 { ly / local.1 } else { scale.1 };
                if shift {
                    let m = sx.abs().max(sy.abs());
                    sx = m * sx.signum();
                    sy = m * sy.signum();
                }
                s.xf.scale = (sx.clamp(-64.0, 64.0), sy.clamp(-64.0, 64.0));
            }
            XformGrab::Rotate { from, rotate } => {
                let pivot = (s.xf.pivot.0 + s.xf.translate.0, s.xf.pivot.1 + s.xf.translate.1);
                let now = (y - pivot.1).atan2(x - pivot.0);
                let mut a = rotate + (now - from);
                if shift {
                    let step = std::f32::consts::PI / 12.0;
                    a = (a / step).round() * step;
                }
                s.xf.rotate = a;
            }
        }
        self.apply_xform_preview();
    }

    /// Redraw the document from the snapshot with the current transform applied.
    /// Re-lay the floating transform from its snapshot after `xf` changed by
    /// some route other than a drag (the numeric editor). Same apply, so the
    /// two cannot land differently.
    pub(crate) fn reapply_transform(&mut self) {
        self.apply_xform_preview();
    }

    fn apply_xform_preview(&mut self) {
        if let Some(s) = self.xform.as_ref()
            && let Some(picked) = s.vector.clone()
        {
            // The shapes go through the box's transform as shapes: sharp at
            // any scale, and still made of nodes you can reshape after. Only
            // the picked shapes are redrawn from their originals; the rest of
            // the document is never touched, so a drag costs the shapes in hand.
            let m = floptle_image::vector::Affine::from_xform(&s.xf);
            let originals = s.shapes.clone();
            if let Some(paths) = self.active_paths_mut() {
                for (&i, orig) in picked.iter().zip(originals) {
                    if let Some(p) = paths.get_mut(i) {
                        *p = orig;
                        p.transform(&m);
                    }
                }
            }
            self.invalidate_vectors();
            return;
        }
        let Some(sess) = self.xform.clone() else { return };
        self.doc = Some(sess.base.clone());
        let frame = self.frame;
        let nearest = self.pixel_mode();
        let Some(doc) = self.doc.as_mut() else { return };
        let sel = doc.selection.clone();
        let active = doc.active;
        let Some(layer) = doc.layers.get_mut(active) else { return };
        let off = layer.offset;
        let Some(grid) = layer.grid_mut(frame) else { return };

        // 1. Lift: the source region leaves the layer. A paste skips this — its
        //    pixels came from the clipboard, and clearing the box they happen to
        //    land in would delete whatever was already there.
        if sess.lift {
            let clear =
                Rect::new(sess.rect.x - off.0, sess.rect.y - off.1, sess.rect.w, sess.rect.h);
            grid.edit_rect(clear, |lx, ly, px| {
                let k = sel.as_ref().map_or(1.0, |m| m.at(lx + off.0, ly + off.1));
                px[3] = floptle_image::u8c(px[3] as f32 * (1.0 - k));
            });
        }

        // 2. Land: only the destination box is touched, so a big canvas costs
        //    the size of the thing being moved, not the size of the document.
        let mut dest = Rect::EMPTY;
        let r = sess.rect;
        for (cx, cy) in [
            sess.xf.apply(r.x as f32, r.y as f32),
            sess.xf.apply(r.right() as f32, r.y as f32),
            sess.xf.apply(r.right() as f32, r.bottom() as f32),
            sess.xf.apply(r.x as f32, r.bottom() as f32),
        ] {
            dest = dest.union(Rect::new(cx.floor() as i32 - 1, cy.floor() as i32 - 1, 3, 3));
        }
        let dest = Rect::new(dest.x - off.0, dest.y - off.1, dest.w, dest.h);
        let (sw, sh) = (sess.rect.w, sess.rect.h);
        grid.edit_rect(dest, |lx, ly, px| {
            let (cx, cy) = (lx as f32 + off.0 as f32 + 0.5, ly as f32 + off.1 as f32 + 0.5);
            let (ux, uy) = sess.xf.inverse(cx, cy);
            let (fx, fy) = (ux - sess.rect.x as f32, uy - sess.rect.y as f32);
            if fx < 0.0 || fy < 0.0 || fx >= sw as f32 || fy >= sh as f32 {
                return;
            }
            let s = if nearest {
                sample_nearest(&sess.src, sw, sh, fx, fy)
            } else {
                sample_bilinear(&sess.src, sw, sh, fx, fy)
            };
            if s[3] == 0 {
                return;
            }
            *px = floptle_image::blend::over(*px, s, floptle_image::Blend::Mix, 1.0);
        });
        self.invalidate_all();
    }

    /// Set the transform from the panel's numeric fields.
    pub(crate) fn set_xform(&mut self, xf: floptle_image::transform::Xform) {
        if let Some(s) = self.xform.as_mut() {
            s.xf = xf;
        }
        self.apply_xform_preview();
    }

    pub(crate) fn commit_transform(&mut self) {
        let Some(s) = self.xform.take() else { return };
        self.undo.push(s.base);
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.mark_dirty();
        self.toast("transform applied");
    }

    pub(crate) fn cancel_transform(&mut self) -> bool {
        let Some(s) = self.xform.take() else { return false };
        self.doc = Some(s.base);
        self.invalidate_all();
        true
    }

    // --- text ----------------------------------------------------------------

    /// Start (or move) a text block at a canvas point.
    pub(crate) fn begin_text(&mut self, x: f32, y: f32) {
        let ok = self
            .doc
            .as_ref()
            .and_then(|d| d.layers.get(d.active))
            .is_some_and(|l| l.kind.is_raster() && !l.locked);
        if !ok {
            self.toast("text needs an unlocked pixel layer");
            return;
        }
        match self.text.as_mut() {
            Some(t) => {
                t.at = (x.floor(), y.floor());
                t.dirty = true;
            }
            None => {
                let Some(base) = self.doc.clone() else { return };
                self.text = Some(TextSession {
                    base,
                    at: (x.floor(), y.floor()),
                    text: String::new(),
                    size: if self.pixel_mode() { 12.0 } else { 48.0 },
                    bitmap: None,
                    dirty: true,
                    focus: true,
                });
            }
        }
    }

    /// Set the text and size from the panel.
    pub(crate) fn set_text(&mut self, text: String, size: f32) {
        if let Some(t) = self.text.as_mut() {
            t.text = text;
            t.size = size;
            t.dirty = true;
        }
    }

    pub(crate) fn text_needs_render(&self) -> bool {
        self.text.as_ref().is_some_and(|t| t.dirty)
    }

    /// True exactly once per text block: the frame its field should grab the
    /// keyboard. Asking on every frame traps focus in the field forever.
    pub(crate) fn take_text_focus(&mut self) -> bool {
        match self.text.as_mut() {
            Some(t) if t.focus => {
                t.focus = false;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn mark_text_dirty(&mut self) {
        if let Some(t) = self.text.as_mut() {
            t.dirty = true;
        }
    }

    /// Rasterize the text through the editor's own font stack and drop it into
    /// the document. Needs an egui `Context` (the font atlas lives there), so
    /// the tab calls this rather than the canvas.
    pub(crate) fn render_text(&mut self, ctx: &egui::Context) {
        let Some(t) = self.text.as_ref() else { return };
        if !t.dirty {
            return;
        }
        let (text, size) = (t.text.clone(), t.size);
        let color = self.stroke_color();
        let bitmap = if text.trim().is_empty() {
            None
        } else {
            rasterize_text(ctx, &text, size, color)
        };
        if let Some(t) = self.text.as_mut() {
            t.bitmap = bitmap;
            t.dirty = false;
        }
        self.apply_text_preview();
    }

    fn apply_text_preview(&mut self) {
        let Some(sess) = self.text.clone() else { return };
        self.doc = Some(sess.base.clone());
        let Some((bmp, bw, bh)) = sess.bitmap else {
            self.invalidate_all();
            return;
        };
        let frame = self.frame;
        let hard = self.pixel_mode();
        let Some(doc) = self.doc.as_mut() else { return };
        let sel = doc.selection.clone();
        let active = doc.active;
        let Some(layer) = doc.layers.get_mut(active) else { return };
        let off = layer.offset;
        let Some(grid) = layer.grid_mut(frame) else { return };
        let at = (sess.at.0.round() as i32, sess.at.1.round() as i32);
        let dest = Rect::new(at.0 - off.0, at.1 - off.1, bw, bh);
        grid.edit_rect(dest, |lx, ly, px| {
            let (bx, by) = (lx - dest.x, ly - dest.y);
            if bx < 0 || by < 0 || bx >= bw as i32 || by >= bh as i32 {
                return;
            }
            let o = (by as usize * bw as usize + bx as usize) * 4;
            let mut s = [bmp[o], bmp[o + 1], bmp[o + 2], bmp[o + 3]];
            if hard {
                // Pixel mode: text is crisp or it isn't there.
                s[3] = if s[3] >= 128 { 255 } else { 0 };
            }
            if s[3] == 0 {
                return;
            }
            let k = sel.as_ref().map_or(1.0, |m| m.at(lx + off.0, ly + off.1));
            if k <= 0.0 {
                return;
            }
            *px = floptle_image::blend::over(*px, s, floptle_image::Blend::Mix, k);
        });
        self.invalidate_all();
    }

    pub(crate) fn commit_text(&mut self) {
        let Some(t) = self.text.take() else { return };
        if t.bitmap.is_none() {
            // Nothing was typed — restore and say nothing.
            self.doc = Some(t.base);
            self.invalidate_all();
            return;
        }
        self.undo.push(t.base);
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.mark_dirty();
        self.toast("text applied");
    }

    pub(crate) fn cancel_text(&mut self) -> bool {
        let Some(t) = self.text.take() else { return false };
        self.doc = Some(t.base);
        self.invalidate_all();
        true
    }

    /// The text block's on-canvas rect, for the overlay.
    pub(crate) fn text_rect(&self) -> Option<Rect> {
        let t = self.text.as_ref()?;
        let (_, w, h) = t.bitmap.as_ref().map(|(b, w, h)| (b, *w, *h)).unwrap_or((&Vec::new(), 1, 1));
        Some(Rect::new(t.at.0 as i32, t.at.1 as i32, w.max(1), h.max(1)))
    }

    // --- painting the canvas ------------------------------------------------

    /// Recomposite whatever is pending and push it to the egui texture.
    fn sync_texture(&mut self, ctx: &egui::Context) {
        let Some(doc) = &self.doc else { return };
        let (w, h) = (doc.w, doc.h);
        // Zoomed in on a vector document the screen-sized view is drawn
        // instead (sync_view_texture); this one catches up when it is next
        // shown, from whatever piled up meanwhile.
        if self.tex.is_some() && self.view_tex_wanted(ctx) {
            return;
        }
        let nearest = doc.mode == Mode::Pixel || self.zoom >= 1.0;
        let opts = if nearest { egui::TextureOptions::NEAREST } else { egui::TextureOptions::LINEAR };
        // A resize or a sampler change rebuilds the whole texture.
        if self.tex.is_none() || self.tex_size != (w, h) || self.tex_nearest != nearest {
            let flat = composite::flatten(doc, self.frame);
            let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &flat);
            self.tex = Some(ctx.load_texture("flimg-canvas", img, opts));
            self.tex_size = (w, h);
            self.tex_nearest = nearest;
            self.pending = None;
            return;
        }
        // The onion skin is the previous frame; rebuild it only when the frame
        // or the document changed (invalidate_all drops it).
        if self.onion
            && doc.frames > 1
            && self.onion_tex.is_none()
            && let Some(ghost) = onion_ghosts(doc, self.frame, self.onion_before, self.onion_after)
        {
            let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &ghost);
            self.onion_tex = Some(ctx.load_texture("flimg-onion", img, opts));
        }
        if !self.onion && self.onion_tex.is_some() {
            self.onion_tex = None;
        }
        if self.vec_dirty {
            self.vec_dirty = false;
            let d = self.vcache.refresh(doc, w, h).intersect(doc.bounds());
            if !d.is_empty() {
                self.pending = Some(self.pending.map_or(d, |p| p.union(d)));
            }
        }
        let Some(mut r) = self.pending.take() else { return };
        // Floyd–Steinberg (and anything else canvas-wide) can't be redrawn a
        // rect at a time — widen rather than tear.
        if composite::needs_full_canvas(doc) {
            r = doc.bounds();
        }
        let r = r.intersect(doc.bounds());
        if r.is_empty() {
            return;
        }
        let buf = composite::composite_rect(doc, self.frame, r, &mut self.vcache);
        let img = egui::ColorImage::from_rgba_unmultiplied([r.w as usize, r.h as usize], &buf);
        if let Some(t) = self.tex.as_mut() {
            t.set_partial([r.x.max(0) as usize, r.y.max(0) as usize], img, opts);
        }
    }

    /// Whether the canvas shows a vector document at the screen's own
    /// resolution ([`Self::view_tex`]) rather than its own pixels.
    fn view_tex_wanted(&self, ctx: &egui::Context) -> bool {
        self.doc.as_ref().is_some_and(|d| d.mode == Mode::Vector)
            && !self.tiled_view
            && self.zoom * ctx.pixels_per_point() > 1.0
    }

    /// Keep [`Self::view_tex`] in step with the document and the view.
    fn sync_view_texture(&mut self, ctx: &egui::Context, view: ERect) {
        if !self.view_tex_wanted(ctx) {
            self.view_tex = None;
            return;
        }
        let Some(doc) = &self.doc else { return };
        let ppp = ctx.pixels_per_point();
        let scale = self.zoom * ppp;
        // The part of the document in view, in whole document pixels.
        let (x0, y0) = self.to_canvas(view, view.min);
        let (x1, y1) = self.to_canvas(view, view.max);
        let (sx0, sy0) = (x0.floor() as i32, y0.floor() as i32);
        let seen = Rect::new(sx0, sy0, (x1.ceil() as i32 - sx0).max(1) as u32, (y1.ceil() as i32 - sy0).max(1) as u32)
            .intersect(doc.bounds());
        if seen.is_empty() {
            return;
        }
        let fresh = |t: &ViewTex| {
            t.zoom == self.zoom && t.ppp == ppp && t.frame == self.frame && t.region.contains_rect(seen)
        };
        let still_fits = self.view_tex.as_ref().is_some_and(fresh);
        if !self.view_stale && still_fits {
            return;
        }
        // An edit keeps the region already drawn, so only what the edit
        // touched is drawn again. A pan or zoom past it picks a new one:
        // half a view of margin each side, within the document, and no
        // texture past 4096 a side (the region shrinks to the seen part first).
        let region = match &self.view_tex {
            Some(t) if still_fits => t.region,
            _ => {
                let (mx, my) = (seen.w as i32 / 2, seen.h as i32 / 2);
                let mut region = Rect::new(seen.x - mx, seen.y - my, seen.w + 2 * mx as u32, seen.h + 2 * my as u32)
                    .intersect(doc.bounds());
                if region.w as f32 * scale > 4096.0 || region.h as f32 * scale > 4096.0 {
                    region = seen;
                }
                region
            }
        };
        let s = scale.min(4096.0 / region.w.max(1) as f32).min(4096.0 / region.h.max(1) as f32);
        let (w, h) = (((region.w as f32 * s).ceil() as u32).max(1), ((region.h as f32 * s).ceil() as u32).max(1));
        let (px, dirty) = self.view_render.render(doc, self.frame, region, w, h);
        match &mut self.view_tex {
            Some(t) if t.size == (w, h) => {
                if !dirty.is_empty() {
                    let mut sub = Vec::with_capacity(dirty.w as usize * dirty.h as usize * 4);
                    for y in dirty.y as usize..dirty.bottom() as usize {
                        let o = (y * w as usize + dirty.x as usize) * 4;
                        sub.extend_from_slice(&px[o..o + dirty.w as usize * 4]);
                    }
                    let img = egui::ColorImage::from_rgba_unmultiplied([dirty.w as usize, dirty.h as usize], &sub);
                    t.tex.set_partial([dirty.x as usize, dirty.y as usize], img, egui::TextureOptions::LINEAR);
                }
            }
            _ => {
                let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], px);
                self.view_tex = Some(ViewTex {
                    tex: ctx.load_texture("flimg-view", img, egui::TextureOptions::LINEAR),
                    size: (w, h),
                    region,
                    zoom: self.zoom,
                    ppp,
                    frame: self.frame,
                });
            }
        }
        if let Some(t) = self.view_tex.as_mut() {
            (t.size, t.region, t.zoom, t.ppp, t.frame) = ((w, h), region, self.zoom, ppp, self.frame);
        }
        self.view_stale = false;
    }

    fn paint(&mut self, ui: &mut egui::Ui, view: ERect) {
        let Some(doc) = &self.doc else { return };
        let (w, h) = (doc.w as f32, doc.h as f32);
        let p = ui.painter_at(view);
        let tl = self.to_screen(view, 0.0, 0.0);
        let br = self.to_screen(view, w, h);
        let img_rect = ERect::from_min_max(tl, br);

        // Transparency checker, only under the canvas itself.
        if self.look.checker {
            draw_checker(&p, img_rect.intersect(view), &self.look);
        }
        let Some(tex) = &self.tex else { return };
        let tint = Color32::WHITE;
        let uv = ERect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        // Onion skin: the previous frame, ghosted, underneath. Composited once
        // per frame change (sync_texture), not once per paint.
        if let Some(o) = &self.onion_tex {
            p.image(o.id(), img_rect, uv, Color32::WHITE);
        }
        if self.tiled_view {
            // Neighbours are live mirrors of the same texture: this is how you
            // see the repeat while you work.
            for ty in -1..=1i32 {
                for tx in -1..=1i32 {
                    let o = Vec2::new(tx as f32 * w * self.zoom, ty as f32 * h * self.zoom);
                    let r = img_rect.translate(o);
                    if !r.intersects(view) {
                        continue;
                    }
                    let t = if tx == 0 && ty == 0 { tint } else { Color32::from_white_alpha(190) };
                    p.image(tex.id(), r, uv, t);
                }
            }
            p.rect_stroke(
                img_rect,
                0.0,
                EStroke::new(1.0, Color32::from_rgb(120, 190, 255).gamma_multiply(0.8)),
                egui::StrokeKind::Outside,
            );
        } else if let Some(v) = &self.view_tex {
            // A vector document at its screen resolution.
            let r = v.region;
            let at = ERect::from_min_max(
                self.to_screen(view, r.x as f32, r.y as f32),
                self.to_screen(view, r.right() as f32, r.bottom() as f32),
            );
            p.image(v.tex.id(), at, uv, tint);
        } else {
            p.image(tex.id(), img_rect, uv, tint);
        }

        // Canvas border.
        p.rect_stroke(
            img_rect,
            0.0,
            EStroke::new(1.0, ui.visuals().widgets.noninteractive.fg_stroke.color.gamma_multiply(0.5)),
            egui::StrokeKind::Outside,
        );

        // Pixel grid, once a texel is comfortably bigger than a screen pixel.
        if self.look.pixel_grid && self.zoom >= self.look.pixel_grid_zoom.max(1.0) {
            let l = &self.look;
            let c = rgba(l.pixel_grid_color, l.pixel_grid_alpha);
            // Two-tone: a light line with dark dashes over it, so one of the two
            // shows against a background of any colour. This is the part that
            // does not need configuring to be legible; the colours above are the
            // escape hatch for when it still is not.
            let dark = Color32::from_black_alpha(l.pixel_grid_alpha);
            let dash = |p: &egui::Painter, a: Pos2, b: Pos2| {
                p.line_segment([a, b], EStroke::new(1.0, c));
                if l.pixel_grid_two_tone {
                    p.add(egui::Shape::dashed_line(&[a, b], EStroke::new(1.0, dark), 3.0, 3.0));
                }
            };
            let mut x = 0.0;
            while x <= w {
                let sx = self.to_screen(view, x, 0.0).x;
                dash(&p, Pos2::new(sx, img_rect.top()), Pos2::new(sx, img_rect.bottom()));
                x += 1.0;
            }
            let mut y = 0.0;
            while y <= h {
                let sy = self.to_screen(view, 0.0, y).y;
                dash(&p, Pos2::new(img_rect.left(), sy), Pos2::new(img_rect.right(), sy));
                y += 1.0;
            }
        }

        // The sheet's cell grid — heavier than the pixel grid, a different
        // colour, and drawn after it so it wins where they coincide. This is the
        // grid a tileset is actually cut on, and drawing it is the difference
        // between laying out a sheet and counting texels by hand.
        if self.look.cell_grid
            && let Some((cw, ch)) = doc.cell_size()
        {
            let l = &self.look;
            let c = rgba(l.cell_grid_color, l.cell_grid_alpha);
            // A cell smaller than a few screen pixels is a solid block of lines,
            // which hides the art the grid exists to help you place.
            let step = (cw.min(ch) as f32) * self.zoom;
            if step >= 5.0 {
                let mut x = 0.0;
                while x <= w {
                    let sx = self.to_screen(view, x, 0.0).x;
                    p.line_segment(
                        [Pos2::new(sx, img_rect.top()), Pos2::new(sx, img_rect.bottom())],
                        EStroke::new(1.0, c),
                    );
                    x += cw as f32;
                }
                let mut y = 0.0;
                while y <= h {
                    let sy = self.to_screen(view, 0.0, y).y;
                    p.line_segment(
                        [Pos2::new(img_rect.left(), sy), Pos2::new(img_rect.right(), sy)],
                        EStroke::new(1.0, c),
                    );
                    y += ch as f32;
                }
            }
        }

        self.paint_overlays(ui, view, img_rect);
    }

    fn paint_overlays(&mut self, ui: &mut egui::Ui, view: ERect, img_rect: ERect) {
        let p = ui.painter_at(view);
        // --- selection marching ants ---
        if !self.ants_valid {
            self.rebuild_ants();
        }
        if !self.ants.is_empty() {
            let c = Color32::from_rgb(255, 255, 255);
            let d = Color32::from_rgb(20, 20, 20);
            for seg in &self.ants {
                let a = self.to_screen(view, seg[0].0, seg[0].1);
                let b = self.to_screen(view, seg[1].0, seg[1].1);
                p.line_segment([a, b], EStroke::new(2.0, d));
                p.line_segment([a, b], EStroke::new(1.0, c));
            }
        }

        // --- in-flight gesture previews ---
        match (&self.drag, self.cursor) {
            (Some(Drag::Box { from }), Some(cur)) => {
                let shift = ui.input(|i| i.modifiers.shift);
                let to = constrain(*from, cur, shift, self.tool == ImgTool::Line);
                let a = self.to_screen(view, from.0, from.1);
                let b = self.to_screen(view, to.0, to.1);
                let col = ui.visuals().selection.stroke.color;
                match self.tool {
                    ImgTool::Line => {
                        p.line_segment([a, b], EStroke::new(1.5, col));
                    }
                    ImgTool::Ellipse | ImgTool::SelectEllipse => {
                        let r = ERect::from_two_pos(a, b);
                        p.circle_stroke(r.center(), r.width().min(r.height()) * 0.5, EStroke::new(1.0, col));
                        p.rect_stroke(r, 0.0, EStroke::new(1.0, col.gamma_multiply(0.4)), egui::StrokeKind::Inside);
                    }
                    _ => {
                        p.rect_stroke(
                            ERect::from_two_pos(a, b),
                            0.0,
                            EStroke::new(1.0, col),
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            }
            (Some(Drag::Gradient { from }), Some(cur)) => {
                let shift = ui.input(|i| i.modifiers.shift);
                let to = constrain(*from, cur, shift, true);
                let a = self.to_screen(view, from.0, from.1);
                let b = self.to_screen(view, to.0, to.1);
                p.line_segment([a, b], EStroke::new(1.5, Color32::WHITE));
                p.circle_filled(a, 3.0, Color32::from_rgba_unmultiplied(self.color[0], self.color[1], self.color[2], 255));
                p.circle_filled(b, 3.0, Color32::from_rgba_unmultiplied(self.color2[0], self.color2[1], self.color2[2], 255));
            }
            (Some(Drag::Lasso), _) => {
                let col = ui.visuals().selection.stroke.color;
                for w in self.lasso.windows(2) {
                    let a = self.to_screen(view, w[0].0, w[0].1);
                    let b = self.to_screen(view, w[1].0, w[1].1);
                    p.line_segment([a, b], EStroke::new(1.0, col));
                }
            }
            _ => {}
        }

        // --- vector nodes (reshape) ---
        if matches!(self.tool, ImgTool::Reshape | ImgTool::Pen)
            && let Some(paths) = self.active_paths()
        {
            let shown = self.reshape_paths();
            for (pi, path) in paths.iter().enumerate() {
                // The outline, so a path with no fill is still grabbable.
                let col = Color32::from_rgb(120, 190, 255).gamma_multiply(0.7);
                outline_path(&p, path, |x, y| self.to_screen(view, x, y), EStroke::new(1.0, col));
                let handles = shown.contains(&pi);
                for n in &path.nodes {
                    let s = self.to_screen(view, n.p[0], n.p[1]);
                    // A picked shape shows every curve handle it has, so a
                    // curve can be bent without hunting for the node first.
                    if handles && n.kind == NodeKind::Curve {
                        for h in [n.h_in, n.h_out] {
                            if h == [0.0, 0.0] {
                                continue;
                            }
                            let hs = self.to_screen(view, n.p[0] + h[0], n.p[1] + h[1]);
                            p.line_segment([s, hs], EStroke::new(1.0, Color32::from_white_alpha(140)));
                            p.circle(hs, 3.0, Color32::WHITE, EStroke::new(1.0, Color32::BLACK));
                        }
                    }
                }
                for (ni, n) in path.nodes.iter().enumerate() {
                    let s = self.to_screen(view, n.p[0], n.p[1]);
                    let picked = self.sel_nodes.contains(&(pi, ni)) || self.sel_node == Some((pi, ni));
                    let fill = if picked {
                        Color32::WHITE
                    } else if n.kind == NodeKind::Curve {
                        Color32::from_rgb(120, 210, 255)
                    } else {
                        Color32::from_rgb(255, 210, 120)
                    };
                    if n.kind == NodeKind::Curve {
                        p.circle(s, 4.0, fill, EStroke::new(1.0, Color32::BLACK));
                    } else {
                        p.rect_filled(ERect::from_center_size(s, Vec2::splat(7.0)), 1.0, fill);
                        p.rect_stroke(ERect::from_center_size(s, Vec2::splat(7.0)), 1.0, EStroke::new(1.0, Color32::BLACK), egui::StrokeKind::Outside);
                    }
                    if picked {
                        p.circle_stroke(s, 7.0, EStroke::new(1.5, Color32::from_rgb(80, 160, 255)));
                    }
                }
            }
        }
        // --- the select tool: what is picked, and its box ---
        if self.tool == ImgTool::Select {
            let sel = self.selected_shapes();
            let col = Color32::from_rgb(80, 160, 255);
            if let Some(paths) = self.active_paths() {
                for &i in &sel {
                    outline_path(&p, &paths[i], |x, y| self.to_screen(view, x, y), EStroke::new(1.0, col));
                }
            }
            if self.xform.is_none()
                && !sel.is_empty()
                && let Some(c) = self.select_corners()
            {
                draw_handle_box(&p, &c, rotate_handle_of(&c, self.zoom), |x, y| self.to_screen(view, x, y));
            }
        }
        if let (Some(Drag::Marquee { from }), Some(cur)) = (&self.drag, self.cursor) {
            let r = ERect::from_two_pos(self.to_screen(view, from.0, from.1), self.to_screen(view, cur.0, cur.1));
            let col = Color32::from_rgb(80, 160, 255);
            p.rect_filled(r, 0.0, col.gamma_multiply(0.12));
            p.rect_stroke(r, 0.0, EStroke::new(1.0, col), egui::StrokeKind::Inside);
        }
        // A vector brush stroke, as it goes.
        if matches!(self.drag, Some(Drag::VectorBrush)) && self.lasso.len() > 1 {
            let c = self.color;
            let pts: Vec<Pos2> = self.lasso.iter().map(|&(x, y)| self.to_screen(view, x, y)).collect();
            p.add(egui::Shape::line(pts, EStroke::new((self.brush.radius * 2.0 * self.zoom).max(1.0), Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]))));
        }
        // The pen's in-progress path.
        if let Some(pen) = &self.pen {
            let col = Color32::from_rgb(255, 210, 120);
            for w in pen.nodes.windows(2) {
                p.line_segment(
                    [
                        self.to_screen(view, w[0].p[0], w[0].p[1]),
                        self.to_screen(view, w[1].p[0], w[1].p[1]),
                    ],
                    EStroke::new(1.5, col),
                );
            }
            if let (Some(last), Some(cur)) = (pen.nodes.last(), self.cursor) {
                p.line_segment(
                    [
                        self.to_screen(view, last.p[0], last.p[1]),
                        self.to_screen(view, cur.0, cur.1),
                    ],
                    EStroke::new(1.0, col.gamma_multiply(0.5)),
                );
            }
            for n in &pen.nodes {
                p.circle_filled(self.to_screen(view, n.p[0], n.p[1]), 3.5, col);
            }
        }

        // --- free transform box ---
        if let Some(corners) = self.xform_corners() {
            draw_handle_box(&p, &corners, rotate_handle_of(&corners, self.zoom), |x, y| self.to_screen(view, x, y));
        }

        // --- text block ---
        if let Some(r) = self.text_rect() {
            let a = self.to_screen(view, r.x as f32, r.y as f32);
            let b = self.to_screen(view, r.right() as f32, r.bottom() as f32);
            let col = Color32::from_rgb(255, 210, 120);
            p.rect_stroke(
                ERect::from_two_pos(a, b),
                0.0,
                EStroke::new(1.0, col.gamma_multiply(0.8)),
                egui::StrokeKind::Outside,
            );
            // A caret at the anchor, so an empty block is still visible.
            p.line_segment([a, Pos2::new(a.x, b.y.max(a.y + 8.0))], EStroke::new(1.5, col));
        }

        // --- symmetry axes ---
        if self.mirror_x || self.mirror_y {
            let c = Color32::from_rgb(255, 120, 200).gamma_multiply(0.6);
            if self.mirror_x {
                let x = img_rect.center().x;
                p.line_segment([Pos2::new(x, img_rect.top()), Pos2::new(x, img_rect.bottom())], EStroke::new(1.0, c));
            }
            if self.mirror_y {
                let y = img_rect.center().y;
                p.line_segment([Pos2::new(img_rect.left(), y), Pos2::new(img_rect.right(), y)], EStroke::new(1.0, c));
            }
        }

        // --- brush telegraph ---
        // Drawn during a stroke as well — a brush you can't see the size of
        // halfway through a stroke is a brush you're guessing with.
        //
        // And drawn from the brush's own footprint, so what you see outlined is
        // the set of texels that will change: a circle re-derived from
        // `radius` is wrong for every brush that is not a smooth disc — most
        // visibly the one-pixel pencil, which would show a small circle
        // floating between texels.
        if let Some((cx, cy)) = self.cursor
            && self.tool.is_paint()
        {
            self.draw_brush_telegraph(&p, view, cx, cy);
        }
        // Clone source marker.
        if let Some((sx, sy)) = self.clone_src
            && self.brush.mode == BrushMode::Clone
        {
            let s = self.to_screen(view, sx, sy);
            p.circle_stroke(s, 5.0, EStroke::new(1.0, Color32::from_rgb(255, 200, 100)));
        }
    }

    /// The cursor telegraph: the outline of the texels this dab would touch.
    ///
    /// Two contours rather than one, because a brush has two interesting edges
    /// and conflating them is what made the old circle a lie:
    ///
    /// * the **half-coverage** contour — where the brush actually is. For a
    ///   pixel brush this is the exact set of texels that change, drawn on the
    ///   texel grid, so preview and result are the same shape in the same place.
    /// * the **outer reach**, drawn faintly and only when the brush is soft. A
    ///   soft brush must not claim a hard edge it does not have, and a hard one
    ///   must not be given a halo it does not have either.
    ///
    /// Both are drawn light-over-dark so they survive art of any colour without
    /// being configured for it.
    fn draw_brush_telegraph(&self, p: &egui::Painter, view: ERect, cx: f32, cy: f32) {
        let light = Color32::from_white_alpha(190);
        let dark = Color32::from_black_alpha(130);
        let soft = !self.brush.pixel_perfect && self.brush.hardness < 0.99;

        // Below a couple of screen pixels per texel the per-texel outline is
        // noise, and a very large brush is a circle whatever its texels say.
        let per_texel = self.zoom;
        if per_texel < 2.0 || !self.brush.footprint_is_cheap() {
            let s = self.to_screen(view, cx, cy);
            let r = (self.brush.radius * self.zoom).max(2.0);
            p.circle_stroke(s, r + 1.0, EStroke::new(1.0, dark));
            p.circle_stroke(s, r, EStroke::new(1.0, light));
            return;
        }

        let (rect, cov) = self.brush.footprint(cx, cy);
        let at = |col: i32, row: i32| -> f32 {
            if col < 0 || row < 0 || col >= rect.w as i32 || row >= rect.h as i32 {
                return 0.0;
            }
            cov[row as usize * rect.w as usize + col as usize]
        };
        // The boundary of a threshold set: every edge a covered texel does not
        // share with another covered texel. Exact, and no marching-squares
        // ambiguity to get wrong at a diagonal.
        let edges = |t: f32, out: &mut Vec<[Pos2; 2]>| {
            for row in 0..rect.h as i32 {
                for col in 0..rect.w as i32 {
                    if at(col, row) < t {
                        continue;
                    }
                    let (x0, y0) = ((rect.x + col) as f32, (rect.y + row) as f32);
                    let tl = self.to_screen(view, x0, y0);
                    let br = self.to_screen(view, x0 + 1.0, y0 + 1.0);
                    if at(col, row - 1) < t {
                        out.push([tl, Pos2::new(br.x, tl.y)]);
                    }
                    if at(col, row + 1) < t {
                        out.push([Pos2::new(tl.x, br.y), br]);
                    }
                    if at(col - 1, row) < t {
                        out.push([tl, Pos2::new(tl.x, br.y)]);
                    }
                    if at(col + 1, row) < t {
                        out.push([Pos2::new(br.x, tl.y), br]);
                    }
                }
            }
        };

        // The outer reach first, so the real edge draws over it.
        if soft {
            let mut reach = Vec::new();
            edges(0.06, &mut reach);
            for [a, b] in reach {
                p.line_segment([a, b], EStroke::new(1.0, Color32::from_white_alpha(60)));
            }
        }
        let mut body = Vec::new();
        edges(0.5, &mut body);
        for [a, b] in &body {
            p.line_segment([*a + Vec2::splat(1.0), *b + Vec2::splat(1.0)], EStroke::new(1.0, dark));
        }
        for [a, b] in &body {
            p.line_segment([*a, *b], EStroke::new(1.0, light));
        }
    }

    /// Rebuild the selection outline (canvas-space segments). Only runs when the
    /// selection actually changed — a per-frame scan of a 2048² mask is not free.
    fn rebuild_ants(&mut self) {
        self.ants.clear();
        self.ants_valid = true;
        let Some(doc) = &self.doc else { return };
        let Some(sel) = &doc.selection else { return };
        let b = sel.selected_bounds();
        if b.is_empty() {
            return;
        }
        // An edge exists wherever a selected pixel touches an unselected one.
        for y in b.y..b.bottom() {
            for x in b.x..b.right() {
                let here = sel.get(x, y) > 127;
                if !here {
                    continue;
                }
                if sel.get(x - 1, y) <= 127 {
                    self.ants.push([(x as f32, y as f32), (x as f32, y as f32 + 1.0)]);
                }
                if sel.get(x + 1, y) <= 127 {
                    self.ants.push([(x as f32 + 1.0, y as f32), (x as f32 + 1.0, y as f32 + 1.0)]);
                }
                if sel.get(x, y - 1) <= 127 {
                    self.ants.push([(x as f32, y as f32), (x as f32 + 1.0, y as f32)]);
                }
                if sel.get(x, y + 1) <= 127 {
                    self.ants.push([(x as f32, y as f32 + 1.0), (x as f32 + 1.0, y as f32 + 1.0)]);
                }
                // A pathological selection (a checkerboard) could produce
                // millions of segments; cap it and fall back to the bounds.
                if self.ants.len() > 20_000 {
                    self.ants.clear();
                    let (x0, y0) = (b.x as f32, b.y as f32);
                    let (x1, y1) = (b.right() as f32, b.bottom() as f32);
                    self.ants = vec![
                        [(x0, y0), (x1, y0)],
                        [(x1, y0), (x1, y1)],
                        [(x1, y1), (x0, y1)],
                        [(x0, y1), (x0, y0)],
                    ];
                    return;
                }
            }
        }
    }

    /// Advance frame playback. Called once per frame while the tab is visible.
    pub(crate) fn tick(&mut self, dt: f32) {
        if let Some((_, t)) = &mut self.status {
            *t -= dt;
            if *t <= 0.0 {
                self.status = None;
            }
        }
        let Some(doc) = &self.doc else { return };
        if !self.playing || doc.frames <= 1 {
            return;
        }
        // Each frame shows for its hold, in slots of 1/fps.
        self.play_clock += dt * doc.fps.max(0.1);
        while self.play_clock >= doc.hold(self.frame) {
            self.play_clock -= doc.hold(self.frame);
            self.frame = (self.frame + 1) % doc.frames;
            self.pending = Some(doc.bounds());
            self.flat_cache = None;
            self.onion_tex = None;
        }
    }

    /// Switch the visible frame (and repaint the canvas).
    pub(crate) fn set_frame(&mut self, f: usize) {
        // A floating transform belongs to the frame it was lifted from.
        self.commit_live();
        let Some(doc) = &self.doc else { return };
        self.frame = f.min(doc.frames.saturating_sub(1));
        self.invalidate_all();
    }

    /// Refresh the layer thumbnails, at most a few times a second and never
    /// mid-gesture. `None` for a layer means "not built yet" — the list draws a
    /// placeholder rather than blocking on it.
    pub(crate) fn sync_thumbs(&mut self, ctx: &egui::Context) {
        let Some(doc) = self.doc.as_ref() else { return };
        let n = doc.layers.len();
        if self.thumbs.len() != n {
            self.thumbs = vec![None; n];
            self.thumbs_dirty = true;
        }
        if !self.thumbs_dirty || self.busy() || self.drag.is_some() {
            return;
        }
        let now = floptle_core::time::Instant::now();
        if self.thumbs_at.is_some_and(|t| now.duration_since(t) < THUMB_EVERY) {
            return;
        }
        self.thumbs_at = Some(now);
        self.thumbs_dirty = false;
        const EDGE: u32 = 28;
        for i in 0..n {
            let px = composite::layer_only(doc, i, self.frame);
            let small = floptle_image::transform::resample(&px, doc.w, doc.h, EDGE, EDGE, false);
            let img = egui::ColorImage::from_rgba_unmultiplied([EDGE as usize, EDGE as usize], &small);
            self.thumbs[i] =
                Some(ctx.load_texture(format!("flimg-thumb-{i}"), img, egui::TextureOptions::LINEAR));
        }
    }

    pub(crate) fn thumb(&self, i: usize) -> Option<&egui::TextureHandle> {
        self.thumbs.get(i).and_then(|t| t.as_ref())
    }

    /// The live selection's bounding box in canvas pixels, for the status bar.
    /// `None` when nothing is selected.
    pub(crate) fn selection_bounds(&self) -> Option<Rect> {
        let b = self.doc.as_ref()?.selection.as_ref()?.selected_bounds();
        (!b.is_empty()).then_some(b)
    }

    /// Whether an onion skin is currently drawn (for the tests + the status bar).
    pub(crate) fn onion_active(&self) -> bool {
        self.onion && self.doc.as_ref().is_some_and(|d| d.frames > 1)
    }
}

/// The tab's letter keybinds — the universal paint-program bindings, live only
/// while the 🖼 tab holds focus (the viewport's `Tool` digits are full, and this
/// tab never touches them; see `gizmo.rs`). Returns true when the key was ours.
pub(crate) fn image_key(
    st: &mut ImageEditState,
    code: winit::keyboard::KeyCode,
    shift: bool,
) -> bool {
    use winit::keyboard::KeyCode as K;
    // While a text block is live the keyboard belongs to the text field in the
    // panel — B must type a "b", not swap to the brush.
    if st.text.is_some() && !matches!(code, K::Escape | K::Enter | K::NumpadEnter) {
        return false;
    }
    let tool = match code {
        // B toggles between the hard pencil and the soft brush, the way every
        // editor overloads it.
        K::KeyB => Some(if st.tool == ImgTool::Pencil { ImgTool::Brush } else { ImgTool::Pencil }),
        K::KeyE => Some(ImgTool::Eraser),
        K::KeyG => Some(if shift { ImgTool::Gradient } else { ImgTool::Bucket }),
        K::KeyL => Some(ImgTool::Line),
        K::KeyU => Some(if shift { ImgTool::Ellipse } else { ImgTool::Rectangle }),
        K::KeyM => Some(if shift { ImgTool::SelectEllipse } else { ImgTool::SelectRect }),
        K::KeyQ => Some(ImgTool::Lasso),
        K::KeyW => Some(ImgTool::Wand),
        K::KeyV => Some(if shift { ImgTool::Move } else { ImgTool::Select }),
        K::KeyI => Some(ImgTool::Eyedropper),
        K::KeyA => Some(ImgTool::Reshape),
        K::KeyP => Some(ImgTool::Pen),
        K::KeyT => Some(ImgTool::Text),
        _ => None,
    };
    if let Some(t) = tool {
        st.tool = t;
        match t {
            ImgTool::Pencil => {
                st.brush.pixel_perfect = true;
                st.brush.mode = BrushMode::Paint;
            }
            ImgTool::Brush => {
                st.brush.pixel_perfect = false;
                st.brush.mode = BrushMode::Paint;
                if st.brush.radius <= 1.0 {
                    st.brush.radius = 8.0;
                }
            }
            ImgTool::Eraser => st.brush.mode = BrushMode::Erase,
            _ => {}
        }
        return true;
    }
    match code {
        K::KeyX => {
            std::mem::swap(&mut st.color, &mut st.color2);
            true
        }
        K::BracketLeft => {
            st.step_brush_size(false);
            true
        }
        K::BracketRight => {
            st.step_brush_size(true);
            true
        }
        // Delete takes what is picked: nodes with the reshape tool, shapes
        // with the select tool, else the pixels of the selection.
        K::Delete | K::Backspace => {
            if !(st.tool == ImgTool::Reshape && st.delete_nodes()) && !st.delete_shapes() {
                st.delete_selection();
            }
            true
        }
        // Nudge: the floating transform if one is up, else the active layer.
        // Shift moves ten at a time, the universal coarse step.
        K::ArrowLeft | K::ArrowRight | K::ArrowUp | K::ArrowDown => {
            let n = if shift { 10 } else { 1 };
            let (dx, dy) = match code {
                K::ArrowLeft => (-n, 0),
                K::ArrowRight => (n, 0),
                K::ArrowUp => (0, -n),
                _ => (0, n),
            };
            st.nudge(dx, dy);
            true
        }
        K::Equal | K::NumpadAdd => {
            st.zoom_step(1.25);
            true
        }
        K::Minus | K::NumpadSubtract => {
            st.zoom_step(0.8);
            true
        }
        K::Enter | K::NumpadEnter => {
            // Enter finishes whatever is in flight.
            if let Some(p) = st.pen.take() {
                st.commit_pen(p);
            } else if st.xform.is_some() {
                st.commit_transform();
            } else if st.text.is_some() {
                st.commit_text();
            }
            true
        }
        _ => false,
    }
}

/// The Image tab's Ctrl chords that act on shapes. True when the chord was
/// taken; false hands it on to the tab's pixel meaning (copy pixels, clear
/// the selection, …). Shift is held for the second meaning of a chord.
pub(crate) fn image_ctrl_key(st: &mut ImageEditState, code: winit::keyboard::KeyCode, shift: bool) -> bool {
    use winit::keyboard::KeyCode as K;
    if st.text.is_some() {
        return false;
    }
    let picked = !st.selected_shapes().is_empty();
    match code {
        K::KeyC if picked => st.copy_shapes(false),
        K::KeyX if picked => st.copy_shapes(true),
        // The newer of the two clipboards: shapes, if shapes were copied last.
        K::KeyV if st.clip_shapes && st.shape_clip.is_some() => st.paste_shapes(),
        K::KeyD if picked => st.duplicate_shapes(),
        K::KeyG if picked => st.group_shapes(shift),
        // Ctrl+] / Ctrl+[ restack one place; with Shift, to the front or back.
        K::BracketRight if picked => st.arrange_shapes(if shift { Arrange::Front } else { Arrange::Forward }),
        K::BracketLeft if picked => st.arrange_shapes(if shift { Arrange::Back } else { Arrange::Backward }),
        // Select all, with the select tool on a layer of shapes.
        K::KeyA if st.tool == ImgTool::Select && st.active_paths().is_some() => {
            let n = st.active_paths().map_or(0, |p| p.len());
            let layer = st.doc.as_ref().map_or(0, |d| d.active);
            st.set_shape_selection(layer, (0..n).collect());
            true
        }
        _ => false,
    }
}

/// Nearest sample from a tightly-packed RGBA buffer (pixel mode's resampler).
fn sample_nearest(buf: &[u8], w: u32, h: u32, x: f32, y: f32) -> [u8; 4] {
    let (xi, yi) = (x.floor() as i32, y.floor() as i32);
    if xi < 0 || yi < 0 || xi >= w as i32 || yi >= h as i32 {
        return [0, 0, 0, 0];
    }
    let o = (yi as usize * w as usize + xi as usize) * 4;
    [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
}

/// Bilinear sample, premultiplied so transparent neighbours can't drag their
/// stale colour into the result.
fn sample_bilinear(buf: &[u8], w: u32, h: u32, x: f32, y: f32) -> [u8; 4] {
    let at = |xi: i32, yi: i32| -> [f32; 4] {
        if xi < 0 || yi < 0 || xi >= w as i32 || yi >= h as i32 {
            return [0.0; 4];
        }
        let o = (yi as usize * w as usize + xi as usize) * 4;
        let a = buf[o + 3] as f32 / 255.0;
        [buf[o] as f32 * a, buf[o + 1] as f32 * a, buf[o + 2] as f32 * a, buf[o + 3] as f32]
    };
    let (fx, fy) = (x - 0.5, y - 0.5);
    let (x0, y0) = (fx.floor() as i32, fy.floor() as i32);
    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
    let mut acc = [0f32; 4];
    for (dx, dy, wgt) in [
        (0, 0, (1.0 - tx) * (1.0 - ty)),
        (1, 0, tx * (1.0 - ty)),
        (0, 1, (1.0 - tx) * ty),
        (1, 1, tx * ty),
    ] {
        let s = at(x0 + dx, y0 + dy);
        for i in 0..4 {
            acc[i] += s[i] * wgt;
        }
    }
    let a = acc[3];
    let inv = if a > 0.5 { 255.0 / a } else { 0.0 };
    [
        floptle_image::u8c(acc[0] * inv),
        floptle_image::u8c(acc[1] * inv),
        floptle_image::u8c(acc[2] * inv),
        floptle_image::u8c(a),
    ]
}

/// Is the point inside the (possibly rotated, possibly mirrored) quad?
/// A shape's outline, drawn over the canvas.
fn outline_path(p: &egui::Painter, path: &VPath, to_screen: impl Fn(f32, f32) -> Pos2, stroke: EStroke) {
    for ring in path.rings().iter().enumerate().map(|(i, r)| (i > 0 || path.closed, r)) {
        let (closed, pts) = ring;
        let mut screen: Vec<Pos2> = pts.iter().map(|&(x, y)| to_screen(x, y)).collect();
        if closed && let Some(f) = screen.first().copied() {
            screen.push(f);
        }
        if screen.len() > 1 {
            p.add(egui::Shape::line(screen, stroke));
        }
    }
}

/// A transform box: the outline, a square handle on each corner, and the
/// round rotate handle on its stalk.
fn draw_handle_box(p: &egui::Painter, corners: &[(f32, f32); 4], rotate: (f32, f32), to_screen: impl Fn(f32, f32) -> Pos2) {
    let col = Color32::from_rgb(120, 190, 255);
    let pts: Vec<Pos2> = corners.iter().map(|c| to_screen(c.0, c.1)).collect();
    for i in 0..4 {
        p.line_segment([pts[i], pts[(i + 1) % 4]], EStroke::new(1.5, col));
    }
    for q in &pts {
        p.rect_filled(ERect::from_center_size(*q, Vec2::splat(8.0)), 1.0, col);
        p.rect_stroke(ERect::from_center_size(*q, Vec2::splat(8.0)), 1.0, EStroke::new(1.0, Color32::BLACK), egui::StrokeKind::Inside);
    }
    let rs = to_screen(rotate.0, rotate.1);
    let mid = Pos2::new((pts[0].x + pts[1].x) * 0.5, (pts[0].y + pts[1].y) * 0.5);
    p.line_segment([mid, rs], EStroke::new(1.0, col));
    p.circle(rs, 5.0, col, EStroke::new(1.0, Color32::BLACK));
}

/// Where a box's rotate handle sits: above the middle of its top edge, a
/// fixed distance on screen whatever the zoom.
fn rotate_handle_of(c: &[(f32, f32); 4], zoom: f32) -> (f32, f32) {
    let mid = ((c[0].0 + c[1].0) * 0.5, (c[0].1 + c[1].1) * 0.5);
    let bot = ((c[3].0 + c[2].0) * 0.5, (c[3].1 + c[2].1) * 0.5);
    let (dx, dy) = (mid.0 - bot.0, mid.1 - bot.1);
    let len = (dx * dx + dy * dy).sqrt().max(1e-3);
    let reach = (22.0 / zoom.max(0.05)).max(4.0);
    (mid.0 + dx / len * reach, mid.1 + dy / len * reach)
}

/// A float box as the whole-pixel rect round it, at least a pixel each way.
fn box_rect(b: Option<(f32, f32, f32, f32)>) -> Option<Rect> {
    let (x0, y0, x1, y1) = b?;
    let (rx, ry) = (x0.floor() as i32, y0.floor() as i32);
    Some(Rect::new(rx, ry, (x1.ceil() as i32 - rx).max(1) as u32, (y1.ceil() as i32 - ry).max(1) as u32))
}

fn point_in_quad(p: (f32, f32), q: &[(f32, f32); 4]) -> bool {
    // Two triangles, barycentric sign test — robust to any winding.
    let tri = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| {
        let d = |u: (f32, f32), v: (f32, f32), w: (f32, f32)| {
            (u.0 - w.0) * (v.1 - w.1) - (v.0 - w.0) * (u.1 - w.1)
        };
        let (d1, d2, d3) = (d(p, a, b), d(p, b, c), d(p, c, a));
        let neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
        let pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
        !(neg && pos)
    };
    tri(q[0], q[1], q[2]) || tri(q[0], q[2], q[3])
}

/// Rasterize `text` through the editor'S own font stack into an RGBA block.
///
/// The glyphs come out of egui's font atlas — the same atlas the rest of the
/// engine's UI draws from — so text stamped into an image matches the text
/// beside it, and the image kernel stays free of a font dependency.
pub(crate) fn rasterize_text(
    ctx: &egui::Context,
    text: &str,
    size: f32,
    color: [u8; 4],
) -> Option<(Vec<u8>, u32, u32)> {
    let font = egui::FontId::proportional(size.clamp(4.0, 512.0));
    let galley = ctx.fonts_mut(|f| {
        f.layout(text.to_owned(), font, egui::Color32::WHITE, f32::INFINITY)
    });
    let atlas = ctx.fonts(|f| f.image());
    let (aw, ah) = (atlas.size[0] as i32, atlas.size[1] as i32);
    let w = galley.size().x.ceil().max(1.0) as u32;
    let h = galley.size().y.ceil().max(1.0) as u32;
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return None;
    }
    let mut out = vec![0u8; w as usize * h as usize * 4];
    for row in &galley.rows {
        for g in &row.row.glyphs {
            let uv = &g.uv_rect;
            if uv.is_nothing() {
                continue;
            }
            let dst_x = row.pos.x + g.pos.x + uv.offset.x;
            let dst_y = row.pos.y + g.pos.y + uv.offset.y;
            let (gw, gh) = (uv.size.x.max(1.0), uv.size.y.max(1.0));
            let (tw, th) = ((uv.max[0] - uv.min[0]) as f32, (uv.max[1] - uv.min[1]) as f32);
            for py in 0..gh.ceil() as i32 {
                for px in 0..gw.ceil() as i32 {
                    let ox = (dst_x + px as f32).floor() as i32;
                    let oy = (dst_y + py as f32).floor() as i32;
                    if ox < 0 || oy < 0 || ox >= w as i32 || oy >= h as i32 {
                        continue;
                    }
                    // Sample the atlas across the glyph's texel box (the atlas
                    // may be at a different scale than points on HiDPI).
                    let sx = uv.min[0] as f32 + (px as f32 + 0.5) / gw * tw;
                    let sy = uv.min[1] as f32 + (py as f32 + 0.5) / gh * th;
                    let (sxi, syi) = (sx.floor() as i32, sy.floor() as i32);
                    if sxi < 0 || syi < 0 || sxi >= aw || syi >= ah {
                        continue;
                    }
                    let a = atlas.pixels[(syi * aw + sxi) as usize].a();
                    if a == 0 {
                        continue;
                    }
                    let o = (oy as usize * w as usize + ox as usize) * 4;
                    // Glyph boxes can overlap; keep the strongest coverage.
                    if a > out[o + 3] {
                        out[o] = color[0];
                        out[o + 1] = color[1];
                        out[o + 2] = color[2];
                        out[o + 3] = floptle_image::u8c(a as f32 * (color[3] as f32 / 255.0));
                    }
                }
            }
        }
    }
    Some((out, w, h))
}

/// Brush defaults that match the document's way of working.
pub(crate) fn default_brush_for(mode: Mode) -> Brush {
    match mode {
        Mode::Pixel => Brush { radius: 0.5, hardness: 1.0, pixel_perfect: true, ..Default::default() },
        _ => Brush {
            radius: 12.0,
            hardness: 0.5,
            flow: 0.85,
            spacing: 0.1,
            pixel_perfect: false,
            ..Default::default()
        },
    }
}

/// Shift-constrain: squares for boxes, 45° steps for lines.
fn constrain(from: (f32, f32), to: (f32, f32), shift: bool, is_line: bool) -> (f32, f32) {
    if !shift {
        return to;
    }
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    if is_line {
        let a = dy.atan2(dx);
        let step = std::f32::consts::FRAC_PI_4;
        let a = (a / step).round() * step;
        let len = (dx * dx + dy * dy).sqrt();
        (from.0 + a.cos() * len, from.1 + a.sin() * len)
    } else {
        let s = dx.abs().max(dy.abs());
        (from.0 + s * dx.signum(), from.1 + s * dy.signum())
    }
}

/// What this frame's wheel events ask of the canvas.
struct WheelInput {
    /// Brush-size steps from Ctrl+wheel, up positive: one per mouse notch,
    /// or one per 40 points of trackpad scroll.
    size_steps: f32,
}

/// Reads the wheel event by event, with the modifiers each one was sent
/// with. egui's own scroll total cannot tell a Ctrl+wheel from a plain one:
/// it turns the first into zoom and reports no scroll at all, and its
/// smoothing carries a plain scroll on past the moment Ctrl goes down.
fn wheel_of(events: &[egui::Event]) -> WheelInput {
    let mut size_steps = 0.0;
    for ev in events {
        if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = ev
            && modifiers.command
        {
            size_steps += match unit {
                egui::MouseWheelUnit::Point => delta.y / 40.0,
                egui::MouseWheelUnit::Line => delta.y,
                egui::MouseWheelUnit::Page => delta.y * 3.0,
            };
        }
    }
    WheelInput { size_steps }
}

/// The integer pixel rect two canvas points span, whichever way the drag
/// went: the points are pixel edges, so the far edge's pixel is not included
/// and a drag from 2 to 6 covers 2, 3, 4 and 5.
///
/// It used to clamp the far edge to the press, which only worked dragging
/// right and down. A box dragged upward or leftward collapsed to the row or
/// column it started on.
fn rect_between(a: (f32, f32), b: (f32, f32)) -> Rect {
    let (x0, x1) = (a.0.min(b.0).floor() as i32, a.0.max(b.0).ceil() as i32);
    let (y0, y1) = (a.1.min(b.1).floor() as i32, a.1.max(b.1).ceil() as i32);
    Rect::from_points(x0, y0, (x1 - 1).max(x0), (y1 - 1).max(y0))
}

/// Paint into the active layer's mask rather than its pixels.
fn paint_mask(doc: &mut Image, brush: &Brush, x: f32, y: f32, erase: bool) -> Rect {
    let (w, h) = (doc.w, doc.h);
    let active = doc.active;
    let Some(layer) = doc.layers.get_mut(active) else { return Rect::EMPTY };
    if layer.locked {
        return Rect::EMPTY;
    }
    let mask = layer.mask.get_or_insert_with(|| Mask::new(w, h, 255));
    let r = brush.dab_rect(x, y).intersect(Rect::size(w, h));
    let radius = brush.radius.max(0.5);
    for py in r.y..r.bottom() {
        for px in r.x..r.right() {
            let d = ((px as f32 + 0.5 - x).powi(2) + (py as f32 + 0.5 - y).powi(2)).sqrt();
            if d > radius {
                continue;
            }
            let cov = if brush.hardness >= 0.99 || brush.pixel_perfect {
                1.0
            } else {
                let inner = radius * brush.hardness;
                ((radius - d) / (radius - inner).max(1e-4)).clamp(0.0, 1.0)
            } * brush.flow;
            let cur = mask.get(px, py) as f32 / 255.0;
            let target = if erase { 0.0 } else { 1.0 };
            mask.set(px, py, floptle_image::u8c((cur + (target - cur) * cov) * 255.0));
        }
    }
    r
}

/// An opaque colour with an explicit alpha, the shape every overlay setting has.
fn rgba(c: [u8; 3], a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c[0], c[1], c[2], a)
}

fn draw_checker(p: &egui::Painter, rect: ERect, look: &crate::prefs::CanvasLook) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    // A checker sized in screen pixels, so it doesn't turn into a moiré at
    // high zoom or vanish at low zoom.
    let step = look.checker_px.clamp(2.0, 64.0);
    let a = Color32::from_rgb(look.checker_a[0], look.checker_a[1], look.checker_a[2]);
    let b = Color32::from_rgb(look.checker_b[0], look.checker_b[1], look.checker_b[2]);
    p.rect_filled(rect, 0.0, a);
    let mut y = rect.top();
    let mut row = 0;
    while y < rect.bottom() {
        let mut x = rect.left() + if row % 2 == 0 { 0.0 } else { step };
        while x < rect.right() {
            let cell = ERect::from_min_size(Pos2::new(x, y), Vec2::splat(step)).intersect(rect);
            if cell.width() > 0.0 && cell.height() > 0.0 {
                p.rect_filled(cell, 0.0, b);
            }
            x += step * 2.0;
        }
        y += step;
        row += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_doc() -> ImageEditState {
        let mut st = ImageEditState::default();
        st.adopt(Image::new(32, 32, Mode::Pixel), None, None);
        st
    }

    #[test]
    fn pixel_mode_zoom_snaps_to_integers() {
        let st = state_with_doc();
        assert_eq!(st.snap_zoom(7.4), 7.0);
        assert_eq!(st.snap_zoom(0.4), 1.0 / 3.0);
        assert_eq!(st.snap_zoom(1.2), 1.0);
    }

    #[test]
    fn painterly_zoom_is_continuous() {
        let mut st = ImageEditState::default();
        st.adopt(Image::new(64, 64, Mode::Painterly), None, None);
        assert!((st.snap_zoom(1.37) - 1.37).abs() < 1e-6);
    }

    #[test]
    fn screen_and_canvas_coordinates_round_trip() {
        let mut st = state_with_doc();
        st.zoom = 4.0;
        st.pan = Vec2::new(11.0, -7.0);
        let view = ERect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(400.0, 300.0));
        let s = st.to_screen(view, 6.0, 9.0);
        let (x, y) = st.to_canvas(view, s);
        assert!((x - 6.0).abs() < 1e-3 && (y - 9.0).abs() < 1e-3, "{x},{y}");
    }

    #[test]
    fn zooming_keeps_the_pixel_under_the_cursor() {
        let mut st = state_with_doc();
        st.zoom = 4.0;
        let view = ERect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0));
        let at = Pos2::new(210.0, 130.0);
        let before = st.to_canvas(view, at);
        st.zoom_at(view, at, 2.0);
        let after = st.to_canvas(view, at);
        assert!((before.0 - after.0).abs() < 0.6, "{before:?} vs {after:?}");
        assert!((before.1 - after.1).abs() < 0.6);
        assert_eq!(st.zoom, 8.0);
    }

    #[test]
    fn undo_restores_pixels_and_redo_puts_them_back() {
        let mut st = state_with_doc();
        st.push_undo();
        st.paint_at(4.5, 4.5, true);
        assert_ne!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().get(4, 4)[3], 0);
        st.undo();
        assert_eq!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().get(4, 4)[3], 0);
        st.redo();
        assert_ne!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().get(4, 4)[3], 0);
    }

    #[test]
    fn undo_is_capped_and_never_underflows() {
        let mut st = state_with_doc();
        for _ in 0..(UNDO_DEPTH + 20) {
            st.push_undo();
        }
        assert_eq!(st.undo.len(), UNDO_DEPTH);
        for _ in 0..(UNDO_DEPTH + 5) {
            st.undo();
        }
        assert!(!st.can_undo());
        assert!(st.doc.is_some(), "undoing past the start must not lose the document");
    }

    #[test]
    fn palette_lock_snaps_the_stroke_colour() {
        let mut st = state_with_doc();
        st.color = [200, 200, 200, 255];
        assert_eq!(st.stroke_color(), [200, 200, 200, 255]);
        let doc = st.doc.as_mut().unwrap();
        doc.palette = Some(Palette { name: "x".into(), colors: vec![[0, 0, 0, 255], [255, 255, 255, 255]] });
        doc.palette_lock = true;
        assert_eq!(st.stroke_color(), [255, 255, 255, 255]);
    }

    #[test]
    fn mirroring_paints_both_sides() {
        let mut st = state_with_doc();
        st.mirror_x = true;
        st.paint_at(4.5, 10.5, true);
        let g = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap();
        assert_ne!(g.get(4, 10)[3], 0, "the dab");
        assert_ne!(g.get(27, 10)[3], 0, "and its mirror");
    }

    #[test]
    fn a_locked_layer_refuses_the_brush() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().layers[0].locked = true;
        st.paint_at(4.5, 4.5, true);
        assert_eq!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().get(4, 4)[3], 0);
    }

    #[test]
    fn marquee_boolean_ops_apply() {
        let mut st = state_with_doc();
        st.sel_op = SelectOp::Replace;
        st.apply_marquee(floptle_image::select::rect_mask(32, 32, Rect::new(0, 0, 10, 32)));
        assert!(st.has_selection());
        st.sel_op = SelectOp::Add;
        st.apply_marquee(floptle_image::select::rect_mask(32, 32, Rect::new(20, 0, 12, 32)));
        let b = st.doc.as_ref().unwrap().selection.as_ref().unwrap().selected_bounds();
        assert_eq!(b, Rect::new(0, 0, 32, 32));
    }

    /// A selection covering everything is the same as none — and treating it as
    /// "a selection" would leave the canvas looking inexplicably dead outside it.
    #[test]
    fn a_full_or_empty_marquee_clears_the_selection() {
        let mut st = state_with_doc();
        st.apply_marquee(floptle_image::select::rect_mask(32, 32, Rect::new(0, 0, 32, 32)));
        assert!(!st.has_selection());
        st.apply_marquee(floptle_image::select::rect_mask(32, 32, Rect::EMPTY));
        assert!(!st.has_selection());
    }

    #[test]
    fn selection_clips_the_brush() {
        let mut st = state_with_doc();
        st.apply_marquee(floptle_image::select::rect_mask(32, 32, Rect::new(0, 0, 8, 32)));
        st.paint_at(4.5, 4.5, true);
        st.paint_at(20.5, 4.5, true);
        let g = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap();
        assert_ne!(g.get(4, 4)[3], 0, "inside");
        assert_eq!(g.get(20, 4)[3], 0, "outside");
    }

    #[test]
    fn shape_constraints_square_up() {
        let c = constrain((0.0, 0.0), (10.0, 3.0), true, false);
        assert_eq!(c, (10.0, 10.0));
        let l = constrain((0.0, 0.0), (10.0, 1.0), true, true);
        assert!(l.1.abs() < 1e-3, "a near-horizontal line snaps flat: {l:?}");
    }

    #[test]
    fn shapes_stamp_pixels_or_spawn_a_vector_layer() {
        let mut st = state_with_doc();
        st.tool = ImgTool::Rectangle;
        st.commit_shape((4.0, 4.0), (12.0, 12.0));
        assert_ne!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().get(8, 8)[3], 0);
        st.shape_vector = true;
        st.commit_shape((16.0, 16.0), (24.0, 24.0));
        assert_eq!(st.doc.as_ref().unwrap().layers.len(), 2);
        assert!(st.doc.as_ref().unwrap().layers[1].kind.is_vector());
    }

    fn vector_doc() -> ImageEditState {
        let mut doc = Image::new(32, 32, Mode::Vector);
        let mut l = floptle_image::doc::Layer::vector("Shapes");
        l.kind = LayerKind::Vector { paths: vec![VPath::rect(4.0, 4.0, 8.0, 8.0)] };
        doc.layers = vec![l];
        let mut st = ImageEditState::default();
        st.adopt(doc, None, None);
        st
    }

    fn extent(st: &ImageEditState, i: usize) -> (f32, f32, f32, f32) {
        st.active_paths().unwrap()[i].extent().unwrap()
    }

    /// **A shape drawn on a vector layer joins it.** It used to be refused
    /// ("shapes need a pixel layer"), or, with the vector switch on, to make
    /// a new layer per rectangle.
    #[test]
    fn a_shape_on_a_vector_layer_joins_its_shapes() {
        let mut st = vector_doc();
        st.tool = ImgTool::Ellipse;
        st.commit_shape((16.0, 16.0), (24.0, 24.0));
        st.tool = ImgTool::Rectangle;
        st.commit_shape((2.0, 20.0), (8.0, 28.0));
        let d = st.doc.as_ref().unwrap();
        assert_eq!(d.layers.len(), 1, "no layer per shape");
        assert_eq!(st.active_paths().unwrap().len(), 3);
    }

    /// **Free transform scales vector shapes as shapes.** Twice the size about
    /// the box's middle, the square's nodes land twice as far out: no pixels
    /// lifted, nothing blurred, the nodes still there to reshape. One undo
    /// puts it back.
    #[test]
    fn free_transform_scales_vector_shapes() {
        let mut st = vector_doc();
        st.tool = ImgTool::Transform;
        assert!(st.begin_transform(), "a vector layer takes the transform");
        let mut xf = st.xform.as_ref().unwrap().xf;
        xf.scale = (2.0, 2.0);
        st.set_xform(xf);
        let (x0, y0, x1, y1) = extent(&st, 0);
        assert!((x0 - 0.0).abs() < 0.01 && (y0 - 0.0).abs() < 0.01, "({x0}, {y0})");
        assert!((x1 - 16.0).abs() < 0.01 && (y1 - 16.0).abs() < 0.01, "({x1}, {y1})");
        assert_eq!(st.active_paths().unwrap()[0].nodes.len(), 4, "still four nodes");
        st.commit_transform();
        st.undo();
        let (x0, _, x1, _) = extent(&st, 0);
        assert!((x0 - 4.0).abs() < 0.01 && (x1 - 12.0).abs() < 0.01, "undo puts the square back");
    }

    /// **A moved vector layer keeps its handles on its shapes.** The Move
    /// tool used to leave the move in the layer's offset: the picture moved,
    /// the reshape handles stayed behind.
    #[test]
    fn moving_a_vector_layer_moves_its_shapes() {
        let mut st = vector_doc();
        st.tool = ImgTool::Move;
        st.begin_drag(5.0, 5.0, false, false);
        st.continue_drag(15.0, 8.0, false);
        st.end_drag(15.0, 8.0, false);
        let d = st.doc.as_ref().unwrap();
        assert_eq!(d.layers[0].offset, (0, 0), "the move is in the shapes");
        let (x0, y0, ..) = extent(&st, 0);
        assert!((x0 - 14.0).abs() < 0.01 && (y0 - 7.0).abs() < 0.01, "({x0}, {y0})");
        // The handles are hit where the shape is drawn now.
        st.tool = ImgTool::Reshape;
        assert!(st.hit_vector(14.0, 7.0).is_some(), "the corner is grabbable where it moved to");
        // The arrows move the selected shape.
        st.sel_node = Some((0, 0));
        st.nudge(1, 0);
        let (x0, ..) = extent(&st, 0);
        assert!((x0 - 15.0).abs() < 0.01);
    }

    #[test]
    fn the_pen_needs_three_nodes_to_close() {
        let mut st = state_with_doc();
        st.tool = ImgTool::Pen;
        st.pen_click(2.0, 2.0, false);
        st.pen_click(10.0, 2.0, false);
        assert!(st.pen.is_some());
        st.pen_click(2.0, 2.0, true); // close attempt with only 2 nodes
        assert!(st.pen.is_some(), "two nodes can't be a closed shape");
        st.pen_click(10.0, 10.0, false);
        st.pen_click(2.0, 2.0, true);
        assert!(st.pen.is_none());
        assert!(st.doc.as_ref().unwrap().layers.iter().any(|l| l.kind.is_vector()));
    }

    #[test]
    fn mask_painting_writes_the_mask_not_the_pixels() {
        let mut st = state_with_doc();
        st.surface = PaintTargetSurface::Mask;
        st.brush.radius = 3.0;
        st.paint_at(8.0, 8.0, true);
        let l = &st.doc.as_ref().unwrap().layers[0];
        assert!(l.mask.is_some());
        assert_eq!(l.mask.as_ref().unwrap().get(8, 8), 255);
        assert_eq!(l.grid(0).unwrap().get(8, 8)[3], 0, "pixels untouched");
    }

    #[test]
    fn adopting_a_document_picks_matching_tool_defaults() {
        let mut st = ImageEditState::default();
        st.adopt(Image::new(1024, 1024, Mode::Painterly), None, None);
        assert_eq!(st.tool, ImgTool::Brush);
        assert!(!st.brush.pixel_perfect);
        st.adopt(Image::new(32, 32, Mode::Pixel), None, None);
        assert_eq!(st.tool, ImgTool::Pencil);
        assert!(st.brush.pixel_perfect);
    }

    #[test]
    fn frame_playback_wraps() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().set_frames(3);
        st.doc.as_mut().unwrap().fps = 10.0;
        st.playing = true;
        for _ in 0..3 {
            st.tick(0.1);
        }
        assert_eq!(st.frame, 0, "three frames at 10 fps for 0.3 s wraps to the start");
    }

    #[test]
    fn marching_ants_fall_back_when_a_selection_is_pathological() {
        let mut st = ImageEditState::default();
        st.adopt(Image::new(400, 400, Mode::Pixel), None, None);
        // A checkerboard selection would produce ~640k segments.
        let mut m = Mask::new(400, 400, 0);
        for y in 0..400 {
            for x in 0..400 {
                if (x + y) % 2 == 0 {
                    m.set(x, y, 255);
                }
            }
        }
        st.doc.as_mut().unwrap().selection = Some(m);
        st.ants_valid = false;
        st.rebuild_ants();
        assert_eq!(st.ants.len(), 4, "capped to the bounding box");
    }

    /// Free transform: lift, move, commit — and one undo puts it all back.
    #[test]
    fn free_transform_moves_pixels_and_undo_restores_them() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().layers[0]
            .grid_mut(0)
            .unwrap()
            .edit_rect(Rect::new(4, 4, 6, 6), |_, _, p| *p = [255, 0, 0, 255]);
        st.tool = ImgTool::Transform;
        assert!(st.begin_transform());
        let mut xf = st.xform.as_ref().unwrap().xf;
        xf.translate = (10.0, 8.0);
        st.set_xform(xf);
        let g = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap();
        assert_eq!(g.get(6, 6)[3], 0, "the source region was lifted");
        assert_eq!(g.get(16, 14), [255, 0, 0, 255], "and landed at the offset");
        st.commit_transform();
        assert!(st.xform.is_none() && st.dirty);
        st.undo();
        let g = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap();
        assert_eq!(g.get(6, 6), [255, 0, 0, 255], "one undo restores the whole transform");
        assert_eq!(g.get(16, 14)[3], 0);
    }

    /// Cancelling must restore the document exactly, not approximately.
    #[test]
    fn cancelling_a_transform_is_exact() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().layers[0]
            .grid_mut(0)
            .unwrap()
            .edit_rect(Rect::new(4, 4, 6, 6), |_, _, p| *p = [9, 40, 200, 255]);
        let before = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().to_rgba();
        st.tool = ImgTool::Transform;
        st.begin_transform();
        let mut xf = st.xform.as_ref().unwrap().xf;
        xf.rotate = 0.7;
        xf.scale = (1.8, 0.4);
        st.set_xform(xf);
        assert_ne!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().to_rgba(), before);
        assert!(st.cancel_transform());
        assert_eq!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().to_rgba(), before);
        assert!(!st.can_undo(), "a cancelled transform leaves no undo litter");
    }

    /// A transform lifts only what's selected when there is a selection.
    #[test]
    fn a_selection_scopes_the_transform() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().layers[0].grid_mut(0).unwrap().fill([200, 200, 200, 255]);
        st.doc.as_mut().unwrap().selection =
            Some(floptle_image::select::rect_mask(32, 32, Rect::new(0, 0, 8, 8)));
        st.tool = ImgTool::Transform;
        assert!(st.begin_transform());
        let sess = st.xform.as_ref().unwrap();
        assert_eq!(sess.rect, Rect::new(0, 0, 8, 8));
        // Outside the selection nothing was lifted.
        assert_eq!(
            st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().get(20, 20),
            [200, 200, 200, 255]
        );
    }

    #[test]
    fn transform_handles_hit_test_where_they_are_drawn() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().layers[0]
            .grid_mut(0)
            .unwrap()
            .edit_rect(Rect::new(8, 8, 8, 8), |_, _, p| *p = [1, 2, 3, 255]);
        st.zoom = 8.0;
        st.tool = ImgTool::Transform;
        st.begin_transform();
        let c = st.xform_corners().unwrap();
        assert!(st.grab_transform(c[0].0, c[0].1), "a corner is grabbable");
        assert!(st.grab_transform(12.0, 12.0), "the body is grabbable");
        assert!(!st.grab_transform(31.0, 31.0), "outside is not");
    }

    /// Copy → paste puts the pixels down as a floating block: nothing is
    /// committed until Enter, one undo takes the whole paste back, and what was
    /// underneath survives (a paste doesn't lift, so it must not clear).
    #[test]
    fn paste_floats_over_what_was_already_there() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().layers[0]
            .grid_mut(0)
            .unwrap()
            .edit_rect(Rect::new(0, 0, 4, 4), |_, _, p| *p = [255, 0, 0, 255]);
        st.doc.as_mut().unwrap().selection =
            Some(floptle_image::select::rect_mask(32, 32, Rect::new(0, 0, 4, 4)));
        assert!(st.copy_selection(false));
        assert!(st.has_clipboard());
        // Something else, where the paste will land.
        st.doc.as_mut().unwrap().layers[0]
            .grid_mut(0)
            .unwrap()
            .edit_rect(Rect::new(20, 20, 4, 4), |_, _, p| *p = [0, 0, 255, 255]);
        let before = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().to_rgba();

        st.cursor = Some((22.0, 22.0));
        assert!(st.paste());
        assert_eq!(st.tool, ImgTool::Transform, "a paste arms the transform tool");
        let g = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap();
        assert_eq!(g.get(21, 21), [255, 0, 0, 255], "the pasted pixels landed under the cursor");
        assert_eq!(g.get(0, 0), [255, 0, 0, 255], "and the source is still where it was");
        st.commit_transform();
        st.undo();
        assert_eq!(
            st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().to_rgba(),
            before,
            "one undo removes the whole paste"
        );
    }

    /// Cut takes the pixels with it.
    #[test]
    fn cut_copies_then_erases() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().layers[0]
            .grid_mut(0)
            .unwrap()
            .edit_rect(Rect::new(2, 2, 4, 4), |_, _, p| *p = [7, 8, 9, 255]);
        st.doc.as_mut().unwrap().selection =
            Some(floptle_image::select::rect_mask(32, 32, Rect::new(2, 2, 4, 4)));
        assert!(st.copy_selection(true));
        assert_eq!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().get(3, 3)[3], 0);
        st.cursor = Some((16.0, 16.0));
        assert!(st.paste());
        assert_eq!(st.doc.as_ref().unwrap().layers[0].grid(0).unwrap().get(15, 15), [7, 8, 9, 255]);
    }

    /// An empty layer has nothing to copy, and says so instead of stashing a
    /// zero-sized block that pastes as nothing.
    #[test]
    fn copying_nothing_is_refused() {
        let mut st = state_with_doc();
        assert!(!st.copy_selection(false));
        assert!(!st.has_clipboard());
        assert!(!st.paste());
    }

    /// Arrow keys nudge the transform when one is up, and the layer otherwise.
    #[test]
    fn nudge_moves_the_transform_or_the_layer() {
        let mut st = state_with_doc();
        st.nudge(3, -2);
        assert_eq!(st.doc.as_ref().unwrap().layers[0].offset, (3, -2));
        st.doc.as_mut().unwrap().layers[0]
            .grid_mut(0)
            .unwrap()
            .edit_rect(Rect::new(4, 4, 4, 4), |_, _, p| *p = [1, 1, 1, 255]);
        st.tool = ImgTool::Transform;
        assert!(st.begin_transform());
        st.nudge(5, 0);
        assert_eq!(st.xform.as_ref().unwrap().xf.translate, (5.0, 0.0));
        assert_eq!(
            st.doc.as_ref().unwrap().layers[0].offset,
            (3, -2),
            "the layer stays put while a transform is floating"
        );
    }

    /// A locked layer refuses the nudge as well as the brush.
    #[test]
    fn a_locked_layer_refuses_the_nudge() {
        let mut st = state_with_doc();
        st.doc.as_mut().unwrap().layers[0].locked = true;
        st.nudge(1, 1);
        assert_eq!(st.doc.as_ref().unwrap().layers[0].offset, (0, 0));
    }

    /// The text field asks for focus exactly once — asking every frame is what
    /// made Escape impossible to press.
    #[test]
    fn a_text_block_grabs_focus_once() {
        let mut st = state_with_doc();
        st.begin_text(2.0, 2.0);
        assert!(st.take_text_focus());
        assert!(!st.take_text_focus());
        assert!(!st.take_text_focus());
    }

    #[test]
    fn keyboard_zoom_steps_about_the_view() {
        let mut st = state_with_doc();
        st.last_view = Some(ERect::from_min_size(Pos2::ZERO, Vec2::splat(400.0)));
        st.zoom = 4.0;
        st.zoom_step(1.25);
        assert_eq!(st.zoom, 5.0, "pixel mode still snaps to whole factors");
        st.zoom_step(0.8);
        assert_eq!(st.zoom, 4.0);
    }

    #[test]
    fn rect_between_is_inclusive_of_the_dragged_pixels() {
        let r = rect_between((2.0, 3.0), (6.0, 9.0));
        assert_eq!(r, Rect::from_points(2, 3, 5, 8));
    }

    fn wheel(delta: f32, ctrl: bool, unit: egui::MouseWheelUnit) -> egui::Event {
        let modifiers = if ctrl { egui::Modifiers::COMMAND } else { egui::Modifiers::NONE };
        egui::Event::MouseWheel { unit, delta: Vec2::new(0.0, delta), phase: egui::TouchPhase::Move, modifiers }
    }

    /// Ctrl+wheel is a size step per notch, whatever egui does with it, and a
    /// plain wheel never is: egui reports Ctrl+wheel as zoom with no scroll,
    /// which made the binding do nothing, and its smoothed scroll ran on into
    /// a later Ctrl press and resized the brush by accident.
    #[test]
    fn only_a_ctrl_wheel_resizes_the_brush() {
        use egui::MouseWheelUnit::{Line, Point};
        assert_eq!(wheel_of(&[wheel(1.0, true, Line)]).size_steps, 1.0);
        assert_eq!(wheel_of(&[wheel(-2.0, true, Line)]).size_steps, -2.0);
        assert_eq!(wheel_of(&[wheel(3.0, false, Line), wheel(40.0, false, Point)]).size_steps, 0.0);
        assert_eq!(wheel_of(&[wheel(20.0, true, Point), wheel(20.0, true, Point)]).size_steps, 1.0);
    }

    #[test]
    fn a_brush_size_step_is_one_pixel_while_small() {
        let mut st = state_with_doc();
        st.brush.radius = 0.5;
        st.step_brush_size(true);
        assert_eq!(st.brush.radius * 2.0, 2.0);
        st.step_brush_size(false);
        st.step_brush_size(false);
        assert_eq!(st.brush.radius, 0.5, "never below one pixel");
    }

    /// The screenshot case: a marquee dragged from low on the picture up and
    /// right past its top edge selects the whole box up to that edge.
    #[test]
    fn a_marquee_dragged_up_and_off_the_picture_selects_the_box() {
        let mut st = state_with_doc();
        st.tool = ImgTool::SelectRect;
        st.begin_drag(4.0, 20.0, false, false);
        st.end_drag(40.0, -5.0, false);
        let sel = st.doc.as_ref().unwrap().selection.clone().expect("a selection");
        assert_eq!(sel.selected_bounds(), Rect::from_points(4, 0, 31, 19));
    }

    /// A box dragged up, left, or up and left covers the same pixels as one
    /// dragged the other way. Dragged upward, it used to be one row high.
    #[test]
    fn rect_between_covers_the_box_whichever_way_it_was_dragged() {
        let want = Rect::from_points(2, 3, 5, 8);
        for (a, b) in [((6.0, 9.0), (2.0, 3.0)), ((2.0, 9.0), (6.0, 3.0)), ((6.0, 3.0), (2.0, 9.0))] {
            assert_eq!(rect_between(a, b), want, "{a:?} → {b:?}");
        }
    }

    // ---- the short paths ------------------------------------

    /// Dragging inside a live selection moves it, with no tool change first.
    #[test]
    fn a_drag_inside_the_selection_moves_it() {
        let mut st = ImageEditState::default();
        let mut doc = Image::new(32, 32, Mode::Pixel);
        doc.layers[0].grid_mut(0).unwrap().edit_rect(Rect::new(4, 4, 8, 8), |_, _, p| {
            *p = [200, 40, 40, 255]
        });
        doc.selection = Some(floptle_image::select::rect_mask(32, 32, Rect::new(4, 4, 8, 8)));
        st.doc = Some(doc);
        st.tool = ImgTool::SelectRect;

        st.begin_drag(6.0, 6.0, false, false);
        assert!(st.xform.is_some(), "a press inside the selection arms the transform");
        assert_eq!(st.tool, ImgTool::Transform, "and the transform owns the drag");

        // A press outside it still starts a new marquee.
        st.cancel_transform();
        st.tool = ImgTool::SelectRect;
        st.begin_drag(25.0, 25.0, false, false);
        assert!(st.xform.is_none(), "outside the selection is a new marquee, not a move");
    }

    /// Duplicating floats a copy and leaves the original where it is — a move
    /// lifts, a duplicate does not.
    #[test]
    fn duplicating_a_selection_leaves_the_original_alone() {
        let mut st = ImageEditState::default();
        let mut doc = Image::new(32, 32, Mode::Pixel);
        doc.layers[0].grid_mut(0).unwrap().edit_rect(Rect::new(4, 4, 6, 6), |_, _, p| {
            *p = [200, 40, 40, 255]
        });
        doc.selection = Some(floptle_image::select::rect_mask(32, 32, Rect::new(4, 4, 6, 6)));
        st.doc = Some(doc);

        assert!(st.duplicate_selection(), "there is something to duplicate");
        let sess = st.xform.as_ref().expect("a session is floating");
        assert!(!sess.lift, "a duplicate does not lift its source");

        let g = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap();
        assert_eq!(g.get(6, 6), [200, 40, 40, 255], "the original is still there");
    }

    /// Nothing selected and nothing painted: there is nothing to duplicate, and
    /// it says so rather than floating an empty session.
    #[test]
    fn duplicating_nothing_does_nothing() {
        let mut st = ImageEditState {
            doc: Some(Image::new(16, 16, Mode::Pixel)),
            ..Default::default()
        };
        assert!(!st.duplicate_selection());
        assert!(st.xform.is_none());
    }

    /// The status bar can report the selection's box, so a region can be
    /// checked without counting pixels on screen.
    #[test]
    fn the_selection_reports_its_own_box() {
        let mut st = ImageEditState::default();
        let mut doc = Image::new(64, 64, Mode::Pixel);
        doc.selection = Some(floptle_image::select::rect_mask(64, 64, Rect::new(5, 9, 12, 3)));
        st.doc = Some(doc);
        let b = st.selection_bounds().expect("a live selection has a box");
        assert_eq!((b.x, b.y, b.w, b.h), (5, 9, 12, 3));

        st.doc.as_mut().unwrap().selection = None;
        assert!(st.selection_bounds().is_none());
    }

    /// A typed scale lands exactly: 8 wide at x2 is 16 wide, not 15 or 17.
    #[test]
    fn a_typed_scale_lands_on_the_number_asked_for() {
        let mut st = ImageEditState::default();
        let mut doc = Image::new(48, 48, Mode::Pixel);
        doc.layers[0].grid_mut(0).unwrap().edit_rect(Rect::new(8, 8, 8, 8), |_, _, p| {
            *p = [200, 40, 40, 255]
        });
        doc.selection = Some(floptle_image::select::rect_mask(48, 48, Rect::new(8, 8, 8, 8)));
        st.doc = Some(doc);
        assert!(st.begin_transform());
        let sess = st.xform.as_ref().unwrap();
        assert_eq!((sess.source_w(), sess.source_h()), (8, 8));

        st.xform.as_mut().unwrap().xf.scale = (2.0, 2.0);
        st.reapply_transform();
        st.commit_transform();

        // The 8x8 block, doubled about its own centre, spans 4..20.
        let g = st.doc.as_ref().unwrap().layers[0].grid(0).unwrap();
        assert_eq!(g.get(5, 5)[3], 255, "the doubled block reaches its new corner");
        assert_eq!(g.get(18, 18)[3], 255, "and its far one");
        assert_eq!(g.get(2, 2)[3], 0, "and no further");
        assert_eq!(g.get(21, 21)[3], 0);
    }
}

/// The onion skin: up to `before` frames behind the current one tinted red,
/// and `after` frames ahead tinted green, each fainter the further it is, the
/// nearest drawn on top. `None` when there is nothing to show.
pub(crate) fn onion_ghosts(doc: &floptle_image::Image, frame: usize, before: usize, after: usize) -> Option<Vec<u8>> {
    let n = doc.frames;
    let mut ghosts: Vec<(usize, usize, [f32; 3])> = Vec::new();
    for d in 1..=before.min(n.saturating_sub(1)) {
        ghosts.push(((frame + n - d) % n, d, [1.0, 0.35, 0.35]));
    }
    for d in 1..=after.min(n.saturating_sub(1)) {
        ghosts.push(((frame + d) % n, d, [0.35, 1.0, 0.45]));
    }
    ghosts.retain(|g| g.0 != frame);
    if ghosts.is_empty() {
        return None;
    }
    // The farthest first, so the nearest lands on top.
    ghosts.sort_by_key(|g| std::cmp::Reverse(g.1));
    let mut out = vec![0u8; doc.w as usize * doc.h as usize * 4];
    for (f, d, tint) in ghosts {
        let flat = composite::flatten(doc, f);
        // A lone ghost keeps the old single-frame strength.
        let strength = 0.45 / d as f32;
        for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(flat.as_chunks::<4>().0.iter()) {
            let sa = p[3] as f32 / 255.0 * strength;
            if sa <= 0.0 {
                continue;
            }
            let da = o[3] as f32 / 255.0;
            let oa = sa + da * (1.0 - sa);
            for c in 0..3 {
                let src = p[c] as f32 * (0.5 + 0.5 * tint[c]);
                o[c] = ((src * sa + o[c] as f32 * da * (1.0 - sa)) / oa).round().min(255.0) as u8;
            }
            o[3] = (oa * 255.0).round().min(255.0) as u8;
        }
    }
    Some(out)
}

#[cfg(test)]
mod onion_tests {
    /// Frames behind show red, frames ahead green, and the current frame never
    /// ghosts over itself.
    #[test]
    fn the_onion_skin_shows_frames_either_side_in_their_colours() {
        let mut doc = floptle_image::Image::new(3, 1, floptle_image::Mode::Pixel);
        doc.set_frames(3);
        for i in 0..doc.layers.len() {
            doc.set_layer_animated(i, true);
        }
        // Frame f paints pixel f white.
        for f in 0..3 {
            if let Some(g) = doc.layers[0].grid_mut(f) {
                g.set(f as i64, 0, [255, 255, 255, 255]);
            }
        }
        let g = super::onion_ghosts(&doc, 1, 1, 1).expect("ghosts");
        assert!(g[0] > g[1] && g[3] > 0, "frame 0, behind, is red-tinted: {:?}", &g[0..4]);
        assert_eq!(g[7], 0, "the current frame is not ghosted");
        assert!(g[9] > g[8] && g[11] > 0, "frame 2, ahead, is green-tinted: {:?}", &g[8..12]);
        assert!(super::onion_ghosts(&doc, 1, 0, 0).is_none());
    }
}
