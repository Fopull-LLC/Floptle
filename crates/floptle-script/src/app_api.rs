//! The Lua `app.*` table: the settings a game offers the person playing it,
//! and quit.
//!
//! ```lua
//! -- a Video tab, in full
//! function start(node)
//!   app.setVsync(save.get("vsync") or "On")
//!   app.setRetroHeight(save.get("pixelHeight") or app.retroHeight())
//! end
//!
//! function onQuit()
//!   save.flush()
//!   app.quit()
//! end
//! ```
//!
//! Most of the script surface simulates a world. This is the other kind: what
//! the game presents to a player and lets them change, alongside the audio
//! mixer (`audio.track`), the accessibility settings (`access.*`) and the
//! scene's post-processing (`node:getComponent("PostProcess")`).
//!
//! Vsync and the retro presentation live in `project.ron`, which ships to
//! everybody who plays, so a script changing one changes it for the run and
//! Stop puts the project back as it was, the rule `audio.track(…):setVolume`
//! follows too. Persisting a player's choice is the game's job, through
//! `save.*`, the only place a per-player setting belongs.

use std::cell::RefCell;
use std::rc::Rc;

use mlua::Lua;

/// How finished frames reach the display.
///
/// The API's own copy of the three modes, in the API's own crate. The file
/// format has its own (`floptle_scene::VsyncDoc`) and so does the renderer
/// (`floptle_render::Vsync`); each is one `match` from the next, and each is
/// owned by the layer that has to be able to change independently — the same
/// split every `…Doc` type in this engine already makes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Vsync {
    /// Every frame shown, in order, at the display's cadence.
    #[default]
    On,
    /// Render freely; the display takes the newest frame each refresh.
    Adaptive,
    /// Present the instant a frame is ready, tearing and all.
    Off,
}

impl Vsync {
    /// The name `project.ron` uses, which is the name a script says.
    pub fn name(self) -> &'static str {
        match self {
            Vsync::On => "On",
            Vsync::Adaptive => "Adaptive",
            Vsync::Off => "Off",
        }
    }

    /// Parse a name a script wrote. Case-insensitive, because "on" is what
    /// somebody types and refusing it would teach nothing.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "on" => Some(Vsync::On),
            "adaptive" => Some(Vsync::Adaptive),
            "off" => Some(Vsync::Off),
            _ => None,
        }
    }
}

/// How the 3D scene smooths its edges, the API's own copy (the file has
/// `floptle_scene::AntialiasDoc`), for the same reason as [`Vsync`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Antialias {
    #[default]
    Off,
    /// One pass over the finished picture that blends the steps of each edge.
    Fxaa,
}

impl Antialias {
    /// The name `project.ron` uses, which is the name a script says.
    pub fn name(self) -> &'static str {
        match self {
            Antialias::Off => "Off",
            Antialias::Fxaa => "Fxaa",
        }
    }

    /// Parse a name a script wrote, case-insensitively.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Antialias::Off),
            "fxaa" => Some(Antialias::Fxaa),
            _ => None,
        }
    }
}

/// Where `app.setFullscreenButton` can put a web page's full-screen button.
pub const FULLSCREEN_BUTTON_PLACES: [&str; 7] = ["topRight", "topLeft", "top", "bottomRight", "bottomLeft", "bottom", "hidden"];

/// The debug views `app.setDebugView` knows, in the renderer's order: what the
/// surfaces are drawn as instead of how they are lit.
pub const DEBUG_VIEWS: [&str; 3] = ["off", "normals", "faces"];

/// What the game currently is — fed by the driver, read by `app.*`.
#[derive(Clone, Debug, Default)]
pub struct AppInfo {
    /// The game's title, for a menu to put at the top of itself.
    pub title: String,
    /// The engine version this build was made with.
    pub version: String,
    pub vsync: Vsync,
    /// Whether the retro presentation — compositing small and upscaling — is on.
    pub retro: bool,
    /// The internal height it composites at, in pixels. This engine's version of
    /// "resolution": in a pixel-art game it is the setting a player means.
    pub retro_height: u32,
    /// Upscale by a whole number and letterbox, rather than stretching.
    pub retro_integer_scale: bool,
    /// The fraction of the window the 3D scene renders at (1 = native).
    pub render_scale: f32,
    /// The most pixels the scene renders at before the render scale, in
    /// force on this platform: the project's `max_scene_pixels` or the
    /// engine's default for the platform. 0 is no limit.
    pub max_scene_pixels: u32,
    /// The size the scene renders at this frame, in pixels: the window's,
    /// less the pixel limit, the render scale and retro mode.
    pub scene_size: (u32, u32),
    /// How hard the upscale from a render scale below 1 sharpens, 0..=1.
    pub render_sharpness: f32,
    /// The debug view drawn in place of the shading, by its name
    /// ([`DEBUG_VIEWS`]): "off" for none.
    pub debug_view: &'static str,
    /// How edges are smoothed.
    pub antialias: Antialias,
    /// Texture quality: 0 High, 1 Medium, 2 Low (see [`TEXTURE_QUALITIES`]).
    pub texture_quality: u32,
    /// Anisotropic filtering: 1, 2, 4, 8 or 16 (see [`ANISOTROPY_LEVELS`]).
    pub anisotropy: u32,
    /// 2D lighting quality: 0 High, 1 Medium, 2 Low (see [`LIGHT_2D_QUALITIES`]).
    pub light_2d_quality: u32,
    /// Lean shaders switched off (`lean_shaders: Some(false)` in project.ron,
    /// or `app.setLeanShaders(false)`): everything draws through the full
    /// shaders. Stored this way round so the default is on.
    pub lean_shaders_off: bool,
    /// The vector picture cache: its settings and what it holds.
    pub svg_cache: SvgCacheInfo,
    /// Texture streaming: its settings and what it holds.
    pub texture_stream: TextureStreamInfo,
    /// Whether the game's window currently covers the screen. Always `false`
    /// where there is no window (`floptle run`).
    pub fullscreen: bool,
    /// Whether this game can be made to cover the screen at all: a build's own
    /// window can; a browser can only where the page may go full screen (not
    /// an iPhone's Safari, which has no full screen for a page, nor a frame
    /// the host page did not allow it in).
    pub fullscreen_available: bool,
    /// The most frames a second the game draws, 0 for no cap.
    pub frame_cap: f32,
    /// The display's refresh rate in Hz, `None` where there is no display or it
    /// has not said yet.
    pub refresh_hz: Option<f32>,
    /// Whether the engine is choosing the render scale itself.
    pub dynamic_resolution: bool,
    /// Whether the player's main pointer is a finger: a phone or tablet in a
    /// browser, or any screen that has been touched.
    pub touch: bool,
    /// The displays the window could be on, in the order the system lists
    /// them. Empty where there is no window (`floptle run`). Shared, because
    /// it changes when a monitor is plugged in, not every frame.
    pub monitors: Rc<Vec<MonitorInfo>>,
    /// Every full-screen mode of every monitor, `monitor` naming which.
    pub display_modes: Rc<Vec<DisplayMode>>,
}

/// One display, as `app.monitors()` lists it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitorInfo {
    /// What the system calls it, or "" where it says nothing.
    pub name: String,
    /// Its current size in physical pixels.
    pub width: u32,
    pub height: u32,
    /// Its current refresh rate in Hz, where it says.
    pub refresh: Option<f32>,
    /// Its top-left corner on the desktop, in physical pixels.
    pub x: i32,
    pub y: i32,
    /// The window is on this one.
    pub current: bool,
}

/// One full-screen video mode a monitor offers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    /// Hz.
    pub refresh: f32,
    /// 1-based, into `monitors`.
    pub monitor: usize,
}

/// What `app.setDisplayMode{...}` asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayModeRequest {
    pub width: u32,
    pub height: u32,
    /// Hz; `None` takes the highest the monitor offers at that size.
    pub refresh: Option<f32>,
    /// 1-based; `None` is the monitor the window is on.
    pub monitor: Option<usize>,
    /// Exclusive full screen at this mode, or a window this size; `None`
    /// keeps whichever the game is in now.
    pub fullscreen: Option<bool>,
}

/// Every key `app.setDisplayMode{...}` reads.
pub const DISPLAY_MODE_KEYS: &[&str] = &["width", "height", "refresh", "monitor", "fullscreen"];

/// The mode in `modes` a request means: that monitor and size, at the refresh
/// asked for (nearest within half a hertz) or else the highest offered.
pub fn pick_mode(modes: &[DisplayMode], monitor: usize, width: u32, height: u32, refresh: Option<f32>) -> Option<DisplayMode> {
    let at_size = modes.iter().filter(|m| m.monitor == monitor && m.width == width && m.height == height);
    match refresh {
        Some(hz) => at_size
            .filter(|m| (m.refresh - hz).abs() <= 0.5)
            .min_by(|a, b| (a.refresh - hz).abs().total_cmp(&(b.refresh - hz).abs()))
            .copied(),
        None => at_size.max_by(|a, b| a.refresh.total_cmp(&b.refresh)).copied(),
    }
}

