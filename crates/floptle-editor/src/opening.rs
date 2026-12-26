//! Opening a project, one step at a time, with a window that says so.
//!
//! Opening a project used to be one long call made before the first frame:
//! the window appeared, stayed blank (or showed whatever the desktop left in
//! it) for as long as the scene, its terrain, its models and its packages
//! took to load, and then the editor was suddenly there. On a big project
//! that is many seconds of a window that looks hung, with nothing to say
//! otherwise.
//!
//! So an open is a list of steps. The window draws "Opening your project"
//! with the Floptle mark and a progress bar, runs as many steps as fit in a
//! short slice of time, and draws again. Models — the slowest part of most
//! projects, and the part that grows — are one step each.
//!
//! The same list runs straight through wherever nobody is watching: an
//! exported game, the headless verbs, the tests. [`Editor::open_project`]
//! is exactly that, so the staged open and the immediate one cannot drift
//! apart: they are the same steps in the same order.

use crate::Editor;
use std::collections::VecDeque;

/// A step's work.
type Work = Box<dyn FnOnce(&mut Editor, &mut Opening)>;

/// One step of an open: what the progress window says while it runs, how
/// much of the bar it is worth, and the work.
pub(crate) struct Step {
    pub(crate) label: &'static str,
    weight: f32,
    run: Work,
}

impl Step {
    pub(crate) fn new(label: &'static str, weight: f32, run: impl FnOnce(&mut Editor, &mut Opening) + 'static) -> Self {
        Self { label, weight, run: Box::new(run) }
    }
}

/// An open in progress.
pub(crate) struct Opening {
    steps: VecDeque<Step>,
    /// How much of the bar is done, and how much there is.
    done: f32,
    total: f32,
    /// The weight a running step handed on to the steps it queued in front of
    /// itself (see [`Opening::run_next_as`]), so it is not counted twice.
    handed_on: f32,
    /// The scene the open read, kept for the steps that still need it.
    pub(crate) doc: Option<floptle_scene::SceneDoc>,
    /// The project's name, for the window.
    pub(crate) project: String,
    /// What the current step is working on, when it is one of many alike —
    /// a model's file name.
    pub(crate) detail: String,
    /// The mark, uploaded once.
    #[cfg(feature = "editor-ui")]
    pub(crate) logo: Option<egui::TextureHandle>,
    /// Frames drawn so far.
    pub(crate) frames: u64,
}

impl Opening {
    pub(crate) fn new(project: &std::path::Path, steps: Vec<Step>) -> Self {
        let total = steps.iter().map(|s| s.weight).sum::<f32>().max(f32::EPSILON);
        let project = crate::assets::canonical(project)
            .unwrap_or_else(|| project.to_path_buf())
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            steps: steps.into(),
            done: 0.0,
            total,
            handed_on: 0.0,
            doc: None,
            project,
            detail: String::new(),
            #[cfg(feature = "editor-ui")]
            logo: None,
            frames: 0,
        }
    }

    /// How far along the open is, 0 to 1.
    pub(crate) fn fraction(&self) -> f32 {
        (self.done / self.total).clamp(0.0, 1.0)
    }

    /// What the next step will be doing.
    pub(crate) fn label(&self) -> &'static str {
        self.steps.front().map_or("Starting the editor", |s| s.label)
    }

    pub(crate) fn is_done(&self) -> bool {
        self.steps.is_empty()
    }

    /// Queue `steps` to run next, sharing out the running step's own weight
    /// between them. The models step uses this: it does not know how many
    /// models there are until the scene is loaded, and the bar must not jump
    /// backwards when it finds out.
    pub(crate) fn run_next_as(&mut self, weight: f32, steps: Vec<(String, Step)>) {
        if steps.is_empty() {
            return;
        }
        let each = weight / steps.len() as f32;
        for (detail, mut s) in steps.into_iter().rev() {
            s.weight = each;
            let run = s.run;
            s.run = Box::new(move |ed: &mut Editor, op: &mut Opening| {
                op.detail = detail;
                run(ed, op);
            });
            self.steps.push_front(s);
        }
        self.handed_on = weight;
    }
}

