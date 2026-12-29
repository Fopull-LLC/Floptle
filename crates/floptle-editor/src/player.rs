//! The standalone player: a shipped game, with no editor in it.
//!
//! This is the binary an export ships (`floptle-player`, renamed to the
//! game's own title). It is a window, an input pump and
//! [`Editor::player_frame`], nothing else. There is no dock, no Inspector, no
//! gizmos, no asset browser and, when built without the crate's `editor-ui`
//! feature, no egui compiled in at all.
//!
//! It lives in the editor's crate because the engine does. The World, the
//! script host, the physics sim, the renderer and Play mode all hang off
//! [`Editor`], and the two functions that are the game,
//! [`Editor::play_step`] and [`Editor::render_game_into`], are shared verbatim
//! with the authoring application. A player that reimplemented either would
//! drift from the one the editor shows you, and the difference would be found
//! by somebody playing the shipped build. So the split is by feature, not by
//! copy: `floptle-player` is a three-line binary over `run_player`, and the
//! editor half of this crate is compiled out from under it.
//!
//! A player owns the window outright. Input is never somebody else's: there
//! is no panel to have focus, no Scene view to fly a camera around, and no
//! Escape that means "back out of a tool". A script asking for the mouse
//! (`input.lockMouse()`) gets it.

use std::path::PathBuf;
use std::sync::Arc;
use floptle_core::time::Instant;

use floptle_core::math::Vec2;
use floptle_render::Gpu;
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::Editor;

/// Run a shipped game and return when its window closes.
///
/// The project path given on the command line, if any: the first argument
/// that is neither a flag nor a flag's value, looked for only before the first
/// argument starting with `+`. Everything from there on is Steam's: a game
/// launched from an invite gets `+connect_lobby <id>` or a connect string
/// appended, and read as a project path it would stop the game before it
/// opened. So would `--shot out.png` on an exported build, read the same way.
#[cfg(not(target_arch = "wasm32"))]
fn project_arg(args: &[String]) -> Option<PathBuf> {
    const TAKES_VALUE: [&str; 2] = ["--shot", "--frames"];
    let mut it = args.iter().skip(1).take_while(|a| !a.starts_with('+'));
    while let Some(a) = it.next() {
        if TAKES_VALUE.contains(&a.as_str()) {
            it.next();
        } else if !a.starts_with('-') {
            return Some(PathBuf::from(a));
        }
    }
    None
}

/// The project comes from a `floptle-game.ron` manifest beside the binary —
/// what **File ⏵ Export Game…** writes. A path argument overrides it, which is
/// how the player is run against a project during development
/// (`floptle-player path/to/project`).
#[cfg(not(target_arch = "wasm32"))]
pub fn run_player() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        floptle_say::say!(
            "{} player v{}\n\n\
             Usage: {} [PROJECT]\n\n\
             With no argument, plays the game described by the floptle-game.ron\n\
             manifest beside this binary — which is what an exported build is.\n\
             A PROJECT path plays that project directly, for development.",
            floptle_core::ENGINE_NAME,
            crate::distribution_version(),
            args.first().map(String::as_str).unwrap_or("floptle-player"),
        );
        return;
    }
    let explicit = project_arg(&args);
    // `--shot <png> [--frames N]`: play for N frames, photograph the frame that
    // was actually presented, and exit. The way a build gets verified — by CI,
    // and by anyone asking "does the export still draw the game" without
    // needing a screenshot tool or a person at the window.
    let flag = |name: &str| {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).filter(|v| !v.starts_with('-'))
    };
    let shot = flag("--shot").map(PathBuf::from);
    let shot_at: u32 = flag("--frames").and_then(|v| v.parse().ok()).unwrap_or(60);

    // An exported build: the manifest names the title, the assets folder beside
    // it, and the Steam App ID (`project.ron` is not shipped, so the manifest is
    // the only place a build can read that from).
    let manifest = crate::export::load_game_manifest();
    let build_id = manifest.as_ref().and_then(|(m, _)| m.build.clone()).filter(|_| explicit.is_none());
    let (title, project, steam_settings, shipped, data_names) = match (explicit, manifest) {
        (Some(p), _) => {
            let title = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "game".into());
            let steam = floptle_scene::load_project(&p.join("project.ron")).steam;
            (title, p, steam, false, None)
        }
        (None, Some((m, dir))) => {
            let project = dir.join(&m.project);
            (m.title, project, m.steam, true, Some((m.data_id, m.studio)))
        }
        (None, None) => {
            floptle_say::say_err!(
                "no game to play: there is no floptle-game.ron beside this binary, and no \
                 project path was given.\n\
                 An exported build ships both; to play a project directly, pass its folder."
            );
            std::process::exit(2);
        }
    };
    if !floptle_vfs::is_file(project.join("project.ron")) {
        floptle_say::say_err!(
            "{} is not a project folder (no project.ron) — this build's assets are missing \
             or were moved away from the binary",
            project.display()
        );
        std::process::exit(1);
    }

    // An exported build keeps the player's data in a per-user folder that
    // outlives the build; a project played directly keeps it in the project.
    let data_root = data_names.and_then(|(id, studio)| {
        crate::user_data::open_for_build(id.as_deref(), studio.as_deref(), &title, &project)
    });

    // Before anything can crash. Beside the game's `save.*` files: see the
    // hook for why a build needs its own.
    crate::report::install_player_panic_hook(
        data_root.as_deref().unwrap_or(&project).join("save"),
        title.clone(),
    );

    // Steam's lifecycle activates before any window or GPU exists, so
    // `RestartAppIfNecessary` can still exit the process.
    let steam_platform = match crate::steam_boot::resolve_app_id(steam_settings, false) {
        Some(app_id) => crate::steam_boot::boot(app_id, shipped),
        None => None,
    };

    floptle_say::say!("{title} — {} v{}", floptle_core::ENGINE_NAME, crate::distribution_version());

    let event_loop = crate::build_event_loop(steam_platform.is_some());
    event_loop.set_control_flow(ControlFlow::Poll);
    let mut app = Player::new(title, project);
    app.ed.data_root = data_root;
    app.ed.build_id = build_id;
    app.shot = shot;
    app.shot_at = shot_at;
    // The platform capability boundary (achievements, overlay, rich presence)
    // is handed to the script host, which is what `steam.*` answers from.
    if let Some(platform) = steam_platform {
        app.ed.script_host.set_platform(platform);
    }
    if let Err(e) = event_loop.run_app(&mut app) {
        floptle_say::say_err!("the game's window loop ended with an error: {e}");
    }
    if app.exit_code != 0 {
        std::process::exit(app.exit_code);
    }
}

/// The window + input half. Everything else is [`Editor`].
struct Player {
    ed: Editor,
    title: String,
    project: PathBuf,
    fullscreen: bool,
    /// The active grab is a confine rather than a lock (X11 has no OS-level
    /// lock), so the cursor is re-centred every frame.
    grabbed_soft: bool,
    /// The lock state the window was last actually asked for.
    ///
    /// Asking is not free on the web — each ask is a `requestPointerLock`, and
    /// one made too soon after the player pressed Escape is refused and logged
    /// — so the ask is made when the answer changes rather than every frame.
    grab_asked: bool,
    /// Web only: the browser's pointer lock as last seen — see
    /// [`web_lock::WebLock`].
    #[cfg(target_arch = "wasm32")]
    web_lock: web_lock::WebLock,
    /// `--shot`: where to write the photographed frame, and which frame.
    shot: Option<PathBuf>,
    shot_at: u32,
    frames: u32,
    exit_code: i32,
    /// The page's canvas, handed over at start and consumed by `resumed`.
    #[cfg(target_arch = "wasm32")]
    canvas: Option<web_sys::HtmlCanvasElement>,
    /// A device requested in a browser arrives asynchronously; `resumed`
    /// leaves it here and the first redraw that finds it finishes booting.
    #[cfg(target_arch = "wasm32")]
    pending_gpu: std::rc::Rc<std::cell::RefCell<Option<Gpu>>>,
    /// A frame copied into a mappable buffer, waiting for the map to be safe
    /// to ask for — see [`Player::capture_web`].
    #[cfg(target_arch = "wasm32")]
    pending_shot: Option<web::PendingShot>,
    /// How far the browser's boot has got, and whether the page has been told
    /// the game is on screen — see [`web::Boot`].
    #[cfg(target_arch = "wasm32")]
    web_boot: web::Boot,
    /// How far a desktop window's boot has got — see [`native_boot`].
    #[cfg(not(target_arch = "wasm32"))]
    native_boot: native_boot::Boot,
    /// Web only: whether the page has been asked to show its on-screen
    /// keyboard — see [`page_text::Keyboard`].
    #[cfg(target_arch = "wasm32")]
    web_keyboard: page_text::Keyboard,
}

