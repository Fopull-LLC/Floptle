//! One gameplay step: the clock, physics, scripts and their logs.

use floptle_core::Matter;
use floptle_core::math::DVec3;
use floptle_core::math::Vec3;
use floptle_core::transform::Transform;
use std::collections::HashMap;
use floptle_core::time::Instant;
use crate::{Editor, FOCUS_SECS, anim, grab_cursor};

use crate::perf_readout::{display_pacing, display_pacing_message};

/// What one frame's script pass settles before the scripts run, and what
/// the later phases of the step read back.
struct FrameFeed {
    /// The script delta: `dt`, or 0 while paused.
    sdt: f32,
    /// The project's scripts folder.
    dir: std::path::PathBuf,
    /// The active camera's yaw and pitch, riding every input snapshot.
    aim: Option<[f32; 2]>,
    /// The frame's input snapshot, restored after the tick loop overwrites it.
    frame_input: floptle_script::InputSnapshot,
}

impl Editor {
    /// Add a subsystem's cost to this frame.
    ///
    /// A one-line helper because the alternative is `self.script_host.profile()
    /// .borrow_mut().record(...)` at every measured site, and a borrow that long
    /// spelled out eight times is eight chances to hold it across something that
    /// also wants it.
    pub(crate) fn profile_record(&self, bucket: floptle_core::profile::Bucket, ms: f32) {
        self.script_host.profile().borrow_mut().record(bucket, ms);
    }

    /// Time this frame's passes on the GPU when a game has turned the profiler
    /// on (`perf.enable(true)`), so `perf.gpuMs` can answer on the player's own
    /// machine; and publish the last frame whose timestamps have landed. The
    /// marks are the ones `shot --timing` places. Returns whether this frame is
    /// being timed: pair it with [`Self::end_live_gpu_timing`].
    pub(crate) fn begin_live_gpu_timing(&mut self) -> bool {
        let perf_on = self.script_host.profile().borrow().enabled();
        if self.gpu_timing_headless || !(perf_on || self.wants_gpu_for_resolution()) {
            return false;
        }
        let Some(t) = self.gpu_timer.as_mut() else {
            // A GPU that cannot time its passes (no timestamp queries, which
            // some integrated GPUs and drivers lack) still gets dynamic
            // resolution: from how long frames take and how much of that was
            // spent waiting for the GPU. Without it the scale never moved.
            if self.wants_gpu_for_resolution()
                && let Some(ms) = crate::frame_pace::estimated_gpu_ms(
                    self.frame_ms,
                    self.present_wait_ms + self.present_block_ms,
                    self.frame_period_ms(),
                )
            {
                self.feed_dynamic_resolution(ms);
            }
            return false;
        };
        t.poll();
        let landed: Vec<(String, f32)> = t.spans().iter().map(|s| (s.label.clone(), s.ms)).collect();
        let total = (!landed.is_empty()).then(|| t.total_ms());
        let begun = t.begin();
        if let Some(ms) = total {
            if perf_on {
                self.script_host.profile().borrow_mut().set_gpu(landed, ms);
            }
            self.feed_dynamic_resolution(ms);
        }
        if !begun {
            return false;
        }
        self.gpu_timing_headless = true;
        true
    }

    pub(crate) fn end_live_gpu_timing(&mut self) {
        if let (Some(t), Some(g)) = (self.gpu_timer.as_mut(), self.gpu.as_ref()) {
            t.end(g);
        }
        self.gpu_timing_headless = false;
    }

    /// How frames reach the display, for `perf.pacing()`: the swapchain's
    /// present mode, whether it waits for the display, the display's rate and
    /// the frame cap. `none` when nothing presents (a headless run).
    pub(crate) fn pacing_setup(&self) -> floptle_core::profile::PacingSetup {
        let mode = self.gpu.as_ref().filter(|_| self.window.is_some()).map(|g| g.config.present_mode);
        let (present_mode, vsync) = match mode {
            Some(wgpu::PresentMode::Fifo) => ("fifo", true),
            Some(wgpu::PresentMode::FifoRelaxed) => ("fifoRelaxed", true),
            Some(wgpu::PresentMode::Mailbox) => ("mailbox", false),
            Some(wgpu::PresentMode::Immediate) => ("immediate", false),
            Some(_) => ("auto", true),
            None => ("none", false),
        };
        floptle_core::profile::PacingSetup {
            present_mode,
            vsync,
            refresh_hz: if self.refresh_period > 0.0 { 1.0 / self.refresh_period } else { 0.0 },
            frame_cap: self.frame_cap,
        }
    }

    /// A frame in which the GPU ran out of memory (`events`, the count so
    /// far, moved since the last frame) names the untimed time nobody else
    /// named as `gpuOutOfMemory`. The allocation that failed is slow, because
    /// the driver tries to make room first, and it happens wherever the
    /// texture or buffer was made, often outside every bucket; the error
    /// arrives after. A count compared once a frame, so a normal frame pays a
    /// load and a compare.
    pub(crate) fn name_gpu_out_of_memory(&mut self, events: u64) {
        if events != self.gpu_oom_seen {
            self.gpu_oom_seen = events;
            self.script_host.profile().borrow_mut().name_untimed_rest("gpuOutOfMemory");
        }
    }

    /// Say how frames reach the display before anything asks: at Play's start
    /// and at the top of every frame, so `perf.pacing()` in the first `start`
    /// already names the present mode, the refresh and the cap. Read only at
    /// a frame's end, the first frame answered `none` with a refresh of 0.
    /// A few field copies; done whether or not anyone is profiling.
    pub(crate) fn publish_pacing_setup(&self) {
        let mut p = self.script_host.profile().borrow_mut();
        p.set_pacing_setup(self.pacing_setup());
        // What the game is drawn on, for `perf.device()`: once, the first
        // time there is a GPU to ask (it does not change while it runs).
        if p.device().backend.is_empty()
            && let Some(g) = self.gpu.as_ref()
        {
            let mut d = g.device_info();
            if self.window.is_none() {
                // An offscreen GPU (`floptle shot`) has no swapchain.
                d.surface_format.clear();
                d.frame_latency = 0;
            }
            p.set_device(d);
        }
    }

    /// Run `f` and name its wall time, net of any bucket recorded inside it,
    /// as `what` inside `untimed`: work between the buckets that a slow frame
    /// should still be able to name (a scene loading, the sim rebuilt).
    pub(crate) fn timed_wait<R>(&mut self, what: &'static str, f: impl FnOnce(&mut Self) -> R) -> R {
        let on = self.script_host.profile().borrow().enabled();
        if !on {
            return f(self);
        }
        let before = self.script_host.profile().borrow().frame_measured();
        let span = floptle_core::profile::Span::new();
        let out = f(self);
        let ms = span.ms();
        let mut p = self.script_host.profile().borrow_mut();
        let inside = p.frame_measured() - before;
        p.record_wait(what, (ms - inside).max(0.0));
        out
    }

    /// The start of a stretch of the frame to name inside `untimed`, for a
    /// stretch that cannot be one closure (it declares the locals the rest of
    /// the frame reads). `None` while collection is off. Closed by
    /// [`Self::close_wait`], with the same netting as [`Self::timed_wait`].
    pub(crate) fn open_wait(&self) -> Option<(floptle_core::profile::Span, f32)> {
        let p = self.script_host.profile().borrow();
        p.enabled().then(|| (floptle_core::profile::Span::new(), p.frame_measured()))
    }

    /// Name the stretch since `open` as `what`, net of any bucket recorded
    /// inside it.
    pub(crate) fn close_wait(&self, open: Option<(floptle_core::profile::Span, f32)>, what: &'static str) {
        let Some((span, before)) = open else { return };
        let ms = span.ms();
        let mut p = self.script_host.profile().borrow_mut();
        let inside = p.frame_measured() - before;
        p.record_wait(what, (ms - inside).max(0.0));
    }

    /// [`Self::close_wait`] for a stretch that belongs in `bucket`: counted
    /// there, net of the buckets inside it, and named `part` within it.
    pub(crate) fn close_into(
        &self,
        open: Option<(floptle_core::profile::Span, f32)>,
        bucket: floptle_core::profile::Bucket,
        part: &'static str,
    ) {
        let Some((span, before)) = open else { return };
        let ms = span.ms();
        let mut p = self.script_host.profile().borrow_mut();
        let net = (ms - (p.frame_measured() - before)).max(0.0);
        p.record(bucket, net);
        p.record_part(part, net);
    }

    /// Frames in a row a game may rebuild the script mirror before the Console
    /// says so: half a second at 60 fps. A one-off rebuild (a scene swap, a
    /// burst of renames) never reaches it.
    pub(crate) const MIRROR_CHURN_FRAMES: u32 = 30;