impl Editor {
    /// Run the open's next step. Returns false when there was none left.
    ///
    /// A finished open stays in `opening` until [`Editor::complete_opening`],
    /// so the window can show it at 100% before the editor replaces it.
    pub(crate) fn step_opening(&mut self) -> bool {
        let Some(mut op) = self.opening.take() else { return false };
        let Some(step) = op.steps.pop_front() else {
            self.opening = Some(op);
            return false;
        };
        op.detail.clear();
        op.handed_on = 0.0;
        (step.run)(self, &mut op);
        op.done += step.weight - op.handed_on;
        op.handed_on = 0.0;
        if op.is_done() {
            op.done = op.total;
            op.detail.clear();
        }
        self.opening = Some(op);
        true
    }

    /// Whether no open is under way, or the one under way has run every step.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn opening_is_done(&self) -> bool {
        self.opening.as_ref().is_none_or(|o| o.is_done())
    }

    /// Run whatever is left of an open, now, and finish it.
    pub(crate) fn finish_opening(&mut self) {
        while self.step_opening() {}
        self.complete_opening();
    }

    /// The open is over: the editor takes the window back. Tells whoever
    /// launched the editor, if they asked to be told: the Hub greys its Open
    /// button until it hears this.
    pub(crate) fn complete_opening(&mut self) {
        let was_opening = self.opening.take().is_some();
        #[cfg(target_arch = "wasm32")]
        let _ = was_opening;
        // A browser has no Hub waiting on it, and no file to write.
        #[cfg(not(target_arch = "wasm32"))]
        if was_opening
            && !self.open_signal_sent
            && let Some(path) = std::env::var_os(OPEN_SIGNAL_ENV)
        {
            self.open_signal_sent = true;
            let _ = std::fs::write(path, b"opened\n");
        }
    }
}

/// The variable the Hub sets to a file path; the editor writes that file once
/// its first project is open. Named in `floptle-hub`'s `launch.rs` too.
pub const OPEN_SIGNAL_ENV: &str = "FLOPTLE_OPEN_SIGNAL";

/// How long one frame of an open may spend on its steps before the window
/// draws again. Long enough that drawing is a small part of the open, short
/// enough that the bar visibly moves.
#[cfg(feature = "editor-ui")]
pub(crate) const SLICE: std::time::Duration = std::time::Duration::from_millis(60);