impl Player {
    /// A player for `project`, titled `title`, not yet running.
    fn new(title: String, project: PathBuf) -> Self {
        Self {
            // `player_mode` is what every "is this a build?" test in the engine
            // already asks, and it is permanently true here — see the editor-chrome
            // rule in `docs/`: `if playing` is fixed furniture on a game.
            ed: Editor {
                player_mode: true,
                show_gizmos: false,
                game_title: title.clone(),
                // A build has no Console panel, so the game's own prints go to
                // stderr and a shipped build stays debuggable from a terminal.
                console: crate::console::ConsoleState { mirror_to_stderr: true, ..Default::default() },
                ..Default::default()
            },
            title,
            project,
            fullscreen: false,
            grabbed_soft: false,
            grab_asked: false,
            #[cfg(target_arch = "wasm32")]
            web_lock: Default::default(),
            shot: None,
            shot_at: 60,
            frames: 0,
            exit_code: 0,
            #[cfg(target_arch = "wasm32")]
            canvas: None,
            #[cfg(target_arch = "wasm32")]
            pending_gpu: Default::default(),
            #[cfg(target_arch = "wasm32")]
            pending_shot: None,
            #[cfg(target_arch = "wasm32")]
            web_boot: web::Boot::default(),
            #[cfg(not(target_arch = "wasm32"))]
            native_boot: native_boot::Boot::default(),
            #[cfg(target_arch = "wasm32")]
            web_keyboard: page_text::Keyboard::default(),
        }
    }

    /// The GPU is attached, the project opened, and the game started — the
    /// three things that turn a window into the game, in the order that
    /// works: `open_project` imports models and adopts paint, and both need a
    /// device. The same order `floptle shot` uses, and the reason it is the
    /// tested one.
    ///
    /// A desktop window takes them a step per frame ([`native_boot`]), and a
    /// browser one frame apart (see [`Player::web_boot`]), so neither window
    /// stops answering while they run.
    ///
    /// Returns whether the game is running: the frame goes on to draw it only
    /// then.
    #[cfg(not(target_arch = "wasm32"))]
    fn native_boot(&mut self) -> bool {
        use native_boot::Step;
        match self.native_boot.step {
            Step::Running => return true,
            Step::Device => {
                let Some(gpu) = self.native_boot.gpu.take() else { return false };
                self.ed.attach_gpu_raster(gpu);
            }
            Step::Passes => {
                self.ed.attach_gpu_rest();
                self.ed.begin_open_project(self.project.clone());
            }
            Step::Project => {
                // As many of the open's steps as fit in a slice, then a frame:
                // the window answers between them.
                let slice = Instant::now();
                while self.ed.step_opening() && slice.elapsed() < native_boot::SLICE {}
            }
            Step::Start => {
                self.ed.complete_opening();
                self.start_game();
                if let Some(at) = self.native_boot.since {
                    floptle_say::say_err!("  started in {:.1} s", at.elapsed().as_secs_f32());
                }
            }
        }
        let done = self.ed.opening_is_done();
        self.native_boot.step = self.native_boot.step.next(done);
        if self.native_boot.step != Step::Running {
            self.loading_frame();
        }
        false
    }

    /// A frame of the loading screen: the window cleared to the ground the
    /// game's own frames start from, so a window still booting is neither the
    /// blank white a new window starts as nor the last thing behind it.
    #[cfg(not(target_arch = "wasm32"))]
    fn loading_frame(&mut self) {
        let Some(gpu) = self.ed.gpu.as_mut().or(self.native_boot.gpu.as_mut()) else { return };
        if let Some(frame) = gpu.acquire() {
            gpu.clear(&frame, native_boot::GROUND);
            if let Some(w) = self.ed.window.as_ref() {
                w.pre_present_notify();
            }
            frame.present();
        }
    }

    /// The last of the three: the clock starts and so does the game. There is
    /// no Play button in a build.
    fn start_game(&mut self) {
        let now = Instant::now();
        self.ed.started = Some(now);
        self.ed.last = Some(now);
        self.ed.toggle_play();
    }
}

impl ApplicationHandler for Player {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.ed.window.is_some() {
            return;
        }
        #[allow(unused_mut)]
        let mut attrs = Window::default_attributes().with_title(&self.title);
        #[cfg(not(target_arch = "wasm32"))]
        {
            attrs = attrs.with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0));
        }
        #[cfg(target_arch = "wasm32")]
        {
            // The page's own canvas, at the size the page gave it.
            use winit::platform::web::WindowAttributesExtWebSys;
            attrs = attrs.with_canvas(self.canvas.take()).with_prevent_default(true);
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                floptle_say::say_err!("could not open a window: {e}");
                event_loop.exit();
                return;
            }
        };
        self.ed.window = Some(window.clone());
        #[cfg(not(target_arch = "wasm32"))]
        {
            // **The GPU before the project** — see `native_boot`. The device
            // only: the passes and the project come a step a frame, and the
            // window is cleared now so it is never the blank white it opens as.
            self.native_boot.since = Some(Instant::now());
            self.native_boot.gpu = Some(Gpu::new(window.clone()));
            self.loading_frame();
        }
        #[cfg(target_arch = "wasm32")]
        {
            // A browser answers a device request asynchronously. The window
            // keeps asking to be redrawn until the device lands, and the
            // redraw that finds it boots the game.
            web::status("preparing the graphics…");
            let slot = self.pending_gpu.clone();
            let w = window.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let gpu = Gpu::new_async(w).await;
                *slot.borrow_mut() = Some(gpu);
            });
        }
        window.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.ed.note_window_moved(&event);
        match event {
            // A build's window close is quitting: there is no unsaved work to
            // ask about.
            WindowEvent::CloseRequested => event_loop.exit(),
            // A file dropped on the window is the game's (`filesDropped`).
            // Native Wayland delivers none; X11, Windows and macOS do.
            WindowEvent::DroppedFile(path) => self.ed.dropped_for_game.push(path),
            WindowEvent::Resized(size) => {
                // Measured rather than taken from the event: in a browser the
                // two can differ, and the surface is every physical pixel
                // (`crate::surface`).
                self.ed.fit_surface_to_window();
                #[cfg(target_arch = "wasm32")]
                let _ = size;
                // A device still waiting for the boot's next frame.
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(gpu) = self.native_boot.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = self.surface_point(position.x, position.y);
                self.ed.cursor = Some(Vec2::new(x as f32, y as f32));
            }
            // Alt-tabbing away is the other way people ask for the cursor
            // back, and the one they find on their own: the compositor drops
            // the grab on focus loss whether the app agrees or not. Without
            // this the frame loop simply took it again — reaching out of an
            // unfocused window to steal the pointer off whatever the player
            // had switched to.
            WindowEvent::Focused(false) => {
                self.ed.set_cursor_freed(true);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                let i = match button {
                    MouseButton::Left => 0,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Back => 3,
                    MouseButton::Forward => 4,
                    MouseButton::Other(_) => return,
                };
                // A click is how the pointer goes back to the game after
                // Escape — and on the web it is the only thing that can, since
                // `requestPointerLock` needs a gesture to hang off. Any button:
                // a game that looks around on a held right button is asking
                // for the pointer with that press, and a browser takes any
                // press as the gesture.
                if pressed {
                    self.ed.set_cursor_freed(false);
                }
                self.ed.track_mouse_button(i, pressed);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.ed.input_scroll += match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 40.0,
                };
            }
            // A finger. A phone reports nothing else: no cursor, no button.
            WindowEvent::Touch(t) => {
                let phase = match t.phase {
                    TouchPhase::Started => crate::touch::Phase::Began,
                    TouchPhase::Moved => crate::touch::Phase::Moved,
                    TouchPhase::Ended => crate::touch::Phase::Ended,
                    TouchPhase::Cancelled => crate::touch::Phase::Cancelled,
                };
                let pressure = t.force.map(|f| f.normalized() as f32);
                let (x, y) = self.surface_point(t.location.x, t.location.y);
                self.ed.note_window_touch(t.id, phase, x as f32, y as f32, pressure);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let PhysicalKey::Code(code) = event.physical_key else { return };
                let pressed = event.state == ElementState::Pressed;
                self.feed_key(code, pressed, event.text.as_deref());
            }
            WindowEvent::RedrawRequested => {
                self.frame(event_loop);
                if let Some(w) = self.ed.window.as_ref() {
                    w.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _e: &ActiveEventLoop, _d: DeviceId, event: DeviceEvent) {
        // Raw motion, so a look never stalls against a window edge while the
        // pointer is grabbed.
        if let DeviceEvent::MouseMotion { delta } = event {
            self.ed.note_raw_mouse_motion(delta.0 as f32, delta.1 as f32);
        }
    }
}

