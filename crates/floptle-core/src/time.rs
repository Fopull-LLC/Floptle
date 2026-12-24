//! The engine clock and the fixed-step accumulator — the heartbeat the whole
//! frame loop hangs on (roadmap Phase 1).
//!
//! Two timesteps, separate:
//! - **Variable** (`Time::dt`): advances once per rendered frame; rendering,
//!   camera, and `on_update(dt)` scripts read it. Smooth, frame-rate dependent.
//! - **Fixed** (`FixedTimestep`): a determinism-preserving accumulator that
//!   yields a whole number of constant-`dt` ticks per frame; physics, the SDF
//!   sim, and `on_fixed_update` run on it so simulation is reproducible
//!   regardless of frame rate.

/// Wall-clock-driven master clock. `tick(real_dt)` is called once per frame with
/// the measured elapsed seconds; everything else reads the cooked values.
#[derive(Debug, Clone, Copy)]
pub struct Time {
    /// Seconds since the previous frame (already clamped + scaled).
    pub dt: f32,
    /// Seconds since the clock started (sum of scaled `dt`s).
    pub elapsed: f64,
    /// Frames advanced since start.
    pub frame: u64,
    /// Global time scale (1.0 = real-time). Pauses/bullet-time multiply here;
    /// per-region rates layer on top.
    pub scale: f32,
    /// Upper bound on a single frame's `real_dt` before scaling, so a stall (the
    /// debugger, a hitch) can't inject a huge step that explodes the sim.
    pub max_frame: f32,
}

impl Default for Time {
    fn default() -> Self {
        Self { dt: 0.0, elapsed: 0.0, frame: 0, scale: 1.0, max_frame: 0.25 }
    }
}

impl Time {
    pub fn new() -> Self {
        Self::default()
    }

    /// Advance the clock by one frame given the measured wall-clock delta.
    pub fn tick(&mut self, real_dt: f32) {
        let clamped = real_dt.clamp(0.0, self.max_frame);
        self.dt = clamped * self.scale;
        self.elapsed += self.dt as f64;
        self.frame += 1;
    }
}

/// Fixed-timestep accumulator: banks variable frame time and pays it out in
/// constant-size ticks so the simulation is deterministic and frame-rate
/// independent. Carries a `MAX_TICKS` ceiling so a long stall can't trigger a
/// "spiral of death" (each catch-up tick costing more than it buys).
#[derive(Debug, Clone, Copy)]
pub struct FixedTimestep {
    /// The constant simulation step, seconds (e.g. 1/60).
    pub step: f32,
    /// Unspent banked time.
    accumulator: f32,
    /// Hard cap on ticks emitted in one frame.
    max_ticks: u32,
    /// Time banked and then thrown away: by the cap after a hitch, and by
    /// [`TickLoad`]'s slow motion. The ticks it stood for never run, but the
    /// clock scripts read on the tick still has to count it, or it falls
    /// behind the frame clock for good — eleven seconds after one long load.
    dropped: f64,
}

impl Default for FixedTimestep {
    /// The engine's default gameplay tick rate: 60 Hz (`docs/multiplayer.md` §3 —
    /// parry-tight input granularity; per-project configurable later).
    fn default() -> Self {
        Self::new(60.0)
    }
}

impl FixedTimestep {
    /// `hz` is the simulation rate (ticks/second), e.g. `60.0`.
    pub fn new(hz: f32) -> Self {
        Self { step: 1.0 / hz, accumulator: 0.0, max_ticks: 8, dropped: 0.0 }
    }

    /// Reset banked time (e.g. on Play start, so the first frame doesn't inherit
    /// a stale accumulator).
    pub fn reset(&mut self) {
        self.accumulator = 0.0;
    }

    /// A fresh clock: nothing banked, nothing dropped (Play start).
    pub fn restart(&mut self) {
        self.accumulator = 0.0;
        self.dropped = 0.0;
    }