/// What a script asked the driver to change or do this frame.
///
/// A request rather than a direct write, like `space.warp` and `physics.pause`
/// before it: every one of these touches something the driver owns (the swap
/// chain, a GPU target, the event loop), and none of them can be done from
/// inside a Lua call.
#[derive(Clone, Debug, Default)]
pub struct AppRequests {
    /// End the game. What that means is the driver's call — see the module docs
    /// in the editor's `app_settings`.
    pub quit: bool,
    pub vsync: Option<Vsync>,
    pub retro: Option<bool>,
    pub retro_height: Option<u32>,
    pub retro_integer_scale: Option<bool>,
    pub render_scale: Option<f32>,
    /// `app.setMaxScenePixels`: `Some(None)` is the engine's default back,
    /// `Some(Some(0))` no limit.
    pub max_scene_pixels: Option<Option<u32>>,
    pub render_sharpness: Option<f32>,
    /// A debug view by its index in [`DEBUG_VIEWS`], from `app.setDebugView`.
    pub debug_view: Option<usize>,
    pub antialias: Option<Antialias>,
    /// Cover the screen (borderless, on the monitor the window is on), or
    /// go back to a window.
    pub fullscreen: Option<bool>,
    /// The way up the game wants a phone held while it covers the screen
    /// (`app.setOrientation`): "landscape", "portrait" or "any".
    pub orientation: Option<&'static str>,
    /// Where a web page puts its full-screen button (`app.setFullscreenButton`):
    /// one of [`FULLSCREEN_BUTTON_PLACES`], or "hidden" for a game with its own.
    pub fullscreen_button: Option<&'static str>,
    /// A frame cap in frames a second; 0 removes it.
    pub frame_cap: Option<f32>,
    /// Turn dynamic resolution on with these settings, or off (`Some(None)`).
    pub dynamic_resolution: Option<Option<DynResSpec>>,
    /// A resolution, refresh rate and monitor, from `app.setDisplayMode`.
    pub display_mode: Option<DisplayModeRequest>,
    /// Texture quality, from `app.setTextureQuality`: how many top mip
    /// levels a mipmapped picture loses (0 High, 1 Medium, 2 Low).
    pub texture_quality: Option<u32>,
    /// Anisotropic filtering, from `app.setAnisotropy`.
    pub anisotropy: Option<u32>,
    /// 2D lighting quality, from `app.setLight2dQuality` (0 High, 1 Medium, 2 Low).
    pub light_2d_quality: Option<u32>,
    /// Lean shaders on or off, from `app.setLeanShaders`.
    pub lean_shaders: Option<bool>,
    /// New vector picture cache settings, from `app.setSvgCache`.
    pub svg_cache: Option<SvgCacheRequest>,
    /// New texture streaming settings, from `app.setTextureStreaming`.
    pub texture_stream: Option<TextureStreamRequest>,
    /// Text for the system clipboard, from `app.copyText`.
    pub copy_text: Option<String>,
    /// Open the player's own folder (`app.dataPath`) in the system's file
    /// browser, from `app.showDataFolder`.
    pub show_data_folder: bool,
}

/// What `app.svgCache()` reads: the vector picture cache's settings and what
/// it holds now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SvgCacheInfo {
    /// Seconds a picture may go undrawn before it rests at its authored size.
    pub idle_seconds: f32,
    /// The memory budget in MiB; 0 is none.
    pub budget_mb: u32,
    /// How sharp pictures are drawn for the screen, as a share of the pixels
    /// they cover there (0.25..=1).
    pub detail: f32,
    /// Vector pictures loaded.
    pub pictures: usize,
    /// How many are drawn bigger than their authored size now.
    pub enlarged: usize,
    /// Sheet cells drawn on their own.
    pub cells: usize,
    /// The bytes their pixels hold on the GPU.
    pub bytes: u64,
    /// Pictures drawn again at a new size, since start.
    pub rerasters: u64,
    /// Pictures let go of, since start.
    pub evictions: u64,
}

/// `app.setSvgCache{ idleSeconds =, budgetMb =, detail = }`: each field
/// changes only when given.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SvgCacheRequest {
    pub idle_seconds: Option<f32>,
    pub budget_mb: Option<u32>,
    pub detail: Option<f32>,
}

/// What `app.textureStreaming()` reads: whether the scene's pictures are
/// streamed, its settings, and how far along the pictures the switched-on
/// nodes near the camera wear are.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextureStreamInfo {
    pub on: bool,
    /// Whether it is streaming now: on, the game playing, and a GPU to stream
    /// to (never under `floptle run` or on a dedicated server).
    pub active: bool,
    /// Units from the camera within which a node's pictures are loaded; 0 is
    /// no limit.
    pub radius: f32,
    /// Seconds a picture nothing near wears is kept before it is let go of.
    pub unload_seconds: f32,
    /// Pictures the switched-on nodes near the camera wear now.
    pub wanted: usize,
    /// Of those, the ones not on the GPU yet (being read, or waiting their
    /// turn to upload).
    pub pending: usize,
    /// Streamed pictures on the GPU now, and the bytes they hold.
    pub resident: usize,
    pub resident_bytes: u64,
    /// Pictures streamed in, and let go of, since start.
    pub loads: u64,
    pub unloads: u64,
}

/// `app.setTextureStreaming{ on =, radius =, unloadSeconds = }`: each field
/// changes only when given.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextureStreamRequest {
    pub on: Option<bool>,
    pub radius: Option<f32>,
    pub unload_seconds: Option<f32>,
}

/// Every key `app.setTextureStreaming{...}` reads.
pub const TEXTURE_STREAM_KEYS: &[&str] = &["on", "radius", "unloadSeconds"];

/// Every key `app.setSvgCache{...}` reads.
pub const SVG_CACHE_KEYS: &[&str] = &["idleSeconds", "budgetMb", "detail"];

/// The least `app.setSvgCache{ detail = }` takes: a quarter of the on-screen
/// size on each side.
pub const SVG_DETAIL_MIN: f32 = 0.25;

/// The 2D lighting qualities `app.setLight2dQuality` takes.
pub const LIGHT_2D_QUALITIES: [&str; 3] = ["High", "Medium", "Low"];

impl AppRequests {
    /// Nothing asked for. Lets the driver skip the whole apply path on the
    /// ordinary frame, which is every frame but the one somebody clicks in.
    pub fn is_empty(&self) -> bool {
        !self.quit
            && !self.show_data_folder
            && self.copy_text.is_none()
            && self.vsync.is_none()
            && self.retro.is_none()
            && self.retro_height.is_none()
            && self.retro_integer_scale.is_none()
            && self.render_scale.is_none()
            && self.max_scene_pixels.is_none()
            && self.render_sharpness.is_none()
            && self.debug_view.is_none()
            && self.antialias.is_none()
            && self.fullscreen.is_none()
            && self.orientation.is_none()
            && self.fullscreen_button.is_none()
            && self.frame_cap.is_none()
            && self.dynamic_resolution.is_none()
            && self.display_mode.is_none()
            && self.texture_quality.is_none()
            && self.anisotropy.is_none()
            && self.light_2d_quality.is_none()
            && self.lean_shaders.is_none()
            && self.svg_cache.is_none()
            && self.texture_stream.is_none()
    }
}

/// The texture qualities `app.setTextureQuality` takes, by how many top mip
/// levels each leaves out.
pub const TEXTURE_QUALITIES: [&str; 3] = ["High", "Medium", "Low"];

/// The anisotropic filtering levels `app.setAnisotropy` takes.
pub const ANISOTROPY_LEVELS: [u32; 5] = [1, 2, 4, 8, 16];

/// What `app.setDynamicResolution{...}` asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DynResSpec {
    /// The GPU time a frame should fit in, ms. `None`: the frame's own period,
    /// from the frame cap or else the display, with a tenth kept spare.
    pub target_ms: Option<f32>,
    /// The lowest render scale it may choose.
    pub min: f32,
    /// The highest.
    pub max: f32,
}

/// Every key `app.setDynamicResolution{...}` reads.
pub const DYNRES_KEYS: &[&str] = &["targetMs", "min", "max"];

/// The frame caps `app.setFrameCap` accepts, besides 0 (no cap).
pub const FRAME_CAP_MIN: f32 = 10.0;
pub const FRAME_CAP_MAX: f32 = 1000.0;

/// Chooses a render scale each frame from how long the GPU took.
///
/// The render scale is the one quality lever that moves GPU time in
/// proportion, since pixels go as its square. Steps are 5%, and sized so one
/// step down is enough for most overruns (the step to `scale·√(budget/gpu)`).
/// Down as soon as a frame overruns, up only after a second and a half of
/// frames well inside the budget, so it settles rather than hunting. After a
/// change it waits a quarter second: GPU timings land a few frames late, and
/// the frames already in flight were drawn at the old scale.
///
/// **A step up that overran is not tried again a second and a half later.**
/// A GPU whose frames sit near the budget at one scale and over it one step
/// up would otherwise hunt between the two for the whole session: up after
/// the calm, an overrun (a missed refresh, so a visible hitch) and a step
/// back down, again and again, every two seconds or so, each step also
/// re-making the scene's render targets. So the calm a step up needs doubles
/// each time a step up is followed by an overrun within
/// [`Self::FAILED_UP_SECS`], to at most [`Self::MAX_CALM_SECS`], and comes
/// back to a second and a half once a step up has held for
/// [`Self::HELD_UP_SECS`].
#[derive(Clone, Debug)]
pub struct DynamicResolution {
    pub spec: DynResSpec,
    scale: f32,
    calm_for: f32,
    hold: f32,
    /// The calm a step up waits for now, seconds.
    calm_needed: f32,
    /// Seconds since the last step up, while it has not overrun; `None`
    /// before any, and after one overran.
    since_up: Option<f32>,
}