impl Player {
    /// One frame, plus the two things only a window can do: honour the game's
    /// request for the pointer, and re-centre a confine-only grab.
    fn frame(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_arch = "wasm32")]
        if !self.web_boot() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !self.native_boot() {
            return;
        }
        self.frames += 1;
        // The canvas's physical size, every frame: a rotation, a zoom, full
        // screen or a move to another monitor changes it, and not every
        // browser announces each one with a resize winit hears.
        #[cfg(target_arch = "wasm32")]
        if self.ed.fit_surface_to_window()
            && let Some(g) = self.ed.gpu.as_ref()
        {
            web::log(&format!("surface: {}x{}", g.config.width, g.config.height));
        }
        // What the page's on-screen keyboard typed since the last frame, fed
        // as the window's own keys and text are.
        #[cfg(target_arch = "wasm32")]
        for ev in web::take_page_text() {
            match ev {
                page_text::PageText::Typed(text) => self.ed.note_page_typed(&text),
                page_text::PageText::Key(code, pressed) => self.feed_key(code, pressed, None),
            }
        }
        #[cfg(target_arch = "wasm32")]
        if self.frames.is_multiple_of(30) {
            web::log(&format!("frame {} · {:.1} ms", self.frames, self.ed.frame_ms));
        }
        // A browser cannot block on a GPU readback, so the page's capture is
        // its own path (`capture_web`) and the frame itself is never asked to.
        let capture = !cfg!(target_arch = "wasm32") && self.shot.is_some() && self.frames >= self.shot_at;
        // `FLOPTLE_FRAME_DUMP=<dir>`: photograph every presented frame into
        // that directory, out of the swapchain image, exactly as `--shot` does
        // for one. A glitch that lasts a frame while the camera moves cannot be
        // caught by a screenshot key or a headless render; a stream of the
        // frames the player actually saw can be scanned for it afterwards.
        // A diagnostic, not a feature: it costs a GPU readback per frame.
        // A browser has neither threads nor a filesystem to dump into.
        #[cfg(not(target_arch = "wasm32"))]
        let dump_dir = std::env::var_os("FLOPTLE_FRAME_DUMP").map(std::path::PathBuf::from);
        #[cfg(target_arch = "wasm32")]
        let dump_dir: Option<std::path::PathBuf> = None;
        let shot = self.ed.player_frame(capture || dump_dir.is_some());
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = dump_dir
            && !capture
            && let Some((px, w, h)) = shot.clone()
        {
            let path = dir.join(format!("frame-{:05}.png", self.frames));
            std::thread::spawn(move || {
                if let Some(buf) = image::RgbaImage::from_raw(w, h, px) {
                    let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
                    let _ = buf.save(&path);
                }
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            // The page's keyboard follows the game's wish for text: a field
            // focused this frame, or `input.startTextInput()`.
            if let Some(on) = self.web_keyboard.observe(self.ed.wants_text_input()) {
                web::text_input(on);
            }
            self.web_reveal();
            if self.shot.is_some() && self.frames == self.shot_at && !web::capture_canvas() {
                self.capture_web();
            }
            // The map is asked for a few frames after the copy — never in the
            // same task as it. See `capture_web`.
            if self.pending_shot.as_ref().is_some_and(|p| self.frames >= p.due)
                && let Some(pending) = self.pending_shot.take()
            {
                web::read_shot(pending);
            }
        }
        if capture {
            self.write_shot(shot);
            event_loop.exit();
            return;
        }
        // `app.quit()`. A page cannot close its own tab, and leaving the loop
        // there would only freeze the last frame on it, so a browser game
        // keeps running; the save it asked for is already flushed.
        #[cfg(not(target_arch = "wasm32"))]
        if self.ed.take_exit() {
            event_loop.exit();
            return;
        }
        let Some(window) = self.ed.window.clone() else { return };
        // **The browser's own Escape.** A page cannot see the keypress that
        // exits pointer lock — the browser consumes it so a
        // page cannot trap the player inside a locked cursor — which means the
        // Escape handling in `feed_key` never runs on the web. Ask the
        // document instead, and treat a lock that was granted and is now gone
        // as the player asking for their pointer back.
        #[cfg(target_arch = "wasm32")]
        {
            if self.web_lock.observe(web::pointer_locked(), self.ed.game_holds_cursor()) {
                self.ed.set_cursor_freed(true);
            }
        }
        // What the game wants, minus the player having taken the pointer back
        // with Escape. `script_mouse_lock` alone is the game's standing wish,
        // and a first-person camera renews it every frame from `update`: read
        // straight, it put the grab back on the frame after Escape and the key
        // looked like it did nothing at all. A build promised that key in
        // `docs/export-builds.md` and did not have it.
        let want = self.ed.game_holds_cursor();
        // Native: re-assert while the game wants the pointer, because a
        // compositor drops a grab on focus loss without telling the app and
        // asking again is the only way back. On the web the same loop is a
        // `requestPointerLock` per frame, every one of them refused and logged
        // for a full second after an Escape.
        let reassert = !cfg!(target_arch = "wasm32");
        if want != self.grab_asked || (want && reassert) {
            self.grab_asked = want;
            self.grabbed_soft = crate::grab_cursor(&window, want);
            self.ed.cursor_lock_soft = self.grabbed_soft;
        }
        if want && self.grabbed_soft {
            let size = window.inner_size();
            let centre = winit::dpi::PhysicalPosition::new(size.width / 2, size.height / 2);
            let _ = window.set_cursor_position(centre);
        }
    }

    /// Feed one key event to the script `input` API, the action layer and any
    /// focused game-UI text field — the three views of the keyboard, filled
    /// together so they can never disagree within a frame.
    ///
    /// The editor's version of this is threaded with questions a build cannot
    /// ask: is a panel typing, is the pointer over the Scene view, is a keybind
    /// being re-recorded. None of them exist here, which is most of why this is
    /// short.
    fn feed_key(&mut self, code: KeyCode, pressed: bool, text: Option<&str>) {
        // **Escape frees a script-locked cursor.** The one gesture a build must
        // answer itself: a game that calls `setMouseLocked(true)` and then
        // shows a menu — or crashes, or simply has a bug — has otherwise taken
        // the player's pointer with no way to get it back short of killing the
        // window. The editor has had this since the lock existed; the player
        // binary shipped without it, while `docs/export-builds.md` promised it.
        //
        // The game still sees the key: plenty of games open their pause menu on
        // it, and swallowing it would break them. This only releases the grab.
        if pressed && code == KeyCode::Escape {
            self.ed.set_cursor_freed(true);
        }
        // The two window chords a build answers itself.
        if pressed
            && (code == KeyCode::F11
                || (code == KeyCode::Enter
                    && self.ed.input_keys.contains("lalt")
                    | self.ed.input_keys.contains("ralt")))
        {
            self.toggle_fullscreen();
        }
        if let Some(name) = crate::key_name(code) {
            if pressed {
                if self.ed.input_keys.insert(name.to_string()) {
                    self.ed.input_keys_pressed.insert(name.to_string());
                    self.ed.tick_keys_pressed.insert(name.to_string());
                }
            } else if self.ed.input_keys.remove(name) {
                self.ed.input_keys_released.insert(name.to_string());
                self.ed.tick_keys_released.insert(name.to_string());
            }
        }
        // What the player typed, as opposed to which key they hit: layout
        // resolved by the OS, control characters left as actions.
        if pressed
            && let Some(text) = text
        {
            let typed: String = text.chars().filter(|c| !c.is_control()).collect();
            self.ed.input_typed.push_str(&typed);
            self.ed.tick_typed.push_str(&typed);
        }
        if pressed {
            self.ed.note_ui_text_key(code);
        }
        self.ed.note_action_key(code, pressed);
    }

    /// Write the photographed frame, or say why there is none. A `--shot` that
    /// silently produced nothing would read as a build that rendered fine.
    fn write_shot(&mut self, shot: Option<(Vec<u8>, u32, u32)>) {
        let Some(path) = self.shot.clone() else { return };
        let Some((px, w, h)) = shot else {
            floptle_say::say_err!(
                "--shot: this device's surface cannot be copied from, so there is no frame \
                 to write (the game itself is unaffected)"
            );
            self.exit_code = 1;
            return;
        };
        let Some(buf) = image::RgbaImage::from_raw(w, h, px) else {
            floptle_say::say_err!("--shot: the frame came back the wrong size");
            self.exit_code = 1;
            return;
        };
        match buf.save(&path) {
            Ok(()) => floptle_say::say!("wrote {} ({w}x{h}, frame {})", path.display(), self.frames),
            Err(e) => {
                floptle_say::say_err!("--shot: could not write {}: {e}", path.display());
                self.exit_code = 1;
            }
        }
    }

    /// A pointer's position from winit, in the surface's pixels — the space
    /// the picture, `camera.screenSize()` and the UI are in. Natively that is
    /// what winit gives. In a browser it is measured against the canvas's
    /// real size (see [`crate::touch::to_surface`]).
    fn surface_point(&self, x: f64, y: f64) -> (f64, f64) {
        #[cfg(target_arch = "wasm32")]
        if let Some(w) = self.ed.window.as_ref() {
            use winit::platform::web::WindowExtWebSys;
            if let (Some(canvas), Some(page)) = (w.canvas(), web_sys::window()) {
                // The surface as configured, which is not always winit's size
                // (`crate::surface`).
                let size = self.ed.gpu.as_ref().map_or_else(
                    || (w.inner_size().width, w.inner_size().height),
                    |g| (g.config.width, g.config.height),
                );
                return crate::touch::to_surface(
                    (x, y),
                    (canvas.client_width() as f64, canvas.client_height() as f64),
                    page.device_pixel_ratio(),
                    size,
                );
            }
        }
        (x, y)
    }

    fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        if let Some(w) = self.ed.window.as_ref() {
            crate::set_fullscreen(w, self.fullscreen);
        }
    }
}