    /// Seconds of banked time thrown away rather than ticked: what the tick
    /// clock adds to `ticks × step` to stay with the frame clock.
    pub fn dropped(&self) -> f64 {
        self.dropped
    }

    /// Bank a frame's worth of time. Then call [`Self::tick`] in a `while` loop.
    pub fn accumulate(&mut self, frame_dt: f32) {
        self.accumulator += frame_dt;
        // clamp so a hitch doesn't queue hundreds of steps
        let ceil = self.step * self.max_ticks as f32;
        if self.accumulator > ceil {
            self.dropped += (self.accumulator - ceil) as f64;
            self.accumulator = ceil;
        }
    }

    /// Drain one fixed step if one is banked. Drive as:
    /// `while ft.tick() { world.fixed_update(ft.step); }`
    pub fn tick(&mut self) -> bool {
        if self.accumulator >= self.step {
            self.accumulator -= self.step;
            true
        } else {
            false
        }
    }

    /// Fraction `[0,1)` into the next step — for interpolating render state
    /// between two fixed simulation states (anti-stutter).
    pub fn alpha(&self) -> f32 {
        self.accumulator / self.step
    }

    /// Seconds banked towards the next tick and not yet run: `alpha × step`.
    pub fn banked(&self) -> f32 {
        self.accumulator
    }

    /// What [`Self::banked`] will be once `frame_dt` is banked, before any
    /// tick runs: the step cap applied, nothing changed.
    pub fn banked_after(&self, frame_dt: f32) -> f32 {
        (self.accumulator + frame_dt).min(self.step * self.max_ticks as f32)
    }
}

// --- Falling behind -------------------------------------------------------------

/// What a frame does when the fixed tick costs more than the time it simulates.
///
/// With a 60 Hz tick that costs 30 ms, no amount of catching up can hold real
/// time: every catch-up tick makes the frame longer, which banks more ticks for
/// the next frame. [`FixedTimestep`]'s clamp bounds that queue but not the loop,
/// so the game settles at the worst rate it can reach. Freeflier's main level
/// did exactly this: 2 fps, and the loading screen never lifted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverloadPolicy {
    /// Run at most one tick per rendered frame while overloaded. The game plays
    /// in slow motion at a frame rate that can still be looked at and debugged.
    #[default]
    SlowMotion,
    /// Keep draining every banked tick, as before. For a session whose clock is
    /// shared with other machines, where running slow would desync it.
    CatchUp,
}

/// Watches what each tick really costs and says when the game can't keep up.
///
/// Fed once per frame with the ticks it ran and the wall time they took. The
/// per-tick cost is smoothed, so one hitch (a level streaming in, a shader
/// compiling) is not an overload but a sustained cost above the slice is. It
/// takes a clearly lower cost to leave the state than to enter it, so a game
/// sitting on the line doesn't flip in and out every few frames.
#[derive(Clone, Debug, Default)]
pub struct TickLoad {
    /// Smoothed milliseconds per tick.
    avg_ms: f32,
    overloaded: bool,
    /// Wall seconds the current overload has lasted.
    for_s: f32,
    /// Frames fed since construction or the last reset.
    frames: u32,
    /// Consecutive frames whose own per-tick cost was over the slice.
    over_run: u32,
    /// Wall milliseconds the last frame fed spent running ticks (0 when it
    /// ran none): what [`frame_tick_budget`] takes off the frame's length.
    last_spent_ms: f32,
}

/// What changed on one [`TickLoad::record`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadChange {
    Entered,
    Left,
}

impl TickLoad {
    /// Smoothing weight of the newest frame.
    const WEIGHT: f32 = 0.2;
    /// Leave the state only once a tick is back under this share of its slice.
    const LEAVE_BELOW: f32 = 0.8;
    /// Frames needed before a verdict: the first few after Play are the level
    /// loading, not the game.
    const SETTLE_FRAMES: u32 = 5;
    /// Consecutive over-slice frames it takes to enter the state. One hitch is
    /// one frame; a game that can't keep up is every frame.
    const ENTER_RUN: u32 = 6;