impl DynamicResolution {
    /// One step, as a fraction of the window.
    pub const STEP: f32 = 0.05;
    /// The calm a step up waits for, seconds, before any step up has failed.
    pub const CALM_SECS: f32 = 1.5;
    /// The longest a step up waits after failing again and again.
    pub const MAX_CALM_SECS: f32 = 24.0;
    /// An overrun this soon after a step up means the step up failed.
    pub const FAILED_UP_SECS: f32 = 4.0;
    /// A step up that ran this long without an overrun held.
    pub const HELD_UP_SECS: f32 = 10.0;

    pub fn new(spec: DynResSpec, scale: f32) -> Self {
        Self {
            spec,
            scale: scale.clamp(spec.min, spec.max),
            calm_for: 0.0,
            hold: 0.0,
            calm_needed: Self::CALM_SECS,
            since_up: None,
        }
    }

    /// The calm the next step up waits for, seconds.
    pub fn calm_needed(&self) -> f32 {
        self.calm_needed
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// The budget a frame has: the one asked for, else 90% of `period_ms`.
    pub fn budget_ms(&self, period_ms: f32) -> f32 {
        self.spec.target_ms.unwrap_or(if period_ms > 0.0 { period_ms * 0.9 } else { 1000.0 / 60.0 * 0.9 })
    }

    /// Feed one frame's GPU time. Returns the new scale when it changes.
    pub fn update(&mut self, gpu_ms: f32, period_ms: f32, dt: f32) -> Option<f32> {
        if !gpu_ms.is_finite() || gpu_ms <= 0.0 {
            return None;
        }
        self.hold = (self.hold - dt).max(0.0);
        if let Some(t) = self.since_up.as_mut() {
            *t += dt;
            if *t >= Self::HELD_UP_SECS {
                self.since_up = None;
                self.calm_needed = Self::CALM_SECS;
            }
        }
        let budget = self.budget_ms(period_ms);
        let quantize = |s: f32| (s / Self::STEP).round() * Self::STEP;
        let before = self.scale;
        let mut up = false;
        if gpu_ms > budget {
            self.calm_for = 0.0;
            if self.hold > 0.0 {
                return None;
            }
            let want = quantize(self.scale * (budget / gpu_ms).sqrt()).min(self.scale - Self::STEP);
            self.scale = want.max(self.spec.min);
            // The scale stepped up to overran: wait longer before trying it again.
            if self.since_up.take().is_some_and(|t| t < Self::FAILED_UP_SECS) {
                self.calm_needed = (self.calm_needed * 2.0).min(Self::MAX_CALM_SECS);
            }
        } else if gpu_ms < budget * 0.7 {
            self.calm_for += dt;
            if self.calm_for < self.calm_needed || self.hold > 0.0 {
                return None;
            }
            self.calm_for = 0.0;
            self.scale = (quantize(self.scale) + Self::STEP).min(self.spec.max);
            up = true;
        } else {
            self.calm_for = 0.0;
        }
        if (self.scale - before).abs() > 1e-4 {
            self.hold = 0.25;
            if up {
                self.since_up = Some(0.0);
            }
            Some(self.scale)
        } else {
            self.scale = before;
            None
        }
    }
}

pub type SharedAppInfo = Rc<RefCell<AppInfo>>;
pub type SharedAppRequests = Rc<RefCell<AppRequests>>;

/// The smallest render scale `app.setRenderScale` accepts: a sixteenth of the
/// pixels. Below that the picture is mush on any screen.
pub const RENDER_SCALE_MIN: f32 = 0.25;

/// The smallest internal height worth compositing at, and the largest.
///
/// Refused rather than clamped, the way `access.setTextScale` refuses: a
/// settings slider hands over a number it already bounded, so one outside the
/// range means the caller computed it wrong — and a silently clamped value is a
/// slider that appears to stop working.
pub const RETRO_HEIGHT_MIN: u32 = 32;
pub const RETRO_HEIGHT_MAX: u32 = 4320;

/// `app.platform()`: `"windows"`, `"macos"`, `"linux"` or `"web"`, else the
/// operating system's own name.
pub fn platform() -> &'static str {
    if cfg!(target_arch = "wasm32") { "web" } else { std::env::consts::OS }
}

/// Install the `app` global.
/// Seconds since the first time anything asked, on a clock that only goes
/// forward.
fn wall_clock() -> f64 {
    static START: std::sync::OnceLock<floptle_core::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(floptle_core::time::Instant::now).elapsed().as_secs_f64()
}

