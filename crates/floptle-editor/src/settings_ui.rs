//! The ⚙ Settings dock tab — everything project-wide, one section at a time.
//!
//! A real tab (drag it anywhere, split it beside the viewport, close it) laid
//! out as nav on the left, one section on the right — the shape every settings
//! screen uses, because it keeps each topic short enough to read. Four topics
//! stacked into one 430 px column means scrolling past Rendering to reach
//! Layers and squinting at binding chips.
//!
//! The search box spans every section: type "gravity" or "jump" and you get the
//! matching rows wherever they live, with their section named, instead of
//! having to know which topic owns a setting.

use crate::icons;
use crate::responsive::{check, fit, fit_here, para, slider};

/// One topic in the left-hand nav.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum SettingsSection {
    #[default]
    Game,
    Scripting,
    Rendering,
    Layers,
    Input,
    Networked,
    Access,
}

impl SettingsSection {
    pub(crate) const ALL: &'static [SettingsSection] = &[
        SettingsSection::Game,
        SettingsSection::Scripting,
        SettingsSection::Rendering,
        SettingsSection::Layers,
        SettingsSection::Input,
        SettingsSection::Networked,
        SettingsSection::Access,
    ];

    fn title(self) -> &'static str {
        match self {
            SettingsSection::Game => "Game",
            SettingsSection::Scripting => "Scripting",
            SettingsSection::Rendering => "Rendering",
            SettingsSection::Layers => "Layers",
            SettingsSection::Input => "Input",
            SettingsSection::Networked => "Networked",
            SettingsSection::Access => "Accessibility",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            SettingsSection::Game => icons::PLAY,
            // A function, which is what a script is made of.
            SettingsSection::Scripting => "ƒ",
            SettingsSection::Rendering => icons::SHADERS,
            SettingsSection::Layers => icons::MAP,
            SettingsSection::Input => icons::KEYBOARD,
            SettingsSection::Networked => icons::NET,
            // The international access symbol, which is what this is.
            SettingsSection::Access => "♿",
        }
    }

    /// One line under the section heading — what this topic is *for*.
    fn blurb(self) -> &'static str {
        match self {
            SettingsSection::Game => "What a build ships as.",
            SettingsSection::Scripting => "How this project's scripts run — in the editor and in every build.",
            SettingsSection::Rendering => "Applies to every scene in the project.",
            SettingsSection::Layers => "Collision and query groups.",
            SettingsSection::Input => {
                "Named actions your scripts read, and the keys, mouse buttons \
                 and gamepad controls that trigger them."
            }
            SettingsSection::Networked => {
                "Hosting this game on Floptle Cloud. Multiplayer itself needs \
                 nothing here — a direct connection and your own relay both \
                 work without an account."
            }
            SettingsSection::Access => {
                "What a player can change. Try your game with these on — \
                 a game's own options menu drives the same values from Lua."
            }
        }
    }

    /// Extra words the search should match beyond the visible row labels —
    /// what someone would actually *type* looking for this topic.
    fn keywords(self) -> &'static str {
        match self {
            SettingsSection::Game => {
                "title name entry scene boot build export ships tick overload slow motion \
                 catch up budget physics fixed clock time simTime simulation timer \
                 cursor mouse pointer trap confine hide aim"
            }
            SettingsSection::Scripting => {
                "vec3 vector script scripts lua luau fast exact precision allocation"
            }
            SettingsSection::Rendering => "retro pixel resolution matter sdf post bloom vignette",
            SettingsSection::Layers => "collision matrix physics raycast group mask",
            SettingsSection::Input => {
                "action axis binding key keyboard mouse gamepad pad controller \
                 jump move look bind rebind deadzone socd motion buffer player"
            }
            SettingsSection::Networked => {
                "cloud game key relay host multiplayer online fopull register \
                 lobby code ceiling players hosting"
            }
            SettingsSection::Access => {
                "accessibility a11y colourblind colorblind deuteranopia protanopia \
                 tritanopia daltonize text scale font size reduced motion \
                 vestibular captions subtitles"
            }
        }
    }
}

/// Case-insensitive substring match; an empty query matches everything.
pub(crate) fn matches(query: &str, haystack: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    q.is_empty() || haystack.to_ascii_lowercase().contains(&q)
}

/// A section heading with its explanatory line.
fn heading(ui: &mut egui::Ui, section: SettingsSection) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(section.icon()).size(16.0));
        ui.label(egui::RichText::new(section.title()).size(16.0).strong());
    });
    ui.label(egui::RichText::new(section.blurb()).weak());
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);
}

/// A labelled settings row: a fixed-width label on the left, the control on the
/// right. Consistent widths are what stop a settings page reading as a jumble.
pub(crate) fn row<R>(
    ui: &mut egui::Ui,
    label: &str,
    help: Option<&str>,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    // 120 px of caption, until the panel is too thin to spare it — then the
    // caption moves above its control and the control gets the full width.
    // `crate::responsive::row_with` also runs the body in a wrapped horizontal,
    // so a settings row with three controls on it folds rather than leaves.
    // 150 px of content, not the 96 the tile-ish tabs use: a settings control is
    // a checkbox with a sentence on it or a slider with a unit, and neither
    // truncates. Below that the caption moves above the control instead, which
    // gives it the whole column.
    const CONTENT_W: f32 = 150.0;
    crate::responsive::row_with(ui, label, 120.0, CONTENT_W, |ui| {
        ui.set_min_height(24.0);
        let out = add(ui);
        if let Some(h) = help {
            ui.response().on_hover_text(h);
        }
        out
    })
}

/// Everything the Settings tab reads or writes, as borrows.
///
/// The tab renders from inside `EditorTabViewer`, which holds disjoint field
/// borrows rather than `&mut Editor` (the GPU and egui state are borrowed
/// elsewhere for the frame). So the tab takes exactly what it needs and reports
/// changes back through [`SettingsOut`], applied after the frame — the same
/// deferral every other panel here uses.
pub(crate) struct SettingsCtx<'a> {
    pub(crate) scene_files: &'a [String],
    pub(crate) layer_new: &'a mut String,
    pub(crate) section: &'a mut SettingsSection,
    pub(crate) search: &'a mut String,
    pub(crate) input_map: &'a floptle_input::InputMap,
    pub(crate) input_pending: Option<&'a floptle_input::PendingRebind>,
    pub(crate) input_scan: &'a crate::input_scan::InputScan,
    pub(crate) input_test: &'a floptle_input::ActionState,
    pub(crate) pad_names: &'a [Option<String>],
    pub(crate) input_ui: &'a mut crate::input_editor::InputUiState,
    pub(crate) input_capture: Option<&'a crate::input_editor::CaptureTarget>,
    /// The player's accessibility settings, by value — `Accessibility` is `Copy`,
    /// so the tab edits a copy and reports the change through
    /// [`SettingsOut::access`], the same deferral every other panel here uses.
    pub(crate) access: floptle_core::access::Accessibility,
    /// A `floptle ship` started from here is still running.
    pub(crate) shipping: bool,
}

/// What the tab changed, applied after the frame.
#[derive(Default)]
pub(crate) struct SettingsOut {
    pub(crate) save_project: bool,
    /// Set when the Accessibility section changed something.
    pub(crate) access: Option<floptle_core::access::Accessibility>,
    pub(crate) rename_layer: Option<(String, String)>,
    pub(crate) input: crate::input_ui::InputEdits,
    /// Export a server bundle and upload it to the game's page.
    pub(crate) ship_server: bool,
}