    /// Fold in one frame: `ticks` ticks took `spent_ms` of wall time, each
    /// simulating `step_s` seconds; the frame itself was `frame_s` of wall time.
    pub fn record(&mut self, ticks: u32, spent_ms: f32, step_s: f32, frame_s: f32) -> Option<LoadChange> {
        self.last_spent_ms = if ticks == 0 { 0.0 } else { spent_ms.max(0.0) };
        if ticks == 0 {
            return None;
        }
        let per = spent_ms / ticks as f32;
        self.frames = self.frames.saturating_add(1);
        self.avg_ms = if self.frames == 1 { per } else { self.avg_ms + (per - self.avg_ms) * Self::WEIGHT };
        let slice = step_s * 1000.0;
        self.over_run = if per > slice { self.over_run.saturating_add(1) } else { 0 };
        if self.overloaded {
            self.for_s += frame_s;
            if self.avg_ms < slice * Self::LEAVE_BELOW {
                self.overloaded = false;
                self.for_s = 0.0;
                return Some(LoadChange::Left);
            }
        } else if self.frames >= Self::SETTLE_FRAMES
            && self.over_run >= Self::ENTER_RUN
            && self.avg_ms > slice
        {
            self.overloaded = true;
            self.for_s = 0.0;
            return Some(LoadChange::Entered);
        }
        None
    }

    /// Is the tick costing more than the time it simulates?
    pub fn overloaded(&self) -> bool {
        self.overloaded
    }

    /// The smoothed cost of one tick, in milliseconds.
    pub fn tick_ms(&self) -> f32 {
        self.avg_ms
    }

    /// Wall seconds the current overload has lasted; zero when not overloaded.
    pub fn overloaded_for(&self) -> f32 {
        self.for_s
    }

    /// Forget everything, for a new Play session.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Wall milliseconds the last frame fed spent on its ticks.
    pub fn last_spent_ms(&self) -> f32 {
        self.last_spent_ms
    }
}

/// The most a frame's catch-up budget grows to with the frame's own length:
/// the longest frame [`Time`] lets through.
pub const FRAME_BUDGET_CAP_MS: f32 = 250.0;

/// The catch-up budget one frame runs its ticks under: the project's
/// `budget_ms`, or, when the rest of the last frame (its length `frame_s`
/// less the `prev_ticks_ms` its ticks took) was longer, that.
///
/// A budget is there to stop ticks compounding: a 14 ms tick in a frame that
/// does little else makes the frame long, which banks more ticks. A frame that
/// is long for another reason (a GPU taking 50 ms to draw, a slow display) is
/// not compounding, and it owes three 60 Hz ticks at 20 fps. Under a fixed
/// 12 ms budget an 8 ms tick then runs once a frame, and the game plays at a
/// third of its speed on exactly the machines that draw slowly. Letting the
/// ticks take as long as everything else did keeps real time whenever a tick
/// costs less than half its slice of such a frame, and still bounds the frame:
/// the ticks never make it more than twice what the rest of it costs.
///
/// `None` or a budget of zero or less is no budget, as for
/// [`within_tick_budget`].
pub fn frame_tick_budget(budget_ms: Option<f32>, frame_s: f32, prev_ticks_ms: f32) -> Option<f32> {
    let budget = budget_ms.filter(|b| *b > 0.0)?;
    let rest = (frame_s * 1000.0 - prev_ticks_ms).clamp(0.0, FRAME_BUDGET_CAP_MS);
    Some(budget.max(rest))
}