    /// Fold the frame into the profiler's history, and say once per Play when
    /// the script mirror has been rebuilt from scratch every frame for
    /// [`Self::MIRROR_CHURN_FRAMES`]: a cost in proportion to the whole scene
    /// that nothing else names unless the game asks `perf.mirrorCause()`.
    pub(crate) fn end_profile_frame(&mut self) {
        self.name_gpu_out_of_memory(floptle_render::out_of_memory_events());
        // A draw that waited for the texture-array pipelines (built off the
        // frame, normally ready by then): compile time the frame paid, named.
        if let Some(r) = self.raster.as_ref() {
            let ms = r.take_array_compile_ms();
            if ms > 0.05 {
                self.note_asset("texture arrays", "pipelineCompile", ms);
            }
        }
        // Merged models that drew as their parts because their pictures could
        // not share texture arrays: counted for perf.counts, and each model's
        // reason said once, naming it.
        if let Some(r) = self.raster.as_ref() {
            let (n, why) = r.take_merge_refusals();
            self.script_host.profile().borrow_mut().set_merges_refused(n);
            for (key, reason) in why {
                let Some(e) = key.parse::<u32>().ok().and_then(|i| self.world.entity_at(i)) else { continue };
                let path = match self.world.get::<floptle_core::Matter>(e) {
                    Some(floptle_core::Matter::Mesh { asset_path }) => asset_path.clone(),
                    _ => continue,
                };
                if !self.merge_refusals_said.insert(path.clone()) {
                    continue;
                }
                let name = self.world.get::<floptle_core::Name>(e).map(|n| n.0.clone()).unwrap_or_default();
                self.console.push(
                    floptle_script::LogLevel::Warn,
                    format!(
                        "{path} (on \"{name}\") draws one instance per part instead of one for the whole model: {reason}. \
                         Give its pictures one sampling (textures.ron) and one shape, each size the same or a power of two \
                         smaller (512² beside 1024²), to merge it."
                    ),
                    None,
                );
            }
        }
        let (streak, cause) = {
            let mut p = self.script_host.profile().borrow_mut();
            p.set_pacing_setup(self.pacing_setup());
            p.end_frame();
            (p.mirror_rebuild_streak(), p.mirror_cause().map(str::to_string))
        };
        if self.playing && !self.mirror_churn_warned && streak >= Self::MIRROR_CHURN_FRAMES {
            self.mirror_churn_warned = true;
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "the scripts' copy of the scene has been rebuilt from scratch on each of the last \
                     {streak} frames, which costs time in proportion to the whole scene (the `mirror` \
                     bucket in perf). The last cause: {}. A rename, retag, reparent, spawn or despawn \
                     only patches it, so something is replacing the scene, or writing more than the \
                     change log holds, every frame.",
                    cause.as_deref().unwrap_or("unknown")
                ),
                None,
            );
        }
    }

    /// Live syntax check for the active IDE file (drives the red squiggle):
    /// Lua through the script host, `.flsl` through the shader compiler.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn check_active_script_syntax(&mut self) {
        self.ide_diag = self.ide.active.and_then(|i| self.ide.open.get(i)).and_then(|f| {
            if f.path.ends_with(".lua") {
                self.script_host.check_syntax(&f.text)
            } else if crate::assets::is_shader(&f.path) {
                Editor::check_flsl_syntax(&f.text)
            } else {
                None
            }
        });
    }

    /// Frame-time smoothing: snap the measured dt to the nearest whole multiple
    /// of the display's refresh period when it's close. Under vsync (Fifo) a
    /// frame's true screen time is a whole number of refresh periods — the
    /// CPU-side measurement just adds 1–3 ms of scheduler noise on top, and
    /// feeding that noise into the fixed-step accumulator moves everything the
    /// interpolation renders by `velocity × noise` every frame (the moving-
    /// jitter that came and went with window mode / load). The residual error
    /// is banked and folded back a hair per frame, so long-term time stays
    /// wall-clock exact (a fast clip on the bank absorbs one-off stalls).
    pub(crate) fn smooth_dt(&mut self, raw: f32) -> f32 {
        // (Re)read the monitor's refresh rate: the window can move between
        // monitors, and a monitor can change its rate. Once settled, a display
        // watcher keeps the read fresh off the frame where the platform has
        // one, because a read is not cheap everywhere; see `RefreshWatch`.
        let watched = self.take_watched_refresh();
        if self.refresh_poll == 0 {
            let t0 = floptle_core::profile::Span::new();
            self.reread_refresh_period();
            self.script_host.profile().borrow_mut().record_wait("refreshPoll", t0.ms());
            // Settled once the window's own output has answered, or where no
            // output says its rate at all (a browser). Until then every frame:
            // a Wayland window has no output until it is first shown, and
            // every frame spent on the guess is a frame a game's
            // `app.refreshRate()` reads it. Settled, the frame asks again only
            // when the window moves (`note_window_moved`) where a watcher
            // looks for it, and every 60 frames where none can.
            let settled = self.refresh.confirmed || self.refresh_outputs.iter().all(|o| o.mhz.is_none());
            self.refresh_poll = match (settled, watched) {
                (false, _) => 1,
                (true, true) => u32::MAX,
                (true, false) => 60,
            };
        }
        self.refresh_poll -= 1;
        let period = self.refresh_period;
        if period <= 0.0 || raw <= 0.0 {
            self.dt_snap_rate *= 0.99;
            return raw;
        }
        let n = (raw / period).round();
        // Snap only when the measurement is close to a whole vsync count (and
        // at least one) — a giant hitch or an uncapped frame passes through.
        if n < 1.0 || (raw - n * period).abs() > period * 0.12 {
            self.dt_snap_error = self.dt_snap_error.clamp(-period, period);
            // A miss is not a fault — an uncapped frame legitimately misses. A
            // long run of them means the snap is inert, which is a different
            // thing and worth being able to see.
            self.dt_snap_rate *= 0.99;
            return raw;
        }
        self.dt_snap_rate = self.dt_snap_rate * 0.99 + 0.01;
        self.dt_snap_error += raw - n * period;
        // Fold the banked truth back in slowly (≤0.25 ms/frame): time stays
        // exact without re-introducing per-frame noise.
        let give = self.dt_snap_error.clamp(-0.00025, 0.00025);
        self.dt_snap_error -= give;
        n * period + give
    }

    /// Advance the frame clock: `dt`/`elapsed`, the editor fly-camera (unless
    /// the Game view owns input), the smoothed FPS title, and the F-key focus
    /// glide. Returns `(dt, elapsed)`.
    pub(crate) fn advance_clock(&mut self, game_focused: bool) -> (f32, f32) {
        let now = Instant::now();
        let raw_dt = self.last.map(|l| (now - l).as_secs_f32()).unwrap_or(0.0);
        self.last = Some(now);
        // The input the frame is about to read was gathered over exactly this
        // span, scheduler noise and all: `inputDt`, not the snapped `dt`.
        self.frame_input_dt = Some(raw_dt);
        let dt = self.smooth_dt(raw_dt);
        // This frame's time for UI style transitions. Handed to the runtime
        // rather than to a pass, because several passes style the same tree in
        // a frame and each needs the real `dt`; `begin_frame` is what stops an
        // element charging it twice (see `Editor::ui_style_dt`).
        self.ui_style_dt = dt.min(0.25);
        self.ui_style_rt.begin_frame();
        // The ◫ UI tab's canvas runs its own style runtime (so a previewed
        // hover there can't fight the Game view's real one) and therefore needs
        // its own clock. Read, not drained: it renders exactly once a frame.
        self.ui_design_dt = dt.min(0.25);
        self.ui_frame_dt = dt.min(0.25);
        let elapsed = self.started.map(|s| (now - s).as_secs_f32()).unwrap_or(0.0);
        self.poll_ui_styles(elapsed);
        self.fog_time = elapsed; // drifts the volumetric-fog noise (offscreen views too)
        // Don't drive the editor (Scene) camera while the Game viewport is focused — that
        // input belongs to the game (e.g. the mouse is over the Game view in split mode).
        if !game_focused {
            self.camera.update(&self.input, dt);
            // Mouse wheel dollies the editor camera when hovering the Scene viewport.
            // Consumed here (before scripts / finish_input_frame): scripts only read
            // scroll while the Game view is focused, so this never steals game input.
            if self.input_scroll != 0.0 && self.cursor_over_scene() {
                self.camera.dolly(self.input_scroll);
                self.input_scroll = 0.0;
            }
        }

        // FPS in the window title (smoothed, refreshed a few times a second).
        if dt > 0.0 {
            // **Smooth the frame time and invert at display time.** Smoothing
            // `1.0 / dt` averages a reciprocal, which is biased toward the fast
            // frames — and the more bimodal the distribution, the more wildly it
            // flatters. See `Editor::fps` for the capture where it read 4312 fps
            // against a true 144.
            let ms = dt * 1000.0;
            self.frame_ms = if self.frame_ms > 0.0 { self.frame_ms * 0.9 + ms * 0.1 } else { ms };
            self.fps = 1000.0 / self.frame_ms.max(1e-4);
            self.record_frame_time(ms);
            self.fps_timer += dt;
            if self.fps_timer >= 0.4 {
                self.fps_timer = 0.0;
                if let Some(window) = self.window.as_ref() {
                    // The frame's own cost beside the rate, because they answer
                    // different questions and an fps number alone cannot tell
                    // "this scene is expensive" from "this display is pacing
                    // us". A scene costing 8 ms and presenting at 20 fps is the
                    // second.
                    let cost = (self.frame_ms - self.present_wait_ms).max(0.0);
                    // Reaches the Console too, not only the ⏱ panel and the
                    // title — the panel is opt-in and the title is easy not to
                    // read closely, and this is exactly the report a user who
                    // is not looking for it needs to see.
                    let on = self.refresh_output().cloned();
                    match display_pacing(self.present_wait_ms, cost, on.as_ref(), &self.refresh_outputs) {
                        Some(d) if d.every != self.fifo_pacing_warned => {
                            self.fifo_pacing_warned = d.every;
                            let msg = display_pacing_message(&d, self.present_wait_ms, cost, on.as_ref());
                            self.console.push(floptle_script::LogLevel::Warn, format!("⏱ {msg}"), None);
                        }
                        None => self.fifo_pacing_warned = 0,
                        Some(_) => {} // same multiple as last time — already said
                    }
                    // The 1% low beside the mean, because a bimodal frame time
                    // is exactly the distribution that feels worst and the only
                    // one a mean cannot show. The ⏱ panel reports a worst column
                    // for this reason; the title bar is what people actually
                    // read, so it says the same.
                    self.frame_low_ms = self.frame_time_low();
                    let low = self.frame_low_ms;
                    window.set_title(&format!(
                        "Floptle Editor — {}{} — {:.0} fps ({:.1} ms/frame, 1% low {:.1}, cost {:.1}) — {} nodes ({} off screen), {} instances",
                        self.scene_name,
                        if self.scene_dirty { " •" } else { "" },
                        self.fps,
                        self.frame_ms,
                        low,
                        cost,
                        self.render_counts.nodes,
                        self.render_counts.culled,
                        self.render_counts.instances
                    ));
                }
            }
        }

        // Glide an in-progress focus (F). Any wasd/Space/C input hands control back
        // to the user immediately. Only the camera position eases; the view angle is
        // left to mouse-look, so you can look around mid-glide.
        if self.focus_anim.is_some() {
            let moving = self.input.forward
                || self.input.back
                || self.input.left
                || self.input.right
                || self.input.up
                || self.input.down;
            if moving {
                self.focus_anim = None;
            } else {
                let (from, to, t) = {
                    let a = self.focus_anim.as_mut().unwrap();
                    a.t += dt;
                    (a.from, a.to, a.t)
                };
                let k = (t / FOCUS_SECS).clamp(0.0, 1.0);
                let eased = 1.0 - (1.0 - k).powi(3); // ease-out cubic
                self.camera.position = from.lerp(to, eased as f64);
                if k >= 1.0 {
                    self.focus_anim = None;
                }
            }
        }
        (dt, elapsed)
    }

    /// One play-mode step (ordering: scripts → animation → physics): feed body
    /// state / input / assets / animator info to the script host, run the Lua
    /// scripts, apply their writes (models, mouse lock, velocities, heights),
    /// advance the animators, then step the sim. Clears stale script errors
    /// when not playing.
    /// Run a script pass with a wall clock around it, into `Bucket::Scripts`.
    ///
    /// The whole pass, not the hooks in it: the per-instance setup, the ref
    /// resolution, the write flush. The sum of the per-script hook figures
    /// accounts for 5.3 of a real game's 12.9 ms step and hides the rest.
    ///
    /// Net of `Bucket::Mirror`, which the host records from inside `sync_scene`
    /// — nested in this span, so it is subtracted here and the buckets still
    /// sum to the frame instead of counting the mirror twice.
    pub(crate) fn timed_script_pass(&mut self, run: impl FnOnce(&mut Self)) {
        use floptle_core::profile::{Bucket, Span};
        // A script's query near ground whose collision triangles are not built
        // answers from the field and hands the ground to a worker, rather
        // than meshing it on the spot: a raycast cost 8 to 29 ms that way.
        let was = floptle_physics::defer_query_meshing(true);
        if !self.script_host.profile().borrow().enabled() {
            run(self);
            floptle_physics::defer_query_meshing(was);
            return;
        }
        let mirror_before = self.script_host.profile().borrow().frame_total(Bucket::Mirror);
        let span = Span::new();
        run(self);
        floptle_physics::defer_query_meshing(was);
        let ms = span.ms();
        let mut p = self.script_host.profile().borrow_mut();
        let mirror = p.frame_total(Bucket::Mirror) - mirror_before;
        p.record(Bucket::Scripts, (ms - mirror).max(0.0));
    }

    /// Run `f` with a wall clock around it, into `bucket`.
    pub(crate) fn timed_into<R>(&mut self, bucket: floptle_core::profile::Bucket, f: impl FnOnce(&mut Self) -> R) -> R {
        // Net of whatever buckets the work recorded inside itself (a render
        // target drawing its world records `render`), so nothing is counted
        // twice and the buckets still add up to the frame.
        let before = self.script_host.profile().borrow().frame_measured();
        let span = floptle_core::profile::Span::new();
        let out = f(self);
        let ms = span.ms();
        let inside = self.script_host.profile().borrow().frame_measured() - before;
        self.profile_record(bucket, (ms - inside).max(0.0));
        out
    }

    /// Give this frame's `camera.transition` calls to the active camera. With
    /// no orthographic camera to play them on, a call's function still runs:
    /// a door must open whatever the camera is.
    pub(crate) fn hand_camera_transitions(&mut self) {
        let reqs = self.script_host.take_camera_transitions();
        if reqs.is_empty() {
            return;
        }
        let cam = floptle_core::active_camera(&self.world)
            .filter(|e| floptle_core::camera2d::is_ortho_camera(&self.world, *e));
        for r in reqs {
            match cam {
                Some(e) => {
                    let mut c = self.world.get::<floptle_core::camera2d::Camera2D>(e).cloned().unwrap_or_default();
                    c.begin_transition(r.style, r.seconds, r.color, r.callback);
                    self.world.insert(e, c);
                }
                None => self.script_host.camera_transition_due(r.callback),
            }
        }
    }

    /// Hand the host every transition function whose moment came this frame,
    /// and tell `camera.transitioning()` whether the active camera is in one.
    pub(crate) fn collect_camera_callbacks(&mut self) {
        let cams: Vec<floptle_core::Entity> = self
            .world
            .query::<floptle_core::camera2d::Camera2D>()
            .filter(|(_, c)| !c.due.is_empty())
            .map(|(e, _)| e)
            .collect();
        for e in cams {
            if let Some(c) = self.world.get_mut::<floptle_core::camera2d::Camera2D>(e) {
                let due = std::mem::take(&mut c.due);
                self.script_host.camera_transition_due(due);
            }
        }
        let on = floptle_core::active_camera(&self.world)
            .and_then(|e| self.world.get::<floptle_core::camera2d::Camera2D>(e))
            .is_some_and(|c| c.transitioning());
        self.script_host.set_camera_transitioning(on);
    }

    /// The colour a camera transition lays over the screen this frame.
    pub(crate) fn camera_cover(&self) -> Option<[f32; 4]> {
        let e = floptle_core::active_camera(&self.world)?;
        self.world.get::<floptle_core::camera2d::Camera2D>(e)?.cover()
    }

    /// How much of the screen a scene fade covers this frame, 0 to 1, and its
    /// colour.
    pub(crate) fn scene_fade_cover(&self) -> Option<[f32; 4]> {
        let f = self.scene_fade.as_ref()?;
        let half = (f.fade.seconds * 0.5).max(1e-4);
        let a = if f.swapped { 1.0 - (f.t - half) / half } else { f.t / half };
        let mut c = f.fade.color;
        c[3] *= a.clamp(0.0, 1.0);
        Some(c)
    }

    pub(crate) fn play_step(&mut self, dt: f32, game_focused: bool) {
        // What the step publishes before the scripts' frame begins is part of
        // feeding it: counted into `frameFeed` with the clock and the input.
        let feed = self.open_wait();
        self.publish_water_worlds();
        // **`app.*` is driven from inside the step, not around it.** There are
        // two hosts that run gameplay — the windowed frame and `floptle run`'s
        // headless loop — and a settings API wired into only one of them is a
        // menu that works in the editor and does nothing in a build. Every host
        // reaches gameplay through here, so this is the one place that cannot be
        // half-wired.
        if self.playing {
            // The tick poses go back under what the last frame drew, before
            // anything of this frame reads a node (`tick_blend`).
            self.tick_blend.restore(&mut self.world);
            self.push_app_info();
            // Input a script simulated last frame, before anything reads input.
            self.apply_simulated_input();
            // Files the player picked or dropped, for the scripts about to run.
            self.pump_files();
            self.publish_terrain_stats(dt);
            // Last frame's wakes, every tick of it, for `perf.counts().wakes`.
            self.script_host.profile().borrow_mut().set_wakes(floptle_physics::take_wake_counts());
        }
        // `perf.fogPaths`: only while a game runs, so Stop puts the view back.
        let fog_paths = self.playing && self.script_host.profile().borrow().fog_paths();
        if let Some(rm) = self.raymarch.as_mut() {
            rm.set_fog_debug(fog_paths);
        }
        self.close_wait(feed, "frameFeed");
        // Play mode: advance the (pausable) script clock and run the Lua scripts
        // attached to nodes. Scripts hot-reload as their files change.
        if self.playing {
            // A fading transition: out to the colour, the swap while the
            // screen is covered, and back in. Timed on the real clock, so a
            // paused or slowed game still gets out of a menu.
            if let Some(mut f) = self.scene_fade.take() {
                f.t += dt.max(0.0);
                let half = f.fade.seconds * 0.5;
                if !f.swapped && f.t >= half {
                    f.swapped = true;
                    let req = f.req.clone();
                    self.timed_wait("sceneLoad", |ed| ed.perform_scene_request(&req));
                }
                if f.t < f.fade.seconds {
                    self.scene_fade = Some(f);
                }
            }
            // A scene transition a script queued last frame happens first —
            // at a frame boundary, never mid-frame under the scripts that
            // asked for it (offline/host = switch; joined client = refused).
            for req in std::mem::take(&mut self.pending_scene) {
                let swap = req.is_swap();
                if let floptle_script::SceneRequest::Load { name, fade: Some(fade) } = &req {
                    // A second fade asked for before the swap retargets the
                    // one running; after the swap it starts afresh.
                    let plain = floptle_script::SceneRequest::Load { name: name.clone(), fade: None };
                    match self.scene_fade.as_mut() {
                        Some(f) if !f.swapped => f.req = plain,
                        _ => self.scene_fade = Some(SceneFadeRun { req: plain, fade: *fade, t: 0.0, swapped: false }),
                    }
                    break;
                }
                self.timed_wait("sceneLoad", |ed| ed.perform_scene_request(&req));
                // A full swap ends the queue: the requests behind it named the
                // world that no longer exists, and the new scene's own `start`
                // is the right place to ask for anything else.
                if swap {
                    break;
                }
            }
            // Each phase of the frame is named inside `untimed` for whatever of
            // it no bucket measured, so a slow frame that no bucket explains
            // still says which phase it happened in.
            let FrameFeed { sdt, dir, aim, frame_input } = self.timed_wait("frameFeed", |ed| ed.feed_frame_scripts(dt, game_focused));
            // Cloud layers drift with their wind and boil on the game's clock,
            // so a pause holds them; a layer a game drives is left alone.
            crate::cloud_layers::advance(&mut self.world, f64::from(sdt));
            self.timed_wait("frameScripts", |ed| {
                ed.run_frame_scripts(sdt, &dir);
                ed.queue_script_effects();
            });
            // Region streaming on the real clock: a held world (a loading
            // screen) still streams in around its players.
            self.stream_frame(dt);
            self.timed_wait("frameTicks", |ed| ed.tick_loop(sdt, aim, game_focused));
            self.timed_wait("frameLate", |ed| ed.late_pass(sdt, frame_input));
            self.timed_wait("frameSettle", |ed| ed.settle_frame(sdt));
        } else if !self.script_errors.is_empty() {
            self.script_errors.clear();
        }
    }

    /// The clock and the facts the frame pass reads: the script delta, the
    /// scripts folder, the camera aim, and the input snapshot the tick loop
    /// later restores.
    fn feed_frame_scripts(&mut self, dt: f32, game_focused: bool) -> FrameFeed {
        // Pausing freezes the clock and the frame delta scripts see, so
        // dt-driven motion stops too (not just `time`-driven motion).
        let sdt = if self.paused { 0.0 } else { dt };
        // `node.carry` in `update`: the ticks run since the last one.
        let carried = std::mem::take(&mut self.frame_carry);
        self.script_host.set_carry(carried);
        self.play_t += sdt;
        // Direct field access (not the `scripts_dir()` method) so we don't take
        // a whole-`self` borrow while gpu/egui are mutably borrowed here.
        let dir = self.project_root.join("scripts");
        // Feed the physics body state to scripts so they can read node.grounded and
        // read/write node.vx/vy/vz (a script sets velocity, physics then integrates).
        self.adopt_bodies_switched_on();
        if self.sim.is_some() {
            let states = self.script_body_states();
            self.script_host.set_bodies(states);
        }
        // The active camera's view angles ride every input snapshot
        // (`input.aimYaw()`): camera-relative movement stays deterministic
        // under prediction because the aim is part of the input command.
        let aim = floptle_core::active_camera(&self.world).map(|e| {
            let wt = floptle_core::world_transform(&self.world, e);
            let (yaw, pitch, _) = wt.rotation.to_euler(floptle_core::math::EulerRot::YXZ);
            [yaw, pitch]
        });
        // Repeaters first: a list whose count changed last frame gets its
        // rows now, so this frame's layout, hit-testing and hooks all see
        // the same set of rows the player is looking at.
        let ui_t = floptle_core::profile::Span::new();
        self.ui_repeaters();
        // Game-UI interaction (buttons + draggable sliders): detect hover/press/
        // click against this frame's layout before scripts run, so a dragged
        // slider's value is already in the ECS when `update` reads it. The hook
        // events dispatch to Lua right after the run.
        self.ui_interact();
        // game UI: repeater expansion, the layout solve and hit-testing.
        self.profile_record(floptle_core::profile::Bucket::Ui, ui_t.ms());
        // Feed the player input to scripts (the Lua `input` API) — but only while the
        // Game view is focused. In the Scene view you're editing, not playing, so the
        // game gets neutral input (the character stops moving) even though physics
        // keeps simulating.
        // …and while the editor is holding the pointer (Escape, with the
        // game still asking for it), the mouse half of that input is the
        // editor's. Freeing the cursor would otherwise be half a fix: the
        // camera script keeps reading raw motion, so the view spins the
        // whole way over to the Inspector and every click on it also
        // reaches the game. Keys keep flowing — the game is still playing.
        let mouse_is_the_editors = self.cursor_freed;
        // …and while the platform's overlay (Steam's Shift+Tab) is up, the
        // keys are the overlay's, on the same neutral-input rule. The sim
        // keeps running — a networked session cannot pause for one
        // player's shopping trip — but a key held through the open is
        // released here rather than stuck down until it's next pressed.
        let input_live = game_focused && !self.script_host.overlay_active();
        // How long this frame's input was gathered over (`inputDt`), and so
        // how much more the ticks' accumulators now hold.
        let interval = self.frame_input_dt.take().unwrap_or(dt).max(0.0);
        self.tick_input_span += interval;
        let frame_input = if input_live {
            floptle_script::InputSnapshot {
                keys_down: self.input_keys.clone(),
                keys_pressed: self.input_keys_pressed.clone(),
                keys_released: self.input_keys_released.clone(),
                // Whatever a focused text field did not eat.
                typed: self.input_typed.clone(),
                mouse: self.cursor.map(|c| (c.x, c.y)).unwrap_or((0.0, 0.0)),
                mouse_delta: if mouse_is_the_editors {
                    (0.0, 0.0)
                } else {
                    self.input_mouse_delta
                },
                scroll: if mouse_is_the_editors { 0.0 } else { self.input_scroll },
                buttons_down: if mouse_is_the_editors {
                    [false; 3]
                } else {
                    self.input_buttons
                },
                buttons_pressed: if mouse_is_the_editors {
                    [false; 3]
                } else {
                    self.input_buttons_pressed
                },
                aim,
                touches: self.touches.snapshot(),
                interval,
            }
        } else {
            floptle_script::InputSnapshot { aim, interval, ..Default::default() }
        };
        self.script_host.set_input(frame_input.clone());
        // …and the action layer's frame domain, off the same devices and
        // the same focus rule, so `input.action(...)` and `input.key(...)`
        // agree about whether the game is being played this frame.
        self.resolve_frame_actions(sdt, input_live);
        // Lend the sim's colliders to scripts so `raycast(...)` works this frame
        // (physics doesn't step until after scripts, so this is safe). The sim
        // origin rides along so ray coordinates convert world ↔ sim frame.
        if let Some(sim) = self.sim.as_mut() {
            self.script_host
                .set_colliders(std::mem::take(&mut sim.world.colliders), sim.world.origin);
        }
        // …and the dynamic bodies' hulls (copies), so rays can hit
        // players/crates and identify the node (`hit.node`).
        if let Some(sim) = self.sim.as_ref() {
            self.script_host.set_hulls(sim.body_hulls(&self.world));
        }
        // Lend the asset root (for `assets.getFile/getContents`) and the material
        // presets (so `node.material = "Gold"` resolves) for this frame's scripts.
        self.point_scripts_at_project();
        // The running scene's name, for `scene.current()`.
        self.script_host.set_scene_name(&self.scene_name);
        // The scene's bodies of water, in world coordinates — `water.depthAt`
        // answers the same question the solver does, from the same geometry,
        // so a swim state can never disagree with the physics floating it.
        self.script_host.set_water_volumes(crate::shading::water_infos(&self.world));
        self.script_host.set_water_swells(crate::shading::water_swells(&self.world));
        self.script_host.set_materials(
            self.materials.iter().map(|(n, d)| (n.clone(), d.to_material())).collect(),
        );
        // Feed each animator's state (layers/current/time) so scripts can read
        // anim:state()/:time()/:clips() this frame.
        self.script_host.set_anim_info(anim::build_info(&self.anim));
        // Feed each particle node's state so scripts can read
        // node:particles():isPlaying()/:alive() this frame.
        self.script_host.set_vfx_info(self.vfx.script_info(&self.world));
        // Feed sound playback state so scripts can read sound:isPlaying()/
        // :position() this frame.
        #[cfg(feature = "devices")]
        self.script_host.set_audio_info(self.audio.script_info());
        // Feed each assembly's live compound state (`assembly.info`).
        self.feed_assembly_info();
        FrameFeed { sdt, dir, aim, frame_input }
    }

    /// The frame pass: `update` and the UI hooks, then what the scripts
    /// asked for — mouse lock, scene loads, captions, frame steps, animation,
    /// velocity writes, assembly and terrain commands.
    fn run_frame_scripts(&mut self, sdt: f32, dir: &std::path::Path) {
        self.refresh_wind_frames();
        let (sdt, t) = self.sim_clock_for(false, sdt, self.play_t);
        self.timed_script_pass(|s| s.script_host.run(&mut s.world, dir, sdt, t));
        // UI hook events (clicked / hoverStart / …) fire against the run's
        // fresh scene mirror, with their own write flush.
        let ui_events = std::mem::take(&mut self.ui_events);
        self.script_host.run_ui_hooks(&mut self.world, &ui_events);
        self.script_errors = self.script_host.errors().to_vec();
        // Apply any mouse lock/unlock a script requested this frame (grab + hide the
        // cursor for free-look, or release it). The state persists until changed/Stop.
        // Deduped against the current state: shipped camera scripts call
        // setMouseLocked every frame from update(), and re-issuing the OS grab at
        // frame rate tears down/recreates the pointer lock each time (on Wayland
        // that reads as a flickering, uncontrollable cursor).
        if let Some(want) = self.script_host.take_mouse_lock() {
            // An explicit unlock is a game saying "the pointer is mine now",
            // and it has to release the editor's click-to-play trap too —
            // that is a second, invisible lock owner the game has no way to
            // reach. Deduping it against `script_mouse_lock` would drop the
            // call entirely in the case that matters, because a game opening
            // a menu never locked the mouse in the first place.
            let freed_trap = !want && std::mem::take(&mut self.game_trap);
            // …and it ends any editor override, because there is nothing
            // left to override: the game and the editor now agree that the
            // pointer is loose, and a game that opens its own menu two
            // minutes after you pressed Escape must get its clicks.
            if !want {
                self.cursor_freed = false;
            }
            if want != self.script_mouse_lock {
                self.script_mouse_lock = want;
                // While the editor is holding the pointer, the game's wish
                // is recorded and not applied — it lands the moment you
                // click back into the Game view. This is the whole reason
                // Escape works against a camera script that re-locks every
                // frame: the re-lock is a no-op until you say so.
                if !self.cursor_freed
                    && let Some(window) = self.window.as_ref()
                {
                    self.cursor_lock_soft = grab_cursor(window, want);
                }
            } else if freed_trap
                && let Some(window) = self.window.as_ref()
            {
                // Nothing changed as far as the script flag goes, but the
                // trap was the one holding the OS grab — let it go.
                self.cursor_lock_soft = grab_cursor(window, false);
            }
        }
        // A `scene.load(...)` from this frame's scripts: queued, performed
        // at the top of the next frame (see above).
        // `ui.focus(node)` from a script. Applied after the run so the
        // hooks fire on the next frame's pass, in the same place engine-
        // driven focus changes fire them — one code path, one ordering.
        if let Some(want) = self.script_host.take_ui_focus_request() {
            self.ui_focus_set(want);
        }
        self.pending_scene.extend(self.script_host.take_scene_requests());
        // Accessibility: the settings a game's options menu
        // wrote this frame come back out, and the captions it asked for join
        // the on-screen queue. Read after the run so a menu that changes text
        // scale is honoured by the very next layout.
        self.access = self.script_host.access();
        // Captions age out on their own — a line nobody removed is a line
        // covering the game.
        for c in &mut self.captions {
            c.1 -= sdt;
        }
        self.captions.retain(|c| c.1 > 0.0);
        for c in self.script_host.take_captions() {
            // Newest last, and a modest cap: captions are read in order, and a
            // game spamming them would otherwise cover its own screen.
            self.captions.push((c.text, c.seconds));
            if self.captions.len() > 4 {
                self.captions.remove(0);
            }
        }
        // `water.setFrozen(node, on)` — freezing is a state, so it lands on
        // the node, and the solver's water field, built from the scene every
        // frame, takes it from there this same frame. Nothing is rebuilt: a
        // game freezing and thawing a sea as the camera comes and goes must
        // not re-import every collider in the level each time.
        // `water.setSwell(node, waves)`: the node's waves are a field of its
        // Water Volume, so they save with the scene and show in the
        // Inspector like any other.
        for (eid, waves) in self.script_host.take_water_swell_writes() {
            let Some(e) = self.world.entity_with::<Matter>(eid) else {
                continue;
            };
            match self.world.get_mut::<Matter>(e) {
                Some(Matter::WaterVolume { waves: w, .. }) => *w = waves,
                _ => self.console.push(
                    floptle_script::LogLevel::Warn,
                    "water.setSwell: that node is not a Water Volume".into(),
                    None,
                ),
            }
        }
        for (eid, on) in self.script_host.take_water_freezes() {
            let Some(e) = self.world.entity_with::<Matter>(eid) else {
                continue;
            };
            match self.world.get_mut::<Matter>(e) {
                Some(Matter::WaterVolume { frozen, .. }) => *frozen = on,
                _ => self.console.push(
                    floptle_script::LogLevel::Warn,
                    "water.setFrozen: that node is not a Water Volume".into(),
                    None,
                ),
            }
        }
        // GPU-load any models a script swapped via `node.model` (the Matter is
        // already updated by run; re-importing here means the new mesh renders
        // this frame).
        self.load_script_swapped_models();
        // (A static piece a script moved, and a tilemap a script repainted,
        // are followed below, once the colliders are back from the scripts.)
        // `physics.step([n])` from a script — the same frame-stepper as ⏭. Drained
        // in the frame pass, not inside the tick loop: once the tick is frozen that
        // loop doesn't run, so a request drained there could never be the thing that
        // unfreezes it. And before animation, so the step it releases advances the
        // pose on the same frame as the gameplay tick rather than one behind.
        let steps = self.script_host.take_frame_steps();
        if steps > 0 {
            self.step_tick(steps);
        }
        // Animation: bind + apply queued Lua animator commands + advance every
        // controller (ordering: scripts → animation → physics), then dispatch
        // fired clip events back into the node's scripts.
        let anim_cmds = self.take_spring_specs(self.script_host.take_anim_commands());
        // A frame-step advances animation by exactly the ticks it is about to
        // release (the tick loop consumes `tick_steps` further down), so the pose
        // you are looking at belongs to the gameplay frame you stopped on. Paused
        // with no step pending, `sdt` is already 0.
        let anim_dt = if self.paused {
            self.tick_steps as f32 * self.game_tick.step
        } else {
            sdt
        };
        let anim_t = floptle_core::profile::Span::new();
        let view = floptle_core::active_camera(&self.world).and_then(|c| match self.world.get::<Matter>(c) {
            Some(Matter::Camera { fov_y, ortho: false, .. }) => {
                Some(anim::AnimView::from_camera(&floptle_core::world_transform(&self.world, c), *fov_y))
            }
            _ => None,
        });
        let fired = anim::advance_animators(
            &mut self.anim,
            &mut self.world,
            &self.mesh_registry,
            anim_dt,
            anim_cmds,
            anim::CullBy::Camera(view),
        );
        {
            let (n, culled) = self.anim.counts;
            self.script_host.profile().borrow_mut().set_anim_counts(n, culled);
            self.anim.publish_bones(&self.world, &self.mesh_registry, &mut self.script_host.bone_poses());
        }
        // Animation: clip sampling, blending, pose composition and CPU
        // skinning.
        self.profile_record(floptle_core::profile::Bucket::Animation, anim_t.ms());
        for (eid, func) in fired {
            self.script_host.call_function(&mut self.world, eid, &func);
        }
        // Animator warnings (e.g. play() on a state name the controller
        // doesn't have) surface in the Console, once per name.
        for msg in self.anim.warnings.drain(..) {
            self.console.push(floptle_script::LogLevel::Warn, msg, None);
        }
        // Event handlers can log/raise — surface those in the Scripting tab
        // (run() cleared + snapshotted errors before the dispatch above).
        if !self.script_host.errors().is_empty() {
            self.script_errors = self.script_host.errors().to_vec();
        }
        // Apply script velocity writes, then run the gameplay tick loop (docs/
        // netcode-design.md §3): each banked 60 Hz tick runs `fixedUpdate` with a
        // per-tick input snapshot, applies its writes, and steps physics exactly one
        // tick — the deterministic unit netcode snapshots/prediction share. Rendered
        // transforms interpolate across the current tick (anti-stutter). Gravity is
        // rebuilt from the scene's GravityVolume node(s) every frame (cheap scan) so
        // tweaking mode/strength/radius takes effect immediately. The active camera
        // is the floating-origin focus: drift far enough and the sim recenters on it.
        // The colliders come back from the scripts (lent for raycasts) before
        // anything changes them: a static piece a script moved takes its
        // collider with it, and a tilemap a script repainted is rebuilt. Done
        // while they were lent, both edited an empty list and the next
        // reclaim put the old colliders back.
        if let Some(sim) = self.sim.as_mut() {
            sim.world.set_colliders(self.script_host.take_colliders());
        }
        self.land_spawns_on_moving_worlds();
        self.follow_static_colliders();
        self.follow_tile_colliders();
        self.apply_scatter_resettles();
        // Water is rebuilt every frame for the same reason gravity is:
        // a WaterVolume spawned, moved, resized,
        // disabled or destroyed while the game is running must be in
        // the solver's field the same frame it is in the renderer's —
        // `water_draw` already gathers from the live world every
        // frame, so the two were disagreeing about *when* a pool
        // exists, not about what it is. Same cost shape as gravity's
        // scan (cheap on a level of a few thousand nodes); "static
        // per step" (the doc comment on `PhysicsWorld::water`) is a
        // claim about determinism within one tick, not about being
        // built once per session. The water scripts declared, which no
        // node carries, goes in with it.
        self.build_frame_water();
        if let Some(sim) = self.sim.as_mut() {
            sim.world.gravity = Self::build_gravity_field(&self.world, sim.world.origin);
            // Live Inspector edits: re-read RigidBody tunables (shape/size, friction,
            // restitution, gravity, pos/rot locks) into the running bodies each frame —
            // no teleport.
            sim.sync_dynamic_params(&self.world);
            sim.sync_joints(&mut self.world);
            // `update`'s velocity/height writes apply before the first tick, so
            // frame-pass controllers (the pre-fixedUpdate style) behave as before.
            for (eid, v) in self.script_host.take_body_changes() {
                sim.set_body_velocity(eid, Vec3::new(v[0], v[1], v[2]));
                // Written in the frame the body is in now: no SOI seam on the
                // next carry (see `Editor::space_frame`).
                self.space_frame.remove(&eid);
            }
            for (eid, h) in self.script_host.take_body_height_changes() {
                sim.set_body_height(eid, h);
            }
            for (eid, on) in self.script_host.take_body_sleep_changes() {
                sim.set_body_asleep(eid, on);
            }
            for (eid, s) in self.script_host.take_body_spin_changes() {
                sim.set_body_spin(eid, s.to_radians());
            }
            for (eid, t) in self.script_host.take_body_drop_changes() {
                sim.set_body_drop_through(eid, t);
            }
            for eid in self.script_host.take_body_snap_skips() {
                sim.skip_body_ground_snap(eid);
            }
            for (eid, p) in self.script_host.take_body_pos_changes() {
                sim.set_body_position(eid, DVec3::new(p[0], p[1], p[2]));
                self.space_frame.remove(&eid);
            }
        }
        // Assembly commands from the frame pass (`assembly.forceAt` in
        // `update`, splits from UI handlers): forces arm the coming ticks,
        // splits happen now.
        self.drain_assembly_cmds();
        // Collision meshes rebuilt since an earlier edit land before any tick.
        self.pump_collision_meshes();
        // Terrain edits queued by the frame pass (`terrain.sculpt/dig/...`):
        // applied to the authority field + the sim's collider copy before any
        // tick steps.
        self.drain_script_terrain_ops();
    }

    /// Hand this tick's carry to `fixedUpdate` (`node.carry`), and add it to
    /// what the frame passes will read.
    fn publish_tick_carry(&mut self) {
        for (eid, d) in &self.tick_carry {
            let f = self.frame_carry.entry(*eid).or_insert([0.0; 3]);
            for (a, b) in f.iter_mut().zip(d) {
                *a += b;
            }
        }
        self.script_host.set_carry(self.tick_carry.clone());
    }

    /// Land the nodes scripts asked to spawn now, rather than at the end of
    /// the frame, while celestial bodies are moving on their rails. A script
    /// places a spawn against where a planet is this pass; the ticks in
    /// between carry everything already on the planet along with it, and a
    /// node that arrived after them was left where the planet had been, 4 to
    /// 6 m off at a planet's orbital speed, along with any assembly a spawn
    /// callback built from it. A world with nothing on rails keeps the
    /// frame-end landing.
    fn land_spawns_on_moving_worlds(&mut self) {
        if self.space_rails_prev.is_empty() {
            return;
        }
        for _ in 0..8 {
            let spawns = self.script_host.take_spawn_requests();
            let creates = self.script_host.take_create_requests();
            if spawns.is_empty() && creates.is_empty() {
                break;
            }
            self.apply_spawn_batch(spawns, creates);
        }
    }

    /// The body state scripts read (`node.vx`, `node.grounded`, …) for every
    /// dynamic body and every assembly root. A craft in distant-craft LOD
    /// reads as the craft, the same as `assembly.info`: free, and moving at
    /// its rails velocity, not the anchored stand-in the sim holds for it.
    pub(crate) fn script_body_states(&self) -> HashMap<u32, floptle_script::BodyState> {
        let mut states = HashMap::new();
        let Some(sim) = self.sim.as_ref() else { return states };
        for r in sim.body_states() {
            states.insert(r.entity.index(), crate::play::body_state(&r));
        }
        for (eid, vel, up, grounded, pos, asleep) in sim.compound_states() {
            let (vel, grounded) = match self.lod_state(eid) {
                Some((_, grounded, v)) => (v, grounded),
                None => ([vel.x, vel.y, vel.z], grounded),
            };
            states.insert(
                eid,
                floptle_script::BodyState {
                    vel,
                    up: [up.x, up.y, up.z],
                    grounded,
                    height: 0.0,
                    pos: [pos.x, pos.y, pos.z],
                    // Compounds resolve contacts per shape with real
                    // impulses; "the floor under it" isn't one normal.
                    ground_normal: None,
                    wall_normal: None,
                    asleep,
                    wake: sim.compound_of(eid).map_or("settling", |c| c.wake.name()),
                    spin: 0.0,
                    // Likewise one force: a craft's wheels, its own bodies,
                    // each say what their ground pushes back with.
                    contact_force: 0.0,
                    // An assembly has no feet.
                    snap_delta: 0.0,
                    snap_step: false,
                },
            );
        }
        states
    }

    /// The gameplay tick loop: fixed steps against the accumulated clock,
    /// each with its own input snapshot, then the interpolated writeback.
    fn tick_loop(&mut self, sdt: f32, aim: Option<[f32; 2]>, game_focused: bool) {
        // tweaking mode/strength/radius takes effect immediately. The active camera
        // is the floating-origin focus: drift far enough and the sim recenters on it.
        let focus = floptle_core::active_camera(&self.world)
            .map(|e| floptle_core::world_transform(&self.world, e).translation);
        if self.sim.is_some() {
            self.game_tick.accumulate(sdt);
            // Frame-step. While frozen the clock banks nothing (so unpausing can
            // never release a burst of caught-up ticks) and `tick_steps` is the only
            // thing that lets a tick through. Draining the accumulator also drops
            // `alpha` to 0, so what you look at between steps is the tick pose
            // itself, not an interpolated one — which is the whole point of
            // stopping on a frame.
            let stepping = self.paused;
            if stepping {
                self.game_tick.reset();
            } else {
                // Steps queued while running are meaningless — never let them bank.
                self.tick_steps = 0;
            }
            // A tick that costs more than the time it simulates can't be caught
            // up with: each catch-up tick lengthens the frame, which banks more
            // ticks for the next one. Past that point one tick a frame is all
            // that runs, and the game plays in slow motion instead of at 2 fps.
            let slow_motion = self.tick_load.overloaded()
                && self.overload_policy() == floptle_core::OverloadPolicy::SlowMotion;
            // The project's catch-up budget: a frame stops running ticks once
            // another would take it past the budget, and drops the rest. A
            // frame that was long for another reason (the GPU, the display)
            // may spend as long on its ticks as the rest of it took, so a
            // machine that draws slowly still plays in real time.
            let budget = floptle_core::frame_tick_budget(
                self.tick_budget_ms(),
                sdt,
                self.tick_load.last_spent_ms(),
            );
            let ticks_began = floptle_core::time::Instant::now();
            let mut ticks_run = 0u32;
            let mut ticks_dropped = 0u32;
            loop {
                if stepping {
                    if self.tick_steps == 0 {
                        break;
                    }
                    self.tick_steps -= 1;
                } else if (slow_motion && ticks_run >= 1)
                    || (budget.is_some()
                        && !floptle_core::within_tick_budget(
                            ticks_run,
                            ticks_began.elapsed().as_secs_f32() * 1000.0,
                            budget,
                        ))
                {
                    // Slow motion's one tick, or the catch-up budget spent:
                    // what is still banked is dropped, not carried.
                    let before = self.game_tick.dropped();
                    self.game_tick.drop_backlog();
                    let step = self.game_tick.step as f64;
                    ticks_dropped = ((self.game_tick.dropped() - before) / step).round() as u32;
                    if ticks_dropped > 0 && !slow_motion && !self.tick_budget_said {
                        self.tick_budget_said = true;
                        let msg = format!(
                            "the catch-up budget ({:.0} ms, Project Settings) dropped {ticks_dropped} fixed tick(s) \
                             in one frame: the game ran slower than real time for a moment rather than \
                             stutter. perf.frames() rows count them as ticksDropped. Said once a Play.",
                            budget.unwrap_or(0.0)
                        );
                        self.console.push(floptle_script::LogLevel::Debug, msg, None);
                    }
                    break;
                } else if !self.game_tick.tick() {
                    break;
                }
                if ticks_run == 0 {
                    self.warn_kinematic_moved_between_ticks();
                }
                ticks_run += 1;
                self.game_tick_no += 1;
                // What this tick's scripts move is drawn blended from where
                // it stood when the tick began (`tick_blend`).
                self.tick_blend.begin_tick();
                // Celestial rails first (solar demo S2): body nodes + their
                // terrain collider anchors + gravity centers + the space.*
                // snapshot all reflect this tick before scripts and physics.
                self.update_space_rails(self.game_tick.step as f64);
                self.publish_tick_carry();
                self.pose_water_for_tick(true);
                // Per-tick input: consume the tick accumulators (edges bank between
                // ticks so a between-tick press is never lost). Neutral when the
                // Game view isn't focused — but still consumed, so stale edges
                // don't fire on refocus.
                // The input this tick reads covers every frame since a tick
                // last read it; a second tick in one frame reads none.
                let interval = std::mem::take(&mut self.tick_input_span);
                let snap = if game_focused {
                    // The accumulators are drained either way — while the
                    // editor holds the pointer the mouse half is dropped
                    // rather than banked, so nothing fires in a burst the
                    // moment you hand the cursor back.
                    let (dx, dy) = std::mem::take(&mut self.tick_mouse_delta);
                    let wheel = std::mem::take(&mut self.tick_scroll);
                    let pressed = std::mem::take(&mut self.tick_buttons_pressed);
                    let mine = self.cursor_freed;
                    floptle_script::InputSnapshot {
                        keys_down: self.input_keys.clone(),
                        keys_pressed: std::mem::take(&mut self.tick_keys_pressed),
                        keys_released: std::mem::take(&mut self.tick_keys_released),
                        typed: std::mem::take(&mut self.tick_typed),
                        mouse: self.cursor.map(|c| (c.x, c.y)).unwrap_or((0.0, 0.0)),
                        mouse_delta: if mine { (0.0, 0.0) } else { (dx, dy) },
                        scroll: if mine { 0.0 } else { wheel },
                        buttons_down: if mine { [false; 3] } else { self.input_buttons },
                        buttons_pressed: if mine { [false; 3] } else { pressed },
                        aim,
                        // The frame's fingers: a touch is read per frame, so
                        // every tick inside one sees the same list.
                        touches: self.touches.snapshot(),
                        interval,
                    }
                } else {
                    self.tick_keys_pressed.clear();
                    self.tick_keys_released.clear();
                    self.tick_typed.clear();
                    self.tick_mouse_delta = (0.0, 0.0);
                    self.tick_scroll = 0.0;
                    self.tick_buttons_pressed = [false; 3];
                    floptle_script::InputSnapshot { aim, interval, ..Default::default() }
                };
                // Keep what the scripts saw: prediction records + ships it.
                self.last_tick_input = snap.clone();
                self.script_host.set_input(snap);
                // The action layer's tick domain — the one with input
                // history, so motions and buffers advance exactly once per
                // tick regardless of framerate. Drains the banked edges.
                //
                // A rollback session owns that domain instead: every peer's
                // input, including ours, is written into its slot at its
                // Applied tick and history advances exactly once from
                // there. Resolving devices here as well would advance it a
                // second time and halve every motion window on the local
                // player only (see `InputSystem::sample_tick`). The driver
                // also runs its fighters' hooks and steps their bodies —
                // the rest of this tick then runs for everything else.
                if self.net_rollback.is_some() {
                    self.net_rollback_tick(game_focused);
                } else {
                    self.resolve_tick_actions(self.game_tick.step, game_focused);
                }
                self.adopt_bodies_switched_on();
                if self.sim.is_some() {
                    // Fresh body state for this tick (post previous tick's physics).
                    let states = self.script_body_states();
                    self.script_host.set_bodies(states);
                }
                if let Some(sim) = self.sim.as_mut() {
                    // Lend colliders so `raycast(...)` works inside `fixedUpdate` too.
                    self.script_host.set_colliders(
                        std::mem::take(&mut sim.world.colliders),
                        sim.world.origin,
                    );
                    self.script_host.set_hulls(sim.body_hulls(&self.world));
                }
                // `time` on the fixed pass is the tick clock: ticks run, plus
                // the time the catch-up cap and slow motion threw away, so it
                // stays within a tick of the frame clock `update` reads. Ticks
                // alone fell behind for good after a long load, and a deadline
                // set in `update` and checked in `fixedUpdate` never came.
                let sim_time = self.sim_now();
                self.script_host.set_sim_clock(sim_time, self.game_tick.step as f64);
                let tick_time = if self.project.script_clock == floptle_scene::ScriptClockDoc::Simulation {
                    sim_time as f32
                } else {
                    (sim_time + self.game_tick.dropped()) as f32
                };
                // `tickTime` is this tick's `time`, and a tick pass stands on
                // its own tick: no blend.
                self.tick_blend.tick_time = tick_time as f64;
                self.script_host.set_tick_clock(0.0, self.tick_blend.tick_time);
                // From here to the end of the fixed pass, every transform a
                // script writes is noted with the pose it had before.
                self.tick_blend.record(&mut self.world);
                // Real hosting: each remote player's Predicted node runs
                // with its owner's replayed input for this tick — the
                // one-script model (§6), server side. Those nodes are
                // filtered out of the global passes; run_*_for bypasses
                // the filters. The host's own input is restored after.
                if !self.net_remote_predicted.is_empty() && self.net_server.is_some() {
                    if let Some(s) = self.net_server.as_mut() {
                        // Tick-start pump so this tick's freshest client
                        // inputs are in the buffer before scripts consume.
                        s.pump_server(&self.world, self.game_tick_no);
                    }
                    for (e, owner) in self.net_remote_predicted.clone() {
                        let Some(s) = self.net_server.as_mut() else { break };
                        let inp = s.input_for(owner, self.game_tick_no);
                        crate::input_actions::apply_net_input_to(&self.script_host, &inp);
                        let eix = e.index();
                        self.timed_script_pass(|s| {
                            s.script_host.run_frame_for(
                                &mut s.world,
                                eix,
                                s.game_tick.step,
                                tick_time,
                            );
                            s.script_host.run_fixed_for(
                                &mut s.world,
                                eix,
                                s.game_tick.step,
                                tick_time,
                            );
                        });
                    }
                    self.script_host.set_input(self.last_tick_input.clone());
                }
                // A predicted node's `update` rides the tick clock (its
                // frame pass is filtered) so client + server integrate the
                // same controller identically — see net.rs.
                if let Some((pe, _)) = &self.net_predictor {
                    let pe = pe.index();
                    self.timed_script_pass(|s| {
                        s.script_host.run_frame_for(&mut s.world, pe, s.game_tick.step, tick_time)
                    });
                }
                self.feed_assembly_info();
                self.timed_script_pass(|s| {
                    s.script_host.run_fixed(&mut s.world, s.game_tick.step, tick_time)
                });
                self.queue_script_effects();
                self.tick_blend.pause(&mut self.world);
                if let Some(sim) = self.sim.as_mut() {
                    sim.world.set_colliders(self.script_host.take_colliders()); // reclaim
                }
                self.land_spawns_on_moving_worlds();
                if let Some(sim) = self.sim.as_mut() {
                    // Apply the tick's writes, then step physics exactly one tick.
                    sim.sync_dynamic_params(&self.world);
                    sim.sync_joints(&mut self.world);
                    sim.sync_surface_friction(&self.world);
                    sim.world.set_slot_friction(&self.script_host.terrain_slot_friction());
                    for (eid, v) in self.script_host.take_body_changes() {
                        sim.set_body_velocity(eid, Vec3::new(v[0], v[1], v[2]));
                        // A script's velocity is in the frame the body is in
                        // now: no SOI seam step on top of it.
                        self.space_frame.remove(&eid);
                    }
                    for (eid, h) in self.script_host.take_body_height_changes() {
                        sim.set_body_height(eid, h);
                    }
                    for (eid, on) in self.script_host.take_body_sleep_changes() {
                        sim.set_body_asleep(eid, on);
                    }
                    for (eid, s) in self.script_host.take_body_spin_changes() {
                        sim.set_body_spin(eid, s.to_radians());
                    }
                    for (eid, t) in self.script_host.take_body_drop_changes() {
                        sim.set_body_drop_through(eid, t);
                    }
                    for eid in self.script_host.take_body_snap_skips() {
                        sim.skip_body_ground_snap(eid);
                    }
                    for (eid, p) in self.script_host.take_body_pos_changes() {
                        sim.set_body_position(eid, DVec3::new(p[0], p[1], p[2]));
                        // A teleport is not a flight across a sphere of
                        // influence: forget the frame it was in, so the next
                        // carry adopts the new one without the seam's
                        // velocity step (`Editor::space_frame`).
                        self.space_frame.remove(&eid);
                    }
                }
                // `fixedUpdate`'s assembly thrust arms this tick's substeps.
                self.drain_assembly_cmds();
                // This tick's terrain edits (`fixedUpdate` digs) land before the
                // step: the tick that dug the hole also falls into it.
                self.drain_script_terrain_ops();
                // Bound crash loss on `save.*` data: flush every ~5 s of ticks
                // (a clean no-op while the store is unchanged).
                if self.game_tick_no.is_multiple_of(300) {
                    self.script_host.flush_save();
                }
                // `physics.pause(on)` gates the whole physics step (scripts,
                // rails and streaming keep running — loading screens hold
                // the world still while it assembles). Queued held forces
                // are dropped, not banked: unpausing must not fire a burst
                // of accumulated thrust.
                if let Some(on) = self.script_host.take_physics_pause_request() {
                    self.physics_paused = on;
                    self.script_host.set_physics_paused(on);
                }
                // A node a script switched off takes its colliders and its
                // body with it, and brings them back when switched on.
                // …and so does a room the streaming switched this tick: it runs
                // here, before the step, so a player teleported this tick
                // stands on a floor that is in the sim this tick.
                let streamed = self.stream_tick();
                if self.script_host.take_enabled_toggled() | streamed {
                    self.sync_switches_to_physics();
                }
                // `physics.ignorePair` requests from this tick's scripts.
                if let Some(sim) = self.sim.as_mut() {
                    for (a, b, secs) in self.script_host.take_ignore_pairs() {
                        if !sim.ignore_pair(a, b, secs) {
                            self.console.push(
                                floptle_script::LogLevel::Warn,
                                format!(
                                    "physics.ignorePair: node {a} or node {b} has no dynamic body and is in no \
                                     assembly, so there is no pair to ignore"
                                ),
                                None,
                            );
                        }
                    }
                }
                // What the tick's scripts moved takes its water with it
                // into this step.
                self.pose_water_for_tick(false);
                if let Some(sim) = self.sim.as_mut() {
                    if self.physics_paused {
                        sim.clear_held_forces();
                        sim.hold_tick();
                    } else {
                        // Physics. Timed per tick and
                        // accumulated, because a frame can run several — a
                        // per-frame timer would report the last tick and hide
                        // a catch-up frame, which is exactly the spike a game
                        // notices.
                        let t = floptle_core::profile::Span::new();
                        // By stage and by owner while somebody is reading:
                        // "physics" alone does not say what in the tick.
                        let profiling = self.script_host.profile().borrow().enabled();
                        sim.world.time_steps(profiling);
                        if let Some(m) = self.project.origin_rebase_m.filter(|m| *m > 0.0) {
                            sim.set_origin_threshold(m);
                        }
                        sim.step_tick(self.game_tick.step, focus);
                        let ms = t.ms();
                        let mut p = self.script_host.profile().borrow_mut();
                        p.record(floptle_core::profile::Bucket::Physics, ms);
                        if let Some(tm) = sim.world.take_timing() {
                            crate::play_step::record_step_timing(&mut p, &self.world, &tm);
                        }
                    }
                }
                self.warn_water_density_mismatch();
                self.report_physics_sanity();
                self.publish_water_crossings();
                // Collision / trigger events from this tick, dispatched to
                // both nodes' scripts: `onCollisionEnter/Stay/Exit(node,
                // other, hit)` for solid contacts (incl. body-vs-body),
                // `onTriggerEnter/Stay/Exit` when a Trigger collider is
                // involved. Events fire where physics runs (offline, the
                // server, a predicted owner) — never during replays.
                let touches =
                    self.sim.as_mut().map(|s| s.take_touch_events()).unwrap_or_default();
                // A collision hook runs in the tick too: what it moves blends.
                self.tick_blend.record(&mut self.world);
                for ev in touches {
                    use floptle_physics::TouchPhase;
                    let func = match (ev.sensor, ev.phase) {
                        (true, TouchPhase::Enter) => "onTriggerEnter",
                        (true, TouchPhase::Stay) => "onTriggerStay",
                        (true, TouchPhase::Exit) => "onTriggerExit",
                        (false, TouchPhase::Enter) => "onCollisionEnter",
                        (false, TouchPhase::Stay) => "onCollisionStay",
                        (false, TouchPhase::Exit) => "onCollisionExit",
                    };
                    let p = [ev.point.x, ev.point.y, ev.point.z];
                    let n = [ev.normal.x, ev.normal.y, ev.normal.z];
                    self.script_host.call_touch(&mut self.world, ev.a, func, ev.b, p, n);
                    self.script_host.call_touch(&mut self.world, ev.b, func, ev.a, p, n);
                }
                // A handler's body writes (knockback, bounce) land this
                // tick, not the next one.
                if let Some(sim) = self.sim.as_mut() {
                    for (eid, v) in self.script_host.take_body_changes() {
                        sim.set_body_velocity(eid, Vec3::new(v[0], v[1], v[2]));
                    }
                }
                self.end_tick_blend();
                // Netcode rides the tick (docs/multiplayer.md §9): session
                // commands, server snapshot send, ghost-client apply, RPC/event
                // dispatch — all after physics, all on the deterministic clock.
                self.net_tick(self.game_tick_no);
            }
            if ticks_run > 0 {
                self.note_kinematic_tick_poses();
            }
            if !stepping {
                let spent = ticks_began.elapsed().as_secs_f32() * 1000.0;
                self.note_tick_load(ticks_run, spent, sdt);
            }
            self.script_host.profile().borrow_mut().set_ticks_dropped(ticks_dropped);
            if let Some(sim) = self.sim.as_mut() {
                // Render this frame partway into the current tick: smooth at any fps.
                // What eases between frames eases over the frame's length.
                sim.set_writeback_dt(sdt);
                sim.writeback_interpolated(&mut self.world, self.game_tick.alpha());
                self.script_host.note_moved_while_off(sim.switched_off_written());
            }
            // Prediction corrections render as a decaying nudge, not a snap:
            // the rendered transform carries the (shrinking) error offset.
            if let Some((pe, pred)) = &self.net_predictor
                && pred.error_offset != [0.0; 3]
                && let Some(tr) = self.world.get_mut::<Transform>(*pe)
            {
                tr.translation +=
                    floptle_core::math::DVec3::from_array(pred.error_offset);
            }
            // What the fixed step moved, drawn the same fraction into the
            // tick as the bodies. After the nudge above: a node it moved is
            // no longer where the tick left it, so it keeps the nudge.
            let alpha = self.game_tick.alpha().clamp(0.0, 1.0);
            let snapped = self.script_host.take_snap_requests();
            self.tick_blend.snap(&snapped);
            self.tick_blend.draw(&mut self.world, alpha);
            self.script_host.set_tick_clock(alpha, self.tick_blend.tick_time);
        }
    }

    /// Close the tick's blend: every node its scripts moved, less the ones
    /// asked to snap and the ones the physics writeback already draws
    /// between ticks.
    fn end_tick_blend(&mut self) {
        self.tick_blend.pause(&mut self.world);
        let snapped = self.script_host.take_snap_requests();
        let skip: std::collections::HashSet<u32> = match self.sim.as_ref() {
            Some(sim) if self.tick_blend.has_pending() => sim.interpolated_nodes().collect(),
            _ => Default::default(),
        };
        let (frames, carried) = (&self.tick_frames, &self.tick_carry);
        self.tick_blend.end_tick(&mut self.world, &snapped, &skip, &|w, e, from| {
            crate::tick_blend::frame_carry(w, frames, carried, e, from)
        });
    }

    /// Remember where the last tick left each kinematic body carried by a
    /// moving world, for [`Self::warn_kinematic_moved_between_ticks`]. Only a
    /// body whose node no other body or world moves: one under a celestial
    /// rides it through the hierarchy, and one under a body follows that
    /// body's writeback, which lands between ticks by design.
    fn note_kinematic_tick_poses(&mut self) {
        self.kin_tick_poses.clear();
        for (&eid, d) in &self.tick_carry {
            let carry = floptle_core::math::DVec3::from_array(*d).length();
            if carry <= 1e-9 {
                continue;
            }
            let Some(e) = self.world.entity_with::<floptle_core::RigidBody>(eid) else { continue };
            if self.world.get::<floptle_core::RigidBody>(e).is_none_or(|rb| rb.mode != floptle_core::BodyMode::Kinematic) {
                continue;
            }
            let mut cur = e;
            let mut free = true;
            for _ in 0..64 {
                let Some(floptle_core::Parent(p)) = self.world.get::<floptle_core::Parent>(cur).copied() else { break };
                if self.world.get::<floptle_core::CelestialBody>(p).is_some()
                    || self.world.get::<floptle_core::RigidBody>(p).is_some()
                {
                    free = false;
                    break;
                }
                cur = p;
            }
            if free {
                self.kin_tick_poses.push((e, floptle_core::world_transform(&self.world, e).translation, carry));
            }
        }
    }

    /// A kinematic body follows its node, and the world it stands on moves at
    /// the start of each tick. A script that places the node in `update` or
    /// `lateUpdate` places it in the world as it was before that move, so for
    /// the whole tick the body stands one carry behind where the script meant
    /// it: it blocks nothing there and raycasts at the node miss it. Which
    /// place the script meant is the game's business, so the engine does not
    /// move it; it says so, once a Play per body.
    fn warn_kinematic_moved_between_ticks(&mut self) {
        for (e, at, carry) in std::mem::take(&mut self.kin_tick_poses) {
            if !self.world.is_alive(e)
                || self.kin_between_ticks_warned.contains(&e.index())
                || (floptle_core::world_transform(&self.world, e).translation - at).length_squared() <= 1e-12
            {
                continue;
            }
            self.kin_between_ticks_warned.insert(e.index());
            let name = self
                .world
                .get::<floptle_core::Name>(e)
                .map_or_else(|| format!("#{}", e.index()), |n| format!("\"{}\"", n.0));
            self.console.push(
                floptle_script::LogLevel::Warn,
                format!(
                    "Kinematic body {name} is on a moving world and was moved outside fixedUpdate. The world \
                     moves at the start of each tick, so the body stands {carry:.2} m (one carry) behind where it was \
                     placed: it blocks nothing there and raycasts at its node miss it. Move it in fixedUpdate, or \
                     parent it to the world it stands on."
                ),
                None,
            );
        }
    }

    /// Whether this session may fall back to slow motion. A session sharing
    /// its clock with other machines must keep up or desync, so it always
    /// catches up.
    fn overload_policy(&self) -> floptle_core::OverloadPolicy {
        if self.clock_is_shared() {
            return floptle_core::OverloadPolicy::CatchUp;
        }
        self.project.tick_overload.policy()
    }

    /// A networked session shares its clock with other machines, so it runs
    /// every tick it owes.
    fn clock_is_shared(&self) -> bool {
        self.net_server.is_some() || self.net_client.is_some() || self.net_rollback.is_some()
    }

    /// Seconds the simulation has actually advanced this Play: the ticks run
    /// times the step, with nothing the catch-up budget or slow motion dropped.
    pub(crate) fn sim_now(&self) -> f64 {
        self.game_tick_no as f64 * self.game_tick.step as f64
    }

    /// The simulation clock as a frame pass reads it: the ticks run plus the
    /// time banked towards the next one, the same fraction the renderer blends
    /// two tick states by. Counting whole ticks alone would hand `update` a
    /// `dt` of 0 on every frame that ran none, which above the tick rate is
    /// most of them, and every eased camera would step at the tick rate.
    /// `update` runs before this frame's time is banked, so it reads the
    /// clock as it will stand once it is: the moment the frame draws. While
    /// paused nothing banks, and the clock holds.
    fn smooth_sim_now(&self, late: bool, frame_dt: f32) -> f64 {
        let banked = if self.paused || self.sim.is_none() {
            0.0
        } else if late {
            self.game_tick.banked()
        } else {
            self.game_tick.banked_after(frame_dt)
        };
        self.sim_now() + banked as f64
    }

    /// Set `simTime` and `simDt` for the frame pass (`late` false) or the late
    /// pass, and return the `dt` and `time` that pass hands its scripts: the
    /// frame's own, or the simulation's when the project's script clock says
    /// so. `simDt` is what the simulation advanced since that pass last ran.
    /// The clock never runs backwards: when the catch-up budget drops time a
    /// pass already saw banked, it holds until the ticks catch up.
    fn sim_clock_for(&mut self, late: bool, frame_dt: f32, frame_t: f32) -> (f32, f32) {
        let seen = if late { self.sim_t_late } else { self.sim_t_update };
        let now = self.smooth_sim_now(late, frame_dt).max(seen);
        let last = if late { &mut self.sim_t_late } else { &mut self.sim_t_update };
        let sim_dt = now - *last;
        *last = now;
        self.script_host.set_sim_clock(now, sim_dt);
        if late {
            self.draw_dt = if self.sim.is_some() { sim_dt as f32 } else { frame_dt };
            self.script_host.set_draw_dt(self.draw_dt);
        }
        if self.project.script_clock == floptle_scene::ScriptClockDoc::Simulation {
            (sim_dt as f32, now as f32)
        } else {
            (frame_dt, frame_t)
        }
    }

    /// The project's catch-up budget for this session, in milliseconds of
    /// ticks a frame, or `None` to run every banked tick: off unless the
    /// project sets one, and off for a networked session, for the same
    /// reason as [`Self::overload_policy`].
    pub(crate) fn tick_budget_ms(&self) -> Option<f32> {
        if self.clock_is_shared() {
            return None;
        }
        self.project.tick_budget_ms.filter(|ms| *ms > 0.0)
    }

    /// Fold one frame's ticks into the load watch, and say so — once a Play
    /// session, naming what costs the most — when the game falls behind.
    fn note_tick_load(&mut self, ticks: u32, spent_ms: f32, frame_s: f32) {
        let step = self.game_tick.step;
        let change = self.tick_load.record(ticks, spent_ms, step, frame_s);
        let overloaded = self.tick_load.overloaded();
        let mut profile = self.script_host.profile().borrow_mut();
        profile.set_overloaded(overloaded);
        profile.set_ticks(ticks);
        drop(profile);
        if change == Some(floptle_core::LoadChange::Entered) && !self.tick_overload_said {
            // The breakdown comes from the profiler. If nobody had it on, turn
            // it on and give it a second of frames to measure before speaking.
            let mut p = self.script_host.profile().borrow_mut();
            if p.enabled() && p.frames() > 0 {
                self.tick_overload_report_in = Some(0);
            } else {
                p.enable(true);
                self.tick_overload_report_in = Some(60);
            }
        }
        let Some(left) = self.tick_overload_report_in else { return };
        if left > 0 {
            self.tick_overload_report_in = Some(left - 1);
            return;
        }
        self.tick_overload_report_in = None;
        if !overloaded || self.tick_overload_said {
            return;
        }
        self.tick_overload_said = true;
        let costs = self.script_host.profile().borrow().top_costs(3);
        let what = match self.overload_policy() {
            floptle_core::OverloadPolicy::SlowMotion => {
                "It now runs one tick per frame, so it plays in slow motion instead of \
                 dropping to a few frames a second"
            }
            floptle_core::OverloadPolicy::CatchUp => {
                "It keeps catching up, so the frame rate will fall as far as it has to"
            }
        };
        let msg = format!(
            "The fixed tick costs {:.1} ms, more than its {:.1} ms slice: this machine can't \
             run the game in real time. {what}. Top costs per frame: {costs}. \
             perf.overloaded() tells a script; the ⏱ panel has the whole breakdown.",
            self.tick_load.tick_ms(),
            step * 1000.0,
        );
        self.console.push(floptle_script::LogLevel::Warn, msg, None);
    }

    /// `lateUpdate`: the camera pass after physics, then the immediate-mode
    /// draw and gizmo queues.
    fn late_pass(&mut self, sdt: f32, frame_input: floptle_script::InputSnapshot) {
        // `node.carry` in `lateUpdate`: this frame's ticks.
        self.script_host.set_carry(self.frame_carry.clone());
        // `lateUpdate` — the camera pass: after physics and the interpolated
        // writeback, so followers sample this frame's final poses. (A camera
        // positioned in `update` reads last frame's pose — a follow error of
        // velocity × dt that turns frame-time noise into visible jitter.)
        // The tick loop overwrote the input snapshot with per-tick state —
        // restore the frame snapshot first, so mouse/scroll reads in
        // lateUpdate see this frame's input, not the last tick's leftovers.
        self.script_host.set_input(frame_input);
        // Re-lend the sim's state for the late pass: the tick loop reclaimed
        // the colliders before stepping, so without this an orbit camera's
        // wall raycast would see no static geometry. Hulls and body state are
        // refreshed too — post-step, so `raycast` hits bodies where they
        // rendered and `node.vx/grounded` reads this frame's final values.
        if self.sim.is_some() {
            // Before the collider hand-off: a compound root's gravity-up
            // needs the collider set.
            let states = self.script_body_states();
            self.script_host.set_bodies(states);
        }
        if let Some(sim) = self.sim.as_mut() {
            self.script_host
                .set_colliders(std::mem::take(&mut sim.world.colliders), sim.world.origin);
        }
        if let Some(sim) = self.sim.as_ref() {
            self.script_host.set_hulls(sim.body_hulls(&self.world));
        }
        let (sdt, t) = self.sim_clock_for(true, sdt, self.play_t);
        self.timed_script_pass(|s| s.script_host.run_late(&mut s.world, sdt, t));
        if let Some(sim) = self.sim.as_mut() {
            sim.world.set_colliders(self.script_host.take_colliders()); // reclaim
            // A velocity write from lateUpdate still lands (applied next
            // step) — but the camera pass shouldn't steer bodies; drain so
            // nothing double-applies with next frame's `update` writes.
            for (eid, v) in self.script_host.take_body_changes() {
                sim.set_body_velocity(eid, Vec3::new(v[0], v[1], v[2]));
            }
        }
        // Pose ops `lateUpdate` queued (`reach` onto something the camera
        // holds) land on THIS frame's pose, solved against where the camera
        // pass just put everything — not a frame late, behind it.
        let late_anim = self.script_host.take_anim_commands();
        if !late_anim.is_empty() {
            anim::apply_late_commands(&mut self.anim, &mut self.world, &self.mesh_registry, late_anim);
            self.anim.publish_bones(&self.world, &self.mesh_registry, &mut self.script_host.bone_poses());
        }
        // Surface fixedUpdate errors alongside the frame pass's.
        if !self.script_host.errors().is_empty() {
            self.script_errors = self.script_host.errors().to_vec();
        }
        // Immediate-mode 3D lines queued this frame — by `update`, `fixedUpdate`
        // and `lateUpdate` — drained once per frame, replacing the list (an
        // idle script clears its lines). Drained here, after the late pass,
        // so a camera-pass drawer (the solar map) lands the same frame as the
        // camera it positioned — draining per tick left the lines a frame
        // behind an interpolated camera.
        self.script_lines = self.script_host.take_draw_lines();
        self.script_tris = self.script_host.take_draw_tris();
        // Textured quads: each texture path resolves through the registry here,
        // while `self` is ours to borrow mutably (the render pass only reads), and
        // the list is grouped by texture. A path that will not load is dropped,
        // not drawn white.
        let mut quads = self.script_host.take_draw_quads();
        // Shapes drawn in a node's frame go where that node is now, after
        // every tick and the late pass have moved it: where it is drawn.
        place_framed_draws(&self.world, &mut self.script_lines, &mut self.script_tris, &mut quads);
        // Shapes drawn with a material leave the flat layers for the mesh
        // path: one mesh per material, packed now and drawn with the scene.
        let (mat_quads, quads): (Vec<_>, Vec<_>) = quads.into_iter().partition(|q| q.material.is_some());
        let mat_tris: Vec<floptle_script::DrawTri> =
            self.script_tris.extract_if(.., |t| t.material.is_some()).collect();
        self.sync_script_material_draws(&mat_quads, &mat_tris);
        self.script_quads.clear();
        for q in quads {
            if let Some(id) = self.ensure_texture(&q.texture) {
                self.script_quads.push((id, q));
            }
        }
        // Stable: within one texture, blend and wrap, quads keep the order
        // they were drawn in.
        self.script_quads.sort_by_key(|(id, q)| (id.0, q.add, q.wrap));
        // Decals whose marks changed this frame get their picture's batch rebuilt.
        self.sync_decals();
        self.script_rects = self.script_host.take_draw_rects();
        self.script_texts = self.script_host.take_draw_texts();
        // Script debug gizmos queued this frame — by `update` and `fixedUpdate` —
        // drained once here (drawn by the viewport overlay), plus the multiplayer
        // harness's ghost-client markers.
        self.script_gizmos = self.script_host.take_gizmos();
        self.net_ghost_gizmos();
    }

    /// The end of the step: spawns, scatter, attachments, particles, audio,
    /// and the `app.*` requests.
    /// Take the one-shot effects the script pass just asked for and place each
    /// against the frame it rides, as that frame is NOW. A point a script
    /// worked out in `update` is a point on the world as it was then; the
    /// ticks that follow move a planet on rails a metre and a half each, and
    /// the effect must land where the script meant on the planet, not where
    /// that point is in space by the time the frame settles.
    pub(crate) fn queue_script_effects(&mut self) {
        self.place_script_decals();
        let asked = self.script_host.take_spawn_effects();
        if asked.is_empty() {
            return;
        }
        use floptle_core::math::{DVec3, Vec3};
        let spheres = self.moving_world_spheres();
        for fx in asked {
            let pos = DVec3::from_array(fx.pos);
            let to_vec = |a: [f64; 3]| DVec3::from_array(a).as_vec3().normalize_or_zero();
            let g = self.sim.as_ref().map_or(Vec3::ZERO, |s| {
                s.world.gravity.accel_at((pos - s.world.origin).as_vec3(), &s.world.colliders)
            });
            // +Y along `normal`; without one, against gravity on a world whose
            // down is not world −Y (a planet), else unturned.
            let up = fx.normal.map(to_vec).filter(|v| *v != Vec3::ZERO).or_else(|| {
                let up = -g.normalize_or_zero();
                (up != Vec3::ZERO && up.dot(Vec3::Y) < 0.999).then_some(up)
            });
            let rotation = crate::vfx::effect_rotation(up, fx.forward.map(to_vec).filter(|v| *v != Vec3::ZERO));
            let emitter = floptle_core::transform::Transform {
                translation: pos,
                rotation,
                scale: Vec3::splat(fx.scale.unwrap_or(1.0)),
            };
            let frame = fx
                .frame
                .and_then(|id| self.world.entity_with::<floptle_core::transform::Transform>(id))
                .or_else(|| moving_world_at(&spheres, pos))
                .map(|f| (f, floptle_core::world_transform(&self.world, f)));
            let spawn = crate::vfx::DetachedSpawn {
                emitter,
                vel: DVec3::from_array(fx.vel).as_vec3(),
                frame,
                intensity: fx.intensity,
                volume: fx.volume,
                tint: fx.tint,
                up: fx.up.map(to_vec).filter(|v| *v != Vec3::ZERO),
            };
            self.pending_effects.push((fx.key, spawn));
        }
    }

    /// The celestial bodies on rails and the reach of each: (node, where it
    /// is, sphere of influence). What a free-floating effect rides is read
    /// from these.
    pub(crate) fn moving_world_spheres(&self) -> Vec<(floptle_core::Entity, floptle_core::math::DVec3, f64)> {
        let listed = self.script_host.space_body_spheres();
        self.world
            .query::<floptle_core::CelestialBody>()
            .filter_map(|(e, cb)| {
                let name = self.world.get::<floptle_core::Name>(e).map(|n| n.0.as_str()).unwrap_or("");
                let soi = if cb.soi > 0.0 {
                    cb.soi
                } else {
                    listed.iter().find(|(n, _)| n == name).map(|(_, s)| *s)?
                };
                Some((e, floptle_core::world_transform(&self.world, e).translation, soi))
            })
            .collect()
    }

    /// `anim:setSpringBones(path | nil)` asks, carried out here: they need
    /// the project's files and the world, which the animation system has
    /// neither of. The rest of the commands go on.
    fn take_spring_specs(&mut self, cmds: Vec<(u32, floptle_script::AnimCmd)>) -> Vec<(u32, floptle_script::AnimCmd)> {
        let mut rest = Vec::with_capacity(cmds.len());
        for (eid, cmd) in cmds {
            let floptle_script::AnimCmd::SpringSpec(path) = cmd else {
                rest.push((eid, cmd));
                continue;
            };
            let Some(e) = self.world.entity_at(eid) else { continue };
            match path {
                None => {
                    self.world.remove::<floptle_core::SpringBones>(e);
                }
                Some(p) => match crate::anim::load_spring_doc(&self.project_root.join(&p)) {
                    Ok(spec) => self.world.insert(e, spec),
                    Err(why) => self.console.push(floptle_script::LogLevel::Warn, format!("anim:setSpringBones(\"{p}\"): {why}"), None),
                },
            }
        }
        rest
    }

    /// The terrain meshing queries paid for this frame, into the profile:
    /// `perf.counts()`' queryMeshed / queryMeshMs / queryDeferred and the
    /// `terrainQueryMeshing` part. Totals live on each terrain collider; this
    /// takes the change since the last frame (a rebuilt collider starts over).
    fn publish_query_meshing(&mut self) {
        let Some(sim) = self.sim.as_ref() else { return };
        let mut now = (0u64, 0f64, 0u64);
        for c in &sim.world.colliders {
            if let Some(t) = c.shape.chunk_terrain() {
                let (m, ms, d) = t.query_meshing();
                now = (now.0 + m, now.1 + ms, now.2 + d);
            }
        }
        let was = self.query_meshing_totals;
        let delta = if now.0 < was.0 || now.2 < was.2 || now.1 < was.1 { now } else { (now.0 - was.0, now.1 - was.1, now.2 - was.2) };
        self.query_meshing_totals = now;
        let mut p = self.script_host.profile().borrow_mut();
        p.set_query_meshing(delta.0 as u32, delta.1 as f32, delta.2 as u32);
        if delta.1 > 0.0 {
            p.record_part("terrainQueryMeshing", delta.1 as f32);
        }
    }

    fn settle_frame(&mut self, sdt: f32) {
        // Prefab spawns + node destroys scripts queued this frame — applied
        // before attachments/particles so a spawned node is complete (body,
        // meshes, callback-configured) within this same frame.
        //
        // Each piece of the settle is named inside `untimed` for what no
        // bucket measured of it, so a slow settle says which piece it was;
        // `frameSettle` keeps only what none of them names.
        self.timed_wait("scriptSpawns", |ed| ed.apply_script_spawns());
        // A celestial a script made this frame is listed in `space.*` before the
        // next frame's scripts run, whether or not that frame runs a tick. Its
        // terrain can land and answer a raycast on a frame with no tick, and a
        // game that sites something off that raycast found no body under it.
        self.timed_wait("spaceListing", |ed| ed.refresh_space_listing());
        // Scatter prototypes: resolved here, before the frame's GPU borrow,
        // because baking a prefab imports models and that needs `&mut self`.
        self.timed_wait("scatterBake", |ed| ed.bake_scatter_prototypes());
        // Bone attachments resolve after physics: physics moves the mesh root (a
        // character body), while animation only bent the bones — so a weapon on a
        // bone must read the post-physics mesh world or it swims a frame behind.
        // Spring bones swing on the post-physics root too, and before the
        // attachments read the bones, so a clip on a braid rides the braid.
        self.timed_wait("queryMeshing", |ed| ed.publish_query_meshing());
        // Some of the script collector's work, between frames, rather than
        // all of it inside whichever hook allocates when it falls due.
        self.timed_into(floptle_core::profile::Bucket::Scripts, |ed| ed.script_host.step_gc(GC_BUDGET_MS));
        {
            // Named, so the chains' cost is not lost in `untimed`.
            let span = floptle_core::profile::Span::new();
            let interpolated: std::collections::HashSet<u32> = match self.sim.as_ref() {
                Some(sim) if self.anim.has_springs() => sim.interpolated_nodes().chain(self.tick_blend.blended()).collect(),
                _ => Default::default(),
            };
            let clock = anim::SpringClock {
                frame: sdt,
                drawn: if self.sim.is_some() { self.draw_dt } else { sdt },
                scripts_on_sim: self.project.script_clock == floptle_scene::ScriptClockDoc::Simulation,
                interpolated: &interpolated,
            };
            anim::advance_springs(&mut self.anim, &self.world, &self.mesh_registry, &self.spring_defaults, clock, &self.frame_carry);
            // Where the frame draws each sprung bone, for `anim:boneDrawn` in
            // the next frame's scripts: `boneWorld` reads the animator's pose,
            // which does not hold this step's swing.
            self.anim.publish_drawn(&mut self.script_host.bone_poses());
            let ms = span.ms();
            let mut p = self.script_host.profile().borrow_mut();
            p.record(floptle_core::profile::Bucket::Animation, ms);
            p.record_part("springBones", ms);
        }
        self.timed_wait("attachments", |ed| anim::resolve_attachments(&ed.anim, &mut ed.world, &ed.mesh_registry));
        // 2D cameras follow after all of that, for the same reason bone
        // attachments do: a camera chasing a player has to read where the
        // player ended up this frame, not where they started it.
        // The view's shape, so the limits keep the whole picture inside the
        // level. Before anything has drawn (a headless run), 16:9.
        let aspect = self.script_host.view_aspect().unwrap_or(16.0 / 9.0);
        // How many pixels tall the picture is, for pixel-perfect zoom: the
        // retro height when the game renders at one, the window's otherwise.
        let screen_px = if self.project.retro {
            Some(self.project.retro_height as f32)
        } else {
            self.gpu.as_ref().map(|g| g.config.height as f32)
        };
        self.timed_wait("cameras2d", |ed| {
            ed.hand_camera_transitions();
            floptle_core::camera2d::step_all_screen(&mut ed.world, sdt, ed.play_t as f64, Some(aspect), screen_px);
            ed.collect_camera_callbacks();
        });
        // Particles tick last: emitter node transforms are final for the frame
        // (scripts → animation → physics → attachments → particles). Apply any
        // play/stop/restart a script queued this frame first, so it lands now.
        // everything from here to the end of `advance` is the
        // particles bucket. It had no producer at all, so `perf.ms("particles")`
        // answered a confident 0.0 while collection was on — which reads as
        // "particles are free", the one answer a profiler must never give by
        // accident.
        let vfx_t = floptle_core::profile::Span::new();
        let vfx_cmds = self.script_host.take_vfx_commands();
        self.vfx.apply_script_commands(&self.world, vfx_cmds);
        // Fire-and-forget one-shots a script requested this frame (spawnEffect),
        // lateUpdate's included.
        self.queue_script_effects();
        for (key, spawn) in std::mem::take(&mut self.pending_effects) {
            self.vfx.spawn_detached_with(&key, spawn);
        }
        // Particles ask the level through the broadphase, so the index is
        // brought up to date first; and a level that changed shape wakes what
        // rests on it.
        if let Some(sim) = self.sim.as_mut() {
            sim.world.index_colliders();
        }
        self.vfx.note_level(self.sim.as_ref().map(|s| &s.world));
        // Hand particles the live gravity field so `GravityMode::Field` effects fall
        // toward planets (same field the rigidbodies use), not world −Y.
        let vfx_grav = self.sim.as_ref().map(|s| crate::vfx::VfxGravity {
            field: &s.world.gravity,
            colliders: &s.world.colliders,
            origin: s.world.origin,
        });
        let spheres = self.moving_world_spheres();
        let frame_at = |p: floptle_core::math::DVec3| moving_world_at(&spheres, p);
        // The level a colliding track meets: the sim's colliders — tilemap
        // walls, static geometry, terrain — and never its triggers.
        let sim = self.sim.as_ref();
        let hit = |from: floptle_core::math::DVec3, to: floptle_core::math::DVec3| {
            let sim = sim?;
            let d = to - from;
            let len = d.length();
            if len <= 1e-6 {
                return None;
            }
            let dir = d / len;
            let h = sim.raycast_surface(from, dir.as_vec3(), len as f32)?;
            let n = floptle_core::math::Vec3::from_array(h.normal);
            // The point is rebuilt in f64 from the distance. Made in f32 world
            // coordinates, as it was, it snapped to a half-metre grid
            // megametres out and a landed particle hopped on it.
            Some((from + dir * h.distance as f64, n))
        };
        let level: Option<floptle_vfx::LevelHit<'_>> = sim.is_some().then_some(&hit as _);
        self.vfx.max_particles = self.script_host.particle_budget().map(|n| n as usize);
        self.vfx.advance(&self.world, sdt, vfx_grav, &frame_at, level);
        let live = (self.vfx.live_particles(), self.vfx.detached.len());
        self.script_host.profile().borrow_mut().set_particle_counts(live.0, live.1);
        self.profile_record(floptle_core::profile::Bucket::Particles, vfx_t.ms());
        // Audio: apply queued Lua commands, then tick voices against the
        // final node transforms (same ordering rationale as particles).
        let audio_t = floptle_core::profile::Span::new();
        let audio_cmds = self.script_host.take_audio_commands();
        let root = self.project_root.clone();
        if !audio_cmds.is_empty() {
            // `node:sound():setClip(...)` mutates the component (a string —
            // outside the numeric mirror); the diff in advance() restarts
            // the voice on the new clip.
            for cmd in &audio_cmds {
                if let floptle_script::AudioCmd::SourceSetClip { ent, clip } = cmd {
                    let target = self
                        .world
                        .query::<floptle_audio::AudioSource>()
                        .find(|(e, _)| e.index() == *ent)
                        .map(|(e, _)| e);
                    if let Some(e) = target
                        && let Some(src) = self.world.get_mut::<floptle_audio::AudioSource>(e)
                    {
                        src.clip = clip.clone();
                    }
                }
            }
            #[cfg(feature = "devices")]
            self.audio.apply_script_commands(&self.world, &root, audio_cmds);
            #[cfg(feature = "devices")]
            for w in self.audio.take_warnings() {
                self.console.push(floptle_script::LogLevel::Warn, w, None);
            }
            #[cfg(not(feature = "devices"))]
            let _ = (&root, audio_cmds);
        }
        // Listener = the active camera's ears.
        let listener = floptle_core::active_camera(&self.world)
            .map(|e| {
                let wt = floptle_core::world_transform(&self.world, e);
                floptle_audio::Listener {
                    position: wt.translation,
                    forward: (wt.rotation * floptle_core::math::Vec3::NEG_Z).as_dvec3(),
                    right: (wt.rotation * floptle_core::math::Vec3::X).as_dvec3(),
                }
            })
            .unwrap_or_default();
        #[cfg(feature = "devices")]
        for e in self.audio.advance(&self.world, &root, listener) {
            // EndBehavior::Destroy — the sound finished, its node goes too.
            self.world.despawn(e);
            self.selection.retain(|s| *s != e);
        }
        #[cfg(not(feature = "devices"))]
        let _ = listener;
        // audio had no bucket at all, so a game whose mixer
        // was the expensive thing could profile every frame and never see it.
        self.profile_record(floptle_core::profile::Bucket::Audio, audio_t.ms());
        // Last in the step, so a setting changed in an `update` takes effect
        // on the step it was changed on — a control that lags a frame behind
        // the click reads as one that did not work. `app.quit()` lands here
        // too, which is why it is after everything else this step wanted to
        // do rather than in the middle of it.
        self.timed_wait("appSettings", |ed| ed.apply_app_requests());
    }

    /// GPU-load models a script swapped via `node.model` so they render this
    /// frame.
    ///
    /// This is [`Editor::import_model`], once per changed node, and nothing
    /// else — so the path resolves against the project root, not the CWD. In
    /// the editor the two agree by accident (the CWD is the project dir); in
    /// an exported build the project ships as `assets/` and the CWD is
    /// wherever the player launched from, so a bare `Path::new` would miss
    /// every runtime model swap and the node would render as nothing, with
    /// only a stderr line no player sees.
    pub(crate) fn load_script_swapped_models(&mut self) {
        // In the background: a model given to a node mid-game draws once it is
        // in, rather than stopping the frame to decode it.
        for (_eid, path) in self.script_host.take_model_changes() {
            self.request_model(&path);
        }
        use floptle_script::PreloadKind;
        for path in self.script_host.take_preload_requests(PreloadKind::Model) {
            self.request_model(&path);
        }
        self.pump_model_imports();
        let waiting = self.script_host.preload_waiting_on(PreloadKind::Model);
        if !waiting.is_empty() {
            let status = waiting.into_iter().filter_map(|p| Some((p.clone(), self.model_status(&p)?))).collect();
            self.script_host.set_preload_status(PreloadKind::Model, status);
        }
        self.preload_sounds();
        self.pump_warm();
        self.pump_runtime_textures();
        self.pump_compute();
    }

    /// `audio.preload`, and the sounds `assets.preload` named: decoded on a
    /// worker and kept until their first play.
    #[cfg(feature = "devices")]
    fn preload_sounds(&mut self) {
        use floptle_script::PreloadKind;
        let root = self.project_root.clone();
        for key in self.script_host.take_preload_requests(PreloadKind::Sound) {
            self.audio.preload(&root, &key);
        }
        self.audio.pump(&self.world, &root);
        let waiting = self.script_host.preload_waiting_on(PreloadKind::Sound);
        if !waiting.is_empty() {
            let status =
                waiting.into_iter().filter_map(|p| Some((p.clone(), self.audio.clip_status(&p)?))).collect();
            self.script_host.set_preload_status(PreloadKind::Sound, status);
        }
    }

    /// A build with no audio has nothing to wait for: every sound answers "in".
    #[cfg(not(feature = "devices"))]
    fn preload_sounds(&mut self) {
        use floptle_script::PreloadKind;
        self.script_host.take_preload_requests(PreloadKind::Sound);
        let status = self.script_host.preload_waiting_on(PreloadKind::Sound).into_iter().map(|p| (p, true)).collect();
        self.script_host.set_preload_status(PreloadKind::Sound, status);
    }

    /// End-of-input bookkeeping: clear the per-frame key/button edges, re-pin a
    /// Confine-only cursor grab, and drain script logs into the Console.
    pub(crate) fn finish_input_frame(&mut self) {
        // Clear per-frame input edges after scripts consumed them.
        self.input_keys_pressed.clear();
        self.input_keys_released.clear();
        self.input_typed.clear();
        self.ui_text_ops.clear();
        self.input_buttons_pressed = [false; 3];
        self.input_mouse_delta = (0.0, 0.0);
        self.input_scroll = 0.0;
        self.touches.end_frame();
        // The per-tick accumulators are consumed by the gameplay-tick loop while
        // playing; outside play they'd grow unbounded, so drain them here instead.
        if !self.playing {
            self.tick_keys_pressed.clear();
            self.tick_keys_released.clear();
            self.tick_typed.clear();
            self.tick_buttons_pressed = [false; 3];
            self.tick_mouse_delta = (0.0, 0.0);
            self.tick_input_span = 0.0;
            self.tick_scroll = 0.0;
            // Same for the action layer's banked edges, and for the same
            // reason: nothing consumes them outside Play, so they would grow
            // without bound and then all fire at once on the first tick.
            self.tick_input_edges.0.clear();
            self.tick_input_edges.1.clear();
        }
        // A confine-only grab (X11 has no OS cursor lock) still lets the pointer
        // wander inside the window — pin it ourselves while a look/pan/lock/trap is
        // active. Look/pan read RAW device motion, so re-centering never pollutes
        // the deltas. A trapped Game cursor re-centers to the game rect (not the
        // window) so a Confined pointer stays inside the viewport it's playing in.
        if self.cursor_lock_soft
            && (self.game_holds_cursor() || self.input.looking || self.panning || self.game_trap)
            && let Some(window) = self.window.as_ref()
        {
            let sz = window.inner_size();
            let (cx, cy) = match self.game_surface_px() {
                Some((org, size)) if self.game_trap => {
                    ((org[0] + size[0] * 0.5) as u32, (org[1] + size[1] * 0.5) as u32)
                }
                _ => (sz.width / 2, sz.height / 2),
            };
            let _ = window.set_cursor_position(winit::dpi::PhysicalPosition::new(cx, cy));
        }
        // Hand the cursor back the moment the game puts something clickable on
        // screen — asked every frame, not only at the click that trapped.
        self.release_trap_for_ui();
        // Safety: never stay trapped once play stops (e.g. Stop while trapped, or a
        // layout change hid the Game tab). Escape/Stop already handle the common path.
        if self.game_trap && !self.playing {
            self.game_trap = false;
            if let Some(window) = self.window.as_ref() {
                self.cursor_lock_soft = grab_cursor(window, false);
            }
        }
        // Same safety for the editor's pointer override: it only means anything
        // against a running game, and a stale one would eat the first lock the
        // next session asks for.
        if self.cursor_freed && !self.playing {
            self.cursor_freed = false;
        }
        self.drain_script_logs();
    }

    /// Move whatever the scripts said this frame into the Console.
    ///
    /// Its own function because there are **three** loops that have to do it
    /// and only one of them is a frame: `finish_input_frame` for the editor,
    /// `floptle run` for a headless one, and the dedicated server. When this
    /// lived inline in the frame, a headless run collected nothing at all and
    /// reported "nothing raised" for a project whose script was raising every
    /// step — the worst answer available, because it is confident and wrong.
    pub(crate) fn drain_script_logs(&mut self) {
        self.adopt_script_logs(true);
    }

    /// [`Self::drain_script_logs`] without the terminal echo, for a host that
    /// prints the Console itself.
    ///
    /// The echo exists because running the editor from a terminal should not
    /// mean opening the Console panel to see `log(...)` — but a dedicated
    /// server's whole log is the Console, drained to stderr every tick, and
    /// echoing here as well would print every line a script writes twice.
    pub(crate) fn adopt_script_logs(&mut self, echo: bool) {
        // On **stderr**: stdout belongs to whatever the caller asked for, and
        // a verb's `--json` document is on it. Locked once for the drain
        // rather than per line, and a failed write is dropped: this is the
        // hottest print in the process — a thousand lines a frame at the
        // cap — and the descriptor it writes to is whatever launched the
        // editor, which may have gone away.
        use std::io::Write as _;
        let mut err = echo.then(|| std::io::stderr().lock());
        // An asset reference that tried to leave the project, said once.
        for msg in crate::project::take_refused_refs() {
            if let Some(err) = err.as_mut() {
                let _ = writeln!(err, "[assets] {msg}");
            }
            self.console.push(floptle_script::LogLevel::Warn, msg, None);
        }
        for l in self.script_host.drain_logs() {
            if let Some(err) = err.as_mut() {
                let _ = writeln!(err, "[lua] {}", l.msg);
            }
            self.console.push(l.level, l.msg, l.source);
        }
    }
}