/// Telling the player's Escape from the game's own unlock, in a browser.
///
/// A page never sees the Escape that ends a pointer lock (the browser keeps
/// it), so the only sign is the lock going away. The game letting go looks
/// the same, one frame late: `exitPointerLock` settles after the frame that
/// asked for it. Read as Escape, a game that unlocks on a released right
/// button froze its own mouse until the next left click.
#[cfg(any(target_arch = "wasm32", test))]
mod web_lock {
    #[derive(Default)]
    pub(super) struct WebLock {
        /// The browser has been seen to grant the lock. Asking is
        /// asynchronous, so "not locked" just after asking means "no answer
        /// yet", not "refused".
        held: bool,
    }

    impl WebLock {
        /// One frame's look at the document: is the pointer `locked`, and
        /// does the game still want it? `true` when the player took it back.
        pub(super) fn observe(&mut self, locked: bool, game_wants: bool) -> bool {
            if locked {
                self.held = true;
                return false;
            }
            // A lock lost while the game wanted it is the player's Escape; one
            // lost after the game let go is the game's own doing.
            std::mem::take(&mut self.held) && game_wants
        }
    }

    #[cfg(test)]
    mod tests {
        use super::WebLock;

        #[test]
        fn the_game_letting_go_is_not_the_players_escape() {
            let mut l = WebLock::default();
            assert!(!l.observe(true, true), "granted");
            // The game unlocks; the browser still reports the lock this frame…
            assert!(!l.observe(true, false));
            // …and has let go by the next one.
            assert!(!l.observe(false, false), "the game unlocked: its mouse must keep working");
        }

        #[test]
        fn a_lock_lost_while_the_game_wants_it_is_escape() {
            let mut l = WebLock::default();
            assert!(!l.observe(true, true));
            assert!(l.observe(false, true));
            assert!(!l.observe(false, true), "said once, not every frame after");
        }

        #[test]
        fn a_lock_not_granted_yet_is_not_escape() {
            let mut l = WebLock::default();
            assert!(!l.observe(false, true));
            assert!(!l.observe(false, true));
        }
    }
}

/// Text from a page's on-screen keyboard.
///
/// A phone in a browser has no keyboard until a text box has the focus, and
/// the game's canvas is not one. So the page keeps a hidden `<input>`: while
/// the game wants text ([`Editor::wants_text_input`]: a UI field is focused,
/// or a script called `input.startTextInput()`) the page focuses it, which
/// brings the keyboard up, and what the keyboard does to its value comes back
/// here as typed text and Backspaces. The decisions are here, apart from the
/// page, so they have ordinary tests.
#[cfg(any(target_arch = "wasm32", test))]
mod page_text {
    use winit::keyboard::KeyCode;

    /// What the page's input holds while nothing is pending. Never empty, so
    /// a Backspace always has something to delete and the page sees it: a
    /// phone keyboard's Backspace in an empty box changes nothing, and most
    /// send no key the page could read instead. Zero-width spaces, so no
    /// keyboard reads them as a word to correct or a sentence to end.
    pub(crate) const SENTINEL: &str = "\u{200b}\u{200b}";