/// May a frame that has already run `ticks_run` ticks, costing `spent_ms` of
/// wall time between them, run one more under a catch-up budget of
/// `budget_ms`?
///
/// A tick a little cheaper than its slice never trips [`TickLoad`], and still
/// compounds: a frame running two 14 ms ticks is 30 ms long, which banks two
/// ticks for the next one, and the game settles at 15 fps doing nothing but
/// catching up. A budget caps the ticks a frame runs: the first always runs,
/// and another only while the ticks so far, plus one more at their average
/// cost, fit in it. What does not fit is dropped (see
/// [`FixedTimestep::drop_backlog`]), so the game runs slower than real time
/// while the ticks are expensive instead of falling further behind.
///
/// `None` or a budget of zero or less is no budget: every banked tick runs,
/// as it always has.
pub fn within_tick_budget(ticks_run: u32, spent_ms: f32, budget_ms: Option<f32>) -> bool {
    let Some(budget) = budget_ms.filter(|b| *b > 0.0) else { return true };
    if ticks_run == 0 {
        return true;
    }
    spent_ms + spent_ms / ticks_run as f32 <= budget
}

impl FixedTimestep {
    /// Drop whatever is banked beyond the part of a step already in progress,
    /// keeping `alpha`. What [`OverloadPolicy::SlowMotion`] does after the one
    /// tick it allows.
    pub fn drop_backlog(&mut self) {
        if self.accumulator >= self.step {
            let kept = self.accumulator % self.step;
            self.dropped += (self.accumulator - kept) as f64;
            self.accumulator = kept;
        }
    }
}

#[cfg(test)]
mod load_tests {
    use super::*;

    const STEP: f32 = 1.0 / 60.0;

    /// A tick that costs double its slice is an overload once it has lasted a
    /// few frames, and stops being one only once it is well under the slice.
    #[test]
    fn a_sustained_cost_over_the_slice_is_an_overload_and_one_hitch_is_not() {
        let mut l = TickLoad::default();
        // Settled and cheap.
        for _ in 0..10 {
            assert_eq!(l.record(1, 5.0, STEP, STEP), None);
        }
        // One 200 ms hitch moves the average but not past the slice for good.
        let hitch = l.record(1, 200.0, STEP, 0.2);
        let after: Vec<_> = (0..10).filter_map(|_| l.record(1, 5.0, STEP, STEP)).collect();
        assert_eq!((hitch, after.as_slice()), (None, &[][..]), "a single hitch read as an overload");

        let mut entered = 0;
        for _ in 0..20 {
            if l.record(8, 8.0 * 31.0, STEP, 0.25) == Some(LoadChange::Entered) {
                entered += 1;
            }
        }
        assert_eq!(entered, 1, "entered once, not every frame");
        assert!(l.overloaded() && l.tick_ms() > 25.0, "tick {}", l.tick_ms());
        assert!(l.overloaded_for() > 1.0);

        // Just under the slice is not enough to leave: the line needs margin.
        for _ in 0..30 {
            l.record(1, 16.0, STEP, 0.03);
        }
        assert!(l.overloaded(), "left the state sitting on the line");
        let mut left = 0;
        for _ in 0..30 {
            if l.record(1, 6.0, STEP, STEP) == Some(LoadChange::Left) {
                left += 1;
            }
        }
        assert_eq!(left, 1);
        assert!(!l.overloaded() && l.overloaded_for() == 0.0);
    }