/// The innermost moving world whose sphere of influence holds `p`: what a
/// free-floating effect there rides, the same frame physics carries a body in.
pub(crate) fn moving_world_at(
    spheres: &[(floptle_core::Entity, floptle_core::math::DVec3, f64)],
    p: floptle_core::math::DVec3,
) -> Option<floptle_core::Entity> {
    spheres
        .iter()
        .filter(|(_, at, soi)| (p - *at).length() < *soi)
        .min_by(|a, b| a.2.total_cmp(&b.2))
        .map(|(e, ..)| *e)
}

/// A fading `scene.load` on its way through: the swap it will make, and how
/// far along it is.
pub(crate) struct SceneFadeRun {
    pub(crate) req: floptle_script::SceneRequest,
    pub(crate) fade: floptle_script::SceneFade,
    pub(crate) t: f32,
    pub(crate) swapped: bool,
}

#[cfg(test)]
mod scene_fade_tests {
    use floptle_core::transform::Transform;

    fn scene_with(root: &std::path::Path, name: &str, node: &str) {
        let mut w = floptle_core::World::default();
        let e = w.spawn();
        w.insert(e, Transform::IDENTITY);
        w.insert(e, floptle_core::Name(node.into()));
        w.insert(e, floptle_core::Matter::Empty);
        let doc = floptle_scene::to_doc(name, &w);
        floptle_vfs::write(root.join(format!("scenes/{name}.ron")), floptle_scene::to_ron(&doc).unwrap()).unwrap();
    }