    /// One thing the page's keyboard did.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum PageText {
        /// Characters entered.
        Typed(String),
        /// A key pressed (`true`) or let go: Backspace, Enter and the like.
        Key(KeyCode, bool),
    }

    /// What turned the input's value from `before` into `after`: the
    /// Backspaces that undo the end of `before` back to where the two part,
    /// then the characters `after` has from there. A keyboard that corrects
    /// a word as it composes it ("helo" to "hello") is a Backspace and "lo";
    /// one character typed is that character; a Backspace into the sentinel
    /// is a Backspace.
    pub(crate) fn diff(before: &str, after: &str) -> Vec<PageText> {
        let common = before.chars().zip(after.chars()).take_while(|(a, b)| a == b).count();
        let erase = before.chars().count() - common;
        let mut out = Vec::new();
        for _ in 0..erase {
            out.push(PageText::Key(KeyCode::Backspace, true));
            out.push(PageText::Key(KeyCode::Backspace, false));
        }
        let typed: String = after.chars().skip(common).filter(|c| !c.is_control() && *c != '\u{200b}').collect();
        if !typed.is_empty() {
            out.push(PageText::Typed(typed));
        }
        out
    }

    /// The keys the page forwards from its input by their DOM `code` (or
    /// `key`, for a keyboard that sends no code): the ones that do not change
    /// the input's value, so [`diff`] never sees them.
    pub(crate) fn key_code(name: &str) -> Option<KeyCode> {
        Some(match name {
            "Enter" | "NumpadEnter" => KeyCode::Enter,
            "Escape" => KeyCode::Escape,
            "Tab" => KeyCode::Tab,
            "Delete" => KeyCode::Delete,
            "ArrowLeft" => KeyCode::ArrowLeft,
            "ArrowRight" => KeyCode::ArrowRight,
            "ArrowUp" => KeyCode::ArrowUp,
            "ArrowDown" => KeyCode::ArrowDown,
            "Home" => KeyCode::Home,
            "End" => KeyCode::End,
            "Backspace" => KeyCode::Backspace,
            _ => return None,
        })
    }

    /// Whether the page has been asked to show its keyboard. The page is
    /// asked only when the answer changes: focusing an input every frame
    /// would scroll the page and fight the player's own taps.
    #[derive(Default)]
    pub(crate) struct Keyboard {
        shown: bool,
    }

    impl Keyboard {
        /// The game's wish this frame; `Some(on)` when the page must be told.
        pub(crate) fn observe(&mut self, want: bool) -> Option<bool> {
            (want != self.shown).then(|| {
                self.shown = want;
                want
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn typed(s: &str) -> PageText {
            PageText::Typed(s.into())
        }
        const BS: [PageText; 2] = [PageText::Key(KeyCode::Backspace, true), PageText::Key(KeyCode::Backspace, false)];

        #[test]
        fn a_character_typed_after_the_sentinel_is_that_character() {
            let after = format!("{SENTINEL}a");
            assert_eq!(diff(SENTINEL, &after), vec![typed("a")]);
            let after = format!("{SENTINEL}Ty é");
            assert_eq!(diff(SENTINEL, &after), vec![typed("Ty é")]);
        }

        #[test]
        fn a_backspace_into_the_sentinel_is_a_backspace() {
            assert_eq!(diff(SENTINEL, "\u{200b}"), BS.to_vec());
            let mut two = BS.to_vec();
            two.extend(BS);
            assert_eq!(diff(SENTINEL, ""), two, "a keyboard that cleared the box: two");
        }

        #[test]
        fn a_word_corrected_while_composing_is_backspaces_and_the_rest() {
            let before = format!("{SENTINEL}helo");
            let after = format!("{SENTINEL}hello");
            let mut want = BS.to_vec();
            want.push(typed("lo"));
            assert_eq!(diff(&before, &after), want);
        }

        #[test]
        fn nothing_changed_is_nothing() {
            assert!(diff(SENTINEL, SENTINEL).is_empty());
            let v = format!("{SENTINEL}ab");
            assert!(diff(&v, &v).is_empty());
        }

        #[test]
        fn control_characters_and_the_sentinel_never_reach_typing() {
            let after = format!("{SENTINEL}a\nb\u{200b}");
            assert_eq!(diff(SENTINEL, &after), vec![typed("ab")]);
        }

        #[test]
        fn the_keys_the_page_forwards() {
            assert_eq!(key_code("Enter"), Some(KeyCode::Enter));
            assert_eq!(key_code("NumpadEnter"), Some(KeyCode::Enter));
            assert_eq!(key_code("ArrowLeft"), Some(KeyCode::ArrowLeft));
            assert_eq!(key_code("KeyA"), None, "letters arrive as text, never as keys");
            assert_eq!(key_code("Unidentified"), None);
        }

        #[test]
        fn the_page_is_told_only_when_the_wish_changes() {
            let mut k = Keyboard::default();
            assert_eq!(k.observe(false), None, "nothing wanted at the start: nothing said");
            assert_eq!(k.observe(true), Some(true));
            assert_eq!(k.observe(true), None, "said once, not every frame");
            assert_eq!(k.observe(false), Some(false));
            assert_eq!(k.observe(false), None);
        }
    }
}

/// A desktop window's boot, a step a frame.
///
/// The boot used to be one call inside the window's `resumed`: the device,
/// every pass the renderer has (with every pipeline in it), the project and
/// the game's start, before the window's message loop ran again. A window
/// that answers no messages for five seconds is "Not responding" to Windows,
/// and it sat white, then black, for as long as the boot took — minutes on a
/// two-core laptop compiling the engine's big shaders. Now the device comes
/// first and the window is cleared, the passes come the next frame (their big
/// pipelines building behind it: `floptle_render::PipelineBuilds`), then the
/// project's open a slice at a time, then the game.
#[cfg(not(target_arch = "wasm32"))]
mod native_boot {
    use floptle_core::time::Instant;
    use floptle_render::Gpu;

    /// How long a frame of the boot may run the project's open before the
    /// window answers again: the editor's progress window's slice.
    pub(super) const SLICE: std::time::Duration = std::time::Duration::from_millis(60);

    /// What the window is cleared to while it boots: black, the colour a game's
    /// frame starts from before it draws anything.
    pub(super) const GROUND: [f64; 4] = [0.0, 0.0, 0.0, 1.0];

    #[derive(Default)]
    pub(super) struct Boot {
        pub(super) step: Step,
        /// The device, made with the window and waiting for its first frame.
        pub(super) gpu: Option<Gpu>,
        /// When the window opened.
        pub(super) since: Option<Instant>,
    }

    #[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum Step {
        /// The device is made; the raster pass is made next.
        #[default]
        Device,
        /// The raster pass is made; the other passes are made and the open
        /// begun next.
        Passes,
        /// The project is opening, a slice a frame.
        Project,
        /// The project is open; the game starts next.
        Start,
        /// The game is running.
        Running,
    }

    impl Step {
        /// The step after this one has run, given whether the project's open
        /// has finished.
        pub(super) fn next(self, opened: bool) -> Step {
            match self {
                Step::Device => Step::Passes,
                Step::Passes => Step::Project,
                Step::Project if opened => Step::Start,
                Step::Project => Step::Project,
                Step::Start | Step::Running => Step::Running,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::Step;

        #[test]
        fn the_boot_waits_on_the_open_and_then_starts_the_game() {
            let mut step = Step::Device;
            let mut seen = vec![step];
            // The open takes three slices.
            for opened in [false, false, false, false, true, true, true] {
                step = step.next(opened);
                seen.push(step);
            }
            assert_eq!(
                seen,
                [
                    Step::Device,
                    Step::Passes,
                    Step::Project,
                    Step::Project,
                    Step::Project,
                    Step::Start,
                    Step::Running,
                    Step::Running
                ]
            );
        }

        #[test]
        fn an_open_finished_in_one_slice_starts_the_game_the_frame_after() {
            assert_eq!(Step::Device.next(true), Step::Passes);
            assert_eq!(Step::Passes.next(true), Step::Project, "the passes' frame is never also the open's");
            assert_eq!(Step::Project.next(true), Step::Start);
            assert_eq!(Step::Start.next(false), Step::Running);
        }
    }
}

/// When a browser build's loading screen comes down: the decision, apart
/// from the clock and the page, so it can be tested off the web.
#[cfg(any(target_arch = "wasm32", test))]
mod reveal {
    /// Frames the game must have drawn before the loading screen comes down.
    /// A browser compiles a pipeline the first time it is drawn with, so the
    /// first frames of a game are its slowest, and they are drawn under the
    /// loading screen rather than as a stutter the player watches.
    const REVEAL_MIN_FRAMES: u32 = 3;
    /// Quiet frames in a row before the game is shown. More than one, because
    /// terrain looks for missing chunks only every few frames and a single
    /// quiet frame can come right before it finds more.
    const REVEAL_QUIET_FRAMES: u32 = 5;
    /// A frame that took longer than this was spent loading. A page has no
    /// threads, so a model a game asks for in its first frames is decoded
    /// inside the frame, and a freshly started game can spend a dozen seconds
    /// in frames like that before its first smooth one.
    const REVEAL_LOADING_FRAME_MS: f32 = 250.0;
    /// The longest the loading screen waits for quiet once the game is
    /// running. A game that streams its world forever is never quiet, nor is
    /// one on a machine too slow for it; past this the player sees it anyway.
    const REVEAL_CAP_SECS: f32 = 20.0;
    /// …but not in the middle of a load: the cap only lifts the screen over
    /// frames that are arriving, never over one that is still being held.
    const REVEAL_CAP_FRAME_MS: f32 = 1000.0;

    /// The frames the game has drawn so far, as the loading screen sees them.
    #[derive(Default)]
    pub(super) struct Reveal {
        frames: u32,
        /// Quiet frames in a row: nothing of the world left to arrive and
        /// nothing loaded inside the frame.
        quiet: u32,
    }

    /// Why the loading screen came down.
    #[derive(Debug, PartialEq)]
    pub(super) enum Shown {
        /// The game drew several smooth frames with nothing left to load.
        Settled,
        /// It waited the longest it waits, and the game is drawing frames.
        Waited,
    }

    impl Reveal {
        /// One drawn frame: whether it `loaded` anything (the world arriving,
        /// a model registered), how long since the last one, and how long the
        /// game has been running. `Some` once the screen should come down.
        pub(super) fn frame(&mut self, loaded: bool, frame_ms: f32, running_secs: f32) -> Option<Shown> {
            self.frames += 1;
            if loaded || frame_ms > REVEAL_LOADING_FRAME_MS {
                self.quiet = 0;
            } else {
                self.quiet += 1;
            }
            if self.frames >= REVEAL_MIN_FRAMES && self.quiet >= REVEAL_QUIET_FRAMES {
                Some(Shown::Settled)
            } else if running_secs >= REVEAL_CAP_SECS && frame_ms < REVEAL_CAP_FRAME_MS {
                Some(Shown::Waited)
            } else {
                None
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A 60 Hz frame.
        const SMOOTH: f32 = 16.7;

        #[test]
        fn smooth_frames_with_nothing_loading_take_it_down() {
            let mut r = Reveal::default();
            let shown: Vec<_> = (0..REVEAL_QUIET_FRAMES).map(|i| r.frame(false, SMOOTH, i as f32 * 0.017)).collect();
            assert!(shown[..shown.len() - 1].iter().all(Option::is_none), "{shown:?}");
            assert_eq!(shown.last().unwrap(), &Some(Shown::Settled));
        }

        #[test]
        fn a_frame_spent_loading_starts_the_count_again() {
            // Freeflier's first frames on the web: a few smooth ones, then a
            // model decoded inside a frame, then smooth again.
            let mut r = Reveal::default();
            for _ in 0..REVEAL_QUIET_FRAMES - 1 {
                assert_eq!(r.frame(false, SMOOTH, 1.0), None);
            }
            assert_eq!(r.frame(false, 7000.0, 8.0), None, "a seven-second frame is not a quiet one");
            for _ in 0..REVEAL_QUIET_FRAMES - 1 {
                assert_eq!(r.frame(false, SMOOTH, 8.1), None);
            }
            assert_eq!(r.frame(false, SMOOTH, 8.2), Some(Shown::Settled));
        }

        #[test]
        fn the_world_still_arriving_holds_it_up() {
            let mut r = Reveal::default();
            for _ in 0..REVEAL_QUIET_FRAMES * 4 {
                assert_eq!(r.frame(true, SMOOTH, 1.0), None);
            }
        }

        #[test]
        fn the_cap_shows_a_game_that_never_goes_quiet() {
            let mut r = Reveal::default();
            assert_eq!(r.frame(true, SMOOTH, REVEAL_CAP_SECS - 0.1), None);
            assert_eq!(r.frame(true, SMOOTH, REVEAL_CAP_SECS), Some(Shown::Waited));
            // A machine too slow for the game: 4 fps, forever.
            let mut r = Reveal::default();
            assert_eq!(r.frame(false, 300.0, REVEAL_CAP_SECS + 1.0), Some(Shown::Waited));
        }

        #[test]
        fn the_cap_never_lifts_it_over_a_frame_still_loading() {
            let mut r = Reveal::default();
            assert_eq!(
                r.frame(true, 9000.0, REVEAL_CAP_SECS + 5.0),
                None,
                "a nine-second frame is a load in progress, whatever the clock says"
            );
        }
    }
}

/// The browser: the same [`Player`], started from a page.
#[cfg(target_arch = "wasm32")]
pub mod web {
    use std::path::PathBuf;

    use super::Player;
    use wasm_bindgen::prelude::*;
    use winit::event_loop::EventLoop;
    use winit::platform::web::EventLoopExtWebSys;

    #[wasm_bindgen]
    extern "C" {
        /// `window.floptleShotAt()`: the frame the page wants photographed, or 0.
        /// Optional — a page without the harness hooks does not define it.
        #[wasm_bindgen(js_namespace = window, js_name = floptleShotAt, catch)]
        fn page_shot_at() -> Result<u32, JsValue>;
        /// `window.floptleCapture(rgba, w, h)`: the photographed frame.
        #[wasm_bindgen(js_namespace = window, js_name = floptleCapture, catch)]
        fn page_capture(rgba: &[u8], width: u32, height: u32) -> Result<(), JsValue>;
        /// `window.floptleLog(line)`: the page's transcript.
        #[wasm_bindgen(js_namespace = window, js_name = floptleLog, catch)]
        fn page_log(line: &str) -> Result<(), JsValue>;
        /// `window.floptleStatus(text)`: what the loading screen says now.
        #[wasm_bindgen(js_namespace = window, js_name = floptleStatus, catch)]
        fn page_status(text: &str) -> Result<(), JsValue>;
        /// `window.floptleReady()`: the game is on screen; take the loading
        /// screen down.
        #[wasm_bindgen(js_namespace = window, js_name = floptleReady, catch)]
        fn page_ready() -> Result<(), JsValue>;
        /// `window.floptleFullscreen(on)`: the page's own fullscreen, which
        /// can wait for the player's next tap when a browser wants a gesture.
        #[wasm_bindgen(js_namespace = window, js_name = floptleFullscreen, catch)]
        fn page_fullscreen_hook(on: bool) -> Result<(), JsValue>;
        /// `window.floptleOrientation(which)`: the way up the game wants a
        /// phone held while the page covers the screen.
        #[wasm_bindgen(js_namespace = window, js_name = floptleOrientation, catch)]
        fn page_orientation_hook(which: &str) -> Result<(), JsValue>;
        /// `window.floptleFullscreenButton(at)`: where the page's full-screen
        /// button goes, or "hidden".
        #[wasm_bindgen(js_namespace = window, js_name = floptleFullscreenButton, catch)]
        fn page_fullscreen_button_hook(at: &str) -> Result<(), JsValue>;
        /// `window.floptleCaptureCanvas()`: photograph the canvas now, in the
        /// task that drew it. `false` when the page cannot.
        #[wasm_bindgen(js_namespace = window, js_name = floptleCaptureCanvas, catch)]
        fn page_capture_canvas() -> Result<bool, JsValue>;
        /// `window.floptleDeviceLost(text)`: the browser took the graphics
        /// device back, and this is what it said.
        #[wasm_bindgen(js_namespace = window, js_name = floptleDeviceLost, catch)]
        fn page_device_lost(text: &str) -> Result<(), JsValue>;
        /// `window.floptleFatal(text)`: the game has stopped, and this is why.
        /// For a page that has no `floptleDeviceLost`.
        #[wasm_bindgen(js_namespace = window, js_name = floptleFatal, catch)]
        fn page_fatal(text: &str) -> Result<(), JsValue>;
        /// `window.floptleTextInput(on)`: the game wants text (or no longer
        /// does); the page shows its on-screen keyboard (or hides it).
        #[wasm_bindgen(js_namespace = window, js_name = floptleTextInput, catch)]
        fn page_text_input(on: bool) -> Result<(), JsValue>;
    }

    thread_local! {
        /// What the page's keyboard did since the last frame, in order.
        static PAGE_TEXT: std::cell::RefCell<Vec<super::page_text::PageText>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Tell the page whether the game wants text. Silent where the page has
    /// no such hook (a host page of someone's own).
    pub(super) fn text_input(on: bool) {
        let _ = page_text_input(on);
    }

    /// What the page's keyboard did since the last call.
    pub(super) fn take_page_text() -> Vec<super::page_text::PageText> {
        PAGE_TEXT.with(|q| std::mem::take(&mut *q.borrow_mut()))
    }

    /// The value the page's hidden input is reset to once what was typed in
    /// it has been taken (see `page_text::SENTINEL`).
    #[wasm_bindgen(js_name = floptleTextSentinel)]
    pub fn text_sentinel() -> String {
        super::page_text::SENTINEL.to_string()
    }

    /// The page's hidden input changed from `before` to `after` (typing,
    /// a Backspace, a keyboard composing or correcting a word): queued for
    /// the next frame as typed text and Backspaces.
    #[wasm_bindgen(js_name = floptleTextChanged)]
    pub fn text_changed(before: &str, after: &str) {
        let evs = super::page_text::diff(before, after);
        PAGE_TEXT.with(|q| q.borrow_mut().extend(evs));
    }

    /// A key the page's input does not turn into text (Enter, Escape, the
    /// arrows), by its DOM `code` or `key`. `false` for a key the game is
    /// not given this way, so the page leaves it to the browser.
    #[wasm_bindgen(js_name = floptleTextKey)]
    pub fn text_key(name: &str, pressed: bool) -> bool {
        let Some(code) = super::page_text::key_code(name) else { return false };
        PAGE_TEXT.with(|q| q.borrow_mut().push(super::page_text::PageText::Key(code, pressed)));
        true
    }

    /// The harness's picture, taken from the canvas inside the frame that
    /// drew it — the one moment a page can read its own WebGPU canvas. A
    /// mapped readback of a copy is the other way, and a headless browser
    /// aborts every map. `false` when the page has no such hook or it failed,
    /// and the readback is tried instead.
    pub(super) fn capture_canvas() -> bool {
        page_capture_canvas().unwrap_or(false)
    }

    /// Ask the page for fullscreen. `false` when the page has no hook (a host
    /// page of someone's own), and the window's own request is the fallback.
    pub(crate) fn page_fullscreen(on: bool) -> bool {
        page_fullscreen_hook(on).is_ok()
    }

    /// Tell the page the way up the game wants (`app.setOrientation`). A
    /// host page of someone's own without the hook simply does not turn.
    pub(crate) fn page_orientation(which: &str) {
        let _ = page_orientation_hook(which);
    }

    /// Place (or hide) the page's full-screen button (`app.setFullscreenButton`).
    pub(crate) fn page_fullscreen_button(at: &str) {
        let _ = page_fullscreen_button_hook(at);
    }

    /// Where the browser's boot has got. The desktop runs the three steps
    /// back to back ([`Player::boot`]); here each is a frame of its own, so
    /// the page gets a frame to paint what it is waiting on before a step
    /// that can hold the tab for seconds.
    #[derive(Default)]
    pub(super) struct Boot {
        step: Step,
        /// The frames drawn so far, as the loading screen counts them.
        reveal: super::reveal::Reveal,
        /// When the game drew its first frame.
        running_since: Option<floptle_core::time::Instant>,
        /// When the last frame ended, and how many models were registered
        /// then — a frame that registered one loaded it.
        last_frame: Option<floptle_core::time::Instant>,
        models: usize,
        /// The page has been told the game is on screen.
        revealed: bool,
    }

    #[derive(Default, PartialEq)]
    enum Step {
        /// Waiting on the browser's device.
        #[default]
        Device,
        /// The device is attached; the project opens next.
        Project,
        /// The project is open; the game starts next.
        Start,
        /// The game is running; the loading screen is up until
        /// [`Player::web_reveal`] takes it down.
        Running,
    }

    /// Say on the loading screen what is being waited on, and in the
    /// transcript when it started.
    pub(super) fn status(text: &str) {
        let _ = page_status(text);
        log(&format!("loading: {text}"));
    }

    /// Does the document hold a pointer lock right now?
    ///
    /// The page's own view of the grab, which is the only reliable one on the
    /// web: the player exits pointer lock with Escape and the browser does not
    /// deliver that keypress, so nothing else in the game ever learns it
    /// happened.
    pub(super) fn pointer_locked() -> bool {
        web_sys::window()
            .and_then(|w| w.document())
            .is_some_and(|d| d.pointer_lock_element().is_some())
    }

    /// A line to the page's transcript — what `eprintln!` cannot do here:
    /// Rust's stderr is a no-op on `wasm32-unknown-unknown`. `false` when the
    /// page defines no `floptleLog` (a host page of someone's own).
    pub(crate) fn log(line: &str) -> bool {
        page_log(line).is_ok()
    }

    /// A frame copied into a mappable buffer, waiting for `due` to arrive.
    pub(super) struct PendingShot {
        pub(super) buf: wgpu::Buffer,
        pub(super) w: u32,
        pub(super) h: u32,
        pub(super) padded: u32,
        pub(super) bgra: bool,
        /// The frame number at which the map may be asked for.
        pub(super) due: u32,
    }

    /// Map the copied frame and hand its pixels to the page. The callback
    /// keeps the buffer alive until the map completes.
    pub(super) fn read_shot(shot: PendingShot) {
        let PendingShot { buf, w, h, padded, bgra, .. } = shot;
        let bpp = 4u32;
        let keep = buf.clone();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            if let Err(e) = r {
                // Say why. A capture that fails silently reads as a build that
                // never drew. (wgpu's own sentence is fixed; the page's
                // `mapAsync` hook keeps the browser's reason alongside it.)
                log(&format!("capture: the frame could not be mapped: {e}"));
                let _ = page_capture(&[], 0, 0);
                return;
            }
            let data = keep.slice(..).get_mapped_range();
            let mut rgba = Vec::with_capacity((w * h * bpp) as usize);
            for y in 0..h {
                let row = (y * padded) as usize;
                for x in 0..w {
                    let i = row + (x * bpp) as usize;
                    if bgra {
                        rgba.extend_from_slice(&[data[i + 2], data[i + 1], data[i], data[i + 3]]);
                    } else {
                        rgba.extend_from_slice(&data[i..i + 4]);
                    }
                }
            }
            drop(data);
            keep.unmap();
            let _ = page_capture(&rgba, w, h);
        });
    }

    /// Start the game whose bundle is mounted (`floptle_vfs::mount`) on
    /// `canvas`, and hand the event loop to the browser. Returns rather than
    /// blocking; the game runs from the page's animation frames.
    ///
    /// The error is one sentence for the page to show: a bundle with no
    /// manifest, or a manifest naming a project that is not in it.
    pub fn start(canvas: web_sys::HtmlCanvasElement) -> Result<(), String> {
        let (manifest, dir) = crate::export::load_game_manifest()
            .ok_or("the game bundle has no floptle-game.ron at its root — it was not made by File ⏵ Export Game…")?;
        let project = dir.join(&manifest.project);
        if !floptle_vfs::is_file(project.join("project.ron")) {
            return Err(format!(
                "the bundle's manifest names {} as the project, and it holds no project.ron",
                project.display()
            ));
        }
        floptle_vfs::open_saves(&manifest.title)?;
        // The Cloud's live region list, so it has arrived by the time the
        // player presses Join. Nothing waits on it.
        floptle_account::regions::prefetch(floptle_account::DEFAULT_BASE);
        let event_loop = EventLoop::new().map_err(|e| format!("no event loop: {e}"))?;
        let build_id = manifest.build.clone();
        let mut app = Player::new(manifest.title, project);
        app.ed.build_id = build_id;
        app.canvas = Some(canvas);
        // A phone or a tablet: the page's main pointer is a finger, so the
        // game can start in its touch layout before the first tap.
        app.ed.touch_device = web_sys::window()
            .and_then(|w| w.match_media("(pointer: coarse)").ok().flatten())
            .is_some_and(|m| m.matches());
        // The harness's frame to photograph, if the page names one.
        let shot_at = page_shot_at().unwrap_or(0);
        if shot_at > 0 {
            app.shot = Some(PathBuf::new());
            app.shot_at = shot_at;
        }
        event_loop.spawn_app(app);
        Ok(())
    }

    impl Player {
        /// One step of the boot per frame, and whether the game is running —
        /// the frame goes on to draw it only then.
        ///
        /// A step that holds the tab (opening the project imports every model;
        /// starting the game runs every script's `start`) is taken in the
        /// frame after the one that announced it, because the page cannot
        /// paint the announcement until control comes back to the browser.
        pub(super) fn web_boot(&mut self) -> bool {
            match self.web_boot.step {
                Step::Running => return true,
                Step::Device => {
                    let Some(mut gpu) = self.pending_gpu.borrow_mut().take() else { return false };
                    // The canvas reached its CSS size while the device request
                    // was in flight, and the `Resized` that announced it found
                    // no device to apply to — so ask the window now, or the
                    // surface stays at the 1x1 it was configured with.
                    if let Some(w) = self.ed.window.as_ref() {
                        let max_side = gpu.device.limits().max_texture_dimension_2d;
                        let (width, height) = crate::surface::window_surface_size(w, max_side);
                        if (width, height) != (gpu.config.width, gpu.config.height) {
                            gpu.resize(width, height);
                        }
                    }
                    // A browser takes the device back when the GPU process
                    // restarts or runs short of memory, and every frame after
                    // that draws nothing: a black page that says nothing. It
                    // says so instead — and what it most often means: the
                    // browser's GPU process stopped, which no reload of the
                    // game's files causes and a reload often gets past (the
                    // browser keeps the shaders it finished compiling).
                    gpu.device.set_device_lost_callback(|reason, message| {
                        if reason != wgpu::DeviceLostReason::Destroyed {
                            let text = super::device_lost_text(if message.is_empty() { "no reason given" } else { message.as_str() });
                            if page_device_lost(&text).is_err() {
                                let _ = page_fatal(&text);
                            }
                        }
                    });
                    self.ed.attach_gpu(gpu);
                    status("loading the game…");
                    self.web_boot.step = Step::Project;
                }
                Step::Project => {
                    self.ed.open_project(self.project.clone());
                    status("starting the game…");
                    self.web_boot.step = Step::Start;
                }
                Step::Start => {
                    self.start_game();
                    log(&format!(
                        "booted: {} at {}x{}, {} nodes",
                        self.title,
                        self.ed.gpu.as_ref().map_or(0, |g| g.config.width),
                        self.ed.gpu.as_ref().map_or(0, |g| g.config.height),
                        self.ed.world.len()
                    ));
                    // The game's first frames load what its scripts asked for
                    // as they started, and can be as long as the start was.
                    status("loading the world…");
                    self.web_boot.step = Step::Running;
                }
            }
            false
        }

        /// After a drawn frame: take the loading screen down once the game
        /// has drawn a few frames and its world has stopped arriving.
        pub(super) fn web_reveal(&mut self) {
            use floptle_core::time::Instant;
            let b = &mut self.web_boot;
            if b.revealed {
                return;
            }
            let now = Instant::now();
            let since = *b.running_since.get_or_insert(now);
            let frame_ms = b.last_frame.map_or(0.0, |t| (now - t).as_secs_f32() * 1000.0);
            b.last_frame = Some(now);
            let models = self.ed.mesh_registry.len();
            let loaded = self.ed.world_loading() || models != b.models;
            b.models = models;
            let Some(shown) = b.reveal.frame(loaded, frame_ms, (now - since).as_secs_f32()) else { return };
            b.revealed = true;
            if shown == super::reveal::Shown::Waited {
                log("loading: still loading after the longest wait; showing the game anyway");
            }
            log(&format!("ready: frame {}", self.frames));
            let _ = page_ready();
        }

        /// The browser's `--shot`: render this frame again into a texture the
        /// engine owns and copy it into a mappable buffer. The map itself is
        /// asked for a few frames later ([`read_shot`], driven from `frame`) —
        /// a map requested in the same task as the copy is legal by the spec
        /// and is rejected in practice, which is the same pattern the bring-up
        /// probe settled on.
        ///
        /// A second render of the same frame rather than a read of the one
        /// presented: a browser's canvas cannot be read back, and its surface
        /// offers neither COPY_SRC nor TEXTURE_BINDING, so there is nothing to
        /// copy from. Named here because the desktop's `--shot` does read the
        /// presented image and the two are therefore not the same guarantee.
        pub(super) fn capture_web(&mut self) {
            let Some(gpu) = self.ed.gpu.as_ref() else { return };
            let (w, h) = (gpu.config.width, gpu.config.height);
            let format = gpu.surface_format();
            let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("player-shot"),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                // TEXTURE_BINDING as well as the obvious two: the game's UI can
                // Sample what has been drawn so far (the capture effect behind a
                // frosted panel), and a target that cannot be sampled makes every
                // such bind group invalid — a wall of errors, and no picture.
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let (depth_view, depth_tex) = (gpu.depth_view().clone(), gpu.depth_texture().clone());
            let elapsed = self.ed.started.map(|s| s.elapsed().as_secs_f32()).unwrap_or(0.0);
            // This target is ours and carries TEXTURE_BINDING, so the UI's
            // backdrop capture works here even where the swapchain's does not.
            self.ed.render_game_into(view, depth_view, Some(depth_tex), [0.0, 0.0], [w as f32, h as f32], elapsed, true, true);
            let Some(gpu) = self.ed.gpu.as_ref() else { return };
            let bpp = 4u32;
            let padded = (w * bpp).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("player-shot-readback"),
                size: (padded * h) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut enc = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("player-shot") });
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo { texture: &tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buf,
                    layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded), rows_per_image: Some(h) },
                },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
            gpu.queue.submit([enc.finish()]);
            let bgra = format.remove_srgb_suffix() == wgpu::TextureFormat::Bgra8Unorm;
            self.pending_shot = Some(PendingShot { buf, w, h, padded, bgra, due: self.frames + 3 });
        }
    }
}