    /// **A budget bounds a frame's ticks however long they take; no budget
    /// leaves the spiral.** Fed back the way a window feeds it (each frame is
    /// as long as its ticks plus 10 ms of other work), a 14 ms tick under a
    /// 16.7 ms slice runs one tick a frame inside a 20 ms budget and the
    /// banked time never grows past a step; without one the frames settle at
    /// several ticks each.
    #[test]
    fn a_catch_up_budget_bounds_the_ticks_a_frame_runs() {
        fn run(budget: Option<f32>) -> (u32, f32) {
            let mut t = FixedTimestep::new(60.0);
            let (tick_ms, other_ms) = (14.0f32, 10.0f32);
            let mut frame_s = STEP;
            let mut most = 0;
            let mut banked = 0.0f32;
            for _ in 0..300 {
                t.accumulate(frame_s);
                let mut ran = 0u32;
                loop {
                    if !within_tick_budget(ran, ran as f32 * tick_ms, budget) {
                        t.drop_backlog();
                        break;
                    }
                    if !t.tick() {
                        break;
                    }
                    ran += 1;
                }
                most = most.max(ran);
                banked = banked.max(t.accumulator);
                frame_s = (ran as f32 * tick_ms + other_ms) / 1000.0;
            }
            (most, banked)
        }
        let (most, banked) = run(Some(20.0));
        assert_eq!(most, 1, "a 20 ms budget ran {most} ticks of 14 ms in one frame");
        assert!(banked < STEP, "the backlog grew to {banked} s under a budget");
        let (most, _) = run(None);
        assert!(most >= 3, "without a budget the frames should compound, ran at most {most}");
        // The first tick always runs, and a budget of zero is no budget.
        assert!(within_tick_budget(0, 0.0, Some(1.0)));
        assert!(within_tick_budget(5, 500.0, Some(0.0)));
        assert!(within_tick_budget(5, 500.0, None));
    }

    /// **A frame that is long for another reason gets the time to keep up.**
    /// A frame that waits 40 ms on the GPU, plus 8 ms ticks, owes three or
    /// four a frame; under a fixed 12 ms budget it ran one (about a third of
    /// real time), under the frame's budget it runs all it owes and the game
    /// keeps real time. A frame that is long because of its ticks gets no more
    /// than the project's budget.
    #[test]
    fn a_long_frame_that_is_not_its_ticks_runs_every_tick_it_owes() {
        fn run(frame_budget: bool) -> (f64, f64) {
            let mut t = FixedTimestep::new(60.0);
            let mut load = TickLoad::default();
            let (tick_ms, gpu_ms) = (8.0f32, 40.0f32);
            let mut frame_s = 0.05f32;
            let (mut ran_total, mut wall) = (0u32, 0.0f64);
            for _ in 0..200 {
                t.accumulate(frame_s);
                let budget = if frame_budget {
                    frame_tick_budget(Some(12.0), frame_s, load.last_spent_ms())
                } else {
                    Some(12.0)
                };
                let mut ran = 0u32;
                loop {
                    if !within_tick_budget(ran, ran as f32 * tick_ms, budget) {
                        t.drop_backlog();
                        break;
                    }
                    if !t.tick() {
                        break;
                    }
                    ran += 1;
                }
                load.record(ran, ran as f32 * tick_ms, STEP, frame_s);
                ran_total += ran;
                wall += frame_s as f64;
                // Nothing overlaps here: the frame is the ticks, then the
                // wait for the GPU.
                frame_s = (gpu_ms + ran as f32 * tick_ms) / 1000.0;
            }
            (ran_total as f64 * STEP as f64, wall)
        }
        let (sim, wall) = run(false);
        assert!(sim / wall < 0.45, "a fixed budget kept {:.2} of real time", sim / wall);
        let (sim, wall) = run(true);
        assert!(sim / wall > 0.97, "the frame's budget kept only {:.2} of real time", sim / wall);
        // A frame that was all ticks gets the project's budget and no more.
        assert_eq!(frame_tick_budget(Some(12.0), 0.030, 28.0), Some(12.0));
        assert_eq!(frame_tick_budget(Some(12.0), 0.050, 6.0), Some(44.0));
        assert_eq!(frame_tick_budget(Some(12.0), 5.0, 0.0), Some(FRAME_BUDGET_CAP_MS));
        assert_eq!(frame_tick_budget(None, 0.050, 6.0), None);
        assert_eq!(frame_tick_budget(Some(0.0), 0.050, 6.0), None);
    }

    #[test]
    fn dropping_the_backlog_keeps_the_step_in_progress() {
        let mut t = FixedTimestep::new(60.0);
        t.accumulate(STEP * 5.5);
        assert!(t.tick());
        t.drop_backlog();
        assert!(!t.tick(), "a banked tick survived");
        assert!((t.alpha() - 0.5).abs() < 1e-3, "alpha {}", t.alpha());
    }
}