/// The progress window: the mark, the words, the bar.
#[cfg(feature = "editor-ui")]
pub(crate) fn opening_ui(ui: &mut egui::Ui, op: &mut Opening) {
    if op.logo.is_none()
        && let Some(icon) = floptle_brand::Icon::at(256)
    {
        let img = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
        op.logo = Some(ui.ctx().load_texture("floptle-opening-mark", img, egui::TextureOptions::LINEAR));
    }
    let ground = ui.visuals().panel_fill;
    let screen = ui.ctx().content_rect();
    ui.painter().rect_filled(screen, 0.0, ground);
    // Placed by hand rather than in an `Area`: an Area is invisible on the
    // frame it first appears, and a small project opens inside one frame — the
    // window would have shown nothing at all.
    const WIDTH: f32 = 420.0;
    const HEIGHT: f32 = 290.0;
    let rect = egui::Rect::from_center_size(screen.center(), egui::vec2(WIDTH, HEIGHT));
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        egui::Frame::window(ui.style()).inner_margin(egui::Margin::same(28)).show(ui, |ui| {
            ui.set_width(WIDTH - 56.0);
            ui.vertical_centered(|ui| {
                if let Some(logo) = &op.logo {
                    ui.add(egui::Image::new((logo.id(), egui::vec2(96.0, 96.0))));
                    ui.add_space(10.0);
                }
                ui.label(egui::RichText::new("Opening your project").heading().strong());
                if !op.project.is_empty() {
                    ui.label(egui::RichText::new(&op.project).weak());
                }
                ui.add_space(14.0);
                ui.add(egui::ProgressBar::new(op.fraction()).desired_width(WIDTH - 56.0).show_percentage());
                ui.add_space(6.0);
                let words = if op.detail.is_empty() {
                    format!("{}…", op.label())
                } else {
                    format!("{}… {}", op.label(), op.detail)
                };
                ui.label(egui::RichText::new(words).small().weak());
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_project(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("floptle-opening-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scenes")).unwrap();
        std::fs::write(
            d.join("scenes/first.ron"),
            "(name: \"s\", nodes: [(name: \"A\", matter: Shape(Cube)), (name: \"B\", matter: Shape(Sphere))])",
        )
        .unwrap();
        d
    }

    /// **An open is many steps, the bar only moves forward, and the editor it
    /// leaves is the one opening it all at once leaves.** The progress window
    /// is worth nothing if the open is one step (the bar would sit at zero
    /// and jump), or if the staged open loads something different from
    /// `open_project`, which every test and tool uses.
    #[test]
    fn a_staged_open_moves_forward_and_lands_where_an_immediate_one_does() {
        let d = temp_project("staged");
        let mut now = Editor::default();
        now.open_project(d.clone());

        let mut staged = Editor::default();
        staged.begin_open_project(d.clone());
        let mut seen = vec![staged.opening.as_ref().unwrap().fraction()];
        let mut labels = std::collections::BTreeSet::new();
        loop {
            labels.insert(staged.opening.as_ref().unwrap().label());
            if !staged.step_opening() {
                break;
            }
            seen.push(staged.opening.as_ref().unwrap().fraction());
        }
        // Still up, at 100%, until the window lets it go.
        assert!(staged.opening.as_ref().is_some_and(|o| o.is_done()));
        staged.complete_opening();
        assert!(staged.opening.is_none());
        assert!(seen.len() >= 6, "an open of {} steps has nothing for a progress bar to show", seen.len());
        assert!(labels.len() >= 4, "every step said the same thing: {labels:?}");
        assert!(seen.windows(2).all(|w| w[1] >= w[0]), "the bar went backwards: {seen:?}");
        assert_eq!(*seen.last().unwrap(), 1.0);
        assert_eq!(staged.project_root, now.project_root);
        assert_eq!(staged.world.len(), now.world.len(), "the staged open loaded a different scene");
        assert!(staged.world.len() >= 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// **A step that finds more work hands its share of the bar on, so the
    /// bar never jumps back when a scene turns out to hold many models.**
    #[test]
    fn steps_queued_mid_open_share_the_weight_of_the_step_that_found_them() {
        let opening = Opening::new(
            std::path::Path::new("p"),
            vec![
                Step::new("Finding", 4.0, |_, op| {
                    op.run_next_as(4.0, (0..8).map(|i| (format!("m{i}"), Step::new("Loading models", 0.0, |_, _| {}))).collect());
                }),
                Step::new("Last", 4.0, |_, _| {}),
            ],
        );
        let mut ed = Editor { opening: Some(opening), ..Default::default() };
        let mut seen = vec![0.0];
        let mut details = Vec::new();
        while ed.step_opening() {
            let op = ed.opening.as_ref().unwrap();
            seen.push(op.fraction());
            details.push(op.detail.clone());
        }
        assert_eq!(seen.len(), 11, "{seen:?}");
        assert_eq!(seen[10], 1.0);
        // The finder itself moves nothing (its share went to the models);
        // every model after it moves the bar on.
        assert_eq!(seen[1], 0.0, "{seen:?}");
        assert!(seen[1..].windows(2).all(|w| w[1] > w[0]), "a model did not move the bar on: {seen:?}");
        assert!((seen[9] - 0.5).abs() < 1e-5, "eight models did not fill the finder's half: {seen:?}");
        assert_eq!(details[1], "m0");
    }

    /// **The window an open draws has the words, the bar and the mark in it.**
    #[cfg(feature = "editor-ui")]
    #[test]
    fn the_opening_window_draws_its_words_and_bar() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::definitions(&floptle_theme::default_theme(), &[]));
        let mut op = Opening::new(std::path::Path::new("/tmp/My Game"), vec![Step::new("Reading the scene", 1.0, |_, _| {})]);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
            ..Default::default()
        };
        // One pass, not two: a small project opens inside its first frame, so
        // the window has to be there on the frame it first appears.
        let out = ctx.run_ui(raw, |ui| opening_ui(ui, &mut op));
        let mut text = String::new();
        for s in &out.shapes {
            if let egui::Shape::Text(t) = &s.shape {
                text.push_str(t.galley.text());
                text.push('\n');
            }
        }
        assert!(text.contains("Opening your project"), "{text}");
        assert!(text.contains("My Game"), "{text}");
        assert!(text.contains("Reading the scene"), "{text}");
        assert!(op.logo.is_some(), "the mark was never uploaded");
    }
}