/// What the page says when the browser takes the graphics device back:
/// `why` is the browser's own reason. Almost always the browser's GPU
/// process stopped — ended by its watchdog when one job held it too long,
/// out of memory, or the graphics driver restarting — rather than anything
/// in the game's files, so it says that, and that a reload can get past it.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn device_lost_text(why: &str) -> String {
    format!(
        "The browser's graphics process stopped, and took the game's graphics device with it ({why}). \
         This is the browser or its graphics driver giving up on a job, most often on a slower or \
         integrated GPU, not a fault in the game's files. Reload to try again: the browser keeps the \
         shaders it finished preparing, so a second try often gets further."
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod device_lost_tests {
    #[test]
    fn the_device_lost_text_keeps_the_browsers_reason_and_offers_a_reload() {
        let t = super::device_lost_text("A valid external Instance reference no longer exists.");
        assert!(t.contains("(A valid external Instance reference no longer exists.)"), "{t}");
        assert!(t.contains("Reload"), "{t}");
        assert!(!t.contains("  "), "a line break left a double space: {t}");
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::project_arg;
    use std::path::PathBuf;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_project_path_is_found_among_flags() {
        assert_eq!(project_arg(&args(&["game", "--shot", "a.png", "proj"])), Some(PathBuf::from("proj")));
        assert_eq!(project_arg(&args(&["game", "proj", "--frames", "30"])), Some(PathBuf::from("proj")));
    }

    #[test]
    fn a_flag_value_is_not_a_project() {
        assert_eq!(project_arg(&args(&["game", "--shot", "a.png", "--frames", "30"])), None);
    }

    #[test]
    fn what_steam_appends_to_an_invited_launch_is_not_a_project() {
        assert_eq!(project_arg(&args(&["game", "+connect_lobby", "109775241021923456"])), None);
        assert_eq!(project_arg(&args(&["game", "+join", "ABC123"])), None);
        assert_eq!(project_arg(&args(&["game", "proj", "+join", "ABC123"])), Some(PathBuf::from("proj")));
    }
}