// --- The wall clock ------------------------------------------------------------
//
// `std::time::Instant::now()` compiles for `wasm32-unknown-unknown` and panics
// when called ("time not implemented on this platform"), so every subsystem
// that times itself — the profiler, the mesher, physics, the runner — would
// take the browser build down on its first frame. `web-time` is the drop-in:
// the same API over `performance.now()` in a page, and a re-export of `std`'s
// own types everywhere else, so on the desktop this is exactly what it was.
//
// The browser CI gate (`tools/web/clippy.toml`) refuses `std::time::Instant`
// in the engine half outright; reach for these instead.

/// A monotonic timestamp: `std::time::Instant` on every native target, and
/// `performance.now()` in a browser.
#[cfg(not(target_arch = "wasm32"))]
pub use std::time::Instant;
/// A monotonic timestamp: `std::time::Instant` on every native target, and
/// `performance.now()` in a browser.
#[cfg(target_arch = "wasm32")]
pub use web_time::Instant;

/// The wall clock: `std::time::SystemTime` natively, `Date.now()` in a browser.
#[cfg(not(target_arch = "wasm32"))]
pub use std::time::SystemTime;
/// The wall clock: `std::time::SystemTime` natively, `Date.now()` in a browser.
#[cfg(target_arch = "wasm32")]
pub use web_time::SystemTime;

/// The epoch [`SystemTime`] counts from — the one that matches it.
#[cfg(not(target_arch = "wasm32"))]
pub use std::time::UNIX_EPOCH;
/// The epoch [`SystemTime`] counts from — the one that matches it.
#[cfg(target_arch = "wasm32")]
pub use web_time::UNIX_EPOCH;

/// CPU time this thread has used so far, where the platform can say.
///
/// The thread's own clock (`CLOCK_THREAD_CPUTIME_ID`): it only grows while
/// the thread runs, so time spent waiting for a core on a loaded machine, or
/// asleep, is not in it. The script watchdog's budget and the frame
/// profile's `main_cpu_ms` both read it.
#[cfg(unix)]
pub fn thread_cpu() -> Option<std::time::Duration> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid, writable timespec for the duration of the call.
    let ok = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0;
    ok.then(|| std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

/// CPU time this thread has used so far, where the platform can say.
#[cfg(windows)]
pub fn thread_cpu() -> Option<std::time::Duration> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z(), z(), z(), z());
    // SAFETY: the pseudo-handle is always valid for the calling thread, and
    // every out-pointer is a live FILETIME.
    let ok = unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) } != 0;
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    // 100 ns units, kernel and user both: a script's own work in a binding
    // counts as its own.
    ok.then(|| std::time::Duration::from_nanos((t(k) + t(u)) * 100))
}

/// No per-thread CPU clock here (the browser).
#[cfg(not(any(unix, windows)))]
pub fn thread_cpu() -> Option<std::time::Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_giant_frame() {
        let mut t = Time::new();
        t.tick(10.0); // a 10s stall
        assert!(t.dt <= t.max_frame);
        assert_eq!(t.frame, 1);
    }

    #[test]
    fn fixed_step_is_deterministic() {
        let mut ft = FixedTimestep::new(60.0);
        // ~3.5 steps of time -> exactly 3 ticks, remainder banked
        ft.accumulate(3.5 / 60.0);
        let mut ticks = 0;
        while ft.tick() {
            ticks += 1;
        }
        assert_eq!(ticks, 3);
        assert!(ft.alpha() > 0.0 && ft.alpha() < 1.0);
    }

    #[test]
    fn no_spiral_of_death() {
        let mut ft = FixedTimestep::new(60.0);
        ft.accumulate(100.0); // huge stall
        let mut ticks = 0;
        while ft.tick() {
            ticks += 1;
        }
        assert!(ticks <= 8, "catch-up must be capped, got {ticks}");
    }
}