pub fn install(lua: &Lua, info: &SharedAppInfo, req: &SharedAppRequests) -> mlua::Result<()> {
    let t = lua.create_table()?;

    // --- quit ---------------------------------------------------------------
    {
        let r = req.clone();
        t.set(
            "quit",
            lua.create_function(move |_, ()| {
                r.borrow_mut().quit = true;
                Ok(())
            })?,
        )?;
    }

    // app.copyText(text) — put text on the system clipboard, for a screen
    // whose whole point is "send us this" (a performance report, a bug
    // report's details, a share code). Applied after the scripts' pass.
    {
        let r = req.clone();
        t.set(
            "copyText",
            lua.create_function(move |_, text: mlua::String| {
                r.borrow_mut().copy_text = Some(text.to_string_lossy().to_string());
                Ok(true)
            })?,
        )?;
    }
    // app.showDataFolder() — open the player's own folder (where `user://`
    // points, `app.dataPath()`) in the system's file browser, so a file the
    // game wrote there can be found and sent. false in a browser, which has
    // no folder to open.
    {
        let r = req.clone();
        t.set(
            "showDataFolder",
            lua.create_function(move |_, ()| {
                if cfg!(target_arch = "wasm32") {
                    return Ok(false);
                }
                r.borrow_mut().show_data_folder = true;
                Ok(true)
            })?,
        )?;
    }

    // --- what this game is --------------------------------------------------
    // Where it is running. A browser build has no sockets of its own and no
    // file system a player can open, so a game hides what a page cannot do
    // instead of showing a button that does nothing.
    t.set("platform", lua.create_function(|_, ()| Ok(platform()))?)?;
    // app.wallClock() → seconds on a monotonic wall clock, from an arbitrary
    // start. For timing and time-slicing a script's own work: `os.clock` is
    // the process's CPU time summed over every thread, which on a busy engine
    // runs several times faster than the wall, and `time` is the game's clock,
    // which stands still within a frame.
    t.set("wallClock", lua.create_function(|_, ()| Ok(wall_clock()))?)?;
    t.set("isWeb", lua.create_function(|_, ()| Ok(cfg!(target_arch = "wasm32")))?)?;
    {
        let i = info.clone();
        t.set("isTouch", lua.create_function(move |_, ()| Ok(i.borrow().touch))?)?;
    }
    {
        let i = info.clone();
        t.set("title", lua.create_function(move |_, ()| Ok(i.borrow().title.clone()))?)?;
    }
    {
        let i = info.clone();
        t.set("version", lua.create_function(move |_, ()| Ok(i.borrow().version.clone()))?)?;
    }

    // --- vsync --------------------------------------------------------------
    {
        let i = info.clone();
        t.set("vsync", lua.create_function(move |_, ()| Ok(i.borrow().vsync.name()))?)?;
    }
    {
        // app.textureQuality() / app.setTextureQuality("High"|"Medium"|"Low"):
        // a settings screen's texture quality. Medium halves a smooth
        // (mipmapped) texture's sides on the GPU, a quarter of its memory, and
        // Low quarters them; pixel-art and UI images are left whole. For this
        // session, as the other video settings are: keep the player's choice
        // with save.* and set it again at start.
        let i = info.clone();
        t.set(
            "textureQuality",
            lua.create_function(move |_, ()| Ok(TEXTURE_QUALITIES[(i.borrow().texture_quality as usize).min(2)]))?,
        )?;
        let (r, i) = (req.clone(), info.clone());
        t.set(
            "setTextureQuality",
            lua.create_function(move |_, q: String| {
                let Some(n) = TEXTURE_QUALITIES.iter().position(|m| m.eq_ignore_ascii_case(&q)) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setTextureQuality({q:?}) — the qualities are \"High\", \"Medium\" and \"Low\""
                    )));
                };
                r.borrow_mut().texture_quality = Some(n as u32);
                i.borrow_mut().texture_quality = n as u32;
                Ok(())
            })?,
        )?;
    }
    {
        // app.anisotropy() / app.setAnisotropy(1|2|4|8|16): a settings
        // screen's texture filtering. How many samples a mipmapped texture
        // takes along ground or water seen at a grazing angle, so it keeps
        // its detail into the distance. For this session, as the other video
        // settings are; the project's own setting is the default.
        let i = info.clone();
        t.set("anisotropy", lua.create_function(move |_, ()| Ok(i.borrow().anisotropy))?)?;
        let (r, i) = (req.clone(), info.clone());
        t.set(
            "setAnisotropy",
            lua.create_function(move |_, n: f64| {
                let Some(&level) = ANISOTROPY_LEVELS.iter().find(|&&l| f64::from(l) == n) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setAnisotropy({n}) — the levels are 1, 2, 4, 8 and 16 (1 is off)"
                    )));
                };
                r.borrow_mut().anisotropy = Some(level);
                i.borrow_mut().anisotropy = level;
                Ok(())
            })?,
        )?;
    }
    {
        // app.light2dQuality() / app.setLight2dQuality("High"|"Medium"|"Low"):
        // a settings screen's lighting quality for a flat (2D-lit) scene.
        // Every light and every shadow stays; Medium and Low draw the flat
        // surfaces into the lighting's G-buffer in fewer layers, and Low
        // spaces the shadow march's samples twice as far apart. For this
        // session, as the other video settings are.
        let i = info.clone();
        t.set(
            "light2dQuality",
            lua.create_function(move |_, ()| Ok(LIGHT_2D_QUALITIES[(i.borrow().light_2d_quality as usize).min(2)]))?,
        )?;
        let (r, i) = (req.clone(), info.clone());
        t.set(
            "setLight2dQuality",
            lua.create_function(move |_, q: String| {
                let Some(n) = LIGHT_2D_QUALITIES.iter().position(|m| m.eq_ignore_ascii_case(&q)) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setLight2dQuality({q:?}) — the qualities are \"High\", \"Medium\" and \"Low\""
                    )));
                };
                r.borrow_mut().light_2d_quality = Some(n as u32);
                i.borrow_mut().light_2d_quality = n as u32;
                Ok(())
            })?,
        )?;
    }
    {
        // app.leanShaders() / app.setLeanShaders(on): whether the renderer
        // may draw through its lean builds (the sprite shader for unlit
        // buckets, material shaders with the fog compiled out) in frames
        // without fog. Off draws everything through the full shaders: an A/B
        // switch for comparing the two, never needed for a correct picture.
        // perf.counts().fullBecause.forced counts the draws it moved.
        let i = info.clone();
        t.set("leanShaders", lua.create_function(move |_, ()| Ok(!i.borrow().lean_shaders_off))?)?;
        let (r, i) = (req.clone(), info.clone());
        t.set(
            "setLeanShaders",
            lua.create_function(move |_, on: mlua::Value| {
                let mlua::Value::Boolean(on) = on else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setLeanShaders({}) — takes true or false",
                        on.type_name()
                    )));
                };
                r.borrow_mut().lean_shaders = Some(on);
                i.borrow_mut().lean_shaders_off = !on;
                Ok(())
            })?,
        )?;
    }
    {
        // app.svgCache() / app.setSvgCache{ idleSeconds =, budgetMb = }: how
        // long a vector picture nothing draws keeps the pixels it was drawn
        // at for the screen, and the memory those pixels may hold before
        // pictures nothing draws are cut down further. For this session.
        let i = info.clone();
        t.set(
            "svgCache",
            lua.create_function(move |lua, ()| {
                let c = i.borrow().svg_cache;
                let t = lua.create_table()?;
                t.set("idleSeconds", c.idle_seconds)?;
                t.set("budgetMb", c.budget_mb)?;
                t.set("detail", c.detail)?;
                t.set("pictures", c.pictures)?;
                t.set("enlarged", c.enlarged)?;
                t.set("cells", c.cells)?;
                t.set("bytes", c.bytes)?;
                t.set("rerasters", c.rerasters)?;
                t.set("evictions", c.evictions)?;
                Ok(t)
            })?,
        )?;
        let (r, i) = (req.clone(), info.clone());
        t.set(
            "setSvgCache",
            lua.create_function(move |_, opts: mlua::Table| {
                for pair in opts.clone().pairs::<mlua::Value, mlua::Value>() {
                    let (k, _) = pair?;
                    let name = k.as_str().map(|s| s.to_string()).unwrap_or_default();
                    if !SVG_CACHE_KEYS.contains(&name.as_str()) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "app.setSvgCache: no setting {name:?} — the settings are idleSeconds, budgetMb and detail"
                        )));
                    }
                }
                let idle: Option<f64> = opts.get("idleSeconds")?;
                let budget: Option<f64> = opts.get("budgetMb")?;
                let detail: Option<f64> = opts.get("detail")?;
                if let Some(v) = detail
                    && !(v.is_finite() && (f64::from(SVG_DETAIL_MIN)..=1.0).contains(&v))
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setSvgCache: detail is {v} — give a share of the on-screen size from 0.25 to 1"
                    )));
                }
                if let Some(v) = idle
                    && !(v.is_finite() && v >= 0.0)
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setSvgCache: idleSeconds is {v} — give a number of seconds, 0 or more (0 never lets go)"
                    )));
                }
                if let Some(v) = budget
                    && !(v.is_finite() && v >= 0.0)
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setSvgCache: budgetMb is {v} — give a number of MiB, 0 or more (0 is no budget)"
                    )));
                }
                let ask = SvgCacheRequest {
                    idle_seconds: idle.map(|v| v as f32),
                    budget_mb: budget.map(|v| v.round().min(f64::from(u32::MAX)) as u32),
                    detail: detail.map(|v| v as f32),
                };
                let mut info = i.borrow_mut();
                if let Some(v) = ask.idle_seconds {
                    info.svg_cache.idle_seconds = v;
                }
                if let Some(v) = ask.budget_mb {
                    info.svg_cache.budget_mb = v;
                }
                if let Some(v) = ask.detail {
                    info.svg_cache.detail = v;
                }
                r.borrow_mut().svg_cache = Some(ask);
                Ok(())
            })?,
        )?;
    }
    {
        // app.textureStreaming() / app.setTextureStreaming{ on =, radius =,
        // unloadSeconds = }: the scene's pictures loaded off the frame, only
        // for switched-on nodes near the camera, and let go of once nothing
        // near wears them. For this session.
        let i = info.clone();
        t.set(
            "textureStreaming",
            lua.create_function(move |lua, ()| {
                let c = i.borrow().texture_stream;
                let t = lua.create_table()?;
                t.set("on", c.on)?;
                t.set("active", c.active)?;
                t.set("radius", c.radius)?;
                t.set("unloadSeconds", c.unload_seconds)?;
                t.set("wanted", c.wanted)?;
                t.set("pending", c.pending)?;
                t.set("resident", c.resident)?;
                t.set("residentBytes", c.resident_bytes)?;
                t.set("loads", c.loads)?;
                t.set("unloads", c.unloads)?;
                Ok(t)
            })?,
        )?;
        let (r, i) = (req.clone(), info.clone());
        t.set(
            "setTextureStreaming",
            lua.create_function(move |_, opts: mlua::Table| {
                for pair in opts.clone().pairs::<mlua::Value, mlua::Value>() {
                    let (k, _) = pair?;
                    let name = k.as_str().map(|s| s.to_string()).unwrap_or_default();
                    if !TEXTURE_STREAM_KEYS.contains(&name.as_str()) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "app.setTextureStreaming: no setting {name:?} — the settings are on, radius and unloadSeconds"
                        )));
                    }
                }
                let on: Option<bool> = opts.get("on")?;
                let radius: Option<f64> = opts.get("radius")?;
                let unload: Option<f64> = opts.get("unloadSeconds")?;
                if let Some(v) = radius
                    && !(v.is_finite() && v >= 0.0)
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setTextureStreaming: radius is {v} — give a distance in units, 0 or more (0 is no limit)"
                    )));
                }
                if let Some(v) = unload
                    && !(v.is_finite() && v >= 0.0)
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setTextureStreaming: unloadSeconds is {v} — give a number of seconds, 0 or more"
                    )));
                }
                let ask = TextureStreamRequest { on, radius: radius.map(|v| v as f32), unload_seconds: unload.map(|v| v as f32) };
                let mut info = i.borrow_mut();
                if let Some(v) = ask.on {
                    info.texture_stream.on = v;
                }
                if let Some(v) = ask.radius {
                    info.texture_stream.radius = v;
                }
                if let Some(v) = ask.unload_seconds {
                    info.texture_stream.unload_seconds = v;
                }
                r.borrow_mut().texture_stream = Some(ask);
                Ok(())
            })?,
        )?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setVsync",
            lua.create_function(move |_, mode: String| {
                // Named rather than ignored. A misspelled mode that silently did
                // nothing is a settings menu whose control appears to work and
                // does not — the same failure an unknown layer name is refused
                // for.
                let Some(v) = Vsync::parse(&mode) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setVsync({mode:?}) — the modes are \"On\", \"Adaptive\" and \"Off\""
                    )));
                };
                r.borrow_mut().vsync = Some(v);
                // Answered immediately by `app.vsync()`, so a menu that reads
                // back what it just set shows the new value on the same frame
                // rather than the old one. The driver still has to apply it.
                i.borrow_mut().vsync = v;
                Ok(())
            })?,
        )?;
    }

    // --- anti-aliasing ------------------------------------------------------
    {
        let i = info.clone();
        t.set("antialias", lua.create_function(move |_, ()| Ok(i.borrow().antialias.name()))?)?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setAntialias",
            lua.create_function(move |_, mode: String| {
                let Some(a) = Antialias::parse(&mode) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setAntialias({mode:?}) — the modes are \"Fxaa\" and \"Off\""
                    )));
                };
                r.borrow_mut().antialias = Some(a);
                i.borrow_mut().antialias = a;
                Ok(())
            })?,
        )?;
    }

    // --- the retro presentation ---------------------------------------------
    {
        let i = info.clone();
        t.set("retro", lua.create_function(move |_, ()| Ok(i.borrow().retro))?)?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setRetro",
            lua.create_function(move |_, on: bool| {
                r.borrow_mut().retro = Some(on);
                i.borrow_mut().retro = on;
                Ok(())
            })?,
        )?;
    }
    {
        let i = info.clone();
        t.set("retroHeight", lua.create_function(move |_, ()| Ok(i.borrow().retro_height))?)?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setRetroHeight",
            lua.create_function(move |_, px: i64| {
                if !(RETRO_HEIGHT_MIN as i64..=RETRO_HEIGHT_MAX as i64).contains(&px) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setRetroHeight({px}) — between {RETRO_HEIGHT_MIN} and \
                         {RETRO_HEIGHT_MAX} pixels"
                    )));
                }
                r.borrow_mut().retro_height = Some(px as u32);
                i.borrow_mut().retro_height = px as u32;
                Ok(())
            })?,
        )?;
    }
    {
        let i = info.clone();
        t.set("renderScale", lua.create_function(move |_, ()| Ok(i.borrow().render_scale as f64))?)?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setRenderScale",
            lua.create_function(move |_, s: f64| {
                if !(RENDER_SCALE_MIN as f64..=1.0).contains(&s) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setRenderScale({s}) — between {RENDER_SCALE_MIN} and 1 (a fraction \
                         of the window: 0.5 renders a quarter of the pixels)"
                    )));
                }
                // A scale chosen outright is the game's decision, so the
                // engine stops choosing one.
                let mut rq = r.borrow_mut();
                rq.render_scale = Some(s as f32);
                if i.borrow().dynamic_resolution {
                    rq.dynamic_resolution = Some(None);
                }
                let mut inf = i.borrow_mut();
                inf.render_scale = s as f32;
                inf.dynamic_resolution = false;
                Ok(())
            })?,
        )?;
    }
    {
        let i = info.clone();
        t.set("maxScenePixels", lua.create_function(move |_, ()| Ok(i.borrow().max_scene_pixels as f64))?)?;
    }
    {
        let i = info.clone();
        t.set(
            "sceneSize",
            lua.create_function(move |_, ()| {
                let (w, h) = i.borrow().scene_size;
                Ok((w, h))
            })?,
        )?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setMaxScenePixels",
            lua.create_function(move |_, n: Option<f64>| {
                let want = match n {
                    None => None,
                    Some(n) if n.is_finite() && (0.0..=u32::MAX as f64).contains(&n) => Some(n.round() as u32),
                    Some(n) => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "app.setMaxScenePixels({n}) — a pixel count of 0 or more (0 is no limit, \
                             nil the engine's default), e.g. 1920 * 1080"
                        )));
                    }
                };
                r.borrow_mut().max_scene_pixels = Some(want);
                // Read back as set; the engine's default is filled in by the
                // next frame's info.
                if let Some(n) = want {
                    i.borrow_mut().max_scene_pixels = n;
                }
                Ok(())
            })?,
        )?;
    }
    {
        let i = info.clone();
        t.set("renderSharpness", lua.create_function(move |_, ()| Ok(i.borrow().render_sharpness as f64))?)?;
    }
    {
        let i = info.clone();
        t.set("debugView", lua.create_function(move |_, ()| Ok(i.borrow().debug_view))?)?;
    }
    // app.setDebugView("normals" | "faces" | "off") — draw what the surfaces
    // are instead of how they are lit, to tell a lighting fault from a
    // geometry one.
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setDebugView",
            lua.create_function(move |_, name: String| {
                let Some(k) = DEBUG_VIEWS.iter().position(|v| *v == name) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setDebugView(\"{name}\") — one of {}",
                        DEBUG_VIEWS.map(|v| format!("\"{v}\"")).join(", ")
                    )));
                };
                r.borrow_mut().debug_view = Some(k);
                i.borrow_mut().debug_view = DEBUG_VIEWS[k];
                Ok(())
            })?,
        )?;
    }
    // app.setRenderSharpness(0..1) — how hard the upscale from a render scale
    // below 1 sharpens. 0 is a plain bilinear stretch.
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setRenderSharpness",
            lua.create_function(move |_, s: f64| {
                if !(0.0..=1.0).contains(&s) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setRenderSharpness({s}) — between 0 (a plain stretch) and 1 (the most)"
                    )));
                }
                r.borrow_mut().render_sharpness = Some(s as f32);
                i.borrow_mut().render_sharpness = s as f32;
                Ok(())
            })?,
        )?;
    }
    {
        let i = info.clone();
        t.set(
            "retroIntegerScale",
            lua.create_function(move |_, ()| Ok(i.borrow().retro_integer_scale))?,
        )?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setRetroIntegerScale",
            lua.create_function(move |_, on: bool| {
                r.borrow_mut().retro_integer_scale = Some(on);
                i.borrow_mut().retro_integer_scale = on;
                Ok(())
            })?,
        )?;
    }
    // Fullscreen. The one Video setting every player looks for first, and the
    // one a settings menu is judged on.
    {
        let i = info.clone();
        t.set("fullscreen", lua.create_function(move |_, ()| Ok(i.borrow().fullscreen))?)?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setFullscreen",
            lua.create_function(move |_, on: bool| {
                r.borrow_mut().fullscreen = Some(on);
                // Answered optimistically, the way the other setters are: the
                // driver applies it this frame, and a menu that reads the
                // setting back on the same frame it clicked should see its own
                // click.
                i.borrow_mut().fullscreen = on;
                Ok(())
            })?,
        )?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "toggleFullscreen",
            lua.create_function(move |_, ()| {
                let on = !i.borrow().fullscreen;
                r.borrow_mut().fullscreen = Some(on);
                i.borrow_mut().fullscreen = on;
                Ok(on)
            })?,
        )?;
    }
    {
        let i = info.clone();
        t.set("canFullscreen", lua.create_function(move |_, ()| Ok(i.borrow().fullscreen_available))?)?;
    }
    // A web page's full-screen button: out of the way of the game's own
    // corner, or gone for a game that offers full screen in its own menu.
    {
        let r = req.clone();
        t.set(
            "setFullscreenButton",
            lua.create_function(move |_, at: String| {
                let Some(place) = FULLSCREEN_BUTTON_PLACES.iter().find(|p| **p == at) else {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setFullscreenButton: \"{at}\" is not a place; it is one of {}",
                        FULLSCREEN_BUTTON_PLACES.join(", ")
                    )));
                };
                r.borrow_mut().fullscreen_button = Some(place);
                Ok(())
            })?,
        )?;
    }
    // The way up a phone is held. A browser can turn the screen only while
    // the page covers it, so it is kept and applied each time it does.
    {
        let r = req.clone();
        t.set(
            "setOrientation",
            lua.create_function(move |_, which: String| {
                let o = match which.as_str() {
                    "landscape" => "landscape",
                    "portrait" => "portrait",
                    "any" => "any",
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "app.setOrientation: \"{other}\" is not a way up; it is \"landscape\", \"portrait\" or \"any\""
                        )))
                    }
                };
                r.borrow_mut().orientation = Some(o);
                Ok(())
            })?,
        )?;
    }

    // --- pacing -------------------------------------------------------------
    {
        let i = info.clone();
        t.set("frameCap", lua.create_function(move |_, ()| Ok(i.borrow().frame_cap as f64))?)?;
    }
    // app.setFrameCap(fps) — draw no more than this many frames a second; 0
    // removes the cap. A rate the game can always make, held steadily, reads
    // smoother than a higher one it keeps missing.
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setFrameCap",
            lua.create_function(move |_, fps: f64| {
                if fps != 0.0 && !(FRAME_CAP_MIN as f64..=FRAME_CAP_MAX as f64).contains(&fps) {
                    return Err(mlua::Error::RuntimeError(format!(
                        "app.setFrameCap({fps}) — frames a second between {FRAME_CAP_MIN} and \
                         {FRAME_CAP_MAX}, or 0 for no cap"
                    )));
                }
                r.borrow_mut().frame_cap = Some(fps as f32);
                i.borrow_mut().frame_cap = fps as f32;
                Ok(())
            })?,
        )?;
    }
    // app.refreshRate() — the display's refresh rate in Hz, nil where there is
    // no display. What a cap is chosen from: half of it, a third.
    {
        let i = info.clone();
        t.set("refreshRate", lua.create_function(move |_, ()| Ok(i.borrow().refresh_hz.map(f64::from)))?)?;
    }
    {
        let i = info.clone();
        t.set("dynamicResolution", lua.create_function(move |_, ()| Ok(i.borrow().dynamic_resolution))?)?;
    }
    // app.setDynamicResolution{ targetMs =, min =, max = } — the engine picks the
    // render scale each frame to keep the GPU inside the frame; `false` turns
    // it off and leaves the scale where it was.
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setDynamicResolution",
            lua.create_function(move |_, v: mlua::Value| {
                use crate::opts::{check_keys, opt_num};
                const CALL: &str = "app.setDynamicResolution";
                let spec = match v {
                    mlua::Value::Boolean(false) | mlua::Value::Nil => None,
                    mlua::Value::Boolean(true) => {
                        Some(DynResSpec { target_ms: None, min: 0.5, max: 1.0 })
                    }
                    mlua::Value::Table(t) => {
                        check_keys(&t, DYNRES_KEYS, CALL)?;
                        let target_ms = opt_num(&t, CALL, "targetMs", 1.0, 1000.0)?.map(|v| v as f32);
                        let min = opt_num(&t, CALL, "min", RENDER_SCALE_MIN as f64, 1.0)?.unwrap_or(0.5) as f32;
                        let max = opt_num(&t, CALL, "max", RENDER_SCALE_MIN as f64, 1.0)?.unwrap_or(1.0) as f32;
                        if min > max {
                            return Err(mlua::Error::RuntimeError(format!(
                                "{CALL}: min = {min} is above max = {max}"
                            )));
                        }
                        Some(DynResSpec { target_ms, min, max })
                    }
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "{CALL} takes a table {{ targetMs =, min =, max = }}, true, or false — \
                             got a {}",
                            other.type_name()
                        )));
                    }
                };
                r.borrow_mut().dynamic_resolution = Some(spec);
                i.borrow_mut().dynamic_resolution = spec.is_some();
                Ok(())
            })?,
        )?;
    }

    // --- displays -----------------------------------------------------------
    // app.monitors() / app.displayModes([monitor]) / app.setDisplayMode{...} —
    // what a Display page offers: which screen, and at what resolution.
    {
        let i = info.clone();
        t.set(
            "monitors",
            lua.create_function(move |lua, ()| {
                let list = lua.create_table()?;
                for (n, m) in i.borrow().monitors.iter().enumerate() {
                    let row = lua.create_table()?;
                    row.set("index", n + 1)?;
                    row.set("name", m.name.as_str())?;
                    row.set("width", m.width)?;
                    row.set("height", m.height)?;
                    row.set("refresh", m.refresh.map(f64::from))?;
                    row.set("x", m.x)?;
                    row.set("y", m.y)?;
                    row.set("current", m.current)?;
                    list.raw_set(n + 1, row)?;
                }
                Ok(list)
            })?,
        )?;
    }
    {
        let i = info.clone();
        t.set(
            "displayModes",
            lua.create_function(move |lua, monitor: Option<usize>| {
                let list = lua.create_table()?;
                let info = i.borrow();
                let mut n = 0;
                for m in info.display_modes.iter().filter(|m| monitor.is_none_or(|w| w == m.monitor)) {
                    let row = lua.create_table()?;
                    row.set("width", m.width)?;
                    row.set("height", m.height)?;
                    row.set("refresh", f64::from(m.refresh))?;
                    row.set("monitor", m.monitor)?;
                    n += 1;
                    list.raw_set(n, row)?;
                }
                Ok(list)
            })?,
        )?;
    }
    {
        let r = req.clone();
        let i = info.clone();
        t.set(
            "setDisplayMode",
            lua.create_function(move |_, o: mlua::Table| {
                use crate::opts::{check_keys, opt_num};
                const CALL: &str = "app.setDisplayMode";
                check_keys(&o, DISPLAY_MODE_KEYS, CALL)?;
                let size = |key: &str| -> mlua::Result<u32> {
                    opt_num(&o, CALL, key, 1.0, 65535.0)?.map(|v| v.round() as u32).ok_or_else(|| {
                        mlua::Error::RuntimeError(format!("{CALL} needs a {key}, in pixels"))
                    })
                };
                let (width, height) = (size("width")?, size("height")?);
                let refresh = opt_num(&o, CALL, "refresh", 1.0, 1000.0)?.map(|v| v as f32);
                let fullscreen: Option<bool> = o.get("fullscreen")?;
                let info = i.borrow();
                let monitor = match opt_num(&o, CALL, "monitor", 1.0, 1e6)? {
                    Some(m) => {
                        let m = m as usize;
                        if !info.monitors.is_empty() && m > info.monitors.len() {
                            return Err(mlua::Error::RuntimeError(format!(
                                "{CALL}: there is no monitor {m}; app.monitors() lists {}",
                                info.monitors.len()
                            )));
                        }
                        Some(m)
                    }
                    None => None,
                };
                // Full screen switches the monitor's own mode, so it has to be
                // one the monitor offers. Checked here, where the error can say
                // which line asked; a window may be any size.
                let full = fullscreen.unwrap_or(info.fullscreen);
                let on = monitor.or_else(|| info.monitors.iter().position(|m| m.current).map(|p| p + 1)).unwrap_or(1);
                if full && !info.display_modes.is_empty() && pick_mode(&info.display_modes, on, width, height, refresh).is_none() {
                    let mut sizes: Vec<String> = info
                        .display_modes
                        .iter()
                        .filter(|m| m.monitor == on)
                        .map(|m| format!("{}x{}", m.width, m.height))
                        .collect();
                    sizes.dedup();
                    return Err(mlua::Error::RuntimeError(format!(
                        "{CALL}: monitor {on} has no full-screen mode {width}x{height}{} — it offers {} \
                         (app.displayModes({on}) lists them with their refresh rates)",
                        refresh.map_or(String::new(), |hz| format!(" at {hz} Hz")),
                        sizes.join(", ")
                    )));
                }
                drop(info);
                r.borrow_mut().display_mode = Some(DisplayModeRequest { width, height, refresh, monitor, fullscreen });
                if let Some(f) = fullscreen {
                    i.borrow_mut().fullscreen = f;
                }
                Ok(())
            })?,
        )?;
    }

    lua.globals().set("app", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names a script says are the names `project.ron` uses. A settings menu
    /// shows this string to a player and saves it; if the two vocabularies ever
    /// drifted, a saved setting would stop restoring.
    #[test]
    fn the_modes_are_the_names_the_project_file_uses() {
        for (name, mode) in
            [("On", Vsync::On), ("Adaptive", Vsync::Adaptive), ("Off", Vsync::Off)]
        {
            assert_eq!(Vsync::parse(name), Some(mode));
            assert_eq!(mode.name(), name, "the round trip has to come back the same");
        }
        // What somebody actually types.
        assert_eq!(Vsync::parse("on"), Some(Vsync::On));
        assert_eq!(Vsync::parse(" OFF "), Some(Vsync::Off));
        // And nothing else, so a misspelling can be named rather than ignored.
        assert_eq!(Vsync::parse("vsync"), None);
        assert_eq!(Vsync::parse("true"), None);
        assert_eq!(Vsync::parse(""), None);
    }

    /// The driver skips its whole apply path when nothing was asked for, which
    /// is every frame but the one somebody clicks in.
    /// `app.setRenderScale` queues for the driver, reads back at once, and
    /// refuses a scale outside 0.25–1 with the range in the message.
    /// **`app.wallClock` measures the wall, not the CPU.** Across a 40 ms
    /// sleep, which spends no CPU at all, it moves about 40 ms and never back.
    /// `os.clock` was all a script had, and it counts CPU time over every
    /// thread, so a script slicing its work by it sliced by the wrong clock.
    #[test]
    fn the_wall_clock_moves_with_the_wall() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::default();
        let req: SharedAppRequests = Rc::default();
        install(&lua, &info, &req).unwrap();
        let a: f64 = lua.load("return app.wallClock()").eval().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40));
        let b: f64 = lua.load("return app.wallClock()").eval().unwrap();
        // At least the sleep; the upper bound only has to rule out a CPU or
        // tick clock, on a runner that may pause this thread.
        assert!(b - a >= 0.039 && b - a < 2.0, "40 ms of wall read as {:.4} s", b - a);
    }

    /// **`app.setAnisotropy` queues a level, reads it back, and refuses one
    /// a sampler cannot take.** The answer before any call is the project's.
    #[test]
    fn set_anisotropy_queues_reads_back_and_refuses_other_levels() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::new(RefCell::new(AppInfo { anisotropy: 8, ..Default::default() }));
        let req: SharedAppRequests = Rc::default();
        install(&lua, &info, &req).unwrap();
        assert_eq!(lua.load("return app.anisotropy()").eval::<u32>().unwrap(), 8);
        assert!(req.borrow().is_empty());
        assert_eq!(lua.load("app.setAnisotropy(2) return app.anisotropy()").eval::<u32>().unwrap(), 2);
        assert_eq!(req.borrow().anisotropy, Some(2));
        assert!(!req.borrow().is_empty(), "an anisotropy request read as an empty frame");
        for bad in ["3", "0", "32", "8.5"] {
            let err = lua.load(format!("app.setAnisotropy({bad})")).exec().unwrap_err().to_string();
            assert!(err.contains("1, 2, 4, 8 and 16"), "{bad}: {err}");
        }
        assert_eq!(req.borrow().anisotropy, Some(2), "a refused level changed the request");
    }

    /// **`app.setLight2dQuality` queues a quality, reads it back, and refuses
    /// any other name.** The names are those a settings menu shows and saves;
    /// any case is taken, as a player's saved file may have it.
    #[test]
    fn set_light2d_quality_queues_reads_back_and_refuses_other_names() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::default();
        let req: SharedAppRequests = Rc::default();
        install(&lua, &info, &req).unwrap();
        assert_eq!(lua.load("return app.light2dQuality()").eval::<String>().unwrap(), "High");
        assert!(req.borrow().is_empty());
        for (name, n) in [("Low", 2), ("medium", 1), ("HIGH", 0)] {
            let back: String =
                lua.load(format!("app.setLight2dQuality({name:?}) return app.light2dQuality()")).eval().unwrap();
            assert_eq!(back, LIGHT_2D_QUALITIES[n]);
            assert_eq!(req.borrow().light_2d_quality, Some(n as u32));
        }
        assert!(!req.borrow().is_empty(), "a lighting request read as an empty frame");
        let err = lua.load("app.setLight2dQuality(\"Ultra\")").exec().unwrap_err().to_string();
        assert!(err.contains("High") && err.contains("Low"), "{err}");
        assert_eq!(req.borrow().light_2d_quality, Some(0), "a refused name changed the request");
    }

    /// **`app.setLeanShaders` queues the switch and reads it back; lean is
    /// the default.** Only a boolean is taken.
    #[test]
    fn set_lean_shaders_queues_and_reads_back() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::default();
        let req: SharedAppRequests = Rc::default();
        install(&lua, &info, &req).unwrap();
        assert!(lua.load("return app.leanShaders()").eval::<bool>().unwrap(), "lean shaders should start on");
        assert!(req.borrow().is_empty());
        assert!(!lua.load("app.setLeanShaders(false) return app.leanShaders()").eval::<bool>().unwrap());
        assert_eq!(req.borrow().lean_shaders, Some(false));
        assert!(!req.borrow().is_empty(), "a lean-shader request read as an empty frame");
        assert!(lua.load("app.setLeanShaders(true) return app.leanShaders()").eval::<bool>().unwrap());
        assert_eq!(req.borrow().lean_shaders, Some(true));
        assert!(lua.load("app.setLeanShaders(\"off\")").exec().is_err(), "a string was taken for a boolean");
    }

    /// **`app.setTextureStreaming{...}` queues what it was given, reads it
    /// back, and refuses an unknown key or a negative number.**
    #[test]
    fn set_texture_streaming_queues_reads_back_and_refuses_bad_settings() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::default();
        let req: SharedAppRequests = Rc::default();
        install(&lua, &info, &req).unwrap();
        assert!(!lua.load("return app.textureStreaming().on").eval::<bool>().unwrap());
        assert!(req.borrow().is_empty());
        let r: f64 = lua
            .load("app.setTextureStreaming{ on = true, radius = 60 } return app.textureStreaming().radius")
            .eval()
            .unwrap();
        assert!((r - 60.0).abs() < 1e-6, "{r}");
        assert!(lua.load("return app.textureStreaming().on").eval::<bool>().unwrap());
        let ask = req.borrow().texture_stream.expect("the request was not queued");
        assert_eq!((ask.on, ask.radius, ask.unload_seconds), (Some(true), Some(60.0), None));
        assert!(!req.borrow().is_empty(), "a streaming request read as an empty frame");
        let err = lua.load("app.setTextureStreaming{ radios = 3 }").exec().unwrap_err().to_string();
        assert!(err.contains("radios") && err.contains("unloadSeconds"), "{err}");
        let err = lua.load("app.setTextureStreaming{ unloadSeconds = -1 }").exec().unwrap_err().to_string();
        assert!(err.contains("unloadSeconds is -1"), "{err}");
    }

    /// **`app.setSvgCache{ detail = }` reads back and refuses a share outside
    /// 0.25–1, and an unknown key is named rather than ignored** (a misspelt
    /// `detial` would otherwise leave the art as sharp as before, silently).
    #[test]
    fn set_svg_cache_takes_detail_and_refuses_unknown_keys() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::default();
        let req: SharedAppRequests = Rc::default();
        install(&lua, &info, &req).unwrap();
        let d: f64 = lua.load("app.setSvgCache{ detail = 0.6 } return app.svgCache().detail").eval().unwrap();
        assert!((d - 0.6).abs() < 1e-6, "{d}");
        assert_eq!(req.borrow().svg_cache.map(|c| c.detail), Some(Some(0.6)));
        assert_eq!(req.borrow().svg_cache.map(|c| c.budget_mb), Some(None), "a key left out was asked for");
        for bad in ["0.1", "1.5", "0/0"] {
            let err = lua.load(format!("app.setSvgCache{{ detail = {bad} }}")).exec().unwrap_err().to_string();
            assert!(err.contains("0.25 to 1"), "{bad}: {err}");
        }
        let err = lua.load("app.setSvgCache{ detial = 0.5 }").exec().unwrap_err().to_string();
        assert!(err.contains("detial") && err.contains("detail"), "{err}");
        let d: f64 = lua.load("return app.svgCache().detail").eval().unwrap();
        assert!((d - 0.6).abs() < 1e-6, "a refused call changed the setting: {d}");
    }

    #[test]
    fn set_render_scale_queues_reads_back_and_refuses_out_of_range() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::new(RefCell::new(AppInfo { render_scale: 1.0, ..Default::default() }));
        let req: SharedAppRequests = Rc::new(RefCell::new(AppRequests::default()));
        install(&lua, &info, &req).unwrap();
        let back: f64 = lua.load("app.setRenderScale(0.67) return app.renderScale()").eval().unwrap();
        assert!((back - 0.67).abs() < 1e-6);
        assert_eq!(req.borrow().render_scale, Some(0.67));
        assert!(!req.borrow().is_empty(), "a render-scale request must not read as an empty frame");
        let err = lua.load("app.setRenderScale(2)").exec().unwrap_err().to_string();
        assert!(err.contains("between 0.25 and 1"), "{err}");
    }

    #[test]
    fn set_max_scene_pixels_queues_reads_back_and_refuses_a_negative() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::new(RefCell::new(AppInfo {
            max_scene_pixels: 2560 * 1080,
            scene_size: (2402, 1082),
            ..Default::default()
        }));
        let req: SharedAppRequests = Rc::new(RefCell::new(AppRequests::default()));
        install(&lua, &info, &req).unwrap();
        let (w, h): (u32, u32) = lua.load("return app.sceneSize()").eval().unwrap();
        assert_eq!((w, h), (2402, 1082));
        let back: f64 = lua.load("app.setMaxScenePixels(1920 * 1080) return app.maxScenePixels()").eval().unwrap();
        assert_eq!(back, (1920 * 1080) as f64);
        assert_eq!(req.borrow().max_scene_pixels, Some(Some(1920 * 1080)));
        assert!(!req.borrow().is_empty(), "a pixel-limit request must not read as an empty frame");
        lua.load("app.setMaxScenePixels(0)").exec().unwrap();
        assert_eq!(req.borrow().max_scene_pixels, Some(Some(0)));
        lua.load("app.setMaxScenePixels(nil)").exec().unwrap();
        assert_eq!(req.borrow().max_scene_pixels, Some(None), "nil is the engine's default back");
        let err = lua.load("app.setMaxScenePixels(-1)").exec().unwrap_err().to_string();
        assert!(err.contains("0 or more"), "{err}");
    }

    /// **`app.setFullscreen` reaches the driver, and the getter answers the
    /// click on the same frame.** The plumbing half of the feature — the window
    /// half needs a window, which no test has. A menu that reads the setting
    /// back on the frame it clicked must see its own click, or its toggle
    /// flickers back for a frame.
    #[test]
    fn set_fullscreen_queues_a_request_and_answers_immediately() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::new(RefCell::new(AppInfo::default()));
        let req: SharedAppRequests = Rc::new(RefCell::new(AppRequests::default()));
        install(&lua, &info, &req).unwrap();
        let before: bool = lua.load("return app.fullscreen()").eval().unwrap();
        assert!(!before, "a fresh info block is windowed");
        assert!(req.borrow().is_empty(), "reading is not asking");

        let after: bool = lua.load("app.setFullscreen(true) return app.fullscreen()").eval().unwrap();
        assert!(after, "the getter must reflect the click on the same frame");
        assert_eq!(req.borrow().fullscreen, Some(true), "the driver was not asked");
        assert!(!req.borrow().is_empty(), "a fullscreen request must not read as an empty frame");

        let back: bool = lua.load("app.setFullscreen(false) return app.fullscreen()").eval().unwrap();
        assert!(!back);
        assert_eq!(req.borrow().fullscreen, Some(false));
    }

    /// **A menu's "Full screen" entry: shown only where it can work, one call
    /// to flip it, and the way up a phone is held asked for alongside.**
    /// `app.canFullscreen()` answers what the driver found (an iPhone's Safari
    /// has no full screen for a page, so a menu hides the entry there);
    /// `app.toggleFullscreen()` asks for the other state and returns it; and
    /// `app.setOrientation` reaches the driver, refusing a word it does not know.
    #[test]
    fn toggle_fullscreen_can_fullscreen_and_orientation() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::new(RefCell::new(AppInfo::default()));
        let req: SharedAppRequests = Rc::new(RefCell::new(AppRequests::default()));
        install(&lua, &info, &req).unwrap();
        assert!(!lua.load("return app.canFullscreen()").eval::<bool>().unwrap());
        info.borrow_mut().fullscreen_available = true;
        assert!(lua.load("return app.canFullscreen()").eval::<bool>().unwrap());
        assert!(req.borrow().is_empty(), "asking whether it can is not asking for it");

        assert!(lua.load("return app.toggleFullscreen()").eval::<bool>().unwrap(), "windowed, a toggle covers the screen");
        assert_eq!(req.borrow().fullscreen, Some(true));
        assert!(lua.load("return app.fullscreen()").eval::<bool>().unwrap());
        assert!(!lua.load("return app.toggleFullscreen()").eval::<bool>().unwrap(), "and the next one goes back");
        assert_eq!(req.borrow().fullscreen, Some(false));

        *req.borrow_mut() = AppRequests::default();
        lua.load("app.setOrientation('landscape')").exec().unwrap();
        assert_eq!(req.borrow().orientation, Some("landscape"));
        assert!(!req.borrow().is_empty(), "an orientation request must not read as an empty frame");
        let err = lua.load("app.setOrientation('sideways')").exec().unwrap_err().to_string();
        assert!(err.contains("\"landscape\", \"portrait\" or \"any\""), "{err}");

        lua.load("app.setFullscreenButton('bottom')").exec().unwrap();
        assert_eq!(req.borrow().fullscreen_button, Some("bottom"));
        let err = lua.load("app.setFullscreenButton('middle')").exec().unwrap_err().to_string();
        assert!(err.contains("topRight") && err.contains("hidden"), "{err}");
    }

    /// **A Display page can list the screens and their modes, and pick one.**
    /// Two monitors, the window on the second; full screen must name a mode
    /// that monitor offers (the error says which it does), a window may be
    /// any size, and a refresh left out takes the highest at that size.
    #[test]
    fn display_modes_list_by_monitor_and_a_full_screen_mode_must_be_offered() {
        let lua = Lua::new();
        let mode = |monitor, width, height, refresh| DisplayMode { width, height, refresh, monitor };
        let info: SharedAppInfo = Rc::new(RefCell::new(AppInfo {
            monitors: Rc::new(vec![
                MonitorInfo { name: "Left".into(), width: 1920, height: 1080, refresh: Some(60.0), ..Default::default() },
                MonitorInfo { name: "Right".into(), width: 2560, height: 1440, refresh: Some(144.0), x: 1920, current: true, ..Default::default() },
            ]),
            display_modes: Rc::new(vec![
                mode(1, 1920, 1080, 60.0),
                mode(1, 1280, 720, 60.0),
                mode(2, 2560, 1440, 144.0),
                mode(2, 2560, 1440, 60.0),
                mode(2, 1920, 1080, 120.0),
            ]),
            ..Default::default()
        }));
        let req: SharedAppRequests = Rc::new(RefCell::new(AppRequests::default()));
        install(&lua, &info, &req).unwrap();

        let (n, name, current): (usize, String, bool) =
            lua.load("local m = app.monitors() return #m, m[2].name, m[2].current").eval().unwrap();
        assert_eq!((n, name.as_str(), current), (2, "Right", true));
        let (all, second): (usize, usize) = lua.load("return #app.displayModes(), #app.displayModes(2)").eval().unwrap();
        assert_eq!((all, second), (5, 3));
        assert!(req.borrow().is_empty(), "listing is not asking");

        // Full screen at a size the window's monitor offers: queued as asked.
        lua.load("app.setDisplayMode{ width = 2560, height = 1440, fullscreen = true }").exec().unwrap();
        assert_eq!(
            req.borrow().display_mode,
            Some(DisplayModeRequest { width: 2560, height: 1440, refresh: None, monitor: None, fullscreen: Some(true) })
        );
        assert!(lua.load("return app.fullscreen()").eval::<bool>().unwrap(), "the getter answers the click at once");
        assert_eq!(pick_mode(&info.borrow().display_modes, 2, 2560, 1440, None).map(|m| m.refresh), Some(144.0));
        assert_eq!(pick_mode(&info.borrow().display_modes, 2, 2560, 1440, Some(59.94)).map(|m| m.refresh), Some(60.0));

        // A size that monitor does not offer, full screen: refused, naming what it does.
        let err = lua.load("app.setDisplayMode{ width = 1280, height = 720, fullscreen = true }").exec().unwrap_err().to_string();
        assert!(err.contains("1280x720") && err.contains("2560x1440"), "{err}");
        // …but monitor 1 has it.
        lua.load("app.setDisplayMode{ width = 1280, height = 720, monitor = 1, fullscreen = true }").exec().unwrap();
        // A window may be any size; a monitor that is not there is refused.
        lua.load("app.setDisplayMode{ width = 1000, height = 700, fullscreen = false }").exec().unwrap();
        assert!(!lua.load("return app.fullscreen()").eval::<bool>().unwrap());
        let err = lua.load("app.setDisplayMode{ width = 800, height = 600, monitor = 3 }").exec().unwrap_err().to_string();
        assert!(err.contains("no monitor 3"), "{err}");
        let err = lua.load("app.setDisplayMode{ height = 600 }").exec().unwrap_err().to_string();
        assert!(err.contains("width"), "{err}");
    }

    fn spec() -> DynResSpec {
        DynResSpec { target_ms: None, min: 0.5, max: 1.0 }
    }

    /// **Over budget, the scale drops at once, far enough in one step.** A
    /// frame taking twice its budget needs a scale of 1/√2 of what it had, and
    /// gets it on the first frame; then it holds while the late timings of the
    /// frames already drawn land, rather than stepping on down.
    #[test]
    fn an_overrun_drops_the_scale_at_once_and_then_holds() {
        let mut d = DynamicResolution::new(spec(), 1.0);
        let period = 1000.0 / 60.0;
        let budget = d.budget_ms(period);
        assert_eq!(d.update(budget * 2.0, period, 1.0 / 60.0), Some(0.7));
        for _ in 0..10 {
            assert_eq!(d.update(budget * 2.0, period, 1.0 / 60.0), None, "stepped again before the new scale's timings landed");
        }
        // Past the hold, still over: another step.
        for _ in 0..10 {
            d.update(budget * 2.0, period, 1.0 / 60.0);
        }
        assert!(d.scale() < 0.7 - 1e-4 && d.scale() >= 0.5, "{}", d.scale());
        // Never below the floor, however slow.
        for _ in 0..200 {
            d.update(budget * 20.0, period, 1.0 / 60.0);
        }
        assert!((d.scale() - 0.5).abs() < 1e-5, "{}", d.scale());
    }

    /// **Up only after a second and a half of headroom, one step at a time**,
    /// and not at all while frames sit just inside the budget: that band is
    /// where a step up would overrun and step straight back down.
    #[test]
    fn headroom_raises_the_scale_slowly_and_near_the_budget_it_stays() {
        let period = 1000.0 / 144.0;
        let mut d = DynamicResolution::new(spec(), 0.6);
        let budget = d.budget_ms(period);
        let dt = 1.0 / 144.0;
        let mut ups = 0;
        for _ in 0..(144 * 3 / 2 - 2) {
            if d.update(budget * 0.5, period, dt).is_some() {
                ups += 1;
            }
        }
        assert_eq!(ups, 0, "raised before a second and a half of headroom");
        let mut first = None;
        for _ in 0..4 {
            first = first.or(d.update(budget * 0.5, period, dt));
        }
        assert_eq!(first.map(|s| (s * 100.0).round()), Some(65.0), "one 5% step up");
        let mut e = DynamicResolution::new(spec(), 0.6);
        for _ in 0..144 * 5 {
            assert_eq!(e.update(budget * 0.85, period, dt), None, "moved while just inside the budget");
        }
    }

    /// **A GPU at the edge of a step does not hunt across it.** Frames with
    /// headroom at 0.6 and over the budget at 0.65: the first step up comes
    /// after the usual calm and overruns; each failed try doubles the calm the
    /// next one waits for, so over a minute the scale changes a handful of
    /// times rather than every two seconds. A step up that holds brings the
    /// usual calm back.
    #[test]
    fn a_step_up_that_overruns_waits_longer_each_time() {
        let period = 1000.0 / 60.0;
        let dt = 1.0 / 60.0;
        let mut d = DynamicResolution::new(spec(), 0.6);
        let budget = d.budget_ms(period);
        let gpu = |s: f32| if s > 0.62 { budget * 1.1 } else { budget * 0.6 };
        let mut changes = 0;
        for _ in 0..60 * 60 {
            if d.update(gpu(d.scale()), period, dt).is_some() {
                changes += 1;
            }
        }
        // Calm 1.5, 3, 6, 12, 24, 24 s: five tries (ten changes) in a minute,
        // where it used to be about thirty.
        assert!(changes <= 10, "hunted: {changes} scale changes in a minute");
        assert!(changes >= 4, "stopped trying to climb at all: {changes}");
        assert!(d.calm_needed() > 10.0, "{}", d.calm_needed());
        // The scene gets cheaper: a step up holds, and the next waits the usual calm.
        for _ in 0..60 * 60 {
            d.update(budget * 0.3, period, dt);
        }
        assert!((d.calm_needed() - DynamicResolution::CALM_SECS).abs() < 1e-5, "{}", d.calm_needed());
        assert!((d.scale() - 1.0).abs() < 1e-4, "{}", d.scale());
    }

    /// The app calls: a cap reads back and refuses nonsense; dynamic
    /// resolution takes a table, true or false, refuses an unknown key and an
    /// inverted range, and a scale set outright switches it off.
    #[test]
    fn frame_cap_and_dynamic_resolution_calls_queue_and_check_their_values() {
        let lua = Lua::new();
        let info: SharedAppInfo = Rc::new(RefCell::new(AppInfo { render_scale: 1.0, ..Default::default() }));
        let req: SharedAppRequests = Rc::new(RefCell::new(AppRequests::default()));
        install(&lua, &info, &req).unwrap();
        let cap: f64 = lua.load("app.setFrameCap(72) return app.frameCap()").eval().unwrap();
        assert_eq!(cap, 72.0);
        assert_eq!(req.borrow().frame_cap, Some(72.0));
        lua.load("app.setFrameCap(0)").exec().unwrap();
        assert!(lua.load("app.setFrameCap(5)").exec().unwrap_err().to_string().contains("between 10"));
        let none: Option<f64> = lua.load("return app.refreshRate()").eval().unwrap();
        assert_eq!(none, None, "no display, no rate");
        info.borrow_mut().refresh_hz = Some(143.9);
        let hz: f64 = lua.load("return app.refreshRate()").eval().unwrap();
        assert!((hz - 143.9).abs() < 1e-3);

        let on: bool = lua.load("app.setDynamicResolution{ targetMs = 11, min = 0.6 } return app.dynamicResolution()").eval().unwrap();
        assert!(on);
        assert_eq!(
            req.borrow().dynamic_resolution,
            Some(Some(DynResSpec { target_ms: Some(11.0), min: 0.6, max: 1.0 }))
        );
        let err = lua.load("app.setDynamicResolution{ target = 11 }").exec().unwrap_err().to_string();
        assert!(err.contains("target"), "{err}");
        let err = lua.load("app.setDynamicResolution{ min = 0.9, max = 0.6 }").exec().unwrap_err().to_string();
        assert!(err.contains("above max"), "{err}");
        let off: bool = lua.load("app.setRenderScale(0.8) return app.dynamicResolution()").eval().unwrap();
        assert!(!off, "a scale set outright is the game's choice, so the engine stops choosing");
        assert_eq!(req.borrow().dynamic_resolution, Some(None));
    }

    #[test]
    fn an_untouched_frame_asks_for_nothing() {
        let mut r = AppRequests::default();
        assert!(r.is_empty());
        r.retro_height = Some(240);
        assert!(!r.is_empty());
        assert!(!AppRequests { quit: true, ..Default::default() }.is_empty());
    }
}