    fn has(ed: &crate::Editor, node: &str) -> bool {
        ed.world.query::<floptle_core::Name>().any(|(_, n)| n.0 == node)
    }

    /// `scene.load{ fade }` covers the screen first, swaps while it is covered,
    /// and uncovers the new scene; the plain swap still happens at once.
    #[test]
    fn a_fading_load_swaps_while_the_screen_is_covered() {
        let root = std::env::temp_dir().join(format!("floptle-scene-fade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        floptle_vfs::create_dir_all(root.join("scenes")).unwrap();
        scene_with(&root, "a", "InA");
        scene_with(&root, "b", "InB");
        let mut ed = crate::Editor::default();
        ed.open_project(root.clone());
        ed.open_scene_file(&root.join("scenes/a.ron").to_string_lossy());
        ed.toggle_play();
        assert!(has(&ed, "InA"));
        let fade = floptle_script::SceneFade { seconds: 0.4, color: [0.0, 0.0, 0.0, 1.0] };
        ed.pending_scene.push(floptle_script::SceneRequest::Load { name: "b".into(), fade: Some(fade) });

        ed.play_step(0.0, true);
        ed.play_step(0.1, true);
        let c = ed.scene_fade_cover().expect("fading");
        assert!((c[3] - 0.5).abs() < 0.01, "half covered a quarter of the way through: {}", c[3]);
        assert!(has(&ed, "InA"), "the old scene stays until the screen is covered");

        ed.play_step(0.11, true);
        assert!(has(&ed, "InB") && !has(&ed, "InA"), "swapped at the halfway point");
        let c = ed.scene_fade_cover().expect("still fading");
        assert!(c[3] > 0.9, "and the new scene starts covered: {}", c[3]);

        ed.play_step(0.25, true);
        assert!(ed.scene_fade_cover().is_none(), "the fade is over");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod camera_transition_tests {
    use floptle_core::math::DVec3;
    use floptle_core::transform::Transform;
    use floptle_core::{Matter, Name, ScriptInst, Scripts};

    /// A door, through the real frame loop: `camera.transition("cover", fn)`
    /// fills the screen, runs `fn` (which moves the player) only once it is
    /// covered, and the 2D camera jumps to the player under the cover — never
    /// in view. `camera.transitioning()` reads true the whole time.
    #[test]
    fn a_door_moves_the_player_under_a_cover() {
        let dir = std::env::temp_dir().join(format!("floptle-cam-door-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(
            dir.join("scripts/door.lua"),
            "local done = false
function update(node, dt)
  print(\"EV transitioning \" .. tostring(camera.transitioning()))
  if done then return end
  done = true
  camera.transition(\"cover\", function()
    find(\"Player\").x = 100
    print(\"EV moved\")
  end, { seconds = 0.2, color = {1, 0, 0} })
end
",
        )
        .unwrap();
        let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
        let player = ed.world.spawn();
        ed.world.insert(player, Transform::IDENTITY);
        ed.world.insert(player, Name("Player".into()));
        ed.world.insert(player, Matter::Empty);
        ed.world.insert(
            player,
            Scripts(vec![ScriptInst {
                kind: "door".into(),
                enabled: true,
                params: Default::default(),
                refs: Vec::new(),
                strs: Vec::new(),
                pinned_bools: None,
            }]),
        );
        let cam = ed.world.spawn();
        ed.world.insert(cam, Transform { translation: DVec3::new(0.0, 0.0, 10.0), ..Transform::IDENTITY });
        ed.world.insert(
            cam,
            Matter::Camera {
                fov_y: 1.0,
                active: true,
                target: String::new(),
                cull_mask: u32::MAX,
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
        ed.world.insert(
            cam,
            floptle_core::camera2d::Camera2D { follow: "Player".into(), smoothing: 0.0, ..Default::default() },
        );
        ed.toggle_play();
        assert!(ed.playing);
        let cam_x = |ed: &crate::Editor| ed.world.get::<Transform>(cam).unwrap().translation.x;
        let player_x = |ed: &crate::Editor| ed.world.get::<Transform>(player).unwrap().translation.x;
        let mut seen_cover = false;
        let mut moved_at = None;
        for frame in 0..30 {
            ed.play_step(0.05, true);
            ed.drain_script_logs();
            assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
            let cover = ed.camera_cover();
            if player_x(&ed) > 50.0 && moved_at.is_none() {
                moved_at = Some(frame);
                let c = cover.expect("the player moved while the screen was covered");
                assert_eq!(c, [1.0, 0.0, 0.0, 1.0], "fully covered, in the colour asked for");
            }
            if cam_x(&ed) > 50.0 {
                let c = cover.map_or(0.0, |c| c[3]);
                assert!(seen_cover && c > 0.99, "the camera jumped where it could be seen (cover {c})");
                break;
            }
            seen_cover |= cover.is_some();
            assert!(cam_x(&ed).abs() < 1e-9, "the camera held still until the jump: {}", cam_x(&ed));
        }
        ed.drain_script_logs();
        assert!(moved_at.is_some(), "the door's function never ran: {:?}", ed.console.entries.iter().map(|e| e.msg.clone()).collect::<Vec<_>>());
        assert!((cam_x(&ed) - 100.0).abs() < 1e-9, "the camera ended on the player: {}", cam_x(&ed));
        for _ in 0..10 {
            ed.play_step(0.05, true);
        }
        assert!(ed.camera_cover().is_none(), "the cover cleared");
        ed.drain_script_logs();
        let ev: Vec<String> =
            ed.console.entries.iter().filter_map(|e| e.msg.strip_prefix("EV ").map(str::to_string)).collect();
        assert_eq!(ev.iter().filter(|e| *e == "moved").count(), 1, "{ev:?}");
        assert!(ev.iter().any(|e| e == "transitioning true"), "{ev:?}");
        assert_eq!(ev.last().map(String::as_str), Some("transitioning false"), "{ev:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Move the shapes a script drew in a node's frame (`draw.setFrame`) out to
/// where that node stands now, and mark them world space. A shape whose node
/// is gone is dropped rather than drawn at the world's origin.
pub(crate) fn place_framed_draws(
    world: &floptle_core::World,
    lines: &mut Vec<floptle_script::DrawLine>,
    tris: &mut Vec<floptle_script::DrawTri>,
    quads: &mut Vec<floptle_script::DrawQuad>,
) {
    use floptle_core::math::{DQuat, DVec3};
    if lines.iter().all(|l| l.frame.is_none()) && tris.iter().all(|t| t.frame.is_none()) && quads.iter().all(|q| q.frame.is_none()) {
        return;
    }
    let mut poses: HashMap<u32, Option<(DVec3, DQuat, DVec3)>> = HashMap::new();
    let mut pose = |id: u32| {
        *poses.entry(id).or_insert_with(|| {
            world.entity_at(id).map(|e| {
                let t = floptle_core::world_transform(world, e);
                (t.translation, t.rotation.as_dquat(), t.scale.as_dvec3())
            })
        })
    };
    let to_world = |(o, r, sc): (DVec3, DQuat, DVec3), p: [f64; 3]| -> [f64; 3] { (o + r * (DVec3::from(p) * sc)).into() };
    lines.retain_mut(|l| {
        let Some(id) = l.frame.take() else { return true };
        let Some(at) = pose(id) else { return false };
        (l.a, l.b) = (to_world(at, l.a), to_world(at, l.b));
        true
    });
    tris.retain_mut(|t| {
        let Some(id) = t.frame.take() else { return true };
        let Some(at) = pose(id) else { return false };
        (t.a, t.b, t.c) = (to_world(at, t.a), to_world(at, t.b), to_world(at, t.c));
        true
    });
    quads.retain_mut(|q| {
        let Some(id) = q.frame.take() else { return true };
        let Some(at) = pose(id) else { return false };
        for p in &mut q.p {
            *p = to_world(at, *p);
        }
        true
    });
}

#[cfg(test)]
mod framed_draw_tests {
    use floptle_core::math::DVec3;
    use floptle_core::transform::Transform;

    fn script(ed: &mut crate::Editor, e: floptle_core::Entity, kind: &str) {
        ed.world.insert(
            e,
            floptle_core::Scripts(vec![floptle_core::ScriptInst {
                kind: kind.into(),
                enabled: true,
                params: Vec::new(),
                refs: Vec::new(),
                strs: Vec::new(),
                pinned_bools: None,
            }]),
        );
    }

    /// **An overlay drawn in a node's frame stays on the node.** A pad rides
    /// a parent moving at 190 m/s, which moves in its ticks after `update`
    /// has drawn. A line drawn at the pad's own origin through
    /// `draw.setFrame` is drawn where the pad is drawn; the same line worked
    /// out in world space in `update` is left metres behind.
    #[test]
    fn a_line_in_a_nodes_frame_stays_on_a_fast_moving_node() {
        let dir = std::env::temp_dir().join(format!("floptle-draw-frame-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        floptle_vfs::create_dir_all(dir.join("scripts")).unwrap();
        floptle_vfs::write(dir.join("scripts/rails.lua"), "function fixedUpdate(node, dt)\n  node.x = node.x + 190 * dt\nend\n")
            .unwrap();
        floptle_vfs::write(
            dir.join("scripts/overlay.lua"),
            "function update(node, dt)\n\
             \x20 draw.setFrame(node)\n\
             \x20 draw.line(0, 0, 0, 0, 1, 0, 0, 1, 0)\n\
             \x20 draw.setFrame(nil)\n\
             \x20 local p = node.pos\n\
             \x20 draw.line(p.x, p.y, p.z, p.x, p.y + 1, p.z, 1, 0, 0)\n\
             end\n",
        )
        .unwrap();
        let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
        let rail = ed.world.spawn();
        ed.world.insert(rail, Transform::IDENTITY);
        script(&mut ed, rail, "rails");
        let pad = ed.world.spawn();
        ed.world.insert(pad, Transform { translation: DVec3::new(5.0, 2.0, 0.0), ..Transform::IDENTITY });
        ed.world.insert(pad, floptle_core::Parent(rail));
        script(&mut ed, pad, "overlay");
        ed.toggle_play();
        for _ in 0..30 {
            ed.play_step(1.0 / 60.0, true);
        }
        assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
        let at = floptle_core::world_transform(&ed.world, pad).translation;
        assert!(at.x > 50.0, "the pad's parent did not move: the pad is at {at}");
        let framed = ed.script_lines.iter().find(|l| l.color[1] == 1.0).expect("the framed line");
        let worked = ed.script_lines.iter().find(|l| l.color[0] == 1.0).expect("the world line");
        let off = (DVec3::from(framed.a) - at).length();
        assert!(off < 0.01, "the line in the pad's frame is drawn {off:.3} m from the pad");
        assert!((DVec3::from(framed.b) - (at + DVec3::Y)).length() < 0.01, "the line's far end left the pad's frame");
        let lag = (DVec3::from(worked.a) - at).length();
        assert!(lag > 1.0, "a line placed in update was only {lag:.3} m behind: this does not test the lag");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// One tick's physics stages into the frame's parts, and its owners into the
/// costliest bodies by node name.
pub(crate) fn record_step_timing(
    p: &mut floptle_core::profile::FrameProfile,
    world: &floptle_core::World,
    tm: &floptle_physics::StepTiming,
) {
    for (part, ms) in [
        ("physicsBroadphase", tm.broadphase_ms),
        ("physicsStatic", tm.static_ms),
        ("physicsSweeps", tm.sweeps_ms),
        ("physicsJoints", tm.joints_ms),
        ("physicsPairs", tm.pairs_ms),
        ("physicsSleep", tm.sleep_ms),
    ] {
        if ms > 0.0 {
            p.record_part(part, ms);
        }
    }
    let mut owners: Vec<(u32, f32)> = tm.owners.iter().filter(|(o, _)| *o != u32::MAX).copied().collect();
    owners.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (owner, ms) in owners.into_iter().take(floptle_core::profile::FRAME_BODIES) {
        let name = world
            .entity_with::<floptle_core::Transform>(owner)
            .and_then(|e| world.get::<floptle_core::Name>(e).map(|n| n.0.clone()))
            .unwrap_or_else(|| format!("node {owner}"));
        p.record_body(&name, ms);
    }
}

/// What the script collector may spend between frames, ms (see
/// `ScriptHost::step_gc`): a little each frame, so its debt never builds into
/// one long pause inside a hook.
const GC_BUDGET_MS: f32 = 0.5;

#[cfg(test)]
mod frame_phase_tests {
    /// The pieces of a frame's settle that are named on their own.
    const SETTLE_PIECES: [&str; 7] =
        ["scriptSpawns", "spaceListing", "scatterBake", "queryMeshing", "attachments", "cameras2d", "appSettings"];

    /// **A named piece inside a phase is not counted into the phase as
    /// well.** A wait timed inside another takes its time out of the outer
    /// one, so `frameSettle` is what none of its pieces named and the parts
    /// inside `untimed` still add up to it.
    #[test]
    fn a_piece_named_inside_a_phase_is_taken_out_of_the_phase() {
        let mut ed = crate::Editor::default();
        ed.script_host.profile().borrow_mut().enable(true);
        ed.script_host.profile().borrow_mut().begin_frame();
        ed.timed_wait("frameSettle", |ed| {
            ed.timed_wait("appSettings", |_| std::thread::sleep(std::time::Duration::from_millis(30)));
        });
        ed.end_profile_frame();
        let p = ed.script_host.profile().borrow();
        let r = p.recent_frames(1).next().expect("a frame");
        let part = |name: &str| r.parts.iter().find(|(n, _)| *n == name).map(|(_, ms)| *ms).unwrap_or(-1.0);
        assert!(part("appSettings") >= 29.0, "the piece was not timed: {:?}", r.parts);
        assert!((0.0..10.0).contains(&part("frameSettle")), "the phase counted its piece again: {:?}", r.parts);
    }

    /// **Every phase of a play frame is named inside `untimed`** (card
    /// 0696): whatever of the frame feed, the scripts, the ticks, the late
    /// pass and the settle no bucket measured is a part of its own, so a slow
    /// frame no bucket explains still says which phase it was in.
    #[test]
    fn a_play_frame_names_its_phases() {
        let mut ed = crate::Editor::default();
        ed.toggle_play();
        ed.script_host.profile().borrow_mut().enable(true);
        ed.end_profile_frame();
        for _ in 0..2 {
            ed.script_host.profile().borrow_mut().begin_frame();
            let _ = ed.player_frame(false);
            ed.end_profile_frame();
        }
        let p = ed.script_host.profile().borrow();
        let r = p.recent_frames(1).next().expect("a frame");
        // …and the spring bones' pass, named whether or not anything swung.
        for phase in ["frameFeed", "frameScripts", "frameTicks", "frameLate", "frameSettle", "springBones"] {
            assert!(r.parts.iter().any(|(n, _)| *n == phase), "{phase} is not named: {:?}", r.parts);
        }
        // …and the pieces of the settle, each by its own name, so a settle
        // that stops a frame says which of them it was.
        for piece in SETTLE_PIECES {
            assert!(r.parts.iter().any(|(n, _)| *n == piece), "{piece} is not named: {:?}", r.parts);
        }
    }

    /// **A build's game UI names its draw** (card 0755): its draw lists
    /// built, packed and drawn over the frame, `uiDraw` inside `untimed`,
    /// where before it was counted nowhere.
    #[test]
    fn a_builds_game_ui_draw_is_named() {
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.script_host.profile().borrow_mut().enable(true);
        let gpu = ed.gpu.as_ref().unwrap();
        let (color, depth) = crate::viewports::offscreen_textures(gpu, 320, 180, "ui-draw", wgpu::TextureUsages::COPY_SRC);
        ed.end_profile_frame();
        for _ in 0..2 {
            ed.script_rects = (0..64)
                .map(|i| floptle_script::DrawRect {
                    rect: [(i % 8) as f32 * 30.0, (i / 8) as f32 * 20.0, 24.0, 14.0],
                    color: [0.9, 0.5, 0.2, 1.0],
                    outline: 0.0,
                    radius: 3.0,
                    seq: i,
                })
                .collect();
            ed.script_host.profile().borrow_mut().begin_frame();
            let (cv, dv) = (color.create_view(&Default::default()), depth.create_view(&Default::default()));
            let d = depth.clone();
            ed.timed_into(floptle_core::profile::Bucket::Render, |ed| {
                ed.render_game_into(cv, dv, Some(d), [0.0, 0.0], [320.0, 180.0], 0.0, true, false);
            });
            ed.end_profile_frame();
        }
        let p = ed.script_host.profile().borrow();
        let r = p.recent_frames(1).next().expect("a frame");
        assert!(r.parts.iter().any(|(n, ms)| *n == "uiDraw" && *ms > 0.0), "the game UI's draw is not named: {:?}", r.parts);
    }

    /// **What lies between a build's buckets is named too** (card 0755): the
    /// pacing, the clock and the syncs before the step, what the step
    /// publishes before the scripts run, the input pump and the compute jobs.
    /// Each stretch is named inside `untimed`, so `untimed` minus its parts is
    /// what nothing names. (Asserted by name rather than by share: at a few
    /// microseconds a frame, a share of a headless frame measures the
    /// machine's load, not the code.)
    #[test]
    fn a_builds_frame_names_what_lies_between_its_buckets() {
        let mut ed = crate::Editor::default();
        ed.toggle_play();
        ed.script_host.profile().borrow_mut().enable(true);
        ed.end_profile_frame();
        for _ in 0..2 {
            ed.script_host.profile().borrow_mut().begin_frame();
            let _ = ed.player_frame(false);
            ed.end_profile_frame();
        }
        let p = ed.script_host.profile().borrow();
        let r = p.recent_frames(1).next().expect("a frame");
        for part in ["frameSetup", "inputPump", "computeJobs", "frameFeed"] {
            assert!(r.parts.iter().any(|(n, _)| *n == part), "{part} is not named: {:?}", r.parts);
        }
        // Named inside `untimed`, never beside it: the parts add up to no
        // more than the bucket they are in.
        let untimed = r.buckets.iter().find(|(b, _)| *b == floptle_core::profile::Bucket::Other).map_or(0.0, |(_, ms)| *ms);
        let named: f32 = r
            .parts
            .iter()
            .filter(|(n, _)| ["frameSetup", "inputPump", "computeJobs"].contains(n))
            .map(|(_, ms)| ms)
            .sum();
        assert!(named <= untimed + 1e-3, "the parts ({named} ms) are more than untimed ({untimed} ms): {:?}", r.parts);
    }
}