impl<'a> SettingsCtx<'a> {
    /// The ⚙ Settings tab.
    pub(crate) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        project: &mut floptle_scene::ProjectConfigDoc,
    ) -> SettingsOut {
        let mut out = SettingsOut::default();
        ui.add_space(4.0);

        // --- search across every section --------------------------------
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            let resp = ui.add_sized(
                [ui.available_width().min(320.0), 22.0],
                egui::TextEdit::singleline(self.search)
                    .hint_text("search all settings…"),
            );
            if !self.search.is_empty() {
                if ui.small_button("✖").on_hover_text("clear the search").clicked() {
                    self.search.clear();
                }
                // Escape clears too, but only while the box has focus — it must
                // not steal Escape from a rebind prompt or the viewport.
                if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    self.search.clear();
                }
            }
        });
        ui.add_space(6.0);

        let query = self.search.trim().to_string();
        let searching = !query.is_empty();

        // Which sections have anything to show for this query.
        let hits: Vec<SettingsSection> = SettingsSection::ALL
            .iter()
            .copied()
            .filter(|s| {
                !searching
                    || matches(&query, s.title())
                    || matches(&query, s.blurb())
                    || matches(&query, s.keywords())
            })
            .collect();

        // Searching to nothing is worth saying — an empty pane with no
        // explanation reads as a broken panel.
        if searching && hits.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                ui.label(egui::RichText::new(format!("no settings match “{query}”")).weak());
            });
            return out;
        }

        // Keep the selection sensible while searching: if the current section
        // has no hits, follow the search to one that does.
        if searching && !hits.contains(&*self.section) {
            *self.section = hits[0];
        }

        let selected = *self.section;
        let mut want_section = selected;

        // A manual two-column split rather than nested panels: this tab docks
        // anywhere, and a panel inside a dock leaf fights the leaf's own layout
        // when the tab is narrow.
        //
        // The nav column collapses. A 146 px sidebar in a 200 px dock leaves
        // twenty pixels of settings, which is not a narrow layout — it is a
        // broken one. Below the threshold the
        // sections become a wrapped strip of chips above the content and the
        // content gets the whole panel. Nothing is hidden either way: every
        // section is still one click from here, it is just reading across
        // instead of down.
        const NAV_W: f32 = 146.0;
        // The narrowest content column worth having beside the nav: a 120 px
        // caption plus a control. Under that, the two-column layout is costing
        // more than it gives.
        const NAV_NEEDS: f32 = NAV_W + 120.0 + crate::responsive::MIN_CONTENT_W;
        let wide = crate::responsive::usable_width(ui) >= NAV_NEEDS;

        let nav = |ui: &mut egui::Ui, want: &mut SettingsSection| {
            for sec in SettingsSection::ALL.iter().copied() {
                let is_hit = hits.contains(&sec);
                let label = format!("{}  {}", sec.icon(), sec.title());
                let text = if is_hit {
                    egui::RichText::new(label)
                } else {
                    egui::RichText::new(label).weak()
                };
                let resp = ui.selectable_label(sec == selected, text);
                if resp.clicked() {
                    *want = sec;
                }
                resp.on_hover_text(sec.blurb());
                if !wide {
                    continue;
                }
                ui.add_space(2.0);
            }
        };

        let mut body = |ui: &mut egui::Ui, out: &mut SettingsOut| {
            heading(ui, selected);
            match selected {
                SettingsSection::Game => self.settings_game(ui, project, out),
                SettingsSection::Scripting => self.settings_scripting(ui, project, out),
                SettingsSection::Rendering => self.settings_rendering(ui, project, out),
                SettingsSection::Layers => self.settings_layers(ui, project, out),
                SettingsSection::Input => self.settings_input(ui, &query, out),
                SettingsSection::Networked => self.settings_networked(ui, project, out),
                SettingsSection::Access => self.settings_access(ui, out),
            }
            ui.add_space(16.0);
        };

        if wide {
            ui.horizontal_top(|ui| {
                let col_h = ui.available_height();
                ui.allocate_ui_with_layout(
                    egui::vec2(NAV_W, col_h),
                    egui::Layout::top_down_justified(egui::Align::Min),
                    |ui| {
                        ui.add_space(2.0);
                        nav(ui, &mut want_section);
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("project.ron").weak().small());
                        if selected == SettingsSection::Input {
                            ui.label(egui::RichText::new("input.ron").weak().small());
                        }
                    },
                );
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("settings_body")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(6.0);
                        // Breathing room down the left of the content column —
                        // as a margin, not as a `horizontal` wrapper. A
                        // horizontal layout hands its children an unbounded
                        // width, and the content column is the one place that
                        // must not be unbounded: everything in it then lays out
                        // against an edge past the panel. (This is the same
                        // failure `responsive::usable_width` documents, and the
                        // clamp below is the belt to the margin's braces.)
                        // The explicit `vertical` is not decoration: a
                        // `ScrollArea` inherits its parent's layout, and this one
                        // is inside the `horizontal_top` that puts the nav beside
                        // the content — so without it every settings row lays out
                        // left-to-right and the column is one row wide.
                        egui::Frame::new()
                            .inner_margin(egui::Margin { left: 6, ..Default::default() })
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    // A fresh scope, so `max_rect.left` is where
                                    // the cursor actually is — then clamp its
                                    // right edge to the panel. Measured from the
                                    // Clip rect because a scrolled content region
                                    // reports a width that grows with whatever
                                    // was put in it, and every paragraph in the
                                    // section wraps against this number.
                                    ui.scope(|ui| {
                                        let w = ui.clip_rect().right() - ui.max_rect().left();
                                        ui.set_max_width(w.max(48.0));
                                        body(ui, &mut out);
                                    });
                                });
                            });
                    });
            });
        } else {
            ui.horizontal_wrapped(|ui| nav(ui, &mut want_section));
            ui.add_space(4.0);
            ui.separator();
            ui.add_space(4.0);
            body(ui, &mut out);
        }

        *self.section = want_section;
        out
    }

    // --- Accessibility ----------------------------------
    /// The player-facing settings, in the editor so they can be tried.
    ///
    /// A game drives the same values from Lua (`access.*`); this pane exists
    /// because "text scaling that reflows" and "a colourblind-safe picture" are
    /// claims you have to look at to believe, and because a developer wanting to
    /// see their game through a deuteranope's eyes should not have to write a
    /// script first.
    /// **Project settings ⏵ Networked ⏵ Game key**.
    ///
    /// This section exists because the website tells every developer to come
    /// here. The registration flow ends "paste it into Floptle: Project
    /// settings ⏵ Networked ⏵ Game key", so there has to be such a place —
    /// hand-editing `project.ron` is exactly the thing ruled out.
    ///
    /// **Multiplayer needs none of it.** A direct connection and a self-hosted
    /// relay both work with no account, no key and no internet, and the blurb
    /// says so — a settings page that reads like a paywall on multiplayer would
    /// be lying about the engine.
    fn settings_networked(
        &mut self,
        ui: &mut egui::Ui,
        project: &mut floptle_scene::ProjectConfigDoc,
        out: &mut SettingsOut,
    ) {
        let cloud = project.cloud.clone().unwrap_or_default();
        let (mut game, mut key) = (cloud.game.clone(), cloud.key.clone());
        let mut changed = false;

        row(
            ui,
            "Game",
            Some("the name this game is registered under on fopull.com"),
            |ui| {
                if ui
                    .add_sized(
                        [fit(ui, 220.0), 20.0],
                        egui::TextEdit::singleline(&mut game).hint_text("my-game"),
                    )
                    .changed()
                {
                    changed = true;
                }
            },
        );

        row(
            ui,
            "Game key",
            Some("lets this project host on Floptle Cloud — paste the one from the website"),
            |ui| {
                // **Not a password field.** A game key is not a secret from the
                // person holding it: it ships inside every build of the game,
                // so hiding it here would only stop the developer checking they
                // pasted the right one.
                if ui
                    .add_sized(
                        [fit(ui, 220.0), 20.0],
                        egui::TextEdit::singleline(&mut key).hint_text("fk_live_…"),
                    )
                    .changed()
                {
                    changed = true;
                }
            },
        );

        if changed {
            let now = floptle_scene::CloudProjectSettings {
                game: game.trim().to_string(),
                key: key.trim().to_string(),
            };
            // Both empty is not a connection somebody started — it is a project
            // that does not use Cloud, and it should leave no line behind.
            project.cloud =
                (!now.game.is_empty() || !now.key.is_empty()).then_some(now);
            out.save_project = true;
        }

        ui.add_space(8.0);
        let connected = project.cloud.as_ref().is_some_and(|c| c.is_connected());
        if connected {
            ui.label(format!(
                "{} this project can host on Floptle Cloud: net.host{{ relay = \"cloud\" }}",
                icons::ON
            ));
            if let Some(g) = project.cloud.as_ref().map(|c| c.game.clone()).filter(|g| !g.is_empty())
            {
                ui.hyperlink_to(
                    "Manage this game on fopull.com",
                    crate::site("settings", &format!("https://fopull.com/cloud/games/{g}")),
                );
                // `floptle ship`, from here: export the dedicated-server bundle
                // and upload it to the page above, as the account signed in to
                // the Hub. Progress goes to the Console.
                let label = if self.shipping { "⬆ shipping… (see the Console)" } else { "⬆ Ship a server build" };
                if ui
                    .add_enabled(!self.shipping, egui::Button::new(label))
                    .on_hover_text(
                        "Export this project as a dedicated-server bundle and upload it to the \
                         game's page on fopull.com, where you deploy it. The same as \
                         `floptle ship` on the command line.",
                    )
                    .on_disabled_hover_text("an upload is already running; the Console shows how far it has got")
                    .clicked()
                {
                    out.ship_server = true;
                }
            }
        } else {
            ui.label(format!(
                "{} no key yet — hosting on Floptle Cloud needs one",
                icons::OFF
            ));
            // Prefilled with the project's own name, because the register form
            // takes it and typing it twice is a step nobody needs.
            let name = project
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| game.clone());
            let url = if name.trim().is_empty() {
                "https://fopull.com/cloud".to_string()
            } else {
                format!("https://fopull.com/cloud?game={}", name.trim())
            };
            ui.hyperlink_to("Register this game at fopull.com/cloud", crate::site("settings", &url));
        }
        ui.add_space(4.0);
        ui.small(
            "Multiplayer does not need any of this. net.host{ port = 30040 } and your own \
             relay work with no account and no internet — Floptle Cloud is for when you want \
             somebody else to run the relay.",
        );
    }

    fn settings_access(&mut self, ui: &mut egui::Ui, out: &mut SettingsOut) {
        use floptle_core::access::{Accessibility, ColorFilter};
        let mut a = self.access;
        let mut changed = false;

        row(ui, "Text scale", Some("multiplies every UI text size; layouts reflow"), |ui| {
            let mut v = a.text_scale;
            if slider(
                ui,
                egui::Slider::new(
                    &mut v,
                    Accessibility::TEXT_SCALE_MIN..=Accessibility::TEXT_SCALE_MAX,
                )
                .fixed_decimals(2)
                .suffix("×"),
                "",
            )
            .changed()
            {
                a.text_scale = v;
                changed = true;
            }
            if ui.small_button("1×").on_hover_text("back to normal").clicked() {
                a.text_scale = 1.0;
                changed = true;
            }
        });

        row(ui, "Colour vision", Some("corrects the picture for a colour deficiency"), |ui| {
            egui::ComboBox::from_id_salt("access_filter")
                .width(fit_here(ui, 220.0))
                .selected_text(a.color_filter.label())
                .show_ui(ui, |ui| {
                    for f in ColorFilter::ALL {
                        if ui
                            .selectable_label(a.color_filter == *f, f.label())
                            .clicked()
                        {
                            a.color_filter = *f;
                            changed = true;
                        }
                    }
                });
        });
        if a.color_filter != ColorFilter::None {
            row(ui, "Strength", Some("how far the correction goes"), |ui| {
                let mut v = a.color_filter_strength;
                if slider(ui, egui::Slider::new(&mut v, 0.0..=1.0).fixed_decimals(2), "").changed() {
                    a.color_filter_strength = v;
                    changed = true;
                }
            });
            row(
                ui,
                "Simulate instead",
                Some("show the deficiency rather than correcting it — for you, not for a player"),
                |ui| {
                    if check(ui, &mut a.simulate_deficiency, "see what they see").changed() {
                        changed = true;
                    }
                },
            );
        }

        row(ui, "Reduced motion", Some("UI transitions snap; your shake should too"), |ui| {
            if check(ui, &mut a.reduced_motion, "less movement").changed() {
                changed = true;
            }
        });
        para(
            ui,
            egui::RichText::new(
                "The engine snaps its own UI transitions. A camera shake your game \
                 drives has to read access.reducedMotion() and skip it — the engine \
                 cannot know which of your motion is the game.",
            )
            .weak()
            .small(),
        );
        ui.add_space(6.0);

        row(ui, "Captions", Some("caption(text) draws nothing while this is off"), |ui| {
            if check(ui, &mut a.captions, "show captions").changed() {
                changed = true;
            }
        });

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        para(
            ui,
            egui::RichText::new(
                "These are the PLAYER's settings, so they belong in the player's save: \
                 read them back with access.* and store them with save.set. See \
                 docs/accessibility.md.",
            )
            .weak()
            .small(),
        );

        if changed {
            out.access = Some(a.clamped());
        }
    }

    // --- Game -----------------------------------------------------------
    fn settings_game(&mut self, ui: &mut egui::Ui, project: &mut floptle_scene::ProjectConfigDoc, out: &mut SettingsOut) {

        row(ui, "Title", Some("names the exported binary and its window"), |ui| {
            let mut t = project.title.clone().unwrap_or_default();
            if ui
                .add_sized([fit(ui, 220.0), 20.0], egui::TextEdit::singleline(&mut t).hint_text("My Game"))
                .changed()
            {
                project.title = (!t.trim().is_empty()).then_some(t);
                out.save_project = true;
            }
        });

        row(
            ui,
            "Cursor in play",
            Some("what a click into the Game view does to the mouse cursor while you play in the \
                  editor. trap hides and holds it, for mouse-look; Escape gives it back. confine \
                  keeps it visible and inside the Game view, for a game aimed or driven by the \
                  cursor. free never takes it. A build never takes the cursor on a click: there \
                  only input.setMouseLocked does"),
            |ui| {
                use floptle_scene::PlayCursorDoc as C;
                let mut m = project.play_cursor_resolved();
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut m, C::Trap, "trap").on_hover_text("hidden and held; Escape frees it");
                    ui.selectable_value(&mut m, C::Confine, "confine")
                        .on_hover_text("visible, kept inside the Game view, read by input.mouse()");
                    ui.selectable_value(&mut m, C::Free, "free").on_hover_text("never taken");
                });
                if m != project.play_cursor_resolved() {
                    project.play_cursor = Some(m);
                    out.save_project = true;
                }
            },
        );

        let stem = |s: &str| {
            std::path::Path::new(s)
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| s.to_string())
        };
        row(ui, "Entry scene", Some("the scene a build boots into"), |ui| {
            let current =
                project.entry_scene.clone().unwrap_or_else(|| "scenes/first.ron".into());
            egui::ComboBox::from_id_salt("entry_scene_pick")
                .width(fit_here(ui, 220.0))
                .selected_text(stem(&current))
                .show_ui(ui, |ui| {
                    for s in self.scene_files {
                        if ui.selectable_label(current == *s, stem(s)).on_hover_text(s).clicked() {
                            project.entry_scene = Some(s.clone());
                            out.save_project = true;
                        }
                    }
                });
        });
        ui.add_space(2.0);
        para(
            ui,
            egui::RichText::new(
                "The editor opens this scene on project load too, so what you see is what ships.",
            )
            .weak()
            .small(),
        );

        row(
            ui,
            "Steam App ID",
            Some("0 = not a Steam build — floptle run --steam falls back to Spacewar (480) for \
                  dev-time testing regardless"),
            |ui| {
                let mut id = project.steam.map(|s| s.app_id).unwrap_or(0);
                if ui
                    .add_sized(
                        [fit(ui, 220.0), 20.0],
                        egui::DragValue::new(&mut id).range(0u32..=u32::MAX).speed(1.0),
                    )
                    .changed()
                {
                    project.steam =
                        (id != 0).then_some(floptle_scene::SteamProjectSettings { app_id: id });
                    out.save_project = true;
                }
            },
        );

        // The name of the folder an exported game keeps its players' data in.
        // Only the characters a folder name takes on every OS reach the field,
        // so what is typed is always what is saved.
        let id_chars = |t: &mut String| t.retain(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        let derived = floptle_scene::data_id_from_title(project.title.as_deref().unwrap_or("game"));
        row(
            ui,
            "Data folder",
            Some("the folder an exported game keeps its players' saves, replays and user:// files \
                  in, per user (%APPDATA%, ~/Library/Application Support, ~/.local/share). A new \
                  build finds the last one's data by this name — change it and every player \
                  starts over. Empty until the first export, which fills it in from the title"),
            |ui| {
                let mut t = project.data_id.clone().unwrap_or_default();
                if ui
                    .add_sized([fit(ui, 220.0), 20.0], egui::TextEdit::singleline(&mut t).hint_text(derived.as_str()))
                    .changed()
                {
                    id_chars(&mut t);
                    project.data_id = floptle_scene::valid_data_id(&t).then_some(t);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Studio",
            Some("optional: the publisher folder the data folder sits in on Windows \
                  (%APPDATA%\\<studio>\\<data folder>). macOS and Linux do not use one"),
            |ui| {
                let mut t = project.studio.clone().unwrap_or_default();
                if ui
                    .add_sized([fit(ui, 220.0), 20.0], egui::TextEdit::singleline(&mut t).hint_text("MyStudio"))
                    .changed()
                {
                    id_chars(&mut t);
                    project.studio = floptle_scene::valid_data_id(&t).then_some(t);
                    out.save_project = true;
                }
            },
        );
        // How the game behaves when its fixed tick gets expensive. Two
        // settings side by side, because they answer the same question for
        // two kinds of cost: a tick dearer than its slice, and one just under
        // it that still compounds.
        row(
            ui,
            "Tick overload",
            Some("what the game does when one fixed tick costs more than the time it \
                  simulates. Slow motion runs one tick a frame, so the game plays slower \
                  and stays responsive; Catch up runs every banked tick and the frame rate \
                  falls as far as it has to. A networked session always catches up"),
            |ui| {
                use floptle_scene::TickOverloadDoc as T;
                let mut v = project.tick_overload;
                egui::ComboBox::from_id_salt("project-tick-overload")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match v {
                        T::SlowMotion => "slow motion",
                        T::CatchUp => "catch up",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut v, T::SlowMotion, "slow motion");
                        ui.selectable_value(&mut v, T::CatchUp, "catch up");
                    });
                if v != project.tick_overload {
                    project.tick_overload = v;
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Catch-up budget",
            Some("the most milliseconds of fixed ticks one frame runs; new projects start at 12, \
                  and 0 runs every banked tick, as projects made before 0.117 do. A tick a \
                  little under its slice still \
                  compounds: two 14 ms ticks make a 30 ms frame, which banks two more. With \
                  a budget, the time that does not fit is dropped, so while the ticks are \
                  expensive the game runs slower than real time instead of falling to a few \
                  frames a second. Frames that dropped ticks count them as ticksDropped in \
                  perf.frames. A networked session ignores it and always catches up"),
            |ui| {
                let mut ms = project.tick_budget_ms.unwrap_or(0.0);
                if ui
                    .add_sized(
                        [fit(ui, 120.0), 20.0],
                        egui::DragValue::new(&mut ms).range(0.0..=250.0).speed(0.5).suffix(" ms"),
                    )
                    .changed()
                {
                    project.tick_budget_ms = (ms > 0.0).then_some(ms);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Script clock",
            Some("which clock scripts read as time and dt. When the catch-up budget or slow \
                  motion drops ticks, the frame clock keeps real time while the physics falls \
                  behind, so a timer kept in time (a flight's timeout, a cooldown, a \
                  controller) runs fast against what it is timing. Simulation makes time and \
                  dt follow the physics, so those timers stay true and run slow against the \
                  wall clock instead. New projects start on simulation; projects made before \
                  it stay on frame. simTime and simDt are the simulation's clock either way"),
            |ui| {
                use floptle_scene::ScriptClockDoc as C;
                let mut v = project.script_clock;
                egui::ComboBox::from_id_salt("project-script-clock")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match v {
                        C::Frame => "frame",
                        C::Simulation => "simulation",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut v, C::Frame, "frame");
                        ui.selectable_value(&mut v, C::Simulation, "simulation");
                    });
                if v != project.script_clock {
                    project.script_clock = v;
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Floating origin distance",
            Some("how far the camera may get from the physics' origin before the origin moves \
                  to it. Physics positions are finest near the origin: 4 km out they move in \
                  steps of about 0.25 mm. Nearer keeps what is near the camera finer, at the \
                  cost of moving the origin more often. A move shifts every body by an exact \
                  whole number of metres, so nothing jumps. 0 is the default, 4,096 m"),
            |ui| {
                let mut m = project.origin_rebase_m.unwrap_or(0.0);
                if ui
                    .add_sized(
                        [fit(ui, 120.0), 20.0],
                        egui::DragValue::new(&mut m).range(0.0..=65_536.0).speed(16.0).suffix(" m"),
                    )
                    .changed()
                {
                    project.origin_rebase_m = (m > 0.0).then_some(m.max(64.0));
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Terrain shape",
            Some("how dug, raised and sculpted ground is drawn. \"natural\": curved ground gets as \
                  many vertices as its curve needs, so a dig is round (flat ground costs nothing \
                  more). \"faceted\": one vertex a voxel, the crisp low-poly look, a dig a polygon \
                  of voxel-long sides. A game can choose at runtime with terrain.setShape"),
            |ui| {
                use floptle_scene::TerrainShapeDoc as T;
                let mut t = project.terrain_shape_resolved();
                egui::ComboBox::from_id_salt("project-terrain-shape")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match t {
                        T::Natural => "natural",
                        T::Faceted => "faceted",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut t, T::Natural, "natural");
                        ui.selectable_value(&mut t, T::Faceted, "faceted");
                    });
                if t != project.terrain_shape_resolved() {
                    project.terrain_shape = Some(t);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Upscale",
            Some("how a render scale below the screen's is brought up to it. \"fsr 1\": AMD's \
                  edge-adaptive upscale, sharpened by contrast, so a frame drawn at two thirds of \
                  the screen reads close to native. \"bilinear\": smooth and lightly sharpened, \
                  as projects made before the setting do it"),
            |ui| {
                use floptle_scene::UpscaleDoc as U;
                let mut u = project.upscale_resolved();
                egui::ComboBox::from_id_salt("project-upscale")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match u {
                        U::Fsr1 => "fsr 1",
                        U::Bilinear => "bilinear",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut u, U::Fsr1, "fsr 1");
                        ui.selectable_value(&mut u, U::Bilinear, "bilinear");
                    });
                if u != project.upscale_resolved() {
                    project.upscale = Some(u);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Volumetric fog",
            Some("how the lit volumetric fog is built. \"grid\": in a grid of cells over the view, \
                  each lit once and read by every pixel, a fraction of the cost and the same \
                  whatever the resolution or the fog's steps; wisps finer than a cell soften. \
                  \"march\": along every pixel's ray, every step lit, as projects made before \
                  the setting draw it"),
            |ui| {
                use floptle_scene::FogMethodDoc as F;
                let mut f = project.fog_method_resolved();
                egui::ComboBox::from_id_salt("project-fog-method")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match f {
                        F::Grid => "grid",
                        F::March => "march",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut f, F::Grid, "grid");
                        ui.selectable_value(&mut f, F::March, "march");
                    });
                if f != project.fog_method_resolved() {
                    project.fog_method = Some(f);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Physical light",
            Some("how brightly the sun and lamps light a Physical material's colour. \"same as \
                  classic\": a white surface facing the sun lights to the sun's colour in both \
                  models, so switching a material to Physical keeps its brightness and adds the \
                  highlight. \"π dimmer\": the strict Lambert term, as projects made before the \
                  setting light it. Highlights and reflections are the same either way"),
            |ui| {
                use floptle_scene::PhysicalLightDoc as P;
                let mut l = project.physical_light_resolved();
                egui::ComboBox::from_id_salt("project-physical-light")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match l {
                        P::Matched => "same as classic",
                        P::PiDimmer => "π dimmer",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut l, P::Matched, "same as classic");
                        ui.selectable_value(&mut l, P::PiDimmer, "π dimmer");
                    });
                if l != project.physical_light_resolved() {
                    project.physical_light = Some(l);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Texture filtering",
            Some("how many samples a smooth (mipmapped) texture takes along ground or water seen \
                  low across. Higher keeps its detail further into the distance instead of \
                  smearing it, for a small cost on the GPU's texture units. 1x is plain \
                  trilinear filtering. Pixel-art and plain smooth textures are not affected. \
                  A game can offer it to players with app.setAnisotropy"),
            |ui| {
                let mut n = project.anisotropy_resolved();
                egui::ComboBox::from_id_salt("project-anisotropy")
                    .width(fit_here(ui, 220.0))
                    .selected_text(format!("{n}x"))
                    .show_ui(ui, |ui| {
                        for level in [1, 2, 4, 8, 16] {
                            ui.selectable_value(&mut n, level, format!("{level}x"));
                        }
                    });
                if n != project.anisotropy_resolved() {
                    project.anisotropy = u8::try_from(n).ok();
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Terrain border",
            Some("how a terrain palette slot meets its neighbours when it is first given a texture. \
                  \"natural\": a 1 m blend that the two slots' heights decide, so sand fills the \
                  cracks between cobbles (uses the slots' height maps). \"soft\": the narrow fade of \
                  one triangle, which is how projects from before this setting drew. Each slot can \
                  still be set on its own in the Terrain tab"),
            |ui| {
                use floptle_scene::TerrainBorderDoc as B;
                let mut b = project.terrain_border_resolved();
                egui::ComboBox::from_id_salt("project-terrain-border")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match b {
                        B::Natural => "natural",
                        B::Soft => "soft",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut b, B::Natural, "natural");
                        ui.selectable_value(&mut b, B::Soft, "soft");
                    });
                if b != project.terrain_border_resolved() {
                    project.terrain_border = Some(b);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Wheel friction",
            Some("how a wheel joint's wheel grips. \"once\": its tyre grips by its friction times \
                  how hard the ground presses on it, so a wheel of friction 0.6 drives at up to \
                  0.6 g. \"classic\": its contact with the ground grips as well, about twice \
                  as hard, which is how every wheel drove before this setting. Changing it \
                  changes how your vehicles handle; retune their tyres' friction and motors"),
            |ui| {
                use floptle_scene::WheelFrictionDoc as W;
                let mut w = project.wheel_friction_resolved();
                egui::ComboBox::from_id_salt("project-wheel-friction")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match w {
                        W::Single => "once",
                        W::Classic => "classic (twice)",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut w, W::Single, "once");
                        ui.selectable_value(&mut w, W::Classic, "classic (twice)");
                    });
                if w != project.wheel_friction_resolved() {
                    project.wheel_friction = Some(w);
                    out.save_project = true;
                }
            },
        );
    }

    // --- Rendering ------------------------------------------------------
    fn settings_scripting(&mut self, ui: &mut egui::Ui, project: &mut floptle_scene::ProjectConfigDoc, out: &mut SettingsOut) {
        // A home of its own, rather than under Rendering, whose blurb is about
        // how scenes draw. Anything else about how scripts run (which VM, hot
        // reload) belongs here too.
        row(
            ui,
            "Script vec3",
            Some(
                "what a `vec3` is made of in this project's scripts. `exact` is 64-bit and \
                 can be changed in place — every project made before this setting existed is \
                 pinned to it, and stays that way until you change it here. `fast` is the \
                 VM's own 32-bit vector: it costs nothing to make and nothing to collect, \
                 but it cannot be assigned into (`v = v:withY(0)` instead of `v.y = 0`) and \
                 it stops resolving a centimetre past ~131000 units from the origin. How much \
                 it saves depends on how much of a frame's allocation is vectors — on one \
                 shipped game that was 2% — so `floptle run --alloc` first, which says what \
                 each script allocates; `floptle lint --vec3` lists what a project would \
                 have to change",
            ),
            |ui| {
                use floptle_scene::ScriptVec3Doc as V;
                let mut v = project.script_vec3_resolved();
                egui::ComboBox::from_id_salt("project-script-vec3")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match v {
                        V::Exact => "exact",
                        V::Fast => "fast",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut v, V::Exact, "exact").on_hover_text(
                            "64-bit, mutable — today's vector, and what every existing \
                             project uses. Choose it for a world bigger than ~131000 units, \
                             or one that keeps real distances in script",
                        );
                        ui.selectable_value(&mut v, V::Fast, "fast").on_hover_text(
                            "32-bit, immutable, no allocation. For a game that lives near \
                             its origin — and `floptle run --alloc` says how much of a frame \
                             is vectors before you expect a speed-up. Run `floptle lint \
                             --vec3` before switching an existing project",
                        );
                    });
                if Some(v) != project.script_vec3 {
                    project.script_vec3 = Some(v);
                    out.save_project = true;
                }
                // Said in the row rather than in a toast that goes away: a Lua
                // state picks its backing when it is built, so this lands on
                // the next Play. A setting that appears to do nothing while you
                // are looking at it is one somebody clicks twice.
                ui.weak("takes effect on the next Play");
            },
        );
        row(
            ui,
            "Screen draw order",
            Some("how draw.rect, draw.circle and draw.text stack within a frame. \"call order\": \
                  in the order the script makes them, so a panel drawn after a label covers it. \
                  \"text on top\": every text over every shape, whatever the order, which is how \
                  projects from before this setting drew"),
            |ui| {
                use floptle_scene::ScreenDrawOrderDoc as D;
                let mut d = project.screen_draw_order_resolved();
                egui::ComboBox::from_id_salt("project-screen-draw-order")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match d {
                        D::CallOrder => "call order",
                        D::TextOnTop => "text on top",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut d, D::CallOrder, "call order");
                        ui.selectable_value(&mut d, D::TextOnTop, "text on top");
                    });
                if d != project.screen_draw_order_resolved() {
                    project.screen_draw_order = Some(d);
                    out.save_project = true;
                }
            },
        );
    }

    fn settings_rendering(&mut self, ui: &mut egui::Ui, project: &mut floptle_scene::ProjectConfigDoc, out: &mut SettingsOut) {

        // Frame pacing, above the look settings: it is the one here that can
        // make the engine appear slow when it is not.
        row(
            ui,
            "Frame pacing",
            Some(
                "how finished frames reach the display. Smooth is classic vsync and the right \
                 default — but on some machines vsync presents at a FRACTION of the refresh \
                 rate, and a scene that costs 8 ms sits at 20 fps looking like an engine \
                 problem. If the frame rate is pinned to a round number no matter what is in \
                 the scene, that is this",
            ),
            |ui| {
                use floptle_scene::VsyncDoc as V;
                let mut v = project.vsync;
                egui::ComboBox::from_id_salt("project-vsync")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match v {
                        V::On => "smooth (vsync)",
                        V::Adaptive => "uncapped, no tearing",
                        V::Off => "uncapped",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut v, V::On, "smooth (vsync)")
                            .on_hover_text(
                                "every frame shown, in order, at the display's cadence — what \
                                 the simulation sampled matches what reaches the glass",
                            );
                        ui.selectable_value(&mut v, V::Adaptive, "uncapped, no tearing")
                            .on_hover_text(
                                "render freely; the display takes the newest frame each \
                                 refresh. No cap and no tearing, but movement can judder, \
                                 because the frames shown sampled the world at moments \
                                 unrelated to when they appear",
                            );
                        ui.selectable_value(&mut v, V::Off, "uncapped")
                            .on_hover_text(
                                "present the instant a frame is ready, tearing and all. The \
                                 setting for the question 'how expensive is this frame really'",
                            );
                    });
                if v != project.vsync {
                    project.vsync = v;
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Reflection detail",
            Some(
                "how much detail a ◍ Reflection Probe's capture keeps. A probe's picture spans a \
                 whole turn across its width, so this IS the finest thing a mirror in that room \
                 can show — below it no roughness setting helps, and a polished surface reads as \
                 frosted however it is authored. The cost is paid when a probe captures, not \
                 every frame: standing still, all four cost the same",
            ),
            |ui| {
                use floptle_scene::ProbeDetailDoc as D;
                let mut d = project.probe_detail;
                egui::ComboBox::from_id_salt("project-probe-detail")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match d {
                        D::Low => "low",
                        D::Medium => "medium",
                        D::High => "high",
                        D::Ultra => "ultra",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut d, D::Low, "low").on_hover_text(
                            "for projects where a probe is a hint of colour in a reflection \
                             rather than something anybody looks into",
                        );
                        ui.selectable_value(&mut d, D::Medium, "medium")
                            .on_hover_text("a reflected room reads as a room");
                        ui.selectable_value(&mut d, D::High, "high").on_hover_text(
                            "the default — a mirror can show a doorway as a doorway",
                        );
                        ui.selectable_value(&mut d, D::Ultra, "ultra").on_hover_text(
                            "for a hero mirror. Sixteen times high's capture cost and 22 MB \
                             across the four probe slots",
                        );
                    });
                if d != project.probe_detail {
                    project.probe_detail = d;
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Model textures",
            Some(
                "how the textures inside every imported model are filtered. \"As each file says\" \
                 follows each texture's own sampler — Blender writes smooth unless an image is set \
                 to Closest — and draws crisp where the file says nothing. A model's own choice in \
                 its Inspector wins over this. A project made before 0.117 starts on \"always \
                 crisp\", which is how every model drew then",
            ),
            |ui| {
                use floptle_scene::ModelTextureFilterDoc as F;
                let mut f = project.model_texture_filter_resolved();
                egui::ComboBox::from_id_salt("project-model-filter")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match f {
                        F::AsFile => "as each file says",
                        F::Crisp => "always crisp",
                        F::Smooth => "always smooth",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut f, F::AsFile, "as each file says")
                            .on_hover_text("each texture as its model file filters it");
                        ui.selectable_value(&mut f, F::Crisp, "always crisp")
                            .on_hover_text("nearest-neighbour everywhere: pixel art, and every model before 0.117");
                        ui.selectable_value(&mut f, F::Smooth, "always smooth")
                            .on_hover_text("smooth, with mipmaps, everywhere");
                    });
                if f != project.model_texture_filter_resolved() {
                    project.model_texture_filter = Some(f);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Imported materials",
            Some(
                "how imported models' own materials are drawn. \"As each file says\" draws \
                 metallic and roughness with or without a map, the alpha mode (opaque, alpha clip \
                 at its own threshold, blend), backface culling and the texture's tiling and \
                 offset. \"Classic (0.116)\" keeps the rules a project made before 0.117 was \
                 drawn by: physical shading only with a metallic-roughness map, every picture \
                 cut out at half alpha, both sides of every face, no texture transform",
            ),
            |ui| {
                use floptle_scene::ImportedMaterialsDoc as M;
                let mut m = project.imported_materials_resolved();
                egui::ComboBox::from_id_salt("project-imported-materials")
                    .width(fit_here(ui, 220.0))
                    .selected_text(match m {
                        M::AsFile => "as each file says",
                        M::Classic => "classic (0.116)",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut m, M::AsFile, "as each file says");
                        ui.selectable_value(&mut m, M::Classic, "classic (0.116)");
                    });
                if m != project.imported_materials_resolved() {
                    project.imported_materials = Some(m);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "Terrain layer size",
            Some("the texels a side each terrain palette layer is kept at. Bigger keeps a \
                  photographed ground sharp at the player's feet; each step takes four times \
                  the memory (about 11, 43 and 171 MiB for all 32 layers)"),
            |ui| {
                let mut size = floptle_render::terrain_layer_size(project.terrain_layer_size);
                egui::ComboBox::from_id_salt("project-terrain-layer-size")
                    .width(fit_here(ui, 220.0))
                    .selected_text(format!("{size} texels"))
                    .show_ui(ui, |ui| {
                        for s in floptle_render::TERRAIN_LAYER_SIZES {
                            ui.selectable_value(&mut size, s, format!("{s} texels"));
                        }
                    });
                // Against the size it rounds to, so opening the screen never
                // rewrites a hand-written number.
                if size != floptle_render::terrain_layer_size(project.terrain_layer_size) {
                    project.terrain_layer_size = size;
                    out.save_project = true;
                }
            },
        );
        ui.add_enabled_ui(!project.retro, |ui| {
            row(
                ui,
                "Render scale",
                Some("the fraction of the window the 3D scene renders at, upscaled smoothly; the \
                      game's UI stays sharp. The setting that rescues a weak GPU — a game's own \
                      Video menu sets it with app.setRenderScale"),
                |ui| {
                    out.save_project |= slider(
                        ui,
                        egui::Slider::new(&mut project.render_scale, floptle_scene::RENDER_SCALE_MIN..=1.0)
                            .fixed_decimals(2),
                        "",
                    )
                    .changed();
                },
            );
        });
        ui.add_enabled_ui(!project.retro, |ui| {
            row(
                ui,
                "Anti-aliasing",
                Some("smooths the stair-steps along edges, the leaves of cutout trees included. \
                      FXAA is one pass over the finished picture: cheap, on every platform, and \
                      softens fine texture a little. Retro mode keeps its pixels. A game's own \
                      Video menu sets it with app.setAntialias"),
                |ui| {
                    use floptle_scene::AntialiasDoc as A;
                    let mut a = project.antialias_resolved();
                    egui::ComboBox::from_id_salt("project-antialias")
                        .width(fit_here(ui, 220.0))
                        .selected_text(match a {
                            A::Off => "off",
                            A::Fxaa => "FXAA",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut a, A::Fxaa, "FXAA");
                            ui.selectable_value(&mut a, A::Off, "off");
                        });
                    if a != project.antialias_resolved() {
                        project.antialias = Some(a);
                        out.save_project = true;
                    }
                },
            );
        });
        row(
            ui,
            "Glass",
            Some("how glass bends what is behind it, for every material left on \"project setting\". \
                  auto reads each surface's shape: flat glass (windows, partitions, a tabletop) \
                  shows straight through, curved glass is a lens as strong as its thickness \
                  says, so beakers stay clear and a solid ball turns the room upside down. \
                  thin makes all glass a sheet; solid bends once and stays bent, as glass did \
                  before this setting. A material's own choice in the Inspector wins"),
            |ui| {
                use floptle_core::Refraction as R;
                let mut g = project.glass_refraction_resolved();
                egui::ComboBox::from_id_salt("project-glass")
                    .width(fit_here(ui, 220.0))
                    .selected_text(g.as_str())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut g, R::Auto, "auto")
                            .on_hover_text("from each surface's shape: flat is clear, curved is a lens");
                        ui.selectable_value(&mut g, R::Thin, "thin").on_hover_text("all glass is a sheet");
                        ui.selectable_value(&mut g, R::Solid, "solid")
                            .on_hover_text("bends once and stays bent: glass before this setting");
                    });
                if g != project.glass_refraction_resolved() {
                    project.glass_refraction = Some(floptle_scene::RefractionDoc::from_refraction(g));
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "2D shadows",
            Some("whether a 2D caster stops light by its alpha: a 30%-opaque curtain or pane lets \
                  70% of a light through, and art under 5% never casts. Off, every caster stops \
                  light fully wherever it is drawn, as 2D casters did before this setting. New \
                  projects start with it on"),
            |ui| {
                let mut on = project.translucent_shadows_2d_resolved();
                if check(ui, &mut on, "translucent casters let light through").changed() {
                    project.translucent_shadows_2d = Some(on);
                    out.save_project = true;
                }
            },
        );
        row(
            ui,
            "2D light shapes",
            Some("whether a 2D light shines from its shape: a rect, disk, sphere or tube lights from \
                  its whole area, and a caster shades from the nearest part of it. Off, every 2D \
                  light shines from its centre, as 2D lights did before this setting. A light \
                  that follows the sun always uses its shape. New projects start with it on"),
            |ui| {
                let mut on = project.area_lights_2d_resolved();
                if check(ui, &mut on, "2D lights shine from their shape").changed() {
                    project.area_lights_2d = Some(on);
                    out.save_project = true;
                }
            },
        );
        row(ui, "Retro", Some("render at a low resolution and upscale"), |ui| {
            out.save_project |= check(ui, &mut project.retro, "pixelization").changed();
        });
        ui.add_enabled_ui(project.retro, |ui| {
            row(ui, "Pixel rows", Some("vertical resolution before the upscale"), |ui| {
                out.save_project |=
                    slider(ui, egui::Slider::new(&mut project.retro_height, 80u32..=1080), "")
                        .changed();
            });
            row(
                ui,
                "Pixel columns",
                Some("horizontal resolution — 0 follows the window, so the amount of world on \
                      screen changes with it"),
                |ui| {
                    out.save_project |= ui
                        .add_sized(
                            [fit(ui, 220.0), 20.0],
                            egui::DragValue::new(&mut project.retro_width)
                                .range(0u32..=1920)
                                .speed(1.0),
                        )
                        .changed();
                    if project.retro_width == 0 {
                        para(ui, egui::RichText::new("from the window").weak().small());
                    }
                },
            );
            row(
                ui,
                "Whole pixels",
                Some("upscale by a whole number and letterbox the rest, so every pixel is the \
                      same size at every window size"),
                |ui| {
                    out.save_project |=
                        check(ui, &mut project.retro_integer_scale, "integer scale").changed();
                },
            );
        });
        ui.add_space(8.0);
        ui.label(egui::RichText::new("Era artefacts").strong());
        para(
            ui,
            egui::RichText::new(
                "The hardware limits of the PS1/N64 era, asked for once for the whole project \
                 instead of on every material. A material can still dial in its own, or opt out \
                 of all of this in its Retro artefacts section. Surfaces only — SDF matter and \
                 terrain are raymarched and have no vertices to snap.",
            )
            .weak()
            .small(),
        );
        // Named strengths first, the number second. The number alone is a bad
        // control here: it counts grid steps, so bigger is subtler, and the
        // value that reads as authentic depends on the project's own pixel
        // resolution rather than on taste. Anyone reaching for "make my game
        // look like that" and dragging a 0–512 slider lands somewhere far too
        // coarse on the first try.
        let presets = project.retro_jitter_presets();
        row(
            ui,
            "Vertex jitter",
            Some("snap every surface's vertices to a screen grid — the era's integer vertex \
                  coordinates. These are measured against THIS project's pixel resolution, so \
                  they mean the same thing whatever you render at.\n\nThe wobble is MOTION: a \
                  still camera on a still object lands in the same cell every frame and holds \
                  perfectly still, which is exactly what the hardware did. Move something to \
                  see it."),
            |ui| {
                // A segmented strip, so four presets shrink together and then
                // wrap together rather than the last one leaving the panel.
                //
                // Float comparison is exact on purpose: these are the values the
                // buttons write, so a highlighted chip means the setting is that
                // preset and not near it.
                let hovers: Vec<String> = presets
                    .iter()
                    .map(|(_, steps, what)| {
                        if *steps > 0.0 {
                            format!("{what}\n\n(grid steps: {steps:.0})")
                        } else {
                            what.to_string()
                        }
                    })
                    .collect();
                let chips: Vec<crate::responsive::Chip<'_>> = presets
                    .iter()
                    .zip(&hovers)
                    .map(|((name, steps, _), hover)| {
                        crate::responsive::Chip::mode(name, hover, project.retro_jitter == *steps)
                    })
                    .collect();
                if let Some(i) = crate::responsive::strip(ui, &chips) {
                    let (_, steps, _) = presets[i];
                    if project.retro_jitter != steps {
                        project.retro_jitter = steps;
                        out.save_project = true;
                    }
                }
            },
        );
        if project.retro_jitter > 0.0 {
            row(
                ui,
                "…grid steps",
                Some("the same setting as a number, for anything between the presets. HIGHER is \
                      finer and subtler; lower is coarser. Changing the pixel rows above moves \
                      what each preset means, but never touches a number you set here."),
                |ui| {
                    out.save_project |= ui
                        .add_sized(
                            [fit(ui, 220.0), 20.0],
                            egui::Slider::new(&mut project.retro_jitter, 20.0..=512.0)
                                .step_by(1.0),
                        )
                        .changed();
                },
            );
        }
        row(
            ui,
            "Affine textures",
            Some("skip the perspective divide when interpolating UVs — the era's warping, \
                  swimming textures on big surfaces near the camera"),
            |ui| {
                out.save_project |=
                    check(ui, &mut project.retro_affine_uv, "warp near the camera").changed();
            },
        );
        row(
            ui,
            "Vertex lighting",
            Some("light per vertex and interpolate, instead of per pixel — the faceted Gouraud \
                  look. Normal maps are ignored while this is on."),
            |ui| {
                out.save_project |=
                    check(ui, &mut project.retro_vertex_lit, "Gouraud shading").changed();
            },
        );
        row(
            ui,
            "Screen-door alpha",
            Some("draw partial opacity as a dither of opaque pixels instead of blending — the \
                  era's transparency, which needs no sorting"),
            |ui| {
                out.save_project |= ui
                    .checkbox(&mut project.retro_dither_alpha, "dither instead of blend")
                    .changed();
            },
        );

        ui.add_space(8.0);
        row(ui, "Matter", Some("the SDF raymarched geometry pass"), |ui| {
            out.save_project |= check(ui, &mut project.matter, "SDF matter").changed();
        });

        ui.add_space(10.0);
        para(
            ui,
            egui::RichText::new(
                "Post-processing (bloom, vignette, ambient occlusion) is per-scene: select the \
                 Post Processing node in the Hierarchy.",
            )
            .weak()
            .small(),
        );

    }

    // --- Layers ---------------------------------------------------------
    fn settings_layers(&mut self, ui: &mut egui::Ui, project: &mut floptle_scene::ProjectConfigDoc, out: &mut SettingsOut) {

        ui.label(
            egui::RichText::new(
                "Nodes pick a layer in the Inspector; scripts read node.layer and filter \
                 raycasts by name. \"Default\" always exists.",
            )
            .weak()
            .small(),
        );
        ui.add_space(8.0);

        // Sorting layers live here too, and are a separate list.
        // A 2D scene routinely wants a Background that collides with nothing and
        // a Player that does, both sorting independently of either fact; sharing
        // one list would mean every new draw order invents a physics layer.
        ui.collapsing("UI font", |ui| {
            ui.label(
                egui::RichText::new(
                    "The .ttf/.otf/.ttc or BMFont .fnt every string uses when nothing names a font — draw.text, \
                     a ui.make label, an element whose style sets none. Project-relative \
                     (fonts/Pixel.ttf). Leave it blank for the built-in font.",
                )
                .weak()
                .small(),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.set_min_height(22.0);
                let resp = ui.add_sized(
                    [280.0, 20.0],
                    egui::TextEdit::singleline(&mut project.ui_font)
                        .hint_text("fonts/YourFont.ttf"),
                );
                if resp.lost_focus() && resp.changed() {
                    out.save_project = true;
                }
                if !project.ui_font.is_empty() && ui.button("✖").on_hover_text("back to the built-in font").clicked() {
                    project.ui_font.clear();
                    out.save_project = true;
                }
            });
            ui.small(
                egui::RichText::new(
                    "If your UI is a pixel font, set this. Otherwise every string a script \
                     draws comes out in the built-in one — which reads as bad letter \
                     spacing rather than as the wrong typeface, because a layout built on \
                     a monospace grid is being drawn proportionally.",
                )
                .weak(),
            );
        });
        ui.add_space(8.0);

        ui.collapsing(crate::responsive::header_text(ui, "Sorting layers (2D draw order)"), |ui| {
            ui.label(
                egui::RichText::new(
                    "Back to front: the last one draws in front of everything above it. A \
                     node picks one in the Inspector, with an order inside it. \"Default\" \
                     always exists and is first.",
                )
                .weak()
                .small(),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.set_min_height(22.0);
                ui.add_sized([fit(ui, 200.0), 20.0], egui::Label::new(egui::RichText::new("Default").weak()));
                ui.small("always first");
            });
            // An explicit action rather than an integer encoding a swap: the
            // encoded version tripped clippy and, more to the point, nobody
            // reading it could tell a "move up" from a "remove index 3".
            enum SortEdit {
                Up(usize),
                Down(usize),
                Remove(usize),
            }
            let mut edit: Option<SortEdit> = None;
            let n = project.sorting_layers.len();
            // By index: each row's closure borrows `project` mutably for its
            // text box, and the reorder and remove buttons need the index to
            // queue an edit.
            #[allow(clippy::needless_range_loop)]
            for i in 0..n {
                ui.horizontal(|ui| {
                    ui.set_min_height(22.0);
                    ui.add_sized([fit(ui, 200.0), 20.0], egui::TextEdit::singleline(&mut project.sorting_layers[i]));
                    // Reordering is the whole point of the list, so it is two
                    // buttons rather than a drag nobody discovers.
                    if ui.add_enabled(i > 0, egui::Button::new("▲")).on_hover_text("further back").clicked() {
                        edit = Some(SortEdit::Up(i));
                    }
                    if ui.add_enabled(i + 1 < n, egui::Button::new("▼")).on_hover_text("further front").clicked() {
                        edit = Some(SortEdit::Down(i));
                    }
                    if ui.button("✖").on_hover_text("remove — nodes naming it draw in FRONT until repointed").clicked() {
                        edit = Some(SortEdit::Remove(i));
                    }
                });
            }
            match edit {
                Some(SortEdit::Up(i)) => {
                    project.sorting_layers.swap(i, i - 1);
                    out.save_project = true;
                }
                Some(SortEdit::Down(i)) => {
                    project.sorting_layers.swap(i, i + 1);
                    out.save_project = true;
                }
                Some(SortEdit::Remove(i)) => {
                    project.sorting_layers.remove(i);
                    out.save_project = true;
                }
                None => {}
            }
            if ui.button("✚ Add sorting layer").clicked() {
                project.sorting_layers.push(format!("Layer {}", project.sorting_layers.len() + 1));
                out.save_project = true;
            }
        });
        ui.add_space(8.0);

        let mut remove_idx: Option<usize> = None;
        for i in 0..project.layers.len() {
            ui.horizontal(|ui| {
                ui.set_min_height(24.0);
                let before = project.layers[i].clone();
                let resp = ui.add_sized(
                    [fit(ui, 200.0), 20.0],
                    egui::TextEdit::singleline(&mut project.layers[i]),
                );
                if resp.changed() {
                    let after = project.layers[i].clone();
                    // The rename follows through: exception pairs here, the open
                    // scene's nodes below (per keystroke, so they never detach
                    // mid-edit). Other scene files keep the old name and warn at Play.
                    for (a, b) in project.no_collide.iter_mut() {
                        if *a == before {
                            *a = after.clone();
                        }
                        if *b == before {
                            *b = after.clone();
                        }
                    }
                    out.rename_layer = Some((before, after));
                    out.save_project = true;
                }
                // Removal is destructive and not undoable, so it's two clicks.
                let arm_id = egui::Id::new("layer-delete-armed");
                let armed: Option<usize> = ui.ctx().data(|d| d.get_temp(arm_id)).flatten();
                if armed == Some(i) {
                    ui.label(egui::RichText::new("delete?").weak());
                    if ui
                        .small_button("✔")
                        .on_hover_text(
                            "yes, remove it — nodes still naming it act as Default (and warn at Play)",
                        )
                        .clicked()
                    {
                        remove_idx = Some(i);
                        ui.ctx().data_mut(|d| d.insert_temp(arm_id, None::<usize>));
                    }
                    if ui.small_button("✖").clicked() {
                        ui.ctx().data_mut(|d| d.insert_temp(arm_id, None::<usize>));
                    }
                } else if ui
                    .small_button(icons::REMOVE)
                    .on_hover_text("remove this layer (asks to confirm)")
                    .clicked()
                {
                    ui.ctx().data_mut(|d| d.insert_temp(arm_id, Some(i)));
                }
            });
        }
        if let Some(i) = remove_idx {
            let name = project.layers.remove(i);
            project.no_collide.retain(|(a, b)| *a != name && *b != name);
            out.save_project = true;
        }

        let resolved = project.build_layers();
        let full = resolved.names.len() >= floptle_core::layers::MAX_LAYERS;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let resp = ui.add_sized(
                [fit(ui, 200.0), 20.0],
                egui::TextEdit::singleline(&mut *self.layer_new).hint_text("new layer…"),
            );
            let commit = (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                || ui.small_button(icons::ADD).clicked();
            if commit && !self.layer_new.trim().is_empty() {
                let name = self.layer_new.trim().to_string();
                if !full && resolved.index_of(&name).is_none() {
                    project.layers.push(name);
                    out.save_project = true;
                }
                self.layer_new.clear();
            }
            if full {
                ui.label(egui::RichText::new("32-layer max").weak());
            }
        });

        // The collision matrix.
        let resolved = project.build_layers();
        if resolved.names.len() > 1 {
            ui.add_space(12.0);
            ui.label(egui::RichText::new("Collision matrix").strong());
            crate::responsive::para(
                ui,
                egui::RichText::new(
                    "An unchecked pair passes through each other. Unfiltered rays still hit \
                     everything — rays only filter when a script asks.",
                )
                .weak()
                .small(),
            );
            ui.add_space(6.0);
            // **The matrix scrolls sideways rather than shrinking.** It is one
            // checkbox per layer pair, so its width is decided by the project and
            // not by the panel: sixteen layers cannot be made to fit a docked
            // Settings pane, and squeezing them would put two adjacent
            // checkboxes under one click. Scrolling keeps every pair reachable
            // and every row label legible, which is the pair of properties that
            // matters. Inset by a couple of pixels so the scrollbar sits inside
            // the panel rather than on its border.
            let matrix_w = (crate::responsive::usable_width(ui) - 2.0).max(1.0);
            egui::ScrollArea::horizontal()
                .id_salt("layer_matrix_scroll")
                .max_width(matrix_w)
                .show(ui, |ui| {
                    egui::Grid::new("layer_matrix").spacing([6.0, 4.0]).show(ui, |ui| {
                        ui.label("");
                        for (j, name) in resolved.names.iter().enumerate() {
                            ui.label(egui::RichText::new(format!("{j}")).weak()).on_hover_text(name);
                        }
                        ui.end_row();
                        for (i, a) in resolved.names.iter().enumerate() {
                            ui.label(format!("{i}  {a}"));
                            for (j, b) in resolved.names.iter().enumerate() {
                                if j < i {
                                    ui.label("");
                                    continue;
                                }
                                let mut on = resolved.collides(i as u8, j as u8);
                                if check(ui, &mut on, "").on_hover_text(format!("{a} × {b}")).changed() {
                                    if on {
                                        project.no_collide.retain(|(x, y)| {
                                            !((x == a && y == b) || (x == b && y == a))
                                        });
                                    } else {
                                        project.no_collide.push((a.clone(), b.clone()));
                                    }
                                    out.save_project = true;
                                }
                            }
                            ui.end_row();
                        }
                    });
                });
        }

    }

    // --- Input ----------------------------------------------------------
    fn settings_input(&mut self, ui: &mut egui::Ui, query: &str, out: &mut SettingsOut) {
        out.input = crate::input_ui::input_section(
            ui,
            self.input_map,
            self.input_pending,
            self.input_scan,
            self.input_test,
            self.pad_names,
            self.input_ui,
            self.input_capture,
            query,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **The menu path the website sends people to has to exist**.
    ///
    /// fopull.com ends its registration flow with "paste it into Floptle:
    /// Project settings ⏵ Networked ⏵ Game key", and before this card there was
    /// no Networked section and no Game key field — the key could only be set
    /// by hand-editing `project.ron`, which is the one thing that was ruled out. So
    /// every developer who registered a game arrived at a menu that was not
    /// there.
    ///
    /// This asserts the two words in that sentence, because they are a contract
    /// with a web page nobody editing this file can see. If the section is ever
    /// renamed, the site has to be told in the same breath.
    #[test]
    fn the_settings_path_the_website_names_exists() {
        let networked = SettingsSection::ALL
            .iter()
            .find(|s| s.title() == "Networked")
            .expect("the website tells developers to open Project settings ⏵ Networked");
        // Findable by search as well as by eye: "game key" is what somebody
        // types, and it is not in the section's title.
        assert!(
            matches("game key", networked.keywords()),
            "searching the settings for `game key` must find it"
        );
        assert!(matches("cloud", networked.keywords()));
        // The blurb must not read like a paywall on multiplayer, which would be
        // untrue: a direct connection and a self-hosted relay need none of it.
        let blurb = networked.blurb().to_lowercase();
        assert!(
            blurb.contains("needs nothing here") || blurb.contains("without an account"),
            "the section must say multiplayer works without it: {blurb}"
        );
    }

    /// **Every section must survive a thin dock.** ⚙ Settings is the widest
    /// panel in the editor — a layer matrix, a rebind table and a page of
    /// checkboxes — so it is the one most likely to put a control past the
    /// border, and the one where doing so is least visible (the section you
    /// broke may not be the section you are looking at).
    ///
    /// Driven per section, because they share almost no layout.
    ///
    /// **With content in every one of them.** This used to drive Input with a
    /// bare `InputMap::default()` — no actions, no axes, no rebind table — so
    /// the section with the widest layout in the panel contributed one heading
    /// and a button, and the guard passed on a page that was empty. Same for the
    /// project's own lists: a layer matrix with no layers is a caption. A guard
    /// that is green because its fixture is empty reports on a panel nobody is
    /// looking at, and this one was hiding a real overflow in the collision
    /// matrix.
    #[test]
    fn every_section_fits_however_thin_the_dock_gets() {
        for section in SettingsSection::ALL {
            // Long names on purpose: a name that fits at every width proves
            // nothing about a panel whose job is to shrink one that does not.
            let names = |xs: [&str; 5]| xs.iter().map(|s| s.to_string()).collect();
            let mut project = floptle_scene::ProjectConfigDoc {
                layers: names(["Default", "Player", "Enemy", "Projectile", "TransparentFX"]),
                sorting_layers: names([
                    "Background",
                    "Terrain",
                    "Characters",
                    "Foreground",
                    "UI",
                ]),
                ..Default::default()
            };
            let mut layer_new = String::new();
            let mut section = *section;
            let mut search = String::new();
            let mut input_map = floptle_input::InputMap::starter();
            input_map.actions.push(floptle_input::Action::new("InteractWithTheThingInFront"));
            let scan = crate::input_scan::InputScan::default();
            let test = floptle_input::ActionState::default();
            let pads: [Option<String>; 0] = [];
            crate::responsive::tests::assert_fits(
                &format!("⚙ Settings ▸ {section:?}"),
                |ui| {
                    SettingsCtx {
                        scene_files: &[],
                        layer_new: &mut layer_new,
                        section: &mut section,
                        search: &mut search,
                        input_map: &input_map,
                        input_pending: None,
                        input_scan: &scan,
                        input_test: &test,
                        pad_names: &pads,
                        input_ui: &mut Default::default(),
                        input_capture: None,
                        access: Default::default(),
                    shipping: false,
                    }
                    .ui(ui, &mut project);
                },
            );
        }
    }

    #[test]
    fn search_is_case_insensitive_and_empty_matches_all() {
        assert!(matches("", "anything"));
        assert!(matches("GAMEPAD", "keyboard gamepad pad"));
        assert!(matches("pad", "GAMEPAD"));
        assert!(!matches("zzz", "keyboard gamepad"));
    }

    /// Searching for the words people actually type must land on a section —
    /// a search box that finds nothing is worse than no search box.
    #[test]
    fn common_searches_find_their_section() {
        let find = |q: &str| {
            SettingsSection::ALL.iter().copied().find(|s| {
                matches(q, s.title()) || matches(q, s.blurb()) || matches(q, s.keywords())
            })
        };
        for (q, want) in [
            ("gamepad", SettingsSection::Input),
            ("controller", SettingsSection::Input),
            ("rebind", SettingsSection::Input),
            ("deadzone", SettingsSection::Input),
            ("jump", SettingsSection::Input),
            ("retro", SettingsSection::Rendering),
            ("pixel", SettingsSection::Rendering),
            ("vec3", SettingsSection::Scripting),
            ("lua", SettingsSection::Scripting),
            ("script", SettingsSection::Scripting),
            ("collision", SettingsSection::Layers),
            ("raycast", SettingsSection::Layers),
            ("title", SettingsSection::Game),
            ("entry", SettingsSection::Game),
        ] {
            assert_eq!(find(q), Some(want), "searching {q:?}");
        }
    }

    /// Render every section headlessly.
    ///
    /// UI code has failure modes the type system won't catch — a duplicate
    /// widget id, an out-of-range index, an `unwrap` on an empty list — and
    /// they only show up when the panel is actually drawn. This draws all of
    /// them, twice (egui needs a second frame for anything that reads last
    /// frame's state), against a map that exercises the awkward cases:
    /// unbound entries, a script referencing something undefined, and a live
    /// tester with no pad connected.
    #[test]
    fn every_section_renders_without_panicking() {
        let ctx = crate::icons::test_context();
        let mut project = floptle_scene::ProjectConfigDoc::ps1();
        project.layers = vec!["Ground".into(), "Ghosts".into()];
        project.no_collide = vec![("Ground".into(), "Ghosts".into())];

        let mut map = floptle_input::InputMap::starter();
        // An action with nothing bound — the case the UI must call out rather
        // than silently draw as normal.
        map.actions.push(floptle_input::Action::new("Unbound"));

        let scan = crate::input_scan::InputScan::default();
        let test_state = floptle_input::ActionState::default();
        let pad_names: Vec<Option<String>> = vec![None; 4];
        let scene_files = vec!["scenes/first.ron".to_string()];

        for section in SettingsSection::ALL.iter().copied() {
            for search in ["", "jump", "zzz-no-match"] {
                let mut layer_new = String::new();
                let mut sec = section;
                let mut query = search.to_string();
                // Two frames: the first lays out, the second reads back state.
                for _ in 0..2 {
                    let _ = ctx.run_ui(crate::icons::test_input(), |ui| {
                        let mut cx = SettingsCtx {
                            scene_files: &scene_files,
                            layer_new: &mut layer_new,
                            section: &mut sec,
                            search: &mut query,
                            input_map: &map,
                            input_pending: None,
                            input_scan: &scan,
                            input_test: &test_state,
                            pad_names: &pad_names,
                            input_ui: &mut Default::default(),
                            input_capture: None,
                            access: Default::default(),
                    shipping: false,
                        };
                        let _ = cx.ui(ui, &mut project);
                    });
                }
            }
        }
    }

    /// Collect every string egui painted this frame.
    ///
    /// egui reports a duplicate widget id by painting an error over the
    /// offending widget rather than logging it, so reading the paint list is
    /// how a test can see one.
    fn painted_text(output: &egui::FullOutput) -> String {
        fn walk(shape: &egui::epaint::Shape, out: &mut String) {
            match shape {
                egui::epaint::Shape::Text(t) => {
                    out.push_str(t.galley.text());
                    out.push('\n');
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = String::new();
        for cs in &output.shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    /// The Input section actually draws its rows.
    ///
    /// Note on what this does *not* cover: the popup bug (binding menus and the
    /// Socd dropdown snapping shut on click) was an egui **widget-id
    /// collision** — every action row built its picker from the same label, so
    /// all the rows' menus shared one id and fought over which was open. The
    /// fix is the `push_id` namespacing in `input_ui.rs`. egui reports a clash
    /// by painting over the offending widget, and that painting does not happen
    /// in a headless pass, so there is no automated guard for it here — an
    /// attempt at one passed just as happily with the collision reintroduced,
    /// which is worse than no test. Verify popups by hand after touching row
    /// layout.
    #[test]
    fn the_input_section_draws_its_rows() {
        let ctx = crate::icons::test_context();
        let mut project = floptle_scene::ProjectConfigDoc::ps1();
        let mut map = floptle_input::InputMap::starter();
        map.actions.push(floptle_input::Action::new("Punch"));
        map.actions.push(floptle_input::Action::new("Kick"));

        let scan = crate::input_scan::InputScan::default();
        let test_state = floptle_input::ActionState::default();
        let pad_names: Vec<Option<String>> = vec![None];
        let mut layer_new = String::new();
        let mut sec = SettingsSection::Input;
        let mut query = String::new();

        let mut painted = String::new();
        for _ in 0..3 {
            let out = ctx.run_ui(crate::icons::test_input(), |ui| {
                let mut cx = SettingsCtx {
                    scene_files: &[],
                    layer_new: &mut layer_new,
                    section: &mut sec,
                    search: &mut query,
                    input_map: &map,
                    input_pending: None,
                    input_scan: &scan,
                    input_test: &test_state,
                    pad_names: &pad_names,
                    input_ui: &mut Default::default(),
                    input_capture: None,
                    access: Default::default(),
                    shipping: false,
                };
                let _ = cx.ui(ui, &mut project);
            });
            painted = painted_text(&out);
        }
        // Only things above the fold: the pass paints what's visible, and the
        // live tester sits below the scroll in an 800 px viewport.
        for want in ["Jump", "Punch", "Kick", "Move", "Actions"] {
            assert!(painted.contains(want), "the Input section never drew {want:?}:\n{painted}");
        }
    }

    /// The same, with a press-to-bind armed — that path draws a different
    /// banner and is easy to break in isolation.
    #[test]
    fn the_rebind_prompt_renders() {
        let ctx = crate::icons::test_context();
        let mut project = floptle_scene::ProjectConfigDoc::ps1();
        let map = floptle_input::InputMap::starter();
        let scan = crate::input_scan::InputScan::default();
        let test_state = floptle_input::ActionState::default();
        let pad_names: Vec<Option<String>> = vec![Some("Test Pad".into())];
        let pending = floptle_input::PendingRebind {
            action: "Jump".into(),
            slot: 0,
            filter: floptle_input::BindFilter::AnyButton,
            captured: None,
        };
        let mut layer_new = String::new();
        let mut sec = SettingsSection::Input;
        let mut query = String::new();
        for _ in 0..2 {
            let _ = ctx.run_ui(crate::icons::test_input(), |ui| {
                let mut cx = SettingsCtx {
                    scene_files: &[],
                    layer_new: &mut layer_new,
                    section: &mut sec,
                    search: &mut query,
                    input_map: &map,
                    input_pending: Some(&pending),
                    input_scan: &scan,
                    input_test: &test_state,
                    pad_names: &pad_names,
                    input_ui: &mut Default::default(),
                    input_capture: None,
                    access: Default::default(),
                    shipping: false,
                };
                let _ = cx.ui(ui, &mut project);
            });
        }
    }

    #[test]
    fn every_section_has_a_blurb_and_keywords() {
        for s in SettingsSection::ALL {
            assert!(!s.blurb().is_empty(), "{s:?}");
            assert!(!s.keywords().is_empty(), "{s:?}");
            assert!(!s.title().is_empty(), "{s:?}");
        }
    }
}
